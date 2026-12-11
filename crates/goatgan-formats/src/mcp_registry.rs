//! MCP server catalogs: `server.json` files stored as
//! `servers/<namespace>/<name>/<version>/server.json`, a catalog document
//! (`index.json`) the server keeps beside them, and the read part of the MCP
//! registry API (`v0.1/servers`, `.../versions`, `.../versions/{version}`)
//! answered from that catalog.

use std::cmp::Ordering;

use async_trait::async_trait;
use goatgan_rules::RuleSet;
use serde_json::{json, Map, Value};

use crate::{project, Coordinates, Format, RepoAccess, Request, Response};

pub const MERGE_CATALOG: &str = "mcp-catalog";
pub const CATALOG: &str = "index.json";
/// The `_meta` key of the metadata the registry adds to each version.
pub const OFFICIAL: &str = "io.modelcontextprotocol.registry/official";
const MAX_SERVER_JSON: usize = 256 << 10;
const DEFAULT_LIMIT: usize = 30;
const MAX_LIMIT: usize = 100;

pub struct McpRegistry {
    rules: RuleSet,
}

impl McpRegistry {
    pub fn new(rules: RuleSet) -> Self {
        McpRegistry { rules }
    }
}

fn namespace_ok(s: &str) -> bool {
    !s.is_empty()
        && !matches!(s, "." | "..")
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
}

fn short_name_ok(s: &str) -> bool {
    !s.is_empty()
        && !matches!(s, "." | "..")
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// A server name: `<namespace>/<name>` (reverse DNS namespace), 3 to 200 characters.
pub fn valid_name(n: &str) -> bool {
    (3..=200).contains(&n.len())
        && n.split_once('/')
            .is_some_and(|(ns, name)| namespace_ok(ns) && short_name_ok(name))
}

/// A version: a specific release (semantic versions are compared as such),
/// never a range or `latest`.
pub fn valid_version(v: &str) -> bool {
    (1..=255).contains(&v.len())
        && v != "latest"
        && !matches!(v, "." | "..")
        && v.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'+' | b'-'))
        && !v.split(['.', '-', '+']).any(|p| matches!(p, "x" | "X"))
}

pub fn server_path(name: &str, version: &str) -> String {
    format!("servers/{name}/{version}/server.json")
}

/// `(name, version)` of a stored `server.json` path.
fn split_path(p: &str) -> Option<(String, &str)> {
    let rest = p.strip_prefix("servers/")?.strip_suffix("/server.json")?;
    let mut it = rest.split('/');
    let (ns, name, version) = (it.next()?, it.next()?, it.next()?);
    if it.next().is_some() {
        return None;
    }
    let full = format!("{ns}/{name}");
    (valid_name(&full) && valid_version(version)).then_some((full, version))
}

fn str_field<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// Checks a `server.json` and returns its name and version. Fields beyond
/// the ones checked are kept as they are.
pub fn check(server: &Value) -> Result<(String, String), String> {
    let Some(obj) = server.as_object() else {
        return Err("server.json must be a JSON object".into());
    };
    let name = str_field(server, "name").ok_or("server.json has no name")?;
    if !valid_name(name) {
        return Err(format!(
            "name {name:?} must be <namespace>/<name> (letters, digits, '.', '-'; the name may also use '_'), 3 to 200 characters"
        ));
    }
    let desc = str_field(server, "description").unwrap_or_default();
    if desc.is_empty() || desc.chars().count() > 100 {
        return Err("description must be 1 to 100 characters".into());
    }
    if let Some(t) = obj.get("title") {
        if !t
            .as_str()
            .is_some_and(|t| (1..=100).contains(&t.chars().count()))
        {
            return Err("title must be 1 to 100 characters".into());
        }
    }
    let version = str_field(server, "version").ok_or("server.json has no version")?;
    if !valid_version(version) {
        return Err(format!(
            "version {version:?} must be one release (letters, digits, '.', '_', '+', '-'), not a range or \"latest\""
        ));
    }
    let list = |k: &str| -> Result<Vec<&Value>, String> {
        match obj.get(k) {
            None => Ok(Vec::new()),
            Some(Value::Array(a)) => Ok(a.iter().collect()),
            Some(_) => Err(format!("{k} must be a list")),
        }
    };
    for (i, p) in list("packages")?.into_iter().enumerate() {
        for k in ["registryType", "identifier"] {
            if str_field(p, k).unwrap_or_default().is_empty() {
                return Err(format!("packages[{i}] has no {k}"));
            }
        }
        if str_field(p, "version") == Some("latest") {
            return Err(format!(
                "packages[{i}].version must be a specific version, not \"latest\""
            ));
        }
        let t = p.get("transport").and_then(|t| str_field(t, "type"));
        if !matches!(t, Some("stdio" | "streamable-http" | "sse")) {
            return Err(format!(
                "packages[{i}].transport.type must be stdio, streamable-http or sse"
            ));
        }
    }
    for (i, r) in list("remotes")?.into_iter().enumerate() {
        if !matches!(str_field(r, "type"), Some("streamable-http" | "sse")) {
            return Err(format!("remotes[{i}].type must be streamable-http or sse"));
        }
        let url = str_field(r, "url").unwrap_or_default();
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(format!("remotes[{i}].url must be an http or https URL"));
        }
    }
    Ok((name.to_string(), version.to_string()))
}

/// Reads and checks a `server.json`.
pub fn parse(data: &[u8]) -> Result<(Value, String, String), String> {
    if data.len() > MAX_SERVER_JSON {
        return Err(format!(
            "server.json is larger than {} KiB",
            MAX_SERVER_JSON >> 10
        ));
    }
    let v: Value =
        serde_json::from_slice(data).map_err(|e| format!("server.json is not valid JSON: {e}"))?;
    let (name, version) = check(&v)?;
    Ok((v, name, version))
}

/// Whether a JSON document looks like a `server.json` (for console uploads).
pub fn looks_like_server(v: &Value) -> bool {
    str_field(v, "name").is_some_and(|n| n.contains('/'))
        && (v.get("packages").is_some()
            || v.get("remotes").is_some()
            || str_field(v, "$schema").is_some_and(|s| s.contains("modelcontextprotocol")))
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

// ---- the catalog -------------------------------------------------------------

/// The catalog: `{"servers": [{"server": {...}, "_meta": {OFFICIAL: {...}}}]}`,
/// every stored version, sorted by name and then version text.
fn parse_catalog(data: &[u8]) -> anyhow::Result<Vec<Value>> {
    let v: Value = serde_json::from_slice(data)?;
    match v.get("servers") {
        Some(Value::Array(a)) => Ok(a.clone()),
        _ => anyhow::bail!("index.json has no servers list"),
    }
}

fn write_catalog(mut items: Vec<Value>) -> Vec<u8> {
    items.sort_by(|a, b| key(a).cmp(&key(b)));
    serde_json::to_vec_pretty(&json!({ "servers": items })).unwrap_or_default()
}

fn empty_catalog() -> Vec<u8> {
    write_catalog(Vec::new())
}

fn name_of(e: &Value) -> &str {
    e.get("server")
        .and_then(|s| str_field(s, "name"))
        .unwrap_or_default()
}

fn version_of(e: &Value) -> &str {
    e.get("server")
        .and_then(|s| str_field(s, "version"))
        .unwrap_or_default()
}

fn key(e: &Value) -> (&str, &str) {
    (name_of(e), version_of(e))
}

fn official(e: &Value) -> Option<&Map<String, Value>> {
    e.get("_meta")?.get(OFFICIAL)?.as_object()
}

fn published_at(e: &Value) -> &str {
    official(e)
        .and_then(|m| m.get("publishedAt"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn updated_at(e: &Value) -> &str {
    official(e)
        .and_then(|m| m.get("updatedAt"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn is_latest(e: &Value) -> bool {
    official(e)
        .and_then(|m| m.get("isLatest"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Newer releases sort later: semantic versions as such, other versions by
/// when they were published.
fn newer(a: &Value, b: &Value) -> Ordering {
    let (va, vb) = (version_of(a), version_of(b));
    if crate::cargo::valid_version(va) && crate::cargo::valid_version(vb) {
        crate::cargo::cmp_versions(va, vb)
    } else {
        published_at(a)
            .cmp(published_at(b))
            .then_with(|| va.cmp(vb))
    }
}

/// Sets `isLatest` on the versions of one server.
fn mark_latest(items: &mut [Value], name: &str) {
    let latest = items
        .iter()
        .filter(|e| name_of(e) == name)
        .max_by(|a, b| newer(a, b))
        .map(|e| version_of(e).to_string());
    for e in items.iter_mut().filter(|e| name_of(e) == name) {
        let flag = Some(version_of(e)) == latest.as_deref();
        if let Some(m) = e
            .get_mut("_meta")
            .and_then(|m| m.get_mut(OFFICIAL))
            .and_then(Value::as_object_mut)
        {
            m.insert("isLatest".into(), Value::Bool(flag));
        }
    }
}

/// Brings the catalog entry of one stored `server.json` in line with the file.
async fn update_catalog(repo: &dyn RepoAccess, p: &str) -> anyhow::Result<()> {
    let Some((name, version)) = split_path(p) else {
        return Ok(());
    };
    let mut items = match repo.read(CATALOG).await? {
        Some(d) => parse_catalog(&d).unwrap_or_default(),
        None => Vec::new(),
    };
    let old = items
        .iter()
        .position(|e| key(e) == (name.as_str(), version));
    let old = old.map(|i| items.remove(i));
    let server = repo
        .read_at_most(p, MAX_SERVER_JSON as u64)
        .await?
        .and_then(|d| parse(&d).ok())
        .filter(|(_, n, v)| *n == name && v == version);
    if let Some((server, _, _)) = server {
        let published = old
            .as_ref()
            .map(published_at)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(now);
        items.push(json!({
            "server": server,
            "_meta": { OFFICIAL: {
                "status": "active",
                "publishedAt": published,
                "updatedAt": now(),
                "isLatest": false,
            }},
        }));
    }
    mark_latest(&mut items, &name);
    repo.write(CATALOG, write_catalog(items)).await
}

/// Where a stored `server.json` went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub name: String,
    pub version: String,
    pub path: String,
}

/// Stores a `server.json` in a hosted catalog. `Ok(Err((status, message)))`
/// = refused: 400 for an invalid file, 409 for a version already stored.
pub async fn publish(
    repo: &dyn RepoAccess,
    data: &[u8],
) -> anyhow::Result<Result<Published, (u16, String)>> {
    let (_, name, version) = match parse(data) {
        Ok(v) => v,
        Err(e) => return Ok(Err((400, e))),
    };
    let path = server_path(&name, &version);
    if repo.exists(&path).await? {
        return Ok(Err((409, format!("{name} {version} already exists"))));
    }
    repo.write(&path, data.to_vec()).await?;
    update_catalog(repo, &path).await?;
    Ok(Ok(Published {
        name,
        version,
        path,
    }))
}

/// Group catalogs: a server belongs to the first member that has it, with
/// all of that member's versions.
fn merge_catalogs(parts: &[Vec<u8>]) -> anyhow::Result<Vec<u8>> {
    let mut out: Vec<Value> = Vec::new();
    let mut parsed = 0;
    for part in parts {
        let Ok(items) = parse_catalog(part) else {
            continue;
        };
        parsed += 1;
        let taken: std::collections::HashSet<String> =
            out.iter().map(|e| name_of(e).to_string()).collect();
        out.extend(items.into_iter().filter(|e| !taken.contains(name_of(e))));
    }
    anyhow::ensure!(parsed > 0, "no member has a valid index.json");
    Ok(write_catalog(out))
}

// ---- the registry API --------------------------------------------------------

fn pct_decode(s: &str) -> String {
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let decoded = (b[i] == b'%' && i + 2 < b.len())
            .then(|| Some(hex(b[i + 1])? << 4 | hex(b[i + 2])?))
            .flatten();
        match (b[i], decoded) {
            (_, Some(c)) => {
                out.push(c);
                i += 3;
            }
            (b'+', None) => {
                out.push(b' ');
                i += 1;
            }
            (c, None) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('=').or(Some((kv, ""))))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| pct_decode(v))
}

fn error(status: u16, msg: &str) -> Response {
    Response::json(status, &json!({ "error": msg }))
}

fn list_response(items: Vec<&Value>, next: Option<String>) -> Response {
    let mut metadata = json!({ "count": items.len() });
    if let Some(n) = next {
        metadata["nextCursor"] = Value::String(n);
    }
    Response::json(200, &json!({ "servers": items, "metadata": metadata }))
}

fn list(items: &[Value], query: &str) -> Response {
    let limit = match query_param(query, "limit").filter(|s| !s.is_empty()) {
        None => DEFAULT_LIMIT,
        Some(s) => match s.parse::<usize>() {
            Ok(n) if (1..=MAX_LIMIT).contains(&n) => n,
            _ => {
                return error(
                    400,
                    &format!("limit must be a number from 1 to {MAX_LIMIT}"),
                )
            }
        },
    };
    let since = match query_param(query, "updated_since").filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => match chrono::DateTime::parse_from_rfc3339(&s) {
            Ok(t) => Some(t),
            Err(_) => return error(400, "updated_since must be an RFC 3339 time"),
        },
    };
    let search = query_param(query, "search")
        .unwrap_or_default()
        .to_lowercase();
    let version = query_param(query, "version").filter(|s| !s.is_empty());
    let cursor = query_param(query, "cursor").filter(|s| !s.is_empty());
    let after = cursor.as_deref().and_then(|c| c.split_once(':'));
    let matching: Vec<&Value> = items
        .iter()
        .filter(|e| search.is_empty() || name_of(e).to_lowercase().contains(&search))
        .filter(|e| match version.as_deref() {
            None => true,
            Some("latest") => is_latest(e),
            Some(v) => version_of(e) == v,
        })
        .filter(|e| {
            since.is_none_or(|t| {
                chrono::DateTime::parse_from_rfc3339(updated_at(e)).is_ok_and(|u| u >= t)
            })
        })
        .filter(|e| after.is_none_or(|a| key(e) > a))
        .collect();
    let more = matching.len() > limit;
    let page: Vec<&Value> = matching.into_iter().take(limit).collect();
    let next = more
        .then(|| {
            page.last()
                .map(|e| format!("{}:{}", name_of(e), version_of(e)))
        })
        .flatten();
    list_response(page, next)
}

fn versions(items: &[Value], name: &str, version: Option<&str>) -> Response {
    let mut found: Vec<&Value> = items.iter().filter(|e| name_of(e) == name).collect();
    if found.is_empty() {
        return error(404, "Server not found");
    }
    match version {
        None => {
            found.sort_by(|a, b| {
                published_at(b)
                    .cmp(published_at(a))
                    .then_with(|| newer(b, a))
            });
            list_response(found, None)
        }
        Some(v) => match found.into_iter().find(|e| {
            if v == "latest" {
                is_latest(e)
            } else {
                version_of(e) == v
            }
        }) {
            Some(e) => Response::json(200, e),
            None => error(404, "Server not found"),
        },
    }
}

/// The registry API path below the repository: `servers`, or
/// `servers/<name>/versions[/<version>]` with the name's `/` (sent as `%2F`).
enum Api<'a> {
    List,
    Versions(String, Option<&'a str>),
}

fn api_path(p: &str) -> Option<Option<Api<'_>>> {
    let rest = p.strip_prefix("v0.1/").or_else(|| p.strip_prefix("v0/"))?;
    let rest = rest.strip_prefix("servers")?;
    if rest.is_empty() || rest == "/" {
        return Some(Some(Api::List));
    }
    let rest = rest.strip_prefix('/')?;
    let mut it = rest.splitn(4, '/');
    let (ns, name, kw) = (it.next(), it.next(), it.next());
    Some(match (ns, name, kw, it.next()) {
        (Some(ns), Some(name), Some("versions"), v) => {
            let v = v.filter(|v| !v.is_empty());
            Some(Api::Versions(format!("{ns}/{name}"), v))
        }
        _ => None,
    })
}

#[async_trait]
impl Format for McpRegistry {
    fn name(&self) -> &str {
        "mcp-registry"
    }

    fn rules(&self) -> &RuleSet {
        &self.rules
    }

    fn proxyable(&self) -> bool {
        false
    }

    fn parse_coordinates(&self, p: &str) -> Option<Coordinates> {
        let (name, version) = split_path(p)?;
        let (ns, short) = name.split_once('/')?;
        Some(Coordinates {
            namespace: ns.to_string(),
            name: short.to_string(),
            version: version.to_string(),
        })
    }

    fn version_order(&self) -> Option<fn(&str, &str) -> Ordering> {
        Some(|a, b| {
            if crate::cargo::valid_version(a) && crate::cargo::valid_version(b) {
                crate::cargo::cmp_versions(a, b)
            } else {
                a.cmp(b)
            }
        })
    }

    fn describes(&self, p: &str) -> bool {
        split_path(p).is_some()
    }

    /// A version is described by its `server.json`: `description`, and
    /// `websiteUrl` or the repository URL.
    fn index_file(&self, p: &str, data: Option<&[u8]>) -> Option<project::Indexed> {
        let c = self.parse_coordinates(p)?;
        let info = data.and_then(|d| parse(d).ok()).map(|(v, _, _)| {
            let homepage = str_field(&v, "websiteUrl")
                .or_else(|| v.get("repository").and_then(|r| str_field(r, "url")))
                .unwrap_or_default();
            project::ProjectInfo {
                description: project::clip(
                    str_field(&v, "description").unwrap_or_default().to_string(),
                    2000,
                ),
                license: String::new(),
                homepage: homepage.to_string(),
            }
        });
        Some(project::Indexed {
            key: format!("{}/{}", c.namespace, c.name),
            scope: c.namespace,
            name: c.name,
            version: Some(c.version),
            info,
        })
    }

    fn validates(&self, p: &str) -> bool {
        p.starts_with("servers/") && p.ends_with("/server.json")
    }

    fn validate_upload(&self, p: &str, data: &[u8]) -> Result<(), String> {
        let (_, name, version) = parse(data)?;
        let want = server_path(&name, &version);
        if p != want {
            return Err(format!("{name} {version} belongs at {want}"));
        }
        Ok(())
    }

    fn merge(&self, merger: &str, parts: &[Vec<u8>]) -> Option<anyhow::Result<Vec<u8>>> {
        (merger == MERGE_CATALOG).then(|| merge_catalogs(parts))
    }

    fn regenerated(&self, p: &str) -> bool {
        p == CATALOG
    }

    async fn on_changed(&self, repo: &dyn RepoAccess, p: &str) -> anyhow::Result<()> {
        update_catalog(repo, p).await
    }

    fn intercepts(&self) -> bool {
        true
    }

    async fn intercept(&self, req: &Request<'_>) -> anyhow::Result<Option<Response>> {
        if req.path == CATALOG && req.kind == "hosted" && matches!(req.method, "GET" | "HEAD") {
            if let Some(repo) = req.repo {
                if !repo.exists(CATALOG).await? {
                    return Ok(Some(Response {
                        status: 200,
                        content_type: "application/json".into(),
                        body: empty_catalog(),
                    }));
                }
            }
            return Ok(None);
        }
        let Some(api) = api_path(req.path) else {
            return Ok(None);
        };
        if !matches!(req.method, "GET" | "HEAD") {
            return Ok(Some(error(405, "this catalog is read-only through the registry API; store server.json files instead")));
        }
        let Some(api) = api else {
            return Ok(Some(error(404, "Not found")));
        };
        let items = match req.get.get(CATALOG).await? {
            Some(d) => parse_catalog(&d)?,
            None => Vec::new(),
        };
        Ok(Some(match api {
            Api::List => list(&items, req.query),
            Api::Versions(name, v) => versions(&items, &name, v),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, version: &str) -> Value {
        json!({
            "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
            "name": name,
            "description": "Weather lookups",
            "version": version,
            "packages": [{ "registryType": "npm", "identifier": "@acme/weather", "version": version,
                           "transport": { "type": "stdio" } }],
        })
    }

    #[test]
    fn names_and_versions() {
        assert!(valid_name("io.github.acme/weather"));
        assert!(valid_name("com.example/my_server-2"));
        assert!(!valid_name("weather"));
        assert!(!valid_name("a/b/c"));
        assert!(!valid_name("../x"));
        assert!(!valid_name("io.github.acme/we ather"));
        assert!(valid_version("1.0.0"));
        assert!(valid_version("2025.06.18"));
        assert!(valid_version("1.0.0+build.5"));
        for bad in [
            "latest", "^1.2.3", "~1.2.3", ">=1.2.3", "1.x", "1.*", "", "..",
        ] {
            assert!(!valid_version(bad), "{bad}");
        }
        assert_eq!(
            split_path("servers/io.github.acme/weather/1.0.0/server.json"),
            Some(("io.github.acme/weather".to_string(), "1.0.0"))
        );
        assert_eq!(split_path("servers/acme/weather/server.json"), None);
    }

    #[test]
    fn checking_server_json() {
        assert!(check(&server("io.github.acme/weather", "1.0.0")).is_ok());
        let mut s = server("io.github.acme/weather", "1.0.0");
        s["description"] = json!("x".repeat(101));
        assert!(check(&s).unwrap_err().contains("description"));
        let mut s = server("io.github.acme/weather", "1.0.0");
        s["packages"][0]["transport"]["type"] = json!("pipe");
        assert!(check(&s).unwrap_err().contains("transport"));
        let mut s = server("io.github.acme/weather", "1.0.0");
        s["remotes"] = json!([{ "type": "streamable-http", "url": "ftp://x" }]);
        assert!(check(&s).unwrap_err().contains("remotes[0].url"));
        assert!(check(&server("io.github.acme/weather", "latest")).is_err());
        assert!(looks_like_server(&server(
            "io.github.acme/weather",
            "1.0.0"
        )));
        assert!(!looks_like_server(
            &json!({ "name": "left-pad", "version": "1.0.0" })
        ));
    }

    fn entry(name: &str, version: &str, published: &str) -> Value {
        json!({ "server": server(name, version), "_meta": { OFFICIAL: {
            "status": "active", "publishedAt": published, "updatedAt": published, "isLatest": false } } })
    }

    fn body(r: &Response) -> Value {
        serde_json::from_slice(&r.body).unwrap()
    }

    #[test]
    fn latest_versions_and_listing() {
        let mut items = vec![
            entry("io.github.acme/weather", "1.10.0", "2026-01-01T00:00:00Z"),
            entry("io.github.acme/weather", "1.9.0", "2026-02-01T00:00:00Z"),
            entry("com.example/notes", "2025.1", "2026-01-01T00:00:00Z"),
            entry("com.example/notes", "2024.9", "2026-03-01T00:00:00Z"),
        ];
        mark_latest(&mut items, "io.github.acme/weather");
        mark_latest(&mut items, "com.example/notes");
        let items = parse_catalog(&write_catalog(items)).unwrap();
        let latest: Vec<_> = items
            .iter()
            .filter(|e| is_latest(e))
            .map(|e| version_of(e).to_string())
            .collect();
        // Semantic versions by order, other versions by publication time.
        assert_eq!(latest, ["2024.9", "1.10.0"]);

        let all = body(&list(&items, ""));
        assert_eq!(all["metadata"]["count"], 4);
        assert!(all["metadata"].get("nextCursor").is_none());
        assert_eq!(all["servers"][0]["server"]["name"], "com.example/notes");

        let first = body(&list(&items, "limit=3"));
        let cursor = first["metadata"]["nextCursor"]
            .as_str()
            .unwrap()
            .to_string();
        let rest = body(&list(
            &items,
            &format!("limit=3&cursor={}", cursor.replace('/', "%2F")),
        ));
        assert_eq!(rest["metadata"]["count"], 1);
        assert_eq!(rest["servers"][0]["server"]["version"], "1.9.0");

        let l = body(&list(&items, "version=latest&search=WEATHER"));
        assert_eq!(l["metadata"]["count"], 1);
        assert_eq!(l["servers"][0]["server"]["version"], "1.10.0");
        let l = body(&list(&items, "updated_since=2026-02-01T00:00:00Z"));
        assert_eq!(l["metadata"]["count"], 2);
        assert_eq!(list(&items, "limit=0").status, 400);
        assert_eq!(list(&items, "updated_since=yesterday").status, 400);

        let v = body(&versions(&items, "com.example/notes", None));
        assert_eq!(v["servers"][0]["server"]["version"], "2024.9");
        let v = versions(&items, "io.github.acme/weather", Some("latest"));
        assert_eq!(body(&v)["server"]["version"], "1.10.0");
        assert_eq!(
            versions(&items, "io.github.acme/weather", Some("3.0.0")).status,
            404
        );
        assert_eq!(
            body(&versions(&items, "x.y/z", None)),
            json!({ "error": "Server not found" })
        );
    }

    #[test]
    fn api_paths_and_merging() {
        assert!(matches!(api_path("v0.1/servers"), Some(Some(Api::List))));
        assert!(matches!(api_path("v0/servers/"), Some(Some(Api::List))));
        match api_path("v0.1/servers/io.github.acme/weather/versions/1.0.0+b") {
            Some(Some(Api::Versions(n, Some("1.0.0+b")))) => {
                assert_eq!(n, "io.github.acme/weather")
            }
            _ => panic!(),
        }
        assert!(matches!(api_path("v0.1/servers/acme/versions"), Some(None)));
        assert!(api_path("servers/a/b/1/server.json").is_none());

        let ours = write_catalog(vec![entry("io.github.acme/weather", "1.0.0", "t")]);
        let theirs = write_catalog(vec![
            entry("io.github.acme/weather", "2.0.0", "t"),
            entry("com.example/notes", "1.0.0", "t"),
        ]);
        let m = parse_catalog(&merge_catalogs(&[ours, theirs]).unwrap()).unwrap();
        let keys: Vec<_> = m
            .iter()
            .map(|e| format!("{} {}", name_of(e), version_of(e)))
            .collect();
        assert_eq!(
            keys,
            ["com.example/notes 1.0.0", "io.github.acme/weather 1.0.0"]
        );
        assert_eq!(
            pct_decode("io.github.acme%2Fweather:1.0.0%2Bb"),
            "io.github.acme/weather:1.0.0+b"
        );
    }
}
