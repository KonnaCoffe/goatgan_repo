//! Python package indexes: the simple repository API (PEP 503 HTML and
//! PEP 691 JSON), uploads with `twine upload`, and core metadata files (PEP 658).
//!
//! Storage layout (see `formats/pypi.yaml`):
//!
//! ```text
//! simple/index.json                       project list
//! simple/<project>/index.json             a project's files (PEP 691 JSON)
//! packages/<project>/<version>/<file>     hosted files, `<file>.metadata` beside wheels
//! packages/<project>/<aa>/<bb>/<hash>/<file>   files from files.pythonhosted.org
//! packages/<project>/~/<path>             files below the upstream's root
//! ```
//!
//! `<project>` is the normalized name (PEP 503). Clients read
//! `simple/<project>/`, which the format answers from the stored document.

mod dist;
pub mod multipart;
pub mod pep440;
pub mod simple;

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

use async_trait::async_trait;
use goatgan_rules::RuleSet;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub use dist::{
    normalize, parse_filename, parse_metadata, read_metadata, valid_name, FileName, Kind, Metadata,
};

use crate::{project, Coordinates, Format, RepoAccess, Request, Response, UpstreamRequest};

pub const MERGE_SIMPLE: &str = "pypi-simple";
pub const ROOT_INDEX: &str = "simple/index.json";
const PYTHONHOSTED: &str = "https://files.pythonhosted.org/";
const ACCEPT: &str =
    "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html;q=0.2, text/html;q=0.1";

pub struct Pypi {
    rules: RuleSet,
}

impl Pypi {
    pub fn new(rules: RuleSet) -> Self {
        Self { rules }
    }
}

/// `simple/<project>/index.json`.
pub fn index_path(project: &str) -> String {
    format!("simple/{project}/index.json")
}

/// Where a hosted file is stored.
pub fn file_path(project: &str, version: &str, file: &str) -> String {
    format!("packages/{project}/{version}/{file}")
}

/// The project of `simple/<project>/index.json`.
fn project_of_index(p: &str) -> Option<&str> {
    p.strip_prefix("simple/")?
        .strip_suffix("/index.json")
        .filter(|n| !n.is_empty() && !n.contains('/'))
}

/// The project folder and the rest of a `packages/` path.
fn split_package_path(p: &str) -> Option<(&str, &str)> {
    p.strip_prefix("packages/")?
        .split_once('/')
        .filter(|(n, rest)| !n.is_empty() && !rest.is_empty())
}

fn is_hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn err(status: u16, msg: impl Into<String>) -> Response {
    Response::text(status, msg)
}

/// What an upload is checked against besides the file itself (the form fields).
#[derive(Debug, Default)]
pub struct Claimed {
    pub name: Option<String>,
    pub version: Option<String>,
    pub sha256: Option<String>,
}

/// A stored distribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub project: String,
    pub version: String,
    pub paths: Vec<String>,
}

/// Checks a distribution on disk and stores it in a hosted repository: the
/// file, a wheel's metadata file, and both index documents.
/// `Ok(Err((status, message)))` = refused.
pub async fn publish(
    repo: &dyn RepoAccess,
    file: &Path,
    filename: &str,
    claimed: Claimed,
    now: &str,
) -> anyhow::Result<Result<Published, (u16, String)>> {
    let Some(fname) = parse_filename(filename) else {
        return Ok(Err((
            400,
            format!("{filename:?} is not a wheel (.whl) or source distribution (.tar.gz, .zip) name with a valid version"),
        )));
    };
    let f = file.to_path_buf();
    let kind = fname.kind;
    let read = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        let mut h = Sha256::new();
        let mut size = 0u64;
        let mut r = std::fs::File::open(&f)?;
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            h.update(&buf[..n]);
        }
        let meta = read_metadata(&f, kind)?;
        Ok((hex::encode(h.finalize()), size, meta))
    })
    .await??;
    let (sha, size, meta) = read;
    let meta_bytes = match meta {
        Ok(m) => m,
        Err(e) => return Ok(Err((400, format!("{filename}: {e}")))),
    };
    let m = parse_metadata(&meta_bytes);
    if m.name.is_empty() || m.version.is_empty() {
        return Ok(Err((
            400,
            format!("{filename}: the metadata has no Name or Version"),
        )));
    }
    let project = normalize(&m.name);
    let same_version = |v: &str| pep440::compare(v, &m.version).is_eq();
    if normalize(&fname.name) != project || !same_version(&fname.version) {
        return Ok(Err((
            400,
            format!(
                "{filename} does not match its metadata ({} {})",
                m.name, m.version
            ),
        )));
    }
    if let Some(n) = claimed.name.as_deref().filter(|n| normalize(n) != project) {
        return Ok(Err((
            400,
            format!("the form names {n:?} but the file is {}", m.name),
        )));
    }
    if let Some(v) = claimed.version.as_deref().filter(|v| !same_version(v)) {
        return Ok(Err((
            400,
            format!("the form says version {v} but the file is {}", m.version),
        )));
    }
    if let Some(want) = claimed.sha256.as_deref().filter(|w| !w.is_empty()) {
        if !want.eq_ignore_ascii_case(&sha) {
            return Ok(Err((
                400,
                "sha256_digest does not match the uploaded file".into(),
            )));
        }
    }
    let Some(version) = pep440::normalize(&m.version) else {
        return Ok(Err((400, format!("invalid version {:?}", m.version))));
    };

    let path = file_path(&project, &version, filename);
    // Files are never replaced (`twine upload --skip-existing` reads the 409).
    if repo.exists(&path).await? {
        return Ok(Err((409, format!("File already exists: {filename}"))));
    }
    let idx_path = index_path(&project);
    let mut doc = match repo.read(&idx_path).await? {
        Some(d) => simple::parse(&d)?,
        None => simple::empty_project(&m.name),
    };
    let mut files = simple::files(&doc);
    if files
        .iter()
        .any(|f| f.get("filename").and_then(Value::as_str) == Some(filename))
    {
        return Ok(Err((409, format!("File already exists: {filename}"))));
    }

    repo.write_file(&path, file).await?;
    let mut paths = vec![path.clone()];
    let mut entry = Map::new();
    entry.insert("filename".into(), filename.into());
    entry.insert("url".into(), path.clone().into());
    entry.insert("hashes".into(), json!({ "sha256": sha }));
    if !m.requires_python.is_empty() {
        entry.insert("requires-python".into(), m.requires_python.clone().into());
    }
    entry.insert("size".into(), size.into());
    entry.insert("upload-time".into(), now.into());
    if kind == Kind::Wheel {
        // PEP 658: installers read a wheel's dependencies without downloading it.
        let meta_sha = hex::encode(Sha256::digest(&meta_bytes));
        let meta_path = format!("{path}.metadata");
        repo.write(&meta_path, meta_bytes).await?;
        paths.push(meta_path);
        entry.insert("core-metadata".into(), json!({ "sha256": meta_sha }));
        entry.insert("dist-info-metadata".into(), json!({ "sha256": meta_sha }));
    }
    files.push(entry);
    simple::set_files(&mut doc, files);
    doc.insert("name".into(), m.name.clone().into());
    let newest = doc
        .get("versions")
        .and_then(Value::as_array)
        .and_then(|v| v.last())
        .and_then(Value::as_str)
        .is_some_and(|v| pep440::compare(v, &version).is_le());
    if newest || !doc.contains_key(simple::INFO) {
        doc.insert(
            simple::INFO.into(),
            json!({ "summary": m.summary, "license": m.license, "homepage": m.home_page }),
        );
    }
    repo.write(&idx_path, serde_json::to_vec(&doc)?).await?;
    paths.push(idx_path);
    set_listed(repo, &m.name, true).await?;
    Ok(Ok(Published {
        project,
        version,
        paths,
    }))
}

/// Adds a project to (or removes it from) the project list.
async fn set_listed(repo: &dyn RepoAccess, name: &str, listed: bool) -> anyhow::Result<()> {
    let key = normalize(name);
    let mut root = match repo.read(ROOT_INDEX).await? {
        Some(d) => simple::parse(&d)?,
        None => {
            let mut m = Map::new();
            m.insert("meta".into(), simple::meta());
            m.insert("projects".into(), json!([]));
            m
        }
    };
    let mut projects: Vec<Value> = root
        .get("projects")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let at = projects
        .iter()
        .position(|p| normalize(p.get("name").and_then(Value::as_str).unwrap_or_default()) == key);
    match (at, listed) {
        (Some(_), true) | (None, false) => return Ok(()),
        (None, true) => projects.push(json!({ "name": name })),
        (Some(i), false) => {
            projects.remove(i);
        }
    }
    projects.sort_by_key(|p| normalize(p.get("name").and_then(Value::as_str).unwrap_or_default()));
    root.insert("projects".into(), projects.into());
    repo.write(ROOT_INDEX, serde_json::to_vec(&root)?).await
}

#[async_trait]
impl Format for Pypi {
    fn name(&self) -> &str {
        &self.rules.name
    }

    fn rules(&self) -> &RuleSet {
        &self.rules
    }

    /// A distribution file below `packages/<project>/`: its name and version.
    fn parse_coordinates(&self, p: &str) -> Option<Coordinates> {
        let (project, _) = split_package_path(p)?;
        let file = p.rsplit('/').next()?;
        let f = parse_filename(file)?;
        (normalize(&f.name) == project).then(|| Coordinates {
            namespace: String::new(),
            name: project.to_string(),
            version: pep440::normalize(&f.version).unwrap_or(f.version),
        })
    }

    fn package_of(&self, p: &str) -> Option<String> {
        project_of_index(p)
            .or_else(|| split_package_path(p).map(|(n, _)| n))
            .map(str::to_string)
    }

    fn version_order(&self) -> Option<fn(&str, &str) -> std::cmp::Ordering> {
        Some(pep440::compare)
    }

    fn describes(&self, p: &str) -> bool {
        project_of_index(p).is_some()
    }

    fn index_file(&self, p: &str, data: Option<&[u8]>) -> Option<project::Indexed> {
        if let Some(name) = project_of_index(p) {
            let doc = data.and_then(|d| simple::parse(d).ok());
            let info = doc.as_ref().and_then(|d| d.get(simple::INFO)).map(|i| {
                let s = |k: &str| {
                    i.get(k)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                project::ProjectInfo {
                    description: project::clip(s("summary"), 2000),
                    license: s("license"),
                    homepage: s("homepage"),
                }
            });
            return Some(project::Indexed {
                key: name.to_string(),
                scope: String::new(),
                name: name.to_string(),
                version: None,
                info,
            });
        }
        let c = self.parse_coordinates(p)?;
        Some(project::Indexed {
            key: c.name.clone(),
            scope: String::new(),
            name: c.name,
            version: Some(c.version),
            info: None,
        })
    }

    fn merge(&self, merger: &str, parts: &[Vec<u8>]) -> Option<anyhow::Result<Vec<u8>>> {
        (merger == MERGE_SIMPLE).then(|| simple::merge(parts))
    }

    fn upstream_base(&self, upstream: &str, p: &str) -> String {
        match split_package_path(p) {
            Some((_, rest)) if rest.starts_with("~/") => simple::upstream_root(upstream),
            Some(_) => PYTHONHOSTED.to_string(),
            None => upstream.to_string(),
        }
    }

    fn upstream_request(&self, _upstream: &str, p: &str) -> UpstreamRequest {
        if p == ROOT_INDEX || project_of_index(p).is_some() {
            let path = project_of_index(p)
                .map(|n| format!("{n}/"))
                .unwrap_or_default();
            return UpstreamRequest {
                path,
                headers: vec![("Accept".into(), ACCEPT.into())],
            };
        }
        let path = match split_package_path(p) {
            Some((_, rest)) => match rest.strip_prefix("~/") {
                Some(r) => r.to_string(),
                // <aa>/<bb>/<hash>/<file> on files.pythonhosted.org
                None => {
                    let segs: Vec<&str> = rest.split('/').collect();
                    if segs.len() == 4 && segs[..3].iter().all(|s| is_hex(s)) {
                        format!("packages/{rest}")
                    } else {
                        p.to_string()
                    }
                }
            },
            None => p.to_string(),
        };
        UpstreamRequest {
            path,
            headers: Vec::new(),
        }
    }

    fn adopts(&self, p: &str) -> bool {
        p == ROOT_INDEX || project_of_index(p).is_some()
    }

    fn adopt(&self, p: &str, upstream: &str, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        simple::adopt(project_of_index(p), upstream, data)
    }

    fn listed_files(&self, p: &str) -> Option<String> {
        project_of_index(p).map(|n| format!("packages/{n}/"))
    }

    fn prune(&self, data: &[u8], present: &HashSet<String>) -> anyhow::Result<Option<Vec<u8>>> {
        simple::prune(data, present)
    }

    /// A file removed through the generic API (or a cleanup policy) leaves
    /// the project's index, with its metadata file.
    async fn on_changed(&self, repo: &dyn RepoAccess, p: &str) -> anyhow::Result<()> {
        if p.ends_with(".metadata") || self.parse_coordinates(p).is_none() {
            return Ok(());
        }
        if repo.exists(p).await? {
            return Ok(());
        }
        let Some((project, _)) = split_package_path(p) else {
            return Ok(());
        };
        let meta = format!("{p}.metadata");
        if repo.exists(&meta).await? {
            repo.delete(&meta).await?;
        }
        let idx = index_path(project);
        let Some(data) = repo.read(&idx).await? else {
            return Ok(());
        };
        let mut doc = simple::parse(&data)?;
        let file = p.rsplit('/').next().unwrap_or_default();
        let before = simple::files(&doc);
        let kept: Vec<_> = before
            .iter()
            .filter(|f| f.get("filename").and_then(Value::as_str) != Some(file))
            .cloned()
            .collect();
        if kept.len() == before.len() {
            return Ok(());
        }
        if kept.is_empty() {
            let name = doc
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(project)
                .to_string();
            repo.delete(&idx).await?;
            return set_listed(repo, &name, false).await;
        }
        simple::set_files(&mut doc, kept);
        repo.write(&idx, serde_json::to_vec(&doc)?).await
    }

    fn intercepts(&self) -> bool {
        true
    }

    async fn intercept(&self, req: &Request<'_>) -> anyhow::Result<Option<Response>> {
        let p = req.path.trim_matches('/');
        match req.method {
            "GET" | "HEAD" => self.serve(req, p).await,
            "POST" if p.is_empty() || p == "legacy" => self.upload(req).await.map(Some),
            "PUT" if p.starts_with("packages/") || p.starts_with("simple/") => Ok(Some(err(
                405,
                "upload Python packages with twine upload (or the console's Upload tab)",
            ))),
            _ => Ok(None),
        }
    }
}

impl Pypi {
    async fn serve(&self, req: &Request<'_>, p: &str) -> anyhow::Result<Option<Response>> {
        let project = match p {
            "simple" => None,
            _ => match p.strip_prefix("simple/") {
                Some(n) if !n.is_empty() && !n.contains('/') => Some(normalize(n)),
                _ => return Ok(None),
            },
        };
        let asset = project
            .as_deref()
            .map_or(ROOT_INDEX.to_string(), index_path);
        let Some(data) = req.get.get(&asset).await? else {
            return Ok(Some(err(404, "not found")));
        };
        let (json, content_type) =
            simple::negotiate(req.header("accept").unwrap_or_default(), req.query);
        let body = match project {
            Some(_) => {
                let base = format!(
                    "{}/repository/{}/",
                    req.base_url.trim_end_matches('/'),
                    req.repo_name
                );
                simple::render_project(&data, &base, json)?
            }
            None => simple::render_root(&data, json)?,
        };
        Ok(Some(Response {
            status: 200,
            content_type: content_type.into(),
            body,
        }))
    }

    /// `POST /` with `:action=file_upload` (the upload API `twine` and `uv publish` use).
    async fn upload(&self, req: &Request<'_>) -> anyhow::Result<Response> {
        let Some(repo) = req.repo.filter(|_| req.kind == "hosted") else {
            return Ok(err(
                405,
                "this index is read-only; upload to a hosted pypi repository",
            ));
        };
        let body = req
            .body
            .ok_or_else(|| anyhow::anyhow!("upload without a spooled body"))?;
        let Some(boundary) = req.header("content-type").and_then(multipart::boundary) else {
            return Ok(err(400, "expected a multipart/form-data upload"));
        };
        let (body, tmp) = (body.to_path_buf(), req.tmp_dir.to_path_buf());
        let form =
            match tokio::task::spawn_blocking(move || multipart::read(&body, &boundary, &tmp))
                .await??
            {
                Ok(f) => f,
                Err(e) => return Ok(err(400, e)),
            };
        if form.field(":action") != Some("file_upload") {
            return Ok(err(400, "unsupported :action (only file_upload)"));
        }
        let Some((filename, file)) = form.file.as_ref() else {
            return Ok(err(400, "the upload has no content file"));
        };
        let claimed = Claimed {
            name: form.field("name").map(str::to_string),
            version: form.field("version").map(str::to_string),
            sha256: form.field("sha256_digest").map(str::to_string),
        };
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        Ok(
            match publish(repo, file.path(), filename, claimed, &now).await? {
                Ok(_) => Response::text(200, "OK"),
                Err((status, msg)) => err(status, msg),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pypi() -> Pypi {
        let rules =
            goatgan_rules::RuleSet::parse(include_str!("../../../formats/pypi.yaml")).unwrap();
        Pypi::new(rules)
    }

    #[test]
    fn paths() {
        let f = pypi();
        let c = f
            .parse_coordinates("packages/demo-pkg/1.0/demo_pkg-1.0-py3-none-any.whl")
            .unwrap();
        assert_eq!((c.name.as_str(), c.version.as_str()), ("demo-pkg", "1.0"));
        let c = f
            .parse_coordinates("packages/requests/ab/cd/0123ef/requests-2.31.0.tar.gz")
            .unwrap();
        assert_eq!(c.version, "2.31.0");
        assert!(f
            .parse_coordinates("packages/demo/1.0/demo-1.0-py3-none-any.whl.metadata")
            .is_none());
        assert!(f
            .parse_coordinates("packages/other/1.0/demo-1.0.tar.gz")
            .is_none());
        assert_eq!(
            f.package_of("simple/demo/index.json").as_deref(),
            Some("demo")
        );
        assert_eq!(
            f.package_of("packages/demo/1.0/demo-1.0.tar.gz.metadata")
                .as_deref(),
            Some("demo")
        );
        assert!(f.describes("simple/demo/index.json"));
        assert!(!f.describes(ROOT_INDEX));
    }

    #[test]
    fn upstream_requests() {
        let f = pypi();
        let up = "https://pypi.org/simple/";
        let r = f.upstream_request(up, "simple/requests/index.json");
        assert_eq!(r.path, "requests/");
        assert_eq!(r.headers[0].0, "Accept");
        assert_eq!(f.upstream_base(up, "simple/requests/index.json"), up);
        assert_eq!(f.upstream_request(up, ROOT_INDEX).path, "");
        let p = "packages/requests/ab/cd/0123ef/requests-2.31.0.tar.gz";
        assert_eq!(f.upstream_base(up, p), PYTHONHOSTED);
        assert_eq!(
            f.upstream_request(up, p).path,
            "packages/ab/cd/0123ef/requests-2.31.0.tar.gz"
        );
        let p = "packages/requests/ab/cd/0123ef/requests-2.31.0-py3-none-any.whl.metadata";
        assert_eq!(
            f.upstream_request(up, p).path,
            "packages/ab/cd/0123ef/requests-2.31.0-py3-none-any.whl.metadata"
        );
        let up = "https://idx.example.com/simple/";
        let p = "packages/demo/~/files/demo-1.0.tar.gz";
        assert_eq!(f.upstream_base(up, p), "https://idx.example.com/");
        assert_eq!(f.upstream_request(up, p).path, "files/demo-1.0.tar.gz");
    }
}
