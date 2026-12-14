//! Loading, unloading and acquiring models on a gateway that is already
//! serving.
//!
//! This is the piece that makes the catalog more than a list. It owns the
//! ordering that a swap has to follow, and every step of it exists because
//! skipping it breaks something specific:
//!
//! 1. **Pause admission**, so nothing new starts against an engine that is
//!    about to be replaced.
//! 2. **Drain**, because nothing is preempted. The generation in flight when a
//!    swap is requested runs to its end.
//! 3. **Admit against this machine's free memory**, exactly as `hermes serve`
//!    does. A model that fits on the developer's box is not a model that fits.
//! 4. **Load**, which unloads the previous engine first — two models resident
//!    at once is the memory spike admission control exists to prevent.
//! 5. **Re-derive the band ceilings** from the context actually loaded. A swap
//!    that skipped this would schedule a new model by the old one's numbers.
//! 6. **Publish**, then resume.
//!
//! Steps 1 and 6 are a guard, so a failure anywhere between them cannot leave
//! the gateway refusing to admit anything.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lightweight_catalog::install::{AddModel, InstallProgress, Installer};
use lightweight_catalog::storage::Destination;
use lightweight_catalog::{CatalogError, CatalogStore, InstalledModel};
use lightweight_core::{
    Actionable, ErrorKind, GgmlType, ModelId, Remedy, RemedyAction, RuntimeParams, SettingsSection,
};
use lightweight_inference::{BackendError, LoadProgress, LoadRequest};
use lightweight_memory::{Estimator, Verdict};
use lightweight_observability::targets;
use lightweight_store::StorageConfigStore;
use lightweight_system_info::CpuInfo;
use tokio::sync::{Mutex, mpsc};

use crate::catalog::ResidentModel;
use crate::jobs::{Job, JobState, Stage};
use crate::scheduler::BandLimits;
use crate::state::GatewayState;

/// How long a swap waits for the engine to go idle before giving up.
///
/// Generous on purpose: a turn on the slowest machine this targets runs to
/// minutes, and a swap that gave up after thirty seconds would fail on exactly
/// the hardware the feature matters most on. Bounded all the same, so a stuck
/// engine surfaces as an error rather than a gateway that never comes back.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(600);

/// What the machine's defaults are, from the command line that started us.
#[derive(Clone, Copy, Debug)]
pub struct RuntimeDefaults {
    pub kv_type: GgmlType,
    pub threads: Option<u32>,
    /// Requests that may run at once, which the engine is told as `--parallel`
    /// and the RAM estimate is computed for.
    ///
    /// `None` is `--concurrency auto`: the number is derived per load, from
    /// this machine's cores and from whether that many of *this* model's
    /// caches fit. Carried unresolved rather than as a number decided at
    /// startup, because a gateway that starts with no model has nothing to
    /// price yet, and a swap changes what fits.
    pub concurrency: Option<u32>,
}

impl Default for RuntimeDefaults {
    fn default() -> Self {
        Self {
            kv_type: GgmlType::F16,
            threads: None,
            concurrency: Some(1),
        }
    }
}

/// What a caller asked for when loading a model.
#[derive(Clone, Copy, Debug, Default)]
pub struct LoadOptions {
    /// Context length. Absent, the largest that fits this machine is chosen.
    pub n_ctx: Option<u32>,
    pub kv_type: Option<GgmlType>,
    pub threads: Option<u32>,
    /// Physical batch size. The one runtime knob that changes both throughput
    /// and the memory estimate, which is why it can be priced before a load.
    pub ubatch: Option<u32>,
    /// Threads for prompt processing. Absent means the same as `threads`.
    pub threads_batch: Option<u32>,
    /// How the weights are brought into memory.
    pub load_mode: Option<lightweight_core::LoadMode>,
    /// Load even though the estimate says it will not fit.
    pub force: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error(transparent)]
    Catalog(#[from] CatalogError),

    #[error(transparent)]
    Backend(#[from] BackendError),

    #[error("another model operation is already running")]
    Busy,

    #[error("this gateway was started without a model catalog")]
    NoCatalog,

    #[error("the engine did not become idle within {seconds} seconds")]
    DrainTimedOut { seconds: u64 },

    #[error("{id} is in the catalog but its file is missing from {path}")]
    FileMissing { id: String, path: PathBuf },

    /// The load does not fit, and the estimate that says so came with the
    /// remedies for making it fit.
    ///
    /// A distinct variant rather than `BackendError::InsufficientMemory`
    /// because that type lives in `lightweight-inference`, which cannot see an
    /// `Estimate` — so building one here threw away exactly the part of the
    /// refusal a user can act on. The message and the code are unchanged, so
    /// nothing that reads either can tell the difference.
    #[error("{model} needs {required} but only {available} is free")]
    Insufficient {
        model: String,
        required: String,
        available: String,
        estimate: Box<lightweight_memory::Estimate>,
    },

    /// The machine could not be measured, so no admission verdict exists.
    ///
    /// Delegated rather than flattened into an I/O error: the probe's own code
    /// says whether the file would not parse or the platform has no probe at
    /// all, and its remedy names `--force`, which is the only thing the caller
    /// can actually do about it.
    #[error(transparent)]
    MemoryProbe(#[from] lightweight_system_info::MemoryError),
}

impl Actionable for ManagerError {
    fn code(&self) -> &'static str {
        match self {
            Self::Catalog(err) => err.code(),
            Self::Backend(err) => err.code(),
            Self::Busy => "model_operation_in_progress",
            Self::NoCatalog => "no_model_catalog",
            Self::DrainTimedOut { .. } => "drain_timed_out",
            Self::FileMissing { .. } => "model_file_not_found",
            Self::MemoryProbe(err) => err.code(),
            // The same code `BackendError::InsufficientMemory` reports, because
            // this is the same condition and clients route on it.
            Self::Insufficient { .. } => "insufficient_memory",
        }
    }

    fn http_status(&self) -> u16 {
        match self {
            // A catalog refusal may carry its own status (a machine-only
            // deletion is a 403, not its class's 400); it is kept, not
            // flattened to the class default.
            Self::Catalog(err) => err.http_status(),
            other => other.kind().http_status(),
        }
    }

    fn kind(&self) -> ErrorKind {
        match self {
            Self::Catalog(err) => err.kind(),
            Self::Backend(err) => err.kind(),
            // Retrying is exactly right here, and the operation ahead is
            // usually seconds away from finishing.
            Self::Busy => ErrorKind::RateLimited,
            // Not a transient condition and not the caller's mistake: this
            // build of the gateway simply has no catalog attached.
            Self::NoCatalog => ErrorKind::Internal,
            Self::DrainTimedOut { .. } => ErrorKind::Unavailable,
            Self::FileMissing { .. } => ErrorKind::NotFound,
            Self::MemoryProbe(err) => err.kind(),
            Self::Insufficient { .. } => ErrorKind::ResourceExhausted,
        }
    }

    fn remedies(&self) -> Vec<Remedy> {
        match self {
            Self::Catalog(err) => err.remedies(),
            Self::Backend(err) => err.remedies(),
            Self::Busy => vec![Remedy::new(
                "Wait for the current model operation to finish",
                RemedyAction::RetryAfter { seconds: 5 },
            )],
            Self::NoCatalog => Vec::new(),
            Self::DrainTimedOut { .. } => vec![Remedy::new(
                "Wait for the running request to finish, or stop the client",
                RemedyAction::RetryAfter { seconds: 30 },
            )],
            Self::FileMissing { .. } => vec![Remedy::new(
                "Download or import the model again",
                RemedyAction::OpenSettings {
                    section: SettingsSection::Models,
                },
            )],
            Self::MemoryProbe(err) => err.remedies(),
            // The whole point of the variant: "Reduce the context to 4096
            // tokens", "Quantize the KV cache to q8_0, saving about 84 MiB",
            // "Free about 2.9 GiB" - computed by the estimator, and previously
            // discarded one line before the error was built.
            Self::Insufficient { estimate, .. } => estimate.remedies(),
        }
    }
}

/// What removing a model did, and what became of its file.
///
/// The catalog's own types, re-exported rather than mirrored: the gateway and
/// `hermes models remove` share one removal core
/// ([`lightweight_catalog::removal`]), and a second copy of "what became of
/// the file" here would be a second answer waiting to disagree with it.
pub use lightweight_catalog::removal::{FileAction, Origin, Removal, RemovalRequest, RemovedFile};

/// The catalog, and the operations that change it.
#[derive(Debug)]
pub struct ModelManager {
    catalog: Mutex<CatalogStore>,
    installer: Installer,
    /// Serialises install and load.
    ///
    /// Two clients loading two models at once would race the engine into an
    /// undefined state, and two downloads of the same model would fight over
    /// one partial file.
    operation: Mutex<()>,
    defaults: RuntimeDefaults,
    /// Where the operator chose to store downloads, when this manager has a
    /// setting to read. `None` means downloads always use the installer's own
    /// default directories, which is what every manager built before this
    /// existed did.
    storage: Option<StorageConfigStore>,
}

impl ModelManager {
    pub fn new(catalog: CatalogStore, installer: Installer, defaults: RuntimeDefaults) -> Self {
        Self {
            catalog: Mutex::new(catalog),
            installer,
            operation: Mutex::new(()),
            defaults,
            storage: None,
        }
    }

    /// Read the model storage location from `store` at the start of every
    /// download.
    ///
    /// Read per job rather than cached, so a change made by the panel or by
    /// `hermes config storage` on the same machine applies to the next
    /// download without a restart — and a job already running keeps the
    /// destination it started with.
    #[must_use]
    pub fn with_storage(mut self, store: StorageConfigStore) -> Self {
        self.storage = Some(store);
        self
    }

    /// The setting this manager reads, if it has one.
    pub fn storage_store(&self) -> Option<&StorageConfigStore> {
        self.storage.as_ref()
    }

    /// The directory downloads go to when no location has been chosen.
    pub fn default_destination(&self) -> Destination {
        self.installer.default_destination()
    }

    /// Where a download starting now would be written, or why it cannot be.
    pub fn destination(&self) -> Result<Destination, CatalogError> {
        resolve_destination(&self.installer, self.storage.as_ref())
    }

    pub fn defaults(&self) -> RuntimeDefaults {
        self.defaults
    }

    /// Every installed model.
    pub async fn models(&self) -> Vec<InstalledModel> {
        self.catalog.lock().await.models().cloned().collect()
    }

    pub async fn get(&self, id: &str) -> Option<InstalledModel> {
        self.catalog.lock().await.get(id).cloned()
    }

    /// The model a caller named, by alias or by catalog id.
    ///
    /// What every control endpoint that takes a model uses, so `Coder` and the
    /// id it stands for reach the same record everywhere. See
    /// [`CatalogStore::resolve`].
    pub async fn resolve(&self, name: &str) -> Option<InstalledModel> {
        self.catalog.lock().await.resolve(name).cloned()
    }

    /// Set, change or clear the alias of the model `name` resolves to, and
    /// save.
    ///
    /// Takes no operation lock: an alias is a name in the catalog file, so it
    /// may change while a model is loading or downloading, and changing it
    /// never touches the engine.
    pub async fn set_alias(
        &self,
        name: &str,
        alias: Option<&str>,
    ) -> Result<InstalledModel, ManagerError> {
        let mut catalog = self.catalog.lock().await;
        let id = catalog
            .resolve(name)
            .map(|model| model.id.clone())
            .ok_or_else(|| CatalogError::UnknownModel {
                id: name.to_owned(),
            })?;
        let previous = catalog.get(&id).and_then(|model| model.alias.clone());
        let updated = catalog.set_alias(&id, alias)?.clone();
        if let Err(err) = catalog.save() {
            // Put it back: an alias that answered requests until the next
            // restart and then vanished would be worse than a refusal now.
            let _ = catalog.set_alias(&id, previous.as_deref());
            return Err(err.into());
        }
        tracing::info!(
            target: targets::MODEL,
            id = %updated.id,
            alias = ?updated.alias,
            "model alias set"
        );
        Ok(updated)
    }

    /// Whether `alias` could be given to a model that is about to be added.
    ///
    /// Checked before a download or an import starts, so a name that is
    /// invalid or already taken is refused in seconds rather than after a
    /// multi-gigabyte transfer. Returns the alias trimmed.
    pub async fn check_new_alias(&self, alias: &str) -> Result<String, ManagerError> {
        Ok(self.catalog.lock().await.check_alias(alias, None)?)
    }

    /// Download or link a model, reporting into `job`.
    ///
    /// The catalog lock is taken twice, briefly, and **never across the
    /// transfer**: a download runs for minutes, and holding it would block
    /// `GET /api/v1/models` — the very listing a UI refreshes while watching
    /// the download it started.
    pub async fn install(
        &self,
        request: &AddModel,
        job: &Arc<Job>,
    ) -> Result<InstalledModel, ManagerError> {
        let _busy = self.operation.try_lock().map_err(|_| ManagerError::Busy)?;
        let (progress, pump) = install_progress(job);

        let outcome = self.install_phases(request, &progress, job).await;

        drop(progress);
        report_pump(pump.await);
        outcome
    }

    /// The three phases of an install, so the lock discipline above is legible.
    async fn install_phases(
        &self,
        request: &AddModel,
        progress: &mpsc::Sender<InstallProgress>,
        job: &Arc<Job>,
    ) -> Result<InstalledModel, ManagerError> {
        let _ = progress.try_send(InstallProgress::Resolving);
        let plan = self.installer.plan(request).await?;

        if let Some(existing) = {
            let catalog = self.catalog.lock().await;
            // Refused before the transfer, not after it: a fixed id that is
            // already another model's alias would make one name mean two
            // models. `commit` checks again under the lock.
            catalog.ensure_id_unaliased(&plan.id)?;
            Installer::already_installed(&catalog, &plan)
        } {
            return Ok(existing);
        }

        // Decided once, here, and carried by this job to the end: changing the
        // storage setting while the transfer runs affects the next download.
        // Off the executor, because a chosen location may be a network mount
        // that is slow to answer.
        let destination = {
            let installer_default = self.installer.default_destination();
            let storage = self.storage.clone();
            tokio::task::spawn_blocking(move || {
                resolve_with_default(installer_default, storage.as_ref())
            })
            .await
            .map_err(|err| {
                CatalogError::io("checking the storage location", std::io::Error::other(err))
            })??
        };
        let replaceable = {
            let catalog = self.catalog.lock().await;
            Installer::replaceable(&catalog, &plan)
        };
        tracing::info!(
            target: targets::MODEL,
            id = %plan.id,
            directory = %destination.models_dir.display(),
            custom = destination.custom,
            "download destination chosen"
        );

        // No lock held here. This is the part that takes minutes.
        let scanned = self
            .installer
            .fetch_into(
                &plan,
                &destination,
                replaceable.as_deref(),
                progress,
                &job.cancel_token(),
            )
            .await?;

        let mut catalog = self.catalog.lock().await;
        Ok(Installer::commit(&mut catalog, scanned)?)
    }

    /// Register a model already on this machine, reporting into `job`.
    ///
    /// Same discipline: hashing a multi-gigabyte file happens with no lock
    /// held, and the catalog is taken only to insert the result.
    pub async fn import(
        &self,
        path: PathBuf,
        job: &Arc<Job>,
    ) -> Result<InstalledModel, ManagerError> {
        let _busy = self.operation.try_lock().map_err(|_| ManagerError::Busy)?;
        let (progress, pump) = install_progress(job);

        let outcome = async {
            let scanned = self.installer.scan_local(path, &progress).await?;
            let mut catalog = self.catalog.lock().await;
            Installer::commit(&mut catalog, scanned)
        }
        .await;

        drop(progress);
        report_pump(pump.await);
        Ok(outcome?)
    }

    /// Remove a model: its catalog record, and — when `request` says so — its
    /// file.
    ///
    /// Every decision about the file is made by
    /// [`lightweight_catalog::removal::remove`]: which files may be deleted,
    /// which paths are refused (links, directories, a file another record
    /// names, a path other than the one the caller confirmed), and the order
    /// that keeps "while the file exists, its record exists" true even across
    /// a crash. This function adds the two things only the gateway knows.
    ///
    /// - **Which model is loaded.** That one is refused: deleting the weights
    ///   out from under a running engine is not a state worth supporting, and
    ///   unloading it is the user's own step, never a side effect of deleting.
    /// - **Whether another model operation is running.** A load may be between
    ///   resolving this record and the engine opening its file, and a download
    ///   may be about to replace it. That is refused too, as
    ///   [`ManagerError::Busy`]: never a wait, and never a cancellation of the
    ///   operation already running, the same way those operations refuse each
    ///   other.
    ///
    /// The operation lock is held for the whole removal, file and record, so
    /// no install or load can start between the checks and the delete.
    ///
    /// `resident` is taken as given. A caller that reads it from the live
    /// engine must use [`Self::remove_unless_resident`] instead, which reads it
    /// only once the lock is held; see there for why.
    pub async fn remove(
        &self,
        id: &str,
        request: RemovalRequest<'_>,
        resident: Option<&ModelId>,
    ) -> Result<Removal, ManagerError> {
        let _busy = self.operation.try_lock().map_err(|_| ManagerError::Busy)?;
        self.remove_locked(id, request, resident).await
    }

    /// [`Self::remove`], with the loaded model read from `engine` *after* the
    /// operation lock is taken.
    ///
    /// The order is the point. `load_model` makes a model resident while it
    /// holds the operation lock. Reading the resident model first and taking
    /// the lock second left a window: a load of this very model could finish
    /// and release the lock in between, and the removal would then go ahead
    /// believing nothing was loaded — deleting the weights from under the
    /// engine that had just opened them. With the lock held first, no load can
    /// start or finish until the removal is over, so the resident model read
    /// here is the one that stays resident throughout. (An unload may still
    /// happen meanwhile; that can only make the refusal stale, never unsafe.)
    pub async fn remove_unless_resident(
        &self,
        id: &str,
        request: RemovalRequest<'_>,
        engine: &crate::catalog::Catalog,
    ) -> Result<Removal, ManagerError> {
        let _busy = self.operation.try_lock().map_err(|_| ManagerError::Busy)?;
        let resident = engine.resident().await;
        self.remove_locked(id, request, resident.as_ref().map(|model| &model.id))
            .await
    }

    /// The removal itself; the caller holds the operation lock.
    async fn remove_locked(
        &self,
        id: &str,
        request: RemovalRequest<'_>,
        resident: Option<&ModelId>,
    ) -> Result<Removal, ManagerError> {
        let mut catalog = self.catalog.lock().await;
        let loaded = resident.map(ModelId::slug);
        let removal = lightweight_catalog::removal::remove(&mut catalog, id, request, loaded)?;
        tracing::info!(
            target: targets::MODEL,
            id = %removal.model.id,
            file = ?removal.file,
            "model removed from the catalog"
        );
        Ok(removal)
    }

    /// Add the model named on the command line to the catalog.
    ///
    /// Tolerant on purpose. `hermes serve <model.gguf>` is about serving, and a
    /// model already in the catalog, or a file we cannot hash, must not be
    /// reported as a failure of the thing the user actually asked for. The
    /// installer already treats identical bytes as the model it already has.
    pub async fn register_at_startup(&self, path: PathBuf) -> Result<InstalledModel, ManagerError> {
        // A drained receiver, so progress is discarded rather than filling a
        // channel nobody reads. The sends are `try_send` regardless.
        let (progress, mut updates) = mpsc::channel(8);
        let drain = tokio::spawn(async move { while updates.recv().await.is_some() {} });

        let scanned = self.installer.scan_local(path, &progress).await;
        drop(progress);
        report_pump(drain.await);

        let mut catalog = self.catalog.lock().await;
        Ok(Installer::commit(&mut catalog, scanned?)?)
    }

    /// Record that a model was loaded, for the default context next time.
    async fn mark_loaded(&self, id: &str, n_ctx: u32) {
        let mut catalog = self.catalog.lock().await;
        if let Some(model) = catalog.get_mut(id) {
            model.mark_loaded(n_ctx);
        }
        // A failure to persist this is not worth failing a load over: it costs
        // a remembered default, nothing more.
        let _ = catalog.save();
    }
}

/// Where a download starting now should go, given the installer's defaults and
/// the operator's setting, if any.
///
/// Shared by the gateway and `hermes models add`, so the two can never disagree
/// about where a model lands. An unreadable setting and an unusable chosen
/// directory are both errors: nothing falls back to the default.
pub fn resolve_destination(
    installer: &Installer,
    storage: Option<&StorageConfigStore>,
) -> Result<Destination, CatalogError> {
    resolve_with_default(installer.default_destination(), storage)
}

fn resolve_with_default(
    default: Destination,
    storage: Option<&StorageConfigStore>,
) -> Result<Destination, CatalogError> {
    let Some(store) = storage else {
        return Ok(default);
    };
    let config = store
        .load()
        .map_err(|err| CatalogError::StorageConfigUnreadable {
            path: store.path().to_path_buf(),
            reason: err.to_string(),
        })?;
    match config.models_dir {
        None => Ok(default),
        Some(dir) => lightweight_catalog::storage::prepare(&dir, 0)
            .map_err(|problem| CatalogError::StorageUnavailable { problem }),
    }
}

/// Note a progress pump that did not finish cleanly.
///
/// Progress is advisory, so a pump that died must not fail the operation it was
/// reporting on — but it must not vanish either. Silently discarding a
/// `JoinError` is how a panic in a background task becomes "the progress bar
/// stopped moving" with nothing anywhere to explain it.
fn report_pump(outcome: Result<(), tokio::task::JoinError>) {
    if let Err(err) = outcome {
        tracing::warn!(
            target: targets::MODEL,
            error = %err,
            "the progress reporter stopped early; the operation itself was unaffected"
        );
    }
}

/// Forward install progress into a job, one update per whole percent.
///
/// The throttle is not cosmetic. A download reports per chunk — 16 KB at a
/// time — so a 1 GB model would produce roughly 65,000 updates, each becoming a
/// broadcast send and an SSE frame per watcher. Measured on a 16 MB engine
/// download it was **1,010 frames** where 100 carry the same information, and
/// on a four-core 1.5 GHz box that is CPU taken from the work the user is
/// waiting for.
///
/// Every send is `try_send` inside the installer, so a slow consumer here can
/// never stall a download either way.
fn install_progress(
    job: &Arc<Job>,
) -> (mpsc::Sender<InstallProgress>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel(64);
    let job = Arc::clone(job);
    let pump = tokio::spawn(async move {
        let mut throttle = Throttle::default();
        while let Some(progress) = rx.recv().await {
            let step = match &progress {
                InstallProgress::Downloading { downloaded, total } => {
                    Step::Fraction("downloading", *downloaded, *total)
                }
                InstallProgress::Hashing { done, total } => {
                    Step::Fraction("hashing", *done, Some(*total))
                }
                InstallProgress::Resolving => Step::Stage("resolving"),
                InstallProgress::Reading => Step::Stage("reading"),
                InstallProgress::Done => Step::Stage("done"),
            };
            if throttle.should_emit(step) {
                job.advance(Stage::Install { progress });
            }
        }
    });
    (tx, pump)
}

/// One progress update, reduced to what decides whether it is worth sending.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    /// A named stage, always worth reporting when it changes.
    Stage(&'static str),
    /// A stage carrying a fraction, reported when the whole percent changes.
    Fraction(&'static str, u64, Option<u64>),
}

/// Drops progress updates that would tell a watcher nothing new.
#[derive(Default)]
struct Throttle {
    last_stage: Option<&'static str>,
    last_percent: Option<u64>,
}

impl Throttle {
    fn should_emit(&mut self, step: Step) -> bool {
        match step {
            Step::Stage(name) => {
                let changed = self.last_stage != Some(name);
                self.last_stage = Some(name);
                self.last_percent = None;
                changed
            }
            Step::Fraction(name, done, total) => {
                let percent = total.and_then(|total| done.saturating_mul(100).checked_div(total));
                let changed = self.last_stage != Some(name) || self.last_percent != percent;
                self.last_stage = Some(name);
                self.last_percent = percent;
                // A transfer whose size is unknown has no percent to change, so
                // it reports every update rather than none.
                changed || percent.is_none()
            }
        }
    }
}

/// Where the context a load will use came from.
///
/// Reported so the panel can say the same sentence `hermes serve` prints, and
/// so "why that number?" is answerable without reading the source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSource {
    /// The caller named it.
    Requested,
    /// The user's stored default context length.
    Setting,
    /// The largest this machine can safely give the model.
    Fitted,
}

/// A context, and why it is that one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextChoice {
    pub n_ctx: u32,
    pub source: ContextSource,
}

/// Decide what context a load gets.
///
/// One function, called by the load path and by the endpoint that shows what a
/// load *would* cost. They disagreed before this existed — the load path read
/// the stored default and never `last_n_ctx`, the detail read `last_n_ctx` and
/// never the stored default — so the estimate on screen could be for a context
/// no button produced. Two rules for one decision is the kind of drift that
/// comes back; one function cannot drift from itself.
///
/// The order is the request, then the user's stored default, then the machine.
/// A stored default only ever *replaces the guess*: the estimate still judges
/// it, so setting one can make a load smaller than it might have been, never
/// larger than it should be. A context the model was previously loaded with is
/// deliberately not consulted; see `InstalledModel::last_n_ctx`.
/// One phrase for the log, naming where this load's coefficients came from.
///
/// A verdict is only as good as the numbers behind it, and until M10 those
/// numbers were always the shipped guesses. Now that they are sometimes a
/// measurement, the log line that records the verdict has to say which - an
/// admission that later ends in an OOM kill is read backwards from this line.
fn describe_calibration(outcome: &lightweight_bench::Outcome) -> String {
    match outcome {
        lightweight_bench::Outcome::Applied(calibrated) => {
            format!("measured (fitted at {})", calibrated.fit_at_unix)
        }
        lightweight_bench::Outcome::Rejected(untrusted) => {
            format!("shipped defaults: {}", untrusted.reason())
        }
        lightweight_bench::Outcome::Unreadable(detail) => {
            format!("shipped defaults: the calibration file could not be read ({detail})")
        }
    }
}

pub fn choose_context(
    requested: Option<u32>,
    stored_default: Option<u32>,
    metadata: &lightweight_gguf::ModelMetadata,
    base: RuntimeParams,
    budget: lightweight_memory::Budget,
    estimator: &Estimator,
) -> ContextChoice {
    if let Some(n_ctx) = requested {
        return ContextChoice {
            n_ctx,
            source: ContextSource::Requested,
        };
    }
    if let Some(n_ctx) = stored_default {
        return ContextChoice {
            n_ctx,
            source: ContextSource::Setting,
        };
    }
    ContextChoice {
        n_ctx: estimator
            .largest_safe_context_against(metadata, base, budget, None)
            .unwrap_or(base.n_ctx),
        source: ContextSource::Fitted,
    }
}

/// Make a model resident, replacing whatever is loaded now.
///
/// See the module note for why the steps are in this order.
pub async fn load_model(
    state: &Arc<GatewayState>,
    id: &str,
    options: LoadOptions,
    job: &Arc<Job>,
) -> Result<ResidentModel, ManagerError> {
    let manager = state.manager().ok_or(ManagerError::NoCatalog)?;
    let _busy = manager
        .operation
        .try_lock()
        .map_err(|_| ManagerError::Busy)?;

    // By alias or by id. Everything past this line works on the record, so
    // the engine and the scheduler never see the alias.
    let model = manager
        .resolve(id)
        .await
        .ok_or_else(|| CatalogError::UnknownModel { id: id.to_owned() })?;
    if !model.is_present() {
        return Err(ManagerError::FileMissing {
            id: model.id.clone(),
            path: model.path.clone(),
        });
    }

    // The catalog's own reader, not a second copy: "is this a model?" must
    // have one answer.
    let metadata = lightweight_catalog::read_header(&model.path)?;
    let defaults = manager.defaults();
    let cache_type = options.kv_type.unwrap_or(defaults.kv_type);
    let cpu = CpuInfo::detect();
    let base = RuntimeParams {
        cache_type_k: cache_type,
        cache_type_v: cache_type,
        threads: Some(
            options
                .threads
                .or(defaults.threads)
                .unwrap_or_else(|| cpu.default_threads()),
        ),
        // A placeholder: the real slot count is chosen below, once the budget
        // and this model's caches are both known.
        n_parallel: 1,
        threads_batch: options.threads_batch,
        load_mode: options.load_mode,
        ..RuntimeParams::default()
    };
    // Applied through the builder so `n_batch` is raised with it: the engine
    // refuses a physical batch larger than the logical one.
    let base = match options.ubatch {
        Some(ubatch) => base.with_ubatch(ubatch),
        None => base,
    };

    // Admission control, exactly as `hermes serve` does it: never promise a
    // model will run because its weights fit.
    let estimator = Estimator::headless();
    let snapshot = match state.memory_snapshot() {
        Ok(snapshot) => Some(snapshot),
        // `--force` is the caller accepting the risk, and a probe failure is
        // precisely the case where `MemoryError` advertises `ForceLoad` as its
        // one remedy. Refusing here anyway made that remedy unreachable: the
        // error told the user to force it, and forcing it changed nothing,
        // because this `?` ran before `options.force` was ever consulted.
        //
        // It is honoured now, and what gets skipped is said out loud. A load
        // that proceeded with no admission control and no line in the log would
        // leave an OOM kill twenty minutes later with no antecedent, which is
        // the reason every other verdict on this path is logged too.
        Err(error) if options.force => {
            tracing::warn!(
                target: targets::MEMORY,
                model = %model.id,
                error = %error,
                "memory could not be probed and the load was forced: \
                 admission control skipped for this load"
            );
            None
        }
        Err(error) => return Err(error.into()),
    };

    // What the outgoing engine is about to hand back, if there is one.
    //
    // This load is judged before the old engine is stopped, because it is
    // stopped only once the load has been admitted - a refusal must never cost
    // the user the model they already had. Judging it against memory the
    // outgoing engine still holds refuses swaps for a shortage that will not
    // exist by the time it matters.
    //
    // Only the anonymous part is credited. The engine mmaps the weights, so
    // most of its resident set is file-backed page cache already inside
    // `MemAvailable`; crediting the whole of it would count the weights twice
    // and the error would be the optimistic one that ends in an OOM kill. A
    // probe that could not read reports `None`, and `None` credits nothing.
    //
    // A locked engine is the exception, and it is why `locked` is credited
    // beside `anon_rss`: `mlock` pins the weights, so they are no longer
    // file-backed cache the kernel counts as available — they are genuinely
    // occupied and genuinely returned when the engine exits. Crediting only
    // the anonymous set there would under-credit by the size of the model and
    // refuse a swap that fits.
    // Without a probe there is no budget, so nothing may be fitted to one.
    // The caller's own numbers stand, and where they gave none the conservative
    // default does - never the largest context this machine "could" give, which
    // is a claim only a budget can support.
    let mut params = base.with_context(
        options
            .n_ctx
            .or(crate::store_api::gateway_settings(state).default_n_ctx)
            .unwrap_or(base.n_ctx),
    );
    // `None` where the load was forced past a probe failure. It reaches the
    // resident record as a `ram_verdict` of `None`, which is the honest answer:
    // this load was never judged, and a stored label saying otherwise would be
    // the confident wrong number this codebase refuses everywhere else.
    let mut judged: Option<lightweight_memory::Estimate> = None;

    if let Some(snapshot) = snapshot {
        let reclaimable = if state.catalog.resident().await.is_some() {
            let usage = state.backend.resource_usage().await.ok().flatten();
            let anonymous = usage
                .and_then(|usage| usage.anon_rss)
                .unwrap_or(lightweight_core::units::Bytes::ZERO);
            let locked = state
                .catalog
                .resident()
                .await
                .filter(|resident| {
                    resident
                        .effective
                        .load_mode
                        .is_some_and(lightweight_core::LoadMode::locks_weights)
                })
                .and_then(|_| usage.map(|usage| usage.rss.get().saturating_sub(anonymous.get())))
                .unwrap_or(0);
            lightweight_core::units::Bytes(anonymous.get().saturating_add(locked))
        } else {
            lightweight_core::units::Bytes::ZERO
        };
        let budget = lightweight_memory::Budget::of(snapshot).reclaiming(reclaimable);

        // How many clients this machine should serve *this* model to, decided
        // before the context is fitted: the two are coupled through the KV cache,
        // and fitting a window first would size it for a slot count that has not
        // been chosen yet.
        let slots = estimator.choose_concurrency(
            defaults.concurrency,
            cpu.logical_cores,
            Some(&metadata),
            base,
            budget,
        );
        let base = RuntimeParams {
            n_parallel: slots.slots,
            ..base
        };

        let chosen = choose_context(
            options.n_ctx,
            crate::store_api::gateway_settings(state).default_n_ctx,
            &metadata,
            base,
            budget,
            &estimator,
        );
        let fitted_params = base.with_context(chosen.n_ctx);

        // The first point at which this load's bucket is known: a calibration
        // is keyed by context and slot count, and both were decided just above.
        //
        // So the conservative model chooses the shape and a measured one judges
        // it, which is the safe order rather than an awkward one. A fit only
        // ever lowers the compute and overhead terms - the exact half is
        // untouchable - so a window fitted against the shipped coefficients is
        // never larger than one fitted against a measurement of the same
        // machine, and the verdict below is passed on a window this machine has
        // already been shown to manage.
        let (estimator, calibration) = state.estimator_for(&metadata, fitted_params);
        if let lightweight_bench::Outcome::Unreadable(detail) = &calibration {
            tracing::warn!(
                target: targets::MEMORY,
                model = %model.id,
                detail = %detail,
                "the calibration file could not be read; \
                 this load is estimated with the shipped coefficients"
            );
        }
        let estimate = estimator.estimate_against(&metadata, fitted_params, budget);

        // Every admission decision is recorded, admitted or refused. An OOM kill
        // twenty minutes from now is classified by the supervisor but has no
        // antecedent unless the verdict that let the load through is in the same
        // log. `Tight` is a warning for exactly that reason: it is the verdict that
        // precedes the kill.
        if estimate.verdict == Verdict::Tight {
            tracing::warn!(
                target: targets::MEMORY,
                model = %model.id,
                verdict = estimate.verdict.label(),
                confidence = ?estimate.confidence,
                n_ctx = chosen.n_ctx,
                context_source = ?chosen.source,
                kv_type = %fitted_params.cache_type_k,
                total = %estimate.total,
                budget = %estimate.budget,
                margin = %estimate.margin,
                reclaimable = %estimate.reclaimable,
                calibration = %describe_calibration(&calibration),
                "admitting a load that leaves less headroom than the safety margin"
            );
        } else {
            tracing::info!(
                target: targets::MEMORY,
                model = %model.id,
                verdict = estimate.verdict.label(),
                confidence = ?estimate.confidence,
                n_ctx = chosen.n_ctx,
                context_source = ?chosen.source,
                kv_type = %fitted_params.cache_type_k,
                total = %estimate.total,
                budget = %estimate.budget,
                margin = %estimate.margin,
                reclaimable = %estimate.reclaimable,
                forced = options.force,
                calibration = %describe_calibration(&calibration),
                "admission verdict"
            );
        }

        // A locking load may not proceed on `Tight`.
        //
        // Locked pages cannot be reclaimed, so overshooting them is an OOM kill
        // rather than the paging that `Tight` otherwise means. The verdict that is
        // merely a warning for a memory-mapped load is a refusal for this one,
        // and `--force` remains the way to say it anyway.
        if fitted_params
            .load_mode
            .is_some_and(lightweight_core::LoadMode::locks_weights)
            && estimate.verdict == Verdict::Tight
            && !options.force
        {
            return Err(ManagerError::Insufficient {
                model: model.id.clone(),
                required: estimate.total.to_string(),
                available: estimate.budget.to_string(),
                estimate: Box::new(estimate),
            });
        }

        if estimate.verdict == Verdict::Insufficient && !options.force {
            return Err(ManagerError::Insufficient {
                model: model.id.clone(),
                // Rendered rather than raw: this string reaches the user, and
                // "2.47 GiB" is the number they can act on.
                required: estimate.total.to_string(),
                available: estimate.budget.to_string(),
                estimate: Box::new(estimate),
            });
        }

        params = fitted_params;
        judged = Some(estimate);
    }

    // Nothing new starts, and what is running is left to finish.
    let scheduler = state.scheduler();
    let _paused = scheduler.pause();
    if !scheduler.drain(DRAIN_TIMEOUT).await {
        return Err(ManagerError::DrainTimedOut {
            seconds: DRAIN_TIMEOUT.as_secs(),
        });
    }

    // The engine the previous model was in is stopped by `load` itself, before
    // it launches the new one, so two models are never resident at once.
    let (progress, pump) = load_progress(job);
    let request = LoadRequest {
        model: ModelId::with_context(&model.id, params.n_ctx),
        gguf_path: model.path.clone(),
        metadata: Arc::new(metadata),
        runtime: params,
    };
    let loaded = state
        .backend
        .load(request, progress, job.cancel_token())
        .await;
    report_pump(pump.await);
    let loaded = loaded?;

    // The ceilings follow the context that is actually running, and the slot
    // count follows the engine that is actually running. Inheriting either
    // across a swap is the same failure: a number that was correct for the
    // model it was computed for and is wrong for the one being served.
    scheduler.set_band_limits(BandLimits::for_context(loaded.effective.n_ctx));
    scheduler.set_capacity(loaded.effective.n_parallel);

    let resident = ResidentModel {
        id: loaded.model.clone(),
        alias: model.alias.clone(),
        instance: loaded.instance,
        n_ctx: loaded.effective.n_ctx,
        architecture: model.architecture.clone(),
        param_count: model.param_count,
        quantization: model.quantization.clone(),
        model_max_context_length: model.context_length,
        ram_verdict: judged
            .as_ref()
            .map(|estimate| estimate.verdict.label().to_owned()),
        backend: Some(state.backend.id().to_string()),
        model_path: model.path.display().to_string(),
        effective: loaded.effective,
    };
    state.catalog.set_resident(Some(resident.clone())).await;
    manager.mark_loaded(&model.id, loaded.effective.n_ctx).await;

    tracing::info!(
        target: targets::MODEL,
        id = %resident.id,
        n_ctx = resident.n_ctx,
        verdict = ?judged.as_ref().map(|estimate| estimate.verdict),
        "model loaded on a running gateway"
    );
    job.set(JobState::Succeeded {
        model: Some(model.id.clone()),
    });
    Ok(resident)
}

/// Release whatever is loaded.
///
/// Idempotent: unloading nothing succeeds, so a UI need not know the state
/// before asking.
pub async fn unload_model(state: &Arc<GatewayState>) -> Result<Option<ModelId>, ManagerError> {
    let Some(resident) = state.catalog.resident().await else {
        return Ok(None);
    };

    let scheduler = state.scheduler();
    let _paused = scheduler.pause();
    if !scheduler.drain(DRAIN_TIMEOUT).await {
        return Err(ManagerError::DrainTimedOut {
            seconds: DRAIN_TIMEOUT.as_secs(),
        });
    }

    state.backend.unload(resident.instance).await?;
    state.catalog.set_resident(None).await;
    tracing::info!(target: targets::MODEL, id = %resident.id, "model unloaded");
    Ok(Some(resident.id))
}

/// Forward load progress into a job, throttled the same way.
///
/// A first load on a fresh profile downloads the engine, which reports per
/// chunk exactly as a model download does.
fn load_progress(job: &Arc<Job>) -> (mpsc::Sender<LoadProgress>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel(32);
    let job = Arc::clone(job);
    let pump = tokio::spawn(async move {
        let mut throttle = Throttle::default();
        while let Some(progress) = rx.recv().await {
            let step = match &progress {
                LoadProgress::AcquiringRuntime { downloaded, total } => {
                    Step::Fraction("acquiring_runtime", *downloaded, *total)
                }
                LoadProgress::VerifyingRuntime => Step::Stage("verifying_runtime"),
                LoadProgress::StartingEngine => Step::Stage("starting_engine"),
                LoadProgress::LoadingWeights => Step::Stage("loading_weights"),
                LoadProgress::Ready => Step::Stage("ready"),
            };
            if throttle.should_emit(step) {
                job.advance(Stage::Load { progress });
            }
        }
    });
    (tx, pump)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::jobs::{JobKind, Jobs};
    use lightweight_catalog::CatalogStore;
    use lightweight_catalog::install::Installer;
    use tokio_util::sync::CancellationToken;

    fn manager() -> ModelManager {
        let root = std::env::temp_dir().join(format!(
            "hermes-manager-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        ModelManager::new(
            CatalogStore::in_memory(),
            Installer::new(root.join("models"), root.join("downloads")).expect("installer"),
            RuntimeDefaults::default(),
        )
    }

    #[tokio::test]
    async fn a_second_operation_is_refused_while_one_is_running() {
        // One at a time: two clients loading two models at once would race the
        // engine, and two downloads would fight over one partial file.
        //
        // The guard is taken directly rather than by starting a real install.
        // An earlier version of this test raced two installs and, when the
        // first failed fast, the second went to the network and downloaded a
        // 100 MB model *inside a unit test* — the suite promises no network and
        // no model downloads, and the test proved nothing either way.
        let manager = manager();
        let jobs = Jobs::new();
        let job = jobs.start(JobKind::Download, &CancellationToken::new());

        let held = manager
            .operation
            .try_lock()
            .expect("nothing else is running");

        let refused = manager
            .install(
                &AddModel::Pinned {
                    id: "smollm2-135m-instruct-q4_k_m".into(),
                },
                &job,
            )
            .await;
        match refused {
            Err(ManagerError::Busy) => {}
            other => panic!("a concurrent install was not refused: {other:?}"),
        }

        // And it is a wait, not a wall: the next one goes through.
        drop(held);
        assert!(
            manager.operation.try_lock().is_ok(),
            "the operation lock was not released"
        );
    }

    #[tokio::test]
    async fn an_import_of_a_file_that_is_not_there_says_so_without_touching_the_catalog() {
        let manager = manager();
        let jobs = Jobs::new();
        let job = jobs.start(JobKind::Import, &CancellationToken::new());

        let err = manager
            .import(PathBuf::from("/definitely/not/here.gguf"), &job)
            .await
            .expect_err("a missing file must not be imported");
        assert_eq!(err.code(), "model_file_not_found");
        assert!(manager.models().await.is_empty());
    }

    #[test]
    fn a_gateway_with_no_catalog_says_so_rather_than_claiming_to_be_busy() {
        // These are different things, and a client retrying a "busy" that will
        // never clear is the cost of confusing them.
        let err = ManagerError::NoCatalog;
        assert_eq!(err.code(), "no_model_catalog");
        assert_ne!(err.code(), ManagerError::Busy.code());
        assert!(!err.kind().is_retryable());
    }

    #[test]
    fn a_busy_manager_asks_the_caller_to_come_back_rather_than_failing() {
        // Two clients pressing "load" is ordinary. It is a wait, not an error.
        let err = ManagerError::Busy;
        assert_eq!(err.code(), "model_operation_in_progress");
        assert_eq!(err.http_status(), 429);
        assert!(err.kind().is_retryable());
    }

    #[test]
    fn a_stuck_engine_surfaces_rather_than_hanging_the_gateway() {
        let err = ManagerError::DrainTimedOut { seconds: 600 };
        assert_eq!(err.code(), "drain_timed_out");
        assert_eq!(err.http_status(), 503);
        assert!(!err.remedies().is_empty());
    }

    #[test]
    fn a_catalog_error_keeps_its_own_identity_through_the_manager() {
        // The UI branches on these codes; flattening them into one would make
        // "which model?" and "why?" unanswerable.
        let err = ManagerError::from(CatalogError::UnknownModel { id: "x".into() });
        assert_eq!(err.code(), "unknown_model");
        assert_eq!(err.http_status(), 404);

        let err = ManagerError::from(BackendError::NoModelLoaded);
        assert_eq!(err.code(), "no_model_loaded");
    }

    #[test]
    fn a_machine_that_could_not_be_measured_says_so_and_offers_a_way_through() {
        // This used to be wrapped in a generic I/O error, which threw away both
        // halves of what the caller needs: which probe failed, and that --force
        // exists. A load refused for an unreadable /proc is not the same thing
        // as a load refused because the model does not fit.
        let err = ManagerError::from(lightweight_system_info::MemoryError::UnsupportedPlatform {
            platform: "macos",
        });
        assert_eq!(err.code(), "memory_probe_unsupported");
        let remedies = err.remedies();
        assert_eq!(remedies.len(), 1);
        assert_eq!(
            remedies[0].action,
            lightweight_core::RemedyAction::ForceLoad
        );
    }

    #[test]
    fn a_missing_file_names_the_model_and_the_path() {
        let err = ManagerError::FileMissing {
            id: "qwen3".into(),
            path: PathBuf::from("/models/gone.gguf"),
        };
        let message = err.to_string();
        assert!(message.contains("qwen3"));
        assert!(message.contains("gone.gguf"));
        assert_eq!(err.http_status(), 404);
    }

    // --- removal ---------------------------------------------------------

    /// A fresh directory for one removal test, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "hermes-remove-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("scratch dir");
            Self(dir)
        }

        fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, bytes).expect("write");
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A catalog record, as an install would leave it, for `path`.
    fn record(id: &str, path: PathBuf, source: lightweight_catalog::Source) -> InstalledModel {
        InstalledModel {
            id: id.into(),
            alias: None,
            name: id.into(),
            path,
            bytes: 4,
            sha256: "0".repeat(64),
            integrity: lightweight_catalog::Integrity::Recorded,
            source,
            architecture: "llama".into(),
            supported: true,
            param_count: None,
            quantization: None,
            context_length: None,
            weight_bytes: None,
            added_at: 0,
            last_loaded_at: None,
            last_n_ctx: None,
        }
    }

    fn downloaded() -> lightweight_catalog::Source {
        lightweight_catalog::Source::Link {
            url: "https://example.invalid/m.gguf".into(),
        }
    }

    fn imported(path: &std::path::Path) -> lightweight_catalog::Source {
        lightweight_catalog::Source::Import {
            original_path: path.to_path_buf(),
        }
    }

    async fn holding(manager: &ModelManager, models: Vec<InstalledModel>) {
        let mut catalog = manager.catalog.lock().await;
        for model in models {
            catalog.insert(model).expect("insert");
        }
    }

    const DELETE: RemovalRequest<'static> = RemovalRequest {
        file: FileAction::Delete {
            imported_confirmed: false,
        },
        origin: Origin::SameMachine,
        expected_path: None,
    };
    const DELETE_IMPORTED: RemovalRequest<'static> = RemovalRequest {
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

    #[tokio::test]
    async fn removing_a_downloaded_model_deletes_its_file_and_nothing_beside_it() {
        let dir = Scratch::new("downloaded");
        let file = dir.file("ours.gguf", b"GGUF");
        let neighbour = dir.file("neighbour.gguf", b"GGUF");
        let partial = dir.file("other.gguf.part", b"GG");
        let manager = manager();
        holding(
            &manager,
            vec![
                record("ours", file.clone(), downloaded()),
                record("neighbour", neighbour.clone(), downloaded()),
            ],
        )
        .await;

        let removal = manager.remove("ours", DELETE, None).await.expect("removed");
        assert_eq!(removal.file, RemovedFile::Deleted);
        assert!(!file.exists(), "the downloaded file is still there");
        assert!(neighbour.is_file() && partial.is_file() && dir.0.is_dir());
        assert!(manager.get("ours").await.is_none());
        assert!(
            manager.get("neighbour").await.is_some(),
            "another model went with it"
        );
    }

    #[tokio::test]
    async fn the_model_the_engine_holds_is_read_under_the_lock_and_refused() {
        // `remove_unless_resident` is what the HTTP handler calls: the loaded
        // model comes from the engine, read once the operation lock is held,
        // so a load that finished a moment ago is seen and its file kept.
        let dir = Scratch::new("resident");
        let file = dir.file("ours.gguf", b"GGUF");
        let manager = manager();
        holding(&manager, vec![record("ours", file.clone(), downloaded())]).await;
        let engine = crate::catalog::shared(Some(ResidentModel {
            id: lightweight_core::ModelId::with_context("ours", 4096),
            alias: None,
            instance: lightweight_core::InstanceId::new(),
            n_ctx: 4096,
            architecture: "llama".into(),
            param_count: None,
            quantization: None,
            model_max_context_length: None,
            ram_verdict: None,
            backend: None,
            model_path: file.display().to_string(),
            effective: lightweight_core::RuntimeParams::default().with_context(4096),
        }));

        let err = manager
            .remove_unless_resident("ours", DELETE, &engine)
            .await
            .expect_err("the loaded model must be refused");
        assert_eq!(err.code(), "model_in_use");
        assert!(file.is_file(), "the loaded model's file was deleted");
        assert!(
            manager.get("ours").await.is_some(),
            "the record was dropped"
        );

        // Once nothing is loaded the same call goes ahead.
        engine.set_resident(None).await;
        let removal = manager
            .remove_unless_resident("ours", DELETE, &engine)
            .await
            .expect("removed once unloaded");
        assert_eq!(removal.file, RemovedFile::Deleted);
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn a_catalog_only_removal_keeps_the_file_and_says_so() {
        let dir = Scratch::new("kept");
        let file = dir.file("ours.gguf", b"GGUF");
        let manager = manager();
        holding(&manager, vec![record("ours", file.clone(), downloaded())]).await;

        let removal = manager.remove("ours", KEEP, None).await.expect("removed");
        assert_eq!(removal.file, RemovedFile::Kept);
        assert!(file.is_file());
        assert!(manager.get("ours").await.is_none());
    }

    #[tokio::test]
    async fn an_imported_original_is_deleted_only_once_its_deletion_is_confirmed() {
        // The user's own file, never copied: "delete the file" alone — which an
        // older client only ever meant for a download — must not reach it.
        let dir = Scratch::new("imported");
        let file = dir.file("theirs.gguf", b"GGUF");
        let manager = manager();
        holding(
            &manager,
            vec![record("theirs", file.clone(), imported(&file))],
        )
        .await;

        let err = manager
            .remove("theirs", DELETE, None)
            .await
            .expect_err("an unconfirmed delete of an imported original");
        assert_eq!(err.code(), "imported_file_confirmation_required");
        assert_eq!(std::fs::read(&file).expect("still there"), b"GGUF");
        assert!(manager.get("theirs").await.is_some());

        let removal = manager
            .remove("theirs", DELETE_IMPORTED, None)
            .await
            .expect("removed");
        assert_eq!(removal.file, RemovedFile::Deleted);
        assert!(!file.exists(), "the confirmed original is still there");
        assert!(manager.get("theirs").await.is_none());
    }

    #[tokio::test]
    async fn a_file_another_entry_still_names_is_never_deleted() {
        let dir = Scratch::new("shared");
        let file = dir.file("shared.gguf", b"GGUF");
        let manager = manager();
        holding(
            &manager,
            vec![
                record("first", file.clone(), downloaded()),
                record("second", file.clone(), downloaded()),
            ],
        )
        .await;

        let err = manager
            .remove("first", DELETE, None)
            .await
            .expect_err("a shared file must not be deleted");
        assert_eq!(err.code(), "model_file_shared");
        assert!(file.is_file(), "a file the other entry needs was deleted");
        assert!(manager.get("first").await.is_some());
        assert!(manager.get("second").await.is_some());
    }

    #[tokio::test]
    async fn a_downloaded_file_already_gone_is_reported_as_such() {
        let dir = Scratch::new("missing");
        let manager = manager();
        holding(
            &manager,
            vec![record("gone", dir.0.join("gone.gguf"), downloaded())],
        )
        .await;

        let removal = manager.remove("gone", DELETE, None).await.expect("removed");
        assert_eq!(removal.file, RemovedFile::AlreadyMissing);
        assert!(manager.get("gone").await.is_none());
        assert!(dir.0.is_dir());
    }

    #[tokio::test]
    async fn a_directory_at_the_model_path_is_refused_and_left_whole() {
        let dir = Scratch::new("undeletable");
        let stuck = dir.0.join("stuck.gguf");
        std::fs::create_dir_all(stuck.join("inside")).expect("dir");
        let manager = manager();
        holding(&manager, vec![record("stuck", stuck.clone(), downloaded())]).await;

        let err = manager
            .remove("stuck", DELETE, None)
            .await
            .expect_err("a directory must never be removed");
        assert_eq!(err.code(), "model_file_not_regular");
        assert!(
            manager.get("stuck").await.is_some(),
            "the record was dropped"
        );
        assert!(
            stuck.join("inside").is_dir(),
            "something under the path was removed"
        );
    }

    #[tokio::test]
    async fn removal_is_refused_while_another_model_operation_runs_and_nothing_changes() {
        let dir = Scratch::new("busy");
        let file = dir.file("ours.gguf", b"GGUF");
        let manager = manager();
        holding(&manager, vec![record("ours", file.clone(), downloaded())]).await;

        let held = manager
            .operation
            .try_lock()
            .expect("nothing else is running");
        let err = manager
            .remove("ours", DELETE, None)
            .await
            .expect_err("a removal during a load or download must be refused");
        assert_eq!(err.code(), "model_operation_in_progress");
        assert!(file.is_file());
        assert!(manager.get("ours").await.is_some());

        // Refused, never queued: the operation that holds the lock is still
        // the only one, and the next removal goes through once it ends.
        drop(held);
        assert_eq!(
            manager
                .remove("ours", DELETE, None)
                .await
                .expect("removed")
                .file,
            RemovedFile::Deleted
        );
    }

    #[tokio::test]
    async fn the_loaded_model_is_refused_and_nothing_changes() {
        let dir = Scratch::new("loaded");
        let file = dir.file("ours.gguf", b"GGUF");
        let manager = manager();
        holding(&manager, vec![record("ours", file.clone(), downloaded())]).await;

        let loaded = ModelId::new("ours");
        let err = manager
            .remove("ours", DELETE, Some(&loaded))
            .await
            .expect_err("the loaded model must not be removed");
        assert_eq!(err.code(), "model_in_use");
        assert!(file.is_file());
        assert!(manager.get("ours").await.is_some());
    }

    #[tokio::test]
    async fn a_catalog_only_removal_that_cannot_be_saved_keeps_the_model_and_its_file() {
        let dir = Scratch::new("unsaved");
        let file = dir.file("ours.gguf", b"GGUF");
        let catalog_path = dir.0.join("catalog.json");
        let mut catalog = CatalogStore::open(&catalog_path).expect("catalog");
        catalog
            .insert(record("ours", file.clone(), downloaded()))
            .expect("insert");
        catalog.save().expect("first save");
        let manager = ModelManager::new(
            catalog,
            Installer::new(dir.0.join("models"), dir.0.join("downloads")).expect("installer"),
            RuntimeDefaults::default(),
        );
        // A non-empty directory where the catalog file goes: the atomic rename
        // that saves it now fails, on every platform.
        std::fs::remove_file(&catalog_path).expect("remove the catalog file");
        std::fs::create_dir_all(catalog_path.join("blocker")).expect("block the save");

        let err = manager
            .remove("ours", KEEP, None)
            .await
            .expect_err("an unsaved removal must not report success");
        assert_eq!(err.code(), "io_error");
        assert!(
            manager.get("ours").await.is_some(),
            "the record was lost from memory"
        );
        assert!(file.is_file());
    }

    #[tokio::test]
    async fn a_delete_whose_catalog_cannot_be_saved_says_the_file_is_gone_and_a_retry_finishes() {
        let dir = Scratch::new("half");
        let file = dir.file("ours.gguf", b"GGUF");
        let catalog_path = dir.0.join("catalog.json");
        let mut catalog = CatalogStore::open(&catalog_path).expect("catalog");
        catalog
            .insert(record("ours", file.clone(), downloaded()))
            .expect("insert");
        catalog.save().expect("first save");
        let manager = ModelManager::new(
            catalog,
            Installer::new(dir.0.join("models"), dir.0.join("downloads")).expect("installer"),
            RuntimeDefaults::default(),
        );
        std::fs::remove_file(&catalog_path).expect("remove the catalog file");
        std::fs::create_dir_all(catalog_path.join("blocker")).expect("block the save");

        let err = manager
            .remove("ours", DELETE, None)
            .await
            .expect_err("half a removal must not report success");
        assert_eq!(err.code(), "model_file_deleted_catalog_not_saved");
        assert!(!file.exists(), "the file was not deleted");
        assert!(
            manager.get("ours").await.is_some(),
            "the record must outlive its file until a save succeeds"
        );

        std::fs::remove_dir_all(&catalog_path).expect("unblock the save");
        let removal = manager.remove("ours", DELETE, None).await.expect("retry");
        assert_eq!(removal.file, RemovedFile::AlreadyMissing);
        assert!(manager.get("ours").await.is_none());
    }
}
