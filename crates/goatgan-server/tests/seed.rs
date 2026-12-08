//! Seeding (`goatgan seed`, `POST /api/admin/seed`): everything in the file is
//! made once, names that exist are skipped, and a file with problems makes
//! nothing.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use goatgan_server::config::Config;
use goatgan_server::ops::seed::{self, Source};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

const ADMIN_PASSWORD: &str = "Admin-password-1";

async fn service(
    dir: &std::path::Path,
) -> (std::sync::Arc<goatgan_server::service::Service>, Config) {
    let yaml = format!(
        "data: {{ dir: '{}' }}\nnetwork: {{ mode: offline }}\n\
         repositories:\n  - {{ name: from-config, format: raw, kind: hosted }}\n",
        dir.display()
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    (svc, cfg)
}

const SEED: &str = r#"
repositories:
  - { name: libs, format: maven2, kind: hosted }
  - { name: central, format: maven2, kind: proxy, proxy: { url: "https://repo1.maven.org/maven2/" } }
  - { name: public, format: maven2, kind: group, group: { members: [libs, central] } }
users:
  - name: ci
    role: deployer
    password: { env: SEED_TEST_CI_PASSWORD }
    permissions: { libs: write, central: read }
tokens:
  - { user: ci, name: nightly, scopes: [read, "repo:libs:write"], expiresInDays: 30 }
"#;

fn outcomes(r: &seed::Report) -> Vec<(String, String)> {
    r.items
        .iter()
        .map(|i| (format!("{} {}", i.kind, i.name), i.outcome.to_string()))
        .collect()
}

#[tokio::test]
async fn seeds_once_then_skips() {
    std::env::set_var("SEED_TEST_CI_PASSWORD", "Ci-password-123");
    let dir = tempfile::tempdir().unwrap();
    let (svc, _) = service(dir.path()).await;
    // The configuration's repositories went through the same code.
    assert!(svc.repo("from-config").is_some());
    let by = seed::system_principal("cli");

    let dry = seed::run(&svc, seed::parse(SEED).unwrap(), Source::Cli, &by, true)
        .await
        .unwrap();
    assert!(
        dry.items.iter().all(|i| i.outcome == "wouldCreate"),
        "{:?}",
        outcomes(&dry)
    );
    assert!(svc.repo("libs").is_none(), "a dry run makes nothing");

    let first = seed::run(&svc, seed::parse(SEED).unwrap(), Source::Cli, &by, false)
        .await
        .unwrap();
    assert!(
        first.items.iter().all(|i| i.outcome == "created"),
        "{:?}",
        outcomes(&first)
    );
    // 3 repositories, 1 user, 2 grants, 1 token.
    assert_eq!(first.items.len(), 7);
    let token = first.items.iter().find_map(|i| i.token.clone()).unwrap();
    assert!(token.starts_with("goatgan_"));
    assert!(svc.repo("public").is_some());
    let ci = svc.db.user_by_name("ci").await.unwrap().unwrap();
    assert_eq!(ci.role, "deployer");

    let again = seed::run(&svc, seed::parse(SEED).unwrap(), Source::Cli, &by, false)
        .await
        .unwrap();
    assert!(
        again.items.iter().all(|i| i.outcome == "skipped"),
        "{:?}",
        outcomes(&again)
    );
    assert!(again.items.iter().all(|i| i.token.is_none()));
}

#[tokio::test]
async fn problems_make_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, _) = service(dir.path()).await;
    let by = seed::system_principal("cli");
    let bad = r#"
repositories:
  - { name: ok, format: raw, kind: hosted }
  - { name: g, format: raw, kind: group, group: { members: [nope] } }
users:
  - { name: u, role: wizard, password: { value: "Plain-text-123" }, permissions: { ghost: write } }
tokens:
  - { user: nobody, name: t }
"#;
    let err = seed::run(&svc, seed::parse(bad).unwrap(), Source::Cli, &by, false)
        .await
        .unwrap_err();
    for want in [
        "member \"nope\" does not exist",
        "role must be one of",
        "instead of writing the value",
        "\"ghost\": no such repository",
        "no such user",
    ] {
        assert!(err.message.contains(want), "{want}: {}", err.message);
    }
    assert!(svc.repo("ok").is_none(), "nothing is made");
}

#[tokio::test]
async fn rest_is_for_administrators_and_takes_values() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, cfg) = service(dir.path()).await;
    goatgan_server::account::setup::create_admin(&svc, "admin", ADMIN_PASSWORD)
        .await
        .unwrap();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc.clone(), &cfg));
    let post = |auth: String, body: &'static str| {
        let app = app.clone();
        async move {
            let r = app
                .oneshot(
                    Request::post("/api/admin/seed")
                        .header("authorization", auth)
                        .header("content-type", "application/yaml")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = r.status();
            let b = r.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&b).to_string())
        }
    };
    use base64::Engine;
    let basic = |u: &str, p: &str| {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))
        )
    };
    let body =
        "users:\n  - { name: dev, role: reader, password: { value: \"Dev-password-123\" } }\n";
    let (s, text) = post(basic("admin", ADMIN_PASSWORD), body).await;
    assert_eq!(s, StatusCode::OK, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["items"][0]["outcome"], "created");

    // A reader is no administrator.
    let (s, _) = post(basic("dev", "Dev-password-123"), "repositories: []\n").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // Over REST the server's environment is not the caller's.
    let (s, text) = post(
        basic("admin", ADMIN_PASSWORD),
        "users:\n  - { name: x, password: { env: PATH } }\n",
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(text.contains("over REST gives the value"), "{text}");
}
