//! Agent skills: a folder with a `SKILL.md` (YAML front matter with `name`
//! and `description`, then instructions) and the files it refers to, stored as
//! one zip or tar.gz package per version.
//!
//! Storage layout (see `formats/skill.yaml`):
//!
//! ```text
//! <name>/<version>/<name>-<version>.zip
//! <name>/<version>/<name>-<version>.tar.gz
//! ```
//!
//! A version holds one package. The server reads packages with
//! [`read_package`] to serve skills over MCP.

use std::collections::BTreeMap;
use std::io::{Read, Seek};
use std::path::Path;

use goatgan_rules::RuleSet;

use crate::{project, Coordinates, Format};

/// The skill's instructions file.
pub const SKILL_MD: &str = "SKILL.md";
/// Largest package the server checks on upload (its validation limit).
pub const MAX_PACKAGE: u64 = 16 << 20;
/// Most files in a package.
pub const MAX_ENTRIES: usize = 1000;
/// Most bytes a package unpacks to.
pub const MAX_UNPACKED: u64 = 64 << 20;
/// Files up to this size are kept in a read [`Package`]; larger ones are only listed.
pub const MAX_KEPT_FILE: u64 = 1 << 20;
/// Longest skill name.
pub const MAX_NAME: usize = 64;

/// How a package is packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Packing {
    Zip,
    TarGz,
}

impl Packing {
    /// The file extension it is stored with.
    pub fn ext(self) -> &'static str {
        match self {
            Packing::Zip => "zip",
            Packing::TarGz => "tar.gz",
        }
    }

    /// From the first bytes of a file.
    pub fn sniff(head: &[u8]) -> Option<Self> {
        if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
            Some(Packing::Zip)
        } else if head.starts_with(&[0x1f, 0x8b]) {
            Some(Packing::TarGz)
        } else {
            None
        }
    }

    fn other(self) -> Self {
        match self {
            Packing::Zip => Packing::TarGz,
            Packing::TarGz => Packing::Zip,
        }
    }
}

/// `<name>/<version>/<name>-<version>.<ext>`.
pub fn package_path(name: &str, version: &str, packing: Packing) -> String {
    format!("{name}/{version}/{name}-{version}.{}", packing.ext())
}

/// The name, version and packing of a stored package path.
pub fn parse_package_path(path: &str) -> Option<(&str, &str, Packing)> {
    let [name, version, file] = path.split('/').collect::<Vec<_>>()[..] else {
        return None;
    };
    let stem = file
        .strip_prefix(name)?
        .strip_prefix('-')?
        .strip_prefix(version)?;
    let packing = match stem {
        ".zip" => Packing::Zip,
        ".tar.gz" => Packing::TarGz,
        _ => return None,
    };
    Some((name, version, packing))
}

/// Lowercase letters, digits and single hyphens between them, at most [`MAX_NAME`].
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name.split('-').all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Semantic versions: `MAJOR.MINOR.PATCH`, an optional `-pre.release` and `+build`.
pub fn valid_version(v: &str) -> bool {
    let (rest, build) = match v.split_once('+') {
        Some((r, b)) => (r, Some(b)),
        None => (v, None),
    };
    let (core, pre) = match rest.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (rest, None),
    };
    let numeric = |s: &str| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'))
    };
    let ident = |s: &str| {
        !s.is_empty()
            && s.split('.')
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| numeric(p))
        && pre.is_none_or(ident)
        && build.is_none_or(ident)
}

/// One file of a package, its path relative to the skill folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub size: u64,
}

/// What a package holds.
#[derive(Debug, Clone)]
pub struct Package {
    pub name: String,
    pub description: String,
    /// The front matter's `version` (or `metadata.version`), if it has one.
    pub version: Option<String>,
    pub license: String,
    /// `SKILL.md` after its front matter.
    pub instructions: String,
    /// Every file, `SKILL.md` first, the rest by path.
    pub files: Vec<Entry>,
    /// The folder the skill is in inside the archive (`pdf`), or `""` when
    /// `SKILL.md` is at the top. Unpacking puts the skill there.
    pub root: String,
    kept: BTreeMap<String, Vec<u8>>,
}

impl Package {
    /// A file's contents, for files up to [`MAX_KEPT_FILE`]. `SKILL.md` included.
    pub fn file(&self, path: &str) -> Option<&[u8]> {
        self.kept.get(path).map(Vec::as_slice)
    }

    /// Whether the skill comes with files other than documents (scripts,
    /// binaries, data) that an agent runs or opens from a local copy.
    pub fn needs_local(&self) -> bool {
        self.files.iter().any(|f| {
            let p = f.path.to_ascii_lowercase();
            !(p.ends_with(".md") || p.ends_with(".markdown") || p.ends_with(".txt"))
        })
    }

    /// Roughly how much memory it takes, for caches.
    pub fn weight(&self) -> usize {
        self.instructions.len()
            + self.description.len()
            + self
                .kept
                .iter()
                .map(|(k, v)| k.len() + v.len())
                .sum::<usize>()
            + self.files.iter().map(|f| f.path.len() + 16).sum::<usize>()
    }
}

/// Reads a package held in memory (zip or tar.gz, told by its first bytes).
pub fn read_package(data: &[u8]) -> Result<Package, String> {
    match Packing::sniff(data) {
        Some(Packing::Zip) => from_zip(std::io::Cursor::new(data)),
        Some(Packing::TarGz) => from_tar_gz(data),
        None => Err("not a zip or tar.gz file".into()),
    }
}

/// Reads a package file (zip or tar.gz, told by its first bytes).
pub fn read_package_file(path: &Path) -> Result<Package, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut head = [0u8; 4];
    let n = f.read(&mut head).map_err(|e| e.to_string())?;
    f.rewind().map_err(|e| e.to_string())?;
    match Packing::sniff(&head[..n]) {
        Some(Packing::Zip) => from_zip(std::io::BufReader::new(f)),
        Some(Packing::TarGz) => from_tar_gz(std::io::BufReader::new(f)),
        None => Err("not a zip or tar.gz file".into()),
    }
}

/// Files as found in an archive, before the skill folder is located.
#[derive(Default)]
struct Raw {
    files: Vec<(String, u64, Option<Vec<u8>>)>,
    unpacked: u64,
}

impl Raw {
    fn add(&mut self, name: &str, mut body: impl Read) -> Result<(), String> {
        let Some(path) = clean(name)? else {
            return Ok(());
        };
        if self.files.len() >= MAX_ENTRIES {
            return Err(format!("package has more than {MAX_ENTRIES} files"));
        }
        let mut buf = Vec::new();
        let left = MAX_UNPACKED - self.unpacked;
        let n = (&mut body)
            .take(left + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("reading {path}: {e}"))? as u64;
        if n > left {
            return Err(format!("package unpacks to more than {MAX_UNPACKED} bytes"));
        }
        self.unpacked += n;
        let kept = (n <= MAX_KEPT_FILE).then_some(buf);
        self.files.push((path, n, kept));
        Ok(())
    }
}

/// A safe relative path, or `None` for entries that are not part of a skill
/// (macOS resource forks `__MACOSX/` and `._*`, `.DS_Store`).
fn clean(name: &str) -> Result<Option<String>, String> {
    let name = name.replace('\\', "/");
    let name = name.trim_start_matches("./");
    if name.starts_with('/') || name.split('/').any(|p| p == "..") || name.contains(':') {
        return Err(format!("unsafe path in package: {name}"));
    }
    let parts: Vec<&str> = name
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let junk = |l: &&str| *l == ".DS_Store" || l.starts_with("._");
    if parts.is_empty() || parts[0] == "__MACOSX" || parts.last().is_some_and(junk) {
        return Ok(None);
    }
    Ok(Some(parts.join("/")))
}

fn from_zip<R: Read + Seek>(r: R) -> Result<Package, String> {
    let mut z = zip::ZipArchive::new(r).map_err(|e| format!("not a valid zip: {e}"))?;
    if z.len() > MAX_ENTRIES * 2 {
        return Err(format!("package has more than {MAX_ENTRIES} files"));
    }
    let mut raw = Raw::default();
    for i in 0..z.len() {
        let f = z.by_index(i).map_err(|e| format!("not a valid zip: {e}"))?;
        if f.is_dir() || f.is_symlink() {
            continue;
        }
        let name = f
            .name()
            .map(|n| n.into_owned())
            .map_err(|e| e.to_string())?;
        raw.add(&name, f)?;
    }
    finish(raw)
}

fn from_tar_gz<R: Read>(r: R) -> Result<Package, String> {
    let mut a = tar::Archive::new(flate2::read::GzDecoder::new(r));
    let mut raw = Raw::default();
    for e in a
        .entries()
        .map_err(|e| format!("not a valid tar.gz: {e}"))?
    {
        let e = e.map_err(|e| format!("not a valid tar.gz: {e}"))?;
        if !e.header().entry_type().is_file() {
            continue;
        }
        let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
        raw.add(&name, e)?;
    }
    finish(raw)
}

/// Finds the skill folder (the root, or the one top folder all files are in),
/// then reads `SKILL.md`.
fn finish(raw: Raw) -> Result<Package, String> {
    let at_root = raw.files.iter().any(|(p, ..)| p == SKILL_MD);
    let prefix = if at_root {
        String::new()
    } else {
        let top = raw
            .files
            .first()
            .and_then(|(p, ..)| p.split_once('/'))
            .map(|(t, _)| format!("{t}/"))
            .ok_or_else(no_skill_md)?;
        if !raw.files.iter().all(|(p, ..)| p.starts_with(&top))
            || !raw
                .files
                .iter()
                .any(|(p, ..)| *p == format!("{top}{SKILL_MD}"))
        {
            return Err(no_skill_md());
        }
        top
    };
    let mut files = Vec::with_capacity(raw.files.len());
    let mut kept = BTreeMap::new();
    for (p, size, body) in raw.files {
        let rel = p[prefix.len()..].to_string();
        if let Some(b) = body {
            kept.insert(rel.clone(), b);
        }
        files.push(Entry { path: rel, size });
    }
    files.sort_by(|a, b| (a.path != SKILL_MD, &a.path).cmp(&(b.path != SKILL_MD, &b.path)));
    let md = kept
        .get(SKILL_MD)
        .ok_or_else(|| format!("{SKILL_MD} is larger than {MAX_KEPT_FILE} bytes"))?;
    let md = std::str::from_utf8(md).map_err(|_| format!("{SKILL_MD} is not UTF-8"))?;
    let (front, instructions) = front_matter(md)?;
    if !valid_name(&front.name) {
        return Err(format!(
            "{SKILL_MD} name {:?} must be lowercase letters, digits and hyphens (at most {MAX_NAME})",
            front.name
        ));
    }
    if front.description.trim().is_empty() {
        return Err(format!("{SKILL_MD} has no description"));
    }
    Ok(Package {
        name: front.name,
        description: front.description.trim().to_string(),
        version: front.version,
        license: front.license,
        instructions: instructions.to_string(),
        root: prefix.trim_end_matches('/').to_string(),
        files,
        kept,
    })
}

/// The error of a package without a `SKILL.md`.
pub fn no_skill_md() -> String {
    format!("package has no {SKILL_MD} at its root or in its one top folder")
}

struct Front {
    name: String,
    description: String,
    version: Option<String>,
    license: String,
}

/// Splits `SKILL.md` into its front matter and the instructions after it.
fn front_matter(md: &str) -> Result<(Front, &str), String> {
    let md = md.strip_prefix('\u{feff}').unwrap_or(md);
    let missing = || format!("{SKILL_MD} must start with YAML front matter between --- lines");
    let body = md
        .strip_prefix("---\n")
        .or_else(|| md.strip_prefix("---\r\n"))
        .ok_or_else(missing)?;
    let (yaml, rest) = body
        .find("\n---")
        .map(|i| (&body[..i], &body[i + 4..]))
        .ok_or_else(missing)?;
    let rest = rest.split_once('\n').map_or("", |(_, r)| r);
    let v: serde_yaml::Value =
        serde_yaml::from_str(yaml).map_err(|e| format!("{SKILL_MD} front matter: {e}"))?;
    let text = |v: Option<&serde_yaml::Value>| match v {
        Some(serde_yaml::Value::String(s)) => Some(s.trim().to_string()),
        Some(serde_yaml::Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let version =
        text(v.get("version")).or_else(|| text(v.get("metadata").and_then(|m| m.get("version"))));
    Ok((
        Front {
            name: text(v.get("name")).unwrap_or_default(),
            description: text(v.get("description")).unwrap_or_default(),
            version: version.filter(|s| !s.is_empty()),
            license: text(v.get("license")).unwrap_or_default(),
        },
        rest.trim_start_matches(['\r', '\n']),
    ))
}

/// Checks a package against the path it is stored at.
pub fn check(path: &str, data: &[u8]) -> Result<Package, String> {
    let (name, version, packing) = parse_package_path(path)
        .ok_or_else(|| format!("{path} is not <name>/<version>/<name>-<version>.zip or .tar.gz"))?;
    if !valid_name(name) {
        return Err(format!(
            "skill name {name:?} must be lowercase letters, digits and hyphens"
        ));
    }
    if !valid_version(version) {
        return Err(format!(
            "version {version:?} is not a semantic version such as 1.0.0"
        ));
    }
    if Packing::sniff(data) != Some(packing) {
        return Err(format!("{path} is not a {} file", packing.ext()));
    }
    let pkg = read_package(data)?;
    if pkg.name != name {
        return Err(format!("{SKILL_MD} names {:?}, not {name:?}", pkg.name));
    }
    if let Some(v) = pkg.version.as_deref().filter(|v| *v != version) {
        return Err(format!("{SKILL_MD} says version {v:?}, not {version:?}"));
    }
    Ok(pkg)
}

pub struct Skill {
    rules: RuleSet,
}

impl Skill {
    pub fn new(rules: RuleSet) -> Self {
        Self { rules }
    }
}

impl Format for Skill {
    fn name(&self) -> &str {
        &self.rules.name
    }

    fn rules(&self) -> &RuleSet {
        &self.rules
    }

    fn proxyable(&self) -> bool {
        false
    }

    fn parse_coordinates(&self, path: &str) -> Option<Coordinates> {
        let (name, version, _) = parse_package_path(path)?;
        Some(Coordinates {
            namespace: String::new(),
            name: name.into(),
            version: version.into(),
        })
    }

    fn version_order(&self) -> Option<fn(&str, &str) -> std::cmp::Ordering> {
        Some(crate::cargo::cmp_versions)
    }

    fn describes(&self, path: &str) -> bool {
        parse_package_path(path).is_some()
    }

    fn index_file(&self, path: &str, data: Option<&[u8]>) -> Option<project::Indexed> {
        let (name, version, _) = parse_package_path(path)?;
        let info = data
            .and_then(|d| read_package(d).ok())
            .map(|p| project::ProjectInfo {
                description: project::clip(p.description, 1000),
                license: p.license,
                homepage: String::new(),
            });
        Some(project::Indexed {
            key: name.into(),
            scope: String::new(),
            name: name.into(),
            version: Some(version.into()),
            info,
        })
    }

    fn validates(&self, path: &str) -> bool {
        parse_package_path(path).is_some()
    }

    fn validate_upload(&self, path: &str, data: &[u8]) -> Result<(), String> {
        check(path, data).map(drop)
    }

    fn exclusive_with(&self, path: &str) -> Vec<String> {
        parse_package_path(path)
            .map(|(n, v, p)| vec![package_path(n, v, p.other())])
            .unwrap_or_default()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write;

    use super::*;

    pub fn skill_md(name: &str, version: Option<&str>) -> String {
        let v = version
            .map(|v| format!("version: {v}\n"))
            .unwrap_or_default();
        format!("---\nname: {name}\ndescription: Does {name} things.\n{v}---\n\n# {name}\n\nUse it well.\n")
    }

    pub fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        let mut z = zip::ZipWriter::new(&mut out);
        for (p, body) in files {
            z.start_file(*p, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(body.as_bytes()).unwrap();
        }
        z.finish().unwrap();
        out.into_inner()
    }

    pub fn tar_gz_of(files: &[(&str, &str)]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut t = tar::Builder::new(gz);
        for (p, body) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            t.append_data(&mut h, p, body.as_bytes()).unwrap();
        }
        t.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn paths() {
        assert_eq!(
            parse_package_path("pdf/1.0.0/pdf-1.0.0.zip"),
            Some(("pdf", "1.0.0", Packing::Zip))
        );
        assert_eq!(
            parse_package_path("pdf/1.0.0/pdf-1.0.0.tar.gz"),
            Some(("pdf", "1.0.0", Packing::TarGz))
        );
        assert_eq!(parse_package_path("pdf/1.0.0/other-1.0.0.zip"), None);
        assert_eq!(parse_package_path("pdf/1.0.0/pdf-1.0.1.zip"), None);
        assert_eq!(parse_package_path("pdf/1.0.0/pdf-1.0.0.tgz"), None);
        assert_eq!(
            package_path("pdf", "2.0.0", Packing::TarGz),
            "pdf/2.0.0/pdf-2.0.0.tar.gz"
        );
    }

    #[test]
    fn names_and_versions() {
        for ok in ["pdf", "pdf-tools", "a1-b2"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "",
            "PDF",
            "pdf_tools",
            "-pdf",
            "pdf-",
            "a--b",
            &"a".repeat(65),
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
        for ok in [
            "1.0.0",
            "0.1.0",
            "2.0.0-beta.1",
            "1.0.0+build.5",
            "1.0.0-rc-1",
        ] {
            assert!(valid_version(ok), "{ok}");
        }
        for bad in [
            "1.0",
            "1",
            "v1.0.0",
            "01.0.0",
            "1.0.0-",
            "1.0.0-a..b",
            "latest",
        ] {
            assert!(!valid_version(bad), "{bad}");
        }
    }

    #[test]
    fn reads_zip_and_tar_gz() {
        let md = skill_md("pdf", Some("1.2.0"));
        let files = [
            ("pdf/SKILL.md", md.as_str()),
            ("pdf/scripts/run.py", "print(1)\n"),
        ];
        for data in [zip_of(&files), tar_gz_of(&files)] {
            let p = read_package(&data).unwrap();
            assert_eq!(p.name, "pdf");
            assert_eq!(p.description, "Does pdf things.");
            assert_eq!(p.version.as_deref(), Some("1.2.0"));
            assert!(p.instructions.starts_with("# pdf"));
            let paths: Vec<&str> = p.files.iter().map(|f| f.path.as_str()).collect();
            assert_eq!(paths, ["SKILL.md", "scripts/run.py"]);
            assert_eq!(p.file("scripts/run.py"), Some(&b"print(1)\n"[..]));
            assert_eq!(p.root, "pdf");
            assert!(p.needs_local());
        }
        // At the root, with macOS leftovers that do not count.
        let data = zip_of(&[
            ("SKILL.md", md.as_str()),
            ("__MACOSX/._SKILL.md", "x"),
            ("._SKILL.md", "x"),
            (".DS_Store", "x"),
        ]);
        let top = read_package(&data).unwrap();
        assert_eq!(top.files.len(), 1);
        assert_eq!(top.root, "");
        assert!(!top.needs_local());
        // metadata.version
        let md = "---\nname: pdf\ndescription: d\nmetadata:\n  version: \"3.0.0\"\n---\nbody\n";
        assert_eq!(
            read_package(&zip_of(&[("SKILL.md", md)]))
                .unwrap()
                .version
                .as_deref(),
            Some("3.0.0")
        );
    }

    #[test]
    fn rejects_bad_packages() {
        let md = skill_md("pdf", None);
        let cases: Vec<(Vec<u8>, &str)> = vec![
            (zip_of(&[("README.md", "x")]), "no SKILL.md"),
            (
                zip_of(&[("a/SKILL.md", md.as_str()), ("b/x", "x")]),
                "no SKILL.md",
            ),
            (zip_of(&[("../SKILL.md", md.as_str())]), "unsafe path"),
            (zip_of(&[("SKILL.md", "# no front matter")]), "front matter"),
            (
                zip_of(&[("SKILL.md", "---\nname: Pdf\ndescription: d\n---\n")]),
                "lowercase",
            ),
            (
                zip_of(&[("SKILL.md", "---\nname: pdf\n---\n")]),
                "no description",
            ),
            (b"plain".to_vec(), "not a zip"),
        ];
        for (data, want) in cases {
            let e = read_package(&data).unwrap_err();
            assert!(e.contains(want), "{e} / {want}");
        }
    }

    #[test]
    fn checks_upload_against_path() {
        let f = Skill::new(RuleSet::parse(include_str!("../../../formats/skill.yaml")).unwrap());
        let ok = zip_of(&[("SKILL.md", &skill_md("pdf", Some("1.0.0")))]);
        assert!(f.validate_upload("pdf/1.0.0/pdf-1.0.0.zip", &ok).is_ok());
        let e = f
            .validate_upload("pdf/1.0.1/pdf-1.0.1.zip", &ok)
            .unwrap_err();
        assert!(e.contains("says version"), "{e}");
        let e = f
            .validate_upload("pdf/1.0.0/pdf-1.0.0.tar.gz", &ok)
            .unwrap_err();
        assert!(e.contains("not a tar.gz"), "{e}");
        let e = f
            .validate_upload("doc/1.0.0/doc-1.0.0.zip", &ok)
            .unwrap_err();
        assert!(e.contains("names"), "{e}");
        let unversioned = zip_of(&[("SKILL.md", &skill_md("pdf", None))]);
        let e = f
            .validate_upload("pdf/1.0/pdf-1.0.zip", &unversioned)
            .unwrap_err();
        assert!(e.contains("semantic version"), "{e}");
        assert_eq!(
            f.exclusive_with("pdf/1.0.0/pdf-1.0.0.zip"),
            ["pdf/1.0.0/pdf-1.0.0.tar.gz"]
        );
    }

    #[test]
    fn latest_is_highest_stable() {
        let f = Skill::new(RuleSet::parse(include_str!("../../../formats/skill.yaml")).unwrap());
        let vs: Vec<String> = ["0.9.0", "1.0.0", "1.1.0-beta.1"].map(String::from).into();
        assert_eq!(project::latest(&vs, f.version_order()), Some("1.0.0"));
        let pre: Vec<String> = ["1.0.0-alpha.1", "1.0.0-beta.1"].map(String::from).into();
        assert_eq!(
            project::latest(&pre, f.version_order()),
            Some("1.0.0-beta.1")
        );
    }

    #[test]
    fn indexes_description() {
        let f = Skill::new(RuleSet::parse(include_str!("../../../formats/skill.yaml")).unwrap());
        let data = zip_of(&[("SKILL.md", &skill_md("pdf", None))]);
        let i = f
            .index_file("pdf/1.0.0/pdf-1.0.0.zip", Some(&data))
            .unwrap();
        assert_eq!(
            (i.key.as_str(), i.version.as_deref()),
            ("pdf", Some("1.0.0"))
        );
        assert_eq!(i.info.unwrap().description, "Does pdf things.");
    }
}
