//! Skill repositories (docs/architecture.md, 3.8 and 13.6): packages, the
//! per-repository MCP server, its client configuration and console uploads.

use std::io::Write;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use goatgan_server::config::Config;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const ADMIN_PASSWORD: &str = "Admin-password-1";
const ORIGIN: &str = "http://repo.example:8081";

struct Env {
    app: axum::Router,
    admin: String,
    _dir: tempfile::TempDir,
}

fn skill_md(name: &str, version: Option<&str>, body: &str) -> String {
    let v = version
        .map(|v| format!("version: {v}\n"))
        .unwrap_or_default();
    format!("---\nname: {name}\ndescription: Works with {name} files.\n{v}---\n\n{body}\n")
}

fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    let mut z = zip::ZipWriter::new(&mut out);
    for (p, body) in files {
        z.start_file(*p, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(body.as_bytes()).unwrap();
    }
    z.finish().unwrap();
    out.into_inner()
}

fn tar_gz_of(files: &[(&str, &str)]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut t = tar::Builder::new(gz);
    for (p, body) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        t.append_data(&mut h, p, body.as_bytes()).unwrap();
    }
    t.into_inner().unwrap().finish().unwrap()
}

fn package(name: &str, version: Option<&str>, body: &str) -> Vec<u8> {
    let md = skill_md(name, version, body);
    zip_of(&[
        (&format!("{name}/SKILL.md"), md.as_str()),
        (&format!("{name}/scripts/run.py"), "print('hi')\n"),
    ])
}

async fn setup() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "server: {{ baseUrl: '{ORIGIN}' }}\ndata: {{ dir: '{}' }}\nnetwork: {{ mode: offline }}\n",
        dir.path().display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc, &cfg));
    let b64 = base64::engine::general_purpose::STANDARD;
    let e = Env {
        app,
        admin: format!("Basic {}", b64.encode(format!("admin:{ADMIN_PASSWORD}"))),
        _dir: dir,
    };
    for (name, kind, extra) in [
        ("skills", "hosted", json!({})),
        ("team", "hosted", json!({})),
        ("open", "hosted", json!({ "visibility": "public" })),
        (
            "all",
            "group",
            json!({ "group": { "members": ["team", "skills"] } }),
        ),
    ] {
        e.rest(
            "POST",
            "/api/admin/repos",
            json!({ "name": name, "format": "skill", "kind": kind, "settings": extra }),
        )
        .await;
    }
    e
}

impl Env {
    async fn send(&self, req: Request<Body>) -> (StatusCode, Value) {
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, value)
    }

    async fn request(
        &self,
        method: &str,
        uri: &str,
        auth: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        self.send(req.body(Body::from(body)).unwrap()).await
    }

    async fn rest(&self, method: &str, uri: &str, body: Value) -> Value {
        let (s, v) = self
            .request(
                method,
                uri,
                Some(&self.admin),
                body.to_string().into_bytes(),
            )
            .await;
        assert!(s.is_success(), "{method} {uri}: {s} {v}");
        v
    }

    async fn put(&self, repo: &str, path: &str, data: Vec<u8>) -> StatusCode {
        let auth = self.admin.clone();
        self.request(
            "PUT",
            &format!("/repository/{repo}/{path}"),
            Some(&auth),
            data,
        )
        .await
        .0
    }

    async fn token(&self, scopes: &[&str]) -> String {
        let v = self
            .rest(
                "POST",
                "/api/admin/users/admin/tokens",
                json!({ "name": "agent-skills", "scopes": scopes }),
            )
            .await;
        format!("Bearer {}", v["token"].as_str().unwrap())
    }

    async fn rpc_with(
        &self,
        repo: &str,
        auth: Option<&str>,
        origin: Option<&str>,
        method: &str,
        params: Value,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri(format!("/repository/{repo}/mcp"))
            .header("host", "repo.example:8081")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18");
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        if let Some(o) = origin {
            req = req.header("origin", o);
        }
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        self.send(req.body(Body::from(body.to_string())).unwrap())
            .await
    }

    async fn rpc(&self, repo: &str, auth: Option<&str>, method: &str, params: Value) -> Value {
        let (s, v) = self.rpc_with(repo, auth, None, method, params).await;
        assert_eq!(s, StatusCode::OK, "{method}: {v}");
        assert!(v.get("error").is_none(), "{method}: {v}");
        v["result"].clone()
    }

    async fn call(&self, repo: &str, auth: &str, name: &str, args: Value) -> Result<Value, String> {
        let r = self
            .rpc(
                repo,
                Some(auth),
                "tools/call",
                json!({ "name": name, "arguments": args }),
            )
            .await;
        let out = r["structuredContent"].clone();
        if r["isError"] == json!(true) {
            Err(out["code"].as_str().unwrap_or_default().to_string())
        } else {
            Ok(out)
        }
    }
}

#[tokio::test]
async fn packages_are_checked_and_versions_kept() {
    let e = setup().await;
    let (s, v) = e
        .request(
            "POST",
            "/api/admin/repos",
            Some(&e.admin.clone()),
            json!({ "name": "remote", "format": "skill", "kind": "proxy", "settings": { "proxy": { "url": "https://example.com/" } } })
                .to_string()
                .into_bytes(),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");

    let p = package("pdf", Some("1.0.0"), "First.");
    assert_eq!(
        e.put("skills", "pdf/1.0.0/pdf-1.0.0.zip", p.clone()).await,
        StatusCode::CREATED
    );
    // Same version, other contents; or the same version as tar.gz.
    let other = package("pdf", Some("1.0.0"), "Changed.");
    assert_eq!(
        e.put("skills", "pdf/1.0.0/pdf-1.0.0.zip", other).await,
        StatusCode::CONFLICT
    );
    let tgz = tar_gz_of(&[("SKILL.md", &skill_md("pdf", Some("1.0.0"), "x"))]);
    assert_eq!(
        e.put("skills", "pdf/1.0.0/pdf-1.0.0.tar.gz", tgz).await,
        StatusCode::CONFLICT
    );
    // The front matter's version must match the path; versions are semantic.
    assert_eq!(
        e.put("skills", "pdf/1.0.1/pdf-1.0.1.zip", p).await,
        StatusCode::BAD_REQUEST
    );
    let unversioned = package("pdf", None, "x");
    assert_eq!(
        e.put("skills", "pdf/1.0/pdf-1.0.zip", unversioned).await,
        StatusCode::BAD_REQUEST
    );
    let none = zip_of(&[("README.md", "no skill")]);
    assert_eq!(
        e.put("skills", "pdf/2.0.0/pdf-2.0.0.zip", none).await,
        StatusCode::BAD_REQUEST
    );

    // The description is indexed for browsing and search.
    let v = e
        .rest(
            "GET",
            "/api/browse/repos/skills/project?key=pdf",
            Value::Null,
        )
        .await;
    assert_eq!(v["description"], "Works with pdf files.");
    assert_eq!(v["latest"], "1.0.0");
}

#[tokio::test]
async fn mcp_serves_the_newest_skill() {
    let e = setup().await;
    let tok = e.token(&["read"]).await;
    let put = |v: &'static str, body: &'static str| {
        let e = &e;
        async move {
            let p = package("pdf", Some(v), body);
            assert_eq!(
                e.put("skills", &format!("pdf/{v}/pdf-{v}.zip"), p).await,
                StatusCode::CREATED
            );
        }
    };
    put("1.0.0", "Old instructions.").await;

    let tools = e.rpc("skills", Some(&tok), "tools/list", json!({})).await;
    let mut names: Vec<&str> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "skills.get",
            "skills.list",
            "skills.readFile",
            "skills.versions"
        ]
    );

    let list = e
        .call("skills", &tok, "skills.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["total"], 1);
    assert_eq!(list["skills"][0]["name"], "pdf");
    assert_eq!(list["skills"][0]["version"], "1.0.0");
    assert_eq!(list["skills"][0]["description"], "Works with pdf files.");
    let year: i32 = list["skills"][0]["updatedAt"].as_str().unwrap()[..4]
        .parse()
        .unwrap();
    assert!(year >= 2025, "{}", list["skills"][0]["updatedAt"]);
    let found = e
        .call(
            "skills",
            &tok,
            "skills.list",
            json!({ "query": "nothing-like-it" }),
        )
        .await
        .unwrap();
    assert_eq!(found["total"], 0);

    let old = e
        .call("skills", &tok, "skills.get", json!({ "name": "pdf" }))
        .await
        .unwrap();
    assert_eq!(old["version"], "1.0.0");
    assert_eq!(old["instructions"], "Old instructions.\n");
    assert_eq!(old["files"][0]["path"], "SKILL.md");
    assert_eq!(old["files"][1]["path"], "scripts/run.py");
    // A skill with scripts is kept locally under a folder named by its sha256.
    assert_eq!(old["local"], true);
    let sha = old["sha256"].as_str().unwrap();
    assert_eq!(old["package"]["sha256"], sha);
    assert_eq!(
        old["package"]["url"],
        "http://repo.example:8081/repository/skills/pdf/1.0.0/pdf-1.0.0.zip"
    );
    let posix = &old["localCache"]["posix"];
    assert_eq!(
        posix["dir"],
        format!("$HOME/.cache/goatgan/skills/pdf/{sha}/pdf")
    );
    let cmd = posix["command"].as_str().unwrap();
    assert!(
        cmd.contains(sha) && cmd.contains("unzip") && cmd.contains("$GOATGAN_TOKEN"),
        "{cmd}"
    );
    // Each run marks its folder used and removes the skill's other versions
    // unused for a week.
    assert!(
        cmd.contains("touch") && cmd.contains("-mmin +10080"),
        "{cmd}"
    );
    let win = old["localCache"]["windows"]["command"].as_str().unwrap();
    assert!(win.contains("Get-FileHash") && win.contains(sha), "{win}");
    assert!(win.contains("AddDays(-7)"), "{win}");

    // A new version counts from the next call; a pre-release does not become the newest.
    put("1.1.0", "New instructions.").await;
    put("2.0.0-beta.1", "Beta instructions.").await;
    let new = e
        .call("skills", &tok, "skills.get", json!({ "name": "pdf" }))
        .await
        .unwrap();
    assert_eq!(new["version"], "1.1.0");
    assert_eq!(new["instructions"], "New instructions.\n");
    assert_ne!(new["sha256"], old["sha256"]);
    let pinned = e
        .call(
            "skills",
            &tok,
            "skills.get",
            json!({ "name": "pdf", "version": "1.0.0" }),
        )
        .await
        .unwrap();
    assert_eq!(pinned["instructions"], "Old instructions.\n");
    let versions = e
        .call("skills", &tok, "skills.versions", json!({ "name": "pdf" }))
        .await
        .unwrap();
    let vs: Vec<(&str, bool)> = versions["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["version"].as_str().unwrap(),
                v["prerelease"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        vs,
        [("2.0.0-beta.1", true), ("1.1.0", false), ("1.0.0", false)]
    );

    let file = e
        .call(
            "skills",
            &tok,
            "skills.readFile",
            json!({ "name": "pdf", "path": "scripts/run.py" }),
        )
        .await
        .unwrap();
    assert_eq!(file["text"], "print('hi')\n");
    assert_eq!(
        e.call(
            "skills",
            &tok,
            "skills.readFile",
            json!({ "name": "pdf", "path": "nope.txt" })
        )
        .await,
        Err("not_found".into())
    );
    assert_eq!(
        e.call("skills", &tok, "skills.get", json!({ "name": "nope" }))
            .await,
        Err("not_found".into())
    );

    // Resources and prompts.
    let res = e
        .rpc("skills", Some(&tok), "resources/list", json!({}))
        .await;
    assert_eq!(res["resources"][0]["uri"], "skill://pdf/SKILL.md");
    let read = e
        .rpc(
            "skills",
            Some(&tok),
            "resources/read",
            json!({ "uri": "skill://pdf/scripts/run.py" }),
        )
        .await;
    assert_eq!(read["contents"][0]["text"], "print('hi')\n");
    let prompts = e.rpc("skills", Some(&tok), "prompts/list", json!({})).await;
    assert_eq!(prompts["prompts"][0]["name"], "pdf");
    let prompt = e
        .rpc(
            "skills",
            Some(&tok),
            "prompts/get",
            json!({ "name": "pdf" }),
        )
        .await;
    let text = prompt["messages"][0]["content"]["text"].as_str().unwrap();
    assert!(text.contains("New instructions."), "{text}");
}

#[tokio::test]
async fn groups_prefer_earlier_members() {
    let e = setup().await;
    let tok = e.token(&["read"]).await;
    for (repo, v, body) in [
        ("skills", "3.0.0", "From skills."),
        ("team", "1.0.0", "From team."),
    ] {
        let p = package("pdf", Some(v), body);
        assert_eq!(
            e.put(repo, &format!("pdf/{v}/pdf-{v}.zip"), p).await,
            StatusCode::CREATED
        );
    }
    let p = package("xlsx", Some("1.0.0"), "Sheets.");
    assert_eq!(
        e.put("skills", "xlsx/1.0.0/xlsx-1.0.0.zip", p).await,
        StatusCode::CREATED
    );
    let list = e.call("all", &tok, "skills.list", json!({})).await.unwrap();
    let names: Vec<(&str, &str)> = list["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["name"].as_str().unwrap(), s["version"].as_str().unwrap()))
        .collect();
    assert_eq!(names, [("pdf", "1.0.0"), ("xlsx", "1.0.0")]);
    let got = e
        .call("all", &tok, "skills.get", json!({ "name": "pdf" }))
        .await
        .unwrap();
    assert_eq!(got["instructions"], "From team.\n");
}

#[tokio::test]
async fn who_may_connect() {
    let e = setup().await;
    let p = package("pdf", Some("1.0.0"), "x");
    assert_eq!(
        e.put("skills", "pdf/1.0.0/pdf-1.0.0.zip", p.clone()).await,
        StatusCode::CREATED
    );
    assert_eq!(
        e.put("open", "pdf/1.0.0/pdf-1.0.0.zip", p).await,
        StatusCode::CREATED
    );

    // A private repository wants a token; another repository's token is not enough.
    let (s, _) = e
        .rpc_with("skills", None, None, "tools/list", json!({}))
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let other = e.token(&["repo:team:read"]).await;
    let (s, _) = e
        .rpc_with("skills", Some(&other), None, "tools/list", json!({}))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let mine = e.token(&["repo:skills:read"]).await;
    let (s, _) = e
        .rpc_with(
            "skills",
            Some(&mine),
            Some("http://evil.example"),
            "tools/list",
            json!({}),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = e
        .rpc_with("skills", Some(&mine), Some(ORIGIN), "tools/list", json!({}))
        .await;
    assert_eq!(s, StatusCode::OK);

    // A public one needs none.
    let list = e
        .rpc(
            "open",
            None,
            "tools/call",
            json!({ "name": "skills.list", "arguments": {} }),
        )
        .await;
    assert_eq!(list["structuredContent"]["total"], 1);
    let got = e
        .rpc(
            "open",
            None,
            "tools/call",
            json!({ "name": "skills.get", "arguments": { "name": "pdf" } }),
        )
        .await;
    let cmd = got["structuredContent"]["localCache"]["posix"]["command"]
        .as_str()
        .unwrap();
    assert!(!cmd.contains("Authorization"), "{cmd}");
    let md = skill_md("notes", Some("1.0.0"), "Only words.");
    let only_text = zip_of(&[("SKILL.md", md.as_str())]);
    assert_eq!(
        e.put("open", "notes/1.0.0/notes-1.0.0.zip", only_text)
            .await,
        StatusCode::CREATED
    );
    let got = e
        .rpc(
            "open",
            None,
            "tools/call",
            json!({ "name": "skills.get", "arguments": { "name": "notes" } }),
        )
        .await;
    assert_eq!(got["structuredContent"]["local"], false);
    assert!(got["structuredContent"].get("localCache").is_none());

    // Only skill repositories serve MCP; a disabled one serves nothing.
    e.rest(
        "POST",
        "/api/admin/repos",
        json!({ "name": "files", "format": "raw", "kind": "hosted" }),
    )
    .await;
    let admin = e.admin.clone();
    let (s, _) = e
        .rpc_with("files", Some(&admin), None, "tools/list", json!({}))
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    e.rest(
        "PUT",
        "/api/admin/repos/skills/active",
        json!({ "active": false }),
    )
    .await;
    let (s, _) = e
        .rpc_with("skills", Some(&mine), None, "tools/list", json!({}))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn client_configuration() {
    let e = setup().await;
    let v = e
        .rest("GET", "/repository/skills/mcp.json", Value::Null)
        .await;
    assert_eq!(
        v,
        json!({ "mcpServers": { "skills": {
            "type": "http",
            "url": "http://repo.example:8081/repository/skills/mcp",
            "headers": { "Authorization": "Bearer ${GOATGAN_TOKEN}" }
        } } })
    );
    let (s, v) = e
        .request("GET", "/repository/open/mcp.json", None, Vec::new())
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        v,
        json!({ "mcpServers": { "open": { "type": "http", "url": "http://repo.example:8081/repository/open/mcp" } } })
    );
    let (s, _) = e
        .request("GET", "/repository/skills/mcp.json", None, Vec::new())
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn console_uploads() {
    let e = setup().await;
    let upload = |name: &'static str, data: Vec<u8>| {
        let e = &e;
        async move {
            let (s, v) = e
                .request(
                    "POST",
                    &format!("/api/admin/uploads?name={name}"),
                    Some(&e.admin.clone()),
                    data,
                )
                .await;
            assert_eq!(s, StatusCode::CREATED, "{v}");
            v
        }
    };
    let register = |id: String, body: Value| {
        let e = &e;
        async move {
            e.request(
                "POST",
                &format!("/api/admin/uploads/{id}/register"),
                Some(&e.admin.clone()),
                body.to_string().into_bytes(),
            )
            .await
        }
    };

    // zip naming its version
    let up = upload("pdf.zip", package("pdf", Some("1.2.0"), "x")).await;
    assert_eq!(
        up["detected"],
        json!({ "type": "skill", "name": "pdf", "version": "1.2.0", "description": "Works with pdf files.", "error": null })
    );
    let (s, v) = register(
        up["uploadId"].as_str().unwrap().into(),
        json!({ "repo": "skills", "as": "skill" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v, json!({ "paths": ["pdf/1.2.0/pdf-1.2.0.zip"] }));

    // tar.gz without a version: one has to be given.
    let md = skill_md("xlsx", None, "Sheets.");
    let up = upload("xlsx.tar.gz", tar_gz_of(&[("xlsx/SKILL.md", &md)])).await;
    assert_eq!(up["detected"]["type"], "skill");
    assert_eq!(up["detected"]["version"], "");
    let id: String = up["uploadId"].as_str().unwrap().into();
    let (s, _) = register(id.clone(), json!({ "repo": "skills", "as": "skill" })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = register(
        id.clone(),
        json!({ "repo": "skills", "as": "skill", "version": "1.0" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, v) = register(
        id,
        json!({ "repo": "skills", "as": "skill", "version": "0.3.0" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v, json!({ "paths": ["xlsx/0.3.0/xlsx-0.3.0.tar.gz"] }));

    // An archive without SKILL.md is a repository tree; a broken SKILL.md is reported.
    let up = upload("tree.zip", zip_of(&[("a/b.txt", "x")])).await;
    assert_eq!(up["detected"]["type"], "archive");
    let up = upload("bad.zip", zip_of(&[("SKILL.md", "no front matter")])).await;
    assert_eq!(up["detected"]["type"], "skill");
    assert!(up["detected"]["error"]
        .as_str()
        .unwrap()
        .contains("front matter"));
}
