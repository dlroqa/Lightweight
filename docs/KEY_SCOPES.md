# API key scopes

Every named API key has a **scope** that decides what it may do. Before scopes
existed, any valid key could do everything the key-protected surface offers —
download models onto the machine, unload the model everyone else was using,
delete a model file from disk. Scopes split that in two:

| Scope | For | Can | Cannot |
|---|---|---|---|
| `inference` (default) | an app or agent that only needs to chat | send chat and completion requests; list models; read `/v1/capabilities` | download, import, load, unload, rename or delete models; benchmarks, jobs, logs, conversations, settings, metrics; any other `/api/v1` endpoint |
| `admin` | a machine or person that manages models, e.g. a Router doing placement | everything an inference key can, plus model management (including deleting downloaded model files from disk), benchmarks, jobs, logs, conversations, settings, metrics; `/props` with the model's path | create, revoke or re-scope keys, change the bind addresses, move model storage, delete an **imported** original file — those stay limited to **this machine**, whatever the key |

## First-time setup

On a fresh install there are no keys. Create the kind you need.

**An inference-only key** — for a chat app, an agent, or a Router that only
routes:

```sh
hermes key create --name chat-app
```

or, in the panel, **Access & Keys** → choose **Inference only** (the default) →
name it → **Create inference-only key**. When no keys exist the panel shows
both kinds side by side with a button for each.

**An administrative key** — for a machine or person that manages models, such
as a Router doing placement:

```sh
hermes key create --name router --scope admin
```

or, in the panel, choose **Administrative** before creating.

Either way the key is printed **once**; copy it then. Use it with the gateway's
`/v1` base URL and the header `Authorization: Bearer <key>` (for OpenAI SDKs:
`OPENAI_BASE_URL=http://<host>:<port>/v1`, `OPENAI_API_KEY=<key>`). A key
created in the panel or through the control API works at once; a key created
with the CLI is written to the key file and a running gateway picks it up when
restarted.

`hermes key create --help` describes both scopes. `hermes key list` with no
keys prints both commands.

## What each route requires

The classification is enforced by `crates/lightweight-gateway/src/routes.rs`
(`authorize` = admin, `authorize_inference` and `admit_request` = inference)
and pinned by `crates/lightweight-gateway/tests/key_scopes.rs`, which fails if
a route is added to the router without being classified there.

| Route | Requires |
|---|---|
| `GET /health`, `GET /version` | nothing (`/health` details narrow without a valid key — any scope counts) |
| `GET /props` | nothing. Everyone gets `default_generation_settings.n_ctx`, `total_slots` and `build_info` — what llama.cpp-style clients read to size prompts. The model's path on disk (`model_path`) and the engine's own properties (`hermes.engine`, which also carries a path) go only to administrative access: an admin or static key, or no key on a gateway that needs none. An inference key gets what an unauthenticated probe gets. |
| `GET /v1/models`, `GET /v1/capabilities` | inference |
| `POST /v1/chat/completions`, `POST /v1/completions`, `POST /api/v1/chat/completions` | inference (metered by the key's rate limit) |
| `GET /metrics`, `GET /api/v1/metrics` | admin — the whole machine's traffic, not the caller's own |
| every other `/api/v1/...` route: models (list, detail, import, download, load, unload, rename, `DELETE /api/v1/models/{id}` with or without `delete_file=true`), catalog, benchmarks, jobs (incl. events and cancel), system, gateway, events, requests, logs, conversations, settings, `GET` gateway config/storage/keys | admin |
| `POST /api/v1/gateway/keys`, `DELETE /api/v1/gateway/keys/{id}`, `PUT /api/v1/gateway/keys/{id}/limit`, `PUT /api/v1/gateway/keys/{id}/scope`, `PUT /api/v1/gateway/config`, `PUT /api/v1/gateway/storage` | admin **and** a request from this machine |
| `DELETE /api/v1/models/{id}?delete_file=true` on an **imported** model | admin **and** a request from this machine (a downloaded model's file needs only admin; see `docs/MODEL_REMOVAL.md`) |

Administrative is the default: any `/api/v1` handler — including one added
later — that calls `authorize` needs an administrative key. Only the routes
above that say "inference" opt down.

Refusals:

- no key, or a key that is unknown or revoked: `401` (`missing_api_key` /
  `invalid_api_key`), as before;
- a valid inference key on an admin route: `403`, `type: permission_error`,
  `code: insufficient_scope`, with a message saying the key is inference-only
  and model management needs an administrative key;
- a valid admin key on a machine-only route from elsewhere: `403`,
  `code: local_only`, as before;
- a valid admin key deleting an imported original from elsewhere: `403`,
  `code: imported_file_local_only`, saying it can only be done on the machine
  running the gateway and that removing it from the list (keeping the file)
  works from anywhere.

## Credentials that are not named keys

- **Static key** (`--api-key`, `HERMES_API_KEY`): administrative. It is the
  operator's own out-of-band credential.
- **No key configured** (a loopback-only gateway): unchanged — the network
  boundary is the control and every local caller has full access.
- **Local desktop / CLI / panel on this machine:** a direct loopback request to
  `/api/v1` carries the router-inserted local marker and needs no key at all,
  exactly as before. Scopes do not change local access. A client cannot supply
  the marker itself; it is stripped and re-derived from the socket.

## Behind a proxy

A request relayed by a proxy or tunnel (anything carrying `CF-Connecting-IP` or
another forwarding header) is never local, **with or without `--behind-proxy`**.
It needs a key, and its scope applies, exactly like a request from another
machine. The same holds for a loopback request addressed to a foreign host name
(DNS rebinding), and for every request under `--no-local-trust`. Forged
forwarding headers from a remote peer are not read at all. A gateway with no key
refuses such requests outright (`proxy_requires_key`, `host_not_allowed`). See
[REMOTE_ACCESS.md](REMOTE_ACCESS.md) for the full rules and the supported
configurations.

## Router node keys

The federated Router uses each node's key for two things:

- **routing** — probing `/v1/capabilities` and forwarding completions — needs
  only an **inference** key;
- **placement** — `GET /api/v1/models`, `POST /api/v1/models/{id}/load`,
  `GET /api/v1/jobs/{id}` — needs an **administrative** key. With an
  inference key, placement records the load as failed with code
  `insufficient_scope` and logs "the node key for <node> is inference-only;
  placement needs an administrative key".

Give a node an administrative key only when a route places models on it.

**A Router on the same machine as its node** is different. Over `127.0.0.1` or
`localhost` the node treats it as this machine. `/api/v1` then needs no key, so
placement succeeds whatever the node key's scope. To make the scope apply,
point the Router at the node's network address, or run the node with
`--no-local-trust`. Both are tested end to end; see
[REMOTE_ACCESS.md](REMOTE_ACCESS.md#a-router-on-the-same-machine-as-its-node).

What an operator sees with an inference-only node key on a placement route
(verified end to end against real gateways in
`crates/lightweight-router/tests/placement.rs`,
`an_inference_node_key_routes_and_only_an_administrative_node_key_places`):

- routing is unaffected: the node stays healthy and serves completions;
- the node starts **no** load job: the refusal comes at the first control call;
- `GET /api/router/v1/placement` shows the deployment's `last_result` as
  `{"action": "load", "result": "failed", "reason": "load_rejected",
  "code": "insufficient_scope"}`, and
  `router_placement_actions_total{action="load",result="failed"}` counts it;
- the attempt backs off (`placement.backoff_secs`) like any refused load.

To fix it, widen the key on the node (`hermes key scope <id> admin`, effective
at once) or give the router a separate administrative key; the next placement
pass loads the model. A node key that is missing, invalid or revoked is a
different failure: the node answers `401` to the health probe and is marked
unhealthy, so it is taken out of routing altogether.

## Managing scopes

| | CLI | Panel | Control API (this machine only) |
|---|---|---|---|
| create | `hermes key create [--scope inference\|admin]` | scope choice on the create form | `POST /api/v1/gateway/keys` `{"name", "limit", "scope"}` |
| list | `hermes key list` (scope column: `inference`, `admin`, `admin (legacy)`) | scope badge per key | `GET /api/v1/gateway/keys` (each row has `scope` and `legacy`) |
| change | `hermes key scope <id> inference\|admin` | buttons on each key | `PUT /api/v1/gateway/keys/{id}/scope` `{"scope": "..."}` |

`scope` in a create request may be omitted (→ `inference`); anything other than
`"inference"` or `"admin"` is a `400`. A change through the panel or the API
applies on the key's next request; a change with the CLI edits the file and a
running gateway applies it when restarted.

## Upgrading, and the legacy state

Keys created by 0.9.0 and earlier have no scope in `api-keys.json`. After the
upgrade they are **legacy**:

- they keep full (administrative) access — nothing that worked stops working,
  and nothing gains access it did not have (keys, the bind addresses and model
  storage stay machine-only, as they were);
- they are flagged: `hermes key list` shows `admin (legacy)` with a hint, the
  panel shows "Full access — created before permissions; choose a scope", and
  the API reports `"scope": "admin", "legacy": true`;
- they stay legacy until the operator chooses a scope (even choosing `admin`
  clears the flag). Revoking or re-limiting *another* key rewrites the file but
  never gives a legacy key a scope nobody chose.

Recommended after upgrading: run `hermes key list`, and for every legacy key
used only for chat run `hermes key scope <id> inference`.

New keys default to inference.

### How scopes are stored

Each key's record carries its `scope`. Every chosen scope is also mirrored in a
top-level `scopes` object, by key id:

```json
{
  "version": 1,
  "keys": [ { "id": "3f2a…", "name": "chat-app", "scope": "inference", … } ],
  "scopes": { "3f2a…": "inference" }
}
```

The mirror exists only to survive a downgrade (below). This build rebuilds it
on every write and reads it only for a record that has lost its own `scope`;
a record's own `scope` always wins. A legacy key is never mirrored, so it stays
legacy. A mirrored value this build does not recognise is read as `inference`,
the least privilege, never as `admin`.

### Downgrading to 0.9.0 or earlier

What happens:

- **Older builds do not enforce scopes.** While downgraded, *every* key —
  inference-only ones included — can manage models again: download, load,
  rename and delete them, including deleting downloaded files from disk. Only
  what was machine-only in that release stays machine-only.
- **Older builds drop each record's `scope` when they rewrite the file** —
  creating, revoking or re-limiting any key. They keep the top-level `scopes`
  mirror untouched, and when you upgrade again this build restores each key's
  scope from it. An inference-only key therefore comes back inference-only,
  not as a legacy administrative key. (Checked against the published v0.9.0
  binary by the `upgrade from v0.9.0` CI job.)
- **Keys created while downgraded come back legacy** (`admin (legacy)`):
  older builds mint full-access keys, and that is what they are read as until
  you choose a scope.
- A key revoked while downgraded stays revoked; its stale mirror entry is
  ignored and removed by the next write.

Safe downgrade procedure:

1. Before downgrading, run `hermes key list`. For every inference-only key held
   by a client you do not trust to manage models (another person's app, a
   shared agent, anything reachable from outside this machine), either revoke
   it, or stop that client for as long as you run the older build, or accept
   that it has full model management until you upgrade again. There is no way
   to narrow a key in an older build.
2. Downgrade, and do not hand out new keys while downgraded if you can avoid
   it: any key created then is full access, then and after the upgrade.
3. After upgrading again, run `hermes key list`. Narrow every key shown as
   `admin (legacy)` that should not manage models
   (`hermes key scope <id> inference`), and confirm the inference-only keys
   still read `inference`.
4. Rotate any key that was exposed while downgraded — used from another
   machine, through a tunnel, or by a client you do not fully trust — because
   for that period it had full model management: create a replacement with the
   right `--scope`, move the client to it, then `hermes key revoke <old id>`.

## Wire shapes

`POST /api/v1/gateway/keys` → `201`:

```json
{"id": "…", "name": "chat-app", "prefix": "sk-lw-…", "created_at": 1765584000,
 "limit": {"per_minute": null, "per_day": null},
 "scope": "inference", "legacy": false, "key": "sk-lw-…"}
```

`GET /api/v1/gateway/keys` → `{"object": "list", "data": [{"id", "name",
"prefix", "created_at", "limit", "scope", "legacy", "total", "last_used",
"in_last_minute", "today"}]}`.

`PUT /api/v1/gateway/keys/{id}/scope` with `{"scope": "inference"}` → `200`
`{"updated": true, "id": "…", "scope": "inference", "legacy": false}`; unknown id
→ `404 not_found`; bad or missing scope → `400`.
