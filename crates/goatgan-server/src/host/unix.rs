//! Unix: signals and the systemd notification protocol.
//!
//! The process never forks into the background; systemd (or the shell) owns it.

use std::os::unix::net::UnixDatagram;
use std::sync::Arc;
use std::time::Duration;

use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::Supervisor;
use crate::config::Config;
use crate::service::Service;

/// Raised by SIGHUP. The handler is installed before the service exists (a
/// SIGHUP would otherwise end the process); a signal during start-up leaves
/// one permit, so it is acted on once [`reload_on_hangup`] runs.
static HANGUP: Notify = Notify::const_new();

/// Sends a state line to `$NOTIFY_SOCKET` (sd_notify(3)). Without systemd
/// (no socket in the environment) it does nothing and returns `Ok(false)`.
pub fn sd_notify(state: &str) -> std::io::Result<bool> {
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return Ok(false);
    };
    let sock = UnixDatagram::unbound()?;
    let bytes = path.as_encoded_bytes();
    if let Some(name) = bytes.strip_prefix(b"@") {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            let addr = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
            sock.send_to_addr(state.as_bytes(), &addr)?;
            return Ok(true);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            return Err(std::io::Error::other("abstract sockets need Linux"));
        }
    }
    sock.send_to(state.as_bytes(), std::path::Path::new(&path))?;
    Ok(true)
}

/// Watchdog interval requested by systemd for this process, if any.
fn watchdog_interval() -> Option<Duration> {
    let usec: u64 = std::env::var("WATCHDOG_USEC").ok()?.parse().ok()?;
    if let Ok(pid) = std::env::var("WATCHDOG_PID") {
        if pid.parse::<u32>().ok()? != std::process::id() {
            return None;
        }
    }
    Some(Duration::from_micros(usec))
}

struct Systemd {
    stop: CancellationToken,
}

impl Supervisor for Systemd {
    fn ready(&self, addr: &str) {
        if let Err(e) = sd_notify(&format!(
            "READY=1\nSTATUS=Listening on {addr}\nMAINPID={}",
            std::process::id()
        )) {
            tracing::warn!(err = %e, "sd_notify READY failed");
        }
        if let Some(every) = watchdog_interval() {
            let stop = self.stop.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(every / 2);
                loop {
                    tokio::select! {
                        _ = tick.tick() => { let _ = sd_notify("WATCHDOG=1"); }
                        _ = stop.cancelled() => return,
                    }
                }
            });
        }
    }

    fn stopping(&self) {
        let _ = sd_notify("STOPPING=1\nSTATUS=Draining in-flight requests");
    }
}

/// Cancels `token` on SIGTERM or SIGINT. SIGHUP asks for `rules.reload`.
pub fn spawn_signal_handler(token: CancellationToken) -> std::io::Result<()> {
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = term.recv() => { tracing::info!("SIGTERM received"); break; }
                _ = int.recv() => { tracing::info!("SIGINT received"); break; }
                _ = hup.recv() => {
                    tracing::info!("SIGHUP received, reloading rule sets");
                    HANGUP.notify_one();
                }
            }
        }
        token.cancel();
    });
    Ok(())
}

/// Runs `rules.reload` (audit user `system`) for every SIGHUP until `stop`.
/// A failed reload keeps the previous rule sets and is logged.
pub async fn reload_on_hangup(svc: Arc<Service>, stop: CancellationToken) {
    loop {
        tokio::select! {
            _ = HANGUP.notified() => {}
            _ = stop.cancelled() => return,
        }
        match crate::ops::rules::reload(&svc, crate::ops::rules::SYSTEM).await {
            Ok(r) => tracing::info!(custom = ?r.custom, repos = r.repos, "SIGHUP reload done"),
            Err(e) => tracing::error!(
                code = e.code.as_str(),
                err = %e.message,
                "SIGHUP reload failed, keeping the previous rule sets"
            ),
        }
    }
}

/// `goatgan run` and `goatgan service run` on Unix: same process, systemd-aware.
pub async fn run(cfg: Config) -> anyhow::Result<()> {
    let token = CancellationToken::new();
    spawn_signal_handler(token.clone())?;
    let res = super::serve(
        &cfg,
        token.clone(),
        &Systemd {
            stop: token.clone(),
        },
    )
    .await;
    if let Err(e) = &res {
        let _ = sd_notify(&format!("STATUS=Failed: {e}\nERRNO=1"));
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_writes_to_socket_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify.sock");
        let server = UnixDatagram::bind(&path).unwrap();
        // Only this test touches NOTIFY_SOCKET.
        std::env::set_var("NOTIFY_SOCKET", &path);
        assert!(sd_notify("READY=1").unwrap());
        std::env::remove_var("NOTIFY_SOCKET");
        let mut buf = [0u8; 64];
        let n = server.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
        assert!(!sd_notify("READY=1").unwrap(), "no socket, no-op");
    }
}
