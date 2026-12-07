//! Cargo sparse registries end to end: config.json, publish, yank, downloads,
//! a proxy of a fake upstream index, and group merging.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use goatgan_server::config::{Config, NetworkMode};
use goatgan_server::events::Outcome;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

const HOST: &str = "goatgan.test";
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

struct Upstream {
    url: String,
    hits: Arc<AtomicUsize>,
}

/// A sparse registry that is not crates.io, so downloads come from `api/v1/crates/` below it.
async fn fake_registry() -> Upstream {
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/index/", listener.local_addr().unwrap());
    let h = hits.clone();
    let api = url.trim_end_matches('/').to_string();
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let h = h.clone();
        let api = api.clone();
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            let line = |v: &str, ck: &str| {
                json!({"name": "demo", "vers": v, "deps": [], "cksum": ck, "features": {},
                       "yanked": false, "links": null})
                .to_string()
            };
            match uri.path() {
                "/index/it/oa/itoa" => (
                    StatusCode::OK,
                    format!(
                        "{}\n",
                        json!({"name": "itoa", "vers": "1.0.0", "deps": [], "cksum": "c1",
                               "features": {}, "yanked": false})
                    )
                    .into_bytes(),
                ),
                "/index/de/mo/demo" => (
                    StatusCode::OK,
                    format!("{}\n{}\n", line("0.1.0", "upstream"), line("0.2.0", "up2"))
                        .into_bytes(),
                ),
                "/index/config.json" => (
                    StatusCode::OK,
                    json!({"dl": format!("{api}/api/v1/crates"), "api": api})
                        .to_string()
                        .into_bytes(),
                ),
                "/index/api/v1/crates" => (
                    StatusCode::OK,
                    json!({
                        "crates": [
                            {"name": "demo", "max_version": "0.2.0", "description": "upstream demo"},
                            {"name": "itoa", "max_version": "1.0.0", "description": "Fast integer printing"},
                        ],
                        "meta": {"total": 2},
                    })
                    .to_string()
                    .into_bytes(),
                ),
                "/index/api/v1/crates/itoa/1.0.0/download" => {
                    (StatusCode::OK, b"\x1f\x8bITOA-CRATE".to_vec())
                }
                _ => (StatusCode::NOT_FOUND, Vec::new()),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Upstream { url, hits }
}

struct Env {
    app: axum::Router,
    svc: Arc<goatgan_server::service::Service>,
    admin: String,
    up: Upstream,
    _dir: tempfile::TempDir,
}

async fn setup() -> Env {
    let up = fake_registry().await;
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r#"
data: {{ dir: '{data}' }}
network: {{ mode: online }}
repositories:
  - {{ name: crates-io, format: cargo, kind: proxy, proxy: {{ url: "{url}" }} }}
  - {{ name: cargo-hosted, format: cargo, kind: hosted }}
  - name: cargo-public
    format: cargo
    kind: group
    anonymousRead: true
    group: {{ members: [cargo-hosted, crates-io] }}
"#,
        data = dir.path().display(),
        url = up.url
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let password = ADMIN_PASSWORD.to_string();
    let admin = format!("Basic {}", B64.encode(format!("admin:{}", password.trim())));
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc.clone(), &cfg));
    Env {
        app,
        svc,
        admin,
        up,
        _dir: dir,
    }
}

impl Env {
    async fn call(
        &self,
        method: &str,
        uri: &str,
        auth: Option<&str>,
        body: impl Into<Body>,
    ) -> (StatusCode, Vec<u8>) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", HOST);
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body.into()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let body = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, body)
    }

    async fn want(
        &self,
        method: &str,
        uri: &str,
        auth: Option<&str>,
        body: impl Into<Body>,
        status: u16,
    ) -> Vec<u8> {
        let got = self.call(method, uri, auth, body).await;
        assert_eq!(
            got.0.as_u16(),
            status,
            "{method} {uri}: {}",
            String::from_utf8_lossy(&got.1)
        );
        got.1
    }

    /// A token exactly as `cargo login` stores it: no `Bearer` in front.
    async fn token(&self, scopes: &[&str]) -> String {
        let req = Request::builder()
            .method("POST")
            .uri("/api/admin/tokens")
            .header("host", HOST)
            .header("authorization", &self.admin)
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "name": "cargo", "scopes": scopes }).to_string(),
            ))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let v: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        v["token"].as_str().unwrap().to_string()
    }
}

/// The body `cargo publish` sends: two length-prefixed parts.
fn publish_body(name: &str, vers: &str, krate: &[u8]) -> Vec<u8> {
    described_body(name, vers, "demo", krate)
}

fn described_body(name: &str, vers: &str, description: &str, krate: &[u8]) -> Vec<u8> {
    let meta = json!({
        "name": name, "vers": vers,
        "deps": [{"name": "itoa", "version_req": "^1", "features": [], "optional": false,
                  "default_features": true, "target": null, "kind": "normal",
                  "registry": "https://github.com/rust-lang/crates.io-index"}],
        "features": {"default": []}, "authors": ["me"], "description": description,
        "license": "MIT", "links": null,
    })
    .to_string();
    let mut b = Vec::new();
    b.extend_from_slice(&(meta.len() as u32).to_le_bytes());
    b.extend_from_slice(meta.as_bytes());
    b.extend_from_slice(&(krate.len() as u32).to_le_bytes());
    b.extend_from_slice(krate);
    b
}

fn lines(body: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(body)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn config_follows_authentication() {
    let e = setup().await;
    let v: Value = serde_json::from_slice(
        &e.want("GET", "/repository/cargo-public/config.json", None, "", 200)
            .await,
    )
    .unwrap();
    assert_eq!(
        v,
        json!({
            "dl": "http://goatgan.test/repository/cargo-public/api/v1/crates",
            "api": "http://goatgan.test/repository/cargo-public",
            "auth-required": false,
        })
    );
    // No anonymous reads: Cargo gets a 401 and asks again with its token.
    e.want("GET", "/repository/cargo-hosted/config.json", None, "", 401)
        .await;
    let token = e.token(&["read"]).await;
    let v: Value = serde_json::from_slice(
        &e.want(
            "GET",
            "/repository/cargo-hosted/config.json",
            Some(&token),
            "",
            200,
        )
        .await,
    )
    .unwrap();
    assert_eq!(v["auth-required"], true);
    // Trailing slash from clients that treat the index as a directory.
    e.want(
        "GET",
        "/repository/cargo-hosted/config.json/",
        Some(&token),
        "",
        200,
    )
    .await;
}

#[tokio::test]
async fn publish_yank_download() {
    let e = setup().await;
    let token = e.token(&["read", "write"]).await;
    let reader = e.token(&["read"]).await;
    let krate = b"\x1f\x8bDEMO-0.1.0".to_vec();
    let new = "/repository/cargo-hosted/api/v1/crates/new";

    e.want("PUT", new, None, publish_body("demo", "0.1.0", &krate), 401)
        .await;
    e.want(
        "PUT",
        new,
        Some(&reader),
        publish_body("demo", "0.1.0", &krate),
        403,
    )
    .await;
    let ok = e
        .want(
            "PUT",
            new,
            Some(&token),
            publish_body("demo", "0.1.0", &krate),
            200,
        )
        .await;
    assert!(serde_json::from_slice::<Value>(&ok).unwrap()["warnings"].is_object());

    let idx = e
        .want(
            "GET",
            "/repository/cargo-hosted/de/mo/demo",
            Some(&token),
            "",
            200,
        )
        .await;
    let entries = lines(&idx);
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry["name"], "demo");
    assert_eq!(entry["vers"], "0.1.0");
    assert_eq!(entry["cksum"], hex::encode(Sha256::digest(&krate)));
    assert_eq!(entry["yanked"], false);
    assert_eq!(entry["deps"][0]["req"], "^1");
    assert_eq!(
        entry["deps"][0]["registry"],
        "https://github.com/rust-lang/crates.io-index"
    );

    let dl = "/repository/cargo-hosted/api/v1/crates/demo/0.1.0/download";
    assert_eq!(e.want("GET", dl, Some(&token), "", 200).await, krate);
    e.want("GET", dl, None, "", 401).await;

    // Versions cannot be published twice, not even with other build metadata.
    for v in ["0.1.0", "0.1.0+other"] {
        let body = e
            .want(
                "PUT",
                new,
                Some(&token),
                publish_body("demo", v, b"\x1f\x8bX"),
                409,
            )
            .await;
        let detail: Value = serde_json::from_slice(&body).unwrap();
        assert!(detail["errors"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("already uploaded"));
    }
    // Another spelling of a taken name.
    e.want(
        "PUT",
        new,
        Some(&token),
        publish_body("Demo", "0.3.0", b"\x1f\x8bX"),
        409,
    )
    .await;
    // Malformed requests.
    e.want(
        "PUT",
        new,
        Some(&token),
        publish_body("demo", "1.0", b"\x1f\x8bX"),
        400,
    )
    .await;
    e.want(
        "PUT",
        new,
        Some(&token),
        publish_body("demo", "0.4.0", b"PK"),
        400,
    )
    .await;
    e.want("PUT", new, Some(&token), b"\x05\x00".to_vec(), 400)
        .await;

    e.want(
        "PUT",
        new,
        Some(&token),
        publish_body("demo", "0.2.0", b"\x1f\x8bDEMO-0.2.0"),
        200,
    )
    .await;

    // Yank and unyank flip the flag in the index.
    let yank = "/repository/cargo-hosted/api/v1/crates/demo/0.1.0/yank";
    let unyank = "/repository/cargo-hosted/api/v1/crates/demo/0.1.0/unyank";
    e.want("DELETE", yank, Some(&reader), "", 403).await;
    e.want("DELETE", yank, Some(&token), "", 200).await;
    let entries = lines(
        &e.want(
            "GET",
            "/repository/cargo-hosted/de/mo/demo",
            Some(&token),
            "",
            200,
        )
        .await,
    );
    assert_eq!(entries[0]["yanked"], true);
    assert_eq!(entries[1]["yanked"], false);
    // A yanked version is still downloadable (lock files keep working).
    e.want("GET", dl, Some(&token), "", 200).await;
    e.want("PUT", unyank, Some(&token), "", 200).await;
    let entries = lines(
        &e.want(
            "GET",
            "/repository/cargo-hosted/de/mo/demo",
            Some(&token),
            "",
            200,
        )
        .await,
    );
    assert_eq!(entries[0]["yanked"], false);
    e.want(
        "DELETE",
        "/repository/cargo-hosted/api/v1/crates/demo/9.9.9/yank",
        Some(&token),
        "",
        404,
    )
    .await;

    // Read-only kinds refuse publishing.
    e.want(
        "PUT",
        "/repository/cargo-public/api/v1/crates/new",
        Some(&token),
        publish_body("other", "0.1.0", b"\x1f\x8bX"),
        405,
    )
    .await;

    // Deleting a package through the generic API takes its index line with it.
    e.want(
        "DELETE",
        "/repository/cargo-hosted/crates/demo/demo-0.1.0.crate",
        Some(&e.admin),
        "",
        204,
    )
    .await;
    let entries = lines(
        &e.want(
            "GET",
            "/repository/cargo-hosted/de/mo/demo",
            Some(&token),
            "",
            200,
        )
        .await,
    );
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["vers"], "0.2.0");
    // ... and the freed version can be published again.
    e.want(
        "PUT",
        new,
        Some(&token),
        publish_body("demo", "0.1.0", &krate),
        200,
    )
    .await;
}

#[tokio::test]
async fn proxy_caches_index_and_crates() {
    let e = setup().await;
    let a = Some(e.admin.as_str());
    let idx = "/repository/crates-io/it/oa/itoa";
    let dl = "/repository/crates-io/api/v1/crates/itoa/1.0.0/download";

    let entries = lines(&e.want("GET", idx, a, "", 200).await);
    assert_eq!(entries[0]["vers"], "1.0.0");
    assert_eq!(e.want("GET", dl, a, "", 200).await, b"\x1f\x8bITOA-CRATE");
    let hits = e.up.hits.load(Ordering::SeqCst);
    e.want("GET", idx, a, "", 200).await;
    e.want("GET", dl, a, "", 200).await;
    assert_eq!(e.up.hits.load(Ordering::SeqCst), hits, "both are cached");

    // Unknown crates are 404 and remembered.
    e.want("GET", "/repository/crates-io/no/pe/nope", a, "", 404)
        .await;
    let hits = e.up.hits.load(Ordering::SeqCst);
    e.want("GET", "/repository/crates-io/no/pe/nope", a, "", 404)
        .await;
    assert_eq!(e.up.hits.load(Ordering::SeqCst), hits);

    // config.json points clients at this server, not the upstream.
    let v: Value = serde_json::from_slice(
        &e.want("GET", "/repository/crates-io/config.json", a, "", 200)
            .await,
    )
    .unwrap();
    assert_eq!(
        v["dl"],
        "http://goatgan.test/repository/crates-io/api/v1/crates"
    );

    // Offline: the cache answers once the index has expired.
    e.svc
        .expire_batch(&e.svc.repo("crates-io").unwrap(), "", 0, 100)
        .await
        .unwrap();
    e.svc.net.set_mode(NetworkMode::Offline);
    let hits = e.up.hits.load(Ordering::SeqCst);
    assert_eq!(lines(&e.want("GET", idx, a, "", 200).await).len(), 1);
    e.want("GET", dl, a, "", 200).await;
    e.want("GET", "/repository/crates-io/se/rd/serde", a, "", 404)
        .await;
    assert_eq!(e.up.hits.load(Ordering::SeqCst), hits);
}

#[tokio::test]
async fn group_merges_index_lines() {
    let e = setup().await;
    let token = e.token(&["read", "write"]).await;
    e.want(
        "PUT",
        "/repository/cargo-hosted/api/v1/crates/new",
        Some(&token),
        publish_body("demo", "0.1.0", b"\x1f\x8bHOSTED"),
        200,
    )
    .await;

    // Anonymous reads through the group; hosted comes first and holds the
    // crate, so upstream's versions of it are not offered.
    let entries = lines(
        &e.want("GET", "/repository/cargo-public/de/mo/demo", None, "", 200)
            .await,
    );
    let got: Vec<(&str, &str)> = entries
        .iter()
        .map(|e| (e["vers"].as_str().unwrap(), e["cksum"].as_str().unwrap()))
        .collect();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, "0.1.0");
    assert_ne!(got[0].1, "upstream");

    // Downloads: first member that has it.
    assert_eq!(
        e.want(
            "GET",
            "/repository/cargo-public/api/v1/crates/demo/0.1.0/download",
            None,
            "",
            200
        )
        .await,
        b"\x1f\x8bHOSTED"
    );
    assert_eq!(
        e.want(
            "GET",
            "/repository/cargo-public/api/v1/crates/itoa/1.0.0/download",
            None,
            "",
            200
        )
        .await,
        b"\x1f\x8bITOA-CRATE"
    );
    // Only upstream knows itoa: a single member's file passes through unmerged.
    assert_eq!(
        lines(
            &e.want("GET", "/repository/cargo-public/it/oa/itoa", None, "", 200)
                .await
        )
        .len(),
        1
    );
}

/// What the console was told about each request so far: (repo, via, outcome).
fn reported(e: &Env) -> Vec<(String, Option<String>, Outcome)> {
    e.svc
        .events
        .recent_requests()
        .into_iter()
        .map(|r| (r.repo, r.via, r.outcome))
        .collect()
}

#[tokio::test]
async fn console_sees_where_index_files_came_from() {
    let e = setup().await;
    let token = e.token(&["read", "write"]).await;
    let new = "/repository/cargo-hosted/api/v1/crates/new";
    e.want(
        "PUT",
        new,
        Some(&token),
        publish_body("demo", "0.1.0", b"\x1f\x8bHOSTED"),
        200,
    )
    .await;
    let demo = "/repository/cargo-public/de/mo/demo";
    e.want("GET", demo, None, "", 200).await; // hosted only
    e.want("GET", demo, None, "", 200).await;
    let dl = "/repository/cargo-public/api/v1/crates/itoa/1.0.0/download";
    e.want("GET", dl, None, "", 200).await;
    e.want("GET", "/repository/cargo-public/config.json", None, "", 200)
        .await;
    e.want("GET", "/repository/cargo-public/no/pe/nope", None, "", 404)
        .await;
    let via = |s: &str| Some(s.to_string());
    let public = || "cargo-public".to_string();
    assert_eq!(
        reported(&e),
        [
            ("cargo-hosted".into(), None, Outcome::Upload),
            (public(), via("cargo-hosted"), Outcome::Hit),
            (public(), via("cargo-hosted"), Outcome::Hit),
            (public(), via("crates-io"), Outcome::Fetch),
            (public(), None, Outcome::Hit),
            (public(), None, Outcome::Miss),
        ]
    );
}

impl Env {
    /// A user with `perm` on cargo-hosted, as a Basic authorization header.
    async fn user(&self, name: &str, perm: Option<&str>) -> String {
        let password = format!("{name}-password-1");
        self.want(
            "POST",
            "/api/admin/users",
            Some(&self.admin),
            json!({ "username": name, "password": password }).to_string(),
            201,
        )
        .await;
        if let Some(perm) = perm {
            self.want(
                "PUT",
                &format!("/api/admin/users/{name}/permissions/cargo-hosted"),
                Some(&self.admin),
                json!({ "perm": perm }).to_string(),
                204,
            )
            .await;
        }
        format!("Basic {}", B64.encode(format!("{name}:{password}")))
    }

    async fn search(&self, repo: &str, query: &str, auth: Option<&str>) -> Value {
        let uri = format!("/repository/{repo}/api/v1/crates?{query}");
        serde_json::from_slice(&self.want("GET", &uri, auth, "", 200).await).unwrap()
    }

    async fn owners(&self, krate: &str, auth: &str) -> Vec<String> {
        let uri = format!("/repository/cargo-hosted/api/v1/crates/{krate}/owners");
        let v: Value =
            serde_json::from_slice(&self.want("GET", &uri, Some(auth), "", 200).await).unwrap();
        v["users"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["login"].as_str().unwrap().to_string())
            .collect()
    }

    async fn publish(&self, krate: &str, vers: &str, auth: &str, status: u16) -> Vec<u8> {
        self.want(
            "PUT",
            "/repository/cargo-hosted/api/v1/crates/new",
            Some(auth),
            publish_body(krate, vers, b"\x1f\x8bCRATE"),
            status,
        )
        .await
    }

    async fn change_owners(
        &self,
        method: &str,
        krate: &str,
        users: &[&str],
        auth: &str,
        status: u16,
    ) -> Value {
        let uri = format!("/repository/cargo-hosted/api/v1/crates/{krate}/owners");
        let body = json!({ "users": users }).to_string();
        // Repository access errors are plain text; Cargo API errors are JSON.
        serde_json::from_slice(&self.want(method, &uri, Some(auth), body, status).await)
            .unwrap_or(Value::Null)
    }
}

fn names(v: &Value) -> Vec<(String, String, String)> {
    v["crates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let s = |k: &str| c[k].as_str().unwrap().to_string();
            (s("name"), s("max_version"), s("description"))
        })
        .collect()
}

fn hit(name: &str, version: &str, description: &str) -> (String, String, String) {
    (name.into(), version.into(), description.into())
}

#[tokio::test]
async fn search_hosted_proxy_and_group() {
    let e = setup().await;
    let a = e.admin.clone();
    let a = Some(a.as_str());
    for (name, vers, desc) in [
        ("demo", "0.1.0", "the demo"),
        ("demo", "0.2.0", "the demo, again"),
        ("Other_Crate", "1.0.0", "helps a demo"),
        ("unrelated", "1.0.0", "nothing"),
    ] {
        e.want(
            "PUT",
            "/repository/cargo-hosted/api/v1/crates/new",
            a,
            described_body(name, vers, desc, b"\x1f\x8bC"),
            200,
        )
        .await;
    }
    // A yanked version is not the newest.
    e.want(
        "DELETE",
        "/repository/cargo-hosted/api/v1/crates/demo/0.2.0/yank",
        a,
        "",
        200,
    )
    .await;

    // Hosted: name or description, exact name first.
    let v = e.search("cargo-hosted", "q=demo&per_page=10", a).await;
    assert_eq!(
        names(&v),
        [
            hit("demo", "0.1.0", "the demo, again"),
            hit("Other_Crate", "1.0.0", "helps a demo")
        ]
    );
    assert_eq!(v["meta"]["total"], 2);
    let v = e.search("cargo-hosted", "q=demo&per_page=1", a).await;
    assert_eq!(names(&v).len(), 1);
    assert_eq!(v["meta"]["total"], 2);
    // Case and `-`/`_` do not matter.
    let v = e.search("cargo-hosted", "q=other-CRATE", a).await;
    assert_eq!(names(&v)[0].0, "Other_Crate");
    // Without read rights there is nothing to search.
    e.want(
        "GET",
        "/repository/cargo-hosted/api/v1/crates?q=demo",
        None,
        "",
        401,
    )
    .await;

    // Proxy online: the upstream's web API answers.
    let v = e.search("crates-io", "q=itoa", a).await;
    assert_eq!(
        names(&v),
        [
            hit("demo", "0.2.0", "upstream demo"),
            hit("itoa", "1.0.0", "Fast integer printing")
        ]
    );

    // Group: members in order, the first member that has a crate wins.
    let v = e.search("cargo-public", "q=", a).await;
    assert_eq!(
        names(&v),
        [
            hit("demo", "0.1.0", "the demo, again"),
            hit("Other_Crate", "1.0.0", "helps a demo"),
            hit("unrelated", "1.0.0", "nothing"),
            hit("itoa", "1.0.0", "Fast integer printing"),
        ]
    );
    assert_eq!(v["meta"]["total"], 4);
    // Anonymous callers of the public group see its members, as with index files.
    let v = e.search("cargo-public", "q=demo&per_page=2", None).await;
    assert_eq!(
        names(&v),
        [
            hit("demo", "0.1.0", "the demo, again"),
            hit("Other_Crate", "1.0.0", "helps a demo")
        ]
    );

    // Offline the proxy searches the index files it has cached.
    e.want("GET", "/repository/crates-io/it/oa/itoa", a, "", 200)
        .await;
    e.svc.net.set_mode(NetworkMode::Offline);
    let hits = e.up.hits.load(Ordering::SeqCst);
    let v = e.search("crates-io", "q=ito", a).await;
    assert_eq!(names(&v), [hit("itoa", "1.0.0", "")]);
    assert_eq!(names(&e.search("crates-io", "q=demo", a).await), []);
    assert_eq!(e.up.hits.load(Ordering::SeqCst), hits);
}

#[tokio::test]
async fn crate_owners() {
    let e = setup().await;
    let alice = e.user("alice", Some("write")).await;
    let bob = e.user("bob", Some("write")).await;
    let carol = e.user("carol", None).await;

    // The first publisher owns the crate; other writers may no longer touch it.
    e.publish("owned", "0.1.0", &alice, 200).await;
    assert_eq!(e.owners("owned", &carol).await, ["alice"]);
    e.publish("owned", "0.2.0", &bob, 403).await;
    e.want(
        "DELETE",
        "/repository/cargo-hosted/api/v1/crates/owned/0.1.0/yank",
        Some(&bob),
        "",
        403,
    )
    .await;
    e.change_owners("PUT", "owned", &["bob"], &bob, 403).await;
    // Reading is not enough to change owners at all.
    e.change_owners("PUT", "owned", &["carol"], &carol, 403)
        .await;

    let v = e.change_owners("PUT", "owned", &["bob"], &alice, 200).await;
    assert_eq!(v["ok"], true);
    assert!(v["msg"].as_str().unwrap().contains("bob"));
    assert_eq!(e.owners("owned", &carol).await, ["alice", "bob"]);
    e.publish("owned", "0.2.0", &bob, 200).await;
    e.want(
        "DELETE",
        "/repository/cargo-hosted/api/v1/crates/owned/0.1.0/yank",
        Some(&bob),
        "",
        200,
    )
    .await;

    // Unknown users change nothing; the last owner stays.
    let v = e
        .change_owners("PUT", "owned", &["carol", "nobody"], &alice, 404)
        .await;
    assert!(v["errors"][0]["detail"]
        .as_str()
        .unwrap()
        .contains("nobody"));
    assert_eq!(e.owners("owned", &carol).await, ["alice", "bob"]);
    e.change_owners("DELETE", "owned", &["alice", "bob"], &alice, 400)
        .await;
    e.change_owners("DELETE", "owned", &["alice"], &alice, 200)
        .await;
    assert_eq!(e.owners("owned", &carol).await, ["bob"]);
    e.publish("owned", "0.3.0", &alice, 403).await;
    // Administrators are not stopped by ownership; an administrator's token
    // without the admin scope is.
    let narrow = e.token(&["read", "write"]).await;
    e.publish("owned", "0.3.0", &narrow, 403).await;
    e.publish("owned", "0.3.0", &e.admin, 200).await;
    // Crate names are case-insensitive.
    e.change_owners("PUT", "OWNED", &["alice"], &bob, 200).await;
    assert_eq!(e.owners("owned", &carol).await, ["alice", "bob"]);

    // A crate without owners (their accounts were deleted) follows write access.
    e.publish("legacy", "0.1.0", &alice, 200).await;
    let repo = e.svc.repo("cargo-hosted").unwrap();
    let alice_id = e.svc.db.user_by_name("alice").await.unwrap().unwrap().id;
    e.svc
        .db
        .remove_crate_owners(repo.id, "legacy", &[alice_id])
        .await
        .unwrap();
    e.publish("legacy", "0.2.0", &bob, 200).await;
    assert!(e.owners("legacy", &carol).await.is_empty());
    e.change_owners("PUT", "legacy", &["carol"], &bob, 200)
        .await;
    e.publish("legacy", "0.3.0", &bob, 403).await;

    // Owners live in hosted repositories; unknown crates are 404.
    e.want(
        "GET",
        "/repository/cargo-public/api/v1/crates/owned/owners",
        Some(&alice),
        "",
        405,
    )
    .await;
    e.want(
        "GET",
        "/repository/cargo-hosted/api/v1/crates/nope/owners",
        Some(&alice),
        "",
        404,
    )
    .await;
}

#[tokio::test]
async fn only_owners_change_a_crate() {
    let e = setup().await;
    let alice = e.user("alice", Some("write")).await;
    let bob = e.user("bob", Some("write")).await;
    e.publish("owned", "0.1.0", &alice, 200).await;

    // Metadata the owner check cannot read is refused, not skipped.
    let mut meta = Vec::new();
    let json = json!({ "name": "owned", "vers": "0.2.0", "deps": [], "features": {},
                       "description": 1 })
    .to_string();
    let krate = b"\x1f\x8bCRATE";
    meta.extend_from_slice(&(json.len() as u32).to_le_bytes());
    meta.extend_from_slice(json.as_bytes());
    meta.extend_from_slice(&(krate.len() as u32).to_le_bytes());
    meta.extend_from_slice(krate);
    let new = "/repository/cargo-hosted/api/v1/crates/new";
    e.want("PUT", new, Some(&bob), meta, 400).await;

    // Index files and packages are written by the registry API only.
    for path in [
        "ow/ne/owned",
        "crates/owned/owned-0.3.0.crate",
        "api/v1/crates/owned/0.3.0/download",
    ] {
        let uri = format!("/repository/cargo-hosted/{path}");
        e.want("PUT", &uri, Some(&bob), "x", 405).await;
        e.want("PUT", &uri, Some(&e.admin), "x", 405).await;
    }
    let narrow = e.token(&["read", "write"]).await;
    for path in ["ow/ne/owned", "crates/owned/owned-0.1.0.crate"] {
        let uri = format!("/repository/cargo-hosted/{path}");
        e.want("DELETE", &uri, Some(&bob), "", 405).await;
        e.want("DELETE", &uri, Some(&narrow), "", 405).await;
    }
}
