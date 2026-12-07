//! End-to-end Maven behavior against an in-process fake upstream.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use goatgan_server::config::{Config, NetworkMode};
use goatgan_server::events::Outcome;
use http_body_util::BodyExt;
use tower::ServiceExt;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

const UPSTREAM_META: &str = "<?xml version=\"1.0\"?><metadata><groupId>com.acme</groupId><artifactId>lib</artifactId>\
<versioning><latest>0.9</latest><release>0.9</release><versions><version>0.8</version><version>0.9</version></versions>\
<lastUpdated>20240101000000</lastUpdated></versioning></metadata>";

struct Upstream {
    url: String,
    hits: Arc<AtomicUsize>,
    fail: Arc<std::sync::atomic::AtomicBool>,
}

async fn fake_upstream() -> Upstream {
    let hits = Arc::new(AtomicUsize::new(0));
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (h, f) = (hits.clone(), fail.clone());
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let (h, f) = (h.clone(), f.clone());
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            if f.load(Ordering::SeqCst) {
                return (StatusCode::SERVICE_UNAVAILABLE, String::new());
            }
            match uri.path() {
                "/maven2/com/acme/lib/maven-metadata.xml" => {
                    (StatusCode::OK, UPSTREAM_META.to_string())
                }
                "/maven2/com/acme/lib/0.9/lib-0.9.jar" => {
                    (StatusCode::OK, "upstream-jar".to_string())
                }
                "/maven2/com/acme/lib/0.9/lib-0.9.jar.sha1" => {
                    (StatusCode::OK, "upstream-jar-sha1".to_string())
                }
                "/maven2/com/acme/lib/maven-metadata.xml.sha1" => {
                    (StatusCode::OK, "upstream-metadata-sha1".to_string())
                }
                _ => (StatusCode::NOT_FOUND, String::new()),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/maven2/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Upstream { url, hits, fail }
}

struct Env {
    app: axum::Router,
    svc: Arc<goatgan_server::service::Service>,
    admin: String,
    up: Upstream,
    _dir: tempfile::TempDir,
}

async fn setup() -> Env {
    let up = fake_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r#"
data: {{ dir: '{data}' }}
network: {{ mode: online }}
repositories:
  - {{ name: central, format: maven2, kind: proxy, proxy: {{ url: "{url}" }} }}
  - {{ name: releases, format: maven2, kind: hosted }}
  - name: public
    format: maven2
    kind: group
    anonymousRead: true
    group: {{ members: [releases, central] }}
  # With the proxy first, both members' versions are merged.
  - name: mirror-first
    format: maven2
    kind: group
    anonymousRead: true
    group: {{ members: [central, releases] }}
  - {{ name: files, format: raw, kind: hosted }}
  # Push policies as rule overrides.
  - {{ name: rel-only, format: maven2, kind: hosted, ruleOverrides: {{ snapshot: {{ write: {{ allow: false }} }} }} }}
  - {{ name: snap-only, format: maven2, kind: hosted, ruleOverrides: {{ release: {{ write: {{ allow: false }} }} }} }}
  - {{ name: snap-fixed, format: maven2, kind: hosted, ruleOverrides: {{ snapshot: {{ write: {{ redeploy: deny }} }} }} }}
  - name: token-only
    format: maven2
    kind: hosted
    ruleOverrides:
      release: {{ write: {{ requireToken: true }} }}
      checksum: {{ write: {{ requireToken: true }} }}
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
    let admin = basic("admin", password.trim());
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc.clone(), &cfg));
    Env {
        app,
        svc,
        admin,
        up,
        _dir: dir,
    }
}

fn basic(user: &str, pass: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    )
}

impl Env {
    async fn call(
        &self,
        method: &str,
        uri: &str,
        auth: Option<&str>,
        body: impl Into<Body>,
    ) -> (StatusCode, String) {
        let mut req = Request::builder().method(method).uri(uri);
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
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn get(&self, uri: &str) -> (StatusCode, String) {
        self.call("GET", uri, Some(&self.admin.clone()), "").await
    }

    async fn put(&self, uri: &str, body: &str) -> StatusCode {
        self.call("PUT", uri, Some(&self.admin.clone()), body.to_string())
            .await
            .0
    }

    async fn token(&self, scopes: &[&str]) -> String {
        let body = serde_json::json!({ "name": "t", "scopes": scopes }).to_string();
        let req = Request::builder()
            .method("POST")
            .uri("/api/admin/tokens")
            .header("authorization", &self.admin)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let v: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        v["token"].as_str().unwrap().to_string()
    }
}

const POM: &str = "<project><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0</version></project>";

#[tokio::test]
async fn hosted_deploy_generates_metadata_and_denies_redeploy() {
    let e = setup().await;
    assert_eq!(
        e.put("/repository/releases/com/acme/lib/1.0/lib-1.0.pom", POM)
            .await,
        StatusCode::CREATED
    );
    assert_eq!(
        e.put(
            "/repository/releases/com/acme/lib/1.0/lib-1.0.jar",
            "jar-v1"
        )
        .await,
        StatusCode::CREATED
    );
    let (s, meta) = e
        .call(
            "GET",
            "/repository/releases/com/acme/lib/maven-metadata.xml",
            Some(&e.admin),
            "",
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(meta.contains("<release>1.0</release>"), "{meta}");

    // Same bytes again is fine; different bytes for a release is not.
    assert_eq!(
        e.put(
            "/repository/releases/com/acme/lib/1.0/lib-1.0.jar",
            "jar-v1"
        )
        .await,
        StatusCode::CREATED
    );
    assert_eq!(
        e.put(
            "/repository/releases/com/acme/lib/1.0/lib-1.0.jar",
            "jar-v2"
        )
        .await,
        StatusCode::CONFLICT
    );

    // Checksums are synthesized for stored files.
    let (s, sha1) = e
        .call(
            "GET",
            "/repository/releases/com/acme/lib/1.0/lib-1.0.jar.sha1",
            Some(&e.admin),
            "",
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(sha1.len(), 40);

    // A pom that disagrees with its path is rejected.
    let bad = POM.replace("com.acme", "com.evil");
    assert_eq!(
        e.put(
            "/repository/releases/com/acme/lib/2.0/lib-2.0.pom",
            &bad.replace("1.0", "2.0")
        )
        .await,
        StatusCode::BAD_REQUEST
    );

    // Deleting the only version removes the metadata.
    for f in ["lib-1.0.pom", "lib-1.0.jar"] {
        let (s, _) = e
            .call(
                "DELETE",
                &format!("/repository/releases/com/acme/lib/1.0/{f}"),
                Some(&e.admin),
                "",
            )
            .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
    }
    let (s, _) = e
        .call(
            "GET",
            "/repository/releases/com/acme/lib/maven-metadata.xml",
            Some(&e.admin),
            "",
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn group_merges_hosted_and_proxied_metadata() {
    let e = setup().await;
    e.put("/repository/releases/com/acme/lib/1.0/lib-1.0.pom", POM)
        .await;
    // Hosted first: the artifact is ours, so upstream's versions stay out.
    let own = "/repository/public/com/acme/lib/";
    let meta = format!("{own}maven-metadata.xml");
    let (_, doc) = e.call("GET", &meta, None, "").await;
    assert!(
        doc.contains("<version>1.0</version>") && !doc.contains("0.9"),
        "{doc}"
    );
    let jar = format!("{own}0.9/lib-0.9.jar");
    assert_eq!(e.call("GET", &jar, None, "").await.0, StatusCode::NOT_FOUND);
    let (s, merged) = e
        .call(
            "GET",
            "/repository/mirror-first/com/acme/lib/maven-metadata.xml",
            None,
            "",
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    for v in [
        "<version>0.8</version>",
        "<version>0.9</version>",
        "<version>1.0</version>",
        "<release>1.0</release>",
    ] {
        assert!(merged.contains(v), "missing {v}:\n{merged}");
    }
    // The checksum describes the merged bytes, not either member's document.
    let (_, sha1) = e
        .call(
            "GET",
            "/repository/mirror-first/com/acme/lib/maven-metadata.xml.sha1",
            None,
            "",
        )
        .await;
    assert_eq!(sha1, hex_sha1(merged.as_bytes()));

    // Artifacts fall through to the proxy.
    let (s, jar) = e
        .call(
            "GET",
            "/repository/mirror-first/com/acme/lib/0.9/lib-0.9.jar",
            None,
            "",
        )
        .await;
    assert_eq!((s, jar.as_str()), (StatusCode::OK, "upstream-jar"));
}

#[tokio::test]
async fn proxy_caches_and_works_offline() {
    let e = setup().await;
    let jar = "/repository/central/com/acme/lib/0.9/lib-0.9.jar";
    assert_eq!(
        e.call("GET", jar, Some(&e.admin), "").await.0,
        StatusCode::OK
    );
    let hits = e.up.hits.load(Ordering::SeqCst);
    assert_eq!(
        e.call("GET", jar, Some(&e.admin), "").await.1,
        "upstream-jar"
    );
    assert_eq!(
        e.up.hits.load(Ordering::SeqCst),
        hits,
        "a release is cached forever"
    );

    // Upstream 404s are remembered (negative cache).
    let missing = "/repository/central/com/acme/nope/1/nope-1.jar";
    assert_eq!(
        e.call("GET", missing, Some(&e.admin), "").await.0,
        StatusCode::NOT_FOUND
    );
    let hits = e.up.hits.load(Ordering::SeqCst);
    assert_eq!(
        e.call("GET", missing, Some(&e.admin), "").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(e.up.hits.load(Ordering::SeqCst), hits);

    // Offline: cached content is served, nothing new is fetched.
    e.svc.net.set_mode(NetworkMode::Offline);
    let hits = e.up.hits.load(Ordering::SeqCst);
    assert_eq!(
        e.call("GET", jar, Some(&e.admin), "").await.1,
        "upstream-jar"
    );
    assert_eq!(
        e.call(
            "GET",
            "/repository/central/com/acme/lib/maven-metadata.xml",
            Some(&e.admin),
            ""
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(e.up.hits.load(Ordering::SeqCst), hits);

    // Through the group, the member that answered is named.
    e.call(
        "GET",
        "/repository/public/com/acme/lib/0.9/lib-0.9.jar",
        Some(&e.admin),
        "",
    )
    .await;
    let c = || "central".to_string();
    use Outcome::*;
    assert_eq!(
        reported(&e),
        [
            (c(), None, Fetch, 200),
            (c(), None, Hit, 200),
            (c(), None, Miss, 404),
            (c(), None, Miss, 404),
            (c(), None, Hit, 200),
            (c(), None, Miss, 404),
            ("public".into(), Some(c()), Hit, 200),
        ]
    );
}

#[tokio::test]
async fn a_trailing_space_cannot_hide_an_artifact() {
    let e = setup().await;
    let jar = "/repository/central/com/acme/lib/0.9/lib-0.9.jar";
    // Some databases would file the 404 of `lib-0.9.jar ` under `lib-0.9.jar`.
    assert_eq!(
        e.call("GET", &format!("{jar}%20"), Some(&e.admin), "")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(e.up.hits.load(Ordering::SeqCst), 0, "not asked upstream");
    let (s, body) = e.call("GET", jar, Some(&e.admin), "").await;
    assert_eq!((s, body.as_str()), (StatusCode::OK, "upstream-jar"));
}

#[tokio::test]
async fn stale_metadata_is_served_when_upstream_fails() {
    let e = setup().await;
    let meta = "/repository/central/com/acme/lib/maven-metadata.xml";
    assert_eq!(
        e.call("GET", meta, Some(&e.admin), "").await.0,
        StatusCode::OK
    );
    // Expire it, then break the upstream.
    expire_cached(&e).await;
    e.up.fail.store(true, Ordering::SeqCst);
    let (s, body) = e.call("GET", meta, Some(&e.admin), "").await;
    assert_eq!(s, StatusCode::OK);
    assert!(body.contains("<version>0.9</version>"));
    // An artifact that was never cached reports the upstream failure.
    let (s, _) = e
        .call(
            "GET",
            "/repository/central/com/acme/lib/0.7/lib-0.7.jar",
            Some(&e.admin),
            "",
        )
        .await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    let outcomes: Vec<_> = reported(&e).into_iter().map(|r| (r.2, r.3)).collect();
    assert_eq!(
        outcomes,
        [
            (Outcome::Fetch, 200),
            (Outcome::Stale, 200),
            (Outcome::Error, 502)
        ]
    );
}

/// What the console was told about each request so far: (repo, via, outcome, status).
fn reported(e: &Env) -> Vec<(String, Option<String>, Outcome, u16)> {
    e.svc
        .events
        .recent_requests()
        .into_iter()
        .map(|r| (r.repo, r.via, r.outcome, r.status))
        .collect()
}

async fn expire_cached(e: &Env) {
    // Move the cached copy's expiry into the past instead of waiting out the 10m TTL.
    let repo = e.svc.repo("central").unwrap();
    let a = e
        .svc
        .db
        .get_asset(repo.id, "com/acme/lib/maven-metadata.xml")
        .await
        .unwrap()
        .unwrap();
    e.svc.db.touch_asset(a.id, Some(1)).await.unwrap();
}

#[tokio::test]
async fn auth_and_token_scopes() {
    let e = setup().await;
    let uri = "/repository/files/a/b.txt";
    // Anonymous write: challenge.
    assert_eq!(
        e.call("PUT", uri, None, "x").await.0,
        StatusCode::UNAUTHORIZED
    );
    // Wrong password.
    assert_eq!(
        e.call("PUT", uri, Some(&basic("admin", "wrong")), "x")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    // Read-only token of an admin cannot write (scope is a ceiling).
    let read = e.token(&["read"]).await;
    assert_eq!(
        e.call("PUT", uri, Some(&format!("Bearer {read}")), "x")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        e.call(
            "GET",
            "/api/admin/repos",
            Some(&format!("Bearer {read}")),
            ""
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // A write token works with Basic (any user name) and Bearer.
    let write = e.token(&["read", "write"]).await;
    assert_eq!(
        e.call("PUT", uri, Some(&basic("admin", &write)), "x")
            .await
            .0,
        StatusCode::CREATED
    );
    assert_eq!(
        e.call("GET", uri, Some(&format!("Bearer {write}")), "")
            .await
            .1,
        "x"
    );
    // Token bound to its owner: another user name is rejected.
    assert_eq!(
        e.call("GET", uri, Some(&basic("mallory", &write)), "")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    // Hosted repo without anonymousRead requires credentials.
    assert_eq!(
        e.call("GET", uri, None, "").await.0,
        StatusCode::UNAUTHORIZED
    );
    // Groups and proxies are read-only.
    assert_eq!(
        e.call(
            "PUT",
            "/repository/public/a/b/1/b-1.jar",
            Some(&e.admin),
            "x"
        )
        .await
        .0,
        StatusCode::METHOD_NOT_ALLOWED
    );
    // Path traversal never resolves.
    assert_eq!(
        e.call("GET", "/repository/files/a/../b.txt", Some(&e.admin), "")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

fn hex_sha1(data: &[u8]) -> String {
    use sha1::Digest;
    hex::encode(sha1::Sha1::digest(data))
}

fn hex_digest<D: sha2::Digest>(data: &[u8]) -> String {
    hex::encode(D::digest(data))
}

/// Every checksum kind Maven asks
/// for is computed from the stored file, and a client-pushed checksum of
/// server-managed metadata is dropped so it can never go stale.
#[tokio::test]
async fn hosted_checksums_describe_stored_bytes() {
    let e = setup().await;
    let base = "/repository/releases/com/acme/lib/";
    e.put(&format!("{base}1.0/lib-1.0.pom"), POM).await;
    assert_eq!(
        e.put(&format!("{base}1.0/lib-1.0.jar"), "hello").await,
        StatusCode::CREATED
    );
    let jar = b"hello";
    for (ext, want) in [
        (
            "sha1",
            "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d".to_string(),
        ),
        ("md5", hex_digest::<md5::Md5>(jar)),
        ("sha256", hex_digest::<sha2::Sha256>(jar)),
        ("sha512", hex_digest::<sha2::Sha512>(jar)),
    ] {
        let got = e.get(&format!("{base}1.0/lib-1.0.jar.{ext}")).await;
        assert_eq!(got, (StatusCode::OK, want), "{ext}");
    }
    let (s, _) = e.get(&format!("{base}1.0/missing.jar.sha1")).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // A stale metadata checksum pushed by the client is not served.
    let meta = format!("{base}maven-metadata.xml");
    assert_eq!(
        e.put(&format!("{meta}.sha1"), "deadbeef").await,
        StatusCode::CREATED
    );
    let (_, doc) = e.get(&meta).await;
    for ext in ["sha1", "md5"] {
        let (s, got) = e.get(&format!("{meta}.{ext}")).await;
        assert_eq!(s, StatusCode::OK);
        let want = match ext {
            "sha1" => hex_sha1(doc.as_bytes()),
            _ => hex_digest::<md5::Md5>(doc.as_bytes()),
        };
        assert_eq!(got, want, "{ext} of the current metadata");
    }

    // An artifact's checksum must describe the stored file.
    assert_eq!(
        e.put(&format!("{base}1.0/lib-1.0.jar.sha1"), "client-sum")
            .await,
        StatusCode::BAD_REQUEST
    );
    let sha1 = "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d";
    let got = e.get(&format!("{base}1.0/lib-1.0.jar.sha1")).await;
    assert_eq!(got, (StatusCode::OK, sha1.to_string()));
}

/// Uploaded checksums are compared with the stored file: a wrong one is a
/// 400, a right one (any of the four kinds, `sha1sum` style too) is accepted
/// and not kept, since the server answers with its own.
#[tokio::test]
async fn uploaded_checksums_must_match_the_stored_file() {
    let e = setup().await;
    let jar = "/repository/releases/com/acme/lib/1.0/lib-1.0.jar";
    assert_eq!(e.put(jar, "hello").await, StatusCode::CREATED);
    let right = [
        ("sha1", hex_sha1(b"hello")),
        ("md5", hex_digest::<md5::Md5>(b"hello")),
        ("sha256", hex_digest::<sha2::Sha256>(b"hello")),
        ("sha512", hex_digest::<sha2::Sha512>(b"hello")),
    ];
    for (ext, sum) in &right {
        let (s, body) = e
            .call(
                "PUT",
                &format!("{jar}.{ext}"),
                Some(&e.admin),
                "0".repeat(sum.len()),
            )
            .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{ext}");
        assert!(body.contains("does not match"), "{body}");
        assert_eq!(
            e.put(&format!("{jar}.{ext}"), sum).await,
            StatusCode::CREATED
        );
    }
    let line = format!("{}  lib-1.0.jar\n", right[0].1.to_uppercase());
    assert_eq!(
        e.put(&format!("{jar}.sha1"), &line).await,
        StatusCode::CREATED
    );
    let stored = e
        .svc
        .db
        .list_assets(e.svc.repo("releases").unwrap().id, "com/")
        .await
        .unwrap();
    assert_eq!(
        stored.iter().map(|a| a.path.as_str()).collect::<Vec<_>>(),
        [
            "com/acme/lib/1.0/lib-1.0.jar",
            "com/acme/lib/maven-metadata.xml"
        ],
        "accepted checksums are not stored"
    );
    for (ext, sum) in &right {
        let got = e.get(&format!("{jar}.{ext}")).await;
        assert_eq!(got, (StatusCode::OK, sum.clone()), "{ext}");
    }

    // A checksum of a file not stored yet cannot be checked and is kept, as before.
    let later = "/repository/releases/com/acme/lib/1.1/lib-1.1.jar.sha1";
    assert_eq!(e.put(later, "unchecked").await, StatusCode::CREATED);
    assert_eq!(
        e.get(later).await,
        (StatusCode::OK, "unchecked".to_string())
    );
}

/// `write.allow: false` on the `snapshot` rule = a release-only push
/// policy; on the `release` rule = snapshot-only. Checksums follow
/// their file. Without overrides both kinds go in.
#[tokio::test]
async fn push_policy_rejects_the_other_kind() {
    let e = setup().await;
    let snap = "com/acme/lib/1.0-SNAPSHOT/lib-1.0-20240101.120000-1.jar";
    let rel = "com/acme/lib/1.0/lib-1.0.jar";
    for repo in ["releases", "rel-only", "snap-only"] {
        let put = |p: &str| format!("/repository/{repo}/{p}");
        let want = |ok: bool| {
            if ok {
                StatusCode::CREATED
            } else {
                StatusCode::BAD_REQUEST
            }
        };
        let (snap_ok, rel_ok) = (repo != "rel-only", repo != "snap-only");
        let (s, body) = e.call("PUT", &put(snap), Some(&e.admin), "s").await;
        assert_eq!(s, want(snap_ok), "{repo} snapshot: {body}");
        if !snap_ok {
            assert!(body.contains("rule \"snapshot\""), "{body}");
        }
        assert_eq!(
            e.put(&put(&format!("{snap}.sha1")), &hex_sha1(b"s")).await,
            want(snap_ok),
            "{repo}"
        );
        assert_eq!(e.put(&put(rel), "r").await, want(rel_ok), "{repo} release");
        let md5 = hex_digest::<md5::Md5>(b"r");
        assert_eq!(
            e.put(&put(&format!("{rel}.md5")), &md5).await,
            want(rel_ok),
            "{repo}"
        );
        // Server-built metadata is not a version, so either policy takes it.
        assert_eq!(
            e.put(&put("com/acme/lib/maven-metadata.xml"), "<metadata/>")
                .await,
            StatusCode::CREATED,
            "{repo}"
        );
    }
}

/// No overwriting snapshots: the `redeploy` rule item, which releases already
/// have by default.
#[tokio::test]
async fn snapshot_overwrite_can_be_denied() {
    let e = setup().await;
    let p = "com/acme/lib/1.0-SNAPSHOT/lib-1.0-SNAPSHOT.jar";
    for (repo, second) in [
        ("releases", StatusCode::CREATED),
        ("snap-fixed", StatusCode::CONFLICT),
    ] {
        let url = format!("/repository/{repo}/{p}");
        assert_eq!(e.put(&url, "v1").await, StatusCode::CREATED);
        assert_eq!(e.put(&url, "v2").await, second, "{repo}");
    }
}

/// Pushes only with a token: `write.requireToken`.
/// A password login gets 401 for those paths; a token works; reads do not care.
#[tokio::test]
async fn token_required_for_push() {
    let e = setup().await;
    let jar = "/repository/token-only/com/acme/lib/1.0/lib-1.0.jar";
    let (s, body) = e.call("PUT", jar, Some(&e.admin), "j").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert!(body.contains("API token"), "{body}");
    let token = basic("admin", &e.token(&["read", "write"]).await);
    assert_eq!(
        e.call("PUT", jar, Some(&token), "j").await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        e.call(
            "PUT",
            &format!("{jar}.sha1"),
            Some(&e.admin),
            hex_sha1(b"j")
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        e.call("PUT", &format!("{jar}.sha1"), Some(&token), hex_sha1(b"j"))
            .await
            .0,
        StatusCode::CREATED
    );
    // Rules left alone (snapshots here) take a password as before.
    let snap = "/repository/token-only/com/acme/lib/1.0-SNAPSHOT/lib-1.0-SNAPSHOT.jar";
    assert_eq!(e.put(snap, "s").await, StatusCode::CREATED);
    assert_eq!(e.get(jar).await, (StatusCode::OK, "j".to_string()));
}

/// `blobs.verify` (REST side) reads every blob back and reports content that
/// no longer hashes to its address, with the assets holding it. It repairs
/// and removes nothing.
#[tokio::test]
async fn verify_job_reports_damaged_blobs() {
    let e = setup().await;
    let base = "/repository/releases/com/acme/lib/1.0/";
    e.put(&format!("{base}lib-1.0.pom"), POM).await;
    e.put(&format!("{base}lib-1.0.jar"), "good-jar").await;
    let verify = || async {
        let (s, body) = e
            .call(
                "POST",
                "/api/admin/blobs/verify?wait=true",
                Some(&e.admin),
                "",
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        let job: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(job["state"], "done", "{job}");
        assert_eq!(job["name"], "blobs.verify");
        job["result"].clone()
    };
    let r = verify().await;
    assert_eq!(
        (r["corrupt"].as_u64(), r["missing"].as_u64()),
        (Some(0), Some(0)),
        "{r}"
    );
    let scanned = r["scanned"].as_u64().unwrap();
    assert!(scanned >= 3, "{r}"); // pom, jar, metadata

    // Damage the jar's content behind the server's back.
    let sha = hex_digest::<sha2::Sha256>(b"good-jar");
    let file = e
        ._dir
        .path()
        .join("blobs")
        .join(&sha[..2])
        .join(&sha[2..4])
        .join(&sha);
    let mut perm = std::fs::metadata(&file).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    std::fs::set_permissions(&file, perm).unwrap();
    std::fs::write(&file, "bad-jar").unwrap();

    let r = verify().await;
    assert_eq!(
        (r["scanned"].as_u64(), r["corrupt"].as_u64()),
        (Some(scanned), Some(1)),
        "{r}"
    );
    let bad = &r["bad"][0];
    assert_eq!(bad["sha256"], sha.as_str());
    assert_eq!(
        bad["actual"],
        hex_digest::<sha2::Sha256>(b"bad-jar").as_str()
    );
    assert_eq!(
        bad["assets"],
        serde_json::json!(["releases/com/acme/lib/1.0/lib-1.0.jar"])
    );
    // Reported only: the asset and its (damaged) content are still there.
    assert_eq!(
        e.get(&format!("{base}lib-1.0.jar")).await,
        (StatusCode::OK, "bad-jar".to_string())
    );

    std::fs::remove_file(&file).unwrap();
    let r = verify().await;
    assert_eq!(
        (r["corrupt"].as_u64(), r["missing"].as_u64()),
        (Some(0), Some(1)),
        "{r}"
    );
    assert!(r["bad"][0]["actual"].is_null(), "{r}");

    let audit = e.svc.db.recent_audit(20).await.unwrap();
    assert!(audit.iter().any(|a| a.action == "blobs.verify"), "audited");
}

/// A group's merged metadata has checksums of the merged bytes.
#[tokio::test]
async fn group_checksums_describe_merged_bytes() {
    let e = setup().await;
    e.put("/repository/releases/com/acme/lib/1.0/lib-1.0.pom", POM)
        .await;
    let meta = "/repository/mirror-first/com/acme/lib/maven-metadata.xml";
    let (_, merged) = e.call("GET", meta, None, "").await;
    assert!(merged.contains("<version>0.9</version>") && merged.contains("<version>1.0</version>"));
    for (ext, want) in [
        ("sha1", hex_sha1(merged.as_bytes())),
        ("md5", hex_digest::<md5::Md5>(merged.as_bytes())),
        ("sha256", hex_digest::<sha2::Sha256>(merged.as_bytes())),
        ("sha512", hex_digest::<sha2::Sha512>(merged.as_bytes())),
    ] {
        let got = e.call("GET", &format!("{meta}.{ext}"), None, "").await;
        assert_eq!(got, (StatusCode::OK, want), "{ext}");
    }
    // Artifact checksums come from the member that has the file.
    let sum = "/repository/public/com/acme/lib/1.0/lib-1.0.pom.sha1";
    let got = e.call("GET", sum, None, "").await;
    assert_eq!(got, (StatusCode::OK, hex_sha1(POM.as_bytes())));
}

/// A proxied checksum is cached
/// as long as the file it describes.
#[tokio::test]
async fn proxied_checksums_follow_their_file_ttl() {
    let e = setup().await;
    let base = "/repository/central/com/acme/lib/";
    for p in [
        "0.9/lib-0.9.jar",
        "0.9/lib-0.9.jar.sha1",
        "maven-metadata.xml",
        "maven-metadata.xml.sha1",
    ] {
        let (s, _) = e
            .call("GET", &format!("{base}{p}"), Some(&e.admin), "")
            .await;
        assert_eq!(s, StatusCode::OK, "{p}");
    }
    let (s, sum) = e
        .call(
            "GET",
            &format!("{base}0.9/lib-0.9.jar.sha1"),
            Some(&e.admin),
            "",
        )
        .await;
    assert_eq!((s, sum.as_str()), (StatusCode::OK, "upstream-jar-sha1"));
    let repo = e.svc.repo("central").unwrap();
    let expires = |p: &'static str| {
        let (svc, id) = (e.svc.clone(), repo.id);
        async move {
            let a = svc.db.get_asset(id, p).await.unwrap().unwrap();
            a.expires_at.is_some()
        }
    };
    assert!(!expires("com/acme/lib/0.9/lib-0.9.jar").await);
    assert!(
        !expires("com/acme/lib/0.9/lib-0.9.jar.sha1").await,
        "a release checksum never expires"
    );
    assert!(expires("com/acme/lib/maven-metadata.xml").await);
    assert!(
        expires("com/acme/lib/maven-metadata.xml.sha1").await,
        "a metadata checksum expires with it"
    );
}

/// A POM is read into memory to be checked, so it has a size limit.
#[tokio::test]
async fn an_oversized_pom_is_refused() {
    let e = setup().await;
    let big = format!("{POM}{}", " ".repeat(17 << 20));
    let uri = "/repository/releases/com/acme/lib/1.0/lib-1.0.pom";
    assert_eq!(e.put(uri, &big).await, StatusCode::BAD_REQUEST);
}
