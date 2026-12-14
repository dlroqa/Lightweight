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
//! Deleting an imported original is also only ever done for a request made on
//! the machine that holds it ([`Origin::SameMachine`]). A key, however
//! administrative, proves who is asking, not where they are; the file is the
//! user's own and may be the only copy, so the person deleting it has to be at
//! the machine it lives on. From anywhere else the request is refused
//! ([`CatalogError::ImportedFileNeedsLocalRequest`]) and nothing changes;
//! removing the model from the list, which keeps the file, is still allowed. A
//! file Lightweight downloaded can be deleted from anywhere the caller is
//! authorized: it can be downloaded again.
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
//! - the model was imported and the request did not come from this machine
//!   ([`CatalogError::ImportedFileNeedsLocalRequest`]);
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
//!   drive is most likely not connected, and "already deleted" would be a guess;
//! - the file, or a directory on its path, is not the one that was checked by
//!   the time it is deleted ([`CatalogError::ModelFileReplaced`]). The file is
//!   deleted through the identities taken when it was checked, never by
//!   looking its path up again; see the `pinned` module for how, per
//!   platform, and for the one narrow race POSIX leaves open.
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
use crate::pinned::{self, Identity};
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

/// Where a removal was asked from.
///
/// No default, on purpose: every caller says which it is, so a new caller
/// cannot inherit "same machine" by forgetting to think about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The machine holding the catalog: the CLI working on the catalog file,
    /// or a gateway request it has verified came from this machine (the same
    /// check that guards keys, the bind addresses and the storage location).
    SameMachine,
    /// Anywhere else, including a request relayed by a trusted proxy.
    Remote,
}

/// One removal, as asked for.
#[derive(Clone, Copy, Debug)]
pub struct RemovalRequest<'a> {
    pub file: FileAction,
    /// Where the request came from. Deleting an imported original needs
    /// [`Origin::SameMachine`].
    pub origin: Origin,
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
    inspect_pinned(store, model).map(|(state, _)| state)
}

/// [`inspect`], also returning the identity of the file that was checked when
/// it is [`FileState::Present`], so the deletion can be made on exactly that
/// file and nothing else.
fn inspect_pinned(
    store: &CatalogStore,
    model: &InstalledModel,
) -> Result<(FileState, Option<Identity>), CatalogError> {
    let path = &model.path;
    if !path.is_absolute() {
        return Err(not_regular(model, "a relative path"));
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let directory_there = path.parent().is_some_and(Path::is_dir);
            return Ok((
                if directory_there {
                    FileState::Missing
                } else {
                    FileState::Unreachable
                },
                None,
            ));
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
    // Which file is about to be checked. Taken before the checks and again
    // after them, so every check below is known to be about this one file;
    // the deletion is then made on it alone (see `pinned`).
    let before = identify(model)?;
    let metadata = std::fs::symlink_metadata(path).map_err(|_| replaced(model))?;
    if !metadata.file_type().is_file() {
        return Err(replaced(model));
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
    if identify(model)? != before {
        return Err(replaced(model));
    }
    Ok((FileState::Present, Some(before)))
}

/// The identity of the regular file at the model's path.
fn identify(model: &InstalledModel) -> Result<Identity, CatalogError> {
    match pinned::identify(&model.path) {
        Ok(Some(identity)) => Ok(identity),
        // It was a regular file a moment ago; something changed it.
        Ok(None) => Err(replaced(model)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(replaced(model)),
        Err(err) => Err(CatalogError::ModelFileNotDeleted {
            id: model.id.clone(),
            path: model.path.clone(),
            reason: err.to_string(),
        }),
    }
}

fn replaced(model: &InstalledModel) -> CatalogError {
    CatalogError::ModelFileReplaced {
        id: model.id.clone(),
        path: model.path.clone(),
    }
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
    remove_with(store, id_or_alias, request, loaded, || {})
}

/// [`remove`], with `between` run after the file is checked and before it is
/// deleted: the window a concurrent change to the filesystem would use. Only
/// the tests put anything there.
fn remove_with(
    store: &mut CatalogStore,
    id_or_alias: &str,
    request: RemovalRequest<'_>,
    loaded: Option<&str>,
    between: impl FnOnce(),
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
            if is_imported(&model) {
                // Where first: confirming harder cannot make a remote request
                // acceptable, so a remote caller is told the one thing that
                // would, rather than asked for a confirmation it cannot use.
                if request.origin != Origin::SameMachine {
                    return Err(CatalogError::ImportedFileNeedsLocalRequest {
                        id: model.id,
                        path: model.path,
                    });
                }
                if !imported_confirmed {
                    return Err(CatalogError::ImportedFileNeedsConfirmation {
                        id: model.id,
                        path: model.path,
                    });
                }
            }
            match inspect_pinned(store, &model)? {
                (FileState::Unreachable, _) => {
                    return Err(CatalogError::ModelFileUnreachable {
                        id: model.id,
                        path: model.path,
                    });
                }
                (FileState::Missing, _) => RemovedFile::AlreadyMissing,
                (FileState::Present, identity) => {
                    between();
                    delete_file(&model, identity)?;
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

/// Delete exactly the one file that was checked.
///
/// Never anything that recurses, and never by looking the path up afresh: the
/// deletion goes through the identities [`inspect_pinned`] took, so a file or
/// a directory on its path swapped in the meantime is refused
/// ([`CatalogError::ModelFileReplaced`]) instead of deleted.
fn delete_file(model: &InstalledModel, identity: Option<Identity>) -> Result<(), CatalogError> {
    let Some(identity) = identity else {
        return Err(replaced(model));
    };
    pinned::delete(&model.path, identity).map_err(|refusal| match refusal {
        pinned::Refusal::Replaced => replaced(model),
        pinned::Refusal::Failed(reason) => CatalogError::ModelFileNotDeleted {
            id: model.id.clone(),
            path: model.path.clone(),
            reason,
        },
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
        origin: Origin::SameMachine,
        expected_path: None,
    };
    const DELETE_CONFIRMED: RemovalRequest<'static> = RemovalRequest {
        file: FileAction::Delete {
            imported_confirmed: true,
        },
        origin: Origin::SameMachine,
        expected_path: None,
    };
    const KEEP: RemovalRequest<'static> = RemovalRequest {
        file: FileAction::Keep,
        origin: Origin::SameMachine,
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

    // --- The race between checking a file and deleting it ---------------------
    //
    // Each test changes the filesystem in exactly the window `remove_with`
    // exposes: after every check has passed, before the deletion. A deletion
    // that looked the path up again (`remove_file(path)`, what this replaced)
    // would delete the substituted file in every one of them; the assertions
    // that it survives are what that implementation fails.

    /// A catalog in `root` naming `root/<dir>/m.gguf`, ten bytes, imported.
    fn model_in(root: &Path, dir: &str) -> (CatalogStore, PathBuf) {
        let models = root.join(dir);
        std::fs::create_dir_all(&models).expect("models dir");
        let file = models.join("m.gguf");
        std::fs::write(&file, b"0123456789").expect("model file");
        let mut store = CatalogStore::open(root.join("catalog.json")).expect("open");
        store.insert(record("m", &file, 10, false)).expect("insert");
        store.save().expect("save");
        (store, file)
    }

    /// The same size as the model, so no size check can tell them apart.
    const SOMEONE_ELSES: &[u8] = b"not-yours!";

    #[test]
    fn a_folder_swapped_after_the_check_is_refused_and_nothing_is_deleted() {
        // No links needed, so this runs everywhere, Windows included: the
        // model's folder is moved away and a new one, holding a different
        // file under the same name and of the same size, put in its place.
        let temp = TempDir::new("race-folder");
        let (mut store, file) = model_in(&temp.0, "models");
        let moved = temp.0.join("models-moved");
        let err = remove_with(&mut store, "m", DELETE_CONFIRMED, None, || {
            std::fs::rename(temp.0.join("models"), &moved).expect("move the folder");
            std::fs::create_dir(temp.0.join("models")).expect("new folder");
            std::fs::write(&file, SOMEONE_ELSES).expect("another file");
        })
        .expect_err("refused");
        assert_eq!(err.code(), "model_file_replaced", "{err}");
        assert_eq!(std::fs::read(&file).expect("still there"), SOMEONE_ELSES);
        assert!(moved.join("m.gguf").is_file(), "the checked file was lost");
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
    }

    #[test]
    fn a_file_replaced_after_the_check_is_refused_and_the_replacement_survives() {
        let temp = TempDir::new("race-file");
        let (mut store, file) = model_in(&temp.0, "models");
        let err = remove_with(&mut store, "m", DELETE_CONFIRMED, None, || {
            let other = temp.0.join("other.gguf");
            std::fs::write(&other, SOMEONE_ELSES).expect("another file");
            std::fs::rename(&other, &file).expect("replace the model file");
        })
        .expect_err("refused");
        assert_eq!(err.code(), "model_file_replaced", "{err}");
        assert_eq!(std::fs::read(&file).expect("still there"), SOMEONE_ELSES);
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
    }

    #[test]
    fn a_file_that_vanishes_after_the_check_is_reported_and_the_record_kept() {
        let temp = TempDir::new("race-gone");
        let (mut store, file) = model_in(&temp.0, "models");
        let err = remove_with(&mut store, "m", DELETE_CONFIRMED, None, || {
            std::fs::remove_file(&file).expect("someone else deletes it");
        })
        .expect_err("refused");
        assert_eq!(err.code(), "model_file_replaced", "{err}");
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
        // Nothing is there now, so removing it again just finishes the job.
        let removal = remove(&mut store, "m", DELETE_CONFIRMED, None).expect("retry");
        assert_eq!(removal.file, RemovedFile::AlreadyMissing);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_swapped_for_a_link_after_the_check_is_refused_and_its_target_survives() {
        // The attack the check-then-delete gap invites: the model's folder
        // becomes a link to a folder the attacker cannot write to but the
        // gateway can, holding a file of the same name.
        let temp = TempDir::new("race-folder-link");
        let (mut store, file) = model_in(&temp.0, "models");
        let victim = temp.0.join("victim");
        std::fs::create_dir(&victim).expect("victim folder");
        std::fs::write(victim.join("m.gguf"), SOMEONE_ELSES).expect("victim file");
        let err = remove_with(&mut store, "m", DELETE_CONFIRMED, None, || {
            std::fs::rename(temp.0.join("models"), temp.0.join("models-moved")).expect("move");
            std::os::unix::fs::symlink(&victim, temp.0.join("models")).expect("link");
        })
        .expect_err("refused");
        assert_eq!(err.code(), "model_file_replaced", "{err}");
        assert_eq!(
            std::fs::read(victim.join("m.gguf")).expect("victim survives"),
            SOMEONE_ELSES
        );
        assert!(file.is_file(), "the path no longer reaches the victim");
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_higher_up_swapped_for_a_link_is_refused_and_its_target_survives() {
        let temp = TempDir::new("race-ancestor-link");
        let (mut store, _file) = model_in(&temp.0, "drive/models");
        let elsewhere = temp.0.join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("models")).expect("elsewhere");
        let victim = elsewhere.join("models").join("m.gguf");
        std::fs::write(&victim, SOMEONE_ELSES).expect("victim file");
        let err = remove_with(&mut store, "m", DELETE_CONFIRMED, None, || {
            std::fs::rename(temp.0.join("drive"), temp.0.join("drive-moved")).expect("move");
            std::os::unix::fs::symlink(&elsewhere, temp.0.join("drive")).expect("link");
        })
        .expect_err("refused");
        assert_eq!(err.code(), "model_file_replaced", "{err}");
        assert_eq!(
            std::fs::read(&victim).expect("victim survives"),
            SOMEONE_ELSES
        );
        assert!(temp.0.join("drive-moved/models/m.gguf").is_file());
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_swapped_for_a_link_after_the_check_is_refused_and_its_target_survives() {
        let temp = TempDir::new("race-file-link");
        let (mut store, file) = model_in(&temp.0, "models");
        let victim = temp.0.join("victim.gguf");
        std::fs::write(&victim, SOMEONE_ELSES).expect("victim file");
        let err = remove_with(&mut store, "m", DELETE_CONFIRMED, None, || {
            std::fs::remove_file(&file).expect("remove");
            std::os::unix::fs::symlink(&victim, &file).expect("link");
        })
        .expect_err("refused");
        assert_eq!(err.code(), "model_file_replaced", "{err}");
        assert_eq!(
            std::fs::read(&victim).expect("victim survives"),
            SOMEONE_ELSES
        );
        assert!(file.is_symlink(), "the link was removed");
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
    }

    #[cfg(unix)]
    #[test]
    fn a_model_whose_folder_is_reached_through_a_link_is_still_deleted() {
        // A storage location that is itself a link (a drive mounted elsewhere,
        // macOS's /var) is legitimate. What is pinned is the folder the link
        // reaches when the request is made, not the absence of links.
        let temp = TempDir::new("linked-storage");
        let real = temp.0.join("real");
        std::fs::create_dir(&real).expect("real folder");
        std::os::unix::fs::symlink(&real, temp.0.join("storage")).expect("link");
        let file = temp.0.join("storage").join("m.gguf");
        std::fs::write(&file, b"0123456789").expect("model file");
        let neighbour = real.join("notes.txt");
        std::fs::write(&neighbour, b"keep me").expect("neighbour");
        let mut store = CatalogStore::open(temp.0.join("catalog.json")).expect("open");
        store.insert(record("m", &file, 10, true)).expect("insert");
        store.save().expect("save");

        let removal = remove(&mut store, "m", DELETE, None).expect("remove");
        assert_eq!(removal.file, RemovedFile::Deleted);
        assert!(!real.join("m.gguf").exists(), "the file was not deleted");
        assert!(neighbour.is_file(), "an unrelated file was touched");
        assert!(temp.0.join("storage").is_symlink(), "the link was touched");
        assert!(on_disk(&store).is_empty());
    }

    #[test]
    fn a_hard_link_elsewhere_survives_with_its_content_and_only_the_models_name_goes() {
        // A file with a second name — a backup made with `ln`, a deduplicating
        // tool — is one file with two names. Deleting the model removes the
        // model's name only: the other name, outside the model's folder, still
        // reaches the same bytes. Disk space is not freed until the last name
        // goes; that is the filesystem's rule, documented, not hidden.
        let temp = TempDir::new("hard-link");
        let (mut store, file) = model_in(&temp.0, "models");
        let backup_dir = temp.0.join("backup");
        std::fs::create_dir(&backup_dir).expect("backup dir");
        let backup = backup_dir.join("kept.gguf");
        std::fs::hard_link(&file, &backup).expect("hard link");
        let neighbour = temp.0.join("models").join("notes.txt");
        std::fs::write(&neighbour, b"keep me").expect("neighbour");

        let removal = remove(&mut store, "m", DELETE_CONFIRMED, None).expect("remove");
        assert_eq!(removal.file, RemovedFile::Deleted);
        assert!(!file.exists(), "the model's own name is still there");
        assert_eq!(
            std::fs::read(&backup).expect("the other name survives"),
            b"0123456789"
        );
        assert_eq!(std::fs::read(&neighbour).expect("neighbour"), b"keep me");
        assert!(on_disk(&store).is_empty());
    }

    #[test]
    fn a_deletion_interrupted_before_the_catalog_was_saved_is_finished_by_a_retry() {
        // The process stops after the unlink and before the save: on the next
        // start the catalog, read from disk, still names the file, which is
        // gone. That is the one inconsistency the order allows, and it is the
        // safe one — no file outlives its record. The model shows as missing,
        // and deleting it again removes the entry and touches nothing else.
        let temp = TempDir::new("interrupted");
        let (store, file) = model_in(&temp.0, "models");
        let neighbour = temp.0.join("models").join("other.gguf");
        std::fs::write(&neighbour, SOMEONE_ELSES).expect("neighbour");
        let catalog_path = store.path().to_path_buf();
        drop(store);
        std::fs::remove_file(&file).expect("the unlink that happened");

        let mut restarted = CatalogStore::open(&catalog_path).expect("reopen after restart");
        let model = restarted.get("m").cloned().expect("the record survived");
        assert_eq!(
            inspect(&restarted, &model).expect("inspect"),
            FileState::Missing
        );
        let removal = remove(&mut restarted, "m", DELETE_CONFIRMED, None).expect("retry");
        assert_eq!(removal.file, RemovedFile::AlreadyMissing);
        assert!(on_disk(&restarted).is_empty());
        assert_eq!(std::fs::read(&neighbour).expect("neighbour"), SOMEONE_ELSES);

        // From another machine the retry of an imported model is refused like
        // any other imported deletion; removing it from the list finishes it.
        let (store, file) = model_in(&temp.0, "models-2");
        let catalog_path = store.path().to_path_buf();
        drop(store);
        std::fs::remove_file(&file).expect("the unlink that happened");
        let mut restarted = CatalogStore::open(&catalog_path).expect("reopen");
        let err = remove(&mut restarted, "m", REMOTE_CONFIRMED, None).expect_err("remote");
        assert_eq!(err.code(), "imported_file_local_only");
        let removal = remove(
            &mut restarted,
            "m",
            RemovalRequest {
                origin: Origin::Remote,
                ..KEEP
            },
            None,
        )
        .expect("list-only");
        assert_eq!(removal.file, RemovedFile::Kept);
        assert!(on_disk(&restarted).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_searched_is_refused_and_nothing_changes() {
        // A share mounted without permission to look inside, or a folder whose
        // owner locked it: the file cannot even be examined, so nothing is
        // deleted and the record stays — never "already missing".
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new("unsearchable");
        let (mut store, file) = model_in(&temp.0, "models");
        let models = temp.0.join("models");
        std::fs::set_permissions(&models, std::fs::Permissions::from_mode(0o000))
            .expect("lock the folder");
        if std::fs::symlink_metadata(&file).is_ok() {
            std::fs::set_permissions(&models, std::fs::Permissions::from_mode(0o755))
                .expect("restore");
            eprintln!("SKIPPED: this process is not bound by file permissions");
            return;
        }
        let err = remove(&mut store, "m", DELETE_CONFIRMED, None).expect_err("refused");
        std::fs::set_permissions(&models, std::fs::Permissions::from_mode(0o755)).expect("restore");
        assert_eq!(err.code(), "model_file_not_deleted", "{err}");
        assert_eq!(std::fs::read(&file).expect("intact"), b"0123456789");
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
    }

    /// Make `link` a directory junction to `target`. Junctions need no
    /// privilege, unlike symbolic links, which is why an attacker would use one.
    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        // `cmd` does not take the `\\?\` form `canonicalize` returns.
        let plain = |path: &Path| -> String {
            let text = path.to_string_lossy().into_owned();
            match text.strip_prefix(r"\\?\") {
                Some(rest) => rest.to_owned(),
                None => text.clone(),
            }
        };
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(plain(link))
            .arg(plain(target))
            .stdout(std::process::Stdio::null())
            .status()
            .expect("run mklink");
        assert!(status.success(), "mklink /J failed");
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_swapped_for_a_junction_after_the_check_is_refused_and_its_target_survives() {
        // The Windows form of the link attack: the model's folder becomes a
        // junction to a folder holding a different file of the same name and
        // size. The delete is made on a handle whose identity is compared with
        // the file that was checked, so the junction's target is never touched.
        let temp = TempDir::new("race-junction");
        let (mut store, file) = model_in(&temp.0, "models");
        let victim = temp.0.join("victim");
        std::fs::create_dir(&victim).expect("victim folder");
        std::fs::write(victim.join("m.gguf"), SOMEONE_ELSES).expect("victim file");
        let moved = temp.0.join("models-moved");
        let err = remove_with(&mut store, "m", DELETE_CONFIRMED, None, || {
            std::fs::rename(temp.0.join("models"), &moved).expect("move");
            junction(&temp.0.join("models"), &victim);
        })
        .expect_err("refused");
        assert_eq!(err.code(), "model_file_replaced", "{err}");
        assert_eq!(
            std::fs::read(victim.join("m.gguf")).expect("victim survives"),
            SOMEONE_ELSES
        );
        assert_eq!(
            std::fs::read(moved.join("m.gguf")).expect("the checked file survives"),
            b"0123456789"
        );
        assert_eq!(
            std::fs::read(&file).expect("the path reaches the victim"),
            SOMEONE_ELSES
        );
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);
        // Remove the junction itself (not its target) before cleanup.
        std::fs::remove_dir(temp.0.join("models")).expect("remove the junction");
        assert!(victim.join("m.gguf").is_file());
    }

    #[cfg(windows)]
    #[test]
    fn a_file_another_program_holds_without_delete_sharing_is_refused_cleanly() {
        // An engine or a scanner that opened the file without
        // FILE_SHARE_DELETE: Windows refuses the delete, and the removal says
        // so with nothing changed — the file, its bytes and its record stay —
        // and succeeds once the other program lets go.
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ: u32 = 0x1;
        let temp = TempDir::new("held-open");
        let (mut store, file) = model_in(&temp.0, "models");
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&file)
            .expect("hold the file open");

        let err = remove(&mut store, "m", DELETE_CONFIRMED, None).expect_err("refused");
        assert_eq!(err.code(), "model_file_not_deleted", "{err}");
        assert_eq!(std::fs::read(&file).expect("intact"), b"0123456789");
        assert_eq!(on_disk(&store), vec!["m".to_owned()]);

        drop(held);
        let removal = remove(&mut store, "m", DELETE_CONFIRMED, None).expect("retry");
        assert_eq!(removal.file, RemovedFile::Deleted);
        assert!(!file.exists());
    }

    // --- Where the request came from ---------------------------------------

    const REMOTE_CONFIRMED: RemovalRequest<'static> = RemovalRequest {
        origin: Origin::Remote,
        ..DELETE_CONFIRMED
    };

    #[test]
    fn an_imported_original_is_never_deleted_for_a_remote_request() {
        let temp = TempDir::new("remote-imported");
        let (mut store, file) = catalog_with(&temp.0, "m", false);
        for request in [
            REMOTE_CONFIRMED,
            RemovalRequest {
                origin: Origin::Remote,
                ..DELETE
            },
        ] {
            let err = remove(&mut store, "m", request, None).expect_err("refused");
            // Where comes first: no confirmation would make it acceptable.
            assert_eq!(err.code(), "imported_file_local_only");
            assert_eq!(err.http_status(), 403);
            let message = err.to_string();
            assert!(message.contains("machine running the gateway"), "{message}");
            assert!(message.contains("remove it from the list"), "{message}");
            assert!(file.is_file(), "the user's file was touched");
            assert_eq!(on_disk(&store), vec!["m".to_owned()]);
        }
        // Removing it from the list, which keeps the file, is still allowed.
        let removal = remove(
            &mut store,
            "m",
            RemovalRequest {
                origin: Origin::Remote,
                ..KEEP
            },
            None,
        )
        .expect("list-only removal");
        assert_eq!(removal.file, RemovedFile::Kept);
        assert!(file.is_file());
    }

    #[test]
    fn a_downloaded_file_is_deleted_for_an_authorized_remote_request() {
        let temp = TempDir::new("remote-downloaded");
        let (mut store, file) = catalog_with(&temp.0, "m", true);
        let removal = remove(&mut store, "m", REMOTE_CONFIRMED, None).expect("remove");
        assert_eq!(removal.file, RemovedFile::Deleted);
        assert!(!file.exists());
        assert!(on_disk(&store).is_empty());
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
