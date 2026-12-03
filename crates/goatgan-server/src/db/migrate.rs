//! The schema (`migrations/`), applied when the database opens. sqlx records a
//! checksum of each file's bytes; `.gitattributes` keeps them LF in every
//! checkout so every build has the same checksums.

use sqlx::SqlitePool;

pub(super) async fn run(pool: &SqlitePool) -> anyhow::Result<()> {
    sqlx::migrate!("./migrations").run(pool).await?;
    Ok(())
}
