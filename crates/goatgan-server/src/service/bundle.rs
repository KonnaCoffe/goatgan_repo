//! What bundle imports need from the service beyond the hosted write path:
//! filling a proxy's cache from a file, and where the server keeps its data.

use std::path::PathBuf;

use super::{valid_path, Error, Repo, Result, Service, Spooled};
use crate::config::RepoKind;

/// This server's data folder, external URL and user rule set folder
/// (`formats.extraDir`, read again by `rules.reload`), set once by [`crate::build`].
#[derive(Debug, Clone)]
pub struct Site {
    pub data_dir: PathBuf,
    pub formats_dir: Option<PathBuf>,
    /// `update.*` (docs/architecture.md, 14).
    pub update: crate::config::UpdateConfig,
    /// The configuration file the server was started with.
    pub config_path: Option<PathBuf>,
    /// Repositories the configuration file lists. Startup creates the
    /// missing ones, so one deleted here comes back.
    pub config_repos: Vec<String>,
}

impl Service {
    pub fn set_site(&self, site: Site) {
        let _ = self.site.set(site);
    }

    pub fn site(&self) -> Option<&Site> {
        self.site.get()
    }

    /// Stores a file in a proxy's cache as if it had just been fetched from
    /// upstream: origin `proxy`, expiry from the repository's rules starting
    /// now, and the upstream validators the bundle carried.
    pub async fn put_cached(
        &self,
        r: &Repo,
        p: &str,
        s: Spooled,
        etag: &str,
        last_modified: &str,
    ) -> Result<()> {
        if r.kind != RepoKind::Proxy {
            return Err(Error::ReadOnly);
        }
        if !valid_path(p) {
            return Err(Error::BadRequest("invalid path".into()));
        }
        let pol = r.rules.matches(p).ok_or_else(|| {
            Error::BadRequest(format!("path not allowed by {} rules", r.format.name()))
        })?;
        let lock = self.fetch_locks.get(&format!("{}\0{p}", r.id));
        let _guard = lock.lock().await;
        let exp = self.expiry(r, p, &pol);
        self.record(r, p, &s, &pol.kind, "proxy", exp, etag, last_modified)
            .await?;
        Ok(())
    }
}

impl Spooled {
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Opens the spooled bytes again, to store one body under several paths.
    pub fn reopen(&self) -> std::io::Result<std::fs::File> {
        std::fs::File::open(&self.path)
    }
}
