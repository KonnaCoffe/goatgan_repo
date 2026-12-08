//! One way to run SQL on every supported database (docs/architecture.md 7.3).
//!
//! Queries are written once with `?` placeholders; [`Dialect`] turns them into
//! `$1` (PostgreSQL) or `@P1` (SQL Server), quotes identifiers written in
//! double quotes, and builds the statements that differ (upserts, paging,
//! inserted ids). Rows come back as [`Row`]s of plain values, read into
//! types through [`FromRow`].

use std::sync::Arc;

use anyhow::Context;

/// The SQL spoken by the database at the other end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Sqlite,
    Postgres,
    MySql,
    MariaDb,
    SqlServer,
}

impl Dialect {
    pub fn name(self) -> &'static str {
        match self {
            Dialect::Sqlite => "sqlite",
            Dialect::Postgres => "postgres",
            Dialect::MySql => "mysql",
            Dialect::MariaDb => "mariadb",
            Dialect::SqlServer => "sqlserver",
        }
    }

    /// The folder of this database's migrations under `migrations/`; SQLite's
    /// are at the top.
    pub fn migrations_folder(self) -> &'static str {
        match self {
            Dialect::Sqlite => "",
            Dialect::Postgres => "postgres",
            Dialect::MySql | Dialect::MariaDb => "mysql",
            Dialect::SqlServer => "sqlserver",
        }
    }

    fn mysql_like(self) -> bool {
        matches!(self, Dialect::MySql | Dialect::MariaDb)
    }

    /// `sql` with this dialect's placeholders and identifier quotes. Text in
    /// single quotes is left alone.
    pub fn render(self, sql: &str) -> String {
        let mut out = String::with_capacity(sql.len() + 16);
        let mut n = 0;
        let mut in_str = false;
        for c in sql.chars() {
            match c {
                '\'' => {
                    in_str = !in_str;
                    out.push(c);
                }
                '?' if !in_str => {
                    n += 1;
                    match self {
                        Dialect::Postgres => {
                            out.push('$');
                            out.push_str(&n.to_string());
                        }
                        Dialect::SqlServer => {
                            out.push_str("@P");
                            out.push_str(&n.to_string());
                        }
                        _ => out.push('?'),
                    }
                }
                '"' if !in_str && self.mysql_like() => out.push('`'),
                c => out.push(c),
            }
        }
        out
    }

    /// Inserts a row, or changes the existing one with the same `key`.
    /// `cols` pairs each column with its value expression (usually `?`);
    /// `set` pairs columns with what they become on a conflict: `None` takes
    /// the new value, `Some(expr)` an expression over the old row in which
    /// `{old}` names the existing row (`{old}ref_count+1`).
    pub fn upsert(
        self,
        table: &str,
        cols: &[(&str, &str)],
        key: &[&str],
        set: &[(&str, Option<&str>)],
    ) -> String {
        let names: Vec<&str> = cols.iter().map(|c| c.0).collect();
        let values: Vec<&str> = cols.iter().map(|c| c.1).collect();
        let insert = format!(
            "INSERT INTO {table}({}) VALUES ({})",
            names.join(", "),
            values.join(", ")
        );
        match self {
            Dialect::Sqlite | Dialect::Postgres => {
                let sets: Vec<String> = set
                    .iter()
                    .map(|(c, e)| match e {
                        None => format!("{c}=excluded.{c}"),
                        Some(e) => format!("{c}={}", e.replace("{old}", &format!("{table}."))),
                    })
                    .collect();
                format!(
                    "{insert} ON CONFLICT({}) DO UPDATE SET {}",
                    key.join(", "),
                    sets.join(", ")
                )
            }
            Dialect::MySql => {
                let sets: Vec<String> = set
                    .iter()
                    .map(|(c, e)| match e {
                        None => format!("{c}=new.{c}"),
                        Some(e) => format!("{c}={}", e.replace("{old}", &format!("{table}."))),
                    })
                    .collect();
                format!(
                    "{insert} AS new ON DUPLICATE KEY UPDATE {}",
                    sets.join(", ")
                )
            }
            Dialect::MariaDb => {
                let sets: Vec<String> = set
                    .iter()
                    .map(|(c, e)| match e {
                        None => format!("{c}=VALUES({c})"),
                        Some(e) => format!("{c}={}", e.replace("{old}", &format!("{table}."))),
                    })
                    .collect();
                format!("{insert} ON DUPLICATE KEY UPDATE {}", sets.join(", "))
            }
            Dialect::SqlServer => {
                let sets: Vec<String> = set
                    .iter()
                    .map(|(c, e)| match e {
                        None => format!("t.{c}=s.{c}"),
                        Some(e) => format!("t.{c}={}", e.replace("{old}", "t.")),
                    })
                    .collect();
                merge(table, cols, key, Some(&sets))
            }
        }
    }

    /// Inserts a row unless one with the same `key` exists.
    pub fn insert_ignore(self, table: &str, cols: &[(&str, &str)], key: &[&str]) -> String {
        let names: Vec<&str> = cols.iter().map(|c| c.0).collect();
        let values: Vec<&str> = cols.iter().map(|c| c.1).collect();
        let insert = format!(
            "INSERT INTO {table}({}) VALUES ({})",
            names.join(", "),
            values.join(", ")
        );
        match self {
            Dialect::Sqlite | Dialect::Postgres => {
                format!("{insert} ON CONFLICT({}) DO NOTHING", key.join(", "))
            }
            // Not INSERT IGNORE: it would turn other errors into warnings too.
            Dialect::MySql | Dialect::MariaDb => {
                format!("{insert} ON DUPLICATE KEY UPDATE {k}={k}", k = key[0])
            }
            Dialect::SqlServer => merge(table, cols, key, None),
        }
    }

    /// `FROM DUAL` where a `SELECT` with a `WHERE` but no table needs it.
    pub fn no_table(self) -> &'static str {
        if self.mysql_like() {
            " FROM DUAL"
        } else {
            ""
        }
    }

    /// `expr` as a 64-bit integer (sums are decimals in some databases).
    pub fn int(self, expr: &str) -> String {
        match self {
            Dialect::Sqlite => expr.to_string(),
            Dialect::MySql | Dialect::MariaDb => format!("CAST({expr} AS SIGNED)"),
            Dialect::Postgres | Dialect::SqlServer => format!("CAST({expr} AS BIGINT)"),
        }
    }

    /// The text of `expr` from character `from` (1-based, a placeholder or number) on.
    pub fn substr_from(self, expr: &str, from: &str) -> String {
        match self {
            Dialect::SqlServer => format!("SUBSTRING({expr}, {from}, 4000)"),
            Dialect::Postgres => format!("SUBSTR({expr}, CAST({from} AS INTEGER))"),
            _ => format!("SUBSTR({expr}, {from})"),
        }
    }

    /// The first `len` characters of `expr`.
    pub fn left(self, expr: &str, len: &str) -> String {
        match self {
            Dialect::Sqlite => format!("SUBSTR({expr}, 1, {len})"),
            Dialect::Postgres => format!("LEFT({expr}, CAST({len} AS INTEGER))"),
            _ => format!("LEFT({expr}, {len})"),
        }
    }

    /// `col = ?`, ignoring case, for any text column.
    pub fn ci_eq(self, col: &str) -> String {
        match self {
            Dialect::Sqlite => format!("{col} = ? COLLATE NOCASE"),
            _ => format!("LOWER({col}) = LOWER(?)"),
        }
    }

    /// `col = ?` ignoring case, for the key columns the schema declares
    /// case-insensitive (`projects.project_key`, `users.email`), so the
    /// index serves it: their indexes are `NOCASE` in SQLite, `_ci` in MySQL
    /// and `_CI_` in SQL Server, and on `LOWER()` in PostgreSQL.
    pub fn ci_key_eq(self, col: &str) -> String {
        match self {
            Dialect::Sqlite => format!("{col} = ? COLLATE NOCASE"),
            Dialect::Postgres => format!("LOWER({col}) = LOWER(?)"),
            _ => format!("{col} = ?"),
        }
    }

    /// `col LIKE ?` ignoring case, with `!` as the escape character
    /// ([`like_escape`]). Key columns compare bytes in MySQL and SQL Server,
    /// so both sides go to lower case there.
    pub fn ilike(self, col: &str) -> String {
        match self {
            Dialect::Sqlite => format!("{col} LIKE ? ESCAPE '!'"),
            Dialect::Postgres => format!("{col} ILIKE ? ESCAPE '!'"),
            _ => format!("LOWER({col}) LIKE LOWER(?) ESCAPE '!'"),
        }
    }

    /// `table` in a `SELECT` whose rows the transaction goes on to change:
    /// SQL Server takes the update lock with a table hint.
    pub fn locked(self, table: &str) -> String {
        match self {
            Dialect::SqlServer => format!("{table} WITH (UPDLOCK, HOLDLOCK)"),
            _ => table.to_string(),
        }
    }

    /// What ends such a `SELECT` in PostgreSQL and MySQL. SQLite needs
    /// nothing: its write transaction holds the whole database.
    pub fn for_update(self) -> &'static str {
        match self {
            Dialect::Postgres | Dialect::MySql | Dialect::MariaDb => " FOR UPDATE",
            _ => "",
        }
    }

    /// `n` placeholders for an `IN` list: `(?, ?, ?)`.
    pub fn in_list(n: usize) -> String {
        let mut s = String::from("(");
        for i in 0..n {
            if i > 0 {
                s.push_str(", ");
            }
            s.push('?');
        }
        s.push(')');
        s
    }

    /// The last character of `expr`.
    pub fn last_char(self, expr: &str) -> String {
        match self {
            Dialect::Sqlite => format!("SUBSTR({expr}, -1)"),
            _ => format!("RIGHT({expr}, 1)"),
        }
    }

    /// Where `needle` (a quoted literal) first occurs in `expr`, 1-based; 0 if not.
    pub fn position(self, expr: &str, needle: &str) -> String {
        match self {
            Dialect::Sqlite | Dialect::MySql | Dialect::MariaDb => {
                format!("INSTR({expr}, {needle})")
            }
            Dialect::Postgres => format!("STRPOS({expr}, {needle})"),
            Dialect::SqlServer => format!("CHARINDEX({needle}, {expr})"),
        }
    }
}

/// SQL Server's upsert: `MERGE` holding the key range until the end.
fn merge(table: &str, cols: &[(&str, &str)], key: &[&str], sets: Option<&[String]>) -> String {
    let source: Vec<String> = cols.iter().map(|(c, v)| format!("{v} AS {c}")).collect();
    let on: Vec<String> = key.iter().map(|k| format!("t.{k}=s.{k}")).collect();
    let names: Vec<&str> = cols.iter().map(|c| c.0).collect();
    let values: Vec<String> = names.iter().map(|c| format!("s.{c}")).collect();
    let matched = match sets {
        Some(s) if !s.is_empty() => format!(" WHEN MATCHED THEN UPDATE SET {}", s.join(", ")),
        _ => String::new(),
    };
    format!(
        "MERGE INTO {table} WITH (HOLDLOCK) AS t USING (SELECT {}) AS s ON {}{matched} \
         WHEN NOT MATCHED THEN INSERT ({}) VALUES ({});",
        source.join(", "),
        on.join(" AND "),
        names.join(", "),
        values.join(", ")
    )
}

/// The type of a NULL argument; PostgreSQL wants one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Int,
    Real,
    Text,
    Bytes,
}

/// A query argument.
#[derive(Debug, Clone, PartialEq)]
pub enum Arg {
    Null(Kind),
    I64(i64),
    F64(f64),
    Str(String),
    Bytes(Vec<u8>),
}

pub trait IntoArg {
    fn into_arg(self) -> Arg;
    /// The NULL of this type, for `Option<Self>`.
    fn null() -> Arg
    where
        Self: Sized;
}

macro_rules! int_arg {
    ($($t:ty),*) => {$(
        impl IntoArg for $t {
            fn into_arg(self) -> Arg { Arg::I64(self as i64) }
            fn null() -> Arg { Arg::Null(Kind::Int) }
        }
    )*};
}
int_arg!(i64, i32, i16, u32, u16, u8, usize, u64);

impl IntoArg for &i64 {
    fn into_arg(self) -> Arg {
        Arg::I64(*self)
    }
    fn null() -> Arg {
        Arg::Null(Kind::Int)
    }
}

impl IntoArg for bool {
    fn into_arg(self) -> Arg {
        Arg::I64(i64::from(self))
    }
    fn null() -> Arg {
        Arg::Null(Kind::Int)
    }
}

impl IntoArg for f64 {
    fn into_arg(self) -> Arg {
        Arg::F64(self)
    }
    fn null() -> Arg {
        Arg::Null(Kind::Real)
    }
}

impl IntoArg for String {
    fn into_arg(self) -> Arg {
        Arg::Str(self)
    }
    fn null() -> Arg {
        Arg::Null(Kind::Text)
    }
}

impl IntoArg for &String {
    fn into_arg(self) -> Arg {
        Arg::Str(self.clone())
    }
    fn null() -> Arg {
        Arg::Null(Kind::Text)
    }
}

impl IntoArg for &str {
    fn into_arg(self) -> Arg {
        Arg::Str(self.to_string())
    }
    fn null() -> Arg {
        Arg::Null(Kind::Text)
    }
}

impl IntoArg for &&str {
    fn into_arg(self) -> Arg {
        Arg::Str(self.to_string())
    }
    fn null() -> Arg {
        Arg::Null(Kind::Text)
    }
}

impl IntoArg for Vec<u8> {
    fn into_arg(self) -> Arg {
        Arg::Bytes(self)
    }
    fn null() -> Arg {
        Arg::Null(Kind::Bytes)
    }
}

impl IntoArg for &[u8] {
    fn into_arg(self) -> Arg {
        Arg::Bytes(self.to_vec())
    }
    fn null() -> Arg {
        Arg::Null(Kind::Bytes)
    }
}

impl IntoArg for Arg {
    fn into_arg(self) -> Arg {
        self
    }
    fn null() -> Arg {
        Arg::Null(Kind::Text)
    }
}

impl<T: IntoArg> IntoArg for Option<T> {
    fn into_arg(self) -> Arg {
        match self {
            Some(v) => v.into_arg(),
            None => T::null(),
        }
    }
    fn null() -> Arg {
        T::null()
    }
}

impl<T: IntoArg + Clone> IntoArg for &Option<T> {
    fn into_arg(self) -> Arg {
        self.clone().into_arg()
    }
    fn null() -> Arg {
        T::null()
    }
}

/// A value read from a row.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    I64(i64),
    F64(f64),
    Str(String),
    Bytes(Vec<u8>),
}

pub trait FromVal: Sized {
    fn from_val(v: Val) -> anyhow::Result<Self>;
}

impl FromVal for i64 {
    fn from_val(v: Val) -> anyhow::Result<Self> {
        match v {
            Val::I64(n) => Ok(n),
            Val::F64(f) if f.fract() == 0.0 => Ok(f as i64),
            Val::Str(s) => s.parse().with_context(|| format!("not an integer: {s:?}")),
            other => anyhow::bail!("expected an integer, got {other:?}"),
        }
    }
}

impl FromVal for i32 {
    fn from_val(v: Val) -> anyhow::Result<Self> {
        Ok(i64::from_val(v)?.try_into()?)
    }
}

impl FromVal for u64 {
    fn from_val(v: Val) -> anyhow::Result<Self> {
        Ok(i64::from_val(v)?.try_into()?)
    }
}

impl FromVal for bool {
    fn from_val(v: Val) -> anyhow::Result<Self> {
        Ok(i64::from_val(v)? != 0)
    }
}

impl FromVal for f64 {
    fn from_val(v: Val) -> anyhow::Result<Self> {
        match v {
            Val::F64(f) => Ok(f),
            Val::I64(n) => Ok(n as f64),
            other => anyhow::bail!("expected a number, got {other:?}"),
        }
    }
}

impl FromVal for String {
    fn from_val(v: Val) -> anyhow::Result<Self> {
        match v {
            Val::Str(s) => Ok(s),
            Val::Bytes(b) => Ok(String::from_utf8(b)?),
            Val::I64(n) => Ok(n.to_string()),
            other => anyhow::bail!("expected text, got {other:?}"),
        }
    }
}

impl FromVal for Vec<u8> {
    fn from_val(v: Val) -> anyhow::Result<Self> {
        match v {
            Val::Bytes(b) => Ok(b),
            Val::Str(s) => Ok(s.into_bytes()),
            other => anyhow::bail!("expected bytes, got {other:?}"),
        }
    }
}

impl<T: FromVal> FromVal for Option<T> {
    fn from_val(v: Val) -> anyhow::Result<Self> {
        match v {
            Val::Null => Ok(None),
            v => T::from_val(v).map(Some),
        }
    }
}

/// One result row: column names and values in order.
#[derive(Debug, Clone)]
pub struct Row {
    pub(crate) cols: Arc<[String]>,
    pub(crate) vals: Vec<Val>,
}

impl Row {
    /// The value of column `name` (any case: PostgreSQL folds names to lower case).
    pub fn get<T: FromVal>(&self, name: &str) -> anyhow::Result<T> {
        let i = self
            .cols
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
            .with_context(|| format!("no column {name} in the result"))?;
        T::from_val(self.vals[i].clone()).with_context(|| format!("column {name}"))
    }

    /// The value of column `i` (0-based).
    pub fn at<T: FromVal>(&self, i: usize) -> anyhow::Result<T> {
        let v = self
            .vals
            .get(i)
            .cloned()
            .with_context(|| format!("no column {i} in the result"))?;
        T::from_val(v).with_context(|| format!("column {i}"))
    }

    pub fn len(&self) -> usize {
        self.vals.len()
    }

    pub fn is_empty(&self) -> bool {
        self.vals.is_empty()
    }

    pub fn columns(&self) -> &[String] {
        &self.cols
    }

    pub fn values(&self) -> &[Val] {
        &self.vals
    }
}

/// A type built from a row.
pub trait FromRow: Sized {
    fn from_row(r: &Row) -> anyhow::Result<Self>;
}

impl FromRow for Row {
    fn from_row(r: &Row) -> anyhow::Result<Self> {
        Ok(r.clone())
    }
}

macro_rules! tuple_row {
    ($($t:ident $i:tt),*) => {
        impl<$($t: FromVal),*> FromRow for ($($t,)*) {
            fn from_row(r: &Row) -> anyhow::Result<Self> {
                Ok(($(r.at::<$t>($i)?,)*))
            }
        }
    };
}
tuple_row!(A 0);
tuple_row!(A 0, B 1);
tuple_row!(A 0, B 1, C 2);
tuple_row!(A 0, B 1, C 2, D 3);
tuple_row!(A 0, B 1, C 2, D 3, E 4);

/// `FromRow` for a struct whose fields are named like the columns.
macro_rules! from_row {
    ($t:ident { $($f:ident),* $(,)? }) => {
        impl $crate::db::sql::FromRow for $t {
            fn from_row(r: &$crate::db::sql::Row) -> anyhow::Result<Self> {
                Ok($t { $($f: r.get(stringify!($f))?,)* })
            }
        }
    };
}
pub(crate) use from_row;

/// A query: SQL with `?` placeholders, its arguments, and an optional
/// page (added at the end in the dialect's form).
#[derive(Debug, Clone)]
pub struct Q {
    pub(crate) sql: String,
    pub(crate) args: Vec<Arg>,
    limit: Option<(Arg, Option<Arg>)>,
}

/// Starts a query.
pub fn q(sql: impl Into<String>) -> Q {
    Q {
        sql: sql.into(),
        args: Vec::new(),
        limit: None,
    }
}

impl Q {
    pub fn bind(mut self, v: impl IntoArg) -> Self {
        self.args.push(v.into_arg());
        self
    }

    pub fn bind_all(mut self, vs: impl IntoIterator<Item = Arg>) -> Self {
        self.args.extend(vs);
        self
    }

    /// At most `n` rows. The SQL must end with its `ORDER BY`.
    pub fn limit(mut self, n: impl IntoArg) -> Self {
        self.limit = Some((n.into_arg(), None));
        self
    }

    /// At most `n` rows after skipping `skip`. The SQL must end with its `ORDER BY`.
    pub fn page(mut self, n: impl IntoArg, skip: impl IntoArg) -> Self {
        self.limit = Some((n.into_arg(), Some(skip.into_arg())));
        self
    }

    /// The SQL and arguments for `d`.
    pub fn finish(&self, d: Dialect) -> (String, Vec<Arg>) {
        let mut sql = self.sql.clone();
        let mut args = self.args.clone();
        if let Some((n, skip)) = &self.limit {
            match d {
                Dialect::SqlServer => {
                    sql.push_str(" OFFSET ? ROWS FETCH NEXT ? ROWS ONLY");
                    args.push(skip.clone().unwrap_or(Arg::I64(0)));
                    args.push(n.clone());
                }
                _ => {
                    sql.push_str(" LIMIT ?");
                    args.push(n.clone());
                    if let Some(s) = skip {
                        sql.push_str(" OFFSET ?");
                        args.push(s.clone());
                    }
                }
            }
        }
        (d.render(&sql), args)
    }

    pub async fn execute<E: super::backend::Exec>(self, ex: E) -> anyhow::Result<Done> {
        ex.execute(self).await
    }

    pub async fn fetch_all<T: FromRow, E: super::backend::Exec>(
        self,
        ex: E,
    ) -> anyhow::Result<Vec<T>> {
        let rows = ex.fetch(self).await?;
        rows.iter().map(T::from_row).collect()
    }

    pub async fn fetch_optional<T: FromRow, E: super::backend::Exec>(
        self,
        ex: E,
    ) -> anyhow::Result<Option<T>> {
        let rows = ex.fetch(self).await?;
        rows.first().map(T::from_row).transpose()
    }

    pub async fn fetch_one<T: FromRow, E: super::backend::Exec>(self, ex: E) -> anyhow::Result<T> {
        let sql = self.sql.clone();
        self.fetch_optional(ex)
            .await?
            .with_context(|| format!("no row from {sql}"))
    }

    /// Runs an `INSERT` and returns the new row's `id`.
    pub async fn insert_id<E: super::backend::Exec>(mut self, ex: E) -> anyhow::Result<i64> {
        match ex.dialect() {
            Dialect::Postgres => {
                self.sql.push_str(" RETURNING id");
                let (id,): (i64,) = self.fetch_one(ex).await?;
                Ok(id)
            }
            Dialect::SqlServer => {
                // OUTPUT goes before VALUES or the SELECT that gives the row.
                let at = ["VALUES", "SELECT"]
                    .iter()
                    .filter_map(|k| self.sql.find(k))
                    .min()
                    .context("insert_id needs VALUES or SELECT")?;
                self.sql.insert_str(at, "OUTPUT INSERTED.id ");
                let (id,): (i64,) = self.fetch_one(ex).await?;
                Ok(id)
            }
            _ => {
                let done = ex.execute(self).await?;
                done.last_id.context("no id from the insert")
            }
        }
    }

    /// Like [`Q::insert_id`], but `None` when the row violates a unique key.
    pub async fn insert_id_unless_taken<E: super::backend::Exec>(
        self,
        ex: E,
    ) -> anyhow::Result<Option<i64>> {
        match self.insert_id(ex).await {
            Ok(id) => Ok(Some(id)),
            Err(e) if is_unique_violation(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// What a statement changed.
#[derive(Debug, Clone, Copy, Default)]
pub struct Done {
    pub rows: u64,
    /// The id of an inserted row, where the driver reports it (SQLite, MySQL).
    pub last_id: Option<i64>,
}

impl Done {
    pub fn rows_affected(&self) -> u64 {
        self.rows
    }
}

/// A unique key or primary key turned the statement down.
pub fn is_unique_violation(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        if let Some(e) = c.downcast_ref::<sqlx::Error>() {
            return e
                .as_database_error()
                .is_some_and(|d| d.is_unique_violation());
        }
        if let Some(e) = c.downcast_ref::<tiberius::error::Error>() {
            // 2627: UNIQUE or PRIMARY KEY constraint, 2601: unique index.
            return matches!(e.code(), Some(2627 | 2601));
        }
        false
    })
}

/// The database undid the statement to break a deadlock (or, on PostgreSQL,
/// a serialization failure); running it again may succeed.
pub fn is_deadlock(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        if let Some(e) = c.downcast_ref::<sqlx::Error>() {
            // SQLSTATE 40001: MySQL's and MariaDB's deadlock (1213),
            // PostgreSQL's serialization failure; 40P01: PostgreSQL's deadlock.
            return e
                .as_database_error()
                .and_then(|d| d.code())
                .is_some_and(|c| c == "40001" || c == "40P01");
        }
        if let Some(e) = c.downcast_ref::<tiberius::error::Error>() {
            // 1205: chosen as the deadlock victim.
            return e.code() == Some(1205);
        }
        false
    })
}

/// Escapes `!`, `%` and `_` for a `LIKE … ESCAPE '!'` pattern. `!` rather
/// than `\`: MySQL reads `\` in string literals itself.
pub fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '!' | '%' | '_') {
            out.push('!');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_and_quotes() {
        let sql = r#"SELECT "key" FROM t WHERE a=? AND b='?' AND c=?"#;
        assert_eq!(Dialect::Sqlite.render(sql), sql);
        assert_eq!(
            Dialect::Postgres.render(sql),
            r#"SELECT "key" FROM t WHERE a=$1 AND b='?' AND c=$2"#
        );
        assert_eq!(
            Dialect::SqlServer.render(sql),
            r#"SELECT "key" FROM t WHERE a=@P1 AND b='?' AND c=@P2"#
        );
        assert_eq!(
            Dialect::MySql.render(sql),
            "SELECT `key` FROM t WHERE a=? AND b='?' AND c=?"
        );
    }

    #[test]
    fn paging() {
        let q = q("SELECT id FROM t ORDER BY id").page(10, 20);
        let (sql, args) = q.finish(Dialect::Sqlite);
        assert_eq!(sql, "SELECT id FROM t ORDER BY id LIMIT ? OFFSET ?");
        assert_eq!(args, vec![Arg::I64(10), Arg::I64(20)]);
        let (sql, args) = q.finish(Dialect::SqlServer);
        assert_eq!(
            sql,
            "SELECT id FROM t ORDER BY id OFFSET @P1 ROWS FETCH NEXT @P2 ROWS ONLY"
        );
        assert_eq!(args, vec![Arg::I64(20), Arg::I64(10)]);
    }

    #[test]
    fn upserts() {
        let cols = [("k", "?"), ("v", "?")];
        let set = [("v", None), ("n", Some("{old}n+1"))];
        assert_eq!(
            Dialect::Sqlite.upsert("t", &cols, &["k"], &set),
            "INSERT INTO t(k, v) VALUES (?, ?) ON CONFLICT(k) DO UPDATE SET v=excluded.v, n=t.n+1"
        );
        assert_eq!(
            Dialect::MySql.upsert("t", &cols, &["k"], &set),
            "INSERT INTO t(k, v) VALUES (?, ?) AS new ON DUPLICATE KEY UPDATE v=new.v, n=t.n+1"
        );
        assert_eq!(
            Dialect::MariaDb.upsert("t", &cols, &["k"], &set),
            "INSERT INTO t(k, v) VALUES (?, ?) ON DUPLICATE KEY UPDATE v=VALUES(v), n=t.n+1"
        );
        assert_eq!(
            Dialect::SqlServer.upsert("t", &cols, &["k"], &set),
            "MERGE INTO t WITH (HOLDLOCK) AS t USING (SELECT ? AS k, ? AS v) AS s ON t.k=s.k \
             WHEN MATCHED THEN UPDATE SET t.v=s.v, t.n=t.n+1 \
             WHEN NOT MATCHED THEN INSERT (k, v) VALUES (s.k, s.v);"
        );
    }

    #[test]
    fn like_patterns() {
        assert_eq!(like_escape("50%_a!b"), "50!%!_a!!b");
    }
}
