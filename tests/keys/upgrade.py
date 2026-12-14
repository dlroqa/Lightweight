"""An installation made by v0.9.0, upgraded to this build.

The question this answers: what happens to keys an operator already has?

1. v0.9.0 (the published release binary, checked against its SHA256SUMS by the
   workflow) creates a named key and imports a model, exactly as a v0.9.0 user
   would have.
2. This build reads the same data directory. The old key is listed as
   "admin (legacy)": it keeps the full access it had (no silent loss) and gains
   nothing it did not have (keys, bind and storage stay machine-only). Listing
   and serving do not rewrite the key file.
3. From the network the legacy key can still manage models and still infer; a
   static `--api-key` keeps full access too. It cannot delete the file v0.9.0
   imported (an imported original is deleted only from this machine), which
   v0.9.0 could not do from anywhere either.
4. The operator narrows the legacy key to inference from this machine; from
   then on model management is refused to it and inference still works. A new
   admin key can be created alongside.
5. `hermes models remove <id>` with no flags still only removes the entry, as
   it did in v0.9.0, and says the file was kept.
6. Downgrade: v0.9.0 can still read the upgraded key file (it ignores the
   scope field) - which also means it treats every key as full access, as the
   documentation warns.
7. Round trip: v0.9.0 rewrites the file (a create and a revoke), stripping
   every record's scope; upgraded again, this build restores each chosen scope
   from the top-level mirror, so inference keys stay inference-only, and a key
   v0.9.0 created reads as legacy (admin), which is what it was made as.

Usage: upgrade.py <v0.9.0 hermes> <new hermes> <work dir>
"""

from __future__ import annotations

import json
import shutil
import sys
from pathlib import Path

from common import Gateway, call, check, external_address, finish, hermes, write_fixture

PORT = 18641
STATIC = "static-operator-key-for-the-upgrade-test"


def main() -> None:
    old = Path(sys.argv[1]).resolve()
    new = Path(sys.argv[2]).resolve()
    work = Path(sys.argv[3]).resolve()
    home = work / "home"
    imports = work / "imports"
    shutil.rmtree(work, ignore_errors=True)
    home.mkdir(parents=True)
    imports.mkdir()
    address = external_address()

    version = hermes(old, home, "--version")
    check("0.9.0" in version.stdout, f"the old binary is v0.9.0 ({version.stdout.strip()})")

    # 1. What a v0.9.0 user had.
    made = hermes(old, home, "--json", "key", "create", "--name", "harness")
    check(made.returncode == 0, "v0.9.0 creates a named key")
    legacy = json.loads(made.stdout or "{}")
    L = legacy.get("key", "")
    fixture = imports / "model.gguf"
    write_fixture(fixture, 2)
    imported = hermes(old, home, "models", "import", str(fixture))
    check(imported.returncode == 0, "v0.9.0 imports a model")
    models = json.loads(hermes(old, home, "--json", "models", "list").stdout or "[]")
    model_id = models[0]["id"] if models else "missing"
    keys_file = next(home.rglob("api-keys.json"), None)
    check(keys_file is not None, "v0.9.0 wrote an api-keys.json")
    before = keys_file.read_bytes() if keys_file else b""
    check(b'"scope"' not in before, "a v0.9.0 key file has no scope field")

    # 2. This build reads it.
    listed = hermes(new, home, "key", "list")
    check(listed.returncode == 0 and "legacy" in listed.stdout.lower(),
          f"the upgraded CLI lists the old key as legacy:\n{listed.stdout}")
    as_json = json.loads(hermes(new, home, "--json", "key", "list").stdout or "[]")
    record = next((k for k in as_json if k.get("id") == legacy.get("id")), {})
    check(record.get("legacy") is True or "scope" not in record,
          f"the old key reads as legacy in --json ({record})")

    with Gateway(new, home, PORT, ["127.0.0.1", address], ["--api-key", STATIC]) as gateway:
        remote = lambda path: f"http://{address}:{PORT}{path}"  # noqa: E731
        local = gateway.local

        views = call("GET", local("/api/v1/gateway/keys")).json().get("data", [])
        view = next((k for k in views if k.get("id") == legacy.get("id")), {})
        check(view.get("scope") == "admin" and view.get("legacy") is True,
              f"the panel's key list shows the old key as admin, legacy ({view})")

        # 3. Nothing was taken away.
        check(call("GET", remote("/v1/models"), key=L).status == 200, "legacy key: inference API still works")
        check(call("GET", remote("/api/v1/models"), key=L).status == 200, "legacy key: still manages models")
        renamed = call("PATCH", remote(f"/api/v1/models/{model_id}"), key=L, body={"alias": "Legacy"})
        check(renamed.status == 200, f"legacy key: can still rename a model ({renamed.status})")
        check(call("GET", remote("/api/v1/models"), key=STATIC).status == 200, "static --api-key: still manages models")
        # ... and nothing was added.
        far = call("DELETE", remote(f"/api/v1/models/{model_id}?delete_file=true&confirm_imported_file=true"), key=L)
        check(far.status == 403 and far.code == "imported_file_local_only" and fixture.is_file(),
              f"legacy key: the file v0.9.0 imported is not deleted from the network ({far.status} {far.code})")
        minted = call("POST", remote("/api/v1/gateway/keys"), key=L, body={"name": "x"})
        check(minted.status == 403 and minted.code == "local_only",
              f"legacy key: still cannot mint keys from the network ({minted.code})")
        check(keys_file.read_bytes() == before, "listing and serving did not rewrite the key file")

        # 4. The operator narrows it.
        narrowed = call("PUT", local(f"/api/v1/gateway/keys/{legacy.get('id')}/scope"), body={"scope": "inference"})
        check(narrowed.status == 200, f"the old key is narrowed to inference from this machine ({narrowed.status})")
        refused = call("PATCH", remote(f"/api/v1/models/{model_id}"), key=L, body={"alias": "Again"})
        check(refused.status == 403 and refused.code == "insufficient_scope",
              f"narrowed key: model management now refused ({refused.status} {refused.code})")
        deleted = call("DELETE", remote(f"/api/v1/models/{model_id}?delete_file=true&confirm_imported_file=true"), key=L)
        check(deleted.status == 403 and fixture.is_file(), "narrowed key: deletion refused and the file is still there")
        check(call("GET", remote("/v1/models"), key=L).status == 200, "narrowed key: inference API still works")
        remote_narrow = call("PUT", remote(f"/api/v1/gateway/keys/{legacy.get('id')}/scope"), key=STATIC,
                             body={"scope": "admin"})
        check(remote_narrow.status == 403, "a scope cannot be changed from the network, even by an admin key")
        created = call("POST", local("/api/v1/gateway/keys"), body={"name": "new-admin", "scope": "admin"})
        check(created.status == 201 and created.json().get("scope") == "admin", "a new admin key is created locally")
        new_admin = created.json().get("key", "")
        check(call("GET", remote("/api/v1/models"), key=new_admin).status == 200, "the new admin key manages models")
        after = keys_file.read_text()
        check('"scope": "inference"' in after, "the narrowed key's scope is persisted")

        # 5. The CLI's no-flag removal is still catalog-only.
        removed = hermes(new, home, "models", "remove", model_id)
        check(removed.returncode == 0 and fixture.is_file(),
              f"`hermes models remove` with no flags keeps the file:\n{removed.stdout}{removed.stderr}")
        check("kept" in (removed.stdout + removed.stderr).lower(), "and says the file was kept")

    # 6. Downgrade.
    back = hermes(old, home, "key", "list")
    check(back.returncode == 0 and "harness" in back.stdout,
          "v0.9.0 still reads the upgraded key file (and ignores scopes, as documented)")

    # 7. Downgrade and upgrade again. v0.9.0 drops every record's `scope` when
    #    it rewrites the file; this build must restore each chosen scope from
    #    the top-level mirror (which v0.9.0 carries through untouched), so an
    #    inference-only key never comes back as a legacy - administrative - key.
    chat = hermes(new, home, "--json", "key", "create", "--name", "round-trip-chat", "--scope", "inference")
    check(chat.returncode == 0, f"this build creates an inference key before the downgrade:\n{chat.stderr}")
    chat_id = json.loads(chat.stdout or "{}").get("id", "missing")
    ops = hermes(new, home, "--json", "key", "create", "--name", "round-trip-ops", "--scope", "admin")
    check(ops.returncode == 0, "this build creates an admin key before the downgrade")
    ops_id = json.loads(ops.stdout or "{}").get("id", "missing")
    mirrored = json.loads(keys_file.read_text())
    check(mirrored.get("scopes", {}).get(chat_id) == "inference"
          and mirrored.get("scopes", {}).get(ops_id) == "admin",
          f"each chosen scope is mirrored at the top level ({mirrored.get('scopes')})")

    throwaway = hermes(old, home, "--json", "key", "create", "--name", "made-while-downgraded")
    check(throwaway.returncode == 0, f"v0.9.0 creates a key in the upgraded file:\n{throwaway.stderr}")
    throwaway_id = json.loads(throwaway.stdout or "{}").get("id", "missing")
    revoked = hermes(old, home, "key", "revoke", ops_id)
    check(revoked.returncode == 0, f"v0.9.0 revokes a key in the upgraded file:\n{revoked.stderr}")
    rewritten = json.loads(keys_file.read_text())
    check(all("scope" not in record for record in rewritten.get("keys", [])),
          "v0.9.0's rewrite stripped every record's scope (the hazard this guards against)")
    check(rewritten.get("scopes", {}).get(chat_id) == "inference",
          "v0.9.0's rewrite carried the top-level scope mirror through")
    old_list = hermes(old, home, "key", "list")
    check(old_list.returncode == 0 and "round-trip-chat" in old_list.stdout,
          "v0.9.0 still lists every key after its own rewrite")

    upgraded = json.loads(hermes(new, home, "--json", "key", "list").stdout or "[]")
    by_id = {record.get("id"): record for record in upgraded}
    restored = by_id.get(chat_id, {})
    check(restored.get("scope") == "inference" and restored.get("legacy") is False,
          f"after upgrading again, the inference key is still inference-only, not legacy admin ({restored})")
    narrowed_back = by_id.get(legacy.get("id"), {})
    check(narrowed_back.get("scope") == "inference" and narrowed_back.get("legacy") is False,
          f"the key narrowed before the downgrade stays narrowed ({narrowed_back})")
    check(ops_id not in by_id, "the key v0.9.0 revoked stays revoked")
    made_old = by_id.get(throwaway_id, {})
    check(made_old.get("scope") == "admin" and made_old.get("legacy") is True,
          f"a key v0.9.0 created reads as admin (legacy), as it was made ({made_old})")

    finish("Upgrade from v0.9.0: existing keys")


if __name__ == "__main__":
    main()
