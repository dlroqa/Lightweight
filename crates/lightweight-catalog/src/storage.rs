//! Where a download is written: the default directory, or one an operator chose.
//!
//! A chosen directory is an administrative setting on the machine running the
//! gateway — a dedicated disk, a mounted volume, server storage — and it is
//! treated more strictly than the default, because it is somebody else's
//! filesystem in a way the default is not:
//!
//! * **It must already exist.** The default directory is ours and is created on
//!   demand. A chosen one is never created: a drive that is not mounted leaves
//!   an empty mount point behind, and creating the directory there would fill
//!   the system disk with exactly the downloads the operator moved off it.
//! * **Nothing falls back.** A chosen directory that is missing, unwritable or
//!   full is an error that names it. A download is never quietly redirected to
//!   the default, because that is the disk the operator was avoiding.
//! * **Partial files live beside the finished ones**, in a private
//!   [`STAGING_DIR_NAME`] directory inside the chosen one, so a cancelled
//!   transfer resumes from the same disk, a finished one is renamed into place
//!   without crossing filesystems, and nothing partial is ever visible under a
//!   model's own name.
//! * **Nothing is overwritten that is not ours.** See
//!   [`crate::install::Installer::fetch_into`].
//!
//! Choosing a directory does not secure it. Ownership and permissions are the
//! operating system's, and are respected rather than changed: a directory the
//! gateway's account cannot write to is refused with that reason, and nothing
//! here ever `chmod`s or `chown`s the operator's directory.

use std::path::{Component, Path, PathBuf};

use lightweight_core::units::Bytes;
use serde::Serialize;

/// The private directory, inside a chosen location, that partial downloads are
/// written to. Hidden, so a file manager or a model scan does not show it, and
/// owner-only where the platform allows.
pub const STAGING_DIR_NAME: &str = ".lightweight-partial";

/// Where one download will be written.
///
/// Decided once, when a job starts, and carried by that job to the end: an
/// operator changing the setting mid-download changes where the *next* job
/// goes, never where a running one lands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    /// Finished, verified files.
    pub models_dir: PathBuf,
    /// The transfer, before it has passed verification.
    pub staging_dir: PathBuf,
    /// An operator-chosen directory, checked strictly; `false` for the
    /// built-in default, which keeps its original behaviour exactly.
    pub custom: bool,
}

/// Why a directory cannot be used for model storage.
///
/// Every message names the directory as it was given — the operator's own
/// input — and the reason in plain words. None carries anything the caller
/// did not already know, so it is safe to show to whoever was allowed to ask.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, thiserror::Error)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum StorageProblem {
    #[error(
        "{given:?} is not an absolute path; enter the full path as the gateway's machine sees it"
    )]
    NotAbsolute { given: String },

    #[error("{given:?} cannot be used as a directory path: {reason}")]
    Invalid { given: String, reason: String },

    #[error(
        "{} does not exist on the gateway's machine; create it (and mount the drive, if it is one) first — Lightweight never creates it, so an unmounted drive cannot silently fill the system disk",
        path.display()
    )]
    NotFound { path: PathBuf },

    #[error("{} is not a directory", path.display())]
    NotADirectory { path: PathBuf },

    #[error(
        "the gateway cannot write to {}: {reason}. Give the account the gateway runs as write access to it",
        path.display()
    )]
    NotWritable { path: PathBuf, reason: String },

    #[error(
        "{} has {} free, and this download needs {} more",
        path.display(),
        Bytes(*available),
        Bytes(*needed)
    )]
    InsufficientSpace {
        path: PathBuf,
        available: u64,
        needed: u64,
    },

    /// The disk filled while the transfer was running, so its size was not
    /// known in advance or something else used the space meanwhile.
    #[error(
        "the disk holding {} filled up during the download. The partial file was kept, so the download resumes once space is freed",
        path.display()
    )]
    DiskFull { path: PathBuf },

    #[error("{} cannot hold models: {reason}", path.display())]
    Reserved { path: PathBuf, reason: String },
}

impl StorageProblem {
    /// What became of the download, for the sentence that reports it. Every
    /// problem but a disk that filled mid-transfer is found before a byte is
    /// written; that one has written bytes, and keeps them for a resume.
    pub const fn outcome(&self) -> &'static str {
        match self {
            Self::DiskFull { .. } => "so the download stopped",
            _ => "so nothing was downloaded",
        }
    }

    /// A stable code a client can branch on.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NotAbsolute { .. } => "storage_path_not_absolute",
            Self::Invalid { .. } => "storage_path_invalid",
            Self::NotFound { .. } => "storage_path_not_found",
            Self::NotADirectory { .. } => "storage_path_not_directory",
            Self::NotWritable { .. } => "storage_path_not_writable",
            Self::InsufficientSpace { .. } => "storage_insufficient_space",
            Self::DiskFull { .. } => "storage_disk_full",
            Self::Reserved { .. } => "storage_path_reserved",
        }
    }
}

/// Check what an operator typed, without touching the disk.
///
/// The rules are about meaning, not spelling:
///
/// * absolute, by this platform's definition — `C:\models` or a UNC path on
///   Windows, `/srv/models` elsewhere — so the setting cannot depend on the
///   gateway's working directory;
/// * no `..` component. The path is *refused*, not resolved, because
///   `/srv/models/../../etc` resolving to somewhere else is precisely the
///   surprise a setting like this must not contain;
/// * no NUL and no control characters, which no filesystem path needs.
///
/// Trailing separators and `.` components are normalised away. Symbolic links
/// are allowed: pointing `/srv/models` at a mounted volume is a normal
/// administrative arrangement, and it is kept as written rather than resolved.
pub fn parse_choice(given: &str) -> Result<PathBuf, StorageProblem> {
    let trimmed = given.trim();
    if trimmed.is_empty() {
        return Err(StorageProblem::Invalid {
            given: given.to_owned(),
            reason: "the path is empty".to_owned(),
        });
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageProblem::Invalid {
            given: trimmed.escape_debug().to_string(),
            reason: "it contains a control character".to_owned(),
        });
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(StorageProblem::NotAbsolute {
            given: trimmed.to_owned(),
        });
    }
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err(StorageProblem::Invalid {
                    given: trimmed.to_owned(),
                    reason: "it contains `..`; enter the directory itself".to_owned(),
                });
            }
            Component::CurDir => {}
            other => normal.push(other.as_os_str()),
        }
    }
    Ok(normal)
}

/// Directories a chosen location must not be, or be inside.
///
/// The configuration directory holds the key store; the cache's downloads
/// directory is where the *default* location stages its transfers, and sharing
/// it would let two locations fight over one partial file. Being the data root
/// itself is refused too, because the catalog file lives there.
pub fn ensure_not_reserved(
    chosen: &Path,
    config_dir: &Path,
    data_dir: &Path,
    default_staging: &Path,
) -> Result<(), StorageProblem> {
    let resolved = chosen
        .canonicalize()
        .unwrap_or_else(|_| chosen.to_path_buf());
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let config = real(config_dir);
    let staging = real(default_staging);
    if resolved.starts_with(&config) || chosen.starts_with(config_dir) {
        return Err(StorageProblem::Reserved {
            path: chosen.to_path_buf(),
            reason: "it is inside Lightweight's configuration directory, which holds credentials"
                .to_owned(),
        });
    }
    if resolved.starts_with(&staging) || chosen.starts_with(default_staging) {
        return Err(StorageProblem::Reserved {
            path: chosen.to_path_buf(),
            reason: "it is inside the default location's partial-download directory".to_owned(),
        });
    }
    if resolved == real(data_dir) || chosen == data_dir {
        return Err(StorageProblem::Reserved {
            path: chosen.to_path_buf(),
            reason: "it is Lightweight's data directory itself, where the catalog file lives; \
                     choose a directory of its own"
                .to_owned(),
        });
    }
    Ok(())
}

/// What a quick, read-only look at a directory found. For reporting: no file
/// is written, so a status page can ask as often as it likes.
pub fn inspect(dir: &Path) -> Result<(), StorageProblem> {
    match std::fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(StorageProblem::NotADirectory {
            path: dir.to_path_buf(),
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(StorageProblem::NotFound {
            path: dir.to_path_buf(),
        }),
        Err(err) => Err(StorageProblem::NotWritable {
            path: dir.to_path_buf(),
            reason: describe_io(&err),
        }),
    }
}

/// Make a chosen directory ready to receive a download, or say why it cannot.
///
/// Checks, in order: it exists and is a directory (following a symlink, which
/// is allowed), the gateway can create and remove a file in it, its private
/// staging directory exists or can be made and is a real directory rather than
/// a link to somewhere else, and at least `minimum_free` bytes are available
/// (zero skips that check). Writes one short-lived probe file and, the first
/// time, the staging directory; nothing else.
pub fn prepare(dir: &Path, minimum_free: u64) -> Result<Destination, StorageProblem> {
    inspect(dir)?;
    probe_writable(dir)?;
    let staging = dir.join(STAGING_DIR_NAME);
    ensure_staging(&staging)?;
    if minimum_free > 0 {
        ensure_space(dir, minimum_free)?;
    }
    Ok(Destination {
        models_dir: dir.to_path_buf(),
        staging_dir: staging,
        custom: true,
    })
}

/// Refuse when fewer than `needed` bytes are available under `dir`.
///
/// A filesystem whose free space cannot be read is not refused: the transfer's
/// own out-of-space handling still applies, and refusing every download on a
/// filesystem that does not report space would be a failure of the probe
/// presented as a failure of the disk.
pub fn ensure_space(dir: &Path, needed: u64) -> Result<(), StorageProblem> {
    if let Some(available) = available_bytes(dir)
        && available < needed
    {
        return Err(StorageProblem::InsufficientSpace {
            path: dir.to_path_buf(),
            available,
            needed,
        });
    }
    Ok(())
}

/// The bytes an unprivileged process can write under `dir`, when knowable.
pub fn available_bytes(dir: &Path) -> Option<u64> {
    lightweight_system_info::space_for(dir)
        .ok()
        .map(|space| space.available.get())
}

/// Whether two existing paths are on one filesystem; `None` when it cannot be
/// told (a path is missing, or the platform gives no device id here).
#[cfg(unix)]
pub fn same_filesystem(left: &Path, right: &Path) -> Option<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let left = std::fs::metadata(left).ok()?;
    let right = std::fs::metadata(right).ok()?;
    Some(left.dev() == right.dev())
}

/// Whether two existing paths are on one filesystem; never knowable here.
#[cfg(not(unix))]
pub fn same_filesystem(_left: &Path, _right: &Path) -> Option<bool> {
    None
}

fn probe_writable(dir: &Path) -> Result<(), StorageProblem> {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or_default();
    let probe = dir.join(format!(
        ".lightweight-write-check-{}-{unique}",
        std::process::id()
    ));
    // `create_new`, so the probe can never open — let alone truncate — a file
    // that was already there, and does not follow a link planted at its name.
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe);
    match created {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(err) => Err(StorageProblem::NotWritable {
            path: dir.to_path_buf(),
            reason: describe_io(&err),
        }),
    }
}

fn ensure_staging(staging: &Path) -> Result<(), StorageProblem> {
    match std::fs::symlink_metadata(staging) {
        Ok(meta) if meta.file_type().is_symlink() => Err(StorageProblem::Reserved {
            path: staging.to_path_buf(),
            reason: "it is a symbolic link; partial downloads are only written to a real \
                     directory Lightweight created, so remove the link"
                .to_owned(),
        }),
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(StorageProblem::Reserved {
            path: staging.to_path_buf(),
            reason: "a file with this name is in the way; Lightweight uses it as a directory \
                     for partial downloads"
                .to_owned(),
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => create_private_dir(staging)
            .map_err(|err| StorageProblem::NotWritable {
                path: staging.to_path_buf(),
                reason: describe_io(&err),
            }),
        Err(err) => Err(StorageProblem::NotWritable {
            path: staging.to_path_buf(),
            reason: describe_io(&err),
        }),
    }
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir(path)
}

/// An I/O error in words, without the path (the caller names it once).
fn describe_io(err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::PermissionDenied => "permission denied".to_owned(),
        std::io::ErrorKind::ReadOnlyFilesystem => "the filesystem is read-only".to_owned(),
        std::io::ErrorKind::StorageFull => "the disk is full".to_owned(),
        std::io::ErrorKind::NotFound => "it does not exist".to_owned(),
        _ => err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "hermes-storage-{tag}-{}-{sequence}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_relative_path_is_refused_not_resolved_against_the_working_directory() {
        for relative in ["models", "./models", "~/models", "data/../models"] {
            assert_eq!(
                parse_choice(relative).expect_err(relative).code(),
                "storage_path_not_absolute",
                "{relative}"
            );
        }
    }

    #[test]
    fn traversal_and_control_characters_are_refused() {
        let root = std::env::temp_dir();
        let climbing = root.join("models").join("..").join("..").join("etc");
        let err = parse_choice(climbing.to_str().expect("utf-8")).expect_err("..");
        assert_eq!(err.code(), "storage_path_invalid");

        let nul = format!("{}\0x", root.display());
        assert_eq!(
            parse_choice(&nul).expect_err("nul").code(),
            "storage_path_invalid"
        );
        assert_eq!(
            parse_choice("   ").expect_err("empty").code(),
            "storage_path_invalid"
        );
    }

    #[test]
    fn an_absolute_path_is_normalised_but_otherwise_kept_as_written() {
        let root = std::env::temp_dir();
        let written = format!(
            "{}{}models{}.{}",
            root.display(),
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR
        );
        assert_eq!(
            parse_choice(&written).expect("absolute"),
            root.join("models")
        );
    }

    #[test]
    fn a_missing_directory_is_reported_and_never_created() {
        let temp = TempDir::new("missing");
        let absent = temp.0.join("not-mounted");
        let err = prepare(&absent, 0).expect_err("missing");
        assert_eq!(err.code(), "storage_path_not_found");
        assert!(!absent.exists(), "a chosen directory must never be created");
    }

    #[test]
    fn a_file_is_not_a_directory() {
        let temp = TempDir::new("file");
        let file = temp.0.join("a-file");
        std::fs::write(&file, b"x").expect("write");
        assert_eq!(
            prepare(&file, 0).expect_err("file").code(),
            "storage_path_not_directory"
        );
    }

    #[test]
    fn a_usable_directory_gets_a_private_staging_directory_and_nothing_else() {
        let temp = TempDir::new("usable");
        let destination = prepare(&temp.0, 0).expect("usable");
        assert_eq!(destination.models_dir, temp.0);
        assert_eq!(destination.staging_dir, temp.0.join(STAGING_DIR_NAME));
        assert!(destination.custom);
        assert!(destination.staging_dir.is_dir());
        let entries: Vec<_> = std::fs::read_dir(&temp.0)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from(STAGING_DIR_NAME)],
            "the probe file was left behind"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&destination.staging_dir)
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "staging is owner-only: {mode:o}");
        }
        // Idempotent: a second job finds the directory already there.
        assert_eq!(prepare(&temp.0, 0).expect("again"), destination);
    }

    #[cfg(unix)]
    #[test]
    fn a_staging_directory_that_is_a_link_elsewhere_is_refused() {
        let temp = TempDir::new("staging-link");
        let elsewhere = temp.0.join("elsewhere");
        let chosen = temp.0.join("chosen");
        std::fs::create_dir_all(&elsewhere).expect("dir");
        std::fs::create_dir_all(&chosen).expect("dir");
        std::os::unix::fs::symlink(&elsewhere, chosen.join(STAGING_DIR_NAME)).expect("link");
        assert_eq!(
            prepare(&chosen, 0).expect_err("link").code(),
            "storage_path_reserved"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_chosen_directory_that_is_itself_a_link_is_allowed() {
        // `/srv/models -> /mnt/disk/models` is an ordinary arrangement.
        let temp = TempDir::new("chosen-link");
        let real = temp.0.join("real");
        std::fs::create_dir_all(&real).expect("dir");
        let link = temp.0.join("link");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        let destination = prepare(&link, 0).expect("a linked directory is usable");
        assert_eq!(
            destination.models_dir, link,
            "kept as written, not resolved"
        );
        assert!(real.join(STAGING_DIR_NAME).is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn an_unwritable_directory_is_refused_with_the_reason() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new("readonly");
        let locked = temp.0.join("locked");
        std::fs::create_dir_all(&locked).expect("dir");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        // Root ignores mode bits, so there is nothing to observe as root.
        let writable_anyway = std::fs::write(locked.join("x"), b"x").is_ok();
        if !writable_anyway {
            let err = prepare(&locked, 0).expect_err("read-only");
            assert_eq!(err.code(), "storage_path_not_writable");
            assert!(err.to_string().contains("permission denied"), "{err}");
            assert!(!locked.join(STAGING_DIR_NAME).exists());
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).ok();
    }

    #[test]
    fn a_minimum_that_cannot_be_met_is_refused() {
        let temp = TempDir::new("space");
        let err = prepare(&temp.0, u64::MAX).expect_err("no disk is that big");
        assert_eq!(err.code(), "storage_insufficient_space");
    }

    #[test]
    fn lightweights_own_directories_are_not_model_storage() {
        let temp = TempDir::new("reserved");
        let config = temp.0.join("config");
        let data = temp.0.join("data");
        let staging = temp.0.join("cache").join("downloads");
        for dir in [&config, &data, &staging] {
            std::fs::create_dir_all(dir).expect("dir");
        }
        for chosen in [
            config.clone(),
            config.join("models"),
            data.clone(),
            staging.clone(),
        ] {
            assert_eq!(
                ensure_not_reserved(&chosen, &config, &data, &staging)
                    .expect_err("reserved")
                    .code(),
                "storage_path_reserved",
                "{}",
                chosen.display()
            );
        }
        // A directory of its own under the data root, like the default, is fine.
        ensure_not_reserved(&data.join("models-2"), &config, &data, &staging).expect("allowed");
        ensure_not_reserved(&temp.0.join("mnt"), &config, &data, &staging).expect("allowed");
    }
}
