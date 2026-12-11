//! Go module proxies end to end: module zip uploads, the files the server
//! writes for them, a proxy of a fake upstream (sumdb included), groups and
//! console uploads.

use std::io::Write;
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

/// A module zip: `files` are relative to `<module>@<version>/`.
fn module_zip(module: &str, version: &str, files: &[(&str, &str)]) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    let mut z = zip::ZipWriter::new(&mut out);
    let opts = zip::write::SimpleFileOptions::default();
    for (name, body) in files {
        z.start_file(format!("{module}@{version}/{name}"), opts)
            .unwrap();
        z.write_all(body.as_bytes()).unwrap();
    }
    z.finish().unwrap();
    out.into_inner()
}

struct Upstream {
    url: String,
    hits: Arc<AtomicUsize>,
}

/// A module proxy with `example.com/public` (v1.0.0, v1.1.0) and a checksum
/// database below `sumdb/`.
async fn fake_proxy() -> Upstream {
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let h = hits.clone();
    let app = axum::Router::new().fallback(move |req: Request<Body>| {
        let h = h.clone();
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            let ok = |b: Vec<u8>| (StatusCode::OK, b);
            match req.uri().path() {
                "/example.com/public/@v/list" => ok(b"v1.0.0\nv1.1.0\n".to_vec()),
                "/example.com/public/@v/v1.1.0.info" => {
                    ok(br#"{"Version":"v1.1.0","Time":"2026-01-02T03:04:05Z"}"#.to_vec())
                }
                "/example.com/public/@v/v1.1.0.mod" => ok(b"module example.com/public\n".to_vec()),
                "/example.com/public/@v/v1.1.0.zip" => ok(module_zip(
                    "example.com/public",
                    "v1.1.0",
                    &[("go.mod", "module example.com/public\n")],
                )),
                "/example.com/public/@latest" => {
                    ok(br#"{"Version":"v1.1.0","Time":"2026-01-02T03:04:05Z"}"#.to_vec())
                }
                "/github.com/!big!corp/lib/@v/list" => ok(b"v0.1.0\n".to_vec()),
                "/sumdb/sum.golang.org/supported" => ok(Vec::new()),
                "/sumdb/sum.golang.org/lookup/example.com/public@v1.1.0" => {
                    ok(b"1234\nexample.com/public v1.1.0 h1:x=\n".to_vec())
                }
                "/example.com/gone/@v/list" => (StatusCode::GONE, b"not found".to_vec()),
                _ => (StatusCode::NOT_FOUND, Vec::new()),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Upstream { url, hits }
}

struct Env {
    app: axum::Router,
    admin: String,
    up: Upstream,
    _dir: tempfile::TempDir,
}

async fn setup() -> Env {
    let up = fake_proxy().await;
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r#"
data: {{ dir: '{data}' }}
network: {{ mode: online }}
repositories:
  - {{ name: go-hosted, format: go, kind: hosted }}
  - {{ name: go-proxy, format: go, kind: proxy, proxy: {{ url: "{url}" }} }}
  - name: go-all
    format: go
    kind: group
    group: {{ members: [go-hosted, go-proxy] }}
"#,
        data = dir.path().display(),
        url = up.url
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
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
        body: impl Into<Body>,
    ) -> (StatusCode, Vec<u8>) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", HOST);
        if auth {
            req = req.header("authorization", &self.admin);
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

    async fn text(&self, uri: &str) -> String {
        let (s, b) = self.call("GET", uri, true, Body::empty()).await;
        assert_eq!(s, StatusCode::OK, "{uri}: {}", String::from_utf8_lossy(&b));
        String::from_utf8(b).unwrap()
    }

    async fn put(&self, path: &str, data: Vec<u8>) -> (StatusCode, String) {
        let (s, b) = self
            .call("PUT", &format!("/repository/go-hosted/{path}"), true, data)
            .await;
        (s, String::from_utf8_lossy(&b).into_owned())
    }
}

#[tokio::test]
async fn hosted_modules() {
    let e = setup().await;
    let gomod = "module corp.example.com/Lib\n\ngo 1.22\n";
    let zip = |v: &str| {
        module_zip(
            "corp.example.com/Lib",
            v,
            &[("go.mod", gomod), ("lib.go", "package lib\n")],
        )
    };

    // Anonymous uploads are refused; the escaped path must match the zip.
    let (s, _) = e
        .call(
            "PUT",
            "/repository/go-hosted/corp.example.com/!lib/@v/v1.0.0.zip",
            false,
            zip("v1.0.0"),
        )
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, msg) = e
        .put("corp.example.com/!lib/@v/v1.0.1.zip", zip("v1.0.0"))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{msg}");
    assert!(msg.contains("v1.0.0"), "{msg}");

    for v in [
        "v1.0.0",
        "v1.2.0-rc.1",
        "v0.0.0-20260101000000-abcdef123456",
    ] {
        let (s, msg) = e
            .put(&format!("corp.example.com/!lib/@v/{v}.zip"), zip(v))
            .await;
        assert_eq!(s, StatusCode::CREATED, "{v}: {msg}");
    }
    let (s, _) = e
        .put("corp.example.com/!lib/@v/v1.0.0.zip", zip("v1.0.0"))
        .await;
    assert_eq!(s, StatusCode::CONFLICT);

    let base = "/repository/go-hosted/corp.example.com/!lib";
    // Pseudo-versions are not listed; @latest is the highest release.
    assert_eq!(
        e.text(&format!("{base}/@v/list")).await,
        "v1.0.0\nv1.2.0-rc.1\n"
    );
    let latest: Value = serde_json::from_str(&e.text(&format!("{base}/@latest")).await).unwrap();
    assert_eq!(latest["Version"], "v1.0.0");
    assert_eq!(e.text(&format!("{base}/@v/v1.0.0.mod")).await, gomod);
    let info: Value =
        serde_json::from_str(&e.text(&format!("{base}/@v/v1.0.0.info")).await).unwrap();
    assert_eq!(info["Version"], "v1.0.0");
    assert!(info["Time"].as_str().unwrap().ends_with('Z'));

    // The server writes these files itself.
    for p in ["@v/v1.0.0.mod", "@v/v9.0.0.info", "@v/list", "@latest"] {
        let (s, _) = e
            .put(&format!("corp.example.com/!lib/{p}"), b"x".to_vec())
            .await;
        assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED, "{p}");
    }
    // Major versions and go.mod must agree with the path.
    let (s, msg) = e
        .put("corp.example.com/!lib/@v/v2.0.0.zip", zip("v2.0.0"))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(msg.contains("/v2"), "{msg}");
    let wrong = module_zip(
        "corp.example.com/other",
        "v1.0.0",
        &[("go.mod", "module corp.example.com/else\n")],
    );
    let (s, msg) = e.put("corp.example.com/other/@v/v1.0.0.zip", wrong).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(msg.contains("declares"), "{msg}");
    let nomod = module_zip(
        "corp.example.com/plain",
        "v2.1.0+incompatible",
        &[("p.go", "package p\n")],
    );
    let (s, msg) = e
        .put("corp.example.com/plain/@v/v2.1.0+incompatible.zip", nomod)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{msg}");
    assert_eq!(
        e.text("/repository/go-hosted/corp.example.com/plain/@v/v2.1.0+incompatible.mod")
            .await,
        "module corp.example.com/plain\n"
    );

    // Browse sees the module and its versions.
    let (s, b) = e
        .call(
            "GET",
            "/api/browse/repos/go-hosted/projects",
            true,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert!(v.to_string().contains("corp.example.com/Lib"), "{v}");

    // Deleting a zip drops its other files and the list entry.
    let (s, _) = e
        .call(
            "DELETE",
            &format!("{base}/@v/v1.0.0.zip"),
            true,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = e
        .call("GET", &format!("{base}/@v/v1.0.0.mod"), true, Body::empty())
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(e.text(&format!("{base}/@v/list")).await, "v1.2.0-rc.1\n");
    let latest: Value = serde_json::from_str(&e.text(&format!("{base}/@latest")).await).unwrap();
    assert_eq!(latest["Version"], "v1.2.0-rc.1");
}

#[tokio::test]
async fn proxies_and_groups() {
    let e = setup().await;
    let p = "/repository/go-proxy";
    assert_eq!(
        e.text(&format!("{p}/example.com/public/@v/list")).await,
        "v1.0.0\nv1.1.0\n"
    );
    let zip1 = e
        .call(
            "GET",
            &format!("{p}/example.com/public/@v/v1.1.0.zip"),
            true,
            Body::empty(),
        )
        .await;
    assert_eq!(zip1.0, StatusCode::OK);
    let hits = e.up.hits.load(Ordering::SeqCst);
    let zip2 = e
        .call(
            "GET",
            &format!("{p}/example.com/public/@v/v1.1.0.zip"),
            true,
            Body::empty(),
        )
        .await;
    assert_eq!(zip1.1, zip2.1);
    assert_eq!(e.up.hits.load(Ordering::SeqCst), hits, "zips are cached");
    // 410 from the upstream is "not found", so the go command tries the next proxy.
    let (s, _) = e
        .call(
            "GET",
            &format!("{p}/example.com/gone/@v/list"),
            true,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // The checksum database passes through.
    let (s, _) = e
        .call(
            "GET",
            &format!("{p}/sumdb/sum.golang.org/supported"),
            true,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(e
        .text(&format!(
            "{p}/sumdb/sum.golang.org/lookup/example.com/public@v1.1.0"
        ))
        .await
        .contains("h1:"));
    // Hosted repositories hold no checksum database.
    let (s, _) = e
        .call(
            "GET",
            "/repository/go-hosted/sumdb/sum.golang.org/supported",
            true,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = e.put("sumdb/sum.golang.org/latest", b"x".to_vec()).await;
    assert!(s.is_client_error());

    // Groups: a module in the hosted member hides the upstream's.
    let ours = module_zip(
        "example.com/public",
        "v0.9.0",
        &[("go.mod", "module example.com/public\n")],
    );
    let (s, msg) = e.put("example.com/public/@v/v0.9.0.zip", ours).await;
    assert_eq!(s, StatusCode::CREATED, "{msg}");
    let g = "/repository/go-all";
    assert_eq!(
        e.text(&format!("{g}/example.com/public/@v/list")).await,
        "v0.9.0\n"
    );
    // Other modules come from the proxy, escaped paths included.
    assert_eq!(
        e.text(&format!("{g}/github.com/!big!corp/lib/@v/list"))
            .await,
        "v0.1.0\n"
    );
    let (s, _) = e
        .call(
            "GET",
            &format!("{g}/sumdb/sum.golang.org/supported"),
            true,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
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
                    data,
                )
                .await;
            assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
            serde_json::from_slice::<Value>(&b).unwrap()
        }
    };
    let gomod = "module example.com/tool/v2\n";
    let up = upload(
        "tool.zip",
        module_zip(
            "example.com/tool/v2",
            "v2.3.0",
            &[("go.mod", gomod), ("main.go", "package main\n")],
        ),
    )
    .await;
    assert_eq!(
        up["detected"],
        json!({ "type": "go", "module": "example.com/tool/v2", "version": "v2.3.0", "error": null })
    );
    let register = |id: String| {
        let e = &e;
        async move {
            let req = Request::builder()
                .method("POST")
                .uri(format!("/api/admin/uploads/{id}/register"))
                .header("host", HOST)
                .header("authorization", &e.admin)
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "repo": "go-hosted", "as": "go" }).to_string(),
                ))
                .unwrap();
            let resp = e.app.clone().oneshot(req).await.unwrap();
            let s = resp.status();
            let b = resp.into_body().collect().await.unwrap().to_bytes();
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
            "example.com/tool/v2/@v/v2.3.0.zip",
            "example.com/tool/v2/@v/v2.3.0.mod",
            "example.com/tool/v2/@v/v2.3.0.info"
        ])
    );
    assert_eq!(
        e.text("/repository/go-hosted/example.com/tool/v2/@v/list")
            .await,
        "v2.3.0\n"
    );

    let up = upload(
        "tool.zip",
        module_zip("example.com/tool/v2", "v2.3.0", &[("go.mod", gomod)]),
    )
    .await;
    let (s, _) = register(up["uploadId"].as_str().unwrap().to_string()).await;
    assert_eq!(s, StatusCode::CONFLICT);
    // A module zip with a problem is still detected as one, with the reason.
    let up = upload(
        "bad.zip",
        module_zip(
            "example.com/bad",
            "v3.0.0",
            &[("go.mod", "module example.com/bad\n")],
        ),
    )
    .await;
    assert_eq!(up["detected"]["type"], "go");
    assert!(up["detected"]["error"].as_str().unwrap().contains("/v3"));
    // Other zips stay archives.
    let mut out = std::io::Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut out);
        z.start_file("site/index.html", zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(b"<html></html>").unwrap();
        z.finish().unwrap();
    }
    let up = upload("site.zip", out.into_inner()).await;
    assert_eq!(up["detected"]["type"], "archive");
}
