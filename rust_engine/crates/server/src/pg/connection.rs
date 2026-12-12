// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use executor::{pg_compat::ConnectionInfo, Engine};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use super::budget::ResidentBudget;
use super::cancel::Backends;
use super::codec::{self, FrontendMessage, ReadError, StartupMessage};
use super::extended::{DispatchError, Extended};
use super::session::{Execution, Session, SimpleResult};
use super::{ready_frame, simple_query_response_async, startup_response, write_simple_query};
use crate::{Error, Result};

pub(super) async fn serve(
    stream: TcpStream,
    engine: Arc<Engine>,
    budget: ResidentBudget,
    backends: Backends,
    autocommit_writes: bool,
) -> Result<()> {
    let local_addr = stream
        .local_addr()
        .map_err(|error| Error::io("<pg>", error))?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::with_capacity(16 * 1024, reader);
    let parameters = loop {
        let payload = match codec::read_startup(&mut reader).await {
            Ok(Some(payload)) => payload,
            Ok(None) => return Ok(()),
            Err(ReadError::Io(error)) => return Err(Error::io("<pg>", error)),
            Err(ReadError::InvalidLength) => {
                return fatal_protocol_error(&mut writer, "invalid startup packet length").await;
            }
        };
        match codec::decode_startup(&payload) {
            Ok(StartupMessage::Connect(parameters)) => break parameters,
            Ok(StartupMessage::RefuseEncryption) => write(&mut writer, b"N").await?,
            // CancelRequest is a separate connection and has no response.
            Ok(StartupMessage::Cancel { pid, secret }) => {
                backends.cancel(pid, secret);
                return Ok(());
            }
            Err(message) => return fatal_protocol_error(&mut writer, message).await,
        }
    };

    let Some(user) = parameters.user.as_deref().filter(|user| !user.is_empty()) else {
        return fatal_protocol_error(&mut writer, "Startup requires a user").await;
    };
    if parameters
        .client_encoding
        .as_deref()
        .is_some_and(|encoding| {
            !["UTF8", "UTF-8", "UNICODE"]
                .iter()
                .any(|alias| encoding.eq_ignore_ascii_case(alias))
        })
    {
        return startup_error(&mut writer, "0A000", "the PG listener supports UTF-8 only").await;
    }
    if parameters
        .options
        .as_deref()
        .is_some_and(|options| !options.is_empty())
    {
        return startup_error(&mut writer, "0A000", "startup options are not supported").await;
    }
    let database = parameters
        .database
        .unwrap_or_else(|| "default_db".to_owned());
    let mut session = match Session::open(engine, database.clone(), budget).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            return startup_error(
                &mut writer,
                "3D000",
                &format!("database {database:?} does not exist"),
            )
            .await;
        }
        Err(error) => {
            common::log_warn!("PG startup catalog lookup failed: {error}");
            return startup_error(&mut writer, "XX000", "unable to open database session").await;
        }
    };
    let Ok(backend_id) = i32::try_from(session.id) else {
        return startup_error(
            &mut writer,
            "53300",
            "the PG backend identifier space is exhausted",
        )
        .await;
    };
    let application = parameters.application_name.as_deref().unwrap_or_default();
    session.connection = Some(
        ConnectionInfo::new(
            local_addr,
            backend_id,
            application.to_owned(),
            user.to_owned(),
        )
        .with_autocommit_writes(autocommit_writes),
    );
    let requests = session.requests.clone();
    let registration = match backends.register(backend_id, requests.clone()) {
        Ok(registration) => registration,
        Err(error) => {
            common::log_warn!("PG backend secret generation failed: {error}");
            return startup_error(&mut writer, "XX000", "unable to allocate PG backend key").await;
        }
    };
    write(
        &mut writer,
        &startup_response(backend_id, registration.secret, user, application),
    )
    .await?;

    // Drive both halves on this connection's task. Bound read-ahead to one
    // queued frame and one frame in progress even if the client pipelines.
    let (sender, receiver) = mpsc::channel(1);
    let messages = dispatch_messages(receiver, writer, &session);
    tokio::pin!(messages);
    tokio::select! {
        result = &mut messages => result,
        () = receive_messages(reader, sender) => {
            requests.disconnect();
            // Frames before EOF still run in order. In particular a valid
            // Sync may already have authorized a write that must finish.
            messages.await
        }
    }
}

type ReadFrame = std::result::Result<(u8, Vec<u8>), ReadError>;

async fn receive_messages(mut reader: impl AsyncRead + Unpin, sender: mpsc::Sender<ReadFrame>) {
    loop {
        let frame = match codec::read_message(&mut reader).await {
            Ok(Some(frame)) => Ok(frame),
            Ok(None) => return,
            Err(error) => {
                let _ = sender.send(Err(error)).await;
                return;
            }
        };
        if sender.send(frame).await.is_err() {
            return;
        }
    }
}

async fn dispatch_messages(
    mut receiver: mpsc::Receiver<ReadFrame>,
    mut writer: impl AsyncWrite + Unpin,
    session: &Session,
) -> Result<()> {
    let mut failed_cycle = false;
    let mut extended = Extended::default();
    loop {
        let (kind, body) = match receiver.recv().await {
            Some(Ok(frame)) => frame,
            None => return Ok(()),
            Some(Err(ReadError::Io(error))) => return Err(Error::io("<pg>", error)),
            Some(Err(ReadError::InvalidLength)) => {
                return fatal_protocol_error(&mut writer, "invalid frontend message length").await;
            }
        };
        if failed_cycle && !matches!(kind, b'S' | b'X') {
            continue;
        }
        let decoded = codec::decode_message(kind, &body);
        if extended.has_pending_write()
            && !matches!(
                &decoded,
                Ok(FrontendMessage::Sync | FrontendMessage::Terminate)
            )
        {
            extended.finish_cycle();
            failed_cycle = true;
            let (code, message) = match decoded {
                Err(message) => ("08P01", message),
                Ok(_) => (
                    "0A000",
                    "a PostgreSQL write Execute must be followed immediately by Sync",
                ),
            };
            write(&mut writer, &codec::error_frame("ERROR", code, message)).await?;
            continue;
        }
        let reply = match decoded {
            Ok(FrontendMessage::Query(sql)) => {
                extended.start_simple_query();
                simple_query_response_async(session, sql, &mut writer)
                    .await
                    .map_err(|error| Error::io("<pg>", error))?;
                continue;
            }
            Ok(FrontendMessage::Sync) => {
                let pending_result = if extended.has_pending_write() {
                    session
                        .requests
                        .run(false, extended.commit_pending(session))
                        .await
                } else {
                    None
                };
                failed_cycle = false;
                extended.finish_cycle();
                if let Some(result) = pending_result {
                    let reply = result.map(|result| {
                        vec![SimpleResult {
                            result: Execution::Native(result),
                            description: None,
                            resident: None,
                        }]
                    });
                    write_simple_query(reply, &mut writer)
                        .await
                        .map_err(|error| Error::io("<pg>", error))?;
                    continue;
                }
                ready_frame()
            }
            Ok(FrontendMessage::Flush) => {
                writer
                    .flush()
                    .await
                    .map_err(|error| Error::io("<pg>", error))?;
                continue;
            }
            Ok(FrontendMessage::Terminate) => return Ok(()),
            Ok(FrontendMessage::Copy) => {
                failed_cycle = true;
                codec::error_frame("ERROR", "08P01", "COPY message received outside COPY")
            }
            Ok(message) => match session
                .requests
                .run(true, extended.dispatch(message, session, &mut writer))
                .await
            {
                Ok(()) => continue,
                Err(DispatchError::Io(error)) => return Err(Error::io("<pg>", error)),
                Err(DispatchError::Query(error)) => {
                    failed_cycle = true;
                    extended.finish_cycle();
                    codec::error_frame("ERROR", error.code, &error.message)
                }
            },
            Err(message) if failed_cycle => {
                return fatal_protocol_error(&mut writer, message).await;
            }
            Err(message) => {
                let mut error = codec::error_frame("ERROR", "08P01", message);
                if kind == b'Q' {
                    error.extend(ready_frame());
                } else {
                    failed_cycle = true;
                }
                error
            }
        };
        write(&mut writer, &reply).await?;
    }
}

async fn fatal_protocol_error(writer: &mut (impl AsyncWrite + Unpin), message: &str) -> Result<()> {
    startup_error(writer, "08P01", message).await
}

async fn startup_error(
    writer: &mut (impl AsyncWrite + Unpin),
    code: &str,
    message: &str,
) -> Result<()> {
    write(writer, &codec::error_frame("FATAL", code, message)).await
}

async fn write(writer: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> Result<()> {
    writer
        .write_all(data)
        .await
        .map_err(|error| Error::io("<pg>", error))?;
    writer
        .flush()
        .await
        .map_err(|error| Error::io("<pg>", error))
}
