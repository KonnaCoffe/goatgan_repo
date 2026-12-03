//! Version badges for READMEs: `GET /badge/{repo}/{project key}`, an SVG in
//! the shields.io "flat" look. A badge follows the
//! repository's read rights (a private repository's badge needs credentials,
//! so it only shows to signed-in viewers) and is cached for five minutes.
//!
//! Query: `type=stable,rc` picks the release types to consider (default
//! `stable`; when none matches, the highest version of any type is shown),
//! `label=` replaces the project name, `style=flat-square` drops the
//! rounded corners and shine, `color=` sets the right side (hex, 3 or 6 digits).

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use goatgan_formats::project::{release_type, ReleaseType};
use serde::Deserialize;

use super::readable;
use crate::http::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/badge/{repo}/{*key}", get(badge))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BadgeQuery {
    #[serde(rename = "type")]
    types: String,
    label: String,
    style: String,
    color: String,
}

const STABLE: &str = "007ec6";
const PRE: &str = "fe7d37";
const NONE: &str = "9f9f9f";
const LABEL: &str = "555";

async fn badge(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((name, key)): Path<(String, String)>,
    Query(q): Query<BadgeQuery>,
) -> Response {
    match render(&st, &headers, &name, &key, &q).await {
        Ok(r) => r,
        Err(e) => crate::http::internal(e),
    }
}

async fn render(
    st: &AppState,
    headers: &HeaderMap,
    name: &str,
    key: &str,
    q: &BadgeQuery,
) -> anyhow::Result<Response> {
    let who = match crate::http::principal(&st.svc, headers).await {
        Ok(w) => w,
        Err(r) => return Ok(r),
    };
    let not_found = || crate::http::text(StatusCode::NOT_FOUND, "not found").into_response();
    // A badge never says whether a repository it may not show exists.
    let Some(r) = st.svc.repo(name) else {
        return Ok(not_found());
    };
    if !r.active || !readable(st, who.as_ref(), &r).await? {
        return Ok(not_found());
    }
    let Some(p) = st.svc.db.project_by_key(r.id, key).await? else {
        return Ok(not_found());
    };
    let versions = st.svc.db.project_versions(&[p.id]).await?;
    if versions.is_empty() {
        return Ok(not_found());
    }
    let mut wanted = Vec::new();
    for t in q.types.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        match ReleaseType::parse(t) {
            Some(t) => wanted.push(t),
            None => {
                return Ok(crate::http::text(
                    StatusCode::BAD_REQUEST,
                    format!("unknown type {t:?}"),
                ))
            }
        }
    }
    if wanted.is_empty() {
        wanted.push(ReleaseType::Stable);
    }
    let names: Vec<&str> = versions.iter().map(|v| v.version.as_str()).collect();
    let order = r.format.version_order();
    let pick = |keep: &dyn Fn(&str) -> bool| -> Option<&str> {
        let mut it = names.iter().copied().filter(|v| keep(v));
        match order {
            Some(c) => it.max_by(|a, b| c(a, b)),
            None => it.next_back(),
        }
    };
    let version = pick(&|v| wanted.contains(&release_type(v))).or_else(|| pick(&|_| true));
    let message = version.unwrap_or("no release");
    let color = if !q.color.is_empty() && valid_hex(&q.color) {
        q.color.as_str()
    } else {
        match version.map(release_type) {
            None => NONE,
            Some(ReleaseType::Stable) => STABLE,
            Some(_) => PRE,
        }
    };
    let label = if q.label.is_empty() {
        &p.name
    } else {
        &q.label
    };
    let svg = svg(label, message, color, q.style == "flat-square");
    let cache = if r.settings.visibility.anonymous_read() {
        "public, max-age=300"
    } else {
        "private, max-age=300"
    };
    Ok((
        [
            (header::CONTENT_TYPE, "image/svg+xml; charset=utf-8"),
            (header::CACHE_CONTROL, cache),
        ],
        svg,
    )
        .into_response())
}

fn valid_hex(s: &str) -> bool {
    matches!(s.len(), 3 | 6) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Approximate advance of one character of 11px Verdana, in pixels. The
/// SVG asks the renderer to fit the text to it (`textLength`), so small
/// errors only stretch or squeeze the text slightly.
fn char_width(c: char) -> f64 {
    match c {
        'i' | 'l' | '.' | ',' | ':' | ';' | '\'' | '|' | '!' => 3.4,
        'f' | 'j' | 't' | 'r' | 'I' | '(' | ')' | '[' | ']' | '{' | '}' | ' ' | '-' | '/' => 4.6,
        'm' | 'w' => 9.9,
        'M' | 'W' => 10.6,
        '@' | '%' => 10.9,
        '0'..='9' => 7.0,
        'a'..='z' | '_' | '+' | '=' | '~' | '#' | '$' | '?' | '*' => 6.6,
        'A'..='Z' | '&' => 7.6,
        c if c.is_ascii() => 6.6,
        // CJK and other wide scripts.
        _ => 11.0,
    }
}

fn text_width(s: &str) -> f64 {
    s.chars().map(char_width).sum()
}

fn escape(s: &str) -> String {
    s.chars()
        .take(100)
        .map(|c| match c {
            '&' => "&amp;".to_string(),
            '<' => "&lt;".to_string(),
            '>' => "&gt;".to_string(),
            '"' => "&quot;".to_string(),
            '\'' => "&#39;".to_string(),
            c if c.is_control() => String::new(),
            c => c.to_string(),
        })
        .collect()
}

fn svg(label: &str, message: &str, color: &str, square: bool) -> String {
    let lt = text_width(label).ceil();
    let mt = text_width(message).ceil();
    let (lw, mw) = (lt + 10.0, mt + 10.0);
    let w = lw + mw;
    let (l, m) = (escape(label), escape(message));
    let rx = if square { 0 } else { 3 };
    let shine = if square {
        String::new()
    } else {
        format!(r##"<rect width="{w}" height="20" fill="url(#s)"/>"##)
    };
    let text = |x: f64, len: f64, s: &str| {
        format!(
            r##"<text aria-hidden="true" x="{x}" y="150" fill="#010101" fill-opacity=".3" transform="scale(.1)" textLength="{len}">{s}</text><text x="{x}" y="140" transform="scale(.1)" fill="#fff" textLength="{len}">{s}</text>"##,
            x = x * 10.0,
            len = len * 10.0,
        )
    };
    format!(
        concat!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="20" role="img" aria-label="{l}: {m}">"##,
            r##"<title>{l}: {m}</title>"##,
            r##"<linearGradient id="s" x2="0" y2="100%"><stop offset="0" stop-color="#bbb" stop-opacity=".1"/><stop offset="1" stop-opacity=".1"/></linearGradient>"##,
            r##"<clipPath id="r"><rect width="{w}" height="20" rx="{rx}" fill="#fff"/></clipPath>"##,
            r##"<g clip-path="url(#r)"><rect width="{lw}" height="20" fill="#{label_color}"/><rect x="{lw}" width="{mw}" height="20" fill="#{color}"/>{shine}</g>"##,
            r##"<g fill="#fff" text-anchor="middle" font-family="Verdana,Geneva,DejaVu Sans,sans-serif" text-rendering="geometricPrecision" font-size="110">{lt}{mt}</g></svg>"##
        ),
        w = w,
        l = l,
        m = m,
        rx = rx,
        lw = lw,
        mw = mw,
        label_color = LABEL,
        color = color,
        shine = shine,
        lt = text(lw / 2.0, lt, &l),
        mt = text(lw + mw / 2.0, mt, &m),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_is_escaped_and_sized() {
        let s = svg("a<b", "1.0", STABLE, false);
        assert!(s.contains("a&lt;b: 1.0"), "{s}");
        assert!(!s.contains("a<b"));
        assert!(s.contains(r#"fill="url(#s)""#));
        let sq = svg("x", "y", "abc", true);
        assert!(sq.contains(r#"rx="0""#) && !sq.contains("url(#s)\"/>"));
        assert!(
            valid_hex("abc") && valid_hex("00ff00") && !valid_hex("red") && !valid_hex("12345")
        );
    }
}
