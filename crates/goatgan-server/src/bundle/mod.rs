//! Air-gap transfer bundles: tar files that carry repository files from one
//! Goatgan server to another (docs/architecture.md, "망분리 이송 번들").
//!
//! A bundle is one or more parts. Every part is a plain tar whose first entry
//! is `goatgan-bundle.json` (the whole [`Manifest`], with that part's number),
//! followed by `blobs/<sha256>` entries: each distinct content once, in the
//! part the manifest assigns it to.
//!
//! [`export`] and [`import`] run the same way under the job runner (console,
//! REST) and from the `goatgan bundle` command with the server stopped.

pub mod export;
pub mod import;

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const MANIFEST_NAME: &str = "goatgan-bundle.json";
pub const FORMAT: &str = "goatgan-bundle";
pub const VERSION: u32 = 1;
pub const BLOB_DIR: &str = "blobs/";

/// The folder under the data directory that holds exported and uploaded bundles.
pub const DIR_NAME: &str = "bundles";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    /// Always `goatgan-bundle`.
    pub format: String,
    pub version: u32,
    /// Random id shared by all parts of one bundle.
    pub id: String,
    /// Unix seconds. Use it as the next export's `since` for an incremental transfer.
    pub created_at: i64,
    pub source: SourceInfo,
    pub filter: Filter,
    /// This part's number, from 1.
    pub part: u32,
    pub parts: Vec<PartInfo>,
    pub repositories: Vec<RepoInfo>,
    pub files: Vec<FileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceInfo {
    /// The exporting server's `server.baseUrl`.
    pub server: String,
    /// goatgan version that wrote the bundle.
    pub goatgan: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Filter {
    pub repos: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartInfo {
    pub file: String,
    pub blobs: u64,
    /// Content bytes in this part (tar headers not counted).
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoInfo {
    pub name: String,
    pub format: String,
    /// `hosted` or `proxy` on the exporting server.
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileEntry {
    pub repo: String,
    pub path: String,
    pub sha256: String,
    pub size: u64,
    /// `upload`, `proxy` or `import` on the exporting server.
    pub origin: String,
    /// When the exporting server received the file (Unix seconds).
    pub at: i64,
    /// The part whose tar holds the content.
    pub part: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub etag: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_modified: String,
}

impl Manifest {
    pub fn check(&self) -> Result<(), String> {
        if self.format != FORMAT {
            return Err(format!("not a Goatgan bundle (format {:?})", self.format));
        }
        if self.version != VERSION {
            return Err(format!(
                "bundle version {} is not supported (this server reads version {VERSION})",
                self.version
            ));
        }
        if self.parts.is_empty() || self.parts.iter().any(|p| !valid_file_name(&p.file)) {
            return Err("bundle manifest lists invalid part files".into());
        }
        Ok(())
    }
}

/// How a long run reports progress and learns it should stop.
pub trait Progress: Send + Sync {
    fn progress(&self, done: u64, total: u64);
    fn cancelled(&self) -> bool;
}

impl Progress for crate::jobs::Handle {
    fn progress(&self, done: u64, total: u64) {
        crate::jobs::Handle::progress(self, done, total)
    }
    fn cancelled(&self) -> bool {
        crate::jobs::Handle::cancelled(self)
    }
}

/// Reads the manifest at the start of a part.
pub fn read_manifest(path: &Path) -> io::Result<Manifest> {
    let mut ar = tar::Archive::new(io::BufReader::new(File::open(path)?));
    let mut entries = ar.entries()?;
    let first = entries
        .next()
        .ok_or_else(|| invalid("empty tar file, not a Goatgan bundle"))??;
    if first.path()?.as_os_str() != MANIFEST_NAME {
        return Err(invalid(format!(
            "not a Goatgan bundle: the first entry is not {MANIFEST_NAME}"
        )));
    }
    let m: Manifest = serde_json::from_reader(first).map_err(|e| invalid(e.to_string()))?;
    m.check().map_err(invalid)?;
    Ok(m)
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Bundle file names: letters, digits, `.`, `_`, `-`; not starting with a dot; `.tar`.
pub fn valid_file_name(n: &str) -> bool {
    n.len() <= 200
        && n.ends_with(".tar")
        && !n.starts_with('.')
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// A bundle's base name: letters, digits, `.`, `_`, `-`.
pub fn valid_base_name(n: &str) -> bool {
    !n.is_empty() && valid_file_name(&format!("{n}.part000.tar"))
}

/// Part file names: `<base>.tar` for one part, `<base>.part001.tar`... otherwise.
pub fn part_file(base: &str, part: u32, parts: u32) -> String {
    if parts <= 1 {
        format!("{base}.tar")
    } else {
        format!("{base}.part{part:03}.tar")
    }
}

/// `goatgan-bundle-20261125-093000` (UTC).
pub fn default_base_name(at: i64) -> String {
    let (y, mo, d) = civil_from_days(at.div_euclid(86400));
    let s = at.rem_euclid(86400);
    format!(
        "goatgan-bundle-{y:04}{mo:02}{d:02}-{:02}{:02}{:02}",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join(DIR_NAME)
}

/// Accepts Unix seconds, `YYYY-MM-DD[THH:MM[:SS]][Z|±HH:MM]` (UTC when no
/// offset is given), or an age such as `7d` or `12h` before `now`.
pub fn parse_since(s: &str, now: i64) -> Result<i64, String> {
    let s = s.trim();
    let err = || {
        format!("invalid time {s:?}: use Unix seconds, 2026-11-01, 2026-11-01T09:00:00+09:00 or an age like 7d / 12h")
    };
    if s.is_empty() {
        return Err(err());
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse().map_err(|_| err());
    }
    if let Some(n) = s.strip_suffix('d').and_then(|n| n.parse::<i64>().ok()) {
        return Ok(now - n * 86400);
    }
    if let Some(n) = s.strip_suffix('h').and_then(|n| n.parse::<i64>().ok()) {
        return Ok(now - n * 3600);
    }
    let (date, rest) = s.split_at(s.find(['T', ' ']).unwrap_or(s.len()));
    let num = |t: &str, len: usize| -> Result<i64, String> {
        if t.len() == len && t.bytes().all(|b| b.is_ascii_digit()) {
            t.parse().map_err(|_| err())
        } else {
            Err(err())
        }
    };
    let mut d = date.split('-');
    let (Some(y), Some(mo), Some(day), None) = (d.next(), d.next(), d.next(), d.next()) else {
        return Err(err());
    };
    let (y, mo, day) = (num(y, 4)?, num(mo, 2)?, num(day, 2)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&day) {
        return Err(err());
    }
    let mut secs = days_from_civil(y, mo, day) * 86400;
    let rest = rest.get(1..).unwrap_or("");
    if !rest.is_empty() {
        let (time, offset) = if let Some(t) = rest.strip_suffix('Z') {
            (t, 0)
        } else if let Some(i) = rest.rfind(['+', '-']) {
            let (t, o) = rest.split_at(i);
            let sign = if o.starts_with('-') { -1 } else { 1 };
            let (oh, om) = o[1..].split_once(':').ok_or_else(err)?;
            (t, sign * (num(oh, 2)? * 3600 + num(om, 2)? * 60))
        } else {
            (rest, 0)
        };
        let mut t = time.split(':');
        let h = num(t.next().unwrap_or(""), 2)?;
        let m = num(t.next().ok_or_else(err)?, 2)?;
        let sec = t.next().map_or(Ok(0), |x| num(x, 2))?;
        if t.next().is_some() || h > 23 || m > 59 || sec > 60 {
            return Err(err());
        }
        secs += h * 3600 + m * 60 + sec - offset;
    }
    Ok(secs)
}

/// `4G`, `700M`, `512k`, `1048576` (binary units; a trailing `B`/`iB` is allowed).
pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let t = t
        .strip_suffix("iB")
        .or_else(|| t.strip_suffix('B'))
        .unwrap_or(t);
    let (num, mul) = match t.chars().last() {
        Some('k' | 'K') => (&t[..t.len() - 1], 1u64 << 10),
        Some('m' | 'M') => (&t[..t.len() - 1], 1 << 20),
        Some('g' | 'G') => (&t[..t.len() - 1], 1 << 30),
        Some('t' | 'T') => (&t[..t.len() - 1], 1 << 40),
        _ => (t, 1),
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mul))
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("invalid size {s:?}: use bytes or a unit, e.g. 4G or 700M"))
}

/// Days since 1970-01-01 (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

/// An exclusive lock on the data directory. The server holds it while it
/// runs; `goatgan bundle` takes it before opening the database and blob
/// store, so the two never write the same data at once.
pub struct DataLock {
    _file: File,
}

pub const LOCK_FILE: &str = "goatgan.lock";

impl DataLock {
    pub fn acquire(data_dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let path = data_dir.join(LOCK_FILE);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
                "the data directory {} is in use by a running Goatgan server; stop it first, \
                 or run the export/import from the console (bundle.export / bundle.import)",
                data_dir.display()
            ),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        let now = 1_764_000_000;
        assert_eq!(parse_since("1700000000", now), Ok(1_700_000_000));
        assert_eq!(parse_since("7d", now), Ok(now - 7 * 86400));
        assert_eq!(parse_since("12h", now), Ok(now - 12 * 3600));
        assert_eq!(parse_since("1970-01-02", now), Ok(86400));
        assert_eq!(parse_since("2026-11-25", now), Ok(1_795_564_800));
        assert_eq!(parse_since("2026-11-25T09:30:00Z", now), Ok(1_795_599_000));
        assert_eq!(
            parse_since("2026-11-25T18:30+09:00", now),
            Ok(1_795_599_000)
        );
        for bad in [
            "",
            "yesterday",
            "2026-13-01",
            "2026-1-1",
            "2026-11-25T25:00",
        ] {
            assert!(parse_since(bad, now).is_err(), "{bad}");
        }
        assert_eq!(
            default_base_name(1_795_599_000),
            "goatgan-bundle-20261125-093000"
        );
    }

    #[test]
    fn sizes_and_names() {
        assert_eq!(parse_size("4G"), Ok(4 << 30));
        assert_eq!(parse_size("700MiB"), Ok(700 << 20));
        assert_eq!(parse_size("1024"), Ok(1024));
        assert!(parse_size("0").is_err() && parse_size("big").is_err());
        assert_eq!(part_file("b", 1, 1), "b.tar");
        assert_eq!(part_file("b", 2, 12), "b.part002.tar");
        assert!(valid_file_name("goatgan-bundle-1.part001.tar"));
        assert!(!valid_file_name("../x.tar") && !valid_file_name(".x.tar"));
        assert!(!valid_file_name("x.zip"));
        assert!(valid_base_name("weekly_1") && !valid_base_name("a/b"));
    }

    #[test]
    fn data_lock_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let held = DataLock::acquire(dir.path()).unwrap();
        assert!(DataLock::acquire(dir.path()).is_err());
        drop(held);
        DataLock::acquire(dir.path()).unwrap();
    }
}
