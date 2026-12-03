//! Which project and version each format files a stored path under, and
//! what its descriptors say (`Format::index_file`).

use std::io::Write;

use goatgan_formats::project::{Indexed, ProjectInfo};
use goatgan_formats::{build, Format, BUILTIN_RULES};
use goatgan_rules::RuleSet;

fn format(name: &str) -> std::sync::Arc<dyn Format> {
    BUILTIN_RULES
        .iter()
        .map(|y| RuleSet::parse(y).unwrap())
        .find(|r| r.name == name)
        .map(build)
        .unwrap()
}

fn indexed(key: &str, scope: &str, name: &str, version: Option<&str>) -> Indexed {
    Indexed {
        key: key.into(),
        scope: scope.into(),
        name: name.into(),
        version: version.map(String::from),
        info: None,
    }
}

fn info(description: &str, license: &str, homepage: &str) -> Option<ProjectInfo> {
    Some(ProjectInfo {
        description: description.into(),
        license: license.into(),
        homepage: homepage.into(),
    })
}

#[test]
fn maven() {
    let f = format("maven2");
    let jar = "com/acme/lib/1.2/lib-1.2.jar";
    assert_eq!(
        f.index_file(jar, None),
        Some(indexed("com.acme:lib", "com.acme", "lib", Some("1.2")))
    );
    assert!(!f.describes(jar));
    assert!(f
        .index_file("com/acme/lib/maven-metadata.xml", None)
        .is_none());

    let pom = "com/acme/lib/1.2/lib-1.2.pom";
    assert!(f.describes(pom));
    let doc = br#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <parent><groupId>com.acme</groupId><description>not this</description></parent>
  <artifactId>lib</artifactId><version>1.2</version>
  <description>  Acme &amp; friends  </description>
  <url>https://acme.example</url>
  <licenses><license><name>Apache-2.0</name></license><license><name>MIT</name></license></licenses>
</project>"#;
    let got = f.index_file(pom, Some(doc)).unwrap();
    assert_eq!(got.version.as_deref(), Some("1.2"));
    assert_eq!(
        got.info,
        info("Acme & friends", "Apache-2.0", "https://acme.example")
    );
    // A checksum belongs to the version but describes nothing.
    assert!(!f.describes("com/acme/lib/1.2/lib-1.2.pom.sha1"));
    // Snapshot builds share their version folder.
    assert_eq!(
        f.index_file(
            "com/acme/lib/1.0-SNAPSHOT/lib-1.0-20240101.120000-1.jar",
            None
        )
        .unwrap()
        .version
        .as_deref(),
        Some("1.0-SNAPSHOT")
    );
}

#[test]
fn npm() {
    let f = format("npm");
    assert_eq!(
        f.index_file("@types/node/-/node-20.1.0.tgz", None),
        Some(indexed("@types/node", "@types", "node", Some("20.1.0")))
    );
    let doc = br#"{"name":"left-pad","description":"top",
        "dist-tags":{"latest":"1.3.0"},
        "versions":{"1.3.0":{"description":"pads","license":"WTFPL","homepage":"https://lp.example"},
                    "1.2.0":{"description":"old"}}}"#;
    assert!(f.describes("left-pad/packument.json"));
    let got = f.index_file("left-pad/packument.json", Some(doc)).unwrap();
    assert_eq!(got.key, "left-pad");
    assert_eq!(got.version, None);
    assert_eq!(got.info, info("pads", "WTFPL", "https://lp.example"));
    let scoped = f
        .index_file(
            "@acme/util/packument.json",
            Some(br#"{"description":"x","license":{"type":"MIT"}}"#),
        )
        .unwrap();
    assert_eq!(
        (scoped.key.as_str(), scoped.scope.as_str()),
        ("@acme/util", "@acme")
    );
    assert_eq!(scoped.info, info("x", "MIT", ""));
}

fn crate_file(manifest: &str) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(manifest.len() as u64);
    h.set_mode(0o644);
    h.set_cksum();
    tar.append_data(&mut h, "demo-0.1.0/Cargo.toml", manifest.as_bytes())
        .unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

#[test]
fn cargo() {
    let f = format("cargo");
    let path = "crates/demo/demo-0.1.0.crate";
    assert!(f.describes(path));
    let data = crate_file(
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\ndescription = \"A demo\"\n\
         license = \"MIT OR Apache-2.0\"\nrepository = \"https://git.example/demo\"\n",
    );
    let got = f.index_file(path, Some(&data)).unwrap();
    assert_eq!(got.key, "demo");
    assert_eq!(got.version.as_deref(), Some("0.1.0"));
    assert_eq!(
        got.info,
        info("A demo", "MIT OR Apache-2.0", "https://git.example/demo")
    );
    assert!(f.index_file("de/mo/demo", None).is_none());
}

#[test]
fn nuget() {
    let f = format("nuget");
    assert_eq!(
        f.index_file("foo.bar/1.0.0/foo.bar.1.0.0.nupkg", None),
        Some(indexed("foo.bar", "", "foo.bar", Some("1.0.0")))
    );
    let spec = br#"<?xml version="1.0"?>
<package xmlns="http://schemas.microsoft.com/packaging/2013/05/nuspec.xsd">
  <metadata><id>Foo.Bar</id><version>1.0.0</version><authors>me</authors>
    <description>Bars</description><license type="expression">MIT</license>
    <projectUrl>https://foo.example</projectUrl></metadata>
</package>"#;
    let got = f
        .index_file("foo.bar/1.0.0/foo.bar.nuspec", Some(spec))
        .unwrap();
    assert_eq!(got.version.as_deref(), Some("1.0.0"));
    assert_eq!(got.info, info("Bars", "MIT", "https://foo.example"));
    assert!(f.index_file("foo.bar/index.json", None).is_none());
}

#[test]
fn docker_tags_are_versions() {
    let f = format("docker");
    let tag = goatgan_formats::docker::tag_path("team/app", "1.0");
    let got = f.index_file(&tag, None);
    assert_eq!(got, Some(indexed("team/app", "team", "app", Some("1.0"))));
    assert!(f.version_order().is_none());
}

#[test]
fn raw_has_no_projects() {
    assert!(format("raw").index_file("a/b/c.txt", None).is_none());
}
