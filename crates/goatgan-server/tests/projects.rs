//! Projects, versions, search, badges and the browse API (docs/architecture.md
//! 11.3), end to end over HTTP.

use std::sync::Arc;

use base64::Engine;
use goatgan_server::config::Config;
use reqwest::StatusCode;
use serde_json::Value;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

struct Env {
    base: String,
    http: reqwest::Client,
    admin: String,
    svc: Arc<goatgan_server::service::Service>,
    _dir: tempfile::TempDir,
}

async fn setup() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        r##"
data: {{ dir: '{data}' }}
network: {{ mode: offline }}
repositories:
  - name: libs
    format: maven2
    kind: hosted
    visibility: public
    page: "# Libraries\n\nAsk *ops* first. <script>alert(1)</script> [x](javascript:alert(1))"
  - {{ name: secret, format: maven2, kind: hosted, visibility: private }}
  - {{ name: quiet, format: maven2, kind: hosted, visibility: hidden }}
  - {{ name: all, format: maven2, kind: group, visibility: public, group: {{ members: [libs, secret] }} }}
  - {{ name: files, format: raw, kind: hosted, visibility: public }}
"##,
        data = dir.path().display(),
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc.clone(), &cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let password = ADMIN_PASSWORD.to_string();
    Env {
        base,
        http: reqwest::Client::new(),
        admin: format!("Basic {}", B64.encode(format!("admin:{}", password.trim()))),
        svc,
        _dir: dir,
    }
}

fn pom(version: &str, description: &str) -> String {
    format!(
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.acme</groupId><artifactId>lib</artifactId><version>{version}</version>
  <description>{description}</description>
  <url>https://acme.example/lib</url>
  <licenses><license><name>Apache-2.0</name></license></licenses>
</project>"#
    )
}

impl Env {
    async fn put(&self, repo: &str, path: &str, body: impl Into<reqwest::Body>) {
        let r = self
            .http
            .put(format!("{}/repository/{repo}/{path}", self.base))
            .header("Authorization", &self.admin)
            .body(body)
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "PUT {path}: {}", r.status());
    }

    async fn delete(&self, repo: &str, path: &str) {
        let r = self
            .http
            .delete(format!("{}/repository/{repo}/{path}", self.base))
            .header("Authorization", &self.admin)
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "DELETE {path}: {}", r.status());
    }

    async fn release(&self, repo: &str, version: &str, description: &str) {
        let dir = format!("com/acme/lib/{version}");
        self.put(
            repo,
            &format!("{dir}/lib-{version}.jar"),
            format!("jar {version}"),
        )
        .await;
        self.put(
            repo,
            &format!("{dir}/lib-{version}.pom"),
            pom(version, description),
        )
        .await;
    }

    async fn get(&self, path: &str, auth: bool) -> reqwest::Response {
        let mut req = self.http.get(format!("{}{path}", self.base));
        if auth {
            req = req.header("Authorization", &self.admin);
        }
        req.send().await.unwrap()
    }

    async fn json(&self, path: &str, auth: bool) -> Value {
        let r = self.get(path, auth).await;
        assert_eq!(r.status(), StatusCode::OK, "GET {path}");
        serde_json::from_slice(&r.bytes().await.unwrap()).unwrap()
    }

    async fn project(&self, repo: &str, key: &str) -> Value {
        self.json(&format!("/api/browse/repos/{repo}/project?key={key}"), true)
            .await
    }
}

fn versions(p: &Value) -> Vec<(String, String)> {
    p["versionList"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["version"].as_str().unwrap().to_string(),
                v["type"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[tokio::test]
async fn deploys_build_projects_and_deletes_remove_them() {
    let e = setup().await;
    e.release("libs", "1.0", "first").await;
    e.release("libs", "1.1", "current").await;
    // A release candidate deployed last does not describe the project.
    e.release("libs", "2.0-RC1", "next").await;

    let p = e.project("libs", "com.acme:lib").await;
    assert_eq!(p["key"], "com.acme:lib");
    assert_eq!(p["scope"], "com.acme");
    assert_eq!(p["name"], "lib");
    assert_eq!(p["description"], "current");
    assert_eq!(p["license"], "Apache-2.0");
    assert_eq!(p["homepage"], "https://acme.example/lib");
    assert_eq!(p["latest"], "1.1");
    assert_eq!(p["latestPreRelease"], "2.0-RC1");
    assert_eq!(
        versions(&p),
        [("2.0-RC1", "rc"), ("1.1", "stable"), ("1.0", "stable")]
            .map(|(a, b)| (a.to_string(), b.to_string()))
    );
    // Checksums the server writes belong to the version too.
    let files = e
        .json(
            "/api/browse/repos/libs/project/files?key=COM.ACME:LIB&version=1.1",
            true,
        )
        .await;
    let paths: Vec<&str> = files["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "com/acme/lib/1.1/lib-1.1.jar",
            "com/acme/lib/1.1/lib-1.1.pom"
        ]
    );

    // Deleting a version's files deletes the version; the last one the project.
    e.delete("libs", "com/acme/lib/1.1/lib-1.1.jar").await;
    assert_eq!(e.project("libs", "com.acme:lib").await["versions"], 3);
    e.delete("libs", "com/acme/lib/1.1/lib-1.1.pom").await;
    let p = e.project("libs", "com.acme:lib").await;
    assert_eq!(p["latest"], "1.0");
    // Folder deletes (console, REST) go through the same removal.
    let repo = e.svc.repo("libs").unwrap();
    e.svc
        .delete_prefix(&repo, "com/acme/lib/1.0/")
        .await
        .unwrap();
    e.svc
        .delete_prefix(&repo, "com/acme/lib/2.0-RC1/")
        .await
        .unwrap();
    let r = e
        .get("/api/browse/repos/libs/project?key=com.acme:lib", true)
        .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let list = e.json("/api/browse/repos/libs/projects", false).await;
    assert_eq!(list["total"], 0);
}

#[tokio::test]
async fn reindex_rebuilds_the_same_projects() {
    let e = setup().await;
    e.release("libs", "1.0", "first").await;
    e.release("libs", "1.1", "current").await;
    let before = e.project("libs", "com.acme:lib").await;
    let repo = e.svc.repo("libs").unwrap();
    e.svc.db.clear_projects(repo.id).await.unwrap();
    let r = e
        .get("/api/browse/repos/libs/project?key=com.acme:lib", true)
        .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    // What startup does for repositories never indexed as a whole.
    e.svc.index_new_repos().await.unwrap();
    let after = e.project("libs", "com.acme:lib").await;
    assert_eq!(versions(&before), versions(&after));
    assert_eq!(after["description"], "current");
}

#[tokio::test]
async fn lists_and_search_follow_visibility() {
    let e = setup().await;
    e.release("libs", "1.0", "public lib").await;
    e.release("secret", "9.0", "secret lib").await;
    e.release("quiet", "5.0", "hidden lib").await;

    let names = |v: &Value| -> Vec<String> {
        v["repos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap().to_string())
            .collect()
    };
    let anon = e.json("/api/browse/repos", false).await;
    assert_eq!(names(&anon), ["all", "files", "libs"]);
    let admin = e.json("/api/browse/repos", true).await;
    assert_eq!(names(&admin), ["all", "files", "libs", "quiet", "secret"]);
    assert_eq!(admin["repos"][2]["projects"], 1);

    // Named directly: hidden reads like public, private needs credentials.
    assert_eq!(
        e.get("/api/browse/repos/quiet/projects", false)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        e.get("/api/browse/repos/secret", false).await.status(),
        StatusCode::UNAUTHORIZED
    );
    // A missing name looks the same as a private one without credentials.
    assert_eq!(
        e.get("/api/browse/repos/nope", false).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        e.get("/api/browse/repos/nope", true).await.status(),
        StatusCode::NOT_FOUND
    );
    // A group's page names only the members the caller may list.
    let all = e.json("/api/browse/repos/all", false).await;
    assert_eq!(all["members"], serde_json::json!(["libs"]));

    let hits = |v: &Value| -> Vec<String> {
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                format!(
                    "{}/{}",
                    h["repo"].as_str().unwrap(),
                    h["version"].as_str().unwrap()
                )
            })
            .collect()
    };
    let s = e.json("/api/search?text=lib", false).await;
    assert_eq!(hits(&s), ["libs/1.0"]);
    let s = e.json("/api/search?text=lib", true).await;
    assert_eq!(s["total"], 3);
    let q = |q: &str| format!("/api/search?query={}", urlencode(q));
    let s = e
        .json(&q("description ~= secret* or version == 1.0"), true)
        .await;
    let mut got = hits(&s);
    got.sort();
    assert_eq!(got, ["libs/1.0", "secret/9.0"]);
    let s = e.json(&q("file ~= *.pom and not repo == libs"), true).await;
    assert_eq!(s["total"], 2);
    let s = e.json(&q("created >= 2999-01-01"), true).await;
    assert_eq!(s["total"], 0);
    let s = e.json(&q("type == stable group == com.acme"), true).await;
    assert_eq!(s["total"], 3);

    let r = e.get(&q("version > 1"), false).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let err: Value = serde_json::from_slice(&r.bytes().await.unwrap()).unwrap();
    assert_eq!(
        (err["start"].as_u64(), err["end"].as_u64()),
        (Some(8), Some(9))
    );
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

#[tokio::test]
async fn badges() {
    let e = setup().await;
    e.release("libs", "1.0", "x").await;
    e.release("libs", "2.0-beta1", "x").await;
    e.release("secret", "3.0", "x").await;

    let r = e.get("/badge/libs/com.acme:lib", false).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["content-type"], "image/svg+xml; charset=utf-8");
    assert_eq!(r.headers()["cache-control"], "public, max-age=300");
    let svg = r.text().await.unwrap();
    assert!(svg.contains("aria-label=\"lib: 1.0\""), "{svg}");
    let svg = e
        .get("/badge/libs/com.acme:lib?type=beta,rc&label=acme", false)
        .await
        .text()
        .await
        .unwrap();
    assert!(svg.contains("aria-label=\"acme: 2.0-beta1\""), "{svg}");
    // Nothing of the wanted type: the highest of any.
    let svg = e
        .get("/badge/libs/com.acme:lib?type=snapshot", false)
        .await
        .text()
        .await
        .unwrap();
    assert!(svg.contains(": 2.0-beta1\""), "{svg}");
    assert_eq!(
        e.get("/badge/libs/com.acme:lib?type=gamma", false)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    // A private repository's badge does not show, or say it exists.
    assert_eq!(
        e.get("/badge/secret/com.acme:lib", false).await.status(),
        StatusCode::NOT_FOUND
    );
    let r = e.get("/badge/secret/com.acme:lib", true).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["cache-control"], "private, max-age=300");
    assert_eq!(
        e.get("/badge/libs/com.acme:other", false).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn files_page_and_browse_screen() {
    let e = setup().await;
    e.release("libs", "1.0", "x").await;
    e.put("files", "tools/a.txt", "aaa").await;
    e.put("files", "tools/sub/b.txt", "bb").await;
    e.put("files", "readme.txt", "r").await;

    let t = e.json("/api/browse/repos/files/tree", false).await;
    let entries: Vec<(&str, i64)> = t["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (x["name"].as_str().unwrap(), x["files"].as_i64().unwrap()))
        .collect();
    assert_eq!(entries, [("tools/", 2), ("readme.txt", 1)]);
    let t = e
        .json("/api/browse/repos/files/tree?path=tools/", false)
        .await;
    assert_eq!(t["entries"][0]["name"], "sub/");
    assert_eq!(t["entries"][1]["name"], "a.txt");
    assert_eq!(t["entries"][1]["size"], 3);
    assert_eq!(
        e.get("/api/browse/repos/files/tree?path=tools", false)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    // Raw files have no projects.
    assert_eq!(
        e.json("/api/browse/repos/files/projects", false).await["total"],
        0
    );

    let r = e.json("/api/browse/repos/libs", false).await;
    let html = r["pageHtml"].as_str().unwrap();
    assert!(html.contains("<h1>Libraries</h1>"), "{html}");
    assert!(html.contains("<em>ops</em>"), "{html}");
    assert!(!html.contains("<script"), "{html}");
    assert!(!html.contains("javascript:"), "{html}");
    assert_eq!(r["path"], "/repository/libs/");
    // The management view shows it, so a client can send settings back whole.
    let admin = e.json("/api/admin/repos/libs", true).await;
    assert!(admin["settings"]["page"]
        .as_str()
        .unwrap()
        .starts_with("# Libraries"));

    let page = e.get("/browse/", false).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert!(page.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("script-src 'self'"));
    assert!(page.text().await.unwrap().contains("browse.js"));
    assert_eq!(
        e.get("/browse/browse.js", false).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        e.get("/browse/nope.js", false).await.status(),
        StatusCode::NOT_FOUND
    );
}

/// Files of a timestamped snapshot say which build they belong to, so the
/// browse page can group them; other files carry no `build`.
#[tokio::test]
async fn snapshot_files_name_their_build() {
    let e = setup().await;
    let dir = "com/acme/lib/2.0-SNAPSHOT";
    for (stamp, n) in [("20261201.173020", 5), ("20261202.081100", 6)] {
        let base = format!("{dir}/lib-2.0-{stamp}-{n}");
        e.put("libs", &format!("{base}.jar"), format!("jar {n}"))
            .await;
        e.put("libs", &format!("{base}.pom"), pom("2.0-SNAPSHOT", "snap"))
            .await;
    }
    e.put("libs", &format!("{dir}/lib-2.0-SNAPSHOT.jar"), "plain")
        .await;
    let files = e
        .json(
            "/api/browse/repos/libs/project/files?key=com.acme:lib&version=2.0-SNAPSHOT",
            false,
        )
        .await;
    let got: Vec<(&str, Option<&str>)> = files["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let name = f["path"].as_str().unwrap().rsplit('/').next().unwrap();
            (name, f.get("build").and_then(Value::as_str))
        })
        .collect();
    assert_eq!(
        got,
        [
            ("lib-2.0-20261201.173020-5.jar", Some("20261201.173020-5")),
            ("lib-2.0-20261201.173020-5.pom", Some("20261201.173020-5")),
            ("lib-2.0-20261202.081100-6.jar", Some("20261202.081100-6")),
            ("lib-2.0-20261202.081100-6.pom", Some("20261202.081100-6")),
            ("lib-2.0-SNAPSHOT.jar", None),
        ]
    );
}
