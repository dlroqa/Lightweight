//! Where downloaded models are stored, on disk.
//!
//! `paths.storage_config_file()`, beside the api config and for the same
//! reason: it is an administrative decision about this machine — which disk
//! the gateway writes gigabytes onto — not a panel preference, so it is kept out
//! of `settings.json`.
//!
//! It stores **only the operator's choice**, never a derived value. `None` (or
//! no file at all, which is every installation that predates this) means "the
//! built-in default", and the default is computed from the data directory at
//! every start rather than frozen here, so an installation that never touches
//! this setting behaves exactly as it always did.
//!
//! The path is stored as the operator gave it (made absolute and validated by
//! the caller), not canonicalised: a mount point or a symlink an administrator
//! set up on purpose should keep meaning what they meant after a remount.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::atomic;
use crate::error::StoreError;

const FORMAT_VERSION: u32 = 1;

/// Where model downloads go.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// The directory new downloads are saved in. `None` means the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_dir: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
struct StorageConfigFile {
    version: u32,
    #[serde(flatten)]
    config: StorageConfig,
    /// Keys a newer build wrote, kept so a save here does not delete them.
    #[serde(flatten)]
    unknown: serde_json::Map<String, serde_json::Value>,
}

/// The storage config file, read and written whole.
#[derive(Clone, Debug)]
pub struct StorageConfigStore {
    path: PathBuf,
}

impl StorageConfigStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the config, or the default when none has been saved.
    ///
    /// A file that will not parse is an error, never a silent reset: treating a
    /// corrupt file as "no choice" would quietly send the next multi-gigabyte
    /// download to the system disk, which is precisely what an operator who
    /// chose a dedicated drive set this to prevent.
    pub fn load(&self) -> Result<StorageConfig, StoreError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(StorageConfig::default());
            }
            Err(err) => return Err(StoreError::io("reading storage config", err)),
        };
        let file: StorageConfigFile =
            serde_json::from_slice(&bytes).map_err(|err| StoreError::Unreadable {
                what: "storage config",
                path: self.path.clone(),
                reason: err.to_string(),
            })?;
        Ok(file.config)
    }

    /// Write the config atomically and owner-only, keeping unknown keys.
    pub fn save(&self, config: &StorageConfig) -> Result<(), StoreError> {
        let unknown = self.unknown_keys().unwrap_or_default();
        let file = StorageConfigFile {
            version: FORMAT_VERSION,
            config: config.clone(),
            unknown,
        };
        let mut bytes = serde_json::to_vec_pretty(&file)
            .map_err(|err| StoreError::io("encoding storage config", std::io::Error::other(err)))?;
        bytes.push(b'\n');
        atomic::write_private(&self.path, &bytes)
    }

    fn unknown_keys(&self) -> Option<serde_json::Map<String, serde_json::Value>> {
        let bytes = std::fs::read(&self.path).ok()?;
        let mut value: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&bytes).ok()?;
        for known in ["version", "models_dir"] {
            value.remove(known);
        }
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(tag: &str) -> (PathBuf, StorageConfigStore) {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "hermes-storagecfg-{tag}-{}-{unique}",
            std::process::id()
        ));
        let path = dir.join("storage.json");
        (dir, StorageConfigStore::new(path))
    }

    #[test]
    fn no_file_means_the_default_location() {
        let (_dir, store) = store("default");
        assert_eq!(store.load().expect("load"), StorageConfig::default());
        assert!(store.load().expect("load").models_dir.is_none());
    }

    #[test]
    fn a_choice_survives_a_round_trip_and_a_reset_clears_it() {
        let (dir, store) = store("roundtrip");
        let chosen = StorageConfig {
            models_dir: Some(dir.join("models-on-another-disk")),
        };
        store.save(&chosen).expect("save");
        // A second store over the same file stands in for a restarted gateway.
        let reopened = StorageConfigStore::new(store.path());
        assert_eq!(reopened.load().expect("load"), chosen);

        store.save(&StorageConfig::default()).expect("reset");
        assert!(reopened.load().expect("load").models_dir.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_corrupt_file_is_an_error_rather_than_a_silent_return_to_the_default() {
        let (dir, store) = store("corrupt");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(store.path(), b"{ not json").expect("write");
        assert!(matches!(
            store.load().expect_err("corrupt"),
            StoreError::Unreadable { .. }
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unknown_key_from_a_newer_build_survives_a_save() {
        let (dir, store) = store("forward");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(store.path(), br#"{"version":1,"quota":{"bytes":5}}"#).expect("write");
        let config = store.load().expect("load");
        store.save(&config).expect("save");
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(store.path()).expect("read")).expect("json");
        assert_eq!(raw["quota"]["bytes"], 5, "{raw}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, store) = store("mode");
        store
            .save(&StorageConfig {
                models_dir: Some(PathBuf::from("/srv/models")),
            })
            .expect("save");
        let mode = std::fs::metadata(store.path())
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "mode {mode:o}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
