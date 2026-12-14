//! Deleting a model, over a real socket, through the real router.
//!
//! `DELETE /api/v1/models/{id}` is the one endpoint that destroys a file, so
//! every promise it makes is checked here against the disk itself rather than
//! against what the answer claims:
//!
//! * "Delete model" removes the file *and* the record — for a downloaded model
//!   on `delete_file=true`, for an imported one only with the separate
//!   `confirm_imported_file=true` — and nothing beside them.
//! * A catalog-only removal never touches the file, and says so.
//! * Every refusal changes nothing: neither the file nor the catalog on disk.
//! * The one outcome that is neither success nor "nothing changed" — the file
//!   deleted, the catalog not saved — is reported as exactly that, and a retry
//!   finishes it.
//! * Nothing a caller sends can choose which file is deleted.
//!
//! The catalog lives in a directory of its own, apart from the models and the
//! imports, so a test can make exactly one of them read-only.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lightweight_backend_mock::MockBackend;
use lightweight_catalog::install::Installer;
use lightweight_catalog::{CatalogStore, InstalledModel, Integrity, Source};
use lightweight_core::units::Bytes;
use lightweight_gateway::manager::{ModelManager, RuntimeDefaults};
use lightweight_gateway::{GatewayConfig, GatewayState};
use lightweight_gguf::fixture::{GgufBuilder, TempDir};
use lightweight_system_info::FixedMemoryProbe;
use serde_json::{Value, json};

/// The catalog id of the model Lightweight "downloaded".
const DOWNLOADED: &str = "downloaded-q4_k_m";
/// Its file's bytes. Not a GGUF: nothing here loads it, and a removal reads
/// only its size.
const DOWNLOADED_BYTES: &[u8] = b"pretend weights, ours to delete";
/// The name of the user's own file, imported where it lies.
const ORIGINAL: &str = "My-Own-Model-Q4_K_M.gguf";

fn ensure_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// A gateway holding one downloaded model and one imported model, each with an
/// unrelated file beside it that must survive everything.
struct Fixture {
    dir: TempDir,
    /// Where the downloaded model's file is, beside `notes.txt`.
    models: PathBuf,
    /// Where the user's original is, beside `sibling.txt`.
    imports: PathBuf,
    /// The catalog's own directory.
    catalog_dir: PathBuf,
    manager: Arc<ModelManager>,
    server: Server,
    /// The imported model's catalog id, as the installer derived it.
    imported: String,
}

impl Fixture {
    async fn new(tag: &str) -> Self {
        Self::build(tag, false).await
    }

    /// As [`Fixture::new`], with a second record, `twin`, naming the very same
    /// downloaded file.
    async fn with_a_twin(tag: &str) -> Self {
        Self::build(tag, true).await
    }

    async fn build(tag: &str, twin: bool) -> Self {
        let dir = TempDir::new(tag);
        let models = dir.path().join("models");
        let imports = dir.path().join("imports");
        let catalog_dir = dir.path().join("catalog");
        for directory in [&models, &imports, &catalog_dir] {
            std::fs::create_dir_all(directory).expect("a fixture directory");
        }

        let file = models.join(format!("{DOWNLOADED}.gguf"));
        std::fs::write(&file, DOWNLOADED_BYTES).expect("the downloaded file");
        std::fs::write(models.join("notes.txt"), b"not a model").expect("a neighbour");
        let original = imports.join(ORIGINAL);
        std::fs::write(&original, GgufBuilder::small_model("llama").build()).expect("original");
        std::fs::write(imports.join("sibling.txt"), b"the user's other file").expect("sibling");

        let mut catalog = CatalogStore::open(catalog_dir.join("catalog.json")).expect("catalog");
        catalog
            .insert(downloaded(DOWNLOADED, &file))
            .expect("insert the downloaded model");
        if twin {
            catalog
                .insert(downloaded("twin", &file))
                .expect("insert the twin");
        }
        catalog.save().expect("save the catalog");

        let manager = Arc::new(ModelManager::new(
            catalog,
            Installer::new(models.clone(), dir.path().join("downloads")).expect("installer"),
            RuntimeDefaults::default(),
        ));
        let imported = manager
            .register_at_startup(original)
            .await
            .expect("import the original")
            .id;

        let state = Arc::new(
            GatewayState::new(
                Arc::new(MockBackend::default()),
                lightweight_gateway::catalog::shared(None),
                GatewayConfig {
                    paths: Some(lightweight_system_info::DataPaths::rooted_at(
                        dir.path().join("profile"),
                    )),
                    ..GatewayConfig::default()
                },
            )
            .with_manager(Arc::clone(&manager))
            .with_memory_probe(Arc::new(FixedMemoryProbe::with_available(
                Bytes::from_gib(64),
                Bytes::from_gib(32),
            ))),
        );
        let server = Server::start(state).await;
        Self {
            dir,
            models,
            imports,
            catalog_dir,
            manager,
            server,
            imported,
        }
    }

    fn downloaded_file(&self) -> PathBuf {
        self.models.join(format!("{DOWNLOADED}.gguf"))
    }

    fn original_file(&self) -> PathBuf {
        self.imports.join(ORIGINAL)
    }

    /// The path the catalog records for `id`: what a client shows the user and
    /// sends back as `expected_path`.
    async fn recorded_path(&self, id: &str) -> String {
        self.manager
            .get(id)
            .await
            .expect("the model is in the catalog")
            .path
            .to_str()
            .expect("a UTF-8 path")
            .to_owned()
    }

    /// The ids in the catalog *file*, read afresh: what a restart would see.
    fn on_disk(&self) -> Vec<String> {
        CatalogStore::open(self.catalog_dir.join("catalog.json"))
            .expect("reopen the catalog")
            .models()
            .map(|model| model.id.clone())
            .collect()
    }

    /// Everything that must survive every removal in this suite.
    fn assert_bystanders_untouched(&self) {
        assert_eq!(
            std::fs::read(self.models.join("notes.txt")).expect("the neighbour"),
            b"not a model"
        );
        assert_eq!(
            std::fs::read(self.imports.join("sibling.txt")).expect("the sibling"),
            b"the user's other file"
        );
        assert!(self.models.is_dir() && self.imports.is_dir() && self.dir.path().is_dir());
    }
}

/// A record as a link download leaves it.
fn downloaded(id: &str, path: &Path) -> InstalledModel {
    InstalledModel {
        id: id.to_owned(),
        alias: None,
        name: id.to_owned(),
        path: path.to_path_buf(),
        bytes: DOWNLOADED_BYTES.len() as u64,
        sha256: "0".repeat(64),
        integrity: Integrity::Recorded,
        source: Source::Link {
            url: "https://example.com/o/r/downloaded-Q4_K_M.gguf".into(),
        },
        architecture: "llama".into(),
        supported: true,
        param_count: None,
        quantization: None,
        context_length: Some(4096),
        weight_bytes: None,
        added_at: 1,
        last_loaded_at: None,
        last_n_ctx: None,
    }
}

struct Server {
    base: String,
    _task: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn start(state: Arc<GatewayState>) -> Self {
        let app = lightweight_gateway::app(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        Self {
            base: format!("http://127.0.0.1:{port}"),
            _task: tokio::spawn(async move {
                let _ = axum::serve(listener, lightweight_gateway::service(app)).await;
            }),
        }
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> (u16, Value) {
        let response = request.send().await.expect("request");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.send(reqwest::Client::new().get(format!("{}{path}", self.base)))
            .await
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.send(
            reqwest::Client::new()
                .post(format!("{}{path}", self.base))
                .json(&body),
        )
        .await
    }

    /// `DELETE /api/v1/models/{id}` with `params` as its query, encoded the way
    /// a browser's `URLSearchParams` would. `id` goes into the path as given,
    /// so a test can send an already-encoded hostile one.
    async fn remove(&self, id: &str, params: &[(&str, &str)]) -> (u16, Value) {
        let mut url =
            reqwest::Url::parse(&format!("{}/api/v1/models/{id}", self.base)).expect("a url");
        if !params.is_empty() {
            let mut query = url.query_pairs_mut();
            for (name, value) in params {
                query.append_pair(name, value);
            }
        }
        self.send(reqwest::Client::new().delete(url)).await
    }

    /// Start a job and wait for it to settle, returning its final status.
    async fn settle(&self, accepted: (u16, Value)) -> Value {
        let (status, accepted) = accepted;
        assert_eq!(status, 202, "{accepted}");
        let job = accepted["job"].as_u64().expect("a job id");
        for _ in 0..400 {
            let (_, described) = self.get(&format!("/api/v1/jobs/{job}")).await;
            if described["status"]["state"] != "running" {
                return described["status"].clone();
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the job never settled");
    }
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn deleting_a_downloaded_model_removes_its_file_and_record_and_nothing_beside_them() {
    ensure_provider();
    let f = Fixture::new("delete-downloaded").await;
    let path = f.recorded_path(DOWNLOADED).await;

    let (status, body) = f
        .server
        .remove(
            DOWNLOADED,
            &[("delete_file", "true"), ("expected_path", path.as_str())],
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["removed"], DOWNLOADED);
    assert_eq!(body["file_deleted"], true);
    assert_eq!(body["file"], "deleted");
    assert_eq!(body["operation"], "delete");
    assert_eq!(body["imported"], false);
    assert_eq!(body["path"], path.as_str());

    assert!(!f.downloaded_file().exists(), "the file is still there");
    assert!(!f.on_disk().contains(&DOWNLOADED.to_owned()));
    let (status, _) = f.server.get(&format!("/api/v1/models/{DOWNLOADED}")).await;
    assert_eq!(status, 404);
    f.assert_bystanders_untouched();
    assert!(
        f.original_file().is_file(),
        "the other model's file went too"
    );
    assert!(f.on_disk().contains(&f.imported));
}

#[tokio::test]
async fn an_imported_original_is_not_deleted_without_its_own_confirmation() {
    ensure_provider();
    let f = Fixture::new("imported-unconfirmed").await;
    let path = f.recorded_path(&f.imported).await;
    let before = std::fs::read(f.original_file()).expect("the original");

    let (status, body) = f
        .server
        .remove(
            &f.imported,
            &[("delete_file", "true"), ("expected_path", path.as_str())],
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "imported_file_confirmation_required");
    assert_eq!(
        std::fs::read(f.original_file()).expect("still there"),
        before
    );
    assert!(f.on_disk().contains(&f.imported), "the record was removed");
    f.assert_bystanders_untouched();
}

#[tokio::test]
async fn an_imported_original_is_deleted_once_confirmed_and_its_siblings_are_not() {
    ensure_provider();
    let f = Fixture::new("imported-confirmed").await;
    let path = f.recorded_path(&f.imported).await;

    let (status, body) = f
        .server
        .remove(
            &f.imported,
            &[
                ("delete_file", "true"),
                ("confirm_imported_file", "true"),
                ("expected_path", path.as_str()),
            ],
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["file"], "deleted");
    assert_eq!(body["file_deleted"], true);
    assert_eq!(body["imported"], true);
    assert_eq!(body["operation"], "delete");
    assert!(!f.original_file().exists(), "the original is still there");
    assert!(!f.on_disk().contains(&f.imported));
    f.assert_bystanders_untouched();
    assert!(
        f.downloaded_file().is_file(),
        "the other model's file went too"
    );
}

#[tokio::test]
async fn a_catalog_only_removal_keeps_the_file_and_never_reports_a_deletion() {
    ensure_provider();
    let f = Fixture::new("catalog-only").await;

    // The confirmation flag alone does not delete anything: only
    // `delete_file` asks for that.
    let (status, body) = f
        .server
        .remove(&f.imported, &[("confirm_imported_file", "true")])
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["file"], "kept");
    assert_eq!(body["file_deleted"], false);
    assert_eq!(body["operation"], "catalog_only");
    assert!(f.original_file().is_file());
    assert!(!f.on_disk().contains(&f.imported));

    let (status, body) = f.server.remove(DOWNLOADED, &[]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["file"], "kept");
    assert_eq!(body["operation"], "catalog_only");
    assert_eq!(
        std::fs::read(f.downloaded_file()).expect("still there"),
        DOWNLOADED_BYTES
    );
    assert!(f.on_disk().is_empty());
    f.assert_bystanders_untouched();
}

#[tokio::test]
async fn a_path_other_than_the_one_confirmed_is_refused() {
    ensure_provider();
    let f = Fixture::new("path-changed").await;
    let elsewhere = f.models.join("notes.txt");
    let (status, body) = f
        .server
        .remove(
            DOWNLOADED,
            &[
                ("delete_file", "true"),
                ("expected_path", elsewhere.to_str().expect("utf-8")),
            ],
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "model_path_changed");
    assert!(f.downloaded_file().is_file());
    assert!(f.on_disk().contains(&DOWNLOADED.to_owned()));
    f.assert_bystanders_untouched();
}

#[tokio::test]
async fn no_query_can_point_a_deletion_at_a_file_of_its_choosing() {
    ensure_provider();
    let f = Fixture::new("injection").await;
    // A path on every Unix machine, and harmless to name: it is only ever
    // compared with the record's path, never opened.
    let target = Path::new("/etc/passwd");
    let existed = target.is_file();

    let (status, body) = f
        .server
        .remove(
            DOWNLOADED,
            &[
                ("delete_file", "true"),
                ("confirm_imported_file", "true"),
                ("expected_path", "/etc/passwd"),
            ],
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "model_path_changed");
    assert_eq!(target.is_file(), existed);
    assert!(f.downloaded_file().is_file());
    assert!(f.on_disk().contains(&DOWNLOADED.to_owned()));

    // An id is only ever looked up in the catalog, never joined to a
    // directory: an encoded climb, or an absolute path, is just a model that
    // does not exist.
    for hostile in [
        "..%2F..%2Fetc%2Fpasswd",
        "%2Fetc%2Fpasswd",
        "..%2Fmodels%2Fnotes.txt",
        "downloaded-q4_k_m%2F..%2F..%2Fcatalog%2Fcatalog.json",
    ] {
        let (status, body) = f.server.remove(hostile, &[("delete_file", "true")]).await;
        assert_eq!(status, 404, "{hostile}: {body}");
        assert_eq!(code(&body), "unknown_model", "{hostile}: {body}");
    }
    assert_eq!(target.is_file(), existed);
    assert_eq!(f.on_disk().len(), 2);
    f.assert_bystanders_untouched();
}

#[tokio::test]
async fn a_file_another_record_names_is_refused() {
    ensure_provider();
    let f = Fixture::with_a_twin("shared").await;
    let (status, body) = f
        .server
        .remove(DOWNLOADED, &[("delete_file", "true")])
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "model_file_shared");
    assert!(f.downloaded_file().is_file());
    assert!(f.on_disk().contains(&DOWNLOADED.to_owned()));
    assert!(f.on_disk().contains(&"twin".to_owned()));
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_at_the_model_path_is_refused_and_its_target_survives() {
    ensure_provider();
    let f = Fixture::new("symlink").await;
    // Same size, so only the link itself is what is wrong.
    let target = f.models.join("somewhere-else.bin");
    std::fs::rename(f.downloaded_file(), &target).expect("move the file");
    std::os::unix::fs::symlink(&target, f.downloaded_file()).expect("link in its place");

    let (status, body) = f
        .server
        .remove(DOWNLOADED, &[("delete_file", "true")])
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "model_file_not_regular");
    assert_eq!(
        std::fs::read(&target).expect("the target"),
        DOWNLOADED_BYTES
    );
    assert!(f.downloaded_file().is_symlink(), "the link was removed");
    assert!(f.on_disk().contains(&DOWNLOADED.to_owned()));
}

#[tokio::test]
async fn a_file_already_missing_is_reported_as_missing_rather_than_deleted() {
    ensure_provider();
    let f = Fixture::new("missing").await;
    std::fs::remove_file(f.downloaded_file()).expect("remove by hand");

    let (status, body) = f
        .server
        .remove(DOWNLOADED, &[("delete_file", "true")])
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["file"], "already_missing");
    assert_eq!(body["file_deleted"], false);
    assert_eq!(body["operation"], "delete");
    assert!(!f.on_disk().contains(&DOWNLOADED.to_owned()));
    f.assert_bystanders_untouched();
}

#[tokio::test]
async fn the_loaded_model_is_refused_and_stays_loaded() {
    ensure_provider();
    let f = Fixture::new("loaded").await;
    let accepted = f
        .server
        .post(&format!("/api/v1/models/{}/load", f.imported), json!({}))
        .await;
    assert_eq!(f.server.settle(accepted).await["state"], "succeeded");

    let (status, body) = f
        .server
        .remove(
            &f.imported,
            &[("delete_file", "true"), ("confirm_imported_file", "true")],
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "model_in_use");
    assert!(f.original_file().is_file());
    assert!(f.on_disk().contains(&f.imported));
    // Refused, never unloaded as a side effect.
    let (status, list) = f.server.get("/api/v1/models").await;
    assert_eq!(status, 200, "{list}");
    let row = list["data"]
        .as_array()
        .expect("a list")
        .iter()
        .find(|row| row["id"] == f.imported.as_str())
        .cloned()
        .unwrap_or_default();
    assert_eq!(row["state"], "loaded", "{list}");
}

#[tokio::test]
async fn a_removal_while_another_model_operation_runs_is_refused_and_cancels_nothing() {
    ensure_provider();
    let f = Fixture::new("busy").await;

    // A download that cannot finish: the "host" accepts the connection and
    // never answers, so the job holds the operation lock until cancelled.
    let stall = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = stall.local_addr().expect("addr").port();
    let _host = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = stall.accept().await {
            held.push(socket);
        }
    });
    let (status, accepted) = f
        .server
        .post(
            "/api/v1/models/download",
            json!({ "url": format!("https://127.0.0.1:{port}/o/r/Stalled-Q4_K_M.gguf") }),
        )
        .await;
    assert_eq!(status, 202, "{accepted}");
    let job = accepted["job"].as_u64().expect("a job id");

    // The lock is taken inside the job, a moment after the 202. A removal of a
    // model that does not exist says which: 429 while it is held, 404 before.
    let mut held = false;
    for _ in 0..400 {
        let (status, body) = f.server.remove("no-such-model", &[]).await;
        if status == 429 {
            held = true;
            break;
        }
        assert_eq!(status, 404, "{body}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(held, "the download never took the operation lock");

    let (status, body) = f
        .server
        .remove(DOWNLOADED, &[("delete_file", "true")])
        .await;
    assert_eq!(status, 429, "{body}");
    assert_eq!(code(&body), "model_operation_in_progress");
    assert!(f.downloaded_file().is_file());
    assert!(f.on_disk().contains(&DOWNLOADED.to_owned()));

    // The running operation was refused around, not interrupted.
    let (_, described) = f.server.get(&format!("/api/v1/jobs/{job}")).await;
    assert_eq!(described["status"]["state"], "running", "{described}");
    let _ = f
        .server
        .post(&format!("/api/v1/jobs/{job}/cancel"), json!({}))
        .await;
}

/// A directory made read-only for the life of the guard, and writable again
/// when it is dropped — including when the test fails — so the fixture can
/// still clean itself up.
#[cfg(unix)]
struct ReadOnly(PathBuf);

#[cfg(unix)]
impl ReadOnly {
    fn new(directory: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o555))
            .expect("make the directory read-only");
        Self(directory.to_path_buf())
    }

    /// Whether this process is bound by it at all: root, and some
    /// filesystems, ignore permissions. Found by trying rather than assumed.
    fn enforced(&self) -> bool {
        let probe = self.0.join(".probe");
        match std::fs::write(&probe, b"x") {
            Ok(()) => {
                let _ = std::fs::remove_file(&probe);
                false
            }
            Err(_) => true,
        }
    }
}

#[cfg(unix)]
impl Drop for ReadOnly {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_delete_the_filesystem_refuses_changes_nothing() {
    ensure_provider();
    let f = Fixture::new("denied").await;
    let guard = ReadOnly::new(&f.models);
    if !guard.enforced() {
        eprintln!("SKIPPED: this process is not bound by file permissions");
        return;
    }

    let (status, body) = f
        .server
        .remove(DOWNLOADED, &[("delete_file", "true")])
        .await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(code(&body), "model_file_not_deleted");
    assert!(f.downloaded_file().is_file());
    assert!(f.on_disk().contains(&DOWNLOADED.to_owned()));

    // Once the folder can be changed, the same request succeeds.
    drop(guard);
    let (status, body) = f
        .server
        .remove(DOWNLOADED, &[("delete_file", "true")])
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["file"], "deleted");
    f.assert_bystanders_untouched();
}

#[cfg(unix)]
#[tokio::test]
async fn a_catalog_that_cannot_be_saved_after_a_delete_is_reported_honestly_and_a_retry_finishes() {
    ensure_provider();
    let f = Fixture::new("unsaved").await;
    let guard = ReadOnly::new(&f.catalog_dir);
    if !guard.enforced() {
        eprintln!("SKIPPED: this process is not bound by file permissions");
        return;
    }

    let (status, body) = f
        .server
        .remove(DOWNLOADED, &[("delete_file", "true")])
        .await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(code(&body), "model_file_deleted_catalog_not_saved");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("was deleted"), "{message}");
    // Exactly what it says: the file is gone, the record is not.
    assert!(!f.downloaded_file().exists(), "the file was not deleted");
    assert!(f.on_disk().contains(&DOWNLOADED.to_owned()));
    let (status, detail) = f.server.get(&format!("/api/v1/models/{DOWNLOADED}")).await;
    assert_eq!(status, 200, "{detail}");
    assert_eq!(detail["state"], "missing", "{detail}");

    drop(guard);
    let (status, body) = f
        .server
        .remove(DOWNLOADED, &[("delete_file", "true")])
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["file"], "already_missing");
    assert!(!f.on_disk().contains(&DOWNLOADED.to_owned()));
    f.assert_bystanders_untouched();
}
