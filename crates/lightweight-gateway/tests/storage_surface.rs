//! The model storage location, over the wire.
//!
//! Through the real router on a real socket, because what matters is a
//! property of the surface: who may change the setting, what is refused and
//! with which code, that a refused path changes nothing, that the choice
//! survives a restart, and that a download honours it — or fails, naming it,
//! rather than falling back to the default.
//!
//! A remote caller is simulated by a listener that reports a documentation
//! address (192.0.2.0/24) as the peer, which is exactly what the gateway sees
//! when a request arrives from another machine.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::serve::ListenerExt as _;
use lightweight_backend_mock::MockBackend;
use lightweight_catalog::CatalogStore;
use lightweight_catalog::install::Installer;
use lightweight_catalog::storage::STAGING_DIR_NAME;
use lightweight_gateway::auth::AuthPolicy;
use lightweight_gateway::manager::{ModelManager, RuntimeDefaults};
use lightweight_gateway::{GatewayConfig, GatewayState};
use lightweight_store::StorageConfigStore;
use lightweight_system_info::DataPaths;
use serde_json::{Value, json};

const KEY: &str = "storage-surface-key";

fn ensure_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

struct Profile(PathBuf);

impl Profile {
    fn new(tag: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "hermes-storage-surface-{tag}-{}-{sequence}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        Self(root)
    }

    fn paths(&self) -> DataPaths {
        let paths = DataPaths::rooted_at(self.0.join("profile"));
        paths.create_all().expect("create the data directories");
        paths
    }

    /// A directory outside the profile, standing in for a mounted drive.
    fn drive(&self, name: &str) -> PathBuf {
        let dir = self.0.join(name);
        std::fs::create_dir_all(&dir).expect("drive");
        dir
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A listener that says every connection came from `peer`.
struct PeerListener {
    inner: tokio::net::TcpListener,
    peer: SocketAddr,
}

impl axum::serve::Listener for PeerListener {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            if let Ok((stream, _)) = self.inner.accept().await {
                return (stream, self.peer);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

struct Server {
    base: String,
    _task: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct Options {
    remote: bool,
    key: bool,
    manager: bool,
}

impl Server {
    async fn start(paths: &DataPaths, options: Options) -> Self {
        ensure_provider();
        let mut state = GatewayState::new(
            Arc::new(MockBackend::default()),
            lightweight_gateway::catalog::shared(None),
            GatewayConfig {
                paths: Some(paths.clone()),
                auth: if options.key {
                    AuthPolicy::with_static_key(KEY.into())
                } else {
                    AuthPolicy::Disabled
                },
                ..GatewayConfig::default()
            },
        );
        if options.manager {
            let manager = ModelManager::new(
                CatalogStore::open(paths.catalog_file()).expect("catalog"),
                Installer::new(paths.models_dir(), paths.downloads_dir()).expect("installer"),
                RuntimeDefaults::default(),
            )
            .with_storage(StorageConfigStore::new(paths.storage_config_file()));
            state = state.with_manager(Arc::new(manager));
        }
        let app = lightweight_gateway::app(Arc::new(state));
        let inner = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = inner.local_addr().expect("addr").port();
        let peer: SocketAddr = if options.remote {
            ([192, 0, 2, 10], 40000).into()
        } else {
            ([127, 0, 0, 1], 40000).into()
        };
        let listener = PeerListener { inner, peer }.tap_io(|_| {});
        Self {
            base: format!("http://127.0.0.1:{port}"),
            _task: tokio::spawn(async move {
                let _ = axum::serve(listener, lightweight_gateway::service(app)).await;
            }),
        }
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        key: Option<&str>,
    ) -> (u16, Value) {
        let mut builder = reqwest::Client::new().request(method, format!("{}{path}", self.base));
        if let Some(body) = body {
            builder = builder.json(&body);
        }
        if let Some(key) = key {
            builder = builder.bearer_auth(key);
        }
        let response = builder.send().await.expect("request");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.call(reqwest::Method::GET, path, None, None).await
    }

    async fn put_storage(&self, path: Value) -> (u16, Value) {
        self.call(
            reqwest::Method::PUT,
            "/api/v1/gateway/storage",
            Some(json!({ "path": path })),
            None,
        )
        .await
    }

    /// Start a download and wait for its job to finish, returning the job.
    async fn download(&self, body: Value) -> Value {
        let (status, started) = self
            .call(
                reqwest::Method::POST,
                "/api/v1/models/download",
                Some(body),
                None,
            )
            .await;
        assert!(status < 300, "{status} {started}");
        let job = started["job"].as_u64().expect("a job id");
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (_, body) = self.get(&format!("/api/v1/jobs/{job}")).await;
            let state = body["status"]["state"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if state != "running" && !state.is_empty() {
                return body;
            }
            assert!(Instant::now() < deadline, "the job never finished: {body}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn path_of(value: &Value) -> PathBuf {
    PathBuf::from(
        value
            .as_str()
            .unwrap_or_else(|| panic!("not a path: {value}")),
    )
}

fn stored(paths: &DataPaths) -> Option<PathBuf> {
    StorageConfigStore::new(paths.storage_config_file())
        .load()
        .expect("load")
        .models_dir
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|list| {
            list.filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[tokio::test]
async fn an_untouched_installation_reports_and_keeps_the_default() {
    let profile = Profile::new("untouched");
    let paths = profile.paths();
    let server = Server::start(&paths, Options::default()).await;

    let (status, body) = server.get("/api/v1/gateway/storage").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(path_of(&body["effective"]), paths.models_dir());
    assert_eq!(path_of(&body["default"]), paths.models_dir());
    assert!(body["custom"].is_null(), "{body}");
    assert_eq!(path_of(&body["staging"]), paths.downloads_dir());
    assert_eq!(body["state"], "ok");
    assert_eq!(body["can_change"], true);

    // The same-machine proof: the marker holds the id the gateway reported.
    let marker = path_of(&body["instance"]["marker"]);
    assert_eq!(
        marker.file_name().and_then(|n| n.to_str()),
        Some("gateway-instance")
    );
    let written = std::fs::read_to_string(&marker).expect("marker");
    assert_eq!(written.trim(), body["instance"]["id"].as_str().expect("id"));

    assert!(
        !paths.storage_config_file().exists(),
        "reading must not write a setting nobody chose"
    );
}

#[tokio::test]
async fn a_chosen_directory_is_saved_and_survives_a_restart() {
    let profile = Profile::new("persist");
    let paths = profile.paths();
    let drive = profile.drive("mnt-model-storage");

    let first = Server::start(&paths, Options::default()).await;
    let (status, body) = first.put_storage(json!(drive.to_str())).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(path_of(&body["effective"]), drive);
    assert_eq!(path_of(&body["custom"]), drive);
    assert_eq!(path_of(&body["staging"]), drive.join(STAGING_DIR_NAME));
    assert!(drive.join(STAGING_DIR_NAME).is_dir());
    assert_eq!(stored(&paths).as_deref(), Some(drive.as_path()));
    drop(first);

    // A second gateway over the same profile is the restarted one.
    let restarted = Server::start(&paths, Options::default()).await;
    let (_, body) = restarted.get("/api/v1/gateway/storage").await;
    assert_eq!(path_of(&body["custom"]), drive, "{body}");
    let (_, gateway) = restarted.get("/api/v1/gateway").await;
    assert_eq!(path_of(&gateway["paths"]["models"]), drive, "{gateway}");

    // And back to the default, explicitly.
    let (status, body) = restarted.put_storage(Value::Null).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["custom"].is_null());
    assert_eq!(stored(&paths), None);
    // The chosen directory is left alone, not cleaned up behind the operator.
    assert!(drive.join(STAGING_DIR_NAME).is_dir());
}

#[tokio::test]
async fn an_unusable_path_is_refused_with_its_reason_and_changes_nothing() {
    let profile = Profile::new("refused");
    let paths = profile.paths();
    let good = profile.drive("good");
    let server = Server::start(&paths, Options::default()).await;
    let (status, _) = server.put_storage(json!(good.to_str())).await;
    assert_eq!(status, 200);

    let missing = profile.0.join("not-mounted");
    let file = profile.0.join("a-file");
    std::fs::write(&file, b"x").expect("file");
    let traversal = format!(
        "{}{sep}..{sep}elsewhere",
        good.display(),
        sep = std::path::MAIN_SEPARATOR
    );
    let cases = [
        (json!("models"), "storage_path_not_absolute"),
        (json!(missing.to_str()), "storage_path_not_found"),
        (json!(file.to_str()), "storage_path_not_directory"),
        (json!(traversal), "storage_path_invalid"),
        (json!(paths.config_dir().to_str()), "storage_path_reserved"),
        (json!(paths.data_dir().to_str()), "storage_path_reserved"),
    ];
    for (path, code) in cases {
        let (status, body) = server.put_storage(path.clone()).await;
        assert_eq!(status, 400, "{path}: {body}");
        assert_eq!(body["error"]["code"], code, "{path}: {body}");
        assert_eq!(body["error"]["param"], "path");
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(!message.is_empty());
        assert!(!message.contains(KEY));
        assert_eq!(
            stored(&paths).as_deref(),
            Some(good.as_path()),
            "a refused path replaced the setting: {path}"
        );
    }
    assert!(!missing.exists(), "a chosen directory is never created");
}

#[cfg(unix)]
#[tokio::test]
async fn a_directory_the_gateway_cannot_write_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let profile = Profile::new("unwritable");
    let paths = profile.paths();
    let locked = profile.drive("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).expect("chmod");
    // Root ignores the mode bits; there is nothing to observe then.
    if std::fs::write(locked.join("probe"), b"x").is_err() {
        let server = Server::start(&paths, Options::default()).await;
        let (status, body) = server.put_storage(json!(locked.to_str())).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["error"]["code"], "storage_path_not_writable", "{body}");
        assert_eq!(stored(&paths), None);
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).ok();
}

#[tokio::test]
async fn a_remote_caller_may_read_but_never_change_the_location() {
    let profile = Profile::new("remote");
    let paths = profile.paths();
    let drive = profile.drive("drive");
    let server = Server::start(
        &paths,
        Options {
            remote: true,
            key: true,
            ..Options::default()
        },
    )
    .await;

    // No key: not even a read.
    let (status, _) = server.get("/api/v1/gateway/storage").await;
    assert_eq!(status, 401);
    let (status, _) = server
        .call(
            reqwest::Method::PUT,
            "/api/v1/gateway/storage",
            Some(json!({ "path": drive.to_str() })),
            Some("not-the-key"),
        )
        .await;
    assert_eq!(status, 401);

    // With the key: reads, but is told it cannot change it and is given no
    // same-machine marker.
    let (status, body) = server
        .call(
            reqwest::Method::GET,
            "/api/v1/gateway/storage",
            None,
            Some(KEY),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["can_change"], false);
    assert!(body["instance"].is_null(), "{body}");

    let (status, body) = server
        .call(
            reqwest::Method::PUT,
            "/api/v1/gateway/storage",
            Some(json!({ "path": drive.to_str() })),
            Some(KEY),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "local_only");
    assert_eq!(stored(&paths), None);
    assert!(
        !drive.join(STAGING_DIR_NAME).exists(),
        "nothing was prepared"
    );
}

#[tokio::test]
async fn a_local_caller_needs_no_key_to_change_it_as_for_the_bind_configuration() {
    let profile = Profile::new("local-key");
    let paths = profile.paths();
    let drive = profile.drive("drive");
    let server = Server::start(
        &paths,
        Options {
            key: true,
            ..Options::default()
        },
    )
    .await;
    let (status, body) = server.put_storage(json!(drive.to_str())).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["can_change"], true);
}

#[tokio::test]
async fn a_download_goes_to_the_chosen_directory_and_nowhere_else() {
    let profile = Profile::new("link");
    let paths = profile.paths();
    let drive = profile.drive("drive");
    let server = Server::start(
        &paths,
        Options {
            manager: true,
            ..Options::default()
        },
    )
    .await;
    server.put_storage(json!(drive.to_str())).await;
    let default_before = (
        entries(&paths.models_dir()),
        entries(&paths.downloads_dir()),
    );

    // Nothing listens on port 9, so the transfer fails at once — after the
    // destination has been decided and its staging directory used. No network.
    let job = server
        .download(json!({ "url": "https://127.0.0.1:9/Tiny-Q4_K_M.gguf" }))
        .await;
    assert_eq!(job["status"]["state"], "failed", "{job}");
    assert_eq!(job["status"]["error"]["code"], "download_failed", "{job}");
    assert!(drive.join(STAGING_DIR_NAME).is_dir());
    assert_eq!(
        (
            entries(&paths.models_dir()),
            entries(&paths.downloads_dir())
        ),
        default_before,
        "the default location was touched"
    );
}

#[tokio::test]
async fn a_chosen_directory_that_went_away_fails_downloads_rather_than_falling_back() {
    let profile = Profile::new("gone");
    let paths = profile.paths();
    let drive = profile.drive("usb");
    let server = Server::start(
        &paths,
        Options {
            manager: true,
            ..Options::default()
        },
    )
    .await;
    server.put_storage(json!(drive.to_str())).await;
    std::fs::remove_dir_all(&drive).expect("unplug");

    let (_, report) = server.get("/api/v1/gateway/storage").await;
    assert_eq!(report["state"], "unavailable", "{report}");
    assert_eq!(report["problem"]["code"], "storage_path_not_found");
    assert_eq!(path_of(&report["effective"]), drive);

    // Both kinds of download: a direct link and a pinned model. Neither needs
    // the network to fail here, because the location is checked first.
    for request in [
        json!({ "url": "https://127.0.0.1:9/Tiny-Q4_K_M.gguf" }),
        json!({ "id": "smollm2-135m-instruct-q4_k_m" }),
    ] {
        let job = server.download(request.clone()).await;
        assert_eq!(job["status"]["state"], "failed", "{request}: {job}");
        assert_eq!(
            job["status"]["error"]["code"], "storage_unavailable",
            "{request}: {job}"
        );
        let message = job["status"]["error"]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(message.contains("usb"), "the location is named: {message}");
    }
    assert!(!drive.exists(), "the chosen directory was recreated");
    assert!(
        entries(&paths.models_dir()).is_empty(),
        "something fell back to the default"
    );
    assert!(
        entries(&paths.downloads_dir()).is_empty(),
        "something fell back to the default"
    );
}

#[tokio::test]
async fn an_unreadable_setting_refuses_downloads_instead_of_using_the_default() {
    let profile = Profile::new("corrupt");
    let paths = profile.paths();
    std::fs::write(paths.storage_config_file(), b"{ not json").expect("corrupt");
    let server = Server::start(
        &paths,
        Options {
            manager: true,
            ..Options::default()
        },
    )
    .await;
    let job = server
        .download(json!({ "url": "https://127.0.0.1:9/Tiny-Q4_K_M.gguf" }))
        .await;
    assert_eq!(
        job["status"]["error"]["code"], "storage_config_unreadable",
        "{job}"
    );
    assert!(entries(&paths.downloads_dir()).is_empty());
}

#[tokio::test]
async fn changing_the_location_leaves_installed_and_imported_models_where_they_are() {
    let profile = Profile::new("preserve");
    let paths = profile.paths();
    let drive = profile.drive("drive");

    // Two models already in the catalog: one downloaded into the default
    // directory, one imported from where the user keeps it.
    let downloaded = paths.models_dir().join("old.gguf");
    let imported = profile.drive("home").join("mine.gguf");
    for file in [&downloaded, &imported] {
        std::fs::write(file, b"weights").expect("file");
    }
    let catalog_before = {
        let mut catalog = CatalogStore::open(paths.catalog_file()).expect("catalog");
        for (id, path, source) in [
            (
                "old",
                &downloaded,
                lightweight_catalog::Source::Link {
                    url: "https://example.com/old.gguf".into(),
                },
            ),
            (
                "mine",
                &imported,
                lightweight_catalog::Source::Import {
                    original_path: imported.clone(),
                },
            ),
        ] {
            catalog
                .insert(lightweight_catalog::InstalledModel {
                    id: id.into(),
                    alias: None,
                    name: id.into(),
                    path: path.clone(),
                    bytes: 7,
                    sha256: "aa".into(),
                    integrity: lightweight_catalog::Integrity::Recorded,
                    source,
                    architecture: "llama".into(),
                    supported: true,
                    param_count: None,
                    quantization: None,
                    context_length: Some(4096),
                    weight_bytes: None,
                    added_at: 0,
                    last_loaded_at: None,
                    last_n_ctx: None,
                })
                .expect("insert");
        }
        catalog.save().expect("save");
        std::fs::read(paths.catalog_file()).expect("read")
    };

    let server = Server::start(
        &paths,
        Options {
            manager: true,
            ..Options::default()
        },
    )
    .await;
    let (status, _) = server.put_storage(json!(drive.to_str())).await;
    assert_eq!(status, 200);
    server.put_storage(Value::Null).await;
    server.put_storage(json!(drive.to_str())).await;

    assert_eq!(
        std::fs::read(paths.catalog_file()).expect("read"),
        catalog_before,
        "the catalog was rewritten by a storage change"
    );
    assert_eq!(std::fs::read(&downloaded).expect("still there"), b"weights");
    assert_eq!(std::fs::read(&imported).expect("still there"), b"weights");
    assert_eq!(entries(&drive), vec![STAGING_DIR_NAME.to_owned()]);

    let (_, models) = server.get("/api/v1/models").await;
    let listed = models.to_string();
    assert!(
        listed.contains("old") && listed.contains("mine"),
        "{listed}"
    );
}
