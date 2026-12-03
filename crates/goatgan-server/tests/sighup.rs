//! SIGHUP reloads the user rule sets (Unix). Its own test binary: the signal
//! handler and the reload trigger are process-wide.
#![cfg(unix)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use goatgan_server::config::Config;
use goatgan_server::host::{self, Supervisor};
use tokio_util::sync::CancellationToken;

/// The administrator every test server starts with.
const ADMIN_PASSWORD: &str = "Admin-password-1";

#[derive(Default)]
struct Ready(Mutex<Option<String>>);
impl Supervisor for Ready {
    fn ready(&self, addr: &str) {
        *self.0.lock().unwrap() = Some(addr.to_string());
    }
}

const RULES: &str = r#"name: site
rules:
  - id: text
    match: '.*\.txt'
    kind: file
    cache: { ttl: never }
    write: { redeploy: allow }
"#;

#[tokio::test]
async fn sighup_reloads_rule_sets() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("rules")).unwrap();
    std::fs::write(dir.join("rules/site.yaml"), RULES).unwrap();
    let yaml = format!(
        "server: {{ listen: \"127.0.0.1:0\", shutdownTimeout: 5s }}\n\
         data: {{ dir: '{}' }}\n\
         network: {{ mode: online, probeUrl: \"\" }}\n\
         formats: {{ extraDir: '{}' }}\n\
         repositories:\n  - {{ name: docs, format: site, kind: hosted }}\n",
        dir.join("data").display(),
        dir.join("rules").display(),
    );
    let cfg: Config = serde_yaml::from_str(&yaml).unwrap();

    // `goatgan run` installs this before the server starts.
    let stop = CancellationToken::new();
    host::unix::spawn_signal_handler(stop.clone()).unwrap();
    {
        // The administrator these tests sign in as.
        let seed = goatgan_server::build(&cfg).await.unwrap();
        if seed.db.count_users().await.unwrap() == 0 {
            goatgan_server::account::setup::create_admin(&seed, "admin", ADMIN_PASSWORD)
                .await
                .unwrap();
        }
        seed.db.close().await;
    }
    let ready = Arc::new(Ready::default());
    let task = {
        let (ready, stop) = (ready.clone(), stop.clone());
        tokio::spawn(async move { host::serve(&cfg, stop, ready.as_ref()).await })
    };
    let addr = loop {
        if let Some(a) = ready.0.lock().unwrap().clone() {
            break a;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let password = ADMIN_PASSWORD.to_string();
    let put = |path: &str| {
        reqwest::Client::new()
            .put(format!("http://{addr}/repository/docs/{path}"))
            .basic_auth("admin", Some(password.trim()))
            .body("x")
            .send()
    };
    assert!(!put("a.bin").await.unwrap().status().is_success());

    std::fs::write(
        dir.join("rules/site.yaml"),
        format!("{RULES}  - id: bin\n    match: '.*\\.bin'\n    kind: file\n    write: {{ redeploy: allow }}\n"),
    )
    .unwrap();
    let pid = std::process::id().to_string();
    let killed = std::process::Command::new("kill")
        .args(["-HUP", &pid])
        .status()
        .unwrap();
    assert!(killed.success());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if put("a.bin").await.unwrap().status().is_success() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the new rule never applied"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!stop.is_cancelled(), "SIGHUP does not stop the server");
    stop.cancel();
    task.await.unwrap().unwrap();
}
