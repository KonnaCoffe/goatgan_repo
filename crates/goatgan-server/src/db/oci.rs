//! The `oci_referrers` table: which manifests name which subject.

use super::sql::{from_row, q};
use super::Db;

/// A manifest that refers to a subject.
#[derive(Debug, Clone)]
pub struct Referrer {
    /// The manifest's stored path (`<image>/_manifests/sha256/<hex>`).
    pub path: String,
    pub media_type: String,
    /// Empty when the manifest has none.
    pub artifact_type: String,
    pub size: i64,
    /// A JSON object, or empty.
    pub annotations: String,
}
from_row!(Referrer {
    path,
    media_type,
    artifact_type,
    size,
    annotations
});

impl Db {
    /// Records that the manifest stored as asset `asset_id` refers to `subject` (sha256 hex).
    pub async fn put_referrer(
        &self,
        asset_id: i64,
        subject: &str,
        media_type: &str,
        artifact_type: &str,
        size: i64,
        annotations: &str,
    ) -> anyhow::Result<()> {
        q(self.dialect().upsert(
            "oci_referrers",
            &[
                ("asset_id", "?"),
                ("subject", "?"),
                ("media_type", "?"),
                ("artifact_type", "?"),
                ("size", "?"),
                ("annotations", "?"),
            ],
            &["asset_id"],
            &[
                ("subject", None),
                ("media_type", None),
                ("artifact_type", None),
                ("size", None),
                ("annotations", None),
            ],
        ))
        .bind(asset_id)
        .bind(subject)
        .bind(media_type)
        .bind(artifact_type)
        .bind(size)
        .bind(annotations)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The manifests under `prefix` in `repo_id` that refer to `subject`, oldest first.
    pub async fn referrers(
        &self,
        repo_id: i64,
        prefix: &str,
        subject: &str,
    ) -> anyhow::Result<Vec<Referrer>> {
        let upper = format!("{prefix}\u{10FFFF}");
        q(
            "SELECT a.path, r.media_type, r.artifact_type, r.size, r.annotations
             FROM oci_referrers r JOIN assets a ON a.id = r.asset_id
             WHERE r.subject=? AND a.repo_id=? AND a.path>=? AND a.path<?
             ORDER BY a.id",
        )
        .bind(subject)
        .bind(repo_id)
        .bind(prefix)
        .bind(&upper)
        .fetch_all(&self.pool)
        .await
    }
}
