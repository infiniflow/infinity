// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::io;

use executor::pg_compat::Format;
use tokio::io::{AsyncRead, AsyncReadExt};

const LENGTH_SIZE: usize = 4;
const STARTUP_LIMIT: usize = 10_000;
const MESSAGE_LIMIT: usize = 16 * 1024 * 1024;
const V3: u32 = 3 << 16;
const CANCEL_REQUEST: u32 = 80_877_102;
const SSL_REQUEST: u32 = 80_877_103;
const GSS_REQUEST: u32 = 80_877_104;

type DecodeResult<T> = Result<T, &'static str>;

#[derive(Debug)]
pub(super) enum ReadError {
    Io(io::Error),
    InvalidLength,
}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub(super) fn typed(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 5);
    frame.push(kind);
    frame.extend_from_slice(&((payload.len() + LENGTH_SIZE) as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

pub(super) fn cstr(parts: &[&str]) -> Vec<u8> {
    let mut fields = Vec::new();
    for part in parts {
        fields.extend_from_slice(part.as_bytes());
        fields.push(0);
    }
    fields
}

pub(super) fn error_frame(severity: &str, code: &str, message: &str) -> Vec<u8> {
    let mut fields = Vec::new();
    let message = message.replace('\0', "\\0");
    for (field, value) in [
        (b'S', severity),
        (b'V', severity),
        (b'C', code),
        (b'M', message.as_str()),
    ] {
        fields.push(field);
        fields.extend_from_slice(value.as_bytes());
        fields.push(0);
    }
    fields.push(0);
    typed(b'E', &fields)
}

pub(super) async fn read_startup(
    stream: &mut (impl AsyncRead + Unpin),
) -> Result<Option<Vec<u8>>, ReadError> {
    let mut length = [0; LENGTH_SIZE];
    if stream.read(&mut length[..1]).await? == 0 {
        return Ok(None);
    }
    stream.read_exact(&mut length[1..]).await?;
    read_payload(stream, length, 8, STARTUP_LIMIT)
        .await
        .map(Some)
}

pub(super) async fn read_message(
    stream: &mut (impl AsyncRead + Unpin),
) -> Result<Option<(u8, Vec<u8>)>, ReadError> {
    let mut kind = [0];
    if stream.read(&mut kind).await? == 0 {
        return Ok(None);
    }
    let mut length = [0; LENGTH_SIZE];
    stream.read_exact(&mut length).await?;
    let payload = read_payload(stream, length, LENGTH_SIZE, MESSAGE_LIMIT).await?;
    Ok(Some((kind[0], payload)))
}

async fn read_payload(
    stream: &mut (impl AsyncRead + Unpin),
    length: [u8; LENGTH_SIZE],
    minimum: usize,
    maximum: usize,
) -> Result<Vec<u8>, ReadError> {
    let length = u32::from_be_bytes(length) as usize;
    if !(minimum..=maximum).contains(&length) {
        return Err(ReadError::InvalidLength);
    }
    let mut body = vec![0; length - LENGTH_SIZE];
    stream.read_exact(&mut body).await?;
    Ok(body)
}

pub(super) enum StartupMessage {
    Connect(StartupParameters),
    RefuseEncryption,
    Cancel { pid: i32, secret: i32 },
}

#[derive(Default)]
pub(super) struct StartupParameters {
    pub(super) user: Option<String>,
    pub(super) database: Option<String>,
    pub(super) application_name: Option<String>,
    pub(super) client_encoding: Option<String>,
    pub(super) options: Option<String>,
}

pub(super) fn decode_startup(payload: &[u8]) -> DecodeResult<StartupMessage> {
    let mut body = Decoder::new(payload);
    let message = match body.u32()? {
        SSL_REQUEST | GSS_REQUEST => StartupMessage::RefuseEncryption,
        CANCEL_REQUEST => StartupMessage::Cancel {
            pid: body.i32()?,
            secret: body.i32()?,
        },
        V3 => StartupMessage::Connect(read_startup_parameters(&mut body)?),
        _ => return Err("unsupported PostgreSQL startup protocol version"),
    };
    body.finish()?;
    Ok(message)
}

fn read_startup_parameters(body: &mut Decoder<'_>) -> DecodeResult<StartupParameters> {
    let mut parameters = StartupParameters::default();
    loop {
        let name = body.string()?;
        if name.is_empty() {
            break;
        }
        let value = body.string()?;
        let slot = match name {
            "user" => &mut parameters.user,
            "database" => &mut parameters.database,
            "application_name" => &mut parameters.application_name,
            "client_encoding" => &mut parameters.client_encoding,
            "options" => &mut parameters.options,
            _ => return Err("unsupported PostgreSQL startup parameter"),
        };
        if slot.replace(value.to_owned()).is_some() {
            return Err("repeated PostgreSQL startup parameter");
        }
    }
    Ok(parameters)
}

pub(super) enum FrontendMessage<'a> {
    Query(&'a str),
    Parse {
        name: &'a str,
        sql: &'a str,
        oids: Vec<u32>,
    },
    Bind(Bind<'a>),
    Describe(Target, &'a str),
    Close(Target, &'a str),
    Execute {
        portal: &'a str,
        max_rows: usize,
    },
    Copy,
    Flush,
    Sync,
    Terminate,
}

pub(super) struct Bind<'a> {
    pub portal: &'a str,
    pub statement: &'a str,
    pub parameter_formats: Vec<Format>,
    pub parameters: Vec<Option<&'a [u8]>>,
    pub result_formats: Vec<Format>,
}

#[derive(Clone, Copy)]
pub(super) enum Target {
    Statement,
    Portal,
}

pub(super) fn decode_message(kind: u8, payload: &[u8]) -> DecodeResult<FrontendMessage<'_>> {
    let mut body = Decoder::new(payload);
    let command = match kind {
        b'Q' | b'P' | b'B' | b'C' | b'D' | b'E' => decode_structured(kind, &mut body)?,
        b'H' | b'S' | b'X' => decode_simple(kind)?,
        b'd' | b'c' | b'f' => decode_copy(kind, &mut body, payload.len())?,
        _ => return Err("unknown PostgreSQL frontend message"),
    };
    body.finish()?;
    Ok(command)
}

fn decode_structured<'a>(kind: u8, body: &mut Decoder<'a>) -> DecodeResult<FrontendMessage<'a>> {
    match kind {
        b'Q' => Ok(FrontendMessage::Query(body.string()?)),
        b'P' => decode_parse(body),
        b'B' => decode_bind(body),
        b'C' | b'D' => decode_close_or_describe(kind, body),
        _ => decode_execute(body),
    }
}

fn decode_simple(kind: u8) -> DecodeResult<FrontendMessage<'static>> {
    Ok(match kind {
        b'H' => FrontendMessage::Flush,
        b'S' => FrontendMessage::Sync,
        _ => FrontendMessage::Terminate,
    })
}

fn decode_copy<'a>(
    kind: u8,
    body: &mut Decoder<'a>,
    payload_len: usize,
) -> DecodeResult<FrontendMessage<'a>> {
    match kind {
        b'd' => {
            body.take(payload_len)?;
        }
        b'f' => {
            body.string()?;
        }
        _ => {}
    }
    Ok(FrontendMessage::Copy)
}

fn decode_parse<'a>(body: &mut Decoder<'a>) -> DecodeResult<FrontendMessage<'a>> {
    let name = body.string()?;
    let sql = body.string()?;
    let count = usize::from(body.u16()?);
    let oids = body
        .take(count * 4)?
        .as_chunks::<4>()
        .0
        .iter()
        .map(|oid| u32::from_be_bytes(*oid))
        .collect();
    Ok(FrontendMessage::Parse { name, sql, oids })
}

fn decode_bind<'a>(body: &mut Decoder<'a>) -> DecodeResult<FrontendMessage<'a>> {
    let portal = body.string()?;
    let statement = body.string()?;
    let parameter_formats = body.formats()?;
    let count = usize::from(body.u16()?);
    if parameter_formats.len() > 1 && parameter_formats.len() != count {
        return Err("Bind parameter format count does not match parameter count");
    }
    if count > body.remaining.len() / 4 {
        return Err("truncated Bind parameter lengths");
    }
    let mut parameters = Vec::with_capacity(count);
    for _ in 0..count {
        parameters.push(match body.i32()? {
            -1 => None,
            length if length >= 0 => Some(body.take(length as usize)?),
            _ => return Err("invalid Bind parameter length"),
        });
    }
    let result_formats = body.formats()?;
    Ok(FrontendMessage::Bind(Bind {
        portal,
        statement,
        parameter_formats,
        parameters,
        result_formats,
    }))
}

fn decode_close_or_describe<'a>(
    kind: u8,
    body: &mut Decoder<'a>,
) -> DecodeResult<FrontendMessage<'a>> {
    let target = match body.take(1)?[0] {
        b'S' => Target::Statement,
        b'P' => Target::Portal,
        _ => return Err("invalid statement or portal target"),
    };
    let name = body.string()?;
    if kind == b'C' {
        Ok(FrontendMessage::Close(target, name))
    } else {
        Ok(FrontendMessage::Describe(target, name))
    }
}

fn decode_execute<'a>(body: &mut Decoder<'a>) -> DecodeResult<FrontendMessage<'a>> {
    let portal = body.string()?;
    let max_rows = usize::try_from(body.i32()?).map_err(|_| "negative Execute row limit")?;
    Ok(FrontendMessage::Execute { portal, max_rows })
}

struct Decoder<'a> {
    remaining: &'a [u8],
}

impl<'a> Decoder<'a> {
    fn new(payload: &'a [u8]) -> Self {
        Self { remaining: payload }
    }

    fn take(&mut self, count: usize) -> DecodeResult<&'a [u8]> {
        let (value, remaining) = self
            .remaining
            .split_at_checked(count)
            .ok_or("truncated message body")?;
        self.remaining = remaining;
        Ok(value)
    }

    fn string(&mut self) -> DecodeResult<&'a str> {
        let end = self
            .remaining
            .iter()
            .position(|&byte| byte == 0)
            .ok_or("unterminated message string")?;
        let value = self.take(end + 1)?;
        std::str::from_utf8(&value[..end]).map_err(|_| "message string must be UTF-8")
    }

    fn u16(&mut self) -> DecodeResult<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> DecodeResult<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn i32(&mut self) -> DecodeResult<i32> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn formats(&mut self) -> DecodeResult<Vec<Format>> {
        let count = usize::from(self.u16()?);
        self.take(count * 2)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|code| match code {
                [0, 0] => Ok(Format::Text),
                [0, 1] => Ok(Format::Binary),
                _ => Err("unknown PostgreSQL format code"),
            })
            .collect()
    }

    fn finish(self) -> DecodeResult<()> {
        if self.remaining.is_empty() {
            Ok(())
        } else {
            Err("unexpected bytes at end of message body")
        }
    }
}

#[cfg(test)]
#[path = "codec_tests_ut.rs"]
mod tests;
