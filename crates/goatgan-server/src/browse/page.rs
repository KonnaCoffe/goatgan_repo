//! The browse page at `/browse/`: one HTML file, its script and styles,
//! built in. Fonts come from the console's (`/console/fonts/`). Like the
//! console, everything is revalidated on each load (`no-cache` + ETag).

use std::sync::OnceLock;

use axum::extract::Path;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use sha2::{Digest, Sha256};

use crate::http::AppState;

const FILES: &[(&str, &str, &str)] = &[
    (
        "index.html",
        "text/html; charset=utf-8",
        include_str!("page/index.html"),
    ),
    (
        "browse.js",
        "text/javascript; charset=utf-8",
        include_str!("page/browse.js"),
    ),
    (
        "theme.js",
        "text/javascript; charset=utf-8",
        include_str!("page/theme.js"),
    ),
    (
        "browse.css",
        "text/css; charset=utf-8",
        include_str!("page/browse.css"),
    ),
];

/// Only this server's files; the introduction HTML comes through `innerHTML`
/// from [`super::markdown`], and scripts in it would not run under this policy.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
    img-src 'self' data:; font-src 'self'; connect-src 'self'; base-uri 'none'; \
    form-action 'none'; frame-ancestors 'none'";

fn etags() -> &'static [String] {
    static ETAGS: OnceLock<Vec<String>> = OnceLock::new();
    ETAGS.get_or_init(|| {
        FILES
            .iter()
            .map(|(_, _, body)| format!("\"{}\"", &hex::encode(Sha256::digest(body))[..32]))
            .collect()
    })
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/browse", get(|| async { Redirect::to("/browse/") }))
        .route(
            "/browse/",
            get(|h: HeaderMap| async move { serve("index.html", &h) }),
        )
        .route(
            "/browse/{file}",
            get(|Path(p): Path<String>, h: HeaderMap| async move { serve(&p, &h) }),
        )
}

fn serve(path: &str, headers: &HeaderMap) -> Response {
    let Some(i) = FILES.iter().position(|f| f.0 == path) else {
        return (StatusCode::NOT_FOUND, "not found\n").into_response();
    };
    let ((name, content_type, body), etag) = (FILES[i], &etags()[i]);
    let mut h = HeaderMap::new();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(header::ETAG, HeaderValue::from_str(etag).expect("hex etag"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if name == "index.html" {
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        );
        h.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("same-origin"),
        );
    }
    let fresh = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag));
    if fresh {
        return (StatusCode::NOT_MODIFIED, h).into_response();
    }
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    (h, body).into_response()
}
