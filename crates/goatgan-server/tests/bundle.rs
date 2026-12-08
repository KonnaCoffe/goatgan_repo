//! Air-gap bundles end to end: an "outside" server fills its repositories
//! (uploads and proxy caches), exports a bundle through the admin REST, and an
//! "inside" server with no upstream imports it and serves the same bytes.
//! The CLI path runs the real binary against stopped servers.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use goatgan_server::config::Config;
use goatgan_server::host::{self, Supervisor};
use reqwest::Method;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

const BASE: &str = "http://bundle.test";

#[derive(Default)]
struct Ready(Mutex<Option<String>>);
impl Supervisor for Ready {
    fn ready(&self, addr: &str) {
        *self.0.lock().unwrap() = Some(addr.to_string());
    }
}

struct Server {
    addr: String,
    /// An admin API token: cheaper to check than the password on every request.
    token: String,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    config: std::path::PathBuf,
}

fn write_config(dir: &Path, network: &str, repos: &str) -> std::path::PathBuf {
    let yaml = format!(
        "server: {{ listen: \"127.0.0.1:0\", baseUrl: \"{BASE}\", shutdownTimeout: 5s }}\n\
         data: {{ dir: '{}' }}\n\
         network: {{ mode: {network}, probeUrl: \"\" }}\n\
         repositories:\n{repos}",
        dir.join("data").display()
    );
    let path = dir.join("goatgan.yaml");
    std::fs::write(&path, yaml).unwrap();
    path
}

async fn start(config: &Path) -> Server {
    let cfg = Config::load(Some(config)).unwrap();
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
        .basic_auth("admin", Some(&password))
        .header("content-type", "application/json")
        .body(json!({ "name": "test", "scopes": ["read", "write", "admin"] }).to_string())
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let made: Value = serde_json::from_str(&made).unwrap();
    Server {
        addr,
        token: made["token"].as_str().unwrap().to_string(),
        stop,
        task,
        config: config.to_path_buf(),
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

    async fn shutdown(self) {
        self.stop.cancel();
        self.task.await.unwrap().unwrap();
    }
}

/// A stand-in for Maven Central and the npm registry.
async fn upstream() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let base = url.clone();
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let base = base.clone();
        async move {
            let ok = |b: Vec<u8>| (StatusCode::OK, b);
            match uri.path() {
                "/maven/org/ext/util/2.0/util-2.0.jar" => ok(blob("util-2.0.jar", 3000)),
                "/maven/org/ext/util/2.0/util-2.0.pom" => ok(b"<project>util</project>".to_vec()),
                "/maven/org/ext/util/maven-metadata.xml" => ok(br#"<metadata><groupId>org.ext</groupId><artifactId>util</artifactId><versioning><versions><version>1.0</version><version>2.0</version></versions></versioning></metadata>"#.to_vec()),
                "/npm/left-pad" => ok(json!({
                    "name": "left-pad",
                    "dist-tags": {"latest": "1.3.0"},
                    "versions": {"1.3.0": {"name": "left-pad", "version": "1.3.0",
                        "dist": {"tarball": format!("{base}/npm/left-pad/-/left-pad-1.3.0.tgz")}}},
                }).to_string().into_bytes()),
                "/npm/left-pad/-/left-pad-1.3.0.tgz" => ok(blob("left-pad.tgz", 2500)),
                _ => (StatusCode::NOT_FOUND, Vec::new()),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// Deterministic content of a given size.
fn blob(seed: &str, size: usize) -> Vec<u8> {
    seed.bytes().cycle().take(size).collect()
}

async fn wait_job(s: &Server, v: &Value) -> Value {
    let id = v["jobId"]
        .as_u64()
        .unwrap_or_else(|| v["id"].as_u64().unwrap());
    let (st, job) = s
        .json(
            Method::GET,
            &format!("/api/admin/jobs/{id}?wait=true"),
            Value::Null,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{job}");
    assert_eq!(job["state"], "done", "{job}");
    job
}

/// The files the round trip carries: (outside repo, path).
const FILES: &[(&str, &str)] = &[
    ("releases", "com/acme/lib/1.0/lib-1.0.jar"),
    ("releases", "com/acme/lib/1.0/lib-1.0.pom"),
    ("releases", "com/acme/lib/1.1/lib-1.1.jar"),
    ("files", "docs/a.txt"),
    ("files", "docs/copy-of-a.txt"),
    ("files", "tools/b.bin"),
    ("central", "org/ext/util/2.0/util-2.0.jar"),
    ("central", "org/ext/util/2.0/util-2.0.pom"),
    ("central", "org/ext/util/maven-metadata.xml"),
];

#[tokio::test]
async fn rest_round_trip_with_parts_proxy_cache_and_increments() {
    let up = upstream().await;
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = start(&write_config(
        outside_dir.path(),
        "online",
        &format!(
            "  - {{ name: releases, format: maven2, kind: hosted }}\n\
             \x20 - {{ name: files, format: raw, kind: hosted }}\n\
             \x20 - {{ name: central, format: maven2, kind: proxy, proxy: {{ url: \"{up}/maven/\" }} }}\n\
             \x20 - {{ name: npmjs, format: npm, kind: proxy, proxy: {{ url: \"{up}/npm/\" }} }}\n"
        ),
    ))
    .await;

    outside
        .put(
            "releases",
            "com/acme/lib/1.0/lib-1.0.jar",
            blob("lib-1.0", 3000),
        )
        .await;
    outside
        .put(
            "releases",
            "com/acme/lib/1.0/lib-1.0.pom",
            "<project>1.0</project>",
        )
        .await;
    outside
        .put(
            "releases",
            "com/acme/lib/1.1/lib-1.1.jar",
            blob("lib-1.1", 3000),
        )
        .await;
    outside.put("files", "docs/a.txt", blob("a", 2000)).await;
    outside
        .put("files", "docs/copy-of-a.txt", blob("a", 2000))
        .await; // same content
    outside.put("files", "tools/b.bin", blob("b", 5000)).await;
    for p in [
        "org/ext/util/2.0/util-2.0.jar",
        "org/ext/util/2.0/util-2.0.pom",
        "org/ext/util/maven-metadata.xml",
    ] {
        assert_eq!(outside.get("central", p).await.0, StatusCode::OK, "{p}");
    }
    assert_eq!(outside.get("npmjs", "left-pad").await.0, StatusCode::OK);
    assert_eq!(
        outside
            .get("npmjs", "left-pad/-/left-pad-1.3.0.tgz")
            .await
            .0,
        StatusCode::OK
    );

    // Export with a small part size so the bundle splits.
    let (st, job) = outside
        .json(
            Method::POST,
            "/api/admin/bundles/export?wait=true",
            json!({ "repos": ["releases", "files", "central", "npmjs"], "splitSize": "12k", "name": "weekly" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{job}");
    assert_eq!(job["state"], "done", "{job}");
    let res = &job["result"];
    assert_eq!(res["name"], "weekly");
    // releases 3 + metadata files written by the maven hook, files 3, central 3, npm 2.
    let files = res["files"].as_u64().unwrap();
    assert!(files >= 11, "{res}");
    assert!(
        res["blobs"].as_u64().unwrap() < files,
        "same content is stored once: {res}"
    );
    let parts = res["parts"].as_array().unwrap();
    assert!(parts.len() >= 2, "split into parts: {res}");
    assert_eq!(parts[0]["file"], "weekly.part001.tar");

    // The bundle folder lists the parts; download them like a browser would.
    let (_, listed) = outside
        .json(Method::GET, "/api/admin/bundles", Value::Null)
        .await;
    assert_eq!(listed.as_array().unwrap().len(), parts.len());
    let usb = tempfile::tempdir().unwrap();
    for p in parts {
        let url = p["url"].as_str().unwrap();
        let path = url.strip_prefix(BASE).unwrap();
        let body = outside.req(Method::GET, path).send().await.unwrap();
        assert_eq!(body.status(), StatusCode::OK);
        let bytes = body.bytes().await.unwrap();
        assert_eq!(bytes.len() as u64, p["size"].as_u64().unwrap());
        assert_eq!(
            goatgan_storage::sha256_hex(&bytes),
            p["sha256"].as_str().unwrap()
        );
        std::fs::write(usb.path().join(p["file"].as_str().unwrap()), &bytes).unwrap();
    }

    // Inside: no upstream at all. `releases` exists and already has a 1.0 jar
    // with other content (release rules deny the redeploy) and a 0.9 the
    // outside never had; `central` is a proxy whose cache the bundle fills.
    let inside_dir = tempfile::tempdir().unwrap();
    let inside = start(&write_config(
        inside_dir.path(),
        "offline",
        "  - { name: releases, format: maven2, kind: hosted }\n\
         \x20 - { name: central, format: maven2, kind: proxy, proxy: { url: \"http://127.0.0.1:9/\" } }\n",
    ))
    .await;
    inside
        .put("releases", "com/acme/lib/1.0/lib-1.0.jar", "inside build")
        .await;
    inside
        .put("releases", "com/acme/lib/0.9/lib-0.9.jar", "old")
        .await;

    // Upload the parts, then import from the first one; a missing repository
    // is refused unless `create` is set.
    for p in parts {
        let f = p["file"].as_str().unwrap();
        let r = inside
            .req(Method::PUT, &format!("/api/admin/bundles/{f}"))
            .body(std::fs::read(usb.path().join(f)).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
    }
    let (st, err) = inside
        .json(
            Method::POST,
            "/api/admin/bundles/import",
            json!({ "file": "weekly.part001.tar" }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{err}");
    assert!(err["error"].as_str().unwrap().contains("files"), "{err}");

    let (st, started) = inside
        .json(
            Method::POST,
            "/api/admin/bundles/import",
            json!({ "file": "weekly.part002.tar", "create": true, "map": { "npmjs": "npm-local" } }),
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{started}");
    let job = wait_job(&inside, &started).await;
    let sum = &job["result"];
    assert_eq!(sum["files"].as_u64().unwrap(), files, "{sum}");
    assert_eq!(sum["failed"], 0, "{sum}");
    assert_eq!(sum["denied"], 1, "the inside 1.0 jar stays: {sum}");
    assert_eq!(sum["repos"]["central"]["kind"], "proxy");
    assert_eq!(sum["repos"]["npm-local"]["kind"], "hosted");
    assert_eq!(sum["created"], json!(["files", "npm-local"]));

    // Same bytes inside, except the jar the rules protect.
    for (repo, path) in FILES {
        let (st, theirs) = outside.get(repo, path).await;
        assert_eq!(st, StatusCode::OK);
        let (st, ours) = inside.get(repo, path).await;
        assert_eq!(st, StatusCode::OK, "{repo}/{path}");
        if *path == "com/acme/lib/1.0/lib-1.0.jar" {
            assert_eq!(ours, b"inside build");
        } else {
            assert_eq!(ours, theirs, "{repo}/{path}");
        }
    }
    // Maven metadata rebuilt from what the inside has: 0.9 + 1.0 + 1.1.
    let (_, meta) = inside
        .get("releases", "com/acme/lib/maven-metadata.xml")
        .await;
    let meta = String::from_utf8(meta).unwrap();
    for v in ["0.9", "1.0", "1.1"] {
        assert!(meta.contains(&format!("<version>{v}</version>")), "{meta}");
    }
    // The npm package now lives in a hosted repository and points tarballs here.
    let (st, doc) = inside.get("npm-local", "left-pad").await;
    assert_eq!(st, StatusCode::OK);
    let doc: Value = serde_json::from_slice(&doc).unwrap();
    let tarball = doc["versions"]["1.3.0"]["dist"]["tarball"]
        .as_str()
        .unwrap();
    assert_eq!(
        tarball,
        format!(
            "http://{}/repository/npm-local/left-pad/-/left-pad-1.3.0.tgz",
            inside.addr
        )
    );
    let (st, tgz) = inside
        .get("npm-local", "left-pad/-/left-pad-1.3.0.tgz")
        .await;
    assert_eq!((st, tgz), (StatusCode::OK, blob("left-pad.tgz", 2500)));

    // The uploaded parts are gone once used; the history stays.
    assert_eq!(
        job["result"]["removed"].as_array().unwrap().len(),
        parts.len(),
        "{job}"
    );
    let (_, left) = inside
        .json(Method::GET, "/api/admin/bundles", Value::Null)
        .await;
    assert_eq!(left, json!([]));
    assert_eq!(
        std::fs::read_dir(inside_dir.path().join("data/bundles"))
            .unwrap()
            .count(),
        0
    );

    // Importing again changes nothing. A file named by its own path stays.
    let first = usb.path().join("weekly.part001.tar");
    let (_, started) = inside
        .json(
            Method::POST,
            "/api/admin/bundles/import",
            json!({ "path": first, "map": { "npmjs": "npm-local" } }),
        )
        .await;
    let sum = wait_job(&inside, &started).await["result"].clone();
    assert_eq!(sum["imported"], 0, "{sum}");
    assert_eq!(sum["denied"], 1, "{sum}");
    assert!(sum.get("removed").is_none() && first.is_file(), "{sum}");
    assert!(
        sum["regenerated"].as_u64().unwrap() >= 1,
        "releases' maven-metadata.xml: {sum}"
    );

    // Incremental: only what arrived after the first bundle.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    outside.put("files", "docs/new.txt", "fresh").await;
    let since = res["createdAt"].as_i64().unwrap() + 1;
    let (_, job) = outside
        .json(
            Method::POST,
            "/api/admin/bundles/export?wait=true",
            json!({ "since": since, "name": "delta" }),
        )
        .await;
    assert_eq!(job["result"]["files"], 1, "{job}");
    assert_eq!(job["result"]["parts"][0]["file"], "delta.tar");
    let (st, _) = outside
        .json(
            Method::POST,
            "/api/admin/bundles/export",
            json!({ "since": since, "repos": ["central"] }),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "nothing new in central");
    let (st, _) = outside
        .json(
            Method::POST,
            "/api/admin/bundles/export",
            json!({ "name": "delta" , "since": since }),
        )
        .await;
    assert_eq!(
        st,
        StatusCode::CONFLICT,
        "an existing bundle is not overwritten"
    );
    let r = outside
        .req(Method::DELETE, "/api/admin/bundles/delta.tar")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);

    // A damaged part: the import reports it and stores nothing from it.
    let damaged_dir = tempfile::tempdir().unwrap();
    let mut bytes = std::fs::read(usb.path().join("weekly.part001.tar")).unwrap();
    let at = {
        let mut ar = tar::Archive::new(bytes.as_slice());
        let first_blob = ar
            .entries()
            .unwrap()
            .map(Result::unwrap)
            .find(|e| e.path().unwrap().starts_with("blobs"))
            .unwrap();
        first_blob.raw_file_position() as usize
    };
    bytes[at + 10] ^= 0xff;
    for p in parts {
        let f = p["file"].as_str().unwrap();
        std::fs::copy(usb.path().join(f), damaged_dir.path().join(f)).unwrap();
    }
    std::fs::write(damaged_dir.path().join("weekly.part001.tar"), bytes).unwrap();
    let fresh_dir = tempfile::tempdir().unwrap();
    let fresh = start(&write_config(fresh_dir.path(), "offline", "  []\n")).await;
    let (_, started) = fresh
        .json(
            Method::POST,
            "/api/admin/bundles/import",
            json!({ "path": damaged_dir.path().join("weekly.part001.tar"), "create": true }),
        )
        .await;
    let sum = wait_job(&fresh, &started).await["result"].clone();
    assert!(sum["failed"].as_u64().unwrap() >= 1, "{sum}");
    assert!(
        sum["errors"][0].as_str().unwrap().contains("sha256"),
        "{sum}"
    );
    let counted: u64 = ["imported", "regenerated", "failed"]
        .iter()
        .map(|k| sum[k].as_u64().unwrap())
        .sum();
    assert_eq!(counted, files, "{sum}");

    fresh.shutdown().await;
    inside.shutdown().await;
    outside.shutdown().await;
}

#[tokio::test]
async fn cli_round_trip_with_the_server_stopped() {
    let bin = env!("CARGO_BIN_EXE_goatgan");
    let outside_dir = tempfile::tempdir().unwrap();
    let outside_cfg = write_config(
        outside_dir.path(),
        "offline",
        "  - { name: files, format: raw, kind: hosted }\n\
         \x20 - { name: releases, format: maven2, kind: hosted }\n",
    );
    let outside = start(&outside_cfg).await;
    outside.put("files", "a/one.txt", "one").await;
    outside.put("files", "b/two.txt", "two").await;
    outside
        .put("releases", "com/acme/app/2.0/app-2.0.jar", blob("app", 700))
        .await;

    // While the server runs, the CLI refuses to open its data directory.
    let out = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new(bin)
            .args(args)
            .env("RUST_LOG", "warn")
            .output()
            .unwrap()
    };
    let cfg = outside.config.to_str().unwrap().to_string();
    let o = run(&[
        "bundle",
        "export",
        "--config",
        &cfg,
        "--out",
        out.path().to_str().unwrap(),
    ]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("in use by a running Goatgan server"));
    outside.shutdown().await;

    let o = run(&[
        "bundle",
        "export",
        "--config",
        &cfg,
        "--out",
        out.path().to_str().unwrap(),
        "--repo",
        "files",
        "--repo",
        "releases",
        "--prefix",
        "",
        "--name",
        "cli",
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let res: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(res["parts"][0]["file"], "cli.tar");
    assert!(res["files"].as_u64().unwrap() >= 3, "{res}");

    let inside_dir = tempfile::tempdir().unwrap();
    let inside_cfg = write_config(
        inside_dir.path(),
        "offline",
        "  - { name: files, format: raw, kind: hosted }\n",
    );
    let bundle = out.path().join("cli.tar");
    let o = run(&[
        "bundle",
        "import",
        "--config",
        inside_cfg.to_str().unwrap(),
        bundle.to_str().unwrap(),
        "--create",
        "--map",
        "releases=maven-releases",
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let sum: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(sum["failed"], 0, "{sum}");
    assert_eq!(sum["created"], json!(["maven-releases"]));

    let inside = start(&inside_cfg).await;
    assert_eq!(inside.get("files", "a/one.txt").await.1, b"one");
    assert_eq!(inside.get("files", "b/two.txt").await.1, b"two");
    assert_eq!(
        inside
            .get("maven-releases", "com/acme/app/2.0/app-2.0.jar")
            .await
            .1,
        blob("app", 700)
    );
    let (st, meta) = inside
        .get("maven-releases", "com/acme/app/maven-metadata.xml")
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8(meta)
        .unwrap()
        .contains("<version>2.0</version>"));
    inside.shutdown().await;
}

/// An npm tarball the real npm CLI accepts, with its `dist` for `base`.
fn npm_tarball(name: &str, version: &str, base: &str) -> (Vec<u8>, Value) {
    use sha1::Digest as _;
    let manifest = json!({ "name": name, "version": version, "main": "index.js" }).to_string();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    {
        let mut ar = tar::Builder::new(&mut gz);
        for (path, body) in [
            ("package/package.json", manifest.as_bytes()),
            ("package/index.js", b"module.exports = 1;\n".as_slice()),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            ar.append_data(&mut h, path, body).unwrap();
        }
        ar.finish().unwrap();
    }
    let tgz = gz.finish().unwrap();
    use base64::Engine as _;
    let dist = json!({
        "tarball": format!("{base}/npm/{name}/-/{name}-{version}.tgz"),
        "shasum": hex::encode(sha1::Sha1::digest(&tgz)),
        "integrity": format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(&tgz))
        ),
    });
    (tgz, dist)
}

/// An npm registry with four versions of `goatgan-demo`; `latest` is 1.2.0.
async fn npm_upstream() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let versions = ["1.0.0", "1.1.0", "1.2.0", "2.0.0-rc.1"];
    let mut files = std::collections::HashMap::new();
    let (mut vs, mut time) = (serde_json::Map::new(), serde_json::Map::new());
    for v in versions {
        let (tgz, dist) = npm_tarball("goatgan-demo", v, &url);
        files.insert(format!("/npm/goatgan-demo/-/goatgan-demo-{v}.tgz"), tgz);
        vs.insert(
            v.into(),
            json!({ "name": "goatgan-demo", "version": v, "dist": dist }),
        );
        time.insert(v.into(), json!("2026-01-01T00:00:00.000Z"));
    }
    time.insert("created".into(), json!("2025-12-01T00:00:00.000Z"));
    time.insert("modified".into(), json!("2026-01-01T00:00:00.000Z"));
    let doc = json!({
        "name": "goatgan-demo",
        "dist-tags": { "latest": "1.2.0", "next": "2.0.0-rc.1" },
        "versions": vs,
        "time": time,
    })
    .to_string()
    .into_bytes();
    files.insert("/npm/goatgan-demo".into(), doc);
    let files = Arc::new(files);
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let files = files.clone();
        async move {
            match files.get(uri.path()) {
                Some(b) => (StatusCode::OK, b.clone()),
                None => (StatusCode::NOT_FOUND, Vec::new()),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// Versions, `latest` and the times listed for `goatgan-demo` in a repository.
async fn npm_listing(s: &Server, repo: &str) -> (Vec<String>, Value, Vec<String>) {
    let (st, doc) = s.get(repo, "goatgan-demo").await;
    assert_eq!(st, StatusCode::OK, "{repo}");
    let doc: Value = serde_json::from_slice(&doc).unwrap();
    let keys = |v: &Value| -> Vec<String> {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    (
        keys(&doc["versions"]),
        doc["dist-tags"].clone(),
        keys(&doc["time"]),
    )
}

async fn export(s: &Server, body: Value) -> Value {
    let (st, job) = s
        .json(Method::POST, "/api/admin/bundles/export?wait=true", body)
        .await;
    assert_eq!(st, StatusCode::OK, "{job}");
    assert_eq!(job["state"], "done", "{job}");
    job["result"].clone()
}

async fn import(s: &Server, body: Value) -> Value {
    let (st, started) = s
        .json(Method::POST, "/api/admin/bundles/import", body)
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{started}");
    wait_job(s, &started).await["result"].clone()
}

/// Runs the real npm CLI against `repo` when it is installed; returns the
/// version it installed for `spec`, or `None` without npm.
async fn npm_install(s: &Server, repo: &str, spec: &str) -> Option<String> {
    // Async: the server runs on this test's single-threaded runtime.
    let probe = tokio::process::Command::new("npm")
        .arg("--version")
        .output()
        .await;
    if probe.is_err() {
        eprintln!("npm not found; skipping the npm CLI check");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let registry = format!("http://{}/repository/{repo}/", s.addr);
    std::fs::write(
        dir.path().join(".npmrc"),
        format!(
            "registry={registry}\n//{}/repository/{repo}/:_authToken={}\n",
            s.addr, s.token
        ),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("package.json"),
        r#"{"name":"app","version":"0.0.0"}"#,
    )
    .unwrap();
    let run = tokio::process::Command::new("npm")
        .args(["install", spec, "--no-audit", "--no-fund", "--cache"])
        .arg(dir.path().join(".cache"))
        .current_dir(dir.path())
        .output();
    let out = tokio::time::timeout(Duration::from_secs(120), run)
        .await
        .expect("npm install timed out")
        .unwrap();
    assert!(
        out.status.success(),
        "npm install {spec}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let pkg = std::fs::read(dir.path().join("node_modules/goatgan-demo/package.json")).unwrap();
    let pkg: Value = serde_json::from_slice(&pkg).unwrap();
    Some(pkg["version"].as_str().unwrap().to_string())
}

/// The outside proxy cached the packument with every upstream version but
/// only two tarballs. Inside, the hosted copy, the offline proxy cache and a
/// group over it list only those two, and `latest` follows; a later bundle
/// that brings another tarball (but no new packument) adds that version back.
#[tokio::test]
async fn npm_round_trip_lists_only_bundled_versions() {
    let up = npm_upstream().await;
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = start(&write_config(
        outside_dir.path(),
        "online",
        &format!(
            "  - {{ name: npmjs, format: npm, kind: proxy, proxy: {{ url: \"{up}/npm/\" }} }}\n"
        ),
    ))
    .await;
    let all = ["1.0.0", "1.1.0", "1.2.0", "2.0.0-rc.1"];
    let (versions, tags, _) = npm_listing(&outside, "npmjs").await;
    assert_eq!(versions, all, "the online proxy is unchanged");
    assert_eq!(tags["latest"], "1.2.0");
    for v in ["1.0.0", "1.1.0"] {
        let p = format!("goatgan-demo/-/goatgan-demo-{v}.tgz");
        assert_eq!(outside.get("npmjs", &p).await.0, StatusCode::OK);
    }
    let first = export(&outside, json!({ "repos": ["npmjs"], "name": "npm1" })).await;
    assert_eq!(first["files"], 3, "{first}");
    let bundles = outside_dir.path().join("data/bundles");

    let inside_dir = tempfile::tempdir().unwrap();
    let inside = start(&write_config(
        inside_dir.path(),
        "offline",
        "  - { name: npmjs, format: npm, kind: proxy, proxy: { url: \"http://127.0.0.1:9/\" } }\n\
         \x20 - { name: npm-all, format: npm, kind: group, group: { members: [npmjs] } }\n",
    ))
    .await;
    let sum = import(&inside, json!({ "path": bundles.join("npm1.tar") })).await;
    assert_eq!(
        (sum["imported"].as_u64(), sum["failed"].as_u64()),
        (Some(3), Some(0)),
        "{sum}"
    );
    let sum = import(
        &inside,
        json!({ "path": bundles.join("npm1.tar"), "create": true, "map": { "npmjs": "npm-local" } }),
    )
    .await;
    assert_eq!(sum["repos"]["npm-local"]["kind"], "hosted", "{sum}");

    for repo in ["npmjs", "npm-all", "npm-local"] {
        let (versions, tags, times) = npm_listing(&inside, repo).await;
        assert_eq!(versions, ["1.0.0", "1.1.0"], "{repo}");
        assert_eq!(
            tags,
            json!({ "latest": "1.1.0" }),
            "{repo}: next pointed at a missing version"
        );
        assert_eq!(times, ["1.0.0", "1.1.0", "created", "modified"], "{repo}");
    }
    // The bundle's bytes are stored as they came, so importing again changes nothing.
    let sum = import(&inside, json!({ "path": bundles.join("npm1.tar") })).await;
    assert_eq!(sum["imported"], 0, "{sum}");
    if let Some(v) = npm_install(&inside, "npm-all", "goatgan-demo").await {
        assert_eq!(v, "1.1.0");
    }

    // Outside, a client takes 1.2.0 within the packument's TTL: the next
    // bundle holds only the tarball.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let p = "goatgan-demo/-/goatgan-demo-1.2.0.tgz";
    assert_eq!(outside.get("npmjs", p).await.0, StatusCode::OK);
    let since = first["createdAt"].as_i64().unwrap() + 1;
    let delta = export(&outside, json!({ "since": since, "name": "npm2" })).await;
    assert_eq!(delta["files"], 1, "{delta}");
    import(&inside, json!({ "path": bundles.join("npm2.tar") })).await;
    let (versions, tags, _) = npm_listing(&inside, "npm-all").await;
    assert_eq!(versions, ["1.0.0", "1.1.0", "1.2.0"]);
    assert_eq!(
        tags,
        json!({ "latest": "1.2.0" }),
        "upstream's latest is back"
    );
    if let Some(v) = npm_install(&inside, "npm-all", "goatgan-demo@^1").await {
        assert_eq!(v, "1.2.0");
    }
    // The hosted copy did not get the new tarball and still lists two versions.
    assert_eq!(
        npm_listing(&inside, "npm-local").await.0,
        ["1.0.0", "1.1.0"]
    );

    inside.shutdown().await;
    outside.shutdown().await;
}
