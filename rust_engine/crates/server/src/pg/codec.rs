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
        V3 => {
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
            StartupMessage::Connect(parameters)
        }
        _ => return Err("unsupported PostgreSQL startup protocol version"),
    };
    body.finish()?;
    Ok(message)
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
        b'Q' => FrontendMessage::Query(body.string()?),
        b'P' => {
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
            FrontendMessage::Parse { name, sql, oids }
        }
        b'B' => {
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
            FrontendMessage::Bind(Bind {
                portal,
                statement,
                parameter_formats,
                parameters,
                result_formats,
            })
        }
        b'C' | b'D' => {
            let target = match body.take(1)?[0] {
                b'S' => Target::Statement,
                b'P' => Target::Portal,
                _ => return Err("invalid statement or portal target"),
            };
            let name = body.string()?;
            if kind == b'C' {
                FrontendMessage::Close(target, name)
            } else {
                FrontendMessage::Describe(target, name)
            }
        }
        b'E' => {
            let portal = body.string()?;
            let max_rows =
                usize::try_from(body.i32()?).map_err(|_| "negative Execute row limit")?;
            FrontendMessage::Execute { portal, max_rows }
        }
        b'H' => FrontendMessage::Flush,
        b'S' => FrontendMessage::Sync,
        b'X' => FrontendMessage::Terminate,
        b'd' => {
            body.take(payload.len())?;
            FrontendMessage::Copy
        }
        b'c' => FrontendMessage::Copy,
        b'f' => {
            body.string()?;
            FrontendMessage::Copy
        }
        _ => return Err("unknown PostgreSQL frontend message"),
    };
    body.finish()?;
    Ok(command)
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
mod tests {
    use super::*;

    #[test]
    fn validates_startup_and_encryption_packets() {
        let mut startup = V3.to_be_bytes().to_vec();
        startup.extend_from_slice(b"user\0postgres\0database\0example\0\0");
        let Ok(StartupMessage::Connect(parameters)) = decode_startup(&startup) else {
            panic!("expected normal startup packet");
        };
        assert_eq!(parameters.user.as_deref(), Some("postgres"));
        assert_eq!(parameters.database.as_deref(), Some("example"));
        for length in 0..startup.len() {
            assert!(
                decode_startup(&startup[..length]).is_err(),
                "prefix {length}"
            );
        }
        assert!(matches!(
            decode_startup(&SSL_REQUEST.to_be_bytes()),
            Ok(StartupMessage::RefuseEncryption)
        ));
        assert!(matches!(
            decode_startup(&GSS_REQUEST.to_be_bytes()),
            Ok(StartupMessage::RefuseEncryption)
        ));
        let mut cancel = CANCEL_REQUEST.to_be_bytes().to_vec();
        cancel.extend_from_slice(&23_i32.to_be_bytes());
        cancel.extend_from_slice(&(-42_i32).to_be_bytes());
        assert!(matches!(
            decode_startup(&cancel),
            Ok(StartupMessage::Cancel {
                pid: 23,
                secret: -42
            })
        ));
        assert!(decode_startup(&cancel[..11]).is_err());
        cancel.push(0);
        assert!(decode_startup(&cancel).is_err());
    }

    #[test]
    fn validates_complete_frontend_messages() {
        let parse = b"stmt\0SELECT $1\0\0\x01\0\0\0\x17";
        let bind = b"portal\0stmt\0\0\x01\0\x01\0\x01\0\0\0\x04\0\0\0\x2a\0\x01\0\x01";
        let execute = b"portal\0\0\0\0\x01";
        for (kind, body) in [
            (b'P', parse.as_slice()),
            (b'B', bind.as_slice()),
            (b'E', execute.as_slice()),
        ] {
            assert!(decode_message(kind, body).is_ok());
            for length in 0..body.len() {
                assert!(
                    decode_message(kind, &body[..length]).is_err(),
                    "{kind}: prefix {length}"
                );
            }
        }
        assert!(decode_message(b'B', b"\0\0\0\0\0\x01\xff\xff\xff\xff\0\0").is_ok());
        assert!(decode_message(b'B', b"\0\0\0\0\0\x01\xff\xff\xff\xfe\0\0").is_err());
        assert!(decode_message(b'E', b"p\0\xff\xff\xff\xff").is_err());
        assert!(decode_message(b'D', b"Q\0").is_err());
        assert!(decode_message(b'Q', b"\xff\0").is_err());
        assert!(decode_message(b'S', b"\0").is_err());
        assert!(decode_message(b'?', b"").is_err());
    }

    #[tokio::test]
    async fn enforces_frame_limits_and_checks_truncation() {
        for length in [0, 3, (MESSAGE_LIMIT as u32) + 1, u32::MAX] {
            let mut frame = vec![b'Q'];
            frame.extend_from_slice(&length.to_be_bytes());
            assert!(matches!(
                read_message(&mut frame.as_slice()).await,
                Err(ReadError::InvalidLength)
            ));
        }
        let truncated = b"Q\0\0\0\x06\0";
        assert!(
            matches!(read_message(&mut truncated.as_slice()).await, Err(ReadError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof)
        );
    }

    #[test]
    fn encodes_error_fields() {
        let frame = error_frame("ERROR", "08P01", "bad\0frame");
        assert_eq!(frame[0], b'E');
        assert_eq!(&frame[5..], b"SERROR\0VERROR\0C08P01\0Mbad\\0frame\0\0");
    }
}
