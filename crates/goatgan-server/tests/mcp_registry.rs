//! MCP server catalogs end to end: storing server.json files, the registry
//! read API, groups and console uploads.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use goatgan_server::config::Config;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const ADMIN_PASSWORD: &str = "Admin-password-1";
const HOST: &str = "goatgan.test";
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

fn server(name: &str, version: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "name": name,
        "description": format!("The {name} server"),
        "version": version,
        "packages": [{ "registryType": "npm", "identifier": "@acme/weather", "version": version,
                       "transport": { "type": "stdio" },
                       "environmentVariables": [{ "name": "WEATHER_KEY", "isSecret": true, "isRequired": true }] }],
        "remotes": [{ "type": "streamable-http", "url": "https://mcp.example.com/weather" }],
    }))
    .unwrap()
}

struct Env {
    app: axum::Router,
    admin: String,
    _dir: tempfile::TempDir,
}

impl Env {
    async fn call(
        &self,
        method: &str,
        uri: &str,
        auth: bool,
        ct: Option<&str>,
        body: impl Into<Body>,
    ) -> (StatusCode, Vec<u8>) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", HOST);
        if auth {
            req = req.header("authorization", &self.admin);
        }
        if let Some(ct) = ct {
            req = req.header("content-type", ct);
        }
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body.into()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let body = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, body)
    }
}

async fn setup() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let cfg = format!(
        r#"
data: {{ dir: '{data}' }}
network: {{ mode: online }}
repositories:
  - {{ name: mcp, format: mcp-registry, kind: hosted }}
  - {{ name: mcp-team, format: mcp-registry, kind: hosted }}
  - name: mcp-all
    format: mcp-registry
    kind: group
    group: {{ members: [mcp, mcp-team] }}
"#,
        data = dir.path().display(),
    );
    let cfg: Config = serde_yaml::from_str(&cfg).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let admin = format!("Basic {}", B64.encode(format!("admin:{ADMIN_PASSWORD}")));
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc, &cfg));
    Env {
        app,
        admin,
        _dir: dir,
    }
}

impl Env {
    async fn json(&self, uri: &str) -> (StatusCode, Value) {
        let (s, b) = self.call("GET", uri, true, None, Body::empty()).await;
        (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    async fn put(&self, repo: &str, name: &str, version: &str) -> StatusCode {
        let uri = format!("/repository/{repo}/servers/{name}/{version}/server.json");
        self.call("PUT", &uri, true, None, server(name, version))
            .await
            .0
    }
}

fn versions(v: &Value) -> Vec<String> {
    v["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            format!(
                "{} {}",
                e["server"]["name"].as_str().unwrap(),
                e["server"]["version"].as_str().unwrap()
            )
        })
        .collect()
}

#[tokio::test]
async fn hosted_catalogs() {
    let e = setup().await;
    let (s, v) = e.json("/repository/mcp/v0.1/servers").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, json!({ "servers": [], "metadata": { "count": 0 } }));

    assert_eq!(
        e.put("mcp", "io.github.acme/weather", "1.0.0").await,
        StatusCode::CREATED
    );
    assert_eq!(
        e.put("mcp", "io.github.acme/weather", "1.2.0").await,
        StatusCode::CREATED
    );
    assert_eq!(
        e.put("mcp", "com.example/notes", "0.1.0").await,
        StatusCode::CREATED
    );
    let (s, b) = e
        .call(
            "PUT",
            "/repository/mcp/servers/io.github.acme/weather/9.0.0/server.json",
            true,
            None,
            server("io.github.acme/weather", "1.3.0"),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&b)
        .contains("belongs at servers/io.github.acme/weather/1.3.0/server.json"));
    let mut bad: Value =
        serde_json::from_slice(&server("io.github.acme/weather", "1.4.0")).unwrap();
    bad["description"] = json!("");
    let (s, _) = e
        .call(
            "PUT",
            "/repository/mcp/servers/io.github.acme/weather/1.4.0/server.json",
            true,
            None,
            bad.to_string(),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // The same version with other contents is refused.
    let mut changed: Value =
        serde_json::from_slice(&server("io.github.acme/weather", "1.0.0")).unwrap();
    changed["description"] = json!("Changed");
    let (s, _) = e
        .call(
            "PUT",
            "/repository/mcp/servers/io.github.acme/weather/1.0.0/server.json",
            true,
            None,
            changed.to_string(),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    // The catalog document is the server's own.
    let (s, _) = e
        .call("PUT", "/repository/mcp/index.json", true, None, "{}")
        .await;
    assert!(s.is_client_error(), "{s}");

    let (_, v) = e.json("/repository/mcp/v0.1/servers").await;
    assert_eq!(
        versions(&v),
        [
            "com.example/notes 0.1.0",
            "io.github.acme/weather 1.0.0",
            "io.github.acme/weather 1.2.0"
        ]
    );
    let meta = &v["servers"][2]["_meta"]["io.modelcontextprotocol.registry/official"];
    assert_eq!(meta["status"], "active");
    assert_eq!(meta["isLatest"], true);
    assert!(meta["publishedAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        v["servers"][2]["server"]["packages"][0]["environmentVariables"][0]["name"],
        "WEATHER_KEY"
    );

    let (_, v) = e
        .json("/repository/mcp/v0.1/servers?version=latest&search=weather")
        .await;
    assert_eq!(versions(&v), ["io.github.acme/weather 1.2.0"]);
    let (_, v) = e.json("/repository/mcp/v0.1/servers?limit=2").await;
    let cursor = v["metadata"]["nextCursor"].as_str().unwrap().to_string();
    let (_, v) = e
        .json(&format!(
            "/repository/mcp/v0.1/servers?limit=2&cursor={}",
            cursor.replace('/', "%2F")
        ))
        .await;
    assert_eq!(versions(&v), ["io.github.acme/weather 1.2.0"]);
    let (s, _) = e.json("/repository/mcp/v0.1/servers?limit=500").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let (s, v) = e
        .json("/repository/mcp/v0.1/servers/io.github.acme%2Fweather/versions/latest")
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["server"]["version"], "1.2.0");
    let (_, v) = e
        .json("/repository/mcp/v0.1/servers/io.github.acme%2Fweather/versions")
        .await;
    assert_eq!(v["metadata"]["count"], 2);
    let (s, v) = e
        .json("/repository/mcp/v0.1/servers/io.github.acme%2Fother/versions")
        .await;
    assert_eq!(
        (s, v),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Server not found" })
        )
    );
    let (s, _) = e
        .call("POST", "/repository/mcp/v0.1/servers", true, None, "{}")
        .await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    let (s, _) = e
        .call(
            "GET",
            "/repository/mcp/v0.1/servers",
            false,
            None,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let (s, b) = e
        .call(
            "GET",
            "/api/browse/repos/mcp/projects",
            true,
            None,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b).contains("The io.github.acme/weather server"));

    // Deleting a version takes it out, and the next one becomes the latest.
    let (s, _) = e
        .call(
            "DELETE",
            "/repository/mcp/servers/io.github.acme/weather/1.2.0/server.json",
            true,
            None,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, v) = e
        .json("/repository/mcp/v0.1/servers/io.github.acme%2Fweather/versions/latest")
        .await;
    assert_eq!(v["server"]["version"], "1.0.0");
}

#[tokio::test]
async fn groups() {
    let e = setup().await;
    assert_eq!(
        e.put("mcp", "io.github.acme/weather", "1.0.0").await,
        StatusCode::CREATED
    );
    assert_eq!(
        e.put("mcp-team", "io.github.acme/weather", "2.0.0").await,
        StatusCode::CREATED
    );
    assert_eq!(
        e.put("mcp-team", "com.example/notes", "0.1.0").await,
        StatusCode::CREATED
    );
    // A server belongs to the first member that has it.
    let (_, v) = e.json("/repository/mcp-all/v0.1/servers").await;
    assert_eq!(
        versions(&v),
        ["com.example/notes 0.1.0", "io.github.acme/weather 1.0.0"]
    );
    let (_, v) = e
        .json("/repository/mcp-all/v0/servers/io.github.acme%2Fweather/versions/latest")
        .await;
    assert_eq!(v["server"]["version"], "1.0.0");
}

#[tokio::test]
async fn console_uploads() {
    let e = setup().await;
    let upload = |name: &'static str, data: Vec<u8>| {
        let e = &e;
        async move {
            let (s, b) = e
                .call(
                    "POST",
                    &format!("/api/admin/uploads?name={name}"),
                    true,
                    None,
                    data,
                )
                .await;
            assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
            serde_json::from_slice::<Value>(&b).unwrap()
        }
    };
    let up = upload("server.json", server("io.github.acme/weather", "1.0.0")).await;
    assert_eq!(
        up["detected"],
        json!({ "type": "mcp", "name": "io.github.acme/weather", "version": "1.0.0",
                "description": "The io.github.acme/weather server", "error": null })
    );
    let register = |id: String| {
        let e = &e;
        async move {
            let (s, b) = e
                .call(
                    "POST",
                    &format!("/api/admin/uploads/{id}/register"),
                    true,
                    Some("application/json"),
                    json!({ "repo": "mcp", "as": "mcp" }).to_string(),
                )
                .await;
            (
                s,
                serde_json::from_slice::<Value>(&b).unwrap_or(Value::Null),
            )
        }
    };
    let (s, v) = register(up["uploadId"].as_str().unwrap().to_string()).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(
        v["paths"],
        json!([
            "servers/io.github.acme/weather/1.0.0/server.json",
            "index.json"
        ])
    );
    let up = upload("server.json", server("io.github.acme/weather", "1.0.0")).await;
    assert_eq!(
        register(up["uploadId"].as_str().unwrap().to_string())
            .await
            .0,
        StatusCode::CONFLICT
    );
    let (_, v) = e.json("/repository/mcp/v0.1/servers").await;
    assert_eq!(versions(&v), ["io.github.acme/weather 1.0.0"]);

    let up = upload("server.json", server("io.github.acme/weather", "1.x")).await;
    assert_eq!(up["detected"]["type"], "mcp");
    assert!(up["detected"]["error"]
        .as_str()
        .unwrap()
        .contains("not a range"));
    let up = upload(
        "package.json",
        br#"{"name":"left-pad","version":"1.0.0"}"#.to_vec(),
    )
    .await;
    assert_eq!(up["detected"]["type"], "file");
}
