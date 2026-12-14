//! Removing a model, and deciding what becomes of its file.
//!
//! The one place that answers "what happens to the file?", shared by the
//! gateway's `DELETE /api/v1/models/{id}` and the CLI's `hermes models remove`,
//! so the two cannot disagree about it.
//!
//! There are two operations, and they are kept apart on purpose:
//!
//! - [`FileAction::Keep`] — **catalog-only removal.** The record goes; the file
//!   is not touched, whatever it is. Reported as [`RemovedFile::Kept`], never as
//!   a deletion.
//! - [`FileAction::Delete`] — **delete the model**: its file and its record.
//!   A file Lightweight downloaded is deleted on this request alone. A file the
//!   user *imported* is the user's own original (an import never copies it), so
//!   deleting it also needs [`FileAction::Delete::imported_confirmed`]; without
//!   it the request is refused and nothing changes. That second, separately
//!   named confirmation is what keeps an older client — whose "delete the file"
//!   only ever meant a downloaded file — from destroying an imported original.
//!
//! The path deleted is always the one the catalog record names. Nothing a
//! caller sends is ever used to find a file: [`RemovalRequest::expected_path`]
//! is only a precondition, compared with the record's path, so a confirmation
//! the user gave for one file cannot be applied to another.
//!
//! # What is refused, and why
//!
//! Every refusal happens before anything changes, and leaves the record and the
//! file exactly as they were:
//!
//! - the model is the one loaded ([`CatalogError::InUse`]): unloading is the
//!   user's own step, never a side effect of deleting;
//! - the record's path is not what the caller confirmed
//!   ([`CatalogError::ModelPathChanged`]);
//! - the path is not a regular file — a symbolic link, a directory, a device
//!   ([`CatalogError::ModelFileNotRegular`]). Deleting a link would remove the
//!   link and report a deletion while the bytes stayed where the link pointed;
//!   a directory is never ours to remove;
//! - the file's size is not the size recorded ([`CatalogError::ModelFileChanged`]):
//!   whatever is there now is not the file the user saw in the catalog;
//! - another record names the same file ([`CatalogError::ModelFileShared`]);
//! - the file's directory is gone ([`CatalogError::ModelFileUnreachable`]): the
//!   drive is most likely not connected, and "already deleted" would be a guess.
//!
//! A file that is simply missing from a directory that is still there is not a
//! refusal: the record goes, and the answer is [`RemovedFile::AlreadyMissing`].
//!
//! # Order, and what cannot be atomic
//!
//! Deleting a file and saving the catalog are two separate durable changes, and
//! no filesystem offers a transaction spanning both. The order is chosen so the
//! one invariant that matters holds at every instant, including a crash between
//! the two: **while the file exists, its record exists.** The file is deleted
//! first, and only then is the record removed and the catalog saved.
//!
//! - The delete fails (permission, read-only media, a file another process holds
//!   open on Windows): nothing has changed, and the error says so
//!   ([`CatalogError::ModelFileNotDeleted`]).
//! - The delete succeeds and the save fails, or the process stops between them:
//!   the record outlives its file. It is kept, shown as missing, and removing it
//!   again finishes the job ([`CatalogError::ModelFileDeletedCatalogNotSaved`]
//!   says exactly that, rather than claiming success or claiming nothing
//!   happened).
//!
//! The opposite order — save, then delete — was what this replaced: a crash or a
//! failed delete after the save could leave a file on disk that no record names,
//! which no retry could find again.

use std::path::Path;

use crate::error::CatalogError;
use crate::record::InstalledModel;
use crate::store::CatalogStore;

/// What to do with the model's file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAction {
    /// Catalog-only removal: the file is left exactly as it is.
    Keep,
    /// Delete the file and the record.
    Delete {
        /// The caller has confirmed that an *imported* original — the user's
        /// own file, never copied — is to be deleted. Ignored for a file
        /// Lightweight downloaded.
        imported_confirmed: bool,
    },
}

/// One removal, as asked for.
#[derive(Clone, Copy, Debug)]
pub struct RemovalRequest<'a> {
    pub file: FileAction,
    /// The path the caller showed the user and had confirmed. When set, the
    /// removal is refused unless the record still names exactly this path.
    /// Never used to locate a file.
    pub expected_path: Option<&'a Path>,
}

/// What became of a removed model's file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemovedFile {
    /// Deleted from disk, as asked.
    Deleted,
    /// Left where it is: a catalog-only removal.
    Kept,
    /// Asked to delete a file that was already not there, in a directory that
    /// is. Nothing was deleted, because there was nothing to delete.
    AlreadyMissing,
}

/// A removal that happened.
#[derive(Clone, Debug)]
pub struct Removal {
    /// The record that was removed, as it was.
    pub model: InstalledModel,
    pub file: RemovedFile,
}

/// What a deletion would find at the model's path, before anything changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileState {
    /// A regular file of the recorded size is there.
    Present,
    /// No file is there, but its directory is.
    Missing,
    /// Neither the file nor its directory is there.
    Unreachable,
}

/// Whether the record's file was imported, so belongs to the user.
pub const fn is_imported(model: &InstalledModel) -> bool {
    !model.is_ours_to_delete()
}

/// Look at the model's file without changing anything.
///
/// The same checks [`remove`] makes, so a caller can describe what a deletion
/// would do — or why it would be refused — before asking anyone to confirm it.
pub fn inspect(store: &CatalogStore, model: &InstalledModel) -> Result<FileState, CatalogError> {
    let path = &model.path;
    if !path.is_absolute() {
        return Err(not_regular(model, "a relative path"));
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let directory_there = path.parent().is_some_and(Path::is_dir);
            return Ok(if directory_there {
                FileState::Missing
            } else {
                FileState::Unreachable
            });
        }
        // Cannot even look (a directory without search permission): a delete
        // would fail the same way, and saying so now changes nothing.
        Err(err) => {
            return Err(CatalogError::ModelFileNotDeleted {
                id: model.id.clone(),
                path: path.clone(),
                reason: err.to_string(),
            });
        }
    };

    let kind = metadata.file_type();
    if kind.is_symlink() {
        return Err(not_regular(model, "a symbolic link"));
    }
    if kind.is_dir() {
        return Err(not_regular(model, "a directory"));
    }
    if !kind.is_file() {
        return Err(not_regular(model, "not a regular file"));
    }
    // A file the user marked read-only is one they protected, and the delete
    // itself would not stop: on Unix the file's own mode never prevents an
    // unlink, and on Windows the standard library has cleared the read-only
    // attribute to delete since Rust 1.86. So the refusal is made here, the
    // same on every platform, before anything changes. Lightweight never
    // makes a file it downloads read-only, so only a user's choice lands here.
    if metadata.permissions().readonly() {
        return Err(CatalogError::ModelFileNotDeleted {
            id: model.id.clone(),
            path: path.clone(),
            reason: "the file is read-only; clear its read-only flag first if you mean to \
                     delete it"
                .to_owned(),
        });
    }
    if metadata.len() != model.bytes {
        return Err(CatalogError::ModelFileChanged {
            id: model.id.clone(),
            path: path.clone(),
            expected_bytes: model.bytes,
            actual_bytes: metadata.len(),
        });
    }
    if let Some(other) = sharing_record(store, model) {
        return Err(CatalogError::ModelFileShared {
            id: model.id.clone(),
            path: path.clone(),
            other: other.id.clone(),
        });
    }
    Ok(FileState::Present)
}

/// Another record that names the same file, by path or once both are resolved.
fn sharing_record<'a>(
    store: &'a CatalogStore,
    model: &InstalledModel,
) -> Option<&'a InstalledModel> {
    let resolved = std::fs::canonicalize(&model.path).ok();
    store
        .models()
        .filter(|other| other.id != model.id)
        .find(|other| {
            other.path == model.path
                || resolved.as_ref().is_some_and(|mine| {
                    std::fs::canonicalize(&other.path).ok().as_ref() == Some(mine)
                })
        })
}

fn not_regular(model: &InstalledModel, what: &'static str) -> CatalogError {
    CatalogError::ModelFileNotRegular {
        id: model.id.clone(),
        path: model.path.clone(),
        what,
    }
}

/// Remove a model, by id or alias, as `request` says.
///
/// `loaded` is the catalog id of the model the engine has open, if any; that
/// model is refused. The caller is responsible for holding off concurrent
/// changes to the catalog and to the model's file (the gateway holds its one
/// model-operation lock); this function holds none of its own.
///
/// See the module documentation for the order of the steps and every refusal.
pub fn remove(
    store: &mut CatalogStore,
    id_or_alias: &str,
    request: RemovalRequest<'_>,
    loaded: Option<&str>,
) -> Result<Removal, CatalogError> {
    let Some(model) = store.resolve(id_or_alias).cloned() else {
        return Err(CatalogError::UnknownModel {
            id: id_or_alias.to_owned(),
        });
    };
    if loaded.is_some_and(|loaded| loaded == model.id) {
        return Err(CatalogError::InUse { id: model.id });
    }
    if let Some(expected) = request.expected_path
        && expected != model.path
    {
        return Err(CatalogError::ModelPathChanged {
            id: model.id,
            expected: expected.to_path_buf(),
            actual: model.path,
        });
    }

    let file = match request.file {
        FileAction::Keep => RemovedFile::Kept,
        FileAction::Delete { imported_confirmed } => {
            if is_imported(&model) && !imported_confirmed {
                return Err(CatalogError::ImportedFileNeedsConfirmation {
                    id: model.id,
                    path: model.path,
                });
            }
            match inspect(store, &model)? {
                FileState::Unreachable => {
                    return Err(CatalogError::ModelFileUnreachable {
                        id: model.id,
                        path: model.path,
                    });
                }
                FileState::Missing => RemovedFile::AlreadyMissing,
                FileState::Present => {
                    delete_file(&model)?;
                    RemovedFile::Deleted
                }
            }
        }
    };

    // The file is settled; now the record. A failure here after a deletion is
    // reported as exactly that, and the record stays (in memory as on disk) so
    // that removing it again finishes the job.
    let removed = store.remove(&model.id)?;
    if let Err(err) = store.save() {
        store.replace(removed);
        return Err(match file {
            RemovedFile::Deleted => CatalogError::ModelFileDeletedCatalogNotSaved {
                id: model.id,
                path: model.path,
                reason: err.to_string(),
            },
            RemovedFile::Kept | RemovedFile::AlreadyMissing => err,
        });
    }
    Ok(Removal {
        model: removed,
        file,
    })
}

/// Delete exactly the one file the record names.
///
/// `remove_file`, never anything that recurses. Should the path have become a
/// link between [`inspect`] and here, `remove_file` removes the link itself and
/// never what it points at.
fn delete_file(model: &InstalledModel) -> Result<(), CatalogError> {
    std::fs::remove_file(&model.path).map_err(|err| CatalogError::ModelFileNotDeleted {
        id: model.id.clone(),
        path: model.path.clone(),
        reason: err.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Integrity, Source};
    use lightweight_core::Actionable;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "hermes-removal-{tag}-{}-{unique}-{sequence}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("temp dir");
            // Resolved, as an import records it: on macOS the temp directory is
            // reached through a link.
            Self(std::fs::canonicalize(&path).expect("canonical temp dir"))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // A test that made something read-only must not stop the cleanup.
                for entry in walk(&self.0) {
                    let _ =
                        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755));
                }
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn walk(root: &Path) -> Vec<PathBuf> {
        let mut found = vec![root.to_path_buf()];
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && !path.is_symlink() {
                    found.extend(walk(&path));
                }
            }
        }
        found
    }

    fn record(id: &str, path: &Path, bytes: u64, downloaded: bool) -> InstalledModel {
        InstalledModel {
            id: id.to_owned(),
            alias: None,
            name: id.to_owned(),
            path: path.to_path_buf(),
            bytes,
            sha256: format!("{id:0>64}"),
            integrity: if downloaded {
                Integrity::Published
            } else {
                Integrity::Imported
            },
            source: if downloaded {
                Source::Link {
                    url: "https://example.com/m.gguf".into(),
                }
            } else {
                Source::Import {
                    original_path: path.to_path_buf(),
                }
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

    /// A catalog in `dir` holding one ten-byte model file.
    fn catalog_with(dir: &Path, id: &str, downloaded: bool) -> (CatalogStore, PathBuf) {
        let file = dir.join(format!("{id}.gguf"));
        std::fs::write(&file, b"0123456789").expect("model file");
        let mut store = CatalogStore::open(dir.join("catalog.json")).expect("open");
        store
            .insert(record(id, &file, 10, downloaded))
            .expect("insert");
        store.save().expect("save");
        (store, file)
    }

    const DELETE: RemovalRequest<'static> = RemovalRequest {
        file: FileAction::Delete {
            imported_confirmed: false,
        },
        expected_path: None,
    };
    const DELETE_CONFIRMED: RemovalRequest<'static> = RemovalRequest {
        file: FileAction::Delete {
            imported_confirmed: true,
        },
        expected_path: None,
    };
    const KEEP: RemovalRequest<'static> = RemovalRequest {
        file: FileAction::Keep,
        expected_path: None,
    };

    fn on_disk(store: &CatalogStore) -> Vec<String> {
        CatalogStore::open(store.path())
            .expect("reopen")
            .models()
            .map(|m| m.id.clone())
            .collect()
    }

    #[test]
    fn deleting_a_downloaded_model_removes_its_file_and_record_and_nothing_beside_it() {
        let temp = TempDir::new("downloaded");
        let (mut store, file) = catalog_with(&temp.0, "m", true);
        let neighbour = temp.0.join("notes.txt");
        std::fs::write(&neighbour, b"keep me").expect("neighbour");

        let removal = remove(&mut store, "m", DELETE, None).expect("remove");
        assert_eq!(removal.file, RemovedFile::Deleted);
        assert!(!file.exists());
        assert!(neighbour.is_file(), "an unrelated file was touched");
        assert!(temp.0.is_dir(), "the directory was touched");
        assert!(store.get("m").is_none());
        assert!(on_disk(&store).is_empty());
    }

    #[test]
    fn a_read_only_file_is_refused_on_every_platform_and_nothing_changes() {
        // The user protected it. The delete call alone would not honour that
        // (Unix ignores the file's mode; Windows std clears the attribute), so
        // the refusal must come from the check, before anything changes.
        let temp = TempDir::new("read-only");
        let (mut store, file) = catalog_with(&temp.0, "m", false);
        let mut permissions = std::fs::metadata(&file).expect("meta").permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&file, permissions).expect("read-only");

        let err = remove(&mut store, "m", DELETE_CONFIRMED, None).expect_err("refused");
        assert_eq!(err.code(), "model_file_not_deleted");
        assert!(err.to_string().contains("read-only"), "{err}");
        assert!(file.is_file(), "a read-only file was deleted");
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);

        // A catalog-only removal never looks at the file, read-only or not.
        let removal = remove(&mut store, "m", KEEP, None).expect("remove");
        assert_eq!(removal.file, RemovedFile::Kept);
        assert!(file.is_file());

        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut permissions = std::fs::metadata(&file).expect("meta").permissions();
            permissions.set_readonly(false);
            let _ = std::fs::set_permissions(&file, permissions);
        }
    }

    #[test]
    fn an_imported_original_needs_its_own_confirmation() {
        let temp = TempDir::new("imported");
        let (mut store, file) = catalog_with(&temp.0, "m", false);

        let err = remove(&mut store, "m", DELETE, None).expect_err("refused");
        assert_eq!(err.code(), "imported_file_confirmation_required");
        assert!(file.is_file(), "the user's file was touched");
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);

        let removal = remove(&mut store, "m", DELETE_CONFIRMED, None).expect("remove");
        assert_eq!(removal.file, RemovedFile::Deleted);
        assert!(!file.exists());
        assert!(on_disk(&store).is_empty());
    }

    #[test]
    fn catalog_only_removal_never_touches_the_file() {
        let temp = TempDir::new("keep");
        let (mut store, file) = catalog_with(&temp.0, "m", true);
        let removal = remove(&mut store, "m", KEEP, None).expect("remove");
        assert_eq!(removal.file, RemovedFile::Kept);
        assert!(file.is_file());
        assert!(on_disk(&store).is_empty());
    }

    #[test]
    fn the_loaded_model_is_refused_and_nothing_changes() {
        let temp = TempDir::new("loaded");
        let (mut store, file) = catalog_with(&temp.0, "m", true);
        let err = remove(&mut store, "m", DELETE, Some("m")).expect_err("refused");
        assert_eq!(err.code(), "model_in_use");
        assert!(file.is_file());
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
    }

    #[test]
    fn a_path_other_than_the_confirmed_one_is_refused() {
        let temp = TempDir::new("moved");
        let (mut store, file) = catalog_with(&temp.0, "m", true);
        let elsewhere = temp.0.join("other.gguf");
        let request = RemovalRequest {
            expected_path: Some(&elsewhere),
            ..DELETE
        };
        let err = remove(&mut store, "m", request, None).expect_err("refused");
        assert_eq!(err.code(), "model_path_changed");
        assert!(file.is_file());

        let request = RemovalRequest {
            expected_path: Some(&file),
            ..DELETE
        };
        remove(&mut store, "m", request, None).expect("the confirmed path matches");
    }

    #[test]
    fn a_file_another_record_names_is_never_deleted() {
        let temp = TempDir::new("shared");
        let (mut store, file) = catalog_with(&temp.0, "m", true);
        store
            .insert(record("twin", &file, 10, true))
            .expect("insert twin");
        store.save().expect("save");

        let err = remove(&mut store, "m", DELETE, None).expect_err("refused");
        assert_eq!(err.code(), "model_file_shared");
        assert!(file.is_file());
        assert_eq!(on_disk(&store).len(), 2);

        // Catalog-only removal is still available, and says the file was kept.
        let removal = remove(&mut store, "m", KEEP, None).expect("remove record only");
        assert_eq!(removal.file, RemovedFile::Kept);
        assert!(file.is_file());
    }

    #[test]
    fn a_file_whose_size_changed_is_not_the_one_recorded() {
        let temp = TempDir::new("changed");
        let (mut store, file) = catalog_with(&temp.0, "m", true);
        std::fs::write(&file, b"something else entirely").expect("overwrite");
        let err = remove(&mut store, "m", DELETE, None).expect_err("refused");
        assert_eq!(err.code(), "model_file_changed");
        assert!(file.is_file());
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
    }

    #[test]
    fn a_directory_at_the_path_is_never_removed() {
        let temp = TempDir::new("dir");
        let (mut store, file) = catalog_with(&temp.0, "m", true);
        std::fs::remove_file(&file).expect("remove file");
        std::fs::create_dir(&file).expect("dir in its place");
        std::fs::write(file.join("inside.txt"), b"x").expect("inside");
        let err = remove(&mut store, "m", DELETE, None).expect_err("refused");
        assert_eq!(err.code(), "model_file_not_regular");
        assert!(file.join("inside.txt").is_file());
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_at_the_path_is_refused_and_its_target_survives() {
        let temp = TempDir::new("link");
        let (mut store, file) = catalog_with(&temp.0, "m", false);
        let target = temp.0.join("real-weights.gguf");
        std::fs::rename(&file, &target).expect("move");
        std::os::unix::fs::symlink(&target, &file).expect("link");

        let err = remove(&mut store, "m", DELETE_CONFIRMED, None).expect_err("refused");
        assert_eq!(err.code(), "model_file_not_regular");
        assert!(target.is_file(), "the link's target was deleted");
        assert!(file.is_symlink(), "the link was removed");
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
    }

    #[test]
    fn a_missing_file_in_a_present_directory_is_reported_as_already_missing() {
        let temp = TempDir::new("missing");
        let (mut store, file) = catalog_with(&temp.0, "m", true);
        std::fs::remove_file(&file).expect("remove by hand");
        let removal = remove(&mut store, "m", DELETE, None).expect("remove");
        assert_eq!(removal.file, RemovedFile::AlreadyMissing);
        assert!(on_disk(&store).is_empty());
    }

    #[test]
    fn a_file_on_a_directory_that_is_gone_is_refused() {
        let temp = TempDir::new("unplugged");
        let drive = temp.0.join("drive");
        std::fs::create_dir(&drive).expect("drive");
        let (store, _file) = catalog_with(&drive, "m", true);
        // The catalog itself lives on the drive in this helper; move it off so
        // only the model's directory disappears.
        let mut moved = CatalogStore::open(temp.0.join("catalog.json")).expect("open");
        for model in store.models() {
            moved.insert(model.clone()).expect("insert");
        }
        moved.save().expect("save");
        drop(store);
        std::fs::remove_dir_all(&drive).expect("unplug");

        let err = remove(&mut moved, "m", DELETE, None).expect_err("refused");
        assert_eq!(err.code(), "model_file_unreachable");
        assert_eq!(on_disk(&moved), vec!["m".to_owned()]);
    }

    /// Whether this process ignores file permissions (root, or a filesystem
    /// without them), found by trying rather than assumed.
    #[cfg(unix)]
    fn permissions_are_enforced(read_only_dir: &Path) -> bool {
        let probe = read_only_dir.join(".probe");
        match std::fs::write(&probe, b"x") {
            Ok(()) => {
                let _ = std::fs::remove_file(&probe);
                false
            }
            Err(_) => true,
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_delete_the_filesystem_refuses_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new("denied");
        let models = temp.0.join("models");
        std::fs::create_dir(&models).expect("models");
        let file = models.join("m.gguf");
        std::fs::write(&file, b"0123456789").expect("model file");
        let mut store = CatalogStore::open(temp.0.join("catalog.json")).expect("open");
        store.insert(record("m", &file, 10, true)).expect("insert");
        store.save().expect("save");

        std::fs::set_permissions(&models, std::fs::Permissions::from_mode(0o555))
            .expect("read-only");
        if !permissions_are_enforced(&models) {
            eprintln!("SKIPPED: this process is not bound by file permissions");
            return;
        }
        let err = remove(&mut store, "m", DELETE, None).expect_err("refused");
        std::fs::set_permissions(&models, std::fs::Permissions::from_mode(0o755)).expect("restore");
        assert_eq!(err.code(), "model_file_not_deleted");
        assert!(file.is_file());
        assert!(store.get("m").is_some());
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
    }

    #[cfg(unix)]
    #[test]
    fn a_catalog_that_cannot_be_saved_after_a_delete_keeps_the_record_and_says_so() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new("unsaved");
        let models = temp.0.join("models");
        let data = temp.0.join("data");
        std::fs::create_dir(&models).expect("models");
        std::fs::create_dir(&data).expect("data");
        let file = models.join("m.gguf");
        std::fs::write(&file, b"0123456789").expect("model file");
        let mut store = CatalogStore::open(data.join("catalog.json")).expect("open");
        store.insert(record("m", &file, 10, true)).expect("insert");
        store.save().expect("save");

        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o555)).expect("read-only");
        if !permissions_are_enforced(&data) {
            eprintln!("SKIPPED: this process is not bound by file permissions");
            return;
        }
        let err = remove(&mut store, "m", DELETE, None).expect_err("partial");
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).expect("restore");
        assert_eq!(err.code(), "model_file_deleted_catalog_not_saved");
        assert!(!file.exists(), "the file was deleted");
        assert!(
            store.get("m").is_some(),
            "the record was dropped from memory"
        );
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);

        // The retry finishes the job: the file is gone, its directory is there.
        let removal = remove(&mut store, "m", DELETE, None).expect("retry");
        assert_eq!(removal.file, RemovedFile::AlreadyMissing);
        assert!(on_disk(&store).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_catalog_only_removal_that_cannot_be_saved_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new("unsaved-keep");
        let data = temp.0.join("data");
        std::fs::create_dir(&data).expect("data");
        let file = temp.0.join("m.gguf");
        std::fs::write(&file, b"0123456789").expect("model file");
        let mut store = CatalogStore::open(data.join("catalog.json")).expect("open");
        store.insert(record("m", &file, 10, true)).expect("insert");
        store.save().expect("save");

        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o555)).expect("read-only");
        if !permissions_are_enforced(&data) {
            eprintln!("SKIPPED: this process is not bound by file permissions");
            return;
        }
        let err = remove(&mut store, "m", KEEP, None).expect_err("refused");
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).expect("restore");
        assert_eq!(err.code(), "io_error");
        assert!(file.is_file());
        assert!(store.get("m").is_some());
    }

    #[test]
    fn an_unknown_model_is_not_found() {
        let temp = TempDir::new("unknown");
        let (mut store, _) = catalog_with(&temp.0, "m", true);
        let err = remove(&mut store, "nope", DELETE, None).expect_err("unknown");
        assert_eq!(err.code(), "unknown_model");
    }

    #[test]
    fn removing_by_alias_removes_the_record_it_names() {
        let temp = TempDir::new("alias");
        let (mut store, file) = catalog_with(&temp.0, "m", true);
        store.set_alias("m", Some("Fast")).expect("alias");
        let removal = remove(&mut store, "Fast", DELETE, None).expect("remove");
        assert_eq!(removal.model.id, "m");
        assert!(!file.exists());
        assert!(store.resolve("Fast").is_none());
    }
}
