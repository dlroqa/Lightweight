"""Shared pieces of the key-permission end-to-end tests.

Nothing here talks to a mock: every request goes to a real `hermes serve`
started from the binary under test, on a real socket. A request is "remote"
when it is sent to the machine's own non-loopback address, which is how the
gateway sees a caller from another machine (the peer address is not
loopback), and "local" when it is sent to 127.0.0.1.

Only the standard library is used here, so the helpers run on any runner;
the OpenAI SDK is imported only by the test that plays the inference client.
"""

from __future__ import annotations

import json
import os
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

FAILURES: list[str] = []
REPORT: list[str] = []


def check(condition: bool, what: str) -> bool:
    """Record one assertion. Every check runs; the run fails at the end."""
    line = f"{'ok  ' if condition else 'FAIL'} {what}"
    print(line, flush=True)
    REPORT.append(line)
    if not condition:
        FAILURES.append(what)
    return condition


def finish(summary_title: str) -> None:
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as out:
            out.write(f"### {summary_title}\n\n```\n")
            out.write("\n".join(REPORT))
            out.write(f"\n```\n\n{len(REPORT) - len(FAILURES)} ok, {len(FAILURES)} failed\n\n")
    print(f"\n{len(REPORT) - len(FAILURES)} ok, {len(FAILURES)} failed")
    if FAILURES:
        print("failed:\n  " + "\n  ".join(FAILURES))
        sys.exit(1)


def external_address() -> str:
    """This machine's own non-loopback address.

    A UDP `connect` sends nothing; it only asks the kernel which local address
    would be used to reach the (documentation-range) destination.
    """
    probe = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        probe.connect(("192.0.2.1", 9))
        address = probe.getsockname()[0]
    finally:
        probe.close()
    if address.startswith("127."):
        raise SystemExit("this runner has no non-loopback IPv4 address to test remote access with")
    return address


class Response:
    def __init__(self, status: int, body: bytes):
        self.status = status
        self.body = body

    def json(self) -> dict:
        try:
            return json.loads(self.body or b"{}")
        except json.JSONDecodeError:
            return {}

    @property
    def code(self) -> str | None:
        error = self.json().get("error")
        return error.get("code") if isinstance(error, dict) else None


def call(
    method: str,
    url: str,
    key: str | None = None,
    body: object | None = None,
    headers: dict[str, str] | None = None,
    timeout: float = 30,
) -> Response:
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(url, data=data, method=method)
    if data is not None:
        request.add_header("Content-Type", "application/json")
    if key is not None:
        request.add_header("Authorization", f"Bearer {key}")
    for name, value in (headers or {}).items():
        request.add_header(name, value)
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return Response(response.status, response.read())
    except urllib.error.HTTPError as err:
        return Response(err.code, err.read())


def hermes(binary: Path, home: Path, *args: str, stdin: str | None = None) -> subprocess.CompletedProcess:
    env = dict(os.environ, HERMES_GATEWAY_HOME=str(home), NO_COLOR="1")
    return subprocess.run(
        [str(binary), *args],
        env=env,
        input=stdin if stdin is not None else "",
        capture_output=True,
        text=True,
        timeout=600,
    )


class Gateway:
    """A `hermes serve` for the length of a `with` block."""

    def __init__(self, binary: Path, home: Path, port: int, hosts: list[str], extra: list[str] | None = None):
        self.binary = binary
        self.home = home
        self.port = port
        self.hosts = hosts
        self.extra = extra or []
        self.process: subprocess.Popen | None = None
        self.log = home / f"serve-{port}.log"

    def __enter__(self) -> "Gateway":
        args = [str(self.binary), "serve", "--port", str(self.port)]
        for host in self.hosts:
            args += ["--host", host]
        args += self.extra
        env = dict(os.environ, HERMES_GATEWAY_HOME=str(self.home), NO_COLOR="1")
        self.out = open(self.log, "w", encoding="utf-8")
        self.process = subprocess.Popen(args, env=env, stdout=self.out, stderr=subprocess.STDOUT)
        deadline = time.time() + 60
        while time.time() < deadline:
            if self.process.poll() is not None:
                break
            try:
                if call("GET", self.local("/health"), timeout=2).status == 200:
                    return self
            except OSError:
                pass
            time.sleep(0.25)
        self.__exit__(None, None, None)
        print(self.log.read_text(encoding="utf-8", errors="replace"))
        raise SystemExit("the gateway did not become healthy")

    def __exit__(self, *_exc) -> None:
        if self.process and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=20)
            except subprocess.TimeoutExpired:
                self.process.kill()
        self.out.close()

    def local(self, path: str) -> str:
        return f"http://127.0.0.1:{self.port}{path}"


def wait_for_job(url_for, job: int, key: str | None, limit: float = 900) -> dict:
    """Poll a job until it ends; return its final status object."""
    deadline = time.time() + limit
    status: dict = {}
    while time.time() < deadline:
        response = call("GET", url_for(f"/api/v1/jobs/{job}"), key=key)
        status = response.json().get("status", {}) if response.status == 200 else {"state": f"http {response.status}"}
        if status.get("state") not in ("running", None):
            return status
        time.sleep(1)
    return {"state": "timed out", "last": status}


def write_fixture(path: Path, mib: int) -> None:
    """A small valid GGUF, from the workspace's own fixture writer."""
    subprocess.run(
        ["cargo", "run", "-q", "-p", "lightweight-gguf", "--features", "fixtures",
         "--example", "write_fixture", "--", str(path), str(mib)],
        check=True,
    )
