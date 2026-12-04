//! `/api/docs` (`api.docs`): off by default, and when on, a page that loads
//! only this server's files.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use goatgan_server::config::Config;
use http_body_util::BodyExt;
use tower::ServiceExt;

async fn app(docs: Option<bool>) -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut yaml = format!(
        "data: {{ dir: '{}' }}\nnetwork: {{ mode: offline }}\n",
        dir.path().display()
    );
    if let Some(on) = docs {
        yaml.push_str(&format!("api: {{ docs: {on} }}\n"));
    }
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    // Until the first administrator exists the server only offers setup.
    goatgan_server::account::setup::create_admin(&svc, "admin", "Admin-password-1")
        .await
        .unwrap();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc, &cfg));
    (app, dir)
}

async fn get(app: &axum::Router, path: &str, gzip: bool) -> axum::response::Response {
    let mut r = Request::get(path);
    if gzip {
        r = r.header(header::ACCEPT_ENCODING, "gzip, br");
    }
    app.clone()
        .oneshot(r.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn off_unless_asked() {
    for docs in [None, Some(false)] {
        let (app, _dir) = app(docs).await;
        for p in [
            "/api/docs",
            "/api/docs/init.js",
            "/api/docs/scalar-1.86.2.js",
        ] {
            assert_eq!(
                get(&app, p, true).await.status(),
                StatusCode::NOT_FOUND,
                "{p}"
            );
        }
        assert_eq!(
            get(&app, "/api/openapi.json", false).await.status(),
            StatusCode::OK
        );
    }
}

#[tokio::test]
async fn the_page_loads_only_this_server() {
    let (app, _dir) = app(Some(true)).await;
    let r = get(&app, "/api/docs", false).await;
    assert_eq!(r.status(), StatusCode::OK);
    let csp = r.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        csp.contains("connect-src 'self'") && csp.contains("script-src 'self'"),
        "{csp}"
    );
    let html =
        String::from_utf8(r.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    let mut rest = html.as_str();
    while let Some(i) = rest.find("src=\"") {
        rest = &rest[i + 5..];
        let src = &rest[..rest.find('"').unwrap()];
        assert!(src.starts_with('/'), "{src}");
        assert_eq!(get(&app, src, true).await.status(), StatusCode::OK, "{src}");
    }

    let js = get(&app, "/api/docs/scalar-1.86.2.js", true).await;
    assert_eq!(js.headers()[header::CONTENT_ENCODING], "gzip");
    let plain = get(&app, "/api/docs/scalar-1.86.2.js", false).await;
    assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
    let body = plain.into_body().collect().await.unwrap().to_bytes();
    assert!(body.windows(18).any(|w| w == b"createApiReference"));
    assert_eq!(
        get(&app, "/api/docs/LICENSE-scalar.txt", false)
            .await
            .status(),
        StatusCode::OK
    );
}
