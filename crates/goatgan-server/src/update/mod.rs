//! Self-update (docs/architecture.md, 14): release signatures, update
//! packages and where releases come from. Replacing the installed files is
//! in `crate::host::update`; the console's remote update in [`remote`].

pub mod package;
pub mod remote;
pub mod source;

use std::collections::BTreeMap;

use anyhow::{bail, Context};
use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::Digest;

pub use package::Package;

/// The keys that sign releases, built into the binary.
const RELEASE_KEYS: &str = include_str!("../../update/release-keys.pem");

/// `SubjectPublicKeyInfo` DER of an Ed25519 key, before its 32 key bytes.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

pub const SUMS: &str = "SHA256SUMS";
pub const SUMS_SIG: &str = "SHA256SUMS.sig";
pub const MANIFEST: &str = "manifest.json";

/// The release keys this binary trusts.
pub fn release_keys() -> anyhow::Result<Vec<VerifyingKey>> {
    #[allow(unused_mut)]
    let mut keys = parse_keys(RELEASE_KEYS)?;
    // Tests sign packages with their own key; release builds never read this.
    #[cfg(debug_assertions)]
    if let Ok(pem) = std::env::var("GOATGAN_UPDATE_TEST_KEYS") {
        keys.extend(parse_keys(&pem)?);
    }
    if keys.is_empty() {
        bail!("this build has no release signing key, so it cannot check an update");
    }
    Ok(keys)
}

/// Ed25519 public keys in PEM (`-----BEGIN PUBLIC KEY-----`); other lines are ignored.
pub fn parse_keys(pem: &str) -> anyhow::Result<Vec<VerifyingKey>> {
    let mut keys = Vec::new();
    let mut body: Option<String> = None;
    for line in pem.lines().map(str::trim) {
        match (&mut body, line) {
            (None, "-----BEGIN PUBLIC KEY-----") => body = Some(String::new()),
            (Some(b), "-----END PUBLIC KEY-----") => {
                let der = base64::engine::general_purpose::STANDARD
                    .decode(b.as_bytes())
                    .context("a release key is not base64")?;
                let Some(raw) = der.strip_prefix(&ED25519_SPKI_PREFIX[..]) else {
                    bail!("a release key is not an Ed25519 public key");
                };
                let raw: [u8; 32] = raw
                    .try_into()
                    .context("a release key has the wrong length")?;
                keys.push(VerifyingKey::from_bytes(&raw).context("a release key is not valid")?);
                body = None;
            }
            (Some(b), l) => b.push_str(l),
            (None, _) => {}
        }
    }
    Ok(keys)
}

/// Checks the signature of a `SHA256SUMS` file: 64 raw bytes (`openssl
/// pkeyutl -sign -rawin`) or the same in base64.
pub fn verify_sums(sums: &[u8], sig: &[u8], keys: &[VerifyingKey]) -> anyhow::Result<()> {
    let raw: Vec<u8> = if sig.len() == 64 {
        sig.to_vec()
    } else {
        base64::engine::general_purpose::STANDARD
            .decode(String::from_utf8_lossy(sig).trim())
            .context("SHA256SUMS.sig is neither 64 bytes nor base64")?
    };
    let bytes: [u8; 64] = raw
        .as_slice()
        .try_into()
        .context("SHA256SUMS.sig is not an Ed25519 signature")?;
    let sig = Signature::from_bytes(&bytes);
    if keys.iter().any(|k| k.verify_strict(sums, &sig).is_ok()) {
        Ok(())
    } else {
        bail!("SHA256SUMS is not signed by a Goatgan Repo release key")
    }
}

/// `sha256sum` output: file name → lowercase hex digest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sums(pub BTreeMap<String, String>);

impl Sums {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let mut m = BTreeMap::new();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let (hash, name) = line
                .split_once(' ')
                .with_context(|| format!("SHA256SUMS line {line:?}"))?;
            let name = name.trim_start().trim_start_matches('*').trim();
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) || name.is_empty() {
                bail!("SHA256SUMS line {line:?}");
            }
            m.insert(name.to_string(), hash.to_ascii_lowercase());
        }
        Ok(Self(m))
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

pub fn sha256_file(path: &std::path::Path) -> anyhow::Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// `manifest.json` of an update package.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub version: String,
    pub os: String,
    pub arch: String,
    /// The oldest version that may go straight to this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_from: Option<String>,
    /// Migration files in this version: SQLite's by name (`0004_x.sql`),
    /// the other databases' under their folder (`postgres/0001_init.sql`).
    #[serde(default)]
    pub migrations: Vec<String>,
    #[serde(default)]
    pub notes: String,
}

/// `(os, arch)` as release file names spell them.
pub fn platform() -> (&'static str, &'static str) {
    if cfg!(target_os = "macos") {
        ("macos", "universal")
    } else if cfg!(windows) {
        ("windows", std::env::consts::ARCH)
    } else {
        ("linux", std::env::consts::ARCH)
    }
}

/// `goatgan-<version>-<os>-<arch>.update`.
pub fn package_name(version: &str) -> String {
    let (os, arch) = platform();
    format!("goatgan-{version}-{os}-{arch}.update")
}

/// The version in a package name for this platform.
pub fn version_of_package(name: &str) -> Option<semver::Version> {
    let (os, arch) = platform();
    let v = name
        .strip_prefix("goatgan-")?
        .strip_suffix(&format!("-{os}-{arch}.update"))?;
    semver::Version::parse(v).ok()
}

pub fn current_version() -> semver::Version {
    semver::Version::parse(env!("CARGO_PKG_VERSION")).expect("the crate version is semver")
}

/// Whether `m` may replace `current`: newer (unless `allow_downgrade`), and
/// not past its `minFrom`.
pub fn check_upgrade(
    m: &Manifest,
    current: &semver::Version,
    allow_downgrade: bool,
) -> Result<semver::Version, UpgradeRefused> {
    let v = semver::Version::parse(&m.version).map_err(|_| UpgradeRefused::BadVersion)?;
    if v <= *current && !(allow_downgrade && v < *current) {
        return Err(UpgradeRefused::NotNewer {
            version: v,
            current: current.clone(),
        });
    }
    if let Some(min) = &m.min_from {
        let min = semver::Version::parse(min).map_err(|_| UpgradeRefused::BadVersion)?;
        if *current < min {
            return Err(UpgradeRefused::TooOld { min });
        }
    }
    Ok(v)
}

#[derive(Debug, thiserror::Error)]
pub enum UpgradeRefused {
    #[error("the package version is not semver")]
    BadVersion,
    #[error("{version} is not newer than the running {current}")]
    NotNewer {
        version: semver::Version,
        current: semver::Version,
    },
    #[error("this version needs at least {min} installed first")]
    TooOld { min: semver::Version },
}

impl UpgradeRefused {
    /// The console's reason code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadVersion => "bad_package",
            Self::NotNewer { .. } => "not_newer",
            Self::TooOld { .. } => "too_old_to_upgrade_from",
        }
    }
}

/// How this copy of Goatgan Repo was installed, which decides how it is replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallKind {
    /// The tar.gz or zip, with or without `service install`.
    Archive,
    Deb,
    Rpm,
    Msi,
    /// The container image: a new image tag replaces it, never the server itself.
    Container,
}

impl InstallKind {
    /// Whether `file` in a package is what this kind of install takes.
    pub fn takes(self, file: &str, version: &str) -> bool {
        let (os, arch) = platform();
        match self {
            Self::Archive => {
                let ext = if cfg!(windows) { "zip" } else { "tar.gz" };
                file == format!("goatgan-{version}-{os}-{arch}.{ext}")
            }
            Self::Deb => file.ends_with(".deb"),
            Self::Rpm => file.ends_with(".rpm"),
            Self::Msi => file.ends_with(".msi"),
            Self::Container => false,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Deb => "deb",
            Self::Rpm => "rpm",
            Self::Msi => "msi",
            Self::Container => "container",
        }
    }
}

/// The migrations of `manifest` that a database of `dialect`, with the
/// versions `applied`, does not have yet.
pub fn new_migrations(
    manifest: &[String],
    dialect: crate::db::sql::Dialect,
    applied: &[i64],
) -> Vec<String> {
    let folder = dialect.migrations_folder();
    manifest
        .iter()
        .filter(|m| match m.rsplit_once('/') {
            Some((f, _)) => f == folder,
            None => folder.is_empty(),
        })
        .filter(|m| {
            let name = m.rsplit('/').next().unwrap_or(m);
            !applied
                .iter()
                .any(|a| name.starts_with(&format!("{a:04}_")))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_parse_sha256sum_output() {
        let h = "a".repeat(64);
        let s = Sums::parse(&format!("{h}  goatgan.tar.gz\n{h} *manifest.json\n")).unwrap();
        assert_eq!(s.get("goatgan.tar.gz"), Some(h.as_str()));
        assert_eq!(s.get("manifest.json"), Some(h.as_str()));
        assert!(Sums::parse("zz  x\n").is_err());
    }

    #[test]
    fn upgrades_go_forward_and_respect_min_from() {
        let m = |v: &str, min: Option<&str>| Manifest {
            version: v.into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            min_from: min.map(Into::into),
            migrations: vec![],
            notes: String::new(),
        };
        let cur = semver::Version::parse("0.2.0").unwrap();
        assert!(check_upgrade(&m("0.3.0", None), &cur, false).is_ok());
        assert!(matches!(
            check_upgrade(&m("0.2.0", None), &cur, false),
            Err(UpgradeRefused::NotNewer { .. })
        ));
        assert!(matches!(
            check_upgrade(&m("0.1.0", None), &cur, false),
            Err(UpgradeRefused::NotNewer { .. })
        ));
        assert!(check_upgrade(&m("0.1.0", None), &cur, true).is_ok());
        assert!(
            check_upgrade(&m("0.2.0", None), &cur, true).is_err(),
            "the same version"
        );
        assert!(matches!(
            check_upgrade(&m("0.4.0", Some("0.3.0")), &cur, false),
            Err(UpgradeRefused::TooOld { .. })
        ));
    }

    #[test]
    fn package_names_carry_the_version() {
        let n = package_name("1.2.3");
        assert_eq!(version_of_package(&n), Some(semver::Version::new(1, 2, 3)));
        assert_eq!(version_of_package("goatgan-1.2.3-plan9-mips.update"), None);
    }

    #[test]
    fn keys_and_signatures() {
        use ed25519_dalek::{Signer, SigningKey};
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let mut der = ED25519_SPKI_PREFIX.to_vec();
        der.extend_from_slice(sk.verifying_key().as_bytes());
        let pem = format!(
            "# comment\n-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(&der)
        );
        let keys = parse_keys(&pem).unwrap();
        assert_eq!(keys.len(), 1);
        let msg = b"hash  file\n";
        let sig = sk.sign(msg).to_bytes();
        verify_sums(msg, &sig, &keys).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(sig);
        verify_sums(msg, b64.as_bytes(), &keys).unwrap();
        assert!(verify_sums(b"other", &sig, &keys).is_err());
        let other = SigningKey::from_bytes(&[8u8; 32]).sign(msg).to_bytes();
        assert!(verify_sums(msg, &other, &keys).is_err());
        assert!(parse_keys(RELEASE_KEYS).is_ok());
    }
}
