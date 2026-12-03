//! Runs against a real S3-compatible server when `GOATGAN_TEST_S3_ENDPOINT` is
//! set (the bucket must exist); otherwise it passes without doing anything.
//!
//! ```text
//! podman run -d --name goatgan-minio -p 9000:9000 minio/minio server /data
//! mc mb local/goatgan-test
//! GOATGAN_TEST_S3_ENDPOINT=http://127.0.0.1:9000 GOATGAN_TEST_S3_ACCESS_KEY=minioadmin \
//!   GOATGAN_TEST_S3_SECRET_KEY=minioadmin cargo test -p goatgan-storage --test s3_live
//! ```

use goatgan_storage::{sha256_hex, BlobStore, Error, S3Config, S3Store};
use tokio::io::AsyncReadExt;

fn config() -> Option<S3Config> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let endpoint = env("GOATGAN_TEST_S3_ENDPOINT")?;
    let run = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    Some(S3Config {
        endpoint,
        bucket: env("GOATGAN_TEST_S3_BUCKET").unwrap_or_else(|| "goatgan-test".into()),
        region: env("GOATGAN_TEST_S3_REGION").unwrap_or_else(|| "us-east-1".into()),
        prefix: format!("storage-test/{run}"),
        path_style: Some(true),
        access_key_id: env("GOATGAN_TEST_S3_ACCESS_KEY").unwrap_or_default(),
        secret_access_key: env("GOATGAN_TEST_S3_SECRET_KEY").unwrap_or_default(),
        session_token: String::new(),
    })
}

async fn read_all(s: &S3Store, id: &str) -> Vec<u8> {
    let mut out = Vec::new();
    s.open(id)
        .await
        .unwrap()
        .read_to_end(&mut out)
        .await
        .unwrap();
    out
}

#[tokio::test]
async fn round_trip_multipart_and_delete() {
    let Some(cfg) = config() else {
        eprintln!("GOATGAN_TEST_S3_ENDPOINT not set: skipped");
        return;
    };
    let s = S3Store::new(&cfg).unwrap();

    let small = s.put_bytes(b"hello s3").await.unwrap();
    assert!(s.exists(&small).await.unwrap());
    assert_eq!(read_all(&s, &small).await, b"hello s3");

    // Larger than two default parts, not a multiple of the part size.
    let big: Vec<u8> = (0..(40 * 1024 * 1024 + 123u32))
        .map(|i| (i % 253) as u8)
        .collect();
    let id = sha256_hex(&big);
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("spool");
    std::fs::write(&f, &big).unwrap();
    s.put_file(&f, &id).await.unwrap();
    assert!(!f.exists());
    assert!(read_all(&s, &id).await == big);

    // Another prefix is another store.
    let other = S3Store::new(&S3Config {
        prefix: format!("{}-other", cfg.prefix),
        ..cfg.clone()
    })
    .unwrap();
    assert!(!other.exists(&small).await.unwrap());

    for id in [&small, &id] {
        s.delete(id).await.unwrap();
        assert!(!s.exists(id).await.unwrap());
        assert!(matches!(s.open(id).await, Err(Error::NotFound)));
    }
    s.delete(&small).await.unwrap();
}

#[tokio::test]
async fn wrong_credentials_fail() {
    let Some(cfg) = config() else { return };
    let s = S3Store::new(&S3Config {
        secret_access_key: "wrong".into(),
        ..cfg
    })
    .unwrap();
    assert!(matches!(s.put_bytes(b"x").await, Err(Error::Io(_))));
}
