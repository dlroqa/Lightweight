/**
 * What deleting a model, or removing it from the list, will do — said before
 * it is done, and said truthfully after.
 *
 * Kept free of React so the rules can be tested on their own (`npm run test`).
 * Every rule here mirrors one the Gateway enforces (see docs/MODEL_REMOVAL.md);
 * the panel only says it first, so nobody confirms something the Gateway
 * would then refuse:
 *
 * - There are two operations, never blurred. **Delete model** removes the
 *   entry *and* deletes the model file from disk. **Remove from list** removes
 *   the entry only and never touches the file. A list-only removal is never
 *   described, or reported, as a deletion.
 * - A downloaded model's file is Lightweight's own copy. An imported model's
 *   file is the user's *original* — an import never copies it — so deleting it
 *   carries its own, stronger warning, and only that dialog sends the
 *   Gateway's separate `confirm_imported_file`.
 * - An imported original is deleted only for a request from the computer
 *   running the Gateway (`imported_file_local_only` otherwise), whatever key
 *   the page holds. The dialog says so every time, and when the page itself is
 *   plainly on another computer it says so first and keeps the button
 *   disabled, pointing at “Remove from list…”. The Gateway decides; the page
 *   only avoids asking for a confirmation that would be refused.
 * - The dialog sends the path it showed as `expected_path`, so a confirmation
 *   given for one file can never be applied to another.
 * - A model whose file is not found is removed from the list only: no file is
 *   deleted, and the dialog says so.
 * - A loaded model is not removed until it is unloaded, and unloading is the
 *   user's own explicit step, never a side effect of deleting.
 * - While a download, import or load runs, removal waits for it; nothing is
 *   cancelled from here.
 */

import { bytes } from "../../api/format.ts";
import type { CatalogRow, Job, RemovalOptions, RemovalReport } from "../../api/types.ts";

/** Which of the two operations the dialog is for. */
export type RemovalKind = "delete" | "list-only";

/** The name the table leads with: the alias when there is one. */
export function displayName(model: Pick<CatalogRow, "alias" | "name">): string {
  return model.alias ?? model.name;
}

/**
 * Whether the model's file is one Lightweight downloaded.
 *
 * A row with no `source` (a Gateway older than the field) counts as imported,
 * so it gets the stronger warning: the cost of guessing wrong that way is one
 * more sentence of caution, not a file the user did not know was theirs.
 */
export function isDownloaded(model: Pick<CatalogRow, "source">): boolean {
  return model.source?.kind === "link" || model.source?.kind === "manifest";
}

/** Job kinds that hold the Gateway's one model operation. */
const EXCLUSIVE = new Set(["download", "import", "load"]);

/** Why removal must wait for a running job, or `null` when nothing runs. */
export function runningOperation(jobs: readonly Job[], kind: RemovalKind = "delete"): string | null {
  const running = jobs.find((job) => job.status.state === "running" && EXCLUSIVE.has(job.kind));
  if (!running) return null;
  const what =
    running.kind === "load" ? "A model is being loaded" : running.kind === "import" ? "A model is being imported" : "A model is downloading";
  const then = kind === "delete" ? "delete this model" : "remove this model from the list";
  return `${what}. Wait for it to finish, or cancel it, then ${then}.`;
}

/** Where the page asking for the removal is. */
export interface RemovalContext {
  /**
   * Whether the page was loaded from this computer's loopback address — the
   * desktop app always is. Only a hint: the Gateway makes the real decision,
   * from the connection, and its refusal is shown if the hint was wrong.
   */
  onGatewayMachine: boolean;
}

const ON_GATEWAY_MACHINE: RemovalContext = { onGatewayMachine: true };

/** Why an imported original cannot be deleted from a page elsewhere. */
export const IMPORTED_LOCAL_ONLY =
  "An imported original can only be deleted on the computer running the Gateway, and this page is open on another one (or through a network address, tunnel or proxy). To take the model off the list and keep the file, cancel and choose “Remove from list…”. To delete the file, do it on that computer: in the Lightweight app, or with `hermes models remove <id> --delete` (over SSH on a server).";

export interface RemovalPlan {
  kind: RemovalKind;
  /** The dialog's heading. */
  title: string;
  /**
   * The imported-original warning, shown apart from and above everything
   * else; `null` when there is none.
   */
  warning: string | null;
  /** What will happen, one sentence each, in order. */
  consequences: string[];
  /** The file the plan is about, shown on its own line; `null` for none. */
  path: string | null;
  /** How the path is introduced, e.g. "File to delete". */
  pathLabel: string;
  /** Whether the path is about to be deleted (drawn in the danger colour). */
  pathDeleted: boolean;
  /** The confirm button's label. */
  confirm: string;
  /** What to ask the Gateway for. */
  request: RemovalOptions;
  /** Why the confirm button is disabled right now, or `null`. */
  blocked: string | null;
  /** Whether the block is the model being loaded (the dialog then offers settings). */
  loaded: boolean;
}

/** Everything the confirmation dialog says, decided in one place. */
export function removalPlan(
  model: CatalogRow,
  jobs: readonly Job[],
  kind: RemovalKind = "delete",
  context: RemovalContext = ON_GATEWAY_MACHINE,
): RemovalPlan {
  const name = displayName(model);
  const downloaded = isDownloaded(model);
  const missing = model.state === "missing";
  const loaded = model.state === "loaded";
  const path = model.path || null;
  const consequences: string[] = [];
  let warning: string | null = null;
  let title: string;
  let pathLabel: string;
  let confirm: string;
  let deletes = false;

  if (kind === "list-only") {
    title = `Remove “${name}” from the list?`;
    consequences.push(`“${name}” will be removed from your models list.`);
    consequences.push(
      missing
        ? "Its file was not found at its recorded location. Nothing is deleted from disk."
        : "Its file stays where it is, at the location below. Nothing is deleted from disk.",
    );
    if (downloaded && !missing) {
      consequences.push(
        "Lightweight will no longer manage this file; delete it with your file manager if you no longer need it, or add it back with Import.",
      );
    }
    pathLabel = missing ? "Recorded location (no file found)" : "File (kept)";
    confirm = "Remove from list";
  } else if (missing) {
    // Nothing to delete: the entry goes, and the dialog says that is all.
    title = `Remove “${name}”?`;
    consequences.push(
      `No model file was found at the recorded location — the drive may not be connected, or the file was moved or deleted — so only the list entry for “${name}” is removed.`,
    );
    consequences.push("Nothing is deleted from disk.");
    pathLabel = "Recorded location (no file found)";
    confirm = "Remove from list";
  } else if (downloaded) {
    title = `Delete “${name}”?`;
    consequences.push(
      `“${name}” will be removed from your models, and its model file (${bytes(model.bytes)}) will be permanently deleted from disk. This cannot be undone.`,
    );
    consequences.push("To use the model again you would download it again.");
    pathLabel = "File to delete";
    confirm = "Delete model and file";
    deletes = true;
  } else {
    title = `Delete “${name}”?`;
    warning =
      "This is your own original file. You imported it from this computer, and Lightweight did not make a copy — deleting this model deletes that file from disk.";
    consequences.push(
      `“${name}” will be removed from your models, and the original file below (${bytes(model.bytes)}) will be permanently deleted from disk. This cannot be undone.`,
    );
    consequences.push("To keep the file, cancel and choose “Remove from list…” instead.");
    consequences.push(
      "An imported original can only be deleted on the computer running the Gateway, at its own local address — never from another computer, through a network (LAN) address, or through a tunnel or proxy, whatever key is used.",
    );
    pathLabel = "Your original file — will be deleted";
    confirm = "Delete model and original file";
    deletes = true;
  }
  if (model.alias) {
    consequences.push(`API clients will no longer be able to use the name “${model.alias}”.`);
  }

  const verb = kind === "delete" ? "delete it" : "remove it from the list";
  const elsewhere = deletes && !downloaded && !context.onGatewayMachine;
  const blocked = elsewhere
    ? IMPORTED_LOCAL_ONLY
    : loaded
      ? `“${name}” is loaded. Unload it in Model settings first — unloading stops any reply it is generating — then ${verb}.`
      : runningOperation(jobs, kind);

  return {
    kind,
    title,
    warning,
    consequences,
    path,
    pathLabel,
    pathDeleted: deletes,
    confirm,
    request: {
      deleteFile: deletes,
      confirmImportedFile: deletes && !downloaded,
      expectedPath: path,
    },
    blocked,
    loaded,
  };
}

/** The sentence shown once the Gateway has answered a removal. */
export function removalOutcome(model: CatalogRow, report: RemovalReport): string {
  const name = displayName(model);
  const where = report.path ?? model.path;
  // Older Gateways send only `file_deleted`.
  const file = report.file ?? (report.file_deleted ? "deleted" : "kept");
  const imported = report.imported ?? !isDownloaded(model);
  switch (file) {
    case "deleted":
      return imported
        ? `Deleted “${name}” and your original file at ${where}.`
        : `Deleted “${name}” and its downloaded file.`;
    case "already_missing":
      return `Removed “${name}”. Its file was already gone, so nothing was deleted from disk.`;
    default:
      return model.state === "missing"
        ? `Removed “${name}” from your models. No file was found, so nothing was deleted from disk.`
        : `Removed “${name}” from your models. Its file was kept at ${where}; nothing was deleted from disk.`;
  }
}

/**
 * Codes for a removal the Gateway refused before changing anything, whatever
 * their status. Every 4xx refusal is one too; these are the 5xx ones that
 * still provably changed nothing (see docs/MODEL_REMOVAL.md).
 */
const UNCHANGED_FAILURES = new Set(["model_file_not_deleted", "io_error"]);

/** The code for a deletion that happened while the list entry stayed. */
export const PARTIAL_REMOVAL = "model_file_deleted_catalog_not_saved";

/**
 * What to say before a failed removal's own message, or `null` for nothing.
 *
 * "Nothing was removed." is a claim, so it is made only where it is proven:
 * a Gateway refusal that changed nothing. Never for status 0 — a request
 * whose answer never arrived proves nothing either way — and never for the
 * one partial outcome, where the file *is* gone.
 */
export function failureLead(error: { status: number; code: string }, model: Pick<CatalogRow, "alias" | "name">): string | null {
  if (error.code === PARTIAL_REMOVAL) {
    return `The model file was deleted from disk, but “${displayName(model)}” could not be taken off the list, so it is still listed, as missing. Remove it again to finish.`;
  }
  if (error.status === 0) return null;
  if ((error.status >= 400 && error.status < 500) || UNCHANGED_FAILURES.has(error.code)) {
    return "Nothing was removed.";
  }
  return null;
}
