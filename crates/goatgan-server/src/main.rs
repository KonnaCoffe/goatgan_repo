use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};
use goatgan_server::config::Config;
use goatgan_server::host;

#[derive(Parser)]
#[command(name = "goatgan", version, about = "Goatgan Repo artifact repository")]
struct Cli {
    /// Path to goatgan.yaml. Default: /etc/goatgan/goatgan.yaml (Linux) or
    /// %ProgramData%\Goatgan Repo\goatgan.yaml (Windows) when it exists.
    #[arg(long, short, global = true, env = "GOATGAN_CONFIG")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run in the foreground (the default).
    Run,
    /// The Windows installer's step: write the configuration from NAME=VALUE pairs.
    #[command(hide = true)]
    WriteConfig {
        path: PathBuf,
        values: Vec<String>,
    },
    /// Install and control Goatgan Repo as a system service (systemd or Windows service).
    #[command(subcommand)]
    Service(ServiceCommand),
    /// Export or import an air-gap transfer bundle with the server stopped.
    #[command(subcommand)]
    Bundle(BundleCommand),
    /// Work on the metadata database with the server stopped.
    #[command(subcommand)]
    Db(DbCommand),
    /// Create the first administrator from a terminal, and optionally set the
    /// listen address and base URL. Works with the server stopped or running.
    Setup {
        /// The administrator's user name.
        #[arg(long, default_value = "admin")]
        username: String,
        /// Read the password from the first line of standard input instead of asking.
        #[arg(long)]
        password_stdin: bool,
        /// Listen address, e.g. :8081 or 127.0.0.1:8081. Default: keep server.listen.
        #[arg(long)]
        listen: Option<String>,
        /// The address clients use, e.g. https://repo.example.com. Default: keep server.baseUrl.
        #[arg(long)]
        base_url: Option<String>,
    },
    /// Replace this installation with a newer release, checking its signature
    /// first, and put the old one back if it does not start.
    Update(UpdateArgs),
    /// Set a new password for a user who lost theirs. The user's console
    /// sessions end. Works with the server stopped or running.
    ResetPassword {
        username: String,
        /// Read the password from the first line of standard input instead of asking.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Create repositories, users, grants and tokens from a seed file with the
    /// server stopped. Names that exist are skipped, never changed.
    Seed {
        /// The seed file (YAML).
        #[arg(long)]
        file: PathBuf,
        /// Check the file and print what would be made, without making it.
        #[arg(long)]
        dry_run: bool,
        /// Write the new tokens' values here as NAME=value lines (mode 0600)
        /// instead of printing them.
        #[arg(long)]
        tokens_out: Option<PathBuf>,
    },
    /// Exit 0 when the server on this machine answers /health, 1 otherwise
    /// (the container image's HEALTHCHECK).
    Healthcheck {
        /// Default: http://127.0.0.1:<port of server.listen>/health.
        #[arg(long)]
        url: Option<String>,
    },
}

#[derive(Subcommand)]
enum DbCommand {
    /// Copy every row of the configured database into another, empty one
    /// (for example from the SQLite file to PostgreSQL). Point
    /// `database.url` at the new one afterwards.
    Copy {
        /// The target: postgres://, mysql://, mariadb://, sqlserver:// or sqlite:<file>.
        #[arg(long)]
        to: String,
        /// An environment variable holding the target's password.
        #[arg(long, value_name = "NAME")]
        password_env: Option<String>,
    },
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
struct UpdateArgs {
    #[command(subcommand)]
    action: Option<UpdateAction>,
    /// Only tell whether a newer release exists.
    #[arg(long)]
    check: bool,
    /// The release to install. Default: the latest.
    #[arg(long, value_name = "X.Y.Z")]
    version: Option<String>,
    /// An update package already here (goatgan-<version>-<os>-<arch>.update), e.g. on a closed network.
    #[arg(long, conflicts_with_all = ["check", "version"])]
    file: Option<PathBuf>,
    /// Do not ask before replacing.
    #[arg(long, short)]
    yes: bool,
    /// Allow --version to name an older release.
    #[arg(long)]
    allow_downgrade: bool,
    /// The database server was backed up (needed when the update migrates one).
    #[arg(long)]
    db_backed_up: bool,
    /// The installed binary to replace. Default: this one.
    #[arg(long, hide = true)]
    exe: Option<PathBuf>,
}

#[derive(Subcommand)]
enum UpdateAction {
    /// Put back the binary and database from before the last update.
    Rollback,
    /// Entry point of the update helper (not for interactive use).
    #[command(hide = true)]
    Apply {
        /// Apply the console's request in <data.dir>/update.
        #[arg(long)]
        staged: bool,
        /// The installed binary to replace. Default: this one.
        #[arg(long)]
        exe: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum BundleCommand {
    /// Write repository files into a bundle (tar, optionally split into parts).
    Export {
        /// Repository to export (repeatable). Default: every hosted and proxy repository.
        #[arg(long = "repo", value_name = "NAME")]
        repos: Vec<String>,
        /// Only paths starting with this prefix, e.g. com/acme/.
        #[arg(long, default_value = "")]
        prefix: String,
        /// Only files received since: Unix seconds, 2026-11-01[T09:00:00+09:00], or an age like 7d.
        #[arg(long)]
        since: Option<String>,
        /// Largest part size, e.g. 4000M; default one part.
        #[arg(long)]
        split_size: Option<String>,
        /// Base file name. Default: goatgan-bundle-<UTC time>.
        #[arg(long)]
        name: Option<String>,
        /// Folder to write the parts to.
        #[arg(long, short, default_value = ".")]
        out: PathBuf,
    },
    /// Read a bundle (any part; the others must be in the same folder).
    Import {
        file: PathBuf,
        /// Source repository to import (repeatable). Default: all in the bundle.
        #[arg(long = "repo", value_name = "NAME")]
        repos: Vec<String>,
        /// Import a source repository under another name: SOURCE=TARGET (repeatable).
        #[arg(long = "map", value_name = "SOURCE=TARGET")]
        map: Vec<String>,
        /// Create missing repositories as hosted repositories.
        #[arg(long)]
        create: bool,
    },
}

#[derive(Subcommand)]
enum ServiceCommand {
    /// Register the service, start it at boot, and write a default config if none exists.
    Install {
        /// Data directory for a newly written config.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Start the service right away.
        #[arg(long)]
        start: bool,
        /// Let other machines connect: a firewall rule for goatgan.exe (Windows)
        /// or the listen port in firewalld or ufw (Linux).
        #[arg(long)]
        open_firewall: bool,
    },
    /// Stop and unregister the service. Configuration and data are kept unless --purge.
    Uninstall {
        /// Also delete the configuration and the data directory.
        #[arg(long)]
        purge: bool,
        /// Do not ask before deleting with --purge.
        #[arg(long, short)]
        yes: bool,
    },
    /// Start the installed service.
    Start,
    /// Stop the service, letting in-flight requests finish.
    Stop,
    /// Stop, then start the service.
    Restart,
    /// Show the service state and whether /health answers.
    Status,
    /// Entry point used by the service manager (not for interactive use).
    #[command(hide = true)]
    Run,
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Runtime::new()?)
}

fn load(config: Option<PathBuf>) -> anyhow::Result<Config> {
    Config::load(host::resolve_config(config).as_deref())
}

fn dispatch(cli: Cli) -> anyhow::Result<()> {
    match cli.command.unwrap_or(Command::Run) {
        Command::Run => {
            let cfg = load(cli.config)?;
            let _log = host::init_logging(None, cfg.telemetry.otlp.as_ref())?;
            runtime()?.block_on(run_foreground(cfg))
        }
        Command::Service(ServiceCommand::Install { .. }) if host::in_container() => {
            anyhow::bail!("a container runs goatgan itself; there is no OS service to install")
        }
        Command::Service(cmd) => service(cmd, cli.config),
        Command::WriteConfig { path, values } => write_config(path, values),
        Command::Bundle(cmd) => {
            let _log = host::init_logging(None, None)?;
            let cfg = load(cli.config)?;
            runtime()?.block_on(bundle(cmd, cfg))
        }
        Command::Setup {
            username,
            password_stdin,
            listen,
            base_url,
        } => {
            let cfg = load(cli.config)?;
            runtime()?.block_on(setup(cfg, username, password_stdin, listen, base_url))
        }
        Command::Update(args) => {
            let cfg = load(cli.config)?;
            runtime()?.block_on(update(cfg, args))
        }
        Command::ResetPassword {
            username,
            password_stdin,
        } => {
            let cfg = load(cli.config)?;
            runtime()?.block_on(reset_password(cfg, username, password_stdin))
        }
        Command::Db(DbCommand::Copy { to, password_env }) => {
            let _log = host::init_logging(None, None)?;
            let cfg = load(cli.config)?;
            runtime()?.block_on(db_copy(cfg, to, password_env))
        }
        Command::Seed {
            file,
            dry_run,
            tokens_out,
        } => {
            let _log = host::init_logging(None, None)?;
            let cfg = load(cli.config)?;
            runtime()?.block_on(seed(cfg, file, dry_run, tokens_out))
        }
        Command::Healthcheck { url } => {
            let cfg = load(cli.config)?;
            runtime()?.block_on(host::healthcheck(&cfg, url))
        }
    }
}

/// `listen`, `url` (`-` removes it), `data`, `mode`, `check`, `remote`,
/// `firewall` and `replace`. An empty value is not asked. A trailing `|` ends
/// values that may end with a backslash, which would otherwise escape the
/// closing quote of the MSI's command line.
fn write_config(path: PathBuf, values: Vec<String>) -> anyhow::Result<()> {
    let mut s = goatgan_settings::Settings::default();
    let (mut firewall, mut replace) = (false, false);
    for pair in values {
        let (name, value) = pair
            .split_once('=')
            .with_context(|| format!("{pair:?} is not NAME=VALUE"))?;
        let value = value.strip_suffix('|').unwrap_or(value).trim();
        if value.is_empty() {
            continue;
        }
        let flag = || match value {
            "1" | "true" => Ok(true),
            "0" | "false" => Ok(false),
            _ => Err(anyhow::anyhow!("{name} is 1 or 0, not {value:?}")),
        };
        match name {
            "listen" if value.contains(':') => s.listen = Some(value.into()),
            "listen" => s.listen = Some(format!(":{value}")),
            "url" if value == "-" => s.base_url = Some(String::new()),
            "url" => s.base_url = Some(value.trim_end_matches('/').into()),
            "data" => s.data_dir = Some(value.into()),
            "mode" => s.network_mode = Some(value.into()),
            "check" => s.update_check = Some(flag()?),
            "remote" => s.update_remote = Some(flag()?),
            "firewall" => firewall = flag()?,
            "replace" => replace = flag()?,
            _ => anyhow::bail!("unknown setting {name}"),
        }
    }
    #[cfg(windows)]
    return host::windows::write_config(&path, &s, replace, firewall);
    #[cfg(not(windows))]
    {
        let _ = (path, s, firewall, replace);
        anyhow::bail!("write-config is for the Windows installer")
    }
}

async fn seed(
    cfg: Config,
    file: PathBuf,
    dry_run: bool,
    tokens_out: Option<PathBuf>,
) -> anyhow::Result<()> {
    use goatgan_server::ops::seed;
    let text = std::fs::read_to_string(&file).with_context(|| file.display().to_string())?;
    let parsed = seed::parse(&text).map_err(|e| anyhow::anyhow!(e.message))?;
    let _lock = goatgan_server::bundle::DataLock::acquire(&cfg.data.dir)?;
    let svc = goatgan_server::build(&cfg).await?;
    let by = seed::system_principal("cli");
    let result = seed::run(&svc, parsed, seed::Source::Cli, &by, dry_run).await;
    svc.db.close().await;
    let mut report = result.map_err(|e| anyhow::anyhow!(e.message))?;
    if let Some(out) = tokens_out {
        let mut lines = String::new();
        for i in report.items.iter_mut() {
            if let Some(t) = i.token.take() {
                lines.push_str(&format!(
                    "{}={t}
",
                    token_variable(&i.name)
                ));
            }
        }
        host::write_private(&out, &lines)?;
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    match report.failed() {
        0 => Ok(()),
        n => anyhow::bail!("{n} item(s) failed"),
    }
}

/// `ci / agent-nightly` → `GOATGAN_TOKEN_CI_AGENT_NIGHTLY`.
fn token_variable(name: &str) -> String {
    let mut v = String::from("GOATGAN_TOKEN_");
    let mut last_sep = true;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            v.push(c.to_ascii_uppercase());
            last_sep = false;
        } else if !last_sep {
            v.push('_');
            last_sep = true;
        }
    }
    v.trim_end_matches('_').to_string()
}

async fn update(cfg: Config, args: UpdateArgs) -> anyhow::Result<()> {
    use goatgan_server::host::update::{self as up, Target};
    use goatgan_server::update::{self, remote};

    let exe = || -> anyhow::Result<PathBuf> { Ok(std::env::current_exe()?.canonicalize()?) };
    match args.action {
        Some(UpdateAction::Rollback) => {
            let b = up::rollback(&cfg, &Target::of(exe()?)).await?;
            println!("back to {} (database from {})", b.from, b.dir.display());
            return Ok(());
        }
        Some(UpdateAction::Apply {
            staged,
            exe: target,
        }) => {
            anyhow::ensure!(staged, "give --staged");
            let target = match target {
                Some(p) => p,
                None => exe()?,
            };
            return up::apply_request(&cfg, target).await;
        }
        None => {}
    }
    let keys = update::release_keys()?;
    let current = update::current_version();
    let source = cfg.update.source.clone();
    if args.check {
        let r = update::source::release(&source, None, &keys).await?;
        if r.version > current {
            println!(
                "{} is available (running {current}); install it with: goatgan update",
                r.version
            );
        } else {
            println!("{current} is the latest release");
        }
        return Ok(());
    }
    let installed = match &args.exe {
        Some(p) => p.clone(),
        None => exe()?,
    };
    if args.exe.is_none() && Target::of(installed.clone()).kind == update::InstallKind::Msi {
        // msiexec cannot replace the goatgan.exe that is running this
        // command until a reboot, so a copy runs the update.
        std::process::exit(up::run_from_copy(&cfg.data.dir, &installed)?);
    }
    let work = remote::Dirs::new(&cfg.data.dir)
        .root
        .join(format!("cli-{}", std::process::id()));
    std::fs::create_dir_all(&work)?;
    let result = async {
        let file = match args.file {
            Some(f) => f,
            None => {
                let wanted = args
                    .version
                    .as_deref()
                    .map(semver::Version::parse)
                    .transpose()?;
                let r = update::source::release(&source, wanted.as_ref(), &keys).await?;
                let dest = work.join(update::package_name(&r.version.to_string()));
                println!("downloading {} from {source}", r.version);
                r.download(&dest).await?;
                dest
            }
        };
        let pkg = update::package::open(&file, &work.join("package"), &keys)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        update::check_upgrade(&pkg.manifest, &current, args.allow_downgrade)?;
        let target = Target::of(installed);
        println!(
            "{current} → {} ({} install{}, binary {})",
            pkg.manifest.version,
            target.kind.as_str(),
            if target.service { ", service" } else { "" },
            target.exe.display()
        );
        if !args.yes && !host::confirm("Replace it now? The service stops while it is replaced.")? {
            println!("nothing changed");
            return Ok(None);
        }
        let o = up::apply(&cfg, &target, &pkg, "cli", args.db_backed_up).await?;
        remote::write_json(&remote::Dirs::new(&cfg.data.dir).result(), &o)?;
        Ok::<_, anyhow::Error>(Some(o))
    }
    .await;
    let _ = std::fs::remove_dir_all(&work);
    match result? {
        Some(o) if o.ok => {
            println!("{}", o.message);
            Ok(())
        }
        Some(o) => anyhow::bail!("{}", o.message),
        None => Ok(()),
    }
}

/// A new password: one line of standard input, or asked twice without echo.
fn new_password(stdin: bool) -> anyhow::Result<String> {
    if stdin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let p = line.trim_end_matches(['\r', '\n']).to_string();
        anyhow::ensure!(!p.is_empty(), "no password on standard input");
        return Ok(p);
    }
    let p = rpassword::prompt_password("New password: ")?;
    anyhow::ensure!(!p.is_empty(), "the password is empty");
    let again = rpassword::prompt_password("Repeat it: ")?;
    anyhow::ensure!(p == again, "the two passwords differ");
    Ok(p)
}

/// Whether a server holds the data directory: what is stored here then
/// reaches it at once (users), or at its next start (listen address, base URL).
fn server_running(cfg: &Config) -> bool {
    goatgan_server::bundle::DataLock::acquire(&cfg.data.dir).is_err()
}

async fn db_copy(cfg: Config, to: String, password_env: Option<String>) -> anyhow::Result<()> {
    let _lock = goatgan_server::bundle::DataLock::acquire(&cfg.data.dir)?;
    let password = match password_env {
        Some(v) => Some(std::env::var(&v).with_context(|| format!("{v} is not set"))?),
        None => None,
    };
    let from = cfg.open_database().await?;
    let target = goatgan_server::db::Db::connect(&to, password.as_deref(), 4).await?;
    let copied = goatgan_server::db::copy(&from, &target).await;
    from.close().await;
    target.close().await;
    for (table, n) in copied? {
        println!("{table:<20} {n}");
    }
    println!("copied; set database.url to the new database and start the server");
    Ok(())
}

async fn setup(
    cfg: Config,
    username: String,
    password_stdin: bool,
    listen: Option<String>,
    base_url: Option<String>,
) -> anyhow::Result<()> {
    let running = server_running(&cfg);
    let svc = goatgan_server::build(&cfg).await?;
    anyhow::ensure!(
        svc.db.count_users().await? == 0,
        "the administrator already exists; for a lost password run: goatgan reset-password <user>"
    );
    svc.endpoint
        .check(listen.as_deref(), base_url.as_deref())
        .map_err(|e| anyhow::anyhow!(e))?;
    let password = new_password(password_stdin)?;
    goatgan_server::account::setup::create_admin(&svc, &username, &password).await?;
    let username = username.trim().to_string();
    let ep = if listen.is_some() || base_url.is_some() {
        svc.endpoint
            .store(&svc.db, &username, listen, base_url)
            .await
            .map_err(|e| anyhow::anyhow!(e))?
    } else {
        svc.endpoint.get()
    };
    svc.db.close().await;
    println!("created the administrator {username}");
    println!("listen {}, base URL {}", ep.listen, ep.base_url);
    if running {
        println!(
            "the running server lets {username} sign in now; restart it to use a changed address"
        );
    }
    println!("console: {}/console/", ep.base_url);
    Ok(())
}

async fn reset_password(cfg: Config, username: String, password_stdin: bool) -> anyhow::Result<()> {
    let svc = goatgan_server::build(&cfg).await?;
    let name = username.trim();
    let Some(user) = svc.db.user_by_name(name).await? else {
        anyhow::bail!("no user named {name}");
    };
    let password = new_password(password_stdin)?;
    goatgan_server::ops::account::change_password(&svc, "cli", user.id, &user.username, password)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    svc.db.close().await;
    println!("set a new password for {} ({})", user.username, user.role);
    Ok(())
}

#[cfg(unix)]
async fn run_foreground(cfg: Config) -> anyhow::Result<()> {
    host::unix::run(cfg).await
}

#[cfg(windows)]
async fn run_foreground(cfg: Config) -> anyhow::Result<()> {
    let token = tokio_util::sync::CancellationToken::new();
    let stop = token.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        stop.cancel();
    });
    host::serve(&cfg, token, &host::NoSupervisor).await
}

#[cfg(target_os = "linux")]
fn service(cmd: ServiceCommand, config: Option<PathBuf>) -> anyhow::Result<()> {
    use host::systemd;
    match cmd {
        ServiceCommand::Install {
            data_dir,
            start,
            open_firewall,
        } => systemd::install(systemd::InstallOptions {
            config,
            data_dir,
            start,
            open_firewall,
        }),
        ServiceCommand::Uninstall { purge, yes } => systemd::uninstall(purge, yes),
        ServiceCommand::Start => systemd::control("start"),
        ServiceCommand::Stop => systemd::control("stop"),
        ServiceCommand::Restart => systemd::control("restart"),
        ServiceCommand::Status => runtime()?.block_on(systemd::status()),
        ServiceCommand::Run => {
            let cfg = load(config)?;
            let _log = host::init_logging(None, cfg.telemetry.otlp.as_ref())?; // stderr goes to journald
            runtime()?.block_on(host::unix::run(cfg))
        }
    }
}

#[cfg(windows)]
fn service(cmd: ServiceCommand, config: Option<PathBuf>) -> anyhow::Result<()> {
    use host::windows;
    match cmd {
        ServiceCommand::Install {
            data_dir,
            start,
            open_firewall,
        } => windows::install(windows::InstallOptions {
            config,
            data_dir,
            start,
            open_firewall,
        }),
        ServiceCommand::Uninstall { purge, yes } => windows::uninstall(purge, yes),
        ServiceCommand::Start => windows::control("start"),
        ServiceCommand::Stop => windows::control("stop"),
        ServiceCommand::Restart => windows::control("restart"),
        ServiceCommand::Status => runtime()?.block_on(windows::status()),
        ServiceCommand::Run => {
            let config = host::resolve_config(config)
                .ok_or_else(|| anyhow::anyhow!("--config is required"))?;
            windows::run_service(config)
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn service(cmd: ServiceCommand, config: Option<PathBuf>) -> anyhow::Result<()> {
    match cmd {
        // Lets the service code path be exercised during development.
        ServiceCommand::Run => {
            let cfg = load(config)?;
            let _log = host::init_logging(None, cfg.telemetry.otlp.as_ref())?;
            runtime()?.block_on(host::unix::run(cfg))
        }
        _ => anyhow::bail!(
            "installing as a service is supported on Linux (systemd) and Windows; on this system run `goatgan run` under your own supervisor"
        ),
    }
}

/// Prints progress on one terminal line.
struct Meter(std::sync::Mutex<std::time::Instant>);

impl goatgan_server::bundle::Progress for Meter {
    fn progress(&self, done: u64, total: u64) {
        let mut last = self.0.lock().unwrap();
        if done < total && last.elapsed() < std::time::Duration::from_millis(500) {
            return;
        }
        *last = std::time::Instant::now();
        eprint!("\r{done}/{total} files");
        if done >= total {
            eprintln!();
        }
    }
    fn cancelled(&self) -> bool {
        false
    }
}

async fn bundle(cmd: BundleCommand, cfg: Config) -> anyhow::Result<()> {
    use goatgan_server::bundle::{export, import, DataLock};
    let _lock = DataLock::acquire(&cfg.data.dir)?;
    let svc = goatgan_server::build(&cfg).await?;
    let meter = Meter(std::sync::Mutex::new(std::time::Instant::now()));
    let op = |e: goatgan_server::ops::OpError| anyhow::anyhow!(e.message);
    let res = match cmd {
        BundleCommand::Export {
            repos,
            prefix,
            since,
            split_size,
            name,
            out,
        } => {
            let now = goatgan_server::db::now_unix();
            let args = goatgan_server::ops::bundles::ExportArgs {
                repos,
                prefix,
                since: since.map(serde_json::Value::String),
                split_size: split_size.map(serde_json::Value::String),
                name,
            };
            let plan = export::plan(
                &svc,
                args.options(now).map_err(op)?,
                &svc.endpoint.base_url(),
                &out,
                now,
            )
            .await
            .map_err(op)?;
            svc.audit(
                "cli",
                "bundle.export",
                &format!("{}: {}", plan.base(), plan.repos().join(", ")),
            )
            .await;
            eprintln!(
                "writing {} ({} files) to {}",
                plan.part_files().join(", "),
                plan.files(),
                out.display()
            );
            let rt = tokio::runtime::Handle::current();
            let r = tokio::task::spawn_blocking(move || export::write(&rt, &plan, &out, &meter))
                .await??
                .expect("not cancelled");
            serde_json::to_value(&r)?
        }
        BundleCommand::Import {
            file,
            repos,
            map,
            create,
        } => {
            let mut m = std::collections::BTreeMap::new();
            for kv in map {
                let (k, v) = kv
                    .split_once('=')
                    .ok_or_else(|| anyhow::anyhow!("--map takes SOURCE=TARGET, got {kv:?}"))?;
                m.insert(k.trim().to_string(), v.trim().to_string());
            }
            let opts = import::ImportOptions {
                repos,
                map: m,
                create,
            };
            let mut prep = import::prepare(&svc, "cli", &file, opts)
                .await
                .map_err(op)?;
            svc.audit("cli", "bundle.import", &file.display().to_string())
                .await;
            let rt = tokio::runtime::Handle::current();
            let svc2 = svc.clone();
            let mut prep = tokio::task::spawn_blocking(move || {
                import::run(&rt, &svc2, &mut prep, &meter);
                prep
            })
            .await?;
            import::finish(&svc, &mut prep).await;
            serde_json::to_value(&prep.summary)?
        }
    };
    println!("{}", serde_json::to_string_pretty(&res)?);
    svc.db.close().await;
    Ok(())
}
