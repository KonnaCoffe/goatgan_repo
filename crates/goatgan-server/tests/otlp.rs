//! `telemetry.otlp`: request spans (continuing an incoming `traceparent`) and
//! the `/metrics` families arrive at a collector over OTLP/HTTP.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::routing::post;
use goatgan_server::config::Config;
use goatgan_server::host::{self, Supervisor};
use goatgan_server::telemetry::Telemetry;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const ADMIN_PASSWORD: &str = "Admin-password-1";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

#[derive(Default)]
struct Ready(Mutex<Option<String>>);

impl Supervisor for Ready {
    fn ready(&self, addr: &str) {
        *self.0.lock().unwrap() = Some(addr.to_string());
    }
}

/// Bodies the fake collector received, by path.
type Received = Arc<Mutex<Vec<(String, Bytes)>>>;

async fn collector() -> (String, Received) {
    let got: Received = Arc::default();
    let keep = |path: &'static str| {
        move |State(got): State<Received>, body: Bytes| async move {
            got.lock().unwrap().push((path.to_string(), body));
            ""
        }
    };
    let app = axum::Router::new()
        .route("/v1/traces", post(keep("traces")))
        .route("/v1/metrics", post(keep("metrics")))
        .with_state(got.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await });
    (url, got)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn received(got: &Received, path: &str, needle: &[u8]) -> bool {
    got.lock()
        .unwrap()
        .iter()
        .any(|(p, b)| p == path && contains(b, needle))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spans_and_metrics_reach_the_collector() {
    let (endpoint, got) = collector().await;
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "server: {{ listen: \"127.0.0.1:0\" }}\n\
         data: {{ dir: '{}' }}\nnetwork: {{ mode: offline }}\n\
         repositories:\n  - {{ name: files, format: raw, kind: hosted }}\n\
         telemetry:\n  otlp: {{ endpoint: '{endpoint}', interval: 1s, headers: {{ x-test: yes }} }}\n",
        dir.path().display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let telemetry = Telemetry::start(cfg.telemetry.otlp.as_ref()).unwrap();
    tracing_subscriber::registry()
        .with(telemetry.layer())
        .try_init()
        .unwrap();
    {
        let svc = goatgan_server::build(&cfg).await.unwrap();
        goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
            .await
            .unwrap();
        svc.db.close().await;
    }
    let ready = Arc::new(Ready::default());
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
    let base = format!("http://{}", addr.expect("server ready"));
    let c = reqwest::Client::new();
    let r = c
        .get(format!("{base}/health"))
        .header("traceparent", format!("00-{TRACE_ID}-00f067aa0ba902b7-01"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = c
        .put(format!("{base}/repository/files/a.txt"))
        .basic_auth("admin", Some(ADMIN_PASSWORD))
        .body("hello")
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());

    // Metrics go out every second; spans when the batch is flushed.
    for _ in 0..100 {
        if received(&got, "metrics", b"goatgan_request_duration_seconds")
            && received(&got, "metrics", b"goatgan_requests_total")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(received(&got, "metrics", b"goatgan_build_info"));
    assert!(received(&got, "metrics", b"goatgan_requests_total"));
    assert!(received(
        &got,
        "metrics",
        b"goatgan_request_duration_seconds"
    ));

    stop.cancel();
    server.await.unwrap().unwrap();
    // Shutting down sends the queued spans; it blocks, so not on a runtime thread.
    tokio::task::spawn_blocking(move || drop(telemetry))
        .await
        .unwrap();
    let trace_id: Vec<u8> = hex::decode(TRACE_ID).unwrap();
    assert!(
        received(&got, "traces", &trace_id),
        "the caller's trace goes on"
    );
    assert!(received(&got, "traces", b"GET /health"));
    assert!(received(&got, "traces", b"PUT /repository/{repo}/{*path}"));
    assert!(received(&got, "traces", b"goatgan"), "service name");
}
