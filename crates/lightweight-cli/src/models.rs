//! `hermes models` — the catalog, without a server running.
//!
//! Everything here works against the catalog file directly. That is the point:
//! "what models does this machine have, and will this one fit?" is a question
//! about the machine, not about a process, and answering it must not require
//! starting an engine.

use std::fmt::Write as _;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use lightweight_catalog::install::{AddModel, InstallProgress, Installer};
use lightweight_catalog::removal::{
    self, FileAction, FileState, Origin, RemovalRequest, RemovedFile,
};
use lightweight_catalog::{CatalogError, CatalogStore, InstalledModel, manifest};
use lightweight_core::Actionable;
use lightweight_core::units::Bytes;
use lightweight_system_info::DataPaths;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Open the catalog for the current profile.
pub fn open(paths: &DataPaths) -> Result<CatalogStore, String> {
    CatalogStore::open(paths.catalog_file()).map_err(crate::serve::describe)
}

/// `hermes models list`.
pub fn list(out: &mut String, store: &CatalogStore) {
    if store.is_empty() {
        let _ = writeln!(
            out,
            "No models yet.\n\n  hermes models available          what can be downloaded\n  hermes models add <id>           download one\n  hermes models import <file>      register a .gguf you already have"
        );
        return;
    }

    // The alias first, because it is the name clients use; the id beside it,
    // because it is the one that never changes.
    let alias_width = store
        .models()
        .filter_map(|model| model.alias.as_deref())
        .map(|alias| alias.chars().count())
        .max()
        .unwrap_or(0)
        .clamp("ALIAS".len(), lightweight_catalog::alias::MAX_ALIAS_CHARS);
    let _ = writeln!(
        out,
        "{:<alias_width$}  {:<32} {:>9}  {:<10} {:<9} INTEGRITY",
        "ALIAS", "ID", "SIZE", "ARCH", "CONTEXT"
    );
    for model in store.models() {
        let context = model
            .context_length
            .map_or_else(|| "unknown".to_owned(), |ctx| ctx.to_string());
        let mut flags = String::new();
        if !model.is_present() {
            // Kept, not deleted: the drive may simply not be mounted.
            flags.push_str("  [file missing]");
        }
        if !model.supported {
            flags.push_str("  [architecture not supported by this engine]");
        }
        let _ = writeln!(
            out,
            "{:<alias_width$}  {:<32} {:>9}  {:<10} {:<9} {}{}",
            model.alias.as_deref().unwrap_or("—"),
            model.id,
            Bytes(model.bytes).to_string(),
            model.architecture,
            context,
            model.integrity.label(),
            flags
        );
    }
}

/// `hermes models available`.
pub fn available(out: &mut String, store: &CatalogStore) {
    let _ = writeln!(out, "Models this build is known to run:\n");
    for model in manifest::MODELS {
        let installed = store.get(model.id).is_some();
        let _ = writeln!(
            out,
            "  {:<32} {:>9}  {} {}",
            model.id,
            Bytes(model.size).to_string(),
            model.parameters,
            if installed { "(installed)" } else { "" }
        );
        let _ = writeln!(out, "  {:<32} {}", "", model.summary);
    }
    let _ = writeln!(
        out,
        "\nAnything else with a direct https link works too:\n  hermes models add --url <link> [--sha256 <digest>]"
    );
}

/// `hermes models import <path>`.
pub async fn import(
    out: &mut String,
    paths: &DataPaths,
    store: &mut CatalogStore,
    path: &Path,
) -> Result<InstalledModel, String> {
    let installer = installer(paths)?;
    let (tx, reporter) = reporter("hashing");
    let model = installer
        .import(store, path, &tx)
        .await
        .map_err(crate::serve::describe)?;
    drop(tx);
    let _ = reporter.await;

    describe_added(out, &model);
    Ok(model)
}

/// `hermes models add <id>` and `hermes models add --url <link>`.
pub async fn add(
    out: &mut String,
    paths: &DataPaths,
    store: &mut CatalogStore,
    request: &AddModel,
) -> Result<InstalledModel, String> {
    let installer = installer(paths)?;
    let (tx, reporter) = reporter("downloading");

    // Ctrl-C leaves the partial file in place on purpose, so re-running the
    // command resumes rather than starting again.
    let cancel = CancellationToken::new();
    let interrupt = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            interrupt.cancel();
        }
    });

    // The same location the gateway would use, from the same setting; an
    // unusable chosen directory is an error here too, never a fallback.
    let storage = lightweight_store::StorageConfigStore::new(paths.storage_config_file());
    let destination = lightweight_gateway::manager::resolve_destination(&installer, Some(&storage))
        .map_err(crate::serve::describe)?;
    let model = installer
        .add_into(store, request, &destination, &tx, &cancel)
        .await
        .map_err(crate::serve::describe)?;
    drop(tx);
    let _ = reporter.await;

    describe_added(out, &model);
    Ok(model)
}

/// An alias asked for with `--alias`, checked before anything is fetched.
///
/// A name that is invalid or already taken is reported now, not after a
/// multi-gigabyte download has finished.
pub fn check_new_alias(
    store: &CatalogStore,
    alias: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(raw) = alias else {
        return Ok(None);
    };
    store
        .check_alias(raw, None)
        .map(Some)
        .map_err(crate::serve::describe)
}

/// Give a model that was just added the alias asked for with `--alias`.
pub fn name_added(
    out: &mut String,
    store: &mut CatalogStore,
    added: &InstalledModel,
    alias: Option<&str>,
) -> Result<(), String> {
    match alias {
        Some(alias) => set_alias(out, store, &added.id, Some(alias)),
        None => Ok(()),
    }
}

/// How long to wait for a local gateway to answer.
///
/// Loopback, so a gateway that is there answers in milliseconds; this only
/// bounds the case where something holds the port and never replies, which is
/// treated as a gateway in the way. It must comfortably outlast a *refused*
/// connection, which is how "nothing is listening" is recognised: on Windows a
/// loopback connect to a closed port is retried for about two seconds before
/// it is refused, and a two-second budget turned exactly that into a timeout —
/// caught by `check (windows-x64)`, not by the Linux box this was written on.
const GATEWAY_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// What is listening where a gateway serving this profile would be.
#[derive(Debug, PartialEq, Eq)]
pub enum LocalGateway {
    /// Nothing answered: the catalog file is nobody else's right now.
    Absent,
    /// A gateway serving this very catalog, at this base URL. It owns the
    /// catalog in memory and will overwrite the file on its next save, so an
    /// alias must be changed through it.
    Ours(String),
    /// A gateway serving a *different* profile. Its catalog is not this one.
    OtherProfile,
}

/// Look for a gateway serving this profile on `127.0.0.1:port`.
///
/// No discovery beyond the one port a gateway with this profile's bind
/// settings would use: `GET /api/v1/gateway` reports the data directory it
/// serves, which is compared with ours. Loopback control requests need no key.
/// Anything that answers but cannot be read as a gateway report is an error,
/// because writing the file under a process that may own it is the outcome
/// this exists to avoid.
pub async fn local_gateway(paths: &DataPaths, port: u16) -> Result<LocalGateway, String> {
    probe_local_gateway(paths, port)
        .await
        .map_err(|probe| match probe {
            ProbeError::Failed(message) => message,
            ProbeError::Unconfirmed(why) => gateway_in_the_way(port, &why),
        })
}

/// Why [`probe_local_gateway`] could not say who owns the catalog.
///
/// Kept apart from the sentence that reports it, because that sentence must
/// name what was *not* done — an alias not changed, a model not removed — and
/// only the caller knows which.
enum ProbeError {
    /// The probe itself could not be made (no HTTP client).
    Failed(String),
    /// Something that is, or may be, a Lightweight gateway answered, but did
    /// not say which data directory it serves.
    Unconfirmed(String),
}

/// [`local_gateway`], with the refusal left for the caller to word.
async fn probe_local_gateway(paths: &DataPaths, port: u16) -> Result<LocalGateway, ProbeError> {
    if port == 0 {
        return Ok(LocalGateway::Absent);
    }
    let base = format!("http://127.0.0.1:{port}");
    let client = loopback_client().map_err(ProbeError::Failed)?;
    let response = match client
        .get(format!("{base}/api/v1/gateway"))
        .timeout(GATEWAY_PROBE_TIMEOUT)
        .send()
        .await
    {
        Ok(response) => response,
        // Refused or silent: no gateway is serving there.
        Err(err) if err.is_connect() => return Ok(LocalGateway::Absent),
        Err(err) => return Err(ProbeError::Unconfirmed(err.to_string())),
    };
    let status = response.status();
    let report: Option<serde_json::Value> = if status.is_success() {
        response.json().await.ok()
    } else {
        None
    };
    let Some(data) = report
        .as_ref()
        .and_then(|report| report["paths"]["data"].as_str())
    else {
        // Something holds the port without describing a profile. The default
        // port is also Ollama's, so it is only in the way if it says it is a
        // Lightweight gateway — one demanding a key, or an older build.
        return if is_a_lightweight_gateway(&client, &base).await {
            Err(ProbeError::Unconfirmed(format!("it answered {status}")))
        } else {
            Ok(LocalGateway::Absent)
        };
    };
    if same_dir(Path::new(data), paths.data_dir()) {
        Ok(LocalGateway::Ours(base))
    } else {
        Ok(LocalGateway::OtherProfile)
    }
}

/// Whether whatever is at `base` says it is a Lightweight gateway.
///
/// `/version` is answered unauthenticated by every build of the gateway, with a
/// `build` that has started `hermes-gateway-` since M3.
async fn is_a_lightweight_gateway(client: &reqwest::Client, base: &str) -> bool {
    let Ok(response) = client
        .get(format!("{base}/version"))
        .timeout(GATEWAY_PROBE_TIMEOUT)
        .send()
        .await
    else {
        return false;
    };
    response
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|body| {
            body["build"]
                .as_str()
                .map(|build| build.starts_with("hermes-gateway-"))
        })
        .unwrap_or(false)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

fn gateway_in_the_way(port: u16, why: &str) -> String {
    format!(
        "A Lightweight gateway appears to be running on 127.0.0.1:{port}, but this command \
         could not confirm which catalog it serves ({why}).\n\
         Use the panel or PATCH /api/v1/models/<id> to change aliases, or stop the gateway \
         before modifying the catalog with the CLI. The alias was not changed."
    )
}

/// `hermes models alias`, made through the running gateway when there is one.
///
/// A gateway holds the catalog in memory and saves it whole, so a change
/// written under it would be invisible to it now and overwritten by its next
/// save. When it is serving this profile the change goes through its control
/// API instead, which validates, persists and applies it at once. Otherwise the
/// file is changed directly, and the output says that is what happened.
pub async fn alias_command(
    out: &mut String,
    paths: &DataPaths,
    port: u16,
    store: &mut CatalogStore,
    model: &str,
    alias: Option<&str>,
) -> Result<(), String> {
    match local_gateway(paths, port).await? {
        LocalGateway::Ours(base) => alias_through_gateway(out, &base, model, alias).await,
        LocalGateway::Absent | LocalGateway::OtherProfile => {
            self::alias(out, store, model, alias)?;
            let _ = writeln!(
                out,
                "  changed in {} directly: no gateway serving this profile answered on \
                 127.0.0.1:{port}. One running on another port must be restarted to see it.",
                store.path().display()
            );
            Ok(())
        }
    }
}

async fn alias_through_gateway(
    out: &mut String,
    base: &str,
    model: &str,
    alias: Option<&str>,
) -> Result<(), String> {
    let mut url = reqwest::Url::parse(base).map_err(|err| err.to_string())?;
    url.path_segments_mut()
        .map_err(|()| format!("{base} cannot carry a path"))?
        .extend(["api", "v1", "models", model]);
    let client = loopback_client()?;
    let response = client
        .patch(url)
        .json(&serde_json::json!({ "alias": alias }))
        .timeout(GATEWAY_PROBE_TIMEOUT * 3)
        .send()
        .await
        .map_err(|err| {
            format!("the gateway at {base} stopped answering ({err}); the alias was not changed")
        })?;
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    if !status.is_success() {
        // The gateway's own sentence: it is the authority on why.
        return Err(body["error"]["message"].as_str().map_or_else(
            || format!("the gateway refused the change ({status})"),
            str::to_owned,
        ));
    }

    let id = body["id"].as_str().unwrap_or(model);
    match body["alias"].as_str() {
        Some(alias) => {
            let _ = writeln!(out, "{id} is now served as {alias:?}");
        }
        None => {
            let _ = writeln!(out, "{id} has no alias; it is served under its id");
        }
    }
    let _ = writeln!(
        out,
        "  changed through the running gateway at {base}, which saved it and applies it now"
    );
    Ok(())
}

/// `hermes models alias <model> <alias>` and `hermes models alias <model> --clear`.
///
/// `model` may be the id or the current alias.
pub fn alias(
    out: &mut String,
    store: &mut CatalogStore,
    model: &str,
    alias: Option<&str>,
) -> Result<(), String> {
    let id = store
        .resolve(model)
        .map(|found| found.id.clone())
        .ok_or_else(|| {
            crate::serve::describe(lightweight_catalog::CatalogError::UnknownModel {
                id: model.to_owned(),
            })
        })?;
    set_alias(out, store, &id, alias)
}

fn set_alias(
    out: &mut String,
    store: &mut CatalogStore,
    id: &str,
    alias: Option<&str>,
) -> Result<(), String> {
    let previous = store.get(id).and_then(|model| model.alias.clone());
    store.set_alias(id, alias).map_err(crate::serve::describe)?;
    store.save().map_err(crate::serve::describe)?;

    match (previous.as_deref(), alias.map(str::trim)) {
        (_, Some(alias)) => {
            let _ = writeln!(out, "{id} is now served as {alias:?}");
            if let Some(previous) = previous.filter(|previous| previous != alias) {
                let _ = writeln!(out, "  {previous:?} no longer names it");
            }
        }
        (Some(previous), None) => {
            let _ = writeln!(
                out,
                "cleared the alias {previous:?}; {id} is served under its id again"
            );
        }
        (None, None) => {
            let _ = writeln!(out, "{id} had no alias");
        }
    }
    Ok(())
}

/// The port a gateway serving this profile would be listening on.
///
/// The persisted bind (`config/api.json`) or the default. A gateway started
/// with `--port auto` or a one-off `--port` cannot be found this way, and the
/// commands that write directly say so in their output.
pub fn configured_port(paths: &DataPaths) -> u16 {
    lightweight_store::ApiConfigStore::new(paths.api_config_file())
        .load()
        .ok()
        .and_then(|config| config.port)
        .unwrap_or(lightweight_gateway::DEFAULT_PORT)
}

/// What `hermes models remove` was asked to do with the model's file, and on
/// whose authority.
///
/// Each flag authorizes exactly one thing, and none implies another:
///
/// - `delete` asks for the file *and* the entry to go. On its own it
///   authorizes nothing: someone must still confirm, either by typing the
///   model's name at a terminal or with `yes`.
/// - `yes` confirms, without asking, the deletion of a file Lightweight
///   *downloaded*. It does not reach an imported file, because "yes" typed into
///   a script long ago never meant "and destroy my own original".
/// - `delete_imported_original` confirms deleting an *imported* model's file —
///   the user's own original, which an import never copies. Only together with
///   `yes`; the parser enforces that.
///
/// With none of them the removal is catalog-only and the file is never touched.
#[derive(Clone, Copy, Debug, Default)]
pub struct RemoveOptions {
    pub delete: bool,
    pub yes: bool,
    pub delete_imported_original: bool,
    /// Answer with a JSON object rather than sentences.
    pub json: bool,
}

/// Where a confirmation is asked, and whether it can be.
///
/// Passed in rather than reached for, so the prompt is tested with a byte
/// string for a keyboard and a buffer for a screen, and the one decision that
/// depends on a real terminal — whether anyone is there to ask — is made once,
/// by the caller, where it can be seen.
pub struct Terminal<'a> {
    /// Both the input and the screen the prompt is written to are a terminal.
    /// Without one, nobody can be asked, so nothing is deleted on a guess.
    pub interactive: bool,
    pub input: &'a mut dyn BufRead,
    pub prompt: &'a mut dyn std::io::Write,
}

/// What `hermes models remove` did, in the shape of the gateway's answer to
/// `DELETE /api/v1/models/{id}`, so a script reads one format whichever of the
/// two made the change.
#[derive(Clone, Debug, serde::Serialize)]
pub struct RemoveReport {
    /// The canonical id of the model removed.
    pub removed: String,
    /// True only when a file was actually deleted by this command.
    pub file_deleted: bool,
    /// `deleted`, `kept`, or `already_missing`.
    pub file: RemovedFile,
    /// The file the entry named.
    pub path: PathBuf,
    /// Whether the file was the user's own imported original.
    pub imported: bool,
    /// `delete` (file and entry) or `catalog_only`.
    pub operation: &'static str,
    /// `gateway` when a running gateway made the change, `catalog_file` when
    /// this command wrote the catalog itself.
    pub through: &'static str,
}

/// A removal that did not happen, or happened only in part.
///
/// The code is the gateway's (or the catalog's) machine-readable one, kept so
/// `--json` can report it; the message is the sentence a person reads.
#[derive(Debug)]
struct Failure {
    code: String,
    message: String,
}

impl Failure {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }

    fn catalog(err: CatalogError) -> Self {
        let code = err.code().to_owned();
        let mut message = crate::serve::describe(err);
        if code == PARTIAL {
            message.push_str(RUN_AGAIN);
        }
        Self { code, message }
    }
}

/// The one outcome that is neither success nor "nothing changed".
const PARTIAL: &str = "model_file_deleted_catalog_not_saved";

/// Said after a partial outcome, from either path.
const RUN_AGAIN: &str = "\nThe file has been deleted; the catalog entry remains, shown as missing. \
     Run the same command again to finish removing the entry.";

/// What the model looks like before anything changes: the record, and — for a
/// deletion — what is at its path.
struct Preview {
    model: InstalledModel,
    imported: bool,
    /// `None` for a catalog-only removal, which never looks at the file.
    file: Option<FileState>,
}

/// Who will make the change.
enum Owner {
    /// A gateway serving this profile, at this base URL.
    Gateway(String),
    /// Nobody else: this command writes the catalog file.
    Direct,
}

/// `hermes models remove`, made through the running gateway when there is one.
///
/// The steps, in order, each one able to stop the next:
///
/// 1. **Who owns the catalog.** A gateway serving this profile holds the
///    catalog in memory, knows which model is loaded and runs one model
///    operation at a time; writing the file under it would bypass all three,
///    and its next save would put the entry back. So the change goes through
///    it, exactly as `models alias` does. Something on the port that cannot be
///    confirmed stops the command: nothing is removed.
/// 2. **Preview.** The record and, for a deletion, what is at its path — read
///    from the gateway or the catalog file, then checked with the same
///    [`removal::inspect`] the removal itself uses. Any refusal it predicts
///    (loaded, shared, a link, a changed or unreachable file) is reported now,
///    before anyone is asked to confirm something that would be refused.
/// 3. **Authorization** (deletion only), in [`authorize_deletion`]: the typed
///    name at a terminal, or the flags in a script — never a silent default.
/// 4. **The removal**, carrying the path that was shown as a precondition so a
///    confirmation given for one file cannot be applied to another.
/// 5. **The outcome as it happened.** A refusal and a partial outcome are
///    errors (a non-zero exit), each saying what did and did not change.
pub async fn remove_command(
    out: &mut String,
    paths: &DataPaths,
    port: u16,
    store: &mut CatalogStore,
    named: &str,
    options: &RemoveOptions,
    terminal: Terminal<'_>,
) -> Result<(), String> {
    match remove_inner(paths, port, store, named, options, terminal).await {
        Ok(report) => {
            if options.json {
                render_json(out, &report);
            } else {
                describe_removal(out, &report, store, port);
            }
            Ok(())
        }
        Err(failure) => {
            if options.json {
                render_json(
                    out,
                    &serde_json::json!({
                        "error": { "message": failure.message, "code": failure.code }
                    }),
                );
            }
            Err(failure.message)
        }
    }
}

async fn remove_inner(
    paths: &DataPaths,
    port: u16,
    store: &mut CatalogStore,
    named: &str,
    options: &RemoveOptions,
    terminal: Terminal<'_>,
) -> Result<RemoveReport, Failure> {
    let owner = match probe_local_gateway(paths, port).await {
        Ok(LocalGateway::Ours(base)) => Owner::Gateway(base),
        Ok(LocalGateway::Absent | LocalGateway::OtherProfile) => Owner::Direct,
        Err(ProbeError::Failed(message)) => {
            return Err(Failure::new("gateway_unreachable", message));
        }
        Err(ProbeError::Unconfirmed(why)) => {
            return Err(Failure::new(
                "gateway_unconfirmed",
                remove_blocked_by_gateway(port, &why),
            ));
        }
    };

    let preview = match &owner {
        Owner::Gateway(base) => preview_through_gateway(base, store, named, options).await?,
        Owner::Direct => preview_directly(store, named, options)?,
    };

    let file = if options.delete {
        let imported_confirmed = authorize_deletion(&preview, named, options, terminal)?;
        FileAction::Delete { imported_confirmed }
    } else {
        FileAction::Keep
    };

    match &owner {
        Owner::Gateway(base) => remove_through_gateway(base, &preview, file).await,
        Owner::Direct => {
            // The catalog file is on this machine, read by a process on this
            // machine: the one place no network is involved at all.
            let request = RemovalRequest {
                file,
                origin: Origin::SameMachine,
                expected_path: Some(&preview.model.path),
            };
            let done = removal::remove(store, &preview.model.id, request, None)
                .map_err(Failure::catalog)?;
            Ok(RemoveReport {
                file_deleted: done.file == RemovedFile::Deleted,
                imported: removal::is_imported(&done.model),
                removed: done.model.id,
                file: done.file,
                path: done.model.path,
                operation: operation(file),
                through: "catalog_file",
            })
        }
    }
}

const fn operation(file: FileAction) -> &'static str {
    match file {
        FileAction::Keep => "catalog_only",
        FileAction::Delete { .. } => "delete",
    }
}

/// The record from the catalog file, and what is at its path.
fn preview_directly(
    store: &CatalogStore,
    named: &str,
    options: &RemoveOptions,
) -> Result<Preview, Failure> {
    let model = store.resolve(named).cloned().ok_or_else(|| {
        Failure::catalog(CatalogError::UnknownModel {
            id: named.to_owned(),
        })
    })?;
    preview_of(store, model, options)
}

/// The checks a deletion would make, made now. `store` is used only to find
/// another record naming the same file.
fn preview_of(
    store: &CatalogStore,
    model: InstalledModel,
    options: &RemoveOptions,
) -> Result<Preview, Failure> {
    let file = if options.delete {
        match removal::inspect(store, &model).map_err(Failure::catalog)? {
            FileState::Unreachable => {
                return Err(Failure::catalog(CatalogError::ModelFileUnreachable {
                    id: model.id,
                    path: model.path,
                }));
            }
            state => Some(state),
        }
    } else {
        None
    };
    Ok(Preview {
        imported: removal::is_imported(&model),
        model,
        file,
    })
}

/// The record as the running gateway holds it, and what is at its path.
///
/// The gateway's record is the one that will be removed, so it is the one
/// shown. The file checks are made here, on the same machine, against the
/// catalog file the gateway saves; the gateway repeats them all when it acts,
/// so a check that passes here and fails there is still refused, by it.
async fn preview_through_gateway(
    base: &str,
    store: &CatalogStore,
    named: &str,
    options: &RemoveOptions,
) -> Result<Preview, Failure> {
    let url = model_url(base, named)?;
    let client = gateway_client()?;
    let response = client
        .get(url)
        .timeout(GATEWAY_PROBE_TIMEOUT * 3)
        .send()
        .await
        .map_err(|err| {
            Failure::new(
                "gateway_unreachable",
                format!("the gateway at {base} stopped answering ({err}); nothing was removed"),
            )
        })?;
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    if !status.is_success() {
        return Err(gateway_failure(status, &body, "nothing was removed"));
    }
    let model: InstalledModel = serde_json::from_value(body.clone()).map_err(|err| {
        Failure::new(
            "gateway_unreadable",
            format!(
                "the gateway at {base} described {named} in a form this command cannot read \
                 ({err}); nothing was removed"
            ),
        )
    })?;
    // Unloading is the user's own step, never a side effect of removing.
    if body["state"].as_str() == Some("loaded") {
        return Err(Failure::catalog(CatalogError::InUse { id: model.id }));
    }
    preview_of(store, model, options)
}

/// Decide whether this deletion is authorized, asking at the terminal if
/// that is how it must be decided. Returns whether an imported original has
/// been confirmed.
///
/// - `--yes` decides without asking: enough for a downloaded file; an imported
///   original also needs `--delete-imported-original`, and without it the
///   command refuses rather than falling back to asking — a script that said
///   "yes" meant the narrower thing.
/// - Otherwise, at a terminal, the user is shown the model, its file, its size
///   and that the deletion is permanent — and, for an imported model, that the
///   file is their own original — and must type the model's name. Anything
///   else, an empty line or the end of input cancels.
/// - Otherwise nobody can be asked, and nothing is deleted on a guess.
///
/// Every refusal here comes before anything has changed.
fn authorize_deletion(
    preview: &Preview,
    named: &str,
    options: &RemoveOptions,
    terminal: Terminal<'_>,
) -> Result<bool, Failure> {
    let model = &preview.model;
    if options.yes {
        if preview.imported && !options.delete_imported_original {
            return Err(Failure::new(
                "imported_file_confirmation_required",
                format!(
                    "{} was imported, so {} is your own original file, not a copy Lightweight made. \
                     --yes authorizes deleting only files Lightweight downloaded; to delete this \
                     original as well, pass --delete-imported-original together with --yes. \
                     Nothing was changed.",
                    model.id,
                    model.path.display()
                ),
            ));
        }
        return Ok(options.delete_imported_original);
    }
    if !terminal.interactive {
        return Err(Failure::new(
            "confirmation_required",
            format!(
                "deleting {} needs confirmation, and there is no terminal to ask on. Nothing was changed.\n\
                 To delete a file Lightweight downloaded without being asked, pass --delete --yes.\n\
                 An imported model's file is your own original; deleting it also needs \
                 --delete-imported-original.\n\
                 To remove only the catalog entry and keep the file, pass --keep-file instead of --delete.",
                model.path.display()
            ),
        ));
    }

    let warning = deletion_warning(preview, named);
    let _ = terminal.prompt.write_all(warning.as_bytes());
    let _ = terminal.prompt.flush();

    let mut answer = String::new();
    let confirmed = match terminal.input.read_line(&mut answer) {
        Ok(0) | Err(_) => false,
        Ok(_) => {
            let answer = answer.trim();
            answer == named || answer == model.id
        }
    };
    if !confirmed {
        let _ = terminal.prompt.write_all(b"\n");
        return Err(Failure::new(
            "cancelled",
            format!(
                "cancelled: {} was not removed and {} was not deleted",
                model.id,
                model.path.display()
            ),
        ));
    }
    Ok(preview.imported)
}

/// The warning shown before a deletion is confirmed at a terminal.
fn deletion_warning(preview: &Preview, named: &str) -> String {
    let model = &preview.model;
    let mut text = String::new();
    let _ = writeln!(
        text,
        "\nThis will PERMANENTLY DELETE a model file from disk.\n"
    );
    let _ = writeln!(text, "  model  {}", model.id);
    if let Some(alias) = &model.alias {
        let _ = writeln!(text, "  alias  {alias}");
    }
    let _ = writeln!(text, "  file   {}", model.path.display());
    let _ = writeln!(text, "  size   {}", Bytes(model.bytes));
    let _ = writeln!(
        text,
        "  from   {}",
        if preview.imported {
            "imported: your own file, never copied"
        } else {
            "downloaded by Lightweight"
        }
    );
    let _ = writeln!(text);
    if preview.file == Some(FileState::Missing) {
        let _ = writeln!(
            text,
            "The file is already missing, so nothing will be deleted from disk; the catalog \
             entry will be removed."
        );
    } else {
        let _ = writeln!(
            text,
            "The file will be deleted from disk, not moved to the trash, and cannot be \
             recovered. The catalog entry is removed as well."
        );
    }
    if preview.imported {
        let _ = writeln!(
            text,
            "\nWARNING: {} was imported. {} is YOUR ORIGINAL FILE. Lightweight never made a \
             copy of it, so deleting it here destroys the only copy Lightweight knows of.",
            model.id,
            model.path.display()
        );
        let _ = writeln!(
            text,
            "Deleting an imported original is only possible on the machine that holds it, as \
             here; Lightweight refuses it for requests from any other machine."
        );
    }
    let _ = writeln!(
        text,
        "\nTo keep the file and remove only the catalog entry, cancel and run:\n  \
         hermes models remove {named} --keep-file\n"
    );
    let _ = write!(
        text,
        "Type {named} to delete it, or anything else to cancel: "
    );
    text
}

/// `DELETE /api/v1/models/{id}` on the running gateway, as authorized.
async fn remove_through_gateway(
    base: &str,
    preview: &Preview,
    file: FileAction,
) -> Result<RemoveReport, Failure> {
    let mut url = model_url(base, &preview.model.id)?;
    let (delete_file, confirm_imported_file) = match file {
        FileAction::Keep => (false, false),
        FileAction::Delete { imported_confirmed } => (true, imported_confirmed),
    };
    url.query_pairs_mut()
        .append_pair("delete_file", &delete_file.to_string())
        .append_pair("confirm_imported_file", &confirm_imported_file.to_string())
        .append_pair("expected_path", &preview.model.path.to_string_lossy());
    let client = gateway_client()?;
    let response = client
        .delete(url)
        .timeout(GATEWAY_PROBE_TIMEOUT * 3)
        .send()
        .await
        .map_err(|err| {
            // The request went out; whether it was acted on is not known, and
            // saying "nothing changed" would be a guess.
            Failure::new(
                "gateway_unreachable",
                format!(
                    "the gateway at {base} stopped answering ({err}); whether {} was removed is \
                     not known. `hermes models list` shows the catalog as it is now",
                    preview.model.id
                ),
            )
        })?;
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    if !status.is_success() {
        return Err(gateway_failure(status, &body, "nothing was removed"));
    }

    #[derive(serde::Deserialize)]
    struct Answer {
        removed: String,
        file_deleted: bool,
        file: RemovedFile,
        path: PathBuf,
        imported: Option<bool>,
    }
    let answer: Answer = serde_json::from_value(body).map_err(|err| {
        Failure::new(
            "gateway_unreadable",
            format!(
                "the gateway at {base} answered the removal of {} in a form this command cannot \
                 read ({err}); `hermes models list` shows the catalog as it is now",
                preview.model.id
            ),
        )
    })?;
    Ok(RemoveReport {
        removed: answer.removed,
        file_deleted: answer.file_deleted,
        file: answer.file,
        path: answer.path,
        imported: answer.imported.unwrap_or(preview.imported),
        operation: operation(file),
        through: "gateway",
    })
}

/// The gateway's own refusal, which is the authority on why.
fn gateway_failure(
    status: reqwest::StatusCode,
    body: &serde_json::Value,
    outcome: &str,
) -> Failure {
    let code = body["error"]["code"].as_str().unwrap_or("gateway_refused");
    let mut message = body["error"]["message"].as_str().map_or_else(
        || format!("the gateway refused ({status}); {outcome}"),
        str::to_owned,
    );
    if code == PARTIAL {
        message.push_str(RUN_AGAIN);
    } else if code == "model_operation_in_progress" {
        message.push_str("; nothing was removed. Try again when it has finished");
    } else if code == "imported_file_local_only" {
        // This command does run on the gateway's machine, over loopback, so
        // the gateway refusing it as remote means something between them, or
        // the gateway's own configuration, made the request look relayed.
        message.push_str(
            "\nThis command did run on this machine, yet the gateway did not treat its \
             request as local. A gateway started with --no-local-trust (or \
             HERMES_NO_LOCAL_TRUST) treats every request that way: stop it and run this \
             command again, which then edits the catalog directly. Otherwise check that \
             nothing on this machine relays loopback traffic to it. Nothing was removed.",
        );
    }
    Failure::new(code, message)
}

fn model_url(base: &str, id: &str) -> Result<reqwest::Url, Failure> {
    let mut url = reqwest::Url::parse(base)
        .map_err(|err| Failure::new("gateway_unreachable", err.to_string()))?;
    url.path_segments_mut()
        .map_err(|()| Failure::new("gateway_unreachable", format!("{base} cannot carry a path")))?
        .extend(["api", "v1", "models", id]);
    Ok(url)
}

fn gateway_client() -> Result<reqwest::Client, Failure> {
    loopback_client().map_err(|err| Failure::new("gateway_unreachable", err))
}

/// The client for talking to the gateway on this machine's loopback address.
///
/// Never through a proxy. An `HTTP_PROXY` set for downloads would otherwise
/// carry these requests too: a proxy elsewhere cannot reach this machine's
/// `127.0.0.1` at all, and one on this machine (cntlm, a corporate agent)
/// relays them with headers such as `Via` or `X-Forwarded-For`, which the
/// gateway rightly reads as "relayed, not a person at this machine" — so a
/// same-machine deletion of an imported original would be refused for a
/// command that was, in fact, run on the machine.
fn loopback_client() -> Result<reqwest::Client, String> {
    lightweight_download::ensure_provider();
    reqwest::Client::builder()
        .user_agent("lightweight-cli")
        .no_proxy()
        .build()
        .map_err(|err| format!("could not build an HTTP client: {err}"))
}

fn remove_blocked_by_gateway(port: u16, why: &str) -> String {
    format!(
        "A Lightweight gateway appears to be running on 127.0.0.1:{port}, but this command \
         could not confirm which catalog it serves ({why}).\n\
         Remove the model from the panel or with DELETE /api/v1/models/<id>, or stop the \
         gateway before modifying the catalog with the CLI. Nothing was removed."
    )
}

/// The outcome in sentences, never claiming more than happened.
fn describe_removal(out: &mut String, report: &RemoveReport, store: &CatalogStore, port: u16) {
    let id = &report.removed;
    let path = report.path.display();
    match report.file {
        RemovedFile::Deleted => {
            let _ = writeln!(
                out,
                "deleted {id}: {path} was deleted from disk and {id} was removed from the catalog"
            );
        }
        RemovedFile::AlreadyMissing => {
            let _ = writeln!(
                out,
                "removed {id} from the catalog; its file was already missing from {path}, so \
                 nothing was deleted"
            );
        }
        RemovedFile::Kept => {
            let _ = writeln!(
                out,
                "removed {id} from the catalog only; the file was kept at {path}"
            );
            if !report.imported {
                let _ = writeln!(
                    out,
                    "  Lightweight downloaded that file and no longer tracks it; delete it \
                     yourself if you do not need it"
                );
            }
        }
    }
    match report.through {
        "gateway" => {
            let _ = writeln!(
                out,
                "  changed through the running gateway, which saved it and applies it now"
            );
        }
        _ => {
            let _ = writeln!(
                out,
                "  changed in {} directly: no gateway serving this profile answered on \
                 127.0.0.1:{port}. One running on another port must be restarted to see it.",
                store.path().display()
            );
        }
    }
}

fn render_json<T: serde::Serialize>(out: &mut String, value: &T) {
    // Neither shape rendered here can fail to serialize: plain strings, bools
    // and a path, which serde writes lossily rather than refusing.
    if let Ok(text) = serde_json::to_string_pretty(value) {
        out.push_str(&text);
        out.push('\n');
    }
}

fn installer(paths: &DataPaths) -> Result<Installer, String> {
    Installer::new(paths.models_dir(), paths.downloads_dir()).map_err(crate::serve::describe)
}

fn describe_added(out: &mut String, model: &InstalledModel) {
    let _ = writeln!(out, "\n{}  ({})", model.id, model.name);
    if let Some(alias) = &model.alias {
        let _ = writeln!(out, "  alias      {alias}");
    }
    let _ = writeln!(out, "  file       {}", model.path.display());
    let _ = writeln!(out, "  size       {}", Bytes(model.bytes));
    let _ = writeln!(out, "  sha256     {}", model.sha256);
    let _ = writeln!(out, "  integrity  {}", model.integrity.label());
    let _ = writeln!(
        out,
        "  model      {} {}{}",
        model.architecture,
        model.quantization.as_deref().unwrap_or(""),
        if model.supported {
            String::new()
        } else {
            "  (this engine cannot run this architecture)".to_owned()
        }
    );
    if let Some(ctx) = model.context_length {
        let _ = writeln!(out, "  context    up to {ctx} tokens");
    }
    let _ = writeln!(
        out,
        "\nWhat it costs to load here:\n  hermes estimate {} --ctx 4096",
        model.path.display()
    );
}

/// Print progress on one line, redrawing only when the whole percent changes.
///
/// The same discipline as the engine download: a 100 MB transfer arrives in
/// thousands of chunks, and a line per chunk buries everything else.
fn reporter(verb: &'static str) -> (mpsc::Sender<InstallProgress>, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel(64);
    let handle = tokio::spawn(async move {
        let mut last = u64::MAX;
        while let Some(update) = rx.recv().await {
            let (done, total) = match update {
                InstallProgress::Downloading { downloaded, total } => (downloaded, total),
                InstallProgress::Hashing { done, total } => (done, Some(total)),
                InstallProgress::Reading => {
                    print_line("  reading the model header");
                    continue;
                }
                InstallProgress::Resolving | InstallProgress::Done => continue,
            };
            if let Some(percent) = done.saturating_mul(100).checked_div(total.unwrap_or(0))
                && percent != last
            {
                last = percent;
                print_progress(verb, percent, done, total);
            }
        }
    });
    (tx, handle)
}

fn print_progress(verb: &str, percent: u64, done: u64, total: Option<u64>) {
    use std::io::Write as _;
    let of = total.map_or_else(String::new, |total| format!(" of {}", Bytes(total)));
    print!("\r  {verb} {percent:>3}%  {}{of}   ", Bytes(done));
    let _ = std::io::stdout().flush();
}

fn print_line(text: &str) {
    use std::io::Write as _;
    println!("\r{text:<50}");
    let _ = std::io::stdout().flush();
}

/// Turn the CLI's two ways of naming a model into one request.
pub fn add_request(
    id: Option<&str>,
    url: Option<&str>,
    sha256: Option<&str>,
) -> Result<AddModel, String> {
    match (id, url) {
        (Some(id), None) => Ok(AddModel::Pinned { id: id.to_owned() }),
        (None, Some(url)) => Ok(AddModel::Link {
            url: url.to_owned(),
            sha256: sha256.map(str::to_owned),
        }),
        (Some(_), Some(_)) => Err("give either a pinned id or --url, not both".to_owned()),
        (None, None) => Err(
            "name a pinned model or pass --url. `hermes models available` lists the pinned ones."
                .to_owned(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pinned_id_and_a_link_are_two_ways_of_asking_not_one() {
        assert!(matches!(
            add_request(Some("qwen3-1.7b-q4_k_m"), None, None),
            Ok(AddModel::Pinned { .. })
        ));
        assert!(matches!(
            add_request(None, Some("https://x/m.gguf"), None),
            Ok(AddModel::Link { sha256: None, .. })
        ));
        // Both, or neither, is a mistake worth naming rather than guessing at.
        assert!(add_request(Some("a"), Some("https://x/m.gguf"), None).is_err());
        assert!(add_request(None, None, None).is_err());
    }

    #[test]
    fn an_empty_catalog_says_what_to_do_next_rather_than_nothing() {
        let mut out = String::new();
        list(&mut out, &CatalogStore::in_memory());
        assert!(out.contains("hermes models available"));
        assert!(out.contains("hermes models import"));
    }

    fn catalog_with(ids: &[&str]) -> CatalogStore {
        let mut store = CatalogStore::in_memory();
        for (n, id) in ids.iter().enumerate() {
            let record: InstalledModel = serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "path": format!("/models/{id}.gguf"),
                "bytes": 1024, "sha256": format!("{n:02}"), "integrity": "imported",
                "source": {"kind": "import", "original_path": format!("/models/{id}.gguf")},
                "architecture": "llama", "supported": true, "added_at": 0
            }))
            .expect("record");
            store.insert(record).expect("insert");
        }
        store
    }

    #[test]
    fn the_listing_shows_the_alias_beside_the_id_and_a_dash_without_one() {
        let mut store = catalog_with(&["qwen3.5-9b-fable-5-v1-q8_0", "existing-model-q4_k_m"]);
        store
            .set_alias("qwen3.5-9b-fable-5-v1-q8_0", Some("Coder"))
            .expect("alias");
        let mut out = String::new();
        list(&mut out, &store);

        let header = out.lines().next().expect("a header");
        assert!(header.starts_with("ALIAS"), "{out}");
        assert!(header.contains("ID"), "{out}");
        let coder = out
            .lines()
            .find(|line| line.contains("qwen3.5-9b-fable-5-v1-q8_0"))
            .expect("the aliased row");
        assert!(coder.starts_with("Coder "), "{out}");
        let plain = out
            .lines()
            .find(|line| line.contains("existing-model-q4_k_m"))
            .expect("the unaliased row");
        assert!(plain.starts_with('—'), "{out}");
    }

    #[test]
    fn an_alias_is_set_renamed_and_cleared_by_id_or_by_alias() {
        let mut store = catalog_with(&["qwen3.5-9b-fable-5-v1-q8_0"]);
        let id = "qwen3.5-9b-fable-5-v1-q8_0";
        let mut out = String::new();

        alias(&mut out, &mut store, id, Some("Coder")).expect("set");
        assert_eq!(store.resolve("Coder").map(|m| m.id.as_str()), Some(id));

        alias(&mut out, &mut store, "coder", Some("Programming")).expect("rename by alias");
        assert!(store.resolve("Coder").is_none());
        assert!(out.contains("\"Coder\" no longer names it"), "{out}");

        alias(&mut out, &mut store, "Programming", None).expect("clear");
        assert_eq!(store.get(id).and_then(|m| m.alias.clone()), None);
        assert!(alias(&mut out, &mut store, "ghost", Some("X")).is_err());
    }

    #[test]
    fn a_taken_or_reserved_alias_is_refused_before_anything_is_added() {
        let mut store = catalog_with(&["a", "b"]);
        store.set_alias("a", Some("Coder")).expect("alias");
        assert!(check_new_alias(&store, Some("CODER")).is_err());
        assert!(check_new_alias(&store, Some("default")).is_err());
        assert!(
            check_new_alias(&store, Some("b")).is_err(),
            "another model's id"
        );
        assert_eq!(
            check_new_alias(&store, Some(" Research ")),
            Ok(Some("Research".to_owned()))
        );
        assert_eq!(check_new_alias(&store, None), Ok(None));
    }

    /// A keyboard and a screen for the removal prompt, without a terminal.
    fn terminal<'a>(
        input: &'a mut &'static [u8],
        screen: &'a mut Vec<u8>,
        interactive: bool,
    ) -> Terminal<'a> {
        Terminal {
            interactive,
            input,
            prompt: screen,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removing_by_alias_removes_the_model_and_its_name() {
        let mut store = catalog_with(&["a"]);
        store.set_alias("a", Some("Fast")).expect("alias");
        let mut out = String::new();
        let (mut input, mut screen) = (&b""[..], Vec::new());
        remove_command(
            &mut out,
            &DataPaths::rooted_at("unused"),
            0,
            &mut store,
            "Fast",
            &RemoveOptions::default(),
            terminal(&mut input, &mut screen, false),
        )
        .await
        .expect("remove");
        assert!(store.is_empty());
        assert!(store.resolve("Fast").is_none());
        assert!(out.contains("from the catalog only"), "{out}");
    }

    /// The removal tests below work on real files in a fresh directory, with
    /// port 0 standing for "no gateway", so the catalog file is changed
    /// directly. The gateway path has its own tests in `running_gateway`.
    mod removal_without_a_gateway {
        use super::super::*;
        use super::terminal;
        use lightweight_gguf::fixture::TempDir;

        const TEN_BYTES: &[u8] = b"0123456789";

        fn record(id: &str, path: &Path, downloaded: bool) -> InstalledModel {
            let source = if downloaded {
                serde_json::json!({ "kind": "link", "url": "https://example.com/m.gguf" })
            } else {
                serde_json::json!({ "kind": "import", "original_path": path })
            };
            serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "path": path, "bytes": TEN_BYTES.len(),
                "sha256": "00", "integrity": if downloaded { "recorded" } else { "imported" },
                "source": source, "architecture": "llama", "supported": true, "added_at": 0
            }))
            .expect("record")
        }

        /// A catalog file holding one model `m` whose ten-byte file sits
        /// beside an unrelated file that must never be touched.
        fn profile(tag: &str, downloaded: bool) -> (TempDir, CatalogStore, PathBuf) {
            let dir = TempDir::new(tag);
            let file = dir.write("m.gguf", TEN_BYTES);
            dir.write("notes.txt", b"not a model");
            let mut store = CatalogStore::open(dir.path().join("catalog.json")).expect("open");
            store
                .insert(record("m", &file, downloaded))
                .expect("insert");
            store.save().expect("save");
            (dir, store, file)
        }

        fn ids_on_disk(store: &CatalogStore) -> Vec<String> {
            CatalogStore::open(store.path())
                .expect("reopen")
                .models()
                .map(|model| model.id.clone())
                .collect()
        }

        const DELETE: RemoveOptions = RemoveOptions {
            delete: true,
            yes: false,
            delete_imported_original: false,
            json: false,
        };

        /// Run the command with no gateway, typing `typed` if asked.
        async fn run(
            store: &mut CatalogStore,
            options: RemoveOptions,
            interactive: bool,
            typed: &'static [u8],
        ) -> (Result<(), String>, String, String) {
            let mut out = String::new();
            let (mut input, mut screen) = (typed, Vec::new());
            let outcome = remove_command(
                &mut out,
                &DataPaths::rooted_at("unused"),
                0,
                store,
                "m",
                &options,
                terminal(&mut input, &mut screen, interactive),
            )
            .await;
            (
                outcome,
                out,
                String::from_utf8(screen).expect("the prompt is text"),
            )
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn typing_the_models_name_at_a_terminal_deletes_its_file_and_entry() {
            let (dir, mut store, file) = profile("cli-rm-typed", true);
            let (outcome, out, screen) = run(&mut store, DELETE, true, b"m\n").await;
            outcome.expect("confirmed");
            assert!(screen.contains("PERMANENTLY DELETE"), "{screen}");
            assert!(screen.contains(&file.display().to_string()), "{screen}");
            assert!(screen.contains("size"), "{screen}");
            assert!(screen.contains("Type m"), "{screen}");
            assert!(!file.exists(), "the file is still there");
            assert!(ids_on_disk(&store).is_empty());
            assert!(out.contains("was deleted from disk"), "{out}");
            assert!(out.contains("directly"), "{out}");
            assert!(
                dir.path().join("notes.txt").is_file(),
                "a neighbour was touched"
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_wrong_answer_or_the_end_of_input_cancels_and_changes_nothing() {
            let (_dir, mut store, file) = profile("cli-rm-cancel", true);
            for typed in [&b"yes\n"[..], &b"M\n"[..], &b"\n"[..], &b""[..]] {
                let (outcome, out, screen) = run(&mut store, DELETE, true, typed).await;
                let err = outcome.expect_err("cancelled");
                assert!(err.contains("cancelled"), "{err}");
                assert!(screen.contains("Type m"), "it was asked: {screen}");
                assert!(out.is_empty(), "{out}");
                assert!(file.is_file(), "the file was deleted on {typed:?}");
                assert_eq!(ids_on_disk(&store), vec!["m".to_owned()]);
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn the_warning_for_an_imported_model_says_the_file_is_your_original() {
            let (_dir, mut store, file) = profile("cli-rm-imported-typed", false);
            let (outcome, _out, screen) = run(&mut store, DELETE, true, b"m\n").await;
            outcome.expect("confirmed");
            assert!(screen.contains("YOUR ORIGINAL FILE"), "{screen}");
            assert!(screen.contains("never copied"), "{screen}");
            assert!(!file.exists());
            assert!(ids_on_disk(&store).is_empty());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn without_a_terminal_a_deletion_needs_yes_and_nothing_changes_without_it() {
            let (_dir, mut store, file) = profile("cli-rm-script", true);
            // The right answer is waiting on the input, and still not read:
            // nobody was asked, so nobody answered.
            let (outcome, _out, screen) = run(&mut store, DELETE, false, b"m\n").await;
            let err = outcome.expect_err("refused");
            assert!(err.contains("--yes"), "{err}");
            assert!(err.contains("--keep-file"), "{err}");
            assert!(err.contains("Nothing was changed"), "{err}");
            assert!(screen.is_empty(), "{screen}");
            assert!(file.is_file());
            assert_eq!(ids_on_disk(&store), vec!["m".to_owned()]);

            let yes = RemoveOptions {
                yes: true,
                ..DELETE
            };
            run(&mut store, yes, false, b"").await.0.expect("--yes");
            assert!(!file.exists());
            assert!(ids_on_disk(&store).is_empty());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn yes_never_reaches_an_imported_original_without_its_own_flag() {
            let (_dir, mut store, file) = profile("cli-rm-imported-yes", false);
            let yes = RemoveOptions {
                yes: true,
                ..DELETE
            };
            // Not even at a terminal: --yes said what it authorizes, and asking
            // instead would turn a script's refusal into a hang.
            for interactive in [false, true] {
                let (outcome, _out, screen) = run(&mut store, yes, interactive, b"m\n").await;
                let err = outcome.expect_err("refused");
                assert!(err.contains("--delete-imported-original"), "{err}");
                assert!(screen.is_empty(), "{screen}");
                assert!(file.is_file(), "the user's original was deleted");
                assert_eq!(ids_on_disk(&store), vec!["m".to_owned()]);
            }

            let both = RemoveOptions {
                delete_imported_original: true,
                ..yes
            };
            run(&mut store, both, false, b"")
                .await
                .0
                .expect("both flags");
            assert!(!file.exists());
            assert!(ids_on_disk(&store).is_empty());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_refusal_the_preview_predicts_is_reported_without_asking() {
            let (_dir, mut store, file) = profile("cli-rm-shared", true);
            store.insert(record("twin", &file, true)).expect("twin");
            store.save().expect("save");
            let (outcome, _out, screen) = run(&mut store, DELETE, true, b"m\n").await;
            let err = outcome.expect_err("refused");
            assert!(err.contains("twin"), "{err}");
            assert!(screen.is_empty(), "asked to confirm a refusal: {screen}");
            assert!(file.is_file());
            assert_eq!(ids_on_disk(&store).len(), 2);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn catalog_only_removal_says_the_file_was_kept_and_never_claims_a_deletion() {
            let (_dir, mut store, file) = profile("cli-rm-keep", true);
            let (outcome, out, screen) =
                run(&mut store, RemoveOptions::default(), false, b"").await;
            outcome.expect("catalog-only");
            assert!(
                out.contains(&format!(
                    "removed m from the catalog only; the file was kept at {}",
                    file.display()
                )),
                "{out}"
            );
            assert!(!out.contains("was deleted"), "{out}");
            assert!(screen.is_empty(), "{screen}");
            assert!(file.is_file());
            assert!(ids_on_disk(&store).is_empty());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn json_reports_the_outcome_and_a_refusal_alike() {
            let (_dir, mut store, file) = profile("cli-rm-json", true);
            let json = RemoveOptions {
                json: true,
                ..DELETE
            };
            let (outcome, out, _) = run(&mut store, json, false, b"").await;
            assert!(outcome.is_err());
            let refusal: serde_json::Value = serde_json::from_str(&out).expect("JSON");
            assert_eq!(refusal["error"]["code"], "confirmation_required");
            assert!(file.is_file());

            let json = RemoveOptions { yes: true, ..json };
            let (outcome, out, _) = run(&mut store, json, false, b"").await;
            outcome.expect("removed");
            let report: serde_json::Value = serde_json::from_str(&out).expect("JSON");
            assert_eq!(report["removed"], "m");
            assert_eq!(report["file"], "deleted");
            assert_eq!(report["file_deleted"], true);
            assert_eq!(report["imported"], false);
            assert_eq!(report["operation"], "delete");
            assert_eq!(report["through"], "catalog_file");
            assert_eq!(report["path"], file.display().to_string());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_missing_file_is_reported_as_already_missing_and_the_entry_goes() {
            let (_dir, mut store, file) = profile("cli-rm-missing", true);
            std::fs::remove_file(&file).expect("remove by hand");
            let yes = RemoveOptions {
                yes: true,
                ..DELETE
            };
            let (outcome, out, _) = run(&mut store, yes, false, b"").await;
            outcome.expect("removed");
            assert!(out.contains("already missing"), "{out}");
            assert!(ids_on_disk(&store).is_empty());
        }
    }

    mod running_gateway {
        use super::super::*;
        use std::sync::Arc;

        use lightweight_backend_mock::MockBackend;
        use lightweight_gateway::manager::{ModelManager, RuntimeDefaults};
        use lightweight_gateway::{GatewayConfig, GatewayState};
        use lightweight_gguf::fixture::{GgufBuilder, TempDir};

        /// A profile with one imported model, and the id it was given.
        async fn profile(tag: &str) -> (TempDir, DataPaths, String) {
            let dir = TempDir::new(tag);
            let paths = DataPaths::rooted_at(dir.path());
            let file = dir.write(
                "Qwen3-8B-Q4_K_M.gguf",
                &GgufBuilder::small_model("llama").build(),
            );
            let mut store = CatalogStore::open(paths.catalog_file()).expect("catalog");
            let installer =
                Installer::new(paths.models_dir(), paths.downloads_dir()).expect("installer");
            let (tx, _rx) = mpsc::channel(64);
            let id = installer
                .import(&mut store, &file, &tx)
                .await
                .expect("import")
                .id;
            (dir, paths, id)
        }

        /// A real gateway over `paths`' catalog, as `hermes serve` builds one.
        async fn serve(paths: &DataPaths) -> (u16, Arc<GatewayState>) {
            let manager = Arc::new(ModelManager::new(
                CatalogStore::open(paths.catalog_file()).expect("catalog"),
                Installer::new(paths.models_dir(), paths.downloads_dir()).expect("installer"),
                RuntimeDefaults::default(),
            ));
            let state = Arc::new(
                GatewayState::new(
                    Arc::new(MockBackend::default()),
                    lightweight_gateway::catalog::shared(None),
                    GatewayConfig {
                        paths: Some(paths.clone()),
                        ..GatewayConfig::default()
                    },
                )
                .with_manager(manager),
            );
            let app = lightweight_gateway::app(Arc::clone(&state));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let port = listener.local_addr().expect("addr").port();
            tokio::spawn(async move {
                let _ = axum::serve(listener, lightweight_gateway::service(app)).await;
            });
            (port, state)
        }

        /// A port nothing is listening on.
        async fn closed_port() -> u16 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            listener.local_addr().expect("addr").port()
        }

        fn alias_on_disk(paths: &DataPaths, id: &str) -> Option<String> {
            CatalogStore::open(paths.catalog_file())
                .expect("catalog")
                .get(id)
                .and_then(|model| model.alias.clone())
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_gateway_serving_this_profile_makes_the_change_itself() {
            let (_dir, paths, id) = profile("cli-ours").await;
            let (port, state) = serve(&paths).await;
            let mut store = CatalogStore::open(paths.catalog_file()).expect("catalog");

            let mut out = String::new();
            alias_command(&mut out, &paths, port, &mut store, &id, Some("Coder"))
                .await
                .expect("through the gateway");
            assert!(out.contains("running gateway"), "{out}");

            // The running gateway knows it now, and saved it.
            let held = state.manager().expect("manager").resolve("Coder").await;
            assert_eq!(held.map(|model| model.id), Some(id.clone()));
            assert_eq!(alias_on_disk(&paths, &id).as_deref(), Some("Coder"));

            // A refusal is the gateway's, reported as a failure, not a success.
            let err = alias_command(&mut out, &paths, port, &mut store, &id, Some("default"))
                .await
                .expect_err("reserved");
            assert!(err.contains("default"), "{err}");
            assert_eq!(alias_on_disk(&paths, &id).as_deref(), Some("Coder"));

            // Cleared through it too, by the alias it currently has.
            alias_command(&mut out, &paths, port, &mut store, "Coder", None)
                .await
                .expect("clear");
            assert_eq!(alias_on_disk(&paths, &id), None);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn with_no_gateway_the_file_is_changed_and_the_output_says_so() {
            let (_dir, paths, id) = profile("cli-absent").await;
            let mut store = CatalogStore::open(paths.catalog_file()).expect("catalog");
            let mut out = String::new();
            alias_command(
                &mut out,
                &paths,
                closed_port().await,
                &mut store,
                &id,
                Some("Coder"),
            )
            .await
            .expect("direct");
            assert!(out.contains("directly"), "{out}");
            assert_eq!(alias_on_disk(&paths, &id).as_deref(), Some("Coder"));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_gateway_for_another_profile_is_not_this_catalogs_owner() {
            let (_dir, paths, id) = profile("cli-mine").await;
            let (_other_dir, other_paths, _) = profile("cli-theirs").await;
            let (port, _state) = serve(&other_paths).await;
            let mut store = CatalogStore::open(paths.catalog_file()).expect("catalog");
            let mut out = String::new();
            alias_command(&mut out, &paths, port, &mut store, &id, Some("Coder"))
                .await
                .expect("direct");
            assert_eq!(alias_on_disk(&paths, &id).as_deref(), Some("Coder"));
            assert_eq!(alias_on_disk(&other_paths, &id), None, "theirs untouched");
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn another_kind_of_server_on_the_port_is_not_in_the_way() {
            // The default port is Ollama's too. Something that is not a
            // Lightweight gateway owns no catalog of ours.
            let (_dir, paths, id) = profile("cli-ollama").await;
            let app = axum::Router::new().route(
                "/api/version",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({ "version": "0.5" }))
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let port = listener.local_addr().expect("addr").port();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let mut store = CatalogStore::open(paths.catalog_file()).expect("catalog");
            let mut out = String::new();
            alias_command(&mut out, &paths, port, &mut store, &id, Some("Coder"))
                .await
                .expect("direct");
            assert!(out.contains("directly"), "{out}");
            assert_eq!(alias_on_disk(&paths, &id).as_deref(), Some("Coder"));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn something_that_cannot_be_confirmed_stops_the_write() {
            let (_dir, paths, id) = profile("cli-unknown").await;
            // Holds the port and refuses to say what it serves, as a gateway
            // demanding a key would.
            let app = axum::Router::new()
                .route(
                    "/api/v1/gateway",
                    axum::routing::get(|| async { axum::http::StatusCode::UNAUTHORIZED }),
                )
                .route(
                    "/version",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({ "build": "hermes-gateway-9.9.9" }))
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let port = listener.local_addr().expect("addr").port();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let mut store = CatalogStore::open(paths.catalog_file()).expect("catalog");
            let mut out = String::new();
            let err = alias_command(&mut out, &paths, port, &mut store, &id, Some("Coder"))
                .await
                .expect_err("must not write under an unknown gateway");
            assert!(err.contains("appears to be running"), "{err}");
            assert!(err.contains("stop the gateway"), "{err}");
            assert_eq!(alias_on_disk(&paths, &id), None, "nothing was written");
        }

        /// Remove `named` from `paths`' profile with the gateway on `port`, with
        /// no terminal to ask on.
        async fn remove_with(
            paths: &DataPaths,
            port: u16,
            named: &str,
            options: RemoveOptions,
        ) -> (Result<(), String>, String) {
            let mut store = CatalogStore::open(paths.catalog_file()).expect("catalog");
            let mut out = String::new();
            let (mut input, mut screen) = (&b""[..], Vec::new());
            let outcome = remove_command(
                &mut out,
                paths,
                port,
                &mut store,
                named,
                &options,
                super::terminal(&mut input, &mut screen, false),
            )
            .await;
            (outcome, out)
        }

        fn on_disk(paths: &DataPaths, id: &str) -> bool {
            CatalogStore::open(paths.catalog_file())
                .expect("catalog")
                .get(id)
                .is_some()
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_catalog_only_removal_through_the_gateway_keeps_the_file() {
            let (dir, paths, id) = profile("cli-rm-gw-keep").await;
            let file = dir.path().join("Qwen3-8B-Q4_K_M.gguf");
            let (port, state) = serve(&paths).await;

            let (outcome, out) = remove_with(&paths, port, &id, RemoveOptions::default()).await;
            outcome.expect("catalog-only");
            assert!(out.contains("from the catalog only"), "{out}");
            assert!(out.contains("running gateway"), "{out}");
            assert!(file.is_file(), "a catalog-only removal touched the file");
            let held = state.manager().expect("manager").resolve(&id).await;
            assert!(held.is_none(), "the running gateway still holds it");
            assert!(!on_disk(&paths, &id));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn an_imported_original_is_deleted_through_the_gateway_only_with_both_flags() {
            let (dir, paths, id) = profile("cli-rm-gw-imported").await;
            let file = dir.path().join("Qwen3-8B-Q4_K_M.gguf");
            let (port, state) = serve(&paths).await;
            let yes = RemoveOptions {
                delete: true,
                yes: true,
                ..RemoveOptions::default()
            };

            let (outcome, _) = remove_with(&paths, port, &id, yes).await;
            let err = outcome.expect_err("--yes alone");
            assert!(err.contains("--delete-imported-original"), "{err}");
            assert!(file.is_file(), "the user's original was deleted");
            assert!(on_disk(&paths, &id));

            let both = RemoveOptions {
                delete_imported_original: true,
                json: true,
                ..yes
            };
            let (outcome, out) = remove_with(&paths, port, &id, both).await;
            outcome.expect("both flags");
            let report: serde_json::Value = serde_json::from_str(&out).expect("JSON");
            assert_eq!(report["file"], "deleted", "{out}");
            assert_eq!(report["imported"], true, "{out}");
            assert_eq!(report["through"], "gateway", "{out}");
            assert!(!file.exists(), "the file is still there");
            let held = state.manager().expect("manager").resolve(&id).await;
            assert!(held.is_none(), "the running gateway still holds it");
            assert!(!on_disk(&paths, &id));
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_gateway_that_cannot_be_confirmed_stops_a_removal() {
            let (dir, paths, id) = profile("cli-rm-gw-unknown").await;
            let file = dir.path().join("Qwen3-8B-Q4_K_M.gguf");
            let app = axum::Router::new()
                .route(
                    "/api/v1/gateway",
                    axum::routing::get(|| async { axum::http::StatusCode::UNAUTHORIZED }),
                )
                .route(
                    "/version",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({ "build": "hermes-gateway-9.9.9" }))
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let port = listener.local_addr().expect("addr").port();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let options = RemoveOptions {
                delete: true,
                yes: true,
                delete_imported_original: true,
                json: false,
            };
            let (outcome, _) = remove_with(&paths, port, &id, options).await;
            let err = outcome.expect_err("must not write under an unknown gateway");
            assert!(err.contains("appears to be running"), "{err}");
            assert!(err.contains("Nothing was removed"), "{err}");
            assert!(file.is_file());
            assert!(on_disk(&paths, &id));
        }
    }

    #[test]
    fn the_pinned_list_offers_the_link_route_as_well() {
        // The pinned models are a shortcut, and a user who cannot find what
        // they want there must be told the other door exists.
        let mut out = String::new();
        available(&mut out, &CatalogStore::in_memory());
        assert!(out.contains("--url"));
        for model in manifest::MODELS {
            assert!(
                out.contains(model.id),
                "{} missing from the listing",
                model.id
            );
        }
    }
}
