//! The `.nuspec` manifest inside a `.nupkg`.

use std::io::Read;
use std::path::Path;

use serde::Deserialize;
use serde_json::{json, Value};

const MAX_NUSPEC: u64 = 2 << 20;

#[derive(Debug, Default, Deserialize)]
pub struct Nuspec {
    #[serde(default)]
    pub metadata: Metadata,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Metadata {
    pub id: String,
    pub version: String,
    pub authors: String,
    pub description: String,
    pub summary: String,
    pub tags: String,
    pub project_url: String,
    /// `<license type="expression">MIT</license>`; older packages only have `licenseUrl`.
    pub license: License,
    pub license_url: String,
    pub dependencies: Dependencies,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct License {
    #[serde(rename = "$text")]
    pub text: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Dependencies {
    pub group: Vec<Group>,
    pub dependency: Vec<Dependency>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Group {
    #[serde(rename = "@targetFramework")]
    pub target_framework: String,
    pub dependency: Vec<Dependency>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Dependency {
    #[serde(rename = "@id")]
    pub id: String,
    #[serde(rename = "@version")]
    pub version: String,
}

pub fn parse(raw: &[u8]) -> Result<Nuspec, String> {
    let text = std::str::from_utf8(raw).map_err(|_| "invalid .nuspec: not UTF-8".to_string())?;
    let text = text.trim_start_matches('\u{feff}');
    quick_xml::de::from_str(text).map_err(|e| format!("invalid .nuspec: {e}"))
}

impl Nuspec {
    /// Dependencies in the registration JSON shape.
    pub fn dependency_groups(&self) -> Value {
        let conv = |ds: &[Dependency]| -> Vec<Value> {
            ds.iter()
                .map(|d| json!({ "id": d.id, "range": d.version }))
                .collect()
        };
        let deps = &self.metadata.dependencies;
        let mut groups: Vec<Value> = deps
            .group
            .iter()
            .map(|g| json!({ "targetFramework": g.target_framework, "dependencies": conv(&g.dependency) }))
            .collect();
        if !deps.dependency.is_empty() {
            groups.push(json!({ "dependencies": conv(&deps.dependency) }));
        }
        Value::Array(groups)
    }
}

/// Extracts and parses the root-level `.nuspec` of a `.nupkg`, reading only
/// the zip directory and that one entry.
pub fn read_from_nupkg(file: &Path) -> Result<(Vec<u8>, Nuspec), String> {
    let f = std::fs::File::open(file).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(f).map_err(|e| format!("not a valid .nupkg (zip): {e}"))?;
    let index = zip
        .file_names()
        .position(|n| {
            n.is_ok_and(|n| !n.contains('/') && n.to_ascii_lowercase().ends_with(".nuspec"))
        })
        .ok_or_else(|| "package has no .nuspec at its root".to_string())?;
    let entry = zip
        .by_index(index)
        .map_err(|e| format!("not a valid .nupkg (zip): {e}"))?;
    let mut raw = Vec::new();
    entry
        .take(MAX_NUSPEC + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("reading .nuspec: {e}"))?;
    if raw.len() as u64 > MAX_NUSPEC {
        return Err(".nuspec is too large".into());
    }
    let spec = parse(&raw)?;
    Ok((raw, spec))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    pub fn make_nupkg(files: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut zw = zip::ZipWriter::new(&mut buf);
        for (n, c) in files {
            zw.start_file(*n, zip::write::SimpleFileOptions::default())
                .unwrap();
            zw.write_all(c.as_bytes()).unwrap();
        }
        zw.finish().unwrap();
        buf.into_inner()
    }

    pub const SPEC: &str = r#"<?xml version="1.0"?><package xmlns="http://schemas.microsoft.com/packaging/2013/05/nuspec.xsd"><metadata minClientVersion="2.12"><id>Acme.Lib</id><version>1.2.0</version><authors>me</authors><description>d &amp; e</description><tags>a b</tags>
<dependencies><group targetFramework="net8.0"><dependency id="Dep.A" version="[1.0,)"/><dependency id="Dep.B" version="2.0" exclude="Build"/></group><group targetFramework="netstandard2.0"/></dependencies></metadata></package>"#;

    #[test]
    fn reads_root_nuspec() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.nupkg");
        std::fs::write(
            &p,
            make_nupkg(&[("Acme.Lib.nuspec", SPEC), ("lib/net8.0/a.dll", "MZ")]),
        )
        .unwrap();
        let (raw, s) = read_from_nupkg(&p).unwrap();
        assert_eq!(raw, SPEC.as_bytes());
        assert_eq!(s.metadata.id, "Acme.Lib");
        assert_eq!(s.metadata.description, "d & e");
        let deps = s.dependency_groups().to_string();
        assert!(deps.contains(r#""targetFramework":"net8.0""#), "{deps}");
        assert!(deps.contains(r#""id":"Dep.B","range":"2.0""#), "{deps}");
        assert!(
            deps.contains(r#"{"dependencies":[],"targetFramework":"netstandard2.0"}"#),
            "{deps}"
        );

        std::fs::write(&p, "not a zip").unwrap();
        assert!(read_from_nupkg(&p).is_err());
        std::fs::write(&p, make_nupkg(&[("sub/x.nuspec", SPEC)])).unwrap();
        assert!(read_from_nupkg(&p)
            .unwrap_err()
            .contains("no .nuspec at its root"));
    }

    #[test]
    fn flat_dependencies() {
        let s = parse(br#"<package><metadata><id>x</id><version>1.0</version><dependencies><dependency id="A" version="1.0"/></dependencies></metadata></package>"#).unwrap();
        assert_eq!(
            s.dependency_groups().to_string(),
            r#"[{"dependencies":[{"id":"A","range":"1.0"}]}]"#
        );
    }
}
