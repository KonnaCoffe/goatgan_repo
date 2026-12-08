//! Reads a package tarball (as `npm pack` makes it) and wraps it in the
//! document a registry takes on `PUT /<package>`.

use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;

use base64::engine::general_purpose::STANDARD;
use serde_json::{json, Map, Value};

use super::{semver, valid_package};

/// Largest `package.json` that is read.
const MAX_MANIFEST: u64 = 1 << 20;
/// Entries looked at before giving up on finding `package.json`.
const MAX_ENTRIES: usize = 10_000;

#[derive(Debug, Clone)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    json: Map<String, Value>,
}

/// The manifest, when the file is a package tarball: gzipped tar whose entries
/// sit under `package/` with a `package.json` naming a package and a version.
pub fn manifest(path: &Path) -> Option<Manifest> {
    let gz = flate2::read::GzDecoder::new(BufReader::new(File::open(path).ok()?));
    let mut archive = tar::Archive::new(gz);
    for entry in archive.entries().ok()?.take(MAX_ENTRIES) {
        let entry = entry.ok()?;
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let name = name.strip_prefix("./").unwrap_or(&name);
        if !name.starts_with("package/") {
            return None;
        }
        if name == "package/package.json" {
            let mut data = Vec::new();
            entry.take(MAX_MANIFEST).read_to_end(&mut data).ok()?;
            let json: Map<String, Value> = serde_json::from_slice(&data).ok()?;
            let name = json.get("name")?.as_str()?.to_string();
            let version = json.get("version")?.as_str()?.to_string();
            return (valid_package(&name) && semver::valid(&version)).then_some(Manifest {
                name,
                version,
                json,
            });
        }
    }
    None
}

/// Writes the publish document for the tarball, without holding it in memory.
/// `latest` also points that dist-tag at this version.
pub fn publish_document(
    m: &Manifest,
    tarball: &Path,
    latest: bool,
    out: &mut dyn Write,
) -> io::Result<()> {
    let tags = if latest {
        json!({ "latest": m.version })
    } else {
        json!({})
    };
    let head = serde_json::to_vec(&json!({
        "name": m.name,
        "versions": { (m.version.as_str()): m.json },
        "dist-tags": tags,
        "description": m.json.get("description").cloned().unwrap_or_default(),
    }))?;
    out.write_all(&head[..head.len() - 1])?;
    let file = serde_json::to_string(&format!("{}-{}.tgz", m.name, m.version))?;
    write!(out, ",\"_attachments\":{{{file}:{{\"data\":\"")?;
    let mut encoder = base64::write::EncoderWriter::new(&mut *out, &STANDARD);
    io::copy(&mut File::open(tarball)?, &mut encoder)?;
    encoder.finish()?;
    drop(encoder);
    out.write_all(b"\"}}}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tgz(entries: &[(&str, &str)]) -> tempfile::NamedTempFile {
        let f = tempfile::NamedTempFile::new().unwrap();
        let gz = flate2::write::GzEncoder::new(f.reopen().unwrap(), Default::default());
        let mut b = tar::Builder::new(gz);
        for (name, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            b.append_data(&mut h, name, data.as_bytes()).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap();
        f
    }

    #[test]
    fn reads_a_package_and_wraps_it_for_publishing() {
        let f = tgz(&[(
            "package/package.json",
            r#"{"name":"@s/p","version":"1.2.0"}"#,
        )]);
        let m = manifest(f.path()).unwrap();
        assert_eq!((m.name.as_str(), m.version.as_str()), ("@s/p", "1.2.0"));
        let mut out = Vec::new();
        publish_document(&m, f.path(), true, &mut out).unwrap();
        let doc: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(doc["dist-tags"]["latest"], "1.2.0");
        let data = doc["_attachments"]["@s/p-1.2.0.tgz"]["data"]
            .as_str()
            .unwrap();
        let bytes = base64::Engine::decode(&STANDARD, data).unwrap();
        assert_eq!(bytes, std::fs::read(f.path()).unwrap());
    }

    #[test]
    fn a_repository_tree_is_not_a_package() {
        let f = tgz(&[("com/acme/x/1.0/x-1.0.pom", "<project/>")]);
        assert!(manifest(f.path()).is_none());
    }
}
