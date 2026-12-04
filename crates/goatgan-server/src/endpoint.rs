//! Where the server listens (`server.listen`) and the address clients use for
//! it (`server.baseUrl`). The configuration file gives both; the console can
//! change them while the server runs. Changes are kept in the database
//! (`server_settings`) and win over the file until they are reset.
//!
//! Everything that needs the address reads it here at the time of use: the
//! console's allowed origin, secure cookies, npm web login, the OCI token
//! realm, reset mail links and bundle sources.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::config::ServerConfig;
use crate::db::Db;

const LISTEN: &str = "listen";
const BASE_URL: &str = "baseUrl";

/// The address in effect, and where each part comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Current {
    pub listen: String,
    pub base_url: String,
    /// Neither the file nor the console set `baseUrl`: it is
    /// `http(s)://localhost:<port>`, good for this machine only.
    pub base_url_guessed: bool,
    pub listen_changed: bool,
    pub base_url_changed: bool,
    /// The file's values; `fileBaseUrl` is empty when the file has none.
    pub file_listen: String,
    pub file_base_url: String,
}

/// A listener bound for a new `listen`, handed to the serving loop.
pub type Rebind = TcpListener;

pub struct Endpoint {
    cur: RwLock<Arc<Current>>,
    /// One change at a time: bind, store, publish.
    change: tokio::sync::Mutex<()>,
    rebind: OnceLock<mpsc::Sender<Rebind>>,
    /// `server.tls` is set: the guessed base URL is `https`.
    tls: AtomicBool,
}

impl Default for Endpoint {
    fn default() -> Self {
        let server = ServerConfig::default();
        Self {
            cur: RwLock::new(Arc::new(compute("http", &server.listen, "", None, None))),
            change: tokio::sync::Mutex::new(()),
            rebind: OnceLock::new(),
            tls: AtomicBool::new(false),
        }
    }
}

impl Endpoint {
    /// The file's values, then the console's changes kept in the database.
    pub async fn configure(&self, server: &ServerConfig, db: &Db) -> anyhow::Result<()> {
        let file_base_url = if server.base_url_guessed {
            String::new()
        } else {
            server.base_url.trim_end_matches('/').to_string()
        };
        let listen = db.server_setting(LISTEN).await?;
        let base = db.server_setting(BASE_URL).await?;
        self.tls.store(server.tls.is_some(), Ordering::Relaxed);
        let cur = compute(
            server.scheme(),
            &server.listen,
            &file_base_url,
            listen,
            base,
        );
        *self.cur.write().unwrap() = Arc::new(cur);
        Ok(())
    }

    pub fn get(&self) -> Arc<Current> {
        self.cur.read().unwrap().clone()
    }

    pub fn base_url(&self) -> String {
        self.get().base_url.clone()
    }

    /// `baseUrl` when the file or the console set it; `None` for the localhost guess.
    pub fn configured_base_url(&self) -> Option<String> {
        let c = self.get();
        (!c.base_url_guessed).then(|| c.base_url.clone())
    }

    /// The serving loop takes listeners for a new `listen` from here.
    pub fn set_rebinder(&self, tx: mpsc::Sender<Rebind>) {
        let _ = self.rebind.set(tx);
    }

    /// Validates and applies a change while the server runs. `None` (or the
    /// file's value) means the file's value. A new `listen` is bound before
    /// anything is stored, so a port that cannot be opened changes nothing.
    pub async fn update(
        &self,
        db: &Db,
        by: &str,
        listen: Option<String>,
        base_url: Option<String>,
    ) -> Result<Arc<Current>, String> {
        self.change(db, by, listen, base_url, true).await
    }

    /// Validates and stores a change without listening on it: for
    /// `goatgan setup`, where a running server applies it at its next start.
    pub async fn store(
        &self,
        db: &Db,
        by: &str,
        listen: Option<String>,
        base_url: Option<String>,
    ) -> Result<Arc<Current>, String> {
        self.change(db, by, listen, base_url, false).await
    }

    /// Checks values without changing anything.
    pub fn check(&self, listen: Option<&str>, base_url: Option<&str>) -> Result<(), String> {
        if let Some(l) = listen.map(str::trim).filter(|l| !l.is_empty()) {
            check_listen(l)?;
        }
        if let Some(b) = base_url.map(str::trim).filter(|b| !b.is_empty()) {
            check_base_url(b.trim_end_matches('/'))?;
        }
        Ok(())
    }

    async fn change(
        &self,
        db: &Db,
        by: &str,
        listen: Option<String>,
        base_url: Option<String>,
        live: bool,
    ) -> Result<Arc<Current>, String> {
        let _one = self.change.lock().await;
        let old = self.get();
        let listen = listen
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && *l != old.file_listen);
        let base_url = base_url
            .map(|b| b.trim().trim_end_matches('/').to_string())
            .filter(|b| !b.is_empty() && *b != old.file_base_url);
        self.check(listen.as_deref(), base_url.as_deref())?;
        let scheme = if self.tls.load(Ordering::Relaxed) {
            "https"
        } else {
            "http"
        };
        let new = compute(
            scheme,
            &old.file_listen,
            &old.file_base_url,
            listen.clone(),
            base_url.clone(),
        );
        let bound = if live && new.listen != old.listen {
            let tx = self
                .rebind
                .get()
                .ok_or("this server cannot change its listen address while running")?;
            let addr = listen_addr(&new.listen);
            let l = TcpListener::bind(&addr)
                .await
                .map_err(|e| format!("cannot listen on {addr}: {e}"))?;
            Some((tx.clone(), l))
        } else {
            None
        };
        let stored = async {
            db.set_server_setting(LISTEN, listen.as_deref(), by).await?;
            db.set_server_setting(BASE_URL, base_url.as_deref(), by)
                .await
        };
        stored
            .await
            .map_err(|e| format!("store server settings: {e:#}"))?;
        let new = Arc::new(new);
        *self.cur.write().unwrap() = new.clone();
        if let Some((tx, l)) = bound {
            tx.send(l)
                .await
                .map_err(|_| "the server is stopping".to_string())?;
        }
        Ok(new)
    }
}

fn compute(
    scheme: &str,
    file_listen: &str,
    file_base_url: &str,
    listen: Option<String>,
    base_url: Option<String>,
) -> Current {
    let listen_changed = listen.is_some();
    let base_url_changed = base_url.is_some();
    let listen = listen.unwrap_or_else(|| file_listen.to_string());
    let base_url = base_url.unwrap_or_else(|| file_base_url.to_string());
    let (base_url, base_url_guessed) = if base_url.is_empty() {
        (format!("{scheme}://localhost:{}", port_of(&listen)), true)
    } else {
        (base_url, false)
    };
    Current {
        listen,
        base_url,
        base_url_guessed,
        listen_changed,
        base_url_changed,
        file_listen: file_listen.to_string(),
        file_base_url: file_base_url.to_string(),
    }
}

/// `:8081` → `0.0.0.0:8081`; anything else as written.
pub fn listen_addr(listen: &str) -> String {
    if listen.starts_with(':') {
        format!("0.0.0.0{listen}")
    } else {
        listen.to_string()
    }
}

fn port_of(listen: &str) -> &str {
    listen.rsplit(':').next().unwrap_or("8081")
}

/// `:8081`, `0.0.0.0:8081`, `127.0.0.1:8081`, `[::]:8081`.
fn check_listen(l: &str) -> Result<(), String> {
    let Some((host, port)) = l.rsplit_once(':') else {
        return Err("listen: write host:port or :port, like :8081".into());
    };
    match port.parse::<u16>() {
        Ok(p) if p > 0 => {}
        _ => return Err(format!("listen: {port:?} is not a port (1-65535)")),
    }
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if !host.is_empty() && host.parse::<std::net::IpAddr>().is_err() && host != "localhost" {
        return Err(format!("listen: {host:?} is not an IP address"));
    }
    Ok(())
}

/// An `http` or `https` URL with a host and nothing after the path.
fn check_base_url(b: &str) -> Result<(), String> {
    let u = reqwest::Url::parse(b).map_err(|e| format!("baseUrl: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err("baseUrl: use http:// or https://".into());
    }
    if u.host_str().is_none_or(str::is_empty) {
        return Err("baseUrl: a host name is required".into());
    }
    if u.query().is_some() || u.fragment().is_some() || !u.username().is_empty() {
        return Err("baseUrl: no query, fragment or user name".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guess_follows_the_port() {
        let c = compute("http", ":8081", "", Some(":9090".into()), None);
        assert_eq!(c.base_url, "http://localhost:9090");
        assert!(c.base_url_guessed && c.listen_changed && !c.base_url_changed);
        let c = compute("http", ":8081", "https://repo.example.com", None, None);
        assert_eq!(c.base_url, "https://repo.example.com");
        assert!(!c.base_url_guessed);
        let c = compute("https", ":8443", "", None, None);
        assert_eq!(c.base_url, "https://localhost:8443");
    }

    #[test]
    fn listen_values() {
        for ok in [
            ":8081",
            "0.0.0.0:80",
            "127.0.0.1:9000",
            "[::]:443",
            "localhost:1",
        ] {
            assert_eq!(check_listen(ok), Ok(()), "{ok}");
        }
        for bad in ["8081", ":0", ":70000", "example.com:80", ":http"] {
            assert!(check_listen(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn base_url_values() {
        for ok in [
            "http://localhost:8081",
            "https://repo.example.com",
            "https://x.example/goatgan",
        ] {
            assert_eq!(check_base_url(ok), Ok(()), "{ok}");
        }
        for bad in [
            "repo.example.com",
            "ftp://x",
            "https://x?a=1",
            "https://u@x",
            "http://",
        ] {
            assert!(check_base_url(bad).is_err(), "{bad}");
        }
    }
}
