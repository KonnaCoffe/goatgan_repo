//! What is on this computer, and the msiexec run.

use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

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

/// Whether this very package is installed: `msiexec /i` then needs `REINSTALL`.
fn is_installed(package: &Path) -> bool {
    let query = wide("SELECT `Value` FROM `Property` WHERE `Property`='ProductCode'".as_ref());
    let path = wide(package.as_os_str());
    let (mut db, mut view, mut record) = (0, 0, 0);
    let mut code = [0u16; 64];
    let mut len = code.len() as u32;
    // SAFETY: the handles are checked in order, the buffers outlive the calls
    // and `len` is the buffer's size.
    unsafe {
        let ok = msi::MsiOpenDatabaseW(path.as_ptr(), msi::MSIDBOPEN_READONLY, &mut db) == 0
            && msi::MsiDatabaseOpenViewW(db, query.as_ptr(), &mut view) == 0
            && msi::MsiViewExecute(view, 0) == 0
            && msi::MsiViewFetch(view, &mut record) == 0
            && msi::MsiRecordGetStringW(record, 1, code.as_mut_ptr(), &mut len) == 0;
        for handle in [record, view, db] {
            if handle != 0 {
                msi::MsiCloseHandle(handle);
            }
        }
        ok && msi::MsiQueryProductStateW(code.as_ptr()) == msi::INSTALLSTATE_DEFAULT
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

/// Runs the carried MSI with `properties` and waits. The error names the log.
/// Installs, then says whether the service stayed up.
pub fn run(properties: &[(&str, String)]) -> Result<bool, String> {
    if MSI.is_empty() {
        return Err("this build carries no MSI (set GOATGAN_MSI when building)".into());
    }
    install(properties).map_err(|e| e.to_string())?;
    Ok(service_stays_up())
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

fn install(properties: &[(&str, String)]) -> io::Result<()> {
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

    let log = std::env::temp_dir().join("goatgan-setup.log");
    let msiexec = env_dir("SystemRoot", r"C:\Windows").join(r"System32\msiexec.exe");
    let mut cmd = Command::new(msiexec);
    cmd.raw_arg(format!(
        "/i \"{}\" /qn /norestart /l*v \"{}\"",
        package.display(),
        log.display()
    ));
    for (name, value) in properties {
        cmd.raw_arg(format!("{name}=\"{value}\""));
    }
    if is_installed(&package) {
        cmd.raw_arg("REINSTALL=ALL REINSTALLMODE=vomus");
    }
    let status = cmd.status();
    drop(held);
    let _ = std::fs::remove_dir_all(&dir);
    match status?.code() {
        Some(0 | 3010) => Ok(()),
        code => Err(io::Error::other(format!(
            "msiexec {}\n{}",
            code.map_or_else(|| "stopped".into(), |c| c.to_string()),
            log.display()
        ))),
    }
}
