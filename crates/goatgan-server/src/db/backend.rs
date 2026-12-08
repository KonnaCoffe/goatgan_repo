//! Running [`Q`]s: a connection pool per kind of database, transactions, and
//! turning arguments and rows to and from each driver's types. SQLite,
//! PostgreSQL, MySQL and MariaDB go through sqlx; SQL Server through tiberius
//! with the small pool in [`mssql`].

use std::sync::Arc;

use anyhow::Context;
use sqlx::{AssertSqlSafe, Column, Row as _, TypeInfo, ValueRef};

use super::sql::{is_deadlock, Arg, Dialect, Done, Kind, Row, Val, Q};

/// The connections to the database, and the lock that lines up write
/// transactions.
#[derive(Clone)]
pub struct Pool {
    conns: Conns,
    /// Held by a write transaction ([`Pool::begin`]) on a database server.
    writer: Arc<tokio::sync::Mutex<()>>,
}

/// The driver's pool, per kind of database.
#[derive(Clone)]
pub enum Conns {
    Sqlite(sqlx::SqlitePool),
    Postgres(sqlx::PgPool),
    /// MySQL or MariaDB: one driver, two dialects.
    MySql(sqlx::MySqlPool, Dialect),
    SqlServer(Arc<mssql::Pool>),
}

impl Pool {
    fn new(conns: Conns) -> Self {
        Self {
            conns,
            writer: Arc::default(),
        }
    }

    pub fn conns(&self) -> &Conns {
        &self.conns
    }

    pub fn dialect(&self) -> Dialect {
        match &self.conns {
            Conns::Sqlite(_) => Dialect::Sqlite,
            Conns::Postgres(_) => Dialect::Postgres,
            Conns::MySql(_, d) => *d,
            Conns::SqlServer(_) => Dialect::SqlServer,
        }
    }

    /// Starts a transaction. `write` takes SQLite's write lock up front
    /// (`BEGIN IMMEDIATE`), so a transaction that reads and then writes waits
    /// for other writers instead of failing with `SQLITE_BUSY_SNAPSHOT` when
    /// another connection committed in between. On a database server a write
    /// transaction holds [`Pool::writer`] until it ends instead: one server
    /// uses the database (the lease), so write transactions line up the same
    /// way and cannot deadlock each other.
    pub async fn begin(&self, write: bool) -> anyhow::Result<Tx> {
        let writer = match &self.conns {
            Conns::Sqlite(_) => None,
            _ if write => Some(self.writer.clone().lock_owned().await),
            _ => None,
        };
        let inner = match &self.conns {
            Conns::Sqlite(p) if write => TxInner::Sqlite(p.begin_with("BEGIN IMMEDIATE").await?),
            Conns::Sqlite(p) => TxInner::Sqlite(p.begin().await?),
            Conns::Postgres(p) => TxInner::Postgres(p.begin().await?),
            Conns::MySql(p, d) => TxInner::MySql(p.begin().await?, *d),
            Conns::SqlServer(p) => TxInner::SqlServer(Box::new(p.begin().await?)),
        };
        Ok(Tx {
            inner,
            _writer: writer,
        })
    }

    pub async fn close(&self) {
        match &self.conns {
            Conns::Sqlite(p) => p.close().await,
            Conns::Postgres(p) => p.close().await,
            Conns::MySql(p, _) => p.close().await,
            Conns::SqlServer(p) => p.close(),
        }
    }
}

/// Opens (and creates) a SQLite database file.
pub async fn open_sqlite(path: &std::path::Path) -> anyhow::Result<Pool> {
    use sqlx::sqlite::{
        SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
    };
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(opts)
        .await
        .with_context(|| format!("opening {}", path.display()))?;
    Ok(Pool::new(Conns::Sqlite(pool)))
}

/// Connects to the database `url` names. `password`, when given, replaces
/// the one in the URL.
pub async fn connect(url: &str, password: Option<&str>, max: u32) -> anyhow::Result<Pool> {
    use std::str::FromStr;
    if let Some(path) = url.strip_prefix("sqlite:") {
        return open_sqlite(std::path::Path::new(path.trim_start_matches("//"))).await;
    }
    let parsed = reqwest::Url::parse(url).context("database.url is not a URL")?;
    let max = max.max(1);
    match parsed.scheme() {
        "postgres" | "postgresql" => {
            let mut opts = sqlx::postgres::PgConnectOptions::from_str(url)?
                .application_name("goatgan");
            if let Some(p) = password {
                opts = opts.password(p);
            }
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(max)
                .connect_with(opts)
                .await
                .context("connecting to PostgreSQL")?;
            Ok(Pool::new(Conns::Postgres(pool)))
        }
        scheme @ ("mysql" | "mariadb") => {
            let mysql_url = format!("mysql{}", &url[scheme.len()..]);
            let mut opts = sqlx::mysql::MySqlConnectOptions::from_str(&mysql_url)?
                .charset("utf8mb4")
                .collation("utf8mb4_bin");
            if let Some(p) = password {
                opts = opts.password(p);
            }
            let pool = sqlx::mysql::MySqlPoolOptions::new()
                .max_connections(max)
                .connect_with(opts)
                .await
                .context("connecting to MySQL")?;
            // mysql:// finds MariaDB by its version text.
            let (version,): (String,) = super::sql::q("SELECT VERSION()")
                .fetch_one(&Pool::new(Conns::MySql(pool.clone(), Dialect::MySql)))
                .await?;
            let dialect = if scheme == "mariadb" || version.contains("MariaDB") {
                Dialect::MariaDb
            } else {
                Dialect::MySql
            };
            Ok(Pool::new(Conns::MySql(pool, dialect)))
        }
        "sqlserver" | "mssql" => {
            let cfg = mssql::config(&parsed, password)?;
            Ok(Pool::new(Conns::SqlServer(
                mssql::Pool::connect(cfg, max as usize)
                    .await
                    .context("connecting to SQL Server")?,
            )))
        }
        other => anyhow::bail!(
            "database.url: unknown database {other:?} (sqlite, postgres, mysql, mariadb or sqlserver)"
        ),
    }
}

/// A transaction; dropped without [`Tx::commit`] it rolls back.
pub struct Tx {
    inner: TxInner,
    _writer: Option<tokio::sync::OwnedMutexGuard<()>>,
}

enum TxInner {
    Sqlite(sqlx::Transaction<'static, sqlx::Sqlite>),
    Postgres(sqlx::Transaction<'static, sqlx::Postgres>),
    MySql(sqlx::Transaction<'static, sqlx::MySql>, Dialect),
    SqlServer(Box<mssql::Conn>),
}

impl Tx {
    pub async fn commit(self) -> anyhow::Result<()> {
        match self.inner {
            TxInner::Sqlite(t) => t.commit().await?,
            TxInner::Postgres(t) => t.commit().await?,
            TxInner::MySql(t, _) => t.commit().await?,
            TxInner::SqlServer(c) => c.commit().await?,
        }
        Ok(())
    }
}

/// Where a query runs: the pool, or a transaction.
#[async_trait::async_trait]
pub trait Exec: Send {
    fn dialect(&self) -> Dialect;
    async fn execute(self, q: Q) -> anyhow::Result<Done>;
    async fn fetch(self, q: Q) -> anyhow::Result<Vec<Row>>;
}

/// Binds `args` to a sqlx query.
macro_rules! bind_all {
    ($query:expr, $args:expr) => {{
        let mut q = $query;
        for a in $args {
            q = match a {
                Arg::Null(Kind::Int) => q.bind(None::<i64>),
                Arg::Null(Kind::Real) => q.bind(None::<f64>),
                Arg::Null(Kind::Text) => q.bind(None::<String>),
                Arg::Null(Kind::Bytes) => q.bind(None::<Vec<u8>>),
                Arg::I64(n) => q.bind(n),
                Arg::F64(f) => q.bind(f),
                Arg::Str(s) => q.bind(s),
                Arg::Bytes(b) => q.bind(b),
            };
        }
        q
    }};
}

/// Runs `q` on a sqlx executor. `$last_id` reads the inserted id from the result.
macro_rules! sqlx_execute {
    ($ex:expr, $q:expr, $d:expr, $last_id:expr) => {{
        let (sql, args) = $q.finish($d);
        let res = bind_all!(sqlx::query(AssertSqlSafe(sql.clone())), args)
            .execute($ex)
            .await
            .with_context(|| format!("running {sql}"))?;
        #[allow(clippy::redundant_closure_call)]
        let last_id = ($last_id)(&res);
        Ok(Done {
            rows: res.rows_affected(),
            last_id,
        })
    }};
}

macro_rules! sqlx_fetch {
    ($ex:expr, $q:expr, $d:expr, $decode:path) => {{
        let (sql, args) = $q.finish($d);
        let rows = bind_all!(sqlx::query(AssertSqlSafe(sql.clone())), args)
            .fetch_all($ex)
            .await
            .with_context(|| format!("running {sql}"))?;
        let Some(first) = rows.first() else {
            return Ok(Vec::new());
        };
        let cols: Arc<[String]> = first
            .columns()
            .iter()
            .map(|c| c.name().to_string())
            .collect();
        rows.iter()
            .map(|r| {
                Ok(Row {
                    cols: cols.clone(),
                    vals: (0..r.len())
                        .map(|i| $decode(r, i))
                        .collect::<anyhow::Result<_>>()?,
                })
            })
            .collect()
    }};
}

fn sqlite_last_id(r: &sqlx::sqlite::SqliteQueryResult) -> Option<i64> {
    Some(r.last_insert_rowid())
}

fn pg_last_id(_: &sqlx::postgres::PgQueryResult) -> Option<i64> {
    None
}

fn mysql_last_id(r: &sqlx::mysql::MySqlQueryResult) -> Option<i64> {
    i64::try_from(r.last_insert_id()).ok().filter(|&id| id > 0)
}

fn sqlite_val(r: &sqlx::sqlite::SqliteRow, i: usize) -> anyhow::Result<Val> {
    let raw = r.try_get_raw(i)?;
    if raw.is_null() {
        return Ok(Val::Null);
    }
    let ty = raw.type_info().name().to_ascii_uppercase();
    Ok(if ty.contains("INT") || ty.contains("BOOL") {
        Val::I64(r.try_get_unchecked(i)?)
    } else if ty == "REAL" || ty.contains("FLOA") || ty.contains("DOUB") {
        Val::F64(r.try_get_unchecked(i)?)
    } else if ty == "BLOB" {
        Val::Bytes(r.try_get_unchecked(i)?)
    } else {
        Val::Str(r.try_get_unchecked(i)?)
    })
}

fn pg_val(r: &sqlx::postgres::PgRow, i: usize) -> anyhow::Result<Val> {
    let raw = r.try_get_raw(i)?;
    if raw.is_null() {
        return Ok(Val::Null);
    }
    let ty = raw.type_info().name().to_ascii_uppercase();
    Ok(match ty.as_str() {
        "INT2" => Val::I64(r.try_get_unchecked::<i16, _>(i)?.into()),
        "INT4" => Val::I64(r.try_get_unchecked::<i32, _>(i)?.into()),
        "INT8" => Val::I64(r.try_get_unchecked(i)?),
        "BOOL" => Val::I64(r.try_get_unchecked::<bool, _>(i)?.into()),
        "FLOAT4" => Val::F64(r.try_get_unchecked::<f32, _>(i)?.into()),
        "FLOAT8" => Val::F64(r.try_get_unchecked(i)?),
        "BYTEA" => Val::Bytes(r.try_get_unchecked(i)?),
        "NUMERIC" => anyhow::bail!("column {i} is NUMERIC; cast it in the query"),
        _ => Val::Str(r.try_get_unchecked(i)?),
    })
}

fn mysql_val(r: &sqlx::mysql::MySqlRow, i: usize) -> anyhow::Result<Val> {
    let raw = r.try_get_raw(i)?;
    if raw.is_null() {
        return Ok(Val::Null);
    }
    let ty = raw.type_info().name().to_ascii_uppercase();
    Ok(if ty.contains("INT") || ty == "BOOLEAN" {
        Val::I64(r.try_get_unchecked(i)?)
    } else if ty == "DOUBLE" || ty == "FLOAT" {
        Val::F64(r.try_get_unchecked(i)?)
    } else if ty.contains("BLOB") || ty.contains("BINARY") {
        // Text columns with a binary collation (`utf8mb4_bin`, every key
        // column) arrive typed as binary; the schema has no binary columns.
        let b: Vec<u8> = r.try_get_unchecked(i)?;
        match String::from_utf8(b) {
            Ok(s) => Val::Str(s),
            Err(e) => Val::Bytes(e.into_bytes()),
        }
    } else {
        // Text, and DECIMAL (sums), which arrives as text.
        Val::Str(r.try_get_unchecked(i)?)
    })
}

#[async_trait::async_trait]
impl Exec for &Pool {
    fn dialect(&self) -> Dialect {
        Pool::dialect(self)
    }

    async fn execute(self, q: Q) -> anyhow::Result<Done> {
        retry_deadlock(|| self.execute_once(q.clone())).await
    }

    async fn fetch(self, q: Q) -> anyhow::Result<Vec<Row>> {
        retry_deadlock(|| self.fetch_once(q.clone())).await
    }
}

/// Runs a statement again, up to three times in all, when the database
/// chose it as a deadlock victim. A statement on the pool is its own
/// transaction, so the database undid it and running it again is safe.
async fn retry_deadlock<T, F, Fut>(mut run: F) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let mut tries = 1;
    loop {
        match run().await {
            Err(e) if tries < 3 && is_deadlock(&e) => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(20 * tries)).await;
            }
            res => return res,
        }
    }
}

impl Pool {
    async fn execute_once(&self, q: Q) -> anyhow::Result<Done> {
        let d = self.dialect();
        match &self.conns {
            Conns::Sqlite(p) => sqlx_execute!(p, q, d, sqlite_last_id),
            Conns::Postgres(p) => sqlx_execute!(p, q, d, pg_last_id),
            Conns::MySql(p, _) => sqlx_execute!(p, q, d, mysql_last_id),
            Conns::SqlServer(p) => p.get().await?.execute(q).await,
        }
    }

    async fn fetch_once(&self, q: Q) -> anyhow::Result<Vec<Row>> {
        let d = self.dialect();
        match &self.conns {
            Conns::Sqlite(p) => sqlx_fetch!(p, q, d, sqlite_val),
            Conns::Postgres(p) => sqlx_fetch!(p, q, d, pg_val),
            Conns::MySql(p, _) => sqlx_fetch!(p, q, d, mysql_val),
            Conns::SqlServer(p) => p.get().await?.fetch(q).await,
        }
    }
}

#[async_trait::async_trait]
impl Exec for &mut Tx {
    fn dialect(&self) -> Dialect {
        match &self.inner {
            TxInner::Sqlite(_) => Dialect::Sqlite,
            TxInner::Postgres(_) => Dialect::Postgres,
            TxInner::MySql(_, d) => *d,
            TxInner::SqlServer(_) => Dialect::SqlServer,
        }
    }

    async fn execute(self, q: Q) -> anyhow::Result<Done> {
        let d = Exec::dialect(&self);
        match &mut self.inner {
            TxInner::Sqlite(t) => sqlx_execute!(&mut **t, q, d, sqlite_last_id),
            TxInner::Postgres(t) => sqlx_execute!(&mut **t, q, d, pg_last_id),
            TxInner::MySql(t, _) => sqlx_execute!(&mut **t, q, d, mysql_last_id),
            TxInner::SqlServer(c) => c.execute(q).await,
        }
    }

    async fn fetch(self, q: Q) -> anyhow::Result<Vec<Row>> {
        let d = Exec::dialect(&self);
        match &mut self.inner {
            TxInner::Sqlite(t) => sqlx_fetch!(&mut **t, q, d, sqlite_val),
            TxInner::Postgres(t) => sqlx_fetch!(&mut **t, q, d, pg_val),
            TxInner::MySql(t, _) => sqlx_fetch!(&mut **t, q, d, mysql_val),
            TxInner::SqlServer(c) => c.fetch(q).await,
        }
    }
}

/// SQL Server through tiberius, with a pool of its own: idle connections
/// wait in a list, and a semaphore caps how many are out at once.
pub mod mssql {
    use std::sync::{Arc, Mutex};

    use anyhow::Context;
    use tiberius::{AuthMethod, ColumnData, Config, EncryptionLevel};
    use tokio::net::TcpStream;
    use tokio::sync::{OwnedSemaphorePermit, Semaphore};
    use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

    use super::super::sql::{Arg, Dialect, Done, Kind, Row, Val, Q};

    type Client = tiberius::Client<Compat<TcpStream>>;

    pub struct Pool {
        cfg: Config,
        idle: Mutex<Vec<Client>>,
        slots: Arc<Semaphore>,
    }

    /// `sqlserver://user@host:port/database?encrypt=true&trustServerCertificate=false`.
    pub fn config(url: &reqwest::Url, password: Option<&str>) -> anyhow::Result<Config> {
        let mut cfg = Config::new();
        cfg.host(url.host_str().context("the database URL has no host")?);
        cfg.port(url.port().unwrap_or(1433));
        let db = url.path().trim_start_matches('/');
        if !db.is_empty() {
            cfg.database(db);
        }
        cfg.application_name("goatgan");
        let user = percent_decode(url.username());
        let password = match password {
            Some(p) => p.to_string(),
            None => percent_decode(url.password().unwrap_or("")),
        };
        cfg.authentication(AuthMethod::sql_server(user, password));
        let mut encrypt = EncryptionLevel::Required;
        for (k, v) in url.query_pairs() {
            match (k.as_ref(), v.as_ref()) {
                ("encrypt", "true") => encrypt = EncryptionLevel::Required,
                ("encrypt", "false") => encrypt = EncryptionLevel::Off,
                ("trustServerCertificate", "true") => cfg.trust_cert(),
                ("trustServerCertificate", "false") => {}
                (k, _) => anyhow::bail!("unknown SQL Server URL option {k}"),
            }
        }
        cfg.encryption(encrypt);
        Ok(cfg)
    }

    fn percent_decode(s: &str) -> String {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    impl Pool {
        /// Opens one connection to check the settings.
        pub async fn connect(cfg: Config, max: usize) -> anyhow::Result<Arc<Self>> {
            let pool = Arc::new(Self {
                cfg,
                idle: Mutex::new(Vec::new()),
                slots: Arc::new(Semaphore::new(max.max(1))),
            });
            pool.get().await?;
            Ok(pool)
        }

        async fn open(&self) -> anyhow::Result<Client> {
            let tcp = TcpStream::connect(self.cfg.get_addr())
                .await
                .with_context(|| format!("connecting to {}", self.cfg.get_addr()))?;
            tcp.set_nodelay(true)?;
            Ok(Client::connect(self.cfg.clone(), tcp.compat_write()).await?)
        }

        pub async fn get(self: &Arc<Self>) -> anyhow::Result<Conn> {
            let permit = self.slots.clone().acquire_owned().await?;
            let idle = self.idle.lock().unwrap().pop();
            let client = match idle {
                Some(c) => c,
                None => self.open().await?,
            };
            Ok(Conn {
                client: Some(client),
                pool: self.clone(),
                _permit: permit,
                reusable: true,
                in_tx: false,
            })
        }

        pub async fn begin(self: &Arc<Self>) -> anyhow::Result<Conn> {
            let mut c = self.get().await?;
            c.run(|cl| {
                Box::pin(async move {
                    cl.simple_query("BEGIN TRANSACTION")
                        .await?
                        .into_results()
                        .await
                        .map(|_| ())
                })
            })
            .await?;
            c.in_tx = true;
            Ok(c)
        }

        pub fn close(&self) {
            self.idle.lock().unwrap().clear();
            self.slots.close();
        }
    }

    /// A connection taken from the pool; it goes back when dropped, unless an
    /// error left it in doubt or a transaction on it was not committed (the
    /// server then rolls the transaction back as the connection closes).
    pub struct Conn {
        client: Option<Client>,
        pool: Arc<Pool>,
        _permit: OwnedSemaphorePermit,
        reusable: bool,
        in_tx: bool,
    }

    impl Drop for Conn {
        fn drop(&mut self) {
            if let Some(c) = self.client.take() {
                if self.reusable && !self.in_tx {
                    self.pool.idle.lock().unwrap().push(c);
                }
            }
        }
    }

    type Fut<'a, T> =
        std::pin::Pin<Box<dyn std::future::Future<Output = tiberius::Result<T>> + Send + 'a>>;

    impl Conn {
        async fn run<T>(
            &mut self,
            f: impl for<'a> FnOnce(&'a mut Client) -> Fut<'a, T>,
        ) -> anyhow::Result<T> {
            let client = self.client.as_mut().context("connection closed")?;
            self.reusable = false;
            let out = f(client).await?;
            self.reusable = true;
            Ok(out)
        }

        pub async fn commit(mut self) -> anyhow::Result<()> {
            self.run(|cl| {
                Box::pin(async move {
                    cl.simple_query("COMMIT")
                        .await?
                        .into_results()
                        .await
                        .map(|_| ())
                })
            })
            .await?;
            self.in_tx = false;
            Ok(())
        }

        fn query(q: Q) -> (String, tiberius::Query<'static>) {
            let (sql, args) = q.finish(Dialect::SqlServer);
            let mut tq = tiberius::Query::new(sql.clone());
            for a in args {
                match a {
                    Arg::Null(Kind::Int) => tq.bind(None::<i64>),
                    Arg::Null(Kind::Real) => tq.bind(None::<f64>),
                    Arg::Null(Kind::Text) => tq.bind(None::<std::borrow::Cow<'static, str>>),
                    Arg::Null(Kind::Bytes) => tq.bind(None::<std::borrow::Cow<'static, [u8]>>),
                    Arg::I64(n) => tq.bind(n),
                    Arg::F64(f) => tq.bind(f),
                    Arg::Str(s) => tq.bind(std::borrow::Cow::<'static, str>::Owned(s)),
                    Arg::Bytes(b) => tq.bind(std::borrow::Cow::<'static, [u8]>::Owned(b)),
                }
            }
            (sql, tq)
        }

        pub async fn execute(&mut self, q: Q) -> anyhow::Result<Done> {
            // A session setting sent with parameters would run inside
            // sp_executesql and end with it; it goes as a plain batch.
            if q.args.is_empty() && q.sql.trim_start().to_ascii_uppercase().starts_with("SET ") {
                let sql = q.sql.clone();
                self.run(|cl| {
                    Box::pin(
                        async move { cl.simple_query(sql).await?.into_results().await.map(|_| ()) },
                    )
                })
                .await
                .with_context(|| format!("running {}", q.sql))?;
                return Ok(Done {
                    rows: 0,
                    last_id: None,
                });
            }
            let (sql, tq) = Self::query(q);
            let rows = self
                .run(|cl| Box::pin(async move { tq.execute(cl).await.map(|r| r.total()) }))
                .await
                .with_context(|| format!("running {sql}"))?;
            Ok(Done {
                rows,
                last_id: None,
            })
        }

        pub async fn fetch(&mut self, q: Q) -> anyhow::Result<Vec<Row>> {
            let (sql, tq) = Self::query(q);
            let rows = self
                .run(|cl| Box::pin(async move { tq.query(cl).await?.into_first_result().await }))
                .await
                .with_context(|| format!("running {sql}"))?;
            let Some(first) = rows.first() else {
                return Ok(Vec::new());
            };
            let cols: Arc<[String]> = first
                .columns()
                .iter()
                .map(|c| c.name().to_string())
                .collect();
            rows.into_iter()
                .map(|r| {
                    Ok(Row {
                        cols: cols.clone(),
                        vals: r.into_iter().map(val).collect::<anyhow::Result<_>>()?,
                    })
                })
                .collect()
        }
    }

    fn val(c: ColumnData<'static>) -> anyhow::Result<Val> {
        Ok(match c {
            ColumnData::U8(v) => v.map_or(Val::Null, |n| Val::I64(n.into())),
            ColumnData::I16(v) => v.map_or(Val::Null, |n| Val::I64(n.into())),
            ColumnData::I32(v) => v.map_or(Val::Null, |n| Val::I64(n.into())),
            ColumnData::I64(v) => v.map_or(Val::Null, Val::I64),
            ColumnData::Bit(v) => v.map_or(Val::Null, |b| Val::I64(b.into())),
            ColumnData::F32(v) => v.map_or(Val::Null, |n| Val::F64(n.into())),
            ColumnData::F64(v) => v.map_or(Val::Null, Val::F64),
            ColumnData::String(v) => v.map_or(Val::Null, |s| Val::Str(s.into_owned())),
            ColumnData::Binary(v) => v.map_or(Val::Null, |b| Val::Bytes(b.into_owned())),
            ColumnData::Numeric(v) => v.map_or(Val::Null, |n| Val::Str(n.to_string())),
            ColumnData::Guid(v) => v.map_or(Val::Null, |g| Val::Str(g.to_string())),
            other => anyhow::bail!("unsupported SQL Server value {other:?}"),
        })
    }
}
