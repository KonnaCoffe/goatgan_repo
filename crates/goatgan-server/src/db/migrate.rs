//! The schema, applied when the database opens. Each database has its own
//! folder of numbered files (`migrations/` for SQLite, `migrations/postgres/`,
//! `migrations/mysql/` for MySQL and MariaDB, `migrations/sqlserver/`), and a
//! change adds the next file to every folder. sqlx records a checksum of each
//! file's bytes; `.gitattributes` keeps them LF in every checkout so every
//! build has the same checksums. SQL Server runs through the small runner
//! below, which keeps the same `_sqlx_migrations` table.

use anyhow::Context;
use sha2::{Digest, Sha384};

use super::backend::{Conns, Pool};
use super::sql::q;

pub(super) async fn run(pool: &Pool) -> anyhow::Result<()> {
    match pool.conns() {
        Conns::Sqlite(p) => sqlx::migrate!("./migrations").run(p).await?,
        Conns::Postgres(p) => sqlx::migrate!("./migrations/postgres").run(p).await?,
        Conns::MySql(p, _) => sqlx::migrate!("./migrations/mysql").run(p).await?,
        Conns::SqlServer(_) => sqlserver(pool).await?,
    }
    Ok(())
}

/// SQL Server's migrations: version, description and text. Batches are
/// separated by lines holding only `GO`.
const SQLSERVER: &[(i64, &str, &str)] = &[(
    1,
    "init",
    include_str!("../../migrations/sqlserver/0001_init.sql"),
)];

async fn sqlserver(pool: &Pool) -> anyhow::Result<()> {
    q(
        "IF OBJECT_ID('_sqlx_migrations') IS NULL CREATE TABLE _sqlx_migrations (
         version BIGINT PRIMARY KEY, description NVARCHAR(400) NOT NULL,
         installed_on BIGINT NOT NULL, success BIT NOT NULL,
         checksum VARBINARY(64) NOT NULL, execution_time BIGINT NOT NULL)",
    )
    .execute(pool)
    .await?;
    let applied: Vec<(i64, Vec<u8>)> = q("SELECT version, checksum FROM _sqlx_migrations")
        .fetch_all(pool)
        .await?;
    for (version, description, sql) in SQLSERVER {
        let checksum = Sha384::digest(sql.as_bytes()).to_vec();
        if let Some((_, old)) = applied.iter().find(|(v, _)| v == version) {
            anyhow::ensure!(
                *old == checksum,
                "migration {version} was previously applied but has been modified"
            );
            continue;
        }
        let started = std::time::Instant::now();
        let mut tx = pool.begin(true).await?;
        for batch in sql.split("\nGO\n").map(str::trim).filter(|b| !b.is_empty()) {
            q(batch)
                .execute(&mut tx)
                .await
                .with_context(|| format!("migration {version} ({description})"))?;
        }
        q("INSERT INTO _sqlx_migrations(version, description, installed_on, success, checksum, execution_time)
           VALUES (?,?,?,1,?,?)")
        .bind(*version)
        .bind(*description)
        .bind(super::now_unix())
        .bind(checksum)
        .bind(started.elapsed().as_nanos() as i64)
        .execute(&mut tx)
        .await?;
        tx.commit().await?;
    }
    Ok(())
}
