/** The vigily HTTP API (crates/vigily-server). Times are microseconds since the Unix epoch. */

export type Status = "running" | "finished" | "failed" | "aborted";
export type XAxis = "step" | "epoch" | "relative" | "wall";
export type Json = null | boolean | number | string | Json[] | { [k: string]: Json };

export interface MetricStat {
  last: number | null;
  min: number | null;
  max: number | null;
  count: number;
  last_step: number | null;
  min_step: number | null;
  max_step: number | null;
}

export interface RunRow {
  id: string;
  name: string;
  has_name: boolean;
  experiment: string | null;
  description: string | null;
  tags: string[];
  status: Status;
  /** `training`, `eval` or another kind. */
  kind: string;
  /** What the run trains or evaluates (model, prompt, endpoint, git commit), or null. */
  target: Record<string, Json> | null;
  archived: boolean;
  created_at: number;
  updated_at: number;
  ended_at: number | null;
  /** The last heartbeat, metadata write or point (microseconds, UTC). */
  last_seen: number;
  /** Running, but nothing heard for 10 minutes: the process most likely died. */
  stale: boolean;
  duration: number;
  params: Record<string, Json>;
  metrics: Record<string, MetricStat>;
}

export interface Summary {
  count: number;
  non_finite: number;
  first_step: number | null;
  last_step: number | null;
  last: number | null;
  min: number | null;
  min_step: number | null;
  max: number | null;
  max_step: number | null;
  last_epoch: number | null;
  first_time: number | null;
  last_time: number | null;
}

export interface SeriesEntry {
  id: string;
  run_id: string;
  name: string;
  context: Record<string, Json>;
  key: string;
  summary: Summary;
}

export interface RunDetail extends RunRow {
  params_tree: Record<string, Json>;
  series: SeriesEntry[];
}

export interface ExperimentInfo {
  name: string;
  runs: number;
  running: number;
  finished: number;
  failed: number;
  aborted: number;
  archived: number;
  first_created: number | null;
  last_created: number | null;
  metrics: string[];
}

export interface MetricInfo {
  key: string;
  name: string;
  context: Record<string, Json>;
  runs: number;
  /** How many of those runs are eval runs. */
  eval_runs: number;
}

export interface ParamInfo {
  key: string;
  kind: "number" | "text" | "bool" | "list" | "null" | "mixed";
  runs: number;
  distinct: number;
  values: Json[];
}

export interface Meta {
  version: string;
  repository: string;
  runs: number;
  running: number;
  archived: number;
  /** Runs per kind. */
  kinds: Record<string, number>;
  datasets: number;
  schedules: number;
  open_alerts: number;
  /** Stored traces; absent on servers without tracing. */
  traces?: number;
  refreshed_at: number;
  experiments: ExperimentInfo[];
  metrics: MetricInfo[];
  params: ParamInfo[];
}

export interface RunsResponse {
  /** Every run in the repository. */
  total: number;
  /** The runs matching the filter. */
  matched: number;
  rows: RunRow[];
  refreshed_at: number;
}

export interface ChartRequest {
  runs: string[];
  metric: string;
  x?: XAxis;
  range?: [number, number] | null;
  points?: number;
  group_by?: string | null;
  aggregate?: boolean;
}

export interface ChartSeries {
  run_id: string;
  name: string;
  group: string | null;
  y: (number | null)[];
  last: [number, number] | null;
}

export interface ChartGroup {
  label: string;
  runs: number;
  mean: (number | null)[];
  min: (number | null)[];
  max: (number | null)[];
  n: number[];
}

export interface ChartData {
  metric: string;
  x_axis: XAxis;
  x: number[];
  exact: boolean;
  domain: [number, number] | null;
  series: ChartSeries[];
  groups: ChartGroup[];
  missing: string[];
}

/** A failed request. `code` is the server's machine-readable error code (`not_found`,
 * `invalid_argument`, `conflict`, ...); `unreachable` when the server did not answer. */
export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
    readonly position?: number,
    readonly code: string = "unreachable",
  ) {
    super(message);
  }
}

/** The body of every failed `/api/v1` request. */
interface ErrorBody {
  error?: { code?: string; message?: string; position?: number };
}

/** Fired when the server answers 401: the session cookie is missing or no longer valid. */
export const UNAUTHORIZED_EVENT = "vigily:unauthorized";

/** `GET /api/v1/auth/me`: who this browser is signed in as. */
export interface Me {
  authenticated: boolean;
  principal: string | null;
  scopes: ("read" | "ingest" | "admin")[];
  mode: "local" | "server";
  auth_required: boolean;
}

async function request<T>(method: string, path: string, body?: unknown, signal?: AbortSignal): Promise<T> {
  let res: Response;
  try {
    res = await fetch(path, {
      method,
      signal,
      // The session cookie (HttpOnly, SameSite=Strict) carries the token.
      credentials: "same-origin",
      headers: body === undefined ? undefined : { "content-type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
  } catch (e) {
    if ((e as Error).name === "AbortError") throw e;
    throw new ApiError(0, "The vigily server did not answer. Check that `vigily up` is still running.");
  }
  if (!res.ok) {
    let message = `The server answered ${res.status}.`;
    let position: number | undefined;
    let code = "internal";
    try {
      const j = (await res.json()) as ErrorBody;
      message = j.error?.message ?? message;
      position = j.error?.position;
      code = j.error?.code ?? code;
    } catch {
      // not JSON
    }
    if (res.status === 401) window.dispatchEvent(new Event(UNAUTHORIZED_EVENT));
    throw new ApiError(res.status, message, position, code);
  }
  return res.json() as Promise<T>;
}

export const api = {
  me: (signal?: AbortSignal) => request<Me>("GET", "/api/v1/auth/me", undefined, signal),
  /** Trades a token for the session cookie. */
  signIn: (token: string) => request<Me>("POST", "/api/v1/auth/session", { token }),
  signOut: () => request<Me>("DELETE", "/api/v1/auth/session"),
  meta: (signal?: AbortSignal) => request<Meta>("GET", "/api/v1/meta", undefined, signal),
  runs: (p: { q: string; sort?: string | null; desc?: boolean; archived?: boolean }, signal?: AbortSignal) => {
    const s = new URLSearchParams({ q: p.q });
    if (p.sort) s.set("sort", p.sort);
    if (p.desc) s.set("desc", "true");
    if (p.archived) s.set("archived", "true");
    return request<RunsResponse>("GET", `/api/v1/runs?${s}`, undefined, signal);
  },
  run: (id: string, signal?: AbortSignal) => request<RunDetail>("GET", `/api/v1/runs/${encodeURIComponent(id)}`, undefined, signal),
  patchRun: (id: string, patch: Partial<Pick<RunRow, "name" | "experiment" | "description" | "tags" | "archived">> & { status?: "aborted" }) =>
    request<RunRow>("PATCH", `/api/v1/runs/${encodeURIComponent(id)}`, patch),
  chart: (req: ChartRequest, signal?: AbortSignal) => request<ChartData>("POST", "/api/v1/chart", req, signal),
  /** Deletes runs that are not running; the server refuses the whole request otherwise. */
  deleteRuns: (ids: string[]) => request<{ deleted: number }>("POST", "/api/v1/runs/delete", { ids }),
};

/** Parameters and metrics whose names start with this are captured by the SDK, not set by the user. */
export const SYSTEM = "__system__";
/** Reserved keys (`__system__`, `__run__`) are shown in their own places, not as parameters. */
export const isSystem = (key: string) => key.startsWith("__");

/** A target's short name: its model, name or reference, else every value. */
export function targetLabel(t: Record<string, Json> | null): string {
  if (!t) return "";
  for (const k of ["model", "name", "ref"]) if (typeof t[k] === "string") return t[k] as string;
  return targetText(t);
}

/** A target reference as one line: `model clf-v2, git 4f2c1ab`. */
export function targetText(t: Record<string, Json> | null): string {
  if (!t) return "";
  return Object.entries(t)
    .map(([k, v]) => (k === "ref" ? String(v) : `${k} ${typeof v === "string" ? v : JSON.stringify(v)}`))
    .join(", ");
}

// ---------------------------------------------------------------------------------------------
// Evaluations

export interface DatasetInfo {
  name: string;
  description: string | null;
  created_at: number;
  updated_at: number;
  latest: number;
  items: number;
}

export interface VersionSummary {
  version: number;
  created_at: number;
  note: string | null;
  digest: string;
  changes: { added: number; updated: number; removed: number };
  source: string | null;
  storage_version: number | null;
  items: number;
}

export interface Item {
  id: string;
  hash: string;
  input: Json;
  expected: Json;
  metadata: Record<string, Json> | null;
}

export interface DatasetResponse {
  info: DatasetInfo;
  version: VersionSummary;
  versions: VersionSummary[];
  total: number;
  items: Item[];
  runs: { id: string; name: string; created_at: number; version: number; target: Record<string, Json> | null }[];
}

export interface Score {
  name: string;
  value: number | null;
  passed: boolean | null;
  reason: string | null;
  evaluator: string;
  evaluator_version: string;
}

export interface Label {
  run_id: string;
  item_id: string;
  name: string;
  value: number | null;
  passed: boolean | null;
  comment: string | null;
  created_at: number;
}

export interface ItemRow {
  item_id: string;
  input: Json;
  expected: Json;
  metadata: Json;
  output: Json;
  error: string | null;
  latency_ms: number | null;
  scores: Score[];
  labels: Label[];
  failed: boolean;
  /** The trace recorded while the target answered this item, if any. */
  trace_id?: string | null;
}

export interface ItemsResponse {
  run_id: string;
  dataset: { name: string; version: number; digest: string; items: number } | null;
  total: number;
  failed: number;
  errors: number;
  scores: Record<string, { mean: number | null; pass_rate: number | null; n: number }>;
  items: ItemRow[];
}

export type Change = "regressed" | "fixed" | "changed" | "both_failed" | "both_passed" | "only_a" | "only_b";

export interface CompareResponse {
  a: { id: string; name: string; created_at: number; target: Record<string, Json> | null; dataset: Json };
  b: { id: string; name: string; created_at: number; target: Record<string, Json> | null; dataset: Json };
  counts: Partial<Record<Change, number>>;
  items: {
    item_id: string;
    input: Json;
    expected: Json;
    a: { output: Json; error: string | null; scores: Score[]; failed: boolean } | null;
    b: { output: Json; error: string | null; scores: Score[]; failed: boolean } | null;
    change: Change;
  }[];
}

export type ScheduleStatus = "running" | "succeeded" | "failed" | "timed_out" | "skipped_overlap" | "skipped_missed" | "interrupted";

export interface ScheduleRunSummary {
  id: string;
  schedule: string;
  scheduled_for: number;
  started_at: number;
  ended_at: number | null;
  attempt: number;
  status: ScheduleStatus;
  exit_code: number | null;
  reason: string | null;
  has_output: boolean;
  eval_runs?: { id: string; name: string; status: Status; target: Record<string, Json> | null }[];
}

export interface ScheduleRunDetail extends ScheduleRunSummary {
  command: string[];
  stdout: string;
  stderr: string;
}

export interface Schedule {
  name: string;
  description: string | null;
  cron: string;
  timezone: string;
  command: string[];
  workdir: string;
  timeout: string;
  retries: number;
  missed: "skip" | "run_once";
  enabled: boolean;
  next_run: number | null;
  last_run: ScheduleRunSummary | null;
  recent: ScheduleRunSummary[];
  runs: number;
}

export type Level = "stable" | "moderate" | "drift";

export interface SuiteRun {
  run_id: string;
  name: string;
  created_at: number;
  status: Status;
  dataset_version: number | null;
  schedule: string | null;
  scores: Record<string, number>;
}

export interface Baseline {
  mode: "rolling" | "pinned";
  window: number;
  runs: string[];
  updated_at: number;
}

export interface SuiteSummary {
  key: string;
  label: string;
  experiment: string | null;
  target: Record<string, Json> | null;
  dataset: string | null;
  schedule: string | null;
  runs: number;
  scores: string[];
  latest: SuiteRun | null;
  baseline: Baseline;
  behaviour: {
    score: string;
    drifted: boolean;
    delta: number;
    p: number | null;
    regressions: number;
    /** Absent from engines before 0.1.0-beta.3, like the fields below. */
    p_adjusted?: number;
    effect_size?: number;
    mde?: number;
    insufficient?: boolean;
  }[];
  data: Level | null;
}

export interface HistoryPoint {
  run_id: string;
  created_at: number;
  value: number | null;
  baseline_mean: number | null;
  baseline_low: number | null;
  baseline_high: number | null;
  drifted: boolean;
  p: number | null;
  regressions: number;
  p_adjusted?: number;
  insufficient?: boolean;
}

/** What an evaluator declares about its score; every field optional. */
export interface ScoreMeta {
  higher_is_better?: boolean;
  pass_threshold?: number;
  min_effect?: number;
  min_effect_rel?: number;
  gate?: boolean;
}

export interface BehaviourDrift {
  score: string;
  run_id: string;
  baseline_runs: string[];
  higher_is_better: boolean;
  /** Items matched and tested in pairs; false for the unpaired fallback. */
  paired: boolean;
  n_current: number;
  n_baseline: number;
  current_mean: number;
  baseline_mean: number;
  baseline_std: number;
  delta: number;
  ci: [number, number] | null;
  test: { name: "wilcoxon signed-rank" | "mcnemar mid-p" | "mann-whitney u"; statistic: number; z: number; p: number; n?: number } | null;
  /** p after correcting for the run's other scores. */
  p_adjusted?: number;
  adjustment?: "benjamini-hochberg" | "holm";
  /** Rank-biserial correlation, −1 to 1. */
  effect_size?: number;
  /** Minimum detectable effect at 80 % power. */
  mde?: number;
  /** The smallest change that counts for this score. */
  min_effect?: number;
  /** Too little evidence to call the run unchanged; never set when it drifted. */
  insufficient?: boolean;
  note?: string;
  direction_from?: "evaluator" | "name";
  gate?: boolean;
  worse: boolean;
  drifted: boolean;
  previous_run: string | null;
  regressions: { item_id: string; before: number | null; after: number | null }[];
  fixed: { item_id: string }[];
  regression_inputs: Json[];
}

export interface SuiteDetail {
  key: string;
  label: string;
  experiment: string | null;
  target: Record<string, Json> | null;
  dataset: string | null;
  schedule: string | null;
  scores: string[];
  runs: SuiteRun[];
  baseline: Baseline;
  config: { alpha: number; min_effect: number; q?: number };
  score_meta?: Record<string, ScoreMeta>;
  history: Record<string, HistoryPoint[]>;
  selected: string | null;
  drift: BehaviourDrift[];
}

export interface FeatureDrift {
  feature: string;
  kind: "numeric" | "categorical";
  n_baseline: number;
  n_current: number;
  psi: number | null;
  ks: { d: number; p: number } | null;
  js: number | null;
  chi_squared: { statistic: number; df: number; p: number } | null;
  /** Normed Wasserstein distance, above 1 000 values per side. */
  wasserstein?: number;
  p_adjusted?: number;
  level: Level;
  /** Fewer than 100 values on one side. */
  insufficient?: boolean;
  note: string | null;
  bins: { label: string; baseline: number; current: number }[];
}

export interface DataDriftResponse {
  run_id: string;
  baseline_runs: string[];
  features: FeatureDrift[];
  thresholds: {
    psi_moderate: number;
    psi_drift: number;
    js_moderate: number;
    js_drift: number;
    q?: number;
    min_values?: number;
    wasserstein?: number;
    rare_share?: number;
    critical_share?: number;
  };
}

export interface Alert {
  id: string;
  kind: "behaviour_drift" | "data_drift" | "schedule_failed" | "prompt_drift" | "connector_failed";
  severity: "warning" | "critical";
  title: string;
  detail: string;
  suite: string | null;
  run_id: string | null;
  schedule: string | null;
  created_at: number;
  acknowledged_at: number | null;
  /** Whether the deprecated `[alerts] webhook` accepted it; null when there is none. */
  delivered: boolean | null;
  /** Deliveries to notification channels by status; absent when the alert was routed nowhere. */
  deliveries?: DeliverySummary;
  /** The experiment (project) of the alert's run. */
  experiment?: string;
  /** The suite's name, when the alert is about a suite. */
  suite_name?: string;
  /** Prompt drift alerts: the prompt's name. */
  prompt?: string;
  /** Prompt drift alerts: the versions compared. */
  prompt_versions?: { from: number; to: number };
  /** Prompt drift alerts: the pair, the level or behavioural verdict, and the explanation. */
  prompt_drift?: { pair: string; level?: string; behaviour?: string; summary: string; explanation?: string[] };
}

const enc = encodeURIComponent;

export const evalApi = {
  datasets: (signal?: AbortSignal) => request<DatasetInfo[]>("GET", "/api/v1/datasets", undefined, signal),
  dataset: (name: string, p: { version?: number | null; q?: string }, signal?: AbortSignal) => {
    const s = new URLSearchParams();
    if (p.version) s.set("version", String(p.version));
    if (p.q) s.set("q", p.q);
    return request<DatasetResponse>("GET", `/api/v1/datasets/${enc(name)}?${s}`, undefined, signal);
  },
  items: (run: string, signal?: AbortSignal) => request<ItemsResponse>("GET", `/api/v1/runs/${enc(run)}/items`, undefined, signal),
  label: (run: string, l: { item_id: string; name: string; value?: number | null; passed?: boolean | null; comment?: string | null }) =>
    request<Label>("POST", `/api/v1/runs/${enc(run)}/labels`, l),
  audit: (run: string, signal?: AbortSignal) => request<Record<string, Json>>("GET", `/api/v1/runs/${enc(run)}/audit`, undefined, signal),
  compare: (a: string, b: string, signal?: AbortSignal) => request<CompareResponse>("GET", `/api/v1/compare?a=${enc(a)}&b=${enc(b)}`, undefined, signal),
  schedules: (signal?: AbortSignal) => request<{ config_path: string | null; schedules: Schedule[] }>("GET", "/api/v1/schedules", undefined, signal),
  scheduleRuns: (name: string, signal?: AbortSignal) => request<{ runs: ScheduleRunSummary[] }>("GET", `/api/v1/schedules/${enc(name)}/runs`, undefined, signal),
  scheduleRun: (name: string, id: string, signal?: AbortSignal) => request<ScheduleRunDetail>("GET", `/api/v1/schedules/${enc(name)}/runs/${enc(id)}`, undefined, signal),
  suites: (signal?: AbortSignal) => request<SuiteSummary[]>("GET", "/api/v1/suites", undefined, signal),
  suite: (key: string, run: string | null, signal?: AbortSignal) =>
    request<SuiteDetail>("GET", `/api/v1/suites/${enc(key)}${run ? `?run=${enc(run)}` : ""}`, undefined, signal),
  setBaseline: (key: string, b: Baseline) => request<Baseline>("PUT", `/api/v1/suites/${enc(key)}/baseline`, b),
  dataDrift: (key: string, run: string | null, signal?: AbortSignal) =>
    request<DataDriftResponse>("GET", `/api/v1/suites/${enc(key)}/data-drift${run ? `?run=${enc(run)}` : ""}`, undefined, signal),
  alerts: (signal?: AbortSignal) => request<Alert[]>("GET", "/api/v1/alerts", undefined, signal),
  ackAlert: (id: string, acknowledged: boolean) => request<Alert>("POST", `/api/v1/alerts/${enc(id)}`, { acknowledged }),
  deliveries: (id: string, signal?: AbortSignal) => request<Deliveries>("GET", `/api/v1/alerts/${enc(id)}/deliveries`, undefined, signal),
};

/** Where a secret comes from and what can be shown about it; never its value. */
export interface SecretState {
  /** `stored`, `env:<NAME>`, `config` (the `[alerts] webhook` URL) or `none`. */
  source: string;
  /** `…` and the last four characters of a stored value of at least eight characters. */
  hint?: string;
  changed_by?: string;
  changed_at?: number;
  /** Neither the current nor the previous key decrypts the stored value. */
  undecryptable?: boolean;
}

/** `GET /api/v1/secrets`: the encryption key's status and the stored secrets. */
export interface SecretsStatus {
  key: "env" | "file" | "none";
  previous_key: boolean;
  /** Whether values can be stored; without a key only `env:NAME` references work. */
  can_store: boolean;
  /** Why values cannot be stored and how to fix it. */
  message?: string;
  secrets: ({ name: string } & SecretState)[];
}

export type ChannelKind = "slack" | "teams" | "discord" | "webhook" | "email";
export type SmtpSecurity = "starttls" | "tls" | "none";

/** A channel's settings that are not secret; fields that do not apply to its kind are left out. */
export interface ChannelSettings {
  host?: string;
  port?: number;
  security?: SmtpSecurity;
  username?: string;
  from?: string;
  to?: string[];
  /** Messages sent at once before the per-minute rate applies (5 when left out). */
  burst?: number;
  /** Messages per minute after the burst (20 when left out). */
  per_minute?: number;
}

export type DeliveryStatus = "pending" | "sent" | "failed";

/** One alert's delivery to one channel, or a test send (`alert_id` `test`). */
export interface Delivery {
  alert_id: string;
  channel_id: string;
  channel_name: string;
  kind: ChannelKind;
  status: DeliveryStatus;
  attempts: number;
  /** HTTP status, or the SMTP reply code for e-mail. */
  status_code?: number;
  /** Why the last attempt failed, without secrets. */
  error?: string;
  created_at: number;
  updated_at: number;
  next_attempt_at?: number;
}

export interface Deliveries {
  deliveries: Delivery[];
}

export interface DeliverySummary {
  sent: number;
  failed: number;
  pending: number;
}

export interface Channel {
  id: string;
  name: string;
  kind: ChannelKind;
  enabled: boolean;
  /** Whether the default routing rule sends alerts here. */
  default: boolean;
  settings: ChannelSettings;
  /** Each secret field of the kind with its state. */
  secrets: Record<string, SecretState>;
  /** `api`, or `config` for the read-only channel of `[alerts] webhook` in vigily.toml. */
  source: "api" | "config";
  created_at: number;
  updated_at: number;
  changed_by?: string;
  last_delivery?: Delivery;
}

/** A secret field in a request: a value to store (empty removes it) or an engine environment variable. */
export type SecretInput = { value: string } | { env: string };

export interface NewChannel {
  name: string;
  kind: ChannelKind;
  enabled: boolean;
  default: boolean;
  settings: ChannelSettings;
  secrets: Record<string, SecretInput>;
}

export type ChannelPatch = Partial<Omit<NewChannel, "kind">>;

/** The outcome of one attempt to send a test alert. */
export interface TestResult {
  ok: boolean;
  status_code?: number;
  error?: string;
  duration_ms: number;
}

export type AlertKind = Alert["kind"];
export type Severity = Alert["severity"];

/** What a routing rule matches; every field left out matches everything. */
export interface RuleMatch {
  kinds?: AlertKind[];
  severities?: Severity[];
  /** Globs: `*` any characters, `?` one. */
  experiment?: string;
  suite?: string;
  schedule?: string;
}

export interface Rule {
  name?: string;
  match: RuleMatch;
  /** Channel ids. */
  channels: string[];
  /** Skip later rules and the default rule when this one matches. */
  stop?: boolean;
}

export interface Rules {
  /** 0 before the rules were first saved; each save adds one. */
  version: number;
  rules: Rule[];
  updated_at?: number;
  changed_by?: string;
}

/** The secret fields of each kind and whether each is required (`ChannelKind::secret_fields`). */
export const SECRET_FIELDS: Record<ChannelKind, [string, boolean][]> = {
  slack: [["webhook_url", true]],
  teams: [["webhook_url", true]],
  discord: [["webhook_url", true]],
  webhook: [
    ["url", true],
    ["signing_key", false],
  ],
  email: [["password", false]],
};

export const notifyApi = {
  secrets: (signal?: AbortSignal) => request<SecretsStatus>("GET", "/api/v1/secrets", undefined, signal),
  channels: (signal?: AbortSignal) => request<{ channels: Channel[] }>("GET", "/api/v1/notifications/channels", undefined, signal),
  channel: (id: string, signal?: AbortSignal) => request<Channel>("GET", `/api/v1/notifications/channels/${enc(id)}`, undefined, signal),
  createChannel: (c: NewChannel) => request<Channel>("POST", "/api/v1/notifications/channels", c),
  updateChannel: (id: string, p: ChannelPatch) => request<Channel>("PATCH", `/api/v1/notifications/channels/${enc(id)}`, p),
  deleteChannel: (id: string) => request<{ deleted: boolean }>("DELETE", `/api/v1/notifications/channels/${enc(id)}`),
  testChannel: (id: string) => request<TestResult>("POST", `/api/v1/notifications/channels/${enc(id)}/test`, {}),
  rules: (signal?: AbortSignal) => request<Rules>("GET", "/api/v1/notifications/rules", undefined, signal),
  setRules: (version: number, rules: Rule[]) => request<Rules>("PUT", "/api/v1/notifications/rules", { version, rules }),
};

/** How much of a span's inputs and outputs the project stores. */
export type Payloads = "full" | "truncated" | "metadata";

export interface TraceRow {
  id: string;
  name: string;
  root: string;
  run_id: string | null;
  run_name: string | null;
  eval_item: string | null;
  project: string | null;
  start_time: number;
  end_time: number;
  duration_us: number;
  status: "ok" | "error";
  spans: number;
  errors: number;
  /** Spans that called a model. */
  llm_calls: number;
  input_tokens: number;
  output_tokens: number;
  cached_tokens: number;
  /** In `currency`; null when no model call in the trace has a price. */
  cost: number | null;
  /** Model calls without a configured price. */
  unpriced: number;
  /** Some spans were priced in another currency after a settings change; they are not in `cost`. */
  mixed_currency?: boolean;
  currency: string;
  models: string[];
  /** The prompt versions its spans used (at most 8). */
  prompts?: { name: string; version: number }[];
  payloads: Payloads;
  chunks: number;
}

export interface TracesResponse {
  total: number;
  rows: TraceRow[];
  totals: {
    traces: number;
    errors: number;
    input_tokens: number;
    output_tokens: number;
    cached_tokens: number;
    cost: Record<string, number>;
    unpriced: number;
    p50_us: number | null;
    p95_us: number | null;
  };
  models: string[];
  runs: { id: string; name: string }[];
  payloads: Payloads;
  max_field_bytes: number;
  currency: string;
}

export interface Span {
  span_id: string;
  parent_id: string | null;
  name: string;
  /** `llm`, `tool`, `retrieval`, `chain`, `embedding`, `agent`, `other` or another word. */
  kind: string;
  start_time: number;
  end_time: number;
  status: "ok" | "error" | "unset";
  error: string | null;
  attributes: Record<string, Json>;
  model: string | null;
  provider: string | null;
  input: Json | null;
  output: Json | null;
  usage: { input_tokens?: number | null; output_tokens?: number | null; cached_tokens?: number | null } | null;
  cost: number | null;
  /** The currency of `cost`. */
  currency?: string;
  payloads: Payloads;
  /** Stored under the strictest configured policy because the trace's project was not known yet. */
  provisional?: boolean;
  /** Fields cut to the size limit, with their original size in bytes. */
  truncated?: Record<string, number>;
  /** Attributes left out by the limits or the payload mode. */
  dropped_attributes?: number;
}

export interface TraceDetail {
  trace: TraceRow;
  spans: Span[];
  /** The field limit of the trace's payload policy, in bytes. */
  max_field_bytes?: number;
}

export interface TraceFilter {
  run?: string | null;
  model?: string | null;
  status?: "ok" | "error" | null;
  since?: number | null;
  until?: number | null;
  q?: string | null;
  eval_item?: string | null;
  /** A prompt name, or one version: `support/answer@8`. */
  prompt?: string | null;
  limit?: number;
  offset?: number;
}

export const traceApi = {
  list: (f: TraceFilter, signal?: AbortSignal) => {
    const s = new URLSearchParams();
    for (const [k, v] of Object.entries(f)) if (v !== null && v !== undefined && v !== "") s.set(k, String(v));
    return request<TracesResponse>("GET", `/api/v1/traces?${s}`, undefined, signal);
  },
  get: (id: string, signal?: AbortSignal) => request<TraceDetail>("GET", `/api/v1/traces/${enc(id)}`, undefined, signal),
};

// ---------------------------------------------------------------------------------------------
// Prompts: the registry, drift verdicts and their settings (vigily-api `prompts`, `prompt_drift`).

export type PromptKind = "text" | "chat";
export type PromptSource = "vigily" | "langfuse";
/** How much a prompt changed, lowest first. */
export type DriftLevel = "unchanged" | "cosmetic" | "minor" | "moderate" | "major";
export const DRIFT_LEVELS: DriftLevel[] = ["unchanged", "cosmetic", "minor", "moderate", "major"];
export type BehaviourVerdict = "regressed" | "improved" | "no_change" | "insufficient";

/** A prompt's last verdict, kept with its head. */
export interface DriftSummary {
  from: number;
  to: number;
  /** `previous`, `label:<label>`, `cumulative` or `request`. */
  pair: string;
  level: DriftLevel;
  behaviour?: BehaviourVerdict;
  summary: string;
  computed_at: number;
}

export interface Prompt {
  name: string;
  kind: PromptKind;
  latest_version: number;
  labels: Record<string, number>;
  tags: string[];
  source: PromptSource;
  /** The connector's id, for imported prompts. */
  connector?: string;
  created_at: number;
  updated_at: number;
  /** Imported versions deleted at the source. */
  upstream_deleted?: number[];
  drift?: DriftSummary;
}

export interface LinkCounts {
  eval_runs: number;
  runs: number;
  suites: number;
  traces: number;
}

export type ChatEntry = { role: string; content: string } | { placeholder: string };
export type Template = string | ChatEntry[];

export interface PromptVersion {
  name: string;
  version: number;
  kind: PromptKind;
  template: Template;
  variables: string[];
  model?: string;
  params: Record<string, Json>;
  config: Record<string, Json>;
  commit_message?: string;
  author?: string;
  created_at: number;
  source: PromptSource;
  upstream?: { connector: string; id: string; version: number; updated_at?: number };
  /** The template with prompt references inlined (imports that store it). */
  resolved?: Template;
  content_hash: string;
  changes?: { from: number; added: number; removed: number };
  labels?: string[];
  upstream_deleted?: boolean;
}

export interface PromptVersionSummary {
  version: number;
  labels: string[];
  model?: string;
  commit_message?: string;
  author?: string;
  created_at: number;
  content_hash: string;
  changes?: { from: number; added: number; removed: number };
  upstream_deleted?: boolean;
  /** The static level against the previous version. */
  drift?: DriftLevel;
  /** What the prompt's linked schedules did for this version. */
  linked?: LinkedVersion;
}

export type LinkedState = "started" | "pending" | "superseded" | "first_version" | "not_started";

export interface LinkedVersion {
  state: LinkedState;
  at: number;
  schedules: { schedule: string; state: LinkedState; run?: string; superseded_by?: number; at: number }[];
  superseded_by?: number;
  note: string;
}

export interface PromptEvent {
  at: number;
  principal: string;
  action: "created" | "labelled" | "unlabelled" | "deleted";
  version: number;
  label?: string;
  previous?: number;
}

export interface LinkedRun {
  run_id: string;
  name: string;
  kind: string;
  experiment?: string;
  created_at: number;
  status: Status;
  version: number;
}

export interface PromptSuite {
  key: string;
  experiment?: string;
  dataset?: string;
  prompt: string;
  versions: number[];
  scores: string[];
  runs: { run_id: string; name: string; created_at: number; status: Status; version: number; dataset_version?: number; scores: Record<string, number> }[];
}

export interface PromptLinks {
  name: string;
  versions: { version: number; eval_runs: number; runs: number; traces: number }[];
  suites: PromptSuite[];
  runs: LinkedRun[];
}

export interface Finding {
  what: string;
  level: DriftLevel;
  detail?: string;
  key?: string;
  from?: Json;
  to?: Json;
}

export interface MessageChange {
  message: string;
  level: DriftLevel;
  token_distance: number;
  changed_lines: number;
}

export interface ScoreChange {
  score: string;
  verdict: BehaviourVerdict;
  from: number;
  to: number;
  delta: number;
  n: number;
  higher_is_better: boolean;
  test?: string;
  p?: number;
  p_adjusted?: number;
  rank_biserial?: number;
  mde?: number;
  min_effect: number;
  regressions: number;
  fixed: number;
  /** Why the verdict is `insufficient`. */
  note?: string;
}

export interface SegmentChange {
  key: string;
  value: string;
  score: string;
  verdict: BehaviourVerdict;
  n: number;
  from: number;
  to: number;
  delta: number;
  p?: number;
  p_adjusted?: number;
  rank_biserial?: number;
}

/** The windows production evidence compares, around a watched label's move. */
export interface TraceWindows {
  label: string;
  moved_at: number;
  from_start: number;
  to_end: number;
  complete: boolean;
  n_from: number;
  n_to: number;
}

export type DriftCheck =
  | { check: "structural"; level: DriftLevel; findings: Finding[] }
  | { check: "text"; level: DriftLevel; token_distance: number; changed_lines: number; message?: string; messages?: MessageChange[] }
  | { check: "parameters"; level: DriftLevel; findings: Finding[] }
  | {
      check: "behaviour";
      verdict: BehaviourVerdict;
      suite: string;
      experiment?: string;
      dataset?: string;
      /** Absent for `source: "traces"`. */
      from_runs?: string[];
      to_run?: string;
      scores: ScoreChange[];
      segments?: SegmentChange[];
      /** `evals` (the default) or `traces`: production scores around a label move. */
      source?: "evals" | "traces";
      windows?: TraceWindows;
    }
  /** A check from a newer engine; shown by name only. */
  | { check: string; level?: DriftLevel };

export interface DiffSpan {
  text: string;
  changed?: boolean;
}

export interface DiffLine {
  tag: "equal" | "delete" | "insert";
  old?: number;
  new?: number;
  spans: DiffSpan[];
}

export interface DiffBlock {
  message: string;
  from_role?: string;
  to_role?: string;
  lines: DiffLine[];
}

export interface PromptDrift {
  name: string;
  from: number;
  to: number;
  pair: string;
  level: DriftLevel;
  behaviour?: BehaviourVerdict;
  checks: DriftCheck[];
  summary: string;
  explanation: string[];
  computed_at: number;
  config_digest: string;
  blocks?: DiffBlock[];
}

export interface Thresholds {
  text_moderate: number;
  text_major: number;
  temperature: number;
}

export interface PromptOverrides {
  thresholds?: Thresholds;
  watched_labels?: string[];
  alert_level?: DriftLevel;
  notify_on?: BehaviourVerdict[];
  schedules?: string[];
}

export interface PromptSettings {
  /** 0 before the settings were first saved; each save adds one. */
  version: number;
  thresholds: Thresholds;
  watched_labels: string[];
  alert_level: DriftLevel;
  notify_on?: BehaviourVerdict[];
  cumulative_days: number;
  window: number;
  /** Production evidence: days compared before and after a label move (7). */
  trace_window_days?: number;
  /** Production evidence: the fewest scored traces a window needs (50). */
  min_traces?: number;
  prompts?: Record<string, PromptOverrides>;
  updated_at?: number;
  changed_by?: string;
}

/** A prompt name as one path segment: `/` becomes `%2F`. */
const seg = (name: string) => encodeURIComponent(name);

export const promptApi = {
  list: (signal?: AbortSignal) => request<{ prompts: Prompt[]; links?: Record<string, LinkCounts> }>("GET", "/api/v1/prompts", undefined, signal),
  version: (name: string, version: number | null, signal?: AbortSignal) =>
    request<PromptVersion>("GET", `/api/v1/prompts/${seg(name)}${version ? `?version=${version}` : ""}`, undefined, signal),
  versions: (name: string, signal?: AbortSignal) => request<{ prompt: Prompt; versions: PromptVersionSummary[] }>("GET", `/api/v1/prompts/${seg(name)}/versions`, undefined, signal),
  events: (name: string, signal?: AbortSignal) => request<{ name: string; events: PromptEvent[] }>("GET", `/api/v1/prompts/${seg(name)}/events`, undefined, signal),
  links: (name: string, signal?: AbortSignal) => request<PromptLinks>("GET", `/api/v1/prompts/${seg(name)}/links`, undefined, signal),
  diff: (name: string, from: number | null, to: number | null, signal?: AbortSignal) => {
    const s = new URLSearchParams();
    if (from) s.set("from", String(from));
    if (to) s.set("to", String(to));
    return request<PromptDrift>("GET", `/api/v1/prompts/${seg(name)}/diff?${s}`, undefined, signal);
  },
  drift: (name: string, signal?: AbortSignal) => request<{ name: string; verdicts: PromptDrift[] }>("GET", `/api/v1/prompts/${seg(name)}/drift`, undefined, signal),
  calibration: (name: string, signal?: AbortSignal) =>
    request<{ name: string; steps: { from: number; to: number; token_distance: number; level: DriftLevel }[]; quantiles: Record<string, number>; thresholds: Thresholds; levels: Record<string, number> }>(
      "GET",
      `/api/v1/prompts/${seg(name)}/calibration`,
      undefined,
      signal,
    ),
  settings: (signal?: AbortSignal) => request<PromptSettings>("GET", "/api/v1/prompts/settings", undefined, signal),
  setSettings: (s: PromptSettings) => request<PromptSettings>("PUT", "/api/v1/prompts/settings", s),
};

// ---------------------------------------------------------------------------------------------
// Connectors: prompts imported from Langfuse (vigily-api `connectors`).

export type ConnectorState = "never" | "ok" | "retrying" | "failing" | "disabled";

export interface SyncCounts {
  prompts: number;
  versions: number;
  labels: number;
  deleted: number;
  conflicts: number;
}

export interface SyncReport {
  trigger: "poll" | "manual" | "webhook";
  full: boolean;
  prompt?: string;
  started_at: number;
  finished_at: number;
  ok: boolean;
  counts: SyncCounts;
  requests: number;
  error?: string;
}

export interface ConnectorStatus {
  state: ConnectorState;
  last_sync?: SyncReport;
  last_success_at?: number;
  last_error?: string;
  failures: number;
  /** Prompts this connector has in the registry now. */
  prompts: number;
  totals: SyncCounts;
  next_sync_at?: number;
}

export interface Connector {
  id: string;
  name: string;
  kind: "langfuse";
  enabled: boolean;
  settings: { host: string; public_key: string; interval: number; resolve?: boolean; prompts?: string[] };
  secrets: Record<string, SecretState>;
  /** The folder of its imported prompts: `langfuse/<name>`. */
  folder: string;
  /** Relative to the engine's address. */
  webhook_path: string;
  status: ConnectorStatus;
  created_at: number;
  updated_at: number;
  changed_by?: string;
}

export interface ConnectorFields {
  enabled?: boolean;
  host?: string;
  public_key?: string;
  interval?: number;
  resolve?: boolean;
  prompts?: string[];
  secrets?: Record<string, SecretInput>;
}

export interface ConnectorLogEntry {
  at: number;
  level: "info" | "warning" | "error";
  kind: "sync" | "conflict" | "webhook";
  prompt?: string;
  version?: number;
  message: string;
}

export const connectorApi = {
  list: (signal?: AbortSignal) => request<{ connectors: Connector[] }>("GET", "/api/v1/connectors", undefined, signal),
  get: (id: string, signal?: AbortSignal) => request<Connector>("GET", `/api/v1/connectors/${enc(id)}`, undefined, signal),
  create: (c: ConnectorFields & { name: string; kind: "langfuse"; public_key: string }) => request<Connector>("POST", "/api/v1/connectors", c),
  update: (id: string, p: ConnectorFields) => request<Connector>("PATCH", `/api/v1/connectors/${enc(id)}`, p),
  remove: (id: string, prompts: "keep" | "delete") => request<{ deleted: boolean; prompts_deleted: number }>("DELETE", `/api/v1/connectors/${enc(id)}?prompts=${prompts}`),
  sync: (id: string) => request<SyncReport>("POST", `/api/v1/connectors/${enc(id)}/sync`, {}),
  log: (id: string, kind: ConnectorLogEntry["kind"] | null, signal?: AbortSignal) =>
    request<{ entries: ConnectorLogEntry[] }>("GET", `/api/v1/connectors/${enc(id)}/log?limit=200${kind ? `&kind=${kind}` : ""}`, undefined, signal),
};
