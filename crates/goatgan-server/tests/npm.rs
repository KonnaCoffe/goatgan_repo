//! End-to-end npm behavior against an in-process fake registry.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use goatgan_server::config::Config;
use goatgan_server::events::Outcome;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha1::Digest;
use tower::ServiceExt;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

const HOST: &str = "goatgan.test";
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

struct Upstream {
    url: String,
    hits: Arc<AtomicUsize>,
}

/// A tiny stand-in for registry.npmjs.org.
async fn fake_registry() -> Upstream {
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (h, base) = (hits.clone(), url.clone());
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let (h, base) = (h.clone(), base.clone());
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            let ok = |s: String| (StatusCode::OK, s);
            match uri.path() {
                "/left-pad" => ok(json!({
                    "name": "left-pad",
                    "dist-tags": {"latest": "1.3.0"},
                    "versions": {"1.3.0": {"name": "left-pad", "version": "1.3.0",
                        "dist": {"tarball": format!("{base}/left-pad/-/left-pad-1.3.0.tgz"), "shasum": "x"}}},
                    "time": {"created": "2016-01-01T00:00:00.000Z", "modified": "2018-01-01T00:00:00.000Z"},
                }).to_string()),
                "/left-pad/-/left-pad-1.3.0.tgz" => ok("LEFTPAD-TARBALL".into()),
                "/@types/node" => ok(json!({
                    "name": "@types/node",
                    "dist-tags": {"latest": "20.0.0"},
                    "versions": {"20.0.0": {"name": "@types/node", "version": "20.0.0",
                        "dist": {"tarball": format!("{base}/@types/node/-/node-20.0.0.tgz")}}},
                }).to_string()),
                "/@types/node/-/node-20.0.0.tgz" => ok("TYPES-NODE".into()),
                // Names containing `text`, without the maintainers npm's printer needs.
                "/-/v1/search" => {
                    let url = reqwest::Url::parse(&format!("http://x{uri}")).unwrap();
                    let text = url
                        .query_pairs()
                        .find(|(k, _)| k == "text")
                        .map(|(_, v)| v.into_owned())
                        .unwrap_or_default();
                    let objects: Vec<Value> = ["left-pad", "pad-remote", "remote-only"]
                        .iter()
                        .filter(|n| n.contains(text.as_str()))
                        .map(|n| json!({"package": {"name": n, "version": "1.0.0", "description": "from upstream"}}))
                        .collect();
                    ok(json!({"objects": objects, "total": objects.len(), "time": "t"}).to_string())
                }
                _ => (StatusCode::NOT_FOUND, String::new()),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Upstream { url, hits }
}

struct Env {
    app: axum::Router,
    svc: std::sync::Arc<goatgan_server::service::Service>,
    admin: String,
    up: Upstream,
    _dir: tempfile::TempDir,
}

async fn setup() -> Env {
    setup_with("").await
}

/// `extra` is more top-level configuration (YAML).
async fn setup_with(extra: &str) -> Env {
    let up = fake_registry().await;
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r#"
data: {{ dir: '{data}' }}
network: {{ mode: online }}
repositories:
  - {{ name: npmjs, format: npm, kind: proxy, proxy: {{ url: "{url}" }} }}
  - {{ name: npm-hosted, format: npm, kind: hosted }}
  - name: npm-public
    format: npm
    kind: group
    anonymousRead: true
    group: {{ members: [npm-hosted, npmjs] }}
  - {{ name: npm-upstream, format: npm, kind: group, group: {{ members: [npmjs] }} }}
  - {{ name: npm-all, format: npm, kind: group, group: {{ members: [npm-hosted, npm-upstream] }} }}
{extra}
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
    async fn send(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: impl Into<Body>,
    ) -> axum::response::Response {
        self.send_from(None, method, uri, headers, body).await
    }

    /// [`Env::send`] over a connection from `peer`.
    async fn send_from(
        &self,
        peer: Option<&str>,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: impl Into<Body>,
    ) -> axum::response::Response {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", HOST);
        if let Some(peer) = peer {
            let addr: std::net::SocketAddr = format!("{peer}:40000").parse().unwrap();
            req = req.extension(axum::extract::ConnectInfo(addr));
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        self.app
            .clone()
            .oneshot(req.body(body.into()).unwrap())
            .await
            .unwrap()
    }

    async fn req(
        &self,
        method: &str,
        uri: &str,
        auth: Option<&str>,
        body: &str,
    ) -> (StatusCode, Vec<u8>) {
        let headers: Vec<(&str, &str)> = auth.map(|a| ("authorization", a)).into_iter().collect();
        let resp = self.send(method, uri, &headers, body.to_string()).await;
        let status = resp.status();
        (
            status,
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
    }

    /// Asserts the status and returns the body.
    #[track_caller]
    fn check(&self, method: &str, uri: &str, got: (StatusCode, Vec<u8>), want: u16) -> Vec<u8> {
        assert_eq!(
            got.0.as_u16(),
            want,
            "{method} {uri}: {}",
            String::from_utf8_lossy(&got.1)
        );
        got.1
    }

    async fn want(
        &self,
        method: &str,
        uri: &str,
        auth: Option<&str>,
        body: &str,
        status: u16,
    ) -> Vec<u8> {
        let got = self.req(method, uri, auth, body).await;
        self.check(method, uri, got, status)
    }

    async fn json(&self, uri: &str, auth: Option<&str>) -> Value {
        serde_json::from_slice(&self.want("GET", uri, auth, "", 200).await).unwrap()
    }

    fn admin(&self) -> Option<&str> {
        Some(&self.admin)
    }

    async fn token(&self, scopes: &[&str]) -> String {
        let body = json!({ "name": "npm", "scopes": scopes }).to_string();
        let resp = self
            .send(
                "POST",
                "/api/admin/tokens",
                &[
                    ("authorization", &self.admin),
                    ("content-type", "application/json"),
                ],
                body,
            )
            .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let v: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        format!("Bearer {}", v["token"].as_str().unwrap())
    }
}

/// The body `npm publish` sends.
fn publish_doc(name: &str, version: &str, tarball: &[u8], tags: Value) -> String {
    let base = name.rsplit('/').next().unwrap();
    let file = format!("{base}-{version}.tgz");
    let attachment = format!("{name}-{version}.tgz"); // real npm keys it by the full (scoped) name
    json!({
        "_id": name, "name": name, "description": format!("demo {version}"),
        "dist-tags": tags,
        "versions": {version: {
            "name": name, "version": version, "description": format!("demo {version}"),
            "dist": {"tarball": format!("http://localhost/ignored/{file}")},
        }},
        "_attachments": {attachment: {
            "content_type": "application/octet-stream", "length": tarball.len(),
            "data": B64.encode(tarball),
        }},
    })
    .to_string()
}

fn latest(v: &str) -> Value {
    json!({ "latest": v })
}

#[tokio::test]
async fn publish_install_lifecycle() {
    let e = setup().await;
    let hosted = "/repository/npm-hosted/";
    let w = |p: &str| format!("{hosted}{p}");
    let tgz = b"\x1f\x8bFAKE-TARBALL-1.0.0";
    let doc = publish_doc("widget", "1.0.0", tgz, latest("1.0.0"));

    e.want("PUT", &w("widget"), None, &doc, 401).await;
    let out: Value =
        serde_json::from_slice(&e.want("PUT", &w("widget"), e.admin(), &doc, 201).await).unwrap();
    assert!(out["ok"] == true && out["rev"].is_string(), "{out}");
    // the mismatched-name guard
    let other = publish_doc("widget", "1.0.1", tgz, latest("1.0.1"));
    e.want("PUT", &w("other"), e.admin(), &other, 400).await;

    // Reading needs credentials on the hosted repo; tarball URLs point at this server.
    e.want("GET", &w("widget"), None, "", 401).await;
    let pk = e.json(&w("widget"), e.admin()).await;
    let dist = &pk["versions"]["1.0.0"]["dist"];
    let want_url = format!("http://{HOST}/repository/npm-hosted/widget/-/widget-1.0.0.tgz");
    assert_eq!(dist["tarball"], want_url.as_str());
    assert_eq!(
        dist["shasum"],
        hex::encode(sha1::Sha1::digest(tgz)).as_str()
    );
    assert!(dist["integrity"].as_str().unwrap().starts_with("sha512-"));
    assert_eq!(pk["versions"]["1.0.0"]["name"], "widget");
    assert_eq!(pk["description"], "demo 1.0.0");
    let got = e
        .want("GET", &w("widget/-/widget-1.0.0.tgz"), e.admin(), "", 200)
        .await;
    assert_eq!(got, tgz);

    // Versions are immutable.
    let again = publish_doc("widget", "1.0.0", b"other", latest("1.0.0"));
    let body = e.want("PUT", &w("widget"), e.admin(), &again, 403).await;
    assert!(String::from_utf8_lossy(&body).contains("previously published"));

    // A second version, published under a non-latest tag, keeps latest where it was.
    let beta = publish_doc(
        "widget",
        "2.0.0-beta.1",
        b"beta",
        json!({"beta": "2.0.0-beta.1"}),
    );
    e.want("PUT", &w("widget"), e.admin(), &beta, 201).await;
    let tags = e.json(&w("-/package/widget/dist-tags"), e.admin()).await;
    assert_eq!(tags, json!({"latest": "1.0.0", "beta": "2.0.0-beta.1"}));

    // dist-tag add / remove
    e.want(
        "PUT",
        &w("-/package/widget/dist-tags/stable"),
        e.admin(),
        r#""1.0.0""#,
        200,
    )
    .await;
    e.want(
        "PUT",
        &w("-/package/widget/dist-tags/bad"),
        e.admin(),
        r#""9.9.9""#,
        400,
    )
    .await;
    e.want(
        "DELETE",
        &w("-/package/widget/dist-tags/latest"),
        e.admin(),
        "",
        400,
    )
    .await;
    e.want(
        "DELETE",
        &w("-/package/widget/dist-tags/stable"),
        e.admin(),
        "",
        200,
    )
    .await;
    let tags = e.json(&w("-/package/widget/dist-tags"), e.admin()).await;
    assert!(tags.get("stable").is_none(), "{tags}");

    // deprecate: the client PUTs the document back with a message, no attachments
    let mut pk = e.json(&w("widget"), e.admin()).await;
    pk["versions"]["1.0.0"]["deprecated"] = "use 2.x".into();
    pk["versions"]["1.0.0"]["dist"] = json!({"tarball": "http://evil/x.tgz"}); // must be ignored
    let rev = pk["_rev"].as_str().unwrap().to_string();
    e.want(
        "PUT",
        &w(&format!("widget/-rev/{rev}")),
        e.admin(),
        &pk.to_string(),
        200,
    )
    .await;
    let mut pk = e.json(&w("widget"), e.admin()).await;
    assert_eq!(pk["versions"]["1.0.0"]["deprecated"], "use 2.x");
    assert_eq!(
        pk["versions"]["1.0.0"]["dist"]["tarball"],
        want_url.as_str()
    );

    // unpublish one version: PUT without it, then DELETE its tarball
    pk["versions"]
        .as_object_mut()
        .unwrap()
        .remove("2.0.0-beta.1");
    let rev = pk["_rev"].as_str().unwrap().to_string();
    e.want(
        "PUT",
        &w(&format!("widget/-rev/{rev}")),
        e.admin(),
        &pk.to_string(),
        200,
    )
    .await;
    e.want(
        "DELETE",
        &w(&format!("widget/-/widget-2.0.0-beta.1.tgz/-rev/{rev}")),
        e.admin(),
        "",
        200,
    )
    .await;
    e.want(
        "GET",
        &w("widget/-/widget-2.0.0-beta.1.tgz"),
        e.admin(),
        "",
        404,
    )
    .await;
    // the real CLI repeats the registry path (it appends the tarball URL's path)
    let beta = publish_doc(
        "widget",
        "3.0.0-beta.1",
        b"b3",
        json!({"beta": "3.0.0-beta.1"}),
    );
    e.want("PUT", &w("widget"), e.admin(), &beta, 201).await;
    let mut pk = e.json(&w("widget"), e.admin()).await;
    pk["versions"]
        .as_object_mut()
        .unwrap()
        .remove("3.0.0-beta.1");
    let rev = pk["_rev"].as_str().unwrap().to_string();
    e.want(
        "PUT",
        &w(&format!("widget/-rev/{rev}")),
        e.admin(),
        &pk.to_string(),
        200,
    )
    .await;
    let cli = w(&format!(
        "repository/npm-hosted/widget/-/widget-3.0.0-beta.1.tgz/-rev/{rev}"
    ));
    e.want("DELETE", &cli, e.admin(), "", 200).await;
    e.want(
        "GET",
        &w("widget/-/widget-3.0.0-beta.1.tgz"),
        e.admin(),
        "",
        404,
    )
    .await;
    let pk = e.json(&w("widget"), e.admin()).await;
    assert_eq!(pk["versions"].as_object().unwrap().len(), 1);
    assert!(pk["dist-tags"].get("beta").is_none());
    assert!(pk["time"].get("2.0.0-beta.1").is_none());

    // unpublish everything
    let rev = pk["_rev"].as_str().unwrap().to_string();
    e.want(
        "DELETE",
        &w(&format!("widget/-rev/{rev}")),
        e.admin(),
        "",
        200,
    )
    .await;
    e.want("GET", &w("widget"), e.admin(), "", 404).await;
    e.want("DELETE", &w("widget/-rev/1-x"), e.admin(), "", 404)
        .await;
}

#[tokio::test]
async fn scoped_packages_and_tokens() {
    let e = setup().await;
    let bearer = e.token(&["read", "write"]).await;
    let bearer = Some(bearer.as_str());

    // npm sends scoped names with an encoded slash
    let doc = publish_doc("@acme/ui", "0.1.0", b"UI", latest("0.1.0"));
    e.want(
        "PUT",
        "/repository/npm-hosted/@acme%2fui",
        bearer,
        &doc,
        201,
    )
    .await;
    let pk = e.json("/repository/npm-hosted/@acme%2fui", bearer).await;
    assert_eq!(pk["name"], "@acme/ui");
    assert_eq!(
        pk["versions"]["0.1.0"]["dist"]["tarball"],
        format!("http://{HOST}/repository/npm-hosted/@acme/ui/-/ui-0.1.0.tgz").as_str()
    );
    // the upper-case escape and the plain slash name the same package
    assert_eq!(
        e.json("/repository/npm-hosted/@acme%2Fui", bearer).await["name"],
        "@acme/ui"
    );
    assert_eq!(
        e.json("/repository/npm-hosted/@acme/ui", bearer).await["name"],
        "@acme/ui"
    );
    let got = e
        .want(
            "GET",
            "/repository/npm-hosted/@acme/ui/-/ui-0.1.0.tgz",
            bearer,
            "",
            200,
        )
        .await;
    assert_eq!(got, b"UI");
    let tags = e
        .json(
            "/repository/npm-hosted/-/package/@acme%2fui/dist-tags",
            bearer,
        )
        .await;
    assert_eq!(tags["latest"], "0.1.0");

    let who = e.json("/repository/npm-hosted/-/whoami", bearer).await;
    assert_eq!(who["username"], "admin");
    e.want("GET", "/repository/npm-hosted/-/whoami", None, "", 401)
        .await;
    e.want("GET", "/repository/npm-hosted/-/ping", bearer, "", 200)
        .await;

    let next = publish_doc("@acme/ui", "0.1.1", b"x", latest("0.1.1"));
    e.want(
        "PUT",
        "/repository/npm-hosted/@acme%2fui",
        Some("Bearer goatgan_bogus"),
        &next,
        401,
    )
    .await;
    // a read-only token cannot publish
    let ro = e.token(&["read"]).await;
    e.want(
        "PUT",
        "/repository/npm-hosted/@acme%2fui",
        Some(&ro),
        &next,
        403,
    )
    .await;
    // invalid name
    let bad = publish_doc("Bad_Name", "1.0.0", b"x", latest("1.0.0"));
    e.want("PUT", "/repository/npm-hosted/Bad_Name", bearer, &bad, 400)
        .await;
}

#[tokio::test]
async fn proxy_rewrites_and_caches() {
    let e = setup().await;
    let url = "/repository/npmjs/left-pad";
    let raw = e.want("GET", url, e.admin(), "", 200).await;
    let pk: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        pk["versions"]["1.3.0"]["dist"]["tarball"],
        format!("http://{HOST}/repository/npmjs/left-pad/-/left-pad-1.3.0.tgz").as_str()
    );
    assert!(
        !String::from_utf8_lossy(&raw).contains(&e.up.url),
        "upstream URL leaked into the response"
    );
    let tgz = "/repository/npmjs/left-pad/-/left-pad-1.3.0.tgz";
    assert_eq!(
        e.want("GET", tgz, e.admin(), "", 200).await,
        b"LEFTPAD-TARBALL"
    );
    let before = e.up.hits.load(Ordering::SeqCst);
    e.want("GET", url, e.admin(), "", 200).await;
    e.want("GET", tgz, e.admin(), "", 200).await;
    assert_eq!(
        e.up.hits.load(Ordering::SeqCst),
        before,
        "cached packument and tarball must not hit upstream again"
    );

    // scoped, with the encoded slash npm uses
    let pk = e.json("/repository/npmjs/@types%2fnode", e.admin()).await;
    assert_eq!(pk["name"], "@types/node");
    let got = e
        .want(
            "GET",
            "/repository/npmjs/@types/node/-/node-20.0.0.tgz",
            e.admin(),
            "",
            200,
        )
        .await;
    assert_eq!(got, b"TYPES-NODE");
    e.want(
        "GET",
        "/repository/npmjs/does-not-exist",
        e.admin(),
        "",
        404,
    )
    .await;
    let doc = publish_doc("foo", "1.0.0", b"x", latest("1.0.0"));
    e.want("PUT", "/repository/npmjs/foo", e.admin(), &doc, 405)
        .await;
    // dist-tags of a proxy are read from its cached document, not answered by the format
    e.want(
        "GET",
        "/repository/npmjs/-/package/left-pad/dist-tags",
        e.admin(),
        "",
        404,
    )
    .await;

    // conditional requests work on the rewritten document
    let auth = [("authorization", e.admin.as_str())];
    let resp = e.send("GET", url, &auth, Body::empty()).await;
    let etag = resp.headers()["etag"].to_str().unwrap().to_string();
    let resp = e
        .send(
            "GET",
            url,
            &[auth[0], ("if-none-match", &etag)],
            Body::empty(),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn group_merges_hosted_and_proxy() {
    let e = setup().await;
    // a private version of a package that also exists upstream, and a private-only package
    let private = publish_doc("left-pad", "9.0.0", b"PRIVATE", latest("9.0.0"));
    e.want(
        "PUT",
        "/repository/npm-hosted/left-pad",
        e.admin(),
        &private,
        201,
    )
    .await;
    let internal = publish_doc("internal-lib", "1.0.0", b"INTERNAL", latest("1.0.0"));
    e.want(
        "PUT",
        "/repository/npm-hosted/internal-lib",
        e.admin(),
        &internal,
        201,
    )
    .await;

    // A name the hosted member holds is not looked up upstream: neither its
    // versions nor its files can come from a stranger's package.
    let public = "/repository/npm-public/";
    let pk = e.json(&format!("{public}left-pad"), None).await; // anonymous read on the group
    let vs = &pk["versions"];
    assert!(vs["9.0.0"].is_object() && vs["1.3.0"].is_null(), "{vs}");
    assert_eq!(pk["dist-tags"]["latest"], "9.0.0");
    let tb = vs["9.0.0"]["dist"]["tarball"].as_str().unwrap();
    let prefix = format!("http://{HOST}/repository/npm-public/left-pad/-/");
    assert!(tb.starts_with(&prefix), "group tarball url {tb}");
    let path = tb.strip_prefix(&format!("http://{HOST}")).unwrap();
    assert_eq!(e.want("GET", path, None, "", 200).await, b"PRIVATE");
    let upstream = format!("{public}left-pad/-/left-pad-1.3.0.tgz");
    e.want("GET", &upstream, None, "", 404).await;
    // Other names still come from upstream, and a nested group keeps the rule.
    let nested = "/repository/npm-all/left-pad";
    assert!(e.json(nested, e.admin()).await["versions"]["1.3.0"].is_null());
    let lib = e.json(&format!("{public}internal-lib"), None).await;
    assert_eq!(lib["name"], "internal-lib");
    e.want("GET", &format!("{public}nope-nope"), None, "", 404)
        .await;
    e.want("GET", &format!("{public}-/ping"), None, "", 200)
        .await;
    let doc = publish_doc("x", "1.0.0", b"x", latest("1.0.0"));
    e.want("PUT", &format!("{public}x"), e.admin(), &doc, 405)
        .await;

    // Disabling the hosted member does not hand its names to the upstream.
    goatgan_server::ops::repo_active::set_active(&e.svc, "admin", "npm-hosted", false)
        .await
        .unwrap();
    e.want("GET", &format!("{public}left-pad"), None, "", 404)
        .await;
    e.want("GET", &upstream, None, "", 404).await;
    e.want("GET", nested, e.admin(), "", 404).await;
}

fn two_version_doc(name: &str, good: &str, bad: &str) -> String {
    json!({
        "_id": name, "name": name, "dist-tags": {"latest": "1.0.0"},
        "versions": {
            "1.0.0": {"name": name, "version": "1.0.0"},
            "1.0.1": {"name": name, "version": "1.0.1"},
        },
        "_attachments": {
            format!("{name}-1.0.0.tgz"): {"data": good},
            format!("{name}-1.0.1.tgz"): {"data": bad},
        },
    })
    .to_string()
}

/// A failed publish must leave nothing behind: no tarball, no package document.
#[tokio::test]
async fn failed_publish_leaves_nothing_behind() {
    let e = setup().await;
    let good = B64.encode("good tarball");
    let h = |p: &str| format!("/repository/npm-hosted/{p}");

    // the second attachment is corrupt: the first, already stored, must be rolled back
    let doc = two_version_doc("atomic", &good, "!!!not-base64!!!");
    e.want("PUT", &h("atomic"), e.admin(), &doc, 400).await;
    e.want("GET", &h("atomic"), e.admin(), "", 404).await;
    e.want("GET", &h("atomic/-/atomic-1.0.0.tgz"), e.admin(), "", 404)
        .await;

    // an empty attachment is refused too
    e.want(
        "PUT",
        &h("hollow"),
        e.admin(),
        &two_version_doc("hollow", &good, ""),
        400,
    )
    .await;
    e.want("GET", &h("hollow/-/hollow-1.0.0.tgz"), e.admin(), "", 404)
        .await;

    // an attachment without a matching version
    let extra = json!({"_id": "x", "name": "x", "dist-tags": {"latest": "1.0.0"},
        "versions": {"1.0.0": {"name": "x", "version": "1.0.0"}},
        "_attachments": {"x-1.0.0.tgz": {"data": good}, "x-9.9.9.tgz": {"data": good}}});
    e.want("PUT", &h("x"), e.admin(), &extra.to_string(), 400)
        .await;
    e.want("GET", &h("x/-/x-1.0.0.tgz"), e.admin(), "", 404)
        .await;

    // a dist-tag pointing nowhere is rejected after the tarballs were written: also rolled back
    let bad_tag = json!({"_id": "y", "name": "y", "dist-tags": {"latest": "7.7.7"},
        "versions": {"1.0.0": {"name": "y", "version": "1.0.0"}},
        "_attachments": {"y-1.0.0.tgz": {"data": good}}});
    e.want("PUT", &h("y"), e.admin(), &bad_tag.to_string(), 400)
        .await;
    e.want("GET", &h("y/-/y-1.0.0.tgz"), e.admin(), "", 404)
        .await;

    // a package document over 16 MiB is refused and its tarball rolled back
    let mut huge: Value =
        serde_json::from_str(&publish_doc("huge", "1.0.0", b"t", latest("1.0.0"))).unwrap();
    huge["readme"] = "x".repeat(16 << 20).into();
    let got = e
        .want("PUT", &h("huge"), e.admin(), &huge.to_string(), 413)
        .await;
    assert!(String::from_utf8_lossy(&got).contains("larger than"));
    e.want("GET", &h("huge"), e.admin(), "", 404).await;
    e.want("GET", &h("huge/-/huge-1.0.0.tgz"), e.admin(), "", 404)
        .await;

    // not JSON at all
    e.want("PUT", &h("z"), e.admin(), "{\"name\":", 400).await;

    // and a well-formed publish of the same name still works afterwards
    let real = publish_doc("atomic", "1.0.0", b"real", latest("1.0.0"));
    e.want("PUT", &h("atomic"), e.admin(), &real, 201).await;
    assert_eq!(
        e.want("GET", &h("atomic/-/atomic-1.0.0.tgz"), e.admin(), "", 200)
            .await,
        b"real"
    );
}

/// A publish stores each file under its rule's write policy, though the
/// publish URL names the package document.
#[tokio::test]
async fn publish_follows_the_tarball_rule() {
    let e = setup_with(
        "  - { name: npm-token, format: npm, kind: hosted, ruleOverrides: { tarball: { write: { requireToken: true } } } }
  - { name: npm-closed, format: npm, kind: hosted, ruleOverrides: { tarball: { write: { allow: false } } } }
",
    )
    .await;
    let doc = publish_doc("ruled", "1.0.0", b"t", latest("1.0.0"));
    let token = e.token(&["read", "write"]).await;
    e.want("PUT", "/repository/npm-token/ruled", e.admin(), &doc, 401)
        .await;
    e.want("GET", "/repository/npm-token/ruled", e.admin(), "", 404)
        .await;
    e.want(
        "PUT",
        "/repository/npm-token/ruled",
        Some(&token),
        &doc,
        201,
    )
    .await;
    e.want(
        "PUT",
        "/repository/npm-closed/ruled",
        Some(&token),
        &doc,
        400,
    )
    .await;
    let tgz = "/repository/npm-closed/ruled/-/ruled-1.0.0.tgz";
    e.want("GET", tgz, e.admin(), "", 404).await;
}

/// The tarball a client downloads must be byte-identical to what it published,
/// and the checksums in the package document must describe exactly those bytes.
#[tokio::test]
async fn large_publish_round_trip_and_checksums() {
    let e = setup().await;
    let tgz: Vec<u8> = (0..6usize << 20)
        .map(|i| (i * 131 + (i >> 8)) as u8)
        .collect();
    let doc = publish_doc("chunky", "2.0.0", &tgz, latest("2.0.0"));
    e.want("PUT", "/repository/npm-hosted/chunky", e.admin(), &doc, 201)
        .await;
    let got = e
        .want(
            "GET",
            "/repository/npm-hosted/chunky/-/chunky-2.0.0.tgz",
            e.admin(),
            "",
            200,
        )
        .await;
    assert!(
        got == tgz,
        "the stored tarball differs from the published one"
    );
    let pk = e.json("/repository/npm-hosted/chunky", e.admin()).await;
    let dist = &pk["versions"]["2.0.0"]["dist"];
    assert_eq!(
        dist["shasum"],
        hex::encode(sha1::Sha1::digest(&tgz)).as_str()
    );
    let s512 = sha2::Sha512::digest(&tgz);
    assert_eq!(
        dist["integrity"],
        format!("sha512-{}", B64.encode(s512)).as_str()
    );
}

/// Merged and rewritten documents must follow every change at once.
#[tokio::test]
async fn group_documents_follow_every_change() {
    let e = setup().await;
    let versions = || async {
        e.json("/repository/npm-public/left-pad", None).await["versions"]
            .as_object()
            .unwrap()
            .clone()
    };
    for _ in 0..3 {
        let v = versions().await;
        assert!(v.contains_key("1.3.0") && v.len() == 1, "{v:?}");
    }
    // a publish to the hosted member takes the name over in the group at once
    let doc = publish_doc("left-pad", "4.0.0", b"t", latest("4.0.0"));
    e.want(
        "PUT",
        "/repository/npm-hosted/left-pad",
        e.admin(),
        &doc,
        201,
    )
    .await;
    let v = versions().await;
    assert!(v.contains_key("4.0.0") && v.len() == 1, "{v:?}");
    // ... and its removal gives it back
    let pk = e.json("/repository/npm-hosted/left-pad", e.admin()).await;
    let rev = pk["_rev"].as_str().unwrap();
    e.want(
        "DELETE",
        &format!("/repository/npm-hosted/left-pad/-rev/{rev}"),
        e.admin(),
        "",
        200,
    )
    .await;
    let v = versions().await;
    assert!(!v.contains_key("4.0.0") && v.contains_key("1.3.0"), "{v:?}");
}

#[tokio::test]
async fn rewritten_urls_follow_the_request_address() {
    let e = setup_with("server: { trustedProxies: ['10.0.0.0/8'] }").await;
    let tarball_for = |peer: &'static str, fwd: Option<&'static str>| {
        let e = &e;
        async move {
            let mut headers = vec![("authorization", e.admin.as_str())];
            if let Some(h) = fwd {
                headers.push(("x-forwarded-host", h));
                headers.push(("x-forwarded-proto", "https"));
            }
            let resp = e
                .send_from(
                    Some(peer),
                    "GET",
                    "/repository/npmjs/left-pad",
                    &headers,
                    Body::empty(),
                )
                .await;
            let b = resp.into_body().collect().await.unwrap().to_bytes();
            let pk: Value = serde_json::from_slice(&b).unwrap();
            pk["versions"]["1.3.0"]["dist"]["tarball"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };
    let direct = format!("http://{HOST}/repository/npmjs/left-pad/-/left-pad-1.3.0.tgz");
    let proxied = "https://registry.corp.example/repository/npmjs/left-pad/-/left-pad-1.3.0.tgz";
    let proxy = "10.0.0.1";
    for _ in 0..3 {
        assert_eq!(tarball_for(proxy, None).await, direct);
        assert_eq!(
            tarball_for(proxy, Some("registry.corp.example")).await,
            proxied
        );
    }
    // Anyone else's forwarded address is not believed.
    assert_eq!(tarball_for("192.0.2.9", Some("evil.example")).await, direct);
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
async fn console_sees_where_documents_came_from() {
    let e = setup().await;
    let private = publish_doc("left-pad", "9.0.0", b"PRIVATE", latest("9.0.0"));
    e.want(
        "PUT",
        "/repository/npm-hosted/left-pad",
        e.admin(),
        &private,
        201,
    )
    .await;
    // A packument the hosted member holds comes from it alone.
    e.want("GET", "/repository/npm-public/left-pad", None, "", 200)
        .await;
    e.want("GET", "/repository/npm-public/left-pad", None, "", 200)
        .await;
    e.want(
        "GET",
        "/repository/npm-public/left-pad/-/left-pad-9.0.0.tgz",
        None,
        "",
        200,
    )
    .await;
    e.want("GET", "/repository/npm-public/-/ping", None, "", 200)
        .await;
    e.want("GET", "/repository/npm-public/nope-nope", None, "", 404)
        .await;
    let via = |s: &str| Some(s.to_string());
    let public = || "npm-public".to_string();
    assert_eq!(
        reported(&e),
        [
            ("npm-hosted".into(), None, Outcome::Upload),
            (public(), via("npm-hosted"), Outcome::Hit),
            (public(), via("npm-hosted"), Outcome::Hit),
            (public(), via("npm-hosted"), Outcome::Hit),
            (public(), None, Outcome::Hit),
            (public(), None, Outcome::Miss),
        ]
    );
}

/// Rewritten and merged documents come from the document cache until the
/// content they were built from changes; a hosted packument lists only the
/// versions whose tarball is stored.
#[tokio::test]
async fn documents_are_cached_by_content() {
    let e = setup().await;
    let cache = || e.svc.doc_cache().stats();
    let get = |uri: &'static str| {
        let e = &e;
        async move {
            let auth = vec![("authorization", e.admin.as_str())];
            let resp = e.send("GET", uri, &auth, Body::empty()).await;
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            let etag = resp.headers()["etag"].to_str().unwrap().to_string();
            let b = resp.into_body().collect().await.unwrap().to_bytes();
            let doc: Value = serde_json::from_slice(&b).unwrap();
            (etag, doc)
        }
    };
    for v in ["4.0.0", "4.1.0"] {
        let doc = publish_doc("left-pad", v, v.as_bytes(), latest(v));
        e.want(
            "PUT",
            "/repository/npm-hosted/left-pad",
            e.admin(),
            &doc,
            201,
        )
        .await;
    }

    let (etag, first) = get("/repository/npm-public/left-pad").await;
    let (_, _, hits, _) = cache();
    let (again, doc) = get("/repository/npm-public/left-pad").await;
    let (_, _, hits_after, _) = cache();
    assert_eq!((again, doc), (etag.clone(), first.clone()));
    assert!(
        hits_after >= hits + 2,
        "merge and rewrite both hit: {hits} -> {hits_after}"
    );
    assert_eq!(first["dist-tags"]["latest"], "4.1.0");

    // A tarball goes away (an admin deletes the file): the hosted packument
    // and the group stop listing that version, and latest moves back.
    let hosted = e.svc.repo("npm-hosted").unwrap();
    e.svc
        .delete(&hosted, "left-pad/-/left-pad-4.1.0.tgz")
        .await
        .unwrap();
    for uri in [
        "/repository/npm-hosted/left-pad",
        "/repository/npm-public/left-pad",
    ] {
        let (tag, doc) = get(uri).await;
        assert_ne!(tag, etag, "{uri}");
        let vs = doc["versions"].as_object().unwrap();
        assert!(
            vs.contains_key("4.0.0") && !vs.contains_key("4.1.0"),
            "{uri}: {vs:?}"
        );
        assert_eq!(doc["dist-tags"]["latest"], "4.0.0", "{uri}");
        assert!(doc["time"].get("4.1.0").is_none(), "{uri}");
    }
    // The online proxy member keeps what upstream lists.
    let (_, doc) = get("/repository/npmjs/left-pad").await;
    assert_eq!(doc["dist-tags"]["latest"], "1.3.0");
    let (_, entries_bytes, _, _) = cache();
    assert!(entries_bytes > 0);
}

// ---- npm login and npm search (docs/architecture.md 3.2) ----

async fn add_user(e: &Env, name: &str, password: &str, role: &str) {
    let n = goatgan_server::ops::users::NewUser {
        username: name.into(),
        password: password.into(),
        role: role.into(),
        display_name: String::new(),
        email: String::new(),
    };
    let admin = e.svc.db.user_by_name("admin").await.unwrap().unwrap();
    let admin = goatgan_server::auth::Principal::password(admin);
    goatgan_server::ops::users::create_user(&e.svc, &admin, n)
        .await
        .unwrap();
}

/// The body `npm login --auth-type=legacy` sends.
fn couch_doc(name: &str, password: &str) -> String {
    json!({
        "_id": format!("org.couchdb.user:{name}"), "name": name, "password": password,
        "type": "user", "roles": [], "date": "2026-11-26T00:00:00.000Z",
    })
    .to_string()
}

#[tokio::test]
async fn legacy_login_issues_a_token() {
    let e = setup().await;
    add_user(&e, "dev", "dev-password-1", "deployer").await;
    let url = "/repository/npm-hosted/-/user/org.couchdb.user:dev";

    // Wrong password and unknown users look the same.
    let body = e
        .want("PUT", url, None, &couch_doc("dev", "nope"), 401)
        .await;
    assert!(String::from_utf8_lossy(&body).contains("invalid username or password"));
    e.want(
        "PUT",
        "/repository/npm-hosted/-/user/org.couchdb.user:ghost",
        None,
        &couch_doc("ghost", "x"),
        401,
    )
    .await;
    e.want("PUT", url, None, "not json", 400).await;

    // A non-admin user gets a token, and npm then publishes and installs with it.
    let out: Value = serde_json::from_slice(
        &e.want("PUT", url, None, &couch_doc("dev", "dev-password-1"), 201)
            .await,
    )
    .unwrap();
    assert_eq!(out["ok"], true);
    let token = out["token"].as_str().unwrap();
    assert!(token.starts_with("goatgan_"), "{out}");
    let bearer = format!("Bearer {token}");
    let bearer = Some(bearer.as_str());
    let who = e.json("/repository/npm-hosted/-/whoami", bearer).await;
    assert_eq!(who["username"], "dev");
    let doc = publish_doc("logged-in", "1.0.0", b"LOGGED", latest("1.0.0"));
    e.want("PUT", "/repository/npm-hosted/logged-in", bearer, &doc, 201)
        .await;
    let got = e
        .want(
            "GET",
            "/repository/npm-hosted/logged-in/-/logged-in-1.0.0.tgz",
            bearer,
            "",
            200,
        )
        .await;
    assert_eq!(got, b"LOGGED");

    // The token has the default scopes and an audit entry.
    let toks = e.svc.db.list_tokens().await.unwrap();
    let t = toks.iter().find(|t| t.name == "npm login").unwrap();
    assert_eq!(t.scopes, "read,write");
    assert!(t.expires_at.is_none());

    // Login works on proxy and group repositories too (npm logs in to its registry).
    e.want(
        "PUT",
        "/repository/npm-public/-/user/org.couchdb.user:dev",
        None,
        &couch_doc("dev", "dev-password-1"),
        201,
    )
    .await;

    // Other paths under -/user/ keep their old answers.
    e.want(
        "PUT",
        "/repository/npm-hosted/-/user/other",
        e.admin(),
        "{}",
        404,
    )
    .await;
    e.want(
        "GET",
        "/repository/npm-hosted/-/user/org.couchdb.user:dev",
        e.admin(),
        "",
        404,
    )
    .await;
}

#[tokio::test]
async fn legacy_login_is_throttled() {
    let e = setup().await;
    add_user(&e, "dev", "dev-password-1", "reader").await;
    let url = "/repository/npm-hosted/-/user/org.couchdb.user:dev";
    let mut last = 0;
    for _ in 0..10 {
        let (status, _) = e.req("PUT", url, None, &couch_doc("dev", "wrong")).await;
        last = status.as_u16();
        if last == 429 {
            break;
        }
    }
    assert_eq!(last, 429, "failed logins are throttled");
    // Even the right password waits now.
    let resp = e
        .send("PUT", url, &[], couch_doc("dev", "dev-password-1"))
        .await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(resp.headers().contains_key("retry-after"));
}

#[tokio::test]
async fn paths_of_other_formats_are_untouched() {
    let e = setup_with("  - { name: files, format: raw, kind: hosted }\n").await;
    for p in [
        "-/user/org.couchdb.user:dev",
        "-/v1/search",
        "-/v1/done/abc",
        "-/v1/login",
    ] {
        let url = format!("/repository/files/{p}");
        e.want("PUT", &url, e.admin(), p, 201).await;
        assert_eq!(e.want("GET", &url, e.admin(), "", 200).await, p.as_bytes());
        e.want("DELETE", &url, e.admin(), "", 204).await;
    }
}

#[tokio::test]
async fn web_login_needs_a_base_url() {
    let e = setup().await;
    // 404 makes npm fall back to asking for the password (npm-profile's ENYI).
    let body = e
        .want("POST", "/repository/npm-hosted/-/v1/login", None, "{}", 404)
        .await;
    assert!(String::from_utf8_lossy(&body).contains("server.baseUrl"));
    e.want("POST", "/repository/no-such/-/v1/login", None, "{}", 404)
        .await;
}

#[tokio::test]
async fn web_login_round_trip() {
    let e = setup_with("server: { baseUrl: 'https://repo.example/' }").await;
    add_user(&e, "dev", "dev-password-1", "reader").await;
    let start: Value = serde_json::from_slice(
        &e.want("POST", "/repository/npm-public/-/v1/login", None, "{}", 200)
            .await,
    )
    .unwrap();
    let login_url = start["loginUrl"].as_str().unwrap();
    let done_url = start["doneUrl"].as_str().unwrap();
    let login = login_url.strip_prefix("https://repo.example").unwrap();
    let done = done_url.strip_prefix("https://repo.example").unwrap();
    assert!(login.starts_with("/npm/login/"), "{login}");
    assert!(
        done.starts_with("/repository/npm-public/-/v1/done/"),
        "{done}"
    );
    // The browser's address does not lead to the token.
    let (login_id, done_id) = (
        login.rsplit('/').next().unwrap(),
        done.rsplit('/').next().unwrap(),
    );
    assert_ne!(login_id, done_id);
    e.want(
        "GET",
        &format!("/repository/npm-public/-/v1/done/{login_id}"),
        None,
        "",
        404,
    )
    .await;
    // ...nor does the same id under another repository.
    e.want(
        "GET",
        &format!("/repository/npm-hosted/-/v1/done/{done_id}"),
        None,
        "",
        404,
    )
    .await;

    // Pending: 202, a JSON body (npm parses it) and Retry-After.
    let resp = e.send("GET", done, &[], Body::empty()).await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert_eq!(resp.headers()["retry-after"], "2");
    let b = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap(), json!({}));

    // The page shows who started the login; it is not cached or framed.
    let resp = e.send("GET", login, &[], Body::empty()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["cache-control"], "no-store");
    assert_eq!(resp.headers()["x-frame-options"], "DENY");
    let page = resp.into_body().collect().await.unwrap().to_bytes();
    let page = String::from_utf8_lossy(&page);
    assert!(page.contains("npm-public") && page.contains("data-state=\"pending\""));

    let form = |u: &str, p: &str| json!({ "username": u, "password": p }).to_string();
    let page_headers = [
        ("content-type", "application/json"),
        ("x-requested-with", "goatgan"),
    ];
    // Without the page's header (a form on another site): refused.
    let resp = e
        .send(
            "POST",
            login,
            &[page_headers[0]],
            form("dev", "dev-password-1"),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = e
        .send("POST", login, &page_headers, form("dev", "wrong"))
        .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = e
        .send("POST", login, &page_headers, form("dev", "dev-password-1"))
        .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // npm's next poll gets the token, once.
    let got: Value = serde_json::from_slice(&e.want("GET", done, None, "", 200).await).unwrap();
    let token = got["token"].as_str().unwrap();
    let bearer = format!("Bearer {token}");
    let who = e
        .json("/repository/npm-public/-/whoami", Some(&bearer))
        .await;
    assert_eq!(who["username"], "dev");
    e.want("GET", done, None, "", 404).await;
    // The page is done too.
    let resp = e.send("GET", login, &[], Body::empty()).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let resp = e
        .send("POST", login, &page_headers, form("dev", "dev-password-1"))
        .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn one_client_cannot_fill_the_pending_web_logins() {
    let e = setup_with("server: { baseUrl: 'https://repo.example/' }").await;
    let start = |peer: &'static str| {
        let e = &e;
        async move {
            e.send_from(
                Some(peer),
                "POST",
                "/repository/npm-public/-/v1/login",
                &[],
                "{}",
            )
            .await
            .status()
        }
    };
    for _ in 0..10 {
        assert_eq!(start("192.0.2.1").await, StatusCode::OK);
    }
    assert_eq!(start("192.0.2.1").await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        start("192.0.2.2").await,
        StatusCode::OK,
        "other clients still log in"
    );
}

async fn search(e: &Env, repo: &str, query: &str, auth: Option<&str>) -> (Vec<String>, u64) {
    let v = e
        .json(&format!("/repository/{repo}/-/v1/search?{query}"), auth)
        .await;
    let names = v["objects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| {
            // npm's printer maps over maintainers.
            assert!(o["package"]["maintainers"].is_array(), "{o}");
            o["package"]["name"].as_str().unwrap().to_string()
        })
        .collect();
    assert!(v["time"].is_string());
    (names, v["total"].as_u64().unwrap())
}

#[tokio::test]
async fn search_hosted_proxy_and_group() {
    let e = setup().await;
    for (name, desc_word) in [
        ("my-pad", "strings"),
        ("internal-lib", "padding"),
        ("other", "x"),
    ] {
        let mut doc: Value =
            serde_json::from_str(&publish_doc(name, "1.0.0", b"T", latest("1.0.0"))).unwrap();
        doc["versions"]["1.0.0"]["description"] = json!(format!("adds {desc_word}"));
        doc["versions"]["1.0.0"]["keywords"] = json!(["Demo"]);
        e.want(
            "PUT",
            &format!("/repository/npm-hosted/{name}"),
            e.admin(),
            &doc.to_string(),
            201,
        )
        .await;
    }
    let admin = e.admin();

    let long = format!(
        "/repository/npm-hosted/-/v1/search?text={}",
        "a+".repeat(513)
    );
    let got = e.want("GET", &long, admin, "", 400).await;
    assert!(String::from_utf8_lossy(&got).contains("longer than"));

    // Hosted: name, description and keywords; names first, then the rest.
    let (names, total) = search(&e, "npm-hosted", "text=pad", admin).await;
    assert_eq!(names, ["my-pad", "internal-lib"]);
    assert_eq!(total, 2);
    let v = e
        .json("/repository/npm-hosted/-/v1/search?text=my-pad", admin)
        .await;
    let p = &v["objects"][0]["package"];
    assert_eq!(p["version"], "1.0.0");
    assert_eq!(p["description"], "adds strings");
    assert_eq!(p["keywords"], json!(["Demo"]));
    assert!(p["date"].is_string());
    assert_eq!(
        search(&e, "npm-hosted", "text=keywords:demo", admin)
            .await
            .1,
        3
    );
    assert_eq!(search(&e, "npm-hosted", "text=", admin).await.1, 3);
    // Paging.
    let (names, total) = search(&e, "npm-hosted", "text=&size=1&from=1", admin).await;
    assert_eq!((names.len(), total), (1, 3));
    assert_eq!(
        search(&e, "npm-hosted", "text=&size=x&from=-3", admin)
            .await
            .0
            .len(),
        3
    );

    // Proxy: the upstream's answer.
    let (names, _) = search(&e, "npmjs", "text=pad", admin).await;
    assert_eq!(names, ["left-pad", "pad-remote"]);

    // Group: members in order, the first member's entry for a name.
    let (names, total) = search(&e, "npm-public", "text=pad", admin).await;
    assert_eq!(names, ["my-pad", "internal-lib", "left-pad", "pad-remote"]);
    assert_eq!(total, 4);
    let (names, _) = search(&e, "npm-public", "text=pad&size=2&from=1", admin).await;
    assert_eq!(names, ["internal-lib", "left-pad"]);

    // Credentials: like reads.
    e.want(
        "GET",
        "/repository/npm-hosted/-/v1/search?text=pad",
        None,
        "",
        401,
    )
    .await;
    let write_only = e.token(&["write"]).await;
    e.want(
        "GET",
        "/repository/npm-hosted/-/v1/search?text=pad",
        Some(&write_only),
        "",
        403,
    )
    .await;
    // The group allows anonymous reads but its members do not: nothing to show.
    let (names, total) = search(&e, "npm-public", "text=pad", None).await;
    assert!(names.is_empty() && total == 0, "{names:?}");
}

#[tokio::test]
async fn offline_proxy_searches_its_cache() {
    let e = setup().await;
    let admin = e.admin();
    // Cache left-pad through the proxy, then go offline.
    e.json("/repository/npmjs/left-pad", admin).await;
    e.svc
        .net
        .set_mode(goatgan_server::config::NetworkMode::Offline);
    let hits = e.up.hits.load(Ordering::SeqCst);
    let (names, total) = search(&e, "npmjs", "text=pad", admin).await;
    assert_eq!(names, ["left-pad"]);
    assert_eq!(total, 1);
    assert_eq!(
        e.up.hits.load(Ordering::SeqCst),
        hits,
        "offline: no upstream call"
    );
    let v = e
        .json("/repository/npmjs/-/v1/search?text=left", admin)
        .await;
    assert_eq!(v["objects"][0]["package"]["version"], "1.3.0");
    assert_eq!(
        v["objects"][0]["package"]["date"],
        "2018-01-01T00:00:00.000Z"
    );
}

#[tokio::test]
async fn proxy_search_falls_back_to_the_cache() {
    let e = setup_with(
        "  - { name: dead, format: npm, kind: proxy, proxy: { url: 'http://127.0.0.1:9/' } }\n",
    )
    .await;
    let (names, total) = search(&e, "dead", "text=pad", e.admin()).await;
    assert!(names.is_empty() && total == 0);
}
