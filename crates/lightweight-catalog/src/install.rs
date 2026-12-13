//! Getting a model into the catalog: from disk, from the pinned list, or from a
//! link.
//!
//! The three routes converge on the same three steps — get the bytes, learn
//! their digest, read the GGUF header — and differ only in how much can be
//! promised about the bytes afterwards. That difference is carried in
//! [`Integrity`] and is never smoothed over: a download with no digest to check
//! against is *recorded*, not verified, and the catalog says so.
//!
//! Two rules that are easy to miss and expensive to get wrong:
//!
//! * **An import references the file where it is; it does not copy it.** A user
//!   who already has a 4 GB model should not need 8 GB to add it. The
//!   consequence is that removing an imported model must never delete the file,
//!   because it is not ours — only a downloaded model lives in our directory.
//! * **A downloaded file lands in the cache and is moved into place only once
//!   it has passed.** `models_dir` therefore never contains a partial or
//!   unverified file, which is what makes scanning it safe.

use std::path::{Path, PathBuf};

use lightweight_download::{Fetch, ProgressSink};
use lightweight_gguf::{GgufFile, ModelMetadata};
use lightweight_observability::targets;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::error::CatalogError;
use crate::manifest::{self, CatalogModel};
use crate::record::{InstalledModel, Integrity, Source, slug_for};
use crate::storage::{self, Destination};
use crate::store::CatalogStore;

/// `EXDEV`: a rename across filesystems.
///
/// `std::io::ErrorKind::CrossesDevices` is still unstable, so the raw code is
/// matched, exactly as the download layer matches `ENOSPC`. Windows reports
/// `ERROR_NOT_SAME_DEVICE`.
const CROSS_DEVICE_ERRNO: i32 = if cfg!(windows) { 17 } else { 18 };

/// What stage an install has reached.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum InstallProgress {
    /// Working out where the file is and what its digest should be.
    Resolving,
    Downloading {
        downloaded: u64,
        total: Option<u64>,
    },
    /// Hashing a file that is already on disk, during an import.
    Hashing {
        done: u64,
        total: u64,
    },
    /// Reading the GGUF header.
    Reading,
    Done,
}

/// Where a model should come from.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "from", rename_all = "snake_case")]
pub enum AddModel {
    /// One of the pinned models.
    Pinned { id: String },
    /// A direct https link, with an optional digest to check it against.
    Link {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
    },
}

impl AddModel {
    /// A name for the model this asks for, safe to show anywhere: the pinned
    /// id, or the file name a link's model will be saved under. Never the link
    /// itself, whose query string can carry a token.
    pub fn display_name(&self) -> String {
        match self {
            Self::Pinned { id } => id.clone(),
            Self::Link { url, .. } => file_name_from_url(url),
        }
    }
}

/// Adds models to the catalog.
#[derive(Debug)]
pub struct Installer {
    client: reqwest::Client,
    /// Where downloaded weights end up.
    models_dir: PathBuf,
    /// Where a transfer runs before it has passed verification.
    downloads_dir: PathBuf,
}

impl Installer {
    pub fn new(
        models_dir: impl Into<PathBuf>,
        downloads_dir: impl Into<PathBuf>,
    ) -> Result<Self, CatalogError> {
        Ok(Self {
            client: lightweight_download::client(concat!(
                "hermes-gateway/",
                env!("CARGO_PKG_VERSION")
            ))?,
            models_dir: models_dir.into(),
            downloads_dir: downloads_dir.into(),
        })
    }

    /// Register a model that is already on this machine.
    ///
    /// The file is left where it is. What this costs is one full read to
    /// compute the digest, which is what makes a later corruption detectable.
    /// Register a model that is already on this machine.
    ///
    /// Composes [`Installer::scan_local`] and [`Installer::commit`]. Callers
    /// that hold the catalog behind a lock should use those two directly, so
    /// the lock is not held across the hashing — see the note on
    /// [`Installer::fetch`].
    pub async fn import(
        &self,
        store: &mut CatalogStore,
        path: impl AsRef<Path>,
        progress: &mpsc::Sender<InstallProgress>,
    ) -> Result<InstalledModel, CatalogError> {
        let scanned = self.scan_local(path, progress).await?;
        let record = Self::commit(store, scanned)?;
        let _ = progress.try_send(InstallProgress::Done);
        Ok(record)
    }

    /// Fetch a model and register it.
    ///
    /// Composes [`Installer::plan`], [`Installer::already_installed`],
    /// [`Installer::fetch`] and [`Installer::commit`].
    pub async fn add(
        &self,
        store: &mut CatalogStore,
        request: &AddModel,
        progress: &mpsc::Sender<InstallProgress>,
        cancel: &CancellationToken,
    ) -> Result<InstalledModel, CatalogError> {
        self.add_into(
            store,
            request,
            &self.default_destination(),
            progress,
            cancel,
        )
        .await
    }

    /// [`Installer::add`], into a given [`Destination`].
    pub async fn add_into(
        &self,
        store: &mut CatalogStore,
        request: &AddModel,
        destination: &Destination,
        progress: &mpsc::Sender<InstallProgress>,
        cancel: &CancellationToken,
    ) -> Result<InstalledModel, CatalogError> {
        let _ = progress.try_send(InstallProgress::Resolving);
        let plan = self.plan(request).await?;
        store.ensure_id_unaliased(&plan.id)?;
        if let Some(existing) = Self::already_installed(store, &plan) {
            let _ = progress.try_send(InstallProgress::Done);
            return Ok(existing);
        }
        let replaceable = Self::replaceable(store, &plan);
        let scanned = self
            .fetch_into(&plan, destination, replaceable.as_deref(), progress, cancel)
            .await?;
        let record = Self::commit(store, scanned)?;
        let _ = progress.try_send(InstallProgress::Done);
        Ok(record)
    }

    /// Hash a local file and read its header. **Touches no catalog.**
    pub async fn scan_local(
        &self,
        path: impl AsRef<Path>,
        progress: &mpsc::Sender<InstallProgress>,
    ) -> Result<Scanned, CatalogError> {
        let path = path.as_ref().to_path_buf();
        if !path.is_file() {
            return Err(CatalogError::FileNotFound { path });
        }
        // Absolute, so the record still resolves if the process later runs from
        // a different working directory. Reported rather than quietly falling
        // back to what was given: a catalog entry whose path only works from
        // one directory is a model that goes missing later, for a reason nobody
        // will connect to the import.
        let path = path
            .canonicalize()
            .map_err(|err| CatalogError::io("resolving the model's path", err))?;

        let sink = progress.clone();
        let hash_path = path.clone();
        let (sha256, bytes) = tokio::task::spawn_blocking(move || {
            lightweight_download::hash_file(&hash_path, &move |done, total| {
                // `hash_file` reads the size before it starts, so the total is
                // always known here; `done` is the honest fallback if that ever
                // changes, since it never reports more than has been read.
                let _ = sink.try_send(InstallProgress::Hashing {
                    done,
                    total: total.unwrap_or(done),
                });
            })
        })
        .await
        .map_err(|err| CatalogError::io("hashing the model", std::io::Error::other(err)))??;

        let _ = progress.try_send(InstallProgress::Reading);
        let metadata = read_header(&path)?;

        Ok(Scanned {
            // An import has no id yet: it is derived from the file name when
            // the catalog is locked, because that is when a free one can be
            // chosen.
            id: None,
            source: Source::Import {
                original_path: path.clone(),
            },
            path,
            bytes,
            sha256,
            integrity: Integrity::Imported,
            metadata,
        })
    }

    /// Whether this exact file is already installed under the planned id.
    ///
    /// Only ever true when the plan carries a digest to compare against:
    /// without one there is nothing to prove the file on disk is the file the
    /// URL now points at, so it is fetched again.
    pub fn already_installed(store: &CatalogStore, plan: &Plan) -> Option<InstalledModel> {
        let expected = plan.expected_sha256.as_deref()?;
        let existing = store.get(&plan.id)?;
        (existing.is_present() && existing.sha256.eq_ignore_ascii_case(expected))
            .then(|| existing.clone())
    }

    /// Download, verify, and read the header. **Touches no catalog.**
    ///
    /// Deliberately takes no store: this is the long part — minutes for a
    /// gigabyte — and a caller holding a lock across it would block every read
    /// of the catalog for the duration, including the listing a UI uses to show
    /// the download's own progress.
    pub async fn fetch(
        &self,
        plan: &Plan,
        progress: &mpsc::Sender<InstallProgress>,
        cancel: &CancellationToken,
    ) -> Result<Scanned, CatalogError> {
        self.fetch_into(plan, &self.default_destination(), None, progress, cancel)
            .await
    }

    /// Where downloads go when no other location has been chosen: the
    /// directories this installer was built with.
    pub fn default_destination(&self) -> Destination {
        Destination {
            models_dir: self.models_dir.clone(),
            staging_dir: self.downloads_dir.clone(),
            custom: false,
        }
    }

    /// The file a download of `plan` may replace: the one the catalog already
    /// records under the same id, when that file is one we downloaded.
    ///
    /// Anything else with the same name — a file the user put there, an
    /// imported model, a file left behind by a removed record — is not ours
    /// and is stepped around rather than overwritten.
    pub fn replaceable(store: &CatalogStore, plan: &Plan) -> Option<PathBuf> {
        store
            .get(&plan.id)
            .filter(|existing| existing.is_ours_to_delete())
            .map(|existing| existing.path.clone())
    }

    /// [`Installer::fetch`], into a given [`Destination`].
    ///
    /// The destination is the job's for its whole life: decided when the job
    /// starts and never re-read, so changing the storage setting while this
    /// runs affects the next download, not this one.
    ///
    /// For an operator-chosen destination the directory must already exist
    /// (see [`crate::storage`]); the partial file is checked not to be a link,
    /// and, when the size is known in advance, the free space is checked
    /// before any bytes move. The finished file is placed under its own name
    /// unless something that is not `replaceable` already has that name, in
    /// which case a numbered name is used: nothing that is not ours is ever
    /// overwritten.
    pub async fn fetch_into(
        &self,
        plan: &Plan,
        destination: &Destination,
        replaceable: Option<&Path>,
        progress: &mpsc::Sender<InstallProgress>,
        cancel: &CancellationToken,
    ) -> Result<Scanned, CatalogError> {
        if destination.custom {
            // Never created: a missing directory is an unmounted drive or a
            // typo, and either way the operator is told.
            storage::inspect(&destination.models_dir)
                .map_err(|problem| CatalogError::StorageUnavailable { problem })?;
        } else {
            std::fs::create_dir_all(&destination.staging_dir)
                .map_err(|err| CatalogError::io("creating the downloads directory", err))?;
            std::fs::create_dir_all(&destination.models_dir)
                .map_err(|err| CatalogError::io("creating the models directory", err))?;
        }

        let staged = destination.staging_dir.join(&plan.file_name);
        let partial = lightweight_download::partial_path(&staged);
        if destination.custom {
            refuse_links(&staged)?;
            refuse_links(&partial)?;
        }
        // When the size is recorded in advance, refuse before any request is
        // made. Bytes already in a partial file from an earlier attempt count
        // towards it: resuming needs only the rest.
        let room = Room::of(destination);
        if let Some(total) = plan.total_size {
            let already = std::fs::metadata(&partial)
                .map(|meta| meta.len())
                .unwrap_or(0);
            room.check(total.saturating_sub(already), total)
                .map_err(|problem| CatalogError::StorageUnavailable { problem })?;
        }
        let sink = progress.clone();
        // And when the size is only learned from the response, check then,
        // before a byte is written. With no size at all there is nothing to
        // check; a disk that fills mid-transfer is reported below.
        let guard_room = room.clone();
        let guard = move |remaining: u64, total: u64| {
            guard_room
                .check(remaining, total)
                .map_err(|problem| match problem {
                    storage::StorageProblem::InsufficientSpace { path, needed, .. } => {
                        lightweight_download::DownloadError::LowDisk { path, needed }
                    }
                    other => lightweight_download::DownloadError::io(
                        other.to_string(),
                        std::io::Error::other("storage check"),
                    ),
                })
        };
        let fetched = lightweight_download::fetch_checked(
            &self.client,
            Fetch {
                url: &plan.url,
                destination: &staged,
                expected_sha256: plan.expected_sha256.as_deref(),
                total_size: plan.total_size,
                what: "the model",
            },
            &guard,
            &(move |downloaded, total| {
                let _ = sink.try_send(InstallProgress::Downloading { downloaded, total });
            }) as ProgressSink<'_>,
            cancel,
        )
        .await
        .map_err(|err| room.explain(err))?;

        // A link that redirected to an error page produces a perfectly valid
        // file that is not a model. Checked before it is moved into the models
        // directory, so nothing that fails this is ever kept.
        let _ = progress.try_send(InstallProgress::Reading);
        let metadata = match read_header(&staged) {
            Ok(metadata) => metadata,
            Err(err) => {
                let _ = std::fs::remove_file(&staged);
                return Err(err);
            }
        };

        let final_path = place(
            &staged,
            &destination.models_dir,
            &plan.file_name,
            replaceable,
        )?;

        tracing::info!(
            target: targets::MODEL,
            id = %plan.id,
            // The host, never the whole link: a URL can carry a token in its
            // query string, and a log file is exactly where that must not go.
            host = %host_of(&plan.url),
            integrity = ?plan.integrity,
            bytes = fetched.bytes,
            "model downloaded"
        );

        Ok(Scanned {
            id: Some(plan.id.clone()),
            path: final_path,
            bytes: fetched.bytes,
            sha256: fetched.sha256,
            integrity: plan.integrity,
            source: plan.source.clone(),
            metadata,
        })
    }

    /// Put a scanned file into the catalog and persist it.
    ///
    /// The only phase that needs the catalog, and it is all local work.
    pub fn commit(
        store: &mut CatalogStore,
        scanned: Scanned,
    ) -> Result<InstalledModel, CatalogError> {
        // The same bytes twice is not an error, and installing them twice under
        // two ids would be. Only applies to an import: a download already knows
        // the id it is replacing.
        if scanned.id.is_none()
            && let Some(existing) = store.by_digest(&scanned.sha256)
        {
            return Ok(existing.clone());
        }

        // An id we choose steps around every existing name; one we were
        // given cannot, and is refused if it is already someone's alias —
        // checked again here, under the lock, because the alias may have been
        // set while the download ran.
        let id = match &scanned.id {
            Some(id) => {
                store.ensure_id_unaliased(id)?;
                id.clone()
            }
            None => store.free_id(&slug_for(&scanned.path)),
        };
        let replacing = scanned.id.is_some();
        let mut record = InstalledModel::new(
            id,
            &scanned.path,
            scanned.bytes,
            &scanned.sha256,
            scanned.integrity,
            scanned.source,
            &scanned.metadata,
        );

        if replacing {
            // A re-download is new bytes under a known id, so the old record
            // describes a file that is gone — but the name the user gave the
            // model is about the model, not the bytes, and is kept.
            record.alias = store.get(&record.id).and_then(|old| old.alias.clone());
            store.replace(record.clone());
        } else {
            store.insert(record.clone())?;
        }
        store.save()?;

        tracing::info!(
            target: targets::MODEL,
            id = %record.id,
            architecture = %record.architecture,
            bytes = record.bytes,
            integrity = ?record.integrity,
            "model added to the catalog"
        );
        Ok(record)
    }

    /// Work out what to fetch, and what can be promised about it.
    ///
    /// May make one small metadata request (the HuggingFace digest lookup), so
    /// it is async — and takes no catalog, so that call is not made under a
    /// lock either.
    pub async fn plan(&self, request: &AddModel) -> Result<Plan, CatalogError> {
        match request {
            AddModel::Pinned { id } => {
                let model: &CatalogModel = manifest::by_id(id)
                    .ok_or_else(|| CatalogError::UnknownManifestModel { id: id.clone() })?;
                if !manifest::is_recorded(model) {
                    // Refusing beats downgrading: a pinned model exists
                    // precisely so its digest is known in advance.
                    return Err(CatalogError::UnknownManifestModel {
                        id: format!("{id} (its digest has not been recorded)"),
                    });
                }
                Ok(Plan {
                    id: model.id.to_owned(),
                    file_name: model.file_name().to_owned(),
                    url: model.url(),
                    expected_sha256: Some(model.sha256.to_owned()),
                    total_size: Some(model.size),
                    integrity: Integrity::Manifest,
                    source: Source::Manifest {
                        manifest_id: model.id.to_owned(),
                        url: model.url(),
                    },
                })
            }
            AddModel::Link { url, sha256 } => {
                let url = url.trim().to_owned();
                if let Some(supplied) = sha256 {
                    let supplied = supplied.trim();
                    if supplied.len() != 64 || !supplied.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err(CatalogError::NotADigest {
                            sha256: supplied.to_owned(),
                        });
                    }
                }

                let file_name = file_name_from_url(&url);
                // A digest the host published is better than none, and costs
                // one small JSON call. Absent that, the user's own digest. If
                // neither exists the download is recorded rather than verified.
                let published = match (&sha256, crate::hf::parse_resolve_link(&url)) {
                    (None, Some(link)) => crate::hf::published_digest(&self.client, &link).await,
                    _ => None,
                };

                let (expected, total, integrity) = match (sha256, published) {
                    (Some(supplied), _) => (
                        Some(supplied.trim().to_ascii_lowercase()),
                        None,
                        Integrity::Supplied,
                    ),
                    (None, Some((digest, size))) => {
                        (Some(digest), Some(size), Integrity::Published)
                    }
                    (None, None) => (None, None, Integrity::Recorded),
                };

                Ok(Plan {
                    id: slug_for(Path::new(&file_name)),
                    file_name,
                    expected_sha256: expected,
                    total_size: total,
                    integrity,
                    source: Source::Link {
                        url: strip_query(&url),
                    },
                    url,
                })
            }
        }
    }
}

/// What one download is going to do, decided before any bytes move.
#[derive(Clone, Debug)]
pub struct Plan {
    /// The catalog id this will be installed under.
    pub id: String,
    /// The file name it is stored as, taken from the URL but never trusted.
    pub file_name: String,
    pub url: String,
    /// The digest to check against, when one could be established.
    pub expected_sha256: Option<String>,
    pub total_size: Option<u64>,
    pub integrity: Integrity,
    pub source: Source,
}

/// A file that is on disk, hashed, and confirmed to be a GGUF.
///
/// The result of the long phase, and everything [`Installer::commit`] needs. It
/// exists so that the hashing and the downloading happen with no catalog lock
/// held.
#[derive(Clone, Debug)]
pub struct Scanned {
    /// The id a download already chose; `None` for an import, whose id is
    /// derived when the catalog is locked.
    pub id: Option<String>,
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
    pub integrity: Integrity,
    pub source: Source,
    pub metadata: ModelMetadata,
}

/// Read a GGUF header, reporting a file that is not one as such.
///
/// Public because the load path asks the same question of the same file, and a
/// second copy of "is this a model?" is a second answer waiting to disagree.
pub fn read_header(path: &Path) -> Result<ModelMetadata, CatalogError> {
    let file = GgufFile::open(path).map_err(|err| CatalogError::NotAGguf {
        path: path.to_path_buf(),
        reason: err.to_string(),
    })?;
    ModelMetadata::from_file(&file).map_err(|err| CatalogError::NotAGguf {
        path: path.to_path_buf(),
        reason: err.to_string(),
    })
}

/// The disk space a download needs, and where.
///
/// The partial file grows in the staging directory, so that filesystem must
/// hold what is still to come. When the models directory is on another
/// filesystem the finished file is *copied* there (see [`move_into_place`]), so
/// that one must hold the whole file as well. When it cannot be told whether
/// the two are one filesystem, only the staging side is checked.
#[derive(Clone, Debug)]
struct Room {
    staging: PathBuf,
    models: PathBuf,
    separate: bool,
}

impl Room {
    fn of(destination: &Destination) -> Self {
        Self {
            staging: destination.staging_dir.clone(),
            models: destination.models_dir.clone(),
            separate: storage::same_filesystem(&destination.staging_dir, &destination.models_dir)
                == Some(false),
        }
    }

    fn check(&self, remaining: u64, total: u64) -> Result<(), storage::StorageProblem> {
        let staging = if self.staging.is_dir() {
            &self.staging
        } else {
            &self.models
        };
        storage::ensure_space(staging, remaining)?;
        if self.separate {
            storage::ensure_space(&self.models, total)?;
        }
        Ok(())
    }

    /// Say a full disk in terms of the location, not of a write call.
    ///
    /// The download layer can only report `ENOSPC` as "low disk" with no path,
    /// because it sees a failed write. Here the directory is known.
    fn explain(&self, err: lightweight_download::DownloadError) -> CatalogError {
        match err {
            lightweight_download::DownloadError::LowDisk { path, .. }
                if path.as_os_str().is_empty() =>
            {
                CatalogError::StorageUnavailable {
                    problem: storage::StorageProblem::DiskFull {
                        path: self.staging.clone(),
                    },
                }
            }
            lightweight_download::DownloadError::LowDisk { path, needed } => {
                CatalogError::StorageUnavailable {
                    problem: storage::StorageProblem::InsufficientSpace {
                        available: storage::available_bytes(&path).unwrap_or(0),
                        path,
                        needed,
                    },
                }
            }
            other => CatalogError::Download(other),
        }
    }
}

/// Refuse to write through a symbolic link at `path`.
///
/// In an operator-chosen directory that other accounts may be able to write
/// to, a link planted where a partial file will be opened would turn the
/// download into a write to wherever the link points.
fn refuse_links(path: &Path) -> Result<(), CatalogError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(CatalogError::StorageUnavailable {
            problem: storage::StorageProblem::Reserved {
                path: path.to_path_buf(),
                reason: "it is a symbolic link, and a download is never written through one"
                    .to_owned(),
            },
        }),
        _ => Ok(()),
    }
}

/// The most numbered names tried before giving up, so a directory full of
/// `model-N.gguf` cannot turn placement into an unbounded loop.
const MAX_NAME_ATTEMPTS: u32 = 1000;

/// `name` for the first attempt, then `stem-2.ext`, `stem-3.ext`, ...
fn numbered(name: &str, attempt: u32) -> String {
    if attempt <= 1 {
        return name.to_owned();
    }
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => format!("{stem}-{attempt}.{extension}"),
        _ => format!("{name}-{attempt}"),
    }
}

/// Whether two paths name the same file, allowing for one being canonical.
fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Move a verified, staged file into `models_dir` without overwriting anything
/// that is not ours, and return where it landed.
///
/// The name is claimed with `create_new` — atomic, and refusing to follow a
/// link planted at the name — before the staged file is moved over the empty
/// placeholder it just created. The only file ever replaced is `replaceable`,
/// the one the catalog already records for this model's id.
fn place(
    staged: &Path,
    models_dir: &Path,
    file_name: &str,
    replaceable: Option<&Path>,
) -> Result<PathBuf, CatalogError> {
    for attempt in 1..=MAX_NAME_ATTEMPTS {
        let candidate = models_dir.join(numbered(file_name, attempt));
        if replaceable.is_some_and(|ours| same_file(ours, &candidate)) {
            move_into_place(staged, &candidate)?;
            return Ok(candidate);
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(placeholder) => {
                drop(placeholder);
                if let Err(err) = move_into_place(staged, &candidate) {
                    // Only our own empty placeholder is ever removed here.
                    if std::fs::metadata(&candidate).is_ok_and(|meta| meta.len() == 0) {
                        let _ = std::fs::remove_file(&candidate);
                    }
                    return Err(err);
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(CatalogError::io(
                    format!("reserving {} for the model", candidate.display()),
                    err,
                ));
            }
        }
    }
    Err(CatalogError::io(
        format!(
            "finding a free file name for {file_name} in {}",
            models_dir.display()
        ),
        std::io::Error::from(std::io::ErrorKind::AlreadyExists),
    ))
}

/// Move a staged file into the models directory.
///
/// A rename when both sit on one filesystem, which is the normal case; a copy
/// when they do not. `~/.cache` and `~/.local/share` are usually the same
/// mount and are not guaranteed to be, and a failed install because someone put
/// their cache on a different disk would be a genuinely baffling error.
fn move_into_place(staged: &Path, destination: &Path) -> Result<(), CatalogError> {
    match std::fs::rename(staged, destination) {
        Ok(()) => Ok(()),
        // `EXDEV` and nothing else. Falling back to a copy on *any* rename
        // failure would turn a permissions problem into a second, misleading
        // error about copying, and hide the first.
        Err(err) if err.raw_os_error() == Some(CROSS_DEVICE_ERRNO) => {
            std::fs::copy(staged, destination).map_err(|err| {
                CatalogError::io(
                    format!("copying the model to {}", destination.display()),
                    err,
                )
            })?;
            // Best effort: the copy succeeded, so the model is installed. A
            // staged file that will not delete is wasted disk, not a failure.
            let _ = std::fs::remove_file(staged);
            Ok(())
        }
        // The file is downloaded and verified; it is only in the wrong place.
        // Naming it is what lets someone move it by hand rather than fetch a
        // gigabyte again.
        Err(err) => Err(CatalogError::io(
            format!(
                "moving the verified model from {} to {}",
                staged.display(),
                destination.display()
            ),
            err,
        )),
    }
}

/// The last path segment of a URL, without any query string.
fn file_name_from_url(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    // Only ever a *path* segment. Splitting the whole URL on `/` would turn
    // `https://example.com` — which has no path at all — into a model file
    // named after the host.
    let after_scheme = without_query
        .split_once("://")
        .map_or(without_query, |(_, rest)| rest);
    let Some((_, path)) = after_scheme.split_once('/') else {
        return "model.gguf".to_owned();
    };
    let name = path.rsplit('/').next().unwrap_or("");
    let name = name.trim();
    // A path component cannot be trusted to be a file name: it arrives from
    // outside and gets joined onto our models directory — which may now be an
    // operator's shared storage, on any platform.
    if is_safe_file_name(name) {
        name.to_owned()
    } else {
        "model.gguf".to_owned()
    }
}

/// Whether a name from a URL can be used as a file name on every platform the
/// gateway runs on, without meaning something else to the filesystem.
///
/// Refused: path separators and `.`/`..`; a leading dot (a hidden file, and
/// the staging directory's own name); characters Windows reserves, including
/// `:`, which would address an NTFS alternate data stream; control
/// characters; a trailing dot or space, which Windows silently strips; the
/// Windows device names (`CON`, `NUL`, `COM1`, ...) with any extension; and
/// anything too long to be a file name on common filesystems.
fn is_safe_file_name(name: &str) -> bool {
    const RESERVED_CHARS: [char; 9] = ['/', '\\', ':', '*', '?', '"', '<', '>', '|'];
    const DEVICES: [&str; 4] = ["con", "prn", "aux", "nul"];
    if name.is_empty()
        || name.len() > 200
        || name.starts_with('.')
        || name.ends_with(['.', ' '])
        || name.contains(RESERVED_CHARS)
        || name.chars().any(char::is_control)
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_lowercase();
    let numbered_device = (stem.starts_with("com") || stem.starts_with("lpt"))
        && stem.len() == 4
        && stem[3..].chars().all(|c| c.is_ascii_digit());
    !(DEVICES.contains(&stem.as_str()) || numbered_device)
}

/// The URL without its query string or fragment.
///
/// What gets stored in the catalog file. A link can carry a token, and the
/// catalog is a file a user might reasonably paste into a bug report.
fn strip_query(url: &str) -> String {
    // Credentials too: `https://user:password@host/…` would otherwise be
    // written into the catalog file as they were typed.
    lightweight_download::redact_url(url)
}

/// The host part of a URL, for logging.
fn host_of(url: &str) -> String {
    // Parsed rather than split on `/`, which kept `user:password@` in front
    // of the host and so wrote credentials into the log.
    reqwest::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightweight_core::Actionable as _;

    #[test]
    fn a_display_name_never_carries_the_link_or_its_token() {
        let link = AddModel::Link {
            url: "https://user:pw@example.com/o/r/Model-Q4_K_M.gguf?token=secret#x".into(),
            sha256: None,
        };
        assert_eq!(link.display_name(), "Model-Q4_K_M.gguf");
        let pinned = AddModel::Pinned {
            id: "smollm2-135m-instruct-q4_k_m".into(),
        };
        assert_eq!(pinned.display_name(), "smollm2-135m-instruct-q4_k_m");
    }

    #[test]
    fn a_file_name_is_taken_from_the_link_but_never_trusted() {
        assert_eq!(
            file_name_from_url("https://huggingface.co/o/r/resolve/main/Model-Q4_K_M.gguf"),
            "Model-Q4_K_M.gguf"
        );
        assert_eq!(
            file_name_from_url("https://example.com/m.gguf?download=true&token=abc"),
            "m.gguf"
        );
        // Nothing usable at the end of the path: a name of our own rather than
        // an empty one, or one that could climb out of the models directory.
        for hostile in [
            "https://example.com/",
            "https://example.com/..",
            "https://example.com/.",
            "https://example.com",
        ] {
            assert_eq!(file_name_from_url(hostile), "model.gguf", "{hostile}");
        }
    }

    #[test]
    fn a_name_that_means_something_else_to_a_filesystem_is_not_used() {
        for hostile in [
            "https://example.com/.hidden.gguf",
            "https://example.com/.lightweight-partial",
            "https://example.com/model.gguf:stream",
            "https://example.com/con.gguf",
            "https://example.com/NUL",
            "https://example.com/com1.gguf",
            "https://example.com/LPT9.txt",
            "https://example.com/trailing.",
            "https://example.com/a%0Ab.gguf\u{7}",
            "https://example.com/a|b.gguf",
        ] {
            assert_eq!(file_name_from_url(hostile), "model.gguf", "{hostile}");
        }
        let long = format!("https://example.com/{}.gguf", "a".repeat(300));
        assert_eq!(file_name_from_url(&long), "model.gguf");
        // Ordinary names, including ones that merely start like a device.
        for (link, name) in [
            ("https://example.com/console.gguf", "console.gguf"),
            ("https://example.com/com10.gguf", "com10.gguf"),
            (
                "https://example.com/Qwen3-1.7B-Q4_K_M.gguf",
                "Qwen3-1.7B-Q4_K_M.gguf",
            ),
        ] {
            assert_eq!(file_name_from_url(link), name, "{link}");
        }
    }

    /// A directory unique to one test, removed when it ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "hermes-install-{tag}-{}-{sequence}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("scratch");
            Self(path)
        }

        fn staged(&self, bytes: &[u8]) -> PathBuf {
            let staged = self.0.join("staged.bin");
            std::fs::write(&staged, bytes).expect("stage");
            staged
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_unrelated_file_with_the_same_name_is_stepped_around_not_overwritten() {
        let scratch = Scratch::new("collision");
        let models = scratch.0.join("models");
        std::fs::create_dir_all(&models).expect("dir");
        std::fs::write(models.join("m.gguf"), b"theirs").expect("theirs");
        std::fs::write(models.join("m-2.gguf"), b"also theirs").expect("theirs");

        let placed = place(&scratch.staged(b"ours"), &models, "m.gguf", None).expect("placed");
        assert_eq!(placed, models.join("m-3.gguf"));
        assert_eq!(std::fs::read(&placed).expect("read"), b"ours");
        assert_eq!(
            std::fs::read(models.join("m.gguf")).expect("read"),
            b"theirs"
        );
        assert_eq!(
            std::fs::read(models.join("m-2.gguf")).expect("read"),
            b"also theirs"
        );
    }

    #[test]
    fn the_file_the_catalog_already_records_is_replaced_in_place() {
        let scratch = Scratch::new("replace");
        let models = scratch.0.join("models");
        std::fs::create_dir_all(&models).expect("dir");
        let ours = models.join("m.gguf");
        std::fs::write(&ours, b"old bytes").expect("old");

        let placed =
            place(&scratch.staged(b"new"), &models, "m.gguf", Some(&ours)).expect("placed");
        assert_eq!(placed, ours);
        assert_eq!(std::fs::read(&ours).expect("read"), b"new");
        assert!(!models.join("m-2.gguf").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_planted_at_the_name_is_never_written_through() {
        let scratch = Scratch::new("planted");
        let models = scratch.0.join("models");
        std::fs::create_dir_all(&models).expect("dir");
        let target = scratch.0.join("precious");
        std::fs::write(&target, b"precious").expect("target");
        std::os::unix::fs::symlink(&target, models.join("m.gguf")).expect("link");

        let placed = place(&scratch.staged(b"ours"), &models, "m.gguf", None).expect("placed");
        assert_eq!(placed, models.join("m-2.gguf"));
        assert_eq!(std::fs::read(&target).expect("read"), b"precious");
    }

    #[test]
    fn numbered_names_keep_the_extension() {
        assert_eq!(numbered("m.gguf", 1), "m.gguf");
        assert_eq!(numbered("m.gguf", 2), "m-2.gguf");
        assert_eq!(numbered("a.b.gguf", 3), "a.b-3.gguf");
        assert_eq!(numbered("noext", 2), "noext-2");
    }

    #[tokio::test]
    async fn a_chosen_location_that_has_gone_away_is_an_error_not_a_fallback() {
        let scratch = Scratch::new("gone");
        let default_models = scratch.0.join("default-models");
        let installer =
            Installer::new(&default_models, scratch.0.join("downloads")).expect("installer");
        let chosen = scratch.0.join("unmounted");
        let destination = Destination {
            models_dir: chosen.clone(),
            staging_dir: chosen.join(crate::storage::STAGING_DIR_NAME),
            custom: true,
        };
        let plan = Plan {
            id: "m".into(),
            file_name: "m.gguf".into(),
            url: "https://127.0.0.1:9/m.gguf".into(),
            expected_sha256: None,
            total_size: None,
            integrity: Integrity::Recorded,
            source: Source::Link {
                url: "https://127.0.0.1:9/m.gguf".into(),
            },
        };
        let (progress, _updates) = mpsc::channel(8);
        let err = installer
            .fetch_into(
                &plan,
                &destination,
                None,
                &progress,
                &CancellationToken::new(),
            )
            .await
            .expect_err("the chosen directory is missing");
        assert_eq!(err.code(), "storage_unavailable", "{err}");
        assert!(!chosen.exists(), "a chosen directory is never created");
        assert!(
            !default_models.exists(),
            "and nothing fell back to the default"
        );
    }

    #[tokio::test]
    async fn a_known_size_that_will_not_fit_is_refused_before_any_bytes_move() {
        let scratch = Scratch::new("nofit");
        let chosen = scratch.0.join("chosen");
        std::fs::create_dir_all(&chosen).expect("dir");
        let destination = crate::storage::prepare(&chosen, 0).expect("usable");
        let installer =
            Installer::new(scratch.0.join("m"), scratch.0.join("d")).expect("installer");
        let plan = Plan {
            id: "m".into(),
            file_name: "m.gguf".into(),
            url: "https://127.0.0.1:9/m.gguf".into(),
            expected_sha256: Some("a".repeat(64)),
            total_size: Some(u64::MAX),
            integrity: Integrity::Manifest,
            source: Source::Link {
                url: "https://127.0.0.1:9/m.gguf".into(),
            },
        };
        let (progress, _updates) = mpsc::channel(8);
        let err = installer
            .fetch_into(
                &plan,
                &destination,
                None,
                &progress,
                &CancellationToken::new(),
            )
            .await
            .expect_err("no disk holds u64::MAX bytes");
        assert_eq!(err.code(), "storage_insufficient_space", "{err}");
        assert!(
            !destination.staging_dir.join("m.gguf.part").exists(),
            "refused before a partial file was opened"
        );
    }

    /// A plan for a known size, to a host where nothing listens: the request
    /// itself fails at once, so whichever check runs first decides the code.
    #[cfg(unix)]
    fn sized_plan(total: u64) -> Plan {
        Plan {
            id: "m".into(),
            file_name: "m.gguf".into(),
            url: "https://127.0.0.1:9/m.gguf".into(),
            expected_sha256: Some("a".repeat(64)),
            total_size: Some(total),
            integrity: Integrity::Manifest,
            source: Source::Link {
                url: "https://127.0.0.1:9/m.gguf".into(),
            },
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_partial_file_already_on_disk_counts_towards_the_space_needed() {
        const MIB: u64 = 1024 * 1024;
        let scratch = Scratch::new("resume-space");
        let chosen = scratch.0.join("chosen");
        std::fs::create_dir_all(&chosen).expect("dir");
        let destination = crate::storage::prepare(&chosen, 0).expect("usable");
        let installer =
            Installer::new(scratch.0.join("m"), scratch.0.join("d")).expect("installer");
        let (progress, _updates) = mpsc::channel(8);
        let partial = destination.staging_dir.join("m.gguf.part");

        // Without a partial file, 16 MiB more than is free does not fit.
        let free = crate::storage::available_bytes(&chosen).expect("statvfs");
        let err = installer
            .fetch_into(
                &sized_plan(free + 16 * MIB),
                &destination,
                None,
                &progress,
                &CancellationToken::new(),
            )
            .await
            .expect_err("too big");
        assert_eq!(err.code(), "storage_insufficient_space", "{err}");
        assert!(err.to_string().contains("chosen"), "{err}");

        // With 64 MiB already downloaded, the same overshoot fits: only the rest
        // is needed. The file is sparse, so it costs no real space, and the
        // request then fails for the reason that is really there.
        std::fs::File::create(&partial)
            .and_then(|file| file.set_len(64 * MIB))
            .expect("sparse partial");
        let free = crate::storage::available_bytes(&chosen).expect("statvfs");
        let err = installer
            .fetch_into(
                &sized_plan(free + 16 * MIB),
                &destination,
                None,
                &progress,
                &CancellationToken::new(),
            )
            .await
            .expect_err("nothing listens on port 9");
        assert_eq!(err.code(), "download_failed", "{err}");
        assert_eq!(
            std::fs::metadata(&partial).expect("kept").len(),
            64 * MIB,
            "the partial file is kept for the next attempt"
        );
    }

    #[test]
    fn a_disk_that_fills_mid_transfer_is_said_in_terms_of_the_location() {
        let room = Room {
            staging: PathBuf::from("/mnt/model-storage/.lightweight-partial"),
            models: PathBuf::from("/mnt/model-storage"),
            separate: false,
        };
        // What the download layer can say about ENOSPC: no path, no size.
        let err = room.explain(lightweight_download::DownloadError::LowDisk {
            path: PathBuf::new(),
            needed: 0,
        });
        assert_eq!(err.code(), "storage_insufficient_space");
        let said = err.to_string();
        assert!(said.contains("/mnt/model-storage"), "{said}");
        assert!(
            said.contains("filled up") && said.contains("resumes"),
            "{said}"
        );
        // Bytes were written and kept, so it must not claim otherwise.
        assert!(!said.contains("nothing was downloaded"), "{said}");
        assert!(said.contains("so the download stopped"), "{said}");

        // Anything else passes through with its own code.
        let other = room.explain(lightweight_download::DownloadError::Cancelled);
        assert_eq!(other.code(), "cancelled");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_partial_file_that_is_a_link_is_refused() {
        let scratch = Scratch::new("partial-link");
        let chosen = scratch.0.join("chosen");
        std::fs::create_dir_all(&chosen).expect("dir");
        let destination = crate::storage::prepare(&chosen, 0).expect("usable");
        let victim = scratch.0.join("victim");
        std::fs::write(&victim, b"keep me").expect("victim");
        std::os::unix::fs::symlink(&victim, destination.staging_dir.join("m.gguf.part"))
            .expect("link");
        let installer =
            Installer::new(scratch.0.join("m"), scratch.0.join("d")).expect("installer");
        let plan = Plan {
            id: "m".into(),
            file_name: "m.gguf".into(),
            url: "https://127.0.0.1:9/m.gguf".into(),
            expected_sha256: None,
            total_size: None,
            integrity: Integrity::Recorded,
            source: Source::Link {
                url: "https://127.0.0.1:9/m.gguf".into(),
            },
        };
        let (progress, _updates) = mpsc::channel(8);
        let err = installer
            .fetch_into(
                &plan,
                &destination,
                None,
                &progress,
                &CancellationToken::new(),
            )
            .await
            .expect_err("a planted link");
        assert_eq!(err.code(), "storage_unavailable", "{err}");
        assert_eq!(std::fs::read(&victim).expect("read"), b"keep me");
    }

    #[test]
    fn only_a_downloaded_record_is_replaceable() {
        let plan = Plan {
            id: "m".into(),
            file_name: "m.gguf".into(),
            url: "https://example.com/m.gguf".into(),
            expected_sha256: None,
            total_size: None,
            integrity: Integrity::Recorded,
            source: Source::Link {
                url: "https://example.com/m.gguf".into(),
            },
        };
        let downloaded = store_with("m", "aa", Path::new("/models/m.gguf"));
        assert_eq!(
            Installer::replaceable(&downloaded, &plan),
            Some(PathBuf::from("/models/m.gguf"))
        );

        let mut imported = CatalogStore::in_memory();
        let mut record = downloaded.get("m").expect("record").clone();
        record.source = Source::Import {
            original_path: PathBuf::from("/srv/users/me/m.gguf"),
        };
        imported.insert(record).expect("insert");
        assert_eq!(Installer::replaceable(&imported, &plan), None);
    }

    #[test]
    fn a_stored_link_keeps_no_query_string() {
        // The catalog file is something a user might paste into an issue. A
        // token in a query string must not travel with it.
        assert_eq!(
            strip_query("https://example.com/m.gguf?token=secret"),
            "https://example.com/m.gguf"
        );
        assert_eq!(
            strip_query("https://example.com/m.gguf"),
            "https://example.com/m.gguf"
        );
    }

    #[test]
    fn only_the_host_is_ever_logged() {
        assert_eq!(
            host_of("https://huggingface.co/o/r/resolve/main/m.gguf?token=secret"),
            "huggingface.co"
        );
        assert_eq!(host_of("nonsense"), "unknown");
    }

    #[test]
    fn credentials_never_reach_the_log_or_the_catalog_file() {
        let link = "https://user:hunter2@example.com/o/m.gguf?token=sekrit";
        assert_eq!(host_of(link), "example.com");
        assert_eq!(strip_query(link), "https://example.com/o/m.gguf");
    }

    /// A file that exists no matter where the test is run from.
    const REAL_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/install.rs");

    /// A store holding one model, for the phase tests.
    ///
    /// The record is built directly rather than through
    /// [`InstalledModel::new`], which would need a whole `ModelMetadata`: these
    /// tests are about the id, the digest and whether the file is there.
    fn store_with(id: &str, sha256: &str, path: &Path) -> CatalogStore {
        let mut store = CatalogStore::in_memory();
        store
            .insert(InstalledModel {
                id: id.to_owned(),
                alias: None,
                name: id.to_owned(),
                path: path.to_path_buf(),
                bytes: 10,
                sha256: sha256.to_owned(),
                integrity: Integrity::Manifest,
                source: Source::Link {
                    url: "https://example.com/m.gguf".into(),
                },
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
        store
    }

    #[test]
    fn a_file_we_can_prove_we_already_hold_is_not_fetched_again() {
        let plan = Plan {
            id: "m".into(),
            file_name: "m.gguf".into(),
            url: "https://example.com/m.gguf".into(),
            expected_sha256: Some("aa".into()),
            total_size: None,
            integrity: Integrity::Manifest,
            source: Source::Link {
                url: "https://example.com/m.gguf".into(),
            },
        };

        // The file has to exist for the record to count as present, so the
        // check is made against a file that certainly does. Not `file!()`,
        // which is relative to the workspace root while a test runs in the
        // crate directory - the first version of this test asserted a `cwd`
        // instead of a behaviour.
        let real = Path::new(REAL_FILE);
        let store = store_with("m", "AA", real);
        assert!(
            Installer::already_installed(&store, &plan).is_some(),
            "a digest match is not case-sensitive"
        );

        // Different bytes under the same id: fetch it.
        let other = store_with("m", "bb", real);
        assert!(Installer::already_installed(&other, &plan).is_none());
    }

    #[test]
    fn without_a_digest_nothing_can_be_proven_so_the_file_is_fetched() {
        // The case that a comparison against an empty string used to handle by
        // accident. With no expected digest there is nothing to show that the
        // bytes on disk are the bytes this URL serves now.
        let plan = Plan {
            id: "m".into(),
            file_name: "m.gguf".into(),
            url: "https://example.com/m.gguf".into(),
            expected_sha256: None,
            total_size: None,
            integrity: Integrity::Recorded,
            source: Source::Link {
                url: "https://example.com/m.gguf".into(),
            },
        };
        let store = store_with("m", "aa", Path::new(REAL_FILE));
        assert!(Installer::already_installed(&store, &plan).is_none());
    }

    #[test]
    fn a_record_whose_file_is_gone_is_fetched_again() {
        let plan = Plan {
            id: "m".into(),
            file_name: "m.gguf".into(),
            url: "https://example.com/m.gguf".into(),
            expected_sha256: Some("aa".into()),
            total_size: None,
            integrity: Integrity::Manifest,
            source: Source::Link {
                url: "https://example.com/m.gguf".into(),
            },
        };
        let store = store_with("m", "aa", Path::new("/definitely/not/here.gguf"));
        assert!(
            Installer::already_installed(&store, &plan).is_none(),
            "a catalog entry with no file must not stop a re-download"
        );
    }

    #[tokio::test]
    async fn a_pinned_model_is_planned_with_its_recorded_digest() {
        let installer = Installer::new("/models", "/downloads").expect("installer");
        let plan = installer
            .plan(&AddModel::Pinned {
                id: "smollm2-135m-instruct-q4_k_m".into(),
            })
            .await
            .expect("plan");

        assert_eq!(plan.integrity, Integrity::Manifest);
        assert!(plan.expected_sha256.is_some());
        assert!(plan.total_size.is_some());
        assert!(plan.url.starts_with("https://huggingface.co/"));
    }

    #[tokio::test]
    async fn an_unknown_pinned_id_is_refused_rather_than_guessed_at() {
        let installer = Installer::new("/models", "/downloads").expect("installer");
        let err = installer
            .plan(&AddModel::Pinned { id: "gpt-4".into() })
            .await
            .expect_err("unknown");
        assert!(matches!(err, CatalogError::UnknownManifestModel { .. }));
    }

    #[tokio::test]
    async fn a_supplied_digest_is_used_and_a_malformed_one_is_refused() {
        let installer = Installer::new("/models", "/downloads").expect("installer");

        let plan = installer
            .plan(&AddModel::Link {
                url: "https://example.com/m.gguf".into(),
                sha256: Some("A".repeat(64)),
            })
            .await
            .expect("plan");
        assert_eq!(plan.integrity, Integrity::Supplied);
        // Normalised, so it can be compared against a computed digest.
        assert_eq!(
            plan.expected_sha256.as_deref(),
            Some("a".repeat(64).as_str())
        );

        for bad in ["abc", "", &"z".repeat(64)] {
            let err = installer
                .plan(&AddModel::Link {
                    url: "https://example.com/m.gguf".into(),
                    sha256: Some(bad.to_owned()),
                })
                .await
                .expect_err("malformed digest");
            assert!(matches!(err, CatalogError::NotADigest { .. }), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_link_with_no_digest_anywhere_is_recorded_not_verified() {
        // The honest downgrade. `example.com` is not HuggingFace, so there is
        // no published digest to look up and no network call is made.
        let installer = Installer::new("/models", "/downloads").expect("installer");
        let plan = installer
            .plan(&AddModel::Link {
                url: "https://example.com/m.gguf".into(),
                sha256: None,
            })
            .await
            .expect("plan");

        assert_eq!(plan.integrity, Integrity::Recorded);
        assert!(plan.expected_sha256.is_none());
        assert_eq!(plan.id, "m");
    }
}
