import { useEffect, useMemo, useRef, useState } from "react";

import {
  Check,
  Copy,
  Globe,
  KeyRound,
  Plus,
  RotateCw,
  ShieldCheck,
  Trash2,
  TriangleAlert,
} from "lucide-react";

import { api, ApiError } from "../api/client";
import type {
  AddressReport,
  ApiKeyLimit,
  ApiKeyView,
  CreatedKey,
  GatewayBindConfig,
  KeyScope,
} from "../api/types";
import { Card } from "../components/Card";
import { Empty, ErrorState, Loading, Pill } from "../components/Bits";
import { TopBar } from "../components/Shell";
import { usePoll } from "../hooks/usePoll";

/** Whether this page is being viewed over a loopback address. */
function viewingLocally(): boolean {
  const host = window.location.hostname;
  return (
    host === "127.0.0.1" ||
    host === "localhost" ||
    host === "::1" ||
    host === "[::1]" ||
    host.startsWith("127.")
  );
}

/** The desktop shell bridge, present only inside Electron. */
interface HermesShell {
  present: boolean;
  restart?: () => Promise<unknown>;
}
function shell(): HermesShell | undefined {
  return (window as unknown as { hermesShell?: HermesShell }).hermesShell;
}

/** A tone for the scope pill: overlay/private are friendly, public is a warning. */
function scopeTone(scope: string): "ok" | "accent" | "warn" | "neutral" {
  if (scope === "shared_range" || scope === "unique_local") return "accent";
  if (scope === "private") return "ok";
  if (scope === "global_unicast") return "warn";
  return "neutral";
}

function relativeTime(unixSeconds: number | null): string {
  if (!unixSeconds) return "never";
  const seconds = Math.max(0, Math.floor(Date.now() / 1000) - unixSeconds);
  if (seconds < 60) return "just now";
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m ago`;
  if (seconds < 86_400) return `${Math.floor(seconds / 3600)}h ago`;
  return `${Math.floor(seconds / 86_400)}d ago`;
}

/**
 * What each scope is for, in the words the operator chooses by. One table so
 * the create form, the empty state, the reveal panel and the key list can
 * never describe the same scope two different ways. Mirrors docs/KEY_SCOPES.md.
 */
const SCOPES: Record<
  KeyScope,
  { label: string; who: string; can: string; cannot: string }
> = {
  inference: {
    label: "Inference only",
    who: "For an app or agent that only needs to chat.",
    can: "Can send chat and completion requests and list models.",
    cannot:
      "Cannot download, import, load, unload, change or delete models, or reach other admin operations.",
  },
  admin: {
    label: "Administrative",
    who: "For a machine or person that manages models — for example a Router doing placement.",
    can: "Can do everything an inference key can, and also manage models (including deleting downloaded model files from disk), benchmarks, jobs, logs and metrics.",
    cannot:
      "Cannot create or revoke keys, change the bind addresses, move model storage or delete an imported original file — those stay on this machine.",
  },
};

/**
 * The scope a listed key is enforced at. A gateway from before scopes sends
 * none, and there every key can manage models, so a missing scope is shown as
 * what it is in effect: administrative.
 */
function effectiveScope(key: { scope?: KeyScope }): KeyScope {
  return key.scope ?? "admin";
}

function describeLimit(limit: ApiKeyLimit): string {
  const parts: string[] = [];
  if (limit.per_minute != null) parts.push(`${limit.per_minute}/min`);
  if (limit.per_day != null) parts.push(`${limit.per_day}/day`);
  return parts.length ? parts.join(" · ") : "unlimited";
}

export function AccessScreen() {
  const local = useMemo(viewingLocally, []);
  const keys = usePoll(api.keys, 5000);
  const gateway = usePoll(api.gateway, 10_000);

  // The reachable, non-loopback listener the connection block should point a
  // remote agent at — a block showing 127.0.0.1 to someone wiring another
  // machine is worse than none. Falls back to the first listener otherwise.
  const listeners = gateway.data?.listeners ?? [];
  const reachable = listeners.find((l) => !l.loopback) ?? listeners[0];
  const baseUrl = reachable
    ? `http://${reachable.address}/v1`
    : "http://127.0.0.1:11434/v1";

  return (
    <>
      <TopBar
        title="Access & Keys"
        subtitle="Issue keys for remote agents and cap how hard each may hit the engine"
      />
      <div className="page" style={{ display: "grid", gap: 18 }}>
        {!local && (
          <div className="notice notice--warn">
            You are viewing this panel from another machine. Keys can be listed
            here, but creating and revoking them is only allowed from the machine
            running the gateway.
          </div>
        )}

        <ConnectCard baseUrl={baseUrl} exposed={Boolean(reachable && !reachable.loopback)} />

        <BindCard local={local} hasKeys={Boolean((keys.data ?? []).length)} onSaved={gateway.refresh} />

        <KeysCard
          keys={keys.data}
          error={keys.error}
          loading={keys.loading}
          local={local}
          baseUrl={baseUrl}
          onChange={keys.refresh}
        />
      </div>
    </>
  );
}

function ConnectCard({ baseUrl, exposed }: { baseUrl: string; exposed: boolean }) {
  const [tab, setTab] = useState<"env" | "python" | "curl">("env");

  const snippets: Record<typeof tab, string> = {
    env: `OPENAI_BASE_URL=${baseUrl}\nOPENAI_API_KEY=sk-lw-…`,
    python: `from openai import OpenAI\n\nclient = OpenAI(\n    base_url="${baseUrl}",\n    api_key="sk-lw-…",\n)`,
    curl: `curl ${baseUrl}/models \\\n  -H "Authorization: Bearer sk-lw-…"`,
  };

  return (
    <Card title="Connect an agent">
      <p className="card__note" style={{ marginTop: 0 }}>
        Point any OpenAI-compatible client at this gateway. Create a key below,
        then paste it in place of <code>sk-lw-…</code>.
      </p>
      {!exposed && (
        <div className="notice notice--info" style={{ marginBottom: 12 }}>
          The gateway is currently bound to loopback only, so this address is
          reachable from this machine alone. Bind a reachable address on the API
          Gateway screen to serve other machines.
        </div>
      )}
      <div style={{ display: "flex", gap: 6, marginBottom: 10 }}>
        {(["env", "python", "curl"] as const).map((key) => (
          <button
            key={key}
            type="button"
            className={`btn btn--ghost${tab === key ? " is-active" : ""}`}
            style={tab === key ? { borderColor: "var(--accent)", color: "var(--text)" } : undefined}
            onClick={() => setTab(key)}
          >
            {key === "env" ? "Env" : key === "python" ? "Python" : "curl"}
          </button>
        ))}
      </div>
      <CodeBlock text={snippets[tab]} />
    </Card>
  );
}

export function CodeBlock({ text }: { text: string }) {
  const [copied, setCopied] = useState(false);
  async function copy() {
    try {
      await navigator.clipboard.writeText(text);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    } catch {
      // Clipboard access can be denied; the text is selectable regardless.
    }
  }
  return (
    <div style={{ position: "relative" }}>
      <pre
        className="tnum"
        style={{
          margin: 0,
          padding: "14px 16px",
          background: "var(--surface-sunken)",
          border: "1px solid var(--rule)",
          borderRadius: "var(--radius)",
          fontSize: 12.5,
          overflowX: "auto",
          whiteSpace: "pre",
        }}
      >
        {text}
      </pre>
      <button
        type="button"
        className="btn btn--icon"
        aria-label="Copy to clipboard"
        style={{ position: "absolute", top: 8, right: 8 }}
        onClick={copy}
      >
        {copied ? <Check size={15} color="var(--ok)" /> : <Copy size={15} />}
      </button>
    </div>
  );
}

function KeysCard({
  keys,
  error,
  loading,
  local,
  baseUrl,
  onChange,
}: {
  keys: ApiKeyView[] | null;
  error: ApiError | null;
  loading: boolean;
  local: boolean;
  baseUrl: string;
  onChange: () => void;
}) {
  const [name, setName] = useState("");
  // Least privilege by default: a key that can only chat is the safe thing to
  // hand out by mistake.
  const [scope, setScope] = useState<KeyScope>("inference");
  const nameRef = useRef<HTMLInputElement>(null);
  const [perMinute, setPerMinute] = useState("");
  const [perDay, setPerDay] = useState("");
  const [creating, setCreating] = useState(false);
  const [created, setCreated] = useState<CreatedKey | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);

  async function create() {
    setCreating(true);
    setActionError(null);
    try {
      const limit: ApiKeyLimit = {
        per_minute: perMinute.trim() ? Number(perMinute) : null,
        per_day: perDay.trim() ? Number(perDay) : null,
      };
      const key = await api.createKey({ name: name.trim(), limit, scope });
      setCreated(key);
      setName("");
      setPerMinute("");
      setPerDay("");
      setScope("inference");
      onChange();
    } catch (cause) {
      setActionError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setCreating(false);
    }
  }

  return (
    <Card
      title="API keys"
      action={
        keys && keys.length > 0 ? (
          <Pill tone="neutral">
            {keys.length} {keys.length === 1 ? "key" : "keys"}
          </Pill>
        ) : undefined
      }
    >
      {created && (
        <RevealOnce created={created} baseUrl={baseUrl} onDismiss={() => setCreated(null)} />
      )}

      {local && (
        <ScopeChoice value={scope} onChange={setScope} />
      )}

      {local ? (
        <div
          style={{
            display: "flex",
            gap: 8,
            flexWrap: "wrap",
            alignItems: "flex-end",
            marginBottom: 16,
          }}
        >
          <label className="field" style={{ flex: "2 1 180px" }}>
            <span className="field__label">Key name</span>
            <input
              ref={nameRef}
              className="input"
              placeholder="e.g. research-agent"
              value={name}
              onChange={(e) => setName(e.target.value)}
            />
          </label>
          <label className="field" style={{ flex: "1 1 90px" }}>
            <span className="field__label">Per minute</span>
            <input
              className="input"
              inputMode="numeric"
              placeholder="∞"
              value={perMinute}
              onChange={(e) => setPerMinute(e.target.value.replace(/[^0-9]/g, ""))}
            />
          </label>
          <label className="field" style={{ flex: "1 1 90px" }}>
            <span className="field__label">Per day</span>
            <input
              className="input"
              inputMode="numeric"
              placeholder="∞"
              value={perDay}
              onChange={(e) => setPerDay(e.target.value.replace(/[^0-9]/g, ""))}
            />
          </label>
          <button
            type="button"
            className="btn btn--primary"
            disabled={creating}
            onClick={create}
          >
            <Plus size={15} /> Create {scope === "admin" ? "administrative" : "inference-only"} key
          </button>
        </div>
      ) : (
        <div className="notice notice--info" style={{ marginBottom: 14 }}>
          Create keys from the machine running the gateway, or with{" "}
          <code>hermes key create</code>.
        </div>
      )}

      {actionError && (
        <div className="notice notice--danger" style={{ marginBottom: 12 }}>
          {actionError}
        </div>
      )}

      {error ? (
        <ErrorState error={error} onRetry={onChange} />
      ) : loading && !keys ? (
        <Loading what="keys" />
      ) : keys && keys.length > 0 ? (
        <div style={{ display: "grid", gap: 8 }}>
          {keys.map((key) => (
            <KeyRow key={key.id} value={key} local={local} onChange={onChange} onError={setActionError} />
          ))}
        </div>
      ) : local ? (
        <FirstKeyChooser
          onChoose={(chosen) => {
            setScope(chosen);
            nameRef.current?.focus();
          }}
        />
      ) : (
        <Empty title="No API keys yet" />
      )}
    </Card>
  );
}

/**
 * The scope choice on the create form: two options side by side, each saying
 * who it is for and what it can and cannot do, so the operator chooses by
 * purpose rather than by a word they have to look up.
 */
function ScopeChoice({ value, onChange }: { value: KeyScope; onChange: (scope: KeyScope) => void }) {
  return (
    <fieldset
      style={{
        border: 0,
        padding: 0,
        margin: "0 0 12px",
        display: "grid",
        gap: 8,
        gridTemplateColumns: "repeat(auto-fit, minmax(240px, 1fr))",
      }}
    >
      <legend className="field__label" style={{ marginBottom: 6 }}>
        What may this key do?
      </legend>
      {(["inference", "admin"] as const).map((option) => {
        const about = SCOPES[option];
        const selected = value === option;
        return (
          <label
            key={option}
            style={{
              display: "flex",
              gap: 10,
              alignItems: "flex-start",
              padding: "10px 12px",
              border: `1px solid ${selected ? "var(--accent)" : "var(--rule)"}`,
              borderRadius: "var(--radius)",
              cursor: "pointer",
            }}
          >
            <input
              type="radio"
              name="key-scope"
              value={option}
              checked={selected}
              onChange={() => onChange(option)}
              style={{ marginTop: 3 }}
            />
            <span style={{ display: "grid", gap: 3 }}>
              <span style={{ fontWeight: 600, display: "flex", gap: 8, alignItems: "center" }}>
                {about.label}
                {option === "inference" && <Pill tone="neutral">default</Pill>}
              </span>
              <span className="card__note">{about.who}</span>
              <span className="card__note">{about.can}</span>
              <span className="card__note">{about.cannot}</span>
            </span>
          </label>
        );
      })}
    </fieldset>
  );
}

/**
 * What a fresh install shows instead of an empty list: the two kinds of key
 * side by side, each with who it is for and a button that sets up the form
 * for it. Nothing is created until the operator names the key and confirms.
 */
function FirstKeyChooser({ onChoose }: { onChoose: (scope: KeyScope) => void }) {
  return (
    <div style={{ display: "grid", gap: 10 }}>
      <div className="card__note">
        No API keys yet. A key lets another program use this gateway. Pick the kind you need, then name it in the form above and create it:
      </div>
      <div
        style={{
          display: "grid",
          gap: 10,
          gridTemplateColumns: "repeat(auto-fit, minmax(240px, 1fr))",
        }}
      >
        {(["inference", "admin"] as const).map((option) => {
          const about = SCOPES[option];
          return (
            <div
              key={option}
              style={{
                display: "grid",
                gap: 6,
                padding: "12px 14px",
                border: "1px solid var(--rule)",
                borderRadius: "var(--radius)",
              }}
            >
              <strong>{about.label}</strong>
              <span className="card__note">{about.who}</span>
              <span className="card__note">{about.can}</span>
              <span className="card__note">{about.cannot}</span>
              <button
                type="button"
                className={option === "inference" ? "btn btn--primary" : "btn"}
                style={{ justifySelf: "start" }}
                onClick={() => onChoose(option)}
              >
                <Plus size={14} />{" "}
                {option === "inference" ? "Create an inference key" : "Create an administrative key"}
              </button>
            </div>
          );
        })}
      </div>
    </div>
  );
}

function RevealOnce({
  created,
  baseUrl,
  onDismiss,
}: {
  created: CreatedKey;
  baseUrl: string;
  onDismiss: () => void;
}) {
  const scope = effectiveScope(created);
  const about = SCOPES[scope];
  const [copied, setCopied] = useState(false);
  // Move focus to the reveal the moment it appears: it carries a secret shown
  // only once, and a keyboard or screen-reader user must be taken to it rather
  // than left to discover it. `tabIndex={-1}` makes the container focusable
  // without adding it to the tab order afterwards.
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    ref.current?.focus();
  }, []);
  async function copy() {
    try {
      await navigator.clipboard.writeText(created.key);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    } catch {
      /* selectable regardless */
    }
  }
  return (
    <div
      ref={ref}
      tabIndex={-1}
      className="notice notice--warn"
      role="status"
      aria-live="polite"
      style={{ marginBottom: 16, display: "grid", gap: 10 }}
    >
      <div style={{ display: "flex", alignItems: "center", gap: 8, fontWeight: 600 }}>
        <ShieldCheck size={16} /> Copy this key now — it is shown only once
      </div>
      <div style={{ display: "flex", gap: 8, alignItems: "center" }}>
        <code
          className="tnum"
          style={{
            flex: 1,
            padding: "9px 12px",
            background: "var(--surface-sunken)",
            borderRadius: "var(--radius)",
            overflowX: "auto",
            whiteSpace: "nowrap",
          }}
        >
          {created.key}
        </code>
        <button type="button" className="btn" onClick={copy}>
          {copied ? <Check size={15} color="var(--ok)" /> : <Copy size={15} />}
          {copied ? "Copied" : "Copy"}
        </button>
      </div>
      <div style={{ display: "grid", gap: 4 }}>
        <div style={{ display: "flex", gap: 8, alignItems: "center" }}>
          <ScopePill scope={scope} /> <span className="card__note">{about.who}</span>
        </div>
        <span className="card__note">{about.can}</span>
        <span className="card__note">{about.cannot}</span>
        <span className="card__note">
          Use it with base URL <code>{baseUrl}</code> and the header{" "}
          <code>Authorization: Bearer {created.prefix}…</code>
        </span>
      </div>
      <p className="card__note" style={{ margin: 0 }}>
        It is stored hashed and cannot be recovered — if it is lost, revoke it and
        create another. <button type="button" className="btn btn--ghost" onClick={onDismiss}>Done</button>
      </p>
    </div>
  );
}

function KeyRow({
  value,
  local,
  onChange,
  onError,
}: {
  value: ApiKeyView;
  local: boolean;
  onChange: () => void;
  onError: (message: string) => void;
}) {
  const [confirming, setConfirming] = useState(false);
  const [busy, setBusy] = useState(false);
  // Raising a key to administrative is confirmed, like revoking: it lets the
  // key's holder delete models from this machine.
  const [raising, setRaising] = useState(false);
  const scope = effectiveScope(value);
  const legacy = value.legacy === true;

  async function changeScope(next: KeyScope) {
    setBusy(true);
    try {
      await api.setKeyScope(value.id, next);
      onChange();
    } catch (cause) {
      onError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setBusy(false);
      setRaising(false);
    }
  }

  async function revoke() {
    setBusy(true);
    try {
      await api.revokeKey(value.id);
      onChange();
    } catch (cause) {
      onError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setBusy(false);
      setConfirming(false);
    }
  }

  return (
    <div
      style={{
        display: "flex",
        alignItems: "center",
        gap: 12,
        padding: "12px 14px",
        border: "1px solid var(--rule)",
        borderRadius: "var(--radius)",
      }}
    >
      <KeyRound size={16} style={{ color: "var(--text-faint)", flexShrink: 0 }} />
      <div style={{ minWidth: 0, flex: 1 }}>
        <div style={{ fontWeight: 500, display: "flex", gap: 8, alignItems: "center", flexWrap: "wrap" }}>
          {value.name || <span style={{ color: "var(--text-faint)" }}>(unnamed)</span>}
          <code className="tnum" style={{ color: "var(--text-muted)", fontSize: 12.5 }}>
            {value.prefix}…
          </code>
          {legacy ? (
            <Pill tone="warn">Full access — created before permissions; choose a scope</Pill>
          ) : (
            <ScopePill scope={scope} />
          )}
        </div>
        <div className="card__note" style={{ marginTop: 3 }}>
          {describeLimit(value.limit)} · {value.today} today · last used {relativeTime(value.last_used)}
        </div>
        {local && legacy && (
          <div style={{ display: "flex", gap: 6, flexWrap: "wrap", marginTop: 8 }}>
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => changeScope("inference")}
            >
              Make inference only
            </button>
            <button
              type="button"
              className="btn btn--ghost"
              disabled={busy}
              onClick={() => changeScope("admin")}
            >
              Keep administrative
            </button>
          </div>
        )}
        {local && !legacy && (
          <div style={{ display: "flex", gap: 6, flexWrap: "wrap", marginTop: 6 }}>
            {scope === "admin" ? (
              <button
                type="button"
                className="btn btn--ghost"
                disabled={busy}
                onClick={() => changeScope("inference")}
              >
                Make inference only
              </button>
            ) : raising ? (
              <>
                <button
                  type="button"
                  className="btn btn--danger"
                  disabled={busy}
                  onClick={() => changeScope("admin")}
                >
                  Confirm: allow managing and deleting models
                </button>
                <button type="button" className="btn btn--ghost" onClick={() => setRaising(false)}>
                  Cancel
                </button>
              </>
            ) : (
              <button
                type="button"
                className="btn btn--ghost"
                disabled={busy}
                onClick={() => setRaising(true)}
              >
                Make administrative
              </button>
            )}
          </div>
        )}
      </div>
      {value.in_last_minute > 0 && (
        <Pill tone="accent">{value.in_last_minute}/min now</Pill>
      )}
      {local &&
        (confirming ? (
          <span style={{ display: "inline-flex", gap: 6 }}>
            <button type="button" className="btn btn--danger" disabled={busy} onClick={revoke}>
              <TriangleAlert size={14} /> Confirm revoke
            </button>
            <button type="button" className="btn btn--ghost" onClick={() => setConfirming(false)}>
              Cancel
            </button>
          </span>
        ) : (
          <button
            type="button"
            className="btn btn--ghost"
            aria-label={`Revoke ${value.name || "key"}`}
            onClick={() => setConfirming(true)}
          >
            <Trash2 size={15} /> Revoke
          </button>
        ))}
    </div>
  );
}


/** A key's scope, as a badge. */
function ScopePill({ scope }: { scope: KeyScope }) {
  return scope === "admin" ? (
    <Pill tone="accent">{SCOPES.admin.label}</Pill>
  ) : (
    <Pill tone="neutral">{SCOPES.inference.label}</Pill>
  );
}

function BindCard({
  local,
  hasKeys,
  onSaved,
}: {
  local: boolean;
  hasKeys: boolean;
  onSaved: () => void;
}) {
  const system = usePoll(api.system, 8000);
  const config = usePoll(api.gatewayConfig, 8000);

  const [selected, setSelected] = useState<Set<string> | null>(null);
  const [port, setPort] = useState<string>("");
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [saved, setSaved] = useState<GatewayBindConfig | null>(null);
  const [restarting, setRestarting] = useState(false);

  const network = system.data?.network ?? null;
  const reachableAddrs: AddressReport[] = network?.addresses ?? [];

  // Seed the form from the persisted config the first time it loads. An effect,
  // not a memo: this is a state write in response to data arriving, not a
  // derived value, and doing it during render misbehaves under StrictMode's
  // double-invoke.
  const configData = config.data;
  useEffect(() => {
    if (configData && selected === null) {
      setSelected(new Set(configData.hosts));
      setPort(configData.port != null ? String(configData.port) : "");
    }
  }, [configData, selected]);

  const chosen = selected ?? new Set<string>();

  function toggle(address: string) {
    const next = new Set(chosen);
    if (next.has(address)) next.delete(address);
    else next.add(address);
    setSelected(next);
  }

  async function save() {
    setSaving(true);
    setSaveError(null);
    setSaved(null);
    try {
      // Loopback is always served; it is not offered as a toggle and is added
      // here so the machine (and this panel) can always reach the gateway.
      const hosts = ["127.0.0.1", ...[...chosen].filter((h) => h !== "127.0.0.1")];
      const result = await api.saveGatewayConfig({
        hosts,
        port: port.trim() ? Number(port) : null,
      });
      setSaved(result as unknown as GatewayBindConfig);
      onSaved();
      config.refresh();
    } catch (cause) {
      setSaveError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setSaving(false);
    }
  }

  async function restart() {
    const bridge = shell();
    if (!bridge?.restart) return;
    setRestarting(true);
    try {
      await bridge.restart();
      window.setTimeout(() => window.location.reload(), 1500);
    } finally {
      setRestarting(false);
    }
  }

  const exposedChosen = [...chosen].some((h) => h !== "127.0.0.1");

  return (
    <Card
      title="Serve on"
      action={
        config.data && !config.data.matches_running ? (
          <Pill tone="warn">restart to apply</Pill>
        ) : undefined
      }
    >
      <p className="card__note" style={{ marginTop: 0 }}>
        Choose which addresses the gateway answers on. Loopback is always served;
        add a reachable address to let other machines — over Tailscale, a LAN, or
        any overlay — connect.
      </p>

      <div style={{ display: "grid", gap: 8, margin: "12px 0" }}>
        <label
          style={{
            display: "flex",
            alignItems: "center",
            gap: 10,
            padding: "10px 12px",
            border: "1px solid var(--rule)",
            borderRadius: "var(--radius)",
            opacity: 0.7,
          }}
        >
          <input type="checkbox" checked disabled />
          <span style={{ flex: 1 }}>127.0.0.1</span>
          <Pill tone="neutral">loopback · always on</Pill>
        </label>

        {reachableAddrs.map((addr) => (
          <label
            key={addr.address}
            style={{
              display: "flex",
              alignItems: "center",
              gap: 10,
              padding: "10px 12px",
              border: "1px solid var(--rule)",
              borderRadius: "var(--radius)",
              cursor: local ? "pointer" : "default",
            }}
          >
            <input
              type="checkbox"
              checked={chosen.has(addr.address)}
              disabled={!local}
              onChange={() => toggle(addr.address)}
            />
            <Globe size={15} style={{ color: "var(--text-faint)" }} />
            <code className="tnum" style={{ flex: 1, overflowWrap: "anywhere" }}>
              {addr.address}
            </code>
            <Pill tone={scopeTone(addr.scope)}>{addr.label}</Pill>
          </label>
        ))}
        {reachableAddrs.length === 0 && (
          <div className="card__note">
            No addresses beyond loopback are up on this machine right now.
          </div>
        )}
      </div>

      {exposedChosen && !hasKeys && (
        <div className="notice notice--warn" style={{ marginBottom: 12 }}>
          Serving a reachable address needs at least one API key. Create one below
          first — the gateway refuses to start exposed without a key.
        </div>
      )}

      {local && (
        <div style={{ display: "flex", gap: 8, alignItems: "flex-end", flexWrap: "wrap" }}>
          <label className="field" style={{ flex: "0 0 120px" }}>
            <span className="field__label">Port</span>
            <input
              className="input tnum"
              inputMode="numeric"
              placeholder="11434"
              value={port}
              onChange={(e) => setPort(e.target.value.replace(/[^0-9]/g, ""))}
            />
          </label>
          <button type="button" className="btn btn--primary" disabled={saving} onClick={save}>
            Save binding
          </button>
        </div>
      )}

      {saveError && (
        <div className="notice notice--danger" style={{ marginTop: 12 }}>
          {saveError}
        </div>
      )}
      {saved && (
        <div className="notice notice--info" style={{ marginTop: 12, display: "grid", gap: 8 }}>
          <span>
            Saved. The change takes effect when the gateway restarts — listeners
            are fixed for the life of a run.
          </span>
          {shell()?.restart && (
            <button
              type="button"
              className="btn"
              disabled={restarting}
              onClick={restart}
              style={{ justifySelf: "start" }}
            >
              <RotateCw size={14} /> {restarting ? "Restarting…" : "Restart gateway now"}
            </button>
          )}
          {!shell()?.restart && (
            <span className="card__note">
              Restart <code>hermes serve</code> to apply.
            </span>
          )}
        </div>
      )}
    </Card>
  );
}

