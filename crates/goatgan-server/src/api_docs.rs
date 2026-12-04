//! The management API's reference page at `/api/docs` (`api.docs`, off by
//! default): Scalar reading `/api/openapi.json`. The script is built into the
//! binary because air-gapped sites have no CDN; the page's policy keeps it
//! from talking to anything but this server. How the script file is made:
//! `api-docs/update.sh`.

use std::sync::OnceLock;

use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;

use crate::http::AppState;

const SCRIPT_PATH: &str = "/api/docs/scalar-1.86.2.js";
const SCRIPT_GZ: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/api-docs/scalar-1.86.2.js.gz"
));
const LICENSE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/api-docs/LICENSE-scalar.txt"
));
const NOTICES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/api-docs/THIRD_PARTY_NOTICES-scalar.txt"
));

const PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Goatgan Repo API</title>
<link rel="icon" href="/console/brand/favicon.png">
</head>
<body>
<div id="app"></div>
<script src="/api/docs/scalar-1.86.2.js"></script>
<script src="/api/docs/init.js"></script>
</body>
</html>
"#;

/// Everything Scalar could reach outside this server is off: the request
/// proxy (none given), telemetry, the AI agent, the MCP generator and the
/// button that opens the document in Scalar's hosted client.
const INIT: &str = r#"Scalar.createApiReference('#app', {
  url: '/api/openapi.json',
  telemetry: false,
  agent: { disabled: true },
  mcp: { disabled: true },
  hideClientButton: true,
  showDeveloperTools: 'never',
  documentDownloadType: 'json',
});
"#;

/// The page loads only what this server sends and talks only to this server.
pub const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
    img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self'; \
    worker-src 'self' blob:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// The page's routes when `api.docs` is on; none otherwise, so they are 404.
pub fn routes(enabled: bool) -> Router<AppState> {
    if !enabled {
        return Router::new();
    }
    Router::new()
        .route("/api/docs", get(page))
        .route("/api/docs/", get(page))
        .route("/api/docs/init.js", get(init))
        .route(SCRIPT_PATH, get(script))
        .route(
            "/api/docs/LICENSE-scalar.txt",
            get(|| async { text(LICENSE) }),
        )
        .route(
            "/api/docs/THIRD_PARTY_NOTICES-scalar.txt",
            get(|| async { text(NOTICES) }),
        )
}

async fn page() -> Response {
    let mut r = (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        PAGE,
    )
        .into_response();
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    r
}

async fn init() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        INIT,
    )
        .into_response()
}

/// Sent compressed to clients that take gzip (every browser); others get it
/// unpacked once.
async fn script(headers: HeaderMap) -> Response {
    let gzip = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|e| e.trim().starts_with("gzip")));
    let mut r = if gzip {
        let mut r = SCRIPT_GZ.into_response();
        r.headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        r
    } else {
        match unpacked() {
            Some(b) => b.into_response(),
            None => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    };
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/javascript; charset=utf-8"),
    );
    // The file name carries the version.
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    h.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    r
}

fn unpacked() -> Option<&'static [u8]> {
    static JS: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    JS.get_or_init(|| {
        use std::io::Read;
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(SCRIPT_GZ)
            .read_to_end(&mut out)
            .ok()
            .map(|_| out)
    })
    .as_deref()
}

fn text(body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_names_only_this_server() {
        for s in [PAGE, INIT] {
            assert!(!s.contains("http://") && !s.contains("https://"), "{s}");
        }
        assert!(PAGE.contains(SCRIPT_PATH));
    }

    #[test]
    fn the_script_unpacks() {
        let js = unpacked().expect("gzip");
        assert!(std::str::from_utf8(js).is_ok_and(|s| s.contains("createApiReference")));
    }
}
