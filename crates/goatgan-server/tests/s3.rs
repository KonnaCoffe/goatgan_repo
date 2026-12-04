//! Maven deploy and download with blobs in a real S3-compatible bucket.
//! Runs only when `GOATGAN_TEST_S3_ENDPOINT` is set; see goatgan-storage's
//! `tests/s3_live.rs` for the other variables and how to start a server.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use goatgan_server::config::{Config, StorageType};
use goatgan_storage::{sha256_hex, BlobStore, S3Store};
use http_body_util::BodyExt;
use tower::ServiceExt;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

const POM: &str = "<project><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0</version></project>";

#[tokio::test]
async fn maven_on_s3() {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let Some(endpoint) = env("GOATGAN_TEST_S3_ENDPOINT") else {
        eprintln!("GOATGAN_TEST_S3_ENDPOINT not set: skipped");
        return;
    };
    let run = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r#"
data: {{ dir: '{data}' }}
network: {{ mode: offline }}
storages:
  default:
    type: s3
    s3:
      endpoint: "{endpoint}"
      bucket: "{bucket}"
      region: "{region}"
      prefix: "server-test/{run}"
      accessKeyId: "{key}"
      secretAccessKey: "{secret}"
repositories:
  - {{ name: releases, format: maven2, kind: hosted }}
  - {{ name: public, format: maven2, kind: group, anonymousRead: true, group: {{ members: [releases] }} }}
"#,
        data = dir.path().display(),
        bucket = env("GOATGAN_TEST_S3_BUCKET").unwrap_or_else(|| "goatgan-test".into()),
        region = env("GOATGAN_TEST_S3_REGION").unwrap_or_else(|| "us-east-1".into()),
        key = env("GOATGAN_TEST_S3_ACCESS_KEY").unwrap_or_default(),
        secret = env("GOATGAN_TEST_S3_SECRET_KEY").unwrap_or_default(),
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    assert_eq!(cfg.storages["default"].kind, StorageType::S3);
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let password = ADMIN_PASSWORD.to_string();
    let admin = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("admin:{}", password.trim()))
    );
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc.clone(), &cfg));
    let call = |method: &str, uri: &str, body: Vec<u8>| {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", &admin)
            .body(Body::from(body))
            .unwrap();
        let app = app.clone();
        async move {
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            (status, resp.into_body().collect().await.unwrap().to_bytes())
        }
    };

    let base = "/repository/releases/com/acme/lib/1.0/lib-1.0";
    assert_eq!(
        call("PUT", &format!("{base}.pom"), POM.into()).await.0,
        StatusCode::CREATED
    );
    // Big enough for a multipart upload.
    let jar: Vec<u8> = (0..(20 * 1024 * 1024 + 7u32))
        .map(|i| (i % 241) as u8)
        .collect();
    assert_eq!(
        call("PUT", &format!("{base}.jar"), jar.clone()).await.0,
        StatusCode::CREATED
    );

    let (s, got) = call(
        "GET",
        "/repository/public/com/acme/lib/1.0/lib-1.0.jar",
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(got[..] == jar[..]);
    // Metadata is regenerated from stored files, so it reads them back from S3.
    let (s, meta) = call(
        "GET",
        "/repository/releases/com/acme/lib/maven-metadata.xml",
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&meta).contains("<version>1.0</version>"));

    let s3 = S3Store::new(&cfg.storages["default"].s3).unwrap();
    assert!(s3.exists(&sha256_hex(&jar)).await.unwrap());
    assert!(!dir.path().join("blobs").exists());
    // Spool files are gone once uploaded.
    assert_eq!(
        std::fs::read_dir(dir.path().join("tmp")).unwrap().count(),
        0
    );

    assert_eq!(
        call("DELETE", &format!("{base}.jar"), vec![]).await.0,
        StatusCode::NO_CONTENT
    );
    assert!(!s3.exists(&sha256_hex(&jar)).await.unwrap());
}
