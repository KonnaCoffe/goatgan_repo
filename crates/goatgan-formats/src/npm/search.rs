//! `npm search` (`GET /-/v1/search`): the search entry of a package document,
//! query matching and the response shape of the public registry.

use serde_json::{json, Map, Value};

use super::packument::{get_obj, sorted_versions, Doc};

/// Default and largest page size, as on the public registry.
pub const DEFAULT_SIZE: usize = 20;
pub const MAX_SIZE: usize = 250;
/// Longest `text` parameter, in bytes.
pub const MAX_TEXT: usize = 1024;

/// A parsed `text` parameter. Words match the name, description or a
/// keyword (case-insensitive substrings) and must all match;
/// `keywords:a,b` needs one of the keywords, `scope:x` the scope `@x`.
/// Other qualifiers (`author:`, `is:`, `boost-exact:`, ...) are ignored.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Query {
    words: Vec<String>,
    keywords: Vec<String>,
    scope: Option<String>,
}

impl Query {
    pub fn parse(text: &str) -> Self {
        let mut q = Query::default();
        for w in text.split_whitespace().map(str::to_lowercase) {
            match w.split_once(':') {
                Some(("keywords", ks)) => q
                    .keywords
                    .extend(ks.split(',').filter(|k| !k.is_empty()).map(str::to_string)),
                Some(("scope", s)) => q.scope = Some(s.trim_start_matches('@').to_string()),
                Some((k, _)) if k.chars().all(|c| c.is_ascii_alphabetic() || c == '-') => {}
                _ => q.words.push(w),
            }
        }
        q
    }

    /// Whether a search `package` object (see [`package`]) matches.
    pub fn matches(&self, pkg: &Value) -> bool {
        let name = str_of(pkg, "name").to_lowercase();
        let desc = str_of(pkg, "description").to_lowercase();
        let kws = keywords(pkg);
        if let Some(s) = &self.scope {
            if !name.starts_with(&format!("@{s}/")) {
                return false;
            }
        }
        if !self.keywords.is_empty() && !self.keywords.iter().any(|k| kws.contains(k)) {
            return false;
        }
        self.words
            .iter()
            .all(|w| name.contains(w) || desc.contains(w) || kws.iter().any(|k| k.contains(w)))
    }

    /// Exact name first, then names containing the words, then the rest; by
    /// name within. Ranks each package once.
    pub fn sort(&self, found: &mut [Value]) {
        let text = self.words.join(" ");
        found.sort_by_cached_key(|p| {
            let name = str_of(p, "name");
            let lower = name.to_lowercase();
            let bare = lower.rsplit('/').next().unwrap_or_default();
            let rank = if !text.is_empty() && (lower == text || bare == text) {
                0
            } else if self.words.iter().all(|w| lower.contains(w)) {
                1
            } else {
                2
            };
            (rank, name.to_string())
        });
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Keywords in lower case; npm allows an array or one comma/space separated string.
fn keywords(pkg: &Value) -> Vec<String> {
    match pkg.get("keywords") {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_lowercase)
            .collect(),
        Some(Value::String(s)) => s
            .split([',', ' '])
            .filter(|k| !k.is_empty())
            .map(str::to_lowercase)
            .collect(),
        _ => Vec::new(),
    }
}

/// `{name, email}` people of a package document as search `{username, email}`.
fn people(v: Option<&Value>) -> Value {
    let one = |p: &Value| {
        let name = p
            .get("name")
            .or_else(|| p.get("username"))
            .and_then(Value::as_str)?;
        let mut o = Map::new();
        o.insert("username".into(), name.into());
        if let Some(e) = p.get("email").and_then(Value::as_str) {
            o.insert("email".into(), e.into());
        }
        Some(Value::Object(o))
    };
    match v {
        Some(Value::Array(a)) => Value::Array(a.iter().filter_map(one).collect()),
        Some(p @ Value::Object(_)) => one(p).unwrap_or(Value::Null),
        _ => Value::Array(Vec::new()),
    }
}

/// The search `package` object of a package document: name, latest version and
/// its description, keywords, date, publisher, and the maintainers (always an
/// array: npm's result printer maps over it). `None` without name or versions.
pub fn package(doc: &[u8]) -> Option<Value> {
    let d: Doc = serde_json::from_slice(doc).ok()?;
    let name = d.get("name").and_then(Value::as_str)?.to_string();
    let versions = get_obj(&d, "versions")?;
    let latest = get_obj(&d, "dist-tags")
        .and_then(|t| t.get("latest"))
        .and_then(Value::as_str)
        .filter(|v| versions.contains_key(*v))
        .map(str::to_string)
        .or_else(|| sorted_versions(versions).pop())?;
    let man = versions.get(&latest).cloned().unwrap_or(Value::Null);
    let pick = |key: &str| man.get(key).or_else(|| d.get(key)).cloned();
    let mut p = Map::new();
    p.insert("name".into(), name.clone().into());
    if let Some((scope, _)) = name.strip_prefix('@').and_then(|n| n.split_once('/')) {
        p.insert("scope".into(), scope.into());
    } else {
        p.insert("scope".into(), "unscoped".into());
    }
    p.insert("version".into(), latest.clone().into());
    if let Some(desc) = pick("description").filter(Value::is_string) {
        p.insert("description".into(), desc);
    }
    if let Some(k) = pick("keywords").filter(|k| k.is_array() || k.is_string()) {
        p.insert("keywords".into(), k);
    }
    let time = get_obj(&d, "time");
    if let Some(date) = time
        .and_then(|t| t.get(&latest).or_else(|| t.get("modified")))
        .filter(|v| v.is_string())
    {
        p.insert("date".into(), date.clone());
    }
    p.insert("links".into(), json!({}));
    if let Some(u) = man.get("_npmUser") {
        let u = people(Some(u));
        if !u.is_null() {
            p.insert("publisher".into(), u);
        }
    }
    p.insert("maintainers".into(), people(d.get("maintainers")));
    Some(Value::Object(p))
}

/// One result entry. Scores are fixed: results come in the server's order.
pub fn object(package: Value) -> Value {
    json!({
        "package": package,
        "score": { "final": 1.0, "detail": { "quality": 1.0, "popularity": 1.0, "maintenance": 1.0 } },
        "searchScore": 1.0,
    })
}

/// Makes sure an entry from another registry carries what npm's printer needs.
pub fn normalize(mut entry: Value) -> Option<Value> {
    let pkg = entry.get_mut("package")?.as_object_mut()?;
    pkg.get("name")?.as_str()?;
    if !pkg.get("maintainers").is_some_and(Value::is_array) {
        pkg.insert("maintainers".into(), Value::Array(Vec::new()));
    }
    Some(entry)
}

/// The package name of a result entry.
pub fn entry_name(entry: &Value) -> &str {
    entry
        .get("package")
        .map(|p| str_of(p, "name"))
        .unwrap_or_default()
}

/// The response body, stamped with the current time.
pub fn response(objects: Vec<Value>, total: usize) -> Value {
    let time = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    json!({ "objects": objects, "total": total, "time": time })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> Vec<u8> {
        json!({
            "name": "@acme/left-pad",
            "dist-tags": {"latest": "1.1.0"},
            "maintainers": [{"name": "alice", "email": "a@x"}],
            "versions": {
                "1.0.0": {"description": "old"},
                "1.1.0": {"description": "Pads strings", "keywords": ["String", "pad"],
                          "_npmUser": {"name": "bob"}},
                "2.0.0-beta.1": {}
            },
            "time": {"1.1.0": "2024-01-02T00:00:00.000Z", "modified": "2025-01-01T00:00:00.000Z"}
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn package_entry() {
        let p = package(&doc()).unwrap();
        assert_eq!(p["name"], "@acme/left-pad");
        assert_eq!(p["scope"], "acme");
        assert_eq!(p["version"], "1.1.0");
        assert_eq!(p["description"], "Pads strings");
        assert_eq!(p["date"], "2024-01-02T00:00:00.000Z");
        assert_eq!(p["publisher"], json!({"username": "bob"}));
        assert_eq!(
            p["maintainers"],
            json!([{"username": "alice", "email": "a@x"}])
        );
        // Without dist-tags, the highest version.
        let p = package(br#"{"name":"x","versions":{"1.0.0":{},"1.2.0":{}}}"#).unwrap();
        assert_eq!(p["version"], "1.2.0");
        assert_eq!(p["maintainers"], json!([]));
        assert!(package(br#"{"name":"x"}"#).is_none());
        assert!(package(b"not json").is_none());
    }

    #[test]
    fn matching() {
        let p = package(&doc()).unwrap();
        let m = |q: &str| Query::parse(q).matches(&p);
        assert!(m(""));
        assert!(m("LEFT"));
        assert!(m("pads strings"));
        assert!(m("string"));
        assert!(!m("left right"));
        assert!(m("keywords:pad,nope"));
        assert!(!m("keywords:nope"));
        assert!(m("scope:acme pad"));
        assert!(m("scope:@acme"));
        assert!(!m("scope:other"));
        assert!(m("pad boost-exact:false"));
    }

    #[test]
    fn ordering() {
        let q = Query::parse("pad");
        let mut v = [
            json!({"name": "zzz", "description": "pad"}),
            json!({"name": "left-pad"}),
            json!({"name": "pad"}),
        ];
        q.sort(&mut v);
        let names: Vec<_> = v.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["pad", "left-pad", "zzz"]);
    }

    #[test]
    fn normalizes_foreign_entries() {
        let e = normalize(json!({"package": {"name": "a"}})).unwrap();
        assert_eq!(e["package"]["maintainers"], json!([]));
        assert!(normalize(json!({"package": {}})).is_none());
        assert_eq!(entry_name(&e), "a");
    }
}
