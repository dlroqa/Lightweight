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
| Who may | downloaded file: any administrative caller, from anywhere; **imported original: only on the machine running the Gateway** | any administrative caller, from anywhere |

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
  The dialog also says that an imported original can only be deleted on the
  computer running the Gateway (see [below](#imported-originals-only-on-this-machine)).
  The desktop app always runs there. A browser on another computer is told so
  before confirming, the button stays disabled, and the dialog points at
  *Remove from list…*, which works from anywhere.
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
imported original by accident. It is necessary but not sufficient: the request
must also come from this machine.

### Imported originals: only on this machine

An imported model's file is the user's own original, and may be the only
copy. Deleting it is refused — `403`, `imported_file_local_only`, nothing
changed — for any request that does not come from the machine running the
Gateway, **whatever key it carries**, administrative and static `--api-key`
included. A key proves who is asking, not where they are; destroying the
user's own file needs someone at that machine. The refusal is checked before
the confirmation, so a remote caller is told the one thing that would work
rather than asked for a confirmation that cannot help, and the message says
what can be done instead: remove the model from the list (which keeps the
file), from anywhere; or delete it on the Gateway's machine with the desktop
app or `hermes models remove <id> --delete` (add `--yes
--delete-imported-original` where there is no terminal to confirm at).

A file Lightweight downloaded is not affected: an administrative key deletes
it from anywhere, because it can be downloaded again.

"This machine" is decided by the same check as creating keys, changing the bind
addresses and moving model storage, so there is one answer to the question:

| Request | This machine? |
|---|---|
| desktop app; a browser at `127.0.0.1` / `localhost` on the Gateway's machine; `hermes models remove` (which always talks to the Gateway over loopback, or to the catalog file directly when no Gateway runs) | yes |
| another computer, directly | no |
| relayed by a tunnel to a Gateway started with `--behind-proxy` (the request carries `CF-Connecting-IP`) | no |
| forged `CF-Connecting-IP`, `X-Forwarded-For` or local-control headers from another computer | no — not read from a non-loopback peer |
| a browser on the Gateway's machine using its **LAN address** (e.g. `http://192.0.2.5:…`) | no — the connection is not loopback; use `127.0.0.1` |
| a loopback request that carries a header a proxy adds (`CF-Connecting-IP`, `X-Forwarded-For`, `Forwarded`, `X-Real-IP`, `Via`, …), with or without `--behind-proxy` | no — it was relayed, so it is not proof of someone at this machine |
| a loopback request addressed to a dotted name other than `localhost` / `*.localhost` (what a DNS-rebinding web page produces; IP literals and single-label names such as `mybox` are fine) | no — see [REMOTE_ACCESS.md](REMOTE_ACCESS.md) |
| an SSH port-forward, a VPN or WARP connector, `socat`, or a TCP-mode tunnel that connects to the Gateway's **loopback** port and adds no headers | yes — such a connection is indistinguishable from a program on this machine. Only point one at the loopback port if everyone who can use it may act as a user of this machine; otherwise start the Gateway with `--no-local-trust` (nothing is then this machine), or point the forwarder at a non-loopback address of the machine, where it counts as remote. See [REMOTE_ACCESS.md](REMOTE_ACCESS.md) |

So an administrative key used from another computer, through this machine's LAN
address, or through any tunnel or reverse proxy, can still *remove an imported
model from the list*, and can still delete a *downloaded* model's file, but
cannot delete an imported original.

#### Headless servers

On a server with no desktop, the same-machine requirement means signing in to
the server — usually over SSH — and running the CLI there:

```sh
ssh admin@server
hermes models remove <id> --delete                                   # asks you to type the name
hermes models remove <id> --delete --yes --delete-imported-original  # scripts, no terminal
```

`hermes models remove` talks to the Gateway serving that profile over
`127.0.0.1`, so the Gateway sees a same-machine request; with no Gateway
running it edits the catalog file directly. Removing from the list
(`hermes models remove <id>`, or the panel from anywhere) never needs this.

#### Follow-up proposal: remote deletion of imported originals (not implemented)

The restriction above is deliberate and stays in this release. If operators
need to delete imported originals remotely, two designs would do it without
widening what an existing key can do. **Neither is implemented.**

1. **A separate, explicit, off-by-default capability.** A third key property
   (`delete_imported_originals: true`), settable only from the machine running
   the Gateway (like every key change), never implied by `admin`, never set on
   legacy or migrated keys, and shown on the key's row. Every existing key —
   static, legacy, admin — keeps today's refusal.
2. **A one-time confirmation issued on the machine.** `hermes models
   authorize-delete <id>` (run on the machine) prints a short-lived, single-use
   token bound to the model id, its path and its file identity; a remote
   administrative request must present it. Someone at the machine still
   approves each deletion, but need not perform it there.

Both need their own threat model, tests across every origin in the table above,
and a migration story; they belong in a separate pull request.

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
| `imported_file_local_only` | 403 | `delete_file=true` on an imported model from anywhere but this machine (see above), with or without `confirm_imported_file`. | No |
| `imported_file_confirmation_required` | 400 | `delete_file=true` on an imported model, from this machine, without `confirm_imported_file=true`. | No |
| `model_path_changed` | 400 | `expected_path` is not the path the record names now. | No |
| `model_file_not_regular` | 400 | Something other than a regular file is at the path: a symbolic link, a directory, a device. A link is never followed and never removed. | No |
| `model_file_changed` | 400 | The file's size is not the size recorded: whatever is there is not the file the user saw. | No |
| `model_file_replaced` | 400 | Between the checks and the delete, the file — or a folder on its path — was replaced, removed or swapped for a link, so what is there is no longer what was checked (see [below](#the-race-between-checking-and-deleting)). | No |
| `model_file_shared` | 400 | Another catalog entry names the same file (by path, or once both are resolved). | No |
| `model_file_unreachable` | 400 | Neither the file nor its directory is there — most likely a drive or network share that is not connected — so "already deleted" would be a guess. Reconnect and retry, or remove from list. | No |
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
2. The file is deleted — a single-file delete, never anything recursive, and
   never the directory — through the identities taken during the checks (see
   below), not by looking the path up again.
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

Neither step is ever reported as done when it was not, and Lightweight never
describes the pair as atomic: it is not, and no supported platform offers a way
to make it so. What it guarantees instead is that every state reachable by a
failure or an interruption is one a retry finishes safely:

| What happened | What you see | How to finish |
|---|---|---|
| Refused before anything changed (any 4xx, `model_file_not_deleted`, `io_error`) | the model is listed as before, file in place | fix what the message names, then delete again; or *Remove from list* |
| File deleted, catalog not saved (`model_file_deleted_catalog_not_saved`) | the model is listed as **missing** | delete again: the file is found already gone, and only the entry is removed (`"file": "already_missing"`) |
| Process stopped after the delete, before the save | after restart, the model is listed as **missing** | the same |
| The request got no answer (network failure, Gateway restarted) | the panel re-reads the list and says what it finds | if the model is still listed, delete again; it is either still there (deleted then) or missing (only the entry goes) |
| The model's folder is not there (drive unplugged, network share not mounted) | `model_file_unreachable`, nothing changed | reconnect the drive or share and delete again; or *Remove from list*, which forgets the entry and leaves whatever is on the drive alone |
| The share is mounted but refuses the delete (read-only export, permissions) | `model_file_not_deleted`, nothing changed | fix the share's permissions, or *Remove from list* |

A retry of an *imported* model's deletion is still a deletion of an imported
original, so it needs the same machine; from elsewhere, *Remove from list*
finishes it.

The one interruption the order cannot make harmless is the opposite one —
the record removed while its file survives — and the order exists to make it
impossible. It can still arise one way: a Windows junction swap onto another
hard link of the same file (see the Windows row below), which leaves the data
and removes the entry; importing the file again restores it.

The opposite order — save, then delete — is what this replaced: a crash or a
failed delete after the save could leave a file on disk that no record names,
which no retry could find again.

### The race between checking and deleting

The checks and the delete are not one atomic step either; no filesystem offers
"delete this path only if it is still what I checked". The danger is not the
file itself but the path to it: a program that could write to a folder on the
path could, between the checks and the delete, swap a folder for a link to
somewhere else, and a delete that looked the path up again would remove a file
of the same name there — one that was never checked, possibly one that program
could not have deleted itself.

So the delete never looks the path up again. During the checks Lightweight
records *which* file it checked — and on Linux and macOS which folder holds it —
by identities no rename or link can forge, takes them again after the checks to
be sure every check was about that one file, and deletes only through them:

| Platform | How the file is deleted | What is left |
|---|---|---|
| Linux, macOS | The folder is opened once and compared with the folder checked (device and inode). The entry is read *inside that open folder* without following a link (`fstatat`) and compared with the file checked, then unlinked from that same open folder (`unlinkat`). Swapping the folder, or any folder above it, for a link or another folder changes nothing: the open folder is the checked one, or the identities disagree and nothing is deleted (`model_file_replaced`). | POSIX has no "unlink this name only if it is still this file". In the instant between the final check and the unlink, a program that can write to **the model's own folder** could rename a different file onto the model's name, and that name would be unlinked instead. That gains the program nothing: `unlinkat` never follows the last component, so a link put there is removed itself, not its target; the folder is pinned by its open handle, so nothing outside it can be reached; and replacing a name in that folder already requires write access to it, which lets the program delete that name directly. In a sticky folder (mode `+t`, like `/tmp`) the program cannot replace a name owned by someone else at all. A hard link to the substituted file elsewhere keeps its data. |
| Windows | The file is opened once, without following a link or junction at its name, its identity (volume serial number and file index) compared with the file checked, and the deletion set on that open handle. | Nothing that can reach a different file: the file deleted is the file checked, whatever any path now leads to. One narrow case remains: Windows removes the *name* the handle was opened by, so if a folder on the path was swapped for a junction to a place holding another hard link to that same file, that other name is removed instead, the model's own name and its data are left, and the entry is removed — the one way a model file can outlive its entry. No other file is touched. |

A file or folder that was *already* different before the request was made —
the user moved their files, a drive was mounted somewhere else — is checked
like any other: the identities are taken when the request is made. A storage
location reached through a link (a drive mounted elsewhere, macOS's `/var`) is
fine and stays deletable; what is pinned is the folder the link leads to at
that moment, not the absence of links.

The Gateway also holds its single model-operation lock for the whole removal,
so no download, import or load of Lightweight's own can interleave.

A rename-to-a-hidden-name-then-verify scheme was considered for Linux and macOS
and not adopted: the window it narrows is open only to a program that could
already delete the file, the same rename race exists against the hidden name,
and a crash in the middle would leave a stray file that no record names — the
very state the order above exists to prevent.

`crates/lightweight-catalog/src/removal.rs` has a test for each of these
substitutions, made in exactly that window — the folder moved and recreated
with a same-sized file of the same name, the file replaced, the file removed,
on Linux and macOS the folder, a folder higher up, or the file swapped for
a link to a same-sized victim, and on Windows the folder swapped for a
**junction** to a same-sized victim — each asserting the substitute survives
and the entry is kept. A delete that looked the path up again fails every one of
them. The link tests are `cfg(unix)` and run on the Linux and both macOS CI
runners; the junction and held-open tests are `cfg(windows)`; the folder,
file-replaced, file-removed and hard-link tests run on all four.

### Hard links

A model file with another hard link — a backup made with `ln`, a deduplicating
tool, `cp -l` — is one file with two names. *Delete model* removes the
model's name only; the other name keeps the data, byte for byte, and the disk
space is not freed until the last name is gone. Lightweight does not look for
other names (there is no portable way to find them) and does not report the
link count; the dialog's "permanently deleted from disk" is true of the
model's name, and this is the one case where the data outlives it. A test
asserts the other name survives with identical contents.

### The loaded model, and other operations

The model the engine has loaded is refused (`model_in_use`). The Gateway reads
which model is loaded only **after** taking its model-operation lock, and every
load makes its model resident while holding that lock, so a load that finishes
an instant before the removal is always seen. (Before this was fixed the loaded
model was read first and the lock taken second, so a load of the same model
finishing in between could have had its file deleted under the running engine.)
A download, import or load already running makes the removal fail with
`model_operation_in_progress`; nothing waits and nothing is cancelled.

`hermes models remove` hands the removal to the Gateway serving the profile
when one answers on the profile's port, so the same lock and the same loaded
check apply. When none answers it edits the catalog file directly. A Gateway
serving the same data directory on **another** port (started with a one-off
`--port` that was never saved) is not seen: the file is deleted on Linux and
macOS even if that Gateway has it loaded (the engine keeps the open file until
it stops), Windows refuses while the engine holds it, and that Gateway, which
holds the catalog in memory, may write the entry back on its next save, where
it shows as missing. Stop such a Gateway before removing models with the CLI.

## Recommended permissions for model storage

Deletion is only as safe as the folders it works in. The protections above
assume that nobody who should not be able to delete models can write to the
folders that hold them.

- **The storage folder** (Settings → Model storage, or the default in the data
  directory) should be owned by the account the Gateway runs as and not
  writable by group or others (`chmod 700` or `755`, never `775`/`777`). On
  Windows, keep the default inherited ACLs of a folder in the user's profile;
  do not grant *Everyone* or *Users* modify rights.
- **Do not use a shared, world-writable folder** (`/tmp`, `/var/tmp`, a
  public share) for models. A sticky folder limits what others can do to your
  files, but anyone can still plant names beside them.
- **Folders above it** should not be writable by other accounts either: the
  pinned delete defeats a swap made during a removal, but a folder already
  swapped before the request is indistinguishable from the user moving files.
- **Imported originals you never want deleted** — the only copy of a
  fine-tune, say — can be marked read-only (`chmod a-w`, or the Read-only
  attribute on Windows). Lightweight refuses to delete a read-only file on every
  platform and never clears the flag; *Remove from list* still works.
- **Network shares** should be mounted so the Gateway's account can delete what
  it downloaded. A read-only or permission-denied share makes deletion fail
  cleanly (`model_file_not_deleted`, nothing changed); an unmounted one is
  refused as unreachable rather than treated as "already deleted".

## Windows notes

- A file another program has open (an editor, an antivirus scan, another
  inference engine) usually cannot be deleted: Windows reports a sharing
  violation. The removal fails with `model_file_not_deleted` and nothing
  changes; close the other program and try again. A test holds the file open
  without delete sharing and asserts exactly that, then that the retry succeeds
  once the handle closes.
- A file marked **read-only** is never deleted, and Lightweight never clears
  the attribute — that would be undoing a protection the user chose. The
  delete call alone would not honour it (Rust's standard library has deleted
  read-only files on Windows since 1.86, and on Unix a file's own mode never
  stops an unlink), so the removal checks for it first and fails with
  `model_file_not_deleted` before anything changes. This is the same on every
  platform. Clear the attribute yourself if you do mean to delete the file.
- Symbolic links and junctions at a model's path are refused
  (`model_file_not_regular`), as on other platforms.
- The delete is made on an open handle to the file that was checked (see
  [above](#the-race-between-checking-and-deleting)). That handle shares read,
  write and delete access, so it never blocks another program; a program that
  holds the file open *without* sharing delete access still makes the delete
  fail with `model_file_not_deleted`, as before.
