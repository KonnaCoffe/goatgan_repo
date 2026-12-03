//! The registry's token exchange (`GET /v2/token`).
//!
//! A request without usable credentials gets `401` with
//! `WWW-Authenticate: Bearer realm="<baseUrl>/v2/token",service=...,scope=...`.
//! The client calls the realm with Basic credentials (password or `goatgan_`
//! token) and sends what it gets back as `Authorization: Bearer <token>`.
//!
//! Issued tokens are not stored: they are signed claims (HMAC-SHA256 with a
//! key made at start-up) that live [`TOKEN_LIFE`] seconds, so a restart
//! invalidates them and clients fetch a new one on their next command. Each
//! request still checks the user's current role and, for a login with a
//! `goatgan_` token, that this token still exists: a token's rights are the
//! user's rights ∩ the scope it was issued for.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{error, internal, Target};
use crate::auth::{Access, Principal};
use crate::db::now_unix;
use crate::http::AppState;
use crate::permissions::parse_stored;
use crate::service::Repo;

/// Seconds an issued token is valid (as Docker Hub's).
pub const TOKEN_LIFE: i64 = 300;

const PREFIX: &str = "oci.";

static KEY: LazyLock<[u8; 32]> = LazyLock::new(|| {
    let mut k = [0u8; 32];
    getrandom::fill(&mut k).expect("system random source");
    k
});

/// Access to one repository that a token carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub repo: i64,
    pub write: bool,
}

impl Grant {
    pub fn allows(&self, repo: i64, need: Access) -> bool {
        self.repo == repo && (need == Access::Read || (need == Access::Write && self.write))
    }
}

/// What a token says. `user` is absent for an anonymous token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<(i64, String)>,
    /// The `goatgan_` token the client logged in with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<i64>,
    #[serde(default)]
    pub grants: Vec<Grant>,
    pub exp: i64,
}

fn mac(msg: &[u8]) -> Vec<u8> {
    // HMAC-SHA256 (RFC 2104); the key is one block or shorter.
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for (i, k) in KEY.iter().enumerate() {
        ipad[i] ^= k;
        opad[i] ^= k;
    }
    let inner = Sha256::new()
        .chain_update(ipad)
        .chain_update(msg)
        .finalize();
    Sha256::new()
        .chain_update(opad)
        .chain_update(inner)
        .finalize()
        .to_vec()
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

pub fn sign(c: &Claims) -> String {
    let body = b64().encode(serde_json::to_vec(c).unwrap_or_default());
    let sig = b64().encode(mac(body.as_bytes()));
    format!("{PREFIX}{body}.{sig}")
}

/// Whether `t` looks like one of our tokens (as opposed to a `goatgan_` one).
pub fn is_ours(t: &str) -> bool {
    t.starts_with(PREFIX)
}

/// The claims of a valid, unexpired token.
pub fn verify(t: &str, now: i64) -> Option<Claims> {
    let (body, sig) = t.strip_prefix(PREFIX)?.split_once('.')?;
    let sig = b64().decode(sig).ok()?;
    let want = mac(body.as_bytes());
    let same =
        sig.len() == want.len() && sig.iter().zip(&want).fold(0, |d, (a, b)| d | (a ^ b)) == 0;
    if !same {
        return None;
    }
    let c: Claims = serde_json::from_slice(&b64().decode(body).ok()?).ok()?;
    (c.exp > now).then_some(c)
}

/// The principal behind a token's claims, as the user is now. `None` when the
/// user or the `goatgan_` token it came from is gone (or expired).
pub async fn principal(st: &AppState, c: &Claims) -> anyhow::Result<Option<Principal>> {
    let Some((id, name)) = &c.user else {
        return Ok(None);
    };
    let Some(u) = st.svc.db.user_by_name(name).await?.filter(|u| u.id == *id) else {
        return Ok(None);
    };
    let scopes = match c.via {
        None => None,
        Some(tid) => match st.svc.db.token(tid).await? {
            Some(t) if t.user_id == u.id && t.expires_at.is_none_or(|e| e > now_unix()) => {
                Some(parse_stored(&t.scopes).unwrap_or_default())
            }
            _ => return Ok(None),
        },
    };
    Ok(Some(Principal {
        user_id: u.id,
        username: u.username,
        role: u.role,
        scopes,
        token_id: c.via,
        session_id: None,
    }))
}

/// `repository:<name>:<actions>` → the name and whether it asks to write.
fn parse_scope(s: &str) -> Option<(&str, bool)> {
    let (name, actions) = s.strip_prefix("repository:")?.rsplit_once(':')?;
    if name.is_empty() {
        return None;
    }
    let mut any = false;
    let mut write = false;
    for a in actions.split(',').map(str::trim) {
        match a {
            "pull" => any = true,
            "push" | "delete" | "*" => (any, write) = (true, true),
            _ => {}
        }
    }
    any.then_some((name, write))
}

#[derive(Serialize)]
struct Issued {
    token: String,
    access_token: String,
    expires_in: i64,
}

fn refused() -> Response {
    let mut r = error(
        StatusCode::UNAUTHORIZED,
        "UNAUTHORIZED",
        "the credentials were not accepted",
    );
    r.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        header::HeaderValue::from_static("Basic realm=\"goatgan\""),
    );
    r
}

/// `GET /v2/token?service=...&scope=repository:<name>:pull,push`.
pub async fn token(State(st): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    if super::domain::disabled_domain(&st, &headers) {
        return super::disabled();
    }
    let query: Vec<(String, String)> = Query::try_from_uri(&uri).map(|q| q.0).unwrap_or_default();
    // Logged-out podman/skopeo send an empty Basic login: an anonymous token.
    let anonymous = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| v.trim() == "Basic Og==");
    let user = if anonymous {
        None
    } else {
        // Basic (password or goatgan_ token) through the shared check, so
        // wrong passwords are throttled. Our own tokens are not accepted here.
        match crate::http::principal(&st.svc, &headers).await {
            Ok(u) => u,
            Err(r) if r.status() == StatusCode::UNAUTHORIZED => return refused(),
            Err(r) => return r,
        }
    };
    let mut grants: HashMap<i64, bool> = HashMap::new();
    if let Some(u) = &user {
        let scopes = query
            .iter()
            .filter(|(k, _)| k == "scope")
            .flat_map(|(_, v)| v.split_whitespace());
        for (name, write) in scopes.filter_map(parse_scope) {
            let Some(Target { repo, .. }) = super::target(&st, &headers, name) else {
                continue;
            };
            match granted(&st, u, &repo, write).await {
                Ok(Some(w)) => {
                    let e = grants.entry(repo.id).or_default();
                    *e |= w;
                }
                Ok(None) => {}
                Err(e) => return internal(e),
            }
        }
    }
    let claims = Claims {
        user: user.as_ref().map(|u| (u.user_id, u.username.clone())),
        via: user.as_ref().and_then(|u| u.token_id),
        grants: grants
            .into_iter()
            .map(|(repo, write)| Grant { repo, write })
            .collect(),
        exp: now_unix() + TOKEN_LIFE,
    };
    tracing::debug!(user = ?claims.user, grants = ?claims.grants, "issued registry token");
    let t = sign(&claims);
    (
        [(header::CACHE_CONTROL, "no-store")],
        axum::Json(json!(Issued {
            token: t.clone(),
            access_token: t,
            expires_in: TOKEN_LIFE,
        })),
    )
        .into_response()
}

/// What `u` may do in `repo` within what was asked: `Some(true)` write,
/// `Some(false)` read, `None` nothing.
async fn granted(
    st: &AppState,
    u: &Principal,
    repo: &Arc<Repo>,
    write: bool,
) -> anyhow::Result<Option<bool>> {
    if !repo.active {
        return Ok(None);
    }
    if write && u.can(&st.svc.db, repo.id, Access::Write).await? {
        return Ok(Some(true));
    }
    Ok(u.can(&st.svc.db, repo.id, Access::Read)
        .await?
        .then_some(false))
}

/// The scope a challenge names for `name` (the client's spelling).
pub fn scope(name: &str, need: Access) -> String {
    let actions = if need == Access::Read {
        "pull"
    } else {
        "pull,push"
    };
    format!("repository:{name}:{actions}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_and_verifies() {
        let c = Claims {
            user: Some((1, "admin".into())),
            via: Some(4),
            grants: vec![Grant {
                repo: 2,
                write: false,
            }],
            exp: 1_000,
        };
        let t = sign(&c);
        assert!(is_ours(&t) && !t.starts_with(crate::auth::TOKEN_PREFIX));
        assert_eq!(verify(&t, 999), Some(c.clone()));
        assert_eq!(verify(&t, 1_000), None, "expired");
        let (body, sig) = t.rsplit_once('.').unwrap();
        let forged = Claims { exp: 9_999, ..c };
        let forged = format!(
            "{PREFIX}{}.{sig}",
            b64().encode(serde_json::to_vec(&forged).unwrap())
        );
        assert_eq!(verify(&forged, 0), None);
        assert_eq!(verify(&format!("{body}.x"), 0), None);
        assert_eq!(verify("oci.", 0), None);
    }

    #[test]
    fn scopes() {
        assert_eq!(
            parse_scope("repository:hub/library/alpine:pull,push"),
            Some(("hub/library/alpine", true))
        );
        assert_eq!(parse_scope("repository:a/b:pull"), Some(("a/b", false)));
        assert_eq!(parse_scope("repository:a/b:delete"), Some(("a/b", true)));
        for bad in [
            "",
            "registry:catalog:*",
            "repository:a",
            "repository::pull",
            "repository:a:x",
        ] {
            assert_eq!(parse_scope(bad), None, "{bad}");
        }
        let g = Grant {
            repo: 1,
            write: false,
        };
        assert!(
            g.allows(1, Access::Read) && !g.allows(1, Access::Write) && !g.allows(2, Access::Read)
        );
        assert_eq!(scope("r/app", Access::Write), "repository:r/app:pull,push");
    }
}
