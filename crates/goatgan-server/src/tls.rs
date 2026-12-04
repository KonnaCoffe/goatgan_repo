//! HTTPS on `server.listen` (`server.tls`, docs/architecture.md 8.2).
//!
//! The certificate chain and key are PEM files. A task looks at their
//! modification times every `reloadCheck` and swaps in the new pair when they
//! change; a pair that does not load (half-written, key and certificate that
//! do not match) is logged and the current one stays.
//!
//! [`listen`] wraps a bound TCP listener for `axum::serve`. Handshakes run in
//! their own tasks, so a slow client does not hold up the others.

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::server::TlsStream;
use tokio_util::sync::CancellationToken;

use crate::config::TlsConfig;

/// How long a client has to finish the handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The loaded certificate and what serves it.
pub struct Tls {
    resolver: Arc<Reloading>,
    acceptor: tokio_rustls::TlsAcceptor,
    reload_check: Duration,
}

impl Tls {
    /// Reads the files. A server with `server.tls` does not start without them.
    pub fn load(cfg: &TlsConfig) -> anyhow::Result<Self> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let key = read_pair(&cfg.cert, &cfg.key, &provider)?;
        let resolver = Arc::new(Reloading {
            current: RwLock::new(Arc::new(key)),
            cert: cfg.cert.clone(),
            key: cfg.key.clone(),
            stamp: Mutex::new(stamp(&cfg.cert, &cfg.key)),
            provider: provider.clone(),
        });
        let mut server = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("TLS protocol versions")?
            .with_no_client_auth()
            .with_cert_resolver(resolver.clone());
        server.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            resolver,
            acceptor: tokio_rustls::TlsAcceptor::from(Arc::new(server)),
            reload_check: cfg.reload_check,
        })
    }

    /// Checks the files every `reloadCheck` until `stop`.
    pub fn spawn_reloader(&self, stop: CancellationToken) {
        let r = self.resolver.clone();
        let every = self.reload_check;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.tick().await;
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tick.tick() => {}
                }
                let r = r.clone();
                let _ = tokio::task::spawn_blocking(move || r.reload_if_changed()).await;
            }
        });
    }

    /// The certificate in use, for tests and logs.
    pub fn current(&self) -> Arc<CertifiedKey> {
        self.resolver.current.read().unwrap().clone()
    }
}

/// Serves the current pair, which [`Reloading::reload_if_changed`] replaces.
struct Reloading {
    current: RwLock<Arc<CertifiedKey>>,
    cert: PathBuf,
    key: PathBuf,
    /// Modification times of the two files when last read.
    stamp: Mutex<(Option<SystemTime>, Option<SystemTime>)>,
    provider: Arc<CryptoProvider>,
}

impl std::fmt::Debug for Reloading {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reloading")
            .field("cert", &self.cert)
            .field("key", &self.key)
            .finish()
    }
}

impl ResolvesServerCert for Reloading {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current.read().unwrap().clone())
    }
}

impl Reloading {
    fn reload_if_changed(&self) {
        let now = stamp(&self.cert, &self.key);
        {
            let mut last = self.stamp.lock().unwrap();
            if *last == now {
                return;
            }
            *last = now;
        }
        match read_pair(&self.cert, &self.key, &self.provider) {
            Ok(k) => {
                *self.current.write().unwrap() = Arc::new(k);
                tracing::info!(cert = %self.cert.display(), "TLS certificate reloaded");
            }
            Err(e) => {
                tracing::warn!(err = format!("{e:#}"), "TLS certificate files changed but do not load; keeping the current certificate");
            }
        }
    }
}

fn stamp(cert: &Path, key: &Path) -> (Option<SystemTime>, Option<SystemTime>) {
    let m = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    (m(cert), m(key))
}

fn read_pair(cert: &Path, key: &Path, provider: &CryptoProvider) -> anyhow::Result<CertifiedKey> {
    let chain = CertificateDer::pem_file_iter(cert)
        .and_then(|it| it.collect::<Result<Vec<_>, _>>())
        .with_context(|| format!("server.tls.cert {}", cert.display()))?;
    anyhow::ensure!(
        !chain.is_empty(),
        "server.tls.cert {}: no certificate in the file",
        cert.display()
    );
    let der = PrivateKeyDer::from_pem_file(key)
        .with_context(|| format!("server.tls.key {}", key.display()))?;
    let signing = provider
        .key_provider
        .load_private_key(der)
        .with_context(|| format!("server.tls.key {}: unsupported key", key.display()))?;
    let ck = CertifiedKey::new(chain, signing);
    ck.keys_match().with_context(|| {
        format!(
            "server.tls.key {} does not belong to the certificate {}",
            key.display(),
            cert.display()
        )
    })?;
    Ok(ck)
}

/// A TCP listener whose connections arrive after the TLS handshake.
pub struct TlsListener {
    rx: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
}

/// Accepts on `tcp` until `stop`, handing finished handshakes to the server.
pub fn listen(tcp: TcpListener, tls: &Tls, stop: CancellationToken) -> io::Result<TlsListener> {
    let local = tcp.local_addr()?;
    let (tx, rx) = mpsc::channel(64);
    let acceptor = tls.acceptor.clone();
    tokio::spawn(async move {
        loop {
            let (stream, peer) = tokio::select! {
                _ = stop.cancelled() => return,
                r = tcp.accept() => match r {
                    Ok(c) => c,
                    Err(e) => {
                        // Out of file descriptors and the like: wait, as axum does.
                        tracing::debug!(err = %e, "accept");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                },
            };
            let acceptor = acceptor.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                    Ok(Ok(s)) => {
                        let _ = tx.send((s, peer)).await;
                    }
                    Ok(Err(e)) => tracing::debug!(%peer, err = %e, "TLS handshake"),
                    Err(_) => tracing::debug!(%peer, "TLS handshake timed out"),
                }
            });
        }
    });
    Ok(TlsListener { rx, local })
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(c) => c,
            // The accept task ended: the server is stopping.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local)
    }
}
