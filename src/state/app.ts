// App state shape and the single store instance. Mutations live in ./actions.ts; React reads slices with
// useApp(selector) from ./hooks.ts.

import type {
  ActionStalls,
  AnalysisState,
  OccupancyShader,
  PassBreakdown,
  PassFrameValue,
  PassStats,
  SeriesEnvelope,
  TraceDetail,
  TraceId,
  StallType,
  StallScale,
  RangeCycles,
  MemoryAnalysis,
  AtomicsAnalysis,
  ShaderBreakdown,
  TraceMeta,
  CatalogMetric,
  MetricLoadStatus,
  MetricPassStats,
  MetricView,
  ViewLane,
  RangeScope,
} from "../api/types.ts";
import type { TimeSelection } from "./selRange.ts";
import type { MetricColumn } from "./metricViews.ts";
import type { ActivityScene } from "../timeline/activity.ts";
import { NO_ANALYSIS } from "../api/types.ts";
import type { ActionStallBars, CategoryDef, CategoryMode, RowVisibility, TimelineData, TimelineSelection, ViewRange } from "../timeline/types.ts";
import { loadCategoryPrefs, type SourceChoice } from "./categories.ts";
import { createStore } from "./store.ts";
import type { RangeIndex } from "./rangeIndex.ts";
import type { TraceIndex } from "./traceIndex.ts";

export type LoadStatus = "idle" | "loading" | "ready" | "error";

/** Everything loaded for the open trace. Immutable once set; identity changes only when the trace changes. */
export interface OpenTrace {
  id: TraceId;
  detail: TraceDetail;
  /** Packed actions as returned by get_actions_packed. */
  actions: ArrayBuffer;
  /** Built once per trace for the timeline. */
  timeline: TimelineData;
  index: TraceIndex;
  /** Decoded queue ranges (submits, command buffers, pipelines, barriers). */
  ranges: RangeIndex;
}

/** API event shown as selected in the API calls list, plus the rangeless calls before it (binds, push
 *  constants) back to the previous ranged call: events `from..index-1` are highlighted with it. */
export interface ApiFocus {
  index: number;
  from: number;
}

export type BottomTab = "stats" | "api" | "breakdown";
export const BOTTOM_TABS: readonly BottomTab[] = ["stats", "api", "breakdown"];

export type JobKind = "import" | "collect" | "analyze" | "metrics";
export type JobStatus = "starting" | "queued" | "running" | "cancelling" | "done" | "error" | "cancelled";

export interface JobView {
  /** Backend job id; negative while the start command is in flight. */
  id: number;
  kind: JobKind;
  label: string;
  phase: string;
  done: number;
  total: number;
  message: string;
  status: JobStatus;
  error: string | null;
  traceId: TraceId | null;
  /** Analyze jobs with an explicit window: [windowStartNs, windowEndNs) (job-progress), else absent. */
  window?: [number, number] | null;
}

export interface PassFramesQuery {
  traceId: TraceId;
  passKey: number;
  /** detailMetricKey() of the charted metric (null: duration only). */
  metricId: string | null;
  range: RangeScope | null;
}

export type DialogKind = "import" | "collect";

/** What a pass breakdown was fetched for. */
export interface BreakdownQuery {
  traceId: TraceId;
  passKey: number;
  range: RangeScope | null;
  /** The slice of each instance (fractions of its duration) the selection picked; null = whole instances. */
  slice?: [number, number] | null;
}

export interface AppState {
  traces: TraceMeta[];
  tracesStatus: LoadStatus;
  tracesError: string | null;

  /** Trace shown (or loading). */
  traceId: TraceId | null;
  trace: OpenTrace | null;
  traceStatus: LoadStatus;
  traceError: string | null;

  selection: TimelineSelection;
  /** The selected time range (ns): precise (timeline drag, double-clicked marker…) or whole frames; null = none
   *  (everything). Set with setTimeRange / setFrameRange (state/actions.ts), which keep frameRange in step. */
  timeRange: TimeSelection | null;
  /** Inclusive frames containing timeRange (derived; null = all frames, or no frame overlaps a precise range). Only
   *  frame-only consumers use it; pass-scoped queries use scopeOf(state) (state/selRange.ts). */
  frameRange: [number, number] | null;
  visibleRange: ViewRange | null;
  hoverActionId: number | null;

  /** metricKeyId()s shown as timeline lanes, in display order. */
  laneIds: string[];
  /** metricKeyId()s shown as pass-table columns. */
  tableIds: string[];
  /** Imported metric charted by the Selected range statistics panel (the default; persisted by name). */
  detailMetricId: string | null;
  /** View lane charted instead, chosen by clicking a metric lane in the timeline (null: detailMetricId). */
  detailLane: ViewLane | null;

  /** Latest envelope per lane metric id, for the visible range. */
  envelopes: Readonly<Record<string, SeriesEnvelope>>;
  envelopeError: string | null;

  /** Last stats that landed (kept while a newer request is in flight). */
  passStats: PassStats[] | null;
  /** Scope `passStats` was computed for. */
  passStatsRange: RangeScope | null;
  passStatsStatus: LoadStatus;
  passStatsError: string | null;

  passFrames: PassFrameValue[] | null;
  passFramesFor: PassFramesQuery | null;
  passFramesStatus: LoadStatus;
  passFramesError: string | null;

  jobs: JobView[];
  dialog: DialogKind | null;

  /** Timeline per-queue sub-rows (persisted). */
  rows: RowVisibility;
  /** Queue range highlighted in the timeline (from the API list or a range click), or null. */
  highlightRangeId: number | null;
  /** Selected API event (+ its preceding rangeless calls), or null. */
  apiFocus: ApiFocus | null;
  /** Bottom-left tab (persisted). */
  bottomTab: BottomTab;

  // ---- SM breakdown (feature 3)
  /** Analysis state of the open trace (refreshed while an analyze job runs). */
  analysis: AnalysisState;
  /** Analysed time windows for the timeline ([] = nothing analysed); identity changes with the window only. */
  analysedWindows: ViewRange[];
  /** Shader-profiler stall types of the open trace ([] until its stalls are analysed). */
  stallTypes: StallType[];
  /** Timeline category definitions for the open trace (null until get_categories answered). */
  categoryDefs: CategoryDef[] | null;
  /** Mode per category id (persisted). */
  categoryModes: Record<string, CategoryMode>;
  /** Data source choice per category id (persisted; missing = auto). */
  categorySources: Record<string, SourceChoice>;
  /** Stall-sample bars of the open trace (same object until the trace or its analysis changes). */
  actionStallBars: ActionStallBars | null;
  /** Breakdown of the selected pass over the frame range (kept while a newer request is in flight). */
  breakdown: PassBreakdown | null;
  breakdownFor: BreakdownQuery | null;
  breakdownStatus: LoadStatus;
  breakdownError: string | null;
  /** Shader-profiler stalls of the selected action. */
  actionStalls: ActionStalls | null;
  actionStallsStatus: LoadStatus;
  /** How the open trace's PM stall warps become cycles (null until loaded / older backend). */
  stallScale: StallScale | null;
  /** SM cycles of the selected time range (get_range_stall_cycles), for the Breakdown tab's "Selection" block. */
  rangeCycles: RangeCycles | null;
  /** Time span rangeCycles was fetched for. */
  rangeCyclesFor: [number, number] | null;
  rangeCyclesStatus: LoadStatus;
  rangeCyclesError: string | null;
  /** Memory analysis of the selected pass over the frame range (get_memory_analysis; kept while a newer one loads). */
  memPass: MemoryAnalysis | null;
  memPassStatus: LoadStatus;
  memPassError: string | null;
  /** Memory analysis of the frame range's time span, for the "Selection" block. */
  memRange: MemoryAnalysis | null;
  memRangeStatus: LoadStatus;
  memRangeError: string | null;
  /** Atomics analysis of the selected pass over the frame range (get_atomics_analysis; kept while a newer one loads). */
  atomPass: AtomicsAnalysis | null;
  atomPassStatus: LoadStatus;
  atomPassError: string | null;
  /** Atomics analysis of the frame range's time span, for the "Selection" block. */
  atomRange: AtomicsAnalysis | null;
  atomRangeStatus: LoadStatus;
  atomRangeError: string | null;
  /** GPU idle gaps + activity outside the app's actions (get_gpu_activity → buildActivityScene); null = not loaded. */
  gpuActivity: ActivityScene | null;
  /** Last analyze_trace start error. */
  analyzeError: string | null;
  /** Shaders with per-shader occupancy data ("Shaders in flight" series, shader index order; [] = none / not loaded). */
  occupancyShaders: OccupancyShader[];
  /** Shader selected in "Shaders in flight" (shader index), or null. */
  selectedShader: number | null;
  /** That shader over the frame range (get_shader_breakdown; kept while a newer request is in flight). */
  shaderBreakdown: ShaderBreakdown | null;
  shaderBreakdownStatus: LoadStatus;
  shaderBreakdownError: string | null;

  // ---- all GPU metrics (roadmap item 4)
  /** Layout views of the open trace (get_metric_views; null until loaded, [] on an older backend). */
  metricViews: MetricView[] | null;
  /** The trace's catalog with load state (the "All metrics" browser). */
  metricCatalog: CatalogMetric[] | null;
  /** Selected view id (persisted). */
  metricViewId: string;
  /** Metrics pinned from the browser as timeline rows and pass-table columns (persisted by name). */
  pinnedLanes: ViewLane[];
  /** Timeline categories of the selected view + the pinned metrics (drawn after categoryDefs). */
  metricCategoryDefs: CategoryDef[];
  /** Load state of the open trace's metrics. */
  metricLoad: MetricLoadStatus | null;
  /** Pass-table columns of the view and the pinned metrics. */
  metricColumns: MetricColumn[];
  /** get_metric_pass_stats of those columns over the frame range (kept while a newer request is in flight). */
  metricPassStats: { columns: string[]; range: RangeScope | null; rows: MetricPassStats[] } | null;
}

export const NO_SELECTION: TimelineSelection = Object.freeze({ actionId: null, passKey: null }) as TimelineSelection;
export const NO_ENVELOPES: Readonly<Record<string, SeriesEnvelope>> = Object.freeze({});

export const DEFAULT_ROWS: RowVisibility = Object.freeze({ submits: true, commandBuffers: false, pipelines: true, barriers: false }) as RowVisibility;

const UI_KEY = "hodr-profiler.ui.v1";
interface UiPrefs {
  rows?: Partial<RowVisibility>;
  bottomTab?: BottomTab;
}

export function loadUiPrefs(): { rows: RowVisibility; bottomTab: BottomTab } {
  let p: UiPrefs = {};
  try {
    if (typeof localStorage !== "undefined") p = JSON.parse(localStorage.getItem(UI_KEY) ?? "{}") as UiPrefs;
  } catch {
    p = {};
  }
  const r = p.rows ?? {};
  const b = (k: keyof RowVisibility) => (typeof r[k] === "boolean" ? (r[k] as boolean) : DEFAULT_ROWS[k]);
  return {
    rows: { submits: b("submits"), commandBuffers: b("commandBuffers"), pipelines: b("pipelines"), barriers: b("barriers") },
    bottomTab: p.bottomTab === "api" || p.bottomTab === "breakdown" ? p.bottomTab : "stats",
  };
}

export function saveUiPrefs(rows: RowVisibility, bottomTab: BottomTab): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.setItem(UI_KEY, JSON.stringify({ rows, bottomTab } satisfies UiPrefs));
  } catch {
    /* storage unavailable */
  }
}

export function initialState(): AppState {
  const ui = loadUiPrefs();
  const cat = loadCategoryPrefs();
  return {
    traces: [],
    tracesStatus: "idle",
    tracesError: null,
    traceId: null,
    trace: null,
    traceStatus: "idle",
    traceError: null,
    selection: NO_SELECTION,
    timeRange: null,
    frameRange: null,
    visibleRange: null,
    hoverActionId: null,
    laneIds: [],
    tableIds: [],
    detailMetricId: null,
    detailLane: null,
    envelopes: NO_ENVELOPES,
    envelopeError: null,
    passStats: null,
    passStatsRange: null,
    passStatsStatus: "idle",
    passStatsError: null,
    passFrames: null,
    passFramesFor: null,
    passFramesStatus: "idle",
    passFramesError: null,
    jobs: [],
    dialog: null,
    rows: ui.rows,
    highlightRangeId: null,
    apiFocus: null,
    bottomTab: ui.bottomTab,
    analysis: NO_ANALYSIS,
    analysedWindows: [],
    stallTypes: [],
    categoryDefs: null,
    categoryModes: cat.modes,
    categorySources: cat.sources,
    actionStallBars: null,
    breakdown: null,
    breakdownFor: null,
    breakdownStatus: "idle",
    breakdownError: null,
    actionStalls: null,
    actionStallsStatus: "idle",
    stallScale: null,
    rangeCycles: null,
    rangeCyclesFor: null,
    rangeCyclesStatus: "idle",
    rangeCyclesError: null,
    memPass: null,
    memPassStatus: "idle",
    memPassError: null,
    memRange: null,
    memRangeStatus: "idle",
    memRangeError: null,
    atomPass: null,
    atomPassStatus: "idle",
    atomPassError: null,
    atomRange: null,
    atomRangeStatus: "idle",
    atomRangeError: null,
    gpuActivity: null,
    analyzeError: null,
    occupancyShaders: [],
    selectedShader: null,
    shaderBreakdown: null,
    shaderBreakdownStatus: "idle",
    shaderBreakdownError: null,
    metricViews: null,
    metricCatalog: null,
    metricViewId: "overview",
    pinnedLanes: [],
    metricCategoryDefs: [],
    metricLoad: null,
    metricColumns: [],
    metricPassStats: null,
  };
}

export const app = createStore<AppState>(initialState());
