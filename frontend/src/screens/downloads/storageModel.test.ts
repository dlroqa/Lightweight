// The storage location control's rules, tested without a browser (`npm run test`).
// Every report is shaped as `GET /api/v1/gateway/storage` serializes it.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { StorageLocation } from "../../api/types.ts";
import {
  browseOffered,
  fileBrowseOffered,
  importPathNote,
  isLoopbackHost,
  storageSummary,
} from "./storageModel.ts";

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

describe("fileBrowseOffered", () => {
  it("needs the shell, its file picker and the same-machine proof", () => {
    const all = { shellPresent: true, canPickFile: true, sameMachine: true };
    assert.equal(fileBrowseOffered(all), true);
    for (const key of Object.keys(all) as (keyof typeof all)[]) {
      assert.equal(fileBrowseOffered({ ...all, [key]: false }), false, key);
    }
  });
});

describe("importPathNote", () => {
  const local = { shellPresent: false, hostname: "127.0.0.1", host: "127.0.0.1:8080" };
  it("says nothing when Browse is offered", () => {
    assert.equal(importPathNote({ ...local, browseOffered: true }), null);
  });
  it("asks for a path on this machine in a browser on loopback", () => {
    assert.match(importPathNote({ ...local, browseOffered: false }) ?? "", /on this machine/);
  });
  it("names the gateway's machine for a remote gateway", () => {
    const note = importPathNote({ browseOffered: false, shellPresent: false, hostname: "gw.example", host: "gw.example:8080" });
    assert.match(note ?? "", /gateway's machine \(gw\.example:8080\)/);
  });
  it("names the gateway's machine in the shell without the proof (a tunnel)", () => {
    const note = importPathNote({ ...local, browseOffered: false, shellPresent: true });
    assert.match(note ?? "", /gateway's machine \(127\.0\.0\.1:8080\), not this computer/);
  });
});
