//! End-to-end OCI Distribution API behavior against an in-process fake
//! registry that, like Docker Hub, wants a Bearer token from its realm.

use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, StatusCode};
use base64::Engine;
use goatgan_server::config::{Config, NetworkMode};
use goatgan_server::events::Outcome;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn digest(data: &[u8]) -> String {
    format!("sha256:{}", sha(data))
}

fn manifest(media: &str, config: &[u8], layers: &[&[u8]]) -> Vec<u8> {
    let desc = |d: &[u8], t: &str| json!({ "mediaType": t, "digest": digest(d), "size": d.len() });
    serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": media,
        "config": desc(config, "application/vnd.oci.image.config.v1+json"),
        "layers": layers.iter().map(|l| desc(l, "application/vnd.oci.image.layer.v1.tar+gzip")).collect::<Vec<_>>(),
    }))
    .unwrap()
}

fn index(manifests: &[&[u8]]) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": OCI_INDEX,
        "manifests": manifests.iter().map(|m| json!({
            "mediaType": OCI_MANIFEST, "digest": digest(m), "size": m.len(),
            "platform": { "architecture": "amd64", "os": "linux" },
        })).collect::<Vec<_>>(),
    }))
    .unwrap()
}

/// Content of the fake upstream image `team/app`.
struct Remote {
    config: Vec<u8>,
    layer: Vec<u8>,
    manifest: Vec<u8>,
    index: Vec<u8>,
}

impl Remote {
    fn new() -> Self {
        let config = br#"{"architecture":"amd64","os":"linux"}"#.to_vec();
        let layer = b"remote layer bytes".to_vec();
        let manifest = manifest(OCI_MANIFEST, &config, &[&layer]);
        let index = index(&[&manifest]);
        Remote {
            config,
            layer,
            manifest,
            index,
        }
    }
}

/// The one referrer the fake upstream lists (for `team/app`'s platform manifest).
const REMOTE_SIG: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

const BAD_BLOB: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

/// A registry that answers 401 with a Bearer challenge until the client
/// brings the token its `/token` realm hands out.
async fn fake_upstream(hits: Arc<Mutex<Vec<String>>>) -> String {
    let r = Arc::new(Remote::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let realm = format!("{origin}/token");
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri, headers: HeaderMap| {
        let (r, hits, realm) = (r.clone(), hits.clone(), realm.clone());
        async move {
            let path = uri.path().to_string();
            hits.lock().unwrap().push(path.clone());
            if path == "/token" {
                assert!(uri.query().unwrap_or_default().contains("scope=repository"));
                return (
                    StatusCode::OK,
                    HeaderMap::new(),
                    br#"{"token":"up-token","expires_in":300}"#.to_vec(),
                );
            }
            if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer up-token")
            {
                let mut h = HeaderMap::new();
                h.insert(
                    "www-authenticate",
                    format!(
                        r#"Bearer realm="{realm}",service="fake",scope="repository:team/app:pull""#
                    )
                    .parse()
                    .unwrap(),
                );
                return (StatusCode::UNAUTHORIZED, h, Vec::new());
            }
            // Docker Hub refuses a valid token for repositories that do not exist.
            if path.starts_with("/v2/team/private/") {
                return (StatusCode::UNAUTHORIZED, HeaderMap::new(), Vec::new());
            }
            let accept = headers
                .get("accept")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let manifest_req = path.contains("/manifests/");
            if manifest_req {
                assert!(
                    accept.contains(OCI_INDEX),
                    "manifest fetch without Accept: {accept}"
                );
            }
            let body = match path.as_str() {
                "/v2/team/app/tags/list" => {
                    Some(br#"{"name":"team/app","tags":["1.0","0.9"]}"#.to_vec())
                }
                "/v2/team/app/manifests/1.0" => Some(r.index.clone()),
                p if p == format!("/v2/team/app/manifests/{}", digest(&r.index)) => {
                    Some(r.index.clone())
                }
                p if p == format!("/v2/team/app/manifests/{}", digest(&r.manifest)) => {
                    Some(r.manifest.clone())
                }
                p if p == format!("/v2/team/app/blobs/{}", digest(&r.config)) => {
                    Some(r.config.clone())
                }
                p if p == format!("/v2/team/app/blobs/{}", digest(&r.layer)) => {
                    Some(r.layer.clone())
                }
                p if p == format!("/v2/team/app/referrers/{}", digest(&r.manifest)) => Some(
                    serde_json::to_vec(&json!({
                        "schemaVersion": 2,
                        "mediaType": OCI_INDEX,
                        "manifests": [{
                            "mediaType": OCI_MANIFEST,
                            "digest": REMOTE_SIG,
                            "size": 10,
                            "artifactType": "application/vnd.remote.sig",
                        }],
                    }))
                    .unwrap(),
                ),
                p if p == format!("/v2/team/app/blobs/{BAD_BLOB}") => {
                    Some(b"not what the digest says".to_vec())
                }
                _ => None,
            };
            match body {
                Some(b) => (StatusCode::OK, HeaderMap::new(), b),
                None => (StatusCode::NOT_FOUND, HeaderMap::new(), Vec::new()),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

struct Env {
    base: String,
    http: reqwest::Client,
    admin: String,
    /// `Basic admin:<goatgan_ token>` with read+write scopes.
    token_basic: String,
    hits: Arc<Mutex<Vec<String>>>,
    svc: Arc<goatgan_server::service::Service>,
    dir: tempfile::TempDir,
}

async fn setup() -> Env {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let up = fake_upstream(hits.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r#"
data: {{ dir: '{data}' }}
network: {{ mode: online }}
repositories:
  - {{ name: docker-hosted, format: docker, kind: hosted }}
  - {{ name: docker-base, format: docker, kind: hosted, anonymousRead: true }}
  - {{ name: docker-closed, format: docker, kind: hosted, ruleOverrides: {{ blob: {{ write: {{ allow: false }} }} }} }}
  - {{ name: docker-remote, format: docker, kind: proxy, proxy: {{ url: "{up}" }} }}
  - name: docker
    format: docker
    kind: group
    anonymousRead: true
    group: {{ members: [docker-hosted, docker-remote] }}
  - {{ name: files, format: raw, kind: hosted }}
"#,
        data = dir.path().display(),
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let password = ADMIN_PASSWORD.to_string();
    let basic = |u: &str, p: &str| {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))
        )
    };
    let admin = basic("admin", password.trim());
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc.clone(), &cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut e = Env {
        base,
        http: reqwest::Client::new(),
        admin,
        token_basic: String::new(),
        hits,
        svc,
        dir,
    };
    let t = e.token(&["read", "write"]).await;
    e.token_basic = basic("admin", &t);
    e
}

struct Resp {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    fn code(&self) -> String {
        self.json()["errors"][0]["code"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

impl Env {
    async fn token(&self, scopes: &[&str]) -> String {
        let r = self
            .http
            .post(format!("{}/api/admin/tokens", self.base))
            .header("authorization", &self.admin)
            .header("content-type", "application/json")
            .body(json!({ "name": "docker", "scopes": scopes }).to_string())
            .send()
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&r.bytes().await.unwrap()).unwrap();
        v["token"].as_str().unwrap().to_string()
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        auth: Option<&str>,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Resp {
        let url = if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{}{path}", self.base)
        };
        let mut req = self.http.request(method.parse().unwrap(), url).body(body);
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let r = req.send().await.unwrap();
        Resp {
            status: r.status().as_u16(),
            headers: r.headers().clone(),
            body: r.bytes().await.unwrap().to_vec(),
        }
    }

    /// As the pushing user (Basic with a goatgan_ token, like `docker login -p goatgan_...`).
    async fn push(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Resp {
        self.call(method, path, Some(&self.token_basic.clone()), headers, body)
            .await
    }

    async fn get(&self, path: &str) -> Resp {
        self.call(
            "GET",
            path,
            Some(&self.token_basic.clone()),
            &[],
            Vec::new(),
        )
        .await
    }

    async fn push_blob(&self, name: &str, data: &[u8]) {
        let r = self
            .push(
                "POST",
                &format!("/v2/{name}/blobs/uploads/?digest={}", digest(data)),
                &[],
                data.to_vec(),
            )
            .await;
        assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    }

    async fn push_manifest(&self, name: &str, reference: &str, media: &str, data: &[u8]) -> Resp {
        self.push(
            "PUT",
            &format!("/v2/{name}/manifests/{reference}"),
            &[("content-type", media)],
            data.to_vec(),
        )
        .await
    }

    /// The `WWW-Authenticate` a 401 carries (no `server.baseUrl` in these tests,
    /// so the realm is on the host the client used).
    fn challenge(&self, scope: Option<&str>) -> String {
        let host = self.base.trim_start_matches("http://");
        let mut c = format!(r#"Bearer realm="{}/v2/token",service="{host}""#, self.base);
        if let Some(s) = scope {
            c.push_str(&format!(r#",scope="{s}""#));
        }
        c
    }

    fn upstream_hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn login_and_access() {
    let e = setup().await;
    // The ping challenges anonymous clients so `docker login` sends credentials.
    let r = e.call("GET", "/v2/", None, &[], Vec::new()).await;
    assert_eq!(r.status, 401);
    assert_eq!(r.header("www-authenticate"), e.challenge(None));
    assert_eq!(r.header("docker-distribution-api-version"), "registry/2.0");
    assert_eq!(r.code(), "UNAUTHORIZED");
    assert_eq!(
        e.call("GET", "/v2/", Some(&e.admin), &[], Vec::new())
            .await
            .status,
        200
    );
    assert_eq!(
        e.call("GET", "/v2", Some(&e.token_basic), &[], Vec::new())
            .await
            .status,
        200
    );
    let bearer = format!("Bearer {}", e.token(&["read"]).await);
    assert_eq!(
        e.call("GET", "/v2/", Some(&bearer), &[], Vec::new())
            .await
            .status,
        200
    );
    let bad = "Basic YWRtaW46d3Jvbmc="; // admin:wrong
    let r = e.call("GET", "/v2/", Some(bad), &[], Vec::new()).await;
    assert_eq!(
        (r.status, r.header("www-authenticate")),
        (401, e.challenge(None).as_str())
    );

    // Reads: anonymous only where the repository allows it.
    let r = e
        .call(
            "GET",
            "/v2/docker-hosted/app/tags/list",
            None,
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(
        (r.status, r.header("www-authenticate")),
        (
            401,
            e.challenge(Some("repository:docker-hosted/app:pull"))
                .as_str()
        )
    );
    let r = e
        .call(
            "GET",
            "/v2/docker-base/app/tags/list",
            None,
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!((r.status, r.code().as_str()), (404, "NAME_UNKNOWN"));
    // Logged-out podman sends an empty Basic login: anonymous, not a failed login.
    let r = e
        .call(
            "GET",
            "/v2/docker-base/app/tags/list",
            Some("Basic Og=="),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(r.status, 404);
    // A read-only token cannot push.
    let r = e
        .call(
            "POST",
            "/v2/docker-hosted/app/blobs/uploads/",
            Some(&bearer),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!((r.status, r.code().as_str()), (403, "DENIED"));
    let r = e
        .call(
            "POST",
            "/v2/docker-base/app/blobs/uploads/",
            None,
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(r.status, 401);

    // Names: <repository>/<image>, the repository must be a Docker one.
    for (path, status, code) in [
        ("/v2/nope/app/tags/list", 404, "NAME_UNKNOWN"),
        ("/v2/files/app/tags/list", 404, "NAME_UNKNOWN"),
        ("/v2/docker-hosted/tags/list", 400, "NAME_INVALID"),
        ("/v2/docker-hosted/App/tags/list", 400, "NAME_INVALID"),
        ("/v2/docker-hosted/a/_blobs/tags/list", 400, "NAME_INVALID"),
        ("/v2/_catalog", 404, "UNSUPPORTED"),
    ] {
        let r = e.get(path).await;
        assert_eq!((r.status, r.code().as_str()), (status, code), "{path}");
    }
}

#[tokio::test]
async fn push_pull_delete_hosted() {
    let e = setup().await;
    let name = "docker-hosted/team/app";
    let config = br#"{"os":"linux"}"#.to_vec();
    let layer: Vec<u8> = (0..100_000u32).flat_map(|i| i.to_le_bytes()).collect();

    // Monolithic upload.
    let r = e
        .push(
            "POST",
            &format!("/v2/{name}/blobs/uploads/?digest={}", digest(&config)),
            &[],
            config.clone(),
        )
        .await;
    assert_eq!(r.status, 201);
    assert_eq!(
        r.header("location"),
        format!("/v2/{name}/blobs/{}", digest(&config))
    );
    assert_eq!(r.header("docker-content-digest"), digest(&config));
    let r = e
        .push(
            "POST",
            &format!("/v2/{name}/blobs/uploads/?digest={}", digest(b"x")),
            &[],
            b"y".to_vec(),
        )
        .await;
    assert_eq!((r.status, r.code().as_str()), (400, "DIGEST_INVALID"));

    // Chunked upload: POST, PATCH, PATCH, PUT with the last chunk.
    let r = e
        .push(
            "POST",
            &format!("/v2/{name}/blobs/uploads/"),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!((r.status, r.header("range")), (202, "0-0"));
    let loc = r.header("location").to_string();
    assert!(
        loc.starts_with(&format!("/v2/{name}/blobs/uploads/")),
        "{loc}"
    );
    assert_eq!(
        r.header("docker-upload-uuid"),
        loc.rsplit('/').next().unwrap()
    );
    let (a, rest) = layer.split_at(150_000);
    let (b, c) = rest.split_at(150_000);
    let r = e
        .push(
            "PATCH",
            &loc,
            &[("content-range", &format!("0-{}", a.len() - 1))],
            a.to_vec(),
        )
        .await;
    assert_eq!(
        (r.status, r.header("range").to_string()),
        (202, format!("0-{}", a.len() - 1))
    );
    // A chunk that does not continue the upload is refused with the current range.
    let r = e
        .push(
            "PATCH",
            &loc,
            &[("content-range", "5-9")],
            b"xxxxx".to_vec(),
        )
        .await;
    assert_eq!(
        (r.status, r.header("range").to_string()),
        (416, format!("0-{}", a.len() - 1))
    );
    let r = e.push("PATCH", &loc, &[], b.to_vec()).await;
    assert_eq!(r.status, 202);
    let r = e.push("GET", &loc, &[], Vec::new()).await;
    assert_eq!(
        (r.status, r.header("range").to_string()),
        (204, format!("0-{}", a.len() + b.len() - 1))
    );
    let r = e
        .push(
            "PUT",
            &format!("{loc}?digest={}", digest(&layer)),
            &[],
            c.to_vec(),
        )
        .await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.header("docker-content-digest"), digest(&layer));
    assert_eq!(e.push("GET", &loc, &[], Vec::new()).await.status, 404);

    // An upload that does not hash to its digest is dropped.
    let r = e
        .push(
            "POST",
            &format!("/v2/{name}/blobs/uploads/"),
            &[],
            Vec::new(),
        )
        .await;
    let loc2 = r.header("location").to_string();
    let r = e
        .push(
            "PUT",
            &format!("{loc2}?digest={}", digest(b"other")),
            &[],
            b"bytes".to_vec(),
        )
        .await;
    assert_eq!((r.status, r.code().as_str()), (400, "DIGEST_INVALID"));
    // Cancelled uploads are gone too.
    let r = e
        .push(
            "POST",
            &format!("/v2/{name}/blobs/uploads/"),
            &[],
            Vec::new(),
        )
        .await;
    let loc3 = r.header("location").to_string();
    assert_eq!(e.push("DELETE", &loc3, &[], Vec::new()).await.status, 204);
    assert_eq!(
        e.push("PATCH", &loc3, &[], b"x".to_vec()).await.code(),
        "BLOB_UPLOAD_UNKNOWN"
    );

    let r = e
        .call(
            "HEAD",
            &format!("/v2/{name}/blobs/{}", digest(&layer)),
            Some(&e.token_basic),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(
        (r.status, r.header("content-length").to_string()),
        (200, layer.len().to_string())
    );
    assert_eq!(
        e.get(&format!("/v2/{name}/blobs/{}", digest(&layer)))
            .await
            .body,
        layer
    );
    let r = e
        .get(&format!("/v2/{name}/blobs/{}", digest(b"missing")))
        .await;
    assert_eq!((r.status, r.code().as_str()), (404, "BLOB_UNKNOWN"));

    // Manifests need their blobs.
    let orphan = manifest(OCI_MANIFEST, &config, &[b"never pushed"]);
    let r = e.push_manifest(name, "bad", OCI_MANIFEST, &orphan).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (400, "MANIFEST_BLOB_UNKNOWN")
    );
    assert_eq!(
        r.json()["errors"][0]["detail"]["digest"],
        digest(b"never pushed")
    );
    let r = e
        .push_manifest(name, "bad", OCI_MANIFEST, b"{\"schemaVersion\":1}")
        .await;
    assert_eq!((r.status, r.code().as_str()), (400, "MANIFEST_INVALID"));

    let m = manifest(OCI_MANIFEST, &config, &[&layer]);
    let r = e.push_manifest(name, "1.0", OCI_MANIFEST, &m).await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.header("docker-content-digest"), digest(&m));
    assert_eq!(
        r.header("location"),
        format!("/v2/{name}/manifests/{}", digest(&m))
    );
    let r = e
        .push_manifest(name, &digest(b"something else"), OCI_MANIFEST, &m)
        .await;
    assert_eq!((r.status, r.code().as_str()), (400, "DIGEST_INVALID"));

    for reference in ["1.0".to_string(), digest(&m)] {
        let r = e.get(&format!("/v2/{name}/manifests/{reference}")).await;
        assert_eq!(r.status, 200);
        assert_eq!(r.body, m);
        assert_eq!(r.header("content-type"), OCI_MANIFEST);
        assert_eq!(r.header("docker-content-digest"), digest(&m));
    }
    let r = e
        .call(
            "HEAD",
            &format!("/v2/{name}/manifests/1.0"),
            Some(&e.token_basic),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(
        (r.status, r.header("content-length").to_string()),
        (200, m.len().to_string())
    );
    assert!(r.body.is_empty());

    // Docker schema 2 and an index (manifest list) over both.
    let dm = manifest(DOCKER_MANIFEST, &config, &[&layer]);
    assert_eq!(
        e.push_manifest(name, &digest(&dm), DOCKER_MANIFEST, &dm)
            .await
            .status,
        201
    );
    assert_eq!(
        e.get(&format!("/v2/{name}/manifests/{}", digest(&dm)))
            .await
            .header("content-type"),
        DOCKER_MANIFEST
    );
    let idx = index(&[&m, &dm]);
    let r = e.push_manifest(name, "multi", OCI_INDEX, &idx).await;
    assert_eq!(r.status, 201);
    let missing_child = index(&[&manifest(OCI_MANIFEST, b"{}", &[])]);
    let r = e
        .push_manifest(name, "broken", OCI_INDEX, &missing_child)
        .await;
    assert_eq!((r.status, r.code().as_str()), (400, "MANIFEST_UNKNOWN"));
    assert_eq!(
        e.get(&format!("/v2/{name}/manifests/multi"))
            .await
            .header("content-type"),
        OCI_INDEX
    );

    // Tag list with pagination.
    let r = e.get(&format!("/v2/{name}/tags/list")).await;
    assert_eq!(r.json(), json!({ "name": name, "tags": ["1.0", "multi"] }));
    let r = e.get(&format!("/v2/{name}/tags/list?n=1")).await;
    assert_eq!(r.json()["tags"], json!(["1.0"]));
    assert_eq!(
        r.header("link"),
        format!("</v2/{name}/tags/list?n=1&last=1.0>; rel=\"next\"")
    );
    assert_eq!(
        e.get(&format!("/v2/{name}/tags/list?last=1.0"))
            .await
            .json()["tags"],
        json!(["multi"])
    );

    // The same assets are visible as plain files under /repository/.
    let r = e.get("/repository/docker-hosted/team/app/_tags/1.0").await;
    assert_eq!((r.status, r.body.clone()), (200, m.clone()));
    let r = e
        .push(
            "PUT",
            "/repository/docker-hosted/team/app/_tags/x",
            &[],
            b"not a manifest".to_vec(),
        )
        .await;
    assert_eq!(r.status, 400);

    // Deleting a tag leaves the manifest; deleting a digest removes its tags.
    assert_eq!(
        e.push(
            "DELETE",
            &format!("/v2/{name}/manifests/multi"),
            &[],
            Vec::new()
        )
        .await
        .status,
        202
    );
    assert_eq!(
        e.get(&format!("/v2/{name}/manifests/multi")).await.code(),
        "MANIFEST_UNKNOWN"
    );
    assert_eq!(
        e.get(&format!("/v2/{name}/manifests/{}", digest(&idx)))
            .await
            .status,
        200
    );
    assert_eq!(
        e.get(&format!("/v2/{name}/tags/list")).await.json()["tags"],
        json!(["1.0"])
    );
    let r = e.push_manifest(name, "latest", OCI_MANIFEST, &m).await;
    assert_eq!(r.status, 201);
    assert_eq!(
        e.push(
            "DELETE",
            &format!("/v2/{name}/manifests/{}", digest(&m)),
            &[],
            Vec::new()
        )
        .await
        .status,
        202
    );
    for reference in ["1.0", "latest"] {
        assert_eq!(
            e.get(&format!("/v2/{name}/manifests/{reference}"))
                .await
                .status,
            404
        );
    }
    assert_eq!(
        e.get(&format!("/v2/{name}/tags/list")).await.code(),
        "NAME_UNKNOWN"
    );
    assert_eq!(
        e.push(
            "DELETE",
            &format!("/v2/{name}/manifests/{}", digest(&m)),
            &[],
            Vec::new()
        )
        .await
        .status,
        404
    );

    assert_eq!(
        e.push(
            "DELETE",
            &format!("/v2/{name}/blobs/{}", digest(&config)),
            &[],
            Vec::new()
        )
        .await
        .status,
        202
    );
    assert_eq!(
        e.get(&format!("/v2/{name}/blobs/{}", digest(&config)))
            .await
            .code(),
        "BLOB_UNKNOWN"
    );
}

#[tokio::test]
async fn open_uploads_are_limited_per_caller() {
    let e = setup().await;
    let start = "/v2/docker-hosted/app/blobs/uploads/";
    let mut first = String::new();
    for i in 0..256 {
        let r = e.push("POST", start, &[], Vec::new()).await;
        assert_eq!(r.status, 202, "upload {i}");
        if i == 0 {
            first = r.header("location").to_string();
        }
    }
    let r = e.push("POST", start, &[], Vec::new()).await;
    assert_eq!((r.status, r.code().as_str()), (429, "TOOMANYREQUESTS"));
    assert_eq!(e.push("DELETE", &first, &[], Vec::new()).await.status, 204);
    assert_eq!(e.push("POST", start, &[], Vec::new()).await.status, 202);
}

#[tokio::test]
async fn cross_mount_shares_blobs() {
    let e = setup().await;
    let layer = b"base layer shared by many images".to_vec();
    e.push_blob("docker-base/os", &layer).await;

    let mount = format!(
        "/v2/docker-hosted/app/blobs/uploads/?mount={}&from=docker-base/os",
        digest(&layer)
    );
    let r = e.push("POST", &mount, &[], Vec::new()).await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(
        r.header("location"),
        format!("/v2/docker-hosted/app/blobs/{}", digest(&layer))
    );
    assert_eq!(
        e.get(&format!("/v2/docker-hosted/app/blobs/{}", digest(&layer)))
            .await
            .body,
        layer
    );
    // Mounting what is not there (or not readable) falls back to an upload.
    let r = e
        .push(
            "POST",
            &format!(
                "/v2/docker-hosted/app/blobs/uploads/?mount={}&from=docker-base/other",
                digest(b"zz")
            ),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(r.status, 202);
    // A repository whose rules refuse blobs takes no mount either.
    let r = e
        .push(
            "POST",
            &format!(
                "/v2/docker-closed/app/blobs/uploads/?mount={}&from=docker-base/os",
                digest(&layer)
            ),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(r.status, 202);
    assert_eq!(
        e.get(&format!("/v2/docker-closed/app/blobs/{}", digest(&layer)))
            .await
            .code(),
        "BLOB_UNKNOWN"
    );
    // The same bytes pushed again elsewhere still take one blob.
    e.push_blob("docker-hosted/third", &layer).await;

    let h = sha(&layer);
    let mut refs = 0;
    for repo in ["docker-base", "docker-hosted"] {
        let r = e.svc.repo(repo).unwrap();
        for a in e.svc.db.list_assets(r.id, "").await.unwrap() {
            if a.blob_sha256 == h {
                refs += 1;
            }
        }
    }
    assert_eq!(refs, 3);
    let blob = e
        .dir
        .path()
        .join("blobs")
        .join(&h[..2])
        .join(&h[2..4])
        .join(&h);
    assert!(blob.is_file());
    assert_eq!(
        std::fs::read_dir(blob.parent().unwrap()).unwrap().count(),
        1
    );
}

#[tokio::test]
async fn proxy_and_group() {
    let e = setup().await;
    let remote = Remote::new();
    let name = "docker-remote/team/app";

    // Tag pull: challenge, token, retry.
    let r = e.get(&format!("/v2/{name}/manifests/1.0")).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.body, remote.index);
    assert_eq!(r.header("content-type"), OCI_INDEX);
    assert_eq!(r.header("docker-content-digest"), digest(&remote.index));
    let hits = e.upstream_hits();
    assert_eq!(
        hits,
        [
            "/v2/team/app/manifests/1.0",
            "/token",
            "/v2/team/app/manifests/1.0"
        ]
    );

    // Cached: the tag (TTL) and, through it, the index digest (permanent).
    assert_eq!(
        e.get(&format!("/v2/{name}/manifests/1.0")).await.body,
        remote.index
    );
    assert_eq!(
        e.get(&format!("/v2/{name}/manifests/{}", digest(&remote.index)))
            .await
            .body,
        remote.index
    );
    assert_eq!(e.upstream_hits().len(), 3);

    // Platform manifest and blobs; the token is reused.
    let r = e
        .get(&format!(
            "/v2/{name}/manifests/{}",
            digest(&remote.manifest)
        ))
        .await;
    assert_eq!((r.status, r.header("content-type")), (200, OCI_MANIFEST));
    for blob in [&remote.config, &remote.layer] {
        assert_eq!(
            e.get(&format!("/v2/{name}/blobs/{}", digest(blob)))
                .await
                .body,
            *blob
        );
        assert_eq!(
            e.get(&format!("/v2/{name}/blobs/{}", digest(blob)))
                .await
                .body,
            *blob
        );
    }
    let hits = e.upstream_hits();
    assert_eq!(
        hits.iter().filter(|h| *h == "/token").count(),
        1,
        "{hits:?}"
    );
    assert_eq!(hits.len(), 3 + 3 * 2, "{hits:?}");

    // Upstream bytes that do not match the digest are not cached or served.
    let r = e.get(&format!("/v2/{name}/blobs/{BAD_BLOB}")).await;
    assert_eq!(r.status, 502, "{}", String::from_utf8_lossy(&r.body));
    let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(
        body["errors"][0]["message"], "upstream unavailable",
        "the cause stays in the log"
    );
    let r = e.get(&format!("/v2/{name}/manifests/nope")).await;
    assert_eq!((r.status, r.code().as_str()), (404, "MANIFEST_UNKNOWN"));
    let r = e.get("/v2/docker-remote/team/private/manifests/1.0").await;
    assert_eq!((r.status, r.code().as_str()), (404, "MANIFEST_UNKNOWN"));
    let r = e.get("/v2/docker/team/private/tags/list").await;
    assert_eq!((r.status, r.code().as_str()), (404, "NAME_UNKNOWN"));
    assert_eq!(
        e.get(&format!("/v2/{name}/tags/list")).await.json()["tags"],
        json!(["0.9", "1.0"])
    );

    // Offline: the cache answers, nothing else.
    e.svc.net.set_mode(NetworkMode::Offline);
    let before = e.upstream_hits().len();
    e.svc
        .expire_batch(&e.svc.repo("docker-remote").unwrap(), "", 0, 1000)
        .await
        .unwrap();
    let r = e.get(&format!("/v2/{name}/manifests/1.0")).await;
    assert_eq!((r.status, r.body.clone()), (200, remote.index.clone()));
    assert_eq!(
        e.get(&format!("/v2/{name}/blobs/{}", digest(&remote.layer)))
            .await
            .status,
        200
    );
    assert_eq!(
        e.get(&format!("/v2/{name}/manifests/0.9")).await.status,
        404
    );
    assert_eq!(e.upstream_hits().len(), before);
    e.svc.net.set_mode(NetworkMode::Online);

    // Group: hosted first. Once it holds the image, the proxy's image of the
    // same name is not offered.
    let config = br#"{"local":true}"#.to_vec();
    e.push_blob("docker-hosted/team/app", &config).await;
    let local = manifest(OCI_MANIFEST, &config, &[]);
    assert_eq!(
        e.push_manifest("docker-hosted/team/app", "local", OCI_MANIFEST, &local)
            .await
            .status,
        201
    );
    let er = &e;
    let anon = |p: String| async move { er.call("GET", &p, None, &[], Vec::new()).await };
    let r = anon("/v2/docker/team/app/tags/list".into()).await;
    assert_eq!(
        r.json(),
        json!({ "name": "docker/team/app", "tags": ["local"] })
    );
    assert_eq!(
        anon("/v2/docker/team/app/manifests/local".into())
            .await
            .body,
        local
    );
    assert_eq!(
        anon("/v2/docker/team/app/manifests/1.0".into())
            .await
            .status,
        404
    );

    // Proxies and groups are read-only.
    for repo in ["docker", "docker-remote"] {
        let r = e
            .push(
                "POST",
                &format!("/v2/{repo}/team/app/blobs/uploads/"),
                &[],
                Vec::new(),
            )
            .await;
        assert_eq!(
            (r.status, r.code().as_str()),
            (405, "UNSUPPORTED"),
            "{repo}"
        );
        let r = e
            .push_manifest(&format!("{repo}/team/app"), "x", OCI_MANIFEST, &local)
            .await;
        assert_eq!(r.status, 405, "{repo}");
    }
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
async fn console_sees_where_tag_lists_came_from() {
    let e = setup().await;
    let before = reported(&e).len();
    let tags = "/v2/docker-remote/team/app/tags/list";
    assert_eq!(e.get(tags).await.status, 200);
    assert_eq!(e.get(tags).await.status, 200);
    assert_eq!(e.get("/v2/docker/team/app/tags/list").await.status, 200);
    // Offline with the tag list expired: the stale copy answers.
    e.svc.net.set_mode(NetworkMode::Offline);
    e.svc
        .expire_batch(&e.svc.repo("docker-remote").unwrap(), "", 0, 1000)
        .await
        .unwrap();
    assert_eq!(e.get(tags).await.status, 200);
    let (remote, group) = (|| "docker-remote".to_string(), || "docker".to_string());
    assert_eq!(
        reported(&e)[before..],
        [
            (remote(), None, Outcome::Fetch),
            (remote(), None, Outcome::Hit),
            (group(), Some(remote()), Outcome::Hit),
            (remote(), None, Outcome::Stale),
        ]
    );
}

/// `Basic user:password`.
fn basic(u: &str, p: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))
    )
}

impl Env {
    /// `GET /v2/token` with these scopes; the bearer header it gives.
    async fn bearer(&self, auth: Option<&str>, scopes: &[&str]) -> String {
        let r = self.exchange(auth, scopes, &[]).await;
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
        format!("Bearer {}", r.json()["token"].as_str().unwrap())
    }

    async fn exchange(
        &self,
        auth: Option<&str>,
        scopes: &[&str],
        headers: &[(&str, &str)],
    ) -> Resp {
        let mut q = String::from("service=goatgan");
        for s in scopes {
            q.push_str("&scope=");
            q.push_str(
                &s.replace(':', "%3A")
                    .replace(',', "%2C")
                    .replace('/', "%2F"),
            );
        }
        self.call("GET", &format!("/v2/token?{q}"), auth, headers, Vec::new())
            .await
    }

    fn password(&self) -> String {
        ADMIN_PASSWORD.to_string()
    }

    async fn push_as(&self, auth: &str, name: &str, reference: &str, data: &[u8]) -> Resp {
        self.call(
            "PUT",
            &format!("/v2/{name}/manifests/{reference}"),
            Some(auth),
            &[("content-type", OCI_MANIFEST)],
            data.to_vec(),
        )
        .await
    }
}

#[tokio::test]
async fn token_exchange() {
    let e = setup().await;
    let pw = e.password();

    // docker login: the ping's challenge, a token without scope, the ping again.
    let r = e.exchange(Some(&basic("admin", &pw)), &[], &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("cache-control"), "no-store");
    let v = r.json();
    assert_eq!(v["expires_in"], 300);
    assert_eq!(v["token"], v["access_token"]);
    let login = format!("Bearer {}", v["token"].as_str().unwrap());
    assert!(!login.contains("goatgan_"));
    assert_eq!(
        e.call("GET", "/v2/", Some(&login), &[], Vec::new())
            .await
            .status,
        200
    );
    // A token without scope opens no repository.
    let r = e
        .call(
            "GET",
            "/v2/docker-hosted/app/tags/list",
            Some(&login),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!((r.status, r.code().as_str()), (403, "DENIED"));

    // Pushing with a scoped token from the password.
    let push = e
        .bearer(
            Some(&basic("admin", &pw)),
            &["repository:docker-hosted/app:pull,push"],
        )
        .await;
    let config = br#"{"os":"linux"}"#.to_vec();
    let r = e
        .call(
            "POST",
            &format!(
                "/v2/docker-hosted/app/blobs/uploads/?digest={}",
                digest(&config)
            ),
            Some(&push),
            &[],
            config.clone(),
        )
        .await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    let m = manifest(OCI_MANIFEST, &config, &[]);
    assert_eq!(
        e.push_as(&push, "docker-hosted/app", "1", &m).await.status,
        201
    );
    // ...but only where the scope said.
    let r = e
        .call(
            "POST",
            "/v2/docker-base/app/blobs/uploads/",
            Some(&push),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!((r.status, r.code().as_str()), (403, "DENIED"));

    // Several scopes, also space-separated in one parameter.
    let both = e
        .bearer(
            Some(&e.token_basic),
            &["repository:docker-hosted/app:pull repository:docker-base/app:pull,push"],
        )
        .await;
    for (method, path, want) in [
        ("GET", "/v2/docker-hosted/app/manifests/1", 200),
        ("POST", "/v2/docker-base/app/blobs/uploads/", 202),
        ("POST", "/v2/docker-hosted/app/blobs/uploads/", 403),
    ] {
        let r = e.call(method, path, Some(&both), &[], Vec::new()).await;
        assert_eq!(r.status, want, "{method} {path}");
    }

    // A goatgan_ token's scopes are a ceiling: read-only stays read-only.
    let ro = e.token(&["read"]).await;
    let ro_bearer = e
        .bearer(
            Some(&basic("admin", &ro)),
            &["repository:docker-hosted/app:pull,push"],
        )
        .await;
    assert_eq!(
        e.get_as(&ro_bearer, "/v2/docker-hosted/app/manifests/1")
            .await
            .status,
        200
    );
    let r = e
        .call(
            "POST",
            "/v2/docker-hosted/app/blobs/uploads/",
            Some(&ro_bearer),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(r.status, 403);
    // A reader gets read whatever it asks for.
    let r = e
        .call(
            "POST",
            "/api/admin/users",
            Some(&e.admin),
            &[("content-type", "application/json")],
            json!({ "username": "rita", "password": "rita-password-1", "role": "reader" })
                .to_string()
                .into_bytes(),
        )
        .await;
    assert!(r.status < 300, "{}", String::from_utf8_lossy(&r.body));
    let rita = e
        .bearer(
            Some(&basic("rita", "rita-password-1")),
            &["repository:docker-hosted/app:pull,push"],
        )
        .await;
    assert_eq!(
        e.get_as(&rita, "/v2/docker-hosted/app/manifests/1")
            .await
            .status,
        200
    );
    let r = e
        .call(
            "POST",
            "/v2/docker-hosted/app/blobs/uploads/",
            Some(&rita),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(r.status, 403);

    // Anonymous tokens: only what anonymous users may do anyway.
    let anon = e.bearer(None, &["repository:docker-base/app:pull"]).await;
    assert_eq!(
        e.call("GET", "/v2/", Some(&anon), &[], Vec::new())
            .await
            .status,
        200
    );
    let r = e.get_as(&anon, "/v2/docker-base/app/tags/list").await;
    assert_eq!((r.status, r.code().as_str()), (404, "NAME_UNKNOWN"));
    let r = e.get_as(&anon, "/v2/docker-hosted/app/tags/list").await;
    assert_eq!(
        (r.status, r.header("www-authenticate")),
        (
            401,
            e.challenge(Some("repository:docker-hosted/app:pull"))
                .as_str()
        )
    );
    assert!(
        e.bearer(Some("Basic Og=="), &[]).await.len() > 10,
        "logged-out podman gets an anonymous token"
    );

    // Bad credentials at the realm; wrong passwords are throttled as everywhere.
    let r = e.exchange(Some(&basic("admin", "wrong")), &[], &[]).await;
    assert_eq!(
        (r.status, r.header("www-authenticate")),
        (401, r#"Basic realm="goatgan""#)
    );
    let r = e.exchange(Some(&login), &[], &[]).await;
    assert_eq!(
        r.status, 401,
        "our own tokens are not credentials for a new one"
    );

    // Forged, garbage and revoked tokens get the challenge again.
    let (body, _) = push.rsplit_once('.').unwrap();
    for bad in [format!("{body}.AAAA"), "Bearer oci.x.y".to_string()] {
        let r = e.get_as(&bad, "/v2/docker-hosted/app/manifests/1").await;
        assert_eq!(r.status, 401, "{bad}");
        assert!(r.header("www-authenticate").starts_with("Bearer realm="));
    }
    let r = e
        .call(
            "GET",
            "/api/admin/users/admin/tokens",
            Some(&e.admin),
            &[],
            Vec::new(),
        )
        .await;
    let id = r
        .json()
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["scopes"] == json!(["read"]))
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let r = e
        .call(
            "DELETE",
            &format!("/api/admin/users/admin/tokens/{id}"),
            Some(&e.admin),
            &[],
            Vec::new(),
        )
        .await;
    assert!(r.status < 300);
    assert_eq!(
        e.get_as(&ro_bearer, "/v2/docker-hosted/app/manifests/1")
            .await
            .status,
        401
    );
    // Basic straight to the API keeps working.
    assert_eq!(e.get("/v2/docker-hosted/app/manifests/1").await.status, 200);

    // Wrong passwords at the realm are throttled like every other login.
    let mut throttled = false;
    for _ in 0..8 {
        let r = e.exchange(Some(&basic("rita", "wrong")), &[], &[]).await;
        if r.status == 429 {
            throttled = true;
            assert!(!r.header("retry-after").is_empty());
            break;
        }
    }
    assert!(throttled, "repeated wrong passwords must be throttled");
}

impl Env {
    async fn get_as(&self, auth: &str, path: &str) -> Resp {
        self.call("GET", path, Some(auth), &[], Vec::new()).await
    }
}

#[tokio::test]
async fn referrers_api() {
    let e = setup().await;
    let name = "docker-hosted/app";
    let config = br#"{"os":"linux"}"#.to_vec();
    let layer = b"layer".to_vec();
    e.push_blob(name, &config).await;
    e.push_blob(name, &layer).await;
    let image = manifest(OCI_MANIFEST, &config, &[&layer]);
    assert_eq!(
        e.push_manifest(name, "1", OCI_MANIFEST, &image)
            .await
            .status,
        201
    );
    let empty = b"{}".to_vec();
    e.push_blob(name, &empty).await;
    let subject =
        json!({ "mediaType": OCI_MANIFEST, "digest": digest(&image), "size": image.len() });
    let artifact = |kind: Option<&str>, config_type: &str, note: &str| {
        let mut m = json!({
            "schemaVersion": 2,
            "mediaType": OCI_MANIFEST,
            "config": { "mediaType": config_type, "digest": digest(&empty), "size": 2 },
            "layers": [],
            "subject": subject,
            "annotations": { "note": note },
        });
        if let Some(k) = kind {
            m["artifactType"] = k.into();
        }
        serde_json::to_vec(&m).unwrap()
    };
    let sbom = artifact(
        Some("application/spdx+json"),
        "application/vnd.oci.empty.v1+json",
        "sbom",
    );
    let sig = artifact(None, "application/vnd.dev.cosign.sig", "sig");

    // Pushed by digest; the registry says it took the subject in.
    let r = e
        .push_manifest(name, &digest(&sbom), OCI_MANIFEST, &sbom)
        .await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.header("oci-subject"), digest(&image));
    let r = e.push_manifest(name, "sig", OCI_MANIFEST, &sig).await;
    assert_eq!(r.header("oci-subject"), digest(&image));
    assert_eq!(
        e.push_manifest(name, "2", OCI_MANIFEST, &image)
            .await
            .header("oci-subject"),
        ""
    );

    let path = format!("/v2/{name}/referrers/{}", digest(&image));
    let r = e.get(&path).await;
    assert_eq!((r.status, r.header("content-type")), (200, OCI_INDEX));
    assert_eq!(r.header("oci-filters-applied"), "");
    let v = r.json();
    assert_eq!(v["schemaVersion"], 2);
    assert_eq!(v["mediaType"], OCI_INDEX);
    assert_eq!(
        v["manifests"],
        json!([
            { "mediaType": OCI_MANIFEST, "digest": digest(&sbom), "size": sbom.len(),
              "artifactType": "application/spdx+json", "annotations": { "note": "sbom" } },
            { "mediaType": OCI_MANIFEST, "digest": digest(&sig), "size": sig.len(),
              "artifactType": "application/vnd.dev.cosign.sig", "annotations": { "note": "sig" } },
        ])
    );
    let r = e
        .get(&format!(
            "{path}?artifactType=application%2Fvnd.dev.cosign.sig"
        ))
        .await;
    assert_eq!(r.header("oci-filters-applied"), "artifactType");
    assert_eq!(r.json()["manifests"].as_array().unwrap().len(), 1);
    assert_eq!(r.json()["manifests"][0]["digest"], digest(&sig));

    // Unknown subjects are an empty list; bad digests are refused.
    let r = e
        .get(&format!("/v2/{name}/referrers/{}", digest(b"nothing")))
        .await;
    assert_eq!((r.status, r.json()["manifests"].clone()), (200, json!([])));
    let r = e.get(&format!("/v2/{name}/referrers/sha256:zz")).await;
    assert_eq!((r.status, r.code().as_str()), (400, "DIGEST_INVALID"));
    // Another image of the same repository does not see them.
    let r = e
        .get(&format!(
            "/v2/docker-hosted/other/referrers/{}",
            digest(&image)
        ))
        .await;
    assert_eq!(r.json()["manifests"], json!([]));
    // Reads need read access.
    let r = e.call("GET", &path, None, &[], Vec::new()).await;
    assert_eq!(r.status, 401);

    // Deleting a referrer takes it off the list (with its tag).
    let r = e
        .push(
            "DELETE",
            &format!("/v2/{name}/manifests/{}", digest(&sig)),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(r.status, 202);
    assert_eq!(
        e.get(&path).await.json()["manifests"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // A group lists its members' referrers: hosted rows and the proxy's upstream answer.
    let remote = Remote::new();
    let r = e
        .get(&format!("/v2/docker/app/referrers/{}", digest(&image)))
        .await;
    assert_eq!(r.json()["manifests"][0]["digest"], digest(&sbom));
    let r = e
        .get(&format!(
            "/v2/docker-remote/team/app/referrers/{}",
            digest(&remote.manifest)
        ))
        .await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json()["manifests"][0]["digest"], REMOTE_SIG);
    let hits = e.upstream_hits().len();
    // Cached for the rule's TTL.
    let r = e
        .get(&format!(
            "/v2/docker/team/app/referrers/{}",
            digest(&remote.manifest)
        ))
        .await;
    assert_eq!(
        r.json()["manifests"][0]["artifactType"],
        "application/vnd.remote.sig"
    );
    assert_eq!(e.upstream_hits().len(), hits);
    // An upstream without the subject (or the API) is an empty list.
    let r = e
        .get(&format!(
            "/v2/docker-remote/team/app/referrers/{}",
            digest(b"x")
        ))
        .await;
    assert_eq!((r.status, r.json()["manifests"].clone()), (200, json!([])));
}

#[tokio::test]
async fn blob_ranges() {
    let e = setup().await;
    let name = "docker-hosted/app";
    let blob: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
    e.push_blob(name, &blob).await;
    let path = format!("/v2/{name}/blobs/{}", digest(&blob));
    let ranged = |r: &str| {
        let r = r.to_string();
        let (e, path) = (&e, &path);
        async move {
            e.call(
                "GET",
                path,
                Some(&e.token_basic),
                &[("range", &r)],
                Vec::new(),
            )
            .await
        }
    };

    let r = e
        .call("HEAD", &path, Some(&e.token_basic), &[], Vec::new())
        .await;
    assert_eq!((r.status, r.header("accept-ranges")), (200, "bytes"));
    assert_eq!(r.header("content-length"), "1000");

    for (h, start, end) in [
        ("bytes=10-19", 10, 19),
        ("bytes=990-", 990, 999),
        ("bytes=-5", 995, 999),
        ("bytes=900-5000", 900, 999),
        ("bytes=0-0", 0, 0),
    ] {
        let r = ranged(h).await;
        assert_eq!(r.status, 206, "{h}");
        assert_eq!(
            r.header("content-range"),
            format!("bytes {start}-{end}/1000"),
            "{h}"
        );
        assert_eq!(r.header("content-length"), (end - start + 1).to_string());
        assert_eq!(r.body, &blob[start..=end], "{h}");
        assert_eq!(r.header("docker-content-digest"), digest(&blob));
    }
    for h in ["bytes=1000-", "bytes=20-10", "bytes=-0", "bytes=a-b"] {
        let r = ranged(h).await;
        assert_eq!(r.status, 416, "{h}");
        assert_eq!(r.header("content-range"), "bytes */1000");
    }
    // Not honored: the whole blob.
    for h in ["bytes=0-1,5-6", "lines=1-2"] {
        let r = ranged(h).await;
        assert_eq!((r.status, r.body.len()), (200, 1000), "{h}");
        assert_eq!(r.header("accept-ranges"), "bytes");
    }

    // Proxied blobs too, fetched on the first (ranged) request.
    let remote = Remote::new();
    let r = e
        .call(
            "GET",
            &format!("/v2/docker-remote/team/app/blobs/{}", digest(&remote.layer)),
            Some(&e.token_basic),
            &[("range", "bytes=7-11")],
            Vec::new(),
        )
        .await;
    assert_eq!((r.status, r.body.as_slice()), (206, &remote.layer[7..12]));
}

#[tokio::test]
async fn custom_domain() {
    let e = setup().await;
    let put = |repo: &str, settings: Value| {
        let (e, repo) = (&e, repo.to_string());
        async move {
            e.call(
                "PUT",
                &format!("/api/admin/repos/{repo}"),
                Some(&e.admin),
                &[("content-type", "application/json")],
                settings.to_string().into_bytes(),
            )
            .await
        }
    };
    // Checked: Docker repositories only, a host name, one repository per domain.
    let r = put(
        "docker-hosted",
        json!({ "docker": { "domain": " Registry.Test " } }),
    )
    .await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json()["settings"]["docker"]["domain"], "registry.test");
    let r = put(
        "docker-base",
        json!({ "anonymousRead": true, "docker": { "domain": "registry.test" } }),
    )
    .await;
    assert_eq!(r.status, 409, "{}", String::from_utf8_lossy(&r.body));
    let r = put("files", json!({ "docker": { "domain": "files.test" } })).await;
    assert_eq!(r.status, 400);
    let r = put(
        "docker-base",
        json!({ "anonymousRead": true, "docker": { "domain": "bad/host" } }),
    )
    .await;
    assert_eq!(r.status, 400);

    let on = [("host", "registry.test")];
    let pw = e.password();
    let call =
        |method: &str, path: &str, auth: Option<&str>, body: Vec<u8>, extra: &[(&str, &str)]| {
            let mut h: Vec<(&str, &str)> = on.to_vec();
            h.extend_from_slice(extra);
            let (e, method, path, auth, h) = (
                &e,
                method.to_string(),
                path.to_string(),
                auth.map(str::to_string),
                h.iter()
                    .map(|(a, b)| (a.to_string(), b.to_string()))
                    .collect::<Vec<_>>(),
            );
            async move {
                let h: Vec<(&str, &str)> =
                    h.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
                e.call(&method, &path, auth.as_deref(), &h, body).await
            }
        };

    // The challenge sends the client to the realm on the same host, scoped to its name.
    let r = call("GET", "/v2/team/app/tags/list", None, Vec::new(), &[]).await;
    assert_eq!(
        r.header("www-authenticate"),
        r#"Bearer realm="http://registry.test/v2/token",service="registry.test",scope="repository:team/app:pull""#
    );
    // A token for that scope, asked on that host, is for the domain's repository.
    let r = call(
        "GET",
        "/v2/token?scope=repository%3Ateam%2Fapp%3Apull%2Cpush",
        Some(&basic("admin", &pw)),
        Vec::new(),
        &[],
    )
    .await;
    let bearer = format!("Bearer {}", r.json()["token"].as_str().unwrap());

    let config = br#"{"os":"linux"}"#.to_vec();
    let r = call(
        "POST",
        &format!("/v2/team/app/blobs/uploads/?digest={}", digest(&config)),
        Some(&bearer),
        config.clone(),
        &[],
    )
    .await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(
        r.header("location"),
        format!("/v2/team/app/blobs/{}", digest(&config))
    );
    let m = manifest(OCI_MANIFEST, &config, &[]);
    let r = call(
        "PUT",
        "/v2/team/app/manifests/1",
        Some(&bearer),
        m.clone(),
        &[("content-type", OCI_MANIFEST)],
    )
    .await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(
        r.header("location"),
        format!("/v2/team/app/manifests/{}", digest(&m))
    );
    // Mounting from another image of the same domain.
    let r = call(
        "POST",
        &format!(
            "/v2/team/copy/blobs/uploads/?mount={}&from=team/app",
            digest(&config)
        ),
        Some(&bearer),
        Vec::new(),
        &[],
    )
    .await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));

    // The same image under the usual name; other hosts are not affected.
    assert_eq!(
        e.get("/v2/docker-hosted/team/app/manifests/1").await.body,
        m
    );
    let r = call(
        "GET",
        "/v2/team/app/tags/list",
        Some(&e.token_basic),
        Vec::new(),
        &[],
    )
    .await;
    assert_eq!(r.json(), json!({ "name": "team/app", "tags": ["1"] }));
    let r = call(
        "GET",
        "/v2/App/tags/list",
        Some(&e.token_basic),
        Vec::new(),
        &[],
    )
    .await;
    assert_eq!((r.status, r.code().as_str()), (400, "NAME_INVALID"));
    // With a port, and the token's scope does not leak to other repositories.
    let r = call(
        "GET",
        "/v2/team/app/manifests/1",
        Some(&bearer),
        Vec::new(),
        &[("host", "registry.test:8443")],
    )
    .await;
    assert_eq!(r.status, 200);
    let r = e
        .call(
            "GET",
            "/v2/docker-base/app/tags/list",
            Some(&bearer),
            &[],
            Vec::new(),
        )
        .await;
    assert_eq!(r.status, 403);

    // Removing the domain frees it.
    let r = put("docker-hosted", json!({})).await;
    assert!(r.json()["settings"].get("docker").is_none());
    let r = call(
        "GET",
        "/v2/team/app/tags/list",
        Some(&e.token_basic),
        Vec::new(),
        &[],
    )
    .await;
    assert_eq!((r.status, r.code().as_str()), (404, "NAME_UNKNOWN"));
}
