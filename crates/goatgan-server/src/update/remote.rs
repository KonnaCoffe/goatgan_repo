//! Files the server and the update helper share in `<data.dir>/update/`
//! (docs/architecture.md, 14.5). The server writes the package and the
//! request; the helper, running with more rights, writes the result.
//!
//! ```text
//! <data.dir>/update/
//! ├─ incoming/          uploads being received
//! ├─ staged/<version>/  a checked package waiting to be applied
//! ├─ schedule.json      an apply set for later
//! ├─ request.json       the apply the helper is to do now
//! ├─ result.json        the helper's outcome, until the server reports it
//! └─ last-result.json   the outcome reported last
//! ```

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct Dirs {
    pub root: PathBuf,
}

impl Dirs {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("update"),
        }
    }
    pub fn incoming(&self) -> PathBuf {
        self.root.join("incoming")
    }
    pub fn staged(&self) -> PathBuf {
        self.root.join("staged")
    }
    pub fn staged_version(&self, version: &str) -> PathBuf {
        self.staged().join(version)
    }
    pub fn schedule(&self) -> PathBuf {
        self.root.join("schedule.json")
    }
    pub fn request(&self) -> PathBuf {
        self.root.join("request.json")
    }
    pub fn result(&self) -> PathBuf {
        self.root.join("result.json")
    }
    pub fn last_result(&self) -> PathBuf {
        self.root.join("last-result.json")
    }
}

/// An apply asked for in the console.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub version: String,
    pub requested_by: String,
    /// Unix seconds the request was made.
    pub at: i64,
    /// Unix seconds to apply at; `None` = now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<i64>,
    /// The administrator backed up a database server the update migrates.
    #[serde(default)]
    pub db_backed_up: bool,
}

/// What the helper (or `goatgan update`) did.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    pub from: String,
    pub to: String,
    pub ok: bool,
    /// The previous version was put back.
    pub rolled_back: bool,
    pub message: String,
    #[serde(default)]
    pub requested_by: String,
    /// Unix seconds it finished.
    pub at: i64,
}

pub fn read_json<T: DeserializeOwned>(p: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

/// Writes through a temporary file so a reader never sees half of it.
pub fn write_json<T: Serialize>(p: &Path, v: &T) -> anyhow::Result<()> {
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = p.with_extension("json.tmp");
    // A new file, never one already there: the update helper writes as root
    // into a folder the service can write, which could plant a link here.
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(v)?)?;
    drop(f);
    std::fs::rename(&tmp, p)?;
    Ok(())
}

/// The one package in `staged/`, if any.
pub fn staged_version(d: &Dirs) -> Option<String> {
    let mut found = std::fs::read_dir(d.staged())
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| semver::Version::parse(n).is_ok());
    found.next()
}
