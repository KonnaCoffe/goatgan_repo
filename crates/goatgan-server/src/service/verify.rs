//! Blob verification: reads every stored blob back and checks that its
//! content still hashes to its sha256 address. Reports only; nothing is
//! repaired or removed (docs/architecture.md 3.5).

use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::Service;
use crate::jobs::Handle;

const PAGE: i64 = 1000;
/// Bad blobs listed in the report, and assets named for each.
const SAMPLE: usize = 20;
const ASSETS: i64 = 5;

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyReport {
    /// Blobs the database knows, read back.
    pub scanned: u64,
    pub bytes: u64,
    /// Content that hashes to another address.
    pub corrupt: u64,
    /// Content gone from the store.
    pub missing: u64,
    /// The first bad blobs found (corrupt and missing).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bad: Vec<BadBlob>,
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BadBlob {
    pub sha256: String,
    /// What the content hashes to now; `None` = the content is missing.
    pub actual: Option<String>,
    /// `repository/path` of assets holding it (a few).
    pub assets: Vec<String>,
}

impl Service {
    pub async fn verify_blobs(&self, h: Option<&Handle>) -> anyhow::Result<VerifyReport> {
        let mut rep = VerifyReport::default();
        let (estimate, _) = self.db.blob_totals().await?;
        let total = estimate.max(0) as u64;
        let mut after: Option<String> = None;
        loop {
            let ids = self.db.blob_ids(after.as_deref(), None, PAGE).await?;
            for id in &ids {
                if h.is_some_and(Handle::cancelled) {
                    rep.cancelled = true;
                    return Ok(rep);
                }
                rep.scanned += 1;
                let actual = match self.blobs.open(id).await {
                    Ok(mut r) => {
                        let (sha, n) = hash(&mut r).await?;
                        rep.bytes += n;
                        Some(sha)
                    }
                    Err(goatgan_storage::Error::NotFound) => None,
                    Err(e) => return Err(e.into()),
                };
                if actual.as_deref() == Some(id.as_str()) {
                    continue;
                }
                // Dropped by a delete or GC while we read: not damage.
                if !self.db.blob_known(id).await? {
                    continue;
                }
                match &actual {
                    Some(sha) => {
                        tracing::error!(sha256 = %id, actual = %sha, "blob content does not match its address");
                        rep.corrupt += 1;
                    }
                    None => {
                        tracing::error!(sha256 = %id, "blob content missing from storage");
                        rep.missing += 1;
                    }
                }
                if rep.bad.len() < SAMPLE {
                    rep.bad.push(BadBlob {
                        sha256: id.clone(),
                        actual,
                        assets: self.db.blob_assets(id, ASSETS).await?,
                    });
                }
            }
            if let Some(h) = h {
                h.progress(rep.scanned, total.max(rep.scanned));
            }
            if ids.len() < PAGE as usize {
                return Ok(rep);
            }
            after = ids.last().cloned();
        }
    }
}

async fn hash(r: &mut goatgan_storage::BlobReader) -> std::io::Result<(String, u64)> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut n = 0u64;
    loop {
        let k = r.read(&mut buf).await?;
        if k == 0 {
            return Ok((hex::encode(h.finalize()), n));
        }
        h.update(&buf[..k]);
        n += k as u64;
    }
}
