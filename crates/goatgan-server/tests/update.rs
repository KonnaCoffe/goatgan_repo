//! Self-update (docs/architecture.md, 14): packages are checked before use,
//! the console's upload takes only good ones from administrators signed in
//! with a password, and an archive install is replaced and put back.

use std::io::Write;
use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use goatgan_server::config::Config;
use goatgan_server::update::{self, package, platform, Manifest};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const ADMIN_PASSWORD: &str = "Admin-password-1";

fn key() -> SigningKey {
    SigningKey::from_bytes(&[42u8; 32])
}

fn public_pem(k: &SigningKey) -> String {
    let mut der = vec![
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    der.extend_from_slice(k.verifying_key().as_bytes());
    format!(
        "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
        base64::engine::general_purpose::STANDARD.encode(der)
    )
}

/// Lets the server (a debug build) trust the test key.
fn trust_test_key() {
    std::env::set_var("GOATGAN_UPDATE_TEST_KEYS", public_pem(&key()));
}

fn manifest(version: &str) -> Manifest {
    let (os, arch) = platform();
    Manifest {
        version: version.into(),
        os: os.into(),
        arch: arch.into(),
        min_from: None,
        migrations: vec!["0001_init.sql".into(), "0099_future.sql".into()],
        notes: "test release".into(),
    }
}

/// The archive release of `version` holding `binary` as goatgan(.exe).
fn release_archive(version: &str, binary: &[u8]) -> (String, Vec<u8>) {
    let (os, arch) = platform();
    let dir = format!("goatgan-{version}-{os}-{arch}");
    if cfg!(windows) {
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut z = zip::ZipWriter::new(&mut buf);
        z.start_file(
            format!("{dir}/goatgan.exe"),
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        z.write_all(binary).unwrap();
        z.finish().unwrap();
        (format!("{dir}.zip"), buf.into_inner())
    } else {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut t = tar::Builder::new(&mut gz);
            let mut h = tar::Header::new_gnu();
            h.set_size(binary.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            t.append_data(&mut h, format!("{dir}/goatgan"), binary)
                .unwrap();
            t.finish().unwrap();
        }
        (format!("{dir}.tar.gz"), gz.finish().unwrap())
    }
}

fn write_package(out: &Path, m: &Manifest, files: &[(&str, &[u8])], signer: &SigningKey) {
    package::build(out, m, files, |b| signer.sign(b).to_bytes().to_vec()).unwrap();
}

fn good_package(dir: &Path, version: &str) -> std::path::PathBuf {
    let (name, bytes) = release_archive(version, b"binary");
    let out = dir.join(update::package_name(version));
    write_package(&out, &manifest(version), &[(&name, &bytes)], &key());
    out
}

#[test]
fn opening_checks_signature_checksums_and_platform() {
    let dir = tempfile::tempdir().unwrap();
    let keys = update::parse_keys(&public_pem(&key())).unwrap();

    let good = good_package(dir.path(), "99.0.0");
    let pkg = package::open(&good, &dir.path().join("ok"), &keys).unwrap();
    assert_eq!(pkg.manifest.version, "99.0.0");
    assert!(pkg.file_for(update::InstallKind::Archive).is_ok());
    assert!(pkg.file_for(update::InstallKind::Msi).is_err());

    let other = SigningKey::from_bytes(&[1u8; 32]);
    let (name, bytes) = release_archive("99.0.0", b"binary");
    let forged = dir.path().join("forged.update");
    write_package(&forged, &manifest("99.0.0"), &[(&name, &bytes)], &other);
    let err = package::open(&forged, &dir.path().join("forged"), &keys).unwrap_err();
    assert!(
        matches!(
            err,
            package::OpenError::Refused(package::Refused::Signature(_))
        ),
        "{err}"
    );
    assert!(
        !dir.path().join("forged").exists(),
        "a refused package leaves nothing"
    );

    let mut m = manifest("99.0.0");
    m.os = "plan9".into();
    let foreign = dir.path().join("foreign.update");
    write_package(&foreign, &m, &[(&name, &bytes)], &key());
    let err = package::open(&foreign, &dir.path().join("foreign"), &keys).unwrap_err();
    assert!(
        matches!(
            err,
            package::OpenError::Refused(package::Refused::WrongPlatform { .. })
        ),
        "{err}"
    );

    // A file swapped after signing.
    let unpacked = dir.path().join("swap");
    std::fs::create_dir(&unpacked).unwrap();
    let mut t = tar::Archive::new(std::fs::File::open(&good).unwrap());
    t.unpack(&unpacked).unwrap();
    std::fs::write(unpacked.join(&name), b"evil").unwrap();
    let swapped = dir.path().join("swapped.update");
    let mut b = tar::Builder::new(std::fs::File::create(&swapped).unwrap());
    for f in [
        "manifest.json",
        "SHA256SUMS",
        "SHA256SUMS.sig",
        name.as_str(),
    ] {
        b.append_path_with_name(unpacked.join(f), f).unwrap();
    }
    b.finish().unwrap();
    drop(b);
    let err = package::open(&swapped, &dir.path().join("swapped"), &keys).unwrap_err();
    assert!(
        matches!(
            err,
            package::OpenError::Refused(package::Refused::Checksum(_))
        ),
        "{err}"
    );

    // The staged copy is checked again before use.
    std::fs::write(dir.path().join("ok").join(&name), b"changed").unwrap();
    assert!(package::Package::reopen(&dir.path().join("ok"), &keys).is_err());
}

struct Env {
    app: axum::Router,
    dir: tempfile::TempDir,
}

async fn setup(remote: bool) -> Env {
    trust_test_key();
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "data: {{ dir: '{}' }}\nnetwork: {{ mode: offline }}\nupdate: {{ remote: {remote} }}\n",
        dir.path().join("data").display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc, &cfg));
    Env { app, dir }
}

fn admin() -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    format!("Basic {}", b64.encode(format!("admin:{ADMIN_PASSWORD}")))
}

impl Env {
    async fn send(
        &self,
        method: &str,
        uri: &str,
        auth: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", auth)
            .header("content-type", "application/octet-stream")
            .body(Body::from(body))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let v = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, v)
    }

    async fn upload(&self, auth: &str, file: &Path) -> (StatusCode, Value) {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        self.send(
            "PUT",
            &format!("/api/admin/update/packages/{name}"),
            auth,
            std::fs::read(file).unwrap(),
        )
        .await
    }
}

#[tokio::test]
async fn upload_is_off_unless_remote_update_is_on() {
    let e = setup(false).await;
    let pkg = good_package(e.dir.path(), "99.0.0");
    let (s, v) = e.upload(&admin(), &pkg).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    let (s, v) = e.send("GET", "/api/admin/update", &admin(), vec![]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["remote"], json!(false));
    assert_eq!(v["current"], json!(env!("CARGO_PKG_VERSION")));
}

#[tokio::test]
async fn uploads_are_checked_and_staged() {
    let e = setup(true).await;
    let (s, v) = e
        .send(
            "POST",
            "/api/admin/users/admin/tokens",
            &admin(),
            json!({ "name": "t", "scopes": ["admin"] })
                .to_string()
                .into_bytes(),
        )
        .await;
    assert!(s.is_success(), "{v}");
    let token = format!("Bearer {}", v["token"].as_str().unwrap());
    let pkg = good_package(e.dir.path(), "99.0.0");
    let (s, _) = e.upload(&token, &pkg).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "tokens cannot install");

    let (s, v) = e.upload(&admin(), &pkg).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["version"], json!("99.0.0"));
    assert_eq!(v["newMigrations"], json!(["0099_future.sql"]));
    assert!(v["file"].as_str().unwrap().starts_with("goatgan-99.0.0-"));

    let old = good_package(e.dir.path(), "0.0.1");
    let (s, v) = e.upload(&admin(), &old).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(v["error"].as_str().unwrap().starts_with("not_newer"), "{v}");

    std::fs::write(e.dir.path().join("junk.update"), b"not a tar").unwrap();
    let (s, v) = e.upload(&admin(), &e.dir.path().join("junk.update")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        v["error"].as_str().unwrap().starts_with("bad_package"),
        "{v}"
    );

    let (_, st) = e.send("GET", "/api/admin/update", &admin(), vec![]).await;
    assert_eq!(
        st["staged"]["version"],
        json!("99.0.0"),
        "a refused upload keeps the staged one"
    );

    let (s, v) = e
        .send(
            "POST",
            "/api/admin/update/apply",
            &admin(),
            json!({ "version": "99.0.0", "password": "wrong" })
                .to_string()
                .into_bytes(),
        )
        .await;
    assert!(
        s == StatusCode::SERVICE_UNAVAILABLE || s == StatusCode::FORBIDDEN,
        "{s} {v}"
    );

    let (s, v) = e
        .send("DELETE", "/api/admin/update/apply", &admin(), vec![])
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["staged"], Value::Null);
}

/// An archive install without a service: the binary is replaced after the
/// new one reports its version, the database is copied, and rollback puts
/// both back.
#[cfg(unix)]
#[tokio::test]
async fn archive_install_is_replaced_and_rolled_back() {
    use goatgan_server::host::update::{apply, rollback, Target};
    use std::os::unix::fs::PermissionsExt;

    trust_test_key();
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let exe = bin_dir.join("goatgan");
    std::fs::write(&exe, "#!/bin/sh\necho goatgan 0.0.1\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

    let new_bin = "#!/bin/sh\necho goatgan 99.0.0\n";
    let (name, bytes) = release_archive("99.0.0", new_bin.as_bytes());
    let file = dir.path().join("p.update");
    write_package(&file, &manifest("99.0.0"), &[(&name, &bytes)], &key());
    let keys = update::release_keys().unwrap();
    let pkg = package::open(&file, &dir.path().join("pkg"), &keys).unwrap();

    let yaml = format!("data: {{ dir: '{}' }}\n", data.display());
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let db = cfg.open_database().await.unwrap();
    db.close().await;
    let old_db = std::fs::read(data.join("goatgan.db")).unwrap();
    let target = Target {
        exe: exe.clone(),
        kind: update::InstallKind::Archive,
        service: false,
    };
    let o = apply(&cfg, &target, &pkg, "cli", false).await.unwrap();
    assert!(o.ok, "{o:?}");
    assert_eq!(std::fs::read_to_string(&exe).unwrap(), new_bin);
    assert!(bin_dir.join("goatgan.old").exists());

    std::fs::write(data.join("goatgan.db"), b"migrated database").unwrap();
    let b = rollback(&cfg, &target).await.unwrap();
    assert_eq!(b.to, "99.0.0");
    assert!(std::fs::read_to_string(&exe).unwrap().contains("0.0.1"));
    assert_eq!(std::fs::read(data.join("goatgan.db")).unwrap(), old_db);

    // A binary that does not report the package's version is never installed.
    let (name, bytes) = release_archive("99.0.1", b"#!/bin/sh\necho goatgan 1.0.0\n");
    let bad = dir.path().join("bad.update");
    write_package(&bad, &manifest("99.0.1"), &[(&name, &bytes)], &key());
    let pkg = package::open(&bad, &dir.path().join("pkg2"), &keys).unwrap();
    assert!(apply(&cfg, &target, &pkg, "cli", false).await.is_err());
    assert!(std::fs::read_to_string(&exe).unwrap().contains("0.0.1"));
}
