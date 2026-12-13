// The delete-model rules, tested without a browser (`npm run test`). Rows are
// shaped as `GET /api/v1/models` serializes them.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { CatalogRow, Job } from "../../api/types.ts";
import { displayName, isDownloaded, removalOutcome, removalPlan, runningOperation } from "./removal.ts";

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

describe("which files are Lightweight's to delete", () => {
  it("a link or pinned download is", () => {
    assert.equal(isDownloaded(base), true);
    assert.equal(isDownloaded({ source: { kind: "manifest", manifest_id: "x", url: "u" } }), true);
  });
  it("an import is not, and neither is a row from a gateway that does not say", () => {
    assert.equal(isDownloaded(imported), false);
    assert.equal(isDownloaded({}), false);
  });
  it("the alias leads the name", () => {
    assert.equal(displayName(base), "Spark");
    assert.equal(displayName(imported), "Mine");
  });
});

describe("the confirmation for a downloaded model", () => {
  const plan = removalPlan(base, []);
  it("names the model, deletes the file and says so", () => {
    assert.equal(plan.title, "Delete “Spark”?");
    assert.equal(plan.deleteFile, true);
    assert.equal(plan.confirm, "Delete model and file");
    assert.equal(plan.pathLabel, "File to delete");
    assert.equal(plan.path, base.path);
    assert.match(plan.consequences.join(" "), /permanently deleted from this computer/);
    assert.match(plan.consequences.join(" "), /4\.37 GB/);
    assert.match(plan.consequences.join(" "), /no longer be able to use the name “Spark”/);
    assert.equal(plan.blocked, null);
  });
  it("with its file missing, says nothing will be deleted", () => {
    const gone = removalPlan({ ...base, state: "missing" }, []);
    assert.equal(gone.confirm, "Remove model");
    assert.equal(gone.pathLabel, "Recorded location");
    assert.match(gone.consequences.join(" "), /no file is deleted now/);
  });
});

describe("the confirmation for an imported model", () => {
  const plan = removalPlan(imported, []);
  it("removes the entry, keeps the original and never asks to delete it", () => {
    assert.equal(plan.title, "Remove “Mine”?");
    assert.equal(plan.deleteFile, false);
    assert.equal(plan.confirm, "Remove model");
    assert.equal(plan.pathLabel, "Original file (kept)");
    assert.match(plan.consequences.join(" "), /original file is kept where it is/);
    assert.doesNotMatch(plan.consequences.join(" "), /API clients/);
  });
});

describe("what must happen before a removal", () => {
  it("a loaded model must be unloaded first, by the user", () => {
    const plan = removalPlan({ ...base, state: "loaded" }, []);
    assert.equal(plan.loaded, true);
    assert.match(plan.blocked ?? "", /is loaded\. Unload it in Model settings first/);
  });
  it("a running download, import or load blocks; anything else does not", () => {
    assert.match(runningOperation([job("download")]) ?? "", /downloading/);
    assert.match(runningOperation([job("import")]) ?? "", /imported/);
    assert.match(runningOperation([job("load")]) ?? "", /loaded/);
    assert.equal(runningOperation([job("benchmark")]), null);
    assert.equal(runningOperation([job("download", "succeeded")]), null);
    assert.match(removalPlan(base, [job("download")]).blocked ?? "", /Wait for it to finish/);
  });
});

describe("what is said afterwards", () => {
  it("reports exactly what the gateway did with the file", () => {
    assert.equal(
      removalOutcome(base, { removed: base.id, file_deleted: true, file: "deleted", path: base.path }),
      "Deleted “Spark” and its downloaded file.",
    );
    assert.equal(
      removalOutcome(imported, { removed: imported.id, file_deleted: false, file: "kept", path: imported.path }),
      "Removed “Mine” from your models. Its file was kept at /mnt/models/mine.gguf.",
    );
    assert.match(
      removalOutcome(base, { removed: base.id, file_deleted: false, file: "already_missing" }),
      /already gone/,
    );
  });
  it("reads an older gateway's answer too", () => {
    assert.match(removalOutcome(base, { removed: base.id, file_deleted: true }), /^Deleted/);
    assert.match(removalOutcome(imported, { removed: imported.id, file_deleted: false }), /kept at \/mnt/);
  });
});
