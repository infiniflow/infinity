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
