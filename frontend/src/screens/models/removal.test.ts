// The delete-model rules, tested without a browser (`npm run test`). Rows are
// shaped as `GET /api/v1/models` serializes them.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { CatalogRow, Job } from "../../api/types.ts";
import {
  displayName,
  failureLead,
  IMPORTED_LOCAL_ONLY,
  isDownloaded,
  PARTIAL_REMOVAL,
  removalOutcome,
  removalPlan,
  runningOperation,
} from "./removal.ts";

const base: CatalogRow = {
  id: "ii-search-4b.q8_0",
  alias: "Spark",
  name: "II Search 4B",
  path: "/var/lib/op/.local/share/lightweight/models/ii-search-4b.q8_0.gguf",
  bytes: 4_692_000_000,
  sha256: "0".repeat(64),
  architecture: "qwen3",
  supported: true,
  added_at: 0,
  state: "available",
  verified: true,
  integrity_label: "verified (published digest)",
  source: { kind: "link", url: "https://example.invalid/m.gguf" },
};
const imported: CatalogRow = {
  ...base,
  alias: null,
  name: "Mine",
  path: "/mnt/models/mine.gguf",
  source: { kind: "import", original_path: "/mnt/models/mine.gguf" },
};
const job = (kind: string, state: "running" | "succeeded" = "running"): Job => ({
  id: 1,
  kind,
  started_at: 0,
  status: state === "running" ? { state, of: kind } : { state, model: null },
});

describe("where a model's file came from", () => {
  it("a link or pinned download is Lightweight's own copy", () => {
    assert.equal(isDownloaded(base), true);
    assert.equal(isDownloaded({ source: { kind: "manifest", manifest_id: "x", url: "u" } }), true);
  });
  it("an import is the user's original, and so is a row from a gateway that does not say", () => {
    assert.equal(isDownloaded(imported), false);
    assert.equal(isDownloaded({}), false);
  });
  it("the alias leads the name", () => {
    assert.equal(displayName(base), "Spark");
    assert.equal(displayName(imported), "Mine");
  });
});

describe("deleting a downloaded model", () => {
  const plan = removalPlan(base, []);
  it("names the model, says the file is permanently deleted from disk, and shows it", () => {
    assert.equal(plan.title, "Delete “Spark”?");
    assert.equal(plan.warning, null);
    assert.equal(plan.confirm, "Delete model and file");
    assert.equal(plan.pathLabel, "File to delete");
    assert.equal(plan.pathDeleted, true);
    assert.equal(plan.path, base.path);
    assert.match(plan.consequences.join(" "), /permanently deleted from disk/);
    assert.match(plan.consequences.join(" "), /4\.37 GB/);
    assert.match(plan.consequences.join(" "), /no longer be able to use the name “Spark”/);
    assert.equal(plan.blocked, null);
  });
  it("asks for the file to be deleted, at the path shown, without the imported-file confirmation", () => {
    assert.deepEqual(plan.request, { deleteFile: true, confirmImportedFile: false, expectedPath: base.path });
  });
});

describe("deleting an imported model", () => {
  const plan = removalPlan(imported, []);
  it("warns, apart from everything else, that the user's own original goes and no copy exists", () => {
    assert.equal(plan.title, "Delete “Mine”?");
    assert.match(plan.warning ?? "", /your own original file/);
    assert.match(plan.warning ?? "", /did not make a copy/);
    assert.match(plan.warning ?? "", /deletes that file from disk/);
    assert.equal(plan.confirm, "Delete model and original file");
    assert.equal(plan.pathLabel, "Your original file — will be deleted");
    assert.match(plan.consequences.join(" "), /permanently deleted from disk/);
    assert.match(plan.consequences.join(" "), /Remove from list…/);
    assert.doesNotMatch(plan.consequences.join(" "), /API clients/);
  });
  it("is the only plan that sends the imported-file confirmation", () => {
    assert.deepEqual(plan.request, { deleteFile: true, confirmImportedFile: true, expectedPath: imported.path });
    assert.equal(removalPlan(imported, [], "list-only").request.confirmImportedFile, false);
    assert.equal(removalPlan(base, []).request.confirmImportedFile, false);
  });
});

describe("deleting an imported original from another computer", () => {
  const here = { onGatewayMachine: true };
  const elsewhere = { onGatewayMachine: false };
  it("always says it can only be done on the computer running the Gateway", () => {
    assert.match(removalPlan(imported, [], "delete", here).consequences.join(" "), /only be deleted on the computer running the Gateway/);
    assert.doesNotMatch(removalPlan(base, [], "delete", here).consequences.join(" "), /computer running the Gateway/);
  });
  it("says a network address, a tunnel or a proxy counts as another computer, whatever the key", () => {
    const said = removalPlan(imported, [], "delete", here).consequences.join(" ");
    assert.match(said, /network \(LAN\) address/);
    assert.match(said, /tunnel or proxy/);
    assert.match(said, /whatever key is used/);
  });
  it("tells a page elsewhere how to delete it on the Gateway's computer, headless included", () => {
    assert.match(IMPORTED_LOCAL_ONLY, /hermes models remove <id> --delete/);
    assert.match(IMPORTED_LOCAL_ONLY, /SSH/);
    assert.match(IMPORTED_LOCAL_ONLY, /tunnel or proxy/);
  });
  it("from a page on this computer, nothing is blocked", () => {
    assert.equal(removalPlan(imported, [], "delete", here).blocked, null);
    assert.equal(removalPlan(imported, []).blocked, null, "the default is the desktop app's case");
  });
  it("from a page elsewhere, the button stays disabled and points at Remove from list", () => {
    const plan = removalPlan(imported, [], "delete", elsewhere);
    assert.equal(plan.blocked, IMPORTED_LOCAL_ONLY);
    assert.match(plan.blocked ?? "", /Remove from list…/);
    // What would be asked is unchanged, so the Gateway, not the page, decides.
    assert.deepEqual(plan.request, { deleteFile: true, confirmImportedFile: true, expectedPath: imported.path });
  });
  it("from a page elsewhere, a downloaded file, a list-only removal and a missing file are not blocked", () => {
    assert.equal(removalPlan(base, [], "delete", elsewhere).blocked, null);
    assert.equal(removalPlan(imported, [], "list-only", elsewhere).blocked, null);
    assert.equal(removalPlan({ ...imported, state: "missing" }, [], "delete", elsewhere).blocked, null);
  });
  it("the Gateway's refusal, if the page guessed wrong, still reads as nothing removed", () => {
    assert.equal(failureLead({ status: 403, code: "imported_file_local_only" }, imported), "Nothing was removed.");
  });
});

describe("deleting a model whose file is not found", () => {
  for (const row of [base, imported]) {
    const plan = removalPlan({ ...row, state: "missing" }, []);
    it(`removes only the list entry and says so (${row.name})`, () => {
      assert.equal(plan.confirm, "Remove from list");
      assert.equal(plan.pathLabel, "Recorded location (no file found)");
      assert.equal(plan.pathDeleted, false);
      assert.equal(plan.warning, null);
      assert.match(plan.consequences.join(" "), /No model file was found/);
      assert.match(plan.consequences.join(" "), /only the list entry/);
      assert.equal(plan.request.deleteFile, false);
    });
  }
});

describe("removing a model from the list only", () => {
  for (const row of [base, imported]) {
    const plan = removalPlan(row, [], "list-only");
    it(`keeps the file, says nothing is deleted from disk, and never reads as a deletion (${row.name})`, () => {
      assert.equal(plan.title, `Remove “${displayName(row)}” from the list?`);
      assert.equal(plan.confirm, "Remove from list");
      assert.equal(plan.pathLabel, "File (kept)");
      assert.equal(plan.pathDeleted, false);
      assert.equal(plan.warning, null);
      assert.match(plan.consequences.join(" "), /stays where it is/);
      assert.match(plan.consequences.join(" "), /Nothing is deleted from disk/);
      assert.doesNotMatch(plan.consequences.join(" "), /permanently/);
      assert.deepEqual(plan.request, { deleteFile: false, confirmImportedFile: false, expectedPath: row.path });
    });
  }
});

describe("what must happen before a removal", () => {
  it("a loaded model must be unloaded first, by the user, for either operation", () => {
    const plan = removalPlan({ ...base, state: "loaded" }, []);
    assert.equal(plan.loaded, true);
    assert.match(plan.blocked ?? "", /is loaded\. Unload it in Model settings first/);
    assert.match(removalPlan({ ...base, state: "loaded" }, [], "list-only").blocked ?? "", /then remove it from the list/);
  });
  it("a running download, import or load blocks; anything else does not", () => {
    assert.match(runningOperation([job("download")]) ?? "", /downloading/);
    assert.match(runningOperation([job("import")]) ?? "", /imported/);
    assert.match(runningOperation([job("load")]) ?? "", /loaded/);
    assert.equal(runningOperation([job("benchmark")]), null);
    assert.equal(runningOperation([job("download", "succeeded")]), null);
    assert.match(removalPlan(base, [job("download")]).blocked ?? "", /Wait for it to finish/);
    assert.match(removalPlan(base, [job("download")], "list-only").blocked ?? "", /Wait for it to finish/);
  });
});

describe("what is said afterwards", () => {
  it("reports exactly what the gateway did with the file", () => {
    assert.equal(
      removalOutcome(base, { removed: base.id, file_deleted: true, file: "deleted", path: base.path, imported: false, operation: "delete" }),
      "Deleted “Spark” and its downloaded file.",
    );
    assert.equal(
      removalOutcome(imported, { removed: imported.id, file_deleted: true, file: "deleted", path: imported.path, imported: true, operation: "delete" }),
      "Deleted “Mine” and your original file at /mnt/models/mine.gguf.",
    );
    assert.equal(
      removalOutcome(imported, { removed: imported.id, file_deleted: false, file: "kept", path: imported.path, operation: "catalog_only" }),
      "Removed “Mine” from your models. Its file was kept at /mnt/models/mine.gguf; nothing was deleted from disk.",
    );
    assert.match(removalOutcome(base, { removed: base.id, file_deleted: false, file: "already_missing" }), /already gone/);
    assert.match(
      removalOutcome({ ...base, state: "missing" }, { removed: base.id, file_deleted: false, file: "kept", operation: "catalog_only" }),
      /No file was found, so nothing was deleted from disk/,
    );
  });
  it("never reports a kept file as deleted", () => {
    for (const row of [base, imported]) {
      const said = removalOutcome(row, { removed: row.id, file_deleted: false, file: "kept", path: row.path, operation: "catalog_only" });
      assert.doesNotMatch(said, /^Deleted/);
    }
  });
  it("reads an older gateway's answer too", () => {
    assert.match(removalOutcome(base, { removed: base.id, file_deleted: true }), /^Deleted/);
    assert.match(removalOutcome(imported, { removed: imported.id, file_deleted: false }), /kept at \/mnt/);
  });
});

describe("what is said about a failure", () => {
  it("says nothing was removed only when the gateway refused before changing anything", () => {
    for (const code of [
      "imported_file_confirmation_required",
      "model_path_changed",
      "model_file_not_regular",
      "model_file_replaced",
      "model_file_shared",
      "model_in_use",
    ]) {
      assert.equal(failureLead({ status: 400, code }, base), "Nothing was removed.", code);
    }
    assert.equal(failureLead({ status: 429, code: "model_operation_in_progress" }, base), "Nothing was removed.");
    assert.equal(failureLead({ status: 500, code: "model_file_not_deleted" }, base), "Nothing was removed.");
  });
  it("never claims nothing changed when the answer was lost or unexplained", () => {
    assert.equal(failureLead({ status: 0, code: "network" }, base), null);
    assert.equal(failureLead({ status: 502, code: "bad_gateway" }, base), null);
  });
  it("says the file was deleted but the entry remains, and to remove it again", () => {
    const lead = failureLead({ status: 500, code: PARTIAL_REMOVAL }, base) ?? "";
    assert.match(lead, /file was deleted from disk/);
    assert.match(lead, /still listed/);
    assert.match(lead, /Remove it again to finish/);
    assert.doesNotMatch(lead, /Nothing was removed/);
  });
});
