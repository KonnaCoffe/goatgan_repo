//! `server.listen` and `server.baseUrl` changed while the server runs, and the
//! firewall rule that lets other machines in (docs/architecture.md 8.2). The
//! console commands `server.setEndpoint`, `server.firewall` and
//! `server.setFirewall` and `/api/admin/server/*` all come here.

use std::sync::Arc;

use serde::Deserialize;

use super::{bad, OpResult};
use crate::endpoint::Current;
use crate::host::{firewall, listen_port};
use crate::service::Service;

/// The wanted values; `null`, empty or the file's value means the file's value.
#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetEndpoint {
    /// `host:port` or `:port`.
    #[serde(default)]
    pub listen: Option<String>,
    /// `http(s)://host[:port][/path]`, the address clients use.
    #[serde(default)]
    pub base_url: Option<String>,
}

/// A new `listen` is opened at once; the old address answers for ten more
/// seconds. Nothing changes if the new address cannot be opened.
pub async fn set_endpoint(svc: &Service, who: &str, s: SetEndpoint) -> OpResult<Arc<Current>> {
    let old = port(&svc.endpoint.get());
    let cur = svc
        .endpoint
        .update(&svc.db, who, s.listen, s.base_url)
        .await
        .map_err(bad)?;
    svc.audit(
        who,
        "server.endpoint",
        &format!("listen {}, baseUrl {}", cur.listen, cur.base_url),
    )
    .await;
    // A port rule that let the old port in moves to the new one.
    let new = port(&cur);
    if old != new {
        let moved = tokio::task::spawn_blocking(move || firewall::moved(old, new))
            .await
            .ok()
            .flatten();
        if let Some(note) = moved {
            tracing::info!("{note}");
            svc.audit(who, "server.firewall", &note).await;
        }
    }
    Ok(cur)
}

fn port(cur: &Current) -> u16 {
    listen_port(&cur.listen).unwrap_or(8081)
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> OpResult<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(anyhow::Error::from)?
        .map_err(|e| bad(format!("{e:#}")))
}

/// Whether other machines may connect through the firewall on the listen port.
pub async fn firewall_status(svc: &Service) -> OpResult<firewall::Status> {
    let port = port(&svc.endpoint.get());
    blocking(move || Ok(firewall::status(port))).await
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetFirewall {
    /// `true` adds the rule, `false` removes it.
    pub allow: bool,
}

/// Adds or removes the rule: for goatgan.exe on Windows, for the listen port
/// in firewalld or ufw on Linux. Needs the administrator rights the installed
/// service has.
pub async fn set_firewall(svc: &Service, who: &str, s: SetFirewall) -> OpResult<firewall::Status> {
    let port = port(&svc.endpoint.get());
    let st = blocking(move || {
        if s.allow {
            firewall::allow(port)
        } else {
            firewall::remove(port)
        }
    })
    .await?;
    let what = if st.scope == "program" {
        "goatgan".to_string()
    } else {
        format!("{port}/tcp")
    };
    let verb = if st.allowed { "allow" } else { "remove" };
    svc.audit(
        who,
        "server.firewall",
        &format!("{verb} {what} ({})", st.firewall),
    )
    .await;
    Ok(st)
}
