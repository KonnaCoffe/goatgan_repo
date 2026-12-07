//! An update package (`goatgan-<version>-<os>-<arch>.update`): a tar of
//! `manifest.json`, `SHA256SUMS`, `SHA256SUMS.sig` and the release files for
//! one platform. Opening one checks everything before anything is used.

use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context};
use ed25519_dalek::VerifyingKey;

use super::{
    platform, sha256_file, verify_sums, InstallKind, Manifest, Sums, MANIFEST, SUMS, SUMS_SIG,
};

/// Largest package taken: the releases are a few dozen MiB.
pub const MAX_BYTES: u64 = 512 << 20;

/// A package unpacked into a folder and checked.
#[derive(Debug, Clone)]
pub struct Package {
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub sums: Sums,
}

#[derive(Debug, thiserror::Error)]
pub enum Refused {
    #[error("not an update package: {0}")]
    Malformed(String),
    #[error("{0}")]
    Signature(String),
    #[error("{0} does not match SHA256SUMS")]
    Checksum(String),
    #[error("the package is for {os}-{arch}, this server is {want_os}-{want_arch}")]
    WrongPlatform {
        os: String,
        arch: String,
        want_os: String,
        want_arch: String,
    },
}

impl Refused {
    /// The console's reason code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Malformed(_) => "bad_package",
            Self::Signature(_) => "bad_signature",
            Self::Checksum(_) => "bad_checksum",
            Self::WrongPlatform { .. } => "wrong_platform",
        }
    }
}

/// Unpacks `file` into the new folder `into` and checks the signature, every
/// file's checksum and the platform. `into` is removed again on failure.
pub fn open(file: &Path, into: &Path, keys: &[VerifyingKey]) -> Result<Package, OpenError> {
    let r = unpack_and_check(file, into, keys);
    if r.is_err() {
        let _ = std::fs::remove_dir_all(into);
    }
    r
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Refused(#[from] Refused),
    #[error(transparent)]
    Io(#[from] anyhow::Error),
}

impl From<std::io::Error> for OpenError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.into())
    }
}

fn unpack_and_check(file: &Path, into: &Path, keys: &[VerifyingKey]) -> Result<Package, OpenError> {
    let len = std::fs::metadata(file)
        .with_context(|| format!("read {}", file.display()))?
        .len();
    if len > MAX_BYTES {
        return Err(Refused::Malformed(format!("larger than {} MiB", MAX_BYTES >> 20)).into());
    }
    std::fs::create_dir(into).with_context(|| format!("create {}", into.display()))?;
    let mut tar = tar::Archive::new(std::fs::File::open(file)?);
    let mut names = Vec::new();
    let entries = tar
        .entries()
        .map_err(|e| Refused::Malformed(e.to_string()))?;
    for e in entries {
        let mut e = e.map_err(|e| Refused::Malformed(e.to_string()))?;
        let kind = e.header().entry_type();
        let path = e.path().map_err(|e| Refused::Malformed(e.to_string()))?;
        let name = path.to_string_lossy().trim_start_matches("./").to_string();
        if kind.is_dir() && (name.is_empty() || name == ".") {
            continue;
        }
        if !kind.is_file() {
            return Err(Refused::Malformed(format!("{name:?} is not a plain file")).into());
        }
        if !is_file_name(&name) {
            return Err(Refused::Malformed(format!("file name {name:?}")).into());
        }
        if names.contains(&name) {
            return Err(Refused::Malformed(format!("{name:?} twice")).into());
        }
        let mut out = std::fs::File::create(into.join(&name))?;
        std::io::copy(&mut e, &mut out)?;
        names.push(name);
    }
    let read =
        |n: &str| std::fs::read(into.join(n)).map_err(|_| Refused::Malformed(format!("no {n}")));
    let sums_bytes = read(SUMS)?;
    let sig = read(SUMS_SIG)?;
    verify_sums(&sums_bytes, &sig, keys).map_err(|e| Refused::Signature(e.to_string()))?;
    let sums = Sums::parse(&String::from_utf8_lossy(&sums_bytes))
        .map_err(|e| Refused::Malformed(e.to_string()))?;
    for n in names.iter().filter(|n| *n != SUMS && *n != SUMS_SIG) {
        let want = sums
            .get(n)
            .ok_or_else(|| Refused::Malformed(format!("{n} is not in SHA256SUMS")))?;
        if sha256_file(&into.join(n))? != want {
            return Err(Refused::Checksum(n.clone()).into());
        }
    }
    for n in sums.0.keys() {
        if !names.contains(n) {
            return Err(Refused::Malformed(format!("{n} is missing")).into());
        }
    }
    let manifest: Manifest = serde_json::from_slice(&read(MANIFEST)?)
        .map_err(|e| Refused::Malformed(format!("manifest.json: {e}")))?;
    let (os, arch) = platform();
    if manifest.os != os || manifest.arch != arch {
        return Err(Refused::WrongPlatform {
            os: manifest.os,
            arch: manifest.arch,
            want_os: os.into(),
            want_arch: arch.into(),
        }
        .into());
    }
    Ok(Package {
        dir: into.to_path_buf(),
        manifest,
        sums,
    })
}

/// One plain path component, so it stays inside the unpack folder on every
/// platform: on Windows `C:x` names the current folder of drive C:.
fn is_file_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    ) && !name.starts_with('.')
        && !name.contains(['/', '\\', ':'])
}

impl Package {
    /// The release file an install of `kind` uses.
    pub fn file_for(&self, kind: InstallKind) -> anyhow::Result<PathBuf> {
        let name = self
            .sums
            .0
            .keys()
            .find(|n| kind.takes(n, &self.manifest.version))
            .with_context(|| format!("the package has no file for a {} install", kind.as_str()))?;
        Ok(self.dir.join(name))
    }

    /// Opens a folder an earlier [`open`] checked, checking it again.
    pub fn reopen(dir: &Path, keys: &[VerifyingKey]) -> anyhow::Result<Self> {
        let sums_bytes = std::fs::read(dir.join(SUMS))?;
        verify_sums(&sums_bytes, &std::fs::read(dir.join(SUMS_SIG))?, keys)?;
        let sums = Sums::parse(&String::from_utf8_lossy(&sums_bytes))?;
        for (n, want) in &sums.0 {
            if sha256_file(&dir.join(n))? != *want {
                bail!("{n} changed after it was checked");
            }
        }
        let manifest: Manifest = serde_json::from_slice(&std::fs::read(dir.join(MANIFEST))?)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            manifest,
            sums,
        })
    }
}

/// Writes an update package: for the release workflow's tests and the update tests.
pub fn build(
    out: &Path,
    manifest: &Manifest,
    files: &[(&str, &[u8])],
    sign: impl Fn(&[u8]) -> Vec<u8>,
) -> anyhow::Result<()> {
    let manifest_json = serde_json::to_vec_pretty(manifest)?;
    let mut all: Vec<(String, Vec<u8>)> = vec![(MANIFEST.into(), manifest_json)];
    all.extend(files.iter().map(|(n, b)| (n.to_string(), b.to_vec())));
    let sums: String = all
        .iter()
        .map(|(n, b)| format!("{}  {n}\n", super::sha256_hex(b)))
        .collect();
    let sig = sign(sums.as_bytes());
    all.push((SUMS.into(), sums.into_bytes()));
    all.push((SUMS_SIG.into(), sig));
    let mut tar = tar::Builder::new(std::fs::File::create(out)?);
    for (n, b) in all {
        let mut h = tar::Header::new_gnu();
        h.set_size(b.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, n, b.as_slice())?;
    }
    tar.finish()?;
    Ok(())
}
