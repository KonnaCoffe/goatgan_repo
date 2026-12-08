//! `/mcp` (docs/architecture.md, 13): who gets in, which tools each token
//! sees, and that tools act like the console and REST.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use goatgan_server::config::Config;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const ADMIN_PASSWORD: &str = "Admin-password-1";

struct Env {
    app: axum::Router,
    admin: String,
    _dir: tempfile::TempDir,
}

fn basic(user: &str, pass: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    format!("Basic {}", b64.encode(format!("{user}:{pass}")))
}

/// A server with raw hosted repositories `a` and `b`, two files in `a`, and
/// users `ops` (system_manager) and `dev` (deployer).
async fn setup(destructive: bool) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "server: {{ baseUrl: 'http://repo.example:8081' }}\ndata: {{ dir: '{}' }}\nnetwork: {{ mode: offline }}\nmcp: {{ destructive: {destructive} }}\n",
        dir.path().display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc, &cfg));
    let mut e = Env {
        app,
        admin: basic("admin", ADMIN_PASSWORD),
        _dir: dir,
    };
    e.admin = e.token("admin", &["admin"]).await;
    for name in ["a", "b"] {
        e.rest(
            "POST",
            "/api/admin/repos",
            json!({ "name": name, "format": "raw", "kind": "hosted" }),
        )
        .await;
    }
    for f in ["old/x.txt", "old/y.txt", "keep.txt"] {
        e.rest("PUT", &format!("/repository/a/{f}"), json!(f)).await;
    }
    for (user, role) in [("ops", "system_manager"), ("dev", "deployer")] {
        e.rest(
            "POST",
            "/api/admin/users",
            json!({ "username": user, "password": format!("{user}-password-1"), "role": role }),
        )
        .await;
    }
    e
}

impl Env {
    async fn send(&self, req: Request<Body>) -> (StatusCode, Value) {
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, value)
    }

    /// A REST call as the admin that must succeed.
    async fn rest(&self, method: &str, uri: &str, body: Value) -> Value {
        let body = match body {
            Value::String(s) => Body::from(s),
            v => Body::from(v.to_string()),
        };
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("authorization", &self.admin)
            .body(body)
            .unwrap();
        let (s, v) = self.send(req).await;
        assert!(s.is_success(), "{method} {uri}: {s} {v}");
        v
    }

    async fn token(&self, user: &str, scopes: &[&str]) -> String {
        let v = self
            .rest(
                "POST",
                &format!("/api/admin/users/{user}/tokens"),
                json!({ "name": "agent-test", "scopes": scopes }),
            )
            .await;
        format!("Bearer {}", v["token"].as_str().unwrap())
    }

    /// One JSON-RPC request to `/mcp`.
    async fn rpc_with(
        &self,
        auth: Option<&str>,
        origin: Option<&str>,
        method: &str,
        params: Value,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("host", "repo.example:8081")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18");
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        if let Some(o) = origin {
            req = req.header("origin", o);
        }
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        self.send(req.body(Body::from(body.to_string())).unwrap())
            .await
    }

    async fn rpc(&self, auth: &str, method: &str, params: Value) -> Value {
        let (s, v) = self.rpc_with(Some(auth), None, method, params).await;
        assert_eq!(s, StatusCode::OK, "{method}: {v}");
        assert!(v.get("error").is_none(), "{method}: {v}");
        v["result"].clone()
    }

    async fn tools(&self, auth: &str) -> Vec<String> {
        let r = self.rpc(auth, "tools/list", json!({})).await;
        let mut names: Vec<String> = r["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        names.sort();
        names
    }

    /// `tools/call`: `Ok(structured result)` or `Err(error code)`.
    async fn call(&self, auth: &str, name: &str, args: Value) -> Result<Value, String> {
        let r = self
            .rpc(
                auth,
                "tools/call",
                json!({ "name": name, "arguments": args }),
            )
            .await;
        let out = r["structuredContent"].clone();
        if r["isError"] == json!(true) {
            Err(out["code"].as_str().unwrap_or_default().to_string())
        } else {
            Ok(out)
        }
    }

    async fn audit_actions(&self) -> Vec<String> {
        let v = self
            .rest("GET", "/api/admin/audit?limit=50", Value::Null)
            .await;
        v.as_array()
            .unwrap()
            .iter()
            .map(|e| e["action"].as_str().unwrap().to_string())
            .collect()
    }
}

#[tokio::test]
async fn only_tokens_from_no_browser_or_the_own_origin_get_in() {
    let e = setup(false).await;
    let (s, _) = e.rpc_with(None, None, "tools/list", json!({})).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let password = basic("admin", ADMIN_PASSWORD);
    let (s, _) = e
        .rpc_with(Some(&password), None, "tools/list", json!({}))
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "passwords are not taken");
    let (s, _) = e
        .rpc_with(Some("Bearer goatgan_nope"), None, "tools/list", json!({}))
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = e
        .rpc_with(
            Some(&e.admin),
            Some("http://evil.example"),
            "tools/list",
            json!({}),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, v) = e
        .rpc_with(
            Some(&e.admin),
            Some("http://repo.example:8081"),
            "tools/list",
            json!({}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn tools_follow_role_and_scopes() {
    let e = setup(false).await;
    let reader = e.token("dev", &["repo:a:read"]).await;
    assert_eq!(
        e.tools(&reader).await,
        ["assets.list", "repos.list", "search"]
    );

    let ops = e.token("ops", &["read", "system:read"]).await;
    let seen = e.tools(&ops).await;
    for t in [
        "audit.query",
        "jobs.get",
        "jobs.list",
        "network.status",
        "repos.get",
    ] {
        assert!(seen.contains(&t.to_string()), "{t} in {seen:?}");
    }
    for t in [
        "rules.reload",
        "network.probe",
        "libraries.importBundle",
        "repo.setActive",
    ] {
        assert!(!seen.contains(&t.to_string()), "{t} in {seen:?}");
    }

    let admin = e.tools(&e.admin).await;
    assert!(admin.contains(&"libraries.importBundle".to_string()));
    assert!(admin.contains(&"libraries.prefetch".to_string()));
    assert!(
        !admin.contains(&"libraries.delete".to_string()),
        "mcp.destructive is off"
    );

    // Listed or not, a call needs the permission.
    assert_eq!(
        e.call(&reader, "rules.reload", json!({})).await,
        Err("forbidden".into())
    );
    assert_eq!(
        e.call(&ops, "jobs.list", json!({})).await.unwrap()["jobs"],
        json!([])
    );
    assert_eq!(
        e.call(
            &e.admin,
            "libraries.delete",
            json!({ "repo": "a", "prefix": "old/" })
        )
        .await,
        Err("forbidden".into())
    );
}

#[tokio::test]
async fn read_tools_answer_what_the_token_reaches() {
    let e = setup(false).await;
    let reader = e.token("dev", &["repo:a:read"]).await;
    let repos = e.call(&reader, "repos.list", json!({})).await.unwrap();
    let names: Vec<&str> = repos["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a"]);

    let top = e
        .call(&reader, "assets.list", json!({ "repo": "a" }))
        .await
        .unwrap();
    let entries: Vec<&str> = top["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["name"].as_str().unwrap())
        .collect();
    assert_eq!(entries, ["old", "keep.txt"]);
    assert_eq!(
        e.call(&reader, "assets.list", json!({ "repo": "b" })).await,
        Err("forbidden".into())
    );
    assert_eq!(
        e.call(&reader, "assets.list", json!({ "repo": "a", "extra": 1 }))
            .await,
        Err("bad_request".into())
    );
    e.call(
        &e.admin,
        "repo.setActive",
        json!({ "name": "a", "active": false }),
    )
    .await
    .unwrap();
    assert_eq!(
        e.call(&reader, "assets.list", json!({ "repo": "a" })).await,
        Err("conflict".into()),
        "a disabled repository lists nothing"
    );
}

#[tokio::test]
async fn folder_listing_is_bounded() {
    let e = setup(false).await;
    for i in 0..1001 {
        e.rest("PUT", &format!("/repository/b/many/f{i:04}"), json!("x"))
            .await;
    }
    let reader = e.token("dev", &["repo:b:read"]).await;
    let out = e
        .call(
            &reader,
            "assets.list",
            json!({ "repo": "b", "prefix": "many" }),
        )
        .await
        .unwrap();
    let entries = out["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1000);
    assert_eq!(entries[999]["name"], "f0999");
    assert_eq!(out["truncated"], true);
    let top = e
        .call(&reader, "assets.list", json!({ "repo": "b" }))
        .await
        .unwrap();
    assert_eq!(top["truncated"], false);
    assert_eq!(top["entries"][0]["count"], 1001);
}

#[tokio::test]
async fn changes_leave_the_same_audit_records_as_rest() {
    let e = setup(false).await;
    let out = e
        .call(
            &e.admin,
            "repo.setActive",
            json!({ "name": "b", "active": false }),
        )
        .await
        .unwrap();
    assert_eq!(out["active"], json!(false));
    assert!(e
        .audit_actions()
        .await
        .contains(&"repo.disable".to_string()));

    let job = e.call(&e.admin, "network.probe", json!({})).await.unwrap();
    assert_eq!(job["offline"], json!(true));

    e.rest(
        "POST",
        "/api/admin/repos",
        json!({ "name": "up", "format": "raw", "kind": "proxy", "settings": { "proxy": { "url": "http://127.0.0.1:9/" } } }),
    )
    .await;
    assert_eq!(
        e.call(
            &e.admin,
            "libraries.prefetch",
            json!({ "repo": "up", "paths": ["x.txt"] })
        )
        .await,
        Err("unavailable".into()),
        "nothing is fetched while offline"
    );
    assert_eq!(
        e.call(
            &e.admin,
            "libraries.prefetch",
            json!({ "repo": "a", "paths": ["x.txt"] })
        )
        .await,
        Err("bad_request".into())
    );
}

#[tokio::test]
async fn delete_takes_two_calls_and_the_previewed_files() {
    let e = setup(true).await;
    let dev = e
        .token("ops", &["repo:a:read", "repo:a:write", "repo:a:edit"])
        .await;
    assert!(e
        .tools(&dev)
        .await
        .contains(&"libraries.delete".to_string()));

    let plan = e
        .call(
            &dev,
            "libraries.delete",
            json!({ "repo": "a", "prefix": "old" }),
        )
        .await
        .unwrap();
    assert_eq!(plan["count"], json!(2));
    let confirm = plan["confirm"].as_str().unwrap().to_string();
    let listed = e
        .call(&dev, "assets.list", json!({ "repo": "a", "prefix": "old" }))
        .await
        .unwrap();
    assert_eq!(
        listed["entries"].as_array().unwrap().len(),
        2,
        "the preview deleted nothing"
    );

    assert_eq!(
        e.call(
            &dev,
            "libraries.delete",
            json!({ "repo": "a", "prefix": "old", "confirm": "0".repeat(64) })
        )
        .await,
        Err("conflict".into())
    );
    // The same confirm for other files is refused too.
    assert_eq!(
        e.call(
            &dev,
            "libraries.delete",
            json!({ "repo": "a", "paths": ["keep.txt"], "confirm": confirm })
        )
        .await,
        Err("conflict".into())
    );

    let done = e
        .call(
            &dev,
            "libraries.delete",
            json!({ "repo": "a", "prefix": "old", "confirm": confirm }),
        )
        .await
        .unwrap();
    assert_eq!(done["removed"], json!(2));
    let top = e
        .call(&dev, "assets.list", json!({ "repo": "a" }))
        .await
        .unwrap();
    assert_eq!(top["entries"].as_array().unwrap().len(), 1);
    let actions = e.audit_actions().await;
    assert_eq!(actions.iter().filter(|a| *a == "asset.delete").count(), 2);

    // Without the write scope the tool is neither offered nor callable.
    let ro = e.token("ops", &["repo:a:read", "repo:a:edit"]).await;
    assert!(!e.tools(&ro).await.contains(&"libraries.delete".to_string()));
    assert_eq!(
        e.call(
            &ro,
            "libraries.delete",
            json!({ "repo": "a", "paths": ["keep.txt"] })
        )
        .await,
        Err("forbidden".into())
    );
}

#[tokio::test]
async fn resources_are_the_api_and_the_rule_sets() {
    let e = setup(false).await;
    let ops = e.token("ops", &["read", "system:read"]).await;
    let list = e.rpc(&ops, "resources/list", json!({})).await;
    let uris: Vec<&str> = list["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert!(uris.contains(&"goatgan://openapi.json"), "{uris:?}");
    assert!(
        uris.contains(&"goatgan://formats/builtin/maven2.yaml"),
        "{uris:?}"
    );

    let doc = e
        .rpc(
            &ops,
            "resources/read",
            json!({ "uri": "goatgan://openapi.json" }),
        )
        .await;
    let text = doc["contents"][0]["text"].as_str().unwrap();
    assert!(text.contains("\"openapi\""));
    let (_, v) = e
        .rpc_with(
            Some(&ops),
            None,
            "resources/read",
            json!({ "uri": "goatgan://formats/extra/../../etc/passwd" }),
        )
        .await;
    assert!(v.get("error").is_some(), "{v}");
}

#[tokio::test]
async fn importing_a_bundle_needs_what_rest_needs() {
    let e = setup(false).await;
    let args = json!({ "file": "ghost.tar", "create": true });
    for scopes in [
        &["system:edit"][..],
        &["system:edit", "write"][..],
        &["system:edit", "repo:create"][..],
    ] {
        let token = e.token("admin", scopes).await;
        assert_eq!(
            e.call(&token, "libraries.importBundle", args.clone()).await,
            Err("forbidden".into()),
            "{scopes:?}"
        );
    }
    let token = e
        .token("admin", &["system:edit", "write", "repo:create"])
        .await;
    assert_eq!(
        e.call(&token, "libraries.importBundle", args).await,
        Err("not_found".into())
    );
}
