//! What the OCI registry API (`crate::oci`) needs beyond the generic pipeline,
//! and the registry token handshake that upstream fetches use.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::{HeaderValue, AUTHORIZATION, WWW_AUTHENTICATE};

use super::{Error, Repo, Result, Service, Spooled};
use crate::config::{ProxySettings, RepoKind};
use crate::db::{Asset, NewAsset};

impl Service {
    /// A temporary file in the spool folder, for a chunked upload.
    pub fn oci_upload_file(&self) -> anyhow::Result<tempfile::TempPath> {
        Ok(tempfile::Builder::new()
            .prefix("oci-upload-")
            .tempfile_in(&self.spool_dir)?
            .into_temp_path())
    }

    /// Stores a finished chunked upload whose hash and size the caller computed.
    pub async fn oci_put_file(
        &self,
        r: &Arc<Repo>,
        p: &str,
        file: tempfile::TempPath,
        sha256: String,
        size: u64,
    ) -> Result<()> {
        let s = Spooled {
            path: file,
            sha256,
            size,
        };
        self.store(r, p, s, "upload", false).await
    }

    /// Points `p` in `r` at an asset stored elsewhere without copying bytes
    /// (cross-repository blob mount, digest alias of a cached tag).
    pub async fn oci_link(&self, r: &Repo, p: &str, src: &Asset) -> Result<()> {
        let pol = if r.kind == RepoKind::Hosted {
            self.check_put(r, p)?
        } else {
            r.rules.matches(p).ok_or_else(|| {
                Error::BadRequest(format!("path not allowed by {} rules", r.format.name()))
            })?
        };
        // A link shares the stored content, so both must be in one storage;
        // otherwise the client uploads the bytes.
        let same_storage = src.repo_id == r.id
            || self
                .repos()
                .iter()
                .any(|o| o.id == src.repo_id && o.storage == r.storage);
        if !same_storage {
            return Err(Error::NotFound);
        }
        if r.format
            .content_sha256(p)
            .is_some_and(|want| want != src.blob_sha256)
        {
            return Err(Error::BadRequest(format!(
                "content does not match digest of {p}"
            )));
        }
        let _g = self.blob_lock.lock().await;
        // The source may have been deleted (and its blob dropped) since the caller looked.
        let still = self.db.get_asset(src.repo_id, &src.path).await?;
        if still.is_none_or(|a| a.blob_sha256 != src.blob_sha256) {
            return Err(Error::NotFound);
        }
        let orphan = self
            .db
            .upsert_asset(&NewAsset {
                repo_id: r.id,
                path: p,
                blob_sha256: &src.blob_sha256,
                kind: &pol.kind,
                content_type: &src.content_type,
                size: src.size,
                origin: if r.kind == RepoKind::Proxy {
                    "proxy"
                } else {
                    "upload"
                },
                expires_at: None,
                etag: "",
                last_modified: "",
            })
            .await?;
        self.drop_blob(r, orphan).await;
        drop(_g);
        self.index_path(r, p).await;
        Ok(())
    }

    /// After a proxy served a manifest by tag, files it under its digest too,
    /// so pulls by digest (including offline ones) hit the cache.
    pub async fn oci_remember_digest(
        &self,
        r: &Repo,
        tag_path: &str,
        digest_path: &str,
    ) -> Result<()> {
        if r.kind != RepoKind::Proxy || self.db.get_asset(r.id, digest_path).await?.is_some() {
            return Ok(());
        }
        match self.db.get_asset(r.id, tag_path).await? {
            Some(tag) => self.oci_link(r, digest_path, &tag).await,
            None => Ok(()),
        }
    }

    /// Sends an upstream request. A registry that answers 401 with a Bearer
    /// challenge (Docker Hub, GHCR, Harbor, ...) gets a token from the
    /// challenge's realm, and the request is sent once more with it. A refusal
    /// of that second request counts as "not found".
    pub(super) async fn send_upstream(
        &self,
        req: reqwest::Request,
        up: &ProxySettings,
    ) -> anyhow::Result<reqwest::Response> {
        let retry = req.try_clone();
        let resp = self.http.execute(req).await?;
        if resp.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }
        let challenge = resp
            .headers()
            .get(WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .and_then(Challenge::parse);
        let (Some(mut retry), Some(ch)) = (retry, challenge) else {
            return Ok(resp);
        };
        // Only the upstream asks for its own password: a host it redirected
        // to would name a realm of its choosing.
        if resp.url().origin() != retry.url().origin() {
            return Ok(resp);
        }
        let token = self.registry_token(&ch, retry.url(), up).await?;
        retry.headers_mut().insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}"))?,
        );
        let resp = self.http.execute(retry).await?;
        if matches!(resp.status().as_u16(), 401 | 403) {
            // A token was issued but does not cover the repository: Docker Hub's
            // answer for a repository that does not exist (or is private).
            tracing::debug!(url = %resp.url(), status = %resp.status(), "registry refused the token");
            let missing = axum::http::Response::builder()
                .status(404)
                .body(Vec::<u8>::new())?;
            return Ok(reqwest::Response::from(missing));
        }
        Ok(resp)
    }

    async fn registry_token(
        &self,
        ch: &Challenge,
        upstream: &reqwest::Url,
        up: &ProxySettings,
    ) -> anyhow::Result<String> {
        let key = format!(
            "{}\0{}\0{}\0{}\0{}",
            upstream.origin().ascii_serialization(),
            ch.realm,
            ch.service,
            ch.scope,
            up.username
        );
        if let Some((t, until)) = TOKENS.lock().unwrap().get(&key) {
            if *until > Instant::now() {
                return Ok(t.clone());
            }
        }
        let mut url = reqwest::Url::parse(&ch.realm)?;
        anyhow::ensure!(
            matches!(url.scheme(), "http" | "https"),
            "token realm must be http(s): {}",
            ch.realm
        );
        {
            let mut q = url.query_pairs_mut();
            if !ch.service.is_empty() {
                q.append_pair("service", &ch.service);
            }
            if !ch.scope.is_empty() {
                q.append_pair("scope", &ch.scope);
            }
        }
        // Credentials go only to an https realm or back to the upstream host itself.
        let send_creds = !up.username.is_empty()
            && (url.scheme() == "https" || url.host_str() == upstream.host_str());
        let mut req = self
            .http
            .get(url)
            .header("User-Agent", concat!("goatgan/", env!("CARGO_PKG_VERSION")));
        if send_creds {
            req = req.basic_auth(&up.username, Some(&up.password));
        }
        let resp = req.send().await?;
        anyhow::ensure!(
            resp.status().is_success(),
            "registry token endpoint returned {}",
            resp.status()
        );
        let body = super::upstream::read_limited(resp, super::upstream::MAX_DOCUMENT).await?;
        let v: serde_json::Value = serde_json::from_slice(&body)?;
        let token = v["token"]
            .as_str()
            .or_else(|| v["access_token"].as_str())
            .filter(|t| !t.is_empty())
            .ok_or_else(|| anyhow::anyhow!("registry token endpoint returned no token"))?
            .to_string();
        let life = v["expires_in"].as_u64().unwrap_or(60).clamp(10, 3600);
        let until = Instant::now() + Duration::from_secs(life - 5);
        let mut cache = TOKENS.lock().unwrap();
        if cache.len() > 256 {
            let now = Instant::now();
            cache.retain(|_, (_, u)| *u > now);
        }
        cache.insert(key, (token.clone(), until));
        Ok(token)
    }
}

/// Upstream registry tokens by (realm, service, scope, user).
static TOKENS: LazyLock<Mutex<HashMap<String, (String, Instant)>>> =
    LazyLock::new(Default::default);

/// `WWW-Authenticate: Bearer realm="...",service="...",scope="..."`
#[derive(Debug, PartialEq, Eq)]
struct Challenge {
    realm: String,
    service: String,
    scope: String,
}

impl Challenge {
    fn parse(h: &str) -> Option<Self> {
        let (scheme, mut rest) = h.trim().split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return None;
        }
        let mut params = HashMap::new();
        loop {
            rest = rest.trim_start_matches([' ', ',']);
            let Some((key, after)) = rest.split_once('=') else {
                break;
            };
            let (value, next) = match after.strip_prefix('"') {
                Some(q) => {
                    let end = q.find('"')?;
                    (&q[..end], &q[end + 1..])
                }
                None => after.split_once(',').unwrap_or((after, "")),
            };
            params.insert(key.trim().to_ascii_lowercase(), value.to_string());
            rest = next;
        }
        Some(Challenge {
            realm: params.remove("realm")?,
            service: params.remove("service").unwrap_or_default(),
            scope: params.remove("scope").unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bearer_challenges() {
        let c = Challenge::parse(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull,push""#,
        )
        .unwrap();
        assert_eq!(c.realm, "https://auth.docker.io/token");
        assert_eq!(c.service, "registry.docker.io");
        assert_eq!(c.scope, "repository:library/alpine:pull,push");
        assert_eq!(
            Challenge::parse("bearer realm=http://h/t").unwrap().realm,
            "http://h/t"
        );
        assert!(Challenge::parse(r#"Basic realm="x""#).is_none());
        assert!(Challenge::parse(r#"Bearer service="x""#).is_none());
    }
}
