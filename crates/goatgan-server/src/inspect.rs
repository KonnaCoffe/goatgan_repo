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
    if kind == Some(Kind::TarGz) {
        if let Some(m) = tarball::manifest(path) {
            return Detected::Npm {
                name: m.name,
                version: m.version,
            };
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
