//! A model link's secrets never reach the job list.
//!
//! A link can carry a token in its query string or credentials before its
//! host. When the download fails, the reason is shown to every panel through
//! `GET /api/v1/jobs`, so it must name the link without either. Before this
//! test, it carried the whole link: `reqwest` appends `for url (…)` to its
//! errors, and the downloader passed that text on as it was.
//!
//! The link points at a closed loopback port, so the download fails at once
//! and nothing is fetched.

use std::sync::Arc;
use std::time::{Duration, Instant};

use lightweight_backend_mock::MockBackend;
use lightweight_catalog::CatalogStore;
use lightweight_catalog::install::Installer;
use lightweight_gateway::manager::{ModelManager, RuntimeDefaults};
use lightweight_gateway::{GatewayConfig, GatewayState};
use lightweight_gguf::fixture::TempDir;
use serde_json::{Value, json};

const LINK: &str = "https://user:hunter2@127.0.0.1:9/o/r/Tiny-Q4_K_M.gguf?token=sekrit-token#frag";
const SECRETS: [&str; 4] = ["sekrit-token", "hunter2", "user:", "#frag"];

#[tokio::test]
async fn a_failed_link_download_never_shows_the_links_secrets() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = TempDir::new("dlsecrets");
    let manager = Arc::new(ModelManager::new(
        CatalogStore::open(dir.path().join("catalog.json")).expect("catalog"),
        Installer::new(dir.path().join("models"), dir.path().join("downloads")).expect("installer"),
        RuntimeDefaults::default(),
    ));
    let config = GatewayConfig {
        paths: Some(lightweight_system_info::DataPaths::rooted_at(dir.path())),
        ..GatewayConfig::default()
    };
    let state = Arc::new(
        GatewayState::new(
            Arc::new(MockBackend::default()),
            lightweight_gateway::catalog::shared(None),
            config,
        )
        .with_manager(manager),
    );

    let app = lightweight_gateway::app(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("addr").port()
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, lightweight_gateway::service(app)).await;
    });
    let client = reqwest::Client::new();

    let started: Value = client
        .post(format!("{base}/api/v1/models/download"))
        .json(&json!({ "url": LINK }))
        .send()
        .await
        .expect("request")
        .json()
        .await
        .expect("json");
    let job = started["job"].as_u64().expect("a job id");

    // Polled, with a bound, until the download has failed.
    let deadline = Instant::now() + Duration::from_secs(20);
    let failed = loop {
        let body: Value = client
            .get(format!("{base}/api/v1/jobs/{job}"))
            .send()
            .await
            .expect("request")
            .json()
            .await
            .expect("json");
        if body["status"]["state"] == "failed" {
            break body;
        }
        assert_ne!(body["status"]["state"], "succeeded", "{body}");
        assert!(
            Instant::now() < deadline,
            "the download never failed: {body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let message = failed["status"]["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(!message.is_empty(), "the failure says nothing: {failed}");

    let listing = client
        .get(format!("{base}/api/v1/jobs"))
        .send()
        .await
        .expect("request")
        .text()
        .await
        .expect("text");
    for text in [failed.to_string(), listing] {
        for secret in SECRETS {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
    }
}
