# Goatgan Repo

Rust로 만드는 아티팩트 저장소예요. 프록시·그룹·오프라인 반입·망분리 번들을 Rust 스택, 스토리지 추상화,
스코프 토큰 위에 만들어요.
GitHub 저장소는 `KonnaCoffe/goatgan_repo`, 제품 이름은 Goatgan Repo, 바이너리·서비스 이름은 `goatgan`이에요.
설계와 단계별 계획은 [docs/architecture.md](docs/architecture.md)에 있어요.

## 구조

- `crates/goatgan-rules`: YAML 룰셋 엔진 (first-match, TTL, redeploy, merge)
- `crates/goatgan-storage`: `BlobStore` trait + 로컬·S3 구현 (sha256 주소). 서버는 `Arc<dyn BlobStore>`만 쓰고, 스풀 파일은 `Service::spool_dir()`(`data.dir/tmp`)에 둔다.
- `crates/goatgan-formats`: `Format` trait + maven2, npm, raw, nuget, cargo, docker, skill, pypi, go, helm, mcp-registry. HTTP와 DB를 모른다.
- `crates/goatgan-settings`: 설치에서 묻는 설정의 검증, 기본 `goatgan.yaml`, 값 쓰기.
- `crates/goatgan-setup`: Windows 설치 프로그램(egui). MSI를 담아 `msiexec /qn`으로 설치한다.
- `crates/goatgan-server`: 설정, DB(SQLite·PostgreSQL·MySQL·MariaDB는 SQLx, SQL Server는 tiberius), 저장소 서비스, 인증, Axum, `goatgan` 바이너리
  - `src/host/`: OS 서비스 실행·등록 (systemd, Windows SCM). OS별 코드는 `#[cfg]`로 이 폴더 안에만 둔다.
  - `src/events.rs`, `src/console/`: 관리 콘솔 WebSocket (`/api/console/ws`). 프로토콜은 [docs/control-ui.md](docs/control-ui.md)
  - `src/ops/`: 콘솔 명령과 REST(`src/admin_api.rs`)가 함께 쓰는 관리 동작. 검증, 감사 기록, 이벤트를 여기서 해요.
  - `src/jobs.rs`, `src/importer.rs`, `src/uploads.rs`, `src/inspect.rs`: 작업 실행기, 폴더·zip·tar.gz 반입, 업로드 보관과 종류 판별
  - `src/mcp.rs`: MCP 엔드포인트 `/mcp`(Bearer 토큰만). 도구는 `crate::ops`를 불러요
  - `src/skill_mcp.rs`: skill 저장소마다 MCP 서버 `/repository/<저장소>/mcp`와 연결 설정 `mcp.json`. 패키지 읽기는 `goatgan-formats`의 `skill.rs`
  - `src/update/`, `src/ops/update.rs`, `src/host/update.rs`: 서명된 업데이트 패키지 검증, 원격 업데이트, 바이너리 교체·되돌리기
  - `src/oci.rs`: Docker/OCI 레지스트리 API (`/v2/<저장소>/<이미지>/...`). 저장 경로와 매니페스트 규칙은 `goatgan-formats`의 `docker.rs`
- `formats/*.yaml`: 내장 룰셋 (`include_str!`로 포함)

의존 방향은 `server → formats → rules`, `server → storage`, `server → settings ← setup`으로만 유지한다.

## 명령

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo run -p goatgan-server --bin goatgan -- --config configs/goatgan.example.yaml
cargo clippy -p goatgan-server --target x86_64-pc-windows-gnu -- -D warnings   # Windows 코드 확인 (mingw 필요)
```

## 규칙

- 브랜치: `main`은 안정 릴리스, `develop`은 개발, `feature/<기능>`은 기능 하나. 기능 브랜치는 `develop`에서 만들고 PR도 `develop`으로
  보낸다. 릴리스는 `develop` → `main` PR 병합 뒤 `main` 커밋에 `vX.Y.Z` 태그를 붙인다. 워크플로는 `release.yml` 하나이고 이 태그에서만 돈다.
- 첫 세대 제품이다. 예전 버전·예전 설정·예전 DB와의 호환 코드, 이전 구현이나 다른 제품과의 비교·출처, 단계별 진행 기록을
  코드·주석·문서에 두지 않는다. 문서는 지금 구성을 현재형으로 적는다.
- 커밋하는 파일에는 이전 구현, 예전 제품 이름, 참고한 다른 저장소 서버의 이름을 쓰지 않는다(참고 자료 위치는 커밋하지 않는 `CLAUDE.local.md`).
- 브랜드 이미지는 `docs/brand/make_assets.py`로 `source.webp`·`illustrations-source.webp`에서 다시 만든다. 손으로 고친 PNG를 커밋하지 않는다.
- 공개 문서: README.md(영어)와 README.ko.md(한국어)는 함께 고친다. 기여 방법은 CONTRIBUTING.md.
- 새 포맷은 `formats/<name>.yaml` + `goatgan-formats`의 `Format` 구현으로 추가한다.
- DB 스키마는 `crates/goatgan-server/migrations/`(SQLite)와 `postgres/`, `mysql/`, `sqlserver/` 폴더에 있다. 변경은 네 폴더에 각각
  새 파일로 추가하고 기존 파일은 고치지 않는다. SQL은 `src/db.rs`·`src/db/*.rs`에서 `db::sql`의 `q`와 `Dialect`로만 쓴다.
- 외부 DB 시험: `GOATGAN_TEST_DATABASES=postgres://...,mysql://...,mariadb://...,sqlserver://... cargo test -p goatgan-server --test databases`
- 토큰 유효 권한은 소유자 역할과 토큰 스코프의 교집합이다.
