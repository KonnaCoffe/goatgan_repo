//! `rules.reload`: user rule sets in `formats.extraDir` are read again while
//! the server runs (REST, console command; SIGHUP is in `tests/sighup.rs`).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use goatgan_server::config::Config;
use goatgan_server::host::{self, Supervisor};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

const TEXT_ONLY: &str = r#"name: site
rules:
  - id: text
    match: '.*\.txt'
    kind: file
    cache: { ttl: never }
    write: { redeploy: allow }
"#;

const TEXT_AND_BIN: &str = r#"name: site
rules:
  - id: text
    match: '.*\.txt'
    kind: file
    cache: { ttl: never }
    write: { redeploy: allow }
  - id: bin
    match: '.*\.bin'
    kind: file
    cache: { ttl: never }
    write: { redeploy: allow }
"#;

const LATER: &str = r#"name: later
rules:
  - id: any
    match: '.*'
    kind: file
    cache: { ttl: never }
    write: { redeploy: allow }
"#;

#[derive(Default)]
struct Ready(Mutex<Option<String>>);
impl Supervisor for Ready {
    fn ready(&self, addr: &str) {
        *self.0.lock().unwrap() = Some(addr.to_string());
    }
}

struct Server {
    addr: String,
    password: String,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

fn config(dir: &Path, repos: &str) -> Config {
    let yaml = format!(
        "server: {{ listen: \"127.0.0.1:0\", shutdownTimeout: 5s }}\n\
         data: {{ dir: '{}' }}\n\
         network: {{ mode: online, probeUrl: \"\" }}\n\
         formats: {{ extraDir: '{}' }}\n\
         repositories:\n{repos}",
        dir.join("data").display(),
        dir.join("rules").display(),
    );
    serde_yaml::from_str(&yaml).unwrap()
}

async fn start(dir: &Path, repos: &str) -> Server {
    let cfg = config(dir, repos);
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
    let ready = Arc::new(Ready::default());
    let stop = CancellationToken::new();
    let task = {
        let (ready, stop) = (ready.clone(), stop.clone());
        tokio::spawn(async move { host::serve(&cfg, stop, ready.as_ref()).await })
    };
    let addr = loop {
        if let Some(a) = ready.0.lock().unwrap().clone() {
            break a;
        }
        assert!(!task.is_finished(), "server did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let password = ADMIN_PASSWORD.to_string();
    Server {
        addr,
        password,
        stop,
        task,
    }
}

impl Server {
    fn http(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .request(method, format!("http://{}{path}", self.addr))
            .basic_auth("admin", Some(&self.password))
    }

    async fn put(&self, repo: &str, path: &str) -> StatusCode {
        self.http(Method::PUT, &format!("/repository/{repo}/{path}"))
            .body("x")
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn reload(&self) -> (StatusCode, Value) {
        let r = self
            .http(Method::POST, "/api/admin/rules/reload")
            .send()
            .await
            .unwrap();
        let status = r.status();
        let text = r.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}")),
        )
    }

    async fn stop(self) {
        self.stop.cancel();
        self.task.await.unwrap().unwrap();
    }
}

fn write_rules(dir: &Path, file: &str, yaml: &str) {
    std::fs::create_dir_all(dir.join("rules")).unwrap();
    std::fs::write(dir.join("rules").join(file), yaml).unwrap();
}

#[tokio::test]
async fn reload_applies_new_rules_and_keeps_old_ones_on_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_rules(dir, "site.yaml", TEXT_ONLY);
    let s = start(dir, "  - { name: docs, format: site, kind: hosted }\n").await;

    assert_eq!(s.put("docs", "a.txt").await, StatusCode::CREATED);
    assert!(!s.put("docs", "a.bin").await.is_success());

    // A new rule takes effect without a restart.
    write_rules(dir, "site.yaml", TEXT_AND_BIN);
    let (st, body) = s.reload().await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["custom"], json!(["site"]));
    assert!(body["formats"]
        .as_array()
        .unwrap()
        .contains(&json!("maven2")));
    assert_eq!(body["enabled"], json!([]));
    assert_eq!(s.put("docs", "a.bin").await, StatusCode::CREATED);

    // A repository whose overrides name the new rule.
    let r = s
        .http(Method::POST, "/api/admin/repos")
        .body(
            json!({ "name": "strict", "format": "site", "kind": "hosted",
                "settings": { "ruleOverrides": { "bin": { "write": { "redeploy": "deny" } } } } })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);

    // Broken YAML: refused, the running rules stay.
    write_rules(dir, "site.yaml", "name: site\nrules: [");
    let (st, body) = s.reload().await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "bad_request");
    assert!(
        body["error"].as_str().unwrap().contains("site.yaml"),
        "{body}"
    );
    assert_eq!(s.put("docs", "b.bin").await, StatusCode::CREATED);

    // Dropping the rule that `strict` overrides: refused, naming the repository.
    write_rules(dir, "site.yaml", TEXT_ONLY);
    let (st, body) = s.reload().await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("strict"), "{body}");
    assert_eq!(s.put("docs", "c.bin").await, StatusCode::CREATED);

    // Taking away a rule set that repositories use: refused.
    std::fs::remove_file(dir.join("rules/site.yaml")).unwrap();
    let (st, body) = s.reload().await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("docs (site)"),
        "{body}"
    );
    assert_eq!(s.put("docs", "d.bin").await, StatusCode::CREATED);

    // Non-admins cannot reload.
    let anon = reqwest::Client::new()
        .post(format!("http://{}/api/admin/rules/reload", s.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
    s.stop().await;
}

#[tokio::test]
async fn reload_enables_repositories_whose_format_appears() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_rules(dir, "later.yaml", LATER);
    let s = start(dir, "  - { name: late, format: later, kind: hosted }\n").await;
    assert_eq!(s.put("late", "x").await, StatusCode::CREATED);
    s.stop().await;

    // Restarted without the rule set, the repository is disabled.
    std::fs::remove_file(dir.join("rules/later.yaml")).unwrap();
    let s = start(dir, "").await;
    assert_eq!(s.put("late", "y").await, StatusCode::NOT_FOUND);

    write_rules(dir, "later.yaml", LATER);
    let (st, body) = s.reload().await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], json!(["late"]));
    assert_eq!(s.put("late", "y").await, StatusCode::CREATED);
    let got = s
        .http(Method::GET, "/repository/late/x")
        .send()
        .await
        .unwrap();
    assert_eq!(got.status(), StatusCode::OK);
    s.stop().await;
}

#[tokio::test]
async fn console_command_reloads_and_announces_repositories() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_rules(dir, "site.yaml", TEXT_ONLY);
    let s = start(dir, "  - { name: docs, format: site, kind: hosted }\n").await;

    let mut req = format!("ws://{}/api/console/ws", s.addr)
        .into_client_request()
        .unwrap();
    use base64::Engine;
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("admin:{}", s.password));
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        "goatgan.console.v1".parse().unwrap(),
    );
    req.headers_mut()
        .insert("Authorization", format!("Basic {basic}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(next_json(&mut ws).await["type"], "hello");

    ws.send(Message::Text(
        json!({ "type": "subscribe", "topics": ["repos", "audit"] })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    write_rules(dir, "site.yaml", TEXT_AND_BIN);
    ws.send(Message::Text(
        json!({ "type": "command", "id": "r1", "name": "rules.reload", "args": {} })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let mut seen_upsert = false;
    let mut seen_audit = false;
    let reply = loop {
        let m = next_json(&mut ws).await;
        if m["type"] == "event" && m["topic"] == "repos" && m["data"]["op"] == "upsert" {
            seen_upsert |= m["data"]["repo"]["name"] == "docs";
        }
        if m["type"] == "event" && m["topic"] == "audit" {
            seen_audit |= m["data"]["action"] == "rules.reload";
        }
        if m["type"] == "reply" && m["id"] == "r1" {
            break m;
        }
    };
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["data"]["custom"], json!(["site"]));
    assert!(
        seen_upsert && seen_audit,
        "repos upsert and audit before the reply"
    );
    assert_eq!(s.put("docs", "a.bin").await, StatusCode::CREATED);
    s.stop().await;
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn next_json(ws: &mut Ws) -> Value {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(t) = m {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

/// A request that already holds a repository finishes with the rules it started with.
#[tokio::test]
async fn running_requests_keep_their_repository_definition() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_rules(dir, "site.yaml", TEXT_ONLY);
    let cfg = config(dir, "  - { name: docs, format: site, kind: hosted }\n");
    let svc = goatgan_server::build(&cfg).await.unwrap();
    let before = svc.repo("docs").unwrap();
    assert!(before.rules.matches("a.bin").is_none());

    write_rules(dir, "site.yaml", TEXT_AND_BIN);
    let r = goatgan_server::ops::rules::reload(&svc, "tester")
        .await
        .unwrap();
    assert_eq!(r.repos, 1);
    assert!(
        before.rules.matches("a.bin").is_none(),
        "held definition unchanged"
    );
    let after = svc.repo("docs").unwrap();
    assert!(after.rules.matches("a.bin").is_some());
    assert_eq!((after.id, after.created_at), (before.id, before.created_at));
    let audit = svc.db.recent_audit(5).await.unwrap();
    let last = serde_json::to_value(&audit).unwrap();
    assert!(
        last.as_array()
            .unwrap()
            .iter()
            .any(|e| e["action"] == "rules.reload"
                && e["username"] == "tester"
                && e["target"] == "site"),
        "{last}"
    );
    svc.db.close().await;
}
