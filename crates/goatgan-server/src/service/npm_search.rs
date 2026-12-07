//! `npm search` for one hosted or proxy repository. Groups and permissions
//! are the HTTP layer's ([`crate::npm_api`]).

use goatgan_formats::npm::search::{self, Query};
use serde_json::Value;
use tokio::io::AsyncReadExt;

use super::{upstream, upstream_url, Repo, Service};

/// Stored package documents end in this (`formats/npm.yaml`).
const PACKUMENT_SUFFIX: &str = "/packument.json";

impl Service {
    /// Search `package` objects of the packages stored in `r` that match `q`,
    /// in [`Query::sort`] order. Proxies search what they have cached.
    /// The documents are read as stored (not pruned), without counting as
    /// downloads, so a search does not keep packages from cleanup.
    pub async fn npm_search_stored(&self, r: &Repo, q: &Query) -> anyhow::Result<Vec<Value>> {
        // One document in memory at a time: proxy caches can be large.
        let mut found = Vec::new();
        for a in self.db.list_assets(r.id, "").await? {
            if !a.path.ends_with(PACKUMENT_SUFFIX) {
                continue;
            }
            let mut buf = Vec::with_capacity(a.size.max(0) as usize);
            match self.blobs_of(r).open(&a.blob_sha256).await {
                Ok(mut f) => {
                    f.read_to_end(&mut buf).await?;
                }
                Err(e) => {
                    tracing::warn!(repo = %r.name, path = %a.path, err = %e, "search: blob missing");
                    continue;
                }
            }
            let q = q.clone();
            let hit =
                tokio::task::spawn_blocking(move || search::package(&buf).filter(|p| q.matches(p)))
                    .await?;
            found.extend(hit);
        }
        let q = q.clone();
        Ok(tokio::task::spawn_blocking(move || {
            q.sort(&mut found);
            found
        })
        .await?)
    }

    /// Asks a proxy's upstream for the first `size` results of `text`:
    /// (result entries, upstream total).
    pub async fn npm_search_upstream(
        &self,
        r: &Repo,
        text: &str,
        size: usize,
    ) -> anyhow::Result<(Vec<Value>, usize)> {
        let up = r
            .settings
            .proxy
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("repository {} has no proxy settings", r.name))?;
        let mut url = upstream_url(&up.url, "-/v1/search")?;
        url.query_pairs_mut()
            .append_pair("text", text)
            .append_pair("size", &size.to_string())
            .append_pair("from", "0");
        let mut req = self
            .http
            .get(url)
            .header("User-Agent", concat!("goatgan/", env!("CARGO_PKG_VERSION")))
            .header("Accept", "application/json");
        if !up.token.is_empty() {
            req = req.bearer_auth(&up.token);
        } else if !up.username.is_empty() {
            req = req.basic_auth(&up.username, Some(&up.password));
        }
        let resp = self.send_upstream(req.build()?, up).await?;
        anyhow::ensure!(
            resp.status() == reqwest::StatusCode::OK,
            "upstream search returned {}",
            resp.status()
        );
        let body: Value =
            serde_json::from_slice(&upstream::read_limited(resp, upstream::MAX_DOCUMENT).await?)?;
        let objects: Vec<Value> = body
            .get("objects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(search::normalize)
            .take(size)
            .collect();
        let total = body
            .get("total")
            .and_then(Value::as_u64)
            .map_or(objects.len(), |t| t as usize)
            .max(objects.len());
        Ok((objects, total))
    }
}
