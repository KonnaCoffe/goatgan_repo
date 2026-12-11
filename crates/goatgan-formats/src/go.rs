//! Go modules: the module proxy protocol that `GOPROXY` points at, and the
//! checksum database passed through below `sumdb/`.
//!
//! Storage layout (see `formats/go.yaml`):
//!
//! ```text
//! <module>/@v/list                       tagged versions, one per line
//! <module>/@latest                       the latest version's .info
//! <module>/@v/<version>.info|.mod|.zip   one version
//! sumdb/<name>/...                       checksum database (proxies only)
//! ```
//!
//! Module paths and versions are stored escaped, as clients request them:
//! each capital letter is `!` and its lowercase. Hosted repositories take the
//! module zip; [`publish`] checks it and writes the version's `.mod` and
//! `.info`, then the list and `@latest`.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

use async_trait::async_trait;
use goatgan_rules::RuleSet;
use serde_json::{json, Value};

use crate::{cargo, Coordinates, Format, RepoAccess, Request, Response, UpstreamRequest};

pub const MERGE_LIST: &str = "go-list";
pub const MERGE_LATEST: &str = "go-latest";
/// The largest module zip the go command accepts.
pub const MAX_ZIP: u64 = 500 << 20;
const MAX_GO_MOD: u64 = 16 << 20;
/// The default upstream, which does not serve the checksum database itself.
const PROXY_GOLANG: &str = "proxy.golang.org";
/// Checksum databases fetched from their own host behind [`PROXY_GOLANG`].
const SUMDBS: &[&str] = &["sum.golang.org"];

pub struct GoModules {
    rules: RuleSet,
}

impl GoModules {
    pub fn new(rules: RuleSet) -> Self {
        Self { rules }
    }
}

/// Escapes a module path or version: each capital letter becomes `!` and its lowercase.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_uppercase() {
            out.push('!');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Reverses [`escape`]. `None` for capitals or a `!` not before a lowercase letter.
pub fn unescape(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut bang = false;
    for c in s.chars() {
        if bang {
            if !c.is_ascii_lowercase() {
                return None;
            }
            out.push(c.to_ascii_uppercase());
            bang = false;
        } else if c == '!' {
            bang = true;
        } else if c.is_ascii_uppercase() {
            return None;
        } else {
            out.push(c);
        }
    }
    (!bang).then_some(out)
}

/// A module path as the go command accepts it: slash-separated elements of
/// letters, digits and `-._~`, none starting or ending with a dot, and a first
/// element that is a lowercase host name with a dot.
pub fn valid_module(path: &str) -> bool {
    let elem_ok = |e: &str| {
        !e.is_empty()
            && !e.starts_with('.')
            && !e.ends_with('.')
            && e.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
    };
    let mut elems = path.split('/');
    let first = elems.next().unwrap_or_default();
    path.len() <= 1024
        && elem_ok(first)
        && first.contains('.')
        && first
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
        && elems.all(elem_ok)
}

/// A canonical semantic version with the `v` prefix: `v1.2.3`, `v1.2.3-rc.1`,
/// `v2.0.0+incompatible`. Build metadata other than `+incompatible` is not canonical.
pub fn valid_version(v: &str) -> bool {
    let Some(rest) = v.strip_prefix('v') else {
        return false;
    };
    let rest = rest.strip_suffix("+incompatible").unwrap_or(rest);
    let (core, pre) = match rest.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (rest, None),
    };
    let numeric = |s: &str| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'))
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| numeric(p))
        && pre.is_none_or(|p| {
            p.split('.').all(|id| {
                !id.is_empty()
                    && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    && (!id.bytes().all(|b| b.is_ascii_digit()) || numeric(id))
            })
        })
}

fn major(v: &str) -> u64 {
    v.trim_start_matches('v')
        .split(['.', '-', '+'])
        .next()
        .and_then(|m| m.parse().ok())
        .unwrap_or(0)
}

fn prerelease(v: &str) -> bool {
    v.split('+').next().unwrap_or(v).contains('-')
}

/// A pseudo-version names a commit, not a tag (`v0.0.0-20240102150405-abcdef123456`).
/// They are not listed in `@v/list`.
pub fn is_pseudo(v: &str) -> bool {
    let v = v.split('+').next().unwrap_or(v);
    let Some((_, pre)) = v.split_once('-') else {
        return false;
    };
    let Some((left, rev)) = pre.rsplit_once('-') else {
        return false;
    };
    let stamp = left.len() >= 14 && left[left.len() - 14..].bytes().all(|b| b.is_ascii_digit());
    stamp
        && !rev.is_empty()
        && rev.bytes().all(|b| b.is_ascii_alphanumeric())
        && (left.len() == 14 || left[..left.len() - 14].ends_with("0."))
}

/// Semantic version precedence.
pub fn compare(a: &str, b: &str) -> Ordering {
    cargo::cmp_versions(a.trim_start_matches('v'), b.trim_start_matches('v'))
}

/// What a stored path is, with the module and version still escaped.
#[derive(Debug, PartialEq, Eq)]
enum Item<'a> {
    List(&'a str),
    Latest(&'a str),
    /// A version's `.info`, `.mod` or `.zip`.
    File(&'a str, &'a str, &'a str),
    /// `.info` of a branch or commit query.
    Query(&'a str),
}

impl<'a> Item<'a> {
    fn parse(p: &'a str) -> Option<Self> {
        if p.starts_with("sumdb/") {
            return None;
        }
        let item = if let Some(m) = p.strip_suffix("/@latest") {
            Item::Latest(m)
        } else {
            let (m, rest) = p.rsplit_once("/@v/")?;
            if rest == "list" {
                Item::List(m)
            } else {
                let (stem, ext) = rest.rsplit_once('.')?;
                match ext {
                    "info" | "mod" | "zip" if unescape(stem).is_some_and(|v| valid_version(&v)) => {
                        Item::File(m, stem, ext)
                    }
                    "info" if !stem.is_empty() && !stem.contains('/') => Item::Query(m),
                    _ => return None,
                }
            }
        };
        unescape(item.module())
            .is_some_and(|m| valid_module(&m))
            .then_some(item)
    }

    fn module(&self) -> &'a str {
        match self {
            Item::List(m) | Item::Latest(m) | Item::File(m, _, _) | Item::Query(m) => m,
        }
    }
}

/// The checksum database and the path below it, for `sumdb/` paths of a
/// proxy of proxy.golang.org: those go to the database's own host. Other
/// upstreams serve `sumdb/` themselves.
fn direct_sumdb<'a>(upstream: &str, p: &'a str) -> Option<(&'a str, &'a str)> {
    let host = upstream
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', ':']).next().unwrap_or_default())?;
    let (name, rest) = p.strip_prefix("sumdb/")?.split_once('/')?;
    (host.eq_ignore_ascii_case(PROXY_GOLANG) && SUMDBS.contains(&name)).then_some((name, rest))
}

/// `<module>/@v/<version>.<ext>`, escaped.
pub fn file_path(module: &str, version: &str, ext: &str) -> String {
    format!("{}/@v/{}.{ext}", escape(module), escape(version))
}

/// A module zip's contents, as far as publishing needs them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleZip {
    pub module: String,
    pub version: String,
    /// The module's `go.mod`, `None` when the zip has none.
    pub go_mod: Option<Vec<u8>>,
}

/// Reads a module zip: every file sits below `<module>@<version>/`. `None`
/// when the file does not look like one (not a zip, or its first entry has no
/// such folder); `Some(Err)` says why a module zip cannot be stored.
pub fn read_zip(path: &Path) -> Option<Result<ModuleZip, String>> {
    let f = std::fs::File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    let mut z = zip::ZipArchive::new(std::io::BufReader::new(f)).ok()?;
    let first = z.by_index_raw(0).ok()?.name().ok()?.to_string();
    let (module, rest) = first.split_once('@')?;
    let version = rest.split('/').next()?;
    if !rest.contains('/') || !version.starts_with('v') {
        return None;
    }
    let (module, version) = (module.to_string(), version.to_string());
    Some(check_zip(&mut z, size, module, version))
}

fn check_zip<R: Read + std::io::Seek>(
    z: &mut zip::ZipArchive<R>,
    size: u64,
    module: String,
    version: String,
) -> Result<ModuleZip, String> {
    if size > MAX_ZIP {
        return Err(format!("module zips are limited to {MAX_ZIP} bytes"));
    }
    if !valid_module(&module) {
        return Err(format!("{module:?} is not a valid module path"));
    }
    if !valid_version(&version) {
        return Err(format!(
            "{version:?} is not a canonical version such as v1.2.3"
        ));
    }
    let prefix = format!("{module}@{version}/");
    let mut total = 0u64;
    let mut go_mod = None;
    for i in 0..z.len() {
        let mut e = z.by_index(i).map_err(|e| format!("reading the zip: {e}"))?;
        let name = e
            .name()
            .map_err(|_| "a file name in the zip is not UTF-8".to_string())?
            .to_string();
        let Some(rest) = name.strip_prefix(&prefix) else {
            return Err(format!("{name} is not below {prefix}"));
        };
        if name.contains('\\')
            || rest
                .trim_end_matches('/')
                .split('/')
                .any(|s| matches!(s, "." | ".."))
            || rest.contains("//")
        {
            return Err(format!("{name} is not a valid file name"));
        }
        total += e.size();
        if total > MAX_ZIP {
            return Err(format!(
                "module files are limited to {MAX_ZIP} bytes unpacked"
            ));
        }
        if rest == "go.mod" {
            if e.size() > MAX_GO_MOD {
                return Err("go.mod is too large".into());
            }
            let mut buf = Vec::new();
            (&mut e)
                .take(MAX_GO_MOD)
                .read_to_end(&mut buf)
                .map_err(|e| format!("reading go.mod: {e}"))?;
            go_mod = Some(buf);
        }
    }
    Ok(ModuleZip {
        module,
        version,
        go_mod,
    })
}

/// The path of a `go.mod` `module` directive.
pub fn module_directive(go_mod: &str) -> Option<String> {
    go_mod.lines().find_map(|l| {
        let l = l.split("//").next().unwrap_or_default().trim();
        let rest = l.strip_prefix("module")?;
        if !rest.starts_with([' ', '\t']) {
            return None;
        }
        let p = rest.trim().trim_matches(|c| c == '"' || c == '`');
        (!p.is_empty()).then(|| p.to_string())
    })
}

/// Checks a module's major version against its path: `/vN` (or `.vN` for
/// gopkg.in) for v2 and later, `+incompatible` only for modules without go.mod.
pub fn check_major(module: &str, version: &str, has_go_mod: bool) -> Result<(), String> {
    let m = major(version);
    let incompatible = version.ends_with("+incompatible");
    let last = module.rsplit('/').next().unwrap_or_default();
    let suffix = if module.starts_with("gopkg.in/") {
        let n = last.rsplit_once(".v").map(|(_, n)| n);
        let n = n.map(|n| n.strip_suffix("-unstable").unwrap_or(n));
        match n.and_then(|n| n.parse::<u64>().ok()) {
            Some(n) => Some(n),
            None => return Err(format!("{module} needs a .vN suffix on gopkg.in")),
        }
    } else {
        last.strip_prefix('v')
            .filter(|n| module.contains('/') && !n.starts_with('0'))
            .and_then(|n| n.parse::<u64>().ok())
            .filter(|n| *n >= 2)
    };
    match suffix {
        Some(n) if m == n && !incompatible => Ok(()),
        Some(n) => Err(format!("{module} holds major version v{n}, not {version}")),
        None if m <= 1 && !incompatible => Ok(()),
        None if incompatible && m >= 2 && !has_go_mod => Ok(()),
        None if incompatible => Err(format!(
            "{version} is +incompatible, but the zip has a go.mod: the module path needs /v{m}"
        )),
        None => Err(format!(
            "{version} needs the module path to end in /v{m} (or +incompatible without go.mod)"
        )),
    }
}

/// Where [`publish`] stored a version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub module: String,
    pub version: String,
    pub paths: Vec<String>,
}

/// Stores a module zip in a hosted repository with its `.mod` and `.info`,
/// then rebuilds the module's list and `@latest`. `expect` is the module and
/// version the request path named. `now` is an RFC 3339 time.
/// `Ok(Err((status, message)))` = refused.
pub async fn publish(
    repo: &dyn RepoAccess,
    file: &Path,
    expect: Option<(&str, &str)>,
    now: &str,
) -> anyhow::Result<Result<Published, (u16, String)>> {
    let f = file.to_path_buf();
    let read = tokio::task::spawn_blocking(move || read_zip(&f)).await?;
    let z = match read {
        None => {
            return Ok(Err((
                400,
                "not a module zip: every file must be below <module>@<version>/".into(),
            )))
        }
        Some(Err(e)) => return Ok(Err((400, e))),
        Some(Ok(z)) => z,
    };
    if let Some((m, v)) = expect {
        if (m, v) != (z.module.as_str(), z.version.as_str()) {
            return Ok(Err((
                400,
                format!(
                    "the path names {m}@{v} but the zip holds {}@{}",
                    z.module, z.version
                ),
            )));
        }
    }
    let go_mod = match &z.go_mod {
        Some(g) => {
            let text = String::from_utf8_lossy(g);
            match module_directive(&text) {
                Some(m) if m == z.module => g.clone(),
                Some(m) => {
                    return Ok(Err((
                        400,
                        format!("go.mod declares module {m}, not {}", z.module),
                    )))
                }
                None => return Ok(Err((400, "go.mod has no module directive".into()))),
            }
        }
        None => format!("module {}\n", z.module).into_bytes(),
    };
    if let Err(e) = check_major(&z.module, &z.version, z.go_mod.is_some()) {
        return Ok(Err((400, e)));
    }
    let zip_path = file_path(&z.module, &z.version, "zip");
    if repo.exists(&zip_path).await? {
        return Ok(Err((
            409,
            format!("{}@{} already exists", z.module, z.version),
        )));
    }
    let mod_path = file_path(&z.module, &z.version, "mod");
    let info_path = file_path(&z.module, &z.version, "info");
    let info = json!({ "Version": z.version, "Time": now });
    repo.write_file(&zip_path, file).await?;
    repo.write(&mod_path, go_mod).await?;
    repo.write(&info_path, serde_json::to_vec(&info)?).await?;
    rebuild(repo, &escape(&z.module)).await?;
    Ok(Ok(Published {
        module: z.module,
        version: z.version,
        paths: vec![zip_path, mod_path, info_path],
    }))
}

/// Writes a module's `@v/list` and `@latest` from its stored versions, or
/// deletes them when none is left. `module` is escaped.
async fn rebuild(repo: &dyn RepoAccess, module: &str) -> anyhow::Result<()> {
    let prefix = format!("{module}/@v/");
    let stored = repo.list(&prefix).await?;
    let mut versions: Vec<String> = stored
        .iter()
        .filter_map(|p| match Item::parse(p) {
            Some(Item::File(m, v, "mod")) if m == module => unescape(v),
            _ => None,
        })
        .collect();
    versions.sort_by(|a, b| compare(a, b));
    let (list_path, latest_path) = (format!("{prefix}list"), format!("{module}/@latest"));
    let Some(latest) = pick_latest(&versions) else {
        for p in [&list_path, &latest_path] {
            if repo.exists(p).await? {
                repo.delete(p).await?;
            }
        }
        return Ok(());
    };
    let tagged: Vec<&str> = versions
        .iter()
        .filter(|v| !is_pseudo(v))
        .map(String::as_str)
        .collect();
    let mut list = tagged.join("\n");
    if !list.is_empty() {
        list.push('\n');
    }
    let info_path = format!("{prefix}{}.info", escape(latest));
    let info = repo
        .read_at_most(&info_path, 64 << 10)
        .await?
        .filter(|b| serde_json::from_slice::<Value>(b).is_ok())
        .unwrap_or_else(|| serde_json::to_vec(&json!({ "Version": latest })).unwrap_or_default());
    repo.write(&list_path, list.into_bytes()).await?;
    repo.write(&latest_path, info).await?;
    Ok(())
}

/// The version `@latest` names: the highest release, else the highest
/// tagged pre-release, else the highest pseudo-version.
fn pick_latest(sorted: &[String]) -> Option<&str> {
    let last = |f: &dyn Fn(&str) -> bool| sorted.iter().rev().find(|v| f(v)).map(String::as_str);
    last(&|v| !is_pseudo(v) && !prerelease(v))
        .or_else(|| last(&|v| !is_pseudo(v)))
        .or_else(|| sorted.last().map(String::as_str))
}

fn merge_lists(parts: &[Vec<u8>]) -> Vec<u8> {
    let all: BTreeSet<&str> = parts
        .iter()
        .flat_map(|p| std::str::from_utf8(p).unwrap_or_default().lines())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect();
    let mut v: Vec<&str> = all.into_iter().collect();
    v.sort_by(|a, b| compare(a, b));
    let mut out = v.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out.into_bytes()
}

fn merge_latest(parts: &[Vec<u8>]) -> anyhow::Result<Vec<u8>> {
    let best = parts
        .iter()
        .filter_map(|p| {
            let v: Value = serde_json::from_slice(p).ok()?;
            let ver = v.get("Version")?.as_str()?.to_string();
            Some((ver, p))
        })
        .max_by(|(a, _), (b, _)| {
            // A release beats a pre-release, then the higher version wins.
            (!prerelease(a) && !is_pseudo(a))
                .cmp(&(!prerelease(b) && !is_pseudo(b)))
                .then_with(|| compare(a, b))
        });
    match best {
        Some((_, p)) => Ok(p.clone()),
        None => anyhow::bail!("no member has a valid @latest"),
    }
}

#[async_trait]
impl Format for GoModules {
    fn name(&self) -> &str {
        &self.rules.name
    }

    fn rules(&self) -> &RuleSet {
        &self.rules
    }

    /// `.info`, `.mod` and `.zip` of a version all belong to it.
    fn parse_coordinates(&self, p: &str) -> Option<Coordinates> {
        let Some(Item::File(m, v, _)) = Item::parse(p) else {
            return None;
        };
        Some(Coordinates {
            namespace: String::new(),
            name: unescape(m)?,
            version: unescape(v)?,
        })
    }

    fn package_of(&self, p: &str) -> Option<String> {
        Item::parse(p).and_then(|i| unescape(i.module()))
    }

    fn version_order(&self) -> Option<fn(&str, &str) -> Ordering> {
        Some(compare)
    }

    fn merge(&self, merger: &str, parts: &[Vec<u8>]) -> Option<anyhow::Result<Vec<u8>>> {
        match merger {
            MERGE_LIST => Some(Ok(merge_lists(parts))),
            MERGE_LATEST => Some(merge_latest(parts)),
            _ => None,
        }
    }

    fn upstream_base(&self, upstream: &str, p: &str) -> String {
        match direct_sumdb(upstream, p) {
            Some((name, _)) => format!("https://{name}/"),
            None => upstream.to_string(),
        }
    }

    /// `supported` only asks whether the proxy passes the database through;
    /// a database answers it with its signed tree head (`latest`).
    fn upstream_request(&self, upstream: &str, p: &str) -> UpstreamRequest {
        let path = match direct_sumdb(upstream, p) {
            Some((_, "supported")) => "latest".to_string(),
            Some((_, rest)) => rest.to_string(),
            None => p.to_string(),
        };
        UpstreamRequest {
            path,
            headers: Vec::new(),
        }
    }

    fn regenerated(&self, p: &str) -> bool {
        matches!(Item::parse(p), Some(Item::List(_) | Item::Latest(_)))
    }

    /// A version's files changed: drop the `.mod` and `.info` of a deleted
    /// zip, then rebuild the list and `@latest`.
    async fn on_changed(&self, repo: &dyn RepoAccess, p: &str) -> anyhow::Result<()> {
        let Some(Item::File(m, v, ext)) = Item::parse(p) else {
            return Ok(());
        };
        if ext == "zip" && !repo.exists(p).await? {
            for other in ["mod", "info"] {
                let path = format!("{m}/@v/{v}.{other}");
                if repo.exists(&path).await? {
                    repo.delete(&path).await?;
                }
            }
        }
        rebuild(repo, m).await
    }

    fn intercepts(&self) -> bool {
        true
    }

    /// Hosted uploads: `PUT <module>/@v/<version>.zip`. The other files of a
    /// module are the server's to write.
    async fn intercept(&self, req: &Request<'_>) -> anyhow::Result<Option<Response>> {
        if req.method != "PUT" || req.kind != "hosted" {
            return Ok(None);
        }
        let (Some(item), Some(repo), Some(body)) = (Item::parse(req.path), req.repo, req.body)
        else {
            return Ok(None);
        };
        let Item::File(m, v, "zip") = item else {
            return Ok(Some(Response::text(
                405,
                "upload the module zip to <module>/@v/<version>.zip; the server writes .mod, .info, the list and @latest\n",
            )));
        };
        let (Some(module), Some(version)) = (unescape(m), unescape(v)) else {
            return Ok(None);
        };
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        Ok(Some(
            match publish(repo, body, Some((&module, &version)), &now).await? {
                Ok(p) => Response::json(201, &json!({ "module": p.module, "version": p.version })),
                Err((status, msg)) => Response::text(status, msg + "\n"),
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn escaping() {
        assert_eq!(
            escape("github.com/Azure/go-SDK"),
            "github.com/!azure/go-!s!d!k"
        );
        assert_eq!(
            unescape("github.com/!azure/go-!s!d!k").unwrap(),
            "github.com/Azure/go-SDK"
        );
        for bad in ["a/B", "a/!", "a/!1"] {
            assert!(unescape(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn modules_and_versions() {
        for ok in [
            "example.com/a",
            "github.com/Azure/x/v2",
            "gopkg.in/yaml.v3",
            "a.b/c~d_e",
        ] {
            assert!(valid_module(ok), "{ok}");
        }
        for bad in [
            "example/a",
            "Example.com/a",
            "a.com//b",
            "a.com/.x",
            "a.com/b/",
            "",
        ] {
            assert!(!valid_module(bad), "{bad}");
        }
        for ok in [
            "v0.0.0",
            "v1.2.3-rc.1",
            "v2.0.0+incompatible",
            "v0.0.0-20240102150405-abcdef123456",
        ] {
            assert!(valid_version(ok), "{ok}");
        }
        for bad in [
            "1.0.0",
            "v1.0",
            "v01.0.0",
            "v1.0.0+build",
            "v1.0.0-01",
            "v1.0.0-",
        ] {
            assert!(!valid_version(bad), "{bad}");
        }
        assert!(is_pseudo("v0.0.0-20240102150405-abcdef123456"));
        assert!(is_pseudo("v1.2.4-0.20240102150405-abcdef123456"));
        assert!(is_pseudo("v1.2.3-pre.0.20240102150405-abcdef123456"));
        assert!(!is_pseudo("v1.2.3-rc.1"));
        assert_eq!(compare("v1.10.0", "v1.9.0"), Ordering::Greater);
        assert_eq!(compare("v1.0.0-rc.1", "v1.0.0"), Ordering::Less);
    }

    #[test]
    fn majors() {
        assert!(check_major("example.com/a", "v1.2.0", true).is_ok());
        assert!(check_major("example.com/a/v2", "v2.0.0", true).is_ok());
        assert!(check_major("example.com/a", "v2.0.0", true).is_err());
        assert!(check_major("example.com/a/v2", "v3.0.0", true).is_err());
        assert!(check_major("example.com/a", "v2.0.0+incompatible", false).is_ok());
        assert!(check_major("example.com/a", "v2.0.0+incompatible", true).is_err());
        assert!(check_major("gopkg.in/yaml.v3", "v3.0.1", true).is_ok());
        assert!(check_major("gopkg.in/yaml.v3", "v2.0.1", true).is_err());
    }

    #[test]
    fn items() {
        assert_eq!(
            Item::parse("a.com/!x/@v/list"),
            Some(Item::List("a.com/!x"))
        );
        assert_eq!(
            Item::parse("a.com/x/@latest"),
            Some(Item::Latest("a.com/x"))
        );
        assert_eq!(
            Item::parse("a.com/x/@v/v1.0.0-!r!c1.zip"),
            Some(Item::File("a.com/x", "v1.0.0-!r!c1", "zip"))
        );
        assert_eq!(
            Item::parse("a.com/x/@v/master.info"),
            Some(Item::Query("a.com/x"))
        );
        assert_eq!(Item::parse("a.com/x/@v/master.zip"), None);
        assert_eq!(Item::parse("sumdb/sum.golang.org/latest"), None);
        assert_eq!(
            file_path("a.com/X", "v1.0.0", "mod"),
            "a.com/!x/@v/v1.0.0.mod"
        );
    }

    #[test]
    fn sumdb_upstreams() {
        let g = GoModules::new(RuleSet::parse(include_str!("../../../formats/go.yaml")).unwrap());
        let golang = "https://proxy.golang.org/";
        let at = |up: &str, p: &str| (g.upstream_base(up, p), g.upstream_request(up, p).path);
        assert_eq!(
            at(golang, "sumdb/sum.golang.org/supported"),
            ("https://sum.golang.org/".into(), "latest".into())
        );
        assert_eq!(
            at(golang, "sumdb/sum.golang.org/tile/8/0/001"),
            ("https://sum.golang.org/".into(), "tile/8/0/001".into())
        );
        assert_eq!(
            at(golang, "sumdb/evil.example.com/latest"),
            (golang.into(), "sumdb/evil.example.com/latest".into())
        );
        let other = "https://goproxy.example.com/";
        assert_eq!(
            at(other, "sumdb/sum.golang.org/supported"),
            (other.into(), "sumdb/sum.golang.org/supported".into())
        );
        assert_eq!(
            at(golang, "a.com/x/@v/list"),
            (golang.into(), "a.com/x/@v/list".into())
        );
    }

    #[test]
    fn directives() {
        assert_eq!(
            module_directive("// x\nmodule example.com/a // c\n\ngo 1.22\n").unwrap(),
            "example.com/a"
        );
        assert_eq!(
            module_directive("module \"example.com/b\"\n").unwrap(),
            "example.com/b"
        );
        assert!(module_directive("go 1.22\nmodules x\n").is_none());
    }

    #[test]
    fn merges() {
        let l = merge_lists(&[b"v1.0.0\nv1.10.0\n".to_vec(), b"v1.2.0\nv1.0.0\n".to_vec()]);
        assert_eq!(l, b"v1.0.0\nv1.2.0\nv1.10.0\n");
        let a = br#"{"Version":"v1.3.0-rc.1"}"#.to_vec();
        let b = br#"{"Version":"v1.2.0"}"#.to_vec();
        assert_eq!(merge_latest(&[a, b.clone()]).unwrap(), b);
        let v: Vec<String> = [
            "v0.0.0-20240102150405-abcdef123456",
            "v1.0.0",
            "v1.1.0-rc.1",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(pick_latest(&v), Some("v1.0.0"));
    }

    fn zip_of(files: &[(&str, &str)]) -> tempfile::NamedTempFile {
        let f = tempfile::NamedTempFile::new().unwrap();
        let mut w = zip::ZipWriter::new(f.reopen().unwrap());
        for (name, body) in files {
            w.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        w.finish().unwrap();
        f
    }

    #[test]
    fn zips() {
        let ok = zip_of(&[
            ("example.com/a@v1.0.0/go.mod", "module example.com/a\n"),
            ("example.com/a@v1.0.0/a.go", "package a\n"),
        ]);
        let z = read_zip(ok.path()).unwrap().unwrap();
        assert_eq!(
            (z.module.as_str(), z.version.as_str()),
            ("example.com/a", "v1.0.0")
        );
        assert_eq!(z.go_mod.as_deref(), Some(&b"module example.com/a\n"[..]));

        let mixed = zip_of(&[("example.com/a@v1.0.0/a.go", ""), ("other/a.go", "")]);
        assert!(read_zip(mixed.path()).unwrap().is_err());
        let plain = zip_of(&[("docs/readme.txt", "")]);
        assert!(read_zip(plain.path()).is_none());
    }
}
