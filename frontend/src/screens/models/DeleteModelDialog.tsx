import { useEffect, useId, useRef, type KeyboardEvent } from "react";
import { createPortal } from "react-dom";
import { AlertTriangle } from "lucide-react";

import type { ApiError } from "../../api/client";
import type { CatalogRow, Job, RemovalOptions } from "../../api/types";
import { isLoopbackHost } from "../downloads/storageModel";
import { failureLead, PARTIAL_REMOVAL, removalPlan, type RemovalKind } from "./removal";

const FOCUSABLE = 'button:not([disabled]), [href], input:not([disabled]), [tabindex]:not([tabindex="-1"])';

/**
 * The confirmation before a model is deleted, or removed from the list.
 *
 * Two operations, two dialogs, never blurred (see `removal.ts`):
 *
 * - **Delete model** says the model file will be permanently deleted from
 *   disk, and shows that file's path on its own line. For an imported model it
 *   leads with a separate, stronger warning: the file is the user's own
 *   original, Lightweight never copied it, and it is the one that goes.
 * - **Remove from list** says the file stays where it is and nothing is
 *   deleted from disk.
 *
 * When removal has to wait — the model is loaded, or a download, import or
 * load is running — it says what must happen first, and the confirm button
 * stays disabled; nothing is unloaded or cancelled from here.
 *
 * Deleting an imported original is only possible on the computer running the
 * Gateway. The dialog always says so; opened from a page on another computer
 * it says that first, keeps the button disabled and points at “Remove from
 * list…”, which works from anywhere.
 *
 * A modal dialog in a portal over a dimmed page: focus starts on Cancel (the
 * safe choice), Tab stays inside, Escape cancels, and the parent returns focus
 * to whatever opened it. The text scrolls inside the dialog while the buttons
 * stay put, so they are on screen even at the smallest window. A failure is
 * shown inside the dialog, which stays open, so the user sees why and the
 * model is still there to act on.
 */
export function DeleteModelDialog({
  model,
  kind,
  jobs,
  working,
  error,
  onCancel,
  onConfirm,
  onOpenSettings,
}: {
  model: CatalogRow;
  kind: RemovalKind;
  jobs: readonly Job[];
  working: boolean;
  error: ApiError | null;
  onCancel: () => void;
  onConfirm: (request: RemovalOptions) => void;
  onOpenSettings: () => void;
}) {
  // The desktop app loads the panel from 127.0.0.1, so it is always "here".
  // A browser on another computer is not, and is told before confirming.
  const plan = removalPlan(model, jobs, kind, { onGatewayMachine: isLoopbackHost(window.location.hostname) });
  const titleId = useId();
  const bodyId = useId();
  const panel = useRef<HTMLDivElement>(null);
  const cancel = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    cancel.current?.focus();
  }, []);

  // A failure moves focus to its message, so it is read out at once.
  const errorBox = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (error) errorBox.current?.focus();
  }, [error]);

  function onKey(event: KeyboardEvent<HTMLDivElement>) {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      if (!working) onCancel();
      return;
    }
    if (event.key !== "Tab" || !panel.current) return;
    const focusable = [...panel.current.querySelectorAll<HTMLElement>(FOCUSABLE)];
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    if (!first || !last) return;
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  }

  const lead = error ? failureLead(error, model) : null;
  const partial = error?.code === PARTIAL_REMOVAL;

  return createPortal(
    <div
      className="dialog-scrim"
      onPointerDown={(event) => {
        // A press on the dimmed page cancels, as Escape does; not mid-request.
        if (event.target === event.currentTarget && !working) onCancel();
      }}
    >
      <div
        ref={panel}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={titleId}
        aria-describedby={bodyId}
        className={`dialog${plan.pathDeleted ? " dialog--destructive" : ""}`}
        data-removal={plan.kind}
        onKeyDown={onKey}
      >
        <div className="dialog__content">
          <h2 id={titleId} className="dialog__title">
            {plan.title}
          </h2>
          <div id={bodyId} className="dialog__body">
            {plan.warning && (
              <div className="notice notice--danger dialog__warning">
                <AlertTriangle size={18} aria-hidden="true" style={{ flex: "none", marginTop: 1 }} />
                <span>
                  <strong>Your original file will be deleted.</strong> {plan.warning}
                </span>
              </div>
            )}
            {plan.consequences.map((sentence) => (
              <p key={sentence}>{sentence}</p>
            ))}
          </div>
          {plan.path && (
            <div className={`dialog__file${plan.pathDeleted ? " dialog__file--deleted" : ""}`}>
              <span className="dialog__file-label">{plan.pathLabel}</span>
              <code className="dialog__path">{plan.path}</code>
            </div>
          )}
          {plan.blocked && (
            <div className="notice notice--warn dialog__notice" role="status">
              <AlertTriangle size={16} aria-hidden="true" style={{ flex: "none", marginTop: 1 }} />
              <span>{plan.blocked}</span>
            </div>
          )}
          {error && (
            <div
              ref={errorBox}
              tabIndex={-1}
              className={`notice ${partial ? "notice--warn" : "notice--danger"} dialog__notice`}
              role="alert"
            >
              <AlertTriangle size={16} aria-hidden="true" style={{ flex: "none", marginTop: 1 }} />
              <span>
                {lead && <strong>{lead} </strong>}
                {error.message}
                {error.remedies.map((remedy) => (
                  <span key={remedy.label} className="dialog__remedy">
                    {remedy.label}
                  </span>
                ))}
              </span>
            </div>
          )}
        </div>
        <div className="dialog__actions">
          {plan.loaded && (
            <button type="button" className="btn" disabled={working} onClick={onOpenSettings}>
              Open model settings
            </button>
          )}
          <button ref={cancel} type="button" className="btn" disabled={working} onClick={onCancel}>
            Cancel
          </button>
          <button
            type="button"
            className={`btn ${plan.pathDeleted ? "btn--destructive" : "btn--danger"}`}
            disabled={working || plan.blocked !== null}
            onClick={() => onConfirm(plan.request)}
          >
            {working ? (plan.pathDeleted ? "Deleting…" : "Removing…") : plan.confirm}
          </button>
        </div>
      </div>
    </div>,
    document.body,
  );
}
