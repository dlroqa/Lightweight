import { useCallback, useEffect, useState } from "react";
import { FolderOpen } from "lucide-react";

import { api, ApiError } from "../../api/client";
import { bytes } from "../../api/format";
import type { StorageLocation as Storage } from "../../api/types";
import { browseOffered, isLoopbackHost, storageSummary } from "./storageModel";

/** The desktop shell's optional storage helpers. Absent in a plain browser. */
interface StorageShell {
  present?: boolean;
  pickDirectory?: (defaultPath?: string) => Promise<string | null>;
  sameMachine?: (instance: { id: string; marker: string }) => Promise<boolean>;
}
function shell(): StorageShell | undefined {
  return (window as unknown as { hermesShell?: StorageShell }).hermesShell;
}

/**
 * Where future downloads are saved.
 *
 * A server-side setting: the path is on the gateway's machine, and the gateway
 * validates it. Changing it moves nothing — models already installed, imported
 * files, and a download already running all keep the paths they have.
 */
export function StorageLocation() {
  const [data, setData] = useState<Storage | null>(null);
  /** The endpoint does not exist on this gateway (no data directory, or older). */
  const [absent, setAbsent] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [value, setValue] = useState("");
  const [dirty, setDirty] = useState(false);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string | null>(null);
  const [saved, setSaved] = useState<string | null>(null);
  const [sameMachine, setSameMachine] = useState(false);

  const load = useCallback(async () => {
    try {
      const next = await api.storage();
      setData(next);
      setLoadError(null);
      return next;
    } catch (cause) {
      if (cause instanceof ApiError && (cause.status === 404 || cause.status === 501)) {
        setAbsent(true);
      } else {
        setLoadError(cause instanceof Error ? cause.message : String(cause));
      }
      return null;
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  // The configured path, until the operator starts typing over it.
  useEffect(() => {
    if (data && !dirty) setValue(data.custom ?? data.effective);
  }, [data, dirty]);

  // Browse is offered only when the shell can prove it shares the gateway's
  // filesystem; a tunnelled gateway on another machine fails the proof.
  const instanceId = data?.instance?.id;
  useEffect(() => {
    const bridge = shell();
    const instance = data?.instance;
    if (!bridge?.sameMachine || !instance) {
      setSameMachine(false);
      return;
    }
    let live = true;
    bridge
      .sameMachine(instance)
      .then((answer) => live && setSameMachine(answer === true))
      .catch(() => live && setSameMachine(false));
    return () => {
      live = false;
    };
    // The proof depends only on which gateway instance answered.
  }, [instanceId]);

  async function save(path: string | null) {
    setBusy(true);
    setFailure(null);
    setSaved(null);
    try {
      const next = await api.saveStorage(path);
      setData(next);
      setDirty(false);
      setValue(next.custom ?? next.effective);
      setSaved(
        `Saved. New downloads go to ${next.effective}. A download already running keeps its original destination.`,
      );
    } catch (cause) {
      setFailure(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setBusy(false);
    }
  }

  async function browse() {
    const pick = shell()?.pickDirectory;
    if (!pick) return;
    const chosen = await pick(value.trim() || data?.effective).catch(() => null);
    if (chosen) {
      setValue(chosen);
      setDirty(true);
      setSaved(null);
      setFailure(null);
    }
  }

  if (absent) return null;

  const canChange = data?.can_change ?? false;
  const offerBrowse = browseOffered({
    shellPresent: shell()?.present === true,
    canPick: typeof shell()?.pickDirectory === "function",
    sameMachine,
    canChange,
  });
  const gatewayHost = window.location.host;

  return (
    <section className="storage-location" aria-labelledby="storage-path-label">
      <label id="storage-path-label" className="storage-location__label" htmlFor="storage-path">
        Model storage location
      </label>
      <div className="storage-location__row">
        <input
          id="storage-path"
          className="input storage-location__input"
          placeholder="/mnt/model-storage"
          spellCheck={false}
          autoComplete="off"
          value={value}
          readOnly={!canChange}
          aria-describedby="storage-path-help"
          aria-invalid={failure ? true : undefined}
          onChange={(event) => {
            setValue(event.target.value);
            setDirty(true);
            setSaved(null);
          }}
          onKeyDown={(event) => {
            if (event.key === "Enter" && canChange && !busy) void save(value.trim() || null);
          }}
        />
        {offerBrowse && (
          <button type="button" className="btn" disabled={busy} onClick={() => void browse()}>
            <FolderOpen size={15} />
            Browse
          </button>
        )}
        <button
          type="button"
          className="btn btn--primary"
          disabled={busy || !canChange || data === null}
          onClick={() => void save(value.trim() || null)}
        >
          Save location
        </button>
      </div>
      <div id="storage-path-help" className="card__note storage-location__help">
        Future downloads are saved here. Existing models stay in place.
      </div>

      {data && (
        <div className="card__note storage-location__meta">
          {storageSummary(data, bytes)}
          {data.custom !== null && canChange && (
            <>
              {" "}
              <button
                type="button"
                className="link-button"
                disabled={busy}
                onClick={() => void save(null)}
              >
                Use default
              </button>
            </>
          )}
        </div>
      )}

      {data && canChange && !offerBrowse && (
        <div className="card__note storage-location__meta">
          {shell()?.present !== true && isLoopbackHost(window.location.hostname)
            ? "Enter the full path of a directory on this machine. It must already exist and be writable by the gateway."
            : `This path is on the gateway's machine (${gatewayHost}), not this computer. Enter it as the server sees it.`}
        </div>
      )}
      {data && !canChange && (
        <div className="card__note storage-location__meta">
          This path is on the gateway's machine ({gatewayHost}). Only an operator on that machine
          can change it (or over an SSH tunnel to its loopback address), or run{" "}
          <code>hermes config storage set &lt;path&gt;</code> there.
        </div>
      )}

      {data && data.state !== "ok" && data.problem && (
        <div className="notice notice--danger storage-location__notice" role="alert">
          {data.problem.message}
        </div>
      )}
      {loadError && (
        <div className="notice notice--danger storage-location__notice" role="alert">
          {loadError}
        </div>
      )}
      {failure && (
        <div className="notice notice--danger storage-location__notice" role="alert">
          {failure}
        </div>
      )}
      {saved && (
        <div className="notice notice--info storage-location__notice" role="status">
          {saved}
        </div>
      )}
    </section>
  );
}
