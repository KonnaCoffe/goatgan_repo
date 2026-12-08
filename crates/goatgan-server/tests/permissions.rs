//! Fine-grained token scopes and the management roles over REST: what each
//! admin request needs (docs/architecture.md, 3.7), that nobody can
//! raise their own rights, and that tokens issued before keep theirs.

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use goatgan_server::config::Config;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

/// Every fine-grained scope. `read`, `write` and these make up `admin`.
const ALL: [&str; 11] = [
    "read",
    "write",
    "repo:create",
    "repo:delete",
    "repo:edit",
    "user:read",
    "user:create",
    "user:edit",
    "user:delete",
    "system:read",
    "system:edit",
];

const ROLES: [&str; 5] = [
    "admin",
    "system_manager",
    "user_manager",
    "deployer",
    "reader",
];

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

fn password_of(user: &str) -> String {
    format!("{user}-password-1")
}

fn login(user: &str) -> String {
    basic(user, &password_of(user))
}

async fn setup() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "data: {{ dir: '{}' }}\nnetwork: {{ mode: offline }}\nrepositories: []\n",
        dir.path().display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let password = ADMIN_PASSWORD.to_string();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc.clone(), &cfg));
    let mut e = Env {
        app,
        admin: basic("admin", password.trim()),
        svc,
        dir,
    };
    // A token, so the many admin calls of a test do not each hash the password.
    e.admin = e.token("admin", &["admin"]).await;
    e
}

/// `setup` with the repositories `a` and `b` (raw, hosted), one file in each,
/// and one user per role (named after the role, except `admin` is `root`).
async fn world() -> Env {
    let e = setup().await;
    for name in ["a", "b"] {
        e.make_repo(name).await;
        let (s, v) = e
            .send(
                "PUT",
                &format!("/repository/{name}/f.txt"),
                Some(&e.admin),
                json!(format!("in {name}")),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
    }
    for role in ROLES {
        e.make_user(name_for(role), role).await;
    }
    e
}

fn name_for(role: &str) -> &str {
    if role == "admin" {
        "root"
    } else {
        role
    }
}

impl Env {
    /// A string body is sent as it is, `Null` as no body, anything else as JSON.
    async fn send(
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
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, value)
    }

    async fn status(&self, method: &str, uri: &str, auth: &str, body: Value) -> StatusCode {
        self.send(method, uri, Some(auth), body).await.0
    }

    async fn ok(&self, method: &str, uri: &str, auth: &str, body: Value) -> Value {
        let (s, v) = self.send(method, uri, Some(auth), body).await;
        assert!(s.is_success(), "{method} {uri}: {s} {v}");
        v
    }

    async fn forbidden(&self, method: &str, uri: &str, auth: &str, body: Value) {
        let (s, v) = self.send(method, uri, Some(auth), body.clone()).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{method} {uri} {body}: {v}");
    }

    async fn make_repo(&self, name: &str) {
        self.ok(
            "POST",
            "/api/admin/repos",
            &self.admin,
            json!({ "name": name, "format": "raw", "kind": "hosted" }),
        )
        .await;
    }

    async fn make_user(&self, name: &str, role: &str) {
        self.ok(
            "POST",
            "/api/admin/users",
            &self.admin,
            json!({ "username": name, "password": password_of(name), "role": role }),
        )
        .await;
    }

    /// A token of `user` with `scopes`, created by the admin, as a Bearer header.
    async fn token(&self, user: &str, scopes: &[&str]) -> String {
        let v = self
            .ok(
                "POST",
                &format!("/api/admin/users/{user}/tokens"),
                &self.admin,
                json!({ "name": "t", "scopes": scopes }),
            )
            .await;
        format!("Bearer {}", v["token"].as_str().unwrap())
    }

    /// A token row as a server before the fine-grained scopes stored it.
    async fn stored_token(&self, user: &str, scopes: &str) -> String {
        let u = self.svc.db.user_by_name(user).await.unwrap().unwrap();
        let token = goatgan_server::auth::new_token();
        self.svc
            .db
            .create_token(
                u.id,
                &goatgan_server::auth::hash_token(&token),
                "old",
                scopes,
                None,
                None,
            )
            .await
            .unwrap();
        format!("Bearer {token}")
    }

    async fn role_of(&self, user: &str) -> Option<String> {
        let v = self
            .ok("GET", "/api/admin/users", &self.admin, Value::Null)
            .await;
        v.as_array()
            .unwrap()
            .iter()
            .find(|u| u["username"] == user)
            .map(|u| u["role"].as_str().unwrap().to_string())
    }
}

/// One management request: what it needs and which roles may make it.
struct Route {
    method: &'static str,
    /// The documented path.
    path: &'static str,
    /// A request that gets past the permission checks. It names things that do
    /// not exist (`ghost`) wherever succeeding would change what later rows see.
    uri: &'static str,
    body: fn() -> Value,
    /// What a token of an `admin` user needs: one scope out of every group.
    needs: &'static [&'static [&'static str]],
    /// Roles (password login) that may make the request.
    roles: &'static [&'static str],
}

const ADMIN: &[&str] = &["admin"];
const SYSTEM: &[&str] = &["admin", "system_manager"];
const USERS: &[&str] = &["admin", "user_manager"];

fn none() -> Value {
    Value::Null
}

macro_rules! route {
    ($m:literal, $path:literal, $uri:literal, $body:expr, [$($group:expr),+], $roles:expr) => {
        Route {
            method: $m,
            path: $path,
            uri: $uri,
            body: $body,
            needs: &[$(&$group),+],
            roles: $roles,
        }
    };
}

fn routes() -> Vec<Route> {
    vec![
        route!(
            "GET",
            "/api/admin/repos",
            "/api/admin/repos",
            none,
            [["system:read", "repo:edit"]],
            SYSTEM
        ),
        route!(
            "POST",
            "/api/admin/repos",
            "/api/admin/repos",
            || json!({ "name": "bad name", "format": "raw", "kind": "hosted" }),
            [["repo:create"]],
            SYSTEM
        ),
        route!(
            "GET",
            "/api/admin/repos/{name}",
            "/api/admin/repos/a",
            none,
            [["system:read", "repo:edit"]],
            SYSTEM
        ),
        route!(
            "PUT",
            "/api/admin/repos/{name}",
            "/api/admin/repos/a",
            || json!({}),
            [["repo:edit"]],
            SYSTEM
        ),
        route!(
            "PUT",
            "/api/admin/repos/{name}/active",
            "/api/admin/repos/ghost/active",
            || json!({ "active": false }),
            [["repo:edit"]],
            SYSTEM
        ),
        route!(
            "DELETE",
            "/api/admin/repos/{name}",
            "/api/admin/repos/ghost",
            none,
            [["repo:delete"]],
            SYSTEM
        ),
        route!(
            "DELETE",
            "/api/admin/repos/{name}/assets",
            "/api/admin/repos/a/assets?path=ghost",
            none,
            [["repo:edit"], ["write"]],
            SYSTEM
        ),
        route!(
            "POST",
            "/api/admin/repos/{name}/invalidate",
            "/api/admin/repos/a/invalidate",
            none,
            [["repo:edit"]],
            SYSTEM
        ),
        route!(
            "POST",
            "/api/admin/repos/{name}/cleanup",
            "/api/admin/repos/a/cleanup?dryRun=true",
            || json!({ "unusedDays": 30 }),
            [["repo:edit"], ["write"]],
            SYSTEM
        ),
        route!(
            "POST",
            "/api/admin/repos/{name}/import",
            "/api/admin/repos/a/import",
            || json!({ "uploadId": "ghost" }),
            [["repo:edit"], ["write"]],
            SYSTEM
        ),
        route!(
            "POST",
            "/api/admin/repos/{name}/upload/maven",
            "/api/admin/repos/a/upload/maven?groupId=g&artifactId=x&version=1",
            none,
            [["repo:edit"], ["write"]],
            SYSTEM
        ),
        route!(
            "POST",
            "/api/admin/uploads",
            "/api/admin/uploads",
            || json!("not an archive"),
            [["repo:edit"]],
            SYSTEM
        ),
        route!(
            "DELETE",
            "/api/admin/uploads/{id}",
            "/api/admin/uploads/none",
            none,
            [["repo:edit"]],
            SYSTEM
        ),
        route!(
            "POST",
            "/api/admin/uploads/{id}/register",
            "/api/admin/uploads/none/register",
            || json!({ "repo": "a", "as": "path", "path": "f.txt" }),
            [["repo:edit"], ["write"]],
            SYSTEM
        ),
        route!(
            "GET",
            "/api/admin/bundles",
            "/api/admin/bundles",
            none,
            [["system:read"]],
            SYSTEM
        ),
        route!(
            "POST",
            "/api/admin/bundles/export",
            "/api/admin/bundles/export",
            || json!({ "repos": ["ghost"] }),
            [["system:edit"], ["read"]],
            SYSTEM
        ),
        route!(
            "POST",
            "/api/admin/bundles/import",
            "/api/admin/bundles/import",
            || json!({ "file": "ghost.tar" }),
            [["system:edit"], ["write"]],
            SYSTEM
        ),
        route!(
            "GET",
            "/api/admin/bundles/{file}",
            "/api/admin/bundles/ghost.tar",
            none,
            [["system:edit"], ["read"]],
            SYSTEM
        ),
        route!(
            "PUT",
            "/api/admin/bundles/{file}",
            "/api/admin/bundles/bad%20name.tar",
            none,
            [["system:edit"]],
            SYSTEM
        ),
        route!(
            "DELETE",
            "/api/admin/bundles/{file}",
            "/api/admin/bundles/ghost.tar",
            none,
            [["system:edit"]],
            SYSTEM
        ),
        route!(
            "GET",
            "/api/admin/network",
            "/api/admin/network",
            none,
            [["system:read"]],
            SYSTEM
        ),
        route!(
            "PUT",
            "/api/admin/network",
            "/api/admin/network",
            || json!({ "mode": "offline" }),
            [["system:edit"]],
            SYSTEM
        ),
        route!(
            "GET",
            "/api/admin/server/endpoint",
            "/api/admin/server/endpoint",
            none,
            [["system:read"]],
            SYSTEM
        ),
        route!(
            "PUT",
            "/api/admin/server/endpoint",
            "/api/admin/server/endpoint",
            || json!({ "baseUrl": "https://repo.example.com" }),
            [["admin"]],
            ADMIN
        ),
        route!(
            "GET",
            "/api/admin/server/firewall",
            "/api/admin/server/firewall",
            none,
            [["system:read"]],
            SYSTEM
        ),
        route!(
            "GET",
            "/api/admin/update",
            "/api/admin/update",
            none,
            [["system:read"]],
            SYSTEM
        ),
        route!(
            "PUT",
            "/api/admin/server/firewall",
            "/api/admin/server/firewall",
            || json!({ "allow": false }),
            [["system:edit"]],
            SYSTEM
        ),
        route!(
            "GET",
            "/api/admin/audit",
            "/api/admin/audit",
            none,
            [["system:read"]],
            SYSTEM
        ),
        route!(
            "GET",
            "/api/admin/jobs",
            "/api/admin/jobs",
            none,
            [["system:read"]],
            SYSTEM
        ),
        route!(
            "GET",
            "/api/admin/jobs/{id}",
            "/api/admin/jobs/999",
            none,
            [["system:read"]],
            SYSTEM
        ),
        route!(
            "DELETE",
            "/api/admin/jobs/{id}",
            "/api/admin/jobs/999",
            none,
            [["system:edit"]],
            SYSTEM
        ),
        route!(
            "POST",
            "/api/admin/rules/reload",
            "/api/admin/rules/reload",
            none,
            [["system:edit"]],
            SYSTEM
        ),
        route!(
            "POST",
            "/api/admin/gc",
            "/api/admin/gc?dryRun=true&wait=true",
            none,
            [["system:edit"]],
            SYSTEM
        ),
        route!(
            "POST",
            "/api/admin/blobs/verify",
            "/api/admin/blobs/verify?wait=true",
            none,
            [["system:edit"]],
            SYSTEM
        ),
        route!(
            "GET",
            "/api/admin/users",
            "/api/admin/users",
            none,
            [["user:read"]],
            USERS
        ),
        route!(
            "POST",
            "/api/admin/users",
            "/api/admin/users",
            || json!({ "username": "reader", "password": "long-enough-1" }),
            [["user:create"], ["read"]],
            USERS
        ),
        route!(
            "PUT",
            "/api/admin/users/{user}",
            "/api/admin/users/ghost",
            || json!({}),
            [["user:edit"]],
            USERS
        ),
        route!(
            "DELETE",
            "/api/admin/users/{user}",
            "/api/admin/users/ghost",
            none,
            [["user:delete"]],
            USERS
        ),
        route!(
            "PUT",
            "/api/admin/users/{user}/permissions/{repo}",
            "/api/admin/users/ghost/permissions/a",
            || json!({ "perm": "read" }),
            [["user:edit"]],
            USERS
        ),
        route!(
            "DELETE",
            "/api/admin/users/{user}/permissions/{repo}",
            "/api/admin/users/ghost/permissions/a",
            none,
            [["user:edit"]],
            USERS
        ),
        route!(
            "GET",
            "/api/admin/users/{user}/tokens",
            "/api/admin/users/reader/tokens",
            none,
            [["user:read"]],
            USERS
        ),
        route!(
            "POST",
            "/api/admin/users/{user}/tokens",
            "/api/admin/users/ghost/tokens",
            || json!({ "name": "n", "scopes": ["read"] }),
            [["user:edit"], ["read"]],
            USERS
        ),
        route!(
            "DELETE",
            "/api/admin/users/{user}/tokens/{id}",
            "/api/admin/users/ghost/tokens/999",
            none,
            [["user:edit"]],
            USERS
        ),
        route!(
            "GET",
            "/api/admin/me",
            "/api/admin/me",
            none,
            [["admin"]],
            ADMIN
        ),
        route!(
            "POST",
            "/api/admin/seed",
            "/api/admin/seed?dryRun=true",
            || json!({}),
            [["admin"]],
            ADMIN
        ),
        route!(
            "POST",
            "/api/console/ticket",
            "/api/console/ticket",
            none,
            [["admin"]],
            ADMIN
        ),
    ]
}

/// Routes under `/api/` with their own rules, tested elsewhere.
const OTHER: &[(&str, &str)] = &[
    // Any signed-in caller, for themselves: `a_token_cannot_make_a_wider_one`.
    ("POST", "/api/admin/tokens"),
    // The console's password login and logout (tests/console.rs).
    ("POST", "/api/admin/login"),
    ("POST", "/api/admin/logout"),
    // Installing updates: an administrator signed in with a password, never
    // a token (tests/update.rs).
    ("PUT", "/api/admin/update/packages/{file}"),
    ("POST", "/api/admin/update/apply"),
    ("DELETE", "/api/admin/update/apply"),
    // The document itself is public.
    ("GET", "/api/openapi.json"),
    // Self-service and first setup, outside the management API
    // (tests/account.rs).
    ("GET", "/api/account"),
    ("PUT", "/api/account"),
    ("GET", "/api/account/options"),
    ("POST", "/api/account/password"),
    ("DELETE", "/api/account/tokens"),
    ("POST", "/api/account/password-reset/request"),
    ("POST", "/api/account/password-reset/check"),
    ("POST", "/api/account/password-reset/confirm"),
    ("GET", "/api/setup"),
    ("POST", "/api/setup"),
    // Browsing and search: read access per repository, like downloads
    // (tests/projects.rs).
    ("GET", "/api/browse/repos"),
    ("GET", "/api/browse/repos/{repo}"),
    ("GET", "/api/browse/repos/{repo}/projects"),
    ("GET", "/api/browse/repos/{repo}/project"),
    ("GET", "/api/browse/repos/{repo}/project/files"),
    ("GET", "/api/browse/repos/{repo}/tree"),
    ("GET", "/api/search"),
    ("GET", "/api/search/fields"),
];

#[test]
fn every_management_route_has_a_rule() {
    let doc: Value = serde_json::from_str(goatgan_server::openapi::json()).unwrap();
    let mut documented = BTreeSet::new();
    for (path, item) in doc["paths"].as_object().unwrap() {
        for method in item.as_object().unwrap().keys() {
            if path.starts_with("/api/")
                && ["get", "put", "post", "delete", "patch"].contains(&method.as_str())
            {
                documented.insert((method.to_uppercase(), path.clone()));
            }
        }
    }
    let covered: BTreeSet<(String, String)> = routes()
        .iter()
        .map(|r| (r.method.to_string(), r.path.to_string()))
        .chain(OTHER.iter().map(|(m, p)| (m.to_string(), p.to_string())))
        .collect();
    assert_eq!(documented, covered);
}

#[tokio::test]
async fn each_route_needs_exactly_its_scopes() {
    let e = world().await;
    let every = e.token("root", &ALL).await;
    for r in routes() {
        let what = format!("{} {}", r.method, r.uri);
        if r.needs == [&["admin"][..]] {
            // All the fine-grained scopes together are still not `admin`.
            e.forbidden(r.method, r.uri, &every, (r.body)()).await;
        } else {
            for group in r.needs {
                let rest: Vec<&str> = ALL.iter().copied().filter(|s| !group.contains(s)).collect();
                let t = e.token("root", &rest).await;
                let s = e.status(r.method, r.uri, &t, (r.body)()).await;
                assert_eq!(s, StatusCode::FORBIDDEN, "{what} without {group:?}");
            }
        }
        let first: Vec<&str> = r.needs.iter().map(|g| g[0]).collect();
        for (i, group) in r.needs.iter().enumerate() {
            for choice in group.iter() {
                let mut enough = first.clone();
                enough[i] = choice;
                let t = e.token("root", &enough).await;
                let s = e.status(r.method, r.uri, &t, (r.body)()).await;
                assert!(
                    s != StatusCode::FORBIDDEN && s != StatusCode::UNAUTHORIZED,
                    "{what} with {enough:?}: {s}"
                );
            }
        }
        let (s, _) = e.send(r.method, r.uri, None, (r.body)()).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{what} anonymously");
    }
}

#[tokio::test]
async fn each_route_is_open_to_its_roles_only() {
    let e = world().await;
    for role in ROLES {
        // An `admin` token narrows nothing, so only the role decides.
        let auth = e.token(name_for(role), &["admin"]).await;
        for r in routes() {
            let what = format!("{role}: {} {}", r.method, r.uri);
            let (s, v) = e.send(r.method, r.uri, Some(&auth), (r.body)()).await;
            if r.roles.contains(&role) {
                assert!(
                    s != StatusCode::FORBIDDEN && s != StatusCode::UNAUTHORIZED,
                    "{what}: {s} {v}"
                );
            } else {
                assert_eq!(s, StatusCode::FORBIDDEN, "{what}: {v}");
            }
        }
    }
}

#[tokio::test]
async fn managers_do_their_work_over_rest() {
    let e = world().await;
    let sys = login("system_manager");
    e.ok(
        "POST",
        "/api/admin/repos",
        &sys,
        json!({ "name": "c", "format": "raw", "kind": "hosted" }),
    )
    .await;
    e.ok(
        "PUT",
        "/api/admin/repos/c",
        &sys,
        json!({ "anonymousRead": true }),
    )
    .await;
    // Read, write and delete in every repository.
    e.ok("PUT", "/repository/c/x", &sys, json!("x")).await;
    e.ok("GET", "/repository/a/f.txt", &sys, none()).await;
    e.ok("DELETE", "/repository/c/x", &sys, none()).await;
    e.ok("DELETE", "/api/admin/repos/c", &sys, none()).await;

    let um = login("user_manager");
    let new = json!({ "username": "dev", "password": password_of("dev"), "role": "deployer" });
    e.ok("POST", "/api/admin/users", &um, new).await;
    e.ok(
        "PUT",
        "/api/admin/users/dev/permissions/a",
        &um,
        json!({ "perm": "read" }),
    )
    .await;
    e.forbidden("PUT", "/repository/a/x", &login("dev"), json!("x"))
        .await;
    e.ok("DELETE", "/api/admin/users/dev/permissions/a", &um, none())
        .await;
    e.ok("PUT", "/repository/a/x", &login("dev"), json!("x"))
        .await;
    e.ok(
        "PUT",
        "/api/admin/users/dev",
        &um,
        json!({ "role": "reader", "password": "changed-password" }),
    )
    .await;
    assert_eq!(e.role_of("dev").await.as_deref(), Some("reader"));
    let made = e
        .ok(
            "POST",
            "/api/admin/users/dev/tokens",
            &um,
            json!({ "name": "ci", "scopes": ["read", "repo:a:write"] }),
        )
        .await;
    assert_eq!(made["scopes"], "read,repo:a:write");
    let id = made["id"].as_i64().unwrap();
    e.ok(
        "DELETE",
        &format!("/api/admin/users/dev/tokens/{id}"),
        &um,
        none(),
    )
    .await;
    e.ok("DELETE", "/api/admin/users/dev", &um, none()).await;
    // Reading is what a user manager has in repositories.
    e.ok("GET", "/repository/a/f.txt", &um, none()).await;
    e.forbidden("PUT", "/repository/a/y", &um, json!("y")).await;
}

#[tokio::test]
async fn a_user_manager_cannot_touch_privileged_accounts_or_raise_itself() {
    let e = world().await;
    let um = login("user_manager");
    for role in ["admin", "system_manager", "user_manager"] {
        let new = json!({ "username": "x", "password": "long-enough-1", "role": role });
        e.forbidden("POST", "/api/admin/users", &um, new).await;
        assert_eq!(e.role_of("x").await, None);
        // Nobody gets promoted into those roles either.
        e.forbidden(
            "PUT",
            "/api/admin/users/reader",
            &um,
            json!({ "role": role }),
        )
        .await;
    }
    for target in ["root", "system_manager", "admin"] {
        let user = format!("/api/admin/users/{target}");
        for change in [
            json!({ "password": "taken-over-1" }),
            json!({ "role": "reader" }),
            json!({}),
        ] {
            e.forbidden("PUT", &user, &um, change).await;
        }
        e.forbidden("DELETE", &user, &um, none()).await;
        e.forbidden(
            "PUT",
            &format!("{user}/permissions/a"),
            &um,
            json!({ "perm": "read" }),
        )
        .await;
        e.forbidden("DELETE", &format!("{user}/permissions/a"), &um, none())
            .await;
        e.forbidden(
            "POST",
            &format!("{user}/tokens"),
            &um,
            json!({ "name": "mine", "scopes": ["read"] }),
        )
        .await;
        // Listing is reading; revoking is not.
        e.ok("GET", &format!("{user}/tokens"), &um, none()).await;
    }
    let root_token = e.token("root", &["admin"]).await;
    let tokens = e
        .ok("GET", "/api/admin/users/root/tokens", &um, none())
        .await;
    let id = tokens[0]["id"].as_i64().unwrap();
    e.forbidden(
        "DELETE",
        &format!("/api/admin/users/root/tokens/{id}"),
        &um,
        none(),
    )
    .await;
    // Naming another user in the path does not reach the token.
    let s = e
        .status(
            "DELETE",
            &format!("/api/admin/users/reader/tokens/{id}"),
            &um,
            none(),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    e.ok("GET", "/api/admin/users", &root_token, none()).await;
    e.ok("GET", "/api/admin/users", &login("root"), none())
        .await;

    // Itself: no new role, no grants, no way around through its own account.
    let own = "/api/admin/users/user_manager";
    for change in [
        json!({ "role": "admin" }),
        json!({ "role": "system_manager" }),
        json!({ "role": "deployer" }),
    ] {
        e.forbidden("PUT", own, &um, change).await;
    }
    e.forbidden(
        "PUT",
        &format!("{own}/permissions/a"),
        &um,
        json!({ "perm": "write" }),
    )
    .await;
    e.forbidden("DELETE", own, &um, none()).await;
    assert_eq!(
        e.role_of("user_manager").await.as_deref(),
        Some("user_manager")
    );
    // Management scopes on someone else's token would wake up if that user
    // were promoted later.
    for scope in [
        "admin",
        "user:edit",
        "system:edit",
        "repo:edit",
        "repo:a:edit",
    ] {
        e.forbidden(
            "POST",
            "/api/admin/users/reader/tokens",
            &um,
            json!({ "name": "later", "scopes": [scope] }),
        )
        .await;
    }
    // Its own tokens it may manage, and a password login may change its own password.
    let made = e
        .ok(
            "POST",
            &format!("{own}/tokens"),
            &um,
            json!({ "name": "me", "scopes": ["user:read"] }),
        )
        .await;
    let me = format!("Bearer {}", made["token"].as_str().unwrap());
    e.ok("GET", "/api/admin/users", &me, none()).await;
    e.ok("PUT", own, &um, json!({ "password": "user_manager-new-1" }))
        .await;
}

#[tokio::test]
async fn a_system_manager_cannot_change_users_or_reach_server_files() {
    let e = world().await;
    let sys = login("system_manager");
    let data = e.dir.path().display().to_string();
    e.forbidden(
        "POST",
        "/api/admin/repos/a/import",
        &sys,
        json!({ "path": data }),
    )
    .await;
    e.forbidden(
        "POST",
        "/api/admin/bundles/import",
        &sys,
        json!({ "path": format!("{data}/x.tar") }),
    )
    .await;
    // Nor with a token that carries every fine-grained scope.
    let every = e.token("root", &ALL).await;
    e.forbidden(
        "POST",
        "/api/admin/repos/a/import",
        &every,
        json!({ "path": data }),
    )
    .await;
    let user = "/api/admin/users/system_manager";
    e.forbidden("PUT", user, &sys, json!({ "role": "admin" }))
        .await;
    e.forbidden(
        "POST",
        &format!("{user}/tokens"),
        &sys,
        json!({ "name": "n", "scopes": ["read"] }),
    )
    .await;
    assert_eq!(
        e.role_of("system_manager").await.as_deref(),
        Some("system_manager")
    );
}

#[tokio::test]
async fn a_token_cannot_make_a_wider_one() {
    let e = world().await;
    let make = |scopes: &[&str]| json!({ "name": "child", "scopes": scopes });
    let cases: &[(&[&str], &[&str], bool)] = &[
        (&["read"], &["read"], true),
        (&["read"], &["write"], false),
        (&["read"], &["read", "write"], false),
        (&["read"], &["user:read"], false),
        (&["read"], &["repo:a:read"], true),
        (&["read"], &["repo:a:write"], false),
        (&["write"], &["read"], false),
        (&["write"], &["repo:a:write"], true),
        (&["write"], &["admin"], false),
        (&["admin"], &["admin"], true),
        (
            &["admin"],
            &["repo:edit", "repo:a:edit", "system:edit"],
            true,
        ),
        (&ALL, &["admin"], false),
        (&["repo:edit"], &["repo:a:edit"], true),
        (&["repo:a:edit"], &["repo:edit"], false),
        (&["repo:a:edit"], &["repo:b:edit"], false),
        (&["repo:a:read"], &["repo:a:read"], true),
        (&["repo:a:read"], &["read"], false),
        (&["repo:a:read"], &["repo:b:read"], false),
        (&["repo:a:read"], &["repo:a:write"], false),
        (&["user:edit"], &["user:edit"], true),
        (&["user:edit"], &["user:create"], false),
    ];
    for (own, asked, allowed) in cases {
        let t = e.token("root", own).await;
        let want = if *allowed {
            StatusCode::CREATED
        } else {
            StatusCode::FORBIDDEN
        };
        let s = e.status("POST", "/api/admin/tokens", &t, make(asked)).await;
        assert_eq!(s, want, "{own:?} making {asked:?}");
    }
    // The admin route holds tokens to the same rule.
    let t = e.token("root", &["user:edit", "read"]).await;
    let uri = "/api/admin/users/reader/tokens";
    e.ok("POST", uri, &t, make(&["read"])).await;
    for wide in [&["write"][..], &["admin"], &["repo:a:write"]] {
        e.forbidden("POST", uri, &t, make(wide)).await;
        e.forbidden("POST", "/api/admin/users/root/tokens", &t, make(wide))
            .await;
    }
    // A password login has no ceiling of its own: the role is the ceiling.
    e.ok(
        "POST",
        "/api/admin/tokens",
        &login("reader"),
        make(&["admin"]),
    )
    .await;
}

#[tokio::test]
async fn a_token_cannot_hand_out_more_than_it_reaches_through_accounts() {
    let e = world().await;
    let um = e
        .token("root", &["user:read", "user:create", "user:edit", "read"])
        .await;
    let new = |name: &str, role: &str| json!({ "username": name, "password": "long-enough-1", "role": role });
    e.ok("POST", "/api/admin/users", &um, new("r1", "reader"))
        .await;
    for role in ["deployer", "system_manager", "user_manager", "admin"] {
        e.forbidden("POST", "/api/admin/users", &um, new("up", role))
            .await;
        e.forbidden("PUT", "/api/admin/users/r1", &um, json!({ "role": role }))
            .await;
    }
    // Logging in with a password has no ceiling, so setting one is handing out the account.
    for target in ["root", "deployer", "system_manager", "user_manager"] {
        e.forbidden(
            "PUT",
            &format!("/api/admin/users/{target}"),
            &um,
            json!({ "password": "taken-over-1" }),
        )
        .await;
    }
    e.ok(
        "PUT",
        "/api/admin/users/r1",
        &um,
        json!({ "password": "long-enough-2" }),
    )
    .await;
    // Grants count too.
    let grant = "/api/admin/users/r1/permissions/a";
    e.forbidden("PUT", grant, &um, json!({ "perm": "write" }))
        .await;
    e.forbidden("PUT", grant, &um, json!({ "perm": "admin" }))
        .await;
    e.ok("PUT", grant, &um, json!({ "perm": "read" })).await;
    e.ok("PUT", grant, &e.admin, json!({ "perm": "write" }))
        .await;
    e.forbidden(
        "PUT",
        "/api/admin/users/r1",
        &um,
        json!({ "password": "long-enough-3" }),
    )
    .await;
    // Revoking a grant that holds a deployer to reading would give writing back.
    e.ok(
        "PUT",
        "/api/admin/users/deployer/permissions/a",
        &e.admin,
        json!({ "perm": "read" }),
    )
    .await;
    e.forbidden(
        "DELETE",
        "/api/admin/users/deployer/permissions/a",
        &um,
        none(),
    )
    .await;
    // A repo-bound write scope reaches exactly that repository's grant.
    let bound = e
        .token("root", &["user:edit", "read", "repo:b:write"])
        .await;
    e.ok(
        "PUT",
        "/api/admin/users/reader/permissions/b",
        &bound,
        json!({ "perm": "write" }),
    )
    .await;
    e.forbidden(
        "PUT",
        "/api/admin/users/reader/permissions/a",
        &bound,
        json!({ "perm": "write" }),
    )
    .await;
}

/// Whoever sets an address receives its reset mails, so it is handed out like
/// the password.
#[tokio::test]
async fn an_email_address_is_handed_out_like_the_password() {
    let e = world().await;
    e.make_user("root2", "admin").await;
    let mail = |a: &str| json!({ "email": a });
    // The role may not manage these accounts.
    for target in ["root2", "system_manager"] {
        e.forbidden(
            "PUT",
            &format!("/api/admin/users/{target}"),
            &login("user_manager"),
            mail("eve@example.com"),
        )
        .await;
    }
    // A token reaches only what its scopes reach: `deployer` can write.
    let reading = e.token("root", &["user:create", "user:edit", "read"]).await;
    for target in ["root2", "deployer"] {
        e.forbidden(
            "PUT",
            &format!("/api/admin/users/{target}"),
            &reading,
            mail("eve@example.com"),
        )
        .await;
    }
    e.ok(
        "PUT",
        "/api/admin/users/reader",
        &reading,
        mail("reader@example.com"),
    )
    .await;
    let writing = e.token("root", &["user:edit", "read", "write"]).await;
    e.ok(
        "PUT",
        "/api/admin/users/deployer",
        &writing,
        mail("deployer@example.com"),
    )
    .await;
    // A password login sets its own address; its token does not.
    let own = "/api/admin/users/user_manager";
    e.ok("PUT", own, &login("user_manager"), mail("um@example.com"))
        .await;
    let token = e.token("user_manager", &["user:edit", "read"]).await;
    e.forbidden("PUT", own, &token, mail("other@example.com"))
        .await;
}

#[tokio::test]
async fn repository_scopes_stay_in_their_repository() {
    let e = world().await;
    let read_a = e.token("root", &["repo:a:read"]).await;
    e.ok("GET", "/repository/a/f.txt", &read_a, none()).await;
    e.forbidden("GET", "/repository/b/f.txt", &read_a, none())
        .await;
    e.forbidden("PUT", "/repository/a/x", &read_a, json!("x"))
        .await;
    let write_b = e.token("deployer", &["repo:b:write"]).await;
    e.ok("PUT", "/repository/b/x", &write_b, json!("x")).await;
    e.forbidden("PUT", "/repository/a/x", &write_b, json!("x"))
        .await;
    // As `write` never included reading.
    e.forbidden("GET", "/repository/b/f.txt", &write_b, none())
        .await;
    // A scope is a ceiling: the owner still needs the right.
    let hopeful = e.token("reader", &["repo:a:write", "repo:a:edit"]).await;
    e.forbidden("PUT", "/repository/a/x", &hopeful, json!("x"))
        .await;
    e.forbidden("PUT", "/api/admin/repos/a", &hopeful, json!({}))
        .await;

    let edit_a = e
        .token("system_manager", &["repo:a:edit", "repo:a:write"])
        .await;
    e.ok("PUT", "/api/admin/repos/a", &edit_a, json!({})).await;
    e.ok("GET", "/api/admin/repos/a", &edit_a, none()).await;
    e.ok(
        "DELETE",
        "/api/admin/repos/a/assets?path=f.txt",
        &edit_a,
        none(),
    )
    .await;
    e.forbidden("PUT", "/api/admin/repos/b", &edit_a, json!({}))
        .await;
    e.forbidden("GET", "/api/admin/repos/b", &edit_a, none())
        .await;
    e.forbidden("GET", "/api/admin/repos", &edit_a, none())
        .await;
    e.forbidden("DELETE", "/api/admin/repos/a", &edit_a, none())
        .await;
    e.forbidden(
        "DELETE",
        "/api/admin/repos/b/assets?path=f.txt",
        &edit_a,
        none(),
    )
    .await;
    e.forbidden(
        "POST",
        "/api/admin/repos",
        &edit_a,
        json!({ "name": "c", "format": "raw", "kind": "hosted" }),
    )
    .await;
    // The upload store is shared; what goes into a repository is what is checked.
    let s = e
        .status("POST", "/api/admin/uploads", &edit_a, json!("not a zip"))
        .await;
    assert_eq!(s, StatusCode::CREATED);
    e.forbidden(
        "POST",
        "/api/admin/uploads/none/register",
        &edit_a,
        json!({ "repo": "b", "as": "path", "path": "f.txt" }),
    )
    .await;
}

#[tokio::test]
async fn a_group_cannot_be_used_to_reach_repositories_outside_the_scopes() {
    let e = world().await;
    e.ok(
        "POST",
        "/api/admin/repos",
        &e.admin,
        json!({ "name": "g", "format": "raw", "kind": "group", "settings": { "group": { "members": ["a"] } } }),
    )
    .await;
    let t = e
        .token(
            "system_manager",
            &["repo:g:edit", "repo:g:read", "repo:a:read"],
        )
        .await;
    let members = |m: &[&str]| json!({ "group": { "members": m }, "anonymousRead": true });
    e.forbidden("PUT", "/api/admin/repos/g", &t, members(&["a", "b"]))
        .await;
    e.ok("PUT", "/api/admin/repos/g", &t, members(&["a"])).await;
    // A nested group counts with everything it reaches.
    e.ok(
        "POST",
        "/api/admin/repos",
        &e.admin,
        json!({ "name": "inner", "format": "raw", "kind": "group", "settings": { "group": { "members": ["b"] } } }),
    )
    .await;
    let nested = e
        .token("system_manager", &["repo:create", "repo:inner:read"])
        .await;
    let outer = json!({ "name": "outer", "format": "raw", "kind": "group", "settings": { "group": { "members": ["inner"] }, "anonymousRead": true } });
    e.forbidden("POST", "/api/admin/repos", &nested, outer.clone())
        .await;
    e.ok("POST", "/api/admin/repos", &login("system_manager"), outer)
        .await;
}

#[tokio::test]
async fn repository_scopes_end_with_their_repository() {
    let e = world().await;
    let t = e.token("deployer", &["repo:a:read", "repo:a:write"]).await;
    let listed = |v: Value| v[0]["scopes"].clone();
    let before = e
        .ok("GET", "/api/admin/users/deployer/tokens", &e.admin, none())
        .await;
    assert_eq!(listed(before), json!(["repo:a:read", "repo:a:write"]));
    e.ok("DELETE", "/api/admin/repos/a", &e.admin, none()).await;
    e.make_repo("a").await;
    e.forbidden("PUT", "/repository/a/x", &t, json!("x")).await;
    e.forbidden("GET", "/repository/a/x", &t, none()).await;
    let after = e
        .ok("GET", "/api/admin/users/deployer/tokens", &e.admin, none())
        .await;
    assert_eq!(listed(after), json!([]));
}

/// A cleanup schedule deletes files later, so setting one takes `write` as
/// running the cleanup does.
#[tokio::test]
async fn scheduling_a_cleanup_takes_the_write_scope() {
    let e = world().await;
    let proxy = json!({ "url": "http://127.0.0.1:9/" });
    e.ok(
        "POST",
        "/api/admin/repos",
        &e.admin,
        json!({ "name": "p", "format": "raw", "kind": "proxy", "settings": { "proxy": proxy } }),
    )
    .await;
    let edit = e.token("system_manager", &["repo:p:edit"]).await;
    let both = e
        .token("system_manager", &["repo:p:edit", "repo:p:write"])
        .await;
    let plan = json!({ "proxy": proxy, "cleanup": { "unusedDays": 1, "every": "1h" } });
    let uri = "/api/admin/repos/p";
    e.forbidden("PUT", uri, &edit, plan.clone()).await;
    e.ok("PUT", uri, &both, plan.clone()).await;
    // Keeping the policy as it is, or dropping it, deletes nothing new.
    let mut kept = plan;
    kept["anonymousRead"] = json!(true);
    e.ok("PUT", uri, &edit, kept).await;
    e.ok("PUT", uri, &edit, json!({ "proxy": proxy })).await;
}

#[tokio::test]
async fn detaching_a_deleted_repository_needs_edit_rights_too() {
    let e = world().await;
    let delete = e.token("system_manager", &["repo:delete"]).await;
    e.forbidden("DELETE", "/api/admin/repos/a?detach=true", &delete, Value::Null)
        .await;
}

#[tokio::test]
async fn a_scope_of_a_deleted_repository_opens_nothing() {
    let e = world().await;
    let t = e.token("system_manager", &["repo:a:edit"]).await;
    e.ok("DELETE", "/api/admin/repos/a", &e.admin, none()).await;
    e.forbidden("POST", "/api/admin/uploads", &t, json!("not a zip"))
        .await;
}

#[tokio::test]
async fn unknown_scopes_are_refused() {
    let e = world().await;
    for scope in [
        "root",
        "repo",
        "repo:",
        "repo:ghost:read",
        "repo:a:delete",
        "repo:a",
        "repo#1:read",
        "user:all",
        "",
    ] {
        let s = e
            .status(
                "POST",
                "/api/admin/users/reader/tokens",
                &e.admin,
                json!({ "name": "n", "scopes": [scope] }),
            )
            .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{scope:?}");
    }
    // Stored order is the canonical one, whatever order was asked.
    let made = e
        .ok(
            "POST",
            "/api/admin/users/root/tokens",
            &e.admin,
            json!({ "name": "n", "scopes": ["system:read", "repo:b:read", "write, read", "read"] }),
        )
        .await;
    assert_eq!(made["scopes"], "read,write,system:read,repo:b:read");
}

/// What the broad `read`, `write` and `admin` scopes allow, written out:
/// nothing may be added or taken away.
#[tokio::test]
async fn broad_scopes_keep_exactly_their_rights() {
    let e = world().await;
    for owner in ["root", "deployer", "reader"] {
        for stored in ["read", "write", "admin", "read,write", "read,write,admin"] {
            let t = e.stored_token(owner, stored).await;
            let has = |s: &str| stored.split(',').any(|x| x == s || x == "admin");
            let who = format!("{owner} with {stored}");
            let expect = |ok: bool| if ok { "allowed" } else { "refused" };
            let seen = |s: StatusCode| expect(s != StatusCode::FORBIDDEN);

            let read = e.status("GET", "/repository/a/f.txt", &t, none()).await;
            assert_eq!(seen(read), expect(has("read")), "{who}: read");
            let write = e.status("PUT", "/repository/a/w", &t, json!("w")).await;
            let may_write = has("write") && owner != "reader";
            assert_eq!(seen(write), expect(may_write), "{who}: write");

            let admin = owner == "root" && stored.contains("admin");
            for r in routes() {
                let s = e.status(r.method, r.uri, &t, (r.body)()).await;
                assert_eq!(seen(s), expect(admin), "{who}: {} {}", r.method, r.uri);
            }
            let metrics = e.status("GET", "/metrics", &t, none()).await;
            assert_eq!(seen(metrics), expect(owner == "root"), "{who}: metrics");
            for asked in ["read", "write", "admin"] {
                let s = e
                    .status(
                        "POST",
                        "/api/admin/tokens",
                        &t,
                        json!({ "name": "c", "scopes": [asked] }),
                    )
                    .await;
                assert_eq!(seen(s), expect(has(asked)), "{who}: make {asked}");
            }
        }
    }
}

#[tokio::test]
async fn metrics_open_to_admins_and_system_readers() {
    let e = world().await;
    for (auth, ok) in [
        (login("system_manager"), true),
        (e.token("system_manager", &["system:read"]).await, true),
        (e.token("system_manager", &["read", "write"]).await, false),
        (login("user_manager"), false),
        (e.token("root", &["read"]).await, true),
        (e.token("deployer", &["admin"]).await, false),
    ] {
        let s = e.status("GET", "/metrics", &auth, none()).await;
        assert_eq!(s != StatusCode::FORBIDDEN, ok);
    }
}

#[tokio::test]
async fn new_roles_log_in_to_npm_and_the_registry_but_not_the_console() {
    let e = world().await;
    for role in ["system_manager", "user_manager"] {
        let s = e
            .status(
                "POST",
                "/api/admin/login",
                "",
                json!({ "username": role, "password": password_of(role) }),
            )
            .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{role}");
    }
    e.ok(
        "POST",
        "/api/admin/repos",
        &e.admin,
        json!({ "name": "d", "format": "docker", "kind": "hosted" }),
    )
    .await;
    e.ok(
        "POST",
        "/api/admin/repos",
        &e.admin,
        json!({ "name": "n", "format": "npm", "kind": "hosted" }),
    )
    .await;
    // Push needs the repository's own write scope; pulling its read scope.
    for (scopes, push, pull) in [
        (&["repo:d:read", "repo:d:write"][..], true, true),
        (&["repo:d:read"], false, true),
        (&["repo:a:read", "repo:a:write"], false, false),
        (&["system:edit"], false, false),
    ] {
        let t = e.token("system_manager", scopes).await;
        let secret = t.strip_prefix("Bearer ").unwrap();
        let issued = e
            .ok(
                "GET",
                "/v2/token?scope=repository:d/app:pull,push",
                &basic("system_manager", secret),
                none(),
            )
            .await;
        let bearer = format!("Bearer {}", issued["token"].as_str().unwrap());
        let up = e
            .status("POST", "/v2/d/app/blobs/uploads/", &bearer, none())
            .await;
        assert_eq!(up == StatusCode::ACCEPTED, push, "{scopes:?} push: {up}");
        let tags = e
            .status("GET", "/v2/d/app/tags/list", &bearer, none())
            .await;
        assert_eq!(
            tags != StatusCode::FORBIDDEN,
            pull,
            "{scopes:?} pull: {tags}"
        );
    }
    let login = e
        .ok(
            "PUT",
            "/repository/n/-/user/org.couchdb.user:system_manager",
            "",
            json!({ "name": "system_manager", "password": password_of("system_manager") }),
        )
        .await;
    let token = format!("Bearer {}", login["token"].as_str().unwrap());
    // npm tokens stay `read,write`: no management even for a manager.
    e.ok("GET", "/repository/a/f.txt", &token, none()).await;
    e.forbidden("GET", "/api/admin/repos", &token, none()).await;
}

#[tokio::test]
async fn only_admins_give_a_repository_a_docker_domain() {
    let e = world().await;
    let manager = login("system_manager");
    let repo = |name: &str| {
        json!({ "name": name, "format": "docker", "kind": "hosted",
                "settings": { "docker": { "domain": "reg.test" } } })
    };
    let (s, v) = e
        .send("POST", "/api/admin/repos", Some(&manager), repo("d1"))
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = e
        .send("POST", "/api/admin/repos", Some(&e.admin), repo("d1"))
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    // Keeping or removing the domain stays with whoever edits the repository.
    for settings in [json!({ "docker": { "domain": "reg.test" } }), json!({})] {
        let (s, v) = e
            .send("PUT", "/api/admin/repos/d1", Some(&manager), settings)
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    let (s, v) = e
        .send(
            "PUT",
            "/api/admin/repos/d1",
            Some(&manager),
            json!({ "docker": { "domain": "other.test" } }),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
}
