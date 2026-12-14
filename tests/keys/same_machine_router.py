"""A Router and its node on the same machine, and the Host/Origin boundary.

Real binaries only: `hermes serve` and `hermes router` from the build under
test, on one runner, with the real pinned model (SmolLM2-135M) placed by the
Router's own placement controller. Nothing is simulated: "another machine" is
the runner's own non-loopback address, as in fresh_install.py.

What this pins down, because an operator who gives a Router an inference-only
node key may expect that key to limit what the Router can do:

(1) Node bound to loopback AND the network address, keys loaded, default
    flags. The scoped configuration for a same-machine Router:
    a. Router -> node's network address, inference key: routing works, placement
       is refused (`insufficient_scope`) and nothing is loaded.
    b. Router -> node's network address, admin key: placement loads the model and
       a completion is routed through the Router.
    c. BOUNDARY. Router -> 127.0.0.1, inference key: placement SUCCEEDS. A
       loopback caller is this machine, and this machine's `/api/v1` needs no
       key, so the node key's scope does not apply. The same holds for any
       local process: `/api/v1` and the machine-only controls are key-free from
       127.0.0.1, while `/v1` and `/metrics` still need a key.
    d. A loopback request addressed to a foreign name is another machine even
       with an admin key: key required, machine-only controls `local_only`.
(2) `--no-local-trust`, loopback only, keys loaded:
    a. Router -> 127.0.0.1, inference key: placement refused.
    b. Router -> 127.0.0.1, admin key: placement loads; completion routed.
    c. Local administration: the panel's API needs a key (so the panel served
       by the gateway cannot work), the machine-only controls are `local_only`
       even to an admin key from this machine, imported originals cannot be
       deleted over HTTP, and `hermes key create` works but takes effect only
       after a restart.
    d. Without any key, `--no-local-trust` refuses to start.
(3) DNS rebinding and Origin, on a keyless loopback gateway (the desktop
    default): every supported Host form is served; every foreign name, a
    malformed or duplicated Host, and a relay header are refused before any
    handler runs; cross-origin writes, including the `0.0.0.0` shape, are
    refused whatever the Host.

Usage: same_machine_router.py <hermes binary> <work dir>
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
import sys
import time
from pathlib import Path

from common import Gateway, call, check, external_address, finish, hermes, wait_for_job, write_fixture

PINNED = "smollm2-135m-instruct-q4_k_m"
PORT = 18651
ROUTER_PORT = 18652
KEYLESS_PORT = 18653


class Router:
    """A `hermes router` for the length of a `with` block."""

    def __init__(self, binary: Path, home: Path, name: str, node_url: str, node_model: str, node_key: str):
        self.binary = binary
        self.home = home
        self.config = home / f"router-{name}.json"
        self.log = home / f"router-{name}.log"
        self.node_key = node_key
        self.config.write_text(json.dumps({
            "listen": [f"127.0.0.1:{ROUTER_PORT}"],
            "default_route": "Coder",
            "health": {"interval_secs": 1, "timeout_secs": 1},
            "placement": {"interval_secs": 1, "backoff_secs": 600, "backoff_max_secs": 600,
                          "load_timeout_secs": 600},
            "nodes": [{"id": "node", "url": node_url, "api_key_env": "NODE_KEY"}],
            "routes": [{
                "name": "Coder",
                "strategy": "priority",
                "deployments": [{"node": "node", "model": node_model}],
                "placement": {"min_ready": 1, "allowed_nodes": ["node"]},
            }],
        }))
        self.process: subprocess.Popen | None = None

    def __enter__(self) -> "Router":
        env = dict(os.environ, HERMES_GATEWAY_HOME=str(self.home), NO_COLOR="1", NODE_KEY=self.node_key)
        self.out = open(self.log, "w", encoding="utf-8")
        self.process = subprocess.Popen(
            [str(self.binary), "router", "--config", str(self.config)],
            env=env, stdout=self.out, stderr=subprocess.STDOUT,
        )
        deadline = time.time() + 60
        while time.time() < deadline:
            if self.process.poll() is not None:
                break
            try:
                if call("GET", self.url("/api/router/v1/placement"), timeout=2).status == 200:
                    return self
            except OSError:
                pass
            time.sleep(0.25)
        self.__exit__(None, None, None)
        print(self.log.read_text(encoding="utf-8", errors="replace"))
        raise SystemExit("the router did not start")

    def __exit__(self, *_exc) -> None:
        if self.process and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=20)
            except subprocess.TimeoutExpired:
                self.process.kill()
        self.out.close()

    def url(self, path: str) -> str:
        return f"http://127.0.0.1:{ROUTER_PORT}{path}"

    def settle(self, limit: float = 600) -> dict:
        """Wait until the one deployment is ready or its last load failed."""
        deadline = time.time() + limit
        deployment: dict = {}
        while time.time() < deadline:
            routes = call("GET", self.url("/api/router/v1/placement")).json().get("routes") or [{}]
            deployment = (routes[0].get("deployments") or [{}])[0]
            if deployment.get("state") == "ready" or (deployment.get("last_result") or {}).get("result") == "failed":
                return deployment
            time.sleep(1)
        return {"timed_out": True, **deployment}

    def chat(self) -> int:
        return call("POST", self.url("/v1/chat/completions"), body={
            "model": "Coder", "messages": [{"role": "user", "content": "Say hello."}], "max_tokens": 8,
        }, timeout=120).status


def model_state(url_for, key: str | None) -> str | None:
    rows = call("GET", url_for("/api/v1/models"), key=key).json().get("data", [])
    return next((m.get("state") for m in rows if m.get("id") == PINNED), None)


def raw(port: int, request: str) -> tuple[int, str]:
    """Send bytes exactly as given (for a missing or doubled Host); read to close."""
    with socket.create_connection(("127.0.0.1", port), timeout=10) as conn:
        conn.sendall(request.encode("latin-1"))
        chunks = []
        while True:
            data = conn.recv(65536)
            if not data:
                break
            chunks.append(data)
    text = b"".join(chunks).decode("latin-1")
    try:
        status = int(text.split(" ", 2)[1])
    except (IndexError, ValueError):
        status = 0
    return status, text


def main() -> None:
    binary = Path(sys.argv[1]).resolve()
    work = Path(sys.argv[2]).resolve()
    home = work / "home"
    shutil.rmtree(work, ignore_errors=True)
    home.mkdir(parents=True)
    address = external_address()
    print(f"another machine = {address}; node port {PORT}, router port {ROUTER_PORT}")

    def create(name: str, scope: str) -> str:
        made = hermes(binary, home, "--json", "key", "create", "--name", name, "--scope", scope)
        check(made.returncode == 0, f"`hermes key create --name {name} --scope {scope}`")
        return json.loads(made.stdout or "{}").get("key", "")

    INF = create("router-inference", "inference")
    ADM = create("router-admin", "admin")

    # ---- (1) loopback + network address, default flags -----------------------------
    with Gateway(binary, home, PORT, ["127.0.0.1", address]):
        remote = lambda path: f"http://{address}:{PORT}{path}"  # noqa: E731
        local = lambda path: f"http://127.0.0.1:{PORT}{path}"  # noqa: E731

        started = call("POST", remote("/api/v1/models/download"), key=ADM, body={"id": PINNED})
        status = wait_for_job(remote, started.json().get("job", -1), ADM)
        check(status.get("state") == "succeeded", f"setup: the pinned model is installed ({status})")
        # Placement finds the model in the node's catalog by id or alias, and
        # routing by the name the node serves it under. An alias is both (as in
        # crates/lightweight-router/tests/placement.rs).
        named = call("PATCH", remote(f"/api/v1/models/{PINNED}"), key=ADM, body={"alias": "SmolNode"})
        check(named.status == 200, f"setup: the model is given an alias ({named.status} {named.code})")
        # One load up front checks the served name, and fetches the engine so
        # the Router's loads below are quick.
        started = call("POST", remote(f"/api/v1/models/{PINNED}/load"), key=ADM, body={})
        status = wait_for_job(remote, started.json().get("job", -1), ADM)
        check(status.get("state") == "succeeded", f"setup: a first load works ({status})")
        served = [m.get("id") for m in call("GET", remote("/v1/models"), key=INF).json().get("data", [])]
        check("SmolNode" in served, f"setup: the node serves the model under its alias ({served})")
        model = "SmolNode"
        check(call("POST", remote("/api/v1/models/unload"), key=ADM, body={}).status == 200, "setup: unload")

        # (1a) scoped: the Router reaches the node as another machine.
        with Router(binary, home, "1a", f"http://{address}:{PORT}", model, INF) as router:
            result = router.settle()
            last = result.get("last_result") or {}
            check(last.get("result") == "failed" and last.get("code") == "insufficient_scope",
                  f"(1a) router -> network address, inference key: placement refused ({result})")
            check(model_state(remote, ADM) != "loaded", "(1a) nothing was loaded on the node")
            said = False
            for _ in range(20):
                said = "inference-only" in router.log.read_text(errors="replace")
                if said:
                    break
                time.sleep(0.5)
            check(said, "(1a) the router's log says the node key is inference-only")

        # (1b) scoped: an administrative key places.
        with Router(binary, home, "1b", f"http://{address}:{PORT}", model, ADM) as router:
            result = router.settle()
            check(result.get("state") == "ready",
                  f"(1b) router -> network address, admin key: placement loads the model ({result})")
            check(router.chat() == 200, "(1b) a completion is routed through the router")
        check(call("POST", remote("/api/v1/models/unload"), key=ADM, body={}).status == 200, "(1b) unload")

        # (1c) the boundary: over loopback the key's scope does not apply.
        with Router(binary, home, "1c", f"http://127.0.0.1:{PORT}", model, INF) as router:
            result = router.settle()
            check(result.get("state") == "ready",
                  f"(1c) BOUNDARY router -> 127.0.0.1, inference key: placement still loads ({result})")
            check(router.chat() == 200, "(1c) a completion is routed through the router")
        check(call("POST", local("/api/v1/models/unload"), body={}).status == 200,
              "(1c) this machine: /api/v1 needs no key (unload)")
        check(call("GET", local("/api/v1/models"), key=INF).status == 200,
              "(1c) this machine: an inference key is not narrowed on /api/v1")
        check(call("GET", local("/api/v1/gateway/keys")).status == 200,
              "(1c) this machine: the machine-only key list needs no key")
        check(call("GET", local("/v1/models")).status == 401,
              "(1c) this machine: /v1 still needs a key (the local marker is only for /api/v1)")
        check(call("GET", local("/metrics"), key=INF).status == 403,
              "(1c) this machine: /metrics still needs an admin key")
        check(call("GET", local("/api/v1/system"), headers={"Host": f"localhost:{PORT}"}).status == 200,
              "(1c) `localhost` is this machine too")

        # (1d) a foreign name over loopback is another machine, whatever the key.
        foreign = {"Host": f"rebind.attacker.example:{PORT}"}
        check(call("GET", local("/api/v1/system"), headers=foreign).status == 401,
              "(1d) foreign Host over loopback: the panel API needs a key")
        minted = call("POST", local("/api/v1/gateway/keys"), key=ADM, headers=foreign,
                      body={"name": "escalate", "scope": "admin"})
        check(minted.status == 403 and minted.code == "local_only",
              f"(1d) foreign Host over loopback, admin key: key creation is local_only ({minted.status} {minted.code})")
        check(call("GET", local("/api/v1/models"), key=INF, headers=foreign).code == "insufficient_scope",
              "(1d) foreign Host over loopback: the inference key's scope applies")

    # ---- (2) --no-local-trust ----------------------------------------------------
    imports = work / "imports"
    imports.mkdir()
    original = imports / "original.gguf"
    write_fixture(original, 2)
    with Gateway(binary, home, PORT, ["127.0.0.1"], ["--no-local-trust"]):
        local = lambda path: f"http://127.0.0.1:{PORT}{path}"  # noqa: E731
        call("POST", local("/api/v1/models/unload"), key=ADM, body={})
        check(model_state(local, ADM) != "loaded", "(2) setup: nothing is loaded")

        with Router(binary, home, "2a", f"http://127.0.0.1:{PORT}", model, INF) as router:
            result = router.settle()
            last = result.get("last_result") or {}
            check(last.get("result") == "failed" and last.get("code") == "insufficient_scope",
                  f"(2a) --no-local-trust, router -> 127.0.0.1, inference key: placement refused ({result})")
            check(model_state(local, ADM) != "loaded", "(2a) nothing was loaded on the node")

        with Router(binary, home, "2b", f"http://127.0.0.1:{PORT}", model, ADM) as router:
            result = router.settle()
            check(result.get("state") == "ready",
                  f"(2b) --no-local-trust, router -> 127.0.0.1, admin key: placement loads ({result})")
            check(router.chat() == 200, "(2b) a completion is routed through the router")

        # (2c) local administration under --no-local-trust.
        check(call("GET", local("/api/v1/system")).status == 401,
              "(2c) the panel's API needs a key from this machine (the served panel cannot carry one)")
        check(call("GET", local("/api/v1/models"), key=INF).code == "insufficient_scope",
              "(2c) an inference key is narrowed from this machine")
        check(call("GET", local("/v1/models"), key=INF).status == 200, "(2c) /v1 works with an inference key")
        for method, path, body in (
            ("POST", "/api/v1/gateway/keys", {"name": "x", "scope": "inference"}),
            ("PUT", "/api/v1/gateway/storage", {"models_dir": str(imports)}),
            ("PUT", "/api/v1/gateway/config", {}),
        ):
            refused = call(method, local(path), key=ADM, body=body)
            check(refused.status == 403 and refused.code == "local_only",
                  f"(2c) {method} {path} from this machine with an admin key: local_only ({refused.status} {refused.code})")
        started = call("POST", local("/api/v1/models/import"), key=ADM, body={"path": str(original)})
        status = wait_for_job(local, started.json().get("job", -1), ADM)
        imported = status.get("model")
        check(status.get("state") == "succeeded", f"(2c) admin can import ({status})")
        gone = call("DELETE", local(f"/api/v1/models/{imported}?delete_file=true&confirm_imported_file=true"
                                    f"&expected_path={original}"), key=ADM)
        check(gone.status == 403 and gone.code == "imported_file_local_only" and original.is_file(),
              f"(2c) an imported original is not deleted over HTTP ({gone.status} {gone.code})")
        later = hermes(binary, home, "--json", "key", "create", "--name", "made-while-running")
        later_key = json.loads(later.stdout or "{}").get("key", "")
        check(later.returncode == 0 and bool(later_key), "(2c) `hermes key create` works while the gateway runs")
        check(call("GET", local("/v1/models"), key=later_key).status == 401,
              "(2c) ...and is not accepted until the gateway restarts")

    with Gateway(binary, home, PORT, ["127.0.0.1"], ["--no-local-trust"]):
        check(call("GET", f"http://127.0.0.1:{PORT}/v1/models", key=later_key).status == 200,
              "(2c) after a restart the CLI-made key is accepted")

    bare = work / "bare"
    bare.mkdir()
    try:
        refused = subprocess.run(
            [str(binary), "serve", "--port", str(KEYLESS_PORT), "--no-local-trust"],
            env=dict(os.environ, HERMES_GATEWAY_HOME=str(bare), NO_COLOR="1"),
            capture_output=True, text=True, timeout=60,
        )
        check(refused.returncode != 0, f"(2d) --no-local-trust without a key refuses to start (exit {refused.returncode})")
    except subprocess.TimeoutExpired:
        check(False, "(2d) --no-local-trust without a key started anyway")

    # ---- (3) Host and Origin on a keyless loopback gateway --------------------------
    keyless = work / "keyless"
    keyless.mkdir()
    with Gateway(binary, keyless, KEYLESS_PORT, ["127.0.0.1"]):
        p = KEYLESS_PORT
        url = f"http://127.0.0.1:{p}/api/v1/system"
        for host in (f"127.0.0.1:{p}", "127.0.0.1", f"localhost:{p}", "localhost", f"LOCALHOST:{p}",
                     f"localhost.:{p}", f"panel.localhost:{p}", f"[::1]:{p}", f"[::ffff:127.0.0.1]:{p}",
                     f"mybox:{p}", f"0.0.0.0:{p}"):
            got = call("GET", url, headers={"Host": host})
            check(got.status == 200, f"(3) Host {host!r}: served as this machine ({got.status})")
        status, _ = raw(p, "GET /api/v1/system HTTP/1.0\r\n\r\n")
        check(status == 200, f"(3) no Host at all (HTTP/1.0): served ({status})")

        for host in (f"attacker.example:{p}", "attacker.example", f"mybox.lan:{p}", f"mybox.local:{p}",
                     f"127.0.0.1.nip.io:{p}", f"localhost.attacker.example:{p}", f"evil@127.0.0.1:{p}",
                     f"localhost:{p}x", f"[::1]x:{p}", f"127.1:{p}"):
            got = call("GET", url, headers={"Host": host})
            check(got.status != 200 and (got.status == 400 or got.code == "host_not_allowed"),
                  f"(3) Host {host!r}: refused ({got.status} {got.code})")
        status, text = raw(p, f"GET /api/v1/system HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n"
                              f"Host: attacker.example:{p}\r\nConnection: close\r\n\r\n")
        check(status != 200, f"(3) two Host headers: refused ({status})")
        for header in ("Via", "X-Forwarded-For", "Forwarded", "CF-Connecting-IP"):
            got = call("GET", url, headers={header: "for=192.0.2.7" if header == "Forwarded" else "192.0.2.7"})
            check(got.status == 403 and got.code == "proxy_requires_key",
                  f"(3) {header} on a keyless gateway: proxy_requires_key ({got.status} {got.code})")

        # The rebinding shape: Origin and Host agree, but name the attacker.
        unload = f"http://127.0.0.1:{p}/api/v1/models/unload"
        rebound = call("POST", unload, body={}, headers={"Host": f"attacker.example:{p}",
                                                         "Origin": f"http://attacker.example:{p}"})
        check(rebound.status == 403 and rebound.code == "host_not_allowed",
              f"(3) DNS rebinding (Origin == Host == attacker): refused ({rebound.status} {rebound.code})")
        for host, origin in ((f"127.0.0.1:{p}", f"http://127.0.0.1:{p}"),
                             (f"localhost:{p}", f"http://localhost:{p}"),
                             (f"panel.localhost:{p}", f"http://panel.localhost:{p}")):
            same = call("POST", unload, body={}, headers={"Host": host, "Origin": origin})
            check(same.status != 403, f"(3) same-origin write via {host}: past both guards ({same.status} {same.code})")
        for host, origin in ((f"127.0.0.1:{p}", "https://attacker.example"),
                             (f"0.0.0.0:{p}", "https://attacker.example"),
                             (f"127.0.0.1:{p}", f"http://localhost:{p}"),
                             (f"127.0.0.1:{p}", "null")):
            cross = call("POST", unload, body={}, headers={"Host": host, "Origin": origin})
            check(cross.status == 403 and cross.code == "cross_origin_refused",
                  f"(3) write with Origin {origin!r} to Host {host!r}: cross_origin_refused ({cross.status} {cross.code})")
        status, text = raw(p, f"GET /api/v1/system HTTP/1.0\r\nHost: 127.0.0.1:{p}\r\n"
                              "Origin: https://attacker.example\r\n\r\n")
        head = text.split("\r\n\r\n", 1)[0].lower()
        check(status == 200 and "access-control-allow-origin" not in head,
              f"(3) no CORS header: a cross-origin page cannot read what a GET returns ({status})")

    finish("Same-machine Router, --no-local-trust, and Host/Origin forms")


if __name__ == "__main__":
    main()
