//! The npm registry protocol (install, publish, dist-tags, deprecate,
//! unpublish) on top of the generic repository model.
//!
//! Storage layout (see `formats/npm.yaml`):
//!
//! ```text
//! <package>/packument.json   package document (all versions, dist-tags, times)
//! <package>/-/<file>.tgz     tarballs
//! ```

mod packument;
mod scan;
pub mod search;
pub mod semver;
pub mod tarball;

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::Path;

use async_trait::async_trait;
use base64::Engine;
use goatgan_rules::RuleSet;
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::{Digest, Sha512};

use crate::{project, Coordinates, Format, RepoAccess, Request, Response};
use packument::{get_obj, obj, sorted_versions, Doc};
use scan::Span;

/// Description, licence and homepage of the `latest` version (the
/// package-level description when that version has none).
fn packument_info(data: &[u8]) -> Option<project::ProjectInfo> {
    let doc: Value = serde_json::from_slice(data).ok()?;
    let latest = doc
        .pointer("/dist-tags/latest")
        .and_then(Value::as_str)
        .and_then(|v| doc.get("versions")?.get(v));
    let field = |k: &str| {
        latest
            .and_then(|l| l.get(k))
            .or_else(|| doc.get(k))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let text = |v: Value| match v {
        Value::String(s) => s.trim().to_string(),
        // Old packages: `{ "type": "MIT", "url": ... }`.
        Value::Object(o) => o
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    };
    Some(project::ProjectInfo {
        description: project::clip(text(field("description")), 2000),
        license: text(field("license")),
        homepage: text(field("homepage")),
    })
}

pub const MERGE_PACKUMENT: &str = "npm-packument";
const PACKUMENT: &str = "packument.json";
/// Largest accepted publish document.
const MAX_BODY: u64 = 512 << 20;
/// Largest stored package document. Every read parses it whole, at several
/// times its size in memory.
const MAX_PACKUMENT: usize = 16 << 20;

pub struct Npm {
    rules: RuleSet,
    now: fn() -> chrono::DateTime<chrono::Utc>,
}

impl Npm {
    pub fn new(rules: RuleSet) -> Self {
        Self {
            rules,
            now: chrono::Utc::now,
        }
    }

    fn timestamp(&self) -> String {
        (self.now)().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }
}

/// `[@scope/]name` as the npm registry accepts it.
pub fn valid_package(n: &str) -> bool {
    fn part(s: &str) -> bool {
        let mut cs = s.bytes();
        let first_ok = cs.next().is_some_and(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'~' || c == b'-'
        });
        first_ok
            && cs.all(|c| {
                c.is_ascii_lowercase()
                    || c.is_ascii_digit()
                    || matches!(c, b'.' | b'_' | b'~' | b'-')
            })
    }
    if n.len() > 214 {
        return false;
    }
    match n.strip_prefix('@') {
        Some(rest) => rest
            .split_once('/')
            .is_some_and(|(scope, name)| part(scope) && part(name)),
        None => part(n),
    }
}

fn resp(status: u16, v: Value) -> Response {
    Response::json(status, &v)
}

fn err(status: u16, msg: impl Into<String>) -> Response {
    resp(status, json!({ "error": msg.into() }))
}

fn next_rev(old: Option<&Value>) -> String {
    let n: u64 = old
        .and_then(Value::as_str)
        .and_then(|s| s.split('-').next()?.parse().ok())
        .unwrap_or(0);
    format!("{}-goatgan", n + 1)
}

#[async_trait]
impl Format for Npm {
    fn name(&self) -> &str {
        &self.rules.name
    }

    fn rules(&self) -> &RuleSet {
        &self.rules
    }

    /// Reads `<[@scope/]name>/-/<name>-<version>.tgz`.
    fn parse_coordinates(&self, p: &str) -> Option<Coordinates> {
        let (pkg, file) = p.split_once("/-/")?;
        let file = file.strip_suffix(".tgz")?;
        let (scope, name) = pkg.split_once('/').unwrap_or(("", pkg));
        let version = file.strip_prefix(name)?.strip_prefix('-')?;
        Some(Coordinates {
            namespace: scope.into(),
            name: name.into(),
            version: version.into(),
        })
    }

    fn version_order(&self) -> Option<fn(&str, &str) -> std::cmp::Ordering> {
        Some(semver::compare)
    }

    fn describes(&self, path: &str) -> bool {
        path.ends_with(&format!("/{PACKUMENT}"))
    }

    /// Tarballs are versions; the packument describes the whole package
    /// with the fields of its `latest` version.
    fn index_file(&self, path: &str, data: Option<&[u8]>) -> Option<project::Indexed> {
        if let Some(c) = self.parse_coordinates(path) {
            return Some(project::Indexed {
                key: self.project_key(&c.namespace, &c.name),
                scope: c.namespace,
                name: c.name,
                version: Some(c.version),
                info: None,
            });
        }
        let pkg = path.strip_suffix(&format!("/{PACKUMENT}"))?;
        let (scope, name) = match pkg.split_once('/') {
            Some((s, n)) if s.starts_with('@') => (s, n),
            Some(_) => return None,
            None => ("", pkg),
        };
        Some(project::Indexed {
            key: pkg.to_string(),
            scope: scope.into(),
            name: name.into(),
            version: None,
            info: data.and_then(packument_info),
        })
    }

    fn merge(&self, merger: &str, parts: &[Vec<u8>]) -> Option<anyhow::Result<Vec<u8>>> {
        (merger == MERGE_PACKUMENT).then(|| packument::merge(parts))
    }

    fn asset_path(&self, p: &str) -> String {
        if p.starts_with("-/") || p.contains("/-/") {
            p.to_string() // tarballs and registry endpoints keep their path
        } else {
            format!("{p}/{PACKUMENT}")
        }
    }

    fn upstream_path(&self, p: &str) -> String {
        p.strip_suffix(&format!("/{PACKUMENT}"))
            .unwrap_or(p)
            .to_string()
    }

    fn rewrites(&self, asset_path: &str) -> bool {
        asset_path.ends_with(&format!("/{PACKUMENT}"))
    }

    fn rewrite(&self, data: &[u8], repo_name: &str, base_url: &str) -> anyhow::Result<Vec<u8>> {
        packument::rewrite_tarballs(data, repo_name, base_url)
    }

    fn listed_files(&self, asset_path: &str) -> Option<String> {
        let pkg = asset_path.strip_suffix(&format!("/{PACKUMENT}"))?;
        Some(format!("{pkg}/-/"))
    }

    fn prune(&self, data: &[u8], present: &HashSet<String>) -> anyhow::Result<Option<Vec<u8>>> {
        packument::prune(data, present)
    }

    fn intercepts(&self) -> bool {
        true
    }

    async fn intercept(&self, req: &Request<'_>) -> anyhow::Result<Option<Response>> {
        self.handle(req, req.repo).await
    }
}

impl Npm {
    async fn handle(
        &self,
        req: &Request<'_>,
        repo: Option<&dyn RepoAccess>,
    ) -> anyhow::Result<Option<Response>> {
        let p = req.path.trim_start_matches('/');
        match p {
            "-/ping" if req.method == "GET" => return Ok(Some(resp(200, json!({})))),
            "-/whoami" if req.method == "GET" => {
                return Ok(Some(match req.username {
                    "" => err(401, "not authenticated"),
                    u => resp(200, json!({ "username": u })),
                }))
            }
            _ => {}
        }
        if let Some(rest) = p.strip_prefix("-/package/") {
            return self.dist_tags(req, repo, rest).await;
        }

        // Remaining intercepts are writes to hosted repositories.
        if req.method != "PUT" && req.method != "DELETE" {
            return Ok(None);
        }
        let Some(repo) = repo.filter(|_| req.kind == "hosted") else {
            return Ok(Some(err(
                405,
                "this repository is read-only; publish to a hosted npm repository",
            )));
        };
        if p.starts_with("-/") {
            return Ok(Some(err(404, "unsupported endpoint")));
        }

        // <pkg>/-/<file>/-rev/<rev>   delete one tarball (npm unpublish)
        // <pkg>/-rev/<rev>            update or delete a package document
        if let Some((pkg, rest)) = p.split_once("/-/") {
            if req.method == "DELETE" {
                if let Some((file, _rev)) = rest.split_once("/-rev/") {
                    let pkg = strip_repo_prefix(pkg, req.repo_name);
                    if !valid_package(pkg) || file.contains('/') {
                        return Ok(Some(err(400, "invalid path")));
                    }
                    repo.delete(&format!("{pkg}/-/{file}")).await?;
                    return Ok(Some(resp(200, json!({ "ok": true }))));
                }
            }
            return Ok(Some(err(405, "method not allowed")));
        }
        let pkg = p.split_once("/-rev/").map_or(p, |(pkg, _)| pkg);
        if !valid_package(pkg) {
            return Ok(Some(err(400, "invalid package name")));
        }
        match req.method {
            "PUT" => {
                let body = req
                    .body
                    .ok_or_else(|| anyhow::anyhow!("publish without a spooled body"))?;
                self.publish(pkg, body, req.tmp_dir, repo).await.map(Some)
            }
            _ => self.unpublish_all(pkg, repo).await.map(Some),
        }
    }

    async fn load(&self, repo: &dyn RepoAccess, pkg: &str) -> anyhow::Result<Option<Doc>> {
        let Some(b) = repo.read(&format!("{pkg}/{PACKUMENT}")).await? else {
            return Ok(None);
        };
        let d = serde_json::from_slice(&b)
            .map_err(|e| anyhow::anyhow!("corrupt package document for {pkg}: {e}"))?;
        Ok(Some(d))
    }

    /// Stores the document under a new revision, or answers 413 when it
    /// would pass [`MAX_PACKUMENT`].
    async fn save(
        &self,
        repo: &dyn RepoAccess,
        pkg: &str,
        d: &mut Doc,
    ) -> anyhow::Result<Result<String, Response>> {
        let rev = next_rev(d.get("_rev"));
        d.insert("_rev".into(), rev.clone().into());
        let data = serde_json::to_vec(d)?;
        if data.len() > MAX_PACKUMENT {
            return Ok(Err(err(
                413,
                format!("package document would be larger than {MAX_PACKUMENT} bytes"),
            )));
        }
        repo.write(&format!("{pkg}/{PACKUMENT}"), data).await?;
        Ok(Ok(rev))
    }

    /// PUT /<pkg>: a new version with attachments, or (without attachments) a
    /// metadata update such as deprecate or unpublishing a version. Memory use
    /// does not depend on the tarball size: the request document is scanned
    /// from disk and each tarball is decoded straight into a scratch file.
    async fn publish(
        &self,
        pkg: &str,
        body: &Path,
        tmp_dir: &Path,
        repo: &dyn RepoAccess,
    ) -> anyhow::Result<Response> {
        if tokio::fs::metadata(body).await?.len() > MAX_BODY {
            return Ok(err(413, "package too large"));
        }
        let path = body.to_path_buf();
        let scanned = tokio::task::spawn_blocking(move || {
            let f = std::fs::File::open(&path).map_err(|e| e.to_string())?;
            scan::scan_publish(f)
        })
        .await?;
        let (skeleton, spans) = match scanned {
            Ok(s) => s,
            Err(e) => return Ok(err(400, format!("invalid publish document: {e}"))),
        };
        let Ok(input) = serde_json::from_slice::<Doc>(&skeleton) else {
            return Ok(err(400, "invalid JSON body"));
        };
        if input.get("name").and_then(Value::as_str) != Some(pkg) {
            return Ok(err(400, "package name in body does not match the URL"));
        }
        let existing = self.load(repo, pkg).await?;
        if spans.is_empty() {
            return match existing {
                None => Ok(err(404, "package not found")),
                Some(cur) => self.update_meta(pkg, &input, cur, repo).await,
            };
        }

        let now = self.timestamp();
        let mut result = existing.unwrap_or_else(|| {
            let mut d = Doc::new();
            d.insert("_id".into(), pkg.into());
            d.insert("name".into(), pkg.into());
            d.insert("time".into(), json!({ "created": now }));
            d
        });
        let empty = Doc::new();
        let new_versions = get_obj(&input, "versions").unwrap_or(&empty);

        let mut dup: Vec<&String> = new_versions
            .keys()
            .filter(|v| get_obj(&result, "versions").is_some_and(|vs| vs.contains_key(*v)))
            .collect();
        if !dup.is_empty() {
            dup.sort();
            let list: Vec<&str> = dup.iter().map(|s| s.as_str()).collect();
            return Ok(err(
                403,
                format!(
                    "You cannot publish over the previously published versions: {}.",
                    list.join(", ")
                ),
            ));
        }

        let base = pkg.rsplit_once('/').map_or(pkg, |(_, b)| b);
        let mut uploads: Vec<(String, String, Span)> = Vec::new();
        for ver in sorted_versions(new_versions) {
            if !new_versions[&ver].is_object() || !semver::valid(&ver) {
                return Ok(err(400, format!("invalid version {ver:?}")));
            }
            let file = format!("{base}-{ver}.tgz"); // name served by the registry: no scope
                                                    // npm names the attachment after the full package name, scope included.
            let sp = spans
                .get(&format!("{pkg}-{ver}.tgz"))
                .or_else(|| spans.get(&file))
                .filter(|sp| sp.n > 0);
            let Some(sp) = sp else {
                return Ok(err(
                    400,
                    format!("missing attachment {file} for version {ver}"),
                ));
            };
            uploads.push((ver, file, *sp));
        }
        if uploads.len() != spans.len() {
            return Ok(err(400, "attachments do not match the published versions"));
        }

        // Tarballs first: the document must never reference a missing file. If
        // any fails, remove those already stored so a failed publish leaves nothing.
        let mut stored: Vec<String> = Vec::new();
        let outcome = self
            .store_tarballs(pkg, body, tmp_dir, repo, &uploads, &mut stored)
            .await;
        let dists = match outcome {
            Ok(Ok(d)) => d,
            Ok(Err(r)) => {
                rollback(repo, &stored).await;
                return Ok(r);
            }
            Err(e) => {
                rollback(repo, &stored).await;
                return Err(e);
            }
        };

        {
            let versions = obj(&mut result, "versions");
            for (ver, dist) in &dists {
                let mut v = new_versions[ver].as_object().cloned().unwrap_or_default();
                v.insert("dist".into(), dist.clone());
                v.insert("name".into(), pkg.into());
                versions.insert(ver.clone(), v.into());
            }
        }
        {
            let times = obj(&mut result, "time");
            for (ver, _) in &dists {
                times.insert(ver.clone(), now.clone().into());
            }
            times.insert("modified".into(), now.clone().into());
        }

        // dist-tags from the client; a package always has a latest.
        let versions = get_obj(&result, "versions").cloned().unwrap_or_default();
        let mut tags = get_obj(&result, "dist-tags").cloned().unwrap_or_default();
        for (tag, v) in get_obj(&input, "dist-tags").into_iter().flatten() {
            let ver = v.as_str().unwrap_or_default();
            if !versions.contains_key(ver) {
                rollback(repo, &stored).await;
                return Ok(err(
                    400,
                    format!("dist-tag {tag} points at unknown version {ver}"),
                ));
            }
            tags.insert(tag.clone(), ver.into());
        }
        if !tags.contains_key("latest") {
            let sorted = sorted_versions(&versions);
            let best = sorted
                .iter()
                .rev()
                .find(|v| !semver::is_prerelease(v))
                .or(sorted.last());
            if let Some(best) = best {
                tags.insert("latest".into(), best.clone().into());
            }
        }
        result.insert("dist-tags".into(), tags.into());
        // Descriptive fields follow the most recent publish.
        for k in [
            "description",
            "readme",
            "readmeFilename",
            "homepage",
            "keywords",
            "license",
            "author",
            "repository",
            "bugs",
            "maintainers",
        ] {
            if let Some(v) = input.get(k) {
                result.insert(k.into(), v.clone());
            }
        }

        match self.save(repo, pkg, &mut result).await {
            Ok(Ok(rev)) => Ok(resp(201, json!({ "ok": true, "id": pkg, "rev": rev }))),
            Ok(Err(r)) => {
                rollback(repo, &stored).await;
                Ok(r)
            }
            Err(e) => {
                rollback(repo, &stored).await;
                Err(e)
            }
        }
    }

    /// Decodes and stores each tarball; returns each version's `dist`, or a
    /// client error response. `stored` collects what was written for rollback.
    async fn store_tarballs(
        &self,
        pkg: &str,
        body: &Path,
        tmp_dir: &Path,
        repo: &dyn RepoAccess,
        uploads: &[(String, String, Span)],
        stored: &mut Vec<String>,
    ) -> anyhow::Result<Result<Vec<(String, Value)>, Response>> {
        let mut dists = Vec::new();
        for (ver, file, sp) in uploads {
            let (body, tmp_dir, sp) = (body.to_path_buf(), tmp_dir.to_path_buf(), *sp);
            let decoded =
                tokio::task::spawn_blocking(move || decode_attachment(&body, &tmp_dir, sp)).await?;
            let d = match decoded {
                Ok(d) => d,
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    return Ok(Err(err(
                        400,
                        format!("attachment {file} is not valid base64"),
                    )))
                }
                Err(e) => return Err(e.into()),
            };
            if d.size == 0 {
                return Ok(Err(err(400, format!("attachment {file} is empty"))));
            }
            let path = format!("{pkg}/-/{file}");
            repo.write_file(&path, &d.file).await?;
            stored.push(path.clone());
            let dist = json!({
                "shasum": d.sha1,
                "integrity": d.integrity,
                "tarball": path, // rewritten to an absolute URL when served
            });
            dists.push((ver.clone(), dist));
        }
        Ok(Ok(dists))
    }

    /// Applies the only client edits allowed without a new tarball:
    /// deprecation messages, dist-tags, and removal of versions.
    async fn update_meta(
        &self,
        pkg: &str,
        input: &Doc,
        mut cur: Doc,
        repo: &dyn RepoAccess,
    ) -> anyhow::Result<Response> {
        let mut versions = get_obj(&cur, "versions").cloned().unwrap_or_default();
        let mut times = get_obj(&cur, "time").cloned().unwrap_or_default();
        if let Some(sent) = get_obj(input, "versions") {
            let removed: Vec<String> = versions
                .keys()
                .filter(|v| !sent.contains_key(*v))
                .cloned()
                .collect();
            for v in &removed {
                versions.remove(v);
                times.remove(v);
            }
            for (v, o) in versions.iter_mut() {
                let Some(o) = o.as_object_mut() else { continue };
                match sent[v].get("deprecated") {
                    Some(msg) if msg != "" => {
                        o.insert("deprecated".into(), msg.clone());
                    }
                    _ => {
                        o.remove("deprecated");
                    }
                }
            }
        }
        let mut tags = get_obj(&cur, "dist-tags").cloned().unwrap_or_default();
        if let Some(sent) = get_obj(input, "dist-tags") {
            tags.retain(|t, _| sent.contains_key(t));
            for (t, v) in sent {
                if let Some(ver) = v.as_str().filter(|v| versions.contains_key(*v)) {
                    tags.insert(t.clone(), ver.into());
                }
            }
        }
        // drop tags whose version was removed
        tags.retain(|_, v| v.as_str().is_some_and(|v| versions.contains_key(v)));
        if versions.is_empty() {
            return self.unpublish_all(pkg, repo).await;
        }
        if !tags.contains_key("latest") {
            if let Some(last) = sorted_versions(&versions).pop() {
                tags.insert("latest".into(), last.into());
            }
        }
        times.insert("modified".into(), self.timestamp().into());
        cur.insert("versions".into(), versions.into());
        cur.insert("dist-tags".into(), tags.into());
        cur.insert("time".into(), times.into());
        Ok(match self.save(repo, pkg, &mut cur).await? {
            Ok(rev) => resp(200, json!({ "ok": true, "id": pkg, "rev": rev })),
            Err(r) => r,
        })
    }

    async fn unpublish_all(&self, pkg: &str, repo: &dyn RepoAccess) -> anyhow::Result<Response> {
        let paths = repo.list(&format!("{pkg}/")).await?;
        if paths.is_empty() {
            return Ok(err(404, "package not found"));
        }
        for p in paths {
            repo.delete(&p).await?;
        }
        Ok(resp(200, json!({ "ok": true })))
    }

    /// Serves `/-/package/<pkg>/dist-tags[/<tag>]`.
    async fn dist_tags(
        &self,
        req: &Request<'_>,
        repo: Option<&dyn RepoAccess>,
        rest: &str,
    ) -> anyhow::Result<Option<Response>> {
        let Some((pkg, tag)) = rest.split_once("/dist-tags") else {
            return Ok(Some(err(404, "unsupported endpoint")));
        };
        let tag = tag.trim_start_matches('/');
        if !valid_package(pkg) {
            return Ok(Some(err(400, "invalid package name")));
        }
        let repo = match repo.filter(|_| req.kind == "hosted") {
            Some(r) => r,
            // proxies and groups answer reads from their own cache
            None if req.method == "GET" => return Ok(None),
            None => return Ok(Some(err(405, "this repository is read-only"))),
        };
        let Some(mut d) = self.load(repo, pkg).await? else {
            return Ok(Some(err(404, "package not found")));
        };
        let mut tags = get_obj(&d, "dist-tags").cloned().unwrap_or_default();
        match req.method {
            "GET" => return Ok(Some(resp(200, tags.into()))),
            "PUT" => {
                if tag.is_empty() {
                    return Ok(Some(err(400, "tag required")));
                }
                let ver = read_small(req.body)
                    .await
                    .and_then(|b| serde_json::from_slice::<String>(&b).ok())
                    .filter(|v| get_obj(&d, "versions").is_some_and(|vs| vs.contains_key(v)));
                let Some(ver) = ver else {
                    return Ok(Some(err(400, "version not found")));
                };
                tags.insert(tag.into(), ver.into());
            }
            "DELETE" => {
                if tag.is_empty() || tag == "latest" {
                    return Ok(Some(err(400, "the latest tag cannot be removed")));
                }
                tags.remove(tag);
            }
            _ => return Ok(None),
        }
        d.insert("dist-tags".into(), tags.clone().into());
        if let Err(r) = self.save(repo, pkg, &mut d).await? {
            return Ok(Some(r));
        }
        Ok(Some(resp(
            200,
            json!({ "ok": true, "id": pkg, "dist-tags": tags }),
        )))
    }
}

/// npm builds the tarball DELETE URL by appending the tarball URL's whole
/// path to the registry URL, so a registry served under
/// `/repository/<repo>/` sees that prefix twice (also behind a reverse proxy
/// that adds its own prefix). Strips it to get the package name back.
fn strip_repo_prefix<'a>(pkg: &'a str, repo_name: &str) -> &'a str {
    let marker = format!("repository/{repo_name}/");
    match pkg.find(&marker) {
        Some(i) if i == 0 || pkg[..i].ends_with('/') => &pkg[i + marker.len()..],
        _ => pkg,
    }
}

async fn rollback(repo: &dyn RepoAccess, stored: &[String]) {
    for p in stored {
        let _ = repo.delete(p).await;
    }
}

async fn read_small(body: Option<&Path>) -> Option<Vec<u8>> {
    let f = tokio::fs::File::open(body?).await.ok()?;
    let mut out = Vec::new();
    use tokio::io::AsyncReadExt;
    f.take(1 << 16).read_to_end(&mut out).await.ok()?;
    Some(out)
}

struct Decoded {
    file: tempfile::TempPath,
    size: u64,
    sha1: String,
    integrity: String,
}

/// Decodes one attachment into a scratch file, hashing it on the way.
fn decode_attachment(body: &Path, tmp_dir: &Path, sp: Span) -> std::io::Result<Decoded> {
    let mut src = scan::open_attachment(std::fs::File::open(body)?, sp)?;
    let tmp = tempfile::Builder::new()
        .prefix("npm-tarball-")
        .tempfile_in(tmp_dir)?;
    let (mut out, path) = tmp.into_parts();
    let (mut h1, mut h512) = (Sha1::new(), Sha512::new());
    let mut size = 0u64;
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h1.update(&buf[..n]);
        h512.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        size += n as u64;
    }
    out.flush()?;
    Ok(Decoded {
        file: path,
        size,
        sha1: hex::encode(h1.finalize()),
        integrity: format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode(h512.finalize())
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn npm() -> Npm {
        Npm::new(RuleSet::parse(include_str!("../../../formats/npm.yaml")).unwrap())
    }

    #[test]
    fn path_mapping() {
        let f = npm();
        for (req, want) in [
            ("left-pad", "left-pad/packument.json"),
            ("@types/node", "@types/node/packument.json"),
            (
                "left-pad/-/left-pad-1.3.0.tgz",
                "left-pad/-/left-pad-1.3.0.tgz",
            ),
            ("-/ping", "-/ping"),
        ] {
            assert_eq!(f.asset_path(req), want);
        }
        assert_eq!(f.upstream_path("@types/node/packument.json"), "@types/node");
        assert_eq!(f.upstream_path("a/-/a-1.tgz"), "a/-/a-1.tgz");
        assert!(f.rewrites("a/packument.json") && !f.rewrites("a/-/a-1.tgz"));
        assert_eq!(
            f.listed_files("@types/node/packument.json").as_deref(),
            Some("@types/node/-/")
        );
        assert_eq!(f.listed_files("a/-/a-1.tgz"), None);
        let pol = f.rules().matches("@types/node/packument.json").unwrap();
        assert_eq!(pol.merge.as_deref(), Some(MERGE_PACKUMENT));
        assert_eq!(
            f.rules().matches("@s/p/-/p-1.0.0.tgz").unwrap().kind,
            "tarball"
        );
    }

    #[test]
    fn coordinates() {
        let f = npm();
        assert_eq!(
            f.parse_coordinates("@types/node/-/node-20.1.0.tgz"),
            Some(Coordinates {
                namespace: "@types".into(),
                name: "node".into(),
                version: "20.1.0".into()
            })
        );
        let c = f
            .parse_coordinates("left-pad/-/left-pad-1.3.0.tgz")
            .unwrap();
        assert_eq!((c.namespace.as_str(), c.version.as_str()), ("", "1.3.0"));
        assert!(f.parse_coordinates("left-pad/packument.json").is_none());
    }

    #[test]
    fn package_names() {
        for ok in ["left-pad", "@acme/ui", "a.b_c~d", "-x", "@types/node"] {
            assert!(valid_package(ok), "{ok}");
        }
        for bad in [
            "Bad_Name", "@acme", "@acme/", "@/x", ".x", "_x", "a/b", "", "@a/b/c",
        ] {
            assert!(!valid_package(bad), "{bad}");
        }
        assert!(!valid_package(&"a".repeat(215)));
    }

    #[test]
    fn tarball_delete_paths() {
        assert_eq!(
            strip_repo_prefix("repository/npm-hosted/@a/b", "npm-hosted"),
            "@a/b"
        );
        assert_eq!(
            strip_repo_prefix("npm/repository/npm-hosted/x", "npm-hosted"),
            "x"
        );
        assert_eq!(strip_repo_prefix("x", "npm-hosted"), "x");
        assert_eq!(
            strip_repo_prefix("myrepository/npm-hosted/x", "npm-hosted"),
            "myrepository/npm-hosted/x"
        );
    }

    #[test]
    fn revisions() {
        assert_eq!(next_rev(None), "1-goatgan");
        assert_eq!(next_rev(Some(&json!("7-abc"))), "8-goatgan");
        assert_eq!(next_rev(Some(&json!("junk"))), "1-goatgan");
    }
}
