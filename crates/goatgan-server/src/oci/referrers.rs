//! `GET /v2/<name>/referrers/<digest>[?artifactType=...]`: the manifests whose
//! `subject` is `<digest>`, as an OCI image index.
//!
//! - hosted: the `oci_referrers` rows written when such a manifest is pushed;
//! - proxy: the upstream's answer, cached at `<image>/_referrers/sha256/<hex>`
//!   (TTL from `formats/docker.yaml`). An upstream without the API counts as none;
//! - group: every member's list, first occurrence of a digest wins. Proxy
//!   members after a hosted member that holds the image are not asked.
//!
//! An unknown subject is an empty index, not 404 (the spec's discovery rule).

use std::collections::HashSet;
use std::sync::Arc;

use axum::body::Body as AxumBody;
use axum::http::{header, StatusCode};
use axum::response::Response;
use futures::future::BoxFuture;
use goatgan_formats::docker::{self, manifest_path, parse_digest, referrers_path, OCI_INDEX};
use serde_json::{json, Value};

use super::{error, internal, respond, Ctx};
use crate::config::RepoKind;
use crate::http::RepoNote;
use crate::service::{Error, Repo, Service};

pub(super) async fn referrers(ctx: &Ctx<'_>, d: &str, note: &mut RepoNote) -> Response {
    let Some(hex) = parse_digest(d) else {
        return error(
            StatusCode::BAD_REQUEST,
            "DIGEST_INVALID",
            "unsupported digest",
        );
    };
    let mut found = match collect(
        &ctx.st.svc,
        ctx.repo.clone(),
        ctx.image,
        hex,
        Vec::new(),
        false,
    )
    .await
    {
        Ok(f) => f,
        Err(e) => return internal(e),
    };
    let mut seen = HashSet::new();
    found.retain(|d| seen.insert(d["digest"].as_str().unwrap_or_default().to_string()));
    let mut headers = vec![(header::CONTENT_TYPE, OCI_INDEX.to_string())];
    if let Some(t) = ctx.query.get("artifactType") {
        found.retain(|d| d["artifactType"].as_str() == Some(t.as_str()));
        headers.push((
            header::HeaderName::from_static("oci-filters-applied"),
            "artifactType".into(),
        ));
    }
    let body = docker::referrers_index(found);
    note.bytes = body.len() as u64;
    respond(StatusCode::OK, headers, AxumBody::from(body))
}

fn collect<'a>(
    svc: &'a Service,
    repo: Arc<Repo>,
    image: &'a str,
    hex: &'a str,
    mut visited: Vec<String>,
    private: bool,
) -> BoxFuture<'a, anyhow::Result<Vec<Value>>> {
    Box::pin(async move {
        if visited.contains(&repo.name) {
            return Ok(Vec::new());
        }
        visited.push(repo.name.clone());
        match repo.kind {
            RepoKind::Hosted => hosted(svc, &repo, image, hex).await,
            // An earlier hosted member of the group holds this image.
            RepoKind::Proxy if private => Ok(Vec::new()),
            RepoKind::Proxy => match svc.get(&repo, &referrers_path(image, hex)).await {
                Ok(s) => Ok(docker::referrers_of(&s.into_bytes().await?).unwrap_or_default()),
                Err(Error::NotFound) => Ok(Vec::new()),
                Err(Error::Upstream) => Ok(Vec::new()),
                Err(e) => Err(anyhow::anyhow!("{e}")),
            },
            RepoKind::Group => {
                let package = repo.format.package_of(&referrers_path(image, hex));
                let mut private = private;
                let mut out = Vec::new();
                for m in svc.members(&repo) {
                    let holds = match &package {
                        Some(k) if !private => svc.holds(m.clone(), k, visited.clone()).await?,
                        _ => false,
                    };
                    if m.active {
                        out.extend(collect(svc, m, image, hex, visited.clone(), private).await?);
                    }
                    private |= holds;
                }
                Ok(out)
            }
        }
    })
}

async fn hosted(svc: &Service, repo: &Repo, image: &str, hex: &str) -> anyhow::Result<Vec<Value>> {
    let prefix = manifest_path(image, "");
    let rows = svc.db.referrers(repo.id, &prefix, hex).await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let digest = r.path.strip_prefix(&prefix)?;
            let mut d = json!({
                "mediaType": r.media_type,
                "digest": format!("sha256:{digest}"),
                "size": r.size,
            });
            if !r.artifact_type.is_empty() {
                d["artifactType"] = r.artifact_type.into();
            }
            if let Ok(a @ Value::Object(_)) = serde_json::from_str(&r.annotations) {
                d["annotations"] = a;
            }
            Some(d)
        })
        .collect())
}

/// Records a pushed manifest that names a subject.
pub(super) async fn record(
    svc: &Service,
    repo: &Repo,
    image: &str,
    hex: &str,
    m: &docker::Manifest,
    size: usize,
) -> anyhow::Result<()> {
    let Some(subject) = &m.subject else {
        return Ok(());
    };
    let asset = svc
        .db
        .get_asset(repo.id, &manifest_path(image, hex))
        .await?
        .ok_or_else(|| anyhow::anyhow!("manifest sha256:{hex} vanished"))?;
    let annotations = m
        .annotations
        .as_ref()
        .map(Value::to_string)
        .unwrap_or_default();
    svc.db
        .put_referrer(
            asset.id,
            subject,
            &m.media_type,
            m.artifact_type.as_deref().unwrap_or_default(),
            size as i64,
            &annotations,
        )
        .await
}
