//! The inbound firewall rule that lets other machines reach the server.
//!
//! * Windows: a Windows Defender Firewall rule named `Goatgan` for the
//!   `goatgan.exe` program, so it covers whatever port `server.listen` names.
//! * Linux: a TCP port rule in firewalld or ufw, whichever is active. A changed
//!   listen port moves the rule along ([`moved`]).
//!
//! Changing a rule needs administrator rights, which the installed service has
//! (root on Linux, LocalSystem on Windows). Every call runs the system's own
//! tool (`netsh`, `firewall-cmd`, `ufw`) and blocks: call it from
//! `spawn_blocking` inside the server.

use serde::Serialize;

/// Rule name on Windows (no spaces: netsh reads `name=` up to the next space).
pub const RULE_NAME: &str = super::WINDOWS_SERVICE_NAME;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// `windows`, `firewalld` or `ufw`; empty when no firewall this server can
    /// manage is active.
    pub firewall: String,
    /// `program` (any port of goatgan) or `port` (the listen port only).
    pub scope: String,
    pub port: u16,
    /// Other machines may connect through the firewall.
    pub allowed: bool,
    /// This process has the rights to change the rule.
    pub can_change: bool,
    /// Why nothing can be done, in a sentence; empty otherwise.
    pub note: String,
}

#[cfg(target_os = "linux")]
pub use linux::{allow, moved, remove, status};
#[cfg(windows)]
pub use windows::{allow, moved, remove, status};

#[cfg(not(any(target_os = "linux", windows)))]
pub fn status(port: u16) -> Status {
    Status {
        port,
        note: "the firewall is managed on Linux (firewalld, ufw) and Windows only".into(),
        ..Status::default()
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn allow(port: u16) -> anyhow::Result<Status> {
    anyhow::bail!("{}", status(port).note)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn remove(port: u16) -> anyhow::Result<Status> {
    anyhow::bail!("{}", status(port).note)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn moved(_old: u16, _new: u16) -> Option<String> {
    None
}

#[cfg(any(target_os = "linux", windows))]
fn output(cmd: &mut std::process::Command) -> anyhow::Result<std::process::Output> {
    use anyhow::Context;
    let name = cmd.get_program().to_string_lossy().into_owned();
    cmd.output().with_context(|| format!("run {name}"))
}

#[cfg(any(target_os = "linux", windows))]
fn check(cmd: &mut std::process::Command) -> anyhow::Result<()> {
    let out = output(cmd)?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(if out.stderr.is_empty() {
        &out.stdout
    } else {
        &out.stderr
    })
    .trim()
    .to_string();
    anyhow::bail!(
        "`{}` failed ({}): {text}",
        cmd.get_program().to_string_lossy(),
        out.status
    )
}

#[cfg(target_os = "linux")]
mod linux {
    use std::process::Command;

    use super::{check, output, Status};

    #[derive(Clone, Copy, PartialEq)]
    enum Tool {
        Firewalld,
        Ufw,
    }

    fn root() -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    fn installed(cmd: &str) -> bool {
        ["/usr/sbin", "/usr/bin", "/sbin", "/bin"]
            .iter()
            .any(|d| std::path::Path::new(d).join(cmd).exists())
    }

    fn firewalld_running() -> bool {
        output(Command::new("firewall-cmd").arg("--state"))
            .is_ok_and(|o| o.status.success() && o.stdout.starts_with(b"running"))
    }

    /// `ufw status` output, when ufw is active (it needs root to answer).
    fn ufw_active() -> Option<String> {
        let o = output(Command::new("ufw").arg("status")).ok()?;
        let text = String::from_utf8_lossy(&o.stdout).into_owned();
        (o.status.success() && text.lines().next()?.trim() == "Status: active").then_some(text)
    }

    fn ufw_allows(text: &str, port: u16) -> bool {
        let rule = format!("{port}/tcp");
        let bare = port.to_string();
        text.lines().any(|l| {
            let mut f = l.split_whitespace();
            let to = f.next().unwrap_or("");
            (to == rule || to == bare) && f.next() == Some("ALLOW")
        })
    }

    fn detect(port: u16) -> (Option<Tool>, Status) {
        let mut s = Status {
            port,
            scope: "port".into(),
            can_change: root(),
            ..Status::default()
        };
        if firewalld_running() {
            s.firewall = "firewalld".into();
            s.allowed =
                output(Command::new("firewall-cmd").arg(format!("--query-port={port}/tcp")))
                    .is_ok_and(|o| o.status.success());
            return (Some(Tool::Firewalld), s);
        }
        if installed("ufw") {
            if !root() {
                s.firewall = "ufw".into();
                s.note = "ufw answers only to root; the installed service runs as root".into();
                return (None, s);
            }
            if let Some(text) = ufw_active() {
                s.firewall = "ufw".into();
                s.allowed = ufw_allows(&text, port);
                return (Some(Tool::Ufw), s);
            }
        }
        s.can_change = false;
        s.note =
            "no active firewalld or ufw; if another firewall blocks the port, open it there".into();
        (None, s)
    }

    pub fn status(port: u16) -> Status {
        detect(port).1
    }

    fn change(port: u16, add: bool) -> anyhow::Result<Status> {
        let (tool, s) = detect(port);
        let Some(tool) = tool else {
            anyhow::bail!("{}", s.note);
        };
        if !s.can_change {
            anyhow::bail!(
                "changing the firewall needs root: run it with sudo, or from the installed service"
            );
        }
        let rule = format!("{port}/tcp");
        match (tool, add) {
            (Tool::Firewalld, _) => {
                let op = if add { "--add-port" } else { "--remove-port" };
                if add != s.allowed {
                    check(Command::new("firewall-cmd").arg(format!("{op}={rule}")))?;
                }
                // The permanent rule may differ from the running one; set both.
                let permanent = Command::new("firewall-cmd")
                    .args(["--permanent", &format!("--query-port={rule}")])
                    .output()
                    .is_ok_and(|o| o.status.success());
                if add != permanent {
                    check(
                        Command::new("firewall-cmd").args(["--permanent", &format!("{op}={rule}")]),
                    )?;
                }
            }
            (Tool::Ufw, true) => check(Command::new("ufw").args([
                "allow",
                &rule,
                "comment",
                super::super::DISPLAY_NAME,
            ]))?,
            (Tool::Ufw, false) => check(Command::new("ufw").args(["delete", "allow", &rule]))?,
        }
        Ok(status(port))
    }

    pub fn allow(port: u16) -> anyhow::Result<Status> {
        change(port, true)
    }

    pub fn remove(port: u16) -> anyhow::Result<Status> {
        change(port, false)
    }

    /// The listen port changed: if the old port was open, open the new one and
    /// close the old. Returns what was done, or why it could not be.
    pub fn moved(old: u16, new: u16) -> Option<String> {
        if old == new || !status(old).allowed {
            return None;
        }
        Some(match allow(new) {
            Ok(_) => match remove(old) {
                Ok(_) => format!("firewall: opened {new}/tcp, closed {old}/tcp"),
                Err(e) => format!("firewall: opened {new}/tcp; closing {old}/tcp failed: {e:#}"),
            },
            Err(e) => format!("firewall: opening {new}/tcp failed: {e:#}"),
        })
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn reads_ufw_rules() {
            let text = "Status: active\n\nTo                         Action      From\n--                         ------      ----\n8081/tcp                   ALLOW       Anywhere                   # Goatgan Repo\n22                         ALLOW       Anywhere\n9000/tcp                   DENY        Anywhere\n";
            assert!(super::ufw_allows(text, 8081));
            assert!(super::ufw_allows(text, 22));
            assert!(!super::ufw_allows(text, 9000));
            assert!(!super::ufw_allows(text, 80));
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    use super::{check, output, Status, RULE_NAME};

    fn exe() -> anyhow::Result<String> {
        let exe = std::env::current_exe()?.canonicalize()?;
        Ok(exe
            .display()
            .to_string()
            .trim_start_matches(r"\\?\")
            .to_string())
    }

    fn netsh() -> Command {
        let mut c = Command::new("netsh");
        c.args(["advfirewall", "firewall"]);
        c
    }

    /// The rule exists and names this executable.
    fn rule_allows(exe: &str) -> bool {
        output(netsh().args(["show", "rule", &format!("name={RULE_NAME}"), "verbose"])).is_ok_and(
            |o| {
                o.status.success()
                    && String::from_utf8_lossy(&o.stdout)
                        .to_lowercase()
                        .contains(&exe.to_lowercase())
            },
        )
    }

    pub fn status(port: u16) -> Status {
        let exe = exe().unwrap_or_default();
        Status {
            firewall: "windows".into(),
            scope: "program".into(),
            port,
            allowed: !exe.is_empty() && rule_allows(&exe),
            can_change: true,
            note: String::new(),
        }
    }

    fn delete() -> anyhow::Result<()> {
        let o = output(netsh().args(["delete", "rule", &format!("name={RULE_NAME}")]))?;
        // A missing rule is not an error here; anything else (no rights) is.
        if !o.status.success() && rule_exists() {
            anyhow::bail!(
                "netsh could not delete the rule (run as administrator): {}",
                String::from_utf8_lossy(&o.stdout).trim()
            );
        }
        Ok(())
    }

    fn rule_exists() -> bool {
        output(netsh().args(["show", "rule", &format!("name={RULE_NAME}")]))
            .is_ok_and(|o| o.status.success())
    }

    pub fn allow(port: u16) -> anyhow::Result<Status> {
        let exe = exe()?;
        delete()?;
        // raw_arg keeps the quotes netsh needs around a path with spaces.
        check(
            netsh()
                .args(["add", "rule", &format!("name={RULE_NAME}")])
                .args(["dir=in", "action=allow", "enable=yes", "profile=any"])
                .raw_arg(format!("program=\"{exe}\""))
                .raw_arg(format!("description=\"{}\"", super::super::DISPLAY_NAME)),
        )?;
        Ok(status(port))
    }

    pub fn remove(port: u16) -> anyhow::Result<Status> {
        delete()?;
        Ok(status(port))
    }

    /// The rule is for the program, so a new port needs nothing.
    pub fn moved(_old: u16, _new: u16) -> Option<String> {
        None
    }
}
