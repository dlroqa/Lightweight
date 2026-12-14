"""Key permissions through a real Cloudflare quick tunnel.

Everything else in tests/keys simulates "remote" by calling the runner's own
network address. This script puts a real Cloudflare edge in front of a real
`hermes serve` on loopback - `cloudflared tunnel --url http://127.0.0.1:PORT`,
an account-less quick tunnel on *.trycloudflare.com - so the requests that
arrive at the gateway are exactly what a tunnel delivers: from 127.0.0.1, with
the headers Cloudflare's edge and the connector add (CF-Connecting-IP,
X-Forwarded-For, CF-Ray, ...).

Three deployments, one tunnel each:

(a) supported: `--behind-proxy`, an inference-only, an admin and a spare key.
    Through the tunnel: the inference key lists models and capabilities, the
    admin key reaches administrative routes, machine-only routes (keys,
    bind/config, storage) are refused 403 `local_only` even to the admin key and
    even when the client sends `CF-Connecting-IP: 127.0.0.1` and
    `X-Forwarded-For: 127.0.0.1`; absent, invalid and revoked keys are 401, and
    the panel's own API is 401 without a key. A direct loopback caller keeps
    key-free panel access.
(b) misconfigured: no `--behind-proxy` and no key at all. Every relayed
    request is refused 403 `proxy_requires_key`; a direct loopback caller is
    still served.
(c) misconfigured: no `--behind-proxy`, but a static `--api-key`. A plain
    loopback gateway turns auth on only for a static key (named keys are loaded
    only with `--behind-proxy` or an exposed bind, so a named key is 401 here).
    Relayed requests are treated as remote: the panel API needs the key (401
    without it), and machine-only routes are 403 `local_only` even to it.

If a tunnel cannot be established the run FAILS with "tunnel unavailable":
nothing here is allowed to pass without the real edge in the path. The summary
says which scenarios ran against Cloudflare.

Usage: tunnel.py <hermes binary> <cloudflared binary> <work dir>
"""

from __future__ import annotations

import json
import re
import os
import shutil
import socket
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import urlparse

from common import Gateway, call, check, finish, hermes

USER_AGENT = "lightweight-e2e-tunnel"
URL_PATTERN = re.compile(r"https://[a-z0-9-]+\.trycloudflare\.com")
SPOOF = {"CF-Connecting-IP": "127.0.0.1", "X-Forwarded-For": "127.0.0.1"}
RAN_AGAINST_EDGE: list[str] = []


def via(method: str, url: str, key: str | None = None, body: object | None = None,
        headers: dict[str, str] | None = None):
    merged = {"User-Agent": USER_AGENT, **(headers or {})}
    return call(method, url, key=key, body=body, headers=merged, timeout=30)


def flush_dns() -> None:
    """A new trycloudflare name can be queried before it exists; the runner's
    stub resolver would then cache the NXDOMAIN. Best effort."""
    subprocess.run(["sudo", "-n", "resolvectl", "flush-caches"], capture_output=True, check=False)


class Tunnel:
    """`cloudflared tunnel --url` for the length of a `with` block."""

    def __init__(self, cloudflared: Path, port: int, log: Path):
        self.cloudflared = cloudflared
        self.port = port
        self.log = log
        self.process: subprocess.Popen | None = None
        self.url: str | None = None

    def _start_once(self) -> str | None:
        self.out = open(self.log, "w", encoding="utf-8")
        self.process = subprocess.Popen(
            [str(self.cloudflared), "tunnel", "--no-autoupdate", "--url", f"http://127.0.0.1:{self.port}"],
            stdout=self.out, stderr=subprocess.STDOUT,
        )
        deadline = time.time() + 60
        while time.time() < deadline and self.process.poll() is None:
            found = URL_PATTERN.search(self.log.read_text(encoding="utf-8", errors="replace"))
            if found:
                return found.group(0)
            time.sleep(1)
        self._stop()
        return None

    def _stop(self) -> None:
        if self.process and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.process.kill()
        if getattr(self, "out", None):
            self.out.close()

    def _reachable(self, url: str) -> bool:
        """Ready once the gateway itself answers through the edge: a 200, or a
        JSON error envelope (scenario (b) refuses everything relayed). Edge
        errors (502/530 HTML pages while the connector registers) are not."""
        host = urlparse(url).hostname or ""
        try:
            socket.getaddrinfo(host, 443)
        except OSError:
            flush_dns()
            return False
        try:
            response = via("GET", url + "/health")
        except OSError:
            return False
        return response.status == 200 or isinstance(response.json().get("error"), dict)

    def __enter__(self) -> "Tunnel":
        for attempt in range(1, 6):
            url = self._start_once()
            if url:
                time.sleep(5)  # let the name exist before the first lookup
                deadline = time.time() + 90
                while time.time() < deadline:
                    if self._reachable(url):
                        self.url = url
                        print(f"tunnel {url} -> 127.0.0.1:{self.port} is up", flush=True)
                        return self
                    time.sleep(3)
                self._stop()
            print(f"tunnel attempt {attempt} failed; log:\n"
                  + self.log.read_text(encoding="utf-8", errors="replace")[-3000:], flush=True)
            time.sleep(15 * attempt)  # quick-tunnel provisioning is rate-limited (429)
        check(False, f"tunnel unavailable: no quick tunnel to 127.0.0.1:{self.port} became reachable")
        finish("Real Cloudflare tunnel")
        raise SystemExit(1)

    def __exit__(self, *_exc) -> None:
        self._stop()

    def at(self, path: str) -> str:
        assert self.url
        return self.url + path


def create_key(binary: Path, home: Path, name: str, scope: str) -> dict:
    made = hermes(binary, home, "--json", "key", "create", "--name", name, "--scope", scope)
    check(made.returncode == 0, f"`hermes key create --name {name} --scope {scope}`")
    return json.loads(made.stdout or "{}")


def key_count(binary: Path, home: Path) -> int:
    listed = hermes(binary, home, "--json", "key", "list")
    try:
        data = json.loads(listed.stdout or "[]")
    except json.JSONDecodeError:
        return -1
    if isinstance(data, dict):
        data = data.get("keys", data.get("data", []))
    return len(data) if isinstance(data, list) else -1


MACHINE_ONLY = [
    ("POST", "/api/v1/gateway/keys", {"name": "escalate", "scope": "admin"}),
    ("PUT", "/api/v1/gateway/config", {}),
    ("PUT", "/api/v1/gateway/storage", {"models_dir": "/tmp/elsewhere"}),
]


def supported(binary: Path, cloudflared: Path, work: Path) -> None:
    home = work / "a"
    home.mkdir(parents=True)
    I = create_key(binary, home, "chat-app", "inference").get("key", "")
    A = create_key(binary, home, "operator", "admin").get("key", "")
    spare = create_key(binary, home, "spare", "inference")
    port = 18711
    with Gateway(binary, home, port, ["127.0.0.1"], ["--behind-proxy"]) as gateway, \
            Tunnel(cloudflared, port, work / "tunnel-a.log") as tunnel:
        RAN_AGAINST_EDGE.append(f"(a) --behind-proxy with keys via {tunnel.url}")
        t = tunnel.at
        for path in ("/v1/models", "/v1/capabilities"):
            got = via("GET", t(path), key=I)
            check(got.status == 200, f"(a) tunnel, inference key: GET {path} ({got.status})")
        got = via("GET", t("/api/v1/models"), key=I)
        check(got.status == 403 and got.code == "insufficient_scope",
              f"(a) tunnel, inference key: admin route refused ({got.status} {got.code})")
        for path in ("/api/v1/models", "/api/v1/gateway", "/api/v1/system"):
            got = via("GET", t(path), key=A)
            check(got.status == 200, f"(a) tunnel, admin key: GET {path} ({got.status})")

        before = key_count(binary, home)
        for method, path, body in MACHINE_ONLY:
            got = via(method, t(path), key=A, body=body)
            check(got.status == 403 and got.code == "local_only",
                  f"(a) tunnel, admin key: {method} {path} is machine-only ({got.status} {got.code})")
            spoofed = via(method, t(path), key=A, body=body, headers=SPOOF)
            # Cloudflare may refuse a client-sent CF-Connecting-IP at the edge
            # (no JSON code) or overwrite it (the gateway says local_only).
            # Either way it must not be admitted.
            check(spoofed.status >= 400 and spoofed.code in ("local_only", None),
                  f"(a) tunnel, admin key + spoofed loopback headers: {method} {path} not admitted "
                  f"({spoofed.status} {spoofed.code or 'refused at the edge'})")
        check(key_count(binary, home) == before, "(a) no key was minted through the tunnel")

        revoked = call("DELETE", gateway.local(f"/api/v1/gateway/keys/{spare.get('id')}"))
        check(revoked.status == 200, "(a) the spare key is revoked from this machine")
        for who, key in (("no key", None), ("invalid key", "sk-lw-not-a-key"), ("revoked key", spare.get("key"))):
            for path in ("/v1/models", "/api/v1/system"):
                got = via("GET", t(path), key=key)
                check(got.status == 401, f"(a) tunnel, {who}: GET {path} refused ({got.status})")
        got = via("GET", t("/api/v1/system"), headers=SPOOF)
        check(got.status in (401, 403), f"(a) tunnel, no key + spoofed loopback headers: panel API refused ({got.status})")

        for path in ("/api/v1/system", "/api/v1/gateway/keys"):
            got = call("GET", gateway.local(path))
            check(got.status == 200, f"(a) direct loopback, no key: GET {path} keeps panel access ({got.status})")


def keyless_without_flag(binary: Path, cloudflared: Path, work: Path) -> None:
    home = work / "b"
    home.mkdir(parents=True)
    port = 18712
    with Gateway(binary, home, port, ["127.0.0.1"]) as gateway, \
            Tunnel(cloudflared, port, work / "tunnel-b.log") as tunnel:
        RAN_AGAINST_EDGE.append(f"(b) no --behind-proxy, no key via {tunnel.url}")
        for method, path in (("GET", "/health"), ("GET", "/v1/models"), ("GET", "/api/v1/system"),
                             ("GET", "/api/v1/gateway/keys"), ("GET", "/props"),
                             ("POST", "/api/v1/gateway/keys")):
            got = via(method, tunnel.at(path), body={} if method == "POST" else None)
            check(got.status == 403 and got.code == "proxy_requires_key",
                  f"(b) tunnel: {method} {path} refused ({got.status} {got.code})")
        check(key_count(binary, home) == 0, "(b) no key was minted through the tunnel")
        for path in ("/health", "/api/v1/system", "/v1/models"):
            got = call("GET", gateway.local(path))
            check(got.status == 200, f"(b) direct loopback: GET {path} still served ({got.status})")


def keyed_without_flag(binary: Path, cloudflared: Path, work: Path) -> None:
    home = work / "c"
    home.mkdir(parents=True)
    named = create_key(binary, home, "operator", "admin").get("key", "")
    static = "tunnel-static-" + os.urandom(12).hex()
    port = 18713
    with Gateway(binary, home, port, ["127.0.0.1"], extra=["--api-key", static]) as gateway, \
            Tunnel(cloudflared, port, work / "tunnel-c.log") as tunnel:
        RAN_AGAINST_EDGE.append(f"(c) no --behind-proxy, static key via {tunnel.url}")
        t = tunnel.at
        for path in ("/api/v1/system", "/api/v1/models", "/api/v1/gateway/keys"):
            got = via("GET", t(path))
            check(got.status == 401, f"(c) tunnel, no key: GET {path} needs a key ({got.status})")
        got = via("GET", t("/v1/models"), key=named)
        check(got.status == 401,
              f"(c) tunnel, named key: not loaded without --behind-proxy ({got.status})")
        got = via("GET", t("/v1/models"), key=static)
        check(got.status == 200, f"(c) tunnel, static key: GET /v1/models ({got.status})")
        got = via("GET", t("/api/v1/models"), key=static)
        check(got.status == 200, f"(c) tunnel, static key: GET /api/v1/models ({got.status})")
        before = key_count(binary, home)
        for method, path, body in MACHINE_ONLY:
            got = via(method, t(path), key=static, body=body)
            check(got.status == 403 and got.code == "local_only",
                  f"(c) tunnel, static key: {method} {path} is machine-only ({got.status} {got.code})")
        check(key_count(binary, home) == before, "(c) no key was minted through the tunnel")
        got = call("GET", gateway.local("/api/v1/system"))
        check(got.status == 200, f"(c) direct loopback, no key: panel access kept ({got.status})")


def main() -> None:
    binary = Path(sys.argv[1]).resolve()
    cloudflared = Path(sys.argv[2]).resolve()
    work = Path(sys.argv[3]).resolve()
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True)
    version = subprocess.run([str(cloudflared), "--version"], capture_output=True, text=True)
    print(version.stdout.strip() or version.stderr.strip(), flush=True)

    supported(binary, cloudflared, work)
    keyless_without_flag(binary, cloudflared, work)
    keyed_without_flag(binary, cloudflared, work)

    print("\nScenarios run through the real Cloudflare edge:")
    for line in RAN_AGAINST_EDGE:
        print(f"  {line}")
        check(True, f"ran against the real edge: {line.split(' via ')[0]}")
    finish("Real Cloudflare tunnel (trycloudflare quick tunnels)")


if __name__ == "__main__":
    main()
