//! Language packs for the web pages (console, browse, account, npm login).
//! docs/architecture.md chapter 6.
//!
//! The pages are written in Korean and look their text up by that Korean
//! source string (gettext style), so Korean needs no messages. Built-in packs
//! live in `crates/goatgan-server/i18n/`; `i18n.extraDir/*.json` adds languages
//! or overrides built-in messages without rebuilding, read at startup.
//!
//! A pack file:
//!
//! ```json
//! { "lang": "ja", "name": "日本語",
//!   "messages": { "저장소": "リポジトリ", "파일 {n}개": { "other": "{n} 件" } } }
//! ```
//!
//! A message is a string or an object of plural forms keyed by
//! `Intl.PluralRules` categories (`one`, `other`, ...), chosen by the `n`
//! parameter. Several files of one language merge in file name order.
//!
//! `GET /i18n/langs.json` lists the languages, `GET /i18n/<lang>.json` gives
//! one language's messages, `GET /i18n/i18n.js` is the page runtime.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context};
use axum::extract::{Path as UrlPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::http::AppState;

/// The language the pages are written in.
pub const SOURCE: &str = "ko";

/// The page runtime, also inlined into pages whose policy allows only inline script.
pub const RUNTIME: &str = include_str!("../i18n/i18n.js");

const BUILTIN: &[&str] = &[
    include_str!("../i18n/ko.json"),
    include_str!("../i18n/en.console.json"),
    include_str!("../i18n/en.account.json"),
    include_str!("../i18n/en.browse.json"),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackFile {
    lang: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    messages: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LangInfo {
    pub lang: String,
    pub name: String,
}

struct Served {
    body: String,
    etag: String,
}

impl Served {
    fn new(body: String) -> Self {
        let etag = format!("\"{}\"", &hex::encode(Sha256::digest(&body))[..32]);
        Self { body, etag }
    }
}

/// Every language's messages, ready to serve.
pub struct Packs {
    langs: Vec<LangInfo>,
    list: Served,
    /// `(lang, messages JSON)`, in [`Packs::langs`] order.
    messages: Vec<(String, Served)>,
    runtime: Served,
}

fn valid_lang(s: &str) -> bool {
    let mut parts = s.split('-');
    let first = parts.next().unwrap_or_default();
    (2..=3).contains(&first.len())
        && first.bytes().all(|b| b.is_ascii_lowercase())
        && parts.all(|p| (2..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn check_message(key: &str, v: &Value) -> anyhow::Result<()> {
    match v {
        Value::String(_) => Ok(()),
        Value::Object(forms) if forms.contains_key("other") => {
            for (cat, form) in forms {
                if !matches!(
                    cat.as_str(),
                    "zero" | "one" | "two" | "few" | "many" | "other"
                ) {
                    bail!("message {key:?}: unknown plural form {cat:?}");
                }
                if !form.is_string() {
                    bail!("message {key:?}: plural form {cat:?} is not a string");
                }
            }
            Ok(())
        }
        Value::Object(_) => bail!("message {key:?}: plural forms need \"other\""),
        _ => bail!("message {key:?}: not a string or plural forms"),
    }
}

fn parse(text: &str) -> anyhow::Result<PackFile> {
    let p: PackFile = serde_json::from_str(text)?;
    if !valid_lang(&p.lang) {
        bail!(
            "lang {:?} is not a language tag such as en or pt-BR",
            p.lang
        );
    }
    for (k, v) in &p.messages {
        check_message(k, v)?;
    }
    Ok(p)
}

impl Packs {
    /// Built-in packs, then `i18n.extraDir`.
    pub fn load(cfg: &Config) -> anyhow::Result<Self> {
        Self::load_from(cfg.i18n.extra_dir.as_deref())
    }

    pub fn load_from(extra_dir: Option<&Path>) -> anyhow::Result<Self> {
        let mut files = Vec::new();
        for text in BUILTIN {
            files.push(parse(text).context("built-in language pack")?);
        }
        if let Some(dir) = extra_dir.filter(|d| d.is_dir()) {
            let mut paths = Vec::new();
            for e in std::fs::read_dir(dir).with_context(|| dir.display().to_string())? {
                let p = e?.path();
                if p.extension().is_some_and(|x| x == "json") {
                    paths.push(p);
                }
            }
            paths.sort();
            for p in paths {
                let text = std::fs::read_to_string(&p).with_context(|| p.display().to_string())?;
                files.push(parse(&text).with_context(|| p.display().to_string())?);
            }
        }
        let mut langs: Vec<LangInfo> = Vec::new();
        let mut merged: Vec<BTreeMap<String, Value>> = Vec::new();
        for f in files {
            let i = match langs.iter().position(|l| l.lang == f.lang) {
                Some(i) => i,
                None => {
                    langs.push(LangInfo {
                        lang: f.lang.clone(),
                        name: String::new(),
                    });
                    merged.push(BTreeMap::new());
                    langs.len() - 1
                }
            };
            if !f.name.trim().is_empty() {
                langs[i].name = f.name.trim().to_string();
            }
            merged[i].extend(f.messages);
        }
        for l in &mut langs {
            if l.name.is_empty() {
                l.name = l.lang.clone();
            }
        }
        let messages = langs
            .iter()
            .zip(merged)
            .map(|(l, m)| {
                let body = serde_json::to_string(&m).expect("messages serialize");
                (l.lang.clone(), Served::new(body))
            })
            .collect();
        let list = Served::new(serde_json::to_string(&langs).expect("langs serialize"));
        Ok(Self {
            langs,
            list,
            messages,
            runtime: Served::new(RUNTIME.to_string()),
        })
    }

    pub fn langs(&self) -> &[LangInfo] {
        &self.langs
    }

    /// One language's messages as JSON.
    pub fn messages(&self, lang: &str) -> Option<&str> {
        self.messages
            .iter()
            .find(|(l, _)| l == lang)
            .map(|(_, s)| s.body.as_str())
    }
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/i18n/{file}", get(serve))
}

async fn serve(
    State(st): State<AppState>,
    UrlPath(file): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    let packs = &st.i18n;
    let (served, content_type) = match file.as_str() {
        "i18n.js" => (&packs.runtime, "text/javascript; charset=utf-8"),
        "langs.json" => (&packs.list, "application/json"),
        f => match f
            .strip_suffix(".json")
            .and_then(|l| packs.messages.iter().find(|(x, _)| x == l))
        {
            Some((_, s)) => (s, "application/json"),
            None => return (StatusCode::NOT_FOUND, "not found\n").into_response(),
        },
    };
    let mut h = HeaderMap::new();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(
        header::ETAG,
        HeaderValue::from_str(&served.etag).expect("hex etag"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let fresh = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == served.etag));
    if fresh {
        return (StatusCode::NOT_MODIFIED, h).into_response();
    }
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    (h, served.body.clone()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_and_extra_packs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("ja.json"),
            r#"{ "lang": "ja", "name": "日本語", "messages": { "저장소": "リポジトリ" } }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("zz-en.json"),
            r#"{ "lang": "en", "messages": { "저장소": "Repos" } }"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("notes.txt"), "ignored").unwrap();
        let p = Packs::load_from(Some(dir.path())).unwrap();
        let langs: Vec<(&str, &str)> = p
            .langs()
            .iter()
            .map(|l| (l.lang.as_str(), l.name.as_str()))
            .collect();
        assert_eq!(
            langs,
            [("ko", "한국어"), ("en", "English"), ("ja", "日本語")]
        );
        let en: Value = serde_json::from_str(p.messages("en").unwrap()).unwrap();
        assert_eq!(
            en["저장소"], "Repos",
            "an extra pack overrides a built-in message"
        );
        assert!(p.messages("fr").is_none());
    }

    #[test]
    fn bad_packs_are_refused() {
        for bad in [
            r#"{ "lang": "EN" }"#,
            r#"{ "lang": "en", "messages": { "a": 1 } }"#,
            r#"{ "lang": "en", "messages": { "a": { "one": "x" } } }"#,
            r#"{ "lang": "en", "messages": { "a": { "other": "x", "lots": "y" } } }"#,
            r#"{ "lang": "en", "extra": true }"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(
            parse(r#"{ "lang": "pt-BR", "messages": { "a": { "one": "x", "other": "y" } } }"#)
                .is_ok()
        );
    }
}
