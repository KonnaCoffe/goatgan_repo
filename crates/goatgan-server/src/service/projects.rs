//! Keeps the project index (`db::projects`) in step with stored files.
//! Indexing is derived data: a failure is logged and never fails the write
//! that triggered it; `projects.reindex` rebuilds a repository.

use goatgan_formats::project::MAX_DESCRIPTOR;
use tokio::io::AsyncReadExt;

use super::{Repo, RepoKind, Service};

/// Files indexed per database page during a rebuild.
const PAGE: i64 = 500;

impl Service {
    /// Files one stored path under its project, reading it when the format
    /// takes it as a descriptor.
    pub(crate) async fn index_path(&self, r: &Repo, path: &str) {
        if let Err(e) = self.try_index(r, path).await {
            tracing::warn!(repo = %r.name, path, err = %e, "project index");
        }
    }

    async fn try_index(&self, r: &Repo, path: &str) -> anyhow::Result<()> {
        if r.kind == RepoKind::Group || r.format.index_file(path, None).is_none() {
            return Ok(());
        }
        let data = if r.format.describes(path) {
            self.read_descriptor(r, path).await?
        } else {
            None
        };
        // Parsing a large descriptor (a proxied packument) is CPU work.
        let format = r.format.clone();
        let p = path.to_string();
        let Some(ix) =
            tokio::task::spawn_blocking(move || format.index_file(&p, data.as_deref())).await?
        else {
            return Ok(());
        };
        self.db
            .index_asset(r.id, path, &ix, r.format.version_order())
            .await?;
        Ok(())
    }

    async fn read_descriptor(&self, r: &Repo, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(a) = self.db.get_asset(r.id, path).await? else {
            return Ok(None);
        };
        if a.size < 0 || a.size as u64 > MAX_DESCRIPTOR {
            return Ok(None);
        }
        let mut buf = Vec::with_capacity(a.size as usize);
        self.blobs_of(r)
            .open(&a.blob_sha256)
            .await?
            .read_to_end(&mut buf)
            .await?;
        Ok(Some(buf))
    }

    /// Rebuilds a repository's projects from its stored files. Writes made
    /// meanwhile index themselves, so the result is complete either way.
    /// Returns how many files were looked at.
    pub async fn reindex_projects(&self, r: &Repo) -> anyhow::Result<u64> {
        self.db.clear_projects(r.id).await?;
        let mut after = 0;
        let mut seen = 0u64;
        loop {
            let page = self.db.assets_page(r.id, after, PAGE).await?;
            let Some(last) = page.last() else { break };
            after = last.id;
            for a in &page {
                self.index_path(r, &a.path).await;
            }
            seen += page.len() as u64;
        }
        self.db.mark_indexed(r.id).await?;
        Ok(seen)
    }

    /// Indexes the repositories that were never indexed as a whole (new, or
    /// an interrupted reindex). Runs once, in the background, at startup.
    pub async fn index_new_repos(&self) -> anyhow::Result<()> {
        for id in self.db.unindexed_repos().await? {
            let Some(r) = self.repos().into_iter().find(|r| r.id == id) else {
                continue;
            };
            let n = self.reindex_projects(&r).await?;
            if n > 0 {
                tracing::info!(repo = %r.name, files = n, "indexed projects");
            }
        }
        Ok(())
    }
}
