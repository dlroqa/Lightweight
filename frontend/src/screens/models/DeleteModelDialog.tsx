import { useEffect, useId, useRef, type KeyboardEvent } from "react";
import { createPortal } from "react-dom";
import { AlertTriangle } from "lucide-react";

import type { ApiError } from "../../api/client";
import type { CatalogRow, Job } from "../../api/types";
import { removalPlan } from "./removal";

const FOCUSABLE = 'button:not([disabled]), [href], input:not([disabled]), [tabindex]:not([tabindex="-1"])';

/**
 * The confirmation before a model is removed.
 *
 * Says, before anything happens, what will happen to the model's file: deleted
 * when Lightweight downloaded it, kept when it was imported. When removal has
 * to wait — the model is loaded, or a download, import or load is running — it
 * says what must happen first, and the confirm button stays disabled; nothing
 * is unloaded or cancelled from here.
 *
 * A modal dialog in a portal over a dimmed page: focus starts on Cancel (the
 * safe choice), Tab stays inside, Escape cancels, and the parent returns focus
 * to whatever opened it. A failure is shown inside the dialog, which stays
 * open, so the user sees why and the model is still there to act on.
 */
export function DeleteModelDialog({
  model,
  jobs,
  working,
  error,
  onCancel,
  onConfirm,
  onOpenSettings,
}: {
  model: CatalogRow;
  jobs: readonly Job[];
  working: boolean;
  error: ApiError | null;
  onCancel: () => void;
  onConfirm: (deleteFile: boolean) => void;
  onOpenSettings: () => void;
}) {
  const plan = removalPlan(model, jobs);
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
        className="dialog"
        onKeyDown={onKey}
      >
        <h2 id={titleId} className="dialog__title">
          {plan.title}
        </h2>
        <div id={bodyId} className="dialog__body">
          {plan.consequences.map((sentence) => (
            <p key={sentence}>{sentence}</p>
          ))}
        </div>
        {plan.path && (
          <div className="dialog__file">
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
          <div ref={errorBox} tabIndex={-1} className="notice notice--danger dialog__notice" role="alert">
            <AlertTriangle size={16} aria-hidden="true" style={{ flex: "none", marginTop: 1 }} />
            <span>
              {/* Only the gateway's own refusal proves nothing changed; a
                  request that never got an answer proves nothing either way. */}
              {error.status !== 0 && <strong>Nothing was removed. </strong>}
              {error.message}
              {error.remedies.map((remedy) => (
                <span key={remedy.label} className="dialog__remedy">
                  {remedy.label}
                </span>
              ))}
            </span>
          </div>
        )}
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
            className="btn btn--danger"
            disabled={working || plan.blocked !== null}
            onClick={() => onConfirm(plan.deleteFile)}
          >
            {working ? "Removing…" : plan.confirm}
          </button>
        </div>
      </div>
    </div>,
    document.body,
  );
}
