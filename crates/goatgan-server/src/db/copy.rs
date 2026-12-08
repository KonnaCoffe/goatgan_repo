//! `goatgan db copy`: every row from one database into an empty one, such
//! as from the SQLite file to a database server. Tables go in an order where
//! each row's foreign keys already exist, keyed pages at a time, and the row
//! counts are compared at the end. The negative cache, console sessions and
//! the lease are not copied: they only matter to a running server.

use anyhow::Context;

use super::sql::{q, Arg, Dialect, Kind, Row, Val};
use super::Db;

/// A table, and the key its rows are read in order of.
struct Table {
    name: &'static str,
    key: &'static [&'static str],
    /// Has an `id` column the database fills in.
    identity: bool,
}

const fn t(name: &'static str, key: &'static [&'static str], identity: bool) -> Table {
    Table {
        name,
        key,
        identity,
    }
}

const TABLES: &[Table] = &[
    t("repositories", &["id"], true),
    t("blobs", &["storage", "sha256"], false),
    t("assets", &["id"], true),
    t("users", &["id"], true),
    t("api_tokens", &["id"], true),
    t("repo_permissions", &["user_id", "repo_id"], false),
    t("audit_log", &["id"], true),
    t("password_resets", &["token_hash"], false),
    t(
        "cargo_crate_owners",
        &["repo_id", "crate", "user_id"],
        false,
    ),
    t("cargo_crates", &["repo_id", "crate"], false),
    t("oci_referrers", &["asset_id"], false),
    t("projects", &["id"], true),
    t("project_versions", &["id"], true),
    t("project_assets", &["asset_id"], false),
    t("project_index_state", &["repo_id"], false),
    t("server_settings", &[r#""key""#], false),
];

const PAGE: i64 = 500;

/// The type a NULL in column `col` has, for databases that want one:
/// nullable integer columns are times (`…_at`) and references (`…_id`).
fn null_kind(col: &str) -> Kind {
    if col.ends_with("_at") || col.ends_with("_id") {
        Kind::Int
    } else {
        Kind::Text
    }
}

fn arg(col: &str, v: &Val) -> Arg {
    match v {
        Val::Null => Arg::Null(null_kind(col)),
        Val::I64(n) => Arg::I64(*n),
        Val::F64(f) => Arg::F64(*f),
        Val::Str(s) => Arg::Str(s.clone()),
        Val::Bytes(b) => Arg::Bytes(b.clone()),
    }
}

fn quoted(col: &str) -> String {
    match col {
        "key" | "until" => format!("\"{col}\""),
        c => c.to_string(),
    }
}

/// `(k1, k2) > (?, ?)` spelled out for databases without row comparison.
fn after(key: &[&str]) -> String {
    let mut ors = Vec::new();
    for i in 0..key.len() {
        let mut ands: Vec<String> = key[..i].iter().map(|k| format!("{k}=?")).collect();
        ands.push(format!("{}>?", key[i]));
        ors.push(format!("({})", ands.join(" AND ")));
    }
    ors.join(" OR ")
}

/// Copies every row of `from` into `to`, which must have no repositories,
/// users or audit entries yet. Returns the rows copied per table.
pub async fn copy(from: &Db, to: &Db) -> anyhow::Result<Vec<(&'static str, i64)>> {
    for table in ["repositories", "users", "audit_log", "blobs"] {
        let (n,): (i64,) = q(format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&to.pool)
            .await?;
        anyhow::ensure!(
            n == 0,
            "the target database is not empty ({table} has {n} rows)"
        );
    }
    let d = to.dialect();
    let mut tx = to.pool.begin(true).await?;
    if d == Dialect::MySql || d == Dialect::MariaDb {
        // Rows of one table can refer to each other in any order.
        q("SET FOREIGN_KEY_CHECKS=0").execute(&mut tx).await?;
    }
    let mut out = Vec::new();
    for table in TABLES {
        if d == Dialect::SqlServer && table.identity {
            q(format!("SET IDENTITY_INSERT {} ON", table.name))
                .execute(&mut tx)
                .await?;
        }
        let order = table.key.join(", ");
        let mut last: Option<Row> = None;
        let mut n = 0i64;
        loop {
            let mut query = format!("SELECT * FROM {}", table.name);
            let mut args = Vec::new();
            if let Some(r) = &last {
                query.push_str(&format!(" WHERE {}", after(table.key)));
                for i in 0..table.key.len() {
                    for k in &table.key[..=i] {
                        let col = k.trim_matches('"');
                        let pos = r
                            .columns()
                            .iter()
                            .position(|c| c.eq_ignore_ascii_case(col))
                            .context("key column")?;
                        args.push(arg(col, &r.values()[pos]));
                    }
                }
            }
            query.push_str(&format!(" ORDER BY {order}"));
            let rows: Vec<Row> = q(query)
                .bind_all(args)
                .limit(PAGE)
                .fetch_all(&from.pool)
                .await
                .with_context(|| format!("reading {}", table.name))?;
            for r in &rows {
                // MySQL's e-mail key is computed from `email`.
                let (cols, vals): (Vec<String>, Vec<&Val>) = r
                    .columns()
                    .iter()
                    .map(|c| c.to_ascii_lowercase())
                    .zip(r.values())
                    .filter(|(c, _)| c != "email_key")
                    .unzip();
                let names: Vec<String> = cols.iter().map(|c| quoted(c)).collect();
                q(format!(
                    "INSERT INTO {}({}) VALUES {}",
                    table.name,
                    names.join(", "),
                    Dialect::in_list(cols.len())
                ))
                .bind_all(cols.iter().zip(vals).map(|(c, v)| arg(c, v)))
                .execute(&mut tx)
                .await
                .with_context(|| format!("writing {}", table.name))?;
            }
            n += rows.len() as i64;
            if (rows.len() as i64) < PAGE {
                break;
            }
            last = rows.into_iter().last();
        }
        if table.identity {
            match d {
                Dialect::SqlServer => {
                    q(format!("SET IDENTITY_INSERT {} OFF", table.name))
                        .execute(&mut tx)
                        .await?;
                }
                // New rows continue after the copied ids.
                Dialect::Postgres if n > 0 => {
                    q(format!(
                        "SELECT setval(pg_get_serial_sequence('{t}', 'id'), (SELECT MAX(id) FROM {t}))",
                        t = table.name
                    ))
                    .fetch_all::<Row, _>(&mut tx)
                    .await?;
                }
                _ => {}
            }
        }
        out.push((table.name, n));
    }
    if d == Dialect::MySql || d == Dialect::MariaDb {
        q("SET FOREIGN_KEY_CHECKS=1").execute(&mut tx).await?;
    }
    tx.commit().await?;
    for (table, n) in &out {
        let (m,): (i64,) = q(format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&to.pool)
            .await?;
        anyhow::ensure!(m == *n, "{table}: copied {n} rows, the target has {m}");
    }
    Ok(out)
}
