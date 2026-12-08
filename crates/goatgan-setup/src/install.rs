//! What is on this computer, and the Windows Installer run.

use std::ffi::c_void;
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use goatgan_settings::Settings;
use windows_sys::Win32::System::ApplicationInstallationAndServicing as msi;
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR};

const MSI: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/goatgan.msi"));
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Nothing,
    /// Not installed, but a configuration is left from before.
    Config,
    Older,
    Same,
    Newer(String),
}

fn env_dir(name: &str, fallback: &str) -> PathBuf {
    std::env::var_os(name).map_or_else(|| fallback.into(), PathBuf::from)
}

pub fn config_dir() -> PathBuf {
    env_dir("ProgramData", r"C:\ProgramData").join("Goatgan Repo")
}

pub fn program_dir() -> PathBuf {
    env_dir("ProgramW6432", r"C:\Program Files").join("Goatgan Repo")
}

fn triple(v: &str) -> Vec<u64> {
    v.split(['.', '-'])
        .take(3)
        .filter_map(|n| n.parse().ok())
        .collect()
}

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn found() -> Found {
    let exe = program_dir().join(r"bin\goatgan.exe");
    let installed = exe.is_file().then(|| {
        let out = Command::new(&exe)
            .arg("--version")
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        out.ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.split_whitespace().last().map(str::to_string))
            .unwrap_or_default()
    });
    match installed {
        Some(v) if triple(&v) > triple(VERSION) => Found::Newer(v),
        Some(v) if triple(&v) == triple(VERSION) => Found::Same,
        Some(_) => Found::Older,
        None if config_dir().join("goatgan.yaml").exists() => Found::Config,
        None => Found::Nothing,
    }
}

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

/// A value from the package's `Property` table.
fn property(package: &Path, name: &str) -> Option<Vec<u16>> {
    let query = wide(
        format!("SELECT `Value` FROM `Property` WHERE `Property`='{name}'").as_ref(),
    );
    let path = wide(package.as_os_str());
    let (mut db, mut view, mut record) = (0, 0, 0);
    let mut value = [0u16; 64];
    let mut len = value.len() as u32;
    // SAFETY: the handles are checked in order, the buffers outlive the calls
    // and `len` is the buffer's size.
    unsafe {
        let ok = msi::MsiOpenDatabaseW(path.as_ptr(), msi::MSIDBOPEN_READONLY, &mut db) == 0
            && msi::MsiDatabaseOpenViewW(db, query.as_ptr(), &mut view) == 0
            && msi::MsiViewExecute(view, 0) == 0
            && msi::MsiViewFetch(view, &mut record) == 0
            && msi::MsiRecordGetStringW(record, 1, value.as_mut_ptr(), &mut len) == 0;
        for handle in [record, view, db] {
            if handle != 0 {
                msi::MsiCloseHandle(handle);
            }
        }
        ok.then(|| value[..=len as usize].to_vec())
    }
}

/// A message box for what stops setup before or outside its screens.
pub fn report(why: &str) {
    let text = format!(
        "{why}

The .msi from the same release installs without these screens."
    );
    let text = wide(text.as_ref());
    let title = wide("Goatgan Repo Setup".as_ref());
    // SAFETY: both strings are NUL-terminated and outlive the call.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_ICONERROR,
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// `clean` removes the installation, its configuration and data first.
    Install { clean: bool },
    Remove { delete: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Installed,
    /// Installed, and the service did not stay up.
    NotStarted,
    Removed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Stage {
    #[default]
    Removing,
    Deleting,
    Installing,
    Starting,
}

/// Where the run is, for the progress bar.
#[derive(Debug, Clone, Copy, Default)]
pub struct Progress {
    pub stage: Stage,
    /// 0 to 1 within the stage.
    pub done: f32,
    total: i32,
    ticks: i32,
    step: i32,
    scripting: bool,
}

static PROGRESS: Mutex<Option<Progress>> = Mutex::new(None);

fn shared() -> std::sync::MutexGuard<'static, Option<Progress>> {
    PROGRESS.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn progress() -> Progress {
    shared().unwrap_or_default()
}

fn stage(stage: Stage) {
    *shared() = Some(Progress {
        stage,
        ..Progress::default()
    });
}

/// Windows Installer's progress records ("Adding Custom Actions that report
/// progress" in its SDK): field 1 says what the other fields hold.
unsafe extern "system" fn on_message(
    _: *mut c_void,
    kind: u32,
    record: msi::MSIHANDLE,
) -> i32 {
    let field = |i| msi::MsiRecordGetInteger(record, i);
    let mut guard = shared();
    let Some(p) = guard.as_mut() else {
        return 0;
    };
    match kind & 0xff00_0000 {
        k if k == msi::INSTALLMESSAGE_PROGRESS as u32 => match field(1) {
            0 => {
                p.total = field(2);
                p.ticks = 0;
                p.step = 0;
                p.scripting = field(4) == 1;
            }
            1 => p.step = if field(3) == 1 { field(2) } else { 0 },
            2 => p.ticks += field(2),
            3 => p.total += field(2),
            _ => {}
        },
        k if k == msi::INSTALLMESSAGE_ACTIONDATA as u32 => p.ticks += p.step,
        _ => return 0,
    }
    if !p.scripting && p.total > 0 {
        let done = (p.ticks as f32 / p.total as f32).clamp(0.0, 1.0);
        p.done = p.done.max(done);
    }
    1 // IDOK
}

/// Runs `action` and waits. `properties` are the MSI's for an installation.
pub fn run(action: Action, properties: &[(&str, String)]) -> Result<Outcome, String> {
    if MSI.is_empty() {
        return Err("this build carries no MSI (set GOATGAN_MSI when building)".into());
    }
    carried(action, properties).map_err(|e| e.to_string())?;
    if matches!(action, Action::Remove { .. }) {
        return Ok(Outcome::Removed);
    }
    stage(Stage::Starting);
    Ok(if service_stays_up() {
        Outcome::Installed
    } else {
        Outcome::NotStarted
    })
}

/// The folders a clean installation or a removal with data deletes: the
/// configuration folder, and a data folder elsewhere that holds the database.
pub fn data_folders() -> Vec<PathBuf> {
    let base = config_dir();
    let data = std::fs::read_to_string(base.join("goatgan.yaml"))
        .ok()
        .and_then(|t| Settings::read(&t).ok())
        .and_then(|s| s.data_dir)
        .map(|d| base.join(d));
    let outside = data.filter(|d| {
        !d.starts_with(&base) && d.parent().is_some() && d.join("goatgan.db").is_file()
    });
    outside.into_iter().chain([base]).collect()
}

fn delete(folders: &[PathBuf]) -> io::Result<()> {
    for folder in folders {
        match std::fs::remove_dir_all(folder) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(io::Error::other(format!("{}: {e}", folder.display())));
            }
            _ => {}
        }
    }
    Ok(())
}

/// The MSI does not wait for the service, and one that cannot read its
/// configuration stops a moment after it starts.
fn service_stays_up() -> bool {
    let sc = env_dir("SystemRoot", r"C:\Windows").join(r"System32\sc.exe");
    let mut running = false;
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let query = Command::new(&sc)
            .args(["query", "Goatgan"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let Ok(out) = query else {
            return false;
        };
        let state = String::from_utf8_lossy(&out.stdout);
        if state.contains("STOPPED") {
            return false;
        }
        running = state.contains("RUNNING");
    }
    running
}

fn log_path() -> PathBuf {
    std::env::temp_dir().join("goatgan-setup.log")
}

fn finished(code: u32) -> io::Result<()> {
    match code {
        0 | 1641 | 3010 => Ok(()),
        code => Err(io::Error::other(format!(
            "Windows Installer {code}\n{}",
            log_path().display()
        ))),
    }
}

/// Windows Installer without its windows, reporting here and to the log.
fn quiet_installer() {
    let filter = msi::INSTALLLOGMODE_PROGRESS as u32 | msi::INSTALLLOGMODE_ACTIONDATA as u32;
    let log = wide(log_path().as_os_str());
    // SAFETY: the handler is a function and needs no context; the strings are
    // NUL-terminated.
    unsafe {
        msi::MsiSetInternalUI(msi::INSTALLUILEVEL_NONE, std::ptr::null_mut());
        msi::MsiSetExternalUIRecord(
            Some(on_message),
            filter,
            std::ptr::null_mut(),
            None,
        );
        // Everything up to verbose, appended so a removal stays in the log.
        msi::MsiEnableLogW(0x1fff, log.as_ptr(), msi::INSTALLLOGATTRIBUTES_APPEND as u32);
    }
}

/// Removes every installed version of this product.
fn uninstall(package: &Path) -> io::Result<()> {
    let Some(upgrade) = property(package, "UpgradeCode") else {
        return Err(io::Error::other("the package has no UpgradeCode"));
    };
    let options = wide("REBOOT=ReallySuppress".as_ref());
    let mut codes = Vec::new();
    let mut code = [0u16; 39];
    // SAFETY: `code` holds a product code and its NUL.
    while unsafe {
        msi::MsiEnumRelatedProductsW(upgrade.as_ptr(), 0, codes.len() as u32, code.as_mut_ptr())
    } == 0
    {
        codes.push(code);
    }
    for code in codes {
        // SAFETY: both strings are NUL-terminated.
        finished(unsafe {
            msi::MsiConfigureProductExW(
                code.as_ptr(),
                0,
                msi::INSTALLSTATE_ABSENT,
                options.as_ptr(),
            )
        })?;
    }
    Ok(())
}

fn install(package: &Path, properties: &[(&str, String)]) -> io::Result<()> {
    let mut options = String::from("REBOOT=ReallySuppress");
    for (name, value) in properties {
        options.push_str(&format!(" {name}=\"{value}\""));
    }
    // The same package installed again needs `REINSTALL`.
    let installed = property(package, "ProductCode").is_some_and(|code| {
        // SAFETY: the code is NUL-terminated.
        unsafe { msi::MsiQueryProductStateW(code.as_ptr()) == msi::INSTALLSTATE_DEFAULT }
    });
    if installed {
        options.push_str(" REINSTALL=ALL REINSTALLMODE=vomus");
    }
    let (path, options) = (wide(package.as_os_str()), wide(options.as_ref()));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    finished(unsafe { msi::MsiInstallProductW(path.as_ptr(), options.as_ptr()) })
}

fn carried(action: Action, properties: &[(&str, String)]) -> io::Result<()> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("goatgan-setup-{stamp}"));
    std::fs::create_dir(&dir)?;
    let package = dir.join("goatgan.msi");
    std::fs::File::create_new(&package)?.write_all(MSI)?;
    // Setup runs elevated and %TEMP% belongs to the same user's other
    // programs: hold the file so they cannot swap it, and read it back.
    let mut held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ
        .open(&package)?;
    let mut written = Vec::new();
    held.read_to_end(&mut written)?;
    if written != MSI {
        return Err(io::Error::other(
            "the package in the temporary folder was changed",
        ));
    }

    let _ = std::fs::remove_file(log_path());
    quiet_installer();
    // Read before the removal, while the configuration is certainly there.
    let folders = data_folders();
    let result = (|| {
        let (remove, wipe) = match action {
            Action::Install { clean } => (clean, clean),
            Action::Remove { delete } => (true, delete),
        };
        if remove {
            stage(Stage::Removing);
            uninstall(&package)?;
        }
        if wipe {
            stage(Stage::Deleting);
            delete(&folders)?;
        }
        if matches!(action, Action::Install { .. }) {
            stage(Stage::Installing);
            install(&package, properties)?;
        }
        Ok(())
    })();
    drop(held);
    let _ = std::fs::remove_dir_all(&dir);
    result
}
