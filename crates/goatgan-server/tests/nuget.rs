//! End-to-end NuGet V3 behavior against an in-process fake nuget.org flat container.

use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::http::StatusCode;
use base64::Engine;
use goatgan_server::config::Config;
use goatgan_server::events::Outcome;
use serde_json::Value;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

fn nupkg(id: &str, version: &str, deps: &str, dll: &[u8]) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    let mut zw = zip::ZipWriter::new(&mut buf);
    let opts = zip::write::SimpleFileOptions::default();
    zw.start_file(format!("{id}.nuspec"), opts).unwrap();
    write!(
        zw,
        r#"<?xml version="1.0" encoding="utf-8"?><package xmlns="http://schemas.microsoft.com/packaging/2013/05/nuspec.xsd"><metadata><id>{id}</id><version>{version}</version><authors>tester</authors><description>{id} test package</description>{deps}</metadata></package>"#
    )
    .unwrap();
    zw.start_file(format!("lib/net8.0/{id}.dll"), opts).unwrap();
    zw.write_all(dll).unwrap();
    zw.finish().unwrap();
    buf.into_inner()
}

struct Env {
    base: String,
    http: reqwest::Client,
    admin: String,
    key: String,
    hits: Arc<AtomicUsize>,
    svc: Arc<goatgan_server::service::Service>,
    _dir: tempfile::TempDir,
}

/// Stand-in for api.nuget.org/v3-flatcontainer.
async fn fake_upstream(hits: Arc<AtomicUsize>) -> String {
    let pkg = nupkg("Remote.Pkg", "3.0.0", "", b"MZ-remote");
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let (h, pkg) = (hits.clone(), pkg.clone());
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            match uri.path() {
                "/v3-flatcontainer/remote.pkg/index.json" => (
                    StatusCode::OK,
                    br#"{"versions":["2.0.0","3.0.0"]}"#.to_vec(),
                ),
                "/v3-flatcontainer/remote.pkg/3.0.0/remote.pkg.3.0.0.nupkg" => {
                    (StatusCode::OK, pkg)
                }
                "/v3-flatcontainer/shared.lib/index.json" => {
                    (StatusCode::OK, br#"{"versions":["1.0.0"]}"#.to_vec())
                }
                _ => (StatusCode::NOT_FOUND, Vec::new()),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v3-flatcontainer/",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn setup() -> Env {
    let hits = Arc::new(AtomicUsize::new(0));
    let up = fake_upstream(hits.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r#"
data: {{ dir: '{data}' }}
network: {{ mode: online }}
repositories:
  - {{ name: nuget-org, format: nuget, kind: proxy, proxy: {{ url: "{up}" }} }}
  - {{ name: nuget-hosted, format: nuget, kind: hosted }}
  - {{ name: nuget-token, format: nuget, kind: hosted, ruleOverrides: {{ nupkg: {{ write: {{ requireToken: true }} }} }} }}
  - {{ name: nuget-closed, format: nuget, kind: hosted, ruleOverrides: {{ nupkg: {{ write: {{ allow: false }} }} }} }}
  - name: nuget-public
    format: nuget
    kind: group
    anonymousRead: true
    group: {{ members: [nuget-hosted, nuget-org] }}
"#,
        data = dir.path().display(),
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let password = ADMIN_PASSWORD.to_string();
    let admin = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("admin:{}", password.trim()))
    );
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc.clone(), &cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut e = Env {
        base,
        http: reqwest::Client::new(),
        admin,
        key: String::new(),
        hits,
        svc,
        _dir: dir,
    };
    e.key = e.token(&["read", "write"]).await;
    e
}

impl Env {
    async fn token(&self, scopes: &[&str]) -> String {
        let body = serde_json::json!({ "name": "nuget", "scopes": scopes }).to_string();
        let resp = self
            .http
            .post(format!("{}/api/admin/tokens", self.base))
            .header("authorization", &self.admin)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
        v["token"].as_str().unwrap().to_string()
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> (StatusCode, Vec<u8>) {
        let mut req = self
            .http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
            .body(body);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = req.send().await.unwrap();
        let s = StatusCode::from_u16(resp.status().as_u16()).unwrap();
        (s, resp.bytes().await.unwrap().to_vec())
    }

    async fn want(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        status: u16,
    ) -> Vec<u8> {
        let (s, body) = self.call(method, path, headers, Vec::new()).await;
        assert_eq!(
            s.as_u16(),
            status,
            "{method} {path}: {}",
            String::from_utf8_lossy(&body)
        );
        body
    }

    async fn json(&self, path: &str) -> Value {
        serde_json::from_slice(&self.want("GET", path, &[], 200).await).unwrap()
    }

    /// Pushes like `dotnet nuget push`: multipart PUT with the API key header.
    async fn push(&self, repo: &str, pkg: &[u8], key: Option<&str>, trailing_slash: bool) -> u16 {
        let auth = key.map(|k| ("x-nuget-apikey", k));
        self.push_as(repo, pkg, auth, trailing_slash).await
    }

    /// Pushes with `auth` as the credential header.
    async fn push_as(
        &self,
        repo: &str,
        pkg: &[u8],
        auth: Option<(&str, &str)>,
        trailing_slash: bool,
    ) -> u16 {
        let mut body = b"--BoUnDaRy\r\nContent-Type: application/octet-stream\r\nContent-Disposition: form-data; name=package; filename=package.nupkg; filename*=utf-8''package.nupkg\r\n\r\n".to_vec();
        body.extend_from_slice(pkg);
        body.extend_from_slice(b"\r\n--BoUnDaRy--\r\n");
        let slash = if trailing_slash { "/" } else { "" };
        let mut h = vec![("content-type", "multipart/form-data; boundary=\"BoUnDaRy\"")];
        h.extend(auth);
        self.call(
            "PUT",
            &format!("/repository/{repo}/v2/package{slash}"),
            &h,
            body,
        )
        .await
        .0
        .as_u16()
    }
}

#[tokio::test]
async fn service_index_by_kind() {
    let e = setup().await;
    // The service index is public (clients read it before authenticating); content is not.
    let hosted = e.json("/repository/nuget-hosted/v3/index.json").await;
    let types: Vec<&str> = hosted["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["@type"].as_str().unwrap())
        .collect();
    assert!(types.contains(&"PackagePublish/2.0.0"), "{types:?}");
    assert!(types.contains(&"RegistrationsBaseUrl/3.6.0"));
    assert_eq!(
        hosted["resources"][0]["@id"],
        format!("{}/repository/nuget-hosted/v3/flatcontainer/", e.base)
    );
    let proxy = e.json("/repository/nuget-org/index.json").await.to_string();
    assert!(!proxy.contains("PackagePublish"), "{proxy}");
    let group = e
        .json("/repository/nuget-public/index.json")
        .await
        .to_string();
    assert!(group.contains("PackageBaseAddress/3.0.0"), "{group}");
    // A forwarded origin from a peer that is not a trusted proxy is ignored.
    let (_, fwd) = e
        .call(
            "GET",
            "/repository/nuget-org/index.json",
            &[
                ("x-forwarded-proto", "https"),
                ("x-forwarded-host", "pkg.example.com"),
            ],
            Vec::new(),
        )
        .await;
    let fwd = String::from_utf8_lossy(&fwd);
    assert!(!fwd.contains("pkg.example.com"), "{fwd}");
    assert!(fwd.contains(&format!(
        "{}/repository/nuget-org/v3/flatcontainer/",
        e.base
    )));

    e.want(
        "GET",
        "/repository/nuget-hosted/v3/flatcontainer/x/index.json",
        &[],
        401,
    )
    .await;
    e.want(
        "GET",
        "/repository/nuget-hosted/v3/registration/x/index.json",
        &[],
        401,
    )
    .await;
    e.want("GET", "/repository/nuget-public/v3/search", &[], 404)
        .await;
}

#[tokio::test]
async fn push_restore_delete() {
    let e = setup().await;
    let key = e.key.clone();
    let p1 = nupkg(
        "Acme.Lib",
        "1.0",
        r#"<dependencies><group targetFramework="net8.0"><dependency id="Dep.A" version="[1.0,)"/></group></dependencies>"#,
        b"MZ-1",
    );
    assert_eq!(e.push("nuget-hosted", &p1, Some(&key), false).await, 201);
    assert_eq!(
        e.push("nuget-hosted", &p1, Some(&key), false).await,
        409,
        "immutable"
    );
    // dotnet pushes to the publish URL with a trailing slash
    let p2 = nupkg("Acme.Lib", "1.1.0-beta.2", "", b"MZ-2");
    assert_eq!(e.push("nuget-hosted", &p2, Some(&key), true).await, 201);
    // no key, a bad key, a read-only token
    assert_eq!(e.push("nuget-hosted", &p2, None, false).await, 401);
    assert_eq!(
        e.push("nuget-hosted", &p2, Some("goatgan_nope"), false)
            .await,
        401
    );
    let read = e.token(&["read"]).await;
    assert_eq!(e.push("nuget-hosted", &p2, Some(&read), false).await, 403);
    assert_eq!(
        e.push("nuget-org", &p1, Some(&key), false).await,
        405,
        "proxies are read-only"
    );
    assert_eq!(
        e.push("nuget-hosted", b"not a zip", Some(&key), false)
            .await,
        400
    );

    let auth = [("x-nuget-apikey", key.as_str())];
    let flat = "/repository/nuget-hosted/v3/flatcontainer/";
    let idx: Value = serde_json::from_slice(
        &e.want("GET", &format!("{flat}acme.lib/index.json"), &auth, 200)
            .await,
    )
    .unwrap();
    assert_eq!(
        idx["versions"],
        serde_json::json!(["1.0.0", "1.1.0-beta.2"])
    );
    // ids and versions are case-insensitive in URLs
    let got = e
        .want(
            "GET",
            &format!("{flat}Acme.Lib/1.0.0/Acme.Lib.1.0.0.nupkg"),
            &auth,
            200,
        )
        .await;
    assert_eq!(got, p1);
    let spec = e
        .want(
            "GET",
            &format!("{flat}acme.lib/1.0.0/acme.lib.nuspec"),
            &auth,
            200,
        )
        .await;
    assert!(String::from_utf8_lossy(&spec).contains("<id>Acme.Lib</id>"));

    // registration metadata for `dotnet add package`
    let reg: Value = serde_json::from_slice(
        &e.want(
            "GET",
            "/repository/nuget-hosted/v3/registration/acme.lib/index.json",
            &auth,
            200,
        )
        .await,
    )
    .unwrap();
    let page = &reg["items"][0];
    assert_eq!(
        (page["lower"].as_str(), page["upper"].as_str()),
        (Some("1.0.0"), Some("1.1.0-beta.2"))
    );
    let leaf = &page["items"][0];
    assert_eq!(leaf["catalogEntry"]["id"], "Acme.Lib");
    assert_eq!(leaf["catalogEntry"]["description"], "Acme.Lib test package");
    assert_eq!(
        leaf["catalogEntry"]["dependencyGroups"][0]["dependencies"][0]["id"],
        "Dep.A"
    );
    assert_eq!(
        leaf["packageContent"],
        format!("{}{flat}acme.lib/1.0.0/acme.lib.1.0.0.nupkg", e.base)
    );

    // delete one version ("1.0" normalizes to 1.0.0)
    e.want(
        "DELETE",
        "/repository/nuget-hosted/v2/package/Acme.Lib/1.0",
        &auth,
        204,
    )
    .await;
    e.want(
        "DELETE",
        "/repository/nuget-hosted/v2/package/Acme.Lib/1.0",
        &auth,
        404,
    )
    .await;
    e.want(
        "GET",
        &format!("{flat}acme.lib/1.0.0/acme.lib.1.0.0.nupkg"),
        &auth,
        404,
    )
    .await;
    let idx: Value = serde_json::from_slice(
        &e.want("GET", &format!("{flat}acme.lib/index.json"), &auth, 200)
            .await,
    )
    .unwrap();
    assert_eq!(idx["versions"], serde_json::json!(["1.1.0-beta.2"]));
    // removing the last version removes the index
    e.want(
        "DELETE",
        "/repository/nuget-hosted/v2/package/acme.lib/1.1.0-BETA.2/",
        &auth,
        204,
    )
    .await;
    e.want("GET", &format!("{flat}acme.lib/index.json"), &auth, 404)
        .await;
    e.want(
        "GET",
        "/repository/nuget-hosted/v3/registration/acme.lib/index.json",
        &auth,
        404,
    )
    .await;

    let audit = e.svc.db.recent_audit(20).await.unwrap();
    let actions: Vec<_> = audit.iter().map(|a| a.action.as_str()).collect();
    assert!(
        actions.contains(&"asset.put") && actions.contains(&"asset.delete"),
        "{actions:?}"
    );
}

/// A push stores each file under its rule's write policy, though the push URL
/// itself matches no rule.
#[tokio::test]
async fn push_follows_the_package_rule() {
    let e = setup().await;
    let pkg = nupkg("Acme.Rules", "1.0.0", "", b"MZ");
    let password = Some(("authorization", e.admin.as_str()));
    let key = Some(("x-nuget-apikey", e.key.as_str()));
    assert_eq!(e.push_as("nuget-token", &pkg, password, false).await, 401);
    assert_eq!(e.push_as("nuget-token", &pkg, key, false).await, 201);
    assert_eq!(e.push_as("nuget-closed", &pkg, key, false).await, 400);
    let closed = e.svc.repo("nuget-closed").unwrap();
    assert!(e
        .svc
        .db
        .list_assets(closed.id, "")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn proxy_and_group() {
    let e = setup().await;
    let key = e.key.clone();
    let internal = nupkg("Remote.Pkg", "9.0.0-internal", "", b"MZ-internal");
    assert_eq!(
        e.push("nuget-hosted", &internal, Some(&key), false).await,
        201
    );
    let shared = nupkg("Shared.Lib", "2.0.0", "", b"MZ-shared");
    assert_eq!(
        e.push("nuget-hosted", &shared, Some(&key), false).await,
        201
    );

    // The proxy serves nuget.org's flat container and caches the package.
    let org = "/repository/nuget-org/v3/flatcontainer/";
    let auth = [("x-nuget-apikey", key.as_str())];
    let idx = e
        .want("GET", &format!("{org}Remote.Pkg/index.json"), &auth, 200)
        .await;
    assert_eq!(idx, br#"{"versions":["2.0.0","3.0.0"]}"#);
    let pkg = format!("{org}remote.pkg/3.0.0/remote.pkg.3.0.0.nupkg");
    e.want("GET", &pkg, &auth, 200).await;
    let hits = e.hits.load(Ordering::SeqCst);
    e.want("GET", &pkg, &auth, 200).await;
    assert_eq!(
        e.hits.load(Ordering::SeqCst),
        hits,
        "packages are cached forever"
    );

    // A package the hosted member holds is not looked up upstream; others are.
    let flat_pub = "/repository/nuget-public/v3/flatcontainer/";
    let merged: Value = serde_json::from_slice(
        &e.want("GET", &format!("{flat_pub}remote.pkg/index.json"), &[], 200)
            .await,
    )
    .unwrap();
    assert_eq!(merged["versions"], serde_json::json!(["9.0.0-internal"]));
    let merged: Value = serde_json::from_slice(
        &e.want("GET", &format!("{flat_pub}shared.lib/index.json"), &[], 200)
            .await,
    )
    .unwrap();
    assert_eq!(merged["versions"], serde_json::json!(["2.0.0"]));
    // from hosted, never from the proxy
    let got = e
        .want(
            "GET",
            &format!("{flat_pub}remote.pkg/9.0.0-internal/remote.pkg.9.0.0-internal.nupkg"),
            &[],
            200,
        )
        .await;
    assert_eq!(got, internal);
    e.want(
        "GET",
        &format!("{flat_pub}remote.pkg/3.0.0/remote.pkg.3.0.0.nupkg"),
        &[],
        404,
    )
    .await;
    e.want("GET", &format!("{flat_pub}nope/index.json"), &[], 404)
        .await;

    // registration for groups and proxies is derived from the version list
    let reg = e
        .json("/repository/nuget-public/v3/registration/remote.pkg/index.json")
        .await;
    let page = &reg["items"][0];
    assert_eq!(page["count"], 1);
    assert_eq!(page["upper"], "9.0.0-internal");
    assert_eq!(
        page["items"][0]["packageContent"],
        format!(
            "{}{flat_pub}remote.pkg/9.0.0-internal/remote.pkg.9.0.0-internal.nupkg",
            e.base
        )
    );
    e.want(
        "GET",
        "/repository/nuget-public/v3/registration/nope/index.json",
        &[],
        404,
    )
    .await;
    let reg = e
        .call(
            "GET",
            "/repository/nuget-org/v3/registration/remote.pkg/index.json",
            &auth,
            Vec::new(),
        )
        .await;
    assert_eq!(reg.0, StatusCode::OK);

    // Groups are read-only too.
    assert_eq!(
        e.push("nuget-public", &shared, Some(&key), false).await,
        405
    );
}

/// Deleting a package file directly (not through `nuget delete`) must keep the
/// version list consistent, otherwise clients are told about a version whose
/// file is gone.
#[tokio::test]
async fn direct_file_delete_updates_version_list() {
    let e = setup().await;
    let key = e.key.clone();
    for v in ["1.0.0", "2.0.0"] {
        let p = nupkg("Solo", v, "", b"MZ");
        assert_eq!(e.push("nuget-hosted", &p, Some(&key), false).await, 201);
    }
    let auth = [("x-nuget-apikey", key.as_str())];
    e.want(
        "DELETE",
        "/repository/nuget-hosted/solo/2.0.0/solo.2.0.0.nupkg",
        &auth,
        204,
    )
    .await;
    let idx = e
        .want(
            "GET",
            "/repository/nuget-hosted/v3/flatcontainer/solo/index.json",
            &auth,
            200,
        )
        .await;
    assert_eq!(idx, br#"{"versions":["1.0.0"]}"#);
}

/// A .nuspec stored by a plain PUT is not size-checked like a push, so
/// registration skips one over the push limit instead of reading it.
#[tokio::test]
async fn registration_skips_oversized_nuspecs() {
    let e = setup().await;
    let key = e.key.clone();
    let p = nupkg("Fat", "1.0.0", "", b"MZ");
    assert_eq!(e.push("nuget-hosted", &p, Some(&key), false).await, 201);
    let reg = "/repository/nuget-hosted/v3/registration/fat/index.json";
    let auth = [("x-nuget-apikey", key.as_str())];
    let entry = |v: &Value| v["items"][0]["items"][0]["catalogEntry"].clone();
    let before: Value = serde_json::from_slice(&e.want("GET", reg, &auth, 200).await).unwrap();
    assert_eq!(entry(&before)["id"], "Fat");

    let big = format!(
        "<?xml version=\"1.0\"?><package><metadata><id>Fat</id><version>1.0.0</version>\
         <description>{}</description></metadata></package>",
        "d".repeat(3 << 20)
    );
    // A plain PUT into a new version folder, which push would never store.
    for (path, data) in [
        ("fat/2.0.0/fat.nuspec", big.into_bytes()),
        ("fat/2.0.0/fat.2.0.0.nupkg", b"PK".to_vec()),
    ] {
        let (s, body) = e
            .call(
                "PUT",
                &format!("/repository/nuget-hosted/{path}"),
                &auth,
                data,
            )
            .await;
        assert!(
            s.is_success(),
            "{path} {s}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let after: Value = serde_json::from_slice(&e.want("GET", reg, &auth, 200).await).unwrap();
    let entries = after["items"][0]["items"].as_array().unwrap();
    let v2 = entries
        .iter()
        .map(|i| &i["catalogEntry"])
        .find(|c| c["version"] == "2.0.0")
        .expect("2.0.0 listed");
    assert_eq!(v2["description"], "");
    assert_eq!(entry(&after)["id"], "Fat");
}

#[tokio::test]
async fn large_push_round_trips_exact_bytes() {
    let e = setup().await;
    let key = e.key.clone();
    // Incompressible-ish, several MiB, with bytes that resemble the multipart delimiter.
    let mut dll = Vec::with_capacity(6 << 20);
    let mut x: u32 = 0x1234_5678;
    while dll.len() < 6 << 20 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        dll.extend_from_slice(&x.to_le_bytes());
        if x.is_multiple_of(4096) {
            dll.extend_from_slice(b"\r\n--BoUnDaR\0");
        }
    }
    let pkg = nupkg("Big.Pkg", "1.0.0", "", &dll);
    assert_eq!(e.push("nuget-hosted", &pkg, Some(&key), true).await, 201);
    let got = e
        .want(
            "GET",
            "/repository/nuget-hosted/v3/flatcontainer/big.pkg/1.0.0/big.pkg.1.0.0.nupkg",
            &[("x-nuget-apikey", key.as_str())],
            200,
        )
        .await;
    assert!(
        got == pkg,
        "stored package differs ({} vs {} bytes)",
        got.len(),
        pkg.len()
    );
    // the manifest was stored separately and a retry of the same push is refused
    e.want(
        "GET",
        "/repository/nuget-hosted/v3/flatcontainer/big.pkg/1.0.0/big.pkg.nuspec",
        &[("x-nuget-apikey", key.as_str())],
        200,
    )
    .await;
    assert_eq!(e.push("nuget-hosted", &pkg, Some(&key), true).await, 409);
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
async fn console_sees_where_registrations_came_from() {
    let e = setup().await;
    let auth = [("x-nuget-apikey", e.key.as_str())];
    // Registrations are built by the format from the proxied version list.
    let reg = "/repository/nuget-org/v3/registration/remote.pkg/index.json";
    e.want("GET", reg, &auth, 200).await;
    e.want("GET", reg, &auth, 200).await;
    let reg = "/repository/nuget-public/v3/registration/remote.pkg/index.json";
    e.want("GET", reg, &[], 200).await;
    e.want("GET", "/repository/nuget-public/v3/index.json", &[], 200)
        .await;
    e.want(
        "GET",
        "/repository/nuget-public/v3/registration/nope/index.json",
        &[],
        404,
    )
    .await;
    let (org, public) = (|| "nuget-org".to_string(), || "nuget-public".to_string());
    assert_eq!(
        reported(&e),
        [
            (org(), None, Outcome::Fetch),
            (org(), None, Outcome::Hit),
            (public(), Some(org()), Outcome::Hit),
            (public(), None, Outcome::Hit),
            (public(), None, Outcome::Miss),
        ]
    );
}
