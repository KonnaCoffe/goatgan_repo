//! Text responses are compressed for clients that take zstd or gzip; artifacts,
//! small answers and `HEAD` are sent as stored.

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::response::Response;
use goatgan_server::config::Config;
use http_body_util::BodyExt;
use tower::ServiceExt;

async fn app() -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let cfg: Config = serde_yaml::from_str(&format!(
        "data: {{ dir: '{}' }}\nnetwork: {{ mode: offline }}\n\
         repositories: [{{ name: files, format: raw, kind: hosted, anonymousRead: true }}]\n",
        dir.path().display()
    ))
    .unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", "Admin-password-1")
        .await
        .unwrap();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc, &cfg));
    (app, dir)
}

async fn send(
    app: &axum::Router,
    method: Method,
    path: &str,
    headers: &[(header::HeaderName, &str)],
) -> Response {
    let mut r = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        r = r.header(name, *value);
    }
    app.clone()
        .oneshot(r.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn bytes(r: Response) -> Vec<u8> {
    r.into_body().collect().await.unwrap().to_bytes().to_vec()
}

#[tokio::test]
async fn text_is_compressed_with_what_the_client_takes() {
    let (app, _dir) = app().await;
    let path = "/console/console.js";
    let plain = send(&app, Method::GET, path, &[]).await;
    assert!(!plain.headers().contains_key(header::CONTENT_ENCODING));
    let plain = bytes(plain).await;

    for encoding in ["zstd", "gzip"] {
        let r = send(
            &app,
            Method::GET,
            path,
            &[(header::ACCEPT_ENCODING, encoding)],
        )
        .await;
        assert_eq!(r.headers()[header::CONTENT_ENCODING], encoding);
        assert_eq!(r.headers()[header::VARY], "accept-encoding");
        let body = bytes(r).await;
        assert!(body.len() < plain.len() / 2, "{encoding}");
        if encoding == "gzip" {
            let mut out = Vec::new();
            std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&body[..]), &mut out)
                .unwrap();
            assert_eq!(out, plain);
        }
    }
}

#[tokio::test]
async fn a_compressed_answer_still_revalidates() {
    let (app, _dir) = app().await;
    for path in ["/console/console.js", "/browse/browse.js"] {
        let accept = (header::ACCEPT_ENCODING, "gzip");
        let r = send(&app, Method::GET, path, std::slice::from_ref(&accept)).await;
        let etag = r.headers()[header::ETAG].to_str().unwrap().to_owned();
        assert!(etag.starts_with("W/\""), "{etag}");
        let r = send(
            &app,
            Method::GET,
            path,
            &[accept, (header::IF_NONE_MATCH, &etag)],
        )
        .await;
        assert_eq!(r.status(), StatusCode::NOT_MODIFIED, "{path}");
    }
}

#[tokio::test]
async fn artifacts_head_and_small_answers_are_left_alone() {
    let (app, _dir) = app().await;
    let auth = (
        header::AUTHORIZATION,
        "Basic YWRtaW46QWRtaW4tcGFzc3dvcmQtMQ==",
    );
    let text = "line of text\n".repeat(500);
    for name in ["lib.jar", "notes.txt"] {
        let r = Request::put(format!("/repository/files/{name}"))
            .header(&auth.0, auth.1)
            .body(Body::from(text.clone()))
            .unwrap();
        let r = app.clone().oneshot(r).await.unwrap();
        assert!(r.status().is_success(), "{name}: {}", r.status());
    }
    let accept = (header::ACCEPT_ENCODING, "zstd, gzip");
    for (method, path) in [
        (Method::GET, "/repository/files/lib.jar"),
        (Method::HEAD, "/repository/files/notes.txt"),
        (Method::GET, "/health"),
    ] {
        let r = send(&app, method.clone(), path, std::slice::from_ref(&accept)).await;
        assert_eq!(r.status(), StatusCode::OK, "{path}");
        assert!(
            !r.headers().contains_key(header::CONTENT_ENCODING),
            "{method} {path}"
        );
    }
    let r = send(&app, Method::GET, "/repository/files/notes.txt", &[accept]).await;
    assert_eq!(r.headers()[header::CONTENT_ENCODING], "zstd");
}
