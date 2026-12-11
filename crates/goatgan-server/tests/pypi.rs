//! Python package indexes end to end: `twine upload`, the simple API in JSON
//! and HTML, core metadata files, a proxy of a fake upstream index, groups and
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
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const ADMIN_PASSWORD: &str = "Admin-password-1";
const HOST: &str = "goatgan.test";
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const JSON_ACCEPT: &str = "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html;q=0.2, text/html;q=0.01";
const BOUNDARY: &str = "----goatgan-test-boundary";

fn metadata(name: &str, version: &str) -> String {
    format!(
        "Metadata-Version: 2.3\nName: {name}\nVersion: {version}\nSummary: The {name} package\nLicense-Expression: MIT\nRequires-Python: >=3.9\n\nLong description.\n"
    )
}

fn wheel(name: &str, version: &str) -> Vec<u8> {
    let dir = format!("{}-{version}.dist-info", name.replace('-', "_"));
    let mut out = std::io::Cursor::new(Vec::new());
    let mut z = zip::ZipWriter::new(&mut out);
    let opts = zip::write::SimpleFileOptions::default();
    z.start_file(format!("{}/__init__.py", name.replace('-', "_")), opts)
        .unwrap();
    z.write_all(b"VALUE = 1\n").unwrap();
    z.start_file(format!("{dir}/METADATA"), opts).unwrap();
    z.write_all(metadata(name, version).as_bytes()).unwrap();
    z.start_file(format!("{dir}/WHEEL"), opts).unwrap();
    z.write_all(b"Wheel-Version: 1.0\n").unwrap();
    z.finish().unwrap();
    out.into_inner()
}

fn sdist(name: &str, version: &str) -> Vec<u8> {
    let top = format!("{}-{version}", name.replace('-', "_"));
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut t = tar::Builder::new(gz);
    for (p, body) in [
        (format!("{top}/PKG-INFO"), metadata(name, version)),
        (format!("{top}/pyproject.toml"), "[project]\n".to_string()),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        t.append_data(&mut h, p, body.as_bytes()).unwrap();
    }
    t.into_inner().unwrap().finish().unwrap()
}

/// The form `twine upload` sends.
fn form(filename: &str, data: &[u8], fields: &[(&str, &str)]) -> Vec<u8> {
    let mut b = Vec::new();
    let mut field = |k: &str, v: &str| {
        b.extend_from_slice(
            format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    };
    field(":action", "file_upload");
    field("protocol_version", "1");
    for (k, v) in fields {
        field(k, v);
    }
    b.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"content\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    b.extend_from_slice(data);
    b.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    b
}

struct Upstream {
    url: String,
    hits: Arc<AtomicUsize>,
}

/// A simple index that is not PyPI: JSON for `requests`, HTML for
/// `htmlpkg`, files below its root.
async fn fake_index() -> Upstream {
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}/", listener.local_addr().unwrap());
    let url = format!("{root}simple/");
    let h = hits.clone();
    let app = axum::Router::new().fallback(move |req: Request<Body>| {
        let h = h.clone();
        let root = root.clone();
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            let accept = req
                .headers()
                .get("accept")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let file = b"REQUESTS-2.0-SDIST".to_vec();
            let sha = hex::encode(Sha256::digest(&file));
            match req.uri().path() {
                "/simple/requests/" if accept.contains("vnd.pypi.simple.v1+json") => (
                    StatusCode::OK,
                    [("content-type", "application/vnd.pypi.simple.v1+json")],
                    json!({
                        "meta": { "api-version": "1.1" },
                        "name": "requests",
                        "files": [
                            { "filename": "requests-2.0.tar.gz", "url": "../../files/requests-2.0.tar.gz",
                              "hashes": { "sha256": sha }, "requires-python": ">=3.8" },
                            { "filename": "requests-1.0.tar.gz", "url": format!("{root}files/requests-1.0.tar.gz"),
                              "hashes": {}, "yanked": "broken" }
                        ],
                        "versions": ["1.0", "2.0"]
                    })
                    .to_string()
                    .into_bytes(),
                ),
                "/simple/demo-pkg/" => (
                    StatusCode::OK,
                    [("content-type", "application/vnd.pypi.simple.v1+json")],
                    json!({ "meta": { "api-version": "1.1" }, "name": "demo-pkg", "files": [
                        { "filename": "demo_pkg-9.9.tar.gz", "url": "../../files/demo_pkg-9.9.tar.gz", "hashes": {} }
                    ] })
                    .to_string()
                    .into_bytes(),
                ),
                "/simple/htmlpkg/" => (
                    StatusCode::OK,
                    [("content-type", "text/html")],
                    br#"<html><body><a href="/files/htmlpkg-0.1.tar.gz#sha256=abc" data-requires-python="&gt;=3.7">htmlpkg-0.1.tar.gz</a></body></html>"#.to_vec(),
                ),
                "/files/requests-2.0.tar.gz" => (
                    StatusCode::OK,
                    [("content-type", "application/octet-stream")],
                    file,
                ),
                _ => (StatusCode::NOT_FOUND, [("content-type", "text/plain")], Vec::new()),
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
    let up = fake_index().await;
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r#"
data: {{ dir: '{data}' }}
network: {{ mode: online }}
repositories:
  - {{ name: py-hosted, format: pypi, kind: hosted }}
  - {{ name: py-proxy, format: pypi, kind: proxy, proxy: {{ url: "{url}" }} }}
  - name: py-all
    format: pypi
    kind: group
    group: {{ members: [py-hosted, py-proxy] }}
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
        headers: &[(&str, &str)],
        body: impl Into<Body>,
    ) -> (StatusCode, Vec<u8>, String) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", HOST);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body.into()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let body = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, body, ct)
    }

    async fn upload(
        &self,
        auth: &str,
        filename: &str,
        data: &[u8],
        fields: &[(&str, &str)],
    ) -> (StatusCode, String) {
        let ct = format!("multipart/form-data; boundary={BOUNDARY}");
        let (s, b, _) = self
            .call(
                "POST",
                "/repository/py-hosted/",
                &[("authorization", auth), ("content-type", &ct)],
                form(filename, data, fields),
            )
            .await;
        (s, String::from_utf8_lossy(&b).into_owned())
    }

    async fn json(&self, uri: &str) -> Value {
        let (s, b, ct) = self
            .call(
                "GET",
                uri,
                &[("authorization", &self.admin), ("accept", JSON_ACCEPT)],
                Body::empty(),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{uri}: {}", String::from_utf8_lossy(&b));
        assert_eq!(ct, "application/vnd.pypi.simple.v1+json");
        serde_json::from_slice(&b).unwrap()
    }

    async fn token(&self) -> String {
        let (s, b, _) = self
            .call(
                "POST",
                "/api/admin/tokens",
                &[
                    ("authorization", &self.admin),
                    ("content-type", "application/json"),
                ],
                json!({ "name": "twine" }).to_string(),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED);
        let v: Value = serde_json::from_slice(&b).unwrap();
        v["token"].as_str().unwrap().to_string()
    }
}

fn file<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["filename"] == name)
        .unwrap_or_else(|| panic!("no {name} in {doc}"))
}

#[tokio::test]
async fn twine_uploads_are_served() {
    let e = setup().await;
    let token = e.token().await;
    let twine = format!("Basic {}", B64.encode(format!("__token__:{token}")));

    let whl = wheel("demo-pkg", "1.0");
    let whl_name = "demo_pkg-1.0-py3-none-any.whl";
    let sha = hex::encode(Sha256::digest(&whl));
    let (s, b) = e
        .upload(
            &twine,
            whl_name,
            &whl,
            &[
                ("name", "demo-pkg"),
                ("version", "1.0"),
                ("sha256_digest", &sha),
            ],
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    // The same file again: twine's --skip-existing reads the 409.
    let (s, b) = e.upload(&twine, whl_name, &whl, &[]).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    // Refused: a digest that does not match, a name that does not match the metadata.
    let (s, _) = e
        .upload(
            &twine,
            "demo_pkg-1.1.tar.gz",
            &sdist("demo-pkg", "1.1"),
            &[("sha256_digest", "00")],
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, b) = e
        .upload(&twine, "other-1.1.tar.gz", &sdist("demo-pkg", "1.1"), &[])
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    let (s, _) = e
        .upload(
            "Basic eDp5",
            "demo_pkg-1.1.tar.gz",
            &sdist("demo-pkg", "1.1"),
            &[],
        )
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, b) = e
        .upload(
            &twine,
            "demo_pkg-1.1.tar.gz",
            &sdist("demo-pkg", "1.1"),
            &[],
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // PEP 691 JSON, absolute URLs, hashes and core metadata.
    let doc = e.json("/repository/py-hosted/simple/demo-pkg/").await;
    assert_eq!(doc["name"], "demo-pkg");
    assert_eq!(doc["versions"], json!(["1.0", "1.1"]));
    assert!(doc.get("_info").is_none());
    let w = file(&doc, whl_name);
    let url = format!("http://{HOST}/repository/py-hosted/packages/demo-pkg/1.0/{whl_name}");
    assert_eq!(w["url"], url);
    assert_eq!(w["hashes"]["sha256"], sha);
    assert_eq!(w["requires-python"], ">=3.9");
    let meta_sha = hex::encode(Sha256::digest(metadata("demo-pkg", "1.0").as_bytes()));
    assert_eq!(w["core-metadata"]["sha256"], meta_sha);
    assert!(file(&doc, "demo_pkg-1.1.tar.gz")
        .get("core-metadata")
        .is_none());
    // Names are compared normalized.
    assert_eq!(e.json("/repository/py-hosted/simple/Demo_Pkg/").await, doc);

    // The files themselves and the wheel's metadata.
    let auth = [("authorization", e.admin.as_str())];
    let path = format!("/repository/py-hosted/packages/demo-pkg/1.0/{whl_name}");
    let (s, got, _) = e.call("GET", &path, &auth, Body::empty()).await;
    assert_eq!((s, got), (StatusCode::OK, whl.clone()));
    let (s, got, _) = e
        .call("GET", &format!("{path}.metadata"), &auth, Body::empty())
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(got, metadata("demo-pkg", "1.0").into_bytes());

    // HTML for pip versions without JSON, and the project list.
    let (s, html, ct) = e
        .call(
            "GET",
            "/repository/py-hosted/simple/demo-pkg/",
            &[("authorization", &e.admin), ("accept", "text/html")],
            Body::empty(),
        )
        .await;
    assert_eq!(
        (s, ct.as_str()),
        (StatusCode::OK, "text/html; charset=utf-8")
    );
    let html = String::from_utf8(html).unwrap();
    assert!(
        html.contains(&format!(r#"<a href="{url}#sha256={sha}" data-requires-python="&gt;=3.9" data-core-metadata="sha256={meta_sha}""#)),
        "{html}"
    );
    let root = e.json("/repository/py-hosted/simple/").await;
    assert_eq!(root["projects"], json!([{ "name": "demo-pkg" }]));

    // Browse and search see the project with its summary.
    let (s, b, _) = e
        .call(
            "GET",
            "/api/browse/repos/py-hosted/projects",
            &auth,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(String::from_utf8_lossy(&b).contains("The demo-pkg package"));

    // Plain PUTs are refused; deleting a file takes it out of the index.
    let (s, _, _) = e.call("PUT", &path, &auth, whl.clone()).await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    let (s, _, _) = e.call("DELETE", &path, &auth, Body::empty()).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let doc = e.json("/repository/py-hosted/simple/demo-pkg/").await;
    assert_eq!(doc["versions"], json!(["1.1"]));
    let (s, _, _) = e
        .call("GET", &format!("{path}.metadata"), &auth, Body::empty())
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, _) = e
        .call(
            "DELETE",
            "/repository/py-hosted/packages/demo-pkg/1.1/demo_pkg-1.1.tar.gz",
            &auth,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _, _) = e
        .call(
            "GET",
            "/repository/py-hosted/simple/demo-pkg/",
            &auth,
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(
        e.json("/repository/py-hosted/simple/").await["projects"],
        json!([])
    );
}

#[tokio::test]
async fn proxies_and_groups() {
    let e = setup().await;
    let auth = [("authorization", e.admin.as_str())];

    // Files of an upstream index come through this repository.
    let doc = e.json("/repository/py-proxy/simple/requests/").await;
    let f = file(&doc, "requests-2.0.tar.gz");
    let url =
        format!("http://{HOST}/repository/py-proxy/packages/requests/~/files/requests-2.0.tar.gz");
    assert_eq!(f["url"], url);
    assert_eq!(f["requires-python"], ">=3.8");
    assert_eq!(file(&doc, "requests-1.0.tar.gz")["yanked"], "broken");
    let path = url.strip_prefix(&format!("http://{HOST}")).unwrap();
    let (s, got, _) = e.call("GET", path, &auth, Body::empty()).await;
    assert_eq!((s, got), (StatusCode::OK, b"REQUESTS-2.0-SDIST".to_vec()));
    let hits = e.up.hits.load(Ordering::SeqCst);
    let (s, _, _) = e.call("GET", path, &auth, Body::empty()).await;
    assert_eq!(s, StatusCode::OK);
    e.json("/repository/py-proxy/simple/requests/").await;
    assert_eq!(
        e.up.hits.load(Ordering::SeqCst),
        hits,
        "served from the cache"
    );

    // An upstream that answers in HTML.
    let doc = e.json("/repository/py-proxy/simple/htmlpkg/").await;
    let f = file(&doc, "htmlpkg-0.1.tar.gz");
    assert_eq!(
        f["url"],
        format!("http://{HOST}/repository/py-proxy/packages/htmlpkg/~/files/htmlpkg-0.1.tar.gz")
    );
    assert_eq!(f["hashes"]["sha256"], "abc");
    assert_eq!(f["requires-python"], ">=3.7");

    // A group: hosted projects shadow the upstream's of the same name.
    let token = e.token().await;
    let twine = format!("Basic {}", B64.encode(format!("__token__:{token}")));
    let (s, b) = e
        .upload(
            &twine,
            "demo_pkg-1.0.tar.gz",
            &sdist("demo-pkg", "1.0"),
            &[],
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let doc = e.json("/repository/py-all/simple/demo-pkg/").await;
    assert_eq!(doc["versions"], json!(["1.0"]));
    assert_eq!(
        file(&doc, "demo_pkg-1.0.tar.gz")["url"],
        format!("http://{HOST}/repository/py-all/packages/demo-pkg/1.0/demo_pkg-1.0.tar.gz")
    );
    let doc = e.json("/repository/py-all/simple/requests/").await;
    let url = file(&doc, "requests-2.0.tar.gz")["url"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        url,
        format!("http://{HOST}/repository/py-all/packages/requests/~/files/requests-2.0.tar.gz")
    );
    let (s, got, _) = e
        .call(
            "GET",
            url.strip_prefix(&format!("http://{HOST}")).unwrap(),
            &auth,
            Body::empty(),
        )
        .await;
    assert_eq!((s, got), (StatusCode::OK, b"REQUESTS-2.0-SDIST".to_vec()));

    // Only hosted repositories take uploads.
    let ct = format!("multipart/form-data; boundary={BOUNDARY}");
    let (s, _, _) = e
        .call(
            "POST",
            "/repository/py-proxy/",
            &[("authorization", &e.admin), ("content-type", &ct)],
            form("demo_pkg-2.0.tar.gz", &sdist("demo-pkg", "2.0"), &[]),
        )
        .await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn console_uploads() {
    let e = setup().await;
    let auth = [("authorization", e.admin.as_str())];
    let upload = |name: &'static str, data: Vec<u8>| {
        let e = &e;
        async move {
            let (s, b, _) = e
                .call(
                    "POST",
                    &format!("/api/admin/uploads?name={name}"),
                    &[("authorization", &e.admin)],
                    data,
                )
                .await;
            assert_eq!(s, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
            serde_json::from_slice::<Value>(&b).unwrap()
        }
    };
    let up = upload("demo_pkg-2.0-py3-none-any.whl", wheel("demo-pkg", "2.0")).await;
    assert_eq!(
        up["detected"],
        json!({ "type": "pypi", "name": "demo-pkg", "version": "2.0", "summary": "The demo-pkg package", "error": null })
    );
    let register = |id: &str, repo: &str| {
        let e = &e;
        let (id, repo) = (id.to_string(), repo.to_string());
        async move {
            let (s, b, _) = e
                .call(
                    "POST",
                    &format!("/api/admin/uploads/{id}/register"),
                    &[
                        ("authorization", &e.admin),
                        ("content-type", "application/json"),
                    ],
                    json!({ "repo": repo, "as": "pypi" }).to_string(),
                )
                .await;
            (
                s,
                serde_json::from_slice::<Value>(&b).unwrap_or(Value::Null),
            )
        }
    };
    let id = up["uploadId"].as_str().unwrap();
    let (s, v) = register(id, "py-hosted").await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(
        v["paths"],
        json!([
            "packages/demo-pkg/2.0/demo_pkg-2.0-py3-none-any.whl",
            "packages/demo-pkg/2.0/demo_pkg-2.0-py3-none-any.whl.metadata",
            "simple/demo-pkg/index.json"
        ])
    );
    let doc = e.json("/repository/py-hosted/simple/demo-pkg/").await;
    assert_eq!(doc["versions"], json!(["2.0"]));

    // The same file again is a conflict; a file named unlike its metadata is detected as such.
    let up = upload("demo_pkg-2.0-py3-none-any.whl", wheel("demo-pkg", "2.0")).await;
    let (s, _) = register(up["uploadId"].as_str().unwrap(), "py-hosted").await;
    assert_eq!(s, StatusCode::CONFLICT);
    let up = upload("other-3.0-py3-none-any.whl", wheel("demo-pkg", "3.0")).await;
    assert_eq!(up["detected"]["type"], "pypi");
    assert!(up["detected"]["error"]
        .as_str()
        .unwrap()
        .contains("metadata"));
    // A zip named like an sdist but without PKG-INFO is a plain archive.
    let mut out = std::io::Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut out);
        z.start_file("site/index.html", zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(b"<html></html>").unwrap();
        z.finish().unwrap();
    }
    let up = upload("site-1.0.zip", out.into_inner()).await;
    assert_eq!(up["detected"]["type"], "archive");
    let _ = auth;
}
