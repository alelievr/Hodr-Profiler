// Typed wrappers for every Tauri command and event in docs/CONTRACT.md. Outside Tauri (plain browser,
// `npm run dev`) calls go to the synthetic backend in ./mock.ts, loaded lazily so it never ships in the
// Tauri code path.

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type {
  ActionStalls,
  AnalysisEstimate,
  AgentEvent,
  AgentRunRecord,
  AgentRunRequest,
  AgentStatus,
  Insight,
  InsightsChanged,
  ApiEventPage,
  CategoryDef,
  EnvelopeSource,
  McpSelection,
  OccupancyShader,
  ShaderBreakdown,
  ShaderLineSort,
  ShaderLines,
  PassBreakdown,
  StallType,
  StallScale,
  RangeCycles,
  MemoryAnalysis,
  AtomicsAnalysis,
  GpuActivityCols,
  CollectRequest,
  ImportOptions,
  JobDone,
  JobProgress,
  MetricKey,
  PassFrameValue,
  PassStats,
  SeriesEnvelope,
  Settings,
  TraceDetail,
  TraceId,
  TraceMeta,
  CatalogMetric,
  LaneSpec,
  MetricLoadStatus,
  MetricPassStats,
  ExactRequest,
  MetricView,
  RangeScope,
} from "./types.ts";

/** Candidates for the import dialog (re-exported; the mirror of `model::DEFAULT_METRICS` lives in types.ts). */
export { DEFAULT_METRICS } from "./types.ts";

export type JobId = number;

/** A pass-scoped query's coverage: a RangeScope, a bare inclusive frame range, or null (all frames). */
export type ScopeArg = RangeScope | [number, number] | null | undefined;

/** Command args of a scope: frameStart/frameEnd, and windowStartNs/windowEndNs for a precise time window. */
export function scopeArgs(scope: ScopeArg): { frameStart?: number; frameEnd?: number; windowStartNs?: number; windowEndNs?: number } {
  if (!scope) return {};
  const sc: RangeScope = Array.isArray(scope) ? { frames: scope, window: null } : scope;
  const out: { frameStart?: number; frameEnd?: number; windowStartNs?: number; windowEndNs?: number } = {};
  if (sc.frames) {
    out.frameStart = sc.frames[0];
    out.frameEnd = sc.frames[1];
  }
  if (sc.window && sc.window[1] > sc.window[0]) {
    out.windowStartNs = sc.window[0];
    out.windowEndNs = sc.window[1];
  }
  return out;
}

export const isTauri: boolean = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

type MockModule = typeof import("./mock.ts");
let mockModule: Promise<MockModule> | null = null;
const loadMock = (): Promise<MockModule> => (mockModule ??= import("./mock.ts"));

/** Error from a command, with the backend's message. */
export class ApiError extends Error {
  readonly command: string;
  constructor(command: string, message: string) {
    super(message);
    this.name = "ApiError";
    this.command = command;
  }
}

function messageOf(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  if (e && typeof e === "object" && "message" in e && typeof (e as { message: unknown }).message === "string") {
    return (e as { message: string }).message;
  }
  try {
    return JSON.stringify(e);
  } catch {
    return String(e);
  }
}

/** Invoke round trips per command (ms, from the call to the resolved payload), for profiling the IPC. */
export interface IpcStat {
  n: number;
  totalMs: number;
  maxMs: number;
  lastMs: number;
  /** Bytes of binary payloads (ArrayBuffer / typed array replies), summed. */
  bytes: number;
  lastBytes: number;
  /** Last 64 round trips (ms), oldest first. */
  recent: number[];
}

const nowMs = (): number => (typeof performance !== "undefined" ? performance.now() : Date.now());

/**
 * IPC timing (window.__ipcPerf in the browser / CDP harness). `log` (or localStorage "hodr-profiler.ipcLog" = "1")
 * prints every round trip of the commands in `logCommands` (all when empty) to the console.
 */
export const ipcPerf = {
  stats: new Map<string, IpcStat>(),
  log: false,
  logCommands: new Set<string>(),
  record(cmd: string, ms: number, bytes: number): void {
    let s = this.stats.get(cmd);
    if (!s) this.stats.set(cmd, (s = { n: 0, totalMs: 0, maxMs: 0, lastMs: 0, bytes: 0, lastBytes: 0, recent: [] }));
    s.n++;
    s.totalMs += ms;
    s.lastMs = ms;
    s.maxMs = Math.max(s.maxMs, ms);
    s.bytes += bytes;
    s.lastBytes = bytes;
    s.recent.push(ms);
    if (s.recent.length > 64) s.recent.shift();
    if (this.log && (this.logCommands.size === 0 || this.logCommands.has(cmd))) console.debug(`[ipc] ${cmd} ${ms.toFixed(1)} ms${bytes ? ` ${(bytes / 1024).toFixed(0)} KiB` : ""}`);
  },
  /** {cmd: {n, medianMs, p90Ms, maxMs, meanKiB}} of the recent round trips. */
  summary(): Record<string, { n: number; medianMs: number; p90Ms: number; maxMs: number; meanKiB: number }> {
    const out: Record<string, { n: number; medianMs: number; p90Ms: number; maxMs: number; meanKiB: number }> = {};
    for (const [cmd, s] of this.stats) {
      const r = [...s.recent].sort((a, b) => a - b);
      const q = (p: number) => (r.length ? r[Math.min(r.length - 1, Math.floor(p * (r.length - 1) + 0.5))] : 0);
      out[cmd] = { n: s.n, medianMs: +q(0.5).toFixed(2), p90Ms: +q(0.9).toFixed(2), maxMs: +s.maxMs.toFixed(2), meanKiB: s.n ? +(s.bytes / s.n / 1024).toFixed(1) : 0 };
    }
    return out;
  },
  reset(): void {
    this.stats.clear();
  },
};
try {
  if (typeof localStorage !== "undefined" && localStorage.getItem("hodr-profiler.ipcLog") === "1") ipcPerf.log = true;
} catch {
  /* storage unavailable */
}
(globalThis as { __ipcPerf?: typeof ipcPerf }).__ipcPerf = ipcPerf;

function payloadBytes(v: unknown): number {
  if (v instanceof ArrayBuffer) return v.byteLength;
  if (ArrayBuffer.isView(v)) return (v as ArrayBufferView).byteLength;
  if (Array.isArray(v) && v.length > 0 && typeof v[0] === "number") return v.length;
  return 0;
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const t0 = nowMs();
  try {
    let r: T;
    if (isTauri) r = await invoke<T>(cmd, args);
    else {
      const m = await loadMock();
      r = (await m.mockInvoke(cmd, args)) as T;
    }
    ipcPerf.record(cmd, nowMs() - t0, payloadBytes(r));
    return r;
  } catch (e) {
    throw new ApiError(cmd, messageOf(e));
  }
}

/** Accept every shape Tauri may hand back for bytes: ArrayBuffer (ipc::Response), typed array, or number[]. */
export function toArrayBuffer(v: unknown, command = "get_actions_packed"): ArrayBuffer {
  if (v instanceof ArrayBuffer) return v;
  if (ArrayBuffer.isView(v)) {
    const view = v as ArrayBufferView;
    return new Uint8Array(view.buffer, view.byteOffset, view.byteLength).slice().buffer;
  }
  if (Array.isArray(v)) return Uint8Array.from(v as number[]).buffer;
  throw new ApiError(command, `unexpected payload type from ${command}`);
}

const opt = (v: number | null | undefined): number | undefined => (v === null || v === undefined ? undefined : v);

export const api = {
  listTraces: () => call<TraceMeta[]>("list_traces"),
  getTraceDetail: (traceId: TraceId) => call<TraceDetail>("get_trace_detail", { traceId }),
  getActionsPacked: async (traceId: TraceId) => toArrayBuffer(await call<unknown>("get_actions_packed", { traceId })),
  /** Packed queue ranges (RANGE_RECORD_BYTES layout), id order. */
  getRangesPacked: async (traceId: TraceId) => toArrayBuffer(await call<unknown>("get_ranges_packed", { traceId }), "get_ranges_packed"),
  /** One page of API events in call order; `limit` ≤ 5000. */
  getApiEvents: (traceId: TraceId, offset: number, limit: number) =>
    call<ApiEventPage>("get_api_events", { traceId, offset: Math.max(0, Math.floor(offset)), limit: Math.max(1, Math.min(5000, Math.floor(limit))) }),
  /** Index of the API event linked to an action or a queue range; null when there is none. */
  findApiEvent: (traceId: TraceId, target: { actionId?: number | null; rangeId?: number | null }) =>
    call<number | null>("find_api_event", { traceId, actionId: opt(target.actionId), rangeId: opt(target.rangeId) }),
  getSeries: (traceId: TraceId, key: MetricKey, t0: number, t1: number, buckets: number) =>
    call<SeriesEnvelope>("get_series", { traceId, key, t0, t1, buckets: Math.max(1, Math.round(buckets)) }),
  getPassStats: (traceId: TraceId, scope: ScopeArg, keys: MetricKey[]) => call<PassStats[]>("get_pass_stats", { traceId, ...scopeArgs(scope), keys }),
  getPassFrames: (traceId: TraceId, passKey: number, key: MetricKey | null, scope: ScopeArg) =>
    call<PassFrameValue[]>("get_pass_frames", { traceId, passKey, key: key ?? undefined, ...scopeArgs(scope) }),
  importTrace: (path: string, options: ImportOptions) => call<JobId>("import_trace", { path, options }),
  collectTrace: (request: CollectRequest, options: ImportOptions) => call<JobId>("collect_trace", { request, options }),
  cancelJob: (jobId: JobId) => call<void>("cancel_job", { jobId }),
  deleteTrace: (traceId: TraceId) => call<void>("delete_trace", { traceId }),
  getSettings: () => call<Settings>("get_settings"),
  setSettings: (settings: Settings) => call<Settings>("set_settings", { settings }),

  // ---- feature 3: SM breakdown ----
  /** Queue the analyze job (kind "analyze"); `frames` omitted = the backend's budgeted default window. */
  analyzeTrace: (traceId: TraceId, frames?: number | null) => call<JobId>("analyze_trace", { traceId, frames: opt(frames) }),
  /** Queue the analysis of an explicit window: [t0Ns, t1Ns) and/or the inclusive frames [frameStart, frameEnd] (their
   *  intersection when both). A queued or running analyze job of the trace covering it is returned instead of a
   *  duplicate. */
  analyzeWindow: (traceId: TraceId, w: { t0Ns?: number | null; t1Ns?: number | null; frameStart?: number | null; frameEnd?: number | null }) =>
    call<JobId>("analyze_trace", { traceId, t0Ns: opt(w.t0Ns), t1Ns: opt(w.t1Ns), frameStart: opt(w.frameStart), frameEnd: opt(w.frameEnd) }),
  /** What analysing [t0Ns, t1Ns) would cost; `budgetMs` moves the end earlier so the estimate fits. */
  estimateAnalysis: (traceId: TraceId, t0Ns: number, t1Ns: number, budgetMs?: number | null) =>
    call<AnalysisEstimate>("estimate_analysis", { traceId, t0Ns, t1Ns, budgetMs: opt(budgetMs) }),
  /** Static timeline category definitions. */
  getCategories: () => call<CategoryDef[]>("get_categories"),
  /** Shader-profiler stall types of a trace (empty until its stalls were analysed). */
  getStallTypes: (traceId: TraceId) => call<StallType[]>("get_stall_types", { traceId }),
  getStallScale: (traceId: TraceId) => call<StallScale>("get_stall_scale", { traceId }),
  getRangeStallCycles: (traceId: TraceId, t0Ns: number, t1Ns: number) => call<RangeCycles>("get_range_stall_cycles", { traceId, t0Ns, t1Ns }),
  /** Memory analysis of a pass over a frame range, or of a time range (docs/MEMORY_ANALYSIS.md). */
  getMemoryAnalysis: (traceId: TraceId, scope: { passKey: number; frameRange: ScopeArg } | { t0Ns: number; t1Ns: number }) =>
    call<MemoryAnalysis>(
      "get_memory_analysis",
      "passKey" in scope ? { traceId, passKey: scope.passKey, ...scopeArgs(scope.frameRange) } : { traceId, t0Ns: scope.t0Ns, t1Ns: scope.t1Ns },
    ),
  /** Atomics of a pass over a frame range, or of a time range (docs/GPU_IDLE_AND_ATOMICS.md). */
  getAtomicsAnalysis: (traceId: TraceId, scope: { passKey: number; frameRange: ScopeArg } | { t0Ns: number; t1Ns: number }) =>
    call<AtomicsAnalysis>(
      "get_atomics_analysis",
      "passKey" in scope ? { traceId, passKey: scope.passKey, ...scopeArgs(scope.frameRange) } : { traceId, t0Ns: scope.t0Ns, t1Ns: scope.t1Ns },
    ),
  /** Whole-trace GPU idle gaps, activity outside the app's actions and preemption evidence (cached per trace). */
  getGpuActivity: (traceId: TraceId) => call<GpuActivityCols>("get_gpu_activity", { traceId }),
  /** `slice`: a part of each instance as fractions of its duration ([0.25, 0.5]); null = whole instances. */
  getPassBreakdown: (traceId: TraceId, passKey: number, scope: ScopeArg, slice: [number, number] | null = null) =>
    call<PassBreakdown>("get_pass_breakdown", { traceId, passKey, ...scopeArgs(scope), ...(slice ? { sliceStart: slice[0], sliceEnd: slice[1] } : {}) }),
  getActionStalls: (traceId: TraceId, actionId: number) => call<ActionStalls>("get_action_stalls", { traceId, actionId }),
  /** "Shaders in flight": shaders with occupancy data (the category's series, shader index order). */
  getOccupancyShaders: (traceId: TraceId) => call<OccupancyShader[]>("get_occupancy_shaders", { traceId }),
  /** One shader over a frame range: stalls (≈ cycles), occupancy, hot lines. */
  getShaderBreakdown: (traceId: TraceId, shaderIndex: number, scope: ScopeArg) =>
    call<ShaderBreakdown>("get_shader_breakdown", { traceId, shaderIndex, ...scopeArgs(scope) }),
  /** Every line with data of one shader over the analysis window (null when its lines were not read). */
  getShaderLines: (traceId: TraceId, shaderIndex: number, sort: ShaderLineSort, offset = 0, limit = 2000) =>
    call<ShaderLines | null>("get_shader_lines", { traceId, shaderIndex, sort, offset, limit }),
  /** Open an existing absolute source file at a line in VS Code (vscode://file URL through the OS). */
  openSourceLocation: (path: string, line: number | null) => call<null>("open_source_location", { path, line: opt(line) }),
  /** Packed stall bars (STALL_BARS_HEADER_BYTES header, stallBarRecordBytes records). */
  getActionStallBars: async (traceId: TraceId) => toArrayBuffer(await call<unknown>("get_action_stall_bars", { traceId }), "get_action_stall_bars"),
  /** One u8 per action: top stall type index, NO_STALL = none. */
  getStallColors: async (traceId: TraceId) => toArrayBuffer(await call<unknown>("get_stall_colors", { traceId }), "get_stall_colors"),
  /** Packed multi-lane envelope of one category (CATEGORY_ENVELOPE_HEADER_BYTES header). `buckets` is clamped to 1..20000. */
  getCategoryLanes: async (traceId: TraceId, category: string, t0: number, t1: number, buckets: number, source: EnvelopeSource) =>
    toArrayBuffer(
      await call<unknown>("get_category_lanes", { traceId, category, t0, t1, buckets: Math.max(1, Math.min(20000, Math.round(buckets))), source }),
      "get_category_lanes",
    ),

  // ---- all GPU metrics (roadmap item 4) ----
  /** Start (or join) the load of every metric of a trace (job kind "metrics"). */
  loadAllMetrics: (traceId: TraceId) => call<JobId>("load_all_metrics", { traceId }),
  getMetricCatalog: (traceId: TraceId) => call<CatalogMetric[]>("get_metric_catalog", { traceId }),
  getMetricViews: (traceId: TraceId) => call<MetricView[]>("get_metric_views", { traceId }),
  /** Packed lanes: the category envelope + the time spans where every lane is stored (decodeMetricLanes). */
  getMetricLanes: async (traceId: TraceId, lanes: LaneSpec[], t0: number, t1: number, buckets: number) =>
    toArrayBuffer(await call<unknown>("get_metric_lanes", { traceId, lanes, t0, t1, buckets: Math.max(1, Math.min(20000, Math.round(buckets))) }), "get_metric_lanes"),
  getMetricPassStats: (traceId: TraceId, scope: ScopeArg, lanes: LaneSpec[], sums: boolean[]) =>
    call<MetricPassStats[]>("get_metric_pass_stats", { traceId, ...scopeArgs(scope), lanes, sums }),
  /** One pass's value of a view lane per frame (`sum`: the lane adds up over an instance). */
  getMetricPassFrames: (traceId: TraceId, passKey: number, lane: LaneSpec, sum: boolean, scope: ScopeArg) =>
    call<PassFrameValue[]>("get_metric_pass_frames", { traceId, passKey, lane, sum, ...scopeArgs(scope) }),
  /** A view shows [t0, t1) of these metrics and it is not stored: fetch it first. */
  requestMetricWindow: (traceId: TraceId, metrics: number[], t0: number, t1: number) => call<JobId>("request_metric_window", { traceId, metrics, t0, t1 }),
  /** Bucket aggregates of a view's lanes (display order, visible first) over [t0, t1), `buckets` wide. */
  requestMetricBuckets: (traceId: TraceId, lanes: LaneSpec[], t0: number, t1: number, buckets: number) =>
    call<JobId>("request_metric_buckets", { traceId, lanes, t0, t1, buckets: Math.max(1, Math.min(20000, Math.round(buckets))) }),
  /** Nsight's exact values of what is shown and not stored (docs/ALL_METRICS.md "Nsight-exact values"); the newest
   *  request replaces the queued work of the previous one. 0 = nothing to fetch. */
  requestExactValues: (traceId: TraceId, request: ExactRequest) => call<JobId>("request_exact_values", { traceId, request }),
  /** The whole sample series of these metrics (pinned in the browser). */
  loadMetricSamples: (traceId: TraceId, metrics: number[]) => call<JobId>("load_metric_samples", { traceId, metrics }),
  setMetricFocus: (traceId: TraceId, metrics: number[]) => call<void>("set_metric_focus", { traceId, metrics }),
  getMetricLoadStatus: (traceId: TraceId) => call<MetricLoadStatus>("get_metric_load_status", { traceId }),
  /** Push the UI selection to the agent's MCP server (its get_selection tool); null clears it. */
  setMcpSelection: (selection: McpSelection | null) => call<void>("set_mcp_selection", { selection }),

  // ---- agent (docs/AGENT.md "Agent runner") ----
  /** CLI found / version / login state (runs the CLI, ~1–2 s: not per frame). */
  agentStatus: () => call<AgentStatus>("agent_status"),
  /** Opens `claude auth login` in its own console window; poll agentStatus until loggedIn. */
  agentLogin: () => call<void>("agent_login"),
  /** Starts a run; returns its id at once, progress arrives as "agent-event". */
  agentRun: (request: AgentRunRequest) => call<string>("agent_run", { request }),
  agentCancel: (runId: string) => call<void>("agent_cancel", { runId }),
  /** Insights of a trace, oldest first. */
  listInsights: (traceId: TraceId) => call<Insight[]>("list_insights", { traceId }),
  deleteInsight: (id: number) => call<void>("delete_insight", { id }),
  /** Stored agent runs of a trace, newest first. */
  listAgentRuns: (traceId: TraceId) => call<AgentRunRecord[]>("list_agent_runs", { traceId }),
  /** A past run's events, re-parsed from its transcript (same shape as "agent-event"). */
  getAgentRunEvents: (runId: string) => call<AgentEvent[]>("get_agent_run_events", { runId }),
  /** The trace's screenshots; the first call for an older import reads them from its .ngfx-gputrace (seconds). */
  ensureTraceScreenshots: (traceId: TraceId) => call<import("./types.ts").TraceScreenshots>("ensure_trace_screenshots", { traceId }),
  /** PNG bytes of a stored screenshot (`thumb`: the ≈ 320 px copy). */
  getTraceScreenshot: async (traceId: TraceId, index: number, thumb: boolean) =>
    toArrayBuffer(await call<unknown>("get_trace_screenshot", { traceId, index, thumb }), "get_trace_screenshot"),
  /** Explorer with the trace file selected (its nearest existing folder when the file is gone). */
  showTraceInFolder: (traceId: TraceId) => call<import("./types.ts").RevealResult>("show_trace_in_folder", { traceId }),
};

export type Unsubscribe = () => void;

/** Subscribe to an event; returns a synchronous unsubscribe that also works before `listen` resolves. */
export type EventName = "job-progress" | "job-done" | "agent-event" | "insights-changed";

function subscribe<T>(event: EventName, cb: (payload: T) => void): Unsubscribe {
  let off: (() => void) | null = null;
  let closed = false;
  const attach = isTauri
    ? listen<T>(event, (e) => cb(e.payload))
    : loadMock().then((m) => m.mockListen(event, (p) => cb(p as T)));
  attach.then(
    (fn) => {
      if (closed) fn();
      else off = fn;
    },
    () => {
      /* event channel unavailable: nothing to unsubscribe */
    },
  );
  return () => {
    closed = true;
    off?.();
    off = null;
  };
}

export const events = {
  onJobProgress: (cb: (p: JobProgress) => void): Unsubscribe => subscribe<JobProgress>("job-progress", cb),
  onJobDone: (cb: (d: JobDone) => void): Unsubscribe => subscribe<JobDone>("job-done", cb),
  onAgentEvent: (cb: (e: AgentEvent) => void): Unsubscribe => subscribe<AgentEvent>("agent-event", cb),
  onInsightsChanged: (cb: (e: InsightsChanged) => void): Unsubscribe => subscribe<InsightsChanged>("insights-changed", cb),
};
