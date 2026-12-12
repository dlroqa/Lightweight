import { RotateCcw, X } from "lucide-react";

import { Pill } from "../../components/Bits";
import { caption, PHASE_LABEL, type PendingRow, type Phase } from "./downloadModel";

const TONE: Record<Phase, "ok" | "warn" | "danger" | "info" | "accent" | "neutral"> = {
  queued: "neutral",
  resolving: "info",
  downloading: "accent",
  verifying: "info",
  reading: "info",
  finishing: "info",
  cancelling: "warn",
  failed: "danger",
  cancelled: "neutral",
};

const SOURCE: Record<PendingRow["source"], string> = {
  pinned: "Pinned model",
  link: "Direct link",
  file: "File on this machine",
  unknown: "Model",
};

/**
 * A model that is not in the catalog yet: one row of the Models table, with
 * the same eight columns as an installed model so the table keeps its shape.
 * The five descriptive columns hold the progress instead, because nothing in
 * them is known until the file has been read.
 */
export function DownloadRow({
  row,
  onCancel,
  onDismiss,
  onRetry,
}: {
  row: PendingRow;
  onCancel: (job: number) => void;
  onDismiss: (job: number) => void;
  onRetry?: (row: PendingRow) => void;
}) {
  const settled = row.phase === "failed" || row.phase === "cancelled";
  const running = !settled && row.phase !== "finishing";
  const text = caption(row);
  const verb = row.kind === "download" ? "download" : "import";
  return (
    <tr className={`pending-row pending-row--${row.phase}`} data-job={row.job}>
      <td>
        <div style={{ fontWeight: 600 }}>{row.title}</div>
        <div style={{ fontSize: 11.5, color: "var(--text-muted)" }}>
          {row.alias ? `${SOURCE[row.source]} · ${row.name}` : SOURCE[row.source]}
        </div>
      </td>
      <td colSpan={5}>
        <ProgressBar row={row} label={`${row.title}: ${verb} progress`} valueText={text} />
        <div
          className={`progress-caption tnum${row.phase === "failed" ? " progress-caption--danger" : ""}`}
        >
          <span>{text}</span>
          {row.phase === "failed" && row.error?.remedies[0] && (
            <span className="progress-caption__remedy">{row.error.remedies[0].label}</span>
          )}
        </div>
      </td>
      <td aria-live="polite">
        <Pill tone={TONE[row.phase]} dot={row.phase === "downloading"}>
          {PHASE_LABEL[row.phase]}
        </Pill>
      </td>
      <td style={{ width: 40, whiteSpace: "nowrap" }}>
        {running && (
          <button
            type="button"
            className="btn btn--icon btn--ghost"
            disabled={row.phase === "cancelling"}
            onClick={() => onCancel(row.job)}
            aria-label={`Cancel the ${verb} of ${row.title}`}
            title={`Cancel ${verb}`}
          >
            <X size={16} />
          </button>
        )}
        {settled && (
          <span style={{ display: "inline-flex", gap: 4 }}>
            {onRetry && row.kind === "download" && row.source === "pinned" && (
              <button
                type="button"
                className="btn btn--icon btn--ghost"
                onClick={() => onRetry(row)}
                aria-label={`Download ${row.title} again`}
                title="Download again"
              >
                <RotateCcw size={15} />
              </button>
            )}
            <button
              type="button"
              className="btn btn--icon btn--ghost"
              onClick={() => onDismiss(row.job)}
              aria-label={`Dismiss ${row.title}`}
              title="Dismiss"
            >
              <X size={16} />
            </button>
          </span>
        )}
      </td>
    </tr>
  );
}

/**
 * Determinate when the job reported a total, indeterminate when it did not —
 * an unknown size is never drawn as a guess. Settled rows keep an empty track
 * so the row does not change height as it settles.
 */
function ProgressBar({
  row,
  label,
  valueText,
}: {
  row: PendingRow;
  label: string;
  valueText: string;
}) {
  const busy = row.phase !== "failed" && row.phase !== "cancelled";
  const indeterminate = busy && row.percent === null;
  return (
    <div
      className={`progress progress--${row.phase}${indeterminate ? " progress--indeterminate" : ""}`}
      role="progressbar"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      {...(row.percent !== null ? { "aria-valuenow": row.percent } : {})}
      aria-valuetext={valueText}
      aria-busy={busy}
    >
      {busy && (
        <div
          className="progress__fill"
          style={indeterminate ? undefined : { transform: `scaleX(${(row.percent ?? 0) / 100})` }}
        />
      )}
    </div>
  );
}
