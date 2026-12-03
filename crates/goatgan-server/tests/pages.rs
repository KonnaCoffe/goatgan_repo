//! An unknown address answers a browser with the not-found page and a
//! package client with the bare 404 it always had.

use reqwest::StatusCode;

#[tokio::test]
async fn unknown_addresses_show_browsers_a_page_and_clients_a_bare_404() {
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!("data: {{ dir: '{}' }}\n", dir.path().display());
    let cfg: goatgan_server::config::Config = serde_yaml::from_str(&yaml).unwrap();
    let svc = goatgan_server::build(&cfg).await.unwrap();
    // Before the first administrator only the setup screen answers.
    goatgan_server::account::setup::create_admin(&svc, "admin", "Admin-password-1")
        .await
        .unwrap();
    let app = goatgan_server::http::router(goatgan_server::http::AppState::new(svc, &cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();

    let page = http
        .get(format!("{base}/no/such/page"))
        .header("Accept", "text/html,application/xhtml+xml,*/*;q=0.8")
        .send()
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::NOT_FOUND);
    assert!(page.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    let html = page.text().await.unwrap();
    assert!(html.contains("/console/brand/not-found.webp"), "{html}");
    assert!(html.contains("href=\"/browse/\""), "{html}");

    let client = http
        .get(format!("{base}/no/such/page"))
        .header("Accept", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(client.status(), StatusCode::NOT_FOUND);
    assert!(client.bytes().await.unwrap().is_empty());

    for (path, kind) in [
        ("not-found.webp", "image/webp"),
        ("empty.webp", "image/webp"),
        ("favicon.png", "image/png"),
        ("mark-white.png", "image/png"),
    ] {
        let r = http
            .get(format!("{base}/console/brand/{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{path}");
        assert_eq!(r.headers()["content-type"], kind, "{path}");
    }
}
