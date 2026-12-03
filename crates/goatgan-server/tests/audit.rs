//! The audit log over REST (`GET /api/admin/audit`) and the
//! actions the admin API writes to it.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use goatgan_server::config::Config;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

struct Env {
    app: axum::Router,
    admin: String,
    svc: std::sync::Arc<goatgan_server::service::Service>,
    dir: tempfile::TempDir,
}

fn basic(user: &str, pass: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    format!("Basic {}", b64.encode(format!("{user}:{pass}")))
}

async fn setup() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "data: {{ dir: '{}' }}\nnetwork: {{ mode: online }}\nrepositories: []\n",
        dir.path().display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let password = ADMIN_PASSWORD.to_string();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc.clone(), &cfg));
    Env {
        app,
        admin: basic("admin", password.trim()),
        svc,
        dir,
    }
}

impl Env {
    async fn call(
        &self,
        method: &str,
        uri: &str,
        auth: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        let body = match body {
            Value::Null => Body::empty(),
            Value::String(s) => Body::from(s),
            v => Body::from(v.to_string()),
        };
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn admin(&self, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        self.call(method, uri, Some(&self.admin.clone()), body)
            .await
    }

    /// (action, target) of the listed entries, newest first.
    async fn audit(&self, query: &str) -> Vec<(String, String)> {
        let (s, v) = self
            .admin("GET", &format!("/api/admin/audit{query}"), Value::Null)
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v.as_array()
            .unwrap()
            .iter()
            .map(|e| {
                assert!(
                    e["id"].is_i64() && e["at"].is_i64() && e["username"] == "admin",
                    "{e}"
                );
                (
                    e["action"].as_str().unwrap().into(),
                    e["target"].as_str().unwrap().into(),
                )
            })
            .collect()
    }
}

#[tokio::test]
async fn audit_log_lists_admin_actions_newest_first() {
    let e = setup().await;
    let ok = |r: (StatusCode, Value)| assert!(r.0.is_success(), "{} {}", r.0, r.1);
    ok(
        e.admin("PUT", "/api/admin/network", json!({ "mode": "offline" }))
            .await,
    );
    ok(e.admin(
        "POST",
        "/api/admin/repos",
        json!({ "name": "files", "format": "raw", "kind": "hosted" }),
    )
    .await);
    ok(e.admin(
        "POST",
        "/api/admin/users",
        json!({ "username": "bob", "password": "bob-password-1" }),
    )
    .await);
    ok(e.admin(
        "PUT",
        "/api/admin/users/bob/permissions/files",
        json!({ "perm": "write" }),
    )
    .await);
    let put = e
        .call(
            "PUT",
            "/repository/files/a.txt",
            Some(&e.admin.clone()),
            json!("data"),
        )
        .await;
    assert_eq!(put.0, StatusCode::CREATED);
    ok(e.admin(
        "DELETE",
        "/api/admin/repos/files/assets?path=a.txt",
        Value::Null,
    )
    .await);
    ok(e.admin("DELETE", "/api/admin/users/bob", Value::Null).await);
    ok(e.admin("DELETE", "/api/admin/repos/files", Value::Null)
        .await);

    let pair = |a: &str, t: &str| (a.to_string(), t.to_string());
    let all = e.audit("").await;
    assert_eq!(
        all,
        [
            pair("repo.delete", "files"),
            pair("user.delete", "bob"),
            pair("asset.delete", "files/a.txt"),
            pair("asset.put", "files/a.txt"),
            pair("perm.set", "bob / files: write"),
            pair("user.create", "bob: reader"),
            pair("repo.create", "files: raw hosted"),
            pair("network.mode", "offline"),
            // The first administrator, made by `account::setup::create_admin`.
            pair("user.create", "admin: admin"),
        ]
    );

    // Paging back with `before` and `limit`.
    let (_, v) = e
        .admin("GET", "/api/admin/audit?limit=3", Value::Null)
        .await;
    let page: Vec<Value> = v.as_array().unwrap().clone();
    assert_eq!(page.len(), 3);
    let last = page[2]["id"].as_i64().unwrap();
    assert_eq!(e.audit(&format!("?limit=3&before={last}")).await, all[3..6]);
    // The same limits as the console's audit.query: below 1 is refused,
    // above the maximum is capped.
    let (s, _) = e
        .admin("GET", "/api/admin/audit?limit=0", Value::Null)
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(e.audit("?limit=5000").await, all);
}

#[tokio::test]
async fn audit_log_is_for_admins_only() {
    let e = setup().await;
    let (s, _) = e.call("GET", "/api/admin/audit", None, Value::Null).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let r = e
        .admin(
            "POST",
            "/api/admin/users",
            json!({ "username": "rd", "password": "reader-password-1" }),
        )
        .await;
    assert!(r.0.is_success());
    let (s, _) = e
        .call(
            "GET",
            "/api/admin/audit",
            Some(&basic("rd", "reader-password-1")),
            Value::Null,
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

/// One seeded audit row: `(id, at, username, action, target)`.
type Row = (i64, i64, String, String, String);

const T0: i64 = 1_700_000_000;
const ACTIONS: [&str; 5] = [
    "repo.create",
    "asset.delete",
    "user.create",
    "network.mode",
    "cache.evict",
];
/// Targets that only an escaped `LIKE` tells apart.
const ODD: [&str; 6] = ["a%b", "a_b", "axb", "AXB", "a\\b", "Files/ReadMe"];

impl Env {
    /// Writes 600 entries an hour apart (alice and bob in turn, actions in
    /// a cycle, targets `t0`…) and the `ODD` targets after them, then
    /// returns every row in the table, newest first.
    async fn seed(&self) -> Vec<Row> {
        let db = sqlx::SqlitePool::connect(&format!(
            "sqlite://{}",
            self.dir.path().join("goatgan.db").display()
        ))
        .await
        .unwrap();
        let mut rows: Vec<(i64, String, String, String)> = (0..600)
            .map(|i| {
                (
                    T0 + i * 3600,
                    if i % 2 == 0 { "alice" } else { "bob" }.to_string(),
                    ACTIONS[i as usize % ACTIONS.len()].to_string(),
                    format!("t{i}"),
                )
            })
            .collect();
        for (i, t) in ODD.iter().enumerate() {
            let at = T0 + (600 + i as i64) * 3600;
            rows.push((at, "carol".into(), "repo.update".into(), t.to_string()));
        }
        let mut tx = db.begin().await.unwrap();
        for (at, user, action, target) in &rows {
            sqlx::query("INSERT INTO audit_log(at, username, action, target) VALUES (?,?,?,?)")
                .bind(at)
                .bind(user)
                .bind(action)
                .bind(target)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        let all = sqlx::query_as(
            "SELECT id, at, username, action, target FROM audit_log ORDER BY id DESC",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        db.close().await;
        all
    }

    /// `audit.query` as the console runs it.
    async fn query(&self, args: Value) -> Result<Value, goatgan_server::ops::Code> {
        let a = serde_json::from_value(args).unwrap();
        match goatgan_server::ops::audit::query(&self.svc, a).await {
            Ok(page) => Ok(serde_json::to_value(page).unwrap()),
            Err(e) => Err(e.code),
        }
    }

    /// Every page of `audit.query` with `args`, following `next`; the ids
    /// and the page sizes.
    async fn query_all(&self, args: Value) -> (Vec<i64>, Vec<usize>) {
        let (mut ids, mut sizes) = (Vec::new(), Vec::new());
        let mut before = Value::Null;
        loop {
            let mut a = args.clone();
            a["before"] = before;
            let page = self.query(a).await.unwrap();
            let entries = page["entries"].as_array().unwrap();
            sizes.push(entries.len());
            ids.extend(entries.iter().map(|e| e["id"].as_i64().unwrap()));
            if page["next"].is_null() {
                return (ids, sizes);
            }
            assert_eq!(page["next"], entries.last().unwrap()["id"], "{page}");
            before = page["next"].clone();
        }
    }
}

fn ids(rows: &[Row], keep: impl Fn(&Row) -> bool) -> Vec<i64> {
    rows.iter().filter(|r| keep(r)).map(|r| r.0).collect()
}

#[tokio::test]
async fn audit_query_pages_past_the_snapshot() {
    let e = setup().await;
    let all = e.seed().await;
    assert!(all.len() > 600, "{}", all.len());
    let every = ids(&all, |_| true);

    // Default pages of 100, newest first, until `next` is null.
    let (got, sizes) = e.query_all(json!({})).await;
    assert_eq!(got, every);
    assert!(
        sizes[..sizes.len() - 1].iter().all(|n| *n == 100),
        "{sizes:?}"
    );

    // A page that ends exactly at the last entry says so: no empty page after it.
    let n = all.len() as i64;
    let (got, sizes) = e.query_all(json!({ "limit": n / 2 })).await;
    assert_eq!(got, every);
    assert_eq!(sizes.len(), if n % 2 == 0 { 2 } else { 3 }, "{sizes:?}");
    let tail = &every[500..];
    let last = e
        .query(json!({ "limit": tail.len(), "before": every[499] }))
        .await
        .unwrap();
    assert!(last["next"].is_null(), "{last}");
    assert_eq!(last["entries"].as_array().unwrap().len(), tail.len());

    // The limit is capped at 500; below 1 is refused.
    let page = e.query(json!({ "limit": 5000 })).await.unwrap();
    assert_eq!(page["entries"].as_array().unwrap().len(), 500);
    assert_eq!(page["next"], json!(every[499]));
    assert_eq!(
        e.query(json!({ "limit": 0 })).await.unwrap_err(),
        goatgan_server::ops::Code::BadRequest
    );

    // Reading writes no audit record.
    let (_, v) = e
        .admin("GET", "/api/admin/audit?limit=1", Value::Null)
        .await;
    assert_eq!(v[0]["id"], json!(every[0]));
}

#[tokio::test]
async fn audit_query_filters() {
    let e = setup().await;
    let all = e.seed().await;

    let (got, _) = e.query_all(json!({ "user": "alice" })).await;
    assert_eq!(got, ids(&all, |r| r.2 == "alice"));
    assert_eq!(got.len(), 300);
    // Exact name only.
    let (got, _) = e.query_all(json!({ "user": "ali" })).await;
    assert!(got.is_empty());

    let (got, _) = e.query_all(json!({ "actions": ["repo.", "user."] })).await;
    let want = ids(&all, |r| {
        r.3.starts_with("repo.") || r.3.starts_with("user.")
    });
    assert_eq!(got, want);
    assert!(want.len() > 200);

    // Part of the target, any case.
    let (got, _) = e.query_all(json!({ "target": "T5" })).await;
    assert_eq!(got, ids(&all, |r| r.4.to_lowercase().contains("t5")));
    let (got, _) = e.query_all(json!({ "target": "readme" })).await;
    assert_eq!(got, ids(&all, |r| r.4 == "Files/ReadMe"));

    // since is inclusive, until is not; numbers and strings both work.
    let (got, _) = e
        .query_all(json!({ "since": T0 + 100 * 3600, "until": (T0 + 200 * 3600).to_string() }))
        .await;
    assert_eq!(got.len(), 100);
    assert_eq!(
        got,
        ids(&all, |r| r.1 >= T0 + 100 * 3600 && r.1 < T0 + 200 * 3600)
    );

    // Everything together, through `next`.
    let args = json!({
        "user": "alice", "actions": ["repo.", "network."], "target": "1",
        "since": T0 + 50 * 3600, "until": T0 + 550 * 3600, "limit": 7,
    });
    let (got, sizes) = e.query_all(args).await;
    let want = ids(&all, |r| {
        r.2 == "alice"
            && (r.3.starts_with("repo.") || r.3.starts_with("network."))
            && r.4.contains('1')
            && (T0 + 50 * 3600..T0 + 550 * 3600).contains(&r.1)
    });
    assert_eq!(got, want);
    assert!(sizes.len() > 2, "{sizes:?}");

    // Bad times are refused.
    for bad in [json!({ "since": "yesterday" }), json!({ "until": [1] })] {
        assert_eq!(
            e.query(bad).await.unwrap_err(),
            goatgan_server::ops::Code::BadRequest
        );
    }
}

#[tokio::test]
async fn audit_query_escapes_like() {
    let e = setup().await;
    let all = e.seed().await;
    let target = |id: &i64| all.iter().find(|r| r.0 == *id).unwrap().4.clone();
    for (q, want) in [
        ("%", vec!["a%b"]),
        ("_", vec!["a_b"]),
        ("a%b", vec!["a%b"]),
        ("A_B", vec!["a_b"]),
        ("\\", vec!["a\\b"]),
        ("axb", vec!["AXB", "axb"]),
    ] {
        let (got, _) = e.query_all(json!({ "target": q })).await;
        assert_eq!(got.iter().map(target).collect::<Vec<_>>(), want, "{q}");
    }
    // An action prefix is escaped too: `_` is not a wildcard.
    let (got, _) = e.query_all(json!({ "actions": ["repo_"] })).await;
    assert!(got.is_empty());
}

#[tokio::test]
async fn audit_rest_takes_the_same_filters() {
    let e = setup().await;
    let all = e.seed().await;
    let e = &e;
    let rest = |q: String| async move {
        let (s, v) = e
            .admin("GET", &format!("/api/admin/audit{q}"), Value::Null)
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v.as_array()
            .unwrap()
            .iter()
            .map(|x| x["id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    let want = ids(&all, |r| {
        r.2 == "bob"
            && (r.3.starts_with("asset.") || r.3.starts_with("cache."))
            && r.4.contains("2")
            && (T0 + 10 * 3600..T0 + 400 * 3600).contains(&r.1)
    });
    assert!(want.len() > 10);
    let filters = format!(
        "user=bob&action=asset.&action=cache.&target=2&since={}&until={}",
        T0 + 10 * 3600,
        T0 + 400 * 3600
    );
    assert_eq!(rest(format!("?{filters}&limit=1000")).await, want);
    // Paging back with the last id.
    let first = rest(format!("?{filters}&limit=5")).await;
    assert_eq!(first, want[..5]);
    let second = rest(format!("?{filters}&limit=5&before={}", first[4])).await;
    assert_eq!(second, want[5..10]);
    // A target with LIKE characters, URL-encoded.
    let got = rest("?target=%25".into()).await;
    assert_eq!(got, ids(&all, |r| r.4 == "a%b"));
    // A date `since`.
    let got = rest("?since=2100-01-01".into()).await;
    assert!(got.is_empty());

    let (s, _) = e
        .admin("GET", "/api/admin/audit?since=soon", Value::Null)
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = e
        .admin("GET", "/api/admin/audit?before=x", Value::Null)
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}
