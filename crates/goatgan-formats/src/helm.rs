//! Helm chart repositories: `index.yaml` and chart archives, uploads with
//! `PUT` or the `POST api/charts` call that `helm cm-push` and curl use.
//!
//! Storage layout (see `formats/helm.yaml`):
//!
//! ```text
//! index.yaml                     chart index
//! charts/<name>-<version>.tgz    hosted charts (and `.prov` beside them)
//! ~/<path>                       proxy: a chart below the upstream URL
//! ext/<host>/<path>              proxy: a chart on another host (https)
//! ```
//!
//! Chart URLs in stored indexes are relative to the repository, which Helm
//! resolves against the repository URL. Proxies rewrite the upstream's URLs
//! when they cache its index ([`Format::adopt`]), so charts come through here.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

use async_trait::async_trait;
use goatgan_rules::RuleSet;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::pypi::{multipart, simple::resolve};
use crate::{cargo, project, Coordinates, Format, RepoAccess, Request, Response, UpstreamRequest};

pub const MERGE_INDEX: &str = "helm-index";
pub const INDEX: &str = "index.yaml";
const MAX_CHART_YAML: u64 = 1 << 20;
const YAML: &str = "application/yaml";

pub struct Helm {
    rules: RuleSet,
}

impl Helm {
    pub fn new(rules: RuleSet) -> Self {
        Self { rules }
    }
}

/// A chart name: letters, digits, `-`, `_` and `.`, not starting with a dot.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 250
        && !n.starts_with('.')
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// A semantic version, optionally with a leading `v`: `1.2.3`, `1.2.3-rc.1+build.5`.
pub fn valid_version(v: &str) -> bool {
    let v = v.strip_prefix('v').unwrap_or(v);
    let (v, build) = match v.split_once('+') {
        Some((a, b)) => (a, Some(b)),
        None => (v, None),
    };
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let ids = |s: &str| {
        s.split('.')
            .all(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && pre.is_none_or(ids)
        && build.is_none_or(ids)
}

/// Semantic version precedence.
pub fn compare(a: &str, b: &str) -> std::cmp::Ordering {
    cargo::cmp_versions(a.trim_start_matches('v'), b.trim_start_matches('v'))
}

/// `charts/<name>-<version>.tgz`.
pub fn chart_path(name: &str, version: &str) -> String {
    format!("charts/{name}-{version}.tgz")
}

/// The name and version in a chart file name (`my-chart-1.2.3-rc.1.tgz`):
/// the first `-` after which a version follows.
pub fn split_file(file: &str) -> Option<(&str, &str)> {
    let stem = file.strip_suffix(".tgz")?;
    stem.match_indices('-').find_map(|(i, _)| {
        let (name, version) = (&stem[..i], &stem[i + 1..]);
        (valid_name(name) && valid_version(version)).then_some((name, version))
    })
}

/// A chart archive's `Chart.yaml`.
#[derive(Debug, Clone, PartialEq)]
pub struct Chart {
    pub name: String,
    pub version: String,
    /// All of `Chart.yaml`, as an index entry carries it.
    pub meta: Map<String, Value>,
}

impl Chart {
    pub fn description(&self) -> &str {
        self.meta
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
}

/// Reads `<chart>/Chart.yaml` from a chart archive. `None` when the data is
/// not a gzip tar or has no `Chart.yaml` one folder down; `Some(Err)` says
/// why the chart cannot be stored.
pub fn read_chart(data: impl Read) -> Option<Result<Chart, String>> {
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(data));
    let entries = tar.entries().ok()?;
    for e in entries {
        let mut e = e.ok()?;
        let path = e.path().ok()?.to_string_lossy().into_owned();
        let mut parts = path.trim_start_matches("./").split('/');
        let (Some(_top), Some("Chart.yaml"), None) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if e.size() > MAX_CHART_YAML {
            return Some(Err("Chart.yaml is too large".into()));
        }
        let mut text = String::new();
        if (&mut e)
            .take(MAX_CHART_YAML)
            .read_to_string(&mut text)
            .is_err()
        {
            return Some(Err("Chart.yaml is not UTF-8".into()));
        }
        return Some(parse_chart_yaml(&text));
    }
    None
}

fn parse_chart_yaml(text: &str) -> Result<Chart, String> {
    let meta: Value =
        serde_yaml::from_str(text).map_err(|e| format!("Chart.yaml is not valid YAML: {e}"))?;
    let Value::Object(meta) = meta else {
        return Err("Chart.yaml is not a mapping".into());
    };
    let field = |k: &str| match meta.get(k) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let (Some(name), Some(version)) = (field("name"), field("version")) else {
        return Err("Chart.yaml needs name and version".into());
    };
    if !valid_name(&name) {
        return Err(format!("{name:?} is not a valid chart name"));
    }
    if !valid_version(&version) {
        return Err(format!(
            "chart version {version:?} is not a semantic version such as 1.2.3"
        ));
    }
    Ok(Chart {
        name,
        version,
        meta,
    })
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn parse_index(data: &[u8]) -> anyhow::Result<Map<String, Value>> {
    match serde_yaml::from_slice::<Value>(data)? {
        Value::Object(m) => Ok(m),
        _ => anyhow::bail!("index.yaml is not a mapping"),
    }
}

fn empty_index() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("apiVersion".into(), json!("v1"));
    m.insert("entries".into(), json!({}));
    m
}

fn write_index(mut m: Map<String, Value>) -> anyhow::Result<Vec<u8>> {
    m.insert("generated".into(), json!(now()));
    Ok(serde_yaml::to_string(&m)?.into_bytes())
}

fn entries(m: &mut Map<String, Value>) -> &mut Map<String, Value> {
    if !m.get("entries").is_some_and(Value::is_object) {
        m.insert("entries".into(), json!({}));
    }
    m.get_mut("entries")
        .and_then(Value::as_object_mut)
        .expect("entries is an object")
}

fn version_of(e: &Value) -> &str {
    e.get("version").and_then(Value::as_str).unwrap_or_default()
}

fn urls(e: &Value) -> impl Iterator<Item = &str> {
    e.get("urls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// Newest version first, as Helm writes indexes.
fn sort_versions(list: &mut [Value]) {
    list.sort_by(|a, b| compare(version_of(b), version_of(a)));
}

/// Adds, replaces or drops the index entry of one hosted chart file.
async fn update_index(repo: &dyn RepoAccess, path: &str) -> anyhow::Result<()> {
    let mut idx = match repo.read(INDEX).await? {
        Some(d) => parse_index(&d).unwrap_or_else(|_| empty_index()),
        None => empty_index(),
    };
    let all = entries(&mut idx);
    let mut created = None;
    for list in all.values_mut() {
        if let Some(l) = list.as_array_mut() {
            l.retain(|e| {
                let ours = urls(e).next() == Some(path);
                if ours {
                    created = e.get("created").cloned();
                }
                !ours
            });
        }
    }
    all.retain(|_, l| l.as_array().is_some_and(|l| !l.is_empty()));
    if let Some(data) = repo.read(path).await? {
        if let Some(Ok(chart)) = read_chart(&data[..]) {
            let mut e = chart.meta;
            e.insert("urls".into(), json!([path]));
            e.insert("digest".into(), json!(hex::encode(Sha256::digest(&data))));
            e.insert("created".into(), created.unwrap_or_else(|| json!(now())));
            let list = all.entry(chart.name).or_insert_with(|| json!([]));
            if let Some(l) = list.as_array_mut() {
                l.push(Value::Object(e));
                sort_versions(l);
            }
        }
    }
    repo.write(INDEX, write_index(idx)?).await
}

/// Where [`publish`] stored a chart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub name: String,
    pub version: String,
    pub path: String,
}

/// Stores a chart archive in a hosted repository and adds it to the index.
/// `Ok(Err((status, message)))` = refused.
pub async fn publish(
    repo: &dyn RepoAccess,
    file: &Path,
) -> anyhow::Result<Result<Published, (u16, String)>> {
    let f = file.to_path_buf();
    let read = tokio::task::spawn_blocking(move || {
        std::fs::File::open(&f)
            .ok()
            .and_then(|f| read_chart(std::io::BufReader::new(f)))
    })
    .await?;
    let chart = match read {
        None => {
            return Ok(Err((
                400,
                "not a Helm chart: no <chart>/Chart.yaml in a .tgz".into(),
            )))
        }
        Some(Err(e)) => return Ok(Err((400, e))),
        Some(Ok(c)) => c,
    };
    let path = chart_path(&chart.name, &chart.version);
    if repo.exists(&path).await? {
        return Ok(Err((
            409,
            format!("{} {} already exists", chart.name, chart.version),
        )));
    }
    repo.write_file(&path, file).await?;
    update_index(repo, &path).await?;
    Ok(Ok(Published {
        name: chart.name,
        version: chart.version,
        path,
    }))
}

/// Points an upstream index's chart URLs here: URLs below the upstream
/// become `~/<path>`, https URLs on other hosts `ext/<host>/<path>`.
/// Other URLs (plain http elsewhere, with a query) stay as they are.
pub fn adopt_index(upstream: &str, data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut idx = parse_index(data)?;
    let root = format!("{}/", upstream.trim_end_matches('/'));
    let page = format!("{root}{INDEX}");
    for list in entries(&mut idx).values_mut() {
        for e in list.as_array_mut().into_iter().flatten() {
            let Some(us) = e.get_mut("urls").and_then(Value::as_array_mut) else {
                continue;
            };
            for u in us.iter_mut() {
                let Some(s) = u.as_str() else { continue };
                let abs = resolve(&page, s);
                if abs.contains(['?', '#']) {
                    *u = json!(abs);
                } else if let Some(rest) = abs.strip_prefix(&root).filter(|r| !r.is_empty()) {
                    *u = json!(format!("~/{rest}"));
                } else if let Some(rest) = abs.strip_prefix("https://").filter(|r| {
                    r.split_once('/')
                        .is_some_and(|(h, p)| valid_host(h) && !p.is_empty())
                }) {
                    *u = json!(format!("ext/{rest}"));
                } else {
                    *u = json!(abs);
                }
            }
        }
    }
    Ok(serde_yaml::to_string(&idx)?.into_bytes())
}

fn valid_host(h: &str) -> bool {
    let (name, port) = match h.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (h, None),
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        && port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether a stored index lists `path` as a chart URL.
fn lists(index: &[u8], path: &str) -> bool {
    memchr::memmem::find_iter(index, path.as_bytes()).any(|i| {
        let before = i.checked_sub(1).map(|j| index[j]);
        let after = index.get(i + path.len()).copied();
        matches!(before, Some(b' ' | b'"' | b'\'' | b'\n') | None)
            && matches!(after, Some(b'\n' | b'\r' | b'"' | b'\'') | None)
    })
}

fn merge_indexes(parts: &[Vec<u8>]) -> anyhow::Result<Vec<u8>> {
    let mut out = empty_index();
    let mut parsed = 0;
    for p in parts {
        let Ok(mut idx) = parse_index(p) else {
            continue;
        };
        parsed += 1;
        let theirs = std::mem::take(entries(&mut idx));
        let ours = entries(&mut out);
        for (name, list) in theirs {
            let Value::Array(list) = list else { continue };
            let have = ours.entry(name).or_insert_with(|| json!([]));
            let Some(have) = have.as_array_mut() else {
                continue;
            };
            let known: HashSet<String> = have.iter().map(|e| version_of(e).to_string()).collect();
            have.extend(list.into_iter().filter(|e| !known.contains(version_of(e))));
        }
    }
    anyhow::ensure!(parsed > 0, "no member has a valid index.yaml");
    for list in entries(&mut out).values_mut() {
        if let Some(l) = list.as_array_mut() {
            // A chart a hosted member holds (its URLs are `charts/...`) is
            // only that member's: the group does not ask proxies for it.
            if l.iter().any(hosted_entry) {
                l.retain(hosted_entry);
            }
            sort_versions(l);
        }
    }
    write_index(out)
}

fn hosted_entry(e: &Value) -> bool {
    urls(e).next().is_some_and(|u| u.starts_with("charts/"))
}

/// The chart file name of a stored chart path.
fn chart_file(p: &str) -> Option<&str> {
    let file = if let Some(f) = p.strip_prefix("charts/") {
        f
    } else if p.starts_with("~/") || p.starts_with("ext/") {
        p.rsplit('/').next()?
    } else {
        return None;
    };
    (!file.contains('/') && file.ends_with(".tgz")).then_some(file)
}

/// The host and path of an `ext/<host>/<path>` path.
fn external(p: &str) -> Option<(&str, &str)> {
    p.strip_prefix("ext/")?
        .split_once('/')
        .filter(|(h, rest)| valid_host(h) && !rest.is_empty())
}

#[async_trait]
impl Format for Helm {
    fn name(&self) -> &str {
        &self.rules.name
    }

    fn rules(&self) -> &RuleSet {
        &self.rules
    }

    fn parse_coordinates(&self, p: &str) -> Option<Coordinates> {
        let (name, version) = split_file(chart_file(p)?)?;
        Some(Coordinates {
            namespace: String::new(),
            name: name.to_string(),
            version: version.to_string(),
        })
    }

    fn package_of(&self, p: &str) -> Option<String> {
        let p = p.strip_suffix(".prov").unwrap_or(p);
        self.parse_coordinates(p).map(|c| c.name)
    }

    fn version_order(&self) -> Option<fn(&str, &str) -> std::cmp::Ordering> {
        Some(compare)
    }

    fn describes(&self, p: &str) -> bool {
        chart_file(p).is_some()
    }

    /// Charts describe their version: `description`, `home` and the Artifact
    /// Hub license annotation of `Chart.yaml`.
    fn index_file(&self, p: &str, data: Option<&[u8]>) -> Option<project::Indexed> {
        let c = self.parse_coordinates(p)?;
        let info = data.and_then(|d| read_chart(d)?.ok()).map(|chart| {
            let s = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_string();
            project::ProjectInfo {
                description: project::clip(chart.description().to_string(), 2000),
                license: s(chart
                    .meta
                    .get("annotations")
                    .and_then(|a| a.get("artifacthub.io/license"))),
                homepage: s(chart.meta.get("home")),
            }
        });
        Some(project::Indexed {
            key: c.name.clone(),
            scope: String::new(),
            name: c.name,
            version: Some(c.version),
            info,
        })
    }

    fn validates(&self, p: &str) -> bool {
        p.starts_with("charts/") && p.ends_with(".tgz")
    }

    fn validate_upload(&self, p: &str, data: &[u8]) -> Result<(), String> {
        let chart = match read_chart(data) {
            None => return Err("not a Helm chart: no <chart>/Chart.yaml in a .tgz".into()),
            Some(r) => r?,
        };
        let want = chart_path(&chart.name, &chart.version);
        if p != want {
            return Err(format!(
                "Chart.yaml says {} {}, so the path is {want}",
                chart.name, chart.version
            ));
        }
        Ok(())
    }

    fn merge(&self, merger: &str, parts: &[Vec<u8>]) -> Option<anyhow::Result<Vec<u8>>> {
        (merger == MERGE_INDEX).then(|| merge_indexes(parts))
    }

    fn regenerated(&self, p: &str) -> bool {
        p == INDEX
    }

    /// A hosted chart was stored or deleted: update its index entry, and drop
    /// the provenance file of a deleted chart.
    async fn on_changed(&self, repo: &dyn RepoAccess, p: &str) -> anyhow::Result<()> {
        if !(p.starts_with("charts/") && p.ends_with(".tgz")) {
            return Ok(());
        }
        let prov = format!("{p}.prov");
        if !repo.exists(p).await? && repo.exists(&prov).await? {
            repo.delete(&prov).await?;
        }
        update_index(repo, p).await
    }

    fn upstream_base(&self, upstream: &str, p: &str) -> String {
        match external(p) {
            Some((host, _)) => format!("https://{host}/"),
            None => upstream.to_string(),
        }
    }

    fn upstream_request(&self, _upstream: &str, p: &str) -> UpstreamRequest {
        let path = match (p.strip_prefix("~/"), external(p)) {
            (Some(rest), _) => rest,
            (_, Some((_, rest))) => rest,
            _ => p,
        };
        UpstreamRequest {
            path: path.to_string(),
            headers: Vec::new(),
        }
    }

    fn adopts(&self, p: &str) -> bool {
        p == INDEX
    }

    fn adopt(&self, _p: &str, upstream: &str, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        adopt_index(upstream, data)
    }

    fn listed_files(&self, p: &str) -> Option<String> {
        (p == INDEX).then(String::new)
    }

    /// Drops index entries whose chart (a repository path) is not stored.
    fn prune(&self, data: &[u8], present: &HashSet<String>) -> anyhow::Result<Option<Vec<u8>>> {
        let mut idx = parse_index(data)?;
        let mut dropped = false;
        let all = entries(&mut idx);
        for list in all.values_mut() {
            if let Some(l) = list.as_array_mut() {
                l.retain(|e| {
                    let keep = urls(e).all(|u| {
                        u.contains("://") || present.contains(u.rsplit('/').next().unwrap_or(u))
                    });
                    dropped |= !keep;
                    keep
                });
            }
        }
        if !dropped {
            return Ok(None);
        }
        all.retain(|_, l| l.as_array().is_some_and(|l| !l.is_empty()));
        Ok(Some(serde_yaml::to_string(&idx)?.into_bytes()))
    }

    fn intercepts(&self) -> bool {
        true
    }

    async fn intercept(&self, req: &Request<'_>) -> anyhow::Result<Option<Response>> {
        let read = matches!(req.method, "GET" | "HEAD");
        if req.path == "api/charts" {
            if req.method != "POST" {
                return Ok(Some(Response::json(
                    405,
                    &json!({ "error": "POST a chart archive here" }),
                )));
            }
            return Ok(Some(self.upload(req).await?));
        }
        // An empty hosted repository still has an index, so `helm repo add` works.
        if read && req.path == INDEX {
            if let Some(repo) = req.repo {
                if !repo.exists(INDEX).await? {
                    return Ok(Some(Response {
                        status: 200,
                        content_type: YAML.into(),
                        body: write_index(empty_index())?,
                    }));
                }
            }
            return Ok(None);
        }
        // Another host is fetched only for charts the cached index lists.
        if read && req.kind != "hosted" && req.path.starts_with("ext/") {
            let listed = match req.get.get(INDEX).await? {
                Some(idx) => lists(&idx, req.path),
                None => false,
            };
            if !listed {
                return Ok(Some(Response::text(
                    404,
                    "not a chart this repository's index lists\n",
                )));
            }
        }
        Ok(None)
    }
}

impl Helm {
    /// `POST api/charts`: the body is the chart archive, or a form with it.
    async fn upload(&self, req: &Request<'_>) -> anyhow::Result<Response> {
        let err = |status: u16, msg: String| Response::json(status, &json!({ "error": msg }));
        let (Some(repo), Some(body)) = (req.repo, req.body) else {
            return Ok(err(
                405,
                "charts are uploaded to hosted repositories".into(),
            ));
        };
        let ct = req.header("content-type").unwrap_or_default();
        let form;
        let file: &Path = match multipart::boundary(ct) {
            Some(b) => {
                let (body, b, tmp) = (body.to_path_buf(), b.clone(), req.tmp_dir.to_path_buf());
                form = match tokio::task::spawn_blocking(move || multipart::read(&body, &b, &tmp))
                    .await??
                {
                    Ok(f) => f,
                    Err(e) => return Ok(err(400, e)),
                };
                match &form.file {
                    Some((_, f)) => f.path(),
                    None => return Ok(err(400, "the form has no chart file".into())),
                }
            }
            None => body,
        };
        Ok(match publish(repo, file).await? {
            Ok(_) => Response::json(201, &json!({ "saved": true })),
            Err((status, msg)) => err(status, msg),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn chart_tgz(name: &str, version: &str, extra: &str) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut t = tar::Builder::new(gz);
        let yaml = format!(
            "apiVersion: v2\nname: {name}\nversion: {version}\ndescription: The {name} chart\n{extra}"
        );
        for (p, body) in [
            (format!("{name}/Chart.yaml"), yaml),
            (format!("{name}/values.yaml"), "replicas: 1\n".to_string()),
            (
                format!("{name}/charts/sub/Chart.yaml"),
                "name: sub\nversion: 0.1.0\n".to_string(),
            ),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            t.append_data(&mut h, p, body.as_bytes()).unwrap();
        }
        t.into_inner().unwrap().finish().unwrap()
    }

    fn helm() -> Helm {
        Helm::new(RuleSet::parse(include_str!("../../../formats/helm.yaml")).unwrap())
    }

    #[test]
    fn names_and_versions() {
        assert_eq!(split_file("nginx-15.0.1.tgz"), Some(("nginx", "15.0.1")));
        assert_eq!(
            split_file("my-chart-1.2.3-rc.1.tgz"),
            Some(("my-chart", "1.2.3-rc.1"))
        );
        assert_eq!(
            split_file("k8s-1password-v1.0.0.tgz"),
            Some(("k8s-1password", "v1.0.0"))
        );
        assert_eq!(split_file("nginx.tgz"), None);
        assert!(valid_version("1.0.0+build.1"));
        assert!(!valid_version("1.0"));
        assert_eq!(compare("1.10.0", "1.9.0"), std::cmp::Ordering::Greater);
    }

    #[test]
    fn charts() {
        let c = read_chart(&chart_tgz("web", "1.2.0", "home: https://example.com\n")[..])
            .unwrap()
            .unwrap();
        assert_eq!((c.name.as_str(), c.version.as_str()), ("web", "1.2.0"));
        assert_eq!(c.description(), "The web chart");
        assert!(read_chart(&b"not gzip"[..]).is_none());
        let h = helm();
        assert!(h
            .validate_upload("charts/web-1.2.0.tgz", &chart_tgz("web", "1.2.0", ""))
            .is_ok());
        let e = h
            .validate_upload("charts/web-1.3.0.tgz", &chart_tgz("web", "1.2.0", ""))
            .unwrap_err();
        assert!(e.contains("charts/web-1.2.0.tgz"), "{e}");
        assert!(parse_chart_yaml("name: x\nversion: one\n").is_err());
    }

    #[test]
    fn adopting_upstream_indexes() {
        let up = "https://charts.example.com/stable";
        let idx = r#"
apiVersion: v1
entries:
  web:
  - name: web
    version: 1.0.0
    urls: [web-1.0.0.tgz]
  - name: web
    version: 1.1.0
    urls: ["https://charts.example.com/stable/web-1.1.0.tgz"]
  db:
  - name: db
    version: 2.0.0
    urls: ["https://github.com/acme/charts/releases/download/db-2.0.0/db-2.0.0.tgz"]
  - name: db
    version: 2.1.0
    urls: ["http://plain.example.com/db-2.1.0.tgz", "https://x.example.com/db.tgz?raw=1"]
"#;
        let out = String::from_utf8(adopt_index(up, idx.as_bytes()).unwrap()).unwrap();
        let v = parse_index(out.as_bytes()).unwrap();
        let u = |n: &str, i: usize| v["entries"][n][i]["urls"].clone();
        assert_eq!(u("web", 0), json!(["~/web-1.0.0.tgz"]));
        assert_eq!(u("web", 1), json!(["~/web-1.1.0.tgz"]));
        assert_eq!(
            u("db", 0),
            json!(["ext/github.com/acme/charts/releases/download/db-2.0.0/db-2.0.0.tgz"])
        );
        assert_eq!(
            u("db", 1),
            json!([
                "http://plain.example.com/db-2.1.0.tgz",
                "https://x.example.com/db.tgz?raw=1"
            ])
        );
        assert!(lists(
            out.as_bytes(),
            "ext/github.com/acme/charts/releases/download/db-2.0.0/db-2.0.0.tgz"
        ));
        assert!(!lists(
            out.as_bytes(),
            "ext/github.com/acme/charts/releases/download/db-2.0.0/db-2.0"
        ));

        let h = helm();
        let p = "ext/github.com/acme/charts/releases/download/db-2.0.0/db-2.0.0.tgz";
        assert_eq!(h.upstream_base(up, p), "https://github.com/");
        assert_eq!(
            h.upstream_request(up, p).path,
            "acme/charts/releases/download/db-2.0.0/db-2.0.0.tgz"
        );
        assert_eq!(h.upstream_base(up, "~/web-1.0.0.tgz"), up);
        assert_eq!(
            h.upstream_request(up, "~/web-1.0.0.tgz").path,
            "web-1.0.0.tgz"
        );
        assert_eq!(h.upstream_request(up, INDEX).path, INDEX);
        assert_eq!(h.parse_coordinates(p).unwrap().name, "db");
    }

    #[test]
    fn merging_and_pruning() {
        let a = "apiVersion: v1\nentries:\n  web:\n  - {name: web, version: 1.0.0, urls: [charts/web-1.0.0.tgz], description: ours}\n";
        let b = "apiVersion: v1\nentries:\n  web:\n  - {name: web, version: 1.0.0, urls: [~/web-1.0.0.tgz], description: theirs}\n  - {name: web, version: 1.2.0, urls: [~/web-1.2.0.tgz]}\n  db:\n  - {name: db, version: 0.1.0, urls: [~/db-0.1.0.tgz]}\n";
        let m = merge_indexes(&[a.as_bytes().to_vec(), b.as_bytes().to_vec()]).unwrap();
        let v = parse_index(&m).unwrap();
        // A chart in a hosted member hides the proxy's versions of it.
        let web = v["entries"]["web"].as_array().unwrap();
        assert_eq!(web.len(), 1);
        assert_eq!(web[0]["description"], "ours");
        assert!(v["generated"].is_string());
        let m = merge_indexes(&[b.as_bytes().to_vec()]).unwrap();
        let v = parse_index(&m).unwrap();
        assert_eq!(v["entries"]["web"][0]["version"], "1.2.0");

        let present: HashSet<String> = ["web-1.2.0.tgz".to_string()].into();
        let pruned = helm().prune(&m, &present).unwrap().unwrap();
        let v = parse_index(&pruned).unwrap();
        assert_eq!(v["entries"]["web"].as_array().unwrap().len(), 1);
        assert!(v["entries"].get("db").is_none());
    }
}
