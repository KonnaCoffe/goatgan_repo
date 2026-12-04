//! `GET /api/openapi.json` against the real router: every `/api/` route is
//! documented and every documented operation is routed, and the JSON the
//! handlers send fits the schemas the document gives them.

use std::collections::BTreeSet;
use std::path::Path;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use goatgan_server::config::Config;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

/// Routes under `/api/` that are deliberately not in the document.
const UNDOCUMENTED: &[(&str, &str, &str)] = &[
    (
        "GET",
        "/api/console/ws",
        "WebSocket upgrade; the protocol is docs/control-ui.md chapter 4",
    ),
    (
        "GET",
        "/api/docs",
        "The page that shows this document (api.docs)",
    ),
    (
        "GET",
        "/api/docs/",
        "The page that shows this document (api.docs)",
    ),
    ("GET", "/api/docs/init.js", "The page's script (api.docs)"),
    (
        "GET",
        "/api/docs/LICENSE-scalar.txt",
        "The page's script license (api.docs)",
    ),
    (
        "GET",
        "/api/docs/THIRD_PARTY_NOTICES-scalar.txt",
        "The page's script license notices (api.docs)",
    ),
];

const METHODS: &[&str] = &["get", "post", "put", "delete", "patch", "head"];

/// `(METHOD, path)` for every `.route("/api/...", ...)` in `src/`.
fn registered_routes() -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    let mut files = Vec::new();
    collect_rs(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    for f in files {
        let src = std::fs::read_to_string(&f).unwrap();
        let mut rest = src.as_str();
        while let Some(i) = rest.find(".route(") {
            rest = &rest[i + ".route(".len()..];
            let lit = rest.trim_start();
            let Some(lit) = lit.strip_prefix('"') else {
                continue;
            };
            let path = &lit[..lit.find('"').unwrap()];
            if !path.starts_with("/api/") {
                continue;
            }
            // The method router: up to the `)` closing `.route(`.
            let mut depth = 1;
            let mut end = 0;
            for (k, c) in rest.char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    end = k;
                    break;
                }
            }
            let call = &rest[..end];
            let mut found = false;
            for m in METHODS {
                let needle = format!("{m}(");
                let mut from = 0;
                while let Some(j) = call[from..].find(&needle) {
                    let at = from + j;
                    let before = call[..at].chars().last();
                    if !before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                        out.insert((m.to_uppercase(), path.to_string()));
                        found = true;
                    }
                    from = at + needle.len();
                }
            }
            assert!(found, "{}: no method for {path}", f.display());
        }
    }
    out
}

fn collect_rs(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            collect_rs(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

fn document() -> Value {
    serde_json::from_str(goatgan_server::openapi::json()).unwrap()
}

fn documented(doc: &Value) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for (path, item) in doc["paths"].as_object().unwrap() {
        for m in item.as_object().unwrap().keys() {
            if METHODS.contains(&m.as_str()) {
                out.insert((m.to_uppercase(), path.clone()));
            }
        }
    }
    out
}

#[test]
fn every_api_route_is_documented_and_back() {
    let routed = registered_routes();
    assert!(
        routed.len() > 30,
        "the source scan found too few routes: {routed:?}"
    );
    let docs = documented(&document());
    let skip: BTreeSet<(String, String)> = UNDOCUMENTED
        .iter()
        .map(|(m, p, _)| (m.to_string(), p.to_string()))
        .collect();
    let missing: Vec<_> = routed
        .difference(&docs)
        .filter(|r| !skip.contains(r))
        .collect();
    assert!(
        missing.is_empty(),
        "routes without documentation: {missing:?}\n\
         Put #[utoipa::path(...)] on the handler and list it in ApiDoc's paths(...) \
         in src/openapi.rs (or add it to UNDOCUMENTED here with a reason)."
    );
    let stale: Vec<_> = docs.difference(&routed).collect();
    assert!(stale.is_empty(), "documented but not routed: {stale:?}");
}

struct App {
    router: axum::Router,
    basic: String,
    _dir: tempfile::TempDir,
}

async fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "server: {{ listen: \"127.0.0.1:0\" }}\n\
         data: {{ dir: '{}' }}\n\
         network: {{ mode: offline, probeUrl: \"\" }}\n\
         repositories:\n\
         \x20 - {{ name: files, format: raw, kind: hosted }}\n\
         \x20 - {{ name: central, format: maven2, kind: proxy, proxy: {{ url: \"http://127.0.0.1:9/m2/\", username: u, password: p }} }}\n\
         \x20 - {{ name: all, format: maven2, kind: group, group: {{ members: [central] }} }}\n",
        dir.path().display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let password = ADMIN_PASSWORD.to_string();
    use base64::Engine;
    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("admin:{}", password.trim()))
    );
    let router = goatgan_server::http::router(goatgan_server::http::AppState::new(svc, &cfg));
    App {
        router,
        basic,
        _dir: dir,
    }
}

impl App {
    async fn call(
        &self,
        method: Method,
        uri: &str,
        auth: bool,
        body: Option<Value>,
    ) -> (StatusCode, Vec<u8>) {
        let mut req = Request::builder().method(method).uri(uri);
        if auth {
            req = req.header("authorization", &self.basic);
        }
        let body = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let resp = self
            .router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, bytes)
    }
}

/// Every documented operation reaches a handler: anonymous calls get the
/// handler's own answer (mostly 401), never the router's 404 or 405.
#[tokio::test]
async fn every_documented_operation_is_routed() {
    let app = app().await;
    for (method, path) in documented(&document()) {
        let uri = path
            .replace("{name}", "files")
            .replace("{file}", "x.tar")
            .replace("{user}", "admin")
            .replace("{repo}", "files")
            .replace("{id}", "1");
        let m = Method::from_bytes(method.as_bytes()).unwrap();
        let (status, _) = app.call(m, &uri, false, None).await;
        assert!(
            status != StatusCode::NOT_FOUND && status != StatusCode::METHOD_NOT_ALLOWED,
            "{method} {uri}: {status}"
        );
    }
}

#[tokio::test]
async fn the_document_is_served_and_complete() {
    let app = app().await;
    let (status, body) = app
        .call(Method::GET, "/api/openapi.json", false, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let doc: Value = serde_json::from_slice(&body).unwrap();
    assert!(doc["openapi"].as_str().unwrap().starts_with("3.1"));
    let schemes = &doc["components"]["securitySchemes"];
    assert_eq!(schemes["basic"]["scheme"], "basic");
    assert_eq!(schemes["bearer"]["scheme"], "bearer");
    assert_eq!(schemes["session"]["in"], "cookie");
    assert_eq!(schemes["session"]["name"], "goatgan_session");

    // Every response has a description and every $ref points somewhere.
    for (path, item) in doc["paths"].as_object().unwrap() {
        for (m, op) in item.as_object().unwrap() {
            for (code, r) in op["responses"].as_object().unwrap() {
                let r = resolve(&doc, r);
                assert!(
                    r["description"].as_str().is_some_and(|d| !d.is_empty()),
                    "{m} {path} {code}: no description"
                );
            }
            let public = op["security"]
                .as_array()
                .is_some_and(|s| s.iter().any(|r| r == &json!({})));
            if !public {
                assert!(op["responses"]["401"].is_object(), "{m} {path}: no 401");
            }
        }
    }
    check_refs(&doc, &doc);
}

fn resolve<'a>(doc: &'a Value, v: &'a Value) -> &'a Value {
    match v["$ref"].as_str() {
        Some(r) => {
            let mut at = doc;
            for part in r.trim_start_matches("#/").split('/') {
                at = &at[part];
            }
            assert!(!at.is_null(), "dangling {r}");
            resolve(doc, at)
        }
        None => v,
    }
}

fn check_refs(doc: &Value, v: &Value) {
    match v {
        Value::Object(o) => {
            if o.contains_key("$ref") {
                resolve(doc, v);
            }
            o.values().for_each(|x| check_refs(doc, x));
        }
        Value::Array(a) => a.iter().for_each(|x| check_refs(doc, x)),
        _ => {}
    }
}

/// Does `v` fit `schema`? Checks types, required keys, and that objects
/// carry no keys the schema does not name.
fn fits(doc: &Value, schema: &Value, v: &Value, at: &str) -> Result<(), String> {
    let schema = resolve(doc, schema);
    for key in ["oneOf", "anyOf"] {
        if let Some(alts) = schema[key].as_array() {
            let errs: Vec<String> = alts
                .iter()
                .filter_map(|s| fits(doc, s, v, at).err())
                .collect();
            return if errs.len() < alts.len() {
                Ok(())
            } else {
                Err(errs.join(" | "))
            };
        }
    }
    let types: Vec<&str> = match &schema["type"] {
        Value::String(t) => vec![t.as_str()],
        Value::Array(ts) => ts.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    };
    let actual = match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    if let Some(e) = schema["enum"].as_array() {
        if !e.contains(v) {
            return Err(format!("{at}: {v} not in {e:?}"));
        }
    }
    let number_ok = actual == "integer" && types.contains(&"number");
    if !(types.is_empty() || types.contains(&actual) || number_ok) {
        return Err(format!("{at}: {actual}, schema says {types:?}"));
    }
    match v {
        Value::Object(o) => {
            if let Some(props) = schema["properties"].as_object() {
                for k in o.keys() {
                    match props.get(k) {
                        Some(s) => fits(doc, s, &o[k], &format!("{at}.{k}"))?,
                        None if schema["additionalProperties"].is_object() => {}
                        None => return Err(format!("{at}.{k}: not in the schema")),
                    }
                }
                for r in schema["required"].as_array().into_iter().flatten() {
                    let r = r.as_str().unwrap();
                    if !o.contains_key(r) {
                        return Err(format!("{at}.{r}: required but missing"));
                    }
                }
            } else if let Some(extra) = schema["additionalProperties"].as_object() {
                if !extra.is_empty() {
                    for (k, x) in o {
                        fits(
                            doc,
                            &schema["additionalProperties"],
                            x,
                            &format!("{at}.{k}"),
                        )?;
                    }
                }
            }
        }
        Value::Array(a) if schema["items"].is_object() => {
            for (i, x) in a.iter().enumerate() {
                fits(doc, &schema["items"], x, &format!("{at}[{i}]"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// The schema the document gives one response.
fn response_schema<'a>(doc: &'a Value, method: &str, path: &str, status: u16) -> &'a Value {
    let op = &doc["paths"][path][method.to_lowercase()];
    let r = resolve(doc, &op["responses"][status.to_string()]);
    let s = &r["content"]["application/json"]["schema"];
    assert!(s.is_object(), "{method} {path} {status}: no JSON schema");
    s
}

#[tokio::test]
async fn answers_fit_their_schemas() {
    let app = app().await;
    let doc = document();
    // (method, documented path, request path, body, expected status)
    let cases: Vec<(&str, &str, &str, Option<Value>, u16)> = vec![
        ("GET", "/api/admin/repos", "/api/admin/repos", None, 200),
        (
            "GET",
            "/api/admin/repos/{name}",
            "/api/admin/repos/central",
            None,
            200,
        ),
        (
            "GET",
            "/api/admin/repos/{name}",
            "/api/admin/repos/all",
            None,
            200,
        ),
        (
            "GET",
            "/api/admin/repos/{name}",
            "/api/admin/repos/nope",
            None,
            404,
        ),
        (
            "POST",
            "/api/admin/repos",
            "/api/admin/repos",
            Some(json!({ "name": "p", "format": "raw", "kind": "proxy",
                "settings": { "proxy": { "url": "http://127.0.0.1:9/" },
                    "ruleOverrides": { "file": { "cache": { "ttl": "1h" } } } } })),
            201,
        ),
        (
            "PUT",
            "/api/admin/repos/{name}",
            "/api/admin/repos/files",
            Some(json!({ "anonymousRead": true })),
            200,
        ),
        (
            "POST",
            "/api/admin/repos",
            "/api/admin/repos",
            Some(json!({ "name": ".x", "format": "raw", "kind": "hosted" })),
            400,
        ),
        (
            "DELETE",
            "/api/admin/repos/{name}",
            "/api/admin/repos/central",
            None,
            409,
        ),
        ("GET", "/api/admin/network", "/api/admin/network", None, 200),
        (
            "PUT",
            "/api/admin/network",
            "/api/admin/network",
            Some(json!({ "mode": "offline" })),
            200,
        ),
        ("GET", "/api/admin/users", "/api/admin/users", None, 200),
        (
            "POST",
            "/api/admin/users",
            "/api/admin/users",
            Some(json!({ "username": "dev", "password": "longenough" })),
            201,
        ),
        (
            "POST",
            "/api/admin/users/{user}/tokens",
            "/api/admin/users/dev/tokens",
            Some(json!({ "name": "ci", "expiresInDays": 3 })),
            201,
        ),
        (
            "POST",
            "/api/admin/tokens",
            "/api/admin/tokens",
            Some(json!({ "name": "mine" })),
            201,
        ),
        (
            "GET",
            "/api/admin/users/{user}/tokens",
            "/api/admin/users/dev/tokens",
            None,
            200,
        ),
        ("GET", "/api/admin/jobs", "/api/admin/jobs", None, 200),
        (
            "POST",
            "/api/admin/repos/{name}/invalidate",
            "/api/admin/repos/files/invalidate",
            None,
            400,
        ),
        ("GET", "/api/admin/bundles", "/api/admin/bundles", None, 200),
        (
            "POST",
            "/api/admin/rules/reload",
            "/api/admin/rules/reload",
            None,
            200,
        ),
        ("GET", "/api/admin/me", "/api/admin/me", None, 200),
        (
            "GET",
            "/api/account/options",
            "/api/account/options",
            None,
            200,
        ),
        ("GET", "/api/account", "/api/account", None, 200),
        (
            "PUT",
            "/api/account",
            "/api/account",
            Some(json!({ "displayName": "Admin" })),
            200,
        ),
        (
            "DELETE",
            "/api/account/tokens",
            "/api/account/tokens",
            None,
            200,
        ),
        (
            "POST",
            "/api/console/ticket",
            "/api/console/ticket",
            None,
            200,
        ),
    ];
    for (method, doc_path, path, body, want) in cases {
        let m = Method::from_bytes(method.as_bytes()).unwrap();
        let (status, bytes) = app.call(m, path, true, body).await;
        let text = String::from_utf8_lossy(&bytes);
        assert_eq!(status.as_u16(), want, "{method} {path}: {text}");
        let v: Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|e| panic!("{method} {path}: {e}: {text}"));
        let schema = response_schema(&doc, method, doc_path, want);
        if let Err(e) = fits(&doc, schema, &v, "$") {
            panic!("{method} {path} {want} does not fit its schema: {e}\n{v:#}");
        }
    }

    // A job, waited for.
    let (status, bytes) = app
        .call(
            Method::POST,
            "/api/admin/repos/central/invalidate?wait=true",
            true,
            None,
        )
        .await;
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let want = status.as_u16();
    assert!(want == 200 || want == 404, "{want}: {v}");
    let schema = response_schema(&doc, "POST", "/api/admin/repos/{name}/invalidate", want);
    fits(&doc, schema, &v, "$").unwrap();

    // Login: wrong password, then a session.
    let (status, bytes) = app
        .call(
            Method::POST,
            "/api/admin/login",
            false,
            Some(json!({ "username": "admin", "password": "wrong" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    fits(
        &doc,
        response_schema(&doc, "POST", "/api/admin/login", 401),
        &v,
        "$",
    )
    .unwrap();
}
