//! The console's page, script, styles and fonts, built into the binary
//! (air-gapped sites have no CDN). Served at `/console/`; `/` leads there.
//!
//! Page, script and styles are revalidated on every load (`no-cache` with an
//! ETag, so an upgrade shows at once and an unchanged file costs a 304).
//! Font files carry their version in the name and are cached for a year.

use std::sync::OnceLock;

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use sha2::{Digest, Sha256};

use crate::http::AppState;

struct Asset {
    path: &'static str,
    content_type: &'static str,
    bytes: &'static [u8],
    immutable: bool,
}

macro_rules! asset {
    ($path:literal, $ct:literal, $immutable:literal) => {
        Asset {
            path: $path,
            content_type: $ct,
            bytes: include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/console/", $path)),
            immutable: $immutable,
        }
    };
}

static ASSETS: &[Asset] = &[
    asset!("index.html", "text/html; charset=utf-8", false),
    asset!("console.css", "text/css; charset=utf-8", false),
    asset!("console.js", "text/javascript; charset=utf-8", false),
    asset!("theme.js", "text/javascript; charset=utf-8", false),
    asset!("brand/favicon.png", "image/png", false),
    asset!("brand/mark-white.png", "image/png", false),
    asset!("brand/login-hero.webp", "image/webp", false),
    asset!("brand/not-found.webp", "image/webp", false),
    asset!("brand/empty.webp", "image/webp", false),
    asset!("fonts/PretendardVariable-1.3.9.woff2", "font/woff2", true),
    asset!("fonts/GeistMono-Variable-1.3.1.woff2", "font/woff2", true),
    asset!(
        "fonts/OFL-Pretendard.txt",
        "text/plain; charset=utf-8",
        false
    ),
    asset!(
        "fonts/OFL-GeistMono.txt",
        "text/plain; charset=utf-8",
        false
    ),
];

/// The page only loads what this server sends and talks only to this server.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
    img-src 'self' data:; font-src 'self'; connect-src 'self'; base-uri 'none'; \
    form-action 'self'; frame-ancestors 'none'";

fn etags() -> &'static [String] {
    static ETAGS: OnceLock<Vec<String>> = OnceLock::new();
    ETAGS.get_or_init(|| {
        ASSETS
            .iter()
            .map(|a| format!("\"{}\"", &hex::encode(Sha256::digest(a.bytes))[..32]))
            .collect()
    })
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(home))
        .route("/console", get(|| async { Redirect::to("/console/") }))
        .route(
            "/console/",
            get(|h: HeaderMap| async move { serve("index.html", &h) }),
        )
        .route(
            "/console/{*path}",
            get(|Path(p): Path<String>, h: HeaderMap| async move { serve(&p, &h) }),
        )
}

/// Where the server's root leads: the console for a signed-in administrator
/// and while the first administrator is still to be made, otherwise the
/// public repository page.
async fn home(State(st): State<AppState>, headers: HeaderMap) -> Redirect {
    let admin = match super::login::session_cookie(&headers) {
        Some(id) => crate::auth::session_principal(&st.svc.db, id)
            .await
            .ok()
            .flatten()
            .is_some_and(|p| p.is_admin()),
        None => false,
    };
    if admin || crate::account::setup::is_open(&st).await {
        Redirect::to("/console/")
    } else {
        Redirect::to("/browse/")
    }
}

fn serve(path: &str, headers: &HeaderMap) -> Response {
    let Some(i) = ASSETS.iter().position(|a| a.path == path) else {
        return (StatusCode::NOT_FOUND, "not found\n").into_response();
    };
    let (a, etag) = (&ASSETS[i], &etags()[i]);
    let cache = if a.immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let mut h = HeaderMap::new();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(header::ETAG, HeaderValue::from_str(etag).expect("hex etag"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if a.path == "index.html" {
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
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(a.content_type),
    );
    (h, a.bytes).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_asset_is_found_and_revalidates() {
        for a in ASSETS {
            let r = serve(a.path, &HeaderMap::new());
            assert_eq!(r.status(), StatusCode::OK, "{}", a.path);
            let etag = r.headers()[header::ETAG].clone();
            let mut h = HeaderMap::new();
            h.insert(header::IF_NONE_MATCH, etag);
            assert_eq!(serve(a.path, &h).status(), StatusCode::NOT_MODIFIED);
        }
        assert_eq!(
            serve("nope.js", &HeaderMap::new()).status(),
            StatusCode::NOT_FOUND
        );
    }
}
