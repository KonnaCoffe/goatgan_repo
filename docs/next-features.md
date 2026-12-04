# 다음 기능 설계 (architecture.md 12.4)

architecture.md 12.4의 남은 항목인 다중 DB를 설계해요. DB는 SQLite에 더해 PostgreSQL, SQL Server, MySQL, MariaDB를 지원해요.
설정, 코드 구조, 검토한 대안, 시험, 남은 결정을 적어요. 구현이 끝나면 architecture.md 본문에 현재형으로 옮기고 이 문서를 지워요.

새 DB들의 첫 스키마는 저장소별 storage가 반영된 지금 모양(`repositories.storage`, `blobs`의 키 `(storage, sha256)`) 하나로 써요(아래 1.6).

---

## 1. 다중 DB: SQLite, PostgreSQL, SQL Server, MySQL, MariaDB

### 1.1 지금 상태

* SQL은 모두 `src/db.rs`와 `src/db/*.rs`에 있어요(쿼리 약 120개). 다른 모듈은 `Db` 메서드만 불러요. 경계는 이미 좋아요.
* SQLite에만 있는 문법: `ON CONFLICT ... DO UPDATE`(12곳), `INSERT OR IGNORE`(1), `RETURNING`(5), `last_insert_rowid`(6),
  `json_each(?)`로 받는 IN 목록(2), `GLOB`, `||` 문자열 잇기, `LIMIT`, `BEGIN IMMEDIATE`.
* FTS는 쓰지 않아요. 시각은 모두 정수(unix)라서 그대로 옮길 수 있어요.
* DB가 파일이라는 가정이 남은 곳: 업데이트 전 DB 복사(`host/update.rs`의 `DB_FILES`), `goatgan.lock`(같은 호스트의 CLI만 막음).

### 1.2 드라이버

| DB | 드라이버 | 최소 버전 |
|---|---|---|
| SQLite | sqlx (지금) | 내장 |
| PostgreSQL | sqlx `postgres` | 13 |
| MySQL | sqlx `mysql` | 8.0.19 |
| MariaDB | sqlx `mysql` (같은 드라이버, 방언은 따로) | 10.6 |
| SQL Server | **tiberius** + 연결 풀(bb8) | 2019 (UTF-8 정렬 규칙 필요) |

sqlx는 SQL Server를 지원하지 않고(0.7에서 빠짐), 오픈소스 Rust ORM 중 SQL Server를 지원하는 것도 없어요(SeaORM은 상용판만).
그래서 SQL Server는 tiberius로 따로 붙여요. 이것이 설계를 정하는 가장 큰 제약이에요.

### 1.3 대안

| 안 | 내용 | 판단 |
|---|---|---|
| A. `trait MetaStore`에 DB마다 구현 | 쿼리 약 120개 × 5 | 어긋남이 생기기 쉬워요. 하나 고치면 다섯 군데. 버려요 |
| B. sqlx `Any` 드라이버 | 쿼리 하나로 여러 DB | SQL Server가 없고, 방언 차이는 그대로 남아요. 버려요 |
| C. 쿼리는 한 번만 쓰고, 다른 부분만 `Dialect`가 만들고, 실행은 백엔드 enum (선택) | 아래 | 쿼리 120개를 이식 가능한 SQL로 한 번 고쳐 쓰면 돼요 |

### 1.4 구조 (안 C)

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

### 1.5 스키마에서 정해야 하는 것

* **대소문자 구분**: MySQL·MariaDB·SQL Server는 기본 정렬 규칙이 대소문자를 구분하지 않아서 `Foo.jar`와 `foo.jar`가 같은 키가 돼요.
  텍스트 키 컬럼은 MySQL·MariaDB `utf8mb4_bin`, SQL Server `Latin1_General_100_BIN2_UTF8`로 만들어요. 서버가 시작할 때 DB 기본값이 아니라 컬럼 정의로 정해요.
* **인덱스 키 길이**: `(repo_id, path)` 유일 인덱스가 MySQL에서 3072바이트, SQL Server에서 1700바이트 한도에 걸려요.
  `path`를 `VARCHAR(768)`(MySQL utf8mb4) / `VARCHAR(1600)`(SQL Server UTF-8 바이트)로 두고, **서비스가 모든 DB에서 같은 경로 한도(768자)를 강제**해요.
  SQLite에서도 같은 한도로 막아야 DB를 바꿔도 동작이 같아요. 지금 데이터에 더 긴 경로가 있는지 먼저 세어 봐야 해요(남은 결정 1).
* **ID**: `BIGINT` 자동 증가 (PG `GENERATED ALWAYS AS IDENTITY`, MySQL `AUTO_INCREMENT`, SQL Server `IDENTITY`).
* **문자열 타입**: 인덱스가 없는 긴 값(`config_json` 등)은 PG `TEXT`, MySQL `LONGTEXT`, SQL Server `VARCHAR(MAX)`.

### 1.6 마이그레이션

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

### 1.7 설정

```yaml
database:
  url: postgres://goatgan@db.local:5432/goatgan     # 없으면 sqlite:<data.dir>/goatgan.db
  # mysql://, mariadb://, sqlserver://host:1433/goatgan?encrypt=true
  password: { env: GOATGAN_DB_PASSWORD }             # 또는 { file: ... }. URL에 비밀번호를 쓰지 않아도 돼요
  maxConnections: 16
```

* `mysql://`로 연결했는데 `SELECT VERSION()`에 `MariaDB`가 있으면 MariaDB 방언으로 바꿔요. `mariadb://`는 명시용이에요.
* TLS: PG·MySQL은 URL의 `sslmode`, SQL Server는 `encrypt`, `trustServerCertificate`를 따라요.

### 1.8 DB가 파일이 아니라서 바뀌는 동작

* **서버 하나만**: 서버는 저장소 목록·작업·접근 시각을 메모리에 두어서 여러 서버가 한 DB를 나눠 쓰면 안 돼요. `server_lease(holder, expires_at)` 행을
  10초마다 갱신하고, 다른 호스트가 쥐고 있으면 시작하지 않아요. 같은 호스트의 CLI는 지금처럼 `goatgan.lock`으로 막고, 다른 호스트의 CLI는 이 임대로 막아요.
* **업데이트 백업(14.1)**: 외부 DB는 파일을 복사할 수 없어요. 업데이트 패키지의 `manifest.migrations`가 비어 있지 않으면
  `db_backup_required`로 거절하고, 요청에 `dbBackedUp: true`(운영자가 DB를 백업했다는 확인)가 있어야 진행해요.
  마이그레이션이 적용된 뒤의 되돌리기는 `rollback_needs_db_restore`로 거절해요. 업데이트 화면에 이 안내를 넣어요.
* **SQLite ↔ 외부 DB 옮기기**: `goatgan db copy --to <url>`(서버 꺼진 상태, 표를 순서대로 복사, 끝나면 행 수 비교). 처음 외부 DB로 갈 때 필요해요.
* 번들, 블롭 GC, 정리 정책은 `Db` 메서드만 써서 바뀌지 않아요.

### 1.9 시험과 CI

* `tests/`의 DB 시험을 백엔드마다 돌려요. `GOATGAN_TEST_DATABASES=postgres://...,mysql://...,mariadb://...,sqlserver://...`가 있으면
  각 URL에 새 DB를 만들어 같은 시험을 돌리고, 없으면 SQLite만 돌려요.
* CI Linux 작업에 서비스 컨테이너 넷(postgres:13, mysql:8.0, mariadb:10.6, mssql/server:2019)을 더해요. Windows·macOS는 SQLite만 돌려요.
* 동시성 시험: 같은 블롭을 동시에 올릴 때 ref_count, 같은 경로 동시 upsert, 교착 재시도.

### 1.10 진행 단위

1. `Row`/`FromRow`/`Q`/`Dialect`를 만들고 SQLite에서 모든 쿼리를 이 길로 옮겨요(동작 변화 없음, 기존 시험 그대로 통과).
2. 이식 가능한 SQL로 고쳐 써요(`DELETE RETURNING`, `json_each`, `GLOB`, `||`, `LIKE`). 여전히 SQLite만, 시험 통과.
3. 경로 길이 한도를 서비스에 넣어요.
4. PostgreSQL: 마이그레이션 + 백엔드 + CI. 스키마 같음 시험을 여기서 만들어요.
5. MySQL·MariaDB.
6. SQL Server(tiberius, 자체 마이그레이션 실행기).
7. 서버 임대, 업데이트 백업 규칙, `goatgan db copy`.

1~2가 전체의 절반쯤이고 SQLite 사용자에게는 아무것도 바뀌지 않아서 먼저 따로 넣을 수 있어요.

### 1.11 남은 결정

1. 경로 한도 768자. 실제 Maven·npm·NuGet·Docker 경로 중 이보다 긴 것이 있는지 확인이 필요해요.
2. SQL Server 지원을 같은 바이너리에 넣을지, cargo feature로 뺄지. 망분리 배포는 바이너리 하나가 편해서 넣는 쪽을 권해요.
3. 외부 DB로 갈 때 `goatgan db copy`를 첫 릴리스에 넣을지(빈 DB에서 시작하는 사용자만 받을지).

### 1.12 TODO (이어서 할 일)

구현은 들어갔어요(`src/db/sql.rs`, `backend.rs`, `migrate.rs`, `lease.rs`, `copy.rs`, DB별 `migrations/*/0001_init.sql`,
`database` 설정, 경로 760자 한도, 업데이트 백업 규칙, `goatgan db copy`). 로컬 컨테이너에서 `tests/databases.rs`가
PostgreSQL 13, MySQL 8.0, MariaDB 10.6, SQL Server 2019 모두 통과했어요. 남은 일:

1. 전체 시험(`cargo test --workspace`)과 clippy(`-D warnings`, Windows 대상 포함)를 돌리고 고쳐요.
2. MySQL→다른 DB `db copy`(생성 컬럼 `email_key` 빼기)를 시험으로 확인해요.
3. MySQL·SQL Server 교착(1213, 1205) 재시도는 아직 없어요. 쓰기 트랜잭션 재시도를 넣을지 정해요.
4. CI Linux 작업에 DB 서비스 컨테이너 넷과 `GOATGAN_TEST_DATABASES`를 더해요.
5. 문서: architecture.md 7.x에 현재형으로 옮기고 12.4 줄 정리, README.md·README.ko.md, 설정 예시,
   CLAUDE.md의 마이그레이션 규칙(폴더 넷), 업데이트 화면의 `dbBackedUp` 안내. 끝나면 이 문서를 지워요.

#### self update

6~10은 코드와 패키징 스크립트를 읽고 찾았고 실제 설치로 재현하지 않았어요. 업데이트는 설치되어 있는 버전의 코드가 실행하므로,
6~8은 고친 코드가 깔리기 전의 서버가 올라갈 때도 되는 방법(새 패키지의 설치 스크립트, 안내)을 함께 정해요.

6. rpm: `apply`는 서비스를 멈춘 뒤 압축 파일 설치만 다시 시작하고, `packaging/rpm/post-uninstall.sh`의 `try-restart`는 멈춘 서비스를
   켜지 않아요. 업데이트 뒤 서버가 꺼진 채 120초 뒤 실패로 남아요.
7. deb: 수정한 `goatgan.yaml`이 있는데 패키지 기본 설정도 바뀌면 `dpkg -i`가 물어보고, 입력이 없는 업데이트 도우미에서는 실패해요.
   이때 새 바이너리가 이미 풀렸을 수 있는데 결과는 `rolledBack`이에요. `--force-confold`를 검토해요.
   이 브랜치는 `packaging/linux/goatgan.yaml`을 바꾸므로 해당돼요.
8. msi + CLI `goatgan update`: 설치된 `goatgan.exe`가 실행 중인 채 `msiexec`를 불러 교체가 재부팅 뒤로 밀리고(종료 코드 3010)
   실패로 보고될 가능성이 높아요. 콘솔 업데이트처럼 복사본에서 설치하게 해요.
9. 설정 최상위에 `deny_unknown_fields`가 없어서 `storage:` 항목이 조용히 무시될 것으로 보여요. S3를 쓰는 서버가 업데이트 뒤 빈 로컬
    저장소로 뜰 수 있어요. 모르는 키는 시작을 거절하는 쪽을 검토해요(새 서버가 안 뜨면 압축 파일 설치는 되돌려져요).
10. 업데이트 감사 기록(`update.applied` 등)은 서버 시작 때만 남겨요. 도우미는 새 서버가 뜬 뒤 `result.json`을 쓰므로 다음 재시작까지
    밀려요.
