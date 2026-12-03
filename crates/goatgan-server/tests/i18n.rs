//! Language packs (docs/architecture.md chapter 6): every Korean text of the web
//! pages has an English message with the same `{placeholders}`, English has
//! no stale messages, and the packs are served.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use goatgan_server::i18n::Packs;
use serde_json::Value;

/// The pages, by the built-in English pack that covers them.
const SURFACES: &[(&str, &[&str])] = &[
    (
        "en.browse.json",
        &[
            "src/browse/page/browse.js",
            "src/browse/page/index.html",
            "console/theme.js",
        ],
    ),
    (
        "en.console.json",
        &[
            "console/console.js",
            "console/index.html",
            "console/theme.js",
        ],
    ),
    (
        "en.account.json",
        &[
            "src/account/pages/common.js",
            "src/account/pages/account.html",
            "src/account/pages/password_reset.html",
            "src/account/pages/not_found.html",
            "src/npm_login.html",
        ],
    ),
];

/// Marks a [`js_keys`] result that is a problem report, not a key.
const BAD: char = '\u{0}';

fn hangul(s: &str) -> bool {
    s.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c))
}

fn strip_block_comments(s: &str, open: &str, close: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find(open) {
        out.push_str(&rest[..i]);
        match rest[i + open.len()..].find(close) {
            Some(j) => rest = &rest[i + open.len() + j + close.len()..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Double-quoted string literals with Korean in them, outside comments.
/// Korean in a `'…'` literal or in the text of a template literal fails the
/// test: keys are `"…"` literals, values go in as `tr()` parameters.
fn js_keys(src: &str) -> Vec<String> {
    let cs: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    // Brace depth of each `${` we are inside; empty = top-level code.
    let mut exprs: Vec<usize> = Vec::new();
    let mut i = 0;
    // Code, or the text of a template literal (`true` when exprs says so).
    let mut in_template = false;
    let mut tmpl = String::new();
    while i < cs.len() {
        let c = cs[i];
        let next = cs.get(i + 1).copied();
        if in_template {
            match c {
                '\\' => {
                    i += 2;
                    continue;
                }
                '`' => {
                    if hangul(&tmpl) {
                        out.push(format!("{BAD}Korean text in a template literal: {tmpl}"));
                    }
                    tmpl.clear();
                    in_template = false;
                }
                '$' if next == Some('{') => {
                    if hangul(&tmpl) {
                        out.push(format!("{BAD}Korean text in a template literal: {tmpl}"));
                    }
                    tmpl.clear();
                    exprs.push(0);
                    in_template = false;
                    i += 2;
                    continue;
                }
                c => tmpl.push(c),
            }
            i += 1;
            continue;
        }
        match c {
            '/' if next == Some('/') => {
                while i < cs.len() && cs[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '/' if next == Some('*') => {
                i += 2;
                while i + 1 < cs.len() && !(cs[i] == '*' && cs[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
                continue;
            }
            '"' | '\'' => {
                let mut buf = String::new();
                i += 1;
                while i < cs.len() && cs[i] != c && cs[i] != '\n' {
                    if cs[i] == '\\' {
                        i += 1;
                        buf.push(match cs.get(i) {
                            Some('n') => '\n',
                            Some(&x) => x,
                            None => break,
                        });
                    } else {
                        buf.push(cs[i]);
                    }
                    i += 1;
                }
                if hangul(&buf) {
                    out.push(if c == '"' {
                        buf
                    } else {
                        format!("{BAD}Korean text in a '-quoted literal: {buf}")
                    });
                }
            }
            '`' => in_template = true,
            '{' => {
                if let Some(d) = exprs.last_mut() {
                    *d += 1;
                }
            }
            '}' => match exprs.last_mut() {
                Some(0) => {
                    exprs.pop();
                    in_template = true;
                }
                Some(d) => *d -= 1,
                None => {}
            },
            _ => {}
        }
        i += 1;
    }
    out
}

/// Text between tags and attribute values with Korean, outside `<!-- -->`
/// and `<script>`/`<style>`, which go through [`js_keys`].
fn html_keys(src: &str) -> Vec<String> {
    let src = strip_block_comments(src, "<!--", "-->");
    let mut out = Vec::new();
    let mut markup = String::new();
    let mut rest = src.as_str();
    while let Some(i) = rest.find("<script") {
        markup.push_str(&rest[..i]);
        let end = rest[i..]
            .find("</script>")
            .map_or(rest.len(), |j| i + j + 9);
        let block = &rest[i..end];
        let body = &block[block.find('>').map_or(0, |k| k + 1)..];
        out.extend(js_keys(body));
        rest = &rest[end..];
    }
    markup.push_str(rest);
    let markup = strip_block_comments(&markup, "<style", "</style>");
    for text in markup
        .split('<')
        .filter_map(|p| p.split_once('>').map(|x| x.1))
    {
        let t = text.trim();
        if hangul(t) {
            out.push(t.to_string());
        }
    }
    let mut r = markup.as_str();
    while let Some(i) = r.find("=\"") {
        let v = &r[i + 2..];
        let end = v.find('"').unwrap_or(v.len());
        if hangul(&v[..end]) {
            out.push(v[..end].to_string());
        }
        r = &v[end..];
    }
    out
}

fn placeholders(s: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut r = s;
    while let Some(i) = r.find('{') {
        let after = &r[i + 1..];
        match after.find('}') {
            Some(j) if after[..j].chars().all(|c| c.is_alphanumeric() || c == '_') && j > 0 => {
                out.insert(after[..j].to_string());
                r = &after[j + 1..];
            }
            _ => r = after,
        }
    }
    out
}

fn pack(file: &str) -> BTreeMap<String, Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("i18n")
        .join(file);
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    serde_json::from_value(v["messages"].clone()).unwrap()
}

#[test]
fn every_korean_text_has_an_english_message() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut problems = Vec::new();
    for (file, sources) in SURFACES {
        let en = pack(file);
        let mut used = BTreeSet::new();
        for src in *sources {
            let text = std::fs::read_to_string(root.join(src)).unwrap();
            let keys = if src.ends_with(".js") {
                js_keys(&text)
            } else {
                html_keys(&text)
            };
            for k in keys {
                if let Some(bad) = k.strip_prefix(BAD) {
                    problems.push(format!("{src}: {bad}"));
                    continue;
                }
                used.insert(k.clone());
                match en.get(&k) {
                    None => problems.push(format!("{file}: missing {k:?} ({src})")),
                    Some(v) => {
                        let forms: Vec<&str> = match v {
                            Value::String(s) => vec![s.as_str()],
                            Value::Object(o) => o.values().filter_map(Value::as_str).collect(),
                            _ => vec![],
                        };
                        for f in forms {
                            if placeholders(f) != placeholders(&k) {
                                problems
                                    .push(format!("{file}: {k:?} -> {f:?} has other placeholders"));
                            }
                        }
                    }
                }
            }
        }
        for k in en.keys() {
            if !used.contains(k) {
                problems.push(format!("{file}: {k:?} is not used by its pages"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn built_in_languages() {
    let p = Packs::load_from(None).unwrap();
    let langs: Vec<&str> = p.langs().iter().map(|l| l.lang.as_str()).collect();
    assert_eq!(langs, ["ko", "en"]);
    assert_eq!(p.messages("ko"), Some("{}"));
}

#[tokio::test]
async fn packs_are_served_and_extra_ones_added() {
    let dir = tempfile::tempdir().unwrap();
    let packs = dir.path().join("i18n.d");
    std::fs::create_dir(&packs).unwrap();
    std::fs::write(
        packs.join("ja.json"),
        r#"{ "lang": "ja", "name": "日本語", "messages": { "저장소": "リポジトリ" } }"#,
    )
    .unwrap();
    let yaml = format!(
        "data: {{ dir: '{}' }}\ni18n: {{ extraDir: '{}' }}\n",
        dir.path().join("data").display(),
        packs.display()
    );
    let cfg: goatgan_server::config::Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc, &cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();
    let get = |p: &str| http.get(format!("{base}{p}")).send();

    let langs: Value = serde_json::from_slice(
        &get("/i18n/langs.json")
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        langs,
        serde_json::json!([
            { "lang": "ko", "name": "한국어" },
            { "lang": "en", "name": "English" },
            { "lang": "ja", "name": "日本語" },
        ])
    );
    let ja: Value =
        serde_json::from_slice(&get("/i18n/ja.json").await.unwrap().bytes().await.unwrap())
            .unwrap();
    assert_eq!(ja["저장소"], "リポジトリ");
    let js = get("/i18n/i18n.js").await.unwrap();
    assert_eq!(
        js.headers()["content-type"],
        "text/javascript; charset=utf-8"
    );
    let etag = js.headers()["etag"].clone();
    let again = http
        .get(format!("{base}/i18n/i18n.js"))
        .header("If-None-Match", etag)
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), reqwest::StatusCode::NOT_MODIFIED);
    assert_eq!(get("/i18n/fr.json").await.unwrap().status(), 404);

    // A broken pack stops the start.
    std::fs::write(packs.join("bad.json"), r#"{ "lang": "x" }"#).unwrap();
    let err = goatgan_server::build(&cfg).await.err().unwrap();
    assert!(format!("{err:#}").contains("bad.json"), "{err:#}");
}
