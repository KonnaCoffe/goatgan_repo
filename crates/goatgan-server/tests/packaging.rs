//! The deb, rpm and msi packages ship files that `goatgan service install`
//! would otherwise generate. These tests keep the checked-in copies equal to
//! the generators. After changing a generator, refresh the files with
//!
//!     GOATGAN_BLESS=1 cargo test -p goatgan-server --test packaging

use std::path::{Path, PathBuf};

use goatgan_server::config::Config;
use goatgan_server::host::{self, systemd};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Compares `path` with `expected`, or rewrites it when `GOATGAN_BLESS` is set.
fn check(rel: &str, expected: &str) {
    let path = repo_root().join(rel);
    if std::env::var_os("GOATGAN_BLESS").is_some() {
        std::fs::write(&path, expected).unwrap();
        return;
    }
    let actual = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        actual == expected,
        "{rel} is out of date with the code that generates it.\n\
         Run `GOATGAN_BLESS=1 cargo test -p goatgan-server --test packaging` and commit the result.\n\
         --- expected ---\n{expected}"
    );
}

fn linux_config() -> String {
    host::default_config_yaml(Path::new("/var/lib/goatgan"), ":8081")
}

#[test]
fn linux_default_config_matches_service_install() {
    check("packaging/linux/goatgan.yaml", &linux_config());
}

#[test]
fn linux_unit_matches_service_install() {
    let cfg: Config = serde_yaml::from_str(&linux_config()).unwrap();
    let unit = systemd::packaged_unit_file(
        host::listen_port(&cfg.server.listen),
        cfg.server.shutdown_timeout,
    );
    assert_eq!(
        systemd::config_from_unit(&unit).unwrap(),
        PathBuf::from("/etc/goatgan/goatgan.yaml")
    );
    check("packaging/linux/goatgan.service", &unit);
}

/// The MSI's config uses a relative data directory, which resolves next to the
/// config file: `%ProgramData%\Goatgan Repo\data`, the same place `service install` uses.
#[test]
fn windows_default_config_matches_service_install() {
    let yaml = host::default_config_yaml(Path::new("data"), ":8081");
    check("crates/goatgan-server/wix/goatgan.yaml", &yaml);

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("goatgan.yaml");
    std::fs::write(&file, &yaml).unwrap();
    let cfg = Config::load(Some(&file)).unwrap();
    assert_eq!(cfg.data.dir, dir.path().join("data"));
}

/// SID of the virtual account `NT SERVICE\<name>`: S-1-5-80 followed by the
/// SHA-1 of the upper-case name in UTF-16LE, read as five little-endian u32s.
fn service_sid(name: &str) -> String {
    use sha1::{Digest, Sha1};
    let utf16: Vec<u8> = name
        .to_uppercase()
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let hash = Sha1::digest(&utf16);
    let parts: Vec<String> = hash
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c).to_string())
        .collect();
    format!("S-1-5-80-{}", parts.join("-"))
}

#[test]
fn service_sid_of_a_known_service() {
    // Published SID of NT SERVICE\TrustedInstaller.
    assert_eq!(
        service_sid("TrustedInstaller"),
        "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"
    );
}

/// `wix/main.wxs` repeats what `windows::install` sets through the SCM API.
#[test]
fn msi_service_matches_service_install() {
    let wxs =
        std::fs::read_to_string(repo_root().join("crates/goatgan-server/wix/main.wxs")).unwrap();
    let expect = [
        format!("Name='{}'", host::WINDOWS_SERVICE_NAME),
        format!("DisplayName='{}'", host::DISPLAY_NAME),
        format!("Description='{}'", host::DESCRIPTION),
        "Account='NT SERVICE\\Goatgan'".to_string(),
        "Start='auto'".to_string(),
        "DelayedAutoStart='yes'".to_string(),
        "FailureActionsWhen='failedToStopOrReturnedError'".to_string(),
        // shutdownTimeout (30 s) + 15 s, as in windows::install
        "PreShutdownDelay='45000'".to_string(),
        // Recovery: restart after 5 s, 5 s, then 60 s; failure count reset after a day.
        "failure Goatgan reset= 86400 actions= restart/5000/restart/5000/restart/60000".to_string(),
        "Arguments='service run --config \"[GOATGANDATADIR]goatgan.yaml\"'".to_string(),
        // The event source `service install` registers (host/eventlog.rs).
        format!("Key='{}'", host::eventlog::SOURCE_KEY),
        format!(
            "<Directory Id='GOATGANDATADIR' Name='{}'>",
            host::WINDOWS_DIR_NAME
        ),
        "<RegistryValue Name='EventMessageFile' Type='expandable' Value='[#GoatganExe]' />"
            .to_string(),
        "<RegistryValue Name='TypesSupported' Type='integer' Value='7' />".to_string(),
    ];
    // Same grants as the icacls call: SYSTEM and Administrators full, the service modify.
    let sddl = format!(
        "Sddl='D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;{})'",
        service_sid(host::WINDOWS_SERVICE_NAME)
    );
    let expect = expect.into_iter().chain([sddl]).collect::<Vec<_>>();
    for e in &expect {
        assert!(wxs.contains(e.as_str()), "wix/main.wxs lacks {e}");
    }
}
