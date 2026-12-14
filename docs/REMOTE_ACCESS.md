# Remote access: who counts as "this machine"

Lightweight gives a request from the machine running the gateway privileges a
request from anywhere else never gets, whatever key it carries:

- key-free access to the panel's control API under `/api/v1`;
- the machine-only controls: creating, revoking, re-scoping and re-limiting API
  keys, changing the bind addresses and the model storage location;
- deleting an **imported original** model file (see
  [MODEL_REMOVAL.md](MODEL_REMOVAL.md)).

This page says exactly how the gateway decides that a request came from this
machine, which deployments are supported, and what happens when one is
misconfigured. [KEY_SCOPES.md](KEY_SCOPES.md) covers what each *key* may do.

## The decision

A request is **this machine** only when all of these hold:

1. Its TCP peer is a loopback address (`127.0.0.0/8`, `::1`, or `::ffff:127.x`
   as a dual-stack listener reports an IPv4 connector).
2. It carries **no header a relaying proxy adds**: `CF-Connecting-IP`,
   `CF-Connecting-IPv6`, `CF-Ray`, `True-Client-IP`, `X-Forwarded-For`,
   `X-Forwarded-Host`, `X-Forwarded-Proto`, `X-Real-IP`, `Forwarded` or `Via`.
   This holds **with or without `--behind-proxy`**. The flag only decides
   whether the client address in `CF-Connecting-IP` is *read* (for fair
   queueing); a relayed request is never this machine either way.
3. Its `Host` is a name DNS rebinding cannot forge: no `Host` at all, an IP
   literal, `localhost` or `*.localhost`, or a single-label name such as `mybox`
   (Debian maps the hostname to `127.0.1.1`). A dotted name such as
   `attacker.example`, `mybox.lan` or `mybox.local` is not, even when it
   resolves to loopback.
4. The gateway was not started with `--no-local-trust`.

Anything else is **another machine**: it needs an API key on every route, its
key's scope applies, and the machine-only controls answer `403 local_only` even
to an administrative key. The decision is made once per request, by one
function (`PeerKey::from_request_with` in `crates/lightweight-gateway/src/scheduler.rs`),
and the panel marker, the machine-only controls and imported-file deletion all
use it, so they cannot disagree. A client cannot send the internal
"local" marker itself: it is stripped from every request and re-derived.

### A gateway with no key

A gateway bound only to loopback may run without any key; that is the desktop
default. Its only protection is that nothing else can reach it. So a loopback
request it cannot prove came from this machine is **refused outright** on every
path, `/health` included, with `403` and one of:

| Code | Cause | Fix |
|---|---|---|
| `proxy_requires_key` | The request carries a relay header (the message names which). A tunnel or reverse proxy is publishing a keyless gateway. | `hermes key create`, then restart with `--behind-proxy`. If a program on this machine goes through a local HTTP proxy (cntlm, px, a corporate agent), exclude the gateway: `NO_PROXY=localhost,127.0.0.1`. |
| `host_not_allowed` | The request is addressed to a foreign dotted name: the shape of DNS rebinding from a web page. | Open the gateway at `http://127.0.0.1:<port>/` or `http://localhost:<port>/`. |

The gateway logs one warning the first time each happens.

## Supported deployments

| Deployment | How to run it | Remote callers |
|---|---|---|
| Desktop or local CLI only | `hermes serve` (loopback, no key) | none |
| LAN, mesh VPN or overlay address | `hermes serve --host <address>` with a key | key required; peer address is the socket's |
| Cloudflare Tunnel, HTTP ingress | `cloudflared` on this machine, `service: http://localhost:<port>`; gateway on loopback with `--behind-proxy` and a key | key required; client address from `CF-Connecting-IP` |
| Header-less forwarder to loopback (SSH `-L`/`-R`, `cloudflared access tcp` or a `tcp://` ingress, WARP / private-network routing, `socat`, a VPN client that connects locally) | `--no-local-trust` and a key, **or** bind the gateway to a non-loopback address and point the forwarder there | key required; nothing is this machine |

### Cloudflare Tunnel (HTTP)

The README's "A public domain, over Cloudflare Tunnel" section has the setup.
Why it is safe: Cloudflare's edge sets exactly one `CF-Connecting-IP` on every
request it relays and refuses (HTTP 403, error 1000) a request in which the
client sent its own. A forged `CF-Connecting-IP: 127.0.0.1` therefore never
reaches the gateway, and even if it did, a loopback or unusable value is not
believed: the request counts as relayed from an unknown address.
The `key scopes e2e / real tunnel` CI job checks this through a real
`trycloudflare.com` quick tunnel.

### Other HTTP reverse proxies

nginx, Caddy, Traefik and `tailscale serve` are supported **for access control**
in the same way: anything that adds `X-Forwarded-For`, `Forwarded`, `Via` or
`X-Real-IP` makes the request another machine. Caddy and Traefik add these by
default; nginx adds them when configured the usual way
(`proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;`). Without
`--behind-proxy`, or with it but without `CF-Connecting-IP`, all of that proxy's
callers share one place in the fair queue. To give each its own place, have the
proxy overwrite `CF-Connecting-IP` with the client address and start with
`--behind-proxy`.

A reverse proxy configured to add **no** forwarding header at all is a
header-less forwarder. Treat it as one, as below.

### Header-less forwarders

These connect to the gateway from loopback and add nothing to the request. The
gateway cannot tell them from a program on this machine, and no
implementation can: the information is not on the connection. Linux could
attribute a loopback TCP connection to a process through `/proc`, but only for
processes of the same user, never for `sshd` or a system `cloudflared`, and not
at all on macOS or Windows. Two ways to deploy one safely:

1. **`hermes serve --no-local-trust`** (or `HERMES_NO_LOCAL_TRUST=1`). Nothing
   is this machine. The gateway refuses to start without a key; every request,
   the panel's included, needs one; and the machine-only controls and
   imported-file deletion are refused over HTTP. Manage keys with `hermes key …`
   on the machine (it edits the key file directly; restart the gateway to apply).
   Delete imported originals with `hermes models remove` while the gateway is
   stopped, or remove them from the list remotely and delete the file over SSH.
2. **Bind away from loopback.** Serve on the machine's LAN or overlay address
   only (with a key) and point the forwarder at that address, not at
   `127.0.0.1`. A connection to one's own non-loopback address has that address
   as its peer, which is not loopback, so it is another machine.

The desktop app is built around local trust: its panel cannot carry a key, so
it needs loopback to be this machine. It does **not** override
`HERMES_NO_LOCAL_TRUST`, though: the gateway it starts inherits the variable
from the environment the app was launched from. Then that gateway either refuses
to start (no key configured) or starts with a panel that gets `401` on every
`/api/v1` call. Leave the variable unset for the desktop app, and use one of the
two modes above only for a gateway you run yourself.

## What bypasses key scopes

A key's scope limits a request **from another machine**. A request that is this
machine (see [The decision](#the-decision)) is treated as follows:

| Request from this machine | Key needed | Scope applies |
|---|---|---|
| any `/api/v1/...` route, including load, unload, download, import, delete, jobs, logs, settings and `/api/v1/chat/completions` (not metered) | **no** | **no**: an inference key, or no key, gets administrative access |
| machine-only controls (keys, bind config, storage) and deleting an imported original | **no** | **no** |
| `/v1/...` (OpenAI surface), `/metrics` | yes, once the gateway has a key | yes, as from anywhere else |
| `/props` | no | the model's path is shown only to administrative access, as from anywhere else |

On a gateway with no key at all (loopback, the desktop default) nothing needs a
key. Named keys are not even loaded unless a bind is exposed or one of
`--behind-proxy` / `--no-local-trust` is given, so scopes do not exist there.

With `--no-local-trust`, nothing is this machine. Every route needs a key and
its scope applies, from `127.0.0.1` too. The machine-only controls and
imported-original deletion cannot be done over HTTP at all.

### A Router on the same machine as its node

The Router is a program. When its node URL is `http://127.0.0.1:<port>` or
`http://localhost:<port>`, the node sees an ordinary local process. The Router
sends none of the relay headers (it forwards `Content-Type`, `Accept`,
`X-Request-Id` and the node's `Authorization` only). Its placement calls go to
`/api/v1`, so they **succeed whatever the node key's scope, or with no key**.
Routing (`/v1`) still uses the key. An inference-only node key therefore does
not stop a same-machine Router from loading models over loopback. This is
by design: anything on the machine can already reach `/api/v1` without a key.

Two configurations make the node key's scope apply to a same-machine Router.
Both are checked end to end with the real binaries and a real model in CI
(`key scopes e2e / same-machine router`, `tests/keys/same_machine_router.py`):

1. **Recommended: point the Router at the node's network address.** The desktop,
   the panel and the CLI keep local trust:

   ```sh
   hermes key create --name router --scope inference   # or --scope admin to place
   hermes serve --host 127.0.0.1 --host 192.0.2.10      # the machine's LAN/overlay address
   ```

   ```json
   { "nodes": [{ "id": "this-box", "url": "http://192.0.2.10:<port>", "api_key_env": "NODE_KEY" }] }
   ```

   The Router's connection to the machine's own non-loopback address has that
   address as its peer, so the node treats it as another machine. Tested: with
   an inference key, placement is refused `insufficient_scope` and nothing
   loads, and the Router logs that the key is inference-only. With an admin key
   the model loads and completions are routed. This bind is reachable from the
   network, as any exposed bind is; the key is what protects it.
2. **`--no-local-trust`, loopback only.** The node URL stays
   `http://127.0.0.1:<port>`. Tested: inference key → placement refused, admin
   key → loads. The cost is everything local trust gave this machine. The
   gateway's own panel cannot work (`401` on `/api/v1` without a key). Key,
   bind and storage changes over HTTP are `403 local_only` even to an admin key
   from this machine. An imported original cannot be deleted over HTTP
   (`imported_file_local_only`). `hermes key create` still works, but a running
   gateway accepts the new key only after a restart. The gateway refuses to
   start without a key.

Not supported as a scope boundary: pointing the Router at a dotted name that
resolves to `127.0.0.1`. It is treated as another machine (see below), but only
by accident of the name, and on a keyless gateway it is refused
`host_not_allowed`.

## Host and Origin forms

Tested over real sockets against a keyless loopback gateway (the desktop
default) in `tests/keys/same_machine_router.py`, and as unit tests in
`crates/lightweight-gateway/src/scheduler.rs`.

**`Host` that is this machine** (served): `127.0.0.1`, `127.0.0.1:<port>`,
`localhost[:<port>]` in any case, `localhost.` (trailing dot),
`<name>.localhost`, `[::1]`, `[::ffff:127.0.0.1]`, a single-label name such as
`mybox`, any other IP literal (including `0.0.0.0`), and no `Host` at all
(HTTP/1.0).

**`Host` that is never this machine** (keyless gateway: `403 host_not_allowed`;
keyed gateway: treated as another machine, so the key and its scope apply and
the machine-only controls are `403 local_only` even to an admin key):
`attacker.example[:<port>]`, `mybox.lan`, `mybox.local`, `127.0.0.1.nip.io`,
`localhost.attacker.example`, `evil@127.0.0.1`, `127.1`, a bad port
(`localhost:<port>x`), junk after an IPv6 literal (`[::1]x`), and two `Host`
headers.

**`Origin`** is checked on every `/api/v1` write (`POST`, `PUT`, `PATCH`,
`DELETE`). The write must come from the origin the request was addressed to.
`Origin` must equal `http://` plus the `Host`, exactly:

- the DNS-rebinding shape (`Host` and `Origin` both `attacker.example`) is
  refused by the `Host` rule before the `Origin` rule is reached;
- a foreign `Origin` to a loopback `Host` (`127.0.0.1`, or `0.0.0.0`, which
  some browsers used to route to loopback) is `403 cross_origin_refused`;
- `Origin: null` (sandboxed frame, `file://`) is refused;
- `Origin: http://localhost:<port>` to `Host: 127.0.0.1:<port>` is refused.
  Open the panel and call it under the same name;
- no `Origin` at all is not a browser (curl, the CLI, the Router) and is left to
  the key check.

The gateway sends no CORS headers, so a page on another origin cannot read what
any `GET` returns, and cannot send a non-simple request at all.

Remaining limits of the `Host` rule:

- **Single-label names** are accepted because public DNS cannot serve them. An
  attacker **on the local network** may answer for one anyway, through LLMNR or
  NetBIOS name resolution (Windows) or a DNS search domain they control. They
  could then rebind `http://<label>:<port>/` to loopback if they can get the
  user to open that URL. Disable LLMNR/NetBIOS on untrusted networks, or use a
  key with `--no-local-trust` there.
- **`*.localhost`** relies on the browser or the system resolver answering it
  locally, as RFC 6761 asks and current mainstream browsers do. A
  resolver that forwards it to a DNS server the attacker controls defeats this.
- **Non-browser clients** send whatever `Host` and `Origin` they like. These
  rules stop web pages, not local programs, which are this machine anyway.

## What is still assumed

- **Every account on this machine is "this machine".** Loopback is not per-user.
  On a shared host, any local account can use the key-free panel and the
  machine-only controls of a gateway started without a key. Run the gateway as
  its own user and use `--no-local-trust` with a key when other people have
  accounts on the machine.
- **A local proxy that adds no header.** See header-less forwarders above.
- **The proxy overwrites `CF-Connecting-IP`** when it is trusted with
  `--behind-proxy`. Cloudflare's edge does. A different proxy that passes a
  client's copy through would let a client choose its own fair-queue key. It
  still could not become this machine, because a loopback or unusable value is
  never believed and any relay header already makes a request remote.
- **The browser sends `Origin` and `Host` honestly.** Same-origin and DNS
  rebinding protection rely on it, as on every web server.

## Upgrade notes

Before this release:

- a gateway started **without** `--behind-proxy` treated every loopback
  request as this machine, even one carrying `CF-Connecting-IP` or
  `X-Forwarded-For`. A tunnel pointed at it gave the internet key-free panel
  access, and with any valid key the machine-only controls. Now such a request
  is another machine; on a keyless gateway it is refused;
- a web page using DNS rebinding could reach a loopback gateway as this machine:
  `Origin` and `Host` both carried its own name, so the same-origin check passed.
  Now the `Host` must be a loopback name.

What may need attention after upgrading:

- a program on this machine that reaches the gateway through a **local** HTTP
  proxy that adds `Via` or `X-Forwarded-For`. It now counts as another machine
  and, on a keyless gateway, is refused with `proxy_requires_key`. Set
  `NO_PROXY=localhost,127.0.0.1` for it.
- a local name in `/etc/hosts` that contains a dot (`llm.home.arpa → 127.0.0.1`).
  It now counts as another machine; on a keyless gateway it is refused with
  `host_not_allowed`. Use `localhost`, `*.localhost` or `127.0.0.1`.
