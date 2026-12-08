//! The same metadata work on every database. Without
//! `GOATGAN_TEST_DATABASES` only SQLite runs; with it (comma-separated
//! `postgres://`, `mysql://`, `mariadb://`, `sqlserver://` URLs of a user that
//! may create databases) each server gets a new database per run:
//! migrations, the schema compared with SQLite's, files through the service,
//! accounts and tokens, projects and search, the lease, and `db copy` from a
//! filled SQLite database.

use std::path::Path;

use futures::stream;
use goatgan_formats::project::{Indexed, ProjectInfo};
use goatgan_server::config::Config;
use goatgan_server::db::backend::{self, Pool};
use goatgan_server::db::sql::{q, Dialect};
use goatgan_server::db::{AuditFilter, Db};
use goatgan_server::ops;
use goatgan_server::service::{Body, Service};
use serde_json::json;
use tokio::io::AsyncReadExt;

fn urls() -> Vec<String> {
    std::env::var("GOATGAN_TEST_DATABASES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(String::from)
        .collect()
}

/// A new, empty database on the server of `url`; returns its URL.
async fn fresh_database(url: &str) -> (Pool, String, String) {
    let admin = backend::connect(url, None, 2).await.unwrap();
    let mut nonce = [0u8; 4];
    getrandom::fill(&mut nonce).unwrap();
    let name = format!("goatgan_t{}", hex::encode(nonce));
    let create = match admin.dialect() {
        Dialect::MySql | Dialect::MariaDb => {
            format!("CREATE DATABASE {name} CHARACTER SET utf8mb4 COLLATE utf8mb4_bin")
        }
        _ => format!("CREATE DATABASE {name}"),
    };
    q(create).execute(&admin).await.unwrap();
    let mut u = reqwest::Url::parse(url).unwrap();
    u.set_path(&format!("/{name}"));
    (admin, name, u.to_string())
}

async fn drop_database(admin: &Pool, name: &str) {
    if admin.dialect() == Dialect::SqlServer {
        let _ = q(format!(
            "ALTER DATABASE {name} SET SINGLE_USER WITH ROLLBACK IMMEDIATE"
        ))
        .execute(admin)
        .await;
    }
    q(format!("DROP DATABASE {name}"))
        .execute(admin)
        .await
        .unwrap();
    admin.close().await;
}

fn config(dir: &Path, url: &str) -> Config {
    let yaml = format!(
        "data: {{ dir: '{}' }}\nnetwork: {{ mode: offline }}\ndatabase: {{ url: '{url}' }}\n",
        dir.display()
    );
    serde_yaml::from_str(&yaml).unwrap()
}

/// Tables and their columns, lower case and sorted, without the migration
/// table and MySQL's generated e-mail key.
async fn columns(db: &Db, pool: &Pool) -> Vec<(String, String)> {
    let sql = match db.dialect() {
        Dialect::Sqlite => {
            "SELECT m.name, p.name FROM sqlite_master m, pragma_table_info(m.name) p \
             WHERE m.type='table' AND m.name NOT LIKE 'sqlite_%'"
                .to_string()
        }
        Dialect::Postgres => "SELECT table_name, column_name FROM information_schema.columns \
             WHERE table_schema = current_schema()"
            .to_string(),
        Dialect::MySql | Dialect::MariaDb => {
            "SELECT table_name, column_name FROM information_schema.columns \
             WHERE table_schema = DATABASE()"
                .to_string()
        }
        Dialect::SqlServer => "SELECT table_name, column_name FROM information_schema.columns \
             WHERE table_schema = 'dbo'"
            .to_string(),
    };
    let mut v: Vec<(String, String)> = q(sql).fetch_all(pool).await.unwrap();
    v.retain(|(t, c)| t != "_sqlx_migrations" && c != "email_key");
    for (t, c) in &mut v {
        *t = t.to_ascii_lowercase();
        *c = c.to_ascii_lowercase();
    }
    v.sort();
    v
}

async fn put(svc: &Service, repo: &str, path: &str, body: &str) {
    let r = svc.repo(repo).unwrap();
    let s = stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(
        body.to_string(),
    ))]);
    svc.put(&r, path, s, "upload").await.unwrap();
}

async fn read(svc: &Service, repo: &str, path: &str) -> String {
    let r = svc.repo(repo).unwrap();
    let served = svc.get(&r, path).await.unwrap();
    let mut out = String::new();
    match served.body {
        Body::Blob(mut b) => {
            b.read_to_string(&mut out).await.unwrap();
        }
        Body::Bytes(b) => out = String::from_utf8(b.to_vec()).unwrap(),
    }
    out
}

/// Repositories, files, accounts and projects; used on every database.
async fn exercise(svc: &Service) {
    let db = &svc.db;
    let create = |v: serde_json::Value| async move {
        ops::repos::create(svc, "admin", serde_json::from_value(v).unwrap())
            .await
            .unwrap()
    };
    create(json!({ "name": "files", "format": "raw", "kind": "hosted" })).await;
    create(json!({ "name": "Other", "format": "raw", "kind": "hosted" })).await;
    create(json!({ "name": "all", "format": "raw", "kind": "group", "settings": { "group": { "members": ["files", "Other"] } } })).await;

    // Paths compare byte by byte: case, '%' and '_' are not special.
    put(svc, "files", "a/Foo.txt", "upper").await;
    put(svc, "files", "a/foo.txt", "lower").await;
    put(svc, "files", "a/50%_off.txt", "same").await;
    put(svc, "files", "a/b/c.txt", "same").await;
    put(svc, "Other", "x.txt", "same").await;
    assert_eq!(read(svc, "files", "a/Foo.txt").await, "upper");
    assert_eq!(read(svc, "files", "a/foo.txt").await, "lower");
    assert_eq!(read(svc, "all", "x.txt").await, "same");
    let files = db.repo_id_of("files").await;
    assert_eq!(db.count_assets(files, "a/").await.unwrap(), 4);
    assert_eq!(db.count_assets(files, "a/50%").await.unwrap(), 1);
    let listed: Vec<String> = db
        .list_assets(files, "a/")
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.path)
        .collect();
    assert_eq!(
        listed,
        ["a/50%_off.txt", "a/Foo.txt", "a/b/c.txt", "a/foo.txt"]
    );
    let tree: Vec<(String, i64)> = db
        .tree(files, "a/", 10)
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.name, e.files))
        .collect();
    assert_eq!(
        tree,
        [
            ("b/".to_string(), 1),
            ("50%_off.txt".to_string(), 1),
            ("Foo.txt".to_string(), 1),
            ("foo.txt".to_string(), 1)
        ]
    );
    // One blob for "same" in the default storage, shared three times.
    assert_eq!(db.blob_totals("default").await.unwrap().0, 3);
    assert!(db.blob_ref_mismatches("default").await.unwrap().is_empty());
    let stats = db.cache_stats(files).await.unwrap();
    assert_eq!((stats.assets, stats.bytes), (4, 18));

    // Replacing and deleting keep reference counts right.
    put(svc, "files", "a/foo.txt", "same").await;
    assert_eq!(db.blob_totals("default").await.unwrap().0, 2);
    let r = svc.repo("files").unwrap();
    svc.delete(&r, "a/b/c.txt").await.unwrap();
    assert!(db.blob_ref_mismatches("default").await.unwrap().is_empty());
    db.put_negative(files, "old", 1).await.unwrap();
    assert!(db.is_negative(files, "old", 0).await.unwrap());
    db.put_negative(files, "gone", i64::MAX / 2).await.unwrap();
    db.put_negative(files, "gone", i64::MAX / 2).await.unwrap();
    assert!(db.is_negative(files, "gone", 0).await.unwrap());
    assert!(
        !db.is_negative(files, "old", 0).await.unwrap(),
        "a new 404 drops the expired ones"
    );
    assert_eq!(db.clear_negative(files).await.unwrap(), 1);
    let (n, last) = db.expire_assets(files, "a/", 0, 2, 1).await.unwrap();
    assert_eq!(n, 2);
    assert!(last.is_some());

    // Accounts: e-mail addresses are unique without case.
    let admin = db.user_by_name("admin").await.unwrap().unwrap();
    let profile = |e: &str| goatgan_server::db::Profile {
        display_name: "A".into(),
        email: e.into(),
    };
    let alice = db
        .create_account("alice", "h", "reader", &profile("Alice@Example.org"))
        .await
        .unwrap()
        .unwrap();
    assert!(db
        .create_account("alice2", "h", "reader", &profile("alice@example.org"))
        .await
        .unwrap()
        .is_none());
    assert!(db
        .create_account("bob", "h", "reader", &profile(""))
        .await
        .unwrap()
        .is_some());
    assert!(db
        .create_account("carol", "h", "reader", &profile(""))
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        db.user_by_email("ALICE@example.org")
            .await
            .unwrap()
            .unwrap()
            .id,
        alice
    );
    assert!(!db.create_first_admin("x", "h", &profile("")).await.unwrap());
    let t = db
        .create_token(alice, "hash1", "ci", "read", None, Some("sealed"))
        .await
        .unwrap();
    db.create_token(alice, "hash2", "ci2", "read", Some(5), None)
        .await
        .unwrap();
    assert!(db.token(t).await.unwrap().unwrap().kept);
    assert_eq!(db.user_tokens(alice).await.unwrap().len(), 2);
    assert_eq!(
        db.token_owner("hash1").await.unwrap().unwrap().username,
        "alice"
    );
    db.set_permission(alice, files, "read").await.unwrap();
    db.set_permission(alice, files, "write").await.unwrap();
    assert_eq!(
        db.repo_permission(alice, files).await.unwrap().as_deref(),
        Some("write")
    );
    assert!(db
        .create_password_reset("r1", alice, "Alice@Example.org", i64::MAX / 2)
        .await
        .unwrap());
    assert!(db.password_reset_open("r1").await.unwrap());
    assert_eq!(
        db.use_password_reset("r1", "new").await.unwrap(),
        Some((alice, "alice".to_string()))
    );
    assert_eq!(db.use_password_reset("r1", "new").await.unwrap(), None);
    db.create_session("s1", alice, i64::MAX / 2).await.unwrap();
    assert_eq!(
        db.session_user("s1").await.unwrap().unwrap().username,
        "alice"
    );
    assert!(db.delete_session("s1").await.unwrap().is_some());
    assert_eq!(db.delete_user_tokens(alice).await.unwrap().len(), 2);
    db.add_crate_owners(files, "krate", &[alice, admin.id, alice])
        .await
        .unwrap();
    db.add_crate_owners(files, "krate", &[alice]).await.unwrap();
    assert_eq!(db.crate_owners(files, "krate").await.unwrap().len(), 2);
    db.set_crate_description(files, "krate", "one")
        .await
        .unwrap();
    db.set_crate_description(files, "krate", "two")
        .await
        .unwrap();
    assert_eq!(db.crate_descriptions(files).await.unwrap()["krate"], "two");
    db.set_server_setting("listen", Some("0.0.0.0:1"), "admin")
        .await
        .unwrap();
    db.set_server_setting("listen", Some("0.0.0.0:2"), "admin")
        .await
        .unwrap();
    assert_eq!(
        db.server_setting("listen").await.unwrap().as_deref(),
        Some("0.0.0.0:2")
    );

    // Audit filters: user, action prefixes, text in the target ignoring case.
    db.audit("alice", "repo.create", "Files/Thing")
        .await
        .unwrap();
    db.audit("bob", "user.delete", "carol").await.unwrap();
    let page = db
        .audit_page(
            10,
            None,
            &AuditFilter {
                actions: vec!["repo.".into()],
                target: Some("files/th".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(page.iter().any(|e| e.target == "Files/Thing"), "{page:?}");
    assert!(page.iter().all(|e| e.action.starts_with("repo.")));
    assert_eq!(db.recent_audit(1).await.unwrap()[0].action, "user.delete");

    // Projects: keys ignore case, versions come and go with their files.
    let ix = |v: &str| Indexed {
        key: "org.acme:Lib".into(),
        scope: "org.acme".into(),
        name: "Lib".into(),
        version: Some(v.into()),
        info: Some(ProjectInfo {
            description: format!("lib {v}"),
            ..Default::default()
        }),
    };
    put(svc, "files", "lib/1.0/lib.jar", "v1").await;
    put(svc, "files", "lib/2.0/lib.jar", "v2").await;
    assert!(db
        .index_asset(files, "lib/1.0/lib.jar", &ix("1.0"), None)
        .await
        .unwrap());
    let mut two = ix("2.0");
    two.key = "ORG.ACME:lib".into();
    assert!(db
        .index_asset(files, "lib/2.0/lib.jar", &two, None)
        .await
        .unwrap());
    let p = db
        .project_by_key(files, "org.acme:lib")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((p.versions, p.description.as_str()), (2, "lib 2.0"));
    let versions = db.project_versions(&[p.id]).await.unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0].size, 2);
    assert_eq!(db.project_files(p.id, Some("1.0")).await.unwrap().len(), 1);
    assert!(db.project_files(p.id, None).await.unwrap().is_empty());
    let (list, total) = db.list_projects(files, "LIB", 10, 0).await.unwrap();
    assert_eq!((list.len(), total), (1, 1));
    let e = goatgan_server::search::parse("name == lib version ~= 2.*")
        .unwrap()
        .unwrap();
    let (hits, total) = db.search_versions(&[files], Some(&e), 10, 0).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(hits[0].version, "2.0");
    svc.delete(&r, "lib/1.0/lib.jar").await.unwrap();
    assert_eq!(db.project_versions(&[p.id]).await.unwrap().len(), 1);
    assert_eq!(db.project_counts().await.unwrap()[&files], 1);

    // Deleting repositories releases their blobs.
    ops::repos::delete(svc, "admin", "all", false).await.unwrap();
    ops::repos::delete(svc, "admin", "Other", false).await.unwrap();
    assert!(db.blob_ref_mismatches("default").await.unwrap().is_empty());

    // Writes at the same time: one blob under many paths and one path written
    // many times keep their reference counts right.
    let puts = (0..24).map(|i| {
        let path = if i % 2 == 0 {
            "same/path.txt".to_string()
        } else {
            format!("many/{i}.txt")
        };
        async move { put(svc, "files", &path, "shared body").await }
    });
    futures::future::join_all(puts).await;
    assert_eq!(read(svc, "files", "same/path.txt").await, "shared body");
    assert!(db.blob_ref_mismatches("default").await.unwrap().is_empty());
}

trait RepoId {
    async fn repo_id_of(&self, name: &str) -> i64;
}

impl RepoId for Db {
    async fn repo_id_of(&self, name: &str) -> i64 {
        self.list_repos()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.name == name)
            .unwrap()
            .id
    }
}

async fn start(cfg: &Config) -> std::sync::Arc<Service> {
    let svc = goatgan_server::build(cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", "Admin-password-1")
        .await
        .unwrap();
    svc
}

#[tokio::test]
async fn sqlite_does_the_same_work() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:{}", dir.path().join("meta.db").display());
    let svc = start(&config(dir.path(), &url)).await;
    exercise(&svc).await;
    svc.db.close().await;
}

#[tokio::test]
async fn every_configured_database_does_the_same_work() {
    for url in urls() {
        let (admin, name, db_url) = fresh_database(&url).await;
        let dir = tempfile::tempdir().unwrap();

        // The schema matches SQLite's table for table, column for column.
        let lite = Db::open(&dir.path().join("schema.db")).await.unwrap();
        let svc = start(&config(dir.path(), &db_url)).await;
        let target = backend::connect(&db_url, None, 2).await.unwrap();
        let lite_pool = backend::open_sqlite(&dir.path().join("schema.db"))
            .await
            .unwrap();
        assert_eq!(
            columns(&svc.db, &target).await,
            columns(&lite, &lite_pool).await,
            "{url}"
        );
        lite.close().await;

        // A second server on the same database is refused.
        let other = tempfile::tempdir().unwrap();
        let err = goatgan_server::build(&config(other.path(), &db_url))
            .await
            .err()
            .expect("the lease is held");
        assert!(format!("{err:#}").contains("another server"), "{err:#}");

        exercise(&svc).await;
        svc.db.close().await;
        target.close().await;
        drop_database(&admin, &name).await;
    }
}

#[tokio::test]
async fn copy_moves_every_row_to_another_database() {
    for url in urls() {
        let dir = tempfile::tempdir().unwrap();
        let lite_url = format!("sqlite:{}", dir.path().join("goatgan.db").display());
        let svc = start(&config(dir.path(), &lite_url)).await;
        exercise(&svc).await;
        svc.db.close().await;

        let (admin, name, db_url) = fresh_database(&url).await;
        let from = Db::open(&dir.path().join("goatgan.db")).await.unwrap();
        let to = Db::connect(&db_url, None, 4).await.unwrap();
        let copied = goatgan_server::db::copy(&from, &to).await.unwrap();
        assert!(copied.iter().any(|(t, n)| *t == "assets" && *n > 0));
        // The copy goes on working: new rows get new ids.
        let (id, _) = to
            .create_repo("after", "raw", "hosted", "default", "{}")
            .await
            .unwrap();
        assert!(id > 1);
        assert_eq!(
            to.user_by_name("alice").await.unwrap().unwrap().username,
            "alice"
        );
        from.close().await;

        // And back out of the server into a new SQLite file.
        let back = Db::open(&dir.path().join("back.db")).await.unwrap();
        let returned = goatgan_server::db::copy(&to, &back).await.unwrap();
        let rows = |c: &[(&str, i64)], t: &str| c.iter().find(|(n, _)| *n == t).map(|(_, n)| *n);
        assert_eq!(rows(&returned, "assets"), rows(&copied, "assets"));
        assert_eq!(
            rows(&returned, "repositories"),
            rows(&copied, "repositories").map(|n| n + 1)
        );
        assert_eq!(
            back.user_by_name("alice").await.unwrap().unwrap().username,
            "alice"
        );
        back.close().await;
        to.close().await;
        drop_database(&admin, &name).await;
    }
}
