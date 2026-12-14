//! Deleting exactly the file that was inspected.
//!
//! [`crate::removal`] checks a model's file before deleting it: a regular file,
//! the recorded size, not read-only, not shared with another record. A plain
//! `remove_file(path)` afterwards would resolve the path a second time, and a
//! directory on that path swapped for a link (or for another directory) in
//! between would send the deletion somewhere that was never checked. That is
//! the race this module closes, as far as each platform allows.
//!
//! [`identify`] records *which* file was checked — and, on Unix, which
//! directory holds it — as identities no rename or link can forge (device and
//! inode; volume serial and file index). [`delete`] deletes only if the same
//! objects are still there, and does it through them rather than through the
//! path:
//!
//! - **Linux and macOS.** The parent directory is opened once and compared
//!   with the identity taken at inspection. The entry is examined *inside that
//!   open directory* without following a link (`fstatat`, `AT_SYMLINK_NOFOLLOW`)
//!   and compared too, and then unlinked from that same directory
//!   (`unlinkat`). Swapping any directory on the path — the parent or one
//!   above it — after inspection changes nothing: the open directory is the one
//!   that was checked, or the identities disagree and nothing is deleted.
//!
//!   **Residual risk:** POSIX has no "unlink this name only if it is still this
//!   inode". Between the final `fstatat` and the `unlinkat`, a process that can
//!   write to *that same directory* could rename a different file onto the
//!   model's name, and that file would be unlinked instead. Doing so needs
//!   write access to the model's own directory — access that already lets the
//!   same process delete the model file itself — and the deletion still cannot
//!   leave that directory.
//!
//! - **Windows.** The file is opened once, without following a reparse point,
//!   its identity compared, and the deletion set on that handle. The file
//!   deleted is the file checked; no change to any path can redirect the
//!   deletion to a different file. See `lightweight_sys::file`.
//!
//!   **Residual risk:** Windows removes the *name* the handle was opened by. If
//!   a directory on the path were swapped for a junction to a place holding
//!   another hard link to the same file, that other name would be removed and
//!   the model's own name left — the same file's data, never another file's.
//!
//! - **Anything else.** A plain path-based delete after the checks; no target
//!   Lightweight ships falls here.
//!
//! Both identities come from the path as the catalog recorded it, at the time
//! of the request. A directory that was *already* swapped before the request
//! was made is indistinguishable from the user moving their files, and is
//! checked like any other file at that path.

use std::path::Path;

/// Which file was inspected, independent of the path that reached it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    #[cfg(unix)]
    file: unix::Id,
    #[cfg(unix)]
    parent: unix::Id,
    #[cfg(windows)]
    file: lightweight_sys::file::FileIdentity,
}

/// Why [`delete`] deleted nothing.
#[derive(Debug)]
pub(crate) enum Refusal {
    /// What is at the path now is not what was inspected.
    Replaced,
    /// The delete itself failed; nothing was deleted.
    Failed(String),
}

/// The identity of the regular file at `path`, or `None` if `path` does not
/// name a regular file reached without following a link at its last step.
pub(crate) fn identify(path: &Path) -> Result<Option<Identity>, std::io::Error> {
    imp::identify(path)
}

/// Delete the file at `path` only if it, and on Unix its directory, are still
/// the ones `expected` names.
pub(crate) fn delete(path: &Path, expected: Identity) -> Result<(), Refusal> {
    imp::delete(path, expected)
}

#[cfg(unix)]
use unix as imp;

#[cfg(unix)]
mod unix {
    use super::{Identity, Refusal};
    use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, Stat};
    use std::path::Path;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Id {
        device: u64,
        inode: u64,
    }

    /// `dev_t` and `ino_t` are different widths on Linux and macOS; widening
    /// both here, the same way on both sides of every comparison, keeps the
    /// identities comparable.
    #[allow(clippy::unnecessary_cast, clippy::cast_sign_loss)]
    fn id(stat: &Stat) -> Id {
        Id {
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
        }
    }

    fn is_regular(stat: &Stat) -> bool {
        FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
    }

    fn split(path: &Path) -> Option<(&Path, &std::ffi::OsStr)> {
        Some((path.parent()?, path.file_name()?))
    }

    pub(super) fn identify(path: &Path) -> Result<Option<Identity>, std::io::Error> {
        let Some((parent, _)) = split(path) else {
            return Ok(None);
        };
        let file = rustix::fs::lstat(path)?;
        if !is_regular(&file) {
            return Ok(None);
        }
        // The parent as the path resolves it now, links included: a storage
        // location reached through a link is legitimate and stays deletable.
        // What is pinned is the directory that resolution reached.
        let directory = rustix::fs::stat(parent)?;
        Ok(Some(Identity {
            file: id(&file),
            parent: id(&directory),
        }))
    }

    pub(super) fn delete(path: &Path, expected: Identity) -> Result<(), Refusal> {
        let failed =
            |err: rustix::io::Errno| Refusal::Failed(std::io::Error::from(err).to_string());
        let Some((parent, name)) = split(path) else {
            return Err(Refusal::Replaced);
        };
        let directory = rustix::fs::openat(
            CWD,
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|err| match err {
            rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR => Refusal::Replaced,
            other => failed(other),
        })?;
        if id(&rustix::fs::fstat(&directory).map_err(failed)?) != expected.parent {
            return Err(Refusal::Replaced);
        }
        let entry = match rustix::fs::statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(entry) => entry,
            Err(rustix::io::Errno::NOENT) => return Err(Refusal::Replaced),
            Err(other) => return Err(failed(other)),
        };
        if !is_regular(&entry) || id(&entry) != expected.file {
            return Err(Refusal::Replaced);
        }
        rustix::fs::unlinkat(&directory, name, AtFlags::empty()).map_err(failed)
    }
}

#[cfg(windows)]
use windows as imp;

#[cfg(windows)]
mod windows {
    use super::{Identity, Refusal};
    use lightweight_sys::file::{self, DeleteRefusal};
    use std::path::Path;

    pub(super) fn identify(path: &Path) -> Result<Option<Identity>, std::io::Error> {
        let facts = file::identify(path).map_err(|err| err.source)?;
        Ok(facts.regular.then_some(Identity {
            file: facts.identity,
        }))
    }

    pub(super) fn delete(path: &Path, expected: Identity) -> Result<(), Refusal> {
        file::delete_if_same(path, expected.file).map_err(|err| match err {
            DeleteRefusal::Replaced => Refusal::Replaced,
            DeleteRefusal::Failed(err) => Refusal::Failed(err.source.to_string()),
        })
    }
}

#[cfg(not(any(unix, windows)))]
use other as imp;

#[cfg(not(any(unix, windows)))]
mod other {
    use super::{Identity, Refusal};
    use std::path::Path;

    pub(super) fn identify(path: &Path) -> Result<Option<Identity>, std::io::Error> {
        let metadata = std::fs::symlink_metadata(path)?;
        Ok(metadata.file_type().is_file().then_some(Identity {}))
    }

    pub(super) fn delete(path: &Path, _expected: Identity) -> Result<(), Refusal> {
        std::fs::remove_file(path).map_err(|err| Refusal::Failed(err.to_string()))
    }
}
