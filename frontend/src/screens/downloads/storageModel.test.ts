// The storage location control's rules, tested without a browser (`npm run test`).
// Every report is shaped as `GET /api/v1/gateway/storage` serializes it.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { StorageLocation } from "../../api/types.ts";
import { browseOffered, isLoopbackHost, storageSummary } from "./storageModel.ts";

const base: StorageLocation = {
  effective: "/var/lib/op/.local/share/lightweight/models",
  default: "/var/lib/op/.local/share/lightweight/models",
  custom: null,
  staging: "/var/lib/op/.cache/lightweight/downloads",
  state: "ok",
  problem: null,
  available_bytes: 1024,
  can_change: true,
  instance: null,
};
const fmt = (value: number | null | undefined) => `${value} B`;

describe("browseOffered", () => {
  it("needs the shell, its picker, the same-machine proof and permission", () => {
    const all = { shellPresent: true, canPick: true, sameMachine: true, canChange: true };
    assert.equal(browseOffered(all), true);
    for (const key of Object.keys(all) as (keyof typeof all)[]) {
      assert.equal(browseOffered({ ...all, [key]: false }), false, key);
    }
  });
});

describe("storageSummary", () => {
  it("says when the default applies, with the free space", () => {
    const line = storageSummary(base, fmt);
    assert.match(line, /^Using the default location\. 1024 B free\./);
    assert.match(line, /already running keeps its original destination/);
  });

  it("names the default when a custom location is set", () => {
    const line = storageSummary({ ...base, custom: "/mnt/model-storage", effective: "/mnt/model-storage" }, fmt);
    assert.match(line, /^Default location: \/var\/lib\/op\/\.local\/share\/lightweight\/models\./);
  });

  it("claims no free space for a location it cannot use", () => {
    const line = storageSummary(
      { ...base, custom: "/mnt/gone", state: "unavailable", problem: { code: "storage_unavailable", message: "gone" } },
      fmt,
    );
    assert.doesNotMatch(line, /free/);
  });
});

describe("isLoopbackHost", () => {
  it("recognises loopback names only", () => {
    for (const host of ["127.0.0.1", "localhost", "::1", "[::1]", "127.0.0.2"]) assert.equal(isLoopbackHost(host), true, host);
    for (const host of ["192.0.2.10", "gateway.example", "10.0.0.1"]) assert.equal(isLoopbackHost(host), false, host);
  });
});
