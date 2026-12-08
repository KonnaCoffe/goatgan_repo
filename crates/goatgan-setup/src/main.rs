//! `goatgan-<version>-windows-x86_64-setup.exe`: asks for the settings in
//! Korean or English and installs the MSI it carries (docs/architecture.md 8.5).

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod install;
#[cfg(windows)]
mod text;

#[cfg(windows)]
fn main() {
    // There is no console, so a failure would otherwise close without a word.
    std::panic::set_hook(Box::new(|panic| install::report(&panic.to_string())));
    if let Err(e) = app::run() {
        install::report(&e.to_string());
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("goatgan-setup is the Windows setup program");
}
