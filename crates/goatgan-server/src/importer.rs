//! Reads repository trees from a server folder, a zip or a tar.gz (the
//! offline supply path): path cleaning, `strip`, and a filter for
//! local-repository noise.
//!
//! Everything here is blocking I/O; callers run it on a blocking thread.

use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

/// What a sink did with one file.
pub enum Stored {
    Imported,
    /// Already present with other content and the rules forbid replacing it.
    Skipped,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Zip,
    TarGz,
}

impl Kind {
    /// From the first bytes of a file.
    pub fn sniff(head: &[u8]) -> Option<Self> {
        if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
            Some(Kind::Zip)
        } else if head.starts_with(&[0x1f, 0x8b]) {
            Some(Kind::TarGz)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Zip => "zip",
            Kind::TarGz => "tar.gz",
        }
    }
}

pub enum Source {
    Dir(PathBuf),
    Archive(PathBuf, Kind),
}

#[derive(Debug, Default, serde::Serialize)]
pub struct Summary {
    pub imported: u64,
    pub skipped: u64,
    pub failed: u64,
    /// The first few failures.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    /// Imported paths, for the format hooks afterwards.
    #[serde(skip)]
    pub paths: Vec<String>,
}

const MAX_ERRORS: usize = 20;

impl Summary {
    fn add(&mut self, p: String, s: Stored) {
        match s {
            Stored::Imported => {
                self.imported += 1;
                self.paths.push(p);
            }
            Stored::Skipped => self.skipped += 1,
            Stored::Failed(e) => {
                self.failed += 1;
                if self.errors.len() < MAX_ERRORS {
                    self.errors.push(format!("{p}: {e}"));
                }
            }
        }
    }

    pub fn processed(&self) -> u64 {
        self.imported + self.skipped + self.failed
    }
}

/// Cleans an entry name, drops `strip` leading folders and tells whether the
/// entry is worth importing at all.
pub fn normalize(name: &str, strip: usize) -> Option<String> {
    let name = name.replace('\\', "/");
    let mut kept = Vec::new();
    for p in name.split('/') {
        match p {
            "" | "." => {}
            ".." => return None, // traversal attempt
            p => kept.push(p),
        }
    }
    // Archive-tool junk, even above the stripped prefix.
    if kept.contains(&"__MACOSX") || kept.len() <= strip {
        return None;
    }
    let kept = &kept[strip..]; // leading dirs such as ".m2/repository" may be hidden
    if kept.iter().any(|p| noise(p)) {
        return None;
    }
    Some(kept.join("/"))
}

/// Local-repository bookkeeping files that must not be published.
fn noise(name: &str) -> bool {
    name.starts_with('.')
        || name == "__MACOSX"
        || name == "_remote.repositories"
        || name == "resolver-status.properties"
        || name.ends_with(".lastUpdated")
        || (name.starts_with("maven-metadata-") && name.ends_with(".xml"))
}

/// Files in a folder tree; symlinks are not followed and noise folders are skipped.
fn walk(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&dir)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let t = e.file_type()?;
            let name = e.file_name();
            if t.is_dir() {
                if !noise(&name.to_string_lossy()) {
                    stack.push(e.path());
                }
            } else if t.is_file() {
                out.push(e.path());
            }
        }
    }
    out.sort();
    Ok(out)
}

fn rel_name(root: &Path, file: &Path) -> String {
    file.strip_prefix(root)
        .unwrap_or(file)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Opens a walked file, refusing one that resolves outside the import folder:
/// whoever can write the folder may swap a file or folder for a link after
/// the walk.
fn open_inside(real_root: &Path, f: &Path) -> io::Result<File> {
    let (file, real) = crate::host::open_with_real_path(f)?;
    if !real.starts_with(real_root) || !file.metadata()?.is_file() {
        return Err(io::Error::other("leads outside the import folder"));
    }
    Ok(file)
}

/// How many entries an import will go through (for progress).
pub fn count(src: &Source) -> io::Result<u64> {
    match src {
        Source::Dir(root) => Ok(walk(root)?.len() as u64),
        Source::Archive(path, Kind::Zip) => {
            let z = zip::ZipArchive::new(BufReader::new(File::open(path)?))
                .map_err(io::Error::other)?;
            Ok(z.len() as u64)
        }
        Source::Archive(path, Kind::TarGz) => {
            let gz = flate2::read::GzDecoder::new(BufReader::new(File::open(path)?));
            let mut n = 0;
            for e in tar::Archive::new(gz).entries()? {
                e?;
                n += 1;
            }
            Ok(n)
        }
    }
}

/// Feeds every importable file to `sink`. `tick` runs after each entry with
/// the running summary; returning `false` from it stops the import.
pub fn run(
    src: &Source,
    strip: usize,
    sink: &mut dyn FnMut(&str, &mut dyn Read) -> Stored,
    tick: &mut dyn FnMut(&Summary) -> bool,
) -> io::Result<Summary> {
    let mut res = Summary::default();
    match src {
        Source::Dir(root) => {
            let real_root = std::fs::canonicalize(root)?;
            for f in walk(root)? {
                match normalize(&rel_name(root, &f), strip) {
                    None => res.skipped += 1,
                    Some(p) => {
                        let s = match open_inside(&real_root, &f) {
                            Ok(mut file) => sink(&p, &mut file),
                            Err(e) => Stored::Failed(e.to_string()),
                        };
                        res.add(p, s);
                    }
                }
                if !tick(&res) {
                    break;
                }
            }
        }
        Source::Archive(path, Kind::Zip) => {
            let mut z = zip::ZipArchive::new(BufReader::new(File::open(path)?))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            for i in 0..z.len() {
                let mut f = z
                    .by_index(i)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                if !f.is_dir() && !f.is_symlink() {
                    let name = f.name().map(|n| n.into_owned()).unwrap_or_default();
                    match normalize(&name, strip) {
                        None => res.skipped += 1,
                        Some(p) => {
                            let s = sink(&p, &mut f);
                            res.add(p, s);
                        }
                    }
                }
                drop(f);
                if !tick(&res) {
                    break;
                }
            }
        }
        Source::Archive(path, Kind::TarGz) => {
            let gz = flate2::read::GzDecoder::new(BufReader::new(File::open(path)?));
            let mut a = tar::Archive::new(gz);
            for e in a.entries()? {
                let mut e = e?;
                if e.header().entry_type().is_file() {
                    let name = String::from_utf8_lossy(&e.path_bytes()).into_owned();
                    match normalize(&name, strip) {
                        None => res.skipped += 1,
                        Some(p) => {
                            let s = sink(&p, &mut e);
                            res.add(p, s);
                        }
                    }
                }
                if !tick(&res) {
                    break;
                }
            }
        }
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_like_go_original() {
        let n = |s, k| normalize(s, k);
        assert_eq!(n("a/b/c.jar", 0).as_deref(), Some("a/b/c.jar"));
        assert_eq!(n("./a//b\\c.jar", 0).as_deref(), Some("a/b/c.jar"));
        assert_eq!(
            n(".m2/repository/com/x/1/x-1.jar", 2).as_deref(),
            Some("com/x/1/x-1.jar")
        );
        assert_eq!(n("a/../b", 0), None);
        assert_eq!(n("__MACOSX/a/b", 1), None);
        assert_eq!(n("a/b", 2), None);
        assert_eq!(n("com/x/1/_remote.repositories", 0), None);
        assert_eq!(n("com/x/1/x-1.jar.lastUpdated", 0), None);
        assert_eq!(n("com/x/maven-metadata-central.xml", 0), None);
        assert_eq!(
            n("com/x/maven-metadata.xml", 0).as_deref(),
            Some("com/x/maven-metadata.xml")
        );
        assert_eq!(n("com/.git/x", 0), None);
    }

    #[test]
    fn walks_folders_without_noise() {
        let d = tempfile::tempdir().unwrap();
        for p in ["a/b.txt", "a/.hidden/c.txt", "d.txt"] {
            let f = d.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(&f, p).unwrap();
        }
        let src = Source::Dir(d.path().into());
        assert_eq!(count(&src).unwrap(), 2);
        let mut seen = Vec::new();
        let res = run(
            &src,
            0,
            &mut |p, r| {
                let mut s = String::new();
                r.read_to_string(&mut s).unwrap();
                seen.push((p.to_string(), s));
                Stored::Imported
            },
            &mut |_| true,
        )
        .unwrap();
        assert_eq!(res.imported, 2);
        assert_eq!(
            seen,
            [
                ("a/b.txt".into(), "a/b.txt".into()),
                ("d.txt".into(), "d.txt".into())
            ]
        );
    }

    /// Links a folder to another, as a local user may: a symlink, or on
    /// Windows a junction, which needs no privilege.
    fn link_dir(target: &Path, at: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, at).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(at)
            .arg(target)
            .output()
            .unwrap()
            .status
            .success());
    }

    #[test]
    fn a_folder_swapped_for_a_link_after_the_walk_is_not_read() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("import");
        let outside = d.path().join("secret");
        std::fs::create_dir_all(root.join("z")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        std::fs::write(root.join("z/b.txt"), "b").unwrap();
        std::fs::write(outside.join("b.txt"), "secret").unwrap();
        let mut seen = Vec::new();
        let res = run(
            &Source::Dir(root.clone()),
            0,
            &mut |p, r| {
                if p == "a.txt" {
                    std::fs::remove_dir_all(root.join("z")).unwrap();
                    link_dir(&outside, &root.join("z"));
                }
                let mut s = String::new();
                r.read_to_string(&mut s).unwrap();
                seen.push(s);
                Stored::Imported
            },
            &mut |_| true,
        )
        .unwrap();
        assert_eq!(seen, ["a"]);
        assert_eq!((res.imported, res.failed), (1, 1), "{:?}", res.errors);
    }

    #[test]
    fn sniffs_archives() {
        assert_eq!(Kind::sniff(b"PK\x03\x04rest"), Some(Kind::Zip));
        assert_eq!(Kind::sniff(&[0x1f, 0x8b, 8]), Some(Kind::TarGz));
        assert_eq!(Kind::sniff(b"hello"), None);
    }
}
