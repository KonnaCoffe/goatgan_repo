//! Repository visibility (public, hidden, private) and disabling
//! (docs/architecture.md 3.4), end to end over HTTP.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use futures::{SinkExt, StreamExt};
use goatgan_server::config::Config;
use reqwest::Method;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const DISABLED: &str = "repository is disabled";
const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";

const REPOS: &str = r#"
  - { name: files-public, format: raw, kind: hosted, anonymousRead: true }
  - { name: files-hidden, format: raw, kind: hosted, visibility: hidden }
  - { name: files-private, format: raw, kind: hosted, anonymousRead: false }
  - { name: files-default, format: raw, kind: hosted }
  - name: files-group
    format: raw
    kind: group
    anonymousRead: true
    group: { members: [files-hidden, files-private, files-public] }
  - { name: files-outer, format: raw, kind: group, visibility: public, group: { members: [files-group] } }
  - { name: npm-open, format: npm, kind: hosted, visibility: public }
  - { name: npm-hidden, format: npm, kind: hosted, visibility: hidden }
  - name: npm-all
    format: npm
    kind: group
    anonymousRead: true
    group: { members: [npm-open, npm-hidden] }
  - { name: cargo-open, format: cargo, kind: hosted, anonymousRead: true }
  - { name: cargo-hidden, format: cargo, kind: hosted, visibility: hidden }
  - { name: cargo-private, format: cargo, kind: hosted }
  - name: cargo-all
    format: cargo
    kind: group
    anonymousRead: true
    group: { members: [cargo-open, cargo-hidden, cargo-private] }
  - { name: maven-a, format: maven2, kind: hosted, anonymousRead: true }
  - { name: maven-b, format: maven2, kind: hosted, anonymousRead: true }
  - { name: maven-all, format: maven2, kind: group, anonymousRead: true, group: { members: [maven-a, maven-b] } }
  - { name: nuget, format: nuget, kind: hosted, anonymousRead: true }
  - { name: docker-open, format: docker, kind: hosted, anonymousRead: true }
  - { name: docker-hidden, format: docker, kind: hosted, visibility: hidden }
  - { name: docker-all, format: docker, kind: group, anonymousRead: true, group: { members: [docker-hidden] } }
"#;

struct Env {
    base: String,
    http: reqwest::Client,
    admin: String,
    svc: Arc<goatgan_server::service::Service>,
    cfg: Config,
    upstream_hits: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
    dir: tempfile::TempDir,
}

/// An upstream that has every path, counting requests.
async fn fake_upstream(hits: Arc<AtomicUsize>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let hits = hits.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            format!("upstream {}", uri.path())
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn serve(
    cfg: &Config,
) -> (
    String,
    Arc<goatgan_server::service::Service>,
    tokio::task::JoinHandle<()>,
) {
    let svc = goatgan_server::build(cfg).await.unwrap();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc.clone(), cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, svc, server)
}

fn basic(user: &str, password: &str) -> String {
    format!("Basic {}", B64.encode(format!("{user}:{password}")))
}

async fn setup() -> Env {
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let upstream = fake_upstream(upstream_hits.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r#"
data: {{ dir: '{data}' }}
server: {{ baseUrl: "http://goatgan.test" }}
network: {{ mode: online }}
repositories:
{REPOS}
  - {{ name: files-proxy, format: raw, kind: proxy, anonymousRead: true, proxy: {{ url: "{upstream}" }} }}
  - {{ name: files-mirror, format: raw, kind: group, anonymousRead: true, group: {{ members: [files-proxy, files-public] }} }}
"#,
        data = dir.path().display(),
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let (base, svc, server) = serve(&cfg).await;
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let password = ADMIN_PASSWORD.to_string();
    Env {
        base,
        http: reqwest::Client::new(),
        admin: basic("admin", password.trim()),
        svc,
        cfg,
        upstream_hits,
        server,
        dir,
    }
}

struct Resp {
    status: u16,
    body: Vec<u8>,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.text()))
    }
}

impl Env {
    /// Stops the server and starts it again on the same data.
    async fn restart(&mut self) {
        self.server.abort();
        let (base, svc, server) = serve(&self.cfg).await;
        (self.base, self.svc, self.server) = (base, svc, server);
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        auth: Option<&str>,
        headers: &[(&str, &str)],
        body: impl Into<reqwest::Body>,
    ) -> Resp {
        let mut req = self
            .http
            .request(
                method.parse::<Method>().unwrap(),
                format!("{}{path}", self.base),
            )
            .body(body);
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let r = req.send().await.unwrap();
        Resp {
            status: r.status().as_u16(),
            body: r.bytes().await.unwrap().to_vec(),
        }
    }

    #[track_caller]
    fn check(what: String, r: Resp, want: u16) -> Resp {
        assert_eq!(r.status, want, "{what}: {}", r.text());
        r
    }

    async fn want(
        &self,
        method: &str,
        path: &str,
        auth: Option<&str>,
        body: impl Into<reqwest::Body>,
        status: u16,
    ) -> Resp {
        let r = self.call(method, path, auth, &[], body).await;
        Self::check(format!("{method} {path}"), r, status)
    }

    async fn anon(&self, path: &str, status: u16) -> Resp {
        self.want("GET", path, None, "", status).await
    }

    async fn get(&self, path: &str, auth: &str, status: u16) -> Resp {
        self.want("GET", path, Some(auth), "", status).await
    }

    async fn put(&self, path: &str, body: impl Into<reqwest::Body>) {
        let r = self.call("PUT", path, Some(&self.admin), &[], body).await;
        assert!(
            matches!(r.status, 200 | 201),
            "PUT {path}: {} {}",
            r.status,
            r.text()
        );
    }

    async fn admin_json(&self, method: &str, path: &str, body: Value, status: u16) -> Resp {
        let r = self
            .call(
                method,
                path,
                Some(&self.admin),
                &[("content-type", "application/json")],
                body.to_string(),
            )
            .await;
        Self::check(format!("{method} {path} {body}"), r, status)
    }

    async fn set_active(&self, repo: &str, active: bool) {
        let r = self
            .admin_json(
                "PUT",
                &format!("/api/admin/repos/{repo}/active"),
                json!({ "active": active }),
                200,
            )
            .await;
        assert_eq!(r.json()["active"], active);
    }

    async fn view(&self, repo: &str) -> Value {
        self.get(&format!("/api/admin/repos/{repo}"), &self.admin, 200)
            .await
            .json()
    }

    /// A signed-in user with the `reader` role.
    async fn reader(&self) -> String {
        self.admin_json(
            "POST",
            "/api/admin/users",
            json!({ "username": "rita", "password": "reader-password-1", "role": "reader" }),
            201,
        )
        .await;
        basic("rita", "reader-password-1")
    }

    async fn publish_npm(&self, repo: &str, name: &str) {
        let tarball = format!("TARBALL {name}");
        let file = format!("{name}-1.0.0.tgz");
        let doc = json!({
            "_id": name, "name": name, "description": "demo package",
            "dist-tags": { "latest": "1.0.0" },
            "versions": { "1.0.0": {
                "name": name, "version": "1.0.0", "description": "demo package",
                "dist": { "tarball": format!("http://localhost/ignored/{file}") },
            }},
            "_attachments": { file: {
                "content_type": "application/octet-stream", "length": tarball.len(),
                "data": B64.encode(&tarball),
            }},
        });
        self.put(&format!("/repository/{repo}/{name}"), doc.to_string())
            .await;
    }

    /// Package names `npm search` of `repo` answers with.
    async fn npm_search(&self, repo: &str, auth: Option<&str>) -> Vec<String> {
        let path = format!("/repository/{repo}/-/v1/search?text=pkg");
        let v = self.want("GET", &path, auth, "", 200).await.json();
        let names: Vec<String> = v["objects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["package"]["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(v["total"], names.len(), "{repo}: {v}");
        names
    }

    async fn publish_crate(&self, repo: &str, name: &str) {
        let meta = json!({
            "name": name, "vers": "1.0.0", "deps": [], "features": {}, "authors": [],
            "description": "demo crate", "license": "MIT", "links": null,
        })
        .to_string();
        // Publish checks for the gzip magic.
        let mut krate = vec![0x1f, 0x8b];
        krate.extend_from_slice(name.as_bytes());
        let mut body = Vec::new();
        body.extend_from_slice(&(meta.len() as u32).to_le_bytes());
        body.extend_from_slice(meta.as_bytes());
        body.extend_from_slice(&(krate.len() as u32).to_le_bytes());
        body.extend_from_slice(&krate);
        self.put(&format!("/repository/{repo}/api/v1/crates/new"), body)
            .await;
    }

    async fn cargo_search(&self, repo: &str, auth: Option<&str>) -> Vec<String> {
        let path = format!("/repository/{repo}/api/v1/crates?q=crate");
        let v = self.want("GET", &path, auth, "", 200).await.json();
        let names: Vec<String> = v["crates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(v["meta"]["total"], names.len(), "{repo}: {v}");
        names
    }

    /// Pushes an image of one config blob; returns the blob and manifest digests.
    async fn push_image(&self, name: &str) -> (String, String) {
        let config = format!(r#"{{"os":"linux","from":"{name}"}}"#);
        let blob = format!("sha256:{}", hex::encode(Sha256::digest(config.as_bytes())));
        self.want(
            "POST",
            &format!("/v2/{name}/blobs/uploads/?digest={blob}"),
            Some(&self.admin),
            config.clone(),
            201,
        )
        .await;
        let manifest = json!({
            "schemaVersion": 2, "mediaType": OCI_MANIFEST,
            "config": { "mediaType": "application/vnd.oci.image.config.v1+json", "digest": blob, "size": config.len() },
            "layers": [],
        })
        .to_string();
        let digest = format!(
            "sha256:{}",
            hex::encode(Sha256::digest(manifest.as_bytes()))
        );
        let r = self
            .call(
                "PUT",
                &format!("/v2/{name}/manifests/1"),
                Some(&self.admin),
                &[("content-type", OCI_MANIFEST)],
                manifest,
            )
            .await;
        Self::check(format!("push {name}"), r, 201);
        (blob, digest)
    }

    /// A registry token for `scope`, as `Bearer ...`.
    async fn registry_token(&self, auth: Option<&str>, scope: &str) -> String {
        let r = self
            .want("GET", &format!("/v2/token?scope={scope}"), auth, "", 200)
            .await;
        format!("Bearer {}", r.json()["token"].as_str().unwrap())
    }

    async fn audit_actions(&self, repo: &str) -> Vec<String> {
        self.svc
            .db
            .recent_audit(500)
            .await
            .unwrap()
            .into_iter()
            .filter(|a| {
                a.target == repo && matches!(a.action.as_str(), "repo.disable" | "repo.enable")
            })
            .map(|a| a.action)
            .collect()
    }

    /// Asserts that `repo`'s content request is refused as disabled.
    async fn refused(&self, method: &str, path: &str, auth: Option<&str>, body: &str) {
        let r = self.call(method, path, auth, &[], body.to_string()).await;
        assert_eq!(r.status, 403, "{method} {path}: {}", r.text());
        if method != "HEAD" {
            assert!(r.text().contains(DISABLED), "{method} {path}: {}", r.text());
        }
    }
}

#[tokio::test]
async fn old_anonymous_read_settings_keep_their_meaning() {
    let mut e = setup().await;
    for repo in [
        "files-public",
        "files-hidden",
        "files-private",
        "files-default",
    ] {
        e.put(&format!("/repository/{repo}/a.txt"), repo.to_string())
            .await;
    }

    let settings = |v: Value| v["settings"].clone();
    assert_eq!(
        settings(e.view("files-public").await),
        json!({ "anonymousRead": true })
    );
    assert_eq!(
        settings(e.view("files-hidden").await),
        json!({ "anonymousRead": true, "visibility": "hidden" })
    );
    for repo in ["files-private", "files-default"] {
        assert_eq!(
            settings(e.view(repo).await),
            json!({ "anonymousRead": false }),
            "{repo}"
        );
    }
    let list = e.get("/api/admin/repos", &e.admin, 200).await.json();
    let summary = |name: &str| {
        let r = list
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == name)
            .unwrap();
        (
            r["settings"]["anonymousRead"].clone(),
            r["settings"]["visibility"].clone(),
            r["active"].clone(),
        )
    };
    assert_eq!(
        summary("files-public"),
        (json!(true), json!("public"), json!(true))
    );
    assert_eq!(
        summary("files-hidden"),
        (json!(true), json!("hidden"), json!(true))
    );
    assert_eq!(
        summary("files-private"),
        (json!(false), json!("private"), json!(true))
    );

    // `config_json` as releases before visibility wrote it.
    for (repo, stored) in [
        ("files-public", r#"{"anonymousRead":false}"#),
        ("files-private", r#"{"anonymousRead":true}"#),
        ("files-hidden", "{}"),
    ] {
        let id = e.svc.repo(repo).unwrap().id;
        e.svc.db.update_repo_config(id, stored).await.unwrap();
    }
    e.restart().await;
    e.anon("/repository/files-public/a.txt", 401).await;
    e.anon("/repository/files-private/a.txt", 200).await;
    e.anon("/repository/files-hidden/a.txt", 401).await;
    assert_eq!(
        settings(e.view("files-private").await),
        json!({ "anonymousRead": true })
    );
}

#[test]
fn contradicting_visibility_in_the_config_file_is_refused() {
    let repo = |keys: &str| {
        serde_yaml::from_str::<Config>(&format!(
            "repositories:\n  - {{ name: a, format: raw, kind: hosted, {keys} }}\n"
        ))
    };
    for bad in [
        "anonymousRead: false, visibility: public",
        "anonymousRead: false, visibility: hidden",
        "anonymousRead: true, visibility: private",
    ] {
        let err = repo(bad).unwrap_err().to_string();
        assert!(err.contains("contradicts"), "{bad}: {err}");
    }
    assert!(repo("visibility: secret").is_err());
    for ok in [
        "anonymousRead: true, visibility: hidden",
        "anonymousRead: true, visibility: public",
        "anonymousRead: false, visibility: private",
        "visibility: private",
    ] {
        repo(ok).unwrap_or_else(|err| panic!("{ok}: {err}"));
    }
}

#[tokio::test]
async fn settings_api_takes_old_and_new_input() {
    let e = setup().await;
    let repo = "/api/admin/repos/files-default";
    e.put("/repository/files-default/a.txt", "x").await;
    let file = "/repository/files-default/a.txt";
    for (input, shown, anonymous) in [
        (
            json!({ "anonymousRead": true }),
            json!({ "anonymousRead": true }),
            200,
        ),
        (json!({}), json!({ "anonymousRead": false }), 401),
        (
            json!({ "visibility": "hidden" }),
            json!({ "anonymousRead": true, "visibility": "hidden" }),
            200,
        ),
        (
            json!({ "visibility": "public" }),
            json!({ "anonymousRead": true }),
            200,
        ),
        (
            json!({ "visibility": "private" }),
            json!({ "anonymousRead": false }),
            401,
        ),
        (
            json!({ "anonymousRead": true, "visibility": "hidden" }),
            json!({ "anonymousRead": true, "visibility": "hidden" }),
            200,
        ),
        (
            json!({ "anonymousRead": false }),
            json!({ "anonymousRead": false }),
            401,
        ),
    ] {
        let r = e.admin_json("PUT", repo, input.clone(), 200).await;
        assert_eq!(r.json()["settings"], shown, "{input}");
        e.anon(file, anonymous).await;
    }
    // What GET shows can be sent back unchanged.
    e.admin_json("PUT", repo, json!({ "visibility": "hidden" }), 200)
        .await;
    let shown = e.view("files-default").await["settings"].clone();
    let r = e.admin_json("PUT", repo, shown.clone(), 200).await;
    assert_eq!(r.json()["settings"], shown);
    // A contradiction changes nothing.
    let r = e
        .admin_json(
            "PUT",
            repo,
            json!({ "anonymousRead": false, "visibility": "hidden" }),
            400,
        )
        .await;
    assert!(r.text().contains("contradicts"), "{}", r.text());
    e.admin_json("PUT", repo, json!({ "visibility": "secret" }), 400)
        .await;
    assert_eq!(e.view("files-default").await["settings"], shown);

    let r = e
        .admin_json(
            "POST",
            "/api/admin/repos",
            json!({ "name": "new-hidden", "format": "raw", "kind": "hosted", "settings": { "visibility": "hidden" } }),
            201,
        )
        .await;
    assert_eq!(r.json()["settings"]["visibility"], "hidden");
    assert_eq!(r.json()["active"], true);
}

#[tokio::test]
async fn public_and_hidden_read_without_credentials_private_does_not() {
    let e = setup().await;
    let reader = e.reader().await;
    for (repo, anonymous) in [
        ("files-public", 200),
        ("files-hidden", 200),
        ("files-private", 401),
        ("files-default", 401),
    ] {
        let path = format!("/repository/{repo}/a.txt");
        e.put(&path, repo.to_string()).await;
        e.want("GET", &path, None, "", anonymous).await;
        e.want("HEAD", &path, None, "", anonymous).await;
        assert_eq!(e.get(&path, &reader, 200).await.text(), repo);
        e.want("PUT", &path, None, "x", 401).await;
        e.want("PUT", &path, Some(&reader), "x", 403).await;
        e.want("DELETE", &path, None, "", 401).await;
    }
}

#[tokio::test]
async fn anonymous_callers_cannot_tell_private_repositories_from_missing_ones() {
    let e = setup().await;
    let reader = e.reader().await;
    e.put("/repository/files-private/a.txt", "a").await;
    let unseen = |repo: &'static str| {
        let e = &e;
        async move {
            for method in ["GET", "HEAD", "PUT", "DELETE"] {
                let path = format!("/repository/{repo}/a.txt");
                e.want(method, &path, None, "x", 401).await;
            }
            for path in [
                format!("/api/browse/repos/{repo}"),
                format!("/api/browse/repos/{repo}/tree"),
                format!("/v2/{repo}/app/manifests/1"),
            ] {
                e.anon(&path, 401).await;
            }
        }
    };
    unseen("files-private").await;
    unseen("no-such-repo").await;
    e.set_active("files-private", false).await;
    unseen("files-private").await;

    // Signed-in callers are told what is missing or disabled.
    e.get("/repository/no-such-repo/a.txt", &reader, 404).await;
    e.get("/api/browse/repos/no-such-repo", &reader, 404).await;
    e.get("/v2/no-such-repo/app/manifests/1", &reader, 404)
        .await;
    e.refused("GET", "/repository/files-private/a.txt", Some(&reader), "")
        .await;
}

#[tokio::test]
async fn searches_leave_hidden_repositories_out_for_anonymous_callers() {
    let e = setup().await;
    let reader = e.reader().await;
    e.publish_npm("npm-open", "open-pkg").await;
    e.publish_npm("npm-hidden", "hidden-pkg").await;

    assert_eq!(e.npm_search("npm-open", None).await, ["open-pkg"]);
    assert_eq!(e.npm_search("npm-hidden", None).await, [""; 0]);
    assert_eq!(
        e.npm_search("npm-hidden", Some(&reader)).await,
        ["hidden-pkg"]
    );
    assert_eq!(e.npm_search("npm-all", None).await, ["open-pkg"]);
    assert_eq!(
        e.npm_search("npm-all", Some(&reader)).await,
        ["open-pkg", "hidden-pkg"]
    );
    // Knowing the name still reads it, directly and through the group.
    for repo in ["npm-hidden", "npm-all"] {
        e.anon(&format!("/repository/{repo}/hidden-pkg"), 200).await;
        e.anon(
            &format!("/repository/{repo}/hidden-pkg/-/hidden-pkg-1.0.0.tgz"),
            200,
        )
        .await;
    }

    e.publish_crate("cargo-open", "open-crate").await;
    e.publish_crate("cargo-hidden", "hidden-crate").await;
    e.publish_crate("cargo-private", "private-crate").await;
    assert_eq!(e.cargo_search("cargo-open", None).await, ["open-crate"]);
    assert_eq!(e.cargo_search("cargo-hidden", None).await, [""; 0]);
    assert_eq!(
        e.cargo_search("cargo-hidden", Some(&reader)).await,
        ["hidden-crate"]
    );
    // A public cargo group keeps showing its private members (Cargo sends no
    // token here), but not the hidden ones.
    assert_eq!(
        e.cargo_search("cargo-all", None).await,
        ["open-crate", "private-crate"]
    );
    assert_eq!(
        e.cargo_search("cargo-all", Some(&reader)).await,
        ["open-crate", "hidden-crate", "private-crate"]
    );
    // Owners are account names, shown only to signed-in readers.
    let owners = "/repository/cargo-open/api/v1/crates/open-crate/owners";
    e.anon(owners, 401).await;
    e.get(owners, &reader, 200).await;
    e.anon("/repository/cargo-hidden/hi/dd/hidden-crate", 200)
        .await;
    e.anon("/repository/cargo-all/hi/dd/hidden-crate", 200)
        .await;
}

#[tokio::test]
async fn a_disabled_repository_refuses_every_request() {
    let e = setup().await;
    let reader = e.reader().await;
    e.put("/repository/files-public/a.txt", "a").await;
    e.publish_npm("npm-open", "open-pkg").await;
    e.publish_crate("cargo-open", "open-crate").await;
    e.anon("/repository/nuget/index.json", 200).await;
    // A web login started before the repository went away.
    let web = e
        .want("POST", "/repository/npm-open/-/v1/login", None, "{}", 200)
        .await
        .json();
    let path_of = |url: &Value| url.as_str().unwrap().replace("http://goatgan.test", "");
    let (login_url, done_url) = (path_of(&web["loginUrl"]), path_of(&web["doneUrl"]));

    for repo in [
        "files-public",
        "npm-open",
        "cargo-open",
        "nuget",
        "files-group",
    ] {
        e.set_active(repo, false).await;
    }
    let admin = e.admin.clone();
    for auth in [None, Some(reader.as_str()), Some(admin.as_str())] {
        for method in ["GET", "HEAD", "PUT", "DELETE"] {
            e.refused(method, "/repository/files-public/a.txt", auth, "x")
                .await;
        }
        e.refused("GET", "/repository/files-public/missing", auth, "")
            .await;
        e.refused("GET", "/repository/files-group/a.txt", auth, "")
            .await;
        e.refused("GET", "/repository/npm-open/open-pkg", auth, "")
            .await;
        e.refused("GET", "/repository/npm-open/-/whoami", auth, "")
            .await;
        e.refused("GET", "/repository/npm-open/-/v1/search?text=pkg", auth, "")
            .await;
        e.refused("GET", "/repository/cargo-open/config.json", auth, "")
            .await;
        e.refused(
            "GET",
            "/repository/cargo-open/api/v1/crates?q=crate",
            auth,
            "",
        )
        .await;
        e.refused(
            "GET",
            "/repository/cargo-open/api/v1/crates/open-crate/owners",
            auth,
            "",
        )
        .await;
        e.refused("GET", "/repository/nuget/index.json", auth, "")
            .await;
    }
    let password = r#"{"name":"rita","password":"reader-password-1"}"#;
    e.refused(
        "PUT",
        "/repository/npm-open/-/user/org.couchdb.user:rita",
        None,
        password,
    )
    .await;
    e.refused("POST", "/repository/npm-open/-/v1/login", None, "{}")
        .await;
    e.refused("PUT", "/repository/npm-open/-/v1/login", None, "{}")
        .await;
    e.refused("GET", &done_url, None, "").await;
    let r = e
        .call(
            "POST",
            &login_url,
            None,
            &[("x-requested-with", "goatgan")],
            r#"{"username":"rita","password":"reader-password-1"}"#,
        )
        .await;
    assert_eq!(r.status, 403, "{}", r.text());
    assert!(r.text().contains(DISABLED));
    e.refused("GET", &login_url, None, "").await;
    assert!(
        e.svc.db.list_tokens().await.unwrap().is_empty(),
        "no token was handed out"
    );

    for repo in [
        "files-public",
        "npm-open",
        "cargo-open",
        "nuget",
        "files-group",
    ] {
        e.set_active(repo, true).await;
    }
    assert_eq!(
        e.anon("/repository/files-public/a.txt", 200).await.text(),
        "a"
    );
    e.anon("/repository/files-group/a.txt", 200).await;
    e.anon("/repository/nuget/index.json", 200).await;
    assert_eq!(e.npm_search("npm-open", None).await, ["open-pkg"]);
}

#[tokio::test]
async fn a_group_does_not_read_disabled_members() {
    let e = setup().await;
    e.put("/repository/files-hidden/a.txt", "hidden").await;
    e.put("/repository/files-public/a.txt", "public").await;
    let read = |path: &'static str| {
        let e = &e;
        async move { e.anon(path, 200).await.text() }
    };
    assert_eq!(read("/repository/files-group/a.txt").await, "hidden");
    e.set_active("files-hidden", false).await;
    assert_eq!(read("/repository/files-group/a.txt").await, "public");
    assert_eq!(read("/repository/files-outer/a.txt").await, "public");
    e.set_active("files-public", false).await;
    e.anon("/repository/files-group/a.txt", 404).await;
    e.set_active("files-public", true).await;
    // A disabled group in the middle takes its members with it.
    e.set_active("files-group", false).await;
    e.anon("/repository/files-outer/a.txt", 404).await;

    // A disabled proxy member is neither asked nor read from its cache.
    assert_eq!(
        read("/repository/files-mirror/cached.txt").await,
        "upstream /cached.txt"
    );
    e.set_active("files-proxy", false).await;
    let hits = e.upstream_hits.load(Ordering::SeqCst);
    e.anon("/repository/files-mirror/cached.txt", 404).await;
    e.anon("/repository/files-mirror/other.txt", 404).await;
    assert_eq!(e.upstream_hits.load(Ordering::SeqCst), hits);
    assert_eq!(read("/repository/files-mirror/a.txt").await, "public");

    // Merged metadata and its checksum describe the active members only.
    for (repo, version) in [("maven-a", "1.0"), ("maven-b", "2.0")] {
        e.put(
            &format!("/repository/{repo}/com/acme/lib/{version}/lib-{version}.pom"),
            format!("<project><groupId>com.acme</groupId><artifactId>lib</artifactId><version>{version}</version></project>"),
        )
        .await;
    }
    let meta = "/repository/maven-all/com/acme/lib/maven-metadata.xml";
    let both = e.anon(meta, 200).await.text();
    assert!(
        both.contains("<version>1.0</version>") && both.contains("<version>2.0</version>"),
        "{both}"
    );
    e.set_active("maven-b", false).await;
    let one = e.anon(meta, 200).await.text();
    assert!(
        one.contains("<version>1.0</version>") && !one.contains("2.0"),
        "{one}"
    );
    let sha = e.anon(&format!("{meta}.sha256"), 200).await.text();
    assert_eq!(sha.trim(), hex::encode(Sha256::digest(one.as_bytes())));
    e.anon("/repository/maven-all/com/acme/lib/2.0/lib-2.0.pom", 404)
        .await;

    e.publish_npm("npm-open", "open-pkg").await;
    e.publish_npm("npm-hidden", "hidden-pkg").await;
    e.publish_crate("cargo-open", "open-crate").await;
    e.publish_crate("cargo-private", "private-crate").await;
    e.set_active("npm-open", false).await;
    e.set_active("cargo-open", false).await;
    let admin = e.admin.clone();
    assert_eq!(e.npm_search("npm-all", Some(&admin)).await, ["hidden-pkg"]);
    e.anon("/repository/npm-all/open-pkg", 404).await;
    assert_eq!(e.cargo_search("cargo-all", None).await, ["private-crate"]);
    e.anon("/repository/cargo-all/op/en/open-crate", 404).await;
}

#[tokio::test]
async fn docker_visibility_and_disabling() {
    let e = setup().await;
    let (blob, digest) = e.push_image("docker-hidden/app").await;
    e.push_image("docker-open/base").await;
    // A signature of the pushed image, for the referrers list.
    let signature = json!({
        "schemaVersion": 2, "mediaType": OCI_MANIFEST,
        "artifactType": "application/vnd.test.signature",
        "config": { "mediaType": "application/vnd.oci.empty.v1+json", "digest": blob, "size": 1 },
        "layers": [],
        "subject": { "mediaType": OCI_MANIFEST, "digest": digest, "size": 1 },
    });
    let r = e
        .call(
            "PUT",
            "/v2/docker-hidden/app/manifests/sig",
            Some(&e.admin),
            &[("content-type", OCI_MANIFEST)],
            signature.to_string(),
        )
        .await;
    Env::check("push signature".into(), r, 201);

    // Hidden pulls like public: an anonymous token, directly or through a group.
    let anonymous = e
        .registry_token(None, "repository:docker-hidden/app:pull")
        .await;
    for name in ["docker-hidden/app", "docker-all/app"] {
        e.anon(&format!("/v2/{name}/manifests/1"), 200).await;
        e.get(&format!("/v2/{name}/tags/list"), &anonymous, 200)
            .await;
    }
    let referrers = format!("/v2/docker-all/app/referrers/{digest}");
    assert_eq!(
        e.anon(&referrers, 200).await.json()["manifests"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let mount = |image: &str| {
        format!("/v2/docker-open/{image}/blobs/uploads/?mount={blob}&from=docker-hidden/app")
    };
    e.set_active("docker-hidden", false).await;
    let admin = e.admin.clone();
    for auth in [None, Some(admin.as_str()), Some(anonymous.as_str())] {
        for path in [
            "/v2/docker-hidden/app/manifests/1".to_string(),
            format!("/v2/docker-hidden/app/blobs/{blob}"),
            "/v2/docker-hidden/app/tags/list".to_string(),
            format!("/v2/docker-hidden/app/referrers/{digest}"),
        ] {
            let r = e.want("GET", &path, auth, "", 403).await;
            assert_eq!(r.json()["errors"][0]["code"], "DENIED", "{path}");
            assert!(r.text().contains(DISABLED));
        }
    }
    e.refused(
        "POST",
        "/v2/docker-hidden/app/blobs/uploads/",
        Some(&admin),
        "",
    )
    .await;
    // The group no longer finds the member's content.
    e.anon("/v2/docker-all/app/manifests/1", 404).await;
    e.anon(&format!("/v2/docker-all/app/manifests/{digest}"), 404)
        .await;
    e.anon(&format!("/v2/docker-all/app/blobs/{blob}"), 404)
        .await;
    assert_eq!(e.anon(&referrers, 200).await.json()["manifests"], json!([]));
    // Nothing is mounted from it: the client has to upload instead.
    e.want("POST", &mount("one"), Some(&admin), "", 202).await;
    // A token asked for meanwhile carries no access to it.
    let meanwhile = e
        .registry_token(Some(&admin), "repository:docker-hidden/app:pull,push")
        .await;

    e.set_active("docker-hidden", true).await;
    e.get("/v2/docker-hidden/app/manifests/1", &meanwhile, 403)
        .await;
    e.want("POST", &mount("two"), Some(&admin), "", 201).await;
    e.anon("/v2/docker-all/app/manifests/1", 200).await;

    // On the repository's own host, the whole registry API is refused.
    e.admin_json(
        "PUT",
        "/api/admin/repos/docker-hidden",
        json!({ "visibility": "hidden", "docker": { "domain": "registry.test" } }),
        200,
    )
    .await;
    let on_domain = [("host", "registry.test")];
    let r = e.call("GET", "/v2/", None, &on_domain, "").await;
    Env::check("ping".into(), r, 401);
    e.set_active("docker-hidden", false).await;
    for path in [
        "/v2/",
        "/v2/token?scope=repository%3Aapp%3Apull",
        "/v2/app/manifests/1",
    ] {
        let r = e.call("GET", path, Some(&admin), &on_domain, "").await;
        let r = Env::check(path.into(), r, 403);
        assert!(r.text().contains(DISABLED), "{path}: {}", r.text());
    }
    // Other hosts are unaffected.
    e.get("/v2/", &admin, 200).await;
}

#[tokio::test]
async fn jobs_leave_disabled_repositories_alone() {
    let e = setup().await;
    for repo in ["files-public", "files-private"] {
        e.put(&format!("/repository/{repo}/a.txt"), repo.to_string())
            .await;
    }
    e.anon("/repository/files-proxy/cached.txt", 200).await;
    let r = e
        .admin_json(
            "POST",
            "/api/admin/bundles/export?wait=true",
            json!({ "repos": ["files-public"], "name": "one" }),
            200,
        )
        .await;
    assert_eq!(r.json()["state"], "done", "{}", r.text());

    for repo in ["files-public", "files-proxy", "maven-a"] {
        e.set_active(repo, false).await;
    }
    let folder = e.dir.path().join("incoming");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("b.txt"), "b").unwrap();
    let refused = |r: Resp| assert!(r.text().contains("disabled"), "{}", r.text());
    for (path, body) in [
        (
            "/api/admin/repos/files-public/import",
            json!({ "path": folder }),
        ),
        ("/api/admin/repos/files-proxy/invalidate", json!({})),
        (
            "/api/admin/repos/files-public/cleanup",
            json!({ "unusedDays": 1 }),
        ),
        (
            "/api/admin/repos/files-public/cleanup?dryRun=true",
            json!({ "unusedDays": 1 }),
        ),
        (
            "/api/admin/bundles/export",
            json!({ "repos": ["files-public"], "name": "two" }),
        ),
        ("/api/admin/bundles/import", json!({ "file": "one.tar" })),
    ] {
        refused(e.admin_json("POST", path, body, 409).await);
    }
    refused(
        e.want(
            "POST",
            "/api/admin/repos/maven-a/upload/maven?groupId=com.acme&artifactId=lib&version=1.0",
            Some(&e.admin),
            "jar",
            409,
        )
        .await,
    );
    // An export of everything leaves them out.
    let r = e
        .admin_json(
            "POST",
            "/api/admin/bundles/export?wait=true",
            json!({ "name": "all" }),
            200,
        )
        .await;
    assert_eq!(r.json()["repo"], "files-private", "{}", r.text());

    // Managing a disabled repository still works.
    let r = e
        .admin_json(
            "PUT",
            "/api/admin/repos/files-public",
            json!({ "visibility": "hidden" }),
            200,
        )
        .await;
    assert_eq!(r.json()["active"], false, "settings leave the state alone");
    e.want(
        "DELETE",
        "/api/admin/repos/files-public/assets?path=a.txt",
        Some(&e.admin),
        "",
        200,
    )
    .await;
    e.want(
        "DELETE",
        "/api/admin/repos/maven-b",
        Some(&e.admin),
        "",
        409,
    )
    .await;
    e.want(
        "DELETE",
        "/api/admin/repos/files-default",
        Some(&e.admin),
        "",
        204,
    )
    .await;
}

#[tokio::test]
async fn scheduled_cleanup_waits_for_the_repository_to_be_enabled() {
    let e = setup().await;
    e.admin_json(
        "PUT",
        "/api/admin/repos/files-proxy",
        json!({
            "proxy": { "url": "http://127.0.0.1:9/" },
            "cleanup": { "unusedDays": 1, "every": "1h" },
        }),
        200,
    )
    .await;
    e.set_active("files-proxy", false).await;
    // A skipped run must not count as a run: it is due as soon as the
    // repository is enabled, not an interval later.
    let stop = tokio_util::sync::CancellationToken::new();
    let runner = tokio::spawn(goatgan_server::maintenance::run(
        e.svc.clone(),
        stop.clone(),
    ));
    let runs = || {
        e.svc
            .jobs
            .list()
            .iter()
            .filter(|j| j.name == "cleanup.run")
            .count()
    };
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(runs(), 0);
    e.set_active("files-proxy", true).await;
    for _ in 0..100 {
        if runs() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(runs() > 0);
    stop.cancel();
    runner.await.unwrap();
}

#[tokio::test]
async fn enabling_and_disabling_is_audited_announced_and_kept() {
    let mut e = setup().await;
    let reader = e.reader().await;
    let path = "/api/admin/repos/files-public/active";
    e.want("PUT", path, None, r#"{"active":false}"#, 401).await;
    e.want("PUT", path, Some(&reader), r#"{"active":false}"#, 403)
        .await;
    e.admin_json(
        "PUT",
        "/api/admin/repos/nothing/active",
        json!({ "active": false }),
        404,
    )
    .await;
    e.admin_json("PUT", path, json!({}), 400).await;
    assert_eq!(e.view("files-public").await["active"], true);

    // The console: command, then its events before the reply.
    let mut req = format!("{}/api/console/ws", e.base.replace("http://", "ws://"))
        .into_client_request()
        .unwrap();
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        "goatgan.console.v1".parse().unwrap(),
    );
    req.headers_mut()
        .insert("Authorization", e.admin.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws.send(Message::Text(
        json!({ "type": "subscribe", "topics": ["repos", "audit"] })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    ws.send(Message::Text(
        json!({ "type": "command", "id": "1", "name": "repo.setActive", "args": { "name": "files-public", "active": false } })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let mut seen = Vec::new();
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("a message")
            .expect("open")
            .unwrap();
        let Message::Text(t) = msg else { continue };
        let v: Value = serde_json::from_str(&t).unwrap();
        let done = v["type"] == "reply";
        seen.push(v);
        if done {
            break;
        }
    }
    assert_eq!(seen.last().unwrap()["ok"], true, "{seen:?}");
    let upsert = seen
        .iter()
        .find(|m| m["type"] == "event" && m["topic"] == "repos" && m["data"]["op"] == "upsert")
        .unwrap_or_else(|| panic!("no repos event: {seen:?}"));
    assert_eq!(upsert["data"]["repo"]["name"], "files-public");
    assert_eq!(upsert["data"]["repo"]["active"], false);
    assert!(
        seen.iter().any(|m| m["topic"] == "audit"
            && m["data"]["action"] == "repo.disable"
            && m["data"]["username"] == "admin"),
        "{seen:?}"
    );

    // Asking for the state it already has records nothing.
    e.set_active("files-public", false).await;
    assert_eq!(e.audit_actions("files-public").await, ["repo.disable"]);

    // Kept across a rule reload and a restart.
    e.admin_json("POST", "/api/admin/rules/reload", json!({}), 200)
        .await;
    assert_eq!(e.view("files-public").await["active"], false);
    e.restart().await;
    assert_eq!(e.view("files-public").await["active"], false);
    e.anon("/repository/files-public/a.txt", 403).await;

    e.set_active("files-public", true).await;
    assert_eq!(
        e.audit_actions("files-public").await,
        ["repo.disable", "repo.enable"]
    );
    e.anon("/repository/files-public/a.txt", 404).await;
}
