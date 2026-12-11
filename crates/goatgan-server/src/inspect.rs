//! Tells what an uploaded file is, so the console can offer how to register it.
//!
//! Blocking I/O; callers run it on a blocking thread.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use goatgan_formats::npm::tarball;

use crate::importer::{self, Kind, Source};

const SAMPLE: usize = 5;

#[derive(Debug, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum Detected {
    Npm {
        name: String,
        version: String,
    },
    /// A jar, war, aar or pom. Coordinates are empty when the file has none.
    Maven {
        group_id: String,
        artifact_id: String,
        version: String,
    },
    /// A zip or tar.gz holding a skill folder (`SKILL.md`). `version` is empty
    /// when `SKILL.md` names none; `error` says why it cannot be stored.
    Skill {
        name: String,
        version: String,
        description: String,
        error: Option<String>,
    },
    /// A Python wheel or source distribution, named as one. `error` says why
    /// it cannot be stored (its metadata is missing or does not match the name).
    Pypi {
        name: String,
        version: String,
        summary: String,
        error: Option<String>,
    },
    /// A Go module zip: every file below `<module>@<version>/`. `error` says
    /// why it cannot be stored.
    Go {
        module: String,
        version: String,
        error: Option<String>,
    },
    /// A Helm chart archive (`<chart>/Chart.yaml` in a tar.gz). `error` says
    /// why it cannot be stored.
    Helm {
        name: String,
        version: String,
        description: String,
        error: Option<String>,
    },
    /// An MCP server description (`server.json`). `error` says why it cannot
    /// be stored.
    Mcp {
        name: String,
        version: String,
        description: String,
        error: Option<String>,
    },
    /// A zip or tar.gz holding a repository tree.
    Archive {
        files: u64,
        sample: Vec<String>,
    },
    File,
}

pub fn inspect(path: &Path, name: &str, kind: Option<Kind>) -> Detected {
    let lower = name.to_ascii_lowercase();
    let ends = |exts: &[&str]| exts.iter().any(|e| lower.ends_with(e));
    if let Some(d) = pypi(path, name) {
        return d;
    }
    if kind.is_none() && lower.ends_with(".json") {
        if let Some(d) = mcp_server(path) {
            return d;
        }
    }
    if kind == Some(Kind::Zip) {
        if let Some(d) = go_module(path) {
            return d;
        }
    }
    if kind == Some(Kind::TarGz) {
        if let Some(d) = helm_chart(path) {
            return d;
        }
        if let Some(m) = tarball::manifest(path) {
            return Detected::Npm {
                name: m.name,
                version: m.version,
            };
        }
    }
    if kind.is_some() && !ends(&[".jar", ".war", ".aar"]) {
        if let Some(d) = skill(path) {
            return d;
        }
    }
    if ends(&[".jar", ".war", ".aar", ".pom"]) {
        let (group_id, artifact_id, version) = pom_properties(path).unwrap_or_default();
        return Detected::Maven {
            group_id,
            artifact_id,
            version,
        };
    }
    match kind {
        Some(kind) if ends(&[".zip", ".tar.gz", ".tgz"]) => archive(path, kind),
        _ => Detected::File,
    }
}

fn archive(path: &Path, kind: Kind) -> Detected {
    let mut sample = Vec::new();
    let mut files = 0;
    let read = importer::run(
        &Source::Archive(path.to_path_buf(), kind),
        0,
        &mut |p, _| {
            if sample.len() < SAMPLE {
                sample.push(p.to_string());
            }
            files += 1;
            importer::Stored::Skipped
        },
        &mut |_| true,
    );
    match read {
        Ok(_) => Detected::Archive { files, sample },
        Err(_) => Detected::File,
    }
}

/// An MCP `server.json`, or `None` when the JSON file is something else.
fn mcp_server(path: &Path) -> Option<Detected> {
    use goatgan_formats::mcp_registry as mcp;
    let data = std::fs::read(path).ok().filter(|d| d.len() <= 1 << 20)?;
    let v: serde_json::Value = serde_json::from_slice(&data).ok()?;
    if !mcp::looks_like_server(&v) {
        return None;
    }
    let s = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string()
    };
    Some(Detected::Mcp {
        name: s("name"),
        version: s("version"),
        description: s("description"),
        error: mcp::parse(&data).err(),
    })
}

/// A Helm chart, or `None` when the archive has no `<chart>/Chart.yaml`.
fn helm_chart(path: &Path) -> Option<Detected> {
    let f = File::open(path).ok()?;
    Some(
        match goatgan_formats::helm::read_chart(BufReader::new(f))? {
            Ok(c) => Detected::Helm {
                description: c.description().to_string(),
                name: c.name,
                version: c.version,
                error: None,
            },
            Err(e) => Detected::Helm {
                name: String::new(),
                version: String::new(),
                description: String::new(),
                error: Some(e),
            },
        },
    )
}

/// A Go module zip, or `None` when the zip is not laid out as one.
fn go_module(path: &Path) -> Option<Detected> {
    use goatgan_formats::go;
    Some(match go::read_zip(path)? {
        Ok(z) => {
            let declared = z
                .go_mod
                .as_deref()
                .map(|g| go::module_directive(&String::from_utf8_lossy(g)));
            let error = match declared {
                Some(Some(m)) if m != z.module => {
                    Some(format!("go.mod declares module {m}, not {}", z.module))
                }
                Some(None) => Some("go.mod has no module directive".to_string()),
                _ => go::check_major(&z.module, &z.version, z.go_mod.is_some()).err(),
            };
            Detected::Go {
                module: z.module,
                version: z.version,
                error,
            }
        }
        Err(e) => {
            let (module, version) = path_hint(path).unwrap_or_default();
            Detected::Go {
                module,
                version,
                error: Some(e),
            }
        }
    })
}

/// The module and version a module zip's first entry names.
fn path_hint(path: &Path) -> Option<(String, String)> {
    let f = File::open(path).ok()?;
    let mut z = zip::ZipArchive::new(BufReader::new(f)).ok()?;
    let first = z.by_index_raw(0).ok()?.name().ok()?.to_string();
    let (m, rest) = first.split_once('@')?;
    Some((m.to_string(), rest.split('/').next()?.to_string()))
}

/// A Python distribution, or `None` when the file is not named as one, or is
/// an archive named like an sdist without `PKG-INFO` (a plain archive).
fn pypi(path: &Path, name: &str) -> Option<Detected> {
    use goatgan_formats::pypi;
    let f = pypi::parse_filename(name)?;
    let meta = match pypi::read_metadata(path, f.kind).ok()? {
        Ok(m) => pypi::parse_metadata(&m),
        Err(_) if f.kind != pypi::Kind::Wheel => return None,
        Err(e) => {
            return Some(Detected::Pypi {
                name: f.name,
                version: f.version,
                summary: String::new(),
                error: Some(e),
            })
        }
    };
    let matches = pypi::normalize(&meta.name) == pypi::normalize(&f.name)
        && pypi::pep440::compare(&meta.version, &f.version).is_eq();
    Some(Detected::Pypi {
        error: (!matches).then(|| {
            format!(
                "the file name says {} {} but its metadata {} {}",
                f.name, f.version, meta.name, meta.version
            )
        }),
        name: meta.name,
        version: meta.version,
        summary: meta.summary,
    })
}

/// A skill package, or `None` when the archive has no `SKILL.md` (or is too
/// large to be one).
fn skill(path: &Path) -> Option<Detected> {
    use goatgan_formats::skill;
    if std::fs::metadata(path).ok()?.len() > skill::MAX_PACKAGE {
        return None;
    }
    Some(match skill::read_package_file(path) {
        Ok(p) => Detected::Skill {
            name: p.name,
            version: p.version.unwrap_or_default(),
            description: p.description,
            error: None,
        },
        Err(e) if e == skill::no_skill_md() || e.starts_with("not a ") => return None,
        Err(e) => Detected::Skill {
            name: String::new(),
            version: String::new(),
            description: String::new(),
            error: Some(e),
        },
    })
}

/// Coordinates from a jar's only `META-INF/maven/*/*/pom.properties` (a jar
/// that bundles its dependencies has several and says nothing about itself).
fn pom_properties(path: &Path) -> Option<(String, String, String)> {
    let mut zip = zip::ZipArchive::new(BufReader::new(File::open(path).ok()?)).ok()?;
    let mut found = None;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).ok()?;
        let name = entry.name().ok()?;
        if name.starts_with("META-INF/maven/") && name.ends_with("/pom.properties") {
            if found.is_some() {
                return None;
            }
            drop(name);
            let mut text = String::new();
            entry.take(64 << 10).read_to_string(&mut text).ok()?;
            found = Some(text);
        }
    }
    let text = found?;
    let get = |key: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='))
            .map(|v| v.trim().to_string())
    };
    Some((get("groupId")?, get("artifactId")?, get("version")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_of(entries: &[(&str, &str)]) -> tempfile::NamedTempFile {
        let f = tempfile::NamedTempFile::new().unwrap();
        let mut z = zip::ZipWriter::new(f.reopen().unwrap());
        for (name, data) in entries {
            z.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(data.as_bytes()).unwrap();
        }
        z.finish().unwrap();
        f
    }

    #[test]
    fn tells_jars_trees_and_files_apart() {
        let jar = zip_of(&[(
            "META-INF/maven/com.acme/x/pom.properties",
            "#c\ngroupId=com.acme\nartifactId=x\nversion=1.0\n",
        )]);
        assert_eq!(
            inspect(jar.path(), "x-1.0.jar", Some(Kind::Zip)),
            Detected::Maven {
                group_id: "com.acme".into(),
                artifact_id: "x".into(),
                version: "1.0".into()
            }
        );
        let tree = zip_of(&[("com/acme/x/1.0/x-1.0.pom", "<project/>")]);
        assert_eq!(
            inspect(tree.path(), "tree.zip", Some(Kind::Zip)),
            Detected::Archive {
                files: 1,
                sample: vec!["com/acme/x/1.0/x-1.0.pom".into()]
            }
        );
        assert_eq!(inspect(tree.path(), "tool.bin", None), Detected::File);
    }
}
