//! Helm chart repositories end to end: uploads with PUT and `POST api/charts`,
//! the index the server keeps, a proxy of a fake chart repository, groups and
//! console uploads.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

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
const BOUNDARY: &str = "----goatgan-helm-boundary";

fn chart(name: &str, version: &str) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut t = tar::Builder::new(gz);
    let yaml = format!(
        "apiVersion: v2\nname: {name}\nversion: {version}\nappVersion: \"9.9\"\ndescription: The {name} chart\nhome: https://example.com/{name}\n"
    );
    for (p, body) in [
        (format!("{name}/Chart.yaml"), yaml),
        (format!("{name}/values.yaml"), "replicas: 1\n".to_string()),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        t.append_data(&mut h, p, body.as_bytes()).unwrap();
    }
    t.into_inner().unwrap().finish().unwrap()
}

fn yaml(b: &[u8]) -> Value {
    serde_yaml::from_slice(b).unwrap()
}

struct Upstream {
    url: String,
    hits: Arc<AtomicUsize>,
}

/// A chart repository at `/stable`: `web` 1.0.0 (relative URL), 1.1.0
/// (absolute, same host) and `db` 2.0.0 on another https host.
async fn fake_repo() -> Upstream {
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/stable", listener.local_addr().unwrap());
    let h = hits.clone();
    let b = base.clone();
    let app = axum::Router::new().fallback(move |req: Request<Body>| {
        let h = h.clone();
        let base = b.clone();
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            match req.uri().path() {
                "/stable/index.yaml" => (
                    StatusCode::OK,
                    format!(
                        "apiVersion: v1\nentries:\n  web:\n  - name: web\n    version: 1.1.0\n    urls: [\"{base}/web-1.1.0.tgz\"]\n  - name: web\n    version: 1.0.0\n    urls: [web-1.0.0.tgz]\n  db:\n  - name: db\n    version: 2.0.0\n    urls: [\"https://github.com/acme/charts/releases/download/db-2.0.0/db-2.0.0.tgz\"]\n"
                    )
                    .into_bytes(),
                ),
                "/stable/web-1.0.0.tgz" => (StatusCode::OK, chart("web", "1.0.0")),
                "/stable/web-1.1.0.tgz" => (StatusCode::OK, chart("web", "1.1.0")),
                _ => (StatusCode::NOT_FOUND, Vec::new()),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Upstream { url: base, hits }
}

struct Env {
    app: axum::Router,
    admin: String,
    up: Upstream,
    _dir: tempfile::TempDir,
}

async fn setup() -> Env {
    let up = fake_repo().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = format!(
        r#"
data: {{ dir: '{data}' }}
network: {{ mode: online }}
repositories:
  - {{ name: charts, format: helm, kind: hosted }}
  - {{ name: stable, format: helm, kind: proxy, proxy: {{ url: "{url}" }} }}
  - name: all-charts
    format: helm
    kind: group
    group: {{ members: [charts, stable] }}
"#,
        data = dir.path().display(),
        url = up.url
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
        up,
        _dir: dir,
    }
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

    async fn get(&self, uri: &str) -> Vec<u8> {
        let (s, b) = self.call("GET", uri, true, None, Body::empty()).await;
        assert_eq!(s, StatusCode::OK, "{uri}: {}", String::from_utf8_lossy(&b));
        b
    }

    async fn post_chart(&self, data: Vec<u8>, form: bool) -> (StatusCode, Value) {
        let (ct, body) = if form {
            let mut b = format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"chart\"; filename=\"c.tgz\"\r\nContent-Type: application/gzip\r\n\r\n"
            )
            .into_bytes();
            b.extend_from_slice(&data);
            b.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
            (format!("multipart/form-data; boundary={BOUNDARY}"), b)
        } else {
            ("application/gzip".to_string(), data)
        };
        let (s, b) = self
            .call(
                "POST",
                "/repository/charts/api/charts",
                true,
                Some(&ct),
                body,
            )
            .await;
        (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn hosted_charts() {
    let e = setup().await;
    // An empty repository still has an index.
    let idx = yaml(&e.get("/repository/charts/index.yaml").await);
    assert_eq!(idx["entries"], json!({}));

    let (s, b) = e
        .call(
            "PUT",
            "/repository/charts/charts/web-1.0.0.tgz",
            true,
            None,
            chart("web", "1.0.0"),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
    let (s, b) = e
        .call(
            "PUT",
            "/repository/charts/charts/web-2.0.0.tgz",
            true,
            None,
            chart("web", "1.0.1"),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&b).contains("charts/web-1.0.1.tgz"));

    assert_eq!(
        e.post_chart(chart("web", "1.2.0"), false).await,
        (StatusCode::CREATED, json!({ "saved": true }))
    );
    assert_eq!(
        e.post_chart(chart("db", "0.3.0"), true).await.0,
        StatusCode::CREATED
    );
    let (s, v) = e.post_chart(chart("web", "1.2.0"), false).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("already exists"));
    let (s, v) = e.post_chart(b"not a chart".to_vec(), false).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, _) = e
        .call(
            "POST",
            "/repository/charts/api/charts",
            false,
            None,
            chart("x", "1.0.0"),
        )
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let idx = yaml(&e.get("/repository/charts/index.yaml").await);
    let web = idx["entries"]["web"].as_array().unwrap();
    assert_eq!(
        web.iter()
            .map(|w| w["version"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["1.2.0", "1.0.0"]
    );
    assert_eq!(web[1]["urls"], json!(["charts/web-1.0.0.tgz"]));
    assert_eq!(web[1]["appVersion"], "9.9");
    assert_eq!(web[1]["digest"].as_str().unwrap().len(), 64);
    assert_eq!(
        e.get("/repository/charts/charts/web-1.0.0.tgz").await,
        chart("web", "1.0.0")
    );

    let (s, b) = e
        .call(
            "GET",
            "/api/browse/repos/charts/projects",
            true,
            None,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b).contains("The web chart"));

    // Deleting a chart drops its entry and its provenance file.
    let (s, _) = e
        .call(
            "PUT",
            "/repository/charts/charts/web-1.0.0.tgz.prov",
            true,
            None,
            b"-----BEGIN PGP".to_vec(),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, _) = e
        .call(
            "DELETE",
            "/repository/charts/charts/web-1.0.0.tgz",
            true,
            None,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = e
        .call(
            "GET",
            "/repository/charts/charts/web-1.0.0.tgz.prov",
            true,
            None,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let idx = yaml(&e.get("/repository/charts/index.yaml").await);
    assert_eq!(idx["entries"]["web"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn proxies_and_groups() {
    let e = setup().await;
    let idx = yaml(&e.get("/repository/stable/index.yaml").await);
    let url = |n: &str, i: usize| {
        idx["entries"][n][i]["urls"][0]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(url("web", 0), "~/web-1.1.0.tgz");
    assert_eq!(url("web", 1), "~/web-1.0.0.tgz");
    assert_eq!(
        url("db", 0),
        "ext/github.com/acme/charts/releases/download/db-2.0.0/db-2.0.0.tgz"
    );

    // Charts come through here and are cached.
    assert_eq!(
        e.get("/repository/stable/~/web-1.0.0.tgz").await,
        chart("web", "1.0.0")
    );
    let hits = e.up.hits.load(Ordering::SeqCst);
    e.get("/repository/stable/~/web-1.0.0.tgz").await;
    assert_eq!(e.up.hits.load(Ordering::SeqCst), hits);
    // Other hosts only for charts the index lists.
    let (s, b) = e
        .call(
            "GET",
            "/repository/stable/ext/evil.example.com/x.tgz",
            true,
            None,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(String::from_utf8_lossy(&b).contains("index lists"));
    let (s, b) = e
        .call(
            "GET",
            "/repository/stable/ext/github.com/acme/charts/releases/download/db-2.0.0/db-2.0.0.tgz",
            true,
            None,
            Body::empty(),
        )
        .await;
    assert!(!String::from_utf8_lossy(&b).contains("index lists"), "{s}");

    // Groups merge entries. Before the hosted member has `web`, the proxy's come through.
    let idx = yaml(&e.get("/repository/all-charts/index.yaml").await);
    assert_eq!(idx["entries"]["web"].as_array().unwrap().len(), 2);
    assert_eq!(
        e.get("/repository/all-charts/~/web-1.1.0.tgz").await,
        chart("web", "1.1.0")
    );
    // A chart the hosted member holds is only its own, so a public chart of
    // the same name cannot stand in for it.
    assert_eq!(
        e.post_chart(chart("web", "1.0.0"), false).await.0,
        StatusCode::CREATED
    );
    let idx = yaml(&e.get("/repository/all-charts/index.yaml").await);
    assert_eq!(idx["entries"]["web"].as_array().unwrap().len(), 1);
    assert_eq!(
        idx["entries"]["web"][0]["urls"],
        json!(["charts/web-1.0.0.tgz"])
    );
    assert!(idx["entries"]["db"].is_array());
    assert_eq!(
        e.get("/repository/all-charts/charts/web-1.0.0.tgz").await,
        chart("web", "1.0.0")
    );
    let (s, _) = e
        .call(
            "GET",
            "/repository/all-charts/~/web-1.0.0.tgz",
            true,
            None,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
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
    let up = upload("web-3.0.0.tgz", chart("web", "3.0.0")).await;
    assert_eq!(
        up["detected"],
        json!({ "type": "helm", "name": "web", "version": "3.0.0", "description": "The web chart", "error": null })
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
                    json!({ "repo": "charts", "as": "helm" }).to_string(),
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
    assert_eq!(v["paths"], json!(["charts/web-3.0.0.tgz", "index.yaml"]));
    let up = upload("web-3.0.0.tgz", chart("web", "3.0.0")).await;
    let (s, _) = register(up["uploadId"].as_str().unwrap().to_string()).await;
    assert_eq!(s, StatusCode::CONFLICT);
    // A chart with a bad Chart.yaml is still a chart, with the reason.
    let up = upload("bad.tgz", chart("bad", "one")).await;
    assert_eq!(up["detected"]["type"], "helm");
    assert!(up["detected"]["error"]
        .as_str()
        .unwrap()
        .contains("semantic"));
}
