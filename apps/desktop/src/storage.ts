/**
 * The shell's half of the "Model storage location" control.
 *
 * A directory picker only makes sense when it browses the machine the gateway
 * runs on. The window always talks to `127.0.0.1:<port>`, and that port can be
 * an SSH tunnel to another machine, so "the panel is on loopback" proves
 * nothing. The gateway proves it instead: it writes a random id into a file
 * named `gateway-instance` and reports the path and the id. When this process
 * can read that same file with that same id, the two share a filesystem.
 *
 * What the renderer learns from the check is one boolean. It never learns a
 * byte of any file, so the check is not an arbitrary file-read oracle: the
 * path must be absolute, its last segment must be `gateway-instance`, and only
 * a bounded prefix of the file is compared, in constant time.
 */

import { timingSafeEqual } from "node:crypto";
import { open } from "node:fs/promises";
import { basename, isAbsolute } from "node:path";

/** The file name the gateway writes its instance id into. */
export const MARKER_NAME = "gateway-instance";

/** The most of the marker file that is ever read. */
const MAX_MARKER_BYTES = 256;

export interface GatewayInstance {
  id: string;
  marker: string;
}

/** Whether `value` has the shape of an instance the gateway reports. */
export function isInstance(value: unknown): value is GatewayInstance {
  if (typeof value !== "object" || value === null) return false;
  const { id, marker } = value as Record<string, unknown>;
  return (
    typeof id === "string" &&
    /^[0-9a-f]{32,64}$/.test(id) &&
    typeof marker === "string" &&
    isAbsolute(marker) &&
    basename(marker) === MARKER_NAME
  );
}

/** Read at most `MAX_MARKER_BYTES` of a file. */
async function readBounded(path: string): Promise<Buffer> {
  const handle = await open(path, "r");
  try {
    const buffer = Buffer.alloc(MAX_MARKER_BYTES);
    const { bytesRead } = await handle.read(buffer, 0, MAX_MARKER_BYTES, 0);
    return buffer.subarray(0, bytesRead);
  } finally {
    await handle.close();
  }
}

/**
 * Whether the gateway that reported `instance` runs on this machine.
 *
 * Any doubt is `false`: a malformed instance, an unreadable or missing file,
 * or contents that differ. A false negative hides a convenience; a false
 * positive would offer a picker that browses the wrong computer.
 */
export async function sameMachine(
  instance: unknown,
  read: (path: string) => Promise<Buffer> = readBounded,
): Promise<boolean> {
  if (!isInstance(instance)) return false;
  try {
    const contents = (await read(instance.marker)).toString("utf8").trim();
    const want = Buffer.from(instance.id, "utf8");
    const have = Buffer.from(contents, "utf8");
    return have.length === want.length && timingSafeEqual(have, want);
  } catch {
    return false;
  }
}

/** A directory the user picked, or `null` when they cancelled. */
export function pickedDirectory(result: { canceled: boolean; filePaths: string[] }): string | null {
  if (result.canceled) return null;
  const [first] = result.filePaths;
  return typeof first === "string" && first !== "" ? first : null;
}

/** The longest default path the pickers pass on to the native dialog. */
const MAX_DEFAULT_PATH = 4096;

/**
 * A renderer-supplied starting point for a picker, or `undefined` to let the
 * dialog choose. Only an absolute path of sane length without NULs is passed
 * on; it only positions the dialog and is never read or opened by the shell.
 */
export function pickerDefaultPath(value: unknown): string | undefined {
  if (typeof value !== "string" || value === "" || value.length > MAX_DEFAULT_PATH) return undefined;
  if (value.includes("\0") || !isAbsolute(value)) return undefined;
  return value;
}

/** The file name extensions the model picker offers. */
export const MODEL_FILE_FILTERS = [{ name: "GGUF models", extensions: ["gguf"] }];

/**
 * The model file the user picked, or `null` when they cancelled.
 *
 * Only the path goes back to the panel: the shell never opens or reads the
 * file. A relative path (no native dialog returns one) is treated as nothing
 * picked. The gateway still validates the file when it is imported: that it
 * exists, and that it is a GGUF model by its header, not by its name.
 */
export function pickedModelFile(result: { canceled: boolean; filePaths: string[] }): string | null {
  if (result.canceled) return null;
  const [first] = result.filePaths;
  return typeof first === "string" && first !== "" && isAbsolute(first) ? first : null;
}
