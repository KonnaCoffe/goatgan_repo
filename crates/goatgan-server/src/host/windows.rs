//! Windows: run under the service control manager (SCM) and register with it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context};
use tokio_util::sync::CancellationToken;
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{
    self, ServiceControlHandlerResult, ServiceStatusHandle,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use super::eventlog::{self, Event};
use super::{
    default_config_path, default_config_yaml, program_data, Supervisor, DESCRIPTION, DISPLAY_NAME,
    WINDOWS_DIR_NAME, WINDOWS_SERVICE_NAME,
};
use crate::config::Config;

const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: i32 = 1063;
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_ACCESS_DENIED: i32 = 5;

/// The SCM calls `service_main` without our command line, so it is kept here.
static CONFIG_PATH: OnceLock<PathBuf> = OnceLock::new();

define_windows_service!(ffi_service_main, service_main);

/// `goatgan service run`: hands the process to the SCM dispatcher.
pub fn run_service(config: PathBuf) -> anyhow::Result<()> {
    CONFIG_PATH.set(config).expect("set once");
    if let Err(e) = service_dispatcher::start(WINDOWS_SERVICE_NAME, ffi_service_main) {
        if win32_code(&e) == Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) {
            bail!("`goatgan service run` is started by the Windows service manager. To run in this console use `goatgan run`.");
        }
        return Err(e.into());
    }
    Ok(())
}

fn win32_code(e: &windows_service::Error) -> Option<i32> {
    match e {
        windows_service::Error::Winapi(io) => io.raw_os_error(),
        _ => None,
    }
}

fn service_main(_args: Vec<OsString>) {
    // Nothing reaches a console here: errors go to the log file, the event
    // log and the exit code.
    if let Err(e) = run_under_scm() {
        let text = format!("Goatgan Repo stopped because of an error: {e:#}");
        tracing::error!("{text}");
        eventlog::report(Event::Failed, &text);
    }
}

struct Scm {
    handle: ServiceStatusHandle,
    checkpoint: std::sync::atomic::AtomicU32,
    config: PathBuf,
}

impl Scm {
    fn set(
        &self,
        state: ServiceState,
        accept: ServiceControlAccept,
        exit: ServiceExitCode,
        wait: Duration,
    ) {
        let checkpoint = match state {
            ServiceState::StartPending | ServiceState::StopPending => {
                self.checkpoint
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1
            }
            _ => 0,
        };
        let status = ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: exit,
            checkpoint,
            wait_hint: wait,
            process_id: None,
        };
        if let Err(e) = self.handle.set_service_status(status) {
            tracing::warn!(err = %e, "SetServiceStatus failed");
        }
    }
}

impl Supervisor for Scm {
    fn ready(&self, addr: &str) {
        eventlog::report(
            Event::Started,
            &format!(
                "Goatgan Repo started, listening on {addr} (configuration {})",
                self.config.display()
            ),
        );
        self.set(
            ServiceState::Running,
            ServiceControlAccept::STOP
                | ServiceControlAccept::SHUTDOWN
                | ServiceControlAccept::PRESHUTDOWN,
            ServiceExitCode::NO_ERROR,
            Duration::ZERO,
        );
    }

    fn stopping(&self) {
        self.draining();
    }

    fn draining(&self) {
        self.set(
            ServiceState::StopPending,
            ServiceControlAccept::empty(),
            ServiceExitCode::NO_ERROR,
            Duration::from_secs(10),
        );
    }
}

fn run_under_scm() -> anyhow::Result<()> {
    let config = CONFIG_PATH.get().cloned().context("no --config given")?;
    let log_dir = config
        .parent()
        .map(|d| d.join("logs"))
        .unwrap_or_else(|| program_data().join(WINDOWS_DIR_NAME).join("logs"));
    // Read before logging starts, which needs `telemetry`; a bad file is
    // logged and reported below like any other start error.
    let loaded = Config::load(Some(&config));
    let otlp = loaded.as_ref().ok().and_then(|c| c.telemetry.otlp.as_ref());
    let _guard = super::init_logging(Some(&log_dir), otlp)?;

    let token = CancellationToken::new();
    let stop = token.clone();
    let handle =
        service_control_handler::register(WINDOWS_SERVICE_NAME, move |control| match control {
            ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown => {
                stop.cancel();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        })?;
    let scm = Scm {
        handle,
        checkpoint: Default::default(),
        config: config.clone(),
    };
    scm.set(
        ServiceState::StartPending,
        ServiceControlAccept::empty(),
        ServiceExitCode::NO_ERROR,
        Duration::from_secs(30),
    );
    tracing::info!(config = %config.display(), "starting as a Windows service");

    // Errors from here on are reported as a failed stop, so the SCM's
    // recovery actions (restart) apply to a bad configuration as well.
    let res = loaded
        .with_context(|| format!("load {}", config.display()))
        .and_then(|cfg| {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(super::serve(&cfg, token, &scm))
        });
    if res.is_ok() {
        eventlog::report(Event::Stopped, "Goatgan Repo stopped");
    }
    let exit = match &res {
        Ok(()) => ServiceExitCode::NO_ERROR,
        // A service-specific code makes the SCM apply the recovery (restart) actions.
        Err(_) => ServiceExitCode::ServiceSpecific(1),
    };
    scm.set(
        ServiceState::Stopped,
        ServiceControlAccept::empty(),
        exit,
        Duration::ZERO,
    );
    res
}

// ---- install / uninstall / control ----

fn manager(access: ServiceManagerAccess) -> anyhow::Result<ServiceManager> {
    ServiceManager::local_computer(None::<&str>, access).map_err(|e| match win32_code(&e) {
        Some(ERROR_ACCESS_DENIED) => anyhow::anyhow!("this needs administrator rights: run it from an elevated (Run as administrator) terminal"),
        _ => e.into(),
    })
}

pub struct InstallOptions {
    pub config: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub start: bool,
    /// Add the Windows Defender Firewall rule for goatgan.exe.
    pub open_firewall: bool,
}

pub fn install(opts: InstallOptions) -> anyhow::Result<()> {
    let mgr = manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    if mgr
        .open_service(WINDOWS_SERVICE_NAME, ServiceAccess::QUERY_STATUS)
        .is_ok()
    {
        bail!("the {WINDOWS_SERVICE_NAME} service already exists. Run `goatgan service uninstall` first to replace it.");
    }
    let exe = std::env::current_exe()?.canonicalize()?;
    let exe = PathBuf::from(exe.display().to_string().trim_start_matches(r"\\?\"));
    for p in [exe.parent().context("the binary has no folder")?, &exe] {
        if let Some(why) = changeable_by_others(p)? {
            bail!(
                "{} cannot hold the binary of a LocalSystem service: {why}. Copy goatgan.exe to a \
                 folder only administrators can change, such as C:\\Program Files\\goatgan, and run \
                 it from there",
                p.display()
            );
        }
    }
    let default_place = opts.config.is_none();
    let config = match opts.config {
        Some(p) => std::path::absolute(p)?,
        None => default_config_path().expect("windows has a default"),
    };
    let base = config
        .parent()
        .context("config path has no parent")?
        .to_path_buf();
    // Folder permissions are only tightened on folders this install creates,
    // never on a folder the operator pointed at that may hold other things.
    let mut created = Vec::new();
    if !base.exists() {
        created.push(base.clone());
    } else if default_place {
        trusted_default(&base)?;
        if config.exists() {
            trusted_default(&config)?;
        }
    }
    std::fs::create_dir_all(&base)?;
    if !config.exists() {
        let data = opts
            .data_dir
            .clone()
            .unwrap_or_else(super::default_data_dir);
        std::fs::write(
            &config,
            default_config_yaml(&std::path::absolute(&data)?, ":8081"),
        )?;
        println!("wrote default configuration {}", config.display());
    } else if opts.data_dir.is_some() {
        println!(
            "note: {} exists; --data-dir is ignored, its data.dir is used",
            config.display()
        );
    }
    let cfg = Config::load(Some(&config)).with_context(|| format!("check {}", config.display()))?;
    if !cfg.data.dir.exists() && !created.iter().any(|c| cfg.data.dir.starts_with(c)) {
        created.push(cfg.data.dir.clone());
    } else if default_place && !created.iter().any(|c| cfg.data.dir.starts_with(c)) {
        trusted_default(&cfg.data.dir)?;
    }
    std::fs::create_dir_all(&cfg.data.dir)?;
    std::fs::create_dir_all(base.join("logs"))?;

    let info = ServiceInfo {
        name: WINDOWS_SERVICE_NAME.into(),
        display_name: DISPLAY_NAME.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.clone(),
        launch_arguments: vec![
            "service".into(),
            "run".into(),
            "--config".into(),
            config.clone().into(),
        ],
        dependencies: vec![],
        // LocalSystem: the console changes the firewall rule (host/firewall.rs).
        account_name: None,
        account_password: None,
    };
    let svc = mgr.create_service(&info, ServiceAccess::CHANGE_CONFIG | ServiceAccess::START)?;
    svc.set_description(DESCRIPTION)?;
    svc.set_delayed_auto_start(true)?;
    svc.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 3600)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(5),
            },
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(5),
            },
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(60),
            },
        ]),
    })?;
    svc.set_failure_actions_on_non_crash_failures(true)?;
    svc.set_preshutdown_timeout(cfg.server.shutdown_timeout + Duration::from_secs(15))?;
    eventlog::register(&exe)?;
    println!(
        "installed service {WINDOWS_SERVICE_NAME} ({}) running as LocalSystem",
        exe.display()
    );

    // setup.code and session.key live under the data directory: only SYSTEM
    // (the service) and Administrators may open it.
    for dir in [&base, &cfg.data.dir] {
        if !created.iter().any(|c| dir.starts_with(c)) {
            println!("note: {} already existed, so its permissions were left as they are; make sure only SYSTEM and administrators can open it", dir.display());
        }
    }
    // Only the folder itself is set: Windows propagates the inheritable
    // entries to what is already inside (goatgan.yaml, data, logs). With /T,
    // icacls would also give each file a protected DACL without the (OI)(CI)
    // entries, which is an empty DACL that even the service cannot read.
    for dir in created {
        restrict(&dir).context("the service was installed but its folder permissions were not restricted")?;
    }

    super::firewall_on_install(&cfg, opts.open_firewall);
    if opts.start {
        svc.start::<&str>(&[])?;
        println!("started; logs: {}", base.join("logs").display());
    } else {
        println!("start it with: goatgan service start   (or: sc start {WINDOWS_SERVICE_NAME})");
    }
    println!("{}", crate::account::setup::first_admin_hint(&cfg));
    Ok(())
}

/// `goatgan write-config`, the MSI's step between copying files and starting
/// the service. Writes `config` when it is missing, and changes an existing one
/// only with `replace`.
pub fn write_config(
    config: &Path,
    settings: &goatgan_settings::Settings,
    replace: bool,
    open_firewall: bool,
) -> anyhow::Result<()> {
    if config.exists() {
        drop_unknown_keys(config)?;
    }
    if config.exists() && !replace {
        println!("kept {}", config.display());
        return Ok(());
    }
    settings.check().map_err(anyhow::Error::msg)?;
    if let Some(dir) = &settings.data_dir {
        let old = std::fs::read_to_string(config)
            .ok()
            .and_then(|t| goatgan_settings::Settings::read(&t).ok())
            .and_then(|s| s.data_dir);
        if old.as_ref() != Some(dir) {
            private_dir(Path::new(dir))?;
        }
    }
    let outcome = settings.apply(config, replace)?;
    let cfg = Config::load(Some(config)).or_else(|e| {
        match outcome {
            goatgan_settings::Outcome::Changed => {
                let mut backup = config.as_os_str().to_owned();
                backup.push(".bak");
                std::fs::copy(backup, config)?;
            }
            _ => std::fs::remove_file(config)?,
        }
        Err(e.context(format!("check {}", config.display())))
    })?;
    println!("wrote {}", config.display());
    super::firewall_on_install(&cfg, open_firewall);
    Ok(())
}

/// A file the server would refuse for keys it does not know is rewritten
/// without them, so the service can start; the file as it was stays beside it.
fn drop_unknown_keys(config: &Path) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(config)?;
    let Some((new, dropped)) = crate::config::without_unknown_keys(&text) else {
        return Ok(());
    };
    let mut old = config.as_os_str().to_owned();
    old.push(".old");
    std::fs::copy(config, old)?;
    std::fs::write(config, new)?;
    println!("removed unknown keys: {}", dropped.join(", "));
    Ok(())
}

/// A data folder the operator chose: `setup.code` and `session.key` go there.
/// A new or empty folder is set to SYSTEM and Administrators; one with files
/// must be Goatgan Repo data that others cannot change.
fn private_dir(dir: &Path) -> anyhow::Result<()> {
    let mut parts = dir.components();
    let on_drive = matches!(
        parts.next(),
        Some(std::path::Component::Prefix(p))
            if matches!(p.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_))
    );
    if !on_drive || !dir.is_absolute() {
        bail!(
            "{} is not a full path on a local drive, such as D:\\goatgan",
            dir.display()
        );
    }
    std::fs::create_dir_all(dir)?;
    let empty = std::fs::read_dir(dir)?.next().is_none();
    if !empty && !dir.join("goatgan.db").is_file() {
        bail!(
            "{} holds other files; choose an empty or a new folder",
            dir.display()
        );
    }
    // Restrict first: a folder just made still has what its parent hands down,
    // which at a drive root lets every user write.
    if empty {
        restrict(dir)?;
    }
    trusted_default(dir)
}

/// SYSTEM and Administrators only, inherited by what is inside.
fn restrict(dir: &Path) -> anyhow::Result<()> {
    let status = Command::new("icacls")
        .arg(dir)
        .args([
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
            "*S-1-5-32-544:(OI)(CI)F",
            "/Q",
        ])
        .status()?;
    if !status.success() {
        bail!("icacls failed on {}", dir.display());
    }
    Ok(())
}

fn open(access: ServiceAccess) -> anyhow::Result<windows_service::service::Service> {
    let mgr = manager(ServiceManagerAccess::CONNECT)?;
    mgr.open_service(WINDOWS_SERVICE_NAME, access)
        .map_err(|e| match win32_code(&e) {
            Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
                anyhow::anyhow!("the {WINDOWS_SERVICE_NAME} service is not installed")
            }
            Some(ERROR_ACCESS_DENIED) => {
                anyhow::anyhow!("this needs administrator rights: run it from an elevated terminal")
            }
            _ => e.into(),
        })
}

fn installed_config(svc: &windows_service::service::Service) -> anyhow::Result<PathBuf> {
    let cmd = svc.query_config()?.executable_path.display().to_string();
    let rest = cmd
        .split_once(" --config ")
        .context("no --config in the service command line")?
        .1
        .trim();
    Ok(PathBuf::from(rest.trim_matches('"')))
}

fn wait_for(
    svc: &windows_service::service::Service,
    want: ServiceState,
    timeout: Duration,
) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    while svc.query_status()?.current_state != want {
        if std::time::Instant::now() > deadline {
            bail!("timed out waiting for the service to reach {want:?}");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

pub fn uninstall(purge: bool, yes: bool) -> anyhow::Result<()> {
    let svc = open(
        ServiceAccess::QUERY_STATUS
            | ServiceAccess::QUERY_CONFIG
            | ServiceAccess::STOP
            | ServiceAccess::DELETE,
    )?;
    let config = installed_config(&svc)?;
    if svc.query_status()?.current_state != ServiceState::Stopped {
        svc.stop()?;
        wait_for(&svc, ServiceState::Stopped, Duration::from_secs(60))?;
    }
    svc.delete()?;
    drop(svc);
    if let Ok(cfg) = Config::load(Some(&config)) {
        super::firewall_on_uninstall(&cfg);
    }
    eventlog::unregister()?;
    println!("removed service {WINDOWS_SERVICE_NAME} and its event log source");
    let base = config.parent().map(PathBuf::from);
    if !purge {
        println!("configuration ({}) and data were kept", config.display());
        return Ok(());
    }
    let mut targets: Vec<PathBuf> = base.into_iter().collect();
    if let Ok(cfg) = Config::load(Some(&config)) {
        if !targets.iter().any(|t| cfg.data.dir.starts_with(t)) {
            targets.push(cfg.data.dir);
        }
    }
    let names = targets
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if !yes
        && !super::confirm(&format!(
            "Permanently delete {names}? This cannot be undone."
        ))?
    {
        println!("kept {names}");
        return Ok(());
    }
    for t in targets {
        if t.exists() {
            std::fs::remove_dir_all(&t)?;
            println!("deleted {}", t.display());
        }
    }
    Ok(())
}

pub fn control(verb: &str) -> anyhow::Result<()> {
    let svc = open(ServiceAccess::QUERY_STATUS | ServiceAccess::START | ServiceAccess::STOP)?;
    let stopped = || {
        svc.query_status()
            .map(|s| s.current_state == ServiceState::Stopped)
    };
    match verb {
        "start" => svc.start::<&str>(&[])?,
        "stop" => {
            svc.stop()?;
            wait_for(&svc, ServiceState::Stopped, Duration::from_secs(60))?;
        }
        "restart" => {
            if !stopped()? {
                svc.stop()?;
                wait_for(&svc, ServiceState::Stopped, Duration::from_secs(60))?;
            }
            svc.start::<&str>(&[])?;
        }
        _ => bail!("unknown action {verb}"),
    }
    println!("{verb}: ok");
    Ok(())
}

/// The default folder and what is in it, when they existed before the
/// install: a standard user may create `%ProgramData%\Goatgan Repo` first.
fn trusted_default(p: &Path) -> anyhow::Result<()> {
    match changeable_by_others(p)? {
        None => Ok(()),
        Some(why) => bail!(
            "{} already exists and {why}, so the LocalSystem service will not read its \
             configuration or keep its keys there. Remove it, or let only SYSTEM and \
             Administrators own and change it, then install again",
            p.display()
        ),
    }
}

/// SYSTEM, Administrators, TrustedInstaller.
const ADMIN_SIDS: [&str; 3] = [
    "S-1-5-18",
    "S-1-5-32-544",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];
/// Everyone, Authenticated Users, Users, INTERACTIVE.
const BROAD_SIDS: [&str; 4] = ["S-1-1-0", "S-1-5-11", "S-1-5-32-545", "S-1-5-4"];

/// Why someone other than an administrator could change `path`, if anyone
/// can: its owner, or an entry of its own access list that lets a broad
/// group write, delete or re-permission it.
fn changeable_by_others(path: &Path) -> anyhow::Result<Option<String>> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        GetAce, ACCESS_ALLOWED_ACE, ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID,
    };
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const INHERIT_ONLY_ACE: u8 = 0x08;
    // FILE_WRITE_DATA, FILE_APPEND_DATA, FILE_DELETE_CHILD, DELETE, WRITE_DAC,
    // WRITE_OWNER, GENERIC_ALL, GENERIC_WRITE.
    const CHANGE: u32 =
        0x2 | 0x4 | 0x40 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x1000_0000 | 0x4000_0000;

    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut owner: PSID = null_mut();
    let mut dacl: *mut ACL = null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    let err = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        )
    };
    if err != 0 {
        bail!(
            "read the permissions of {}: {}",
            path.display(),
            std::io::Error::from_raw_os_error(err as i32)
        );
    }
    let found = (|| -> anyhow::Result<Option<String>> {
        let owner = sid_string(owner)?;
        if !ADMIN_SIDS.contains(&owner.as_str()) {
            return Ok(Some(format!("it is owned by {owner}")));
        }
        if dacl.is_null() {
            return Ok(Some("it has no access list".into()));
        }
        for i in 0..unsafe { (*dacl).AceCount } {
            let mut ace = null_mut();
            if unsafe { GetAce(dacl, i.into(), &mut ace) } == 0 {
                bail!("read the permissions of {}", path.display());
            }
            let ace = unsafe { &*(ace as *const ACCESS_ALLOWED_ACE) };
            if ace.Header.AceType != ACCESS_ALLOWED_ACE_TYPE
                || ace.Header.AceFlags & INHERIT_ONLY_ACE != 0
                || ace.Mask & CHANGE == 0
            {
                continue;
            }
            let sid = sid_string(std::ptr::addr_of!(ace.SidStart) as PSID)?;
            if BROAD_SIDS.contains(&sid.as_str()) {
                return Ok(Some(format!("{sid} may change it")));
            }
        }
        Ok(None)
    })();
    unsafe { LocalFree(sd) };
    found
}

fn sid_string(sid: windows_sys::Win32::Security::PSID) -> anyhow::Result<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    let mut s = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut s) } == 0 {
        bail!("read a SID: {}", std::io::Error::last_os_error());
    }
    let len = (0..).take_while(|&i| unsafe { *s.add(i) } != 0).count();
    let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(s, len) });
    unsafe { LocalFree(s.cast()) };
    Ok(text)
}

pub async fn status() -> anyhow::Result<()> {
    let svc = open(ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG)?;
    println!("service: {:?}", svc.query_status()?.current_state);
    let config = installed_config(&svc)?;
    let cfg = Config::load(Some(&config))?;
    println!("config:  {}", config.display());
    println!("data:    {}", cfg.data.dir.display());
    super::print_health(&cfg).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_standard_users_can_change_are_found() {
        let open = tempfile::tempdir().unwrap();
        let granted = Command::new("icacls")
            .arg(open.path())
            .args(["/grant", "*S-1-5-32-545:(M)", "/Q"])
            .status()
            .unwrap();
        assert!(granted.success());
        assert!(changeable_by_others(open.path()).unwrap().is_some());
        let windir = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        assert_eq!(
            changeable_by_others(&windir.join("System32")).unwrap(),
            None
        );
    }
}
