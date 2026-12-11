//! Distribution files: project names, file names and the core metadata
//! (`METADATA` in a wheel, `PKG-INFO` in a source distribution).

use std::io::Read;
use std::path::Path;

use super::pep440;

/// Largest metadata file read from a distribution.
pub const MAX_METADATA: u64 = 4 << 20;

/// A project name as PEP 503 compares it: lowercase, runs of `-`, `_`, `.` as one `-`.
pub fn normalize(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut sep = false;
    for c in name.trim().chars() {
        if matches!(c, '-' | '_' | '.') {
            sep = true;
        } else {
            if sep && !out.is_empty() {
                out.push('-');
            }
            sep = false;
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

/// A project name PyPI accepts: ASCII letters and digits, with `.`, `_`, `-` inside.
pub fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 200
        && b[0].is_ascii_alphanumeric()
        && b[b.len() - 1].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Wheel,
    SdistTarGz,
    SdistZip,
}

/// What a distribution's file name says: the project and version, and its kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileName {
    pub name: String,
    pub version: String,
    pub kind: Kind,
}

/// Reads `name-version(-build)?-py-abi-platform.whl`, `name-version.tar.gz`
/// or `name-version.zip`. The version must be valid PEP 440.
pub fn parse_filename(file: &str) -> Option<FileName> {
    if file.contains('/') || file.contains('\\') {
        return None;
    }
    let (name, version, kind) = if let Some(stem) = file.strip_suffix(".whl") {
        let parts: Vec<&str> = stem.split('-').collect();
        if parts.len() != 5 && parts.len() != 6 {
            return None;
        }
        (parts[0], parts[1], Kind::Wheel)
    } else if let Some(stem) = file.strip_suffix(".tar.gz") {
        let (n, v) = stem.rsplit_once('-')?;
        (n, v, Kind::SdistTarGz)
    } else if let Some(stem) = file.strip_suffix(".zip") {
        let (n, v) = stem.rsplit_once('-')?;
        (n, v, Kind::SdistZip)
    } else {
        return None;
    };
    (valid_name(name) && pep440::valid(version)).then(|| FileName {
        name: name.to_string(),
        version: version.to_string(),
        kind,
    })
}

/// The fields of the core metadata the repository uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Metadata {
    pub name: String,
    pub version: String,
    pub summary: String,
    pub license: String,
    pub home_page: String,
    pub requires_python: String,
}

/// Parses core metadata (email-style headers; the body is the long description).
pub fn parse_metadata(data: &[u8]) -> Metadata {
    let text = String::from_utf8_lossy(data);
    let mut fields: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        if line.starts_with([' ', '\t']) {
            if let Some((_, v)) = fields.last_mut() {
                v.push('\n');
                v.push_str(line.trim());
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            fields.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let get = |k: &str| {
        fields
            .iter()
            .find(|(f, _)| f == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let home = {
        let h = get("home-page");
        if h.is_empty() {
            fields
                .iter()
                .filter(|(k, _)| k == "project-url")
                .find_map(|(_, v)| {
                    let (label, url) = v.split_once(',')?;
                    let l = label.trim().to_ascii_lowercase();
                    matches!(l.as_str(), "homepage" | "home" | "source" | "repository")
                        .then(|| url.trim().to_string())
                })
                .unwrap_or_default()
        } else {
            h
        }
    };
    let license = {
        let l = get("license-expression");
        if l.is_empty() {
            // Some projects put the whole licence text here; keep its first line.
            get("license")
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        } else {
            l
        }
    };
    Metadata {
        name: get("name"),
        version: get("version"),
        summary: get("summary"),
        license,
        home_page: home,
        requires_python: get("requires-python"),
    }
}

/// The core metadata file of a distribution on disk: a wheel's
/// `<name>.dist-info/METADATA`, an sdist's `<top>/PKG-INFO`.
/// `Ok(Err)` says why there is none.
pub fn read_metadata(file: &Path, kind: Kind) -> std::io::Result<Result<Vec<u8>, String>> {
    let f = std::fs::File::open(file)?;
    match kind {
        Kind::Wheel | Kind::SdistZip => {
            let Ok(mut z) = zip::ZipArchive::new(f) else {
                return Ok(Err("not a zip archive".into()));
            };
            let wanted = |n: &str| match kind {
                Kind::Wheel => n
                    .strip_suffix("/METADATA")
                    .is_some_and(|d| d.ends_with(".dist-info") && !d.contains('/')),
                _ => n
                    .strip_suffix("/PKG-INFO")
                    .is_some_and(|d| !d.is_empty() && !d.contains('/')),
            };
            let mut found = None;
            for i in 0..z.len() {
                let Ok(e) = z.by_index_raw(i) else {
                    return Ok(Err("not a zip archive".into()));
                };
                if e.name().is_ok_and(|n| wanted(&n)) {
                    found = Some(i);
                    break;
                }
            }
            let Some(i) = found else {
                return Ok(Err(match kind {
                    Kind::Wheel => "the wheel has no .dist-info/METADATA".into(),
                    _ => "the source distribution has no PKG-INFO".into(),
                }));
            };
            let Ok(entry) = z.by_index(i) else {
                return Ok(Err("cannot read the metadata file".into()));
            };
            let mut out = Vec::new();
            entry.take(MAX_METADATA + 1).read_to_end(&mut out)?;
            Ok(bounded(out))
        }
        Kind::SdistTarGz => {
            let mut a = tar::Archive::new(flate2::read::GzDecoder::new(f));
            let Ok(entries) = a.entries() else {
                return Ok(Err("not a tar.gz archive".into()));
            };
            for e in entries {
                let Ok(e) = e else {
                    return Ok(Err("not a tar.gz archive".into()));
                };
                let path = e
                    .path()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let is_pkg_info = path
                    .trim_start_matches("./")
                    .strip_suffix("/PKG-INFO")
                    .is_some_and(|d| !d.is_empty() && !d.contains('/'));
                if is_pkg_info {
                    let mut out = Vec::new();
                    e.take(MAX_METADATA + 1).read_to_end(&mut out)?;
                    return Ok(bounded(out));
                }
            }
            Ok(Err("the source distribution has no PKG-INFO".into()))
        }
    }
}

fn bounded(out: Vec<u8>) -> Result<Vec<u8>, String> {
    if out.len() as u64 > MAX_METADATA {
        Err(format!("the metadata is larger than {MAX_METADATA} bytes"))
    } else {
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(normalize("Friendly-Bard"), "friendly-bard");
        assert_eq!(normalize("FRIENDLY._.bard"), "friendly-bard");
        assert_eq!(normalize("zope.interface"), "zope-interface");
        assert!(valid_name("zope.interface"));
        assert!(!valid_name("-x"));
        assert!(!valid_name("a b"));
    }

    #[test]
    fn file_names() {
        let w = parse_filename("requests-2.31.0-py3-none-any.whl").unwrap();
        assert_eq!(
            (w.name.as_str(), w.version.as_str(), w.kind),
            ("requests", "2.31.0", Kind::Wheel)
        );
        let w = parse_filename("numpy-1.26.4-1-cp312-cp312-manylinux_2_17_x86_64.whl").unwrap();
        assert_eq!(w.version, "1.26.4");
        let s = parse_filename("zope.interface-6.1.tar.gz").unwrap();
        assert_eq!(
            (s.name.as_str(), s.version.as_str(), s.kind),
            ("zope.interface", "6.1", Kind::SdistTarGz)
        );
        assert_eq!(parse_filename("my-pkg-1.0.zip").unwrap().name, "my-pkg");
        assert!(parse_filename("requests-2.31.0.exe").is_none());
        assert!(parse_filename("requests-latest.tar.gz").is_none());
        assert!(parse_filename("../x-1.0.tar.gz").is_none());
    }

    #[test]
    fn metadata() {
        let m = parse_metadata(
            b"Metadata-Version: 2.3\nName: Demo_Pkg\nVersion: 1.0\nSummary: A demo\nLicense-Expression: MIT\nProject-URL: Homepage, https://example.com\nRequires-Python: >=3.9\n\nLong text\nName: not this\n",
        );
        assert_eq!(m.name, "Demo_Pkg");
        assert_eq!(m.version, "1.0");
        assert_eq!(m.summary, "A demo");
        assert_eq!(m.license, "MIT");
        assert_eq!(m.home_page, "https://example.com");
        assert_eq!(m.requires_python, ">=3.9");
    }
}
