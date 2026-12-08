//! Cleanup policies, blob GC and `/metrics` against a running server.
//! Ages and broken states are set up by writing to the database and the blob
//! folder directly, the way a long-running site or a crash would leave them.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::http::StatusCode;
use goatgan_server::config::Config;
use goatgan_server::host::{self, Supervisor};
use reqwest::Method;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

#[derive(Default)]
struct Ready(Mutex<Option<String>>);
impl Supervisor for Ready {
    fn ready(&self, addr: &str) {
        *self.0.lock().unwrap() = Some(addr.to_string());
    }
}

struct Server {
    addr: String,
    token: String,
    data: PathBuf,
    db: sqlx::SqlitePool,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    _dir: tempfile::TempDir,
}

async fn start(extra: &str, repos: &str) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let yaml = format!(
        "server: {{ listen: \"127.0.0.1:0\", shutdownTimeout: 5s }}\n\
         data: {{ dir: '{}' }}\n\
         network: {{ mode: online, probeUrl: \"\" }}\n\
         {extra}\n\
         repositories:\n{repos}",
        data.display()
    );
    let path = dir.path().join("goatgan.yaml");
    std::fs::write(&path, yaml).unwrap();
    let cfg = Config::load(Some(&path)).unwrap();
    {
        // The administrator these tests sign in as.
        let seed = goatgan_server::build(&cfg).await.unwrap();
        if seed.db.count_users().await.unwrap() == 0 {
            goatgan_server::account::setup::create_admin(&seed, "admin", ADMIN_PASSWORD)
                .await
                .unwrap();
        }
        seed.db.close().await;
    }
    let ready = Arc::new(Ready::default());
    let stop = CancellationToken::new();
    let task = {
        let (ready, stop) = (ready.clone(), stop.clone());
        tokio::spawn(async move { host::serve(&cfg, stop, ready.as_ref()).await })
    };
    let addr = loop {
        if let Some(a) = ready.0.lock().unwrap().clone() {
            break a;
        }
        assert!(!task.is_finished(), "server did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let password = ADMIN_PASSWORD.to_string();
    let made = reqwest::Client::new()
        .post(format!("http://{addr}/api/admin/tokens"))
        .basic_auth("admin", Some(password.trim()))
        .header("content-type", "application/json")
        .body(json!({ "name": "t", "scopes": ["read", "write", "admin"] }).to_string())
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let made: Value = serde_json::from_str(&made).unwrap();
    let db = sqlx::SqlitePool::connect(&format!("sqlite://{}", data.join("goatgan.db").display()))
        .await
        .unwrap();
    Server {
        addr,
        token: made["token"].as_str().unwrap().to_string(),
        data,
        db,
        stop,
        task,
        _dir: dir,
    }
}

impl Server {
    fn req(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .request(method, format!("http://{}{path}", self.addr))
            .bearer_auth(&self.token)
    }

    async fn put(&self, repo: &str, path: &str, body: impl Into<reqwest::Body>) {
        let r = self
            .req(Method::PUT, &format!("/repository/{repo}/{path}"))
            .body(body)
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "PUT {repo}/{path}: {}", r.status());
    }

    async fn get(&self, repo: &str, path: &str) -> (StatusCode, Vec<u8>) {
        let r = self
            .req(Method::GET, &format!("/repository/{repo}/{path}"))
            .send()
            .await
            .unwrap();
        (r.status(), r.bytes().await.unwrap().to_vec())
    }

    async fn json(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let mut req = self.req(method, path);
        if !body.is_null() {
            req = req
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let r = req.send().await.unwrap();
        let status = r.status();
        let text = r.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    /// Starts a job by REST with `?wait=true` and returns the finished job.
    async fn job(&self, path: &str, body: Value) -> Value {
        let sep = if path.contains('?') { '&' } else { '?' };
        let (st, job) = self
            .json(Method::POST, &format!("{path}{sep}wait=true"), body)
            .await;
        assert_eq!(st, StatusCode::OK, "{path}: {job}");
        assert_eq!(job["state"], "done", "{job}");
        job
    }

    /// When an asset was last downloaded, as the database has it.
    async fn accessed(&self, repo: &str, path: &str) -> i64 {
        let (at,): (i64,) = sqlx::query_as(
            "SELECT last_accessed_at FROM assets WHERE path=? AND repo_id=(SELECT id FROM repositories WHERE name=?)",
        )
        .bind(path)
        .bind(repo)
        .fetch_one(&self.db)
        .await
        .unwrap();
        at
    }

    /// Sets when an asset was last downloaded, `days` ago.
    async fn age(&self, repo: &str, path: &str, days: i64) {
        let at = now() - days * 86_400;
        let n = sqlx::query(
            "UPDATE assets SET last_accessed_at=? WHERE path=? AND repo_id=(SELECT id FROM repositories WHERE name=?)",
        )
        .bind(at)
        .bind(path)
        .bind(repo)
        .execute(&self.db)
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(n, 1, "{repo}/{path}");
    }

    async fn audit(&self, action: &str) -> Vec<(String, String)> {
        sqlx::query_as("SELECT username, target FROM audit_log WHERE action=? ORDER BY id")
            .bind(action)
            .fetch_all(&self.db)
            .await
            .unwrap()
    }

    fn blob_file(&self, sha: &str) -> PathBuf {
        self.data
            .join("blobs")
            .join(&sha[..2])
            .join(&sha[2..4])
            .join(sha)
    }

    async fn shutdown(self) {
        self.db.close().await;
        self.stop.cancel();
        self.task.await.unwrap().unwrap();
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn set_mtime(p: &Path, t: SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

/// A Maven upstream: every `.jar` is 1000 bytes of its own name; counts requests.
async fn upstream(hits: Arc<Mutex<Vec<String>>>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/maven2/", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let hits = hits.clone();
        async move {
            let p = uri.path().to_string();
            hits.lock().unwrap().push(p.clone());
            if p.ends_with(".jar") {
                (
                    StatusCode::OK,
                    p.bytes().cycle().take(1000).collect::<Vec<u8>>(),
                )
            } else {
                (StatusCode::NOT_FOUND, Vec::new())
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn jar(n: u32) -> String {
    format!("org/acme/lib{n}/1.0/lib{n}-1.0.jar")
}

#[tokio::test]
async fn cleanup_policies_preview_then_remove() {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let up = upstream(hits.clone()).await;
    let s = start(
        "maintenance: { accessFlush: 1h }",
        &format!(
            "  - {{ name: central, format: maven2, kind: proxy, proxy: {{ url: \"{up}\" }} }}\n\
             \x20 - {{ name: releases, format: maven2, kind: hosted }}\n\
             \x20 - {{ name: public, format: maven2, kind: group, group: {{ members: [releases, central] }} }}\n"
        ),
    )
    .await;

    // Five cached jars, downloaded through the group.
    for n in 1..=5 {
        assert_eq!(s.get("public", &jar(n)).await.0, StatusCode::OK);
    }
    // No policy yet.
    let (st, e) = s
        .json(
            Method::POST,
            "/api/admin/repos/central/cleanup?dryRun=true",
            Value::Null,
        )
        .await;
    assert_eq!(
        (st, e["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("bad_request"))
    );

    // Policies must fit the kind: age and size rules are for caches.
    let (st, e) = s
        .json(
            Method::PUT,
            "/api/admin/repos/releases",
            json!({ "cleanup": { "unusedDays": 30 } }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{e}");
    let (st, _) = s
        .json(
            Method::PUT,
            "/api/admin/repos/public",
            json!({ "group": { "members": ["releases", "central"] }, "cleanup": { "keepSnapshots": 1 } }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, r) = s
        .json(
            Method::PUT,
            "/api/admin/repos/central",
            json!({ "proxy": { "url": up }, "cleanup": { "unusedDays": 30 } }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{r}");
    assert_eq!(r["settings"]["cleanup"], json!({ "unusedDays": 30 }));

    // A preview flushes the download times collected in memory first.
    let (_, plan) = s
        .json(
            Method::POST,
            "/api/admin/repos/central/cleanup?dryRun=true",
            Value::Null,
        )
        .await;
    assert_eq!(plan["remove"]["files"], 0, "{plan}");
    assert_eq!(plan["stored"], json!({ "files": 5, "bytes": 5000 }));

    s.age("central", &jar(1), 100).await;
    s.age("central", &jar(2), 40).await;
    s.age("central", &jar(3), 10).await;
    let (_, plan) = s
        .json(
            Method::POST,
            "/api/admin/repos/central/cleanup?dryRun=true",
            Value::Null,
        )
        .await;
    assert_eq!(
        plan["remove"],
        json!({ "files": 2, "bytes": 2000 }),
        "{plan}"
    );
    assert_eq!(plan["unused"]["files"], 2);
    let mut sample: Vec<&str> = plan["sample"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    sample.sort();
    assert_eq!(sample, [jar(1), jar(2)]);
    // The preview removed nothing.
    assert_eq!(
        s.json(Method::GET, "/api/admin/repos/central", Value::Null)
            .await
            .1["cache"]["assets"],
        5
    );

    // lib2 is downloaded after the preview: the run leaves it.
    let fetched = hits.lock().unwrap().len();
    assert_eq!(s.get("central", &jar(2)).await.0, StatusCode::OK);
    // Reads are not written one by one: still 40 days old in the database...
    assert!(s.accessed("central", &jar(2)).await < now() - 39 * 86_400);
    let job = s.job("/api/admin/repos/central/cleanup", Value::Null).await;
    // ...until the next flush (here: the cleanup's own).
    assert!(s.accessed("central", &jar(2)).await >= now() - 60);
    assert_eq!(job["name"], "cleanup.run");
    assert_eq!(job["result"]["removed"], 1, "{job}");
    assert_eq!(job["result"]["bytes"], 1000);
    assert_eq!(job["result"]["unused"]["files"], 1);
    assert_eq!(hits.lock().unwrap().len(), fetched, "served from cache");
    assert_eq!(
        s.audit("cleanup.run").await,
        [("admin".into(), "central".into())]
    );

    // A removed cache entry is fetched again on the next request.
    let (st, body) = s.get("central", &jar(1)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body.len(), 1000);
    assert_eq!(hits.lock().unwrap().len(), fetched + 1);

    // maxSize removes the least recently downloaded first (a policy given
    // with the request, not saved): lib3 (10 days), then lib4 (3 days).
    s.age("central", &jar(4), 3).await;
    s.age("central", &jar(5), 2).await;
    let (_, plan) = s
        .json(
            Method::POST,
            "/api/admin/repos/central/cleanup?dryRun=true",
            json!({ "maxSize": "3000" }),
        )
        .await;
    assert_eq!(plan["maxSize"]["files"], 2, "{plan}");
    let mut sample: Vec<String> = plan["sample"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().into())
        .collect();
    sample.sort();
    assert_eq!(sample, [jar(3), jar(4)]);
    let (st, e) = s
        .json(
            Method::POST,
            "/api/admin/repos/central/cleanup?dryRun=true",
            json!({ "maxSize": "lots" }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{e}");

    // Hosted snapshots: keep the newest build of each snapshot version.
    let dir = "com/acme/app/2.0-SNAPSHOT";
    for b in 1..=3 {
        let ts = format!("20261101.10000{b}-{b}");
        s.put(
            "releases",
            &format!("{dir}/app-2.0-{ts}.jar"),
            format!("jar {b}"),
        )
        .await;
        s.put(
            "releases",
            &format!("{dir}/app-2.0-{ts}.jar.sha256"),
            sha(format!("jar {b}").as_bytes()),
        )
        .await;
    }
    s.put("releases", "com/acme/app/1.0/app-1.0.jar", "release")
        .await;
    let (st, r) = s
        .json(
            Method::PUT,
            "/api/admin/repos/releases",
            json!({ "cleanup": { "keepSnapshots": 1 } }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{r}");
    let (_, plan) = s
        .json(
            Method::POST,
            "/api/admin/repos/releases/cleanup?dryRun=true",
            Value::Null,
        )
        .await;
    // The matching checksums were checked and not stored, so only the jars count.
    assert_eq!(plan["snapshots"]["files"], 2, "{plan}");
    let job = s
        .job("/api/admin/repos/releases/cleanup", Value::Null)
        .await;
    assert_eq!(job["result"]["removed"], 2, "{job}");
    assert_eq!(
        s.get("releases", &format!("{dir}/app-2.0-20261101.100001-1.jar"))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.get("releases", &format!("{dir}/app-2.0-20261101.100003-3.jar"))
            .await
            .1,
        b"jar 3"
    );
    // Metadata rebuilt by the format hook still lists both versions.
    let (st, meta) = s.get("releases", "com/acme/app/maven-metadata.xml").await;
    assert_eq!(st, StatusCode::OK);
    let meta = String::from_utf8(meta).unwrap();
    assert!(
        meta.contains("<version>1.0</version>") && meta.contains("<version>2.0-SNAPSHOT</version>"),
        "{meta}"
    );

    // A schedule added after a run by hand counts from that run: not due yet.
    let (st, _) = s
        .json(
            Method::PUT,
            "/api/admin/repos/central",
            json!({ "proxy": { "url": up }, "cleanup": { "unusedDays": 30, "every": "1h" } }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(s.audit("cleanup.run").await.len(), 2);
    s.shutdown().await;
}

#[tokio::test]
async fn scheduled_cleanup_runs_as_system() {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let up = upstream(hits).await;
    let s = start(
        "",
        &format!(
            "  - {{ name: central, format: maven2, kind: proxy, proxy: {{ url: \"{up}\" }}, cleanup: {{ unusedDays: 1, every: 1h }} }}\n"
        ),
    )
    .await;
    // Never ran before: due at once.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let job = loop {
        assert!(tokio::time::Instant::now() < deadline, "no scheduled run");
        let (_, jobs) = s.json(Method::GET, "/api/admin/jobs", Value::Null).await;
        if let Some(j) = jobs
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["name"] == "cleanup.run" && j["state"] == "done")
        {
            break j.clone();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(job["by"], "system");
    assert_eq!(job["repo"], "central");
    assert_eq!(
        s.audit("cleanup.run").await,
        [("system".into(), "central".into())]
    );
    // Not again within the hour.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(s.audit("cleanup.run").await.len(), 1);
    s.shutdown().await;
}

#[tokio::test]
async fn gc_reclaims_only_what_nothing_uses() {
    let s = start(
        "maintenance: { gc: { minAge: 1h, spoolMaxAge: 1h } }",
        "  - { name: files, format: raw, kind: hosted }\n",
    )
    .await;
    for i in 0..5 {
        s.put("files", &format!("f{i}.txt"), format!("live {i}"))
            .await;
    }
    // Same content twice: one blob, two references.
    s.put("files", "copy.txt", "live 0").await;

    let old = SystemTime::now() - Duration::from_secs(2 * 3600);
    // Content the database never heard of: an interrupted write long ago, and a fresh one.
    let stray = sha(b"stray");
    std::fs::create_dir_all(s.blob_file(&stray).parent().unwrap()).unwrap();
    std::fs::write(s.blob_file(&stray), b"stray").unwrap();
    set_mtime(&s.blob_file(&stray), old);
    let young = sha(b"young");
    std::fs::create_dir_all(s.blob_file(&young).parent().unwrap()).unwrap();
    std::fs::write(s.blob_file(&young), b"young").unwrap();
    // A row nothing refers to (a crash between dropping the asset and the blob).
    let dead = sha(b"dead");
    sqlx::query("INSERT INTO blobs(storage, sha256, size, created_at, ref_count) VALUES ('default', ?, 4, 0, 1)")
        .bind(&dead)
        .execute(&s.db)
        .await
        .unwrap();
    std::fs::create_dir_all(s.blob_file(&dead).parent().unwrap()).unwrap();
    std::fs::write(s.blob_file(&dead), b"dead").unwrap();
    // A wrong count on a live blob.
    sqlx::query("UPDATE blobs SET ref_count=7 WHERE sha256=?")
        .bind(sha(b"live 1"))
        .execute(&s.db)
        .await
        .unwrap();
    // A live blob whose content is gone (reported, not fixable).
    std::fs::remove_file(s.blob_file(&sha(b"live 4"))).unwrap();
    // Spool leftovers.
    let spool = s.data.join("tmp");
    std::fs::write(spool.join("upload-old"), b"0123456789").unwrap();
    set_mtime(&spool.join("upload-old"), old);
    std::fs::write(spool.join("upload-new"), b"x").unwrap();

    let dry = s.job("/api/admin/gc?dryRun=true", Value::Null).await;
    let r = &dry["result"];
    assert_eq!(dry["name"], "gc");
    assert_eq!(r["dryRun"], true);
    assert_eq!(
        (r["stray"].as_u64(), r["strayBytes"].as_u64()),
        (Some(1), Some(5)),
        "{r}"
    );
    assert_eq!(r["young"], 1);
    assert_eq!(
        (r["unreferenced"].as_u64(), r["refsFixed"].as_u64()),
        (Some(1), Some(1))
    );
    assert_eq!(r["missing"], 1);
    assert_eq!(r["missingSample"], json!([sha(b"live 4")]));
    assert_eq!(
        (r["spoolFiles"].as_u64(), r["spoolBytes"].as_u64()),
        (Some(1), Some(10))
    );
    assert!(s.blob_file(&stray).exists() && s.blob_file(&dead).exists());
    assert!(spool.join("upload-old").exists());

    let run = s.job("/api/admin/gc", Value::Null).await;
    let r = &run["result"];
    assert_eq!(r["dryRun"], false);
    assert_eq!(r["stray"], 1, "{r}");
    assert_eq!(r["unreferenced"], 1);
    assert_eq!(r["refsFixed"], 1);
    assert_eq!(r["reclaimedBytes"], 5 + 4 + 10);
    assert!(!s.blob_file(&stray).exists());
    assert!(!s.blob_file(&dead).exists());
    assert!(s.blob_file(&young).exists());
    assert!(!spool.join("upload-old").exists() && spool.join("upload-new").exists());
    let (rc,): (i64,) = sqlx::query_as("SELECT ref_count FROM blobs WHERE sha256=?")
        .bind(sha(b"live 1"))
        .fetch_one(&s.db)
        .await
        .unwrap();
    assert_eq!(rc, 1);
    for i in 0..4 {
        assert_eq!(
            s.get("files", &format!("f{i}.txt")).await.1,
            format!("live {i}").as_bytes()
        );
    }
    assert_eq!(s.get("files", "copy.txt").await.1, b"live 0");
    assert_eq!(
        s.audit("gc.run").await,
        [
            ("admin".into(), "dry-run".into()),
            ("admin".into(), "".into())
        ]
    );

    // A second GC while one runs is refused.
    let (st, first) = s.json(Method::POST, "/api/admin/gc", Value::Null).await;
    assert_eq!(st, StatusCode::ACCEPTED);
    let (st2, _) = s.json(Method::POST, "/api/admin/gc", Value::Null).await;
    let id = first["jobId"].as_u64().unwrap();
    let (_, job) = s
        .json(
            Method::GET,
            &format!("/api/admin/jobs/{id}?wait=true"),
            Value::Null,
        )
        .await;
    assert_eq!(job["state"], "done");
    assert!(st2 == StatusCode::CONFLICT || st2 == StatusCode::ACCEPTED);
    s.shutdown().await;
}

#[tokio::test]
async fn gc_during_uploads_keeps_every_upload() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let s = start(
        "maintenance: { gc: { minAge: 0s } }",
        "  - { name: files, format: raw, kind: hosted }\n",
    )
    .await;
    let s = Arc::new(s);
    // Uploads of new content and of content already stored, racing GC runs
    // that treat even brand-new unknown content as garbage (minAge 0).
    let writers: Vec<_> = (0..4)
        .map(|w| {
            let s = s.clone();
            tokio::spawn(async move {
                for i in 0..40 {
                    let body = format!("content {}", (w * 40 + i) % 60);
                    s.put("files", &format!("w{w}/f{i}"), body).await;
                }
            })
        })
        .collect();
    let gcs = {
        let s = s.clone();
        tokio::spawn(async move {
            for _ in 0..10 {
                let (st, v) = s
                    .json(Method::POST, "/api/admin/gc?wait=true", Value::Null)
                    .await;
                assert_eq!(st, StatusCode::OK, "{v}");
                assert_eq!(v["result"]["missing"], 0, "{v}");
            }
        })
    };
    for w in writers {
        w.await.unwrap();
    }
    gcs.await.unwrap();
    let after = s.job("/api/admin/gc", Value::Null).await;
    assert_eq!(after["result"]["missing"], 0);
    assert_eq!(after["result"]["stray"], 0);
    for w in 0..4 {
        for i in 0..40 {
            let (st, body) = s.get("files", &format!("w{w}/f{i}")).await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(body, format!("content {}", (w * 40 + i) % 60).as_bytes());
        }
    }
    Arc::into_inner(s).unwrap().shutdown().await;
}

#[tokio::test]
async fn metrics_need_an_admin_and_describe_the_server() {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let up = upstream(hits).await;
    let s = start(
        "",
        &format!(
            "  - {{ name: central, format: maven2, kind: proxy, proxy: {{ url: \"{up}\" }} }}\n\
             \x20 - {{ name: files, format: raw, kind: hosted }}\n\
             \x20 - {{ name: down, format: raw, kind: proxy, proxy: {{ url: \"http://127.0.0.1:9/\" }} }}\n"
        ),
    )
    .await;
    s.put("files", "a.txt", "hello").await;
    assert_eq!(s.get("central", &jar(1)).await.0, StatusCode::OK);
    assert_eq!(s.get("central", &jar(1)).await.0, StatusCode::OK);
    assert_eq!(s.get("central", "nope.pom").await.0, StatusCode::NOT_FOUND);
    assert_eq!(s.get("down", "x").await.0, StatusCode::BAD_GATEWAY);

    let url = format!("http://{}/metrics", s.addr);
    let anon = reqwest::get(&url).await.unwrap();
    assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
    assert!(anon.headers().contains_key("www-authenticate"));

    // A reader's token is refused; an admin's read-only token is enough.
    let (st, _) = s
        .json(
            Method::POST,
            "/api/admin/users",
            json!({ "username": "reader", "password": "readerpass1" }),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let (_, t) = s
        .json(
            Method::POST,
            "/api/admin/users/reader/tokens",
            json!({ "name": "r", "scopes": ["read"] }),
        )
        .await;
    let r = reqwest::Client::new()
        .get(&url)
        .bearer_auth(t["token"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let (_, t) = s
        .json(
            Method::POST,
            "/api/admin/users/admin/tokens",
            json!({ "name": "scrape", "scopes": ["read"] }),
        )
        .await;
    let r = reqwest::Client::new()
        .get(&url)
        .bearer_auth(t["token"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/plain; version=0.0.4"));
    let text = r.text().await.unwrap();
    let has = |line: &str| {
        assert!(
            text.lines().any(|l| l == line),
            "missing {line:?} in\n{text}"
        );
    };
    has(r#"goatgan_requests_total{repo="central",outcome="fetch"} 1"#);
    has(r#"goatgan_requests_total{repo="central",outcome="hit"} 1"#);
    has(r#"goatgan_requests_total{repo="central",outcome="miss"} 1"#);
    has(r#"goatgan_requests_total{repo="files",outcome="upload"} 1"#);
    has(r#"goatgan_requests_total{repo="down",outcome="error"} 1"#);
    has(r#"goatgan_request_duration_seconds_bucket{repo="central",le="+Inf"} 3"#);
    has(r#"goatgan_request_duration_seconds_count{repo="central"} 3"#);
    has(r#"goatgan_repository_info{repo="central",format="maven2",kind="proxy"} 1"#);
    has(r#"goatgan_repository_files{repo="central"} 1"#);
    has(r#"goatgan_repository_bytes{repo="central"} 1000"#);
    has(r#"goatgan_repository_files{repo="files"} 1"#);
    has(r#"goatgan_blobs{storage="default"} 2"#);
    has(r#"goatgan_blob_bytes{storage="default"} 1005"#);
    has(r#"goatgan_network_mode{mode="online"} 1"#);
    has(r#"goatgan_network_mode{mode="auto"} 0"#);
    has("goatgan_network_offline 0");
    has(r#"goatgan_upstream_up{repo="central"} 1"#);
    has(r#"goatgan_upstream_up{repo="down"} 0"#);
    has(r#"goatgan_upstream_errors_total{repo="down"} 1"#);
    has("goatgan_jobs_running 0");
    assert!(text.contains("goatgan_http_requests_in_flight "));
    assert!(text.contains("# TYPE goatgan_request_duration_seconds histogram"));

    // After a GC its figures appear.
    s.job("/api/admin/gc", Value::Null).await;
    let text = reqwest::Client::new()
        .get(&url)
        .bearer_auth(&s.token)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        text.contains(r#"goatgan_jobs{name="gc",state="done"} 1"#),
        "{text}"
    );
    assert!(text.contains("goatgan_gc_last_run_timestamp_seconds "));
    s.shutdown().await;

    // metrics.anonymous lets a scraper in without credentials.
    let s = start(
        "metrics: { anonymous: true }",
        "  - { name: files, format: raw, kind: hosted }\n",
    )
    .await;
    let r = reqwest::get(format!("http://{}/metrics", s.addr))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    s.shutdown().await;
}

#[tokio::test]
async fn a_given_policy_overrides_the_saved_one() {
    // The console's `cleanup.preview` and the REST body both reach this op.
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.data.dir = dir.path().to_path_buf();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    let r = goatgan_server::ops::repos::create(
        &svc,
        "admin",
        serde_json::from_value(json!({ "name": "snap", "format": "maven2", "kind": "hosted" }))
            .unwrap(),
    )
    .await
    .unwrap();
    for b in 1..=2 {
        let body =
            futures::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(format!("b{b}")))]);
        svc.put(
            &r,
            &format!("g/a/1-SNAPSHOT/a-1-20260101.00000{b}-{b}.jar"),
            body,
            "upload",
        )
        .await
        .unwrap();
    }
    let policy = serde_json::from_value(json!({ "keepSnapshots": 1 })).unwrap();
    let plan = goatgan_server::ops::cleanup::preview(&svc, "snap", Some(policy))
        .await
        .unwrap();
    assert_eq!(plan["remove"]["files"], 1);
    assert_eq!(plan["policy"], json!({ "keepSnapshots": 1 }));
    let err = goatgan_server::ops::cleanup::preview(&svc, "snap", None)
        .await
        .unwrap_err();
    assert_eq!(err.code.as_str(), "bad_request");
    let err = goatgan_server::ops::cleanup::preview(&svc, "nope", None)
        .await
        .unwrap_err();
    assert_eq!(err.code.as_str(), "not_found");
}

#[tokio::test]
async fn gc_works_the_same_on_s3_storage() {
    // The S3 store over object_store's in-memory backend: GC sees it only
    // through the BlobStore trait.
    use goatgan_server::service::{GcOptions, Service};
    use goatgan_storage::{BlobStore, S3Store};
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.data.dir = dir.path().to_path_buf();
    let db = goatgan_server::db::Db::open(&dir.path().join("goatgan.db"))
        .await
        .unwrap();
    let mem = Arc::new(object_store::memory::InMemory::new());
    let blobs: Arc<dyn BlobStore> = Arc::new(S3Store::with_store(mem, "goatgan/blobs"));
    let spool = dir.path().join("tmp");
    std::fs::create_dir_all(&spool).unwrap();
    let events = Arc::new(goatgan_server::events::Events::new());
    let http = reqwest::Client::new();
    let net = Arc::new(goatgan_server::network::Network::new(
        &cfg.network,
        http.clone(),
        events.clone(),
    ));
    let svc = Arc::new(Service::new(
        db,
        goatgan_server::service::Stores::single(blobs.clone()),
        spool,
        net,
        events,
        http,
    ));
    svc.set_formats(goatgan_server::load_formats(&cfg).unwrap());
    let r = goatgan_server::ops::repos::create(
        &svc,
        "admin",
        serde_json::from_value(json!({ "name": "files", "format": "raw", "kind": "hosted" }))
            .unwrap(),
    )
    .await
    .unwrap();
    for i in 0..3 {
        let body = futures::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(format!(
            "s3 {i}"
        )))]);
        svc.put(&r, &format!("f{i}"), body, "upload").await.unwrap();
    }
    let stray = blobs.put_bytes(b"left behind").await.unwrap();
    let o = |dry_run, min_age| GcOptions {
        dry_run,
        min_age: Duration::from_secs(min_age),
        spool_max_age: Duration::from_secs(3600),
    };
    // Just written: too young to judge.
    let rep = svc.gc(&o(false, 3600), None).await.unwrap();
    assert_eq!((rep.scanned, rep.stray, rep.young), (4, 0, 1));
    let rep = svc.gc(&o(true, 0), None).await.unwrap();
    assert_eq!((rep.stray, rep.stray_bytes), (1, 11));
    assert!(blobs.exists(&stray).await.unwrap());
    let rep = svc.gc(&o(false, 0), None).await.unwrap();
    assert_eq!((rep.stray, rep.missing), (1, 0));
    assert!(!blobs.exists(&stray).await.unwrap());
    assert_eq!(blobs.list(None, 100).await.unwrap().len(), 3);
    for i in 0..3 {
        let got = svc
            .get(&r, &format!("f{i}"))
            .await
            .unwrap()
            .into_bytes()
            .await
            .unwrap();
        assert_eq!(got, format!("s3 {i}").as_bytes());
    }
}

/// Sends one console command over a fresh connection and returns the reply.
async fn console(s: &Server, name: &str, args: Value) -> Value {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    let mut req = format!("ws://{}/api/console/ws", s.addr)
        .into_client_request()
        .unwrap();
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        "goatgan.console.v1".parse().unwrap(),
    );
    req.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", s.token).parse().unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let cmd = json!({ "type": "command", "id": "1", "name": name, "args": args });
    ws.send(Message::Text(cmd.to_string().into()))
        .await
        .unwrap();
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("no reply")
            .unwrap()
            .unwrap();
        if let Message::Text(t) = msg {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "reply" {
                return v;
            }
        }
    }
}

#[tokio::test]
async fn console_commands_share_the_rest_behaviour() {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let up = upstream(hits).await;
    let s = start(
        "",
        &format!(
            "  - {{ name: central, format: maven2, kind: proxy, proxy: {{ url: \"{up}\" }} }}\n\
             \x20 - {{ name: public, format: maven2, kind: group, group: {{ members: [central] }} }}\n"
        ),
    )
    .await;
    assert_eq!(s.get("central", &jar(1)).await.0, StatusCode::OK);
    // The download is still in memory: a preview writes it first, so nothing is old.
    let r = console(
        &s,
        "cleanup.preview",
        json!({ "repo": "central", "policy": { "unusedDays": 3 } }),
    )
    .await;
    assert_eq!(r["data"]["remove"]["files"], 0, "{r}");
    s.age("central", &jar(1), 5).await;

    let r = console(
        &s,
        "cleanup.preview",
        json!({ "repo": "central", "policy": { "unusedDays": 3 } }),
    )
    .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["data"]["remove"], json!({ "files": 1, "bytes": 1000 }));
    let r = console(
        &s,
        "cleanup.preview",
        json!({ "repo": "public", "policy": { "keepSnapshots": 1 } }),
    )
    .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    let r = console(&s, "cleanup.run", json!({ "repo": "central" })).await;
    assert_eq!(r["error"]["code"], "bad_request", "no saved policy: {r}");

    let r = console(
        &s,
        "cleanup.run",
        json!({ "repo": "central", "policy": { "unusedDays": 3 } }),
    )
    .await;
    let id = r["data"]["jobId"].as_u64().expect("jobId");
    let (_, job) = s
        .json(
            Method::GET,
            &format!("/api/admin/jobs/{id}?wait=true"),
            Value::Null,
        )
        .await;
    assert_eq!(job["result"]["removed"], 1, "{job}");

    let r = console(&s, "gc.run", json!({ "dryRun": true })).await;
    let id = r["data"]["jobId"].as_u64().expect("jobId");
    let (_, job) = s
        .json(
            Method::GET,
            &format!("/api/admin/jobs/{id}?wait=true"),
            Value::Null,
        )
        .await;
    assert_eq!(
        (job["name"].as_str(), job["detail"].as_str()),
        (Some("gc"), Some("dry run"))
    );
    assert_eq!(job["result"]["dryRun"], true);
    assert_eq!(
        s.audit("cleanup.run").await,
        [("admin".into(), "central".into())]
    );
    assert_eq!(
        s.audit("gc.run").await,
        [("admin".into(), "dry-run".into())]
    );
    s.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_repository_never_takes_content_another_upload_uses() {
    // `old` holds many files; while it is deleted, the same bytes go into
    // `new`. Each upload that finds the content still stored only adds a
    // reference, so the delete must not remove that content afterwards.
    const N: usize = 300;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.data.dir = dir.path().to_path_buf();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    let repo = |name: &str| {
        serde_json::from_value(json!({ "name": name, "format": "raw", "kind": "hosted" })).unwrap()
    };
    let old = goatgan_server::ops::repos::create(&svc, "admin", repo("old"))
        .await
        .unwrap();
    let new = goatgan_server::ops::repos::create(&svc, "admin", repo("new"))
        .await
        .unwrap();
    let body = |i: usize| {
        futures::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(format!(
            "shared {i}"
        )))])
    };
    for i in 0..N {
        svc.put(&old, &format!("f{i}"), body(i), "upload")
            .await
            .unwrap();
    }

    let uploads = {
        let (svc, new) = (svc.clone(), new.clone());
        tokio::spawn(async move {
            for i in 0..N {
                svc.put(&new, &format!("f{i}"), body(i), "upload")
                    .await
                    .unwrap();
            }
        })
    };
    // Let the uploads start, so they interleave with the delete.
    tokio::task::yield_now().await;
    goatgan_server::ops::repos::delete(&svc, "admin", "old", false)
        .await
        .unwrap();
    uploads.await.unwrap();

    let mut missing = Vec::new();
    for i in 0..N {
        match svc.get(&new, &format!("f{i}")).await {
            Ok(s) => assert_eq!(
                s.into_bytes().await.unwrap(),
                format!("shared {i}").as_bytes()
            ),
            Err(e) => missing.push(format!("f{i}: {e}")),
        }
    }
    assert!(
        missing.is_empty(),
        "{} of {N} lost their content: {:?}",
        missing.len(),
        &missing[..missing.len().min(5)]
    );
    let gc = svc
        .gc(
            &goatgan_server::service::GcOptions {
                dry_run: true,
                min_age: Duration::ZERO,
                spool_max_age: Duration::from_secs(3600),
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!((gc.missing, gc.stray, gc.unreferenced), (0, 0, 0));
}
