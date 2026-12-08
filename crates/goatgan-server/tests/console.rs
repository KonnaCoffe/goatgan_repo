//! The console WebSocket against a real listener.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use goatgan_server::config::Config;
use goatgan_server::host::{self, Supervisor};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_util::sync::CancellationToken;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const BASE_URL: &str = "http://console.test";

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
    _dir: tempfile::TempDir,
}

async fn start() -> Server {
    start_with("").await
}

/// `server_extra` goes into the `server` mapping, e.g. `trustedProxies: [...]`.
async fn start_with(server_extra: &str) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "server: {{ listen: \"127.0.0.1:0\", baseUrl: \"{BASE_URL}\", shutdownTimeout: 5s, {server_extra} }}\n\
         data: {{ dir: '{}' }}\n\
         network: {{ mode: online, probeUrl: \"\" }}\n\
         repositories:\n  - {{ name: files, format: raw, kind: hosted }}\n",
        dir.path().display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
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
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let password = ADMIN_PASSWORD.to_string();
    Server {
        addr,
        password,
        stop,
        task,
        _dir: dir,
    }
}

impl Server {
    fn basic(&self) -> String {
        use base64::Engine;
        let raw = format!("admin:{}", self.password);
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(raw)
        )
    }

    async fn connect(
        &self,
        protocols: &str,
        headers: &[(&str, &str)],
    ) -> Result<Ws, tungstenite::Error> {
        let mut req = format!("ws://{}/api/console/ws", self.addr)
            .into_client_request()
            .unwrap();
        if !protocols.is_empty() {
            req.headers_mut()
                .insert("Sec-WebSocket-Protocol", protocols.parse().unwrap());
        }
        for (k, v) in headers {
            let name = tungstenite::http::HeaderName::from_bytes(k.as_bytes()).unwrap();
            req.headers_mut().insert(name, v.parse().unwrap());
        }
        tokio_tungstenite::connect_async(req)
            .await
            .map(|(ws, _)| ws)
    }

    async fn admin(&self) -> Ws {
        let auth = self.basic();
        let mut ws = self
            .connect("goatgan.console.v1", &[("Authorization", &auth)])
            .await
            .unwrap();
        let hello = recv(&mut ws).await;
        assert_eq!(hello["type"], "hello");
        ws
    }

    fn http(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .request(method, format!("http://{}{path}", self.addr))
            .basic_auth("admin", Some(&self.password))
    }
}

async fn body_json(req: reqwest::RequestBuilder) -> Value {
    let text = req.send().await.unwrap().text().await.unwrap();
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

async fn resp_json(r: reqwest::Response) -> Value {
    let text = r.text().await.unwrap();
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

fn status_of(e: tungstenite::Error) -> u16 {
    match e {
        tungstenite::Error::Http(resp) => resp.status().as_u16(),
        other => panic!("expected an HTTP refusal, got {other}"),
    }
}

/// Next JSON message, skipping pings.
async fn recv(ws: &mut Ws) -> Value {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("no message within 5s")
            .expect("connection ended")
            .unwrap();
        match msg {
            Message::Text(t) => return serde_json::from_str(&t).unwrap(),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// Reads until a message matches, returning it.
async fn wait_for(ws: &mut Ws, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..200 {
        let m = recv(ws).await;
        if pred(&m) {
            return m;
        }
    }
    panic!("never saw {what}");
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

fn is_event(m: &Value, topic: &str) -> bool {
    m["type"] == "event" && m["topic"] == topic
}

/// Sends a command and returns its reply plus the events that came before it.
async fn cmd(ws: &mut Ws, id: &str, name: &str, args: Value) -> (Value, Vec<Value>) {
    send(
        ws,
        json!({ "type": "command", "id": id, "name": name, "args": args }),
    )
    .await;
    let mut before = Vec::new();
    loop {
        let m = recv(ws).await;
        if m["type"] == "reply" && m["id"] == id {
            return (m, before);
        }
        before.push(m);
    }
}

/// Like [`cmd`], insisting on success.
async fn ok(ws: &mut Ws, id: &str, name: &str, args: Value) -> (Value, Vec<Value>) {
    let (r, evs) = cmd(ws, id, name, args).await;
    assert_eq!(r["ok"], true, "{name}: {r}");
    (r["data"].clone(), evs)
}

/// Like [`cmd`], expecting the given error code.
async fn fails(ws: &mut Ws, id: &str, name: &str, args: Value, code: &str) {
    let (r, _) = cmd(ws, id, name, args).await;
    assert_eq!(
        (r["ok"].as_bool(), r["error"]["code"].as_str()),
        (Some(false), Some(code)),
        "{name}: {r}"
    );
}

/// Subscribes and swallows the snapshots.
async fn subscribe(ws: &mut Ws, topics: &[&str]) {
    send(ws, json!({ "type": "subscribe", "topics": topics })).await;
    for _ in topics {
        let m = recv(ws).await;
        assert_eq!(m["type"], "snapshot", "{m}");
    }
}

fn find<'a>(evs: &'a [Value], topic: &str, op: &str) -> &'a Value {
    evs.iter()
        .find(|m| is_event(m, topic) && m["data"]["op"] == op)
        .unwrap_or_else(|| panic!("no {topic} {op} event before the reply: {evs:?}"))
}

#[tokio::test]
async fn connecting_needs_an_admin_and_the_protocol() {
    let s = start().await;
    let auth = s.basic();

    // No credentials at all.
    assert_eq!(
        status_of(s.connect("goatgan.console.v1", &[]).await.unwrap_err()),
        401
    );
    // Credentials but no subprotocol.
    assert_eq!(
        status_of(
            s.connect("", &[("Authorization", &auth)])
                .await
                .unwrap_err()
        ),
        400
    );
    // A page from another site.
    let evil = [
        ("Authorization", auth.as_str()),
        ("Origin", "http://evil.test"),
    ];
    assert_eq!(
        status_of(s.connect("goatgan.console.v1", &evil).await.unwrap_err()),
        403
    );
    // The server's own origin is fine.
    let own = [("Authorization", auth.as_str()), ("Origin", BASE_URL)];
    s.connect("goatgan.console.v1", &own).await.unwrap();

    // An admin's token limited to read is not an admin.
    let tok = body_json(
        s.http(reqwest::Method::POST, "/api/admin/tokens")
            .header("Content-Type", "application/json")
            .body(json!({ "name": "viewer", "scopes": ["read"] }).to_string()),
    )
    .await;
    let bearer = format!("Bearer {}", tok["token"].as_str().unwrap());
    assert_eq!(
        status_of(
            s.connect("goatgan.console.v1", &[("Authorization", &bearer)])
                .await
                .unwrap_err()
        ),
        403
    );

    // A ticket works once, without any Authorization header.
    let t = body_json(s.http(reqwest::Method::POST, "/api/console/ticket")).await;
    let protos = format!(
        "goatgan.console.v1, ticket.{}",
        t["ticket"].as_str().unwrap()
    );
    let mut ws = s.connect(&protos, &[]).await.unwrap();
    let hello = recv(&mut ws).await;
    assert_eq!(hello["user"], json!({ "name": "admin", "role": "admin" }));
    assert_eq!(status_of(s.connect(&protos, &[]).await.unwrap_err()), 401);
    // Tickets are for admins only.
    let r = reqwest::Client::new()
        .post(format!("http://{}/api/console/ticket", s.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn snapshots_then_live_events_and_commands() {
    let s = start().await;
    let mut ws = s.admin().await;
    send(&mut ws, json!({ "type": "subscribe", "topics": ["repos", "requests", "audit", "network", "users", "tokens", "nonsense"] })).await;
    let mut snaps = serde_json::Map::new();
    for _ in 0..6 {
        let m = recv(&mut ws).await;
        assert_eq!(m["type"], "snapshot", "{m}");
        snaps.insert(m["topic"].as_str().unwrap().into(), m["data"].clone());
    }
    let repos = snaps["repos"].as_array().unwrap();
    assert_eq!(repos[0]["name"], "files");
    assert_eq!(repos[0]["kind"], "hosted");
    assert_eq!(repos[0]["stats"]["series"].as_array().unwrap().len(), 10);
    assert_eq!(snaps["network"]["mode"], "online");
    assert_eq!(snaps["users"][0]["username"], "admin");
    assert_eq!(snaps["tokens"], json!([]));

    // An upload shows up as a request and as an audit entry.
    let r = s
        .http(reqwest::Method::PUT, "/repository/files/docs/a.txt")
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    // The audit entry is written inside the handler, the request event once
    // the response is done, so the audit entry comes first.
    let au = wait_for(&mut ws, "audit event", |m| is_event(m, "audit")).await;
    assert_eq!(au["data"]["action"], "asset.put");
    assert_eq!(au["data"]["target"], "files/docs/a.txt");
    let up = wait_for(&mut ws, "upload event", |m| is_event(m, "requests")).await;
    assert_eq!(up["data"]["outcome"], "upload");
    assert_eq!(up["data"]["path"], "docs/a.txt");
    assert_eq!(up["data"]["status"], 201);

    // Reads: a hit and a miss.
    s.http(reqwest::Method::GET, "/repository/files/docs/a.txt")
        .send()
        .await
        .unwrap();
    s.http(reqwest::Method::GET, "/repository/files/docs/none.txt")
        .send()
        .await
        .unwrap();
    let hit = wait_for(&mut ws, "hit", |m| is_event(m, "requests")).await;
    assert_eq!(
        (
            hit["data"]["outcome"].as_str(),
            hit["data"]["bytes"].as_u64()
        ),
        (Some("hit"), Some(5))
    );
    let miss = wait_for(&mut ws, "miss", |m| is_event(m, "requests")).await;
    assert_eq!(miss["data"]["outcome"], "miss");

    // The two-second stats round counts them.
    let stats = wait_for(&mut ws, "stats", |m| {
        is_event(m, "repos")
            && m["data"]["op"] == "stats"
            && m["data"]["items"][0]["stats"]["miss"] == 1
    })
    .await;
    let files = &stats["data"]["items"][0];
    assert_eq!(
        (
            files["stats"]["upload"].as_u64(),
            files["stats"]["hit"].as_u64()
        ),
        (Some(1), Some(1))
    );
    assert_eq!(files["cache"]["assets"], 1);

    // Browsing one folder level.
    send(&mut ws, json!({ "type": "command", "id": "c1", "name": "assets.list", "args": { "repo": "files" } })).await;
    let r = wait_for(&mut ws, "c1", |m| m["id"] == "c1").await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(
        r["data"]["entries"],
        json!([{ "name": "docs", "dir": true, "path": "docs", "count": 1, "size": 5 }])
    );
    send(&mut ws, json!({ "type": "command", "id": "c2", "name": "assets.list", "args": { "repo": "files", "prefix": "docs" } })).await;
    let r = wait_for(&mut ws, "c2", |m| m["id"] == "c2").await;
    assert_eq!(r["data"]["entries"][0]["name"], "a.txt");
    assert_eq!(r["data"]["entries"][0]["origin"], "upload");

    // Changing the network mode: the new state arrives as an event before the reply.
    send(&mut ws, json!({ "type": "command", "id": "c3", "name": "network.setMode", "args": { "mode": "offline" } })).await;
    let ev = wait_for(&mut ws, "network event or c3", |m| {
        is_event(m, "network") || m["id"] == "c3"
    })
    .await;
    assert!(is_event(&ev, "network"), "reply came first: {ev}");
    assert_eq!(ev["data"]["offline"], true);
    let r = wait_for(&mut ws, "c3", |m| m["id"] == "c3").await;
    assert_eq!(
        (r["ok"].as_bool(), r["data"]["offline"].as_bool()),
        (Some(true), Some(true))
    );
    send(
        &mut ws,
        json!({ "type": "command", "id": "c4", "name": "no.such" }),
    )
    .await;
    let bad = wait_for(&mut ws, "c4", |m| m["id"] == "c4").await;
    assert_eq!(bad["error"]["code"], "bad_request");

    // Errors carry a code the console can act on.
    send(&mut ws, json!({ "type": "command", "id": "c5", "name": "negativeCache.clear", "args": { "repo": "files" } })).await;
    let r = wait_for(&mut ws, "c5", |m| m["id"] == "c5").await;
    assert_eq!(
        (r["ok"].as_bool(), r["error"]["code"].as_str()),
        (Some(false), Some("bad_request"))
    );
    send(&mut ws, json!({ "type": "command", "id": "c6", "name": "assets.list", "args": { "repo": "ghost" } })).await;
    let r = wait_for(&mut ws, "c6", |m| m["id"] == "c6").await;
    assert_eq!(r["error"]["code"], "not_found");
}

#[tokio::test]
async fn audit_query_pages_older_entries() {
    let s = start().await;
    let mut ws = s.admin().await;
    subscribe(&mut ws, &["audit"]).await;
    for (i, mode) in ["offline", "online", "offline"].iter().enumerate() {
        ok(
            &mut ws,
            &format!("m{i}"),
            "network.setMode",
            json!({ "mode": mode }),
        )
        .await;
    }
    ok(
        &mut ws,
        "r",
        "repo.create",
        json!({ "name": "big_files", "format": "raw", "kind": "hosted" }),
    )
    .await;

    // Newest first, `limit + 1` read so `next` is the last id shown.
    let (page, evs) = ok(&mut ws, "q1", "audit.query", json!({ "limit": 2 })).await;
    assert!(
        evs.iter().all(|m| !is_event(m, "audit")),
        "a query writes no audit record: {evs:?}"
    );
    let e = page["entries"].as_array().unwrap();
    assert_eq!(
        (e[0]["action"].as_str(), e[1]["action"].as_str()),
        (Some("repo.create"), Some("network.mode"))
    );
    assert_eq!(page["next"], e[1]["id"]);
    let (page, _) = ok(
        &mut ws,
        "q2",
        "audit.query",
        json!({ "limit": 2, "before": page["next"] }),
    )
    .await;
    let e = page["entries"].as_array().unwrap();
    assert_eq!(e.len(), 2);
    assert!(
        e.iter()
            .all(|x| x["action"] == "network.mode" && x["username"] == "admin"),
        "{page}"
    );

    // Filters, and the end of the list.
    let (page, _) = ok(
        &mut ws,
        "q3",
        "audit.query",
        json!({ "actions": ["network."], "user": "admin", "target": "OFF", "since": "1d" }),
    )
    .await;
    assert_eq!(page["entries"].as_array().unwrap().len(), 2, "{page}");
    assert!(page["next"].is_null());
    let (page, _) = ok(&mut ws, "q4", "audit.query", json!({ "target": "g_f" })).await;
    assert_eq!(page["entries"].as_array().unwrap().len(), 1, "{page}");
    let (page, _) = ok(&mut ws, "q5", "audit.query", json!({ "target": "g%f" })).await;
    assert!(page["entries"].as_array().unwrap().is_empty(), "{page}");
    let (page, _) = ok(
        &mut ws,
        "q6",
        "audit.query",
        json!({ "until": "2000-01-01" }),
    )
    .await;
    assert!(page["entries"].as_array().unwrap().is_empty() && page["next"].is_null());

    fails(
        &mut ws,
        "b1",
        "audit.query",
        json!({ "since": "later" }),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "b2",
        "audit.query",
        json!({ "limit": 0 }),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "b3",
        "audit.query",
        json!({ "who": "admin" }),
        "bad_request",
    )
    .await;
}

#[tokio::test]
async fn a_resent_command_runs_once() {
    let s = start().await;
    let mut ws = s.admin().await;
    send(
        &mut ws,
        json!({ "type": "subscribe", "topics": ["audit", "network"] }),
    )
    .await;
    recv(&mut ws).await;
    recv(&mut ws).await;
    let cmd = json!({ "type": "command", "id": "x", "name": "network.setMode", "args": { "mode": "offline" } });
    send(&mut ws, cmd.clone()).await;
    send(&mut ws, cmd).await;
    send(
        &mut ws,
        json!({ "type": "command", "id": "end", "name": "network.probe" }),
    )
    .await;
    let mut audits = 0;
    let mut network_offline = 0;
    let mut replies = 0;
    loop {
        let m = recv(&mut ws).await;
        if is_event(&m, "audit") && m["data"]["action"] == "network.mode" {
            audits += 1;
        }
        if is_event(&m, "network") && m["data"]["offline"] == true {
            network_offline += 1;
        }
        if m["id"] == "x" {
            replies += 1;
        }
        if m["id"] == "end" {
            break;
        }
    }
    assert_eq!((audits, replies), (1, 2));
    assert!(network_offline >= 1);
}

#[tokio::test]
async fn stopping_tells_the_console_then_closes_it() {
    let s = start().await;
    let mut ws = s.admin().await;
    send(
        &mut ws,
        json!({ "type": "subscribe", "topics": ["service"] }),
    )
    .await;
    let snap = recv(&mut ws).await;
    assert_eq!(snap["data"]["state"], "running");

    s.stop.cancel();
    let ev = recv(&mut ws).await;
    assert!(is_event(&ev, "service"), "{ev}");
    assert_eq!(ev["data"]["state"], "draining");
    let close = loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
        {
            Some(Ok(Message::Close(frame))) => break frame,
            Some(Ok(_)) => continue,
            other => panic!("expected a close frame, got {other:?}"),
        }
    };
    assert_eq!(u16::from(close.unwrap().code), 1001);
    // An open console does not hold up the shutdown.
    tokio::time::timeout(Duration::from_secs(5), s.task)
        .await
        .expect("server stopped")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn repositories_are_created_changed_and_deleted_live() {
    let s = start().await;
    let mut ws = s.admin().await;
    subscribe(&mut ws, &["repos", "audit"]).await;

    let (data, evs) = ok(
        &mut ws,
        "r1",
        "repo.create",
        json!({ "name": "central", "format": "raw", "kind": "proxy",
                "settings": { "proxy": { "url": "http://127.0.0.1:9/", "username": "bot", "password": "s3cret-pw" } } }),
    )
    .await;
    assert_eq!(data, json!({ "name": "central" }));
    let up = find(&evs, "repos", "upsert");
    assert_eq!(up["data"]["repo"]["kind"], "proxy");
    assert_eq!(
        up["data"]["repo"]["settings"]["proxy"],
        json!({ "url": "http://127.0.0.1:9/", "username": "bot", "hasPassword": true })
    );
    assert!(!up.to_string().contains("s3cret-pw"));
    assert!(evs
        .iter()
        .any(|m| is_event(m, "audit") && m["data"]["action"] == "repo.create"));

    // Validation.
    let raw = |name: &str, kind: &str, settings: Value| json!({ "name": name, "format": "raw", "kind": kind, "settings": settings });
    fails(
        &mut ws,
        "e1",
        "repo.create",
        raw("central", "hosted", json!({})),
        "conflict",
    )
    .await;
    fails(
        &mut ws,
        "e2",
        "repo.create",
        raw("../x", "hosted", json!({})),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "e3",
        "repo.create",
        raw("p", "proxy", json!({})),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "e4",
        "repo.create",
        raw("p", "proxy", json!({ "proxy": { "url": "file:///etc" } })),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "e5",
        "repo.create",
        raw("g", "group", json!({ "group": { "members": ["ghost"] } })),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "e6",
        "repo.create",
        raw("h", "hosted", json!({ "ruleOverrides": { "nope": {} } })),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "e7",
        "repo.create",
        raw(
            "h",
            "hosted",
            json!({ "ruleOverrides": { "file": { "cache": { "ttl": "soon" } } } }),
        ),
        "bad_request",
    )
    .await;
    fails(&mut ws, "e8", "repo.create", json!({ "name": "m", "format": "maven2", "kind": "group", "settings": { "group": { "members": ["files"] } } }), "bad_request").await;
    ok(
        &mut ws,
        "r2",
        "repo.create",
        raw(
            "h",
            "hosted",
            json!({ "ruleOverrides": { "file": { "write": { "redeploy": "deny" } } } }),
        ),
    )
    .await;
    // The override is live: a second, different upload is refused.
    let put = |body: &'static str| {
        s.http(reqwest::Method::PUT, "/repository/h/a.txt")
            .body(body)
            .send()
    };
    assert_eq!(put("one").await.unwrap().status(), 201);
    assert_eq!(put("two").await.unwrap().status(), 409);

    ok(
        &mut ws,
        "r3",
        "repo.create",
        raw(
            "all",
            "group",
            json!({ "group": { "members": ["files", "central"] } }),
        ),
    )
    .await;
    // A group may not reach itself through another group.
    ok(
        &mut ws,
        "r4",
        "repo.create",
        raw("outer", "group", json!({ "group": { "members": ["all"] } })),
    )
    .await;
    fails(
        &mut ws,
        "e9",
        "repo.update",
        json!({ "name": "all", "settings": { "group": { "members": ["files", "outer"] } } }),
        "bad_request",
    )
    .await;

    // An empty password keeps the stored one; clearSecret drops it.
    let (_, evs) = ok(&mut ws, "u1", "repo.update", json!({ "name": "central", "settings": { "anonymousRead": true, "proxy": { "url": "http://127.0.0.1:9/x/", "username": "bot" } } })).await;
    let repo = &find(&evs, "repos", "upsert")["data"]["repo"];
    assert_eq!(repo["settings"]["proxy"]["hasPassword"], true);
    assert_eq!(repo["settings"]["anonymousRead"], true);
    let rest = body_json(s.http(reqwest::Method::GET, "/api/admin/repos/central")).await;
    assert_eq!(rest["settings"]["proxy"]["url"], "http://127.0.0.1:9/x/");
    // Another host does not inherit the stored password.
    let (_, evs) = ok(&mut ws, "u1b", "repo.update", json!({ "name": "central", "settings": { "anonymousRead": true, "proxy": { "url": "http://127.0.0.1:10/x/", "username": "bot" } } })).await;
    assert_eq!(
        find(&evs, "repos", "upsert")["data"]["repo"]["settings"]["proxy"]["hasPassword"],
        false
    );
    let (_, evs) = ok(&mut ws, "u2", "repo.update", json!({ "name": "central", "clearSecret": true, "settings": { "proxy": { "url": "http://127.0.0.1:9/", "username": "bot" } } })).await;
    assert_eq!(
        find(&evs, "repos", "upsert")["data"]["repo"]["settings"]["proxy"]["hasPassword"],
        false
    );
    fails(
        &mut ws,
        "e10",
        "repo.update",
        json!({ "name": "ghost", "settings": {} }),
        "not_found",
    )
    .await;

    // Files: one, then a folder.
    for p in ["docs/a.txt", "docs/b.txt", "top.txt"] {
        let r = s
            .http(reqwest::Method::PUT, &format!("/repository/files/{p}"))
            .body("x")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);
    }
    let (data, evs) = ok(
        &mut ws,
        "d1",
        "assets.delete",
        json!({ "repo": "files", "path": "top.txt" }),
    )
    .await;
    assert_eq!(data["removed"], 1);
    assert_eq!(
        find(&evs, "repos", "upsert")["data"]["repo"]["cache"]["assets"],
        2
    );
    let (data, _) = ok(
        &mut ws,
        "d2",
        "assets.delete",
        json!({ "repo": "files", "path": "docs/" }),
    )
    .await;
    assert_eq!(data["removed"], 2);
    fails(
        &mut ws,
        "d3",
        "assets.delete",
        json!({ "repo": "files", "path": "docs/" }),
        "not_found",
    )
    .await;
    fails(
        &mut ws,
        "d4",
        "assets.delete",
        json!({ "repo": "all", "path": "a" }),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "d5",
        "assets.delete",
        json!({ "repo": "files", "path": "../a" }),
        "bad_request",
    )
    .await;

    // A member cannot go while a group uses it.
    fails(
        &mut ws,
        "x1",
        "repo.delete",
        json!({ "name": "files" }),
        "conflict",
    )
    .await;
    ok(&mut ws, "x2", "repo.delete", json!({ "name": "outer" })).await;
    let (_, evs) = ok(&mut ws, "x3", "repo.delete", json!({ "name": "all" })).await;
    assert_eq!(
        evs.iter()
            .find(|m| is_event(m, "repos") && m["data"]["op"] == "delete")
            .unwrap()["data"]["name"],
        "all"
    );
    ok(&mut ws, "x4", "repo.delete", json!({ "name": "h" })).await;
    let r = s
        .http(reqwest::Method::GET, "/repository/h/a.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    // The name is free again, with nothing left from before.
    ok(&mut ws, "x5", "repo.create", raw("h", "hosted", json!({}))).await;
    let r = s
        .http(reqwest::Method::GET, "/repository/h/a.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // The REST API runs the same operations and the console sees them.
    let r = s
        .http(reqwest::Method::POST, "/api/admin/repos")
        .header("Content-Type", "application/json")
        .body(json!({ "name": "via-rest", "format": "raw", "kind": "hosted" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let up = wait_for(&mut ws, "rest upsert", |m| {
        is_event(m, "repos") && m["data"]["op"] == "upsert"
    })
    .await;
    assert_eq!(up["data"]["repo"]["name"], "via-rest");
    let r = s
        .http(reqwest::Method::POST, "/api/admin/repos")
        .header("Content-Type", "application/json")
        .body(json!({ "name": "via-rest", "format": "raw", "kind": "hosted" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert_eq!(resp_json(r).await["code"], "conflict");
    let r = s
        .http(reqwest::Method::DELETE, "/api/admin/repos/via-rest")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
}

/// Waits for the close frame and returns its code.
async fn close_code(ws: &mut Ws) -> u16 {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("no close within 5s")
        {
            Some(Ok(Message::Close(frame))) => return frame.map_or(1005, |f| u16::from(f.code)),
            Some(Ok(_)) => continue,
            other => panic!("expected a close frame, got {other:?}"),
        }
    }
}

fn basic_for(user: &str, password: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
    )
}

#[tokio::test]
async fn users_grants_and_tokens() {
    let s = start().await;
    let mut ws = s.admin().await;
    subscribe(&mut ws, &["users", "tokens", "audit"]).await;

    let (_, evs) = ok(
        &mut ws,
        "u1",
        "users.create",
        json!({ "username": "ci", "password": "long-enough", "role": "deployer" }),
    )
    .await;
    let up = find(&evs, "users", "upsert");
    assert_eq!(up["data"]["user"]["role"], "deployer");
    assert!(!evs.iter().any(|m| m.to_string().contains("long-enough")));
    fails(
        &mut ws,
        "e1",
        "users.create",
        json!({ "username": "ci", "password": "long-enough" }),
        "conflict",
    )
    .await;
    fails(
        &mut ws,
        "e2",
        "users.create",
        json!({ "username": "short", "password": "1234567" }),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "e3",
        "users.create",
        json!({ "username": "x y", "password": "long-enough" }),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "e4",
        "users.create",
        json!({ "username": "r", "password": "long-enough", "role": "root" }),
        "bad_request",
    )
    .await;

    // Grants.
    let (_, evs) = ok(
        &mut ws,
        "p1",
        "perms.set",
        json!({ "username": "ci", "repo": "files", "perm": "read" }),
    )
    .await;
    assert_eq!(
        find(&evs, "users", "upsert")["data"]["user"]["perms"],
        json!([{ "repo": "files", "perm": "read" }])
    );
    // The grant narrows the deployer's default write access.
    let ci_put = || {
        reqwest::Client::new()
            .put(format!("http://{}/repository/files/ci.txt", s.addr))
            .basic_auth("ci", Some("long-enough"))
            .body("x")
            .send()
    };
    assert_eq!(ci_put().await.unwrap().status(), 403);
    let (_, evs) = ok(
        &mut ws,
        "p2",
        "perms.revoke",
        json!({ "username": "ci", "repo": "files" }),
    )
    .await;
    assert_eq!(
        find(&evs, "users", "upsert")["data"]["user"]["perms"],
        json!([])
    );
    assert_eq!(ci_put().await.unwrap().status(), 201);
    fails(
        &mut ws,
        "p3",
        "perms.revoke",
        json!({ "username": "ci", "repo": "files" }),
        "not_found",
    )
    .await;
    fails(
        &mut ws,
        "p4",
        "perms.set",
        json!({ "username": "ci", "repo": "ghost", "perm": "read" }),
        "not_found",
    )
    .await;
    fails(
        &mut ws,
        "p5",
        "perms.set",
        json!({ "username": "ci", "repo": "files", "perm": "owner" }),
        "bad_request",
    )
    .await;

    // A token's value is in the reply only.
    let (data, evs) = ok(
        &mut ws,
        "t1",
        "tokens.create",
        json!({ "username": "admin", "name": "ops", "scopes": ["admin"], "expiresInDays": 30 }),
    )
    .await;
    let token = data["token"].as_str().unwrap().to_string();
    let id = data["id"].as_i64().unwrap();
    let ev = find(&evs, "tokens", "upsert");
    assert_eq!(ev["data"]["token"]["name"], "ops");
    assert_eq!(ev["data"]["token"]["scopes"], json!(["admin"]));
    assert!(ev["data"]["token"]["expiresAt"].as_i64().is_some());
    assert!(evs.iter().all(|m| !m.to_string().contains(&token)));
    let audit = evs.iter().find(|m| is_event(m, "audit")).unwrap();
    assert_eq!(audit["data"]["target"], "admin / ops");
    fails(
        &mut ws,
        "t2",
        "tokens.create",
        json!({ "username": "admin", "name": "x", "scopes": ["root"] }),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "t3",
        "tokens.create",
        json!({ "username": "admin", "name": "x", "scopes": [] }),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "t4",
        "tokens.create",
        json!({ "username": "ghost", "name": "x", "scopes": ["read"] }),
        "not_found",
    )
    .await;

    // A console connected with that token records its use and closes when it is revoked.
    let bearer = format!("Bearer {token}");
    let mut by_token = s
        .connect("goatgan.console.v1", &[("Authorization", &bearer)])
        .await
        .unwrap();
    assert_eq!(recv(&mut by_token).await["type"], "hello");
    let listed = body_json(s.http(reqwest::Method::GET, "/api/admin/users/admin/tokens")).await;
    assert!(listed[0]["lastUsedAt"].as_i64().is_some(), "{listed}");
    let (_, evs) = ok(&mut ws, "t5", "tokens.revoke", json!({ "id": id })).await;
    assert_eq!(find(&evs, "tokens", "delete")["data"]["id"], id);
    assert_eq!(close_code(&mut by_token).await, 4401);
    fails(
        &mut ws,
        "t6",
        "tokens.revoke",
        json!({ "id": id }),
        "not_found",
    )
    .await;

    // A role change closes that user's consoles.
    ok(
        &mut ws,
        "u2",
        "users.create",
        json!({ "username": "ops2", "password": "long-enough", "role": "admin" }),
    )
    .await;
    let auth = basic_for("ops2", "long-enough");
    let mut other = s
        .connect("goatgan.console.v1", &[("Authorization", &auth)])
        .await
        .unwrap();
    assert_eq!(recv(&mut other).await["type"], "hello");
    let (_, evs) = ok(
        &mut ws,
        "u3",
        "users.update",
        json!({ "username": "ops2", "role": "reader" }),
    )
    .await;
    assert_eq!(
        find(&evs, "users", "upsert")["data"]["user"]["role"],
        "reader"
    );
    assert_eq!(close_code(&mut other).await, 4401);
    // The new role holds: no console for a reader.
    assert_eq!(
        status_of(
            s.connect("goatgan.console.v1", &[("Authorization", &auth)])
                .await
                .unwrap_err()
        ),
        403
    );

    // Guards on oneself.
    fails(
        &mut ws,
        "g1",
        "users.update",
        json!({ "username": "admin", "role": "reader" }),
        "forbidden",
    )
    .await;
    fails(
        &mut ws,
        "g2",
        "users.delete",
        json!({ "username": "admin" }),
        "forbidden",
    )
    .await;
    fails(
        &mut ws,
        "g3",
        "users.update",
        json!({ "username": "ci", "password": "short" }),
        "bad_request",
    )
    .await;
    let (_, evs) = ok(
        &mut ws,
        "g4",
        "users.update",
        json!({ "username": "ci", "password": "another-one" }),
    )
    .await;
    assert!(evs
        .iter()
        .any(|m| is_event(m, "audit") && m["data"]["action"] == "user.password"));

    // Deleting a user takes their tokens along.
    let (data, _) = ok(
        &mut ws,
        "d0",
        "tokens.create",
        json!({ "username": "ci", "name": "build", "scopes": ["read", "write"] }),
    )
    .await;
    let ci_token = data["id"].clone();
    let (_, evs) = ok(&mut ws, "d1", "users.delete", json!({ "username": "ci" })).await;
    assert_eq!(find(&evs, "users", "delete")["data"]["username"], "ci");
    assert_eq!(find(&evs, "tokens", "delete")["data"]["id"], ci_token);
    fails(
        &mut ws,
        "d2",
        "users.delete",
        json!({ "username": "ci" }),
        "not_found",
    )
    .await;

    // The same through REST.
    let r = s
        .http(reqwest::Method::POST, "/api/admin/users")
        .header("Content-Type", "application/json")
        .body(json!({ "username": "rest", "password": "long-enough" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    assert_eq!(resp_json(r).await["role"], "reader");
    let r = s
        .http(
            reqwest::Method::PUT,
            "/api/admin/users/rest/permissions/files",
        )
        .header("Content-Type", "application/json")
        .body(json!({ "perm": "write" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let t = body_json(
        s.http(reqwest::Method::POST, "/api/admin/users/rest/tokens")
            .header("Content-Type", "application/json")
            .body(json!({ "name": "ci" }).to_string()),
    )
    .await;
    assert!(t["token"].as_str().unwrap().starts_with("goatgan_"));
    let r = s
        .http(
            reqwest::Method::DELETE,
            &format!("/api/admin/users/admin/tokens/{}", t["id"]),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404, "the token belongs to rest, not admin");
    let r = s
        .http(
            reqwest::Method::DELETE,
            &format!("/api/admin/users/rest/tokens/{}", t["id"]),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let r = s
        .http(reqwest::Method::DELETE, "/api/admin/users/rest")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let users = body_json(s.http(reqwest::Method::GET, "/api/admin/users")).await;
    assert_eq!(users.as_array().unwrap().len(), 2, "{users}");
}

/// Follows a job's events until it ends; returns the last one.
async fn job_end(ws: &mut Ws, id: &Value) -> Value {
    let id = id.clone();
    wait_for(ws, "job end", |m| {
        is_event(m, "jobs") && m["data"]["id"] == id && m["data"]["state"] != "running"
    })
    .await["data"]
        .clone()
}

#[tokio::test]
async fn cache_invalidation_runs_as_a_job() {
    let s = start().await;
    let mut ws = s.admin().await;
    subscribe(&mut ws, &["jobs", "audit"]).await;
    // A proxy whose upstream is this server's own hosted repository.
    let url = format!("http://{}/repository/files/", s.addr);
    ok(
        &mut ws,
        "c1",
        "repo.create",
        json!({ "name": "mirror", "format": "raw", "kind": "proxy",
        "settings": { "proxy": { "url": url, "username": "admin", "password": s.password } } }),
    )
    .await;
    for p in ["docs/a.txt", "docs/b.txt", "top.txt"] {
        s.http(reqwest::Method::PUT, &format!("/repository/files/{p}"))
            .body(p)
            .send()
            .await
            .unwrap();
        let r = s
            .http(reqwest::Method::GET, &format!("/repository/mirror/{p}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
    }
    let (n, _) = ok(
        &mut ws,
        "c2",
        "cache.count",
        json!({ "repo": "mirror", "prefix": "docs/" }),
    )
    .await;
    assert_eq!(n["assets"], 2);

    let (data, evs) = ok(
        &mut ws,
        "c3",
        "cache.invalidate",
        json!({ "repo": "mirror", "prefix": "docs/" }),
    )
    .await;
    let id = data["jobId"].clone();
    let started = evs
        .iter()
        .find(|m| is_event(m, "jobs"))
        .expect("job event before the reply");
    assert_eq!(started["data"]["state"], "running");
    assert_eq!(started["data"]["total"], 2);
    assert_eq!(started["data"]["name"], "cache.invalidate");
    let end = job_end(&mut ws, &id).await;
    assert_eq!(
        (end["state"].as_str(), end["done"].as_u64()),
        (Some("done"), Some(2))
    );
    assert_eq!(end["result"]["expired"], 2);

    let (list, _) = ok(
        &mut ws,
        "c4",
        "assets.list",
        json!({ "repo": "mirror", "prefix": "docs" }),
    )
    .await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    for e in list["entries"].as_array().unwrap() {
        assert!(e["expiresAt"].as_i64().unwrap() <= now, "{e}");
    }
    let (list, _) = ok(&mut ws, "c5", "assets.list", json!({ "repo": "mirror" })).await;
    let top = list["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "top.txt")
        .unwrap()
        .clone();
    assert!(top["expiresAt"].is_null(), "outside the prefix: {top}");

    fails(
        &mut ws,
        "c6",
        "cache.invalidate",
        json!({ "repo": "files" }),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "c7",
        "cache.invalidate",
        json!({ "repo": "mirror", "prefix": "nothing/" }),
        "not_found",
    )
    .await;
    // Cancelling a finished job changes nothing.
    ok(&mut ws, "c8", "jobs.cancel", json!({ "jobId": id })).await;
    fails(
        &mut ws,
        "c9",
        "jobs.cancel",
        json!({ "jobId": 999 }),
        "not_found",
    )
    .await;

    // The jobs snapshot keeps finished jobs.
    send(&mut ws, json!({ "type": "subscribe", "topics": ["jobs"] })).await;
    let snap = wait_for(&mut ws, "jobs snapshot", |m| m["type"] == "snapshot").await;
    assert_eq!(snap["data"][0]["state"], "done");

    // REST, waiting for the end.
    let job = body_json(s.http(
        reqwest::Method::POST,
        "/api/admin/repos/mirror/invalidate?wait=true",
    ))
    .await;
    assert_eq!(
        (job["state"].as_str(), job["result"]["expired"].as_u64()),
        (Some("done"), Some(3))
    );
}

#[tokio::test]
async fn importing_a_server_folder() {
    let s = start().await;
    let mut ws = s.admin().await;
    subscribe(&mut ws, &["jobs", "repos", "audit"]).await;
    let src = tempfile::tempdir().unwrap();
    for (p, body) in [
        ("m2/repository/com/acme/lib/1.0/lib-1.0.jar", "jar"),
        ("m2/repository/com/acme/lib/1.0/lib-1.0.pom", "pom"),
        (
            "m2/repository/com/acme/lib/1.0/_remote.repositories",
            "noise",
        ),
        (
            "m2/repository/com/acme/lib/1.0/lib-1.0.jar.lastUpdated",
            "noise",
        ),
        ("m2/repository/.cache/x", "noise"),
    ] {
        let f = src.path().join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, body).unwrap();
    }
    let dir = src.path().display().to_string();
    ok(
        &mut ws,
        "i0",
        "repo.create",
        json!({ "name": "h", "format": "raw", "kind": "hosted",
        "settings": { "ruleOverrides": { "file": { "write": { "redeploy": "deny" } } } } }),
    )
    .await;

    let (data, evs) = ok(
        &mut ws,
        "i1",
        "import.dir",
        json!({ "repo": "h", "dir": dir, "strip": 2 }),
    )
    .await;
    assert!(evs.iter().any(|m| is_event(m, "jobs")));
    let audit = evs.iter().find(|m| is_event(m, "audit")).unwrap();
    assert_eq!(audit["data"]["action"], "import.dir");
    // The repository's new contents arrive before the job reports done.
    let up = wait_for(&mut ws, "repos upsert", |m| {
        is_event(m, "repos") && m["data"]["op"] == "upsert"
    })
    .await;
    assert_eq!(up["data"]["repo"]["cache"]["assets"], 2);
    let end = job_end(&mut ws, &data["jobId"]).await;
    assert_eq!(end["state"], "done", "{end}");
    assert_eq!(end["total"], 4);
    assert_eq!(
        (
            end["result"]["imported"].as_u64(),
            end["result"]["skipped"].as_u64()
        ),
        (Some(2), Some(2))
    );
    let r = s
        .http(
            reqwest::Method::GET,
            "/repository/h/com/acme/lib/1.0/lib-1.0.jar",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.text().await.unwrap(), "jar");
    let (list, _) = ok(
        &mut ws,
        "i2",
        "assets.list",
        json!({ "repo": "h", "prefix": "com/acme/lib/1.0" }),
    )
    .await;
    assert_eq!(list["entries"][0]["origin"], "import");

    // Again with changed content: the rules refuse a redeploy, so it is skipped.
    std::fs::write(
        src.path()
            .join("m2/repository/com/acme/lib/1.0/lib-1.0.jar"),
        "other",
    )
    .unwrap();
    let (data, _) = ok(
        &mut ws,
        "i3",
        "import.dir",
        json!({ "repo": "h", "dir": dir, "strip": 2 }),
    )
    .await;
    let end = job_end(&mut ws, &data["jobId"]).await;
    assert_eq!(
        (
            end["result"]["imported"].as_u64(),
            end["result"]["skipped"].as_u64()
        ),
        (Some(1), Some(3))
    );

    fails(
        &mut ws,
        "e1",
        "import.dir",
        json!({ "repo": "h", "dir": "relative/dir" }),
        "bad_request",
    )
    .await;
    fails(
        &mut ws,
        "e2",
        "import.dir",
        json!({ "repo": "h", "dir": format!("{dir}/missing") }),
        "not_found",
    )
    .await;
    ok(&mut ws, "e3", "repo.create", json!({ "name": "g", "format": "raw", "kind": "group", "settings": { "group": { "members": ["h"] } } })).await;
    fails(
        &mut ws,
        "e4",
        "import.dir",
        json!({ "repo": "g", "dir": dir }),
        "bad_request",
    )
    .await;

    // REST with its `path` field, waiting for the end.
    let job = body_json(
        s.http(
            reqwest::Method::POST,
            "/api/admin/repos/files/import?wait=true",
        )
        .header("Content-Type", "application/json")
        .body(json!({ "path": format!("{dir}/m2/repository") }).to_string()),
    )
    .await;
    assert_eq!(
        (job["state"].as_str(), job["result"]["imported"].as_u64()),
        (Some("done"), Some(2))
    );
    let jobs = body_json(s.http(reqwest::Method::GET, "/api/admin/jobs")).await;
    assert_eq!(jobs.as_array().unwrap().len(), 3);
}

fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
    use std::io::Write;
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    w.add_directory("repo/", opts).unwrap();
    for (p, body) in files {
        w.start_file(*p, opts).unwrap();
        w.write_all(body.as_bytes()).unwrap();
    }
    w.finish().unwrap().into_inner()
}

fn tar_gz_of(files: &[(&str, &str)]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut b = tar::Builder::new(gz);
    for (p, body) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, p, body.as_bytes()).unwrap();
    }
    b.into_inner().unwrap().finish().unwrap()
}

impl Server {
    async fn upload(&self, body: Vec<u8>, name: &str) -> reqwest::Response {
        self.http(
            reqwest::Method::POST,
            &format!("/api/admin/uploads?name={name}"),
        )
        .body(body)
        .send()
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn uploading_and_importing_archives() {
    let s = start().await;
    let mut ws = s.admin().await;
    subscribe(&mut ws, &["jobs", "audit"]).await;

    let zip = zip_of(&[
        ("repo/docs/a.txt", "from zip"),
        ("repo/__MACOSX/docs/._a.txt", "junk"),
        ("../evil.txt", "nope"),
    ]);
    let r = s.upload(zip, "libs.zip").await;
    assert_eq!(r.status(), 201);
    let up = resp_json(r).await;
    assert_eq!(up["kind"], "zip");
    let id = up["uploadId"].as_str().unwrap().to_string();

    let (data, evs) = ok(
        &mut ws,
        "a1",
        "import.archive",
        json!({ "repo": "files", "uploadId": id, "strip": 1 }),
    )
    .await;
    let audit = evs.iter().find(|m| is_event(m, "audit")).unwrap();
    assert_eq!(audit["data"]["target"], "files: libs.zip");
    let end = job_end(&mut ws, &data["jobId"]).await;
    assert_eq!(end["state"], "done", "{end}");
    assert_eq!(end["detail"], "libs.zip");
    assert_eq!(
        (
            end["result"]["imported"].as_u64(),
            end["result"]["skipped"].as_u64()
        ),
        (Some(1), Some(2))
    );
    let r = s
        .http(reqwest::Method::GET, "/repository/files/docs/a.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(r.text().await.unwrap(), "from zip");
    // An upload is used once.
    fails(
        &mut ws,
        "a2",
        "import.archive",
        json!({ "repo": "files", "uploadId": id }),
        "not_found",
    )
    .await;

    // An upload that will not be used is deleted, file and all.
    let up = resp_json(s.upload(b"unused".to_vec(), "u.txt").await).await;
    let one = format!("/api/admin/uploads/{}", up["uploadId"].as_str().unwrap());
    let r = s.http(reqwest::Method::DELETE, &one).send().await.unwrap();
    assert_eq!(r.status(), 204);
    let r = s
        .http(reqwest::Method::POST, &format!("{one}/register"))
        .header("content-type", "application/json")
        .body(json!({ "repo": "files", "as": "path", "path": "u.txt" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // tar.gz through REST, waiting for the end.
    let up = resp_json(
        s.upload(
            tar_gz_of(&[("x/b.txt", "from tar"), ("x/c.txt", "c")]),
            "t.tgz",
        )
        .await,
    )
    .await;
    assert_eq!(up["kind"], "tar.gz");
    let job = body_json(
        s.http(
            reqwest::Method::POST,
            "/api/admin/repos/files/import?wait=true",
        )
        .header("Content-Type", "application/json")
        .body(json!({ "uploadId": up["uploadId"], "strip": 1 }).to_string()),
    )
    .await;
    assert_eq!(
        (job["state"].as_str(), job["result"]["imported"].as_u64()),
        (Some("done"), Some(2))
    );
    let r = s
        .http(reqwest::Method::GET, "/repository/files/b.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(r.text().await.unwrap(), "from tar");

    // Not an archive at all, and an archive that is broken inside.
    let plain = resp_json(s.upload(b"plain text".to_vec(), "x.zip").await).await;
    assert_eq!(
        (&plain["kind"], &plain["detected"]["type"]),
        (&json!("file"), &json!("file"))
    );
    fails(
        &mut ws,
        "plain-import",
        "import.archive",
        json!({ "repo": "files", "uploadId": plain["uploadId"] }),
        "bad_request",
    )
    .await;
    // The refused upload is still there, to be registered as a file.
    let register = format!(
        "/api/admin/uploads/{}/register",
        plain["uploadId"].as_str().unwrap()
    );
    let body = json!({ "repo": "files", "as": "path", "path": "notes/x.txt" }).to_string();
    let r = s
        .http(reqwest::Method::POST, &register)
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let r = s
        .http(reqwest::Method::POST, &register)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404, "an upload is used once");

    // A package tarball publishes like `npm publish`, once per version.
    ok(&mut ws, "n1", "repo.create", json!({ "name": "pk", "format": "npm", "kind": "hosted" })).await;
    let tgz = {
        let gz = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        let mut b = tar::Builder::new(gz);
        let manifest = br#"{"name":"@acme/ui","version":"1.0.0"}"#;
        let mut h = tar::Header::new_gnu();
        h.set_size(manifest.len() as u64);
        h.set_mode(0o644);
        b.append_data(&mut h, "package/package.json", &manifest[..])
            .unwrap();
        b.into_inner().unwrap().finish().unwrap()
    };
    for expected in [201, 400] {
        let up = resp_json(s.upload(tgz.clone(), "acme-ui-1.0.0.tgz").await).await;
        assert_eq!(up["detected"]["name"], "@acme/ui", "{up}");
        let r = s
            .http(
                reqwest::Method::POST,
                &format!(
                    "/api/admin/uploads/{}/register",
                    up["uploadId"].as_str().unwrap()
                ),
            )
            .body(json!({ "repo": "pk", "as": "npm" }).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), expected);
    }
    let doc = resp_json(
        s.http(reqwest::Method::GET, "/repository/pk/@acme%2fui")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(doc["dist-tags"]["latest"], "1.0.0");
    let up = resp_json(s.upload(b"PK\x03\x04broken".to_vec(), "bad.zip").await).await;
    let (data, _) = ok(
        &mut ws,
        "a3",
        "import.archive",
        json!({ "repo": "files", "uploadId": up["uploadId"] }),
    )
    .await;
    let end = job_end(&mut ws, &data["jobId"]).await;
    assert_eq!(end["state"], "failed", "{end}");
    assert!(end["error"].as_str().is_some());
    // Only hosted repositories; the upload survives a refused command.
    let up = resp_json(s.upload(zip_of(&[]), "e.zip").await).await;
    ok(&mut ws, "a4", "repo.create", json!({ "name": "g", "format": "raw", "kind": "group", "settings": { "group": { "members": ["files"] } } })).await;
    fails(
        &mut ws,
        "a5",
        "import.archive",
        json!({ "repo": "g", "uploadId": up["uploadId"] }),
        "bad_request",
    )
    .await;
    ok(
        &mut ws,
        "a6",
        "import.archive",
        json!({ "repo": "files", "uploadId": up["uploadId"] }),
    )
    .await;
    // Uploads need an admin.
    let r = reqwest::Client::new()
        .post(format!("http://{}/api/admin/uploads", s.addr))
        .body(zip_of(&[]))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn uploading_by_maven_coordinates() {
    let s = start().await;
    let mut ws = s.admin().await;
    ok(
        &mut ws,
        "m0",
        "repo.create",
        json!({ "name": "releases", "format": "maven2", "kind": "hosted" }),
    )
    .await;
    let post = |q: &str, body: &'static str| {
        s.http(
            reqwest::Method::POST,
            &format!("/api/admin/repos/releases/upload/maven?{q}"),
        )
        .body(body)
        .send()
    };
    let r = post(
        "groupId=com.acme&artifactId=tool&version=1.0&generatePom=true",
        "jar-bytes",
    )
    .await
    .unwrap();
    assert_eq!(r.status(), 201);
    assert_eq!(
        resp_json(r).await["paths"],
        json!([
            "com/acme/tool/1.0/tool-1.0.jar",
            "com/acme/tool/1.0/tool-1.0.pom"
        ])
    );
    let pom = s
        .http(
            reqwest::Method::GET,
            "/repository/releases/com/acme/tool/1.0/tool-1.0.pom",
        )
        .send()
        .await
        .unwrap();
    let pom = pom.text().await.unwrap();
    assert!(
        pom.contains("<artifactId>tool</artifactId>") && pom.contains("<packaging>jar</packaging>"),
        "{pom}"
    );
    // The format hooks ran: metadata lists the version.
    let meta = s
        .http(
            reqwest::Method::GET,
            "/repository/releases/com/acme/tool/maven-metadata.xml",
        )
        .send()
        .await
        .unwrap();
    assert!(meta
        .text()
        .await
        .unwrap()
        .contains("<version>1.0</version>"));

    // A classifier gets no pom, and an existing pom is kept.
    let r = post(
        "groupId=com.acme&artifactId=tool&version=1.0&classifier=sources&generatePom=true",
        "src",
    )
    .await
    .unwrap();
    assert_eq!(
        resp_json(r).await["paths"],
        json!(["com/acme/tool/1.0/tool-1.0-sources.jar"])
    );
    let r = post(
        "groupId=com.acme&artifactId=tool&version=1.0&packaging=war&generatePom=true",
        "war",
    )
    .await
    .unwrap();
    assert_eq!(
        resp_json(r).await["paths"],
        json!(["com/acme/tool/1.0/tool-1.0.war"])
    );

    let r = post("groupId=com/acme&artifactId=tool&version=1.0", "x")
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = s
        .http(
            reqwest::Method::POST,
            "/api/admin/repos/files/upload/maven?groupId=a&artifactId=b&version=1",
        )
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400, "files is a raw repository");
}

// ---- console login (session cookie) ----

fn plain_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

/// `POST /api/admin/login`; returns the response.
async fn login(s: &Server, user: &str, password: &str) -> reqwest::Response {
    login_via(s, user, password, None).await
}

/// A login with `X-Forwarded-For: forwarded_for`, as a reverse proxy sends it.
async fn login_via(
    s: &Server,
    user: &str,
    password: &str,
    forwarded_for: Option<&str>,
) -> reqwest::Response {
    let mut req = plain_client().post(format!("http://{}/api/admin/login", s.addr));
    if let Some(xff) = forwarded_for {
        req = req.header("X-Forwarded-For", xff);
    }
    req.header("Content-Type", "application/json")
        .header("X-Requested-With", "goatgan")
        .body(json!({ "username": user, "password": password }).to_string())
        .send()
        .await
        .unwrap()
}

/// The `Set-Cookie` header of a response, and the session value in it.
fn session_of(r: &reqwest::Response) -> (String, String) {
    let set = r.headers()["set-cookie"].to_str().unwrap().to_string();
    let value = set
        .split(';')
        .next()
        .and_then(|kv| kv.strip_prefix("goatgan_session="))
        .unwrap()
        .to_string();
    (set, value)
}

async fn me(s: &Server, session: &str) -> reqwest::Response {
    plain_client()
        .get(format!("http://{}/api/admin/me", s.addr))
        .header("Cookie", format!("goatgan_session={session}"))
        .header("X-Requested-With", "goatgan")
        .send()
        .await
        .unwrap()
}

async fn cookie_ws(s: &Server, session: &str) -> Result<Ws, tungstenite::Error> {
    let cookie = format!("goatgan_session={session}");
    s.connect(
        "goatgan.console.v1",
        &[("Cookie", &cookie), ("Origin", BASE_URL)],
    )
    .await
}

#[tokio::test]
async fn console_page_and_login() {
    let s = start().await;
    let c = plain_client();
    let url = |p: &str| format!("http://{}{p}", s.addr);

    // The page is built in and revalidated on every load; fonts are cached.
    // The root shows visitors the public repositories.
    let r = c.get(url("/")).send().await.unwrap();
    assert_eq!(r.status(), 303);
    assert_eq!(r.headers()["location"], "/browse/");
    let r = c.get(url("/console/")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["cache-control"], "no-cache");
    assert!(r.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("default-src 'self'"));
    assert!(r.text().await.unwrap().contains("console.js"));
    let r = c
        .get(url("/console/fonts/PretendardVariable-1.3.9.woff2"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["content-type"], "font/woff2");
    assert!(r.headers()["cache-control"]
        .to_str()
        .unwrap()
        .contains("immutable"));

    // Wrong password: 401 with an error code, no cookie.
    let r = login(&s, "admin", "not-the-password").await;
    assert_eq!(r.status(), 401);
    assert!(r.headers().get("set-cookie").is_none());
    assert_eq!(resp_json(r).await["code"], "unauthorized");

    // Right password: a session cookie the scripts cannot read.
    let r = login(&s, "admin", &s.password).await;
    assert_eq!(r.status(), 200);
    let (set, session) = session_of(&r);
    for attr in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=43200"] {
        assert!(set.contains(attr), "{set}");
    }
    assert!(!set.contains("Secure"), "plain HTTP base URL: {set}");
    assert_eq!(
        resp_json(r).await,
        json!({ "username": "admin", "role": "admin" })
    );
    let r = me(&s, &session).await;
    assert_eq!(r.status(), 200);
    assert_eq!(resp_json(r).await["username"], "admin");

    // Without a session the console gets 401 but no browser password dialog.
    let r = c
        .get(url("/api/admin/me"))
        .header("X-Requested-With", "goatgan")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert!(r.headers().get("www-authenticate").is_none());

    // The WebSocket accepts the cookie from the server's own origin only.
    let mut ws = cookie_ws(&s, &session).await.unwrap();
    let hello = recv(&mut ws).await;
    assert_eq!(hello["user"], json!({ "name": "admin", "role": "admin" }));
    assert!(hello["formats"]
        .as_array()
        .unwrap()
        .contains(&json!("maven2")));
    let cookie = format!("goatgan_session={session}");
    // A signed-in administrator goes from the root to the console.
    let r = c
        .get(url("/"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["location"], "/console/");
    let evil = [("Cookie", cookie.as_str()), ("Origin", "http://evil.test")];
    assert_eq!(
        status_of(s.connect("goatgan.console.v1", &evil).await.unwrap_err()),
        403
    );
    let no_origin = [("Cookie", cookie.as_str())];
    assert_eq!(
        status_of(
            s.connect("goatgan.console.v1", &no_origin)
                .await
                .unwrap_err()
        ),
        403
    );
    let bogus = [("Cookie", "goatgan_session=bogus"), ("Origin", BASE_URL)];
    assert_eq!(
        status_of(s.connect("goatgan.console.v1", &bogus).await.unwrap_err()),
        401
    );

    // Uploads ride the cookie, but only with the console's CSRF header.
    let put = |csrf: bool| {
        let mut b = c
            .put(url("/repository/files/from-console.txt"))
            .header("Cookie", &cookie)
            .body("hello");
        if csrf {
            b = b.header("X-Requested-With", "goatgan");
        }
        b.send()
    };
    let r = put(false).await.unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(resp_json(r).await["code"], "forbidden");
    assert_eq!(put(true).await.unwrap().status(), 201);
    let r = c
        .get(url("/repository/files/from-console.txt"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.text().await.unwrap(), "hello");
    let r = c
        .post(url("/api/admin/uploads?name=x.zip"))
        .header("Cookie", &cookie)
        .header("X-Requested-With", "goatgan")
        .body(zip_of(&[("a.txt", "a")]))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    // Logging out ends the session and closes the connection made with it.
    let r = c
        .post(url("/api/admin/logout"))
        .header("Cookie", &cookie)
        .header("X-Requested-With", "goatgan")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    assert!(r.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .contains("Max-Age=0"));
    assert_eq!(close_code(&mut ws).await, 4401);
    assert_eq!(me(&s, &session).await.status(), 401);
    assert_eq!(status_of(cookie_ws(&s, &session).await.unwrap_err()), 401);
    // The old cookie now reads as anonymous: no upload.
    assert_eq!(put(true).await.unwrap().status(), 401);
}

#[tokio::test]
async fn only_admins_get_a_console_session() {
    let s = start().await;
    let r = s
        .http(reqwest::Method::POST, "/api/admin/users")
        .header("Content-Type", "application/json")
        .body(
            json!({ "username": "dev", "password": "dev-password", "role": "deployer" })
                .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let r = login(&s, "dev", "dev-password").await;
    assert_eq!(r.status(), 403);
    assert!(r.headers().get("set-cookie").is_none());
    assert_eq!(resp_json(r).await["code"], "forbidden");

    // An admin's session stops working for the console once demoted.
    let r = s
        .http(reqwest::Method::PUT, "/api/admin/users/dev")
        .header("Content-Type", "application/json")
        .body(json!({ "role": "admin" }).to_string())
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());
    let (_, session) = session_of(&login(&s, "dev", "dev-password").await);
    let mut ws = cookie_ws(&s, &session).await.unwrap();
    recv(&mut ws).await;
    let r = s
        .http(reqwest::Method::PUT, "/api/admin/users/dev")
        .header("Content-Type", "application/json")
        .body(json!({ "role": "user_manager" }).to_string())
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());
    assert_eq!(close_code(&mut ws).await, 4401);
    assert_eq!(me(&s, &session).await.status(), 403);
    assert_eq!(status_of(cookie_ws(&s, &session).await.unwrap_err()), 403);
    // Nor does the cookie carry the new role's rights over REST.
    let by_cookie = |method: reqwest::Method, path: &str| {
        plain_client()
            .request(method, format!("http://{}{path}", s.addr))
            .header("Cookie", format!("goatgan_session={session}"))
            .header("X-Requested-With", "goatgan")
            .header("Content-Type", "application/json")
    };
    let r = by_cookie(reqwest::Method::GET, "/api/admin/users")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = by_cookie(reqwest::Method::PUT, "/api/admin/users/dev")
        .body(json!({ "email": "kept-cookie@example.test" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
}

#[tokio::test]
async fn a_ticket_issued_before_a_revocation_opens_nothing() {
    let s = start().await;
    let r = s
        .http(reqwest::Method::POST, "/api/admin/users")
        .header("Content-Type", "application/json")
        .body(json!({ "username": "ops", "password": "ops-password", "role": "admin" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let protocols = |t: Value| {
        format!(
            "goatgan.console.v1, ticket.{}",
            t["ticket"].as_str().unwrap()
        )
    };
    let ops = plain_client()
        .post(format!("http://{}/api/console/ticket", s.addr))
        .basic_auth("ops", Some("ops-password"));
    let demoted = protocols(body_json(ops).await);
    let admin = protocols(body_json(s.http(reqwest::Method::POST, "/api/console/ticket")).await);
    let r = s
        .http(reqwest::Method::PUT, "/api/admin/users/ops")
        .header("Content-Type", "application/json")
        .body(json!({ "role": "reader" }).to_string())
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());
    let mut ws = s.connect(&demoted, &[]).await.unwrap();
    assert_eq!(close_code(&mut ws).await, 4401);
    // Someone else's ticket still works.
    let mut ws = s.connect(&admin, &[]).await.unwrap();
    assert_eq!(recv(&mut ws).await["type"], "hello");
}

#[tokio::test]
async fn a_password_change_ends_console_sessions() {
    let s = start().await;
    let r = s
        .http(reqwest::Method::POST, "/api/admin/users")
        .header("Content-Type", "application/json")
        .body(json!({ "username": "ops", "password": "ops-password", "role": "admin" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let (_, session) = session_of(&login(&s, "ops", "ops-password").await);
    let mut by_cookie = cookie_ws(&s, &session).await.unwrap();
    recv(&mut by_cookie).await;
    let mut by_password = s
        .connect(
            "goatgan.console.v1",
            &[("Authorization", &basic_for("ops", "ops-password"))],
        )
        .await
        .unwrap();
    recv(&mut by_password).await;
    // Someone else's connection stays.
    let mut admin = s.admin().await;

    let (_, _) = ok(
        &mut admin,
        "pw",
        "users.update",
        json!({ "username": "ops", "password": "new-ops-password" }),
    )
    .await;
    assert_eq!(close_code(&mut by_cookie).await, 4401);
    assert_eq!(close_code(&mut by_password).await, 4401);
    assert_eq!(me(&s, &session).await.status(), 401);
    let r = login(&s, "ops", "new-ops-password").await;
    assert_eq!(r.status(), 200);
    ok(&mut admin, "still-here", "network.probe", json!({})).await;
}

#[tokio::test]
async fn failed_logins_are_throttled() {
    let s = start().await;
    // Five free failures; the sixth makes the client wait a second (then 2 s, 4 s …).
    for _ in 0..6 {
        let r = login(&s, "admin", "wrong-password").await;
        assert_eq!(r.status(), 401);
    }
    // While it waits, even the right password is refused without a check.
    let r = login(&s, "admin", &s.password).await;
    assert_eq!(r.status(), 429);
    let wait: u64 = r.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(wait, 1);
    assert_eq!(resp_json(r).await["code"], "throttled");
    // Other user names from the same client are not held up.
    assert_eq!(login(&s, "nobody", "wrong-password").await.status(), 401);
    tokio::time::sleep(Duration::from_secs(wait)).await;
    assert_eq!(login(&s, "admin", &s.password).await.status(), 200);
}

#[tokio::test]
async fn failed_basic_passwords_are_throttled_with_console_logins() {
    let s = start_with("trustedProxies: [\"127.0.0.0/8\"]").await;
    let get = |auth: String, client: &str| {
        plain_client()
            .get(format!("http://{}/repository/files/a.txt", s.addr))
            .header("Authorization", auth)
            .header("X-Forwarded-For", client)
            .send()
    };
    let wrong = basic_for("admin", "wrong-password");
    let right = basic_for("admin", &s.password);
    for _ in 0..3 {
        assert_eq!(
            get(wrong.clone(), "198.51.100.1").await.unwrap().status(),
            401
        );
    }
    // Console logins and Basic count together: three more make six.
    for _ in 0..3 {
        let r = login_via(&s, "admin", "wrong-password", Some("198.51.100.1")).await;
        assert_eq!(r.status(), 401);
    }
    let r = get(right.clone(), "198.51.100.1").await.unwrap();
    assert_eq!(r.status(), 429);
    assert_eq!(r.headers()["retry-after"], "1");
    let r = login_via(&s, "admin", &s.password, Some("198.51.100.1")).await;
    assert_eq!(r.status(), 429);
    // The console ticket endpoint takes Basic too, and is held up the same way.
    let r = plain_client()
        .post(format!("http://{}/api/console/ticket", s.addr))
        .header("Authorization", right.clone())
        .header("X-Forwarded-For", "198.51.100.1")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 429);
    // Another client is not held up, and the wait runs out.
    assert_eq!(
        get(right.clone(), "198.51.100.2").await.unwrap().status(),
        404
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(get(right, "198.51.100.1").await.unwrap().status(), 404);
}

#[tokio::test]
async fn guesses_sent_at_once_are_throttled_together() {
    let s = start().await;
    let burst: Vec<_> = (0..30)
        .map(|_| login(&s, "admin", "wrong-password"))
        .collect();
    let statuses: Vec<u16> = futures::future::join_all(burst)
        .await
        .iter()
        .map(|r| r.status().as_u16())
        .collect();
    let checked = statuses.iter().filter(|&&c| c == 401).count();
    assert_eq!(checked, 6, "{statuses:?}");
    assert_eq!(statuses.iter().filter(|&&c| c == 429).count(), 24);
}

#[tokio::test]
async fn right_passwords_sent_at_once_are_all_let_in() {
    let s = start().await;
    let burst: Vec<_> = (0..30).map(|_| login(&s, "admin", &s.password)).collect();
    let statuses: Vec<u16> = futures::future::join_all(burst)
        .await
        .iter()
        .map(|r| r.status().as_u16())
        .collect();
    assert!(statuses.iter().all(|&c| c == 200), "{statuses:?}");
}

#[tokio::test]
async fn an_ipv6_network_and_padded_names_are_one_client_and_user() {
    let s = start_with("trustedProxies: [\"127.0.0.0/8\"]").await;
    for i in 0..6 {
        let from = format!("2001:db8:7:7::{:x}", i + 1);
        let name = format!("admin{}", " ".repeat(i));
        let r = login_via(&s, &name, "wrong-password", Some(&from)).await;
        assert_eq!(r.status(), 401);
    }
    let r = login_via(&s, "admin", &s.password, Some("2001:db8:7:7:ffff::9")).await;
    assert_eq!(r.status(), 429);
    let r = login_via(&s, "admin", &s.password, Some("2001:db8:7:8::1")).await;
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn forged_forwarded_for_is_ignored_by_default() {
    let s = start().await;
    // Nobody is trusted: a new X-Forwarded-For on every try changes nothing.
    for i in 0..6 {
        let xff = format!("198.51.100.{i}");
        let r = login_via(&s, "admin", "wrong-password", Some(&xff)).await;
        assert_eq!(r.status(), 401);
    }
    let r = login_via(&s, "admin", &s.password, Some("203.0.113.9")).await;
    assert_eq!(r.status(), 429);
}

#[tokio::test]
async fn clients_behind_a_trusted_proxy_are_throttled_apart() {
    // The test client connects from 127.0.0.1, standing in for the proxy.
    let s = start_with("trustedProxies: [\"127.0.0.0/8\"]").await;
    for _ in 0..6 {
        // What the client sent is on the left; the proxy appended what it saw.
        let r = login_via(
            &s,
            "admin",
            "wrong-password",
            Some("10.9.9.9, 198.51.100.1"),
        )
        .await;
        assert_eq!(r.status(), 401);
    }
    let r = login_via(&s, "admin", &s.password, Some("198.51.100.1")).await;
    assert_eq!(r.status(), 429);
    // Another administrator behind the same proxy is not held up.
    let r = login_via(&s, "admin", &s.password, Some("198.51.100.2")).await;
    assert_eq!(r.status(), 200);
    // Nor is a request that did not come through the proxy chain (the peer itself).
    assert_eq!(login(&s, "admin", &s.password).await.status(), 200);

    // The audit log names the client, not the proxy.
    let audit = body_json(s.http(reqwest::Method::GET, "/api/admin/audit")).await;
    let targets: Vec<&str> = audit
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["action"] == "console.login")
        .map(|e| e["target"].as_str().unwrap())
        .collect();
    assert_eq!(targets, ["127.0.0.1", "198.51.100.2"]);
}

/// `blobs.verify` runs as a job on the `jobs` topic and reports a blob whose
/// content no longer hashes to its address.
#[tokio::test]
async fn blob_verification_runs_as_a_job() {
    let s = start().await;
    let mut ws = s.admin().await;
    subscribe(&mut ws, &["jobs"]).await;
    let r = s
        .http(reqwest::Method::PUT, "/repository/files/a.txt")
        .body("intact")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"intact"));
    let file = s
        ._dir
        .path()
        .join("blobs")
        .join(&sha[..2])
        .join(&sha[2..4])
        .join(&sha);
    let mut perm = std::fs::metadata(&file).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    std::fs::set_permissions(&file, perm).unwrap();
    std::fs::write(&file, "rotten").unwrap();

    let (data, _) = ok(&mut ws, "v1", "blobs.verify", json!({})).await;
    let end = job_end(&mut ws, &data["jobId"]).await;
    assert_eq!(
        (end["name"].as_str(), end["state"].as_str()),
        (Some("blobs.verify"), Some("done")),
        "{end}"
    );
    assert_eq!(end["result"]["corrupt"], 1, "{end}");
    assert_eq!(end["result"]["bad"][0]["assets"], json!(["files/a.txt"]));
}

#[tokio::test]
async fn kept_token_values_show_again_after_the_password() {
    let s = start().await;
    let mut ws = s.admin().await;
    subscribe(&mut ws, &["tokens", "audit"]).await;

    let (data, evs) = ok(
        &mut ws,
        "k1",
        "tokens.create",
        json!({ "username": "admin", "name": "agent-ops", "scopes": ["read"], "keep": true }),
    )
    .await;
    let token = data["token"].as_str().unwrap().to_string();
    let id = data["id"].as_i64().unwrap();
    assert_eq!(
        find(&evs, "tokens", "upsert")["data"]["token"]["kept"],
        true
    );
    assert!(evs.iter().all(|m| !m.to_string().contains(&token)));
    // The database files (WAL included) hold the value only sealed.
    for f in std::fs::read_dir(s._dir.path()).unwrap() {
        let f = f.unwrap();
        if f.file_name().to_string_lossy().starts_with("goatgan.db") {
            let bytes = std::fs::read(f.path()).unwrap();
            assert!(!bytes.windows(token.len()).any(|w| w == token.as_bytes()));
        }
    }
    assert!(s._dir.path().join("token.key").exists());

    // The password is asked again; a wrong one is refused.
    fails(
        &mut ws,
        "k2",
        "tokens.reveal",
        json!({ "id": id, "password": "wrong" }),
        "forbidden",
    )
    .await;
    let (data, evs) = ok(
        &mut ws,
        "k3",
        "tokens.reveal",
        json!({ "id": id, "password": s.password }),
    )
    .await;
    assert_eq!(data["token"], token.as_str());
    let audit = evs.iter().find(|m| is_event(m, "audit")).unwrap();
    assert_eq!(audit["data"]["action"], "token.reveal");
    assert_eq!(audit["data"]["target"], "admin / agent-ops");
    assert!(!audit.to_string().contains(&token));

    // The shown value still works.
    let r = reqwest::Client::new()
        .get(format!("http://{}/api/admin/repos", s.addr))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_ne!(r.status(), 401);

    // A token that was not kept has nothing to show.
    let (data, evs) = ok(
        &mut ws,
        "k4",
        "tokens.create",
        json!({ "username": "admin", "name": "ci", "scopes": ["read"] }),
    )
    .await;
    assert_eq!(
        find(&evs, "tokens", "upsert")["data"]["token"]["kept"],
        false
    );
    fails(
        &mut ws,
        "k5",
        "tokens.reveal",
        json!({ "id": data["id"], "password": s.password }),
        "not_found",
    )
    .await;

    // A console connected with a token does not read token values.
    let (admin_tok, _) = ok(
        &mut ws,
        "k6",
        "tokens.create",
        json!({ "username": "admin", "name": "console", "scopes": ["admin"] }),
    )
    .await;
    let bearer = format!("Bearer {}", admin_tok["token"].as_str().unwrap());
    let mut by_token = s
        .connect("goatgan.console.v1", &[("Authorization", &bearer)])
        .await
        .unwrap();
    assert_eq!(recv(&mut by_token).await["type"], "hello");
    fails(
        &mut by_token,
        "k7",
        "tokens.reveal",
        json!({ "id": id, "password": s.password }),
        "forbidden",
    )
    .await;

    // Revoking takes the kept value with it.
    ok(&mut ws, "k8", "tokens.revoke", json!({ "id": id })).await;
    fails(
        &mut ws,
        "k9",
        "tokens.reveal",
        json!({ "id": id, "password": s.password }),
        "not_found",
    )
    .await;
}

#[tokio::test]
async fn deleting_a_group_member_takes_it_out_of_its_groups() {
    let s = start().await;
    let mut ws = s.admin().await;
    let repo = |name: &str, kind: &str, settings: Value| {
        json!({ "name": name, "format": "raw", "kind": kind, "settings": settings })
    };
    let group = |members: &[&str]| json!({ "group": { "members": members } });
    for (id, args) in [
        ("c1", repo("m1", "hosted", json!({}))),
        ("c2", repo("m2", "hosted", json!({}))),
        ("c3", repo("single", "group", group(&["m1"]))),
        ("c4", repo("pair", "group", group(&["m1", "m2"]))),
    ] {
        ok(&mut ws, id, "repo.create", args).await;
    }
    let detach = json!({ "name": "m1", "detach": true });
    // A group is never left without members.
    fails(&mut ws, "d1", "repo.delete", detach.clone(), "conflict").await;
    ok(&mut ws, "d2", "repo.delete", json!({ "name": "single" })).await;
    ok(&mut ws, "d3", "repo.delete", detach).await;
    let r = s
        .http(reqwest::Method::GET, "/api/admin/repos/pair")
        .send()
        .await
        .unwrap();
    let pair = resp_json(r).await;
    assert_eq!(pair["settings"]["group"]["members"], json!(["m2"]));
}
