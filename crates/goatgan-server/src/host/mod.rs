//! Running Goatgan Repo under an OS service manager or in the foreground.
//!
//! Every stop request (SIGTERM/SIGINT, Windows Stop/Shutdown/Preshutdown) is
//! turned into one [`CancellationToken`]; [`serve`] drains in-flight requests
//! for `server.shutdownTimeout`, closes the database and returns.

use std::future::IntoFuture;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::config::Config;

pub mod eventlog;
pub mod firewall;
pub mod systemd;
#[cfg(unix)]
pub mod unix;
pub mod update;
#[cfg(windows)]
pub mod windows;

/// systemd unit name (Linux).
pub const UNIT_NAME: &str = "goatgan";
/// Service name in the Windows service control manager.
pub const WINDOWS_SERVICE_NAME: &str = "Goatgan";
pub const DISPLAY_NAME: &str = "Goatgan Repo";
/// Folder under `%ProgramData%` for configuration, data and logs on Windows.
/// Not the bare service name: the MSI rewrites this folder's ACL, so it must
/// not land on another product's folder (docs/architecture.md 8.4).
pub const WINDOWS_DIR_NAME: &str = "Goatgan Repo";
pub const DESCRIPTION: &str =
    "Goatgan Repo artifact repository (Maven, npm, NuGet proxy and hosting)";

/// Lifecycle callbacks for the service manager in charge.
pub trait Supervisor: Send + Sync {
    /// The listener is bound and requests are being served.
    fn ready(&self, _addr: &str) {}
    /// A stop was requested; draining has begun.
    fn stopping(&self) {}
    /// Called about every second while draining (Windows raises its checkpoint).
    fn draining(&self) {}
}

pub struct NoSupervisor;
impl Supervisor for NoSupervisor {}

/// Platform default location of the configuration file.
pub fn default_config_path() -> Option<PathBuf> {
    if cfg!(target_os = "linux") {
        Some(PathBuf::from("/etc/goatgan/goatgan.yaml"))
    } else if cfg!(windows) {
        Some(program_data().join(WINDOWS_DIR_NAME).join("goatgan.yaml"))
    } else {
        None
    }
}

/// Platform default data directory for an installed service.
pub fn default_data_dir() -> PathBuf {
    if cfg!(windows) {
        program_data().join(WINDOWS_DIR_NAME).join("data")
    } else {
        PathBuf::from("/var/lib/goatgan")
    }
}

pub fn program_data() -> PathBuf {
    std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from)
}

/// `--config` (or `GOATGAN_CONFIG`, via clap) → the platform default if it exists → none.
pub fn resolve_config(cli: Option<PathBuf>) -> Option<PathBuf> {
    cli.or_else(|| default_config_path().filter(|p| p.is_file()))
}

/// The configuration `goatgan service install` writes when none exists.
/// Paths are single-quoted YAML so Windows backslashes stay literal.
pub fn default_config_yaml(data_dir: &Path, listen: &str) -> String {
    let data = data_dir.display().to_string().replace('\'', "''");
    format!(
        r#"# Goatgan Repo configuration. Relative paths are relative to this file.
server:
  listen: "{listen}"
  # baseUrl: "https://repo.example.com"   # external URL when behind a reverse proxy
  # trustedProxies: ["10.0.0.5"]          # proxies whose X-Forwarded-For names the client
  shutdownTimeout: 30s
data:
  dir: '{data}'
# database:             # SQLite in data.dir when not set
#   url: "postgres://goatgan@db.example.com/goatgan"   # or mysql://, mariadb://, sqlserver://
#   password: {{ env: GOATGAN_DB_PASSWORD }}
storages:
  default:
    fsync: batch        # batch | always | never
network:
  mode: auto            # online | offline | auto
  probeUrl: "https://repo1.maven.org/maven2/"
  probeInterval: 60s
repositories:           # created on first start only if absent
  - {{ name: maven-central,  format: maven2, kind: proxy, proxy: {{ url: "https://repo1.maven.org/maven2/" }} }}
  - {{ name: maven-releases, format: maven2, kind: hosted }}
  - {{ name: maven-snapshots, format: maven2, kind: hosted }}
  - name: maven-public
    format: maven2
    kind: group
    group: {{ members: [maven-releases, maven-snapshots, maven-central] }}
"#
    )
}

/// Port of a listen address such as `:8081`, `0.0.0.0:80` or `[::]:443`.
pub fn listen_port(listen: &str) -> Option<u16> {
    listen.rsplit(':').next()?.parse().ok()
}

/// Writes a file only its owner reads (Unix mode 0600).
pub fn write_private(path: &std::path::Path, text: &str) -> anyhow::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    use std::io::Write;
    o.open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
}

/// Opens `path` to read and returns where the open file really is, with
/// every link on the way followed. A FIFO does not block the open.
pub fn open_with_real_path(path: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NONBLOCK);
    }
    let file = o.open(path)?;
    #[cfg(target_os = "linux")]
    let real = {
        use std::os::fd::AsRawFd;
        std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?
    };
    #[cfg(target_os = "macos")]
    let real = {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
        let len = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len]))
    };
    #[cfg(windows)]
    let real = {
        use std::os::windows::ffi::OsStringExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
        let mut buf = vec![0u16; 512];
        loop {
            let n = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle(),
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    0,
                )
            } as usize;
            if n == 0 {
                return Err(std::io::Error::last_os_error());
            }
            if n < buf.len() {
                buf.truncate(n);
                break;
            }
            buf.resize(n, 0);
        }
        PathBuf::from(std::ffi::OsString::from_wide(&buf))
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let real = std::fs::canonicalize(path)?;
    Ok((file, real))
}

/// The container image sets `GOATGAN_INSTALL=container`. Such a server has no
/// OS service to install and is updated by running a newer image.
pub fn in_container() -> bool {
    std::env::var("GOATGAN_INSTALL").is_ok_and(|v| v == "container")
}

/// `http(s)://127.0.0.1:<port of listen>/health`: this server, from this machine.
pub fn local_health_url(cfg: &Config, listen: &str) -> anyhow::Result<String> {
    let port = listen_port(listen)
        .ok_or_else(|| anyhow::anyhow!("listen address {listen:?} has no port"))?;
    Ok(format!("{}://127.0.0.1:{port}/health", cfg.server.scheme()))
}

/// A client for [`local_health_url`]. The certificate names the server's
/// public host, not 127.0.0.1, so it is not checked: the request goes to this
/// machine and carries nothing secret.
pub fn local_client() -> reqwest::Client {
    reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap_or_default()
}

/// `goatgan healthcheck`: whether `/health` on this machine answers 200.
/// Without `url` it asks [`local_health_url`] for `server.listen`.
pub async fn healthcheck(cfg: &Config, url: Option<String>) -> anyhow::Result<()> {
    let url = match url {
        Some(u) => u,
        None => local_health_url(cfg, &cfg.server.listen)?,
    };
    let r = local_client()
        .get(&url)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("{url}: {e}"))?;
    anyhow::ensure!(r.status().is_success(), "{url}: status {}", r.status());
    Ok(())
}

/// `service install`: opens the firewall when asked, else says how to.
pub fn firewall_on_install(cfg: &Config, open: bool) {
    let port = listen_port(&cfg.server.listen).unwrap_or(8081);
    if !open {
        let s = firewall::status(port);
        if !s.firewall.is_empty() && !s.allowed {
            println!("firewall ({}): other machines cannot connect yet; allow them with --open-firewall or in the console (Settings > Firewall)", s.firewall);
        }
        return;
    }
    match firewall::allow(port) {
        Ok(s) if s.scope == "program" => {
            println!(
                "firewall ({}): allowed {} on any port",
                s.firewall, DISPLAY_NAME
            )
        }
        Ok(s) => println!("firewall ({}): opened {port}/tcp", s.firewall),
        Err(e) => println!("firewall: not changed: {e:#}"),
    }
}

/// `service uninstall`: removes the rule the install or the console added.
pub fn firewall_on_uninstall(cfg: &Config) {
    let port = listen_port(&cfg.server.listen).unwrap_or(8081);
    if !firewall::status(port).allowed {
        return;
    }
    match firewall::remove(port) {
        Ok(s) if s.scope == "program" => {
            println!("firewall: removed the {} rule", firewall::RULE_NAME)
        }
        Ok(_) => println!("firewall: closed {port}/tcp"),
        Err(e) => println!("firewall: rule kept: {e:#}"),
    }
}

/// Asks a yes/no question on the terminal; anything but y/yes is no.
pub fn confirm(question: &str) -> std::io::Result<bool> {
    use std::io::Write;
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Prints whether the local `/health` endpoint answers.
pub async fn print_health(cfg: &Config) {
    let url = match local_health_url(cfg, &cfg.server.listen) {
        Ok(u) => u,
        Err(e) => {
            println!("health:  {e}");
            return;
        }
    };
    let res = local_client()
        .get(&url)
        .timeout(Duration::from_secs(3))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => println!("health:  ok ({url})"),
        Ok(r) => println!("health:  {} ({url})", r.status()),
        Err(e) => println!("health:  not reachable ({url}): {e}"),
    }
}

/// Logs to stderr, or to `<dir>/goatgan.log.YYYY-MM-DD` (daily) when a service has no console.
/// With `otlp`, spans and metrics go to an OpenTelemetry collector as well.
/// Keep the returned guard alive until exit so buffered lines are written.
pub fn init_logging(
    file_dir: Option<&Path>,
    otlp: Option<&crate::config::OtlpConfig>,
) -> anyhow::Result<Logging> {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let filter =
        || tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    let telemetry = crate::telemetry::Telemetry::start(otlp)?;
    let file = match file_dir {
        None => {
            // No colour codes when a service manager (journald) captures the output.
            use std::io::IsTerminal;
            // stderr keeps stdout for command results (`goatgan bundle` prints JSON there).
            let fmt = tracing_subscriber::fmt::layer()
                .with_ansi(std::io::stderr().is_terminal())
                .with_writer(std::io::stderr);
            let registry = tracing_subscriber::registry().with(filter()).with(fmt);
            registry.with(telemetry.layer()).try_init()?;
            None
        }
        Some(dir) => {
            std::fs::create_dir_all(dir)?;
            let appender = tracing_appender::rolling::Builder::new()
                .rotation(tracing_appender::rolling::Rotation::DAILY)
                .filename_prefix("goatgan.log")
                .max_log_files(14)
                .build(dir)?;
            let (writer, guard) = tracing_appender::non_blocking(appender);
            let fmt = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer);
            let registry = tracing_subscriber::registry().with(filter()).with(fmt);
            registry.with(telemetry.layer()).try_init()?;
            Some(guard)
        }
    };
    Ok(Logging {
        _file: file,
        _telemetry: telemetry,
    })
}

/// Keeps the log file writer and the OTLP exporters running; dropping it
/// flushes both.
pub struct Logging {
    _file: Option<tracing_appender::non_blocking::WorkerGuard>,
    _telemetry: crate::telemetry::Telemetry,
}

/// Serves `app` on `listener` until `stop`, in its own task.
fn spawn_serve<L>(
    listener: L,
    app: axum::Router,
    stop: CancellationToken,
) -> tokio::task::JoinHandle<std::io::Result<()>>
where
    L: axum::serve::Listener<Addr = std::net::SocketAddr>,
{
    use axum::serve::ListenerExt;
    tokio::spawn(
        axum::serve(
            // `tap_io` gives any listener whose address is a SocketAddr the
            // connect info below (axum has it built in for TcpListener only).
            listener.tap_io(|_| {}),
            // The peer address throttles failed console logins.
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(stop.cancelled_owned())
        .into_future(),
    )
}

/// How long the old address keeps answering after the console moved the server.
const OLD_LISTENER_GRACE: Duration = Duration::from_secs(10);

/// Starts the server and runs it until `shutdown` is cancelled.
///
/// Order: storage and migrations → admin bootstrap → bind → `ready` → serve.
/// On shutdown: stop accepting → drain up to `server.shutdownTimeout` → close the database.
pub async fn serve(
    cfg: &Config,
    shutdown: CancellationToken,
    sup: &dyn Supervisor,
) -> anyhow::Result<()> {
    // `goatgan bundle` refuses to open the data directory while this is held.
    let _lock = crate::bundle::DataLock::acquire(&cfg.data.dir)?;
    // A configured certificate that does not load stops the start.
    let tls = cfg
        .server
        .tls
        .as_ref()
        .map(crate::tls::Tls::load)
        .transpose()?
        .map(std::sync::Arc::new);
    let svc = crate::build(cfg).await?;
    // `server.listen`, or what the console set in its place.
    let wanted = crate::endpoint::listen_addr(&svc.endpoint.get().listen);
    let listener = tokio::net::TcpListener::bind(&wanted)
        .await
        .map_err(|e| anyhow::anyhow!("cannot listen on {wanted}: {e}"))?;
    let addr = listener.local_addr()?.to_string();
    tokio::spawn(svc.net.clone().run(shutdown.clone()));
    tokio::spawn(crate::maintenance::run(svc.clone(), shutdown.clone()));
    crate::ops::update::report_outcome(&svc).await;
    tokio::spawn(crate::ops::update::run_background(
        svc.clone(),
        shutdown.clone(),
    ));
    {
        let svc = svc.clone();
        tokio::spawn(async move {
            if let Err(e) = svc.index_new_repos().await {
                tracing::warn!(err = %e, "index projects of existing repositories");
            }
        });
    }
    #[cfg(unix)]
    tokio::spawn(unix::reload_on_hangup(svc.clone(), shutdown.clone()));

    let state = crate::http::AppState::new(svc.clone(), cfg);
    let console = state.console.clone();
    tokio::spawn(console.clone().run_stats(shutdown.clone()));
    if let Some(o) = cfg.telemetry.otlp.as_ref().filter(|o| o.metrics) {
        crate::telemetry::export_metrics(state.clone(), o.interval, shutdown.clone());
    }
    let app = crate::http::router(state);
    if let Some(t) = &tls {
        t.spawn_reloader(shutdown.clone());
    }
    // The console's new `listen` gets the same TLS as the first one.
    let serve_on = |listener: tokio::net::TcpListener, stop: CancellationToken| match &tls {
        Some(t) => match crate::tls::listen(listener, t, stop.clone()) {
            Ok(l) => spawn_serve(l, app.clone(), stop),
            Err(e) => tokio::spawn(async move { Err(e) }),
        },
        None => spawn_serve(listener, app.clone(), stop),
    };
    let mut stop = shutdown.child_token();
    let mut server = serve_on(listener, stop.clone());
    // The console changes `server.listen` by handing over a listener it bound.
    let (rebind, mut rebinds) = tokio::sync::mpsc::channel(1);
    svc.endpoint.set_rebinder(rebind);
    tracing::info!(%addr, tls = tls.is_some(), base_url = %svc.endpoint.base_url(), repos = svc.repos().len(), "goatgan listening");
    sup.ready(&addr);

    loop {
        tokio::select! {
            // A stop right after start also ends the server (graceful shutdown):
            // check the token first so that is not reported as a failure.
            biased;
            _ = shutdown.cancelled() => break,
            Some(listener) = rebinds.recv() => {
                let addr = listener.local_addr().map(|a| a.to_string()).unwrap_or_default();
                let old_stop = std::mem::replace(&mut stop, shutdown.child_token());
                let old = std::mem::replace(&mut server, serve_on(listener, stop.clone()));
                tracing::info!(%addr, base_url = %svc.endpoint.base_url(), grace = ?OLD_LISTENER_GRACE, "listening on the new address; the old one closes after the grace period");
                // The console that asked is still on the old address: it gets
                // its answer there and then moves to the new one.
                tokio::spawn(async move {
                    tokio::time::sleep(OLD_LISTENER_GRACE).await;
                    old_stop.cancel();
                    let _ = old.await;
                });
            }
            res = &mut server => {
                // The server stopped by itself: report it as a failure so the
                // service manager's restart policy applies.
                res??;
                anyhow::bail!("server stopped unexpectedly");
            }
        }
    }
    tracing::info!(timeout = ?cfg.server.shutdown_timeout, "shutting down, draining in-flight requests");
    sup.stopping();
    console.draining();
    let deadline = tokio::time::Instant::now() + cfg.server.shutdown_timeout;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            res = &mut server => {
                res??;
                break;
            }
            _ = tokio::time::sleep_until(deadline) => {
                tracing::warn!("shutdown timeout reached, closing remaining connections");
                server.abort();
                break;
            }
            _ = tick.tick() => {
                sup.draining();
                console.draining();
            }
        }
    }
    // Consoles watched the drain; now tell them the server is going away.
    console.close_all().await;
    svc.flush_access().await;
    svc.db.close().await;
    tracing::info!("stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_parses_and_keeps_windows_paths() {
        let yaml =
            default_config_yaml(Path::new(r"C:\ProgramData\Goatgan Repo\it's data"), ":8081");
        let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(
            cfg.data.dir,
            PathBuf::from(r"C:\ProgramData\Goatgan Repo\it's data")
        );
        assert_eq!(cfg.repositories.len(), 4);
    }

    #[test]
    fn ports() {
        assert_eq!(listen_port(":8081"), Some(8081));
        assert_eq!(listen_port("[::]:443"), Some(443));
        assert_eq!(listen_port("localhost"), None);
    }
}
