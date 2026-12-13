/**
 * The Models page's storage location control, as plain rules.
 *
 * Kept free of React so they can be tested on their own (`npm run test`).
 */

import type { StorageLocation } from "../../api/types.ts";

/** Whether a page host is this machine's loopback interface. */
export function isLoopbackHost(hostname: string): boolean {
  return (
    hostname === "127.0.0.1" ||
    hostname === "localhost" ||
    hostname === "::1" ||
    hostname === "[::1]" ||
    hostname.startsWith("127.")
  );
}

/**
 * Whether to offer the Browse button.
 *
 * Only inside the desktop shell, only when the shell has proved it shares the
 * gateway's filesystem, and only when this caller may change the setting at
 * all. A picker that browsed this computer while the gateway saved on another
 * would choose a directory nobody meant.
 */
export function browseOffered(input: {
  shellPresent: boolean;
  canPick: boolean;
  sameMachine: boolean;
  canChange: boolean;
}): boolean {
  return input.shellPresent && input.canPick && input.sameMachine && input.canChange;
}

/** One line on where downloads go now, and how much room there is. */
export function storageSummary(
  storage: StorageLocation,
  formatBytes: (value: number | null | undefined) => string,
): string {
  const where =
    storage.custom === null ? "Using the default location." : `Default location: ${storage.default}.`;
  const free =
    storage.state === "ok" && storage.available_bytes !== null
      ? ` ${formatBytes(storage.available_bytes)} free.`
      : "";
  return `${where}${free} The folder must already exist and be writable by the gateway; a download already running keeps its original destination.`;
}

/**
 * Whether to offer Browse beside the import path.
 *
 * Unlike the storage location, importing is not limited to an operator on the
 * gateway's machine, so permission plays no part. The same-machine proof still
 * does: the gateway opens the path itself, so a file picked on this computer
 * is only meaningful when this computer is the gateway's.
 */
export function fileBrowseOffered(input: {
  shellPresent: boolean;
  canPickFile: boolean;
  sameMachine: boolean;
}): boolean {
  return input.shellPresent && input.canPickFile && input.sameMachine;
}

/**
 * The line under the import path when Browse is not offered: where the path
 * is looked up. `null` when Browse is offered, which says so by itself.
 */
export function importPathNote(input: {
  browseOffered: boolean;
  shellPresent: boolean;
  hostname: string;
  host: string;
}): string | null {
  if (input.browseOffered) return null;
  if (!input.shellPresent && isLoopbackHost(input.hostname)) {
    return "Enter the full path of a .gguf file on this machine.";
  }
  return `This path is on the gateway's machine (${input.host}), not this computer. Enter it as the server sees it.`;
}
