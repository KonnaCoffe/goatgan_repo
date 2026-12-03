//! The schema applies once: a database opens again as it is, and one whose
//! recorded migration differs from the build's is refused.

use goatgan_server::db::Db;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

#[tokio::test]
async fn a_database_opens_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("goatgan.db");
    let db = Db::open(&path).await.unwrap();
    assert_eq!(db.count_users().await.unwrap(), 0);
    db.close().await;
    let db = Db::open(&path).await.unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(db.count_users().await.unwrap(), 0);
    db.close().await;
}

#[tokio::test]
async fn a_changed_migration_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("goatgan.db");
    Db::open(&path).await.unwrap().close().await;

    let pool = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    sqlx::query("UPDATE _sqlx_migrations SET checksum=X'00' WHERE version=1")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let e = match Db::open(&path).await {
        Ok(_) => panic!("a database with another migration 0001 opened"),
        Err(e) => format!("{e:#}"),
    };
    assert!(e.contains("migration 1 "), "{e}");
}
