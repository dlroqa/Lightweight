/**
 * The same-machine check behind the storage picker.
 *
 * A wrong "yes" offers a picker that browses this computer while the gateway
 * saves on another one, so every doubtful case must answer "no", and no answer
 * may carry a file's contents.
 */

import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, it } from "node:test";

import {
  MARKER_NAME,
  MODEL_FILE_FILTERS,
  isInstance,
  pickedDirectory,
  pickedModelFile,
  pickerDefaultPath,
  sameMachine,
} from "./storage.ts";

const ID = "0123456789abcdef0123456789abcdef";

describe("sameMachine", () => {
  it("is true only when the marker holds exactly the reported id", async () => {
    const dir = await mkdtemp(join(tmpdir(), "lw-storage-"));
    try {
      const marker = join(dir, MARKER_NAME);
      await writeFile(marker, `${ID}\n`);
      assert.equal(await sameMachine({ id: ID, marker }), true);
      assert.equal(await sameMachine({ id: "f".repeat(32), marker }), false);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  it("is false for a missing marker (a tunnelled gateway on another machine)", async () => {
    assert.equal(
      await sameMachine({ id: ID, marker: join(tmpdir(), "lw-absent", MARKER_NAME) }),
      false,
    );
  });

  it("never reads a file that is not a gateway marker", async () => {
    let reads = 0;
    const read = async () => {
      reads += 1;
      return Buffer.from(ID);
    };
    for (const instance of [
      { id: ID, marker: "/etc/passwd" },
      { id: ID, marker: "relative/gateway-instance" },
      { id: "not hex", marker: `/x/${MARKER_NAME}` },
      { id: ID.slice(0, 8), marker: `/x/${MARKER_NAME}` },
      { id: ID },
      null,
      "gateway-instance",
    ]) {
      assert.equal(await sameMachine(instance, read), false, JSON.stringify(instance));
    }
    assert.equal(reads, 0);
  });

  it("answers false, not an exception, when the read fails", async () => {
    const failing = async () => {
      throw new Error("EACCES");
    };
    assert.equal(await sameMachine({ id: ID, marker: `/srv/${MARKER_NAME}` }, failing), false);
  });

  it("accepts a well-formed instance only", () => {
    assert.equal(isInstance({ id: ID, marker: `/var/lib/lw/${MARKER_NAME}` }), true);
    assert.equal(isInstance({ id: ID.toUpperCase(), marker: `/var/lib/lw/${MARKER_NAME}` }), false);
  });
});

describe("pickedDirectory", () => {
  it("returns the chosen directory or null", () => {
    assert.equal(pickedDirectory({ canceled: true, filePaths: ["/a"] }), null);
    assert.equal(pickedDirectory({ canceled: false, filePaths: [] }), null);
    assert.equal(pickedDirectory({ canceled: false, filePaths: ["/mnt/models"] }), "/mnt/models");
  });
});

describe("pickedModelFile", () => {
  it("returns the chosen absolute file or null", () => {
    assert.equal(pickedModelFile({ canceled: true, filePaths: ["/m/a.gguf"] }), null);
    assert.equal(pickedModelFile({ canceled: false, filePaths: [] }), null);
    assert.equal(pickedModelFile({ canceled: false, filePaths: ["a.gguf"] }), null);
    const chosen = join(tmpdir(), "models", "a.gguf");
    assert.equal(pickedModelFile({ canceled: false, filePaths: [chosen] }), chosen);
  });

  it("filters for .gguf files", () => {
    assert.deepEqual(MODEL_FILE_FILTERS, [{ name: "GGUF models", extensions: ["gguf"] }]);
  });
});

describe("pickerDefaultPath", () => {
  it("passes on only a sane absolute path", () => {
    const dir = join(tmpdir(), "models");
    assert.equal(pickerDefaultPath(dir), dir);
    for (const bad of [undefined, null, 7, {}, "", "relative/a.gguf", `${dir}\0x`, `/${"a".repeat(5000)}`]) {
      assert.equal(pickerDefaultPath(bad), undefined, JSON.stringify(bad));
    }
  });
});
