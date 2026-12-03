//! Start-up and graceful shutdown as a service manager drives them.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use goatgan_server::config::Config;
use goatgan_server::host::{self, Supervisor};
use tokio_util::sync::CancellationToken;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<String>>,
    addr: Mutex<Option<String>>,
}

impl Supervisor for Recorder {
    fn ready(&self, addr: &str) {
        *self.addr.lock().unwrap() = Some(addr.to_string());
        self.events.lock().unwrap().push("ready".into());
    }
    fn stopping(&self) {
        self.events.lock().unwrap().push("stopping".into());
    }
}

fn config(dir: &std::path::Path, shutdown: &str) -> Config {
    let yaml = format!(
        "server: {{ listen: \"127.0.0.1:0\", shutdownTimeout: {shutdown} }}\n\
         data: {{ dir: '{}' }}\n\
         network: {{ mode: offline }}\n\
         repositories:\n  - {{ name: files, format: raw, kind: hosted }}\n",
        dir.display()
    );
    serde_yaml::from_str(&yaml).unwrap()
}

async fn wait_ready(rec: &Recorder) -> String {
    for _ in 0..200 {
        if let Some(a) = rec.addr.lock().unwrap().clone() {
            return a;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("server did not become ready");
}

/// Starts a PUT whose body is sent in two halves, with a pause in between.
fn slow_upload(
    addr: &str,
    password: &str,
) -> (
    tokio::sync::mpsc::Sender<&'static str>,
    tokio::task::JoinHandle<reqwest::Result<reqwest::StatusCode>>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel::<&'static str>(1);
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|chunk| (Ok::<_, std::io::Error>(chunk), rx))
    });
    let url = format!("http://{addr}/repository/files/big.bin");
    let password = password.to_string();
    let task = tokio::spawn(async move {
        let resp = reqwest::Client::new()
            .put(url)
            .basic_auth("admin", Some(password))
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await?;
        Ok(resp.status())
    });
    (tx, task)
}

#[tokio::test]
async fn stop_waits_for_in_flight_upload() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path(), "10s");
    {
        // The administrator these tests sign in as.
        let seed = goatgan_server::build(&cfg).await.unwrap();
        if seed.db.count_users().await.unwrap() == 0 {
            goatgan_server::account::setup::create_admin(&seed, "admin", ADMIN_PASSWORD)
                .await
                .unwrap();
        }
        seed.db.close().await;
    }
    let rec = Arc::new(Recorder::default());
    let token = CancellationToken::new();
    let server = {
        let (rec, token) = (rec.clone(), token.clone());
        tokio::spawn(async move { host::serve(&cfg, token, rec.as_ref()).await })
    };
    let addr = wait_ready(&rec).await;
    let password = ADMIN_PASSWORD.to_string();

    let (tx, upload) = slow_upload(&addr, password.trim());
    tx.send("first half, ").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    token.cancel(); // the service manager asks us to stop
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!server.is_finished(), "must wait for the upload");
    // New connections are refused while draining.
    assert!(reqwest::get(format!("http://{addr}/health")).await.is_err());

    tx.send("second half").await.unwrap();
    drop(tx);
    assert_eq!(upload.await.unwrap().unwrap(), reqwest::StatusCode::CREATED);
    server.await.unwrap().unwrap();
    assert_eq!(*rec.events.lock().unwrap(), ["ready", "stopping"]);

    // The upload was committed: a fresh start serves it.
    let cfg = config(dir.path(), "10s");
    let svc = goatgan_server::build(&cfg).await.unwrap();
    let repo = svc.repo("files").unwrap();
    let body = svc
        .get(&repo, "big.bin")
        .await
        .unwrap()
        .into_bytes()
        .await
        .unwrap();
    assert_eq!(body, b"first half, second half");
}

#[tokio::test]
async fn drain_gives_up_after_the_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path(), "500ms");
    {
        // The administrator these tests sign in as.
        let seed = goatgan_server::build(&cfg).await.unwrap();
        if seed.db.count_users().await.unwrap() == 0 {
            goatgan_server::account::setup::create_admin(&seed, "admin", ADMIN_PASSWORD)
                .await
                .unwrap();
        }
        seed.db.close().await;
    }
    let rec = Arc::new(Recorder::default());
    let token = CancellationToken::new();
    let server = {
        let (rec, token) = (rec.clone(), token.clone());
        tokio::spawn(async move { host::serve(&cfg, token, rec.as_ref()).await })
    };
    let addr = wait_ready(&rec).await;
    let password = ADMIN_PASSWORD.to_string();
    let (tx, upload) = slow_upload(&addr, password.trim());
    tx.send("never finished").await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let started = std::time::Instant::now();
    token.cancel();
    server.await.unwrap().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "took {:?}",
        started.elapsed()
    );
    drop(tx);
    let _ = upload.await; // the client sees the connection closed

    // Nothing half-written was recorded.
    let svc = goatgan_server::build(&config(dir.path(), "1s"))
        .await
        .unwrap();
    let repo = svc.repo("files").unwrap();
    assert!(svc.get(&repo, "big.bin").await.is_err());
}

#[tokio::test]
async fn port_in_use_fails_before_ready() {
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path(), "1s");
    cfg.server.listen = busy.local_addr().unwrap().to_string();
    let rec = Recorder::default();
    let err = host::serve(&cfg, CancellationToken::new(), &rec)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("cannot listen"), "{err}");
    assert!(
        rec.events.lock().unwrap().is_empty(),
        "must not report ready"
    );
}

/// Cancels the token as soon as the server is up, like a `systemctl stop`
/// that arrives right after start (seen when a package upgrade restarts and a
/// removal stops the service within a second).
struct StopAtReady(CancellationToken);

impl Supervisor for StopAtReady {
    fn ready(&self, _addr: &str) {
        self.0.cancel();
        // Give the server task (on another worker) time to finish its graceful
        // shutdown, so both the token and the server are done when serve() looks.
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_right_after_start_is_a_clean_exit() {
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), "5s");
        let token = CancellationToken::new();
        let sup = StopAtReady(token.clone());
        let res = host::serve(&cfg, token, &sup).await;
        assert!(res.is_ok(), "{res:?}");
    }
}
