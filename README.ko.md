<p align="center">
  <img src="docs/brand/banner.png" alt="Goatgan Repo — 인터넷이 닿는 곳에도, 망분리된 곳에도 같은 아티팩트 저장소" width="100%">
</p>

<p align="center">
  <a href="https://github.com/KonnaCoffe/goatgan_repo/actions/workflows/release.yml"><img alt="Release" src="https://github.com/KonnaCoffe/goatgan_repo/actions/workflows/release.yml/badge.svg"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
  <img alt="Rust 2021" src="https://img.shields.io/badge/rust-2021-orange.svg?logo=rust">
  <img alt="Platforms" src="https://img.shields.io/badge/platform-linux%20%7C%20windows%20%7C%20macOS-lightgrey.svg">
  <img alt="Status" src="https://img.shields.io/badge/status-beta-yellow.svg">
</p>

<p align="center">
  <a href="#빠르게-시작하기">빠르게 시작하기</a> ·
  <a href="#기능">기능</a> ·
  <a href="#클라이언트-설정">클라이언트 설정</a> ·
  <a href="docs/architecture.md">설계 문서</a> ·
  <a href="CONTRIBUTING.md">기여하기</a> ·
  <a href="README.md">English</a>
</p>

**Goatgan Repo**는 Rust로 만든 가벼운 설치형 아티팩트 저장소예요.
바이너리 하나로 Maven, npm, NuGet, PyPI, Go 모듈, Helm 차트, Docker/OCI, Cargo, Raw 파일, 에이전트 skill, MCP 서버 카탈로그를 **hosted**, **proxy**, **group** 저장소로 제공하고,
외부망이 끊겨도 멈추지 않아요. 오프라인 모드로 바꾸고, 망분리 번들로 패키지를 옮기고, 가진 것으로 계속 빌드해요.

## 왜 Goatgan인가요?

- **망분리 환경을 먼저 생각했어요.** online·offline·auto 네트워크 모드, 폴더·zip·tar.gz 반입,
  끊긴 망 사이에서 저장소 내용을 옮기는 번들 내보내기·가져오기가 있어요.
- **바이너리 하나, 런타임 없음.** SQLite 메타데이터와 sha256 주소 블롭(로컬 디스크 또는 S3 호환 저장소)을 써요.
  JVM도, 외부 DB도, CDN도 필요 없어요. 관리 콘솔과 글꼴까지 바이너리에 들어 있어요. 원하면 메타데이터를
  PostgreSQL, MySQL, MariaDB, SQL Server에 둘 수도 있어요.
- **코드가 아니라 룰로.** 포맷마다 캐시·TTL·재배포 정책이 작은 YAML 룰셋이고, 저장소별로 덮어쓸 수 있어요.
- **필요한 만큼만 주는 토큰.** 토큰 권한은 언제나 소유자 역할과 토큰 스코프의 교집합이고, 저장소 하나 단위까지 좁혀요.
- **진짜 서비스로 돌아요.** `goatgan service install`이 systemd 유닛이나 Windows 서비스로 등록해요.
  `.deb`, `.rpm`, `.msi` 패키지도 있어요.

## 기능

| | |
|---|---|
| **포맷** | Maven 2, npm, NuGet v3, PyPI(simple API), Go 모듈(GOPROXY), Helm 차트, Docker / OCI 레지스트리, Cargo(sparse index), Raw, Skill(에이전트 skill), MCP 서버 카탈로그(레지스트리 API v0.1) |
| **hosted** | 업로드 검증, release 재배포 거부(409), `maven-metadata.xml` 자동 재생성, 체크섬 합성 |
| **proxy** | 첫 요청 때 가져와 캐시, TTL 재검증(ETag / Last-Modified), 404 네거티브 캐시, 원격 장애 시 stale 제공 |
| **group** | 순서대로 조회하고 메타데이터 병합(Maven 버전, npm packument, NuGet registration). 앞의 hosted에 있는 패키지는 뒤의 proxy에서 받지 않음 |
| **네트워크 모드** | `online` / `offline` / `auto`, 실행 중에 바꿔요 |
| **망분리 번들** | 끊긴 망 사이에서 저장소 내용을 내보내고 가져와요 |
| **인증** | Basic(비밀번호 또는 토큰), Bearer 토큰, 역할과 스코프 토큰, `npm login`, `docker login` |
| **HTTPS** | 내장 TLS(`server.tls`). 인증서 파일을 갱신하면 다시 시작하지 않아도 반영돼요. 리버스 프록시 뒤에 둘 수도 있어요 |
| **DB** | 기본은 SQLite. `database.url`로 PostgreSQL, MySQL, MariaDB, SQL Server를 쓰고, `goatgan db copy`로 옮겨요 |
| **저장** | sha256 주소 블롭(중복 제거), 로컬 디스크 또는 S3 호환, fsync 선택. 이름 붙은 storage를 여러 개 두고 저장소마다 골라요(`storages`) |
| **둘러보기** | 읽기 전용 `/browse/` 화면(프로젝트·버전·파일), 버전 배지, Markdown 저장소 소개 |
| **운영** | 실시간 요청을 보는 관리 콘솔, 감사 기록, 정리 정책, 블롭 GC, Prometheus `/metrics`와 OpenTelemetry(`telemetry.otlp`), OpenAPI와 선택해서 켜는 보기 화면(`api.docs`) |
| **에이전트** | 같은 포트의 MCP 엔드포인트 `/mcp`: 읽기 도구, 일괄 반입, 미리 받기, 확인을 거치는 일괄 삭제. 모두 토큰 스코프 안에서. skill 저장소는 저장소마다 MCP 서버(`/repository/<이름>/mcp`)라서 skill마다 최신 버전을 내줘요 |
| **업데이트** | 서명된 릴리스에서 받는 `goatgan update`, 폐쇄망은 관리 콘솔에서 서명된 업데이트 패키지를 올려 적용 |
| **화면 언어** | 한국어·영어, 언어 팩으로 더하기 |

## 빠르게 시작하기

```bash
git clone https://github.com/KonnaCoffe/goatgan_repo.git
cd goatgan_repo
cargo run --release -p goatgan-server -- --config configs/goatgan.example.yaml
```

<http://localhost:8081/>을 열어요. 첫 실행이면 콘솔이 관리자를 만드는 화면을 보여줘요. 아이디와 비밀번호를 적고, 필요하면
서버 주소와 포트도 함께 정해요. 관리자를 만들기 전에는 서버가 이 화면만 열어 줘요. 서버 PC에서 열면 이것으로 끝이고, 다른 PC에서
열면 `configs/data/setup.code`에 있는 1회용 설정 코드(시작 로그에도 남아요)도 적어야 해요. 로그인하면 **개요** 화면으로
들어가요. 로그인하지 않은 사람은 공개 저장소 화면을 봐요.

터미널에서는 `goatgan setup --config configs/goatgan.example.yaml`로 관리자를 만들어요(`--listen`, `--base-url`로 주소도 정해요).
무인 설치라면 첫 실행 전에 `GOATGAN_ADMIN_PASSWORD`로 `admin`의 비밀번호를 정해요.
`goatgan seed --file seed.yaml`은 저장소·사용자·권한·토큰을 한 번에 만들고, 이미 있는 이름은 건너뛰어요([docs/architecture.md](docs/architecture.md) 8.7). 비밀번호는 DB에만 있고, 잊으면
`goatgan reset-password <아이디>`로 새로 정해요. 주소와 포트는 나중에 콘솔의 **설정**에서 바꿀 수 있어요. 설정 파일 안의
상대 경로(`data.dir` 등)는 설정 파일이 있는 폴더 기준이에요.

<p align="center">
  <img src="docs/images/console-login.ko.png" alt="Goatgan Repo 관리 콘솔 로그인 화면" width="820">
</p>

## 내려받기

[릴리스](https://github.com/KonnaCoffe/goatgan_repo/releases)마다 아래 파일과 `SHA256SUMS`가 올라가요.

| 파일 | 대상 |
|---|---|
| `goatgan_<버전>-1_amd64.deb`, `goatgan-<버전>-1.x86_64.rpm` | glibc 2.28 이상인 Linux x86_64(Debian 10, Ubuntu 20.04, RHEL/Rocky 8 이후). systemd 서비스로 설치해요 |
| `goatgan-<버전>-windows-x86_64-setup.exe` | Windows x64 설치 프로그램(한국어, 영어). 설정을 묻고 Windows 서비스로 설치해요 |
| `goatgan-<버전>-windows-x86_64.msi` | 화면 없이 같은 설치를 해요. 무인 설치용이에요 |
| `goatgan-<버전>-linux-x86_64.tar.gz`, `goatgan-<버전>-windows-x86_64.zip` | 설치 프로그램 없이 같은 바이너리만 |
| `goatgan-<버전>-macos-universal.tar.gz` | Apple silicon과 Intel macOS |
| `goatgan-<버전>-linux-x86_64-image.tar.gz` | 레지스트리가 없는 망에서 `docker load`로 넣는 컨테이너 이미지 |

압축 파일에는 바이너리, `README.md`, `LICENSE`, 예시 `goatgan.yaml`이 들어 있어요. 풀고 `./goatgan --config goatgan.yaml`로
실행해요. macOS 바이너리는 서명하지 않아서, 먼저 `xattr -d com.apple.quarantine goatgan`으로 내려받은 파일 표시를 지워요.
`goatgan service install`은 Linux(systemd)와 Windows만 지원하므로 macOS에서는 서버를 터미널에서 직접 실행해요.

## 컨테이너로 실행

```bash
docker run -d --name goatgan -p 8081:8081 -v goatgan-data:/var/lib/goatgan ghcr.io/konnacoffe/goatgan:latest
docker exec -it goatgan goatgan setup     # 관리자 만들기
```

이미지에는 Linux 바이너리와 Linux 패키지의 기본 설정이 들어 있어요. 설정은 `/etc/goatgan/goatgan.yaml` 자리에 설정 파일을
마운트하거나 `GOATGAN_*` 환경 변수로 바꿔요. 컨테이너는 새 버전 태그의 이미지로 다시 만들어서 업데이트해요.
`goatgan update`와 콘솔 업데이트는 컨테이너를 바꾸지 않아요. 망분리망에서는 릴리스의 `-image.tar.gz`를 `docker load`로 넣어요.
Compose 예시는 [examples/compose/compose.yaml](examples/compose/compose.yaml)에 있어요.

## 서비스로 설치

```bash
sudo cp target/release/goatgan /usr/local/bin/
sudo goatgan service install --start --open-firewall   # systemd 유닛 등록, 부팅 시 자동 시작, 포트 열기
sudo goatgan setup                     # 관리자 만들기 (서버 PC의 콘솔에서 해도 돼요)
goatgan service status
sudo goatgan service uninstall         # 설정과 데이터는 남겨요 (--purge로 삭제)
```

패키지로 설치하면 위 과정을 패키지가 대신해요: `sudo apt install ./goatgan_*.deb`, `sudo dnf install ./goatgan-*.rpm`.
Windows의 `setup.exe`는 포트, 외부 URL, 네트워크 모드, 데이터 폴더, 방화벽 규칙, 업데이트 옵션을 묻고 `goatgan.yaml`에 써요.
이미 있는 `goatgan.yaml`은 그대로 둬요. **설정을 다시 하고 설치**를 고를 때만 고치고, 이전 파일은 `goatgan.yaml.bak`으로 남겨요.
서버가 모르는 키가 있으면 설치할 때 빼고, 원본은 `goatgan.yaml.old`로 남겨요.
`setup.exe`를 다시 실행하면 클린 설치(설정과 데이터를 지우고 설치)와 제거(설정과 데이터 삭제 선택)도 할 수 있어요.
MSI에는 같은 값을 속성으로 줘요.

```powershell
msiexec /i goatgan-<버전>-windows-x86_64.msi /qn GOATGAN_LISTEN=9090 GOATGAN_MODE=offline
```

속성은 `GOATGAN_LISTEN`, `GOATGAN_URL`, `GOATGAN_DATA`, `GOATGAN_MODE`, `GOATGAN_CHECK`, `GOATGAN_REMOTE`,
`GOATGAN_FIREWALL`(`1` 또는 `0`)이고, 이미 있는 파일을 바꾸려면 `GOATGAN_REPLACE=1`을 더해요.

Windows에서는 관리자 터미널에서 `goatgan.exe service install --start --open-firewall`을 실행해요.
서비스가 LocalSystem으로 돌기 때문에 `goatgan.exe`는 `C:\Program Files\goatgan`처럼 관리자만 바꿀 수 있는 폴더에 둬요.
다른 사용자가 바꿀 수 있는 바이너리는 `service install`이 거절해요.
기본 설정은 `/etc/goatgan/goatgan.yaml`(Linux) 또는 `%ProgramData%\Goatgan Repo\goatgan.yaml`(Windows)에 있어요.

서비스는 콘솔이 방화벽 규칙을 다룰 수 있도록 root(Linux)나 LocalSystem(Windows)으로 실행해요. `--open-firewall`은 Windows
Defender 방화벽에 `goatgan.exe` 허용 규칙을 더하거나, Linux의 firewalld·ufw에서 듣는 포트를 열어요. 이 옵션 없이 설치했거나
패키지로 설치했으면 콘솔의 **설정 > 방화벽**에서 허용해요. Linux 포트 규칙은 듣는 포트를 바꾸면 따라가고, `service uninstall`이
규칙을 지워요.

## 클라이언트 설정

토큰을 만들어요(콘솔의 **토큰** 화면에서도 돼요).

```bash
curl -u admin:<비밀번호> -H 'content-type: application/json' \
  -d '{"name":"ci","scopes":["read","write"]}' http://localhost:8081/api/admin/tokens
```

모든 저장소 주소는 `http://<호스트>:8081/repository/<이름>/`이에요.

<details>
<summary><b>Maven</b></summary>

`~/.m2/settings.xml`의 mirror를 `http://localhost:8081/repository/maven-public/`로 두고, server 비밀번호에
`goatgan_…` 토큰을 넣어요. 배포 대상은 `.../repository/maven-releases/`예요.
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

비공개 저장소는 인덱스 주소에 토큰을 넣어요: `https://__token__:goatgan_...@<호스트>/repository/<이름>/simple/`.
</details>

<details>
<summary><b>Go</b></summary>

```bash
go env -w GOPROXY=http://localhost:8081/repository/go-public
go env -w GONOSUMDB=corp.example.com      # 이 서버에만 있는 모듈
git archive --format=zip --prefix=corp.example.com/lib@v1.2.0/ -o lib.zip v1.2.0
curl -u <사용자>:goatgan_... -T lib.zip \
  http://localhost:8081/repository/go-hosted/corp.example.com/lib/@v/v1.2.0.zip
```

비공개 저장소는 `~/.netrc`의 토큰으로 인증해요(`machine <호스트> login <사용자> password goatgan_...`). go 명령은 HTTPS로만
계정을 보내요.
</details>

<details>
<summary><b>Helm</b></summary>

```bash
helm repo add charts http://localhost:8081/repository/helm-public/ --username <사용자> --password goatgan_...
curl -u <사용자>:goatgan_... --data-binary @web-1.0.0.tgz \
  http://localhost:8081/repository/helm-hosted/api/charts
```

차트 저장소 proxy는 차트도 이 서버를 거쳐 줘요. upstream 색인이 GitHub 릴리스처럼 다른 호스트에 둔 차트도 마찬가지예요.
`helm push oci://`는 Docker 저장소로 보내요.
</details>

<details>
<summary><b>MCP 서버 카탈로그</b></summary>

```bash
curl -u <사용자>:goatgan_... -T server.json \
  http://localhost:8081/repository/mcp-servers/servers/io.github.acme/weather/1.0.0/server.json
curl -u <사용자>:goatgan_... "http://localhost:8081/repository/mcp-servers/v0.1/servers?version=latest"
```

승인한 MCP 서버의 `server.json`을 모아 두고 MCP 레지스트리 API의 읽기 부분으로 내줘요.
둘러보기 화면이 서버마다 `.mcp.json`과 `claude mcp add` 설정을 만들어 줘요.
</details>

<details>
<summary><b>Docker / OCI</b></summary>

```bash
docker login localhost:8081 -u <사용자>       # 비밀번호 자리에 goatgan_ 토큰
docker push localhost:8081/<저장소>/<이미지>:<태그>
```
</details>

<details>
<summary><b>Skill (MCP)</b></summary>

skill 폴더(`SKILL.md`와 딸린 파일)를 zip이나 tar.gz로 묶어 콘솔의 **올리기** 탭에 놓거나,
`curl -T pdf-1.0.0.zip .../repository/skills/pdf/1.0.0/pdf-1.0.0.zip`으로 올려요. 에이전트는 저장소의 MCP 서버에
연결해요. `.../repository/skills/mcp.json`이 `.mcp.json`에 넣을 설정을 줘요.

```bash
claude mcp add --transport http skills http://localhost:8081/repository/skills/mcp \
  --header "Authorization: Bearer goatgan_..."
```

스크립트나 CLI가 든 skill은 에이전트가 처음 쓸 때 패키지를 받아 `~/.cache/goatgan/skills/<이름>/<sha256>/`
(Windows는 `%LOCALAPPDATA%\goatgan\skills\...`)에 풀어 두고 거기서 실행해요. 받기 명령은 `skills.get`이 함께 주고,
그 폴더가 있으면 다시 받지 않아서 새 버전이 나왔을 때만 내려받아요. 7일 넘게 쓰지 않은 옛 버전 폴더는 그 skill을 다시 쓸 때 지워요.
</details>

**둘러보기** 화면(`/browse/`)에서 NuGet, Cargo를 포함한 모든 포맷의 설정 조각을 복사할 수 있어요.

## 소스에서 빌드

```bash
cargo build --release -p goatgan-server --bin goatgan
cargo deb -p goatgan-server --no-build          # .deb  (cargo install cargo-deb)
cargo generate-rpm -p crates/goatgan-server     # .rpm  (cargo install cargo-generate-rpm)
cargo wix -p goatgan-server                     # .msi  (Windows + WiX v3, cargo install cargo-wix)
$env:GOATGAN_MSI="<.msi>"; cargo build --release -p goatgan-setup   # setup.exe (PowerShell)
```

패키지가 하는 일과 주의할 점(glibc 버전 등)은 [docs/architecture.md](docs/architecture.md) 8.5절에 있어요.

## 프로젝트 구조

| 경로 | 내용 |
|---|---|
| [`crates/goatgan-rules`](crates/goatgan-rules) | YAML 룰셋 엔진(first match, TTL, redeploy, merge) |
| [`crates/goatgan-storage`](crates/goatgan-storage) | `BlobStore` trait과 로컬·S3 구현 |
| [`crates/goatgan-formats`](crates/goatgan-formats) | 포맷 구현. HTTP와 DB를 몰라요 |
| [`crates/goatgan-server`](crates/goatgan-server) | 설정, DB, 인증, HTTP API, 콘솔, `goatgan` 바이너리 |
| [`formats/`](formats) | 내장 룰셋 |
| [`docs/`](docs) | [설계와 계획](docs/architecture.md), [콘솔 프로토콜](docs/control-ui.md), [의존성을 모아 망분리 환경으로 옮기기](docs/offline-dependencies.md) |

## 로드맵

앞으로 할 일은 [docs/architecture.md](docs/architecture.md) 12장에 있어요.

## 기여하기

이슈와 풀 리퀘스트를 환영해요. 먼저 [CONTRIBUTING.md](CONTRIBUTING.md)를 읽어 주시고,
보안 문제는 [SECURITY.md](SECURITY.md)에 적힌 대로 비공개로 알려 주세요.

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## 라이선스

[MIT](LICENSE). 함께 들어 있는 글꼴(Pretendard, Geist Mono)은 SIL Open Font License를 따라요.
[`crates/goatgan-server/console/fonts`](crates/goatgan-server/console/fonts)를 보세요.

<p align="center">
  <img src="docs/brand/docs.webp" alt="" width="160"><br>
  <sub>인터넷이 닿지 않는 망을 위해 🐐가 만들었어요.</sub>
</p>
