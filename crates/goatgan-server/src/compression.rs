//! zstd and gzip for text responses, so a server without a reverse proxy sends
//! its pages and metadata compressed.

use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderValue, Method};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::Router;
use tower_http::compression::predicate::{Predicate, SizeAbove};
use tower_http::compression::CompressionLayer;

/// Smaller answers fit in one packet anyway.
const MIN_SIZE: u16 = 1024;

pub(crate) fn apply(router: Router) -> Router {
    let layer = CompressionLayer::new().compress_when(SizeAbove::new(MIN_SIZE).and(IsText));
    router
        .layer(layer)
        // Outside the compression, which reads `Accept-Encoding` first.
        .layer(middleware::from_fn(as_stored))
        .layer(middleware::map_response(weaken_etag))
}

/// Takes `Accept-Encoding` off requests answered byte for byte: a `HEAD` keeps
/// the stored length, and `/v2/` is digest-addressed registry content.
async fn as_stored(mut req: Request, next: Next) -> Response {
    let stored = req.method() == Method::HEAD || req.uri().path().starts_with("/v2/");
    if stored {
        req.headers_mut().remove(header::ACCEPT_ENCODING);
    }
    next.run(req).await
}

/// An allow list: jar, tgz, nupkg and the like are compressed already, and an
/// event stream must not be buffered.
#[derive(Clone, Copy)]
struct IsText;

impl Predicate for IsText {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool
    where
        B: axum::body::HttpBody,
    {
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(is_text)
    }
}

fn is_text(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or("").trim();
    let mime = mime.to_ascii_lowercase();
    if mime == "text/event-stream" {
        return false;
    }
    mime.starts_with("text/")
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
        || matches!(
            mime.as_str(),
            "application/json" | "application/xml" | "application/javascript"
        )
}

/// The compressed bytes differ from the ones the ETag names, so it only says
/// "same content" (RFC 9110 8.8.1).
async fn weaken_etag(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    if !h.contains_key(header::CONTENT_ENCODING) {
        return resp;
    }
    let weak = h
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.starts_with("W/"))
        .and_then(|v| HeaderValue::from_str(&format!("W/{v}")).ok());
    if let Some(weak) = weak {
        h.insert(header::ETAG, weak);
    }
    resp
}

/// `If-None-Match` names `etag`, compared weakly (RFC 9110 13.1.2).
pub(crate) fn not_modified(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|t| t.trim().trim_start_matches("W/") == etag)
        })
}
