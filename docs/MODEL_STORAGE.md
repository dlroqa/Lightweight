# Model storage location

Lightweight saves downloaded models in its data directory by default
(`<data>/models`, with partial downloads in `<cache>/downloads`). An operator
can send future downloads to a dedicated directory instead: a second disk, a
mounted volume, or server storage on the machine that runs the gateway.

## Where to set it

- **Desktop app / panel:** Models → *Add a model* → **Model storage location**.
  Type an absolute path, or use **Browse** (shown only when the window can prove
  it is on the same machine as the gateway; see below), then **Save location**.
  **Use default** goes back to the built-in location.
- **Command line, on the gateway's machine:**

  ```sh
  hermes config storage                       # show
  hermes config storage set /mnt/model-storage
  hermes config storage reset                 # back to the default
  hermes --json config storage                # machine-readable
  ```

- **HTTP:** `GET /api/v1/gateway/storage` and
  `PUT /api/v1/gateway/storage` with `{"path": "/mnt/model-storage"}`
  (`{"path": null}` resets).

The choice is stored in `<config>/storage.json` (owner-only, written
atomically). No file means "the default", so an installation that never touches
this keeps working exactly as before.

## What a change does, and does not do

| | |
|---|---|
| Future downloads (pinned models and direct links) | go to the new directory |
| Partial downloads | are kept in `<dir>/.lightweight-partial/` on the same disk, so cancel and resume work and the finished file is renamed into place |
| A download already running | **keeps its original destination**. Its destination is fixed when its job starts; if it is cancelled, its partial file stays where it was |
| Models already downloaded | stay where they are, keep their catalog paths, and keep loading |
| Imported models | are never moved or copied; they stay where you imported them from |
| Removing a downloaded model with "delete file" | deletes it from wherever the catalog says it is |
| `hermes models add` | uses the same setting as the gateway |
| A running gateway | picks the change up at the next download; no restart is needed |

Nothing is moved, deleted or re-registered when the setting changes. To move an
existing model, copy it yourself and import it from the new place.

### Importing a file, and the pinned models

The Models page's *Add a model* card offers a direct `.gguf` link and
**Import a file already on this machine**. The import path has its own
**Browse** (a native file picker filtered to `.gguf`), offered under the same
same-machine proof as the storage location's. Cancelling the picker leaves the
field as it was, and a path can always be typed. In a browser, or for a gateway
the window cannot prove is local (an SSH tunnel, say), there is no picker and
the path is the gateway's. The gateway validates every import, picked or typed:
the file must exist and be GGUF by its header, whatever its name. An imported
file is registered and hashed where it lies; it is not copied into the storage
location.

The pinned models are no longer listed on that page. They are still offered by
`hermes models available` / `hermes models add <id>` and by
`GET /api/v1/catalog` / `POST /api/v1/models/download` with `{"id": ...}`, and
they download into the storage location like any other download.

## What is checked, and what is refused

A path is accepted only if it:

- is **absolute** on the gateway's machine (`/srv/models`, `C:\Models`,
  `\\server\share\models`) and contains no `..`;
- **already exists** and is a directory. Lightweight never creates it: an
  unmounted drive leaves an empty mount point behind, and creating the directory
  there would fill the system disk with the downloads you moved off it;
- is **writable** by the account the gateway runs as (checked by creating and
  removing a small probe file);
- is not Lightweight's own configuration directory, its data directory itself,
  or the default partial-download directory.

Free space is **not** a condition of saving a directory, because how much is
needed depends on the download. It is checked per download instead:

- **Size known in advance** (pinned models, and links whose host publishes a
  size): before any request is made, the free space must cover the rest of
  the file. Bytes already in a partial file from an earlier attempt count
  towards it.
- **Size learned from the response** (`Content-Length`): checked when the
  response arrives, before a byte is written.
- **No size at all:** nothing can be checked in advance. If the disk fills
  mid-transfer, the job fails with `storage_insufficient_space` and says the
  disk holding the location filled up. The partial file is kept, so the
  download resumes once space is freed.
- When partial files and finished models are on different filesystems (the
  default cache and data directories can be), the models side must also hold
  the whole file, because it is copied there.

Before every download the directory is checked again. If it is missing,
unwritable, or too small, the job fails with `storage_unavailable` or
`storage_insufficient_space` and names the directory.
**There is no fallback to the default location.** An unreadable `storage.json`
fails downloads with `storage_config_unreadable` for the same reason.

A symbolic link as the chosen directory is allowed and kept as written
(`/srv/models -> /mnt/disk/models` is ordinary). Partial files are never written
through a link, and the `.lightweight-partial` directory must be a real
directory. A finished download never overwrites a file it does not own: if a
different file already has the model's name, the download is saved as
`name-2.gguf`, and so on. Only the file the catalog already records for the same
model is replaced when that model is downloaded again. File names taken from a
link are refused if they are hidden, contain characters Windows reserves, or are
Windows device names, and `model.gguf` is used instead.

## Who can change it

The location is an administrative setting, under the same rule as the bind
configuration and API keys:

- **Reading** it is allowed to any caller the gateway already authenticates (on
  loopback, no key is needed; from another machine, the API key is).
- **Changing** it is allowed **only from the gateway's own machine** (a
  loopback connection). A remote caller with a valid key gets
  `403 local_only`. To change it from elsewhere, use an SSH tunnel to the
  gateway's loopback address, or run `hermes config storage set` on the server.

The **Browse** button appears only when the desktop window can read the
`gateway-instance` marker the gateway writes into its config directory and find
the same random id the gateway reported. That proves the two share a
filesystem. A gateway reached over a tunnel, or a panel opened in a browser on
another computer, shows no picker. Its path field is labelled as a path on the
gateway's machine.

## Choosing a directory does not secure it

Lightweight does not change ownership or permissions on the directory you
choose. The operating system's rules apply. Give the directory to the account
that runs the gateway, and to nobody else who should not be able to replace
model files:

```sh
# Linux, gateway running as the service user "lightweight"
sudo mkdir -p /mnt/model-storage
sudo chown lightweight:lightweight /mnt/model-storage
sudo chmod 0750 /mnt/model-storage
sudo -u lightweight hermes config storage set /mnt/model-storage
```

On a shared or network volume, mount it so only that account can write
(for example, `uid=`/`gid=` and `umask=027` mount options for FAT/exFAT/SMB). On
Windows, grant *Modify* on the folder to the account the gateway runs as and
remove inherited write access for other users.

## Services, containers and sandboxes

- **Desktop app on your own computer:** the gateway runs as you, so any
  folder you own works: a folder on a second internal disk, or an external
  drive mounted for your account. Create it first; Lightweight never creates
  it, so an unplugged drive is reported as missing instead of filling your
  system disk. Other accounts on the computer can read it if its permissions
  allow, as with any folder.
- **Servers and mounted volumes:** mount the volume persistently (`/etc/fstab`
  or a systemd mount unit) before the gateway starts, give it to the gateway's
  account as above, and set the path on the server (`hermes config storage set`
  over SSH, or the panel over an SSH tunnel to its loopback address).
- **systemd:** the directory must be writable under the unit's sandboxing, e.g.
  `ReadWritePaths=/mnt/model-storage` when `ProtectSystem=strict` is used. Order
  the unit after the mount (`RequiresMountsFor=/mnt/model-storage`) so a
  download never starts before the drive is there.
- **Containers:** mount the volume and set the path *as the container sees it*:
  `-v /data/models:/models` and then
  `hermes config storage set /models`. The setting lives in the config
  directory (`HERMES_GATEWAY_HOME/config` when that is set), so persist that
  directory as well, or the choice is lost when the container is recreated.
- **Flatpak:** the sandbox sees only its own data and `~/Downloads`. Grant the
  directory first:
  `flatpak override --user --filesystem=/mnt/model-storage ai.hermes.cpu-inference-gateway`.
  Without the grant, the path is reported as not found.
- **Several gateway profiles** (`HERMES_GATEWAY_HOME`): each profile has its own
  setting. Two profiles may share one directory. Name collisions are stepped
  around rather than overwritten.
