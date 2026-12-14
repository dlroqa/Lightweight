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

The desktop app always trusts loopback and should not be used with either mode.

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
