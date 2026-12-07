//! Accounts: password rules, self-service, password reset by mail (against an
//! in-process fake SMTP server) and the first-administrator page.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use base64::Engine;
use goatgan_server::config::Config;
use goatgan_server::service::Service;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tower::ServiceExt;

/// The administrator most test servers start with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const BASE_URL: &str = "https://repo.example.com/goatgan";

// ---- a fake SMTP server ----

#[derive(Debug, Clone)]
struct Mail {
    /// `AUTH ...` line, if the client logged in.
    auth: Option<String>,
    from: String,
    to: Vec<String>,
    /// Headers and body as sent.
    raw: String,
}

impl Mail {
    /// The body with its transfer encoding undone.
    fn text(&self) -> String {
        let (head, body) = self.raw.split_once("\r\n\r\n").expect("headers and body");
        let head = head.to_ascii_lowercase();
        if head.contains("content-transfer-encoding: base64") {
            let packed: String = body.split_whitespace().collect();
            String::from_utf8(B64.decode(packed).unwrap()).unwrap()
        } else if head.contains("content-transfer-encoding: quoted-printable") {
            let joined = body.replace("=\r\n", "");
            let mut out = Vec::new();
            let b = joined.as_bytes();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'=' {
                    let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap();
                    out.push(u8::from_str_radix(hex, 16).unwrap());
                    i += 3;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            String::from_utf8(out).unwrap().replace("\r\n", "\n")
        } else {
            body.replace("\r\n", "\n")
        }
    }

    /// The token of the reset link, which must start with the base URL.
    fn token(&self) -> String {
        let text = self.text();
        let prefix = format!("{BASE_URL}/password-reset#token=");
        text.lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("no link in {text}"))
            .to_string()
    }
}

#[derive(Clone)]
struct Smtp {
    port: u16,
    mails: Arc<Mutex<Vec<Mail>>>,
}

impl Smtp {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mails = Arc::new(Mutex::new(Vec::new()));
        let store = mails.clone();
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                tokio::spawn(session(socket, store.clone()));
            }
        });
        Self { port, mails }
    }

    fn count(&self) -> usize {
        self.mails.lock().unwrap().len()
    }

    /// Waits for the `n`th mail (from 1).
    async fn mail(&self, n: usize) -> Mail {
        for _ in 0..500 {
            if let Some(m) = self.mails.lock().unwrap().get(n - 1) {
                return m.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("mail {n} did not arrive; have {}", self.count());
    }
}

async fn session(socket: tokio::net::TcpStream, store: Arc<Mutex<Vec<Mail>>>) {
    let (read, mut write) = socket.into_split();
    let mut lines = BufReader::new(read).lines();
    let mut mail = Mail {
        auth: None,
        from: String::new(),
        to: Vec::new(),
        raw: String::new(),
    };
    write.write_all(b"220 fake ESMTP\r\n").await.unwrap();
    while let Ok(Some(line)) = lines.next_line().await {
        let verb = line
            .split([' ', ':'])
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        let reply: &[u8] = match verb.as_str() {
            "EHLO" => b"250-fake\r\n250-AUTH PLAIN\r\n250 8BITMIME\r\n",
            "AUTH" => {
                mail.auth = Some(line.clone());
                b"235 ok\r\n"
            }
            "MAIL" => {
                mail.from = line.clone();
                b"250 ok\r\n"
            }
            "RCPT" => {
                mail.to.push(line.clone());
                b"250 ok\r\n"
            }
            "DATA" => {
                write.write_all(b"354 go\r\n").await.unwrap();
                while let Ok(Some(l)) = lines.next_line().await {
                    if l == "." {
                        break;
                    }
                    mail.raw.push_str(l.strip_prefix('.').unwrap_or(&l));
                    mail.raw.push_str("\r\n");
                }
                store.lock().unwrap().push(mail.clone());
                b"250 queued\r\n"
            }
            "QUIT" => {
                let _ = write.write_all(b"221 bye\r\n").await;
                return;
            }
            _ => b"250 ok\r\n",
        };
        if write.write_all(reply).await.is_err() {
            return;
        }
    }
}

// ---- the server under test ----

struct Env {
    app: axum::Router,
    svc: Arc<Service>,
    /// `admin`'s generated password; empty when nothing was generated.
    password: String,
    dir: tempfile::TempDir,
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    #[track_caller]
    fn want(self, status: u16) -> Self {
        assert_eq!(self.status.as_u16(), status, "{}", self.text());
        self
    }
}

/// Most tests start with `admin`; a `top` with this line starts with no user.
const NO_ADMIN: &str = "# no admin yet";

fn config(dir: &std::path::Path, top: &str) -> Config {
    let yaml = format!(
        "data: {{ dir: '{}' }}\n\
         network: {{ mode: offline, probeUrl: \"\" }}\n\
         repositories:\n  - {{ name: files, format: raw, kind: hosted }}\n\
         {top}\n",
        dir.display()
    );
    serde_yaml::from_str(&yaml).unwrap()
}

/// `server:` with the base URL, and `email:` pointing at the fake server.
fn with_mail(smtp: &Smtp) -> String {
    format!(
        "server: {{ baseUrl: \"{BASE_URL}\" }}\n\
         email: {{ host: 127.0.0.1, port: {}, encryption: none, from: \"Goatgan Repo <goatgan@example.com>\" }}",
        smtp.port
    )
}

async fn open(dir: tempfile::TempDir, top: &str) -> Env {
    let cfg = config(dir.path(), top);
    let svc = goatgan_server::build(&cfg).await.unwrap();
    let password = if top.contains(NO_ADMIN) || svc.db.count_users().await.unwrap() > 0 {
        String::new()
    } else {
        goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
            .await
            .unwrap();
        ADMIN_PASSWORD.to_string()
    };
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc.clone(), &cfg));
    Env {
        app,
        svc,
        password,
        dir,
    }
}

async fn setup(top: &str) -> Env {
    open(tempfile::tempdir().unwrap(), top).await
}

fn basic(user: &str, password: &str) -> String {
    format!("Basic {}", B64.encode(format!("{user}:{password}")))
}

impl Env {
    async fn send(
        &self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Reply {
        let mut req = Request::builder()
            .method(Method::from_bytes(method.as_bytes()).unwrap())
            .uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let body = match body {
            Some(v) => Body::from(v.to_string()),
            None => Body::empty(),
        };
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let (parts, body) = resp.into_parts();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: body.collect().await.unwrap().to_bytes().to_vec(),
        }
    }

    /// A request with an `Authorization` header.
    async fn auth(&self, method: &str, uri: &str, auth: &str, body: Option<Value>) -> Reply {
        self.send(method, uri, &[("authorization", auth)], body)
            .await
    }

    /// A request from one of the account pages: nobody logged in.
    async fn page_post(&self, uri: &str, body: Value) -> Reply {
        self.send("POST", uri, &[("x-requested-with", "goatgan")], Some(body))
            .await
    }

    fn admin(&self) -> String {
        basic("admin", &self.password)
    }

    async fn add_user(&self, user: Value) {
        self.auth("POST", "/api/admin/users", &self.admin(), Some(user))
            .await
            .want(201);
    }

    async fn dev(&self, email: &str) {
        self.add_user(json!({
            "username": "dev", "password": "dev-password", "role": "reader", "email": email,
        }))
        .await;
    }

    /// Whether the password logs this user in.
    async fn logs_in(&self, user: &str, password: &str) -> bool {
        let r = self
            .auth("GET", "/api/account", &basic(user, password), None)
            .await;
        match r.status.as_u16() {
            200 => true,
            401 => false,
            other => panic!("{other}: {}", r.text()),
        }
    }

    async fn token(&self, user: &str, scopes: &[&str]) -> String {
        let r = self
            .auth(
                "POST",
                &format!("/api/admin/users/{user}/tokens"),
                &self.admin(),
                Some(json!({ "name": "t", "scopes": scopes })),
            )
            .await
            .want(201);
        format!("Bearer {}", r.json()["token"].as_str().unwrap())
    }

    /// An admin's console session cookie.
    async fn session(&self, user: &str, password: &str) -> String {
        let r = self
            .page_post(
                "/api/admin/login",
                json!({ "username": user, "password": password }),
            )
            .await
            .want(200);
        let set = r.headers["set-cookie"].to_str().unwrap();
        set.split(';').next().unwrap().to_string()
    }

    async fn session_works(&self, cookie: &str) -> bool {
        let r = self
            .send("GET", "/api/admin/me", &[("cookie", cookie)], None)
            .await;
        r.status == StatusCode::OK
    }

    /// The one-time code the first start wrote.
    fn setup_code(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("setup.code"))
            .unwrap()
            .trim()
            .to_string()
    }

    /// The console's setup request as a browser at `origin` sends it.
    async fn setup_from(&self, origin: &str, body: &Value) -> Reply {
        let headers = [("x-requested-with", "goatgan"), ("origin", origin)];
        self.send("POST", "/api/setup", &headers, Some(body.clone()))
            .await
    }

    async fn ask_reset(&self, email: &str) -> Reply {
        self.page_post(
            "/api/account/password-reset/request",
            json!({ "email": email }),
        )
        .await
    }

    async fn check_reset(&self, token: &str) -> u16 {
        self.page_post(
            "/api/account/password-reset/check",
            json!({ "token": token }),
        )
        .await
        .status
        .as_u16()
    }

    async fn confirm_reset(&self, token: &str, password: &str) -> Reply {
        self.page_post(
            "/api/account/password-reset/confirm",
            json!({ "token": token, "password": password }),
        )
        .await
    }

    async fn db(&self) -> sqlx::SqlitePool {
        let options =
            sqlx::sqlite::SqliteConnectOptions::new().filename(self.dir.path().join("goatgan.db"));
        sqlx::SqlitePool::connect_with(options).await.unwrap()
    }

    async fn audit(&self) -> Vec<(String, String, String)> {
        self.svc
            .db
            .audit_page(100, None, &Default::default())
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.username, e.action, e.target))
            .collect()
    }
}

// ---- password rules ----

#[tokio::test]
async fn every_way_of_setting_a_password_uses_the_rules() {
    let smtp = Smtp::start().await;
    let rules = "security: { passwordRules: { minLength: 12, requireUppercase: true, requireNumber: true } }";
    let e = setup(&format!("{}\n{rules}", with_mail(&smtp))).await;
    const GOOD: &str = "Long-enough-1";
    const WEAK: &str = "long-enough-but-plain";
    const WHY: &str = "password must contain an uppercase letter, a number";

    let o = e
        .send("GET", "/api/account/options", &[], None)
        .await
        .want(200)
        .json();
    assert_eq!(o["passwordRules"]["minLength"], 12);
    assert_eq!(o["passwordRules"]["requireUppercase"], true);
    assert_eq!(o["passwordRules"]["requireSymbol"], false);

    // An admin creating a user, and changing a password.
    let new = |password: &str| json!({ "username": "dev", "password": password, "email": "dev@example.com" });
    let r = e
        .auth("POST", "/api/admin/users", &e.admin(), Some(new(WEAK)))
        .await
        .want(400);
    assert_eq!(r.json()["error"], WHY);
    e.add_user(new(GOOD)).await;
    let r = e
        .auth(
            "PUT",
            "/api/admin/users/dev",
            &e.admin(),
            Some(json!({ "password": WEAK, "displayName": "Not saved" })),
        )
        .await
        .want(400);
    assert_eq!(r.json()["error"], WHY);

    // The user.
    let dev = basic("dev", GOOD);
    let me = e
        .auth("GET", "/api/account", &dev, None)
        .await
        .want(200)
        .json();
    assert_eq!(me["displayName"], "", "a refused change writes nothing");
    let r = e
        .auth(
            "POST",
            "/api/account/password",
            &dev,
            Some(json!({ "currentPassword": GOOD, "newPassword": WEAK })),
        )
        .await
        .want(400);
    assert_eq!(r.json()["error"], WHY);

    // A reset link: the refused password does not use it up.
    e.ask_reset("dev@example.com").await.want(202);
    let token = smtp.mail(1).await.token();
    let r = e.confirm_reset(&token, "Sh0rt").await.want(400);
    assert_eq!(r.json()["error"], "password must be at least 12 characters");
    assert_eq!(e.check_reset(&token).await, 204);
    assert!(e.logs_in("dev", GOOD).await);
    e.confirm_reset(&token, "Another-good-1").await.want(204);
}

// ---- self-service ----

#[tokio::test]
async fn a_user_changes_their_own_details() {
    let e = setup("").await;
    e.dev("").await;
    e.add_user(
        json!({ "username": "other", "password": "other-password", "email": "taken@example.com" }),
    )
    .await;
    let dev = basic("dev", "dev-password");

    e.send("GET", "/api/account", &[], None).await.want(401);
    let me = e
        .auth("GET", "/api/account", &dev, None)
        .await
        .want(200)
        .json();
    assert_eq!(
        me,
        json!({ "username": "dev", "role": "reader", "displayName": "", "email": "" })
    );

    // The display name needs no password again; the address does.
    let put = |body: Value| e.auth("PUT", "/api/account", &dev, Some(body));
    let me = put(json!({ "displayName": "  김개발  " }))
        .await
        .want(200)
        .json();
    assert_eq!(me["displayName"], "김개발");
    let r = put(json!({ "email": "dev@example.com" })).await.want(400);
    assert!(r.text().contains("currentPassword"), "{}", r.text());
    put(json!({ "email": "dev@example.com", "currentPassword": "wrong" }))
        .await
        .want(403);
    let me = put(json!({ "email": "dev@example.com", "currentPassword": "dev-password" }))
        .await
        .want(200)
        .json();
    assert_eq!(me["email"], "dev@example.com");
    assert_eq!(me["displayName"], "김개발", "left out, so kept");
    // Sending the stored address back is not a change.
    put(json!({ "email": "dev@example.com", "displayName": "Dev" }))
        .await
        .want(200);

    put(json!({ "email": "not an address", "currentPassword": "dev-password" }))
        .await
        .want(400);
    put(json!({ "email": "Taken@Example.com", "currentPassword": "dev-password" }))
        .await
        .want(409);
    put(json!({ "displayName": "x".repeat(101) }))
        .await
        .want(400);
    put(json!({ "role": "admin" })).await.want(400);

    // Admins see and set the same details, with the same checks.
    let users = e
        .auth("GET", "/api/admin/users", &e.admin(), None)
        .await
        .want(200)
        .json();
    let row = users
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == "dev")
        .unwrap();
    assert_eq!(row["email"], "dev@example.com");
    assert_eq!(row["displayName"], "Dev");
    e.auth(
        "PUT",
        "/api/admin/users/dev",
        &e.admin(),
        Some(json!({ "email": "taken@example.com", "role": "deployer" })),
    )
    .await
    .want(409);
    let me = e
        .auth("GET", "/api/account", &dev, None)
        .await
        .want(200)
        .json();
    assert_eq!(me["role"], "reader", "a refused change writes nothing");
    e.auth(
        "PUT",
        "/api/admin/users/dev",
        &e.admin(),
        Some(json!({ "email": "" })),
    )
    .await
    .want(204);
    e.auth(
        "POST",
        "/api/admin/users",
        &e.admin(),
        Some(json!({ "username": "third", "password": "third-password", "email": "TAKEN@example.com" })),
    )
    .await
    .want(409);
    // Several accounts may have no address.
    e.add_user(json!({ "username": "third", "password": "third-password" }))
        .await;

    let audit = e.audit().await;
    assert!(audit.contains(&("dev".into(), "user.profile".into(), "dev: email".into())));
    assert!(
        audit.iter().all(|(_, _, t)| !t.contains("@example.com")),
        "{audit:?}"
    );
}

#[tokio::test]
async fn tokens_cannot_change_the_account() {
    let e = setup("").await;
    e.dev("dev@example.com").await;
    // Even a token with every scope, owned by an admin.
    let tokens = [
        e.token("dev", &["read", "write"]).await,
        e.token("admin", &["admin"]).await,
    ];
    for t in &tokens {
        e.auth("GET", "/api/account", t, None).await.want(200);
        let changes = [
            ("PUT", "/api/account", Some(json!({ "displayName": "x" }))),
            (
                "POST",
                "/api/account/password",
                Some(json!({ "currentPassword": "dev-password", "newPassword": "new-password" })),
            ),
            ("DELETE", "/api/account/tokens", None),
        ];
        for (m, uri, body) in changes {
            let r = e.auth(m, uri, t, body.clone()).await.want(403);
            assert!(r.text().contains("API token"), "{m} {uri}: {}", r.text());
        }
    }
    // The token in the Basic password field is still a token.
    let token = tokens[0].strip_prefix("Bearer ").unwrap();
    e.auth("DELETE", "/api/account/tokens", &basic("dev", token), None)
        .await
        .want(403);
    for (m, uri) in [
        ("PUT", "/api/account"),
        ("POST", "/api/account/password"),
        ("DELETE", "/api/account/tokens"),
    ] {
        e.send(m, uri, &[], None).await.want(401);
    }
    assert!(e.logs_in("dev", "dev-password").await);
    e.auth("GET", "/api/account", &tokens[0], None)
        .await
        .want(200);

    // Nor through the admin API, where an admin's token edits other users.
    let admin_token = &tokens[1];
    for body in [
        json!({ "password": "taken-over-password" }),
        json!({ "email": "eve@example.com" }),
        json!({ "displayName": "Eve" }),
    ] {
        let r = e
            .auth("PUT", "/api/admin/users/admin", admin_token, Some(body))
            .await
            .want(403);
        assert!(r.text().contains("API token"), "{}", r.text());
    }
    e.auth(
        "PUT",
        "/api/admin/users/dev",
        admin_token,
        Some(json!({ "email": "set-by-a-token@example.com" })),
    )
    .await
    .want(204);
    // With the password itself the admin API still edits one's own account.
    e.auth(
        "PUT",
        "/api/admin/users/admin",
        &e.admin(),
        Some(json!({ "displayName": "Root" })),
    )
    .await
    .want(204);
}

#[tokio::test]
async fn revoking_all_tokens_takes_only_the_callers() {
    let e = setup("").await;
    e.dev("").await;
    let mine = [
        e.token("dev", &["read"]).await,
        e.token("dev", &["read", "write"]).await,
    ];
    let admins = e.token("admin", &["read"]).await;
    let dev = basic("dev", "dev-password");

    let r = e
        .auth("DELETE", "/api/account/tokens", &dev, None)
        .await
        .want(200);
    assert_eq!(r.json(), json!({ "revoked": 2 }));
    for t in &mine {
        e.auth("GET", "/api/account", t, None).await.want(401);
    }
    e.auth("GET", "/api/account", &admins, None).await.want(200);
    let r = e
        .auth("DELETE", "/api/account/tokens", &dev, None)
        .await
        .want(200);
    assert_eq!(r.json(), json!({ "revoked": 0 }));
    assert!(e
        .audit()
        .await
        .contains(&("dev".into(), "token.revokeAll".into(), "dev: 2".into())));
}

#[tokio::test]
async fn changing_the_password_ends_sessions_but_not_tokens() {
    let e = setup("").await;
    let first = e.session("admin", &e.password).await;
    let second = e.session("admin", &e.password).await;
    let token = e.token("admin", &["read"]).await;
    let body = json!({ "currentPassword": e.password, "newPassword": "brand-new-password" });

    // With the session cookie: the console's CSRF header is needed.
    e.send(
        "POST",
        "/api/account/password",
        &[("cookie", &first)],
        Some(body.clone()),
    )
    .await
    .want(403);
    let with_cookie = [("cookie", first.as_str()), ("x-requested-with", "goatgan")];
    e.send(
        "POST",
        "/api/account/password",
        &with_cookie,
        Some(json!({ "currentPassword": "wrong", "newPassword": "brand-new-password" })),
    )
    .await
    .want(403);
    assert!(e.session_works(&second).await);
    e.send("POST", "/api/account/password", &with_cookie, Some(body))
        .await
        .want(204);

    assert!(!e.session_works(&first).await);
    assert!(!e.session_works(&second).await);
    assert!(!e.logs_in("admin", &e.password).await);
    assert!(e.logs_in("admin", "brand-new-password").await);
    e.auth("GET", "/api/account", &token, None).await.want(200);
}

#[tokio::test]
async fn guessing_the_current_password_is_throttled() {
    let e = setup("").await;
    let cookie = e.session("admin", &e.password).await;
    let headers = [("cookie", cookie.as_str()), ("x-requested-with", "goatgan")];
    let guess = || {
        e.send(
            "POST",
            "/api/account/password",
            &headers,
            Some(json!({ "currentPassword": "guess", "newPassword": "brand-new-password" })),
        )
    };
    for _ in 0..6 {
        guess().await.want(403);
    }
    let r = guess().await.want(429);
    assert!(r.headers.contains_key("retry-after"));
}

// ---- password reset by mail ----

#[tokio::test]
async fn a_reset_link_works_once_and_ends_sessions() {
    let smtp = Smtp::start().await;
    let e = setup(&with_mail(&smtp)).await;
    e.auth(
        "PUT",
        "/api/admin/users/admin",
        &e.admin(),
        Some(json!({ "email": "Root@Example.com" })),
    )
    .await
    .want(204);
    let session = e.session("admin", &e.password).await;
    let token_before = e.token("admin", &["read"]).await;

    // The request's own host headers do not shape the link.
    let r = e
        .send(
            "POST",
            "/api/account/password-reset/request",
            &[
                ("x-requested-with", "goatgan"),
                ("host", "evil.example"),
                ("x-forwarded-host", "evil.example"),
                ("x-forwarded-proto", "http"),
            ],
            Some(json!({ "email": "root@example.com" })),
        )
        .await
        .want(202);
    assert!(r.body.is_empty());
    let mail = smtp.mail(1).await;
    assert_eq!(mail.auth, None);
    assert!(mail.from.contains("<goatgan@example.com>"), "{}", mail.from);
    assert_eq!(mail.to.len(), 1);
    assert!(mail.to[0].contains("<Root@Example.com>"), "{:?}", mail.to);
    assert!(!mail.raw.contains("evil.example"), "{}", mail.raw);
    assert!(!mail.text().contains("evil.example"), "{}", mail.text());
    assert!(mail.text().contains("admin"), "{}", mail.text());
    let token = mail.token();
    assert!(token.len() >= 40, "{token}");

    // Only the hash is stored.
    let pool = e.db().await;
    let rows: Vec<(String,)> = sqlx::query_as("SELECT token_hash FROM password_resets")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(rows, vec![(goatgan_server::auth::hash_token(&token),)]);

    assert_eq!(e.check_reset(&token).await, 204);
    assert_eq!(e.check_reset("nonsense").await, 404);
    e.confirm_reset("nonsense", "brand-new-password")
        .await
        .want(404);
    assert!(e.session_works(&session).await);

    e.confirm_reset(&token, "brand-new-password")
        .await
        .want(204);
    assert!(!e.session_works(&session).await);
    assert!(!e.logs_in("admin", &e.password).await);
    assert!(e.logs_in("admin", "brand-new-password").await);
    e.auth("GET", "/api/account", &token_before, None)
        .await
        .want(200);

    assert_eq!(e.check_reset(&token).await, 404);
    e.confirm_reset(&token, "yet-another-password")
        .await
        .want(404);
    assert!(e.logs_in("admin", "brand-new-password").await);

    let audit = e.audit().await;
    assert!(audit.contains(&("admin".into(), "user.password.reset".into(), "admin".into())));
    assert!(audit.iter().all(|(_, _, t)| !t.contains(&token)));
}

#[tokio::test]
async fn the_answer_does_not_say_whether_an_account_exists() {
    let smtp = Smtp::start().await;
    let e = setup(&with_mail(&smtp)).await;
    e.dev("dev@example.com").await;

    let unknown = e.ask_reset("nobody@example.com").await;
    let known = e.ask_reset("dev@example.com").await;
    assert_eq!(unknown.status, StatusCode::ACCEPTED);
    assert_eq!(known.status, unknown.status);
    assert_eq!(known.headers, unknown.headers);
    assert_eq!(known.body, unknown.body);
    assert!(smtp.mail(1).await.to[0].contains("dev@example.com"));

    e.ask_reset("not an address").await.want(400);
    e.ask_reset("").await.want(400);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        smtp.count(),
        1,
        "only the account with the address got mail"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_link_used_by_many_requests_at_once_works_once() {
    let smtp = Smtp::start().await;
    let e = Arc::new(setup(&with_mail(&smtp)).await);
    e.dev("dev@example.com").await;
    e.ask_reset("dev@example.com").await.want(202);
    let token = smtp.mail(1).await.token();

    let tasks: Vec<_> = (0..6)
        .map(|i| {
            let (e, token) = (e.clone(), token.clone());
            tokio::spawn(async move {
                let password = format!("concurrent-{i}-password");
                let status = e.confirm_reset(&token, &password).await.status.as_u16();
                (password, status)
            })
        })
        .collect();
    let mut won = Vec::new();
    for t in tasks {
        let (password, status) = t.await.unwrap();
        match status {
            204 => won.push(password),
            404 => {}
            other => panic!("{other}"),
        }
    }
    assert_eq!(won.len(), 1, "{won:?}");
    assert!(e.logs_in("dev", &won[0]).await);
}

#[tokio::test]
async fn a_link_dies_with_age_and_with_what_it_was_made_for() {
    let smtp = Smtp::start().await;
    let e = setup(&with_mail(&smtp)).await;
    e.dev("dev@example.com").await;

    // Expiry: half an hour from now at the latest.
    e.ask_reset("dev@example.com").await.want(202);
    let token = smtp.mail(1).await.token();
    let pool = e.db().await;
    let (expires,): (i64,) = sqlx::query_as("SELECT expires_at FROM password_resets")
        .fetch_one(&pool)
        .await
        .unwrap();
    let left = expires - goatgan_server::db::now_unix();
    assert!((25 * 60..=30 * 60).contains(&left), "{left}");
    sqlx::query("UPDATE password_resets SET expires_at=?")
        .bind(goatgan_server::db::now_unix())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(e.check_reset(&token).await, 404);
    e.confirm_reset(&token, "brand-new-password")
        .await
        .want(404);
    assert!(e.logs_in("dev", "dev-password").await);

    // A new address.
    e.ask_reset("dev@example.com").await.want(202);
    let token = smtp.mail(2).await.token();
    e.auth(
        "PUT",
        "/api/admin/users/dev",
        &e.admin(),
        Some(json!({ "displayName": "Dev" })),
    )
    .await
    .want(204);
    assert_eq!(e.check_reset(&token).await, 204, "same address");
    e.auth(
        "PUT",
        "/api/admin/users/dev",
        &e.admin(),
        Some(json!({ "email": "new@example.com" })),
    )
    .await
    .want(204);
    assert_eq!(e.check_reset(&token).await, 404);

    // A password set by an admin.
    e.ask_reset("new@example.com").await.want(202);
    let token = smtp.mail(3).await.token();
    e.auth(
        "PUT",
        "/api/admin/users/dev",
        &e.admin(),
        Some(json!({ "password": "set-by-the-admin" })),
    )
    .await
    .want(204);
    assert_eq!(e.check_reset(&token).await, 404);

    // The user being deleted.
    e.add_user(
        json!({ "username": "gone", "password": "gone-password", "email": "gone@example.com" }),
    )
    .await;
    e.ask_reset("gone@example.com").await.want(202);
    let token = smtp.mail(4).await.token();
    e.auth("DELETE", "/api/admin/users/gone", &e.admin(), None)
        .await
        .want(204);
    assert_eq!(e.check_reset(&token).await, 404);
}

#[tokio::test]
async fn reset_requests_are_limited() {
    let smtp = Smtp::start().await;
    let e = setup(&with_mail(&smtp)).await;
    e.dev("dev@example.com").await;

    // One address: three mails, then the same answer without mail.
    for _ in 0..5 {
        e.ask_reset("dev@example.com").await.want(202);
    }
    smtp.mail(3).await;
    // One client: ten requests, whatever the address.
    for i in 5..10 {
        e.ask_reset(&format!("u{i}@example.com")).await.want(202);
    }
    for email in ["dev@example.com", "fresh@example.com"] {
        let r = e.ask_reset(email).await.want(429);
        assert_eq!(r.json()["code"], "throttled");
        let wait: u64 = r.headers["retry-after"].to_str().unwrap().parse().unwrap();
        assert!((1..=15 * 60).contains(&wait), "{wait}");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(smtp.count(), 3);
}

#[tokio::test]
async fn without_email_or_a_base_url_there_is_no_reset_by_mail() {
    let smtp = Smtp::start().await;
    let without_base = format!(
        "email: {{ host: 127.0.0.1, port: {}, encryption: none, from: goatgan@example.com }}",
        smtp.port
    );
    for top in ["", without_base.as_str()] {
        let e = setup(top).await;
        e.dev("dev@example.com").await;
        let o = e
            .send("GET", "/api/account/options", &[], None)
            .await
            .want(200)
            .json();
        assert_eq!(o["passwordReset"], false);
        let r = e.ask_reset("dev@example.com").await.want(404);
        assert!(r.text().contains("administrator"), "{}", r.text());
        assert_eq!(e.check_reset("x").await, 404);
        e.confirm_reset("x", "brand-new-password").await.want(404);
        // An admin still resets it, as before.
        e.auth(
            "PUT",
            "/api/admin/users/dev",
            &e.admin(),
            Some(json!({ "password": "set-by-the-admin" })),
        )
        .await
        .want(204);
        assert!(e.logs_in("dev", "set-by-the-admin").await);
    }
    assert_eq!(smtp.count(), 0);
}

#[tokio::test]
async fn smtp_credentials_are_used() {
    let smtp = Smtp::start().await;
    let top = format!(
        "server: {{ baseUrl: \"{BASE_URL}\" }}\n\
         email: {{ host: 127.0.0.1, port: {}, encryption: none, username: relay, password: s3cret, from: goatgan@example.com, replyTo: help@example.com }}",
        smtp.port
    );
    let e = setup(&top).await;
    e.dev("dev@example.com").await;
    e.ask_reset("dev@example.com").await.want(202);
    let mail = smtp.mail(1).await;
    let auth = mail.auth.as_deref().expect("AUTH");
    let sent = B64
        .decode(auth.strip_prefix("AUTH PLAIN ").expect(auth))
        .unwrap();
    assert_eq!(sent, b"\0relay\0s3cret");
    assert!(
        mail.raw.contains("Reply-To: help@example.com"),
        "{}",
        mail.raw
    );
}

#[tokio::test]
async fn public_account_posts_need_the_page_header() {
    let smtp = Smtp::start().await;
    let e = setup(&with_mail(&smtp)).await;
    for uri in [
        "/api/setup",
        "/api/account/password-reset/request",
        "/api/account/password-reset/check",
        "/api/account/password-reset/confirm",
    ] {
        // As a form on another site would send it.
        let r = e
            .send(
                "POST",
                uri,
                &[("content-type", "text/plain")],
                Some(json!({ "username": "eve", "password": "eve-password", "email": "e@example.com" })),
            )
            .await
            .want(403);
        assert!(r.text().contains("X-Requested-With"), "{uri}: {}", r.text());
    }
    assert_eq!(e.svc.db.count_users().await.unwrap(), 1);
}

/// A page on a name rebound to this server could send the header too.
#[tokio::test]
async fn setup_refuses_a_browser_on_another_name() {
    let top = format!("server: {{ baseUrl: \"{BASE_URL}\" }}\n{NO_ADMIN}");
    let e = setup(&top).await;
    let body =
        json!({ "setupCode": e.setup_code(), "username": "root", "password": "long-enough" });
    for origin in ["http://rebound.example:8081", "null"] {
        let r = e.setup_from(origin, &body).await.want(403);
        assert!(r.text().contains("server.baseUrl"), "{}", r.text());
    }
    assert_eq!(e.svc.db.count_users().await.unwrap(), 0);
    e.setup_from("https://repo.example.com", &body)
        .await
        .want(201);
}

#[tokio::test]
async fn bad_account_settings_stop_the_start() {
    for (top, names) in [
        (
            "email: { host: smtp.example.com, from: nobody }",
            "email.from",
        ),
        ("email: { from: goatgan@example.com }", "email.host"),
        ("security: { passwordRules: { minLength: 0 } }", "minLength"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let err = goatgan_server::build(&config(dir.path(), top))
            .await
            .err()
            .expect(top);
        assert!(format!("{err:#}").contains(names), "{err:#}");
    }
}

#[tokio::test]
async fn the_pages_are_served_closed_to_framing_and_scripts_from_elsewhere() {
    let e = setup("").await;
    for uri in ["/account", "/password-reset"] {
        let r = e.send("GET", uri, &[], None).await.want(200);
        let csp = r.headers["content-security-policy"].to_str().unwrap();
        assert!(csp.contains("default-src 'none'"), "{csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
        assert_eq!(r.headers["referrer-policy"], "no-referrer");
        assert_eq!(r.headers["cache-control"], "no-store");
        let html = r.text();
        assert!(!html.contains("{{"), "{uri}: a part was not filled in");
        assert!(html.contains("function onSubmit"), "{uri}");
        assert!(html.contains("button.danger"), "{uri}");
    }
}

// ---- the first administrator ----

#[tokio::test]
async fn an_admin_made_outside_the_console_shuts_setup() {
    let e = setup("").await;
    assert!(!e.password.is_empty());
    assert!(e.logs_in("admin", &e.password).await);
    assert!(!e.dir.path().join("setup.code").exists());
    let r = e.send("GET", "/api/setup", &[], None).await.want(200);
    assert_eq!(r.json()["open"], false);
    e.page_post(
        "/api/setup",
        json!({ "setupCode": "guess", "username": "eve", "password": "eve-password" }),
    )
    .await
    .want(404);
    assert_eq!(e.svc.db.count_users().await.unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_setup_code_makes_exactly_one_admin() {
    const TOP: &str = NO_ADMIN;
    let e = Arc::new(setup(TOP).await);
    assert!(e.password.is_empty());
    assert_eq!(e.svc.db.count_users().await.unwrap(), 0);
    let r = e.send("GET", "/api/setup", &[], None).await.want(200);
    assert_eq!(r.json()["open"], true);
    let code = e.setup_code();
    assert!(code.len() >= 20, "{code}");

    // A wrong or missing code creates nothing: these requests do not come
    // from the server's own machine.
    e.page_post(
        "/api/setup",
        json!({ "setupCode": "guess", "username": "eve", "password": "long-enough" }),
    )
    .await
    .want(403);
    e.page_post(
        "/api/setup",
        json!({ "username": "eve", "password": "long-enough" }),
    )
    .await
    .want(403);
    assert_eq!(r.json()["codeRequired"], true);
    // Nothing but the setup screen answers before the administrator exists.
    e.send("GET", "/api/browse/repos", &[], None)
        .await
        .want(503);
    // Refused input leaves setup open.
    for bad in [
        json!({ "setupCode": code, "username": "root", "password": "short" }),
        json!({ "setupCode": code, "username": "-root", "password": "long-enough" }),
        json!({ "setupCode": code, "username": "root", "password": "long-enough", "email": "nope" }),
        json!({ "setupCode": code, "username": "root", "password": "long-enough", "listen": "8081" }),
        json!({ "setupCode": code, "username": "root", "password": "long-enough", "baseUrl": "repo.example.com" }),
    ] {
        e.page_post("/api/setup", bad).await.want(400);
    }
    assert_eq!(e.svc.db.count_users().await.unwrap(), 0);

    let tasks: Vec<_> = (0..8)
        .map(|i| {
            let (e, code) = (e.clone(), code.clone());
            tokio::spawn(async move {
                let name = format!("root{i}");
                let r = e
                    .page_post(
                        "/api/setup",
                        json!({ "setupCode": code, "username": name, "password": "long-enough", "displayName": "Root", "email": "root@example.com", "baseUrl": "https://repo.example.com/" }),
                    )
                    .await;
                (name, r.status.as_u16())
            })
        })
        .collect();
    let mut won = Vec::new();
    for t in tasks {
        let (name, status) = t.await.unwrap();
        match status {
            201 => won.push(name),
            404 => {}
            other => panic!("{name}: {other}"),
        }
    }
    assert_eq!(won.len(), 1, "{won:?}");
    assert_eq!(e.svc.db.count_users().await.unwrap(), 1);
    // The address set on the setup screen is in effect and kept.
    let ep = e.svc.endpoint.get();
    assert_eq!(ep.base_url, "https://repo.example.com");
    assert!(ep.base_url_changed && !ep.base_url_guessed);
    assert_eq!(
        e.svc.db.server_setting("baseUrl").await.unwrap().as_deref(),
        Some("https://repo.example.com")
    );
    assert!(
        !e.dir.path().join("setup.code").exists(),
        "the code is spent"
    );

    let admin = basic(&won[0], "long-enough");
    let me = e
        .auth("GET", "/api/account", &admin, None)
        .await
        .want(200)
        .json();
    assert_eq!(me["role"], "admin");
    assert_eq!(me["displayName"], "Root");
    assert_eq!(me["email"], "root@example.com");
    e.auth("GET", "/api/admin/users", &admin, None)
        .await
        .want(200);
    let r = e.send("GET", "/api/setup", &[], None).await.want(200);
    assert_eq!(r.json()["open"], false);
    e.page_post(
        "/api/setup",
        json!({ "setupCode": code, "username": "late", "password": "long-enough" }),
    )
    .await
    .want(404);
    assert!(e.audit().await.contains(&(
        won[0].clone(),
        "user.create".into(),
        format!("{}: admin", won[0])
    )));

    // Still shut after a restart: no new code, and no admin is added.
    let Env { app, svc, dir, .. } = Arc::into_inner(e).unwrap();
    drop(app);
    svc.db.close().await;
    drop(svc);
    let e = open(dir, TOP).await;
    assert!(e.password.is_empty());
    assert!(!e.dir.path().join("setup.code").exists());
    assert_eq!(e.svc.db.count_users().await.unwrap(), 1);
    let r = e.send("GET", "/api/setup", &[], None).await.want(200);
    assert_eq!(r.json()["open"], false);
}

/// A restart before anyone used the code keeps the one the operator has.
#[tokio::test]
async fn the_setup_code_survives_a_restart() {
    const TOP: &str = NO_ADMIN;
    let e = setup(TOP).await;
    let code = e.setup_code();
    let Env { app, svc, dir, .. } = e;
    drop(app);
    svc.db.close().await;
    drop(svc);
    let e = open(dir, TOP).await;
    assert_eq!(e.setup_code(), code);
}

/// A same-machine proxy need not add a forwarding header; once it is in
/// `server.trustedProxies`, what it relays still needs the setup code.
#[tokio::test]
async fn a_trusted_proxy_on_this_machine_is_not_the_operator() {
    async fn code_required(top: &str) -> Value {
        let e = setup(top).await;
        let mut req = Request::get("/api/setup")
            .header("host", "localhost:8081")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                40000,
            ))));
        let resp = e.app.clone().oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<Value>(&body).unwrap()["codeRequired"].clone()
    }
    assert_eq!(code_required(NO_ADMIN).await, false);
    let behind_proxy = format!("{NO_ADMIN}\nserver: {{ trustedProxies: [\"127.0.0.1\"] }}");
    assert_eq!(code_required(&behind_proxy).await, true);
}

/// An operator who chose a password left nothing to claim on the web. The
/// binary, because the environment belongs to the whole process.
#[tokio::test]
async fn an_admin_password_in_the_environment_wins_over_web_setup() {
    let dir = tempfile::tempdir().unwrap();
    // A port that was free a moment ago.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let file = dir.path().join("goatgan.yaml");
    let yaml = [
        &format!("server: {{ listen: \"127.0.0.1:{port}\" }}"),
        "data: { dir: ./data }",
        "network: { mode: offline, probeUrl: \"\" }",
    ]
    .join("\n");
    std::fs::write(&file, yaml).unwrap();
    let log = dir.path().join("server.log");
    let out = std::fs::File::create(&log).unwrap();
    let mut server = tokio::process::Command::new(env!("CARGO_BIN_EXE_goatgan"))
        .arg("--config")
        .arg(&file)
        .env("GOATGAN_ADMIN_PASSWORD", "from-the-environment")
        .env_remove("GOATGAN_CONFIG")
        .env_remove("GOATGAN_DATA_DIR")
        .env_remove("GOATGAN_LISTEN")
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    let started = std::time::Instant::now();
    while client.get(format!("{base}/health")).send().await.is_err() {
        let exited = server.try_wait().unwrap();
        assert!(
            exited.is_none() && started.elapsed() < Duration::from_secs(60),
            "the server did not start ({exited:?}): {}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let setup = client
        .get(format!("{base}/api/setup"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let setup: Value = serde_json::from_str(&setup).unwrap();
    assert_eq!(setup["open"], false);
    let me = client
        .get(format!("{base}/api/account"))
        .header("authorization", basic("admin", "from-the-environment"))
        .send()
        .await
        .unwrap();
    assert_eq!(me.status().as_u16(), 200);
    assert!(!dir.path().join("data/setup.code").exists());
}

/// `GOATGAN_ADMIN_PASSWORD` follows `security.passwordRules` like any other
/// password: a server asked to create `admin` with a weaker one does not start.
#[tokio::test]
async fn an_environment_password_breaking_the_rules_stops_startup() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("goatgan.yaml");
    let yaml = [
        "server: { listen: \"127.0.0.1:0\" }",
        "data: { dir: ./data }",
        "network: { mode: offline, probeUrl: \"\" }",
        "security: { passwordRules: { minLength: 20 } }",
    ]
    .join("\n");
    std::fs::write(&file, yaml).unwrap();
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_goatgan"))
        .arg("--config")
        .arg(&file)
        .env("GOATGAN_ADMIN_PASSWORD", "too-short")
        .env_remove("GOATGAN_CONFIG")
        .env_remove("GOATGAN_DATA_DIR")
        .env_remove("GOATGAN_LISTEN")
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(60), out)
        .await
        .expect("the server kept running")
        .unwrap();
    assert!(!out.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("GOATGAN_ADMIN_PASSWORD"), "{text}");
}
