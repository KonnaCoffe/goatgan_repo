//! `server.tls`: HTTPS on the listen address, certificate files read again
//! when they change, a broken pair ignored, and the console's new listen
//! address served with TLS too.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use goatgan_server::config::Config;
use goatgan_server::host::{self, Supervisor};
use tokio_util::sync::CancellationToken;

const ADMIN_PASSWORD: &str = "Admin-password-1";

#[derive(Default)]
struct Ready(Mutex<Option<String>>);

impl Supervisor for Ready {
    fn ready(&self, addr: &str) {
        *self.0.lock().unwrap() = Some(addr.to_string());
    }
}

/// A self-signed certificate for `localhost`; returns its PEM.
fn write_cert(dir: &Path) -> String {
    let c = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let pem = c.cert.pem();
    std::fs::write(dir.join("cert.pem"), &pem).unwrap();
    std::fs::write(dir.join("key.pem"), c.signing_key.serialize_pem()).unwrap();
    pem
}

/// A client that trusts only `pem`.
fn client(pem: &str) -> reqwest::Client {
    reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(pem.as_bytes()).unwrap()])
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

fn port(addr: &str) -> u16 {
    addr.rsplit(':').next().unwrap().parse().unwrap()
}

async fn health(c: &reqwest::Client, port: u16) -> reqwest::Result<String> {
    c.get(format!("https://localhost:{port}/health"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await
}

/// Retries for up to five seconds: the files are checked every second.
async fn until_ok(c: &reqwest::Client, port: u16) {
    for _ in 0..50 {
        if health(c, port).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the server never presented the expected certificate");
}

#[tokio::test]
async fn https_reload_and_rebind() {
    let dir = tempfile::tempdir().unwrap();
    let tls = dir.path().join("tls");
    std::fs::create_dir(&tls).unwrap();
    let first = write_cert(&tls);
    let yaml = format!(
        "server: {{ listen: \"127.0.0.1:0\", tls: {{ cert: '{}', key: '{}', reloadCheck: 1s }} }}\n\
         data: {{ dir: '{}' }}\nnetwork: {{ mode: offline }}\n",
        tls.join("cert.pem").display(),
        tls.join("key.pem").display(),
        dir.path().join("data").display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    {
        let seed = goatgan_server::build(&cfg).await.unwrap();
        goatgan_server::account::setup::create_admin(&seed, "admin", ADMIN_PASSWORD)
            .await
            .unwrap();
        seed.db.close().await;
    }
    let ready = std::sync::Arc::new(Ready::default());
    let stop = CancellationToken::new();
    let server = {
        let (ready, stop, cfg) = (ready.clone(), stop.clone(), cfg.clone());
        tokio::spawn(async move { host::serve(&cfg, stop, ready.as_ref()).await })
    };
    let mut addr = None;
    for _ in 0..200 {
        addr = ready.0.lock().unwrap().clone();
        if addr.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let p = port(&addr.expect("server ready"));

    let c1 = client(&first);
    assert_eq!(health(&c1, p).await.unwrap(), "ok");
    // Plain HTTP gets no answer on a TLS port.
    let plain = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    assert!(plain
        .get(format!("http://127.0.0.1:{p}/health"))
        .send()
        .await
        .is_err());
    // goatgan healthcheck asks over HTTPS without checking the name.
    let mut local = cfg.clone();
    local.server.listen = format!("127.0.0.1:{p}");
    host::healthcheck(&local, None).await.unwrap();

    // New files: the server switches to them.
    tokio::time::sleep(Duration::from_millis(1100)).await; // a different modification time
    let second = write_cert(&tls);
    let c2 = client(&second);
    until_ok(&client(&second), p).await;
    // A new client (no session to resume) that trusts only the old one fails.
    assert!(
        health(&client(&first), p).await.is_err(),
        "the old certificate is gone"
    );

    // Broken files: the current certificate stays.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    std::fs::write(tls.join("key.pem"), "not a key").unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(health(&client(&second), p).await.unwrap(), "ok");

    // The console moves the server: the new address is HTTPS too.
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let new_port = free.local_addr().unwrap().port();
    drop(free);
    let r = c2
        .put(format!("https://localhost:{p}/api/admin/server/endpoint"))
        .basic_auth("admin", Some(ADMIN_PASSWORD))
        .header("content-type", "application/json")
        .body(serde_json::json!({ "listen": format!("127.0.0.1:{new_port}") }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    let body: serde_json::Value = serde_json::from_slice(&r.bytes().await.unwrap()).unwrap();
    assert!(
        body["baseUrl"].as_str().unwrap().starts_with("https://"),
        "{body}"
    );
    assert_eq!(health(&c2, new_port).await.unwrap(), "ok");

    stop.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_bad_pair_stops_the_start() {
    let dir = tempfile::tempdir().unwrap();
    write_cert(dir.path());
    let other = tempfile::tempdir().unwrap();
    write_cert(other.path());
    let yaml = format!(
        "server: {{ listen: \"127.0.0.1:0\", tls: {{ cert: '{}', key: '{}' }} }}\n\
         data: {{ dir: '{}' }}\nnetwork: {{ mode: offline }}\n",
        dir.path().join("cert.pem").display(),
        other.path().join("key.pem").display(),
        dir.path().join("data").display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let err = host::serve(&cfg, CancellationToken::new(), &Ready::default())
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("does not belong to the certificate"),
        "{err:#}"
    );
}
