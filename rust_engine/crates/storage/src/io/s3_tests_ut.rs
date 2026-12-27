use super::*;

fn cfg() -> S3Config {
    S3Config {
        endpoint: "127.0.0.1:9005".into(),
        bucket: "infinity".into(),
        access_key: "minioadmin".into(),
        secret_key: "minioadmin".into(),
        https: false,
    }
}

#[test]
fn amz_dates_are_utc() {
    // 2024-01-02T03:04:05Z
    let (date_time, date) = amz_dates(1_704_164_645);
    assert_eq!(date, "20240102");
    assert_eq!(date_time, "20240102T030405Z");
}

#[test]
fn signature_matches_aws_example_shape() {
    // Deterministic inputs: the signature must be stable for the same time.
    let req = sign_request(&cfg(), "GET", "a/b.txt", &[], b"", 1_704_164_645);
    assert_eq!(req.method, "GET");
    assert_eq!(req.target, "/infinity/a/b.txt");
    let auth = req
        .headers
        .iter()
        .find(|(k, _)| k == "Authorization")
        .map(|(_, v)| v.clone())
        .unwrap();
    assert!(auth.starts_with(
        "AWS4-HMAC-SHA256 Credential=minioadmin/20240102/us-east-1/s3/aws4_request, \
             SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
    ));
    assert_eq!(auth.len(), auth.trim().len());
    // A different body must change the signature.
    let other = sign_request(&cfg(), "PUT", "a/b.txt", &[], b"hello", 1_704_164_645);
    assert_ne!(
        auth,
        other
            .headers
            .iter()
            .find(|(k, _)| k == "Authorization")
            .unwrap()
            .1
    );
}

/// MinIO endpoint/bucket from the environment; `None` skips the test
/// without touching the network, like `upload_meta_to_s3_ut`.
fn env_config() -> Option<S3Config> {
    let endpoint = std::env::var("INFINITY_MINIO_ENDPOINT").unwrap_or_default();
    let bucket = std::env::var("INFINITY_MINIO_BUCKET").unwrap_or_default();
    if endpoint.is_empty() || bucket.is_empty() {
        eprintln!(
            "skipping minio test: set INFINITY_MINIO_ENDPOINT and \
                 INFINITY_MINIO_BUCKET (optional: INFINITY_MINIO_ACCESS_KEY, \
                 INFINITY_MINIO_SECRET_KEY, INFINITY_MINIO_HTTPS=1) and run with --ignored"
        );
        return None;
    }
    Some(S3Config {
        endpoint,
        bucket,
        access_key: std::env::var("INFINITY_MINIO_ACCESS_KEY")
            .unwrap_or_else(|_| "minioadmin".to_string()),
        secret_key: std::env::var("INFINITY_MINIO_SECRET_KEY")
            .unwrap_or_else(|_| "minioadmin".to_string()),
        https: std::env::var("INFINITY_MINIO_HTTPS").ok().as_deref() == Some("1"),
    })
}

fn object_key(name: &str) -> String {
    format!("unit_test/{name}-{}", std::process::id())
}

/// C++: `s3_client_minio_ut.cpp:36` (`S3ClientMinioTest.test1`). The
/// reference body is commented out; this pins the same initialisation and
/// a real put/get/delete round trip when MinIO is configured.
#[test]
#[ignore = "external: C++ S3ClientMinioTest needs MinIO, set INFINITY_MINIO_*"]
fn minio_client_roundtrip() {
    let Some(config) = env_config() else {
        return;
    };
    let client = S3Client::new(config);
    client.ensure_bucket().unwrap();
    let key = object_key("client");
    client.put_object(&key, b"minio-client").unwrap();
    assert_eq!(
        client.get_object(&key).unwrap().as_deref(),
        Some(&b"minio-client"[..])
    );
    client.delete_object(&key).unwrap();
    assert!(client.get_object(&key).unwrap().is_none());
}

/// C++: `virtual_store_ut.cpp:283` (`VirtualStoreTest.minio_upload`).
#[test]
#[ignore = "external: C++ VirtualStoreTest.minio_upload needs MinIO, set INFINITY_MINIO_*"]
fn minio_upload_object() {
    let Some(config) = env_config() else {
        return;
    };
    let client = S3Client::new(config);
    client.ensure_bucket().unwrap();
    let key = object_key("upload");
    let payload: Vec<u8> = (1..=10u8).collect();
    client.put_object(&key, &payload).unwrap();
    assert_eq!(
        client.get_object(&key).unwrap().as_deref(),
        Some(payload.as_slice())
    );
    client.delete_object(&key).unwrap();
    assert!(client.get_object(&key).unwrap().is_none());
}

/// C++: `virtual_store_ut.cpp:320` (`VirtualStoreTest.minio_download`).
#[test]
#[ignore = "external: C++ VirtualStoreTest.minio_download needs MinIO, set INFINITY_MINIO_*"]
fn minio_download_object() {
    let Some(config) = env_config() else {
        return;
    };
    let client = S3Client::new(config);
    client.ensure_bucket().unwrap();
    let key = object_key("download");
    let payload: Vec<u8> = (1..=10u8).collect();
    client.put_object(&key, &payload).unwrap();
    // The reference deletes the local copy, then downloads it back.
    let downloaded = client.get_object(&key).unwrap().expect("uploaded object");
    assert_eq!(downloaded, payload);
    client.delete_object(&key).unwrap();
    assert!(client.get_object(&key).unwrap().is_none());
}
