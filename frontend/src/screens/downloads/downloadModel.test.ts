// The Models table's pending rows, tested without a browser (`npm run test`).
// Every job here is shaped exactly as `GET /api/v1/jobs` serializes it
// (`crates/lightweight-gateway/src/jobs.rs`).

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { Job } from "../../api/types.ts";
import {
  activePinned,
  awaitingCatalog,
  caption,
  pendingRows,
  percentOf,
  RECENT_MS,
  removedSince,
  type RowContext,
  unlistedResults,
} from "./downloadModel.ts";

const NOW = 1_800_000_000_000;
const startedNow = Math.floor(NOW / 1000) - 5;

function job(id: number, status: unknown, extra: Partial<Job> = {}): Job {
  return {
    id,
    kind: "download",
    started_at: startedNow,
    status: status as Job["status"],
    subject: { source: "pinned", name: `model-${id}` },
    ...extra,
  };
}

const downloading = (downloaded: number, total: number | null) => ({
  state: "running",
  stage: { of: "install", stage: "downloading", downloaded, total },
});

function context(overrides: Partial<RowContext> = {}): RowContext {
  return {
    installed: new Set(),
    seen: new Set(),
    dismissed: new Set(),
    cancelling: new Set(),
    now: NOW,
    ...overrides,
  };
}

describe("pending rows", () => {
  it("a download in progress shows its real bytes and percentage", () => {
    const [row] = pendingRows([job(1, downloading(512 * 1024 * 1024, 2 * 1024 * 1024 * 1024))], context());
    assert.ok(row);
    assert.equal(row.phase, "downloading");
    assert.equal(row.percent, 25);
    assert.equal(caption(row), "512 MB of 2.00 GB · 25%");
  });

  it("a download whose size is unknown is indeterminate and says so", () => {
    const [row] = pendingRows([job(1, downloading(3 * 1024 * 1024, null))], context());
    assert.ok(row);
    assert.equal(row.percent, null);
    assert.equal(row.total, null);
    assert.equal(caption(row), "3.00 MB downloaded · size unknown");
  });

  it("every running download is its own row, oldest first, ahead of settled ones", () => {
    const rows = pendingRows(
      [
        job(9, { state: "failed", error: { message: "boom", code: "download_failed" } }),
        job(7, downloading(10, 100)),
        job(5, downloading(1, null)),
      ],
      context({ seen: new Set([9]) }),
    );
    assert.deepEqual(
      rows.map((row) => [row.job, row.phase]),
      [
        [5, "downloading"],
        [7, "downloading"],
        [9, "failed"],
      ],
    );
  });

  it("names a download by its alias first, and keeps the file name under it", () => {
    const [row] = pendingRows(
      [job(1, downloading(1, 2), { subject: { source: "link", name: "Tiny-Q4_K_M.gguf", alias: "Tiny" } })],
      context(),
    );
    assert.equal(row?.title, "Tiny");
    assert.equal(row?.name, "Tiny-Q4_K_M.gguf");
  });

  it("a job from a gateway that names nothing still gets a row", () => {
    const [row] = pendingRows([job(1, downloading(1, 2), { subject: undefined })], context());
    assert.equal(row?.title, "Model download");
    assert.equal(row?.source, "unknown");
  });

  it("the stages before and after the transfer are named, never shown as bytes", () => {
    const stages = [
      [{ state: "running", stage: { of: "queued" } }, "queued"],
      [{ state: "running", stage: { of: "install", stage: "resolving" } }, "resolving"],
      [{ state: "running", stage: { of: "install", stage: "hashing", done: 5, total: 10 } }, "verifying"],
      [{ state: "running", stage: { of: "install", stage: "reading" } }, "reading"],
      [{ state: "running", stage: { of: "install", stage: "done" } }, "finishing"],
    ] as const;
    for (const [status, phase] of stages) {
      const [row] = pendingRows([job(1, status)], context());
      assert.equal(row?.phase, phase, JSON.stringify(status));
    }
    const [verifying] = pendingRows([job(1, stages[2][0])], context());
    assert.equal(verifying?.percent, 50);
  });

  it("a finished download stays until the models list holds it, then goes", () => {
    const done = job(1, { state: "succeeded", model: "tiny-q4" });
    const [waiting] = pendingRows([done], context());
    assert.equal(waiting?.phase, "finishing");
    assert.equal(awaitingCatalog([done], new Set()), true);
    assert.deepEqual(pendingRows([done], context({ installed: new Set(["tiny-q4"]) })), []);
    assert.equal(awaitingCatalog([done], new Set(["tiny-q4"])), false);
  });

  it("a failure carries the gateway's message, code and remedies", () => {
    const failed = job(1, {
      state: "failed",
      error: {
        message: "Another model operation is already running.",
        code: "model_operation_in_progress",
        remedies: [{ label: "Wait for the current model operation to finish" }],
      },
    });
    const [row] = pendingRows([failed], context());
    assert.equal(row?.phase, "failed");
    assert.equal(row?.error?.code, "model_operation_in_progress");
    assert.equal(row?.error?.remedies.length, 1);
    assert.equal(caption(row!), "Another model operation is already running.");
  });

  it("a cancel in flight is shown at once; a cancelled download says its partial file is kept", () => {
    const [stopping] = pendingRows([job(1, downloading(40, 100))], context({ cancelling: new Set([1]) }));
    assert.equal(stopping?.phase, "cancelling");
    assert.equal(stopping?.percent, 40);
    const [cancelled] = pendingRows([job(1, { state: "cancelled" })], context());
    assert.equal(cancelled?.phase, "cancelled");
    assert.match(caption(cancelled!), /partial download is kept/);
  });

  it("a dismissed outcome is gone, and an old one this panel never saw is not shown", () => {
    const failed = (id: number, started: number) =>
      job(id, { state: "failed", error: { message: "x", code: "y" } }, { started_at: started });
    const old = Math.floor((NOW - RECENT_MS - 1000) / 1000);
    assert.deepEqual(pendingRows([failed(1, startedNow)], context({ dismissed: new Set([1]) })), []);
    assert.deepEqual(pendingRows([failed(2, old)], context()), []);
    assert.equal(pendingRows([failed(3, old)], context({ seen: new Set([3]) })).length, 1);
  });

  it("loads, unloads and benchmarks are not model rows", () => {
    const others = ["load", "unload", "benchmark"].map((kind, index) =>
      job(index + 1, downloading(1, 2), { kind }),
    );
    assert.deepEqual(pendingRows(others, context()), []);
  });

  it("an import is a row too", () => {
    const [row] = pendingRows(
      [
        job(1, { state: "running", stage: { of: "install", stage: "hashing", done: 1, total: 4 } }, {
          kind: "import",
          subject: { source: "file", name: "local.gguf" },
        }),
      ],
      context(),
    );
    assert.equal(row?.kind, "import");
    assert.equal(caption(row!), "1 B of 4 B · 25%");
  });
});

describe("helpers", () => {
  it("percentages are whole, clamped, and absent without a total", () => {
    assert.equal(percentOf(1, 3), 33);
    assert.equal(percentOf(150, 100), 100);
    assert.equal(percentOf(5, null), null);
    assert.equal(percentOf(5, 0), null);
    assert.equal(percentOf(null, 10), null);
  });

  it("a pinned model being downloaded is not offered for download again", () => {
    const jobs = [
      job(1, downloading(1, 2), { subject: { source: "pinned", name: "smollm2" } }),
      job(2, { state: "succeeded", model: "other" }, { subject: { source: "pinned", name: "other" } }),
      job(3, downloading(1, 2), { subject: { source: "link", name: "x.gguf" } }),
    ];
    assert.deepEqual([...activePinned(jobs)], ["smollm2"]);
  });
});

describe("a model deleted after its download finished", () => {
  const done = job(7, { state: "succeeded", model: "spark" });
  it("is still shown arriving while the listing has not caught up", () => {
    assert.equal(pendingRows([done], context()).length, 1);
    assert.equal(awaitingCatalog([done], new Set()), true);
  });
  it("is not brought back as Adding once it is known to be removed", () => {
    const gone = new Set([7]);
    assert.equal(pendingRows([done], context({ gone })).length, 0);
    assert.equal(awaitingCatalog([done], new Set(), gone), false);
    assert.deepEqual(unlistedResults([done], new Set(), gone), []);
  });
  it("a listing asked for after the success decides which were removed", () => {
    const waiting = unlistedResults([done, job(8, { state: "succeeded", model: "keeper" })], new Set());
    assert.deepEqual(waiting, [
      { job: 7, model: "spark" },
      { job: 8, model: "keeper" },
    ]);
    assert.deepEqual(removedSince(waiting, new Set(["keeper"])), [7]);
  });
});
