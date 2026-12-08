//! `storages`: a repository keeps its files in the storage it names,
//! deduplication and GC stay inside one storage, a group reads each member
//! from its own, and a repository whose storage is gone stops the start.

use std::path::Path;

use futures::stream;
use goatgan_server::config::Config;
use goatgan_server::ops;
use goatgan_server::service::{Body, GcOptions};
use serde_json::json;
use tokio::io::AsyncReadExt;

fn config(dir: &Path, archive: bool) -> Config {
    let archive = if archive {
        format!(
            "  archive: {{ path: '{}' }}\n",
            dir.join("archive").display()
        )
    } else {
        String::new()
    };
    let yaml = format!(
        "data: {{ dir: '{}' }}\nnetwork: {{ mode: offline }}\nstorages:\n  default: {{}}\n{archive}",
        dir.display()
    );
    serde_yaml::from_str(&yaml).unwrap()
}

fn files_in(dir: &Path) -> usize {
    walk(dir).len()
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "tmp") {
                continue;
            }
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

async fn put(svc: &goatgan_server::service::Service, repo: &str, path: &str, body: &str) {
    let r = svc.repo(repo).unwrap();
    let s = stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(
        body.to_string(),
    ))]);
    svc.put(&r, path, s, "upload").await.unwrap();
}

async fn read(svc: &goatgan_server::service::Service, repo: &str, path: &str) -> String {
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

#[tokio::test]
async fn repositories_keep_their_files_in_their_storage() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path(), true);
    let svc = goatgan_server::build(&cfg).await.unwrap();
    let create = |v: serde_json::Value| {
        let svc = svc.clone();
        async move { ops::repos::create(&svc, "admin", serde_json::from_value(v).unwrap()).await }
    };
    create(json!({ "name": "a", "format": "raw", "kind": "hosted" }))
        .await
        .unwrap();
    create(json!({ "name": "b", "format": "raw", "kind": "hosted", "storage": "archive" }))
        .await
        .unwrap();
    create(json!({ "name": "both", "format": "raw", "kind": "group", "settings": { "group": { "members": ["a", "b"] } } }))
        .await
        .unwrap();
    let e = create(json!({ "name": "c", "format": "raw", "kind": "hosted", "storage": "nope" }))
        .await
        .err()
        .unwrap();
    assert!(e.message.contains("no storage \"nope\""), "{}", e.message);
    let e = create(json!({ "name": "g", "format": "raw", "kind": "group", "storage": "archive", "settings": { "group": { "members": ["a"] } } }))
        .await
        .err()
        .unwrap();
    assert!(e.message.contains("takes no storage"), "{}", e.message);

    // The same bytes in both: one copy per storage, one row each.
    put(&svc, "a", "x.txt", "same").await;
    put(&svc, "b", "x.txt", "same").await;
    put(&svc, "b", "only-b.txt", "archived").await;
    assert_eq!(files_in(&dir.path().join("blobs")), 1);
    assert_eq!(files_in(&dir.path().join("archive")), 2);
    assert_eq!(svc.db.blob_totals("default").await.unwrap().0, 1);
    assert_eq!(svc.db.blob_totals("archive").await.unwrap().0, 2);

    // A group reads each member from its storage.
    assert_eq!(read(&svc, "both", "only-b.txt").await, "archived");
    assert_eq!(read(&svc, "both", "x.txt").await, "same");

    // Deleting b drops its content from archive only.
    ops::repos::delete(&svc, "admin", "both", false).await.unwrap();
    ops::repos::delete(&svc, "admin", "b", false).await.unwrap();
    assert_eq!(files_in(&dir.path().join("archive")), 0);
    assert_eq!(files_in(&dir.path().join("blobs")), 1);
    assert_eq!(read(&svc, "a", "x.txt").await, "same");

    // GC looks at every storage: a stray file in archive goes, a's stays.
    let stray = svc
        .stores
        .get("archive")
        .put_bytes(b"left behind")
        .await
        .unwrap();
    let rep = svc
        .gc(
            &GcOptions {
                dry_run: false,
                min_age: std::time::Duration::ZERO,
                spool_max_age: std::time::Duration::from_secs(3600),
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(rep.stray, 1, "{rep:?}");
    assert_eq!(rep.missing, 0, "{rep:?}");
    assert!(!svc.stores.get("archive").exists(&stray).await.unwrap());
    assert_eq!(files_in(&dir.path().join("blobs")), 1);
    let rep = svc.verify_blobs(None).await.unwrap();
    assert_eq!((rep.scanned, rep.corrupt, rep.missing), (1, 0, 0));

    // A repository's storage must stay configured.
    create(json!({ "name": "kept", "format": "raw", "kind": "hosted", "storage": "archive" }))
        .await
        .unwrap();
    svc.db.close().await;
    let err = goatgan_server::build(&config(dir.path(), false))
        .await
        .err()
        .expect("a missing storage stops the start");
    assert!(
        format!("{err:#}").contains("repository kept uses storage \"archive\""),
        "{err:#}"
    );
}

#[tokio::test]
async fn storages_need_default_and_their_own_place() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "data: {{ dir: '{}' }}\nstorages:\n  other: {{}}\n",
        dir.path().display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let err = goatgan_server::build(&cfg).await.err().unwrap();
    assert!(
        format!("{err:#}").contains("\"default\" is required"),
        "{err:#}"
    );

    let yaml = format!(
        "data: {{ dir: '{d}' }}\nstorages:\n  default: {{}}\n  twin: {{ path: '{d}/blobs' }}\n",
        d = dir.path().display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let err = goatgan_server::build(&cfg).await.err().unwrap();
    assert!(
        format!("{err:#}").contains("point at the same place"),
        "{err:#}"
    );
}
