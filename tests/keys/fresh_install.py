"""A fresh installation, end to end, with an inference-only and an admin key.

What an operator does on a new machine, in order, against the real binary:

1. Lists keys on an empty installation and is told about both kinds.
2. Creates an inference-only key for an app and an administrative key for
   themselves, with `hermes key create --scope ...`.
3. Starts the gateway on loopback and on the machine's network address.
4. As the administrator, from the network: downloads a small pinned model
   (SmolLM2-135M, pinned by digest in the product's own catalog) and loads it
   (which also fetches the pinned engine).
5. As the inference client, from the network, with the real OpenAI SDK: lists
   models, gets a chat completion (plain and streamed) and a legacy completion;
   the SDK raises AuthenticationError for invalid and revoked keys, and a scope
   refusal is OpenAI's `permission_error` shape.
6. As the inference client: every model-management route is refused with 403
   `insufficient_scope` - download, import, load, unload, rename, delete (with
   every deletion flag set), key creation, storage and bind settings, jobs,
   logs - including with a forged local-control header, and the model's file
   and catalog entry are unchanged afterwards.
7. Missing, invalid and revoked keys get 401; the administrator cannot mint
   keys from the network (that stays machine-only).
8. As the administrator: deleting the loaded model is refused, unloading then
   deleting removes the file and the entry and nothing beside it. An imported
   original is never deleted from the network, with or without its own
   confirmation (403 `imported_file_local_only`); from this machine it needs
   that confirmation and is then deleted. A catalog-only removal keeps the
   file, from anywhere.

Along the way `/props` is checked: every caller gets the context, only
administrative access gets the model's path on disk.

Usage: fresh_install.py <hermes binary> <work dir>
"""

from __future__ import annotations

import json
import shutil
import sys
from pathlib import Path

from common import Gateway, call, check, external_address, finish, hermes, wait_for_job, write_fixture

PINNED = "smollm2-135m-instruct-q4_k_m"
PORT = 18631


def main() -> None:
    binary = Path(sys.argv[1]).resolve()
    work = Path(sys.argv[2]).resolve()
    home = work / "home"
    imports = work / "imports"
    shutil.rmtree(work, ignore_errors=True)
    home.mkdir(parents=True)
    imports.mkdir()
    address = external_address()
    print(f"remote requests go to {address}:{PORT}")

    # 1. An empty installation explains both kinds of key.
    empty = hermes(binary, home, "key", "list")
    check(empty.returncode == 0, "`hermes key list` works on a fresh installation")
    text = empty.stdout.lower()
    check("inference" in text and "admin" in text, "an empty key list names both kinds of key")
    helped = hermes(binary, home, "key", "create", "--help")
    check("inference" in helped.stdout.lower() and "admin" in helped.stdout.lower(),
          "`hermes key create --help` describes both scopes")

    # 2. The two keys, and a spare to revoke later.
    def create(name: str, scope: str | None) -> dict:
        args = ["--json", "key", "create", "--name", name]
        if scope:
            args += ["--scope", scope]
        made = hermes(binary, home, *args)
        check(made.returncode == 0, f"`hermes key create --name {name}` succeeds")
        return json.loads(made.stdout or "{}")

    inference = create("chat-app", "inference")
    admin = create("operator", "admin")
    spare = create("spare", None)
    check(inference.get("scope") == "inference", "the inference key is created inference-only")
    check(admin.get("scope") == "admin", "the admin key is created administrative")
    check(spare.get("scope") == "inference", "a key created without --scope is inference-only")
    listed = hermes(binary, home, "key", "list").stdout
    check("chat-app" in listed and "operator" in listed, "both keys are listed")

    I, A, S = inference.get("key", ""), admin.get("key", ""), spare.get("key", "")

    with Gateway(binary, home, PORT, ["127.0.0.1", address]) as gateway:
        remote = lambda path: f"http://{address}:{PORT}{path}"  # noqa: E731
        local = gateway.local

        # Who is refused before anything else.
        check(call("GET", remote("/v1/models")).status == 401, "no key: refused from the network")
        check(call("GET", remote("/v1/models"), key="sk-lw-not-a-key").status == 401, "an invalid key is refused")
        check(call("GET", remote("/v1/models"), key=S).status == 200, "the spare key works before it is revoked")

        # 4. The administrator adds a model from the network.
        started = call("POST", remote("/api/v1/models/download"), key=A, body={"id": PINNED})
        check(started.status == 202, f"admin: download accepted ({started.status})")
        status = wait_for_job(remote, started.json().get("job", -1), A)
        check(status.get("state") == "succeeded", f"admin: download finished ({status})")
        models = call("GET", remote("/api/v1/models"), key=A).json().get("data", [])
        row = next((m for m in models if m.get("id") == PINNED), {})
        model_path = Path(row.get("path", "/nonexistent"))
        check(model_path.is_file(), "the downloaded model's file is on disk")
        sentinel = model_path.parent / "unrelated-notes.txt"
        sentinel.write_text("not a model")

        started = call("POST", remote(f"/api/v1/models/{PINNED}/load"), key=A, body={"ctx": 2048})
        check(started.status == 202, f"admin: load accepted ({started.status})")
        status = wait_for_job(remote, started.json().get("job", -1), A)
        check(status.get("state") == "succeeded", f"admin: load finished ({status})")

        # 5. The inference client, with the real OpenAI SDK.
        try:
            from openai import OpenAI

            client = OpenAI(base_url=remote("/v1"), api_key=I)
            names = [m.id for m in client.models.list().data]
            check(any(PINNED in name for name in names), f"inference key: models listed ({names})")
            reply = client.chat.completions.create(
                model=names[0] if names else PINNED,
                messages=[{"role": "user", "content": "Say hello."}],
                max_tokens=8,
            )
            check(bool(reply.choices) and reply.choices[0].message is not None,
                  "inference key: a chat completion is answered")
            # Streamed, as most chat front ends ask for it.
            chunks = list(client.chat.completions.create(
                model=names[0] if names else PINNED,
                messages=[{"role": "user", "content": "Say hello."}],
                max_tokens=8,
                stream=True,
            ))
            finished = any(c.choices and c.choices[0].finish_reason for c in chunks)
            check(len(chunks) > 0 and finished,
                  f"inference key: a streamed chat completion is answered ({len(chunks)} chunks)")
            # The legacy completions endpoint, which older OpenAI-compatible tools use.
            legacy = client.completions.create(model=names[0] if names else PINNED, prompt="Hello", max_tokens=4)
            check(bool(legacy.choices), "inference key: a legacy completion is answered")
        except Exception as err:  # the check is the point; the type is not
            check(False, f"inference key: OpenAI SDK request failed: {err!r}")

        # How the SDK surfaces a refusal: an invalid key is an AuthenticationError
        # (401), which clients turn into "check your key".
        try:
            import openai

            try:
                OpenAI(base_url=remote("/v1"), api_key="sk-lw-not-a-key").models.list()
                check(False, "SDK with an invalid key: no error raised")
            except openai.AuthenticationError:
                check(True, "SDK with an invalid key: AuthenticationError (401)")
        except Exception as err:
            check(False, f"SDK with an invalid key: unexpected {err!r}")

        # A scope refusal is a 403 in OpenAI's own error shape, so OpenAI clients
        # report it as a permission problem rather than a bad key.
        scoped = call("GET", remote("/api/v1/models"), key=I)
        error = scoped.json().get("error") or {}
        check(scoped.status == 403 and error.get("type") == "permission_error"
              and error.get("code") == "insufficient_scope" and "admin" in error.get("message", "").lower(),
              f"inference key on an admin route: 403 permission_error insufficient_scope ({scoped.status} {error})")

        # `/props`: what a llama.cpp-style client reads to size its prompts. The
        # context answers for everyone; the path on disk only for administration.
        for who, key in (("inference key", I), ("no key", None)):
            props = call("GET", remote("/props"), key=key)
            body = props.json()
            n_ctx = (body.get("default_generation_settings") or {}).get("n_ctx")
            check(props.status == 200 and isinstance(n_ctx, int) and n_ctx > 0,
                  f"{who}: /props still gives the context ({props.status} n_ctx={n_ctx})")
            check("model_path" not in body and "hermes" not in body,
                  f"{who}: /props does not reveal the model's path ({sorted(body)})")
        admin_props = call("GET", remote("/props"), key=A).json()
        check(admin_props.get("model_path") == str(model_path),
              f"admin key: /props names the model's path ({admin_props.get('model_path')})")

        # 6. Everything administrative is refused to the inference key.
        fixture = imports / "mine.gguf"
        write_fixture(fixture, 2)
        refused = [
            ("POST", "/api/v1/models/download", {"id": PINNED}),
            ("POST", "/api/v1/models/import", {"path": str(fixture)}),
            ("POST", f"/api/v1/models/{PINNED}/load", {}),
            ("POST", "/api/v1/models/unload", {}),
            ("PATCH", f"/api/v1/models/{PINNED}", {"alias": "Hijacked"}),
            ("DELETE", f"/api/v1/models/{PINNED}", None),
            ("DELETE", f"/api/v1/models/{PINNED}?delete_file=true", None),
            ("DELETE", f"/api/v1/models/{PINNED}?delete_file=true&confirm_imported_file=true"
                       f"&expected_path={model_path}", None),
            ("GET", "/api/v1/models", None),
            ("GET", "/api/v1/jobs", None),
            ("GET", "/api/v1/logs", None),
            ("GET", "/api/v1/gateway", None),
            ("POST", "/api/v1/gateway/keys", {"name": "escalate", "scope": "admin"}),
            ("PUT", "/api/v1/gateway/storage", {"models_dir": str(imports)}),
            ("PUT", "/api/v1/gateway/config", {}),
        ]
        for method, path, body in refused:
            got = call(method, remote(path), key=I, body=body)
            check(got.status == 403 and got.code == "insufficient_scope",
                  f"inference key: {method} {path.split('?')[0]} refused ({got.status} {got.code})")
        forged = call("DELETE", remote(f"/api/v1/models/{PINNED}?delete_file=true"), key=I,
                      headers={"x-lightweight-local-control": "1", "CF-Connecting-IP": "127.0.0.1",
                               "X-Forwarded-For": "127.0.0.1"})
        check(forged.status == 403, f"inference key with forged local headers: delete refused ({forged.status})")
        check(model_path.is_file(), "after every refused request the model file is still there")
        after = call("GET", remote("/api/v1/models"), key=A).json().get("data", [])
        row = next((m for m in after if m.get("id") == PINNED), {})
        check(row.get("state") == "loaded" and row.get("alias") is None,
              "after every refused request the catalog entry is unchanged and still loaded")

        # 7. Revocation, and keys stay machine-only.
        revoked = call("DELETE", local(f"/api/v1/gateway/keys/{spare.get('id')}"))
        check(revoked.status == 200, "the spare key is revoked from this machine")
        check(call("GET", remote("/v1/models"), key=S).status == 401, "a revoked key is refused at once")
        try:
            import openai
            from openai import OpenAI

            try:
                OpenAI(base_url=remote("/v1"), api_key=S).chat.completions.create(
                    model=PINNED, messages=[{"role": "user", "content": "hi"}], max_tokens=2)
                check(False, "SDK with a revoked key: no error raised")
            except openai.AuthenticationError:
                check(True, "SDK with a revoked key: AuthenticationError (401)")
        except Exception as err:
            check(False, f"SDK with a revoked key: unexpected {err!r}")
        check(call("POST", remote("/v1/chat/completions"),
                   body={"model": PINNED, "messages": [{"role": "user", "content": "hi"}]}).status == 401,
              "no key: chat refused from the network")
        minted = call("POST", remote("/api/v1/gateway/keys"), key=A, body={"name": "x", "scope": "admin"})
        check(minted.status == 403 and minted.code == "local_only",
              f"admin key: minting keys from the network is refused ({minted.status} {minted.code})")

        # 8. The administrator deletes models.
        busy = call("DELETE", remote(f"/api/v1/models/{PINNED}?delete_file=true"), key=A)
        check(busy.status == 400 and busy.code == "model_in_use", f"admin: the loaded model is not deleted ({busy.code})")
        check(model_path.is_file(), "the loaded model's file is untouched")
        check(call("POST", remote("/api/v1/models/unload"), key=A, body={}).status == 200, "admin: unload")
        gone = call("DELETE", remote(f"/api/v1/models/{PINNED}?delete_file=true&expected_path={model_path}"), key=A)
        report = gone.json()
        check(gone.status == 200 and report.get("file") == "deleted", f"admin: model deleted ({gone.status} {report})")
        check(not model_path.exists(), "the downloaded model's file is gone from disk")
        check(sentinel.is_file(), "an unrelated file beside it is untouched")
        ids = [m.get("id") for m in call("GET", remote("/api/v1/models"), key=A).json().get("data", [])]
        check(PINNED not in ids, "the catalog entry is gone")

        neighbour = imports / "keep-me.txt"
        neighbour.write_text("the user's other file")
        started = call("POST", remote("/api/v1/models/import"), key=A, body={"path": str(fixture)})
        status = wait_for_job(remote, started.json().get("job", -1), A)
        imported_id = status.get("model")
        check(status.get("state") == "succeeded" and bool(imported_id), f"admin: import ({status})")
        # From the network, an imported original is never deleted: not without
        # its confirmation, not with it, not with the forwarding headers a
        # client might hope would make it look local.
        for flags in ("delete_file=true", "delete_file=true&confirm_imported_file=true"):
            far = call("DELETE", remote(f"/api/v1/models/{imported_id}?{flags}&expected_path={fixture}"), key=A,
                       headers={"CF-Connecting-IP": "127.0.0.1", "X-Forwarded-For": "127.0.0.1"})
            message = (far.json().get("error") or {}).get("message", "")
            check(far.status == 403 and far.code == "imported_file_local_only" and fixture.is_file(),
                  f"admin from the network ({flags}): the imported original is not deleted ({far.status} {far.code})")
            check("machine running the gateway" in message and "remove it from the list" in message,
                  f"the refusal says where it can be done and what can be done instead ({message!r})")
        listed = [m.get("id") for m in call("GET", remote("/api/v1/models"), key=A).json().get("data", [])]
        check(imported_id in listed, "after the refusals the imported model is still listed")

        # From this machine: still its own confirmation first, then deleted.
        unconfirmed = call("DELETE", local(f"/api/v1/models/{imported_id}?delete_file=true"))
        check(unconfirmed.code == "imported_file_confirmation_required" and fixture.is_file(),
              "this machine: an imported original is not deleted without its own confirmation")
        confirmed = call("DELETE", local(f"/api/v1/models/{imported_id}?delete_file=true&confirm_imported_file=true"
                                         f"&expected_path={fixture}"))
        check(confirmed.status == 200 and confirmed.json().get("file") == "deleted" and not fixture.exists(),
              "this machine: with confirmation the imported original is deleted")
        check(neighbour.is_file() and imports.is_dir(), "the import folder and the user's other file are untouched")

        kept = imports / "kept.gguf"
        write_fixture(kept, 3)
        started = call("POST", remote("/api/v1/models/import"), key=A, body={"path": str(kept)})
        status = wait_for_job(remote, started.json().get("job", -1), A)
        listed_only = call("DELETE", remote(f"/api/v1/models/{status.get('model')}"), key=A).json()
        check(listed_only.get("file") == "kept" and listed_only.get("operation") == "catalog_only" and kept.is_file(),
              f"admin: removing from the list only keeps the file ({listed_only})")

    finish("Fresh install: inference-only and admin keys")


if __name__ == "__main__":
    main()
