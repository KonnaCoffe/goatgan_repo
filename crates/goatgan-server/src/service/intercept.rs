//! Requests a format answers itself (NuGet service index, push, delete, ...).

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use goatgan_formats::{RepoAccess, Request, Resolver, Response};
use tokio_util::io::ReaderStream;

use super::cargo::Step;
use super::{Error, HostedAccess, Origin, Repo, Result, Service, Writer};
use crate::auth::Principal;
use crate::config::RepoKind;

/// Largest request body a format may receive (a package plus form framing).
pub const MAX_BODY: u64 = 600 << 20;

/// The parts of an HTTP request a format sees.
pub struct Incoming<'a> {
    pub method: &'a str,
    /// Request path below `/repository/{repo}/`, trailing `/` already trimmed.
    pub path: &'a str,
    pub query: &'a str,
    pub headers: Vec<(String, String)>,
    pub base_url: &'a str,
    pub username: &'a str,
    /// The authenticated caller, if any.
    pub user: Option<&'a Principal>,
}

impl Service {
    /// Offers the request to the repository's format. Hosted write requests are
    /// spooled to disk first and then run under the repository lock, like
    /// [`Service::put`]. `Ok(None)` = continue with the generic pipeline.
    /// The [`Origin`] says where the documents the format read came from.
    pub async fn intercept<S, E>(
        &self,
        r: &Arc<Repo>,
        inc: &Incoming<'_>,
        body: S,
    ) -> Result<Option<(Response, Origin)>>
    where
        S: Stream<Item = std::result::Result<Bytes, E>> + Unpin,
        E: Into<anyhow::Error>,
    {
        let write = !matches!(inc.method, "GET" | "HEAD");
        let hosted = r.kind == RepoKind::Hosted;
        let spooled = if write && hosted {
            let mut seen = 0u64;
            let limited = body.map(|c| {
                let c = c.map_err(Into::into)?;
                seen += c.len() as u64;
                anyhow::ensure!(seen <= MAX_BODY, "request body too large");
                Ok(c)
            });
            Some(
                self.spool(limited)
                    .await
                    .map_err(|e| Error::BadRequest(format!("reading body: {e}")))?,
            )
        } else {
            None
        };
        let access = HostedAccess {
            svc: self,
            repo: r,
            writer: Writer::Client {
                token: inc.user.is_some_and(|u| u.token_id.is_some()),
            },
        };
        let resolver = PipelineResolver {
            svc: self,
            repo: r,
            origin: Mutex::default(),
        };
        let req = Request {
            method: inc.method,
            path: inc.path,
            query: inc.query,
            headers: &inc.headers,
            body: spooled.as_ref().map(|s| -> &Path { &s.path }),
            base_url: inc.base_url,
            repo_name: &r.name,
            kind: r.kind.as_str(),
            username: inc.username,
            tmp_dir: &self.spool_dir,
            repo: hosted.then_some(&access as &dyn RepoAccess),
            get: &resolver,
        };
        let handled = {
            let _guard = match &spooled {
                Some(_) => Some(self.repo_locks.get(&r.id.to_string()).lock_owned().await),
                None => None,
            };
            let step = if r.format.name() == "cargo" {
                self.cargo_step(r, inc, req.body).await?
            } else {
                Step::Continue
            };
            match step {
                Step::Respond(resp) => Some(resp),
                Step::Continue => r.format.intercept(&req).await.map_err(format_error)?,
                Step::Publish(p) => {
                    let handled = r.format.intercept(&req).await.map_err(format_error)?;
                    if handled.as_ref().is_some_and(|h| h.status == 200) {
                        self.cargo_published(r, p, inc.user).await?;
                    }
                    handled
                }
            }
        };
        match (handled, spooled) {
            // An ordinary file upload: the body is already on disk.
            (None, Some(s)) if inc.method == "PUT" => {
                let f = tokio::fs::File::open(&s.path)
                    .await
                    .map_err(anyhow::Error::from)?;
                self.put(r, inc.path, ReaderStream::new(f), "upload")
                    .await?;
                let created = Response {
                    status: 201,
                    content_type: "text/plain".into(),
                    body: Vec::new(),
                };
                Ok(Some((created, Origin::default())))
            }
            (handled, _) => {
                let origin = resolver.origin.into_inner().unwrap_or_default();
                Ok(handled.map(|h| (h, origin)))
            }
        }
    }
}

/// A format's error, or the service error a [`HostedAccess`] write refused with.
fn format_error(e: anyhow::Error) -> Error {
    e.downcast().unwrap_or_else(Error::Internal)
}

/// Reads through cache, upstream and group merging, as a client GET would.
struct PipelineResolver<'a> {
    svc: &'a Service,
    repo: &'a Arc<Repo>,
    origin: Mutex<Origin>,
}

#[async_trait]
impl Resolver for PipelineResolver<'_> {
    async fn get(&self, asset_path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        match self.svc.get(self.repo, asset_path).await {
            Ok(s) => {
                let via = s.via.as_deref();
                self.origin.lock().unwrap().absorb(s.outcome, via);
                Ok(Some(s.into_bytes().await?))
            }
            Err(Error::NotFound) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

impl HostedAccess<'_> {
    pub(super) async fn exists_impl(&self, path: &str) -> anyhow::Result<bool> {
        Ok(self.svc.db.get_asset(self.repo.id, path).await?.is_some())
    }

    pub(super) async fn write_file_impl(&self, path: &str, file: &Path) -> anyhow::Result<()> {
        self.check_write(path)?;
        let f = tokio::fs::File::open(file).await?;
        let spooled = self.svc.spool(ReaderStream::new(f)).await?;
        let kind = self
            .repo
            .rules
            .matches(path)
            .map(|p| p.kind)
            .unwrap_or_default();
        self.svc
            .record(self.repo, path, &spooled, &kind, "upload", None, "", "")
            .await
    }
}
