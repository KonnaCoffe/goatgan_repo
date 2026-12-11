<p align="center">
  <img src="docs/brand/banner.png" alt="Goatgan Repo — the artifact storehouse for connected and air-gapped networks" width="100%">
</p>

<p align="center">
  <a href="https://github.com/KonnaCoffe/goatgan_repo/actions/workflows/release.yml"><img alt="Release" src="https://github.com/KonnaCoffe/goatgan_repo/actions/workflows/release.yml/badge.svg"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
  <img alt="Rust 2021" src="https://img.shields.io/badge/rust-2021-orange.svg?logo=rust">
  <img alt="Platforms" src="https://img.shields.io/badge/platform-linux%20%7C%20windows%20%7C%20macOS-lightgrey.svg">
  <img alt="Status" src="https://img.shields.io/badge/status-beta-yellow.svg">
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#features">Features</a> ·
  <a href="#client-setup">Client setup</a> ·
  <a href="docs/architecture.md">Architecture</a> ·
  <a href="CONTRIBUTING.md">Contributing</a> ·
  <a href="README.ko.md">한국어</a>
</p>

**Goatgan Repo** is a lightweight, self-hosted artifact repository written in Rust.
One binary serves Maven, npm, NuGet, PyPI, Go modules, Helm charts, Docker/OCI, Cargo, raw files, agent skills and MCP server catalogs as **hosted**, **proxy** and **group**
repositories, and keeps working when the network is cut off: switch to offline mode, carry packages across an
air gap as bundles, and keep building from what you have.

## Why Goatgan?

- **Built for air-gapped sites.** Online, offline and auto network modes, folder/zip/tar.gz imports, and
  export/import bundles that move a repository's content between disconnected networks.
- **One binary, no runtime.** SQLite metadata and content-addressed blobs (local disk or any S3-compatible store).
  No JVM, no external database, no CDN: the admin console and fonts ship inside the binary. When you want one,
  PostgreSQL, MySQL, MariaDB or SQL Server can hold the metadata instead.
- **Rules, not code.** Each format's caching, TTL and redeploy policy is a small YAML ruleset you can override
  per repository.
- **Least-privilege tokens.** A token's rights are always the intersection of its owner's role and its scopes,
  down to single repositories.
- **Runs as a real service.** `goatgan service install` registers a systemd unit or a Windows service;
  `.deb`, `.rpm` and `.msi` packages are provided.

## Features

| | |
|---|---|
| **Formats** | Maven 2, npm, NuGet v3, PyPI (simple API), Go modules (GOPROXY), Helm charts, Docker / OCI registry, Cargo (sparse index), Raw, Skill (agent skills), MCP server catalog (registry API v0.1) |
| **Hosted** | Uploads with validation, release redeploy protection (409), regenerated `maven-metadata.xml`, synthesized checksums |
| **Proxy** | Fetch on first request and cache, TTL revalidation (ETag / Last-Modified), negative cache for 404s, serve stale when the upstream is down |
| **Group** | Ordered lookup across members with merged metadata (Maven versions, npm packuments, NuGet registrations); a package an earlier hosted member holds is never taken from a later proxy |
| **Network modes** | `online` / `offline` / `auto`, switchable at runtime |
| **Air-gap bundles** | Export and import repository content between disconnected networks |
| **Auth** | Basic (password or token) and Bearer tokens, roles and scoped tokens, `npm login`, `docker login` |
| **HTTPS** | Built-in TLS (`server.tls`) that picks up renewed certificate files without a restart, or a reverse proxy in front |
| **Database** | SQLite by default; PostgreSQL, MySQL, MariaDB or SQL Server with `database.url`, and `goatgan db copy` to move between them |
| **Storage** | sha256-addressed blobs with deduplication, local disk or S3-compatible, optional fsync; several named storages, chosen per repository (`storages`) |
| **Browse** | Read-only `/browse/` pages for projects, versions and files, version badges, Markdown repository pages |
| **Operations** | Admin console with live requests, audit log, cleanup policies, blob GC, Prometheus `/metrics` and OpenTelemetry (`telemetry.otlp`), OpenAPI with an optional reference page (`api.docs`) |
| **Agents** | MCP endpoint `/mcp` on the same port: read tools, bulk import, prefetch and confirmed bulk delete, all under token scopes. Every skill repository is an MCP server of its own (`/repository/<name>/mcp`) that serves the newest version of each skill |
| **Updates** | `goatgan update` from signed releases, or signed update packages uploaded in the admin console on air-gapped servers |
| **Languages** | Korean and English UI, with add-on language packs |

## Quick start

```bash
git clone https://github.com/KonnaCoffe/goatgan_repo.git
cd goatgan_repo
cargo run --release -p goatgan-server -- --config configs/goatgan.example.yaml
```

Open <http://localhost:8081/>. On first start the console asks for the administrator's username and password, and
optionally the server address and port. Until the administrator exists the server serves only this setup screen.
On the server machine that is all it needs; a browser on another machine also needs the one-time setup code in
`configs/data/setup.code` (the start log shows it too). After you sign in, the console opens on the **Overview**
page. Visitors who are not signed in see the public repositories.

From a terminal, `goatgan setup --config configs/goatgan.example.yaml` creates the administrator instead
(`--listen` and `--base-url` set the address). For unattended installs, set `GOATGAN_ADMIN_PASSWORD` before the
first start and the server creates `admin` with that password. `goatgan seed --file seed.yaml` then creates
repositories, users, grants and tokens in one go, skipping names that exist ([docs/architecture.md](docs/architecture.md) 8.7). Passwords live only in the database; if one is lost,
`goatgan reset-password <user>` sets a new one. The address and port can be changed later in the console's
**Settings**. Relative paths in the config file, such as `data.dir`, are resolved from the folder the config file is in.

<p align="center">
  <img src="docs/images/console-login.png" alt="Goatgan Repo admin console sign-in" width="820">
</p>

## Download

Each [release](https://github.com/KonnaCoffe/goatgan_repo/releases) has these files, plus `SHA256SUMS`:

| File | For |
|---|---|
| `goatgan_<version>-1_amd64.deb`, `goatgan-<version>-1.x86_64.rpm` | Linux x86_64 with glibc 2.28 or later (Debian 10, Ubuntu 20.04, RHEL/Rocky 8 and newer), installed as a systemd service |
| `goatgan-<version>-windows-x86_64-setup.exe` | Windows x64 setup program (Korean, English). It asks for the settings and installs the service |
| `goatgan-<version>-windows-x86_64.msi` | The same installation without screens, for unattended installs |
| `goatgan-<version>-linux-x86_64.tar.gz`, `goatgan-<version>-windows-x86_64.zip` | The same binaries without an installer |
| `goatgan-<version>-macos-universal.tar.gz` | macOS on Apple silicon and Intel |
| `goatgan-<version>-linux-x86_64-image.tar.gz` | The container image for `docker load` on networks without a registry |

An archive holds the binary, `README.md`, `LICENSE` and a sample `goatgan.yaml`. Unpack it and run
`./goatgan --config goatgan.yaml`. The macOS binary is not signed, so remove the download quarantine first with
`xattr -d com.apple.quarantine goatgan`. `goatgan service install` supports Linux (systemd) and Windows only, so on
macOS the server runs in the foreground.

## Run in a container

```bash
docker run -d --name goatgan -p 8081:8081 -v goatgan-data:/var/lib/goatgan ghcr.io/konnacoffe/goatgan:latest
docker exec -it goatgan goatgan setup     # create the administrator
```

The image holds the Linux binary and the Linux package's default config. Change settings by mounting your own
`goatgan.yaml` over `/etc/goatgan/goatgan.yaml` or with `GOATGAN_*` variables. A container is updated by running a
newer image tag; `goatgan update` and console updates refuse to replace it. On an air-gapped network, `docker load`
the release's `-image.tar.gz`. [examples/compose/compose.yaml](examples/compose/compose.yaml) is a Compose example.

## Install as a service

```bash
sudo cp target/release/goatgan /usr/local/bin/
sudo goatgan service install --start --open-firewall   # systemd unit, start on boot, open the port
sudo goatgan setup                     # create the administrator (or use the console on this machine)
goatgan service status
sudo goatgan service uninstall         # keeps config and data (--purge removes them)
```

Packages do the same for you: `sudo apt install ./goatgan_*.deb` or `sudo dnf install ./goatgan-*.rpm`.
On Windows, `setup.exe` asks for the port, external URL, network mode, data folder, firewall rule and update
options, and writes them to `goatgan.yaml`. An existing `goatgan.yaml` is kept; only **Change settings and reinstall**
edits it, leaving the old file as `goatgan.yaml.bak`.
Keys the server does not know are removed on installation, with the original kept as `goatgan.yaml.old`. The MSI takes the same answers as properties:
Running `setup.exe` again also offers a clean installation, which deletes settings and data first, and removal,
which can delete them too.

```powershell
msiexec /i goatgan-<version>-windows-x86_64.msi /qn GOATGAN_LISTEN=9090 GOATGAN_MODE=offline
```

The properties are `GOATGAN_LISTEN`, `GOATGAN_URL`, `GOATGAN_DATA`, `GOATGAN_MODE`, `GOATGAN_CHECK`, `GOATGAN_REMOTE`,
`GOATGAN_FIREWALL` (`1` or `0`) and `GOATGAN_REPLACE=1` to change an existing file.

On Windows you can also run `goatgan.exe service install --start --open-firewall` from an elevated terminal.
The service runs as LocalSystem, so put `goatgan.exe` in a folder only administrators can change, such as
`C:\Program Files\goatgan`; `service install` refuses a binary that other users could replace.
The default config lives in `/etc/goatgan/goatgan.yaml` (Linux) or `%ProgramData%\Goatgan Repo\goatgan.yaml` (Windows).

The service runs as root (Linux) or LocalSystem (Windows) so the console can manage the firewall rule.
`--open-firewall` adds a rule for `goatgan.exe` in Windows Defender Firewall, or opens the listen port in firewalld
or ufw on Linux. Without it, or after a package install, allow other machines under **Settings > Firewall** in the
console. A changed listen port takes an open Linux port rule along, and `service uninstall` removes the rule.

## Client setup

Create a token (or use the **Tokens** page in the console):

```bash
curl -u admin:<password> -H 'content-type: application/json' \
  -d '{"name":"ci","scopes":["read","write"]}' http://localhost:8081/api/admin/tokens
```

Every repository lives at `http://<host>:8081/repository/<name>/`.

<details>
<summary><b>Maven</b></summary>

Point a mirror in `~/.m2/settings.xml` at `http://localhost:8081/repository/maven-public/`, use the `goatgan_…`
token as the server password, and deploy to `.../repository/maven-releases/`.
</details>

<details>
<summary><b>npm</b></summary>

```bash
npm config set registry http://localhost:8081/repository/npm-public/
npm login --registry http://localhost:8081/repository/npm-hosted/
```
</details>

<details>
<summary><b>Python (pip, uv, twine)</b></summary>

```bash
pip install --index-url http://localhost:8081/repository/pypi-public/simple/ requests
twine upload --repository-url http://localhost:8081/repository/pypi-hosted/ \
  -u __token__ -p goatgan_... dist/*
```

Private repositories take `https://__token__:goatgan_...@<host>/repository/<name>/simple/` as the index URL.
</details>

<details>
<summary><b>Go</b></summary>

```bash
go env -w GOPROXY=http://localhost:8081/repository/go-public
go env -w GONOSUMDB=corp.example.com      # modules only this server holds
git archive --format=zip --prefix=corp.example.com/lib@v1.2.0/ -o lib.zip v1.2.0
curl -u <user>:goatgan_... -T lib.zip \
  http://localhost:8081/repository/go-hosted/corp.example.com/lib/@v/v1.2.0.zip
```

Private repositories take the token from `~/.netrc` (`machine <host> login <user> password goatgan_...`); the go
command sends it over HTTPS only.
</details>

<details>
<summary><b>Helm</b></summary>

```bash
helm repo add charts http://localhost:8081/repository/helm-public/ --username <user> --password goatgan_...
curl -u <user>:goatgan_... --data-binary @web-1.0.0.tgz \
  http://localhost:8081/repository/helm-hosted/api/charts
```

Proxies of chart repositories serve the charts through the server, including charts the upstream index keeps on
another host such as GitHub releases. `helm push oci://` goes to a Docker repository.
</details>

<details>
<summary><b>MCP server catalog</b></summary>

```bash
curl -u <user>:goatgan_... -T server.json \
  http://localhost:8081/repository/mcp-servers/servers/io.github.acme/weather/1.0.0/server.json
curl -u <user>:goatgan_... "http://localhost:8081/repository/mcp-servers/v0.1/servers?version=latest"
```

A catalog keeps the `server.json` of each approved MCP server and serves the read part of the MCP registry API.
The browse page turns each server into `.mcp.json` and `claude mcp add` settings.
</details>

<details>
<summary><b>Docker / OCI</b></summary>

```bash
docker login localhost:8081 -u <user>        # paste a goatgan_ token as the password
docker push localhost:8081/<repository>/<image>:<tag>
```
</details>

<details>
<summary><b>Skills (MCP)</b></summary>

Upload a skill folder (`SKILL.md` and its files) as a zip or tar.gz on the console's **Upload** tab, or with
`curl -T pdf-1.0.0.zip .../repository/skills/pdf/1.0.0/pdf-1.0.0.zip`. Connect agents to the repository's MCP server;
`.../repository/skills/mcp.json` gives the `.mcp.json` entry.

```bash
claude mcp add --transport http skills http://localhost:8081/repository/skills/mcp \
  --header "Authorization: Bearer goatgan_..."
```

Skills that ship scripts or CLIs are unpacked on first use into `~/.cache/goatgan/skills/<name>/<sha256>/`
(`%LOCALAPPDATA%\goatgan\skills\...` on Windows) and run from there. `skills.get` returns the command; it downloads
only when that folder is missing, so a package is fetched again only for a new version. Version folders unused for
seven days are removed the next time the skill is used.
</details>

The **Browse** page (`/browse/`) shows copy-ready snippets for every format, including NuGet and Cargo.

## Build from source

```bash
cargo build --release -p goatgan-server --bin goatgan
cargo deb -p goatgan-server --no-build          # .deb  (cargo install cargo-deb)
cargo generate-rpm -p crates/goatgan-server     # .rpm  (cargo install cargo-generate-rpm)
cargo wix -p goatgan-server                     # .msi  (Windows + WiX v3, cargo install cargo-wix)
$env:GOATGAN_MSI="<.msi>"; cargo build --release -p goatgan-setup   # setup.exe (PowerShell)
```

## Project layout

| Path | What it is |
|---|---|
| [`crates/goatgan-rules`](crates/goatgan-rules) | YAML ruleset engine (first match, TTL, redeploy, merge) |
| [`crates/goatgan-storage`](crates/goatgan-storage) | `BlobStore` trait with local and S3 backends |
| [`crates/goatgan-formats`](crates/goatgan-formats) | Format implementations; no HTTP, no database |
| [`crates/goatgan-server`](crates/goatgan-server) | Config, database, auth, HTTP API, console and the `goatgan` binary |
| [`formats/`](formats) | Built-in rulesets |
| [`docs/`](docs) | [Architecture](docs/architecture.md) (Korean), [console protocol](docs/control-ui.md), [collecting dependencies for air-gapped sites](docs/offline-dependencies.md) (Korean) |

## Roadmap

What is planned next is in chapter 12 of [docs/architecture.md](docs/architecture.md).

## Contributing

Issues and pull requests are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md) first, and report
security issues privately as described in [SECURITY.md](SECURITY.md).

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## License

[MIT](LICENSE). Bundled fonts (Pretendard, Geist Mono) are under the SIL Open Font License; see
[`crates/goatgan-server/console/fonts`](crates/goatgan-server/console/fonts).

<p align="center">
  <img src="docs/brand/docs.webp" alt="" width="160"><br>
  <sub>Made with 🐐 for networks that can't reach the internet.</sub>
</p>
