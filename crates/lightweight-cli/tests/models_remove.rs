//! `hermes models remove`, run as the real binary against a throwaway profile.
//!
//! The unit tests in `models.rs` drive the prompt with a byte string for a
//! keyboard. These run the program a script would run — no terminal, real
//! flags, a real exit code — because that is where "nothing is deleted without
//! being authorized" has to hold: a refusal that printed a warning and exited
//! zero would look like success to every script that called it.
//!
//! Each test gets its own `HERMES_GATEWAY_HOME`, and its `config/api.json`
//! names a port nothing listens on, so no gateway — the developer's own, or
//! another test's — is ever consulted and the catalog file is changed directly.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use lightweight_catalog::{CatalogStore, InstalledModel};

const TEN_BYTES: &[u8] = b"0123456789";

/// A profile in a fresh directory: `data/` holds the catalog, `models/` the
/// model files, kept apart so either can be made read-only on its own.
struct Profile {
    root: PathBuf,
}

impl Profile {
    fn new(tag: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "hermes-cli-remove-{tag}-{}-{unique}-{sequence}",
            std::process::id()
        ));
        for dir in ["data", "config", "models"] {
            std::fs::create_dir_all(root.join(dir)).expect("profile directory");
        }
        // A port that was free a moment ago and that nothing here listens on:
        // "no gateway serving this profile".
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a free port")
            .port();
        std::fs::write(
            root.join("config").join("api.json"),
            format!("{{\"version\": 1, \"port\": {port}}}\n"),
        )
        .expect("api config");
        Self { root }
    }

    fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    fn models(&self) -> PathBuf {
        self.root.join("models")
    }

    fn catalog(&self) -> CatalogStore {
        CatalogStore::open(self.data().join("catalog.json")).expect("catalog")
    }

    /// Add a record named `id` for `path`, which is expected to hold ten bytes.
    fn record(&self, id: &str, path: &Path, downloaded: bool) {
        let source = if downloaded {
            serde_json::json!({ "kind": "link", "url": "https://example.com/m.gguf" })
        } else {
            serde_json::json!({ "kind": "import", "original_path": path })
        };
        let model: InstalledModel = serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "path": path, "bytes": TEN_BYTES.len(),
            "sha256": format!("{id:0>64}"),
            "integrity": if downloaded { "recorded" } else { "imported" },
            "source": source, "architecture": "llama", "supported": true, "added_at": 0
        }))
        .expect("record");
        let mut store = self.catalog();
        store.insert(model).expect("insert");
        store.save().expect("save");
    }

    /// A ten-byte model file `<id>.gguf` in `models/`, and its record.
    fn add(&self, id: &str, downloaded: bool) -> PathBuf {
        let file = self.models().join(format!("{id}.gguf"));
        std::fs::write(&file, TEN_BYTES).expect("model file");
        self.record(id, &file, downloaded);
        file
    }

    fn ids(&self) -> Vec<String> {
        self.catalog().models().map(|m| m.id.clone()).collect()
    }

    /// `hermes models remove <args>`, with no terminal on any stream.
    fn remove(&self, args: &[&str]) -> Run {
        let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
            .env("HERMES_GATEWAY_HOME", &self.root)
            .args(["models", "remove"])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run hermes");
        Run(output)
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // A test that made a directory read-only must not stop the cleanup.
            for dir in [self.root.clone(), self.data(), self.models()] {
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Run(Output);

impl Run {
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.0.stdout).into_owned()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.0.stderr).into_owned()
    }

    fn succeeded(&self) -> bool {
        self.0.status.success()
    }

    /// clap's exit code for a command line it rejected.
    fn was_a_usage_error(&self) -> bool {
        self.0.status.code() == Some(2)
    }
}

/// Make `dir` read-only, and say whether that binds this process — it does not
/// for root, or on a filesystem without permissions. Found by trying.
#[cfg(unix)]
fn read_only_and_enforced(dir: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).expect("read-only");
    let probe = dir.join(".probe");
    match std::fs::write(&probe, b"x") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            false
        }
        Err(_) => true,
    }
}

#[cfg(unix)]
fn writable_again(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).expect("writable");
}

#[test]
fn a_script_asking_to_delete_without_yes_is_refused_and_nothing_changes() {
    let profile = Profile::new("no-yes");
    let file = profile.add("m", true);
    let run = profile.remove(&["m", "--delete"]);
    assert!(!run.succeeded(), "{}", run.stdout());
    assert!(run.stderr().contains("--yes"), "{}", run.stderr());
    assert!(
        run.stderr().contains("Nothing was changed"),
        "{}",
        run.stderr()
    );
    assert!(file.is_file());
    assert_eq!(profile.ids(), vec!["m".to_owned()]);
}

#[test]
fn yes_deletes_a_downloaded_file_and_its_entry_and_nothing_beside_it() {
    let profile = Profile::new("yes");
    let file = profile.add("m", true);
    let other = profile.add("other", true);
    let neighbour = profile.models().join("notes.txt");
    std::fs::write(&neighbour, b"keep me").expect("neighbour");

    let run = profile.remove(&["m", "--delete", "--yes"]);
    assert!(run.succeeded(), "{}", run.stderr());
    assert!(
        run.stdout().contains("was deleted from disk"),
        "{}",
        run.stdout()
    );
    assert!(!file.exists());
    assert!(other.is_file(), "another model's file was touched");
    assert!(neighbour.is_file(), "an unrelated file was touched");
    assert!(profile.models().is_dir(), "the directory was touched");
    assert_eq!(profile.ids(), vec!["other".to_owned()]);

    // The spelling that says what it deletes works the same.
    let run = profile.remove(&["other", "--delete-file", "--yes"]);
    assert!(run.succeeded(), "{}", run.stderr());
    assert!(!other.exists());
    assert!(profile.ids().is_empty());
}

#[test]
fn an_imported_original_is_deleted_only_with_yes_and_its_own_flag() {
    let profile = Profile::new("imported");
    let file = profile.add("m", false);

    let run = profile.remove(&["m", "--delete", "--yes"]);
    assert!(!run.succeeded());
    assert!(
        run.stderr().contains("--delete-imported-original"),
        "{}",
        run.stderr()
    );
    assert!(
        file.is_file(),
        "the user's original was deleted on --yes alone"
    );

    let run = profile.remove(&["m", "--delete", "--delete-imported-original"]);
    assert!(run.was_a_usage_error(), "{}", run.stderr());
    assert!(file.is_file(), "deleted without --yes");
    assert_eq!(profile.ids(), vec!["m".to_owned()]);

    let run = profile.remove(&["m", "--delete", "--yes", "--delete-imported-original"]);
    assert!(run.succeeded(), "{}", run.stderr());
    assert!(!file.exists());
    assert!(profile.ids().is_empty());
}

#[test]
fn flags_that_authorize_nothing_on_their_own_are_usage_errors() {
    let profile = Profile::new("usage");
    let file = profile.add("m", true);
    for args in [
        &["m", "--yes"][..],
        &["m", "--delete-imported-original"][..],
        &["m", "--delete", "--keep-file"][..],
    ] {
        let run = profile.remove(args);
        assert!(run.was_a_usage_error(), "{args:?}: {}", run.stderr());
        assert!(file.is_file());
        assert_eq!(profile.ids(), vec!["m".to_owned()]);
    }
}

#[test]
fn catalog_only_removal_keeps_the_file_and_says_so() {
    let profile = Profile::new("keep");
    let plain = profile.add("m", true);
    let explicit = profile.add("n", false);
    for (id, file, args) in [
        ("m", &plain, &["m"][..]),
        ("n", &explicit, &["n", "--keep-file"][..]),
    ] {
        let run = profile.remove(args);
        assert!(run.succeeded(), "{}", run.stderr());
        let expected = format!(
            "removed {id} from the catalog only; the file was kept at {}",
            file.display()
        );
        assert!(run.stdout().contains(&expected), "{}", run.stdout());
        assert!(!run.stdout().contains("was deleted"), "{}", run.stdout());
        assert!(file.is_file());
    }
    assert!(profile.ids().is_empty());
}

#[test]
fn a_missing_file_is_reported_as_already_missing_and_the_entry_goes() {
    let profile = Profile::new("missing");
    let file = profile.add("m", true);
    std::fs::remove_file(&file).expect("remove by hand");
    let run = profile.remove(&["m", "--delete", "--yes"]);
    assert!(run.succeeded(), "{}", run.stderr());
    assert!(run.stdout().contains("already missing"), "{}", run.stdout());
    assert!(profile.ids().is_empty());
}

#[test]
fn a_file_another_entry_names_is_refused() {
    let profile = Profile::new("shared");
    let file = profile.add("m", true);
    profile.record("twin", &file, true);
    let run = profile.remove(&["m", "--delete", "--yes"]);
    assert!(!run.succeeded());
    assert!(run.stderr().contains("twin"), "{}", run.stderr());
    assert!(file.is_file());
    assert_eq!(profile.ids().len(), 2);
}

#[cfg(unix)]
#[test]
fn a_symbolic_link_is_refused_and_its_target_survives() {
    let profile = Profile::new("link");
    let target = profile.models().join("real-weights.gguf");
    std::fs::write(&target, TEN_BYTES).expect("target");
    let link = profile.models().join("m.gguf");
    std::os::unix::fs::symlink(&target, &link).expect("link");
    profile.record("m", &link, true);

    let run = profile.remove(&["m", "--delete", "--yes"]);
    assert!(!run.succeeded());
    assert!(run.stderr().contains("symbolic link"), "{}", run.stderr());
    assert!(target.is_file(), "the link's target was deleted");
    assert!(link.is_symlink(), "the link was removed");
    assert_eq!(profile.ids(), vec!["m".to_owned()]);
}

#[cfg(unix)]
#[test]
fn a_delete_the_filesystem_refuses_is_an_error_and_changes_nothing() {
    let profile = Profile::new("denied");
    let file = profile.add("m", true);
    if !read_only_and_enforced(&profile.models()) {
        eprintln!("SKIPPED: this process is not bound by file permissions");
        return;
    }
    let run = profile.remove(&["m", "--delete", "--yes"]);
    writable_again(&profile.models());
    assert!(!run.succeeded(), "{}", run.stdout());
    assert!(
        run.stderr().contains("could not be deleted"),
        "{}",
        run.stderr()
    );
    assert!(file.is_file());
    assert_eq!(profile.ids(), vec!["m".to_owned()]);
}

#[cfg(unix)]
#[test]
fn a_catalog_that_cannot_be_saved_is_a_reported_partial_outcome_that_a_retry_finishes() {
    let profile = Profile::new("unsaved");
    let file = profile.add("m", true);
    if !read_only_and_enforced(&profile.data()) {
        eprintln!("SKIPPED: this process is not bound by file permissions");
        return;
    }
    let run = profile.remove(&["m", "--delete", "--yes"]);
    writable_again(&profile.data());
    assert!(!run.succeeded(), "a partial outcome exited zero");
    let said = run.stderr();
    assert!(said.contains("was deleted"), "{said}");
    assert!(said.contains("Run the same command again"), "{said}");
    assert!(!file.exists(), "the file was not deleted");
    assert_eq!(profile.ids(), vec!["m".to_owned()], "the entry was lost");

    let run = profile.remove(&["m", "--delete", "--yes"]);
    assert!(run.succeeded(), "{}", run.stderr());
    assert!(run.stdout().contains("already missing"), "{}", run.stdout());
    assert!(profile.ids().is_empty());
}

#[test]
fn json_reports_the_outcome_and_a_refusal_still_exits_non_zero() {
    let profile = Profile::new("json");
    let file = profile.add("m", true);

    let run = profile.remove(&["m", "--delete", "--json"]);
    assert!(!run.succeeded());
    let refusal: serde_json::Value = serde_json::from_str(&run.stdout()).expect("JSON");
    assert_eq!(refusal["error"]["code"], "confirmation_required");
    assert!(file.is_file());

    let run = profile.remove(&["m", "--delete", "--yes", "--json"]);
    assert!(run.succeeded(), "{}", run.stderr());
    let report: serde_json::Value = serde_json::from_str(&run.stdout()).expect("JSON");
    assert_eq!(report["removed"], "m");
    assert_eq!(report["file"], "deleted");
    assert_eq!(report["file_deleted"], true);
    assert_eq!(report["operation"], "delete");
    assert_eq!(report["through"], "catalog_file");
    assert!(!file.exists());
}
