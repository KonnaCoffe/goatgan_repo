//! Raw repositories: format and anonymous read, path traversal that never
//! escapes the repository, plus a raw proxy and group (a `mirror` setup).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use goatgan_server::config::{Config, NetworkMode};
use http_body_util::BodyExt;
use tower::ServiceExt;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

struct Env {
    app: axum::Router,
    svc: Arc<goatgan_server::service::Service>,
    admin: String,
    hits: Arc<AtomicUsize>,
    dir: tempfile::TempDir,
}

async fn fake_upstream(hits: Arc<AtomicUsize>) -> String {
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let h = hits.clone();
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            match uri.path() {
                "/files/tools/v1/tool.tar.gz" => (StatusCode::OK, "TOOL".to_string()),
                "/files/docs/readme.txt" => (StatusCode::OK, "UPSTREAM".to_string()),
                _ => (StatusCode::NOT_FOUND, String::new()),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/files/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn setup() -> Env {
    let hits = Arc::new(AtomicUsize::new(0));
    let up = fake_upstream(hits.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r#"
data: {{ dir: '{data}' }}
network: {{ mode: online }}
repositories:
  - {{ name: raw, format: raw, kind: hosted, anonymousRead: true }}
  - {{ name: private, format: raw, kind: hosted }}
  - {{ name: mirror, format: raw, kind: proxy, proxy: {{ url: "{up}" }} }}
  - name: all
    format: raw
    kind: group
    anonymousRead: true
    group: {{ members: [raw, mirror] }}
"#,
        data = dir.path().display(),
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let password = ADMIN_PASSWORD.to_string();
    let admin = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("admin:{}", password.trim()))
    );
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc.clone(), &cfg));
    Env {
        app,
        svc,
        admin,
        hits,
        dir,
    }
}

impl Env {
    async fn call(&self, method: &str, uri: &str, admin: bool, body: &str) -> (StatusCode, String) {
        let (status, _, body) = self.full(method, uri, admin, body).await;
        (status, body)
    }

    async fn full(
        &self,
        method: &str,
        uri: &str,
        admin: bool,
        body: &str,
    ) -> (StatusCode, String, String) {
        let mut req = Request::builder().method(method).uri(uri);
        if admin {
            req = req.header("authorization", &self.admin);
        }
        let resp = self
            .app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, ct, String::from_utf8_lossy(&bytes).into_owned())
    }
}

#[tokio::test]
async fn hosted_round_trip_and_anonymous_read() {
    let e = setup().await;
    let f = "/repository/raw/docs/readme.txt";
    assert_eq!(e.call("PUT", f, true, "hi").await.0, StatusCode::CREATED);
    assert_eq!(
        e.call("GET", f, false, "").await,
        (StatusCode::OK, "hi".into())
    );
    // Raw allows redeploy.
    assert_eq!(
        e.call("PUT", f, true, "changed").await.0,
        StatusCode::CREATED
    );
    assert_eq!(e.call("GET", f, false, "").await.1, "changed");
    assert_eq!(
        e.call("HEAD", f, false, "").await,
        (StatusCode::OK, String::new())
    );
    // Writes always need credentials, reads only where anonymous read is off.
    assert_eq!(
        e.call("PUT", f, false, "x").await.0,
        StatusCode::UNAUTHORIZED
    );
    let p = "/repository/private/a.txt";
    assert_eq!(
        e.call("PUT", p, true, "secret").await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        e.call("GET", p, false, "").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        e.call("GET", "/repository/missing-repo/x", true, "")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call("GET", "/repository/raw/nope.txt", true, "").await.0,
        StatusCode::NOT_FOUND
    );

    // Deleting a file makes it disappear; a second delete is a 404.
    assert_eq!(
        e.call("DELETE", f, true, "").await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(e.call("GET", f, false, "").await.0, StatusCode::NOT_FOUND);
    assert_eq!(e.call("DELETE", f, true, "").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn content_type_follows_the_extension() {
    let e = setup().await;
    for (file, want) in [
        ("a.txt", "text/plain"),
        ("a.json", "application/json"),
        ("a.xml", "application/xml"),
        ("a.zip", "application/zip"),
        ("a.html", "text/html; charset=utf-8"),
        ("a.css", "text/css; charset=utf-8"),
        ("a.js", "text/javascript; charset=utf-8"),
        ("a.png", "image/png"),
        ("a.svg", "image/svg+xml"),
        ("a.pdf", "application/pdf"),
        ("a.wasm", "application/wasm"),
        ("a.bin", "application/octet-stream"),
        ("noext", "application/octet-stream"),
    ] {
        let uri = format!("/repository/raw/types/{file}");
        assert_eq!(e.call("PUT", &uri, true, "x").await.0, StatusCode::CREATED);
        let (s, ct, _) = e.full("GET", &uri, false, "").await;
        assert_eq!((s, ct.as_str()), (StatusCode::OK, want), "{file}");
    }
}

#[tokio::test]
async fn path_traversal_never_escapes_the_repository() {
    let e = setup().await;
    let ok = "/repository/raw/ok.txt";
    assert_eq!(e.call("PUT", ok, true, "fine").await.0, StatusCode::CREATED);
    let bad = [
        "../ok.txt",
        "a/../ok.txt",
        "a/../../etc/passwd",
        "%2e%2e/ok.txt",
        "a/%2e%2e/%2e%2e/etc/passwd",
        "a%2f..%2f..%2fetc%2fpasswd",
        "..%5cok.txt",
        "a%5c..%5cok.txt",
        "a%00.txt",
        "./ok.txt",
        "a//b.txt",
        "dir/",
    ];
    for p in bad {
        for method in ["GET", "PUT", "DELETE"] {
            let (s, body) = e
                .call(method, &format!("/repository/raw/{p}"), true, "x")
                .await;
            assert!(
                !s.is_success(),
                "{method} /repository/raw/{p} succeeded ({s}): {body}"
            );
        }
    }
    assert_eq!(
        e.call("GET", ok, true, "").await,
        (StatusCode::OK, "fine".into())
    );
    // Nothing landed outside the blob store.
    for leaked in ["etc", "ok.txt", "a"] {
        assert!(!e.dir.path().join(leaked).exists(), "{leaked}");
    }
}

#[tokio::test]
async fn proxy_caches_forever_and_group_falls_through() {
    let e = setup().await;
    let tool = "/repository/mirror/tools/v1/tool.tar.gz";
    assert_eq!(
        e.call("GET", tool, true, "").await,
        (StatusCode::OK, "TOOL".into())
    );
    let hits = e.hits.load(Ordering::SeqCst);
    assert_eq!(e.call("GET", tool, true, "").await.1, "TOOL");
    assert_eq!(e.hits.load(Ordering::SeqCst), hits, "served from the cache");
    let repo = e.svc.repo("mirror").unwrap();
    let a = e
        .svc
        .db
        .get_asset(repo.id, "tools/v1/tool.tar.gz")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.expires_at, None, "raw files never expire (ttl: never)");
    assert_eq!(
        e.call("PUT", tool, true, "x").await.0,
        StatusCode::METHOD_NOT_ALLOWED
    );

    // The group asks members in order: hosted first, then the proxy.
    let readme = "/repository/all/docs/readme.txt";
    assert_eq!(e.call("GET", readme, false, "").await.1, "UPSTREAM");
    assert_eq!(
        e.call("PUT", "/repository/raw/docs/readme.txt", true, "LOCAL")
            .await
            .0,
        StatusCode::CREATED
    );
    assert_eq!(e.call("GET", readme, false, "").await.1, "LOCAL");
    assert_eq!(
        e.call("GET", "/repository/all/tools/v1/tool.tar.gz", false, "")
            .await
            .1,
        "TOOL"
    );
    assert_eq!(
        e.call("GET", "/repository/all/nope", false, "").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.call("PUT", readme, true, "x").await.0,
        StatusCode::METHOD_NOT_ALLOWED
    );

    // Offline: cached files are still served, unknown ones are not fetched.
    e.svc.net.set_mode(NetworkMode::Offline);
    let hits = e.hits.load(Ordering::SeqCst);
    assert_eq!(e.call("GET", tool, true, "").await.1, "TOOL");
    assert_eq!(
        e.call("GET", "/repository/mirror/other.bin", true, "")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(e.hits.load(Ordering::SeqCst), hits);
}

/// Repository files share the console's origin, so the browser must not run them.
#[tokio::test]
async fn files_are_served_sandboxed() {
    let e = setup().await;
    let f = "/repository/raw/page.html";
    let put = e.call("PUT", f, true, "<script></script>").await.0;
    assert_eq!(put, StatusCode::CREATED);
    for method in ["GET", "HEAD"] {
        let req = Request::builder()
            .method(method)
            .uri(f)
            .body(Body::empty())
            .unwrap();
        let resp = e.app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.headers()["content-security-policy"], "sandbox");
        assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
    }
}

/// A host an upstream redirects to cannot ask for the upstream password.
#[tokio::test]
async fn a_redirect_target_gets_no_upstream_password() {
    use axum::http::{header, HeaderMap};
    let leaked = Arc::new(AtomicUsize::new(0));
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other_url = format!("http://{}", other.local_addr().unwrap());
    let (seen, realm) = (leaked.clone(), format!("{other_url}/token"));
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri, h: HeaderMap| {
        let (seen, realm) = (seen.clone(), realm.clone());
        async move {
            if uri.path() == "/token" {
                if h.contains_key(header::AUTHORIZATION) {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
                return (StatusCode::OK, HeaderMap::new(), r#"{"token":"t"}"#);
            }
            let mut out = HeaderMap::new();
            let challenge = format!(r#"Bearer realm="{realm}""#);
            out.insert(header::WWW_AUTHENTICATE, challenge.parse().unwrap());
            (StatusCode::UNAUTHORIZED, out, "")
        }
    });
    tokio::spawn(async move { axum::serve(other, app).await.unwrap() });
    let up = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_url = format!("http://{}/", up.local_addr().unwrap());
    let app = axum::Router::new().fallback(move || {
        let to = format!("{other_url}/file");
        async move { axum::response::Redirect::temporary(&to) }
    });
    tokio::spawn(async move { axum::serve(up, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r#"
data: {{ dir: '{}' }}
network: {{ mode: online }}
repositories:
  - {{ name: mirror, format: raw, kind: proxy, anonymousRead: true, proxy: {{ url: "{up_url}", username: u, password: secret }} }}
"#,
        dir.path().display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc, &cfg));
    let req = Request::builder()
        .uri("/repository/mirror/file")
        .body(Body::empty())
        .unwrap();
    let status = app.oneshot(req).await.unwrap().status();
    assert_ne!(status, StatusCode::OK);
    assert_eq!(leaked.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_failed_upstream_is_not_named_to_the_client() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r#"
data: {{ dir: '{}' }}
network: {{ mode: online }}
repositories:
  - {{ name: down, format: raw, kind: proxy, anonymousRead: true, proxy: {{ url: "http://127.0.0.1:9/secret-path/" }} }}
"#,
        dir.path().display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc, &cfg));
    let req = Request::builder()
        .uri("/repository/down/file")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        (status, String::from_utf8_lossy(&body).as_ref()),
        (StatusCode::BAD_GATEWAY, "upstream unavailable\n")
    );
}

/// A browser repeats a cached Basic login on another site's form post.
#[tokio::test]
async fn cross_site_basic_writes_are_refused() {
    let e = setup().await;
    let post = |headers: &'static [(&str, &str)]| {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/admin/gc")
            .header("host", "repo.test")
            .header("authorization", &e.admin);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let app = e.app.clone();
        async move {
            app.oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status()
        }
    };
    for h in [
        &[("sec-fetch-site", "cross-site")][..],
        &[("origin", "http://evil.test")][..],
    ] {
        assert_eq!(post(h).await, StatusCode::FORBIDDEN, "{h:?}");
    }
    for h in [
        &[][..],
        &[("sec-fetch-site", "same-origin")][..],
        &[("origin", "http://repo.test")][..],
    ] {
        // Past the guard; a collection still running answers 409.
        assert_ne!(post(h).await, StatusCode::FORBIDDEN, "{h:?}");
    }
}
