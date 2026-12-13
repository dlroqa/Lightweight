/**
 * Downloads and imports in flight, as rows of the Models table.
 *
 * Kept free of React so the rules can be tested on their own (`npm run test`),
 * as the router screens' models are. The gateway is the only source: every
 * number here is one a job reported, and a size the job did not report is
 * shown as unknown rather than guessed.
 */

import { bytes } from "../../api/format.ts";
import type { Job, Remedy } from "../../api/types.ts";

/** Where a pending model has got to, in the words the table shows. */
export type Phase =
  | "queued"
  | "resolving"
  | "downloading"
  | "verifying"
  | "reading"
  | "finishing"
  | "cancelling"
  | "failed"
  | "cancelled";

export interface PendingRow {
  job: number;
  kind: "download" | "import";
  /** The alias if one was asked for, otherwise the gateway's name for it. */
  title: string;
  /** The pinned id or file name, shown under the title. */
  name: string;
  source: "pinned" | "link" | "file" | "unknown";
  alias?: string;
  phase: Phase;
  /** Bytes transferred (or hashed), when the job reported them. */
  done: number | null;
  /** The whole size, when the job knows it. */
  total: number | null;
  /** 0–100, or null when there is no total: an indeterminate bar. */
  percent: number | null;
  error?: { message: string; code: string; remedies: Remedy[] };
}

/**
 * How long a failed or cancelled job is still shown to a panel that never saw
 * it running: long enough to notice after reopening the window, short enough
 * that yesterday's failure does not sit in the table.
 */
export const RECENT_MS = 15 * 60 * 1000;

export interface RowContext {
  /** Catalog ids the models list holds right now. */
  installed: ReadonlySet<string>;
  /** Jobs this panel has seen running. Their outcome is always shown. */
  seen: ReadonlySet<number>;
  /** Failed or cancelled rows the user has put away. */
  dismissed: ReadonlySet<number>;
  /** Jobs the user has asked to cancel that have not settled yet. */
  cancelling: ReadonlySet<number>;
  /** Milliseconds since the epoch. */
  now: number;
  /**
   * Succeeded jobs whose model has since been removed. Without this a deleted
   * model would come back as "Adding to your models": its job still says it
   * succeeded, and the catalog no longer holds what it produced.
   */
  gone?: ReadonlySet<number>;
}

type Loose = Record<string, unknown>;

const num = (value: unknown): number | null =>
  typeof value === "number" && Number.isFinite(value) ? value : null;

/** Whether a job belongs in the table at all. */
export function isInstallJob(job: Job): boolean {
  return job.kind === "download" || job.kind === "import";
}

/** Whether a job is still running. */
export function isRunning(job: Job): boolean {
  return job.status.state === "running";
}

/** The running stage, read from the job as the gateway serializes it. */
function runningPhase(job: Job): Pick<PendingRow, "phase" | "done" | "total"> {
  const stage = ((job.status as unknown as Loose).stage ?? {}) as Loose;
  if (stage.of !== "install") return { phase: "queued", done: null, total: null };
  switch (stage.stage) {
    case "resolving":
      return { phase: "resolving", done: null, total: null };
    case "downloading":
      return { phase: "downloading", done: num(stage.downloaded) ?? 0, total: num(stage.total) };
    case "hashing":
      return { phase: "verifying", done: num(stage.done) ?? 0, total: num(stage.total) };
    case "reading":
      return { phase: "reading", done: null, total: null };
    case "done":
      return { phase: "finishing", done: null, total: null };
    default:
      return { phase: "queued", done: null, total: null };
  }
}

export function percentOf(done: number | null, total: number | null): number | null {
  if (done === null || total === null || total <= 0) return null;
  return Math.max(0, Math.min(100, Math.floor((done / total) * 100)));
}

/**
 * The pending rows, given every job the gateway lists.
 *
 * A finished download stays a row until the models list holds what it
 * produced, so the model never vanishes from the table between the job
 * finishing and the next listing. Running rows come first, oldest first, so a
 * row does not jump about while it is being watched.
 */
export function pendingRows(jobs: readonly Job[], context: RowContext): PendingRow[] {
  const rows: PendingRow[] = [];
  for (const job of jobs) {
    if (!isInstallJob(job)) continue;
    const kind = job.kind as PendingRow["kind"];
    const subject = job.subject;
    const name = subject?.name ?? (kind === "download" ? "Model download" : "Model import");
    const base = {
      job: job.id,
      kind,
      title: subject?.alias ?? name,
      name,
      source: subject?.source ?? ("unknown" as const),
      ...(subject?.alias ? { alias: subject.alias } : {}),
    };
    const status = job.status;
    if (status.state === "running") {
      const stage = runningPhase(job);
      const phase = context.cancelling.has(job.id) ? "cancelling" : stage.phase;
      rows.push({ ...base, ...stage, phase, percent: percentOf(stage.done, stage.total) });
      continue;
    }
    if (status.state === "succeeded") {
      // Shown only until the catalog listing catches up with it.
      if (status.model && !context.installed.has(status.model) && !context.gone?.has(job.id)) {
        rows.push({ ...base, phase: "finishing", done: null, total: null, percent: null });
      }
      continue;
    }
    if (context.dismissed.has(job.id)) continue;
    const recent = context.now - job.started_at * 1000 < RECENT_MS;
    if (!context.seen.has(job.id) && !recent) continue;
    if (status.state === "cancelled") {
      rows.push({ ...base, phase: "cancelled", done: null, total: null, percent: null });
    } else if (status.state === "failed") {
      rows.push({
        ...base,
        phase: "failed",
        done: null,
        total: null,
        percent: null,
        error: {
          message: status.error.message,
          code: status.error.code,
          remedies: status.error.remedies ?? [],
        },
      });
    }
  }
  const settled = (row: PendingRow) => row.phase === "failed" || row.phase === "cancelled";
  return rows.sort((a, b) => Number(settled(a)) - Number(settled(b)) || a.job - b.job);
}

/**
 * Finished jobs whose model the models list does not hold (yet, or any more),
 * as job id and model id. `gone` are those already known to be removed.
 */
export function unlistedResults(
  jobs: readonly Job[],
  installed: ReadonlySet<string>,
  gone: ReadonlySet<number> = new Set(),
): { job: number; model: string }[] {
  const out: { job: number; model: string }[] = [];
  for (const job of jobs) {
    if (!isInstallJob(job) || gone.has(job.id) || job.status.state !== "succeeded") continue;
    const model = job.status.model;
    if (model && !installed.has(model)) out.push({ job: job.id, model });
  }
  return out;
}

/** Whether a finished job is waiting for the models list to catch up. */
export function awaitingCatalog(
  jobs: readonly Job[],
  installed: ReadonlySet<string>,
  gone?: ReadonlySet<number>,
): boolean {
  return unlistedResults(jobs, installed, gone).length > 0;
}

/**
 * Which of `waiting` were removed, given a models listing requested after
 * their jobs were seen to succeed. The gateway records a model in the catalog
 * before it reports the job succeeded, so such a listing that lacks the model
 * means it was removed since, not that it is still arriving.
 */
export function removedSince(
  waiting: readonly { job: number; model: string }[],
  listedAfter: ReadonlySet<string>,
): number[] {
  return waiting.filter((entry) => !listedAfter.has(entry.model)).map((entry) => entry.job);
}

/** Pinned ids being downloaded right now, so the pinned list does not offer them twice. */
export function activePinned(jobs: readonly Job[]): Set<string> {
  return new Set(
    jobs
      .filter((job) => job.kind === "download" && isRunning(job) && job.subject?.source === "pinned")
      .map((job) => job.subject!.name),
  );
}

export const PHASE_LABEL: Record<Phase, string> = {
  queued: "Queued",
  resolving: "Preparing",
  downloading: "Downloading",
  verifying: "Verifying",
  reading: "Reading",
  finishing: "Adding",
  cancelling: "Cancelling",
  failed: "Failed",
  cancelled: "Cancelled",
};

/** The line under the bar: what is known, and nothing that is not. */
export function caption(row: PendingRow): string {
  switch (row.phase) {
    case "queued":
      return "Waiting to start";
    case "resolving":
      return "Finding the file and its expected digest";
    case "downloading":
    case "verifying":
    case "cancelling": {
      if (row.done === null) return "Stopping…";
      const verb = row.phase === "verifying" ? "checked" : "downloaded";
      if (row.total === null) return `${bytes(row.done)} ${verb} · size unknown`;
      return `${bytes(row.done)} of ${bytes(row.total)} · ${row.percent ?? 0}%`;
    }
    case "reading":
      return "Reading the model header";
    case "finishing":
      return "Adding to your models";
    case "cancelled":
      return row.kind === "download"
        ? "Cancelled. The partial download is kept, so downloading it again resumes."
        : "Cancelled.";
    case "failed":
      return row.error?.message ?? "The download failed.";
  }
}
