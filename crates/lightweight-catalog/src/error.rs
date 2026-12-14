//! What can go wrong managing the catalog.

use std::path::PathBuf;

use lightweight_core::{Actionable, ErrorKind, Remedy, RemedyAction, SettingsSection};
use lightweight_download::DownloadError;

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("no model in the catalog with id {id:?}")]
    UnknownModel { id: String },

    #[error("no pinned model with id {id:?}")]
    UnknownManifestModel { id: String },

    #[error("there is already a model with id {id:?} in the catalog")]
    DuplicateModel { id: String },

    #[error("no file at {path}")]
    FileNotFound { path: PathBuf },

    #[error("{path} is not a GGUF file: {reason}")]
    NotAGguf { path: PathBuf, reason: String },

    #[error("{id} is loaded right now and cannot be removed")]
    InUse { id: String },

    #[error("the catalog file at {path} could not be read: {reason}")]
    CatalogUnreadable { path: PathBuf, reason: String },

    #[error("{sha256:?} is not a sha256 digest")]
    NotADigest { sha256: String },

    #[error("{alias:?} cannot be used as an alias: {problem}")]
    InvalidAlias {
        alias: String,
        problem: crate::alias::AliasProblem,
    },

    /// Said in the user's own spelling of the alias, because that is what they
    /// will look for; the model holding it is named so they can find it.
    #[error(
        "alias {alias:?} is already assigned to another model ({owner}); choose a different alias"
    )]
    AliasInUse { alias: String, owner: String },

    /// An alias spelled like a canonical id, which would make one name mean
    /// two things depending on which was looked up first.
    #[error(
        "alias {alias:?} is the id of a model ({id}); an alias must differ from every model id, so choose a different alias"
    )]
    AliasIsModelId { alias: String, id: String },

    /// The other direction: a model whose id cannot change — a pinned id, a
    /// link's file name — would arrive under a name that is already an alias.
    #[error(
        "cannot add {id:?}: that id is already the alias {alias:?} of {owner}, and one name can only mean one model; rename or clear that alias first"
    )]
    ModelIdIsAlias {
        id: String,
        alias: String,
        owner: String,
    },

    /// The storage location a download was going to use cannot be used.
    ///
    /// Raised before any bytes move (or, for a disk that fills mid-transfer,
    /// with the partial file kept), and never answered by writing somewhere
    /// else: the operator chose this location, usually to keep downloads off
    /// another disk, so a silent fallback would defeat the setting.
    #[error(
        "the model storage location cannot be used, {}: {problem}. \
         Fix it, or choose another location on the Models page; Lightweight does not fall back to another directory",
        .problem.outcome()
    )]
    StorageUnavailable {
        problem: crate::storage::StorageProblem,
    },

    /// The storage setting itself could not be read.
    #[error(
        "the model storage setting at {} could not be read, so nothing was downloaded: {reason}",
        path.display()
    )]
    StorageConfigUnreadable { path: PathBuf, reason: String },

    /// Deleting an imported model's file was asked for without the separate
    /// confirmation an imported original needs. Nothing was changed.
    #[error(
        "{id} was imported, so {} is your original file, not a copy; deleting it needs explicit confirmation. Nothing was changed",
        path.display()
    )]
    ImportedFileNeedsConfirmation { id: String, path: PathBuf },

    /// Deleting an imported model's file was asked for from somewhere other
    /// than the machine holding it. Nothing was changed. Answered with 403:
    /// the caller is authorized, just not from where it is.
    #[error(
        "{id} was imported, so {} is the user's own original file, not a copy Lightweight made. Deleting an imported original is only allowed for a request made on the machine running the gateway, to its own loopback address — never from another machine, through this machine's network (LAN) address, or relayed by a tunnel or reverse proxy, whatever API key is used, administrative or not. Nothing was changed. On that machine (over SSH, on a server without a screen), use Delete in the Lightweight app or `hermes models remove {id} --delete` (with `--yes --delete-imported-original` where there is no terminal to confirm at); from here, remove it from the list instead, which keeps the file",
        path.display()
    )]
    ImportedFileNeedsLocalRequest { id: String, path: PathBuf },

    /// The record no longer names the path the caller confirmed.
    #[error(
        "{id} now names {} rather than {}, the file that was confirmed; nothing was changed. Review the model and confirm again",
        actual.display(),
        expected.display()
    )]
    ModelPathChanged {
        id: String,
        expected: PathBuf,
        actual: PathBuf,
    },

    /// Something other than a regular file is at the model's path.
    #[error(
        "{} is {what}, not the model file {id} recorded, so it was not deleted. Nothing was changed",
        path.display()
    )]
    ModelFileNotRegular {
        id: String,
        path: PathBuf,
        what: &'static str,
    },

    /// The file at the model's path is not the size the catalog recorded.
    #[error(
        "the file at {} is {actual_bytes} bytes, but {id} was recorded as {expected_bytes}; it has changed since it was added, so it was not deleted. Nothing was changed",
        path.display()
    )]
    ModelFileChanged {
        id: String,
        path: PathBuf,
        expected_bytes: u64,
        actual_bytes: u64,
    },

    /// What was at the model's path when it was checked is not what is there
    /// now: the file, or a directory on its path, was replaced in between.
    #[error(
        "the file of {id} at {}, or a folder on its path, changed while it was being deleted, so it is no longer the file that was checked and it was not deleted. Nothing was changed",
        path.display()
    )]
    ModelFileReplaced { id: String, path: PathBuf },

    /// Another catalog record names the same file.
    #[error(
        "{} is also the file of {other}, so it was not deleted. Nothing was changed",
        path.display()
    )]
    ModelFileShared {
        id: String,
        path: PathBuf,
        other: String,
    },

    /// Neither the file nor its directory is there: most likely a drive that
    /// is not connected.
    #[error(
        "the folder holding {} is not there (is its drive or network share connected?), so whether the file still exists cannot be known. Nothing was changed. Reconnect it and try again, or remove the model from the list, which never touches the file",
        path.display()
    )]
    ModelFileUnreachable { id: String, path: PathBuf },

    /// The file could not be deleted. The record was not touched.
    #[error(
        "the file of {id} at {} could not be deleted ({reason}); the model is still installed and nothing was changed",
        path.display()
    )]
    ModelFileNotDeleted {
        id: String,
        path: PathBuf,
        reason: String,
    },

    /// The file was deleted, but the catalog could not be saved afterwards.
    /// The record is kept, now pointing at a missing file; removing the model
    /// again finishes the job.
    #[error(
        "the file of {id} at {} was deleted, but the catalog could not be saved ({reason}); {id} is still listed, as missing. Remove it again to finish (deleting it again finds the file already gone and only removes the entry)",
        path.display()
    )]
    ModelFileDeletedCatalogNotSaved {
        id: String,
        path: PathBuf,
        reason: String,
    },

    #[error(transparent)]
    Download(#[from] DownloadError),

    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
}

impl CatalogError {
    pub fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

impl Actionable for CatalogError {
    fn code(&self) -> &'static str {
        match self {
            Self::UnknownModel { .. } => "unknown_model",
            Self::UnknownManifestModel { .. } => "unknown_pinned_model",
            Self::DuplicateModel { .. } => "duplicate_model",
            Self::FileNotFound { .. } => "model_file_not_found",
            Self::NotAGguf { .. } => "not_a_gguf",
            Self::InUse { .. } => "model_in_use",
            Self::CatalogUnreadable { .. } => "catalog_unreadable",
            Self::NotADigest { .. } => "not_a_digest",
            Self::InvalidAlias { .. } => "invalid_alias",
            Self::AliasInUse { .. } => "alias_in_use",
            Self::AliasIsModelId { .. } => "alias_is_model_id",
            Self::ModelIdIsAlias { .. } => "model_id_is_alias",
            Self::StorageUnavailable { problem } => match problem {
                crate::storage::StorageProblem::InsufficientSpace { .. }
                | crate::storage::StorageProblem::DiskFull { .. } => "storage_insufficient_space",
                _ => "storage_unavailable",
            },
            Self::StorageConfigUnreadable { .. } => "storage_config_unreadable",
            Self::ImportedFileNeedsConfirmation { .. } => "imported_file_confirmation_required",
            Self::ImportedFileNeedsLocalRequest { .. } => "imported_file_local_only",
            Self::ModelPathChanged { .. } => "model_path_changed",
            Self::ModelFileNotRegular { .. } => "model_file_not_regular",
            Self::ModelFileChanged { .. } => "model_file_changed",
            Self::ModelFileReplaced { .. } => "model_file_replaced",
            Self::ModelFileShared { .. } => "model_file_shared",
            Self::ModelFileUnreachable { .. } => "model_file_unreachable",
            Self::ModelFileNotDeleted { .. } => "model_file_not_deleted",
            Self::ModelFileDeletedCatalogNotSaved { .. } => "model_file_deleted_catalog_not_saved",
            Self::Download(err) => err.code(),
            Self::Io { .. } => "io_error",
        }
    }

    fn kind(&self) -> ErrorKind {
        match self {
            Self::UnknownModel { .. }
            | Self::UnknownManifestModel { .. }
            | Self::FileNotFound { .. } => ErrorKind::NotFound,
            Self::DuplicateModel { .. }
            | Self::NotAGguf { .. }
            | Self::NotADigest { .. }
            | Self::InvalidAlias { .. }
            | Self::AliasInUse { .. }
            | Self::AliasIsModelId { .. }
            | Self::ModelIdIsAlias { .. } => ErrorKind::InvalidRequest,
            // Not an error the caller can fix by retrying, and not a failure
            // either: unloading first is a real, ordered thing to do.
            Self::InUse { .. } => ErrorKind::InvalidRequest,
            // Refusals made before anything changed: retrying unchanged is
            // refused again, and the message says what would succeed.
            Self::ImportedFileNeedsConfirmation { .. }
            | Self::ImportedFileNeedsLocalRequest { .. }
            | Self::ModelPathChanged { .. }
            | Self::ModelFileNotRegular { .. }
            | Self::ModelFileChanged { .. }
            | Self::ModelFileReplaced { .. }
            | Self::ModelFileShared { .. }
            | Self::ModelFileUnreachable { .. } => ErrorKind::InvalidRequest,
            Self::ModelFileNotDeleted { .. } | Self::ModelFileDeletedCatalogNotSaved { .. } => {
                ErrorKind::Internal
            }
            Self::CatalogUnreadable { .. } | Self::Io { .. } => ErrorKind::Internal,
            // A precondition on this machine, like low memory: retrying
            // unchanged fails again, and the remedy says what would succeed.
            Self::StorageUnavailable { .. } | Self::StorageConfigUnreadable { .. } => {
                ErrorKind::ResourceExhausted
            }
            Self::Download(err) => err.kind(),
        }
    }

    fn remedies(&self) -> Vec<Remedy> {
        match self {
            Self::InUse { .. } => vec![Remedy::new(
                "Unload the model first, then remove it",
                RemedyAction::OpenSettings {
                    section: SettingsSection::Models,
                },
            )],
            Self::NotAGguf { .. } => vec![Remedy::new(
                "Choose a .gguf file, or check that the link points at one",
                RemedyAction::OpenSettings {
                    section: SettingsSection::Models,
                },
            )],
            Self::FileNotFound { .. } | Self::UnknownModel { .. } => vec![Remedy::new(
                "Import or download the model again",
                RemedyAction::OpenSettings {
                    section: SettingsSection::Models,
                },
            )],
            Self::CatalogUnreadable { path, .. } => vec![Remedy::new(
                format!("Check permissions on {}", path.display()),
                RemedyAction::OpenSettings {
                    section: SettingsSection::Storage,
                },
            )],
            Self::AliasInUse { owner, .. } => vec![Remedy::new(
                format!("Choose a different alias, or clear the one on {owner} first"),
                RemedyAction::OpenSettings {
                    section: SettingsSection::Models,
                },
            )],
            Self::ModelIdIsAlias { owner, alias, .. } => vec![Remedy::new(
                format!("Rename or clear the alias {alias:?} on {owner}, then add the model again"),
                RemedyAction::OpenSettings {
                    section: SettingsSection::Models,
                },
            )],
            Self::StorageUnavailable { .. } | Self::StorageConfigUnreadable { .. } => {
                vec![Remedy::new(
                    "Check the model storage location on the Models page",
                    RemedyAction::OpenSettings {
                        section: SettingsSection::Models,
                    },
                )]
            }
            Self::ImportedFileNeedsLocalRequest { .. } => vec![Remedy::new(
                "Delete it on the machine running the gateway (over SSH on a server: `hermes models remove <id> --delete`), or remove it from the list only, keeping the file",
                RemedyAction::OpenSettings {
                    section: SettingsSection::Models,
                },
            )],
            Self::ModelFileShared { .. }
            | Self::ModelFileNotRegular { .. }
            | Self::ModelFileChanged { .. }
            | Self::ModelFileReplaced { .. }
            | Self::ModelFileUnreachable { .. } => vec![Remedy::new(
                "Remove it from the list only, keeping the file, or deal with the file yourself",
                RemedyAction::OpenSettings {
                    section: SettingsSection::Models,
                },
            )],
            Self::ModelFileNotDeleted { path, .. } => vec![Remedy::new(
                format!(
                    "Check that {} is writable and not open in another program, then try again",
                    path.parent().unwrap_or(path.as_path()).display()
                ),
                RemedyAction::OpenSettings {
                    section: SettingsSection::Models,
                },
            )],
            Self::ModelFileDeletedCatalogNotSaved { .. } => vec![Remedy::new(
                "Remove the model again to finish",
                RemedyAction::OpenSettings {
                    section: SettingsSection::Models,
                },
            )],
            Self::Download(err) => err.remedies(),
            _ => Vec::new(),
        }
    }

    fn http_status(&self) -> u16 {
        match self {
            // Authorized, but not from here: 403, the same status the gateway
            // gives every other machine-only control.
            Self::ImportedFileNeedsLocalRequest { .. } => 403,
            other => other.kind().http_status(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_failure_keeps_its_own_code_rather_than_being_flattened() {
        // A caller branching on "why did adding a model fail" needs the
        // download's own answer - corrupt, low disk, insecure URL - not a
        // single "catalog error".
        let err = CatalogError::Download(DownloadError::Corrupt {
            expected: "a".into(),
            actual: "b".into(),
        });
        assert_eq!(err.code(), "download_corrupt");
        assert_eq!(err.kind(), ErrorKind::Internal);
    }

    #[test]
    fn removing_a_loaded_model_is_refused_with_something_to_do_about_it() {
        let err = CatalogError::InUse { id: "qwen3".into() };
        assert_eq!(err.http_status(), 400);
        assert_eq!(err.remedies().len(), 1);
    }

    #[test]
    fn an_alias_clash_is_the_callers_to_fix_and_names_both_sides() {
        let err = CatalogError::AliasInUse {
            alias: "Coder".into(),
            owner: "qwen3".into(),
        };
        assert_eq!(err.http_status(), 400);
        assert_eq!(err.code(), "alias_in_use");
        let said = err.to_string();
        assert!(
            said.contains("\"Coder\"") && said.contains("qwen3"),
            "{said}"
        );
        assert_eq!(err.remedies().len(), 1);
    }

    #[test]
    fn an_unusable_storage_location_says_so_and_names_no_fallback() {
        let err = CatalogError::StorageUnavailable {
            problem: crate::storage::StorageProblem::NotFound {
                path: PathBuf::from("/mnt/model-storage"),
            },
        };
        assert_eq!(err.code(), "storage_unavailable");
        let said = err.to_string();
        assert!(said.contains("/mnt/model-storage"), "{said}");
        assert!(said.contains("does not fall back"), "{said}");
        assert_eq!(err.remedies().len(), 1);

        let full = CatalogError::StorageUnavailable {
            problem: crate::storage::StorageProblem::InsufficientSpace {
                path: PathBuf::from("/mnt/model-storage"),
                available: 1,
                needed: 2,
            },
        };
        assert_eq!(full.code(), "storage_insufficient_space");
    }

    #[test]
    fn an_absent_model_is_a_404_not_a_500() {
        assert_eq!(
            CatalogError::UnknownModel { id: "nope".into() }.http_status(),
            404
        );
    }
}
