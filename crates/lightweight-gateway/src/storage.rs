//! The model storage location: deciding it, and reporting it.
//!
//! One implementation shared by `PUT /api/v1/gateway/storage` and
//! `hermes config storage set`, so the panel and the command line can never
//! accept different paths. The rules themselves live in
//! [`lightweight_catalog::storage`]; this module applies them to a profile's
//! own directories and turns the result into what a caller is shown.
//!
//! How a change behaves, in one place:
//!
//! * It applies to **downloads that start after it**. A download already
//!   running finishes where it started (its destination is fixed when its job
//!   begins), and its partial file stays where it was if it is cancelled.
//! * It **moves, deletes and re-registers nothing**. Downloaded models stay at
//!   the paths the catalog records, imported files stay where they always were,
//!   and both keep loading.
//! * Choosing the default path explicitly is the same as resetting it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use lightweight_catalog::storage::{self, StorageProblem};
use lightweight_store::{StorageConfig, StorageConfigStore};
use lightweight_system_info::DataPaths;
use serde::Serialize;

/// Validate what an operator asked for. `None`, or an empty string, is a reset.
///
/// Returns the value to persist: `None` for the default, `Some(dir)` for a
/// chosen directory that exists, is writable by this process, has a private
/// staging directory ready, and is not one of Lightweight's own directories.
/// Free space is not a condition of saving: it is checked per download.
pub fn validate_choice(
    paths: &DataPaths,
    requested: Option<&str>,
) -> Result<Option<PathBuf>, StorageProblem> {
    let Some(raw) = requested.filter(|raw| !raw.trim().is_empty()) else {
        return Ok(None);
    };
    let chosen = storage::parse_choice(raw)?;
    let default = paths.models_dir();
    if chosen == default
        || (chosen.canonicalize().ok())
            .is_some_and(|real| default.canonicalize().ok() == Some(real))
    {
        return Ok(None);
    }
    storage::ensure_not_reserved(
        &chosen,
        paths.config_dir(),
        paths.data_dir(),
        &paths.downloads_dir(),
    )?;
    // No free-space minimum here: how much room is needed depends on the
    // download, so it is checked against that download's size when it starts.
    // The free space is reported back so the operator can judge it.
    storage::prepare(&chosen, 0)?;
    Ok(Some(chosen))
}

/// Validate and persist in one step. The store is written only once the
/// directory has passed every check, so a refused path changes nothing.
pub fn save_choice(
    paths: &DataPaths,
    store: &StorageConfigStore,
    requested: Option<&str>,
) -> Result<Option<PathBuf>, SaveFailure> {
    let chosen = validate_choice(paths, requested).map_err(SaveFailure::Refused)?;
    store
        .save(&StorageConfig {
            models_dir: chosen.clone(),
        })
        .map_err(|err| SaveFailure::Store(err.to_string()))?;
    tracing::info!(
        target: lightweight_observability::targets::MODEL,
        directory = %chosen.as_deref().unwrap_or(&paths.models_dir()).display(),
        custom = chosen.is_some(),
        "model storage location changed; it applies to downloads that start from now on"
    );
    Ok(chosen)
}

/// Why a save did not happen.
#[derive(Debug)]
pub enum SaveFailure {
    /// The directory cannot be used; the operator can fix this.
    Refused(StorageProblem),
    /// The setting could not be written.
    Store(String),
}

/// The storage location, as the panel shows it.
#[derive(Clone, Debug, Serialize)]
pub struct StorageReport {
    /// Where the next download goes.
    pub effective: PathBuf,
    /// The built-in default.
    pub default: PathBuf,
    /// The operator's choice; `None` means the default is in use.
    pub custom: Option<PathBuf>,
    /// Where partial downloads for the effective location are kept.
    pub staging: PathBuf,
    /// `ok`, `unavailable` (the chosen directory cannot be used right now) or
    /// `unreadable` (the setting itself cannot be read).
    pub state: &'static str,
    pub problem: Option<ProblemView>,
    pub available_bytes: Option<u64>,
    /// Whether this caller may change the setting: only one on the gateway's
    /// own machine may, as for the bind configuration and the keys.
    pub can_change: bool,
    /// Lets a desktop shell prove it shares this machine before it offers a
    /// local directory picker. `None` when no marker could be written.
    pub instance: Option<InstanceView>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProblemView {
    pub code: &'static str,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct InstanceView {
    pub id: String,
    pub marker: PathBuf,
}

/// Build the report. Read-only on the chosen directory: nothing is written to
/// it, so a status view may ask as often as it likes.
pub fn report(
    paths: &DataPaths,
    can_change: bool,
    instance: Option<InstanceView>,
) -> StorageReport {
    let store = StorageConfigStore::new(paths.storage_config_file());
    let default = paths.models_dir();
    let (custom, state, problem) = match store.load() {
        Ok(StorageConfig { models_dir: None }) => (None, "ok", None),
        Ok(StorageConfig {
            models_dir: Some(dir),
        }) => match storage::inspect(&dir) {
            Ok(()) => (Some(dir), "ok", None),
            Err(problem) => (
                Some(dir),
                "unavailable",
                Some(ProblemView {
                    code: problem.code(),
                    message: problem.to_string(),
                }),
            ),
        },
        Err(err) => (
            None,
            "unreadable",
            Some(ProblemView {
                code: "storage_config_unreadable",
                message: format!(
                    "the storage setting could not be read, so downloads are refused until it \
                     is fixed or saved again: {err}"
                ),
            }),
        ),
    };
    let effective = custom.clone().unwrap_or_else(|| default.clone());
    let staging = if custom.is_some() {
        effective.join(storage::STAGING_DIR_NAME)
    } else {
        paths.downloads_dir()
    };
    StorageReport {
        available_bytes: storage::available_bytes(&effective),
        effective,
        default,
        custom,
        staging,
        state,
        problem,
        can_change,
        instance,
    }
}

/// The random id written to [`DataPaths::gateway_instance_file`], once per
/// process.
///
/// A desktop shell reads the file at the reported path and compares: equal
/// contents prove it can see this gateway's filesystem, which is what makes a
/// local directory picker meaningful. The id is not a secret — it grants
/// nothing — and is regenerated at each start, so a stale file from an earlier
/// run proves nothing.
pub fn instance_marker(paths: &DataPaths) -> Option<InstanceView> {
    // Keyed by marker path: one id per profile this process serves, written
    // once. A process normally serves one, but tests run several.
    static INSTANCES: OnceLock<std::sync::Mutex<HashMap<PathBuf, String>>> = OnceLock::new();
    let marker = paths.gateway_instance_file();
    let id = {
        let mut ids = INSTANCES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(id) = ids.get(&marker) {
            id.clone()
        } else {
            let id = lightweight_store::generate_secret().ok()?;
            lightweight_store::atomic::write_private(&marker, id.as_bytes()).ok()?;
            ids.insert(marker.clone(), id.clone());
            id
        }
    };
    // Another gateway on the same profile may have written its own id since.
    // Reporting a marker that no longer holds this id would make the shell's
    // check fail anyway; saying nothing is the honest answer.
    match std::fs::read_to_string(&marker) {
        Ok(contents) if contents.trim() == id => Some(InstanceView { id, marker }),
        _ => None,
    }
}

/// The directory a profile stores downloads in right now, for reports that
/// describe the disk. Falls back to the default only for *display* when the
/// setting cannot be read; downloads themselves never fall back.
pub fn effective_models_dir(paths: &DataPaths) -> PathBuf {
    StorageConfigStore::new(paths.storage_config_file())
        .load()
        .ok()
        .and_then(|config| config.models_dir)
        .unwrap_or_else(|| paths.models_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(tag: &str) -> (PathBuf, DataPaths) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "hermes-gw-storage-{tag}-{}-{sequence}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let paths = DataPaths::rooted_at(&root);
        paths.create_all().expect("profile");
        (root, paths)
    }

    #[test]
    fn an_untouched_profile_reports_the_default_exactly_as_before() {
        let (root, paths) = profile("untouched");
        let report = report(&paths, true, None);
        assert_eq!(report.effective, paths.models_dir());
        assert_eq!(report.custom, None);
        assert_eq!(report.staging, paths.downloads_dir());
        assert_eq!(report.state, "ok");
        assert!(
            !paths.storage_config_file().exists(),
            "reading writes nothing"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_saved_choice_is_what_the_next_report_and_a_restart_see() {
        let (root, paths) = profile("saved");
        let chosen = root.join("mnt-models");
        std::fs::create_dir_all(&chosen).expect("dir");
        let store = StorageConfigStore::new(paths.storage_config_file());
        let saved = save_choice(&paths, &store, chosen.to_str()).expect("saved");
        assert_eq!(saved.as_deref(), Some(chosen.as_path()));

        // A fresh store over the same file is a restarted gateway.
        let after_restart = report(&paths, false, None);
        assert_eq!(after_restart.effective, chosen);
        assert_eq!(after_restart.custom.as_deref(), Some(chosen.as_path()));
        assert_eq!(
            after_restart.staging,
            chosen.join(storage::STAGING_DIR_NAME)
        );
        assert!(!after_restart.can_change);
        assert_eq!(effective_models_dir(&paths), chosen);

        // Reset, by empty input and by naming the default itself.
        save_choice(&paths, &store, Some("")).expect("reset");
        assert_eq!(report(&paths, true, None).custom, None);
        save_choice(&paths, &store, chosen.to_str()).expect("again");
        save_choice(&paths, &store, paths.models_dir().to_str()).expect("default by name");
        assert_eq!(report(&paths, true, None).custom, None);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_refused_path_changes_nothing() {
        let (root, paths) = profile("refused");
        let good = root.join("good");
        std::fs::create_dir_all(&good).expect("dir");
        let store = StorageConfigStore::new(paths.storage_config_file());
        save_choice(&paths, &store, good.to_str()).expect("good");

        for bad in [
            "relative/models".to_owned(),
            root.join("absent").display().to_string(),
            paths.config_dir().display().to_string(),
        ] {
            assert!(
                matches!(
                    save_choice(&paths, &store, Some(&bad)),
                    Err(SaveFailure::Refused(_))
                ),
                "{bad}"
            );
            assert_eq!(
                report(&paths, true, None).custom.as_deref(),
                Some(good.as_path())
            );
        }
        assert!(!root.join("absent").exists());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_chosen_directory_that_disappears_is_reported_not_replaced() {
        let (root, paths) = profile("gone");
        let chosen = root.join("usb");
        std::fs::create_dir_all(&chosen).expect("dir");
        let store = StorageConfigStore::new(paths.storage_config_file());
        save_choice(&paths, &store, chosen.to_str()).expect("saved");
        std::fs::remove_dir_all(&chosen).expect("unplug");

        let report = report(&paths, true, None);
        assert_eq!(report.state, "unavailable");
        assert_eq!(
            report.effective, chosen,
            "still the chosen one, never the default"
        );
        assert_eq!(
            report.problem.as_ref().map(|problem| problem.code),
            Some("storage_path_not_found")
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_unreadable_setting_is_said_and_does_not_pretend_to_be_the_default() {
        let (root, paths) = profile("unreadable");
        std::fs::write(paths.storage_config_file(), b"{ nope").expect("corrupt");
        let report = report(&paths, true, None);
        assert_eq!(report.state, "unreadable");
        assert_eq!(
            report.problem.as_ref().map(|problem| problem.code),
            Some("storage_config_unreadable")
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_instance_marker_holds_the_reported_id() {
        let (root, paths) = profile("instance");
        let view = instance_marker(&paths).expect("marker");
        assert_eq!(view.marker, paths.gateway_instance_file());
        assert_eq!(
            std::fs::read_to_string(&view.marker).expect("read").trim(),
            view.id
        );
        assert!(view.id.len() >= 32 && view.id.bytes().all(|b| b.is_ascii_hexdigit()));
        std::fs::remove_dir_all(&root).ok();
    }
}
