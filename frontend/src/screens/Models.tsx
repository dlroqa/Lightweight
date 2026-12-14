import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Download, FolderOpen, HardDriveDownload, ListX, RefreshCw, Settings as SettingsIcon, Trash2 } from "lucide-react";

import { api, ApiError, followJob } from "../api/client";
import { bytes, contextLength, parameters } from "../api/format";
import type { CatalogRow, Estimate, ModelDetail, RemovalOptions } from "../api/types";
import { wasRead } from "../api/types";
import { Card } from "../components/Card";
import { Empty, ErrorState, Loading, Pill, Row } from "../components/Bits";
import { TopBar } from "../components/Shell";
import { usePoll } from "../hooks/usePoll";
import { DownloadRow } from "./downloads/DownloadRow";
import { StorageLocation } from "./downloads/StorageLocation";
import { desktopShell, useSameMachine } from "./downloads/desktopShell";
import { fileBrowseOffered, importPathNote } from "./downloads/storageModel";
import {
  awaitingCatalog,
  isInstallJob,
  isRunning,
  pendingRows,
  removedSince,
  unlistedResults,
  type PendingRow,
} from "./downloads/downloadModel";
import { DeleteModelDialog } from "./models/DeleteModelDialog";
import { RowActions } from "./models/RowActions";
import { displayName, PARTIAL_REMOVAL, removalOutcome, type RemovalKind } from "./models/removal";

/** Where dismissed download outcomes are remembered for this window. */
const DISMISSED_KEY = "hermes.models.dismissed-jobs";

function readDismissed(): Set<number> {
  try {
    const raw = window.sessionStorage.getItem(DISMISSED_KEY);
    const ids: unknown = raw ? JSON.parse(raw) : [];
    return new Set(Array.isArray(ids) ? ids.filter((id): id is number => typeof id === "number") : []);
  } catch {
    return new Set();
  }
}

export function Models() {
  const models = usePoll(api.models, 4000);
  // Downloads and imports in flight. Polled every second while one is running
  // (the gateway reports at most one update per whole percent, so this is
  // every update a person could see), and at the list's own pace otherwise.
  const [watching, setWatching] = useState(false);
  const jobs = usePoll(api.jobs, watching ? 1000 : 4000);
  const seen = useRef(new Set<number>());
  const [cancelling, setCancelling] = useState<Set<number>>(() => new Set());
  const [dismissed, setDismissed] = useState<Set<number>>(readDismissed);
  const installed = useMemo(
    () => new Set((models.data ?? []).map((model) => model.id)),
    [models.data],
  );
  const jobList = jobs.data ?? [];
  // Finished jobs whose model this window has seen in the list.
  const arrived = useRef(new Set<number>());
  for (const job of jobList) {
    if (isInstallJob(job) && isRunning(job)) seen.current.add(job.id);
    if (isInstallJob(job) && job.status.state === "succeeded" && job.status.model && installed.has(job.status.model)) {
      arrived.current.add(job.id);
    }
  }
  // Finished jobs whose model was removed since (here, by another client or
  // with the CLI): never shown again as "Adding to your models".
  const [gone, setGone] = useState<Set<number>>(() => new Set());
  const pending = pendingRows(jobList, {
    installed,
    seen: seen.current,
    dismissed,
    cancelling,
    now: Date.now(),
    gone,
  });
  const anyRunning = jobList.some((job) => isInstallJob(job) && isRunning(job));
  const catching = awaitingCatalog(jobList, installed, gone);
  // A finished job's model missing from the list is either still arriving or
  // already removed. It was removed when this window has seen it listed, or
  // when the job had already finished before this window saw it run (after a
  // reload, say) and a listing asked for now still lacks it: the gateway
  // records the model before it reports the job done. A download watched to
  // its end here keeps "Adding" until the list holds it, as before.
  const unlistedKey = JSON.stringify(
    unlistedResults(jobList, installed, gone).filter(
      (entry) => arrived.current.has(entry.job) || !seen.current.has(entry.job),
    ),
  );
  useEffect(() => {
    const waiting = JSON.parse(unlistedKey) as { job: number; model: string }[];
    if (waiting.length === 0) return;
    let live = true;
    void api
      .models()
      .then((rows) => {
        if (!live) return;
        const removedJobs = removedSince(waiting, new Set(rows.map((row) => row.id)));
        if (removedJobs.length > 0) setGone((current) => new Set([...current, ...removedJobs]));
      })
      .catch(() => {});
    return () => {
      live = false;
    };
  }, [unlistedKey]);
  useEffect(() => setWatching(anyRunning || catching), [anyRunning, catching]);
  // A finished download is reconciled with the catalog: the listing is asked
  // again until it holds the new model, and the pending row then gives way to
  // the installed one.
  const refreshModels = models.refresh;
  useEffect(() => {
    if (catching) refreshModels();
  }, [catching, jobs.data, refreshModels]);
  // A cancel is "cancelling" only until the job settles.
  useEffect(() => {
    setCancelling((current) => {
      const still = new Set([...current].filter((id) => jobList.some((job) => job.id === id && isRunning(job))));
      return still.size === current.size ? current : still;
    });
    // Keyed on the response itself: jobList is derived from it.
  }, [jobs.data]);

  const [selected, setSelected] = useState<string | null>(null);
  const [detail, setDetail] = useState<ModelDetail | null>(null);
  const [detailError, setDetailError] = useState<ApiError | null>(null);
  const [busy, setBusy] = useState(false);
  // An `ApiError` rather than a string, so the remedies the gateway sends
  // reach the screen. A refused load is the case that matters: it arrives with
  // "Reduce the context to N tokens" and "Quantize the KV cache" attached.
  const [failure, setFailure] = useState<ApiError | null>(null);
  const [adding, setAdding] = useState(false);

  // Removing a model: which one the confirmation is open for (with the button
  // that opened it, to give focus back), the request in flight, and its
  // failure. The outcome of the last removal is said once, above the table.
  // `kind` is which of the two operations the dialog is for: "delete" (the
  // file and the entry) or "list-only" (the entry; the file stays).
  const [removing, setRemoving] = useState<{
    model: CatalogRow;
    kind: RemovalKind;
    trigger: HTMLElement | null;
  } | null>(null);
  const [removeWorking, setRemoveWorking] = useState(false);
  const [removeError, setRemoveError] = useState<ApiError | null>(null);
  const [removed, setRemoved] = useState<string | null>(null);
  const removedNotice = useRef<HTMLDivElement>(null);
  // "Model settings" opens the detail card and moves focus there.
  const [focusDetail, setFocusDetail] = useState(false);

  // The list is polled; the detail is fetched only for the row in hand. That
  // split is the whole reason the detail endpoint exists — it opens the GGUF,
  // and doing that per row per poll would make watching the list cost more than
  // using it.
  // What the user is weighing. Both are per-load: a context is judged by the
  // estimate beside it, and a KV type trades output quality, which no estimate
  // judges — so neither is stored as a gateway-wide default here.
  const [wanted, setWanted] = useState<LoadChoice>({});

  // What this engine accepts, and what a load would use if asked nothing. Both
  // come from the gateway rather than from a list kept here: the engine's real
  // set is read from its own `--help` at the pinned build, and a copy in the
  // panel would be a second answer waiting to go stale.
  const gateway = usePoll(api.gateway, 0);
  // `thread_choices` has been served by /api/v1/system since M6b.1 and read by
  // nothing. This is what reads it.
  const system = usePoll(api.system, 0);
  const kvTypes = gateway.data?.engine_capabilities.kv_cache_types ?? [];
  const refused =
    wasRead(detail?.estimate) && detail.estimate.verdict === "insufficient";

  useEffect(() => {
    if (!selected) {
      setDetail(null);
      return;
    }
    let cancelled = false;
    setDetailError(null);
    void api
      .model(selected, wanted)
      .then((loaded) => !cancelled && setDetail(loaded))
      .catch((cause: ApiError) => !cancelled && setDetailError(cause));
    return () => {
      cancelled = true;
    };
  }, [selected, wanted]);

  // A different model is a different set of choices; carrying the last one over
  // would price a context this model may not support.
  useEffect(() => setWanted({}), [selected]);

  const refreshJobs = jobs.refresh;
  const cancelJob = useCallback(
    async (id: number) => {
      setCancelling((current) => new Set(current).add(id));
      try {
        await api.cancelJob(id);
      } catch (cause) {
        setCancelling((current) => {
          const next = new Set(current);
          next.delete(id);
          return next;
        });
        // A job that finished first is not a failure worth showing.
        if (!(cause instanceof ApiError && cause.code === "job_finished")) {
          setFailure(cause instanceof ApiError ? cause : new ApiError(0, "unexpected", String(cause), []));
        }
      }
      refreshJobs();
    },
    [refreshJobs],
  );

  const dismissJob = useCallback((id: number) => {
    setDismissed((current) => {
      const next = new Set(current).add(id);
      try {
        window.sessionStorage.setItem(DISMISSED_KEY, JSON.stringify([...next]));
      } catch {
        // Storage is a convenience: without it, a dismissal lasts until reload.
      }
      return next;
    });
  }, []);

  const retryPinned = useCallback(
    async (row: PendingRow) => {
      try {
        await api.downloadModel({ id: row.name, alias: row.alias });
        dismissJob(row.job);
      } catch (cause) {
        setFailure(cause instanceof ApiError ? cause : new ApiError(0, "unexpected", String(cause), []));
      }
      refreshJobs();
    },
    [dismissJob, refreshJobs],
  );

  /** The live row for the model the dialog is about, or its snapshot. */
  const removingRow = removing
    ? (models.data?.find((model) => model.id === removing.model.id) ?? removing.model)
    : null;

  function openSettings(id: string) {
    setSelected(id);
    setFocusDetail(true);
  }

  useEffect(() => {
    if (!focusDetail || !selected) return;
    const card = document.querySelector<HTMLElement>("section.model-details");
    if (!card) return;
    // Focusable from script only, so Tab order is unchanged.
    card.setAttribute("tabindex", "-1");
    card.scrollIntoView({ block: "start" });
    card.focus({ preventScroll: true });
    setFocusDetail(false);
  }, [focusDetail, selected]);

  function closeRemoval() {
    const trigger = removing?.trigger;
    setRemoving(null);
    setRemoveError(null);
    if (trigger?.isConnected) trigger.focus();
  }

  async function confirmRemoval(request: RemovalOptions) {
    if (!removingRow) return;
    const model = removingRow;
    setRemoveWorking(true);
    setRemoveError(null);
    try {
      const report = await api.removeModel(model.id, request);
      if (selected === model.id) setSelected(null);
      setRemoving(null);
      setRemoved(removalOutcome(model, report));
    } catch (cause) {
      const error =
        cause instanceof ApiError
          ? cause
          : new ApiError(0, "unexpected", cause instanceof Error ? cause.message : String(cause), []);
      // What is really there decides what is said: a request whose answer was
      // lost may still have removed the model, and the dialog must not then
      // claim that nothing happened.
      const listed = await api.models().catch(() => null);
      if (error.code === PARTIAL_REMOVAL) {
        // The file is gone and the entry is not: said as exactly that, in the
        // dialog, which stays open on the (now missing) row so removing it
        // again finishes the job. The list is refreshed below.
        setRemoveError(error);
      } else if (listed && !listed.some((row) => row.id === model.id)) {
        if (selected === model.id) setSelected(null);
        setRemoving(null);
        setRemoved(
          `“${displayName(model)}” is no longer in your models, but the answer to the request was lost (${error.message}). Check whether its file is still at ${model.path}.`,
        );
      } else {
        setRemoveError(error);
      }
    } finally {
      setRemoveWorking(false);
      models.refresh();
    }
  }

  useEffect(() => {
    if (removed) removedNotice.current?.focus();
  }, [removed]);

  async function act(work: () => Promise<unknown>) {
    setBusy(true);
    setFailure(null);
    try {
      await work();
      models.refresh();
      if (selected) setDetail(await api.model(selected, wanted).catch(() => null));
    } catch (cause) {
      setFailure(
        cause instanceof ApiError
          ? cause
          : new ApiError(
              0,
              "unexpected",
              cause instanceof Error ? cause.message : String(cause),
              [],
            ),
      );
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      <TopBar
        title="Models"
        subtitle="Manage your local models"
        actions={
          <>
            <button
              type="button"
              className="btn"
              onClick={() => setAdding((current) => !current)}
            >
              <Download size={16} />
              Add model
            </button>
            <button
              type="button"
              className="btn btn--icon"
              onClick={models.refresh}
              aria-label="Refresh the model list"
            >
              <RefreshCw size={15} />
            </button>
          </>
        }
      />

      <div className="page">
        {removed && (
          <div
            ref={removedNotice}
            tabIndex={-1}
            className="notice notice--info removed-notice"
            role="status"
          >
            <span style={{ flex: 1 }}>{removed}</span>
            <button
              type="button"
              className="btn btn--ghost removed-notice__close"
              aria-label="Dismiss this message"
              onClick={() => setRemoved(null)}
            >
              ×
            </button>
          </div>
        )}
        {failure && (
          <div className="notice notice--danger">
            <ErrorState error={failure} />
          </div>
        )}
        {adding && (
          <AddModel
            onDone={() => {
              setAdding(false);
              models.refresh();
              jobs.refresh();
            }}
          />
        )}

        <Card flush>
          {models.loading && !models.data ? (
            <Loading what="models" />
          ) : models.error ? (
            <ErrorState error={models.error} onRetry={models.refresh} />
          ) : (models.data?.length ?? 0) === 0 && pending.length === 0 ? (
            <Empty
              title="No models installed"
              hint="Paste a direct .gguf link, or import a file already on this machine."
            />
          ) : (
            <div className="scroll-x table-fit">
              <table className="table">
                <thead>
                  <tr>
                    <th>Model</th>
                    <th>Parameters</th>
                    <th>Quantization</th>
                    <th>Size</th>
                    <th>Context</th>
                    <th>Integrity</th>
                    <th>Status</th>
                    <th aria-label="Actions" />
                  </tr>
                </thead>
                <tbody>
                  {pending.map((row) => (
                    <DownloadRow
                      key={`job-${row.job}`}
                      row={row}
                      onCancel={(id) => void cancelJob(id)}
                      onDismiss={dismissJob}
                      onRetry={(retry) => void retryPinned(retry)}
                    />
                  ))}
                  {models.data?.map((model) => (
                    <ModelRow
                      key={model.id}
                      model={model}
                      selected={model.id === selected}
                      onSelect={() =>
                        setSelected((current) =>
                          current === model.id ? null : model.id,
                        )
                      }
                      onSettings={() => openSettings(model.id)}
                      onRemove={(kind, trigger) => {
                        setRemoveError(null);
                        setRemoved(null);
                        setRemoving({ model, kind, trigger });
                      }}
                    />
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </Card>

        {selected && (
          <Card
            className="model-details"
            title="Model details"
            action={
              detail?.state === "loaded" ? (
                <button
                  type="button"
                  className="btn btn--danger"
                  disabled={busy}
                  onClick={() => void act(api.unloadModel)}
                >
                  Unload model
                </button>
              ) : (
                <div style={{ display: "flex", gap: 8 }}>
                  {refused && (
                    // Only when the estimate says it will not fit. A control
                    // that is never needed is never shown.
                    <button
                      type="button"
                      className="btn btn--danger"
                      disabled={busy}
                      onClick={() =>
                        void act(async () => {
                          const job = await api.loadModel(selected, {
                            ...wanted,
                            force: true,
                          });
                          await followJob(job.job);
                        })
                      }
                    >
                      Load anyway
                    </button>
                  )}
                  <button
                    type="button"
                    className="btn btn--primary"
                    disabled={busy || detail?.state === "missing"}
                    onClick={() =>
                      void act(async () => {
                        // Followed to the end: the 202 only says the job
                        // started, and a refusal arrives inside it.
                        const job = await api.loadModel(selected, wanted);
                        await followJob(job.job);
                      })
                    }
                  >
                    {busy ? "Working…" : "Load model"}
                  </button>
                </div>
              )
            }
          >
            {detailError ? (
              <ErrorState error={detailError} />
            ) : !detail ? (
              <Loading what="the model" />
            ) : (
              <ModelDetailBody
                detail={detail}
                onAliasSaved={(saved) => {
                  // The detail keeps its header and estimate; only the name moved.
                  setDetail((current) =>
                    current ? { ...current, alias: saved.alias } : current,
                  );
                  models.refresh();
                }}
                wanted={wanted}
                onWant={setWanted}
                kvTypes={kvTypes}
                defaultKvType={gateway.data?.defaults.kv_type}
                threadChoices={system.data?.cpu.thread_choices ?? []}
                defaultThreads={
                  gateway.data?.defaults.threads ??
                  system.data?.cpu.default_threads
                }
                loadModes={gateway.data?.defaults.load_modes ?? []}
                defaultUbatch={gateway.data?.defaults.ubatch}
              />
            )}
          </Card>
        )}
      </div>

      {removingRow && (
        <DeleteModelDialog
          model={removingRow}
          kind={removing?.kind ?? "delete"}
          jobs={jobList}
          working={removeWorking}
          error={removeError}
          onCancel={closeRemoval}
          onConfirm={(request) => void confirmRemoval(request)}
          onOpenSettings={() => {
            const id = removingRow.id;
            setRemoving(null);
            setRemoveError(null);
            openSettings(id);
          }}
        />
      )}
    </>
  );
}

function ModelRow({
  model,
  selected,
  onSelect,
  onSettings,
  onRemove,
}: {
  model: CatalogRow;
  selected: boolean;
  onSelect: () => void;
  onSettings: () => void;
  onRemove: (kind: RemovalKind, trigger: HTMLElement | null) => void;
}) {
  return (
    <tr
      className={selected ? "is-selected" : undefined}
      onClick={onSelect}
      style={{ cursor: "pointer" }}
    >
      <td>
        {/* The alias leads when there is one: it is the name clients use. The
            id stays beside it, because it is the one that never changes. */}
        <div style={{ fontWeight: 600 }}>{model.alias ?? model.name}</div>
        <div style={{ fontSize: 11.5, color: "var(--text-muted)" }}>
          {model.alias ? `${model.name} · ${model.id}` : model.id}
        </div>
      </td>
      <td className="tnum">{parameters(model.param_count)}</td>
      <td>{model.quantization ?? "—"}</td>
      <td className="tnum">{bytes(model.bytes)}</td>
      <td className="tnum">{contextLength(model.context_length)}</td>
      <td>
        {/* `recorded, not verified` is said in words, as the CLI says it. */}
        <span style={{ fontSize: 12, color: "var(--text-muted)" }}>
          {model.integrity_label}
        </span>
      </td>
      <td>
        {model.state === "loaded" ? (
          <Pill tone="ok">Loaded</Pill>
        ) : model.state === "missing" ? (
          <Pill tone="danger">Missing</Pill>
        ) : (
          <Pill tone="neutral">Available</Pill>
        )}
      </td>
      <td className="row-actions" onClick={(event) => event.stopPropagation()}>
        <RowActions
          label={`Actions for ${displayName(model)}`}
          actions={[
            {
              label: "Model settings",
              icon: <SettingsIcon size={16} />,
              onSelect: () => onSettings(),
            },
            // Two separate operations, labelled apart: only "Delete model…"
            // deletes anything from disk, and it is the one drawn in danger.
            {
              label: "Remove from list…",
              icon: <ListX size={16} />,
              onSelect: (trigger) => onRemove("list-only", trigger),
            },
            {
              label: "Delete model…",
              icon: <Trash2 size={16} />,
              danger: true,
              onSelect: (trigger) => onRemove("delete", trigger),
            },
          ]}
        />
      </td>
    </tr>
  );
}

/**
 * What the user has chosen for the next load.
 *
 * Every field optional and absent by default: an unset control means "whatever
 * the gateway would do", which is exactly what the request body means too.
 */
export interface LoadChoice {
  ctx?: number;
  kv_type?: string;
  threads?: number;
  ubatch?: number;
  load_mode?: string;
}

function ModelDetailBody({
  detail,
  onAliasSaved,
  wanted,
  onWant,
  kvTypes,
  defaultKvType,
  threadChoices,
  defaultThreads,
  loadModes,
  defaultUbatch,
}: {
  detail: ModelDetail;
  onAliasSaved: (saved: CatalogRow) => void;
  wanted: LoadChoice;
  onWant: (wanted: LoadChoice) => void;
  kvTypes: string[];
  defaultKvType?: string;
  threadChoices: number[];
  defaultThreads?: number;
  loadModes: string[];
  defaultUbatch?: number;
}) {
  const presets = detail.header?.context_presets ?? [];
  const chosenCtx = wasRead(detail.estimate)
    ? detail.estimate.params.n_ctx
    : undefined;
  return (
    <>
      <div
        style={{
          display: "flex",
          alignItems: "center",
          gap: 10,
          flexWrap: "wrap",
          marginBottom: 16,
        }}
      >
        <span style={{ fontSize: 16, fontWeight: 600 }}>
          {detail.alias ?? detail.name}
        </span>
        <Pill tone="accent">GGUF</Pill>
        {detail.state === "loaded" && <Pill tone="ok">Loaded</Pill>}
        {!detail.supported && (
          <Pill tone="warn">The pinned engine cannot run this architecture</Pill>
        )}
      </div>

      <AliasEditor
        key={detail.id}
        model={detail}
        onSaved={onAliasSaved}
      />

      {detail.state === "missing" && (
        <div className="notice notice--warn" style={{ marginBottom: 16 }}>
          The file is not where the catalog recorded it. The entry is kept rather
          than forgotten — the drive may simply not be mounted.
        </div>
      )}

      <div
        className="grid"
        style={{ gridTemplateColumns: "repeat(auto-fit, minmax(240px, 1fr))" }}
      >
        <div>
          <Row label="Model id">{detail.id}</Row>
          <Row label="Name">{detail.name}</Row>
          <Row label="Architecture">{detail.architecture.toUpperCase()}</Row>
          <Row label="Parameters">{parameters(detail.param_count)}</Row>
          <Row label="Quantization">{detail.quantization ?? "—"}</Row>
          <Row label="File size">{bytes(detail.bytes)}</Row>
          {detail.header && (
            <>
              <Row label="Vocab size">
                {detail.header.vocab_size?.toLocaleString() ?? "—"}
              </Row>
              <Row label="Hidden size">
                {detail.header.embedding_length?.toLocaleString() ?? "—"}
              </Row>
            </>
          )}
        </div>
        <div>
          {detail.header && (
            <>
              <Row label="Layers">{detail.header.block_count ?? "—"}</Row>
              <Row label="Attention heads">{detail.header.head_count ?? "—"}</Row>
              <Row label="KV heads">
                {detail.header.head_count_kv?.[0] ?? "—"}
              </Row>
              <Row label="Trained context">
                {contextLength(detail.header.context_length)}
              </Row>
              <Row label="Tensors">
                {detail.header.tensor_count.toLocaleString()}
              </Row>
            </>
          )}
          <Row label="Integrity">{detail.integrity_label}</Row>
        </div>
      </div>

      <div
        style={{
          display: "grid",
          gridTemplateColumns: "repeat(auto-fit, minmax(180px, 1fr))",
          gap: 12,
          marginTop: 16,
        }}
      >
          {presets.length > 0 && (
            <div className="field">
              <label className="field__label" htmlFor="load-ctx">
                Context
              </label>
              <select
                id="load-ctx"
                className="select tnum"
                value={wanted.ctx ?? ""}
                onChange={(event) =>
                  onWant({
                    ...wanted,
                    ctx: event.target.value ? Number(event.target.value) : undefined,
                  })
                }
              >
                <option value="">
                  {sourceLabel(detail.context_source, chosenCtx)}
                </option>
                {presets.map((preset) => (
                  <option key={preset} value={preset}>
                    {contextLength(preset)}
                  </option>
                ))}
              </select>
            </div>
          )}
          {kvTypes.length > 0 && (
            <div className="field">
              <label className="field__label" htmlFor="load-kv">
                KV cache type
              </label>
              <select
                id="load-kv"
                className="select"
                value={wanted.kv_type ?? ""}
                onChange={(event) =>
                  onWant({ ...wanted, kv_type: event.target.value || undefined })
                }
              >
                <option value="">{defaultKvType ?? "default"} (default)</option>
                {kvTypes.map((kind) => (
                  <option key={kind} value={kind}>
                    {kind}
                  </option>
                ))}
              </select>
            </div>
          )}
          {threadChoices.length > 0 && (
            <div className="field">
              <label className="field__label" htmlFor="load-threads">
                Threads
              </label>
              <select
                id="load-threads"
                className="select tnum"
                value={wanted.threads ?? ""}
                onChange={(event) =>
                  onWant({
                    ...wanted,
                    threads: event.target.value
                      ? Number(event.target.value)
                      : undefined,
                  })
                }
              >
                <option value="">
                  {defaultThreads ?? "physical cores"} (default)
                </option>
                {threadChoices.map((count) => (
                  <option key={count} value={count}>
                    {count}
                  </option>
                ))}
              </select>
            </div>
          )}
          <div className="field">
            <label className="field__label" htmlFor="load-ubatch">
              Physical batch
            </label>
            <select
              id="load-ubatch"
              className="select tnum"
              value={wanted.ubatch ?? ""}
              onChange={(event) =>
                onWant({
                  ...wanted,
                  ubatch: event.target.value
                    ? Number(event.target.value)
                    : undefined,
                })
              }
            >
              <option value="">{defaultUbatch ?? 512} (default)</option>
              {UBATCH_CHOICES.map((size) => (
                <option key={size} value={size}>
                  {size}
                </option>
              ))}
            </select>
          </div>
          {loadModes.length > 0 && (
            <div className="field">
              <label className="field__label" htmlFor="load-mode">
                Weight loading
              </label>
              <select
                id="load-mode"
                className="select"
                value={wanted.load_mode ?? ""}
                onChange={(event) =>
                  onWant({
                    ...wanted,
                    load_mode: event.target.value || undefined,
                  })
                }
              >
                <option value="">auto (default)</option>
                {loadModes
                  .filter((mode) => mode !== "auto")
                  .map((mode) => (
                    <option key={mode} value={mode}>
                      {mode}
                    </option>
                  ))}
              </select>
            </div>
          )}
      </div>
      {wanted.load_mode?.includes("mlock") && (
        <div className="notice notice--warn" style={{ marginTop: 10 }}>
          Locking keeps the weights out of swap, and locked pages cannot be
          reclaimed — so this load is refused unless the estimate is
          comfortable, and it is checked against this user&rsquo;s
          locked-memory allowance before the engine starts.
        </div>
      )}
      {wanted.ubatch !== undefined && (
        <div className="card__note" style={{ marginTop: 8 }}>
          A larger physical batch raises prompt-processing throughput and the
          compute buffers with it. The estimate below is for the size chosen.
        </div>
      )}

      {wasRead(detail.estimate) ? (
        <EstimatePanel estimate={detail.estimate} />
      ) : (
        detail.estimate && (
          <div className="notice notice--warn">
            No memory verdict: {detail.estimate.message}
          </div>
        )
      )}
    </>
  );
}

function EstimatePanel({ estimate }: { estimate: Estimate }) {
  const tone =
    estimate.verdict === "safe"
      ? "ok"
      : estimate.verdict === "insufficient"
        ? "danger"
        : "warn";

  const parts = [
    { label: "Weights", value: estimate.weights, color: "var(--series-1)" },
    { label: "KV cache", value: estimate.kv_cache, color: "var(--series-2)" },
    { label: "Compute", value: estimate.compute, color: "var(--series-3)" },
    { label: "Overhead", value: estimate.overhead, color: "var(--series-4)" },
  ];

  return (
    <div
      style={{
        marginTop: 20,
        paddingTop: 16,
        borderTop: "1px solid var(--rule)",
      }}
    >
      <div
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          gap: 12,
          marginBottom: 12,
          flexWrap: "wrap",
        }}
      >
        <span style={{ fontWeight: 600, fontSize: 14 }}>
          Memory estimate at {estimate.params.n_ctx.toLocaleString()} tokens
        </span>
        <Pill tone={tone}>{estimate.verdict}</Pill>
      </div>

      <div
        style={{
          display: "flex",
          height: 10,
          borderRadius: 999,
          overflow: "hidden",
          background: "var(--neutral-soft)",
          marginBottom: 10,
        }}
        role="img"
        aria-label={`Estimated ${bytes(estimate.total)} against a budget of ${bytes(estimate.budget)}`}
      >
        {parts.map((part) => (
          <div
            key={part.label}
            style={{
              width: `${Math.min(100, (part.value / Math.max(estimate.total, estimate.budget)) * 100)}%`,
              background: part.color,
            }}
          />
        ))}
      </div>

      <div style={{ display: "flex", flexWrap: "wrap", gap: 16, fontSize: 12 }}>
        {parts.map((part) => (
          <span key={part.label} style={{ display: "flex", alignItems: "center", gap: 6 }}>
            <span
              className="dot"
              style={{ color: part.color, width: 8, height: 8 }}
            />
            {part.label}
            <strong className="tnum">{bytes(part.value)}</strong>
          </span>
        ))}
      </div>

      <div style={{ marginTop: 12 }}>
        <Row label="Total required">{bytes(estimate.total)}</Row>
        <Row label="Available to spend">{bytes(estimate.budget)}</Row>
        {estimate.reclaimable > 0 && (
          <Row label="Of which reclaimable">
            {bytes(estimate.reclaimable)} held by the model this would replace
          </Row>
        )}
        <Row label="Confidence">{estimate.confidence}</Row>
      </div>

      {estimate.verdict === "tight" && (
        <div className="notice notice--warn" style={{ marginTop: 12 }}>
          This fits, but inside the safety margin. It will probably work;
          another application growing could push it into an OOM kill.
        </div>
      )}
      {estimate.confidence !== "measured" && (
        <div className="notice notice--info" style={{ marginTop: 12 }}>
          This estimate uses the shipped coefficients rather than a measurement
          from this machine, so it is an upper bound rather than a prediction.
        </div>
      )}
      {estimate.confidence === "measured" && (
        <div className="notice notice--info" style={{ marginTop: 12 }}>
          The compute and overhead figures come from a benchmark of this machine,
          this engine build and these exact settings. Weights and the KV cache
          are computed from the file either way.
        </div>
      )}
      {estimate.missing.length > 0 && (
        <div className="notice notice--warn" style={{ marginTop: 8 }}>
          Incomplete: the header did not carry {estimate.missing.join(", ")}.
        </div>
      )}
    </div>
  );
}

/**
 * Why the context on offer is the one on offer.
 *
 * The same three sentences `hermes serve` prints, so the CLI and the panel
 * cannot describe the same decision differently.
 */
function sourceLabel(
  source: ModelDetail["context_source"],
  n_ctx?: number,
): string {
  const size = n_ctx === undefined ? "" : ` (${contextLength(n_ctx)})`;
  switch (source) {
    case "setting":
      return `Your default context length${size}`;
    case "requested":
      return `As requested${size}`;
    default:
      return `Fit to this machine${size}`;
  }
}

/**
 * The model's alias: the short name clients see in `/v1/models` and may send
 * as `model`.
 *
 * Saved explicitly rather than on every keystroke, because a rename takes
 * effect for every client at once and the old name stops working. A refusal —
 * the name is taken, or reserved — is shown under the field it is about.
 */
function AliasEditor({
  model,
  onSaved,
}: {
  model: CatalogRow;
  onSaved: (saved: CatalogRow) => void;
}) {
  const [draft, setDraft] = useState(model.alias ?? "");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);

  const trimmed = draft.trim();
  const unchanged = trimmed === (model.alias ?? "");

  async function save(alias: string | null) {
    setSaving(true);
    setError(null);
    setSaved(false);
    try {
      const row = await api.setAlias(model.id, alias);
      setDraft(row.alias ?? "");
      setSaved(true);
      onSaved(row);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setSaving(false);
    }
  }

  return (
    <form
      className="field"
      style={{ marginBottom: 16, maxWidth: 520 }}
      onSubmit={(event) => {
        event.preventDefault();
        if (!unchanged && trimmed !== "") void save(trimmed);
      }}
    >
      <label className="field__label" htmlFor="alias-edit">
        Alias
      </label>
      <div style={{ display: "flex", gap: 8, flexWrap: "wrap" }}>
        <input
          id="alias-edit"
          className="input"
          style={{ flex: "1 1 200px" }}
          placeholder="Not set"
          maxLength={64}
          value={draft}
          aria-invalid={error !== null}
          aria-describedby="alias-edit-help"
          onChange={(event) => {
            setDraft(event.target.value);
            setError(null);
            setSaved(false);
          }}
        />
        <button
          type="submit"
          className="btn btn--primary"
          disabled={saving || unchanged || trimmed === ""}
        >
          {saving ? "Saving…" : "Save"}
        </button>
        {model.alias && (
          <button
            type="button"
            className="btn"
            disabled={saving}
            onClick={() => void save(null)}
          >
            Clear
          </button>
        )}
      </div>
      {error ? (
        <div
          role="alert"
          className="notice notice--danger"
          style={{ marginTop: 8 }}
        >
          {error}
        </div>
      ) : (
        <div
          id="alias-edit-help"
          className="card__note"
          style={{ marginTop: 6 }}
          aria-live="polite"
        >
          {saved
            ? model.alias
              ? `Saved. Clients now see this model as “${model.alias}”.`
              : "Cleared. Clients see this model under its id again."
            : model.alias
              ? "The short model name exposed to Lightagent and API clients. Renaming retires the old name at once; the file and its id never change."
              : "Not set — clients see the model id. Give it a short name to expose to Lightagent and API clients."}
        </div>
      )}
    </form>
  );
}

/**
 * Adding a model: a direct link, or a file already on the gateway's machine.
 *
 * The pinned catalog is not offered here any more; it is still served by the
 * gateway and downloadable through the API and the CLI, and a pinned download
 * already in the models table keeps its progress and Retry.
 */
function AddModel({ onDone }: { onDone: () => void }) {
  const [url, setUrl] = useState("");
  const [sha256, setSha256] = useState("");
  const [path, setPath] = useState("");
  // One alias for whichever way the model is added: it names the model, not
  // the route it arrived by. Optional, and never filled in for the user.
  const [alias, setAlias] = useState("");
  const chosenAlias = alias.trim() || undefined;
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string | null>(null);
  const [started, setStarted] = useState<string | null>(null);

  // The native file picker browses this computer, so it is offered only when
  // the shell has proved this computer is the gateway's (the same per-start
  // marker the storage location uses). Anywhere else the path is typed.
  const [instance, setInstance] = useState<{ id: string; marker: string } | null>(null);
  useEffect(() => {
    let live = true;
    api
      .storage()
      .then((storage) => live && setInstance(storage.instance ?? null))
      .catch(() => live && setInstance(null));
    return () => {
      live = false;
    };
  }, []);
  const sameMachine = useSameMachine(instance);
  const bridge = desktopShell();
  const offerFileBrowse = fileBrowseOffered({
    shellPresent: bridge?.present === true,
    canPickFile: typeof bridge?.pickModelFile === "function",
    sameMachine,
  });
  const pathNote = importPathNote({
    browseOffered: offerFileBrowse,
    shellPresent: bridge?.present === true,
    hostname: window.location.hostname,
    host: window.location.host,
  });

  async function browseForFile() {
    const pick = desktopShell()?.pickModelFile;
    if (!pick) return;
    // Cancelling, or a picker that fails, leaves the field as it was.
    const chosen = await pick(path.trim() || undefined).catch(() => null);
    if (typeof chosen === "string" && chosen !== "") {
      setPath(chosen);
      setFailure(null);
    }
  }

  async function start(work: () => Promise<{ job: number }>, what: string) {
    setBusy(true);
    setFailure(null);
    try {
      const job = await work();
      setStarted(`${what} started as job ${job.job}. Its progress is shown in the models table.`);
      setAlias("");
      onDone();
    } catch (cause) {
      setFailure(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card className="add-model" title="Add a model">
      {failure && (
        <div className="notice notice--danger" role="alert">
          {failure}
        </div>
      )}
      {started && (
        <div className="notice notice--info" role="status">
          {started}
        </div>
      )}

      <div className="field add-model__alias">
        <label className="field__label" htmlFor="model-alias">
          Alias (optional)
        </label>
        <input
          id="model-alias"
          className="input add-model__input"
          placeholder="e.g. Coder"
          maxLength={64}
          value={alias}
          onChange={(event) => setAlias(event.target.value)}
          aria-describedby="model-alias-help"
        />
        <div id="model-alias-help" className="card__note add-model__alias-help">
          The short model name exposed to Lightagent and API clients. Applies to
          whichever model you add next; you can set or change it later.
        </div>
      </div>

      <div className="add-model__sources">
        <div className="add-model__source">
          <div className="field">
            <label className="field__label" htmlFor="model-url">
              Direct .gguf link
            </label>
            <input
              id="model-url"
              className="input add-model__input"
              placeholder="https://…/model.gguf"
              spellCheck={false}
              autoComplete="off"
              value={url}
              onChange={(event) => setUrl(event.target.value)}
            />
          </div>
          <div className="field">
            <label className="field__label" htmlFor="model-sha">
              Expected sha256 (optional)
            </label>
            <input
              id="model-sha"
              className="input add-model__input"
              placeholder="Leave empty if the host publishes one"
              spellCheck={false}
              autoComplete="off"
              value={sha256}
              onChange={(event) => setSha256(event.target.value)}
            />
          </div>
          <div>
            <button
              type="button"
              className="btn btn--primary"
              disabled={busy || url.trim() === ""}
              onClick={() =>
                void start(
                  () =>
                    api.downloadModel({
                      url,
                      ...(sha256.trim() ? { sha256: sha256.trim() } : {}),
                      alias: chosenAlias,
                    }),
                  "Download",
                )
              }
            >
              Download from link
            </button>
          </div>
        </div>

        <div className="add-model__source">
          <div className="field">
            <label className="field__label" htmlFor="model-path">
              Import a file already on this machine
            </label>
            <div className="add-model__row">
              <input
                id="model-path"
                className="input add-model__input add-model__path"
                placeholder="/path/to/model.gguf"
                spellCheck={false}
                autoComplete="off"
                value={path}
                aria-describedby="model-path-help"
                onChange={(event) => setPath(event.target.value)}
              />
              {offerFileBrowse && (
                <button
                  type="button"
                  className="btn"
                  disabled={busy}
                  aria-label="Browse for a .gguf file on this machine"
                  onClick={() => void browseForFile()}
                >
                  <FolderOpen size={15} />
                  Browse
                </button>
              )}
            </div>
          </div>
          <div>
            <button
              type="button"
              className="btn"
              disabled={busy || path.trim() === ""}
              onClick={() =>
                void start(() => api.importModel(path, chosenAlias), "Import")
              }
            >
              <HardDriveDownload size={15} />
              Import
            </button>
          </div>
          <div id="model-path-help" className="card__note">
            The file is registered where it lies and hashed in place; it is not
            copied.
            {pathNote && <> {pathNote}</>}
          </div>
        </div>
      </div>

      <StorageLocation />
    </Card>
  );
}

/**
 * Physical batch sizes worth offering.
 *
 * Powers of two around the engine's default of 512. Not derived from the
 * machine, because this one is not a machine limit: it is a throughput and
 * memory trade whose right answer is measured, which is what `hermes bench`
 * is for.
 */
const UBATCH_CHOICES = [64, 128, 256, 512, 1024, 2048];
