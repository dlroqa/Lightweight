/**
 * What deleting a model from the Models table will do, said before it is done.
 *
 * Kept free of React so the rules can be tested on their own (`npm run test`).
 * Every rule here mirrors one the gateway enforces; the panel only says it
 * first, so nobody confirms something the gateway would then refuse:
 *
 * - a downloaded model's file is Lightweight's own, and is deleted with it;
 * - an imported model's file is the user's, and is never deleted — the
 *   gateway refuses that by design (`is_ours_to_delete`), so it is not offered;
 * - a loaded model is not removed until it is unloaded, and unloading is the
 *   user's own explicit step, never a side effect of deleting;
 * - while a download, import or load runs, removal waits for it.
 */

import { bytes } from "../../api/format.ts";
import type { CatalogRow, Job, RemovalReport } from "../../api/types.ts";

/** The name the table leads with: the alias when there is one. */
export function displayName(model: Pick<CatalogRow, "alias" | "name">): string {
  return model.alias ?? model.name;
}

/**
 * Whether the model's file is one Lightweight downloaded, and so may delete.
 *
 * A row with no `source` (a gateway older than the field) counts as imported:
 * the cost of guessing wrong that way is a file left behind, not a file lost.
 */
export function isDownloaded(model: Pick<CatalogRow, "source">): boolean {
  return model.source?.kind === "link" || model.source?.kind === "manifest";
}

/** Job kinds that hold the gateway's one model operation. */
const EXCLUSIVE = new Set(["download", "import", "load"]);

/** Why removal must wait for a running job, or `null` when nothing runs. */
export function runningOperation(jobs: readonly Job[]): string | null {
  const running = jobs.find((job) => job.status.state === "running" && EXCLUSIVE.has(job.kind));
  if (!running) return null;
  const what =
    running.kind === "load" ? "A model is being loaded" : running.kind === "import" ? "A model is being imported" : "A model is downloading";
  return `${what}. Wait for it to finish, or cancel it, then delete this model.`;
}

export interface RemovalPlan {
  /** The dialog's heading. */
  title: string;
  /** What will happen, one sentence each, in order. */
  consequences: string[];
  /** The file the plan is about, shown on its own line; `null` for none. */
  path: string | null;
  /** How the path is introduced, e.g. "File to delete". */
  pathLabel: string;
  /** The confirm button's label. */
  confirm: string;
  /** What to ask the gateway for. */
  deleteFile: boolean;
  /** Why the confirm button is disabled right now, or `null`. */
  blocked: string | null;
  /** Whether the block is the model being loaded (the dialog then offers settings). */
  loaded: boolean;
}

/** Everything the confirmation dialog says, decided in one place. */
export function removalPlan(model: CatalogRow, jobs: readonly Job[]): RemovalPlan {
  const name = displayName(model);
  const downloaded = isDownloaded(model);
  const missing = model.state === "missing";
  const loaded = model.state === "loaded";
  const consequences: string[] = [];

  if (downloaded) {
    consequences.push(`“${name}” will be removed from your models.`);
    if (missing) {
      consequences.push(
        "Its downloaded file is not where it was saved — the drive may not be connected — so no file is deleted now.",
      );
    } else {
      consequences.push(
        `Its downloaded file (${bytes(model.bytes)}) will be permanently deleted from this computer. To use the model again you would download it again.`,
      );
    }
  } else {
    consequences.push(`“${name}” will be removed from your models list only.`);
    consequences.push(
      "It was imported from a file on this computer, and that original file is kept where it is. Lightweight never deletes a file it did not download; to delete it, use your file manager.",
    );
  }
  if (model.alias) {
    consequences.push(`API clients will no longer be able to use the name “${model.alias}”.`);
  }

  const blocked = loaded
    ? `“${name}” is loaded. Unload it in Model settings first — unloading stops any reply it is generating — then delete it.`
    : runningOperation(jobs);

  return {
    title: downloaded ? `Delete “${name}”?` : `Remove “${name}”?`,
    consequences,
    path: model.path || null,
    pathLabel: downloaded ? (missing ? "Recorded location" : "File to delete") : "Original file (kept)",
    confirm: downloaded && !missing ? "Delete model and file" : "Remove model",
    deleteFile: downloaded,
    blocked,
    loaded,
  };
}

/** The sentence shown once the gateway has answered a removal. */
export function removalOutcome(model: CatalogRow, report: RemovalReport): string {
  const name = displayName(model);
  const where = report.path ?? model.path;
  // Older gateways send only `file_deleted`.
  const file = report.file ?? (report.file_deleted ? "deleted" : "kept");
  switch (file) {
    case "deleted":
      return `Deleted “${name}” and its downloaded file.`;
    case "already_missing":
      return `Removed “${name}”. Its file was already gone, so nothing was deleted.`;
    default:
      return `Removed “${name}” from your models. Its file was kept at ${where}.`;
  }
}
