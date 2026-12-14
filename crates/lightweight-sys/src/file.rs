//! Deleting exactly the file that was inspected, on Windows.
//!
//! A path-based delete (`DeleteFileW`, which is what `std::fs::remove_file`
//! calls) resolves the path again at the moment of deletion. If a directory on
//! that path was swapped for a junction or a different directory after the
//! file was checked, the delete would land on whatever the path now names.
//!
//! Here the file is opened once, by handle, without following a reparse point
//! at its final component. Its identity — volume serial number and file index,
//! which no rename or junction can change — is compared with the identity taken
//! when it was inspected, and the deletion is then set *on that handle*. What
//! is deleted is the file that was checked, whatever path now leads to it, or
//! nothing at all. (Strictly, the name removed is the one the handle was opened
//! by; with another hard link to the same file reached through a swapped
//! junction, that is the name that goes. Never a different file.)
//!
//! Linux and macOS do the equivalent through `rustix` (`openat` + `unlinkat`),
//! which is safe Rust, so this module is Windows-only.

use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::path::Path;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileDispositionInfo, GetFileInformationByHandle, SetFileInformationByHandle,
};

use crate::ProbeError;

/// Which file an open handle refers to, independent of any path to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub volume: u32,
    pub index: u64,
}

/// What an open handle refers to, as far as a deletion cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandleFacts {
    pub identity: FileIdentity,
    /// A directory, or a reparse point (a symbolic link or a junction) that was
    /// opened as itself rather than followed.
    pub regular: bool,
}

/// Why [`delete_if_same`] deleted nothing.
#[derive(Debug)]
pub enum DeleteRefusal {
    /// The path no longer leads to the file that was inspected, or no longer
    /// to a regular file at all.
    Replaced,
    /// A platform call failed; nothing was deleted.
    Failed(ProbeError),
}

/// Open `path` without following a reparse point at its final component.
///
/// `extra_access` is OR-ed into `FILE_READ_ATTRIBUTES`. Every share mode is
/// granted, so this never blocks another program that has the file open, and
/// `FILE_FLAG_BACKUP_SEMANTICS` lets a directory be opened, so that one is
/// reported as "not a regular file" rather than as an error.
fn open_as_itself(path: &Path, extra_access: u32) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | extra_access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

fn facts(file: &std::fs::File) -> Result<HandleFacts, ProbeError> {
    let handle: HANDLE = file.as_raw_handle();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is a live handle owned by `file`, which outlives the
    // call, and `info` is a live, correctly sized out-parameter. The call
    // writes only to `info`.
    #[allow(unsafe_code)]
    let ok = unsafe { GetFileInformationByHandle(handle, &raw mut info) };
    if ok == 0 {
        return Err(ProbeError::last("GetFileInformationByHandle"));
    }
    let not_regular = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
    Ok(HandleFacts {
        identity: FileIdentity {
            volume: info.dwVolumeSerialNumber,
            index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        },
        regular: info.dwFileAttributes & not_regular == 0,
    })
}

/// The identity of the file at `path`, opened as itself.
pub fn identify(path: &Path) -> Result<HandleFacts, ProbeError> {
    let file = open_as_itself(path, 0).map_err(|source| ProbeError {
        api: "CreateFileW",
        source,
    })?;
    facts(&file)
}

/// Delete the file at `path` only if it is still the regular file `expected`
/// names.
///
/// The check and the deletion are made on one handle, so no change to the path
/// between them can redirect the deletion: the object deleted is the object
/// checked. The deletion takes effect when the handle closes, before this
/// returns.
pub fn delete_if_same(path: &Path, expected: FileIdentity) -> Result<(), DeleteRefusal> {
    let file = match open_as_itself(path, DELETE) {
        Ok(file) => file,
        // Gone since it was inspected: whatever happened, it was not this call.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(DeleteRefusal::Replaced);
        }
        Err(source) => {
            return Err(DeleteRefusal::Failed(ProbeError {
                api: "CreateFileW",
                source,
            }));
        }
    };
    let found = facts(&file).map_err(DeleteRefusal::Failed)?;
    if !found.regular || found.identity != expected {
        return Err(DeleteRefusal::Replaced);
    }

    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    let size = u32::try_from(std::mem::size_of::<FILE_DISPOSITION_INFO>()).unwrap_or(u32::MAX);
    // SAFETY: the handle is live and owned by `file`, opened with `DELETE`
    // access; `disposition` is a live `FILE_DISPOSITION_INFO` and `size` is its
    // exact size. The call only reads from the buffer.
    #[allow(unsafe_code)]
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size,
        )
    };
    if ok == 0 {
        return Err(DeleteRefusal::Failed(ProbeError::last(
            "SetFileInformationByHandle",
        )));
    }
    // Closing the handle is what removes the name.
    drop(file);
    Ok(())
}
