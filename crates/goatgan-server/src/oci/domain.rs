//! Choosing the repository by name or by `Host` (`settings.docker.domain`),
//! and where the token realm is.

use std::sync::Arc;

use axum::http::{header, HeaderMap};
use goatgan_formats::docker;

use crate::http::AppState;
use crate::service::Repo;

/// The origin the token realm is on, and the service name: `server.baseUrl`
/// (the request's host when it is not set), or the request's host when it is
/// a repository's Docker domain (a client using that name may not be able to
/// reach any other).
pub(super) fn realm(st: &AppState, headers: &HeaderMap) -> (String, String) {
    let host = request_host(headers);
    let base = st
        .svc
        .endpoint
        .configured_base_url()
        .unwrap_or_else(|| format!("http://{}", host.as_deref().unwrap_or("localhost")));
    let (scheme, authority) = base.split_once("://").unwrap_or(("http", &base));
    let authority = authority.split('/').next().unwrap_or_default();
    match host.filter(|h| domain_repo(st, h).is_some()) {
        Some(h) => (format!("{scheme}://{h}"), h),
        None => (base.clone(), authority.to_string()),
    }
}

/// The `Host` header, lower-cased.
pub(super) fn request_host(headers: &HeaderMap) -> Option<String> {
    let h = headers.get(header::HOST)?.to_str().ok()?.trim();
    (!h.is_empty()).then(|| h.to_ascii_lowercase())
}

/// The Docker repository whose `docker.domain` is `host` (`host` may carry a port).
pub(super) fn domain_repo(st: &AppState, host: &str) -> Option<Arc<Repo>> {
    let bare = host
        .rsplit_once(':')
        .filter(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        .map_or(host, |(h, _)| h);
    st.svc.repos().into_iter().find(|r| {
        r.format.name() == "docker"
            && r.settings.docker.as_ref().is_some_and(|d| {
                let d = d.domain.trim().to_ascii_lowercase();
                !d.is_empty() && (d == host || d == bare)
            })
    })
}

/// Whether the request's host is the domain of a disabled repository.
pub(super) fn disabled_domain(st: &AppState, headers: &HeaderMap) -> bool {
    request_host(headers)
        .and_then(|h| domain_repo(st, &h))
        .is_some_and(|r| !r.active)
}

/// Whether `d` is a host name with an optional port, as `docker.domain` takes.
pub fn valid_domain(d: &str) -> bool {
    let (host, port) = match d.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (d, None),
    };
    let port_ok =
        port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()));
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    port_ok && host.len() <= 253 && host.split('.').all(label_ok)
}

/// The repository and image a client's name (`<repository>/<image>`, or just
/// `<image>` on a Docker domain) stands for.
pub(crate) struct Target {
    pub repo: Arc<Repo>,
    /// The image within the repository.
    pub image: String,
    /// Chosen by the `Host` header rather than the name.
    pub domain: bool,
}

pub(crate) fn target(st: &AppState, headers: &HeaderMap, name: &str) -> Option<Target> {
    if let Some(repo) = request_host(headers).and_then(|h| domain_repo(st, &h)) {
        return docker::valid_name(name).then(|| Target {
            repo,
            image: name.to_string(),
            domain: true,
        });
    }
    let (repo_name, image) = name
        .split_once('/')
        .filter(|(_, i)| docker::valid_name(i))?;
    let repo = st
        .svc
        .repo(repo_name)
        .filter(|r| r.format.name() == "docker")?;
    Some(Target {
        repo,
        image: image.to_string(),
        domain: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains() {
        for ok in ["docker.example.com", "localhost:8443", "a-1.b"] {
            assert!(valid_domain(ok), "{ok}");
        }
        for bad in [
            "",
            "Docker.com",
            "-a.com",
            "a..b",
            "a.com:",
            "a.com:123456",
            "a/b",
            "a_b.com",
        ] {
            assert!(!valid_domain(bad), "{bad}");
        }
    }
}
