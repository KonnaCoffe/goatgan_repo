# 다음 기능 설계 (architecture.md 12.4)

architecture.md 12.4의 다섯 항목을 설계해요. DB는 SQLite에 더해 PostgreSQL, SQL Server, MySQL, MariaDB를 지원해요.
항목마다 설정, 코드 구조, 검토한 대안, 시험, 남은 결정을 적어요. 구현이 끝난 항목은 architecture.md 본문에 현재형으로 옮기고 이 문서에서 지워요.

| 항목 | 크기 | 건드리는 곳 |
|---|---|---|
| 1. 내장 TLS | 중간 | `src/host/mod.rs` 서빙 루프, 새 `src/tls.rs` |
| 2. seed 명령 | 중간 | 새 `src/ops/seed.rs`, `lib.rs::build`의 저장소 생성 |
| 3. OTLP | 중간 | `host::init_logging`, `src/metrics.rs` |
| 4. 저장소별 storage | 큼 | `Service.blobs`, GC, 번들, 마이그레이션 |
| 5. 다중 DB | 아주 큼 | `src/db*` 전부, 마이그레이션, 업데이트 백업 |

순서: 1 → 2 → 3 → 4 → 5. 1~3은 서로 독립이라 순서를 바꿔도 돼요. 4와 5는 둘 다 `blobs` 스키마를 바꿔요.
4를 먼저 하면 5에서 새 DB들의 첫 스키마를 4가 반영된 최종 모양 하나로 쓰면 돼요(아래 5.6).

---

## 1. 내장 TLS

**설정**

```yaml
server:
  tls:
    cert: /etc/goatgan/tls/fullchain.pem   # PEM 인증서 체인
    key: /etc/goatgan/tls/privkey.pem      # PEM 개인키 (PKCS#8, RSA, SEC1)
    reloadCheck: 30s                       # 파일 변경 확인 주기
```

`tls`가 있으면 `server.listen` 포트 하나가 TLS만 받아요. 같은 포트에서 평문과 TLS를 함께 받지 않고, HTTP→HTTPS 리다이렉트 포트도 열지 않아요.
리버스 프록시 뒤에 두는 구성은 그대로 써요.

**구조**

```rust
// src/tls.rs
pub struct Tls { resolver: Arc<Reloading> }

impl Tls {
    pub fn load(cfg: &TlsConfig) -> anyhow::Result<Self>;          // 시작 시 실패하면 서버가 뜨지 않음
    pub fn acceptor(&self) -> tokio_rustls::TlsAcceptor;
    pub fn spawn_reloader(&self, every: Duration, stop: CancellationToken);
}

/// rustls::server::ResolvesServerCert. 현재 인증서를 원자적으로 바꿔 끼워요.
struct Reloading { current: ArcSwap<CertifiedKey>, files: (PathBuf, PathBuf), stamp: Mutex<(SystemTime, SystemTime)> }

/// axum::serve::Listener 구현. TCP accept는 그대로 하고, 핸드셰이크는 연결마다 별도 태스크에서 해요.
pub struct TlsListener { rx: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>, local: SocketAddr }
pub fn listen(tcp: TcpListener, tls: &Tls, stop: CancellationToken) -> TlsListener;
```

* `host/mod.rs`의 `serve_on`이 `TcpListener` 대신 `enum Bound { Plain(TcpListener), Tls(TlsListener) }`을 받아요. 콘솔에서
  `listen`을 바꿀 때(`endpoint.rs`의 rebind)도 새 `TcpListener`를 같은 함수로 감싸서 TLS가 유지돼요.
* 핸드셰이크를 accept 안에서 하면 느린 클라이언트 하나가 전체 accept를 막아요. 그래서 accept 루프가 핸드셰이크 태스크를 띄우고,
  끝난 스트림만 채널로 넘겨요. 핸드셰이크 제한 시간은 10초예요.
* 다시 읽기: `reloadCheck`마다 두 파일의 수정 시각을 보고, 바뀌었으면 읽어서 키와 인증서가 짝이 맞는지 확인한 뒤 바꿔요. 실패하면
  이전 인증서를 계속 쓰고 경고 로그와 콘솔 이벤트(`server` 주제)를 남겨요. 파일 감시 crate는 쓰지 않아요(NFS, Windows에서 일관되지 않아서).
* ALPN은 `h2`, `http/1.1`이에요. 최소 TLS 1.2예요. 암호 공급자는 이미 쓰는 `aws-lc-rs`예요.
* `baseUrl`이 비어 있으면 추측값이 `https://localhost:<port>`가 돼요(`endpoint::compute`가 tls 여부를 받음).
* `goatgan setup`, `service install`은 바뀌지 않아요. Linux 유닛의 `ReadOnlyPaths`에 인증서 폴더 예시를 주석으로 둬요.
* 클라이언트 인증서(mTLS)는 넣지 않아요.

**대안**

| 안 | 장점 | 단점 |
|---|---|---|
| A. 자체 `Listener` + `tokio-rustls` (선택) | 서빙 루프, 정상 종료, rebind, `ConnectInfo`가 하나로 유지 | 리스너 코드 약 150줄 |
| B. `axum-server` crate | 다시 읽기 기능이 있음 | 서빙 루프가 둘로 갈라지고 정상 종료·rebind를 다시 짜야 함 |

**시험** (`tests/tls.rs`): 자체 서명 인증서(`rcgen`, dev-dependency)로 띄워 HTTPS로 `/health`, 파일을 바꾸면 새 인증서로 응답,
깨진 파일로 바꾸면 이전 인증서 유지, 콘솔 rebind 뒤에도 TLS, 평문 요청은 연결이 닫힘.

---

## 2. seed 명령

**12.3의 결정**: seed 파일과 설정 파일의 `repositories`는 **같은 타입, 같은 적용 함수**를 써요. 설정 파일의 `repositories`는
seed의 저장소 부분만 받는 자리예요. 비밀번호와 토큰은 설정 파일에 두지 않으려는 것이라, 사용자·토큰은 seed 파일에만 있어요.

**seed 파일**

```yaml
repositories:                    # 설정 파일의 repositories와 같은 모양
  - { name: maven-central, format: maven2, kind: proxy, settings: { proxy: { url: https://repo1.maven.org/maven2/ } } }
  - { name: libs, format: maven2, kind: hosted }
users:
  - name: ci
    email: ci@example.local
    role: deployer
    password: { env: SEED_CI_PASSWORD }       # 또는 { file: /run/secrets/ci }. 값을 파일에 직접 쓰지 않아요
    permissions: { libs: write, maven-central: read }
tokens:
  - user: ci
    name: agent-nightly
    scopes: [read, "repo:libs:write"]
    expiresInDays: 90
    keep: true                                 # 콘솔의 "값 보관하기"
```

**명령**

```
goatgan seed --config goatgan.yaml --file seed.yaml [--dry-run] [--tokens-out tokens.env]
POST /api/admin/seed   (admin, 본문은 같은 YAML/JSON, ?dryRun=true)
```

* 이름이 이미 있으면 건너뛰어요. 있는 것을 고치지 않아요. 결과는 항목마다 `created | skipped | failed`와 이유예요(JSON, stdout).
* 먼저 파일 전체를 검사해요(포맷 이름, 역할, 스코프 문법, 권한 대상 저장소가 파일 안이나 DB에 있는지, 비밀번호 규칙 4.3, `env`·`file`을 읽을 수 있는지).
  하나라도 틀리면 아무것도 만들지 않아요. 검사를 통과한 뒤 만드는 순서는 저장소 → 사용자 → 권한 → 토큰이에요.
* 토큰 값은 한 번만 나와요. `--tokens-out`에 `NAME=값` 줄로 써요(권한 0600). 없으면 stdout JSON에 넣어요. 이미 있는 토큰은 값을 다시 내지 않아요.
* 동시 사용은 번들과 같아요(9.4): CLI는 `goatgan.lock`을 잡지 못하면 멈추고, 서버가 돌고 있으면 REST를 써요.
* 감사 기록은 항목마다 원래 동작의 이름(`repo.create`, `user.create`, `token.create`)이고 사용자는 `cli`나 호출한 관리자예요.

**구조**

```rust
// src/ops/seed.rs
#[derive(Deserialize)] pub struct Seed { repositories: Vec<RepoConfig>, users: Vec<SeedUser>, tokens: Vec<SeedToken> }
pub struct Report { items: Vec<Item> }            // { kind, name, outcome, reason }
pub async fn check(svc: &Service, seed: &Seed) -> Result<Plan, Vec<Problem>>;
pub async fn apply(svc: &Service, plan: Plan, by: &Actor) -> Report;
```

`lib.rs::build`의 저장소 생성 반복문은 `ops::seed::apply(Seed { repositories: cfg.repositories.clone(), ..Default::default() })`로 바뀌어요.
그러면 저장소를 만드는 길이 하나예요.

**대안**

| 안 | 내용 | 판단 |
|---|---|---|
| A. 같은 타입·같은 함수, 설정은 저장소만 (선택) | 위 | 코드 길이 하나, 비밀값은 설정 파일 밖 |
| B. 설정 파일에서 `repositories`를 빼고 seed로만 | 더 단순 | 첫 시작에 파일이 둘 필요하고 패키지 기본 설정이 커져요 |
| C. 둘을 따로 | 이미 있는 그대로 | 저장소 만드는 규칙이 두 군데서 어긋나요 |

**시험** (`tests/seed.rs`): 빈 DB에 적용, 두 번 적용하면 모두 `skipped`, 검사 실패 시 DB 변화 없음, `--dry-run`, 서버 실행 중 CLI 거절, REST 권한(admin만).

---

## 3. OTLP

**설정** (기본은 꺼짐)

```yaml
telemetry:
  otlp:
    endpoint: http://otel-collector:4318     # OTLP/HTTP (protobuf)
    headers: { authorization: { env: OTLP_AUTH } }
    traces: true
    metrics: true
    sampleRatio: 0.1
    interval: 60s                            # 지표 내보내기 주기
    serviceName: goatgan
```

OTLP/HTTP만 지원해요. gRPC(tonic)는 의존성이 커서 넣지 않고, 필요하면 Collector가 바꿔 줘요. HTTP 클라이언트는 이미 쓰는 reqwest예요.

**추적**

* `host::init_logging`이 `Option<&OtlpConfig>`를 받아 `tracing_opentelemetry` 레이어를 더해요. 로그 출력은 그대로예요.
* 스팬: HTTP 요청(`http.rs`의 `track` 미들웨어, 라우트 템플릿을 이름으로), 프록시 원격 요청, 작업(`jobs.rs`), DB 쿼리는 넣지 않아요(너무 많아서).
* 들어오는 `traceparent`는 이어받고, 원격 저장소로 나가는 요청에는 넣지 않아요(공개 레지스트리로 내부 추적 ID를 보내지 않으려고).

**지표**: `metrics.rs`를 둘로 나눠요.

```rust
// src/metrics.rs
pub struct Snapshot { pub families: Vec<Family> }      // 이름, 종류(counter/gauge), 레이블, 값
pub async fn snapshot(svc: &Service) -> Snapshot;     // 지금 /metrics가 긁는 시점에 모으는 값 전부
fn render_prometheus(s: &Snapshot, requests: &RequestHistogram) -> String;
// src/metrics/otlp.rs
pub fn install(cfg: &OtlpConfig, svc: Arc<Service>) -> MeterProvider;   // observable 계기가 snapshot을 읽음
```

* counter·gauge는 OpenTelemetry의 observable 계기가 같은 `snapshot`을 읽어요. 이름은 Prometheus 이름 그대로예요.
* 요청 시간 히스토그램은 observable로 만들 수 없어서, 요청을 세는 자리(`record_request`)에서 OTel 히스토그램에도 기록해요.
* Prometheus `GET /metrics`는 바뀌지 않아요.

**시험**: 가짜 OTLP 수신기(axum으로 `/v1/traces`, `/v1/metrics`를 받는 테스트 서버)에 스팬과 지표가 도착하는지, 꺼져 있을 때 아무 요청도 나가지 않는지.

---

## 4. 저장소별 storage

**설정**

```yaml
storages:
  default: { type: local, fsync: batch }               # 반드시 있어야 하는 이름
  archive: { type: s3, s3: { bucket: goatgan-archive, ... } }
```

`storage:`(하나)를 `storages:`(이름 → 설정)로 바꿔요. 첫 세대 제품이라 이전 키를 같이 받지 않아요. 저장소 설정에 `storage: archive`를 두고,
없으면 `default`예요. 저장소를 만든 뒤에는 바꿀 수 없어요(옮기기는 범위 밖, 아래 남은 결정).

**DB** (`0003_storages.sql`)

* `repositories.storage TEXT NOT NULL DEFAULT 'default'`
* `blobs`의 기본 키를 `(storage, sha256)`로 바꿔요. 중복 제거는 storage 안에서만 돼요. 같은 파일이 두 storage에 있으면 두 행이에요.
* `assets`는 저장소를 통해 storage를 알아서 바꾸지 않아요. ref_count 갱신 쿼리가 `storage`를 함께 받아요.

**코드**

```rust
pub struct Stores { by_name: HashMap<String, Arc<dyn BlobStore>> }
impl Stores {
    pub fn get(&self, name: &str) -> &Arc<dyn BlobStore>;       // 없는 이름은 시작할 때 막혀서 여기서는 없음
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Arc<dyn BlobStore>)>;
}
// Service: blobs: Arc<dyn BlobStore>  →  stores: Stores
// 저장소 단위 코드는 svc.stores.get(&repo.storage)로 꺼내 씀
```

* 그룹 저장소는 멤버마다 그 멤버의 storage에서 읽어요. 그룹 자체는 파일을 갖지 않아요.
* GC(10.3)는 storage마다 따로 돌아요: 그 storage의 `list` ↔ 그 storage 이름의 `blobs` 행.
* 번들 가져오기는 대상 저장소의 storage에 써요. 내보내기는 바뀌지 않아요.
* 시작할 때: DB의 저장소가 설정에 없는 storage를 가리키면 서버가 뜨지 않아요.
* 지표: `goatgan_blob_bytes{storage=...}`.
* `BlobStore` trait은 바뀌지 않아요.

**대안**

| 안 | 판단 |
|---|---|
| A. `Stores` + 저장소가 storage 이름을 가짐 (선택) | 호출자가 저장소를 알면 storage가 정해져요 |
| B. 여러 store를 감싸는 `RoutingBlobStore: BlobStore` | sha256만으로는 어느 storage인지 알 수 없어서 안 돼요 |

**남은 결정**: storage 옮기기 작업(`repo.moveStorage`: 복사 → 검증 → 전환 → 원본 GC). 요구가 생기면 따로 해요.

**시험**: storage 둘로 같은 파일을 두 저장소에 올리면 `blobs` 행 둘, 한 저장소를 지운 뒤 GC가 그 storage에서만 지움, 그룹 읽기, 없는 storage 이름이면 시작 실패.

---

## 5. 다중 DB: SQLite, PostgreSQL, SQL Server, MySQL, MariaDB

### 5.1 지금 상태

* SQL은 모두 `src/db.rs`와 `src/db/*.rs`에 있어요(쿼리 약 120개). 다른 모듈은 `Db` 메서드만 불러요. 경계는 이미 좋아요.
* SQLite에만 있는 문법: `ON CONFLICT ... DO UPDATE`(12곳), `INSERT OR IGNORE`(1), `RETURNING`(5), `last_insert_rowid`(6),
  `json_each(?)`로 받는 IN 목록(2), `GLOB`, `||` 문자열 잇기, `LIMIT`, `BEGIN IMMEDIATE`.
* FTS는 쓰지 않아요. 시각은 모두 정수(unix)라서 그대로 옮길 수 있어요.
* DB가 파일이라는 가정이 남은 곳: 업데이트 전 DB 복사(`host/update.rs`의 `DB_FILES`), `goatgan.lock`(같은 호스트의 CLI만 막음).

### 5.2 드라이버

| DB | 드라이버 | 최소 버전 |
|---|---|---|
| SQLite | sqlx (지금) | 내장 |
| PostgreSQL | sqlx `postgres` | 13 |
| MySQL | sqlx `mysql` | 8.0.19 |
| MariaDB | sqlx `mysql` (같은 드라이버, 방언은 따로) | 10.6 |
| SQL Server | **tiberius** + 연결 풀(bb8) | 2019 (UTF-8 정렬 규칙 필요) |

sqlx는 SQL Server를 지원하지 않고(0.7에서 빠짐), 오픈소스 Rust ORM 중 SQL Server를 지원하는 것도 없어요(SeaORM은 상용판만).
그래서 SQL Server는 tiberius로 따로 붙여요. 이것이 설계를 정하는 가장 큰 제약이에요.

### 5.3 대안

| 안 | 내용 | 판단 |
|---|---|---|
| A. `trait MetaStore`에 DB마다 구현 | 쿼리 약 120개 × 5 | 어긋남이 생기기 쉬워요. 하나 고치면 다섯 군데. 버려요 |
| B. sqlx `Any` 드라이버 | 쿼리 하나로 여러 DB | SQL Server가 없고, 방언 차이는 그대로 남아요. 버려요 |
| C. 쿼리는 한 번만 쓰고, 다른 부분만 `Dialect`가 만들고, 실행은 백엔드 enum (선택) | 아래 | 쿼리 120개를 이식 가능한 SQL로 한 번 고쳐 쓰면 돼요 |

### 5.4 구조 (안 C)

```
src/db/
  mod.rs        Db (공개 메서드는 지금과 같음)
  backend.rs    enum Backend { Sqlite(SqlitePool), Postgres(PgPool), MySql(MySqlPool, Flavor), SqlServer(MssqlPool) }
                Db::exec / fetch_one / fetch_opt / fetch_all / begin  → 백엔드별 실행
  dialect.rs    enum Dialect { Sqlite, Postgres, MySql, MariaDb, SqlServer }
  row.rs        Row (컬럼 이름으로 i64/String/Option/bytes 꺼내기), trait FromRow
  migrate.rs    백엔드별 마이그레이션 실행
  account.rs, projects.rs, ...   지금처럼 영역별 쿼리 (한 번만 씀)
```

```rust
pub struct Db { backend: Backend, dialect: Dialect }

/// 쿼리 하나. SQL은 `?` 자리표시자로 쓰고 Dialect가 $1 / @P1 로 바꿔요.
pub struct Q { sql: Cow<'static, str>, args: Vec<Arg> }
pub enum Arg { I64(i64), Str(String), Bytes(Vec<u8>), Null }

impl Dialect {
    pub fn upsert(&self, table: &str, cols: &[&str], key: &[&str], update: &[&str]) -> String;
    pub fn insert_ignore(&self, table: &str, cols: &[&str], key: &[&str]) -> String;
    pub fn insert_returning_id(&self, table: &str, cols: &[&str]) -> String;   // RETURNING / OUTPUT INSERTED.id / LAST_INSERT_ID
    pub fn page(&self, order_by: &str) -> &'static str;                          // LIMIT ? OFFSET ? / OFFSET ? ROWS FETCH NEXT ? ROWS ONLY
    pub fn in_list(&self, n: usize) -> String;                                  // (?,?,...)
}

pub trait FromRow: Sized { fn from_row(r: &Row) -> Result<Self>; }
```

방언마다 다른 것을 다루는 규칙:

| 지금 | 바꾸는 방법 |
|---|---|
| `ON CONFLICT DO UPDATE` | `Dialect::upsert`. PG·SQLite `ON CONFLICT`, MySQL `INSERT ... AS new ON DUPLICATE KEY UPDATE c=new.c`, MariaDB `... ON DUPLICATE KEY UPDATE c=VALUES(c)`, SQL Server `MERGE ... WITH (HOLDLOCK)` |
| `INSERT OR IGNORE` | `Dialect::insert_ignore`. MySQL의 `INSERT IGNORE`는 다른 오류까지 삼켜서 쓰지 않고 `ON DUPLICATE KEY UPDATE id=id` |
| `INSERT ... RETURNING id`, `last_insert_rowid` | `Dialect::insert_returning_id` |
| `DELETE ... RETURNING` | 트랜잭션 안에서 SELECT 뒤 DELETE로 고쳐 써요(모든 DB 같은 코드) |
| `json_each(?)` | `in_list(n)`로 자리표시자를 펼쳐요. SQL Server 인자 한도(2100) 때문에 1000개씩 나눠요 |
| `GLOB 'p*'` | `path >= ? AND path < ?` 범위 비교(이미 일부 쿼리가 이렇게 해요) |
| `a \|\| b` | `CONCAT(a, b)`. 다섯 DB 모두 같아요 |
| `LIMIT ? OFFSET ?` | `Dialect::page` (SQL Server는 ORDER BY가 꼭 있어야 해서 함께 받음) |
| `LIKE` 대소문자 | DB마다 달라서 `LOWER(col) LIKE LOWER(?) ESCAPE '!'`로 통일해요(`\`는 MySQL 문자열에서 따로 이스케이프돼서 `!`) |
| `BEGIN IMMEDIATE` | SQLite에서만 쓰고, 나머지는 기본 격리 수준 + 행 잠금. MySQL·SQL Server 교착 오류(1213, 1205)는 쓰기 트랜잭션을 3번까지 다시 해요 |
| bool 컬럼 | 모든 DB에서 정수 0/1 컬럼, Rust에서 bool로 바꿔요 |

### 5.5 스키마에서 정해야 하는 것

* **대소문자 구분**: MySQL·MariaDB·SQL Server는 기본 정렬 규칙이 대소문자를 구분하지 않아서 `Foo.jar`와 `foo.jar`가 같은 키가 돼요.
  텍스트 키 컬럼은 MySQL·MariaDB `utf8mb4_bin`, SQL Server `Latin1_General_100_BIN2_UTF8`로 만들어요. 서버가 시작할 때 DB 기본값이 아니라 컬럼 정의로 정해요.
* **인덱스 키 길이**: `(repo_id, path)` 유일 인덱스가 MySQL에서 3072바이트, SQL Server에서 1700바이트 한도에 걸려요.
  `path`를 `VARCHAR(768)`(MySQL utf8mb4) / `VARCHAR(1600)`(SQL Server UTF-8 바이트)로 두고, **서비스가 모든 DB에서 같은 경로 한도(768자)를 강제**해요.
  SQLite에서도 같은 한도로 막아야 DB를 바꿔도 동작이 같아요. 지금 데이터에 더 긴 경로가 있는지 먼저 세어 봐야 해요(남은 결정 1).
* **ID**: `BIGINT` 자동 증가 (PG `GENERATED ALWAYS AS IDENTITY`, MySQL `AUTO_INCREMENT`, SQL Server `IDENTITY`).
* **문자열 타입**: 인덱스가 없는 긴 값(`config_json` 등)은 PG `TEXT`, MySQL `LONGTEXT`, SQL Server `VARCHAR(MAX)`.

### 5.6 마이그레이션

```
crates/goatgan-server/migrations/            SQLite (지금 그대로, sqlx::migrate!)
crates/goatgan-server/migrations/postgres/   sqlx::migrate!
crates/goatgan-server/migrations/mysql/      sqlx::migrate! (MySQL·MariaDB 같은 파일)
crates/goatgan-server/migrations/sqlserver/  자체 실행기 (_sqlx_migrations와 같은 모양의 표)
```

* 새 DB들의 `0001_init.sql`은 그 시점 SQLite 최종 스키마와 같은 모양으로 한 번에 써요. 번호는 DB마다 따로 늘어나요.
* 그 뒤로 스키마를 바꾸면 네 폴더에 각각 새 파일을 더해요. CLAUDE.md의 "DB 스키마는 0001_init.sql 하나" 규칙을 폴더 넷으로 고쳐 적어요.
* **스키마 같음 시험**: 각 DB에 마이그레이션을 돌린 뒤 `information_schema`(SQLite는 `pragma_table_info`)로 표·컬럼·유일 인덱스 목록을 뽑아 SQLite와 비교해요.
  한 폴더만 고치면 시험이 실패해요.

### 5.7 설정

```yaml
database:
  url: postgres://goatgan@db.local:5432/goatgan     # 없으면 sqlite:<data.dir>/goatgan.db
  # mysql://, mariadb://, sqlserver://host:1433/goatgan?encrypt=true
  password: { env: GOATGAN_DB_PASSWORD }             # 또는 { file: ... }. URL에 비밀번호를 쓰지 않아도 돼요
  maxConnections: 16
```

* `mysql://`로 연결했는데 `SELECT VERSION()`에 `MariaDB`가 있으면 MariaDB 방언으로 바꿔요. `mariadb://`는 명시용이에요.
* TLS: PG·MySQL은 URL의 `sslmode`, SQL Server는 `encrypt`, `trustServerCertificate`를 따라요.

### 5.8 DB가 파일이 아니라서 바뀌는 동작

* **서버 하나만**: 서버는 저장소 목록·작업·접근 시각을 메모리에 두어서 여러 서버가 한 DB를 나눠 쓰면 안 돼요. `server_lease(holder, expires_at)` 행을
  10초마다 갱신하고, 다른 호스트가 쥐고 있으면 시작하지 않아요. 같은 호스트의 CLI는 지금처럼 `goatgan.lock`으로 막고, 다른 호스트의 CLI는 이 임대로 막아요.
* **업데이트 백업(14.1)**: 외부 DB는 파일을 복사할 수 없어요. 업데이트 패키지의 `manifest.migrations`가 비어 있지 않으면
  `db_backup_required`로 거절하고, 요청에 `dbBackedUp: true`(운영자가 DB를 백업했다는 확인)가 있어야 진행해요.
  마이그레이션이 적용된 뒤의 되돌리기는 `rollback_needs_db_restore`로 거절해요. 업데이트 화면에 이 안내를 넣어요.
* **SQLite ↔ 외부 DB 옮기기**: `goatgan db copy --to <url>`(서버 꺼진 상태, 표를 순서대로 복사, 끝나면 행 수 비교). 처음 외부 DB로 갈 때 필요해요.
* 번들, 블롭 GC, 정리 정책은 `Db` 메서드만 써서 바뀌지 않아요.

### 5.9 시험과 CI

* `tests/`의 DB 시험을 백엔드마다 돌려요. `GOATGAN_TEST_DATABASES=postgres://...,mysql://...,mariadb://...,sqlserver://...`가 있으면
  각 URL에 새 DB를 만들어 같은 시험을 돌리고, 없으면 SQLite만 돌려요.
* CI Linux 작업에 서비스 컨테이너 넷(postgres:13, mysql:8.0, mariadb:10.6, mssql/server:2019)을 더해요. Windows·macOS는 SQLite만 돌려요.
* 동시성 시험: 같은 블롭을 동시에 올릴 때 ref_count, 같은 경로 동시 upsert, 교착 재시도.

### 5.10 진행 단위

1. `Row`/`FromRow`/`Q`/`Dialect`를 만들고 SQLite에서 모든 쿼리를 이 길로 옮겨요(동작 변화 없음, 기존 시험 그대로 통과).
2. 이식 가능한 SQL로 고쳐 써요(`DELETE RETURNING`, `json_each`, `GLOB`, `||`, `LIKE`). 여전히 SQLite만, 시험 통과.
3. 경로 길이 한도를 서비스에 넣어요.
4. PostgreSQL: 마이그레이션 + 백엔드 + CI. 스키마 같음 시험을 여기서 만들어요.
5. MySQL·MariaDB.
6. SQL Server(tiberius, 자체 마이그레이션 실행기).
7. 서버 임대, 업데이트 백업 규칙, `goatgan db copy`.

1~2가 전체의 절반쯤이고 SQLite 사용자에게는 아무것도 바뀌지 않아서 먼저 따로 넣을 수 있어요.

### 5.11 남은 결정

1. 경로 한도 768자. 실제 Maven·npm·NuGet·Docker 경로 중 이보다 긴 것이 있는지 확인이 필요해요.
2. SQL Server 지원을 같은 바이너리에 넣을지, cargo feature로 뺄지. 망분리 배포는 바이너리 하나가 편해서 넣는 쪽을 권해요.
3. 외부 DB로 갈 때 `goatgan db copy`를 첫 릴리스에 넣을지(빈 DB에서 시작하는 사용자만 받을지).
