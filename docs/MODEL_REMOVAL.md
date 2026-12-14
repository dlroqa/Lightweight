# Removing a model

Lightweight has two ways to take a model out of your list. They are kept apart
on purpose, and only one of them ever touches a file on disk.

| | **Delete model** | **Remove from list** |
|---|---|---|
| Catalog entry | removed | removed |
| Model file | **permanently deleted from disk** | left exactly where it is |
| Panel | row menu → *Delete model…* (drawn in red) | row menu → *Remove from list…* |
| HTTP | `DELETE /api/v1/models/{id}?delete_file=true` | `DELETE /api/v1/models/{id}` |
| Report | `"operation": "delete"` | `"operation": "catalog_only"`, `"file": "kept"` |

A list-only removal is never described or reported as a deletion.

## Delete model

The dialog names the model (*Delete “X”?*), shows the file's path on its own
line, and says the file will be permanently deleted from disk. Cancel has focus
first.

- **Downloaded models** (from a pinned catalog entry or a link): the file is
  Lightweight's own copy. The button reads *Delete model and file*.
- **Imported models**: an import never copies the file, so the catalog points
  at **your own original**. The dialog leads with a separate warning saying so —
  Lightweight did not make a copy, and the file you imported is the one that
  will be deleted from disk. The button reads *Delete model and original file*,
  and only this dialog sends the Gateway's separate `confirm_imported_file`.
- **File not found** at the recorded location: the dialog says no file was
  found, so only the list entry is removed. The panel sends a list-only removal;
  nothing on disk is touched.

The dialog stays disabled, and says why, while the model is loaded (unload it
in Model settings first; nothing is unloaded for you) or while a download,
import or load is running (wait or cancel it; nothing is cancelled for you).

## Remove from list

The dialog (*Remove “X” from the list?*) says the file stays at the path shown
and nothing is deleted from disk. The button reads *Remove from list*. You can
import the file again later.

## HTTP API

`DELETE /api/v1/models/{id}` — `id` is a catalog id or an alias. It is looked
up in the catalog and nothing else: it is never joined to a directory, so
`..%2F..%2Fetc%2Fpasswd` is simply an unknown model. Requires an
administrative key (or a same-machine control request), like every `/api/v1`
control.

Query parameters (all optional):

| Parameter | Default | Meaning |
|---|---|---|
| `delete_file` | `false` | Delete the file as well as the entry. `false` is a list-only removal. |
| `confirm_imported_file` | `false` | The user confirmed deleting an *imported* original. Required, alongside `delete_file=true`, to delete an imported model's file. Ignored for downloaded models and for list-only removals. |
| `expected_path` | — | The path the client showed the user. A **precondition only**: the request is refused unless the catalog still records exactly this path. It is never used to find or open a file. |

No parameter can name the file to delete. The only path ever deleted is the
one the catalog record names.

`confirm_imported_file` is a separate flag so that an older client, whose
`delete_file=true` only ever meant "the file you downloaded", cannot delete an
imported original by accident.

### Success: `200`

```json
{
  "removed": "qwen3-4b-q4_k_m",
  "file_deleted": true,
  "file": "deleted",
  "path": "/models/qwen3-4b-q4_k_m.gguf",
  "imported": false,
  "operation": "delete"
}
```

| Field | Meaning |
|---|---|
| `removed` | The catalog id that was removed (also when an alias was named). |
| `file` | `deleted` — deleted from disk by this request. `kept` — left in place (a list-only removal). `already_missing` — a deletion was asked for, but no file was at the path (its directory was), so nothing was deleted. |
| `file_deleted` | `true` exactly when `file` is `deleted`. Kept for older clients. |
| `path` | The path the record named. |
| `imported` | Whether the file was the user's own imported original. |
| `operation` | `delete` or `catalog_only`: which removal was asked for. |

### Errors

Every error has the usual envelope (`error.code`, `error.message`,
`error.remedies`). The last column is the guarantee a client may rely on.

| Code | Status | When | Changed anything? |
|---|---|---|---|
| `unknown_model` | 404 | No model by that id or alias. | No |
| `model_in_use` | 400 | The model is the one loaded. Unload it first. | No |
| `model_operation_in_progress` | 429 | A download, import or load is running. Refused, never queued; the running operation is not cancelled. | No |
| `imported_file_confirmation_required` | 400 | `delete_file=true` on an imported model without `confirm_imported_file=true`. | No |
| `model_path_changed` | 400 | `expected_path` is not the path the record names now. | No |
| `model_file_not_regular` | 400 | Something other than a regular file is at the path: a symbolic link, a directory, a device. A link is never followed and never removed. | No |
| `model_file_changed` | 400 | The file's size is not the size recorded: whatever is there is not the file the user saw. | No |
| `model_file_shared` | 400 | Another catalog entry names the same file (by path, or once both are resolved). | No |
| `model_file_unreachable` | 400 | Neither the file nor its directory is there — most likely a drive that is not connected — so "already deleted" would be a guess. | No |
| `model_file_not_deleted` | 500 | The file is marked read-only (refused before anything changes, on every platform), or the operating system refused the delete: permissions, read-only media, a file held open (Windows). | No |
| `io_error` | 500 | The catalog could not be saved, on a removal that deleted nothing (list-only, or the file already missing). The entry is kept. | No |
| `model_file_deleted_catalog_not_saved` | 500 | **Partial.** The file was deleted, then the catalog could not be saved. The entry is kept, now shown as missing. Removing it again finishes the job. | **Yes — the file is gone** |
| `missing_api_key` / `invalid_api_key` / `insufficient_scope` | 401 / 403 | No key, a wrong key, or a non-administrative key. | No |

The panel prefixes *Nothing was removed.* only to refusals in the "No" rows.
For `model_file_deleted_catalog_not_saved` it says that the file was deleted
but the entry remains and to remove it again; for a request that got no answer
(network failure) it claims nothing either way, re-reads the list, and says
what it finds.

## Order, and what cannot be atomic

The rules live in one place, `crates/lightweight-catalog/src/removal.rs`,
shared by the Gateway and `hermes models remove`.

Deleting a file and saving the catalog are two separate durable changes, and
no filesystem offers a transaction spanning both. The order is chosen so the
one invariant that matters holds at every instant, including a crash between
the two: **while the file exists, its record exists.**

1. Every check above runs first, before anything changes.
2. The file is deleted — with a plain single-file delete, never anything
   recursive, and never the directory.
3. Only then is the record removed and the catalog saved (atomically: a
   temporary file, then a rename).

So:

- **The delete fails**: nothing has changed (`model_file_not_deleted`).
- **The delete succeeds and the save fails**: the record outlives its file. It
  is kept, shown as missing, and removing it again finishes the job
  (`model_file_deleted_catalog_not_saved`) — reported as exactly that, never as
  success and never as "nothing changed".
- **The process stops between the two** (crash, power loss, kill): the same
  state as a failed save. On the next start the model is listed as missing;
  *Delete model* then removes only the entry.

The opposite order — save, then delete — is what this replaced: a crash or a
failed delete after the save could leave a file on disk that no record names,
which no retry could find again.

The checks and the delete are not one atomic step either. Between the check
that the path is a regular file and the delete, another program could put a
link there; the delete then removes the link itself, never what it points at.
A program that replaced one of the *directories* on the path with a link in
that same instant could redirect the delete to a file of the same name
elsewhere; closing that gap fully needs directory-handle deletes, which not
every supported platform offers. Both need another program racing the
removal at the exact moment, inside a folder it can already write to.
The Gateway holds its single model-operation lock for the whole removal, so no
download, import or load of Lightweight's own can interleave.

## Windows notes

- A file another program has open (an editor, an antivirus scan, another
  inference engine) usually cannot be deleted: Windows reports a sharing
  violation. The removal fails with `model_file_not_deleted` and nothing
  changes; close the other program and try again.
- A file marked **read-only** is never deleted, and Lightweight never clears
  the attribute — that would be undoing a protection the user chose. The
  delete call alone would not honour it (Rust's standard library has deleted
  read-only files on Windows since 1.86, and on Unix a file's own mode never
  stops an unlink), so the removal checks for it first and fails with
  `model_file_not_deleted` before anything changes. This is the same on every
  platform. Clear the attribute yourself if you do mean to delete the file.
- Symbolic links and junctions at a model's path are refused
  (`model_file_not_regular`), as on other platforms.
