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
    let Some(parameters) = accept_startup(&mut reader, &mut writer, &backends).await? else {
        return Ok(());
    };
    let Some((session, user, application, backend_id)) = open_startup_session(
        &engine,
        budget,
        &mut writer,
        parameters,
        local_addr,
        autocommit_writes,
    )
    .await?
    else {
        return Ok(());
    };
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
        &startup_response(backend_id, registration.secret, &user, &application),
    )
    .await?;

    let (sender, receiver) = mpsc::channel(1);
    let messages = dispatch_messages(receiver, writer, &session);
    tokio::pin!(messages);
    tokio::select! {
        result = &mut messages => result,
        () = receive_messages(reader, sender) => {
            requests.disconnect();
            messages.await
        }
    }
}

async fn accept_startup(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    backends: &Backends,
) -> Result<Option<codec::StartupParameters>> {
    loop {
        let payload = match codec::read_startup(reader).await {
            Ok(Some(payload)) => payload,
            Ok(None) => return Ok(None),
            Err(ReadError::Io(error)) => return Err(Error::io("<pg>", error)),
            Err(ReadError::InvalidLength) => {
                fatal_protocol_error(writer, "invalid startup packet length").await?;
                return Ok(None);
            }
        };
        match codec::decode_startup(&payload) {
            Ok(StartupMessage::Connect(parameters)) => return Ok(Some(parameters)),
            Ok(StartupMessage::RefuseEncryption) => write(writer, b"N").await?,
            Ok(StartupMessage::Cancel { pid, secret }) => {
                backends.cancel(pid, secret);
                return Ok(None);
            }
            Err(message) => {
                fatal_protocol_error(writer, message).await?;
                return Ok(None);
            }
        }
    }
}

async fn open_startup_session(
    engine: &Arc<Engine>,
    budget: ResidentBudget,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    parameters: codec::StartupParameters,
    local_addr: std::net::SocketAddr,
    autocommit_writes: bool,
) -> Result<Option<(Session, String, String, i32)>> {
    let Some(user) = parameters.user.as_deref().filter(|user| !user.is_empty()) else {
        fatal_protocol_error(writer, "Startup requires a user").await?;
        return Ok(None);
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
        startup_error(writer, "0A000", "the PG listener supports UTF-8 only").await?;
        return Ok(None);
    }
    if parameters
        .options
        .as_deref()
        .is_some_and(|options| !options.is_empty())
    {
        startup_error(writer, "0A000", "startup options are not supported").await?;
        return Ok(None);
    }
    let database = parameters
        .database
        .unwrap_or_else(|| "default_db".to_owned());
    let mut session = match Session::open(engine.clone(), database.clone(), budget).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            startup_error(
                writer,
                "3D000",
                &format!("database {database:?} does not exist"),
            )
            .await?;
            return Ok(None);
        }
        Err(error) => {
            common::log_warn!("PG startup catalog lookup failed: {error}");
            startup_error(writer, "XX000", "unable to open database session").await?;
            return Ok(None);
        }
    };
    let Ok(backend_id) = i32::try_from(session.id) else {
        startup_error(
            writer,
            "53300",
            "the PG backend identifier space is exhausted",
        )
        .await?;
        return Ok(None);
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
    Ok(Some((
        session,
        user.to_owned(),
        application.to_owned(),
        backend_id,
    )))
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

enum MessageFlow {
    Continue,
    Close,
    Reply(Vec<u8>),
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
        if reject_pending_overrun(&decoded, &mut extended, &mut failed_cycle, &mut writer).await? {
            continue;
        }
        match handle_decoded_message(
            kind,
            decoded,
            &mut extended,
            &mut failed_cycle,
            session,
            &mut writer,
        )
        .await?
        {
            MessageFlow::Continue => continue,
            MessageFlow::Close => return Ok(()),
            MessageFlow::Reply(reply) => write(&mut writer, &reply).await?,
        }
    }
}

async fn reject_pending_overrun(
    decoded: &std::result::Result<FrontendMessage<'_>, &'static str>,
    extended: &mut Extended,
    failed_cycle: &mut bool,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<bool> {
    if !(extended.has_pending_write()
        && !matches!(
            decoded,
            Ok(FrontendMessage::Sync | FrontendMessage::Terminate)
        ))
    {
        return Ok(false);
    }
    extended.finish_cycle();
    *failed_cycle = true;
    let (code, message) = match decoded {
        Err(message) => ("08P01", *message),
        Ok(_) => (
            "0A000",
            "a PostgreSQL write Execute must be followed immediately by Sync",
        ),
    };
    write(writer, &codec::error_frame("ERROR", code, message)).await?;
    Ok(true)
}

async fn handle_decoded_message(
    kind: u8,
    decoded: std::result::Result<FrontendMessage<'_>, &'static str>,
    extended: &mut Extended,
    failed_cycle: &mut bool,
    session: &Session,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<MessageFlow> {
    match decoded {
        Ok(FrontendMessage::Query(sql)) => {
            extended.start_simple_query();
            simple_query_response_async(session, sql, writer)
                .await
                .map_err(|error| Error::io("<pg>", error))?;
            Ok(MessageFlow::Continue)
        }
        Ok(FrontendMessage::Sync) => handle_sync(extended, failed_cycle, session, writer).await,
        Ok(FrontendMessage::Flush) => {
            writer
                .flush()
                .await
                .map_err(|error| Error::io("<pg>", error))?;
            Ok(MessageFlow::Continue)
        }
        Ok(FrontendMessage::Terminate) => Ok(MessageFlow::Close),
        Ok(FrontendMessage::Copy) => {
            *failed_cycle = true;
            Ok(MessageFlow::Reply(codec::error_frame(
                "ERROR",
                "08P01",
                "COPY message received outside COPY",
            )))
        }
        Ok(message) => {
            handle_extended_message(message, extended, failed_cycle, session, writer).await
        }
        Err(message) if *failed_cycle => {
            fatal_protocol_error(writer, message).await?;
            Ok(MessageFlow::Close)
        }
        Err(message) => {
            let mut error = codec::error_frame("ERROR", "08P01", message);
            if kind == b'Q' {
                error.extend(ready_frame());
            } else {
                *failed_cycle = true;
            }
            Ok(MessageFlow::Reply(error))
        }
    }
}

async fn handle_sync(
    extended: &mut Extended,
    failed_cycle: &mut bool,
    session: &Session,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<MessageFlow> {
    let pending_result = if extended.has_pending_write() {
        session
            .requests
            .run(false, extended.commit_pending(session))
            .await
    } else {
        None
    };
    *failed_cycle = false;
    extended.finish_cycle();
    let Some(result) = pending_result else {
        return Ok(MessageFlow::Reply(ready_frame()));
    };
    let reply = result.map(|result| {
        vec![SimpleResult {
            result: Execution::Native(result),
            description: None,
            resident: None,
        }]
    });
    write_simple_query(reply, writer)
        .await
        .map_err(|error| Error::io("<pg>", error))?;
    Ok(MessageFlow::Continue)
}

async fn handle_extended_message(
    message: FrontendMessage<'_>,
    extended: &mut Extended,
    failed_cycle: &mut bool,
    session: &Session,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<MessageFlow> {
    match session
        .requests
        .run(true, extended.dispatch(message, session, writer))
        .await
    {
        Ok(()) => Ok(MessageFlow::Continue),
        Err(DispatchError::Io(error)) => Err(Error::io("<pg>", error)),
        Err(DispatchError::Query(error)) => {
            *failed_cycle = true;
            extended.finish_cycle();
            Ok(MessageFlow::Reply(codec::error_frame(
                "ERROR",
                error.code,
                &error.message,
            )))
        }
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
