//! Maven 2 repository layout.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use async_trait::async_trait;
use goatgan_rules::RuleSet;
use serde::Deserialize;
use sha2::Digest;
use tokio::io::AsyncReadExt;

use crate::{project, Coordinates, Format, Opener, RepoAccess};

const METADATA: &str = "maven-metadata.xml";
const CHECKSUMS: &[&str] = &[".sha1", ".md5", ".sha256", ".sha512"];
pub const MERGE_METADATA: &str = "maven-metadata";

pub struct Maven {
    rules: RuleSet,
    now: fn() -> chrono::DateTime<chrono::Utc>,
}

impl Maven {
    pub fn new(rules: RuleSet) -> Self {
        Self {
            rules,
            now: chrono::Utc::now,
        }
    }
}

fn trim_checksum(p: &str) -> Option<(&str, &str)> {
    CHECKSUMS
        .iter()
        .find_map(|e| p.strip_suffix(e).map(|base| (base, *e)))
}

fn is_snapshot(v: &str) -> bool {
    v.ends_with("-SNAPSHOT")
}

fn dir(p: &str) -> &str {
    p.rsplit_once('/').map_or("", |(d, _)| d)
}

fn base(p: &str) -> &str {
    p.rsplit_once('/').map_or(p, |(_, b)| b)
}

/// `<group>/<artifact>/maven-metadata.xml` (not plugin-group or version level).
fn is_artifact_metadata(p: &str) -> bool {
    if base(p) != METADATA {
        return false;
    }
    let d = dir(p);
    d.contains('/') && !is_snapshot(base(d))
}

/// `<artifact dir>/<base>-SNAPSHOT/<artifact>-<base>-<yyyyMMdd.HHmmss>-<n>[-classifier].<ext>[.sha1]`
/// → the version folder and `<yyyyMMdd.HHmmss>-<n, zero-padded>`. Non-unique
/// snapshot files (`lib-1.0-SNAPSHOT.jar`) and metadata have no build.
pub fn snapshot_build(p: &str) -> Option<crate::SnapshotBuild> {
    let p = trim_checksum(p).map_or(p, |(b, _)| b);
    let (version_dir, file) = p.rsplit_once('/')?;
    let (artifact_dir, version) = version_dir.rsplit_once('/')?;
    let base_version = version.strip_suffix("-SNAPSHOT")?;
    let artifact = base(artifact_dir);
    let rest = file.strip_prefix(&format!("{artifact}-{base_version}-"))?;
    let (date, rest) = rest.split_at_checked(8)?;
    let rest = rest.strip_prefix('.')?;
    let (time, rest) = rest.split_at_checked(6)?;
    let rest = rest.strip_prefix('-')?;
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let (number, tail) = rest.split_at(digits);
    if !(date.bytes().chain(time.bytes()).all(|b| b.is_ascii_digit()))
        || number.is_empty()
        || number.len() > 10
        || !(tail.starts_with('.') || tail.starts_with('-'))
    {
        return None;
    }
    Some(crate::SnapshotBuild {
        series: version_dir.to_string(),
        build: format!("{date}.{time}-{number:0>10}"),
    })
}

/// `<group dirs>/<artifact>/<version>/<artifact>-<version>[-classifier].<ext>`
pub fn parse_coordinates(p: &str) -> Option<Coordinates> {
    let p = trim_checksum(p).map_or(p, |(b, _)| b);
    let segs: Vec<&str> = p.split('/').collect();
    if segs.len() < 4 {
        return None;
    }
    let n = segs.len();
    let (file, version, artifact) = (segs[n - 1], segs[n - 2], segs[n - 3]);
    if file == METADATA {
        return None;
    }
    let base_version = version.strip_suffix("-SNAPSHOT").unwrap_or(version);
    if !file.starts_with(&format!("{artifact}-{base_version}")) {
        return None;
    }
    Some(Coordinates {
        namespace: segs[..n - 3].join("."),
        name: artifact.into(),
        version: version.into(),
    })
}

// ---- version ordering (simplified ComparableVersion) ----

#[derive(Debug)]
enum Item {
    Num(u64),
    Qual(String),
}

fn tokenize(v: &str) -> Vec<Item> {
    let v = v.to_lowercase();
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut last_digit: Option<bool> = None;
    let flush = |cur: &mut String, items: &mut Vec<Item>| {
        if cur.is_empty() {
            return;
        }
        items.push(match cur.parse() {
            Ok(n) => Item::Num(n),
            Err(_) => Item::Qual(cur.clone()),
        });
        cur.clear();
    };
    for c in v.chars() {
        if matches!(c, '.' | '-' | '_') {
            flush(&mut cur, &mut items);
            last_digit = None;
            continue;
        }
        let d = c.is_ascii_digit();
        if last_digit.is_some_and(|l| l != d) {
            flush(&mut cur, &mut items);
        }
        last_digit = Some(d);
        cur.push(c);
    }
    flush(&mut cur, &mut items);
    items
}

fn rank(q: &str) -> u8 {
    match q {
        "alpha" | "a" => 1,
        "beta" | "b" => 2,
        "milestone" | "m" => 3,
        "rc" | "cr" => 4,
        "snapshot" => 5,
        "" | "final" | "ga" | "release" => 6,
        "sp" => 7,
        _ => 8,
    }
}

pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let (x, y) = (tokenize(a), tokenize(b));
    let zero = Item::Num(0);
    for i in 0..x.len().max(y.len()) {
        let p = x.get(i).unwrap_or(&zero);
        let q = y.get(i).unwrap_or(&zero);
        let ord = match (p, q) {
            (Item::Num(m), Item::Num(n)) => m.cmp(n),
            // A trailing zero equals the empty (release) qualifier.
            (Item::Num(0), Item::Qual(q)) => rank("").cmp(&rank(q)),
            (Item::Num(_), Item::Qual(_)) => Ordering::Greater,
            (Item::Qual(p), Item::Num(0)) => rank(p).cmp(&rank("")),
            (Item::Qual(_), Item::Num(_)) => Ordering::Less,
            (Item::Qual(p), Item::Qual(q)) => rank(p).cmp(&rank(q)).then_with(|| p.cmp(q)),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

// ---- maven-metadata.xml ----

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetadataXml {
    group_id: Option<String>,
    artifact_id: Option<String>,
    version: Option<String>,
    versioning: Option<VersioningXml>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VersioningXml {
    snapshot: Option<serde::de::IgnoredAny>,
    snapshot_versions: Option<serde::de::IgnoredAny>,
    versions: Option<VersionsXml>,
    last_updated: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct VersionsXml {
    #[serde(default)]
    version: Vec<String>,
}

fn esc(s: &str) -> String {
    quick_xml::escape::escape(s).into_owned()
}

fn render(group: &str, artifact: &str, versions: &[String], last_updated: &str) -> Vec<u8> {
    let latest = versions.last();
    let release = versions.iter().rev().find(|v| !is_snapshot(v));
    let mut s = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<metadata>\n");
    s += &format!(
        "  <groupId>{}</groupId>\n  <artifactId>{}</artifactId>\n  <versioning>\n",
        esc(group),
        esc(artifact)
    );
    if let Some(v) = latest {
        s += &format!("    <latest>{}</latest>\n", esc(v));
    }
    if let Some(v) = release {
        s += &format!("    <release>{}</release>\n", esc(v));
    }
    s += "    <versions>\n";
    for v in versions {
        s += &format!("      <version>{}</version>\n", esc(v));
    }
    s += &format!("    </versions>\n    <lastUpdated>{last_updated}</lastUpdated>\n  </versioning>\n</metadata>\n");
    s.into_bytes()
}

fn sorted(mut vs: Vec<String>) -> Vec<String> {
    vs.sort_by(|a, b| compare_versions(a, b));
    vs
}

/// Renders `<group>/<artifact>/maven-metadata.xml`.
pub fn generate_artifact_metadata(
    group: &str,
    artifact: &str,
    versions: Vec<String>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<u8> {
    render(
        group,
        artifact,
        &sorted(versions),
        &now.format("%Y%m%d%H%M%S").to_string(),
    )
}

/// Merges documents from several repositories. Artifact-level documents have
/// their version lists unioned; version-level (snapshot) documents cannot be
/// unioned, so the most recently updated one wins unchanged.
pub fn merge_metadata(parts: &[Vec<u8>]) -> anyhow::Result<Vec<u8>> {
    let docs: Vec<(usize, MetadataXml)> = parts
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            quick_xml::de::from_reader(p.as_slice())
                .ok()
                .map(|d| (i, d))
        })
        .collect();
    anyhow::ensure!(!docs.is_empty(), "no parsable maven-metadata.xml");
    let last_updated = |d: &MetadataXml| {
        d.versioning
            .as_ref()
            .and_then(|v| v.last_updated.clone())
            .unwrap_or_default()
    };

    let version_level = docs.iter().any(|(_, d)| {
        d.version.is_some()
            || d.versioning.as_ref().is_some_and(|v| {
                (v.snapshot.is_some() || v.snapshot_versions.is_some()) && v.versions.is_none()
            })
    });
    if version_level {
        let (i, _) = docs
            .iter()
            .max_by_key(|(_, d)| last_updated(d))
            .expect("non-empty");
        return Ok(parts[*i].clone());
    }

    let mut versions = BTreeSet::new();
    let mut newest = String::new();
    for (_, d) in &docs {
        if let Some(v) = &d.versioning {
            if let Some(vs) = &v.versions {
                versions.extend(vs.version.iter().filter(|s| !s.is_empty()).cloned());
            }
        }
        newest = newest.max(last_updated(d));
    }
    let first = &docs[0].1;
    Ok(render(
        first.group_id.as_deref().unwrap_or_default(),
        first.artifact_id.as_deref().unwrap_or_default(),
        &sorted(versions.into_iter().collect()),
        &newest,
    ))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PomXml {
    group_id: Option<String>,
    artifact_id: Option<String>,
    version: Option<String>,
    parent: Option<PomParent>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PomParent {
    group_id: Option<String>,
    version: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PomInfo {
    description: String,
    url: String,
    licenses: PomLicenses,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PomLicenses {
    license: Vec<PomLicense>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PomLicense {
    name: String,
}

/// Description, first licence name and project URL of a POM. Fields a
/// parent POM would supply stay empty (the parent is not read).
fn pom_info(data: &[u8]) -> Option<project::ProjectInfo> {
    let p: PomInfo = quick_xml::de::from_reader(data).ok()?;
    Some(project::ProjectInfo {
        description: project::clip(p.description.trim().to_string(), 2000),
        license: p
            .licenses
            .license
            .into_iter()
            .map(|l| l.name.trim().to_string())
            .find(|n| !n.is_empty())
            .unwrap_or_default(),
        homepage: p.url.trim().to_string(),
    })
}

pub fn validate_pom(path: &str, data: &[u8]) -> Result<(), String> {
    let pom: PomXml = quick_xml::de::from_reader(data).map_err(|e| format!("invalid pom: {e}"))?;
    let Some(c) = parse_coordinates(path) else {
        return Ok(());
    };
    let parent = pom.parent.unwrap_or_default();
    let checks = [
        ("groupId", pom.group_id.or(parent.group_id), &c.namespace),
        ("artifactId", pom.artifact_id, &c.name),
        ("version", pom.version.or(parent.version), &c.version),
    ];
    for (field, got, want) in checks {
        if let Some(got) = got.filter(|g| !g.is_empty()) {
            if &got != want {
                return Err(format!("pom {field} {got:?} does not match path {want:?}"));
            }
        }
    }
    Ok(())
}

/// Compares an uploaded checksum file with the stored file's digest. The
/// first word counts (`sha1sum` style lines add the file name); case is ignored.
fn check_checksum(target: &str, ext: &str, data: &[u8], want: &str) -> Result<(), String> {
    let text = String::from_utf8_lossy(data);
    let got = text.split_whitespace().next().unwrap_or_default();
    if got.eq_ignore_ascii_case(want) {
        Ok(())
    } else {
        Err(format!(
            "{} checksum {got:?} does not match the stored {target}",
            &ext[1..]
        ))
    }
}

async fn digest(ext: &str, mut r: crate::Reader) -> Option<String> {
    async fn run<D: Digest>(mut h: D, r: &mut crate::Reader) -> Option<String> {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = r.read(&mut buf).await.ok()?;
            if n == 0 {
                return Some(hex::encode(h.finalize()));
            }
            h.update(&buf[..n]);
        }
    }
    match ext {
        ".sha1" => run(sha1::Sha1::new(), &mut r).await,
        ".md5" => run(md5::Md5::new(), &mut r).await,
        ".sha256" => run(sha2::Sha256::new(), &mut r).await,
        ".sha512" => run(sha2::Sha512::new(), &mut r).await,
        _ => None,
    }
}

#[async_trait]
impl Format for Maven {
    fn name(&self) -> &str {
        "maven2"
    }

    fn rules(&self) -> &RuleSet {
        &self.rules
    }

    fn parse_coordinates(&self, path: &str) -> Option<Coordinates> {
        parse_coordinates(path)
    }

    fn project_key(&self, group: &str, artifact: &str) -> String {
        format!("{group}:{artifact}")
    }

    fn package_of(&self, path: &str) -> Option<String> {
        let path = trim_checksum(path).map_or(path, |(b, _)| b);
        if base(path) != METADATA {
            return parse_coordinates(path).map(|c| self.project_key(&c.namespace, &c.name));
        }
        // `<group>/<artifact>[/<version>-SNAPSHOT]/maven-metadata.xml`
        let mut dirs: Vec<&str> = path.split('/').collect();
        dirs.pop();
        if dirs.last().is_some_and(|d| d.ends_with("-SNAPSHOT")) {
            dirs.pop();
        }
        let artifact = dirs.pop()?;
        (!dirs.is_empty()).then(|| self.project_key(&dirs.join("."), artifact))
    }

    fn version_order(&self) -> Option<fn(&str, &str) -> Ordering> {
        Some(compare_versions)
    }

    fn describes(&self, path: &str) -> bool {
        path.ends_with(".pom")
    }

    fn index_file(&self, path: &str, data: Option<&[u8]>) -> Option<project::Indexed> {
        let c = parse_coordinates(path)?;
        Some(project::Indexed {
            key: self.project_key(&c.namespace, &c.name),
            scope: c.namespace,
            name: c.name,
            version: Some(c.version),
            info: data.filter(|_| self.describes(path)).and_then(pom_info),
        })
    }

    fn validates(&self, path: &str) -> bool {
        path.ends_with(".pom")
    }

    fn snapshot_build(&self, path: &str) -> Option<crate::SnapshotBuild> {
        snapshot_build(path)
    }

    fn validate_upload(&self, path: &str, data: &[u8]) -> Result<(), String> {
        validate_pom(path, data)
    }

    fn merge(&self, merger: &str, parts: &[Vec<u8>]) -> Option<anyhow::Result<Vec<u8>>> {
        (merger == MERGE_METADATA).then(|| merge_metadata(parts))
    }

    async fn verify_checksum(
        &self,
        path: &str,
        data: &[u8],
        open: &dyn Opener,
    ) -> Option<Result<(), String>> {
        let (target, ext) = trim_checksum(path)?;
        // The server rebuilds this document, so the client's checksum
        // describes a copy that is not kept: drop it unchecked.
        if self.regenerated(target) {
            return Some(Ok(()));
        }
        let want = digest(ext, open.open(target).await?).await?;
        Some(check_checksum(target, ext, data, &want))
    }

    /// Answers checksum requests for stored files that lack a stored sidecar.
    async fn synthesize(&self, path: &str, open: &dyn Opener) -> Option<(Vec<u8>, &'static str)> {
        let (target, ext) = trim_checksum(path)?;
        let reader = open.open(target).await?;
        digest(ext, reader)
            .await
            .map(|h| (h.into_bytes(), "text/plain"))
    }

    /// Regenerates artifact-level maven-metadata.xml after uploads and deletes,
    /// so version lists never drift from what is actually stored.
    fn regenerated(&self, path: &str) -> bool {
        is_artifact_metadata(trim_checksum(path).map_or(path, |(t, _)| t))
    }

    async fn on_changed(&self, repo: &dyn RepoAccess, path: &str) -> anyhow::Result<()> {
        if let Some((target, _)) = trim_checksum(path) {
            // A client-uploaded checksum of server-managed metadata would go stale:
            // drop it so synthesize computes it from the current document.
            if is_artifact_metadata(target) {
                repo.delete(path).await?;
            }
            return Ok(());
        }
        let artifact_dir = if is_artifact_metadata(path) {
            dir(path)
        } else if parse_coordinates(path).is_some() {
            dir(dir(path))
        } else {
            return Ok(());
        };
        self.regenerate(repo, artifact_dir).await
    }
}

impl Maven {
    async fn regenerate(&self, repo: &dyn RepoAccess, artifact_dir: &str) -> anyhow::Result<()> {
        let prefix = format!("{artifact_dir}/");
        let mut versions = BTreeSet::new();
        for p in repo.list(&prefix).await? {
            let rest = &p[prefix.len()..];
            let Some((version, file)) = rest.split_once('/') else {
                continue;
            };
            if trim_checksum(&p).is_some() || base(file) == METADATA {
                continue;
            }
            versions.insert(version.to_string());
        }
        let meta_path = format!("{artifact_dir}/{METADATA}");
        if versions.is_empty() {
            repo.delete(&meta_path).await?;
        } else {
            let (group_dirs, artifact) =
                artifact_dir.rsplit_once('/').unwrap_or(("", artifact_dir));
            let data = generate_artifact_metadata(
                &group_dirs.replace('/', "."),
                artifact,
                versions.into_iter().collect(),
                (self.now)(),
            );
            repo.write(&meta_path, data).await?;
        }
        for e in CHECKSUMS {
            repo.delete(&format!("{meta_path}{e}")).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn snapshot_builds() {
        let b = |p| snapshot_build(p).map(|b| (b.series, b.build));
        let series = "com/acme/lib/1.2-SNAPSHOT".to_string();
        assert_eq!(
            b("com/acme/lib/1.2-SNAPSHOT/lib-1.2-20240101.120000-3.jar"),
            Some((series.clone(), "20240101.120000-0000000003".into()))
        );
        assert_eq!(
            b("com/acme/lib/1.2-SNAPSHOT/lib-1.2-20240101.120000-12-sources.jar.sha1"),
            Some((series, "20240101.120000-0000000012".into()))
        );
        for none in [
            "com/acme/lib/1.2-SNAPSHOT/lib-1.2-SNAPSHOT.jar",
            "com/acme/lib/1.2-SNAPSHOT/maven-metadata.xml",
            "com/acme/lib/1.2/lib-1.2.jar",
            "com/acme/lib/1.2-SNAPSHOT/lib-1.2-2024010.120000-1.jar",
            "com/acme/lib/1.2-SNAPSHOT/lib-1.2-20240101.120000-x.jar",
            "com/acme/lib/1.2-SNAPSHOT/other-1.2-20240101.120000-1.jar",
        ] {
            assert_eq!(b(none), None, "{none}");
        }
        assert!(
            b("com/acme/lib/1.2-SNAPSHOT/lib-1.2-20240101.120000-9.pom")
                .unwrap()
                .1
                < b("com/acme/lib/1.2-SNAPSHOT/lib-1.2-20240101.120000-10.pom")
                    .unwrap()
                    .1
        );
    }
    use std::sync::Mutex;

    #[test]
    fn version_order() {
        let ordered = [
            "1.0-alpha-1",
            "1.0-beta-2",
            "1.0-rc1",
            "1.0-SNAPSHOT",
            "1.0",
            "1.0.1",
            "1.1",
            "1.10",
            "2.0",
        ];
        for w in ordered.windows(2) {
            assert_eq!(
                compare_versions(w[0], w[1]),
                Ordering::Less,
                "{} < {}",
                w[0],
                w[1]
            );
        }
        assert_eq!(compare_versions("1.0", "1.0.0"), Ordering::Equal);
    }

    #[test]
    fn coordinates() {
        let c = parse_coordinates("com/acme/lib/1.2/lib-1.2-sources.jar.sha1").unwrap();
        assert_eq!(
            (c.namespace.as_str(), c.name.as_str(), c.version.as_str()),
            ("com.acme", "lib", "1.2")
        );
        assert_eq!(
            parse_coordinates("com/acme/lib/1.2-SNAPSHOT/lib-1.2-20240101.120000-1.jar")
                .unwrap()
                .version,
            "1.2-SNAPSHOT"
        );
        assert!(parse_coordinates("com/acme/lib/maven-metadata.xml").is_none());
        assert!(parse_coordinates("com/acme/lib/1.2/other-1.2.jar").is_none());
        assert!(parse_coordinates("lib-1.2.jar").is_none());
    }

    #[test]
    fn checksum_files() {
        let want = "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d";
        let ok = |d: &str| check_checksum("a.jar", ".sha1", d.as_bytes(), want);
        assert!(ok(want).is_ok());
        assert!(ok(&format!(
            "{}  a.jar
",
            want.to_uppercase()
        ))
        .is_ok());
        assert!(ok("deadbeef").is_err());
        assert!(ok("").is_err());
    }

    #[test]
    fn pom_validation() {
        let p = "com/acme/lib/1.2/lib-1.2.pom";
        let good = b"<project><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.2</version></project>";
        assert!(validate_pom(p, good).is_ok());
        let inherits = b"<project><parent><groupId>com.acme</groupId><version>1.2</version></parent><artifactId>lib</artifactId></project>";
        assert!(validate_pom(p, inherits).is_ok());
        let bad = b"<project><groupId>com.evil</groupId><artifactId>lib</artifactId><version>1.2</version></project>";
        assert!(validate_pom(p, bad).is_err());
        assert!(validate_pom(p, b"not xml").is_err());
    }

    #[test]
    fn merge_artifact_metadata() {
        use chrono::TimeZone;
        let a = generate_artifact_metadata(
            "com.acme",
            "lib",
            vec!["1.0".into(), "1.1".into()],
            chrono::Utc.timestamp_opt(1000, 0).unwrap(),
        );
        let b = generate_artifact_metadata(
            "com.acme",
            "lib",
            vec!["1.1".into(), "2.0-SNAPSHOT".into(), "1.10".into()],
            chrono::Utc.timestamp_opt(2000, 0).unwrap(),
        );
        let s = String::from_utf8(merge_metadata(&[a, b]).unwrap()).unwrap();
        for want in [
            "<release>1.10</release>",
            "<latest>2.0-SNAPSHOT</latest>",
            "<lastUpdated>19700101003320</lastUpdated>",
        ] {
            assert!(s.contains(want), "missing {want}:\n{s}");
        }
        assert_eq!(s.matches("<version>1.1</version>").count(), 1);
        assert!(s.find("<version>1.0</version>") < s.find("<version>1.1</version>"));
    }

    #[test]
    fn merge_snapshot_metadata_picks_newest() {
        let old = "<metadata><groupId>g</groupId><artifactId>a</artifactId><version>1.0-SNAPSHOT</version><versioning><snapshot><timestamp>1</timestamp><buildNumber>1</buildNumber></snapshot><lastUpdated>20240101000000</lastUpdated></versioning></metadata>";
        let new = old
            .replace("<buildNumber>1", "<buildNumber>7")
            .replace("20240101000000", "20250101000000");
        let out = merge_metadata(&[old.as_bytes().to_vec(), new.as_bytes().to_vec()]).unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("<buildNumber>7</buildNumber>"));
    }

    #[derive(Default)]
    struct Fake(Mutex<BTreeMap<String, Vec<u8>>>);

    #[async_trait]
    impl RepoAccess for Fake {
        async fn list(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect())
        }
        async fn read(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(self.0.lock().unwrap().get(path).cloned())
        }
        async fn write(&self, path: &str, data: Vec<u8>) -> anyhow::Result<()> {
            self.0.lock().unwrap().insert(path.into(), data);
            Ok(())
        }
        async fn delete(&self, path: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().remove(path);
            Ok(())
        }
    }

    #[tokio::test]
    async fn on_changed_regenerates_metadata() {
        let m0 = Maven::new(RuleSet::parse(crate::BUILTIN_RULES[0]).unwrap());
        assert!(m0.regenerated("com/acme/lib/maven-metadata.xml"));
        assert!(m0.regenerated("com/acme/lib/maven-metadata.xml.sha1"));
        assert!(!m0.regenerated("com/acme/lib/1.0-SNAPSHOT/maven-metadata.xml"));
        assert!(!m0.regenerated("com/acme/lib/1.0/lib-1.0.jar"));
        let m = Maven::new(RuleSet::parse(crate::BUILTIN_RULES[0]).unwrap());
        let repo = Fake::default();
        for (p, d) in [
            ("com/acme/lib/1.0/lib-1.0.jar", "x"),
            ("com/acme/lib/1.0/lib-1.0.jar.sha1", "abc"),
            ("com/acme/lib/1.1/lib-1.1.pom", "x"),
            ("com/acme/lib/maven-metadata.xml.sha1", "stale"),
        ] {
            repo.write(p, d.into()).await.unwrap();
        }
        m.on_changed(&repo, "com/acme/lib/1.1/lib-1.1.pom")
            .await
            .unwrap();
        let meta = String::from_utf8(
            repo.read("com/acme/lib/maven-metadata.xml")
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert!(
            meta.contains("<version>1.0</version>") && meta.contains("<release>1.1</release>"),
            "{meta}"
        );
        assert!(meta.contains("<groupId>com.acme</groupId>"));
        assert!(repo
            .read("com/acme/lib/maven-metadata.xml.sha1")
            .await
            .unwrap()
            .is_none());

        repo.delete("com/acme/lib/1.0/lib-1.0.jar").await.unwrap();
        repo.delete("com/acme/lib/1.0/lib-1.0.jar.sha1")
            .await
            .unwrap();
        repo.delete("com/acme/lib/1.1/lib-1.1.pom").await.unwrap();
        m.on_changed(&repo, "com/acme/lib/1.1/lib-1.1.pom")
            .await
            .unwrap();
        assert!(repo
            .read("com/acme/lib/maven-metadata.xml")
            .await
            .unwrap()
            .is_none());
    }
}
