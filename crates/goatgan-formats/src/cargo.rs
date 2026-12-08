//! Cargo registries with the sparse index protocol: `config.json`, index
//! files, downloads, `cargo publish`, yank and unyank.
//!
//! Storage layout (see `formats/cargo.yaml`):
//!
//! ```text
//! 1/a, 2/ab, 3/a/abc, ab/cd/abcd          index files, one JSON line per version
//! crates/<name>/<name>-<version>.crate    packages
//! ```
//!
//! Clients download from `api/v1/crates/<name>/<version>/download` (the `dl`
//! of the generated `config.json`), which maps to the stored package path.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::path::Path;

use async_trait::async_trait;
use goatgan_rules::RuleSet;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::{project, Coordinates, Format, RepoAccess, Request, Response};

pub const MERGE_INDEX: &str = "cargo-index";
const CRATES_IO_INDEX: &str = "index.crates.io";
const CRATES_IO_DL: &str = "https://static.crates.io/crates/";
/// Largest accepted publish metadata document.
const MAX_META: u32 = 10 << 20;

pub struct Cargo {
    rules: RuleSet,
}

impl Cargo {
    pub fn new(rules: RuleSet) -> Self {
        Self { rules }
    }
}

/// A crate name as crates.io accepts it.
pub fn valid_name(n: &str) -> bool {
    n.len() <= 64
        && n.bytes().next().is_some_and(|c| c.is_ascii_alphabetic())
        && n.bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

/// `MAJOR.MINOR.PATCH[-pre][+build]` as Cargo requires for published versions.
pub fn valid_version(v: &str) -> bool {
    let ident = |s: &str| {
        !s.is_empty()
            && s.split('.')
                .all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
    };
    let (rest, build) = match v.split_once('+') {
        Some((r, b)) => (r, Some(b)),
        None => (v, None),
    };
    let (core, pre) = match rest.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (rest, None),
    };
    let nums: Vec<&str> = core.split('.').collect();
    nums.len() == 3
        && nums.iter().all(|n| {
            !n.is_empty()
                && n.bytes().all(|c| c.is_ascii_digit())
                && (n.len() == 1 || !n.starts_with('0'))
        })
        && pre.is_none_or(ident)
        && build.is_none_or(ident)
}

/// The version without build metadata: `1.0.0+a` and `1.0.0` are the same release.
fn release(v: &str) -> &str {
    v.split('+').next().unwrap_or(v)
}

/// The index file of a crate (lowercase, as Cargo requests it).
pub fn index_path(name: &str) -> String {
    let n = name.to_ascii_lowercase();
    match n.len() {
        1 => format!("1/{n}"),
        2 => format!("2/{n}"),
        3 => format!("3/{}/{n}", &n[..1]),
        _ => format!("{}/{}/{n}", &n[..2], &n[2..4]),
    }
}

pub fn crate_path(name: &str, version: &str) -> String {
    format!("crates/{name}/{name}-{version}.crate")
}

/// `crates/<name>/<name>-<version>.crate` → (name, version).
fn parse_crate_path(p: &str) -> Option<(&str, &str)> {
    let rest = p.strip_prefix("crates/")?;
    let (name, file) = rest.split_once('/')?;
    let version = file
        .strip_suffix(".crate")?
        .strip_prefix(name)?
        .strip_prefix('-')?;
    (valid_name(name) && !version.is_empty()).then_some((name, version))
}

#[derive(Deserialize)]
struct Manifest {
    package: ManifestPackage,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ManifestPackage {
    description: Option<String>,
    license: Option<String>,
    homepage: Option<String>,
    repository: Option<String>,
}

/// Most bytes of a `.crate` unpacked to find its `Cargo.toml`.
const MAX_UNPACKED: u64 = 64 << 20;

/// `[package]` fields of the `Cargo.toml` in a `.crate` (a gzipped tar with
/// one top folder). The homepage falls back to the repository URL.
fn crate_info(data: &[u8]) -> Option<project::ProjectInfo> {
    const MAX_MANIFEST: u64 = 1 << 20;
    // The limit also bounds what `tar` reads into memory for long names.
    let gz = flate2::read::GzDecoder::new(data).take(MAX_UNPACKED);
    let mut tar = tar::Archive::new(gz);
    for entry in tar.entries().ok()? {
        let mut entry = entry.ok()?;
        let path = entry.path().ok()?.into_owned();
        let mut parts = path.components();
        let (Some(_), Some(file), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if file.as_os_str() != "Cargo.toml" || entry.size() > MAX_MANIFEST {
            continue;
        }
        let mut text = String::new();
        entry.read_to_string(&mut text).ok()?;
        let m: Manifest = toml::from_str(&text).ok()?;
        let p = m.package;
        return Some(project::ProjectInfo {
            description: project::clip(p.description.unwrap_or_default().trim().to_string(), 2000),
            license: p.license.unwrap_or_default(),
            homepage: p.homepage.or(p.repository).unwrap_or_default(),
        });
    }
    None
}

fn err(status: u16, msg: impl Into<String>) -> Response {
    Response::json(status, &json!({ "errors": [{ "detail": msg.into() }] }))
}

fn ok() -> Response {
    Response::json(200, &json!({ "ok": true }))
}

/// The lines of an index file, parsed.
fn parse_index(data: &[u8]) -> Vec<Map<String, Value>> {
    data.split(|&b| b == b'\n')
        .filter(|l| !l.iter().all(u8::is_ascii_whitespace))
        .filter_map(|l| serde_json::from_slice(l).ok())
        .collect()
}

fn render_index(entries: &[Map<String, Value>]) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    for e in entries {
        serde_json::to_writer(&mut out, e)?;
        out.push(b'\n');
    }
    Ok(out)
}

fn vers(e: &Map<String, Value>) -> &str {
    e.get("vers").and_then(Value::as_str).unwrap_or_default()
}

/// Combines group members' index files: every version once, the first member's line wins.
pub fn merge_index(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for part in parts {
        for line in part.split(|&b| b == b'\n') {
            let Ok(e) = serde_json::from_slice::<Map<String, Value>>(line) else {
                continue;
            };
            if seen.insert(vers(&e).to_string()) {
                out.extend_from_slice(line.trim_ascii());
                out.push(b'\n');
            }
        }
    }
    out
}

#[derive(Deserialize)]
struct Publish {
    name: String,
    vers: String,
    #[serde(default)]
    deps: Vec<PublishDep>,
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    links: Option<String>,
    #[serde(default)]
    rust_version: Option<String>,
}

#[derive(Deserialize)]
struct PublishDep {
    name: String,
    version_req: String,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default)]
    optional: bool,
    #[serde(default = "yes")]
    default_features: bool,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    registry: Option<String>,
    #[serde(default)]
    explicit_name_in_toml: Option<String>,
}

fn yes() -> bool {
    true
}

/// Builds the index line for a publish request.
fn index_entry(m: &Publish, cksum: &str, now: &str) -> Map<String, Value> {
    let deps: Vec<Value> = m
        .deps
        .iter()
        .map(|d| {
            let mut o = json!({
                "name": d.explicit_name_in_toml.as_deref().unwrap_or(&d.name),
                "req": d.version_req,
                "features": d.features,
                "optional": d.optional,
                "default_features": d.default_features,
                "target": d.target,
                "kind": d.kind.as_deref().unwrap_or("normal"),
            });
            if let Some(r) = &d.registry {
                o["registry"] = r.clone().into();
            }
            if d.explicit_name_in_toml.is_some() {
                o["package"] = d.name.clone().into();
            }
            o
        })
        .collect();
    // Features using `dep:` or `?/` need a newer Cargo; they go to features2.
    let (new, old): (BTreeMap<_, _>, BTreeMap<_, _>) = m
        .features
        .iter()
        .partition(|(_, v)| v.iter().any(|f| f.starts_with("dep:") || f.contains("?/")));
    let mut e = Map::new();
    e.insert("name".into(), m.name.clone().into());
    e.insert("vers".into(), m.vers.clone().into());
    e.insert("deps".into(), deps.into());
    e.insert("cksum".into(), cksum.into());
    e.insert("features".into(), json!(old));
    e.insert("yanked".into(), false.into());
    e.insert("links".into(), json!(m.links));
    if !new.is_empty() {
        e.insert("features2".into(), json!(new));
        e.insert("v".into(), 2.into());
    }
    if let Some(rv) = &m.rust_version {
        e.insert("rust_version".into(), rv.clone().into());
    }
    e.insert("pubtime".into(), now.into());
    e
}

/// The parts of a `cargo publish` body: metadata JSON and the package, which
/// is copied to a scratch file while its sha256 is computed.
struct Body {
    meta: Vec<u8>,
    file: tempfile::TempPath,
    cksum: String,
}

/// Reads `u32 LE length + JSON + u32 LE length + .crate`.
fn read_body(body: &Path, tmp_dir: &Path) -> std::io::Result<Result<Body, String>> {
    let mut f = std::io::BufReader::new(std::fs::File::open(body)?);
    let total = std::fs::metadata(body)?.len();
    let mut len = [0u8; 4];
    let read_len = |f: &mut dyn Read, len: &mut [u8; 4]| -> Option<u32> {
        f.read_exact(len).ok()?;
        Some(u32::from_le_bytes(*len))
    };
    let Some(meta_len) = read_len(&mut f, &mut len) else {
        return Ok(Err("publish body too short".into()));
    };
    if meta_len > MAX_META || u64::from(meta_len) + 8 > total {
        return Ok(Err("invalid metadata length".into()));
    }
    let mut meta = vec![0u8; meta_len as usize];
    f.read_exact(&mut meta)?;
    let Some(crate_len) = read_len(&mut f, &mut len) else {
        return Ok(Err("publish body too short".into()));
    };
    if u64::from(meta_len) + 8 + u64::from(crate_len) != total {
        return Ok(Err("package length does not match the body".into()));
    }
    if crate_len == 0 {
        return Ok(Err("empty package".into()));
    }
    let tmp = tempfile::Builder::new()
        .prefix("cargo-crate-")
        .tempfile_in(tmp_dir)?;
    let (mut out, path) = tmp.into_parts();
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 << 10];
    let mut src = f.take(u64::from(crate_len));
    let mut first = true;
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if first && !buf[..n].starts_with(&[0x1f, 0x8b]) {
            return Ok(Err("package is not a gzip archive".into()));
        }
        first = false;
        h.update(&buf[..n]);
        out.write_all(&buf[..n])?;
    }
    out.flush()?;
    Ok(Ok(Body {
        meta,
        file: path,
        cksum: hex::encode(h.finalize()),
    }))
}

/// What the server keeps from a `cargo publish` request besides the files.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PublishInfo {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// Reads the crate name and description (clipped to 2000 characters) from a
/// publish body's metadata, without the package. `None` for a malformed body,
/// which must not be published.
pub fn publish_info(body: &Path) -> std::io::Result<Option<PublishInfo>> {
    let mut f = std::fs::File::open(body)?;
    let mut len = [0u8; 4];
    if f.read_exact(&mut len).is_err() {
        return Ok(None);
    }
    let meta_len = u32::from_le_bytes(len);
    if meta_len > MAX_META {
        return Ok(None);
    }
    let mut meta = vec![0u8; meta_len as usize];
    if f.read_exact(&mut meta).is_err() {
        return Ok(None);
    }
    let info = serde_json::from_slice::<PublishInfo>(&meta).ok();
    Ok(info.map(|i| PublishInfo {
        description: i.description.map(|d| project::clip(d, 2000)),
        ..i
    }))
}

/// Crate name and newest version of an index file: the highest version that
/// is not yanked, or the highest of all when every version is yanked.
pub fn index_summary(data: &[u8]) -> Option<(String, String)> {
    let entries = parse_index(data);
    let newest = |yanked_too: bool| {
        entries
            .iter()
            .filter(|e| yanked_too || e.get("yanked") != Some(&Value::Bool(true)))
            .max_by(|a, b| cmp_versions(vers(a), vers(b)))
    };
    let e = newest(false).or_else(|| newest(true))?;
    let name = e.get("name").and_then(Value::as_str)?;
    Some((name.to_string(), vers(e).to_string()))
}

/// Semver precedence (build metadata ignored); unparsable parts compare as text.
pub fn cmp_versions(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let split = |v: &str| {
        let r = release(v);
        match r.split_once('-') {
            Some((c, p)) => (c.to_string(), Some(p.to_string())),
            None => (r.to_string(), None),
        }
    };
    let ident = |x: &str, y: &str| match (x.parse::<u64>(), y.parse::<u64>()) {
        (Ok(m), Ok(n)) => m.cmp(&n),
        (Ok(_), Err(_)) => Ordering::Less,
        (Err(_), Ok(_)) => Ordering::Greater,
        (Err(_), Err(_)) => x.cmp(y),
    };
    let dotted = |x: &str, y: &str| {
        let (mut xs, mut ys) = (x.split('.'), y.split('.'));
        loop {
            match (xs.next(), ys.next()) {
                (Some(p), Some(q)) => match ident(p, q) {
                    Ordering::Equal => continue,
                    o => return o,
                },
                (p, q) => return p.is_some().cmp(&q.is_some()),
            }
        }
    };
    let ((ca, pa), (cb, pb)) = (split(a), split(b));
    dotted(&ca, &cb).then_with(|| match (pa, pb) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(p), Some(q)) => dotted(&p, &q),
    })
}

fn is_crates_io(upstream: &str) -> bool {
    upstream
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', ':']).next().unwrap_or_default())
        .is_some_and(|host| host.eq_ignore_ascii_case(CRATES_IO_INDEX))
}

#[async_trait]
impl Format for Cargo {
    fn name(&self) -> &str {
        &self.rules.name
    }

    fn rules(&self) -> &RuleSet {
        &self.rules
    }

    fn parse_coordinates(&self, p: &str) -> Option<Coordinates> {
        let (name, version) = parse_crate_path(p)?;
        Some(Coordinates {
            namespace: String::new(),
            name: name.into(),
            version: version.into(),
        })
    }

    fn version_order(&self) -> Option<fn(&str, &str) -> std::cmp::Ordering> {
        Some(cmp_versions)
    }

    fn describes(&self, path: &str) -> bool {
        parse_crate_path(path).is_some()
    }

    fn package_of(&self, path: &str) -> Option<String> {
        if let Some((name, _)) = parse_crate_path(path) {
            return Some(name.into());
        }
        let name = path.rsplit('/').next()?;
        (valid_name(name) && index_path(name) == path).then(|| name.into())
    }

    fn index_file(&self, path: &str, data: Option<&[u8]>) -> Option<project::Indexed> {
        let (name, version) = parse_crate_path(path)?;
        Some(project::Indexed {
            key: name.into(),
            scope: String::new(),
            name: name.into(),
            version: Some(version.into()),
            info: data.and_then(crate_info),
        })
    }

    fn merge(&self, merger: &str, parts: &[Vec<u8>]) -> Option<anyhow::Result<Vec<u8>>> {
        (merger == MERGE_INDEX).then(|| Ok(merge_index(parts)))
    }

    /// `api/v1/crates/<name>/<version>/download` → `crates/<name>/<name>-<version>.crate`.
    fn asset_path(&self, p: &str) -> String {
        let dl = p
            .strip_prefix("api/v1/crates/")
            .and_then(|r| r.strip_suffix("/download"))
            .and_then(|r| r.split_once('/'))
            .filter(|(n, v)| valid_name(n) && !v.is_empty() && !v.contains('/'));
        match dl {
            Some((name, version)) => crate_path(name, version),
            None => p.to_string(),
        }
    }

    fn upstream_base(&self, upstream: &str, asset_path: &str) -> String {
        if parse_crate_path(asset_path).is_none() {
            upstream.to_string()
        } else if is_crates_io(upstream) {
            CRATES_IO_DL.to_string()
        } else {
            format!("{}/api/v1/crates/", upstream.trim_end_matches('/'))
        }
    }

    fn upstream_path(&self, asset_path: &str) -> String {
        match parse_crate_path(asset_path) {
            Some((name, version)) => format!("{name}/{version}/download"),
            None => asset_path.to_string(),
        }
    }

    async fn on_changed(&self, repo: &dyn RepoAccess, path: &str) -> anyhow::Result<()> {
        // A package removed through the generic API takes its index line with it.
        let Some((name, _)) = parse_crate_path(path) else {
            return Ok(());
        };
        let idx = index_path(name);
        let Some(data) = repo.read(&idx).await? else {
            return Ok(());
        };
        let mut entries = parse_index(&data);
        let before = entries.len();
        let mut kept = Vec::new();
        for e in entries.drain(..) {
            let n = e.get("name").and_then(Value::as_str).unwrap_or(name);
            if repo.exists(&crate_path(n, vers(&e))).await? {
                kept.push(e);
            }
        }
        if kept.len() == before {
            return Ok(());
        }
        if kept.is_empty() {
            repo.delete(&idx).await
        } else {
            repo.write(&idx, render_index(&kept)?).await
        }
    }

    fn intercepts(&self) -> bool {
        true
    }

    async fn intercept(&self, req: &Request<'_>) -> anyhow::Result<Option<Response>> {
        let p = req.path.trim_start_matches('/');
        if p == "config.json" {
            return Ok(match req.method {
                "GET" | "HEAD" => Some(self.config(req)),
                _ => None,
            });
        }
        let Some(api) = p.strip_prefix("api/v1/crates/") else {
            return Ok(None);
        };
        let action = match (req.method, api.split('/').collect::<Vec<_>>().as_slice()) {
            ("PUT", ["new"]) => Action::Publish,
            ("DELETE", [n, v, "yank"]) => Action::Yank(n, v, true),
            ("PUT", [n, v, "unyank"]) => Action::Yank(n, v, false),
            _ => return Ok(None),
        };
        let Some(repo) = req.repo.filter(|_| req.kind == "hosted") else {
            return Ok(Some(err(
                405,
                "this registry is read-only; publish to a hosted cargo repository",
            )));
        };
        match action {
            Action::Publish => {
                let body = req
                    .body
                    .ok_or_else(|| anyhow::anyhow!("publish without a spooled body"))?;
                self.publish(body, req.tmp_dir, repo).await.map(Some)
            }
            Action::Yank(name, version, yanked) => {
                self.yank(repo, name, version, yanked).await.map(Some)
            }
        }
    }
}

enum Action<'a> {
    Publish,
    Yank(&'a str, &'a str, bool),
}

impl Cargo {
    /// `auth-required` follows the caller: Cargo asks anonymously first and
    /// only sends its token after a 401, so an authenticated request here means
    /// the repository does not allow anonymous reads.
    fn config(&self, req: &Request<'_>) -> Response {
        let base = format!(
            "{}/repository/{}",
            req.base_url.trim_end_matches('/'),
            req.repo_name
        );
        Response::json(
            200,
            &json!({
                "dl": format!("{base}/api/v1/crates"),
                "api": base,
                "auth-required": !req.username.is_empty(),
            }),
        )
    }

    async fn publish(
        &self,
        body: &Path,
        tmp_dir: &Path,
        repo: &dyn RepoAccess,
    ) -> anyhow::Result<Response> {
        let (body, tmp_dir) = (body.to_path_buf(), tmp_dir.to_path_buf());
        let parsed = tokio::task::spawn_blocking(move || read_body(&body, &tmp_dir)).await??;
        let b = match parsed {
            Ok(b) => b,
            Err(e) => return Ok(err(400, e)),
        };
        let m: Publish = match serde_json::from_slice(&b.meta) {
            Ok(m) => m,
            Err(e) => return Ok(err(400, format!("invalid publish metadata: {e}"))),
        };
        if !valid_name(&m.name) {
            return Ok(err(400, format!("invalid crate name {:?}", m.name)));
        }
        if !valid_version(&m.vers) {
            return Ok(err(400, format!("invalid version {:?}", m.vers)));
        }
        if let Some(d) = m
            .deps
            .iter()
            .find(|d| !valid_name(&d.name) || d.version_req.is_empty())
        {
            return Ok(err(400, format!("invalid dependency {:?}", d.name)));
        }

        let idx = index_path(&m.name);
        let mut entries = match repo.read(&idx).await? {
            Some(d) => parse_index(&d),
            None => Vec::new(),
        };
        if let Some(other) = entries
            .iter()
            .filter_map(|e| e.get("name").and_then(Value::as_str))
            .find(|n| *n != m.name)
        {
            return Ok(err(
                409,
                format!("crate name {:?} is already taken by {other:?}", m.name),
            ));
        }
        let cpath = crate_path(&m.name, &m.vers);
        if entries.iter().any(|e| release(vers(e)) == release(&m.vers))
            || repo.exists(&cpath).await?
        {
            return Ok(err(
                409,
                format!("crate version `{}@{}` is already uploaded", m.name, m.vers),
            ));
        }

        repo.write_file(&cpath, &b.file).await?;
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        entries.push(index_entry(&m, &b.cksum, &now));
        let written = match render_index(&entries) {
            Ok(data) => repo.write(&idx, data).await,
            Err(e) => Err(e),
        };
        if let Err(e) = written {
            let _ = repo.delete(&cpath).await;
            return Err(e);
        }
        Ok(Response::json(
            200,
            &json!({ "warnings": { "invalid_categories": [], "invalid_badges": [], "other": [] } }),
        ))
    }

    async fn yank(
        &self,
        repo: &dyn RepoAccess,
        name: &str,
        version: &str,
        yanked: bool,
    ) -> anyhow::Result<Response> {
        if !valid_name(name) {
            return Ok(err(400, format!("invalid crate name {name:?}")));
        }
        let idx = index_path(name);
        let Some(data) = repo.read(&idx).await? else {
            return Ok(err(404, format!("crate `{name}` does not exist")));
        };
        let mut entries = parse_index(&data);
        let Some(e) = entries.iter_mut().find(|e| vers(e) == version) else {
            return Ok(err(404, format!("crate `{name}@{version}` does not exist")));
        };
        if e.get("yanked") != Some(&Value::Bool(yanked)) {
            e.insert("yanked".into(), yanked.into());
            repo.write(&idx, render_index(&entries)?).await?;
        }
        Ok(ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cargo() -> Cargo {
        Cargo::new(RuleSet::parse(include_str!("../../../formats/cargo.yaml")).unwrap())
    }

    #[test]
    fn index_paths() {
        for (name, want) in [
            ("a", "1/a"),
            ("ab", "2/ab"),
            ("abc", "3/a/abc"),
            ("Serde", "se/rd/serde"),
            ("cargo_x-y", "ca/rg/cargo_x-y"),
        ] {
            assert_eq!(index_path(name), want);
        }
        let f = cargo();
        for p in ["1/a", "2/ab", "3/a/abc", "se/rd/serde"] {
            let pol = f.rules().matches(p).unwrap();
            assert_eq!(pol.kind, "index", "{p}");
            assert_eq!(pol.merge.as_deref(), Some(MERGE_INDEX));
        }
        for bad in [
            "config.json",
            "se/rd",
            "SE/rd/serde",
            "1/ab",
            "api/v1/crates/new",
        ] {
            assert!(f.rules().matches(bad).is_none(), "{bad}");
        }
        assert_eq!(
            f.rules()
                .matches("crates/Serde/Serde-1.0.0.crate")
                .unwrap()
                .kind,
            "package"
        );
    }

    #[test]
    fn download_paths() {
        let f = cargo();
        assert_eq!(
            f.asset_path("api/v1/crates/Inflector/0.11.4/download"),
            "crates/Inflector/Inflector-0.11.4.crate"
        );
        assert_eq!(f.asset_path("se/rd/serde"), "se/rd/serde");
        assert_eq!(
            f.asset_path("api/v1/crates/../x/download"),
            "api/v1/crates/../x/download"
        );
        let a = "crates/itoa/itoa-1.0.11.crate";
        assert_eq!(f.upstream_path(a), "itoa/1.0.11/download");
        assert_eq!(
            f.upstream_base("https://index.crates.io/", a),
            "https://static.crates.io/crates/"
        );
        assert_eq!(
            f.upstream_base("http://h:1/repository/c", a),
            "http://h:1/repository/c/api/v1/crates/"
        );
        assert_eq!(
            f.upstream_base("https://index.crates.io/", "it/oa/itoa"),
            "https://index.crates.io/"
        );
        assert_eq!(f.upstream_path("it/oa/itoa"), "it/oa/itoa");
        assert_eq!(
            f.parse_coordinates(a),
            Some(Coordinates {
                namespace: String::new(),
                name: "itoa".into(),
                version: "1.0.11".into()
            })
        );
    }

    #[test]
    fn names_and_versions() {
        for ok in ["a", "serde_json", "Inflector", "x-1"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "1a", "-a", "a.b", "a/b", &"a".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
        for ok in ["0.1.0", "1.2.3-alpha.1", "1.0.0+build.5", "10.20.30-rc-1+x"] {
            assert!(valid_version(ok), "{ok}");
        }
        for bad in [
            "1.0",
            "01.0.0",
            "1.0.0-",
            "1.0.0+",
            "1.0.0-a..b",
            "a.b.c",
            "1.0.0/x",
        ] {
            assert!(!valid_version(bad), "{bad}");
        }
        assert_eq!(release("1.0.0+x"), "1.0.0");
    }

    #[test]
    fn version_order() {
        use std::cmp::Ordering::*;
        for (a, b, want) in [
            ("1.0.0", "1.0.0+x", Equal),
            ("1.10.0", "1.9.0", Greater),
            ("1.0.0-alpha", "1.0.0", Less),
            ("1.0.0-alpha.1", "1.0.0-alpha", Greater),
            ("1.0.0-alpha.2", "1.0.0-alpha.10", Less),
            ("1.0.0-alpha.beta", "1.0.0-alpha.1", Greater),
        ] {
            assert_eq!(cmp_versions(a, b), want, "{a} vs {b}");
        }
        let idx = b"{\"name\":\"Demo\",\"vers\":\"0.9.0\"}\n{\"name\":\"Demo\",\"vers\":\"1.0.0\",\"yanked\":true}\n{\"name\":\"Demo\",\"vers\":\"0.10.0\"}\n";
        assert_eq!(index_summary(idx), Some(("Demo".into(), "0.10.0".into())));
        let all_yanked = b"{\"name\":\"d\",\"vers\":\"1.0.0\",\"yanked\":true}\n";
        assert_eq!(
            index_summary(all_yanked),
            Some(("d".into(), "1.0.0".into()))
        );
        assert_eq!(index_summary(b""), None);
    }

    #[test]
    fn a_crate_is_unpacked_only_so_far() {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        let mut add = |name: &str, size: u64, data: &mut dyn std::io::Read| {
            let mut h = tar::Header::new_gnu();
            h.set_size(size);
            tar.append_data(&mut h, name, data).unwrap();
        };
        let big = MAX_UNPACKED + 1;
        add(
            "a-1.0.0/big",
            big,
            &mut std::io::Read::take(std::io::repeat(0), big),
        );
        let toml = b"[package]\nname = \"a\"\n";
        add("a-1.0.0/Cargo.toml", toml.len() as u64, &mut &toml[..]);
        let data = tar.into_inner().unwrap().finish().unwrap();
        assert!(crate_info(&data).is_none());
    }

    #[test]
    fn publish_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("body");
        let meta = br#"{"name":"demo","vers":"0.1.0","description":"A demo"}"#;
        let mut b = (meta.len() as u32).to_le_bytes().to_vec();
        b.extend_from_slice(meta);
        b.extend_from_slice(&3u32.to_le_bytes());
        b.extend_from_slice(b"\x1f\x8bx");
        std::fs::write(&p, &b).unwrap();
        assert_eq!(
            publish_info(&p).unwrap(),
            Some(PublishInfo {
                name: "demo".into(),
                description: Some("A demo".into())
            })
        );
        std::fs::write(&p, b"\x01").unwrap();
        assert_eq!(publish_info(&p).unwrap(), None);

        let meta = json!({"name": "demo", "description": "é".repeat(5000)}).to_string();
        let mut b = (meta.len() as u32).to_le_bytes().to_vec();
        b.extend_from_slice(meta.as_bytes());
        std::fs::write(&p, &b).unwrap();
        let d = publish_info(&p).unwrap().unwrap().description.unwrap();
        assert_eq!(d.chars().count(), 2000);
    }

    #[test]
    fn merging() {
        let a = b"{\"name\":\"x\",\"vers\":\"1.0.0\",\"yanked\":true}\n{\"name\":\"x\",\"vers\":\"1.1.0\"}\n".to_vec();
        let b = b"{\"name\":\"x\",\"vers\":\"1.0.0\",\"yanked\":false}\n{\"name\":\"x\",\"vers\":\"0.9.0\"}\njunk\n".to_vec();
        let out = String::from_utf8(merge_index(&[a, b])).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("\"yanked\":true"));
        assert!(lines[2].contains("0.9.0"));
    }

    #[test]
    fn entries() {
        let m: Publish = serde_json::from_value(json!({
            "name": "demo", "vers": "0.1.0",
            "deps": [
                {"name": "serde", "version_req": "^1", "features": ["derive"], "optional": true,
                 "default_features": true, "target": null, "kind": "normal",
                 "registry": "https://github.com/rust-lang/crates.io-index"},
                {"name": "log", "version_req": "^0.4", "explicit_name_in_toml": "logging", "kind": "dev"}
            ],
            "features": {"default": ["std"], "std": [], "ser": ["dep:serde"]},
            "rust_version": "1.70"
        }))
        .unwrap();
        let e = Value::Object(index_entry(&m, "abc", "2026-01-01T00:00:00Z"));
        assert_eq!(e["deps"][0]["req"], "^1");
        assert_eq!(
            e["deps"][0]["registry"],
            "https://github.com/rust-lang/crates.io-index"
        );
        assert_eq!(e["deps"][1]["name"], "logging");
        assert_eq!(e["deps"][1]["package"], "log");
        assert_eq!(e["deps"][1]["kind"], "dev");
        assert!(e["features"].get("ser").is_none());
        assert_eq!(e["features2"]["ser"], json!(["dep:serde"]));
        assert_eq!(e["v"], 2);
        assert_eq!(e["cksum"], "abc");
        assert_eq!(e["yanked"], false);
    }
}
