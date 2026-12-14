/**
 * The gateway's payloads, as they actually arrive.
 *
 * Every type here was written from a response captured off a running gateway,
 * not from the Rust source and not from memory. Where a field can be absent the
 * type says so, because the panel has to render that case rather than crash on
 * it — `model: null` on a gateway with nothing loaded is the ordinary state at
 * first start, not an error.
 */

/** A probe that reports whether it managed to read anything. */
export type Probed<T> =
  | ({ state: "read" } & T)
  | { state: "unavailable"; code: string; message: string };

export function wasRead<T>(
  probed: Probed<T> | undefined,
): probed is { state: "read" } & T {
  return probed?.state === "read";
}

export interface CpuReport {
  model: string | null;
  architecture: string;
  physical_cores: number;
  logical_cores: number;
  features: string[];
  default_threads: number;
  thread_choices: number[];
  expected_ggml_variant: string;
  has_avx_family: boolean;
}

export interface CpuTimes {
  total: number;
  idle: number;
}

export interface MemoryReport {
  total: number;
  available: number;
  free: number;
  swap_total: number;
  swap_free: number;
  used: number;
  swap_used: number;
  pressure: number;
}

export interface FilesystemReport {
  path: string;
  total: number;
  available: number;
  free: number;
  used: number;
  pressure: number;
}

export interface DiskReport {
  downloads: Probed<FilesystemReport>;
  models: Probed<FilesystemReport>;
  same_filesystem: boolean | null;
}

export type AddressScope =
  | "loopback"
  | "link_local"
  | "private"
  | "shared_range"
  | "unique_local"
  | "global_unicast";

export interface AddressReport {
  address: string;
  scope: AddressScope;
  label: string;
}

export interface NetworkReport {
  addresses: AddressReport[];
  error?: string;
}

export interface SystemReport {
  os: { name: string; family: string; architecture: string };
  cpu: CpuReport;
  cpu_times: Probed<CpuTimes>;
  memory: Probed<MemoryReport>;
  disk: Probed<DiskReport>;
  network: NetworkReport;
}

export interface Tally {
  count: number;
  total_ms: number;
  max_ms: number;
  /**
   * Cumulative histogram buckets: each entry counts every observation at or
   * below its bound, and `le_ms: null` is the `+Inf` bucket.
   *
   * The bounds travel with the counts rather than being duplicated here, so
   * this file cannot drift out of step with the gateway's own ladder.
   */
  buckets: Bucket[];
}

export interface Bucket {
  le_ms: number | null;
  count: number;
}

export interface QueueSnapshot {
  capacity: number;
  running: number;
  waiting: number;
  waiting_interactive: number;
  waiting_bulk: number;
  admitted_immediately: number;
  queued: number;
  timed_out: number;
  abandoned: number;
  overtakes: number;
  wait_ms_total: number;
  wait_ms_max: number;
}

export interface Metrics {
  uptime_seconds: number;
  in_flight: number;
  requests: { endpoint: string; outcome: string; count: number }[];
  generations: number;
  finish_reasons: {
    stop: number;
    length: number;
    tool_calls: number;
    error: number;
    cancelled: number;
  };
  tokens: {
    prompt: number;
    completion: number;
    cached: number;
    prefilled: number;
    decoded: number;
  };
  queue_wait: Tally;
  time_to_first_token: Tally;
  prefill: Tally;
  decode: Tally;
  queue: QueueSnapshot;
  model: { id: string; n_ctx: number } | null;
  bands: {
    interactive_prompt_tokens: number;
    interactive_output_tokens: number;
  };
  bands_served: BandCount[];
  engine: Probed<EngineMemory>;
  engine_cpu: Probed<EngineCpu>;
  engine_counters: Probed<EngineCounters>;
}

export interface BandCount {
  band: string;
  generations: number;
  queue_wait: Tally;
}

/**
 * Processor time charged to the engine, in kernel clock ticks.
 *
 * A counter, so a rate needs two readings — the same discipline `cpu_times`
 * imposes for the machine as a whole, and the reason `useUtilization` exists.
 */
export interface EngineCpu {
  user_ticks: number;
  system_ticks: number;
}

/**
 * What the engine reports about its own work.
 *
 * Every field is optional because an engine publishes what its build
 * publishes: a counter this build does not have reads as absent, never as
 * zero.
 */
export interface EngineCounters {
  max_sequence_tokens?: number;
  decode_calls?: number;
  busy_slots_per_decode?: number;
  requests_processing?: number;
  requests_deferred?: number;
}

/**
 * What the engine process is holding.
 *
 * The number that makes a `coarse` estimate checkable: what a load actually
 * took, beside what it was predicted to take.
 */
export interface EngineMemory {
  rss: number;
  peak_rss: number;
  anon_rss?: number;
}

export interface Listener {
  address: string;
  port: number;
  loopback: boolean;
}

export interface GatewayReport {
  version: string;
  backend: string;
  engine: { state: string; detail?: string; error?: string };
  model: string | null;
  listeners: Listener[];
  restart_required: string[];
  auth: { required: boolean };
  concurrency: {
    max_concurrent_requests: number;
    queue_timeout_seconds: number;
    /** What was asked for on the command line; null when it was `auto`. */
    requested: number | null;
  };
  queue: QueueSnapshot;
  paths: { data: string; models: string; logs: string } | null;
  /** What this engine accepts. The source of the KV type choices offered. */
  engine_capabilities: {
    device: string;
    streaming: boolean;
    tool_calls: boolean;
    reasoning_content: boolean;
    max_concurrent_requests: number;
    kv_cache_types: string[];
  };
  /**
   * What this machine has measured about its own memory use.
   *
   * `state` is `absent`, `present` or `unreadable` — three words rather than a
   * flag, because a damaged file is not the same as no file and only one of
   * them is worth doing anything about. `fits` counts every fit in the file,
   * including ones taken on other machines, which are kept and never used.
   */
  calibration: {
    state: "absent" | "present" | "unreadable";
    fits: number;
    fits_for_this_machine: number;
  };
  /** What a load uses when a request names nothing. */
  defaults: {
    kv_type: string;
    threads?: number;
    concurrency: number;
    /** The physical batch a load uses when a request names none. */
    ubatch: number;
    /** The load modes this engine accepts, in its own spelling. */
    load_modes: string[];
  };
}

/** A per-key usage ceiling. `null` on either axis means unlimited. */
export interface ApiKeyLimit {
  per_minute: number | null;
  per_day: number | null;
}

/**
 * What a key may do. `inference`: chat, completions and listing models.
 * `admin`: also model management and every other key-protected operation.
 * See docs/KEY_SCOPES.md.
 */
export type KeyScope = "inference" | "admin";

/** One API key, as the panel sees it — never the secret, never its hash. */
export interface ApiKeyView {
  id: string;
  name: string;
  prefix: string;
  created_at: number;
  limit: ApiKeyLimit;
  /**
   * The scope the key is enforced at. Optional only because a gateway before
   * scopes does not send it; such a gateway lets every key manage models, so
   * the panel reads a missing scope as `admin`.
   */
  scope?: KeyScope;
  /** Created before scopes and never given one: enforced as `admin`. */
  legacy?: boolean;
  total: number;
  last_used: number | null;
  in_last_minute: number;
  today: number;
}

/** The response to creating a key: the one time the plaintext is returned. */
export interface CreatedKey {
  id: string;
  name: string;
  prefix: string;
  created_at: number;
  limit: ApiKeyLimit;
  scope?: KeyScope;
  legacy?: boolean;
  key: string;
}

/** The persisted bind configuration, and whether it matches what is bound now. */
export interface GatewayBindConfig {
  hosts: string[];
  port: number | null;
  matches_running: boolean;
}

/**
 * `GET /api/v1/gateway/storage`: where downloaded models are saved.
 *
 * Every path is on the gateway's machine, which need not be the machine the
 * panel is open on.
 */
export interface StorageLocation {
  /** The directory the next download is saved in. */
  effective: string;
  /** The built-in location, used until an operator chooses another. */
  default: string;
  /** The operator's choice; `null` means the default applies. */
  custom: string | null;
  /** Where a download's partial file lives until it has been verified. */
  staging: string;
  state: "ok" | "unavailable" | "unreadable";
  problem: { code: string; message: string } | null;
  available_bytes: number | null;
  /** False when this caller is not on the gateway's machine. */
  can_change: boolean;
  /** What the desktop shell checks to know it shares the gateway's machine. */
  instance: { id: string; marker: string } | null;
}

/** A row of `GET /api/v1/models`. */
export interface CatalogRow {
  id: string;
  /**
   * The short name the user chose, served to API clients in place of `id`.
   * `null` until one is set; never derived from the file.
   */
  alias: string | null;
  name: string;
  path: string;
  bytes: number;
  sha256: string;
  architecture: string;
  supported: boolean;
  param_count?: number;
  quantization?: string;
  context_length?: number;
  weight_bytes?: number;
  added_at: number;
  last_loaded_at?: number;
  last_n_ctx?: number;
  state: "loaded" | "available" | "missing";
  verified: boolean;
  integrity_label: string;
  /**
   * Where the model came from. A downloaded model (`link`, `manifest`) has a
   * file this program wrote and may delete; an imported one (`import`) is the
   * user's own file and is never deleted. Optional: a gateway older than this
   * field is treated as if every model were imported, which is the safe side.
   */
  source?: ModelSource;
}

export type ModelSource =
  | { kind: "import"; original_path: string }
  | { kind: "manifest"; manifest_id: string; url: string }
  | { kind: "link"; url: string };

/** `DELETE /api/v1/models/{id}`: what was removed and what became of its file. */
export interface RemovalReport {
  removed: string;
  file_deleted: boolean;
  /** Absent from a gateway older than this field. */
  file?: "deleted" | "kept" | "already_missing";
  path?: string;
  /** Whether the file was the user's own imported original. Absent from older gateways. */
  imported?: boolean;
  /**
   * Which removal was asked for: `delete` (the file and the entry) or
   * `catalog_only` (the entry; the file is left alone). Absent from older
   * gateways.
   */
  operation?: "delete" | "catalog_only";
}

/** What `DELETE /api/v1/models/{id}` is asked to do. */
export interface RemovalOptions {
  /** Delete the model's file too. `false` removes the list entry only. */
  deleteFile: boolean;
  /**
   * The user confirmed deleting an *imported* original — their own file,
   * never copied. Sent only from the imported model's delete dialog.
   */
  confirmImportedFile?: boolean;
  /**
   * The path the dialog showed. A precondition: the Gateway refuses
   * (`model_path_changed`) if the model now names another file. Never used to
   * find a file.
   */
  expectedPath?: string | null;
}

export interface HeaderDetail {
  block_count: number | null;
  embedding_length: number | null;
  feed_forward_length: number | null;
  head_count: number | null;
  head_count_kv: number[] | null;
  vocab_size: number | null;
  context_length: number | null;
  rope_freq_base: number | null;
  sliding_window: number | null;
  tensor_count: number;
  gguf_version: number;
  /** Context sizes this model can be loaded at, smallest first. */
  context_presets: number[];
  missing: string[];
}

export interface Estimate {
  weights: number;
  kv_cache: number;
  compute: number;
  overhead: number;
  total: number;
  budget: number;
  margin: number;
  verdict: string;
  confidence: string;
  kv_bytes_per_token: number;
  max_context_that_fits: number | null;
  missing: string[];
  /**
   * The part of `budget` that is not free yet, because a model this load would
   * replace is still holding it. Zero for every load that replaces nothing.
   */
  reclaimable: number;
  params: { n_ctx: number; n_batch: number; n_ubatch: number; n_parallel: number };
}

export type ModelDetail = CatalogRow & {
  header?: HeaderDetail;
  /**
   * Absent only when there was no header to estimate against. An estimate the
   * gateway could not *compute* arrives as `unavailable` with the reason.
   */
  estimate?: Probed<Estimate>;
  /** Why the estimate is for the context it is for. */
  context_source?: "requested" | "setting" | "fitted";
};

/** A pinned model from `GET /api/v1/catalog`. */
export interface PinnedModel {
  id: string;
  name: string;
  repo: string;
  file: string;
  url: string;
  sha256: string;
  size: number;
  parameters: string;
  quantization: string;
  summary: string;
  installed: boolean;
}

export type JobState =
  | { state: "running"; of: string; [key: string]: unknown }
  | { state: "succeeded"; model: string | null }
  | {
      state: "failed";
      error: { message: string; code: string; remedies?: Remedy[] };
    }
  | { state: "cancelled" };

/**
 * What a job is about, as the gateway names it. Never a whole link: a link is
 * named by its file name, so a token in its query string cannot reach a list.
 */
export interface JobSubject {
  source: "pinned" | "link" | "file";
  name: string;
  alias?: string;
}

export interface Job {
  id: number;
  kind: string;
  started_at: number;
  status: JobState;
  /** Present for downloads and imports started by a gateway that names them. */
  subject?: JobSubject;
}

export interface LogRecord {
  timestamp: string;
  level: string;
  target: string;
  message: string;
  fields?: Record<string, unknown>;
}

export interface LogsBody {
  object: string;
  data: LogRecord[];
  truncated: boolean;
  files: string[];
}

export interface StoredMessage {
  role: string;
  content: string;
  reasoning_content?: string;
  at: number;
  prompt_tokens?: number;
  completion_tokens?: number;
  tokens_per_second?: number;
}

export interface Conversation {
  id: string;
  title: string;
  created_at: number;
  updated_at: number;
  model?: string | null;
  messages: StoredMessage[];
}

export interface ConversationSummary {
  id: string;
  title: string;
  created_at: number;
  updated_at: number;
  model: string | null;
  message_count: number;
  preview: string;
}

export interface Settings {
  gateway: {
    keep_history: boolean;
    default_n_ctx: number | null;
  };
  /** Opaque to the gateway; this is the panel's half. */
  ui: PanelPreferences & Record<string, unknown>;
}

/** What the panel itself remembers. Stored inside `settings.ui`. */
export interface PanelPreferences {
  theme?: "light" | "dark" | "system";
  translucent?: boolean;
  compact?: boolean;
  railCollapsed?: boolean;
  sampling?: SamplingPreferences;
}

export interface SamplingPreferences {
  temperature: number;
  top_p: number;
  top_k: number;
  min_p: number;
  repeat_penalty: number;
  presence_penalty: number;
  frequency_penalty: number;
  seed: number;
  max_tokens: number;
}

/** A finished generation, from `GET /api/v1/events`. */
export interface RequestEvent {
  at_unix_ms: number;
  id: string | null;
  model: string | null;
  prompt_tokens: number;
  completion_tokens: number;
  cached_tokens: number;
  finish_reason: string | null;
  queue_wait_ms: number;
  time_to_first_token_ms: number | null;
  total_ms: number;
  /** Which queue served it: "interactive" or "bulk". */
  band: string | null;
}

/** One request holding a slot right now. */
export interface RunningRequest {
  id: string | null;
  model: string | null;
  band: string;
  running_ms: number;
  prompt_tokens: number;
}

/** One request still waiting for a slot. */
export interface WaitingRequest {
  /** The scheduler's ticket number: a queued request has no completion id yet. */
  ticket: number;
  band: string;
  waited_ms: number;
  position: number;
}

/** Who is being served, and who is waiting, at one instant. */
export interface RequestRoster {
  capacity: number;
  running: RunningRequest[];
  waiting: WaitingRequest[];
}

/** The error envelope every failing endpoint returns. */
/**
 * A remedy as the gateway sends it.
 *
 * `label` is the sentence to show; `action` is the tag the UI switches on to
 * offer a button that applies the fix. Both are carried rather than just the
 * sentence, because a remedy the user can only read is half of what the error
 * taxonomy promises.
 */
export interface Remedy {
  label: string;
  /**
   * Absent only on the one remedy the panel makes up itself, for the case where
   * the gateway never answered at all and so cannot have sent one. Everything
   * that crosses the wire carries an action.
   */
  action?: string;
  [field: string]: unknown;
}

export interface ApiErrorBody {
  error: {
    message: string;
    type: string;
    code: string;
    param?: string | null;
    hermes?: { remedies?: Remedy[] } | null;
  };
  /** The router's settings endpoints list every validation problem here. */
  errors?: string[];
}

/**
 * One saved benchmark run.
 *
 * A record of what this machine did, not a claim about the software: the
 * machine and engine fingerprints travel with every run precisely so that a
 * number is never read as a property of the product.
 */
export interface BenchmarkRun {
  id: string;
  at_unix: number;
  machine: {
    cpu_model: string | null;
    physical_cores: number;
    logical_cores: number;
    isa_features: string[];
    total_memory: number;
    os: string;
    architecture: string;
  };
  engine: {
    backend: string;
    build: string | null;
    ggml_variant: string | null;
  };
  model: {
    id: string;
    architecture: string;
    quantization: string;
    parameters: number | null;
  };
  samples: BenchmarkSample[];
}

export interface BenchmarkSample {
  scenario: "cold_prefill" | "cached_prefill" | "decode";
  params: { n_ctx: number; n_batch: number; n_ubatch: number };
  threads: number;
  repetition: number;
  prompt_tokens: number;
  cached_tokens: number;
  /** Tokens the engine actually evaluated, which a cache hit makes far smaller. */
  prefilled_tokens: number;
  generated_tokens: number;
  prefill_ms: number | null;
  decode_ms: number | null;
  time_to_first_token_ms: number | null;
  wall_ms: number;
  engine_ticks: number | null;
  machine_ticks: number | null;
  peak_rss: number | null;
}

// --- the router (`hermes router --web-root`), `/api/router/v1` ---------------------

/** `GET /version`: on a router, `build` starts with `lightweight-router-`. */
export interface VersionBody {
  version: string;
  build: string;
}

export interface RouterDeploymentView {
  id: string;
  node: string;
  model: string;
  priority: number;
  available: boolean;
  unavailable_reason: string | null;
}

/** `GET /api/router/v1/routes`, one row. */
export interface RouterRouteView {
  name: string;
  /** What a classifier is told the route is for. */
  description: string | null;
  strategy: string;
  available: boolean;
  deployments: RouterDeploymentView[];
}

export interface RouterRoutesBody {
  object: string;
  default_route: string | null;
  data: RouterRouteView[];
}

/** One `Auto` rule, in the order rules are tried. */
export interface AutoRuleView {
  position: number;
  name: string;
  when: Record<string, unknown>;
  /** The router's own one-line wording of `when`. */
  condition: string;
  route: string;
  /** `true`: the rule asks the classifier rather than naming a route. */
  classify: boolean;
  decisions: number;
}

/** `POST /api/router/v1/classifier/check`. Sanitized: a status, never a body. */
export interface ClassifierCheckReport {
  provider: "lightweight" | "jev";
  status: string;
  model?: string;
  model_listed?: boolean;
  http_status?: number;
  checked_at: number;
  duration_ms: number;
}

export interface LightweightProviderView {
  route: string;
  timeout_ms: number;
  min_confidence: number;
  max_input_chars: number;
  active: boolean;
}

/** The Jev block. The key itself is never in it; only whether it was found. */
export interface JevProviderView {
  base_url: string;
  model: string;
  api_key_env: string;
  api_key_configured: boolean;
  /** Where the running router found the key. Absent from routers before it. */
  api_key_source?: "environment" | "credential_store" | "missing";
  timeout_ms: number;
  min_confidence: number;
  max_input_chars: number;
  include_user_text: boolean;
  active: boolean;
}

export interface ClassifierView {
  provider: "lightweight" | "jev";
  route: string | null;
  model: string | null;
  candidates: { route: string; description?: string }[];
  fallback_route: string;
  min_confidence: number;
  timeout_ms: number;
  max_input_chars: number;
  invoked_by: string[];
  outcomes: Record<string, number>;
  status: {
    last_success_at: number | null;
    last_failure_at: number | null;
    last_failure_kind: string | null;
    last_check: ClassifierCheckReport | null;
  };
  lightweight?: LightweightProviderView;
  jev?: JevProviderView;
}

/** `GET /api/router/v1/auto`. */
export interface AutoView {
  configured: boolean;
  enabled: boolean;
  name?: string;
  fallback_route?: string;
  fallback_decisions?: number;
  rules?: AutoRuleView[];
  classifier?: ClassifierView | null;
  /** Explicit cross-route fallback (R9.3.1). Absent from older routers. */
  cross_route_fallback?: CrossRouteFallbackView;
}

/** `GET /api/router/v1/auto` → `cross_route_fallback`. */
export interface CrossRouteFallbackView {
  configured: boolean;
  /** Initial route → its ordered fallback routes. */
  chains: Record<string, string[]>;
  max_routes: number;
  triggers: string[];
  /** Always `"auto"`: explicit route requests never fall back. */
  applies_to: string;
  /** From route → to route → reason → count. */
  counts: Record<string, Record<string, Record<string, number>>>;
  /** Initial route → the last route's reason → count. */
  exhausted: Record<string, Record<string, number>>;
}

/** One logical-route attempt of a request that fell back. */
export interface FallbackAttemptView {
  route: string;
  /** `committed` or `failed`. */
  outcome: string;
  reason?: string;
}

/** A routing trace's `cross_route_fallback` block. */
export interface FallbackTraceView {
  initial_route: string;
  final_route: string;
  exhausted: boolean;
  attempts: FallbackAttemptView[];
}

/** One deployment attempt in a routing trace. */
export interface DeploymentAttemptView {
  /** The logical route it was tried for (R9.3.1). */
  route?: string;
  deployment: string;
  reason: string;
  outcome: string;
  upstream_status?: number;
}

/** The parts of a routing trace the panel reads. */
export interface RoutingTraceView {
  request_id: string;
  received_at: number;
  route: string;
  requested_route: string;
  outcome: string;
  status?: number;
  attempts?: DeploymentAttemptView[];
  cross_route_fallback?: FallbackTraceView;
  /** The pre-commit request budget (R9.3.2). Present only when one is configured. */
  request_budget?: RequestBudgetTraceView;
}

/** A routing trace's `request_budget` block (R9.3.2). Timings and bounded values only. */
export interface RequestBudgetTraceView {
  configured_ms: number;
  /** `true` only when the request was answered `504 request_budget_exhausted`. */
  exhausted: boolean;
  /** `classifier`, `route_planning`, `same_route_attempt` or `cross_route_fallback`. */
  stage?: string;
  /** A logical route the budget refused to start: never attempted, never served. */
  next_unattempted_route?: string;
  elapsed_before_commit_ms?: number;
  remaining_at_commit_ms?: number;
  elapsed_ms?: number;
  remaining_ms?: number;
}

/** `GET /api/router/v1/traces`. */
export interface TracesBody {
  object: string;
  capacity: number;
  data: RoutingTraceView[];
}

/** One side (saved or running) of `GET /api/router/v1/classifier/settings`. */
export interface ClassifierSettingsSummary {
  provider: "lightweight" | "jev" | null;
  candidates: string[];
  fallback_route: string | null;
  jev: {
    base_url: string;
    model: string | null;
    api_key_env: string;
    timeout_ms: number | null;
    min_confidence: number | null;
  } | null;
  /** Running side only: where the running router found the Jev key. */
  key_source?: "environment" | "credential_store" | "missing" | null;
}

/**
 * `GET /api/router/v1/classifier/settings`: what the file holds, what is
 * running, where the key would come from, and whether a restart is pending.
 * Never a key.
 */
export interface ClassifierSettingsView {
  file: string | null;
  revision: string;
  configured: boolean;
  providers: ("lightweight" | "jev")[];
  saved: ClassifierSettingsSummary;
  active: ClassifierSettingsSummary;
  restart_required: boolean;
  restart_reasons: ("settings_changed" | "key_changed")[];
  key: {
    api_key_env: string;
    source: "environment" | "credential_store" | "missing";
    environment: boolean;
    /** `null` when the store could not be asked. */
    stored: boolean | null;
    store: { available: boolean; backend: string; detail?: string };
  };
  admin: { available: boolean; token_command?: string; detail?: string };
  /** Present on a save's answer. */
  outcome?: "saved";
  key_action?: "replaced" | "unchanged" | "removed";
}

/** The body of `PUT /api/router/v1/classifier/settings`. */
export interface ClassifierSettingsSave {
  provider: "lightweight" | "jev";
  jev?: { base_url: string; model: string; timeout_ms?: number; min_confidence?: number };
  /** Only when replacing the key; never echoed back. */
  api_key?: string;
}
