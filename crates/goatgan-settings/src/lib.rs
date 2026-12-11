//! The settings the Windows installer asks for: their rules, the default
//! `goatgan.yaml`, and how a chosen value gets into a file.

use std::io;
use std::path::Path;

/// What an installer asks. `None` leaves the file's value, or the default in a
/// new file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub listen: Option<String>,
    /// `Some("")` removes `server.baseUrl`.
    pub base_url: Option<String>,
    pub data_dir: Option<String>,
    pub network_mode: Option<String>,
    pub update_check: Option<bool>,
    pub update_remote: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The file existed and nobody asked to change it.
    Kept,
    Created,
    /// The old file is beside the new one as `<name>.bak`.
    Changed,
}

/// A `listen` such as `:8081`, `127.0.0.1:80` or `[::]:443`.
pub fn check_listen(l: &str) -> Result<(), String> {
    let Some((host, port)) = l.rsplit_once(':') else {
        return Err("listen: write host:port or :port, like :8081".into());
    };
    match port.parse::<u16>() {
        Ok(p) if p > 0 => {}
        _ => return Err(format!("listen: {port:?} is not a port (1-65535)")),
    }
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if !host.is_empty() && host.parse::<std::net::IpAddr>().is_err() && host != "localhost" {
        return Err(format!("listen: {host:?} is not an IP address"));
    }
    Ok(())
}

/// An `http` or `https` URL with a host and nothing after the path.
pub fn check_base_url(b: &str) -> Result<(), String> {
    let u = url::Url::parse(b).map_err(|e| format!("baseUrl: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err("baseUrl: use http:// or https://".into());
    }
    if u.host_str().is_none_or(str::is_empty) {
        return Err("baseUrl: a host name is required".into());
    }
    if u.query().is_some() || u.fragment().is_some() || !u.username().is_empty() {
        return Err("baseUrl: no query, fragment or user name".into());
    }
    Ok(())
}

impl Settings {
    pub fn check(&self) -> Result<(), String> {
        if let Some(l) = &self.listen {
            check_listen(l)?;
        }
        if let Some(b) = self.base_url.as_deref().filter(|b| !b.is_empty()) {
            check_base_url(b)?;
        }
        if let Some(m) = &self.network_mode {
            if !["online", "offline", "auto"].contains(&m.as_str()) {
                return Err(format!(
                    "network mode must be online, offline or auto, not {m:?}"
                ));
            }
        }
        let text = [&self.listen, &self.base_url, &self.data_dir];
        if text.iter().any(|v| {
            v.as_deref()
                .is_some_and(|v| v.chars().any(|c| c.is_control() || c == '"'))
        }) {
            return Err("values cannot hold quotes or line breaks".into());
        }
        Ok(())
    }

    /// The values a configuration file holds.
    pub fn read(yaml: &str) -> Result<Self, String> {
        let doc: serde_yaml::Value = serde_yaml::from_str(yaml).map_err(|e| e.to_string())?;
        let text = |a: &str, b: &str| doc[a][b].as_str().map(str::to_string);
        Ok(Self {
            listen: text("server", "listen"),
            base_url: text("server", "baseUrl"),
            data_dir: text("data", "dir"),
            network_mode: text("network", "mode"),
            update_check: doc["update"]["check"].as_bool(),
            update_remote: doc["update"]["remote"].as_bool(),
        })
    }

    /// `(section, key, YAML value)`; `None` removes the key.
    fn edits(&self) -> Vec<(&'static str, &'static str, Option<String>)> {
        let mut e = Vec::new();
        if let Some(v) = &self.listen {
            e.push(("server", "listen", Some(quote(v))));
        }
        if let Some(v) = &self.base_url {
            e.push(("server", "baseUrl", (!v.is_empty()).then(|| quote(v))));
        }
        if let Some(v) = &self.data_dir {
            e.push(("data", "dir", Some(quote(v))));
        }
        if let Some(v) = &self.network_mode {
            e.push(("network", "mode", Some(v.clone())));
        }
        if let Some(v) = self.update_check {
            e.push(("update", "check", Some(v.to_string())));
        }
        if let Some(v) = self.update_remote {
            e.push(("update", "remote", Some(v.to_string())));
        }
        e
    }

    /// `yaml` with these values; every other line stays as it is.
    pub fn patch(&self, yaml: &str) -> Result<String, String> {
        let mut text = yaml.to_string();
        for (section, key, value) in self.edits() {
            text = set(&text, section, key, value.as_deref())?;
        }
        Ok(text)
    }

    /// Writes `path` when it is missing. An existing file changes only with
    /// `replace`.
    pub fn apply(&self, path: &Path, replace: bool) -> io::Result<Outcome> {
        let exists = path.exists();
        if exists && !replace {
            return Ok(Outcome::Kept);
        }
        let invalid = |e: String| io::Error::new(io::ErrorKind::InvalidData, e);
        self.check().map_err(invalid)?;
        let old = if exists {
            std::fs::read_to_string(path)?
        } else {
            default_yaml("data", ":8081")
        };
        let new = self.patch(&old).map_err(invalid)?;
        if exists {
            let mut backup = path.as_os_str().to_owned();
            backup.push(".bak");
            std::fs::copy(path, backup)?;
        }
        std::fs::write(path, new)?;
        Ok(if exists {
            Outcome::Changed
        } else {
            Outcome::Created
        })
    }
}

/// Single-quoted YAML, so Windows backslashes stay literal.
fn quote(v: &str) -> String {
    format!("'{}'", v.replace('\'', "''"))
}

/// Replaces, adds or removes `section.key` in block-style YAML.
fn set(yaml: &str, section: &str, key: &str, value: Option<&str>) -> Result<String, String> {
    let eol = if yaml.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = yaml.lines().map(str::to_string).collect();
    let header = format!("{section}:");
    let start = lines.iter().position(|l| {
        l.strip_prefix(&header)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    });
    let Some(start) = start else {
        if let Some(v) = value {
            lines.push(header);
            lines.push(format!("  {key}: {v}"));
        }
        return Ok(lines.join(eol) + eol);
    };
    let rest = lines[start][header.len()..].trim();
    if !rest.is_empty() && !rest.starts_with('#') {
        return Err(format!(
            "{section}: is written on one line; edit the file by hand"
        ));
    }
    let end = lines[start + 1..]
        .iter()
        .position(|l| !l.is_empty() && !l.starts_with([' ', '#']))
        .map_or(lines.len(), |i| start + 1 + i);
    let indent = lines[start + 1..end]
        .iter()
        .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .map_or(2, |l| l.len() - l.trim_start().len());
    let prefix = format!("{}{key}:", " ".repeat(indent));
    let found = (start + 1..end).find(|&i| lines[i].starts_with(&prefix));
    match (found, value) {
        (Some(i), Some(v)) => lines[i] = format!("{prefix} {v}"),
        (Some(i), None) => drop(lines.remove(i)),
        (None, Some(v)) => lines.insert(start + 1, format!("{prefix} {v}")),
        (None, None) => {}
    }
    Ok(lines.join(eol) + eol)
}

/// The configuration a new installation starts with.
pub fn default_yaml(data_dir: &str, listen: &str) -> String {
    let data = quote(data_dir);
    format!(
        r#"# Goatgan Repo configuration. Relative paths are relative to this file.
server:
  listen: "{listen}"
  # baseUrl: "https://repo.example.com"   # external URL when behind a reverse proxy
  # trustedProxies: ["10.0.0.5"]          # proxies whose X-Forwarded-For names the client
  shutdownTimeout: 30s
data:
  dir: {data}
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
repositories:           # created at startup when absent (a deleted one comes back)
  - {{ name: maven-central,  format: maven2, kind: proxy, proxy: {{ url: "https://repo1.maven.org/maven2/" }} }}
  - {{ name: gradle-plugins, format: maven2, kind: proxy, proxy: {{ url: "https://plugins.gradle.org/m2/" }} }}
  - {{ name: maven-egovframe, format: maven2, kind: proxy, proxy: {{ url: "https://maven.egovframe.go.kr/maven/" }} }}
  - {{ name: maven-releases, format: maven2, kind: hosted }}
  - {{ name: maven-snapshots, format: maven2, kind: hosted }}
  - name: maven-public
    format: maven2
    kind: group
    group: {{ members: [maven-releases, maven-snapshots, maven-central, gradle-plugins, maven-egovframe] }}
  - {{ name: npmjs, format: npm, kind: proxy, proxy: {{ url: "https://registry.npmjs.org/" }} }}
  - {{ name: npm-hosted, format: npm, kind: hosted }}
  - name: npm-public
    format: npm
    kind: group
    group: {{ members: [npm-hosted, npmjs] }}
  - {{ name: docker-hub, format: docker, kind: proxy, proxy: {{ url: "https://registry-1.docker.io" }} }}
  - {{ name: crates-io, format: cargo, kind: proxy, proxy: {{ url: "https://index.crates.io/" }} }}
  - {{ name: pypi-org, format: pypi, kind: proxy, proxy: {{ url: "https://pypi.org/simple/" }} }}
  - {{ name: pypi-hosted, format: pypi, kind: hosted }}
  - name: pypi-public
    format: pypi
    kind: group
    group: {{ members: [pypi-hosted, pypi-org] }}
  - {{ name: go-proxy, format: go, kind: proxy, proxy: {{ url: "https://proxy.golang.org/" }} }}
  - {{ name: go-hosted, format: go, kind: hosted }}
  - name: go-public
    format: go
    kind: group
    group: {{ members: [go-hosted, go-proxy] }}
  - {{ name: helm-hosted, format: helm, kind: hosted }}
  - {{ name: gradle-dist, format: raw, kind: proxy, proxy: {{ url: "https://services.gradle.org/distributions/" }} }}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chosen() -> Settings {
        Settings {
            listen: Some(":9090".into()),
            base_url: Some("https://repo.example.com".into()),
            data_dir: Some(r"D:\데이터\it's".into()),
            network_mode: Some("offline".into()),
            update_check: Some(true),
            update_remote: Some(true),
        }
    }

    #[test]
    fn a_new_file_holds_the_chosen_values() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("goatgan.yaml");
        assert_eq!(chosen().apply(&file, false).unwrap(), Outcome::Created);
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(Settings::read(&text).unwrap(), chosen());
    }

    #[test]
    fn nothing_chosen_writes_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("goatgan.yaml");
        Settings::default().apply(&file, false).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            default_yaml("data", ":8081")
        );
    }

    #[test]
    fn an_existing_file_stays_without_replace() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("goatgan.yaml");
        std::fs::write(&file, "server:\n  listen: \":1\"\n").unwrap();
        assert_eq!(chosen().apply(&file, false).unwrap(), Outcome::Kept);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "server:\n  listen: \":1\"\n"
        );
    }

    #[test]
    fn replacing_keeps_other_lines_and_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("goatgan.yaml");
        let old = "# mine\r\nserver:\r\n    listen: ':1'\r\n    baseUrl: 'http://a'\r\n\
                   database:\r\n  url: postgres://x   # keep\r\n";
        std::fs::write(&file, old).unwrap();
        let change = Settings {
            listen: Some(":2".into()),
            base_url: Some(String::new()),
            update_remote: Some(true),
            ..Settings::default()
        };
        assert_eq!(change.apply(&file, true).unwrap(), Outcome::Changed);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "# mine\r\nserver:\r\n    listen: ':2'\r\ndatabase:\r\n  url: postgres://x   # keep\r\n\
             update:\r\n  remote: true\r\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("goatgan.yaml.bak")).unwrap(),
            old
        );
    }

    #[test]
    fn bad_values_write_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("goatgan.yaml");
        for bad in [
            Settings {
                listen: Some(":0".into()),
                ..Settings::default()
            },
            Settings {
                base_url: Some("repo.example.com".into()),
                ..Settings::default()
            },
            Settings {
                data_dir: Some("a\"b".into()),
                ..Settings::default()
            },
        ] {
            assert!(bad.apply(&file, false).is_err(), "{bad:?}");
        }
        assert!(!file.exists());
    }
}
