//! Replacing the installed Goatgan Repo with a checked update package
//! (docs/architecture.md, 14.3): how it was installed, stopping and starting
//! the service, the database backup, and putting the old version back.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context};

use crate::bundle::DataLock;
use crate::config::Config;
use crate::update::remote::{self, Dirs, Outcome};
use crate::update::{InstallKind, Package};

/// How long a started service has to answer `/health` with the new version.
const HEALTH_WAIT: Duration = Duration::from_secs(120);
/// How many database backups `update` keeps.
const KEEP_BACKUPS: usize = 3;

/// How this copy was installed.
pub fn detect(exe: &Path) -> InstallKind {
    if super::in_container() {
        return InstallKind::Container;
    }
    #[cfg(target_os = "linux")]
    {
        if super::systemd::packaged_unit_path().exists() {
            if Path::new("/var/lib/dpkg/info/goatgan.list").exists() {
                return InstallKind::Deb;
            }
            return InstallKind::Rpm;
        }
    }
    #[cfg(windows)]
    {
        let s = exe.to_string_lossy().to_ascii_lowercase();
        if s.contains(r"\goatgan repo\bin\") && s.contains("program files") {
            return InstallKind::Msi;
        }
    }
    let _ = exe;
    InstallKind::Archive
}

/// Whether an OS service runs this installation.
pub fn service_installed() -> bool {
    #[cfg(target_os = "linux")]
    {
        super::systemd::unit_path().exists() || super::systemd::packaged_unit_path().exists()
    }
    #[cfg(windows)]
    {
        std::process::Command::new("sc")
            .args(["query", super::WINDOWS_SERVICE_NAME])
            .output()
            .is_ok_and(|o| o.status.success())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        false
    }
}

fn service(verb: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    {
        super::systemd::control(verb)
    }
    #[cfg(windows)]
    {
        super::windows::control(verb)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        bail!("no service manager to {verb} the service")
    }
}

/// `http://127.0.0.1:<port>/health?verbose` for the listen address in effect
/// (the console may have changed the file's).
pub async fn health_url(cfg: &Config) -> anyhow::Result<String> {
    let db = cfg.open_database().await?;
    let listen = db
        .server_setting("listen")
        .await?
        .unwrap_or_else(|| cfg.server.listen.clone());
    db.close().await;
    Ok(format!(
        "{}?verbose",
        super::local_health_url(cfg, &listen)?
    ))
}

/// Waits for `/health?verbose` to answer `version`.
pub async fn wait_for_version(url: &str, version: &str, within: Duration) -> anyhow::Result<()> {
    let c = super::local_client();
    let until = tokio::time::Instant::now() + within;
    let mut last = String::from("no answer");
    while tokio::time::Instant::now() < until {
        match c.get(url).timeout(Duration::from_secs(3)).send().await {
            Ok(r) if r.status().is_success() => {
                let v: serde_json::Value =
                    serde_json::from_slice(&r.bytes().await.unwrap_or_default())
                        .unwrap_or_default();
                match v["version"].as_str() {
                    Some(got) if got == version => return Ok(()),
                    Some(got) => last = format!("version {got}"),
                    None => last = "an answer without a version".into(),
                }
            }
            Ok(r) => last = format!("status {}", r.status()),
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    bail!(
        "{url} did not answer version {version} within {}s ({last})",
        within.as_secs()
    )
}

/// Takes the data directory's lock once the stopped server let it go.
async fn lock_when_stopped(data_dir: &Path) -> anyhow::Result<DataLock> {
    let until = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        match DataLock::acquire(data_dir) {
            Ok(l) => return Ok(l),
            Err(e) if tokio::time::Instant::now() >= until => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

/// A copy of the database taken before an update.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Backup {
    /// The folder `backup.json` is in, never a path read from it.
    #[serde(skip)]
    pub dir: PathBuf,
    pub from: String,
    pub to: String,
    /// The binary replaced, for archive installs.
    #[serde(default)]
    pub exe: Option<PathBuf>,
    pub at: i64,
    /// The SQLite file was copied here. A database server is backed up by
    /// its administrator instead.
    #[serde(default = "yes")]
    pub db_copied: bool,
    /// Migrations the update brought to the database.
    #[serde(default)]
    pub migrations: Vec<String>,
}

fn yes() -> bool {
    true
}

/// A SQLite database and its write-ahead log.
fn db_files(db: &Path) -> Vec<PathBuf> {
    ["", "-wal", "-shm"]
        .iter()
        .map(|s| {
            let mut name = db.as_os_str().to_owned();
            name.push(s);
            PathBuf::from(name)
        })
        .collect()
}

fn backups_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("backups")
}

/// Copies a SQLite database (with the server stopped) to
/// `<data.dir>/backups/pre-<to>-<time>/`; for a database server it only
/// records the update.
pub fn backup_db(
    cfg: &Config,
    from: &str,
    to: &str,
    exe: Option<&Path>,
    migrations: Vec<String>,
) -> anyhow::Result<Backup> {
    let data_dir = &cfg.data.dir;
    let at = crate::db::now_unix();
    let root = backups_dir(data_dir);
    std::fs::create_dir_all(&root)?;
    if !is_real_dir(&root) {
        bail!("{} is not a folder", root.display());
    }
    // New folder and files only: the service can write `backups/`, and this
    // runs as root in the update helper.
    let dir = root.join(format!("pre-{to}-{at}"));
    std::fs::create_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
    let file = cfg.sqlite_file();
    for src in file.as_deref().map(db_files).unwrap_or_default() {
        if src.exists() {
            let name = src.file_name().context("database file name")?;
            copy_to_new(&src, &dir.join(name))
                .with_context(|| format!("copy {}", src.display()))?;
        }
    }
    let b = Backup {
        dir: dir.clone(),
        from: from.into(),
        to: to.into(),
        exe: exe.map(Path::to_path_buf),
        at,
        db_copied: file.is_some(),
        migrations,
    };
    remote::write_json(&dir.join("backup.json"), &b)?;
    prune_backups(data_dir);
    Ok(b)
}

/// A folder itself, not a link to one.
fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

fn copy_to_new(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    std::io::copy(&mut std::fs::File::open(from)?, &mut out)?;
    Ok(())
}

fn list_backups(data_dir: &Path) -> Vec<Backup> {
    let root = backups_dir(data_dir);
    if !is_real_dir(&root) {
        return Vec::new();
    }
    let mut all: Vec<Backup> = std::fs::read_dir(root)
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter_map(|e| {
                    let dir = e.path();
                    let b = remote::read_json::<Backup>(&dir.join("backup.json"))?;
                    Some(Backup { dir, ..b })
                })
                .collect()
        })
        .unwrap_or_default();
    all.sort_by_key(|b| std::cmp::Reverse(b.at));
    all
}

fn prune_backups(data_dir: &Path) {
    for old in list_backups(data_dir).into_iter().skip(KEEP_BACKUPS) {
        let _ = std::fs::remove_dir_all(&old.dir);
    }
}

fn restore_db(cfg: &Config, b: &Backup) -> anyhow::Result<()> {
    if !b.db_copied {
        // The schema is the old one unless the update migrated it, and that
        // only the database's administrator can undo.
        if !b.migrations.is_empty() {
            bail!(
                "rollback_needs_db_restore: {} changed the database ({}); restore the database \
                 from the backup taken before the update, then install {} again",
                b.to,
                b.migrations.join(", "),
                b.from
            );
        }
        return Ok(());
    }
    let file = cfg
        .sqlite_file()
        .context("the database is no longer the SQLite file that was copied")?;
    for live in db_files(&file) {
        let saved = b.dir.join(live.file_name().context("database file name")?);
        if saved.exists() {
            std::fs::copy(&saved, &live)?;
        } else if live.exists() {
            std::fs::remove_file(&live)?;
        }
    }
    Ok(())
}

/// The migrations `pkg` brings to the configured database. Refuses when
/// that is a database server nobody confirmed was backed up.
async fn migrations_to_apply(
    cfg: &Config,
    pkg: &Package,
    db_backed_up: bool,
) -> anyhow::Result<Vec<String>> {
    let db = cfg.open_database().await?;
    let applied = db.applied_migrations().await;
    let dialect = db.dialect();
    db.close().await;
    let new = crate::update::new_migrations(&pkg.manifest.migrations, dialect, &applied?);
    if dialect != crate::db::sql::Dialect::Sqlite && !new.is_empty() && !db_backed_up {
        bail!(
            "db_backup_required: {} changes the database ({}); back it up first, then confirm \
             with --db-backed-up (or dbBackedUp in the console)",
            pkg.manifest.version,
            new.join(", ")
        );
    }
    Ok(new)
}

/// `goatgan` → `goatgan.old`, `goatgan.exe` → `goatgan.old.exe`.
fn sibling(exe: &Path, tag: &str) -> PathBuf {
    let stem = exe
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    match exe.extension() {
        Some(ext) => exe.with_file_name(format!("{stem}.{tag}.{}", ext.to_string_lossy())),
        None => exe.with_file_name(format!("{stem}.{tag}")),
    }
}

/// Writes the binary inside a release tar.gz or zip to `dest`.
fn extract_binary(archive: &Path, dest: &Path) -> anyhow::Result<()> {
    let want = if cfg!(windows) {
        "goatgan.exe"
    } else {
        "goatgan"
    };
    let name = archive.to_string_lossy();
    let mut out = std::fs::File::create(dest)?;
    if name.ends_with(".zip") {
        let mut z = zip::ZipArchive::new(std::fs::File::open(archive)?)?;
        for i in 0..z.len() {
            let mut f = z.by_index(i)?;
            if f.is_file() && f.name()?.rsplit('/').next() == Some(want) {
                std::io::copy(&mut f, &mut out)?;
                return Ok(());
            }
        }
    } else {
        let gz = flate2::read::GzDecoder::new(std::fs::File::open(archive)?);
        let mut t = tar::Archive::new(gz);
        for e in t.entries()? {
            let mut e = e?;
            let p = e.path()?.to_string_lossy().into_owned();
            if e.header().entry_type().is_file() && p.rsplit('/').next() == Some(want) {
                std::io::copy(&mut e, &mut out)?;
                return Ok(());
            }
        }
    }
    bail!("{} has no {want}", archive.display())
}

fn make_executable(p: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755))?;
    }
    let _ = p;
    Ok(())
}

/// Runs `bin --version` and checks it names `version`.
fn reports_version(bin: &Path, version: &str) -> anyhow::Result<()> {
    let out = std::process::Command::new(bin)
        .arg("--version")
        .output()
        .with_context(|| format!("run {} --version", bin.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !text.split_whitespace().any(|w| w == version) {
        bail!("{} --version answered {:?}", bin.display(), text.trim());
    }
    Ok(())
}

fn run(cmd: &str, args: &[&std::ffi::OsStr]) -> anyhow::Result<()> {
    let st = std::process::Command::new(cmd)
        .args(args)
        .status()
        .with_context(|| format!("run {cmd}"))?;
    if !st.success() {
        bail!("{cmd} failed ({st})");
    }
    Ok(())
}

/// What [`apply`] needs to know about the installation.
pub struct Target {
    /// The installed binary (the archive kind replaces it).
    pub exe: PathBuf,
    pub kind: InstallKind,
    /// An OS service runs it: stop, start and wait for the new version.
    pub service: bool,
}

impl Target {
    /// The installation of `exe` as found on this machine.
    pub fn of(exe: PathBuf) -> Self {
        let kind = detect(&exe);
        Self {
            exe,
            kind,
            service: service_installed(),
        }
    }
}

/// Replaces the installation with `pkg` (14.3): stop, back up the database,
/// replace, start, wait for the new version, and put the old one back if it
/// does not come up. Fails without changing anything if a step before the
/// replacement fails.
pub async fn apply(
    cfg: &Config,
    t: &Target,
    pkg: &Package,
    requested_by: &str,
    db_backed_up: bool,
) -> anyhow::Result<Outcome> {
    let to = pkg.manifest.version.clone();
    let from = env!("CARGO_PKG_VERSION").to_string();
    let file = pkg.file_for(t.kind)?;
    let migrations = migrations_to_apply(cfg, pkg, db_backed_up).await?;
    let health = if t.service {
        Some(health_url(cfg).await?)
    } else {
        None
    };

    // The archive kind checks the new binary before anything stops.
    let new_bin = sibling(&t.exe, "new");
    if t.kind == InstallKind::Archive {
        extract_binary(&file, &new_bin)?;
        make_executable(&new_bin)?;
        if let Err(e) = reports_version(&new_bin, &to) {
            let _ = std::fs::remove_file(&new_bin);
            return Err(e);
        }
    }

    if t.service {
        println!("stopping the service");
        service("stop")?;
    }
    let lock = lock_when_stopped(&cfg.data.dir).await?;
    let exe = (t.kind == InstallKind::Archive).then_some(t.exe.as_path());
    let backup = backup_db(cfg, &from, &to, exe, migrations)?;
    if backup.db_copied {
        println!("database copied to {}", backup.dir.display());
    }
    drop(lock);

    let outcome = |ok: bool, rolled_back: bool, message: String| Outcome {
        from: from.clone(),
        to: to.clone(),
        ok,
        rolled_back,
        message,
        requested_by: requested_by.into(),
        at: crate::db::now_unix(),
    };

    let replaced = match t.kind {
        InstallKind::Archive => {
            let old = sibling(&t.exe, "old");
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&t.exe, &old)
                .and_then(|_| std::fs::rename(&new_bin, &t.exe))
                .context("replace the binary")
        }
        // Never stop to ask about a changed configuration file: there is
        // nobody to answer the helper.
        InstallKind::Deb => run(
            "dpkg",
            &[
                "--force-confdef".as_ref(),
                "--force-confold".as_ref(),
                "-i".as_ref(),
                file.as_os_str(),
            ],
        ),
        InstallKind::Rpm => run("rpm", &["-U".as_ref(), file.as_os_str()]),
        InstallKind::Msi => {
            let log = cfg.data.dir.join("update").join("msiexec.log");
            run(
                "msiexec",
                &[
                    "/i".as_ref(),
                    file.as_os_str(),
                    "/qn".as_ref(),
                    "/norestart".as_ref(),
                    "/l*v".as_ref(),
                    log.as_os_str(),
                ],
            )
        }
        InstallKind::Container => Err(anyhow::anyhow!(
            "a container is updated by running a newer image"
        )),
    };
    if let Err(e) = replaced {
        // Nothing new runs; start what was there.
        if t.service {
            let _ = service("start");
        }
        return Ok(outcome(false, true, format!("{e:#}")));
    }

    let Some(health) = health else {
        return Ok(outcome(
            true,
            false,
            format!("installed {to}; start goatgan again to run it"),
        ));
    };
    // Packages restart a running service at most; the update stopped it.
    println!("starting the service");
    if let Err(e) = service("start") {
        if t.kind == InstallKind::Archive {
            return Err(e);
        }
    }
    match wait_for_version(&health, &to, HEALTH_WAIT).await {
        Ok(()) => Ok(outcome(true, false, format!("{to} is running"))),
        Err(e) if t.kind == InstallKind::Archive => {
            println!("{e:#}; putting {from} back");
            match rollback_to(cfg, t, &backup).await {
                Ok(()) => Ok(outcome(
                    false,
                    true,
                    format!("{e:#}; {from} is running again"),
                )),
                Err(r) => Ok(outcome(
                    false,
                    false,
                    format!("{e:#}; putting {from} back failed: {r:#}"),
                )),
            }
        }
        Err(e) => Ok(outcome(
            false,
            false,
            format!(
                "{e:#}; install the previous {} package and copy the database back from {}",
                t.kind.as_str(),
                backup.dir.display()
            ),
        )),
    }
}

async fn rollback_to(cfg: &Config, t: &Target, b: &Backup) -> anyhow::Result<()> {
    let old = sibling(&t.exe, "old");
    if !old.exists() {
        bail!("{} is gone", old.display());
    }
    if t.service {
        let _ = service("stop");
    }
    let lock = lock_when_stopped(&cfg.data.dir).await?;
    restore_db(cfg, b)?;
    let failed = sibling(&t.exe, "failed");
    let _ = std::fs::remove_file(&failed);
    std::fs::rename(&t.exe, &failed)?;
    std::fs::rename(&old, &t.exe)?;
    drop(lock);
    if t.service {
        service("start")?;
        wait_for_version(&health_url(cfg).await?, &b.from, HEALTH_WAIT).await?;
    }
    Ok(())
}

/// `goatgan update rollback`: the binary and database from before the last update.
pub async fn rollback(cfg: &Config, t: &Target) -> anyhow::Result<Backup> {
    if t.kind != InstallKind::Archive {
        bail!(
            "a {} install goes back by installing the previous package; the database copies are in {}",
            t.kind.as_str(),
            backups_dir(&cfg.data.dir).display()
        );
    }
    let b = list_backups(&cfg.data.dir)
        .into_iter()
        .find(|b| b.exe.as_deref() == Some(t.exe.as_path()))
        .context("no update of this binary to go back from")?;
    rollback_to(cfg, t, &b).await?;
    Ok(b)
}

/// `goatgan update` again from a copy of `exe`, replacing `exe` (`--exe`):
/// an installer cannot replace a running binary. Returns the copy's exit code.
pub fn run_from_copy(data_dir: &Path, exe: &Path) -> anyhow::Result<i32> {
    let dir = Dirs::new(data_dir)
        .root
        .join(format!("cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let copy = dir.join(exe.file_name().context("binary name")?);
    std::fs::copy(exe, &copy).context("copy the binary for the update")?;
    let status = std::process::Command::new(&copy)
        .args(std::env::args_os().skip(1))
        .arg("--exe")
        .arg(exe)
        .status()
        .context("run the update from a copy");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(status?.code().unwrap_or(1))
}

/// Where the helper copies a staged package before checking it again, out of
/// reach of the service account.
pub fn private_stage_dir(cfg: &Config) -> PathBuf {
    if cfg!(windows) {
        super::program_data()
            .join(super::WINDOWS_DIR_NAME)
            .join("update-root")
    } else {
        let _ = cfg;
        PathBuf::from("/var/lib/goatgan-update")
    }
}

fn copy_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    if to.exists() {
        std::fs::remove_dir_all(to)?;
    }
    std::fs::create_dir_all(to)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = to.parent() {
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    for e in std::fs::read_dir(from)? {
        let e = e?;
        if e.file_type()?.is_file() {
            std::fs::copy(e.path(), to.join(e.file_name()))?;
        }
    }
    Ok(())
}

/// `goatgan update apply --staged`: the helper's run (14.5). Takes the
/// console's request, checks the staged package again from a private copy,
/// applies it and leaves the outcome for the server.
pub async fn apply_request(cfg: &Config, exe: PathBuf) -> anyhow::Result<()> {
    let d = Dirs::new(&cfg.data.dir);
    let Some(req) = remote::read_json::<remote::Request>(&d.request()) else {
        // The path unit also fires when the request goes away.
        return Ok(());
    };
    std::fs::remove_file(d.request())?;
    let fail = |message: String| Outcome {
        from: env!("CARGO_PKG_VERSION").into(),
        to: req.version.clone(),
        ok: false,
        rolled_back: false,
        message,
        requested_by: req.requested_by.clone(),
        at: crate::db::now_unix(),
    };
    // The version names folders this deletes, so it must be one path part.
    if semver::Version::parse(&req.version).is_err() {
        let outcome = fail(format!("{:?} is not a version", req.version));
        remote::write_json(&d.result(), &outcome)?;
        println!("{}", serde_json::to_string(&outcome)?);
        return Ok(());
    }
    let staged = d.staged_version(&req.version);
    let private = private_stage_dir(cfg).join(&req.version);
    let checked = async {
        copy_dir(&staged, &private)?;
        let keys = crate::update::release_keys()?;
        let pkg = Package::reopen(&private, &keys)?;
        anyhow::ensure!(
            pkg.manifest.version == req.version,
            "the staged package is another version"
        );
        crate::update::check_upgrade(&pkg.manifest, &crate::update::current_version(), false)?;
        Ok::<_, anyhow::Error>(pkg)
    }
    .await;
    let outcome = match checked {
        Ok(pkg) => match apply(
            cfg,
            &Target::of(exe),
            &pkg,
            &req.requested_by,
            req.db_backed_up,
        )
        .await
        {
            Ok(o) => o,
            Err(e) => fail(format!("{e:#}")),
        },
        Err(e) => fail(format!("the staged package was refused: {e:#}")),
    };
    remote::write_json(&d.result(), &outcome)?;
    let _ = std::fs::remove_dir_all(&private);
    let _ = std::fs::remove_dir_all(&staged);
    println!("{}", serde_json::to_string(&outcome)?);
    Ok(())
}

/// Whether the console's apply has a helper to run it on this machine.
pub fn helper_ready() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("systemctl")
            .args(["is-enabled", super::systemd::UPDATE_PATH_UNIT])
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "enabled")
    }
    #[cfg(windows)]
    {
        true
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        false
    }
}

/// Starts the helper for a request just written. On Linux the path unit
/// watches the request; on Windows the server starts a copy of itself that
/// outlives the service it stops.
pub fn wake_helper(data_dir: &Path, config: Option<&Path>) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let exe = std::env::current_exe()?;
        let d = Dirs::new(data_dir);
        let helper = d.root.join("helper.exe");
        std::fs::copy(&exe, &helper)?;
        let config = config.context("the server was started without a configuration file")?;
        let mut cmd = std::process::Command::new(&helper);
        cmd.args(["update", "apply", "--staged"])
            .arg("--exe")
            .arg(&exe)
            .arg("--config")
            .arg(config)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        if cmd
            .creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
            .is_err()
        {
            cmd.creation_flags(flags).spawn()?;
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (data_dir, config);
        Ok(())
    }
}
