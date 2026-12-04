// SM breakdown data flow (feature 3): category definitions, timeline category envelopes, stall-sample bars,
// analysis state, the selected pass's breakdown and the selected action's stalls.
//
// - Envelopes are fetched per visible category on the timeline's (throttled) view changes, ≈ 2 buckets per device
//   px over the view padded by 25 % (quantised bucket width, aligned range), cached per (category, source, bucket
//   width, range) and pushed straight into the timeline renderer (`setCategoryData`), so view changes never
//   re-render React. The same envelope object is pushed again on a cache hit (the renderer skips it).
// - Stall bars are fetched once per trace and again when its analysis changes; the object identity changes only
//   when the bytes do.
// - While an analyze job runs, each phase change (throttled) refreshes the analysis state and everything derived
//   from it; job-done does it once more.
// - The stall scale (SM count, clock: PM stall warps → cycles) is fetched with the stall types; the "stalls"
//   category's unit and full scale follow it. A frame range fetches get_range_stall_cycles for its time span.
// - "Shaders in flight": the shader list (get_occupancy_shaders) is loaded with the stall types and defines the
//   category's series; its envelopes carry only the resident shaders (decodeShaderEnvelope expands them). A shader
//   selected there fetches get_shader_breakdown over the frame range (Breakdown tab).

import { api } from "../api/client.ts";
import type { AnalysisState, CategoryDef as BackendCategoryDef, ExactGroup, JobProgress, OccupancyShader, StallScale, StallType, TraceId } from "../api/types.ts";
import { setExactExtra } from "./exactActions.ts";
import { passSliceOf, scopeKey, scopeOf, selectionSpan } from "./selRange.ts";
import { SHADERS_CATEGORY } from "../api/types.ts";
import type { CategoryDef as TimelineCategoryDef, CategoryEnvelope, CategoryMode, ViewRange } from "../timeline/types.ts";
import { app, saveUiPrefs } from "./app.ts";
import { buildActivityScene } from "../timeline/activity.ts";
import type { OpenTrace } from "./app.ts";
import {
  analysedWindowsOf,
  analysisOf,
  BUCKETS_PER_DEVICE_PX,
  type BucketPlan,
  chooseSource,
  countVisibleActions,
  decodeCategoryEnvelope,
  decodeShaderEnvelope,
  decodeStallBars,
  isSorted,
  planBuckets,
  planCovers,
  sameAnalysis,
  sameOccupancyShaders,
  saveCategoryPrefs,
  type SourceChoice,
  toTimelineCategories,
} from "./categories.ts";

export const CATEGORY_DEBOUNCE_MS = 40;
export const BREAKDOWN_DEBOUNCE_MS = 40;
/** Minimum spacing of analysis refreshes while a job runs. */
export const ANALYSIS_REFRESH_MS = 400;
const CACHE_PER_KEY = 6;

const errText = (e: unknown): string => (e instanceof Error ? e.message : String(e));

/** Counters for profiling (also on globalThis.__breakdownStats for the CDP harness). */
export const breakdownStats = {
  laneRequests: 0,
  laneCacheHits: 0,
  laneBytes: 0,
  /** Round-trip of the last get_category_lanes (ms) and the worst one. */
  laneLastMs: 0,
  laneMaxMs: 0,
  barsRequests: 0,
  breakdownRequests: 0,
  breakdownLastMs: 0,
  shaderBreakdownRequests: 0,
  shaderBreakdownLastMs: 0,
  rangeRequests: 0,
  rangeLastMs: 0,
  memoryRequests: 0,
  memoryLastMs: 0,
  atomicsRequests: 0,
  atomicsLastMs: 0,
  activityRequests: 0,
  activityLastMs: 0,
  /** Last get_gpu_activity error (the row is just absent then). */
  activityError: "",
  analysisRefreshes: 0,
};
(globalThis as { __breakdownStats?: typeof breakdownStats }).__breakdownStats = breakdownStats;

// ---------------------------------------------------------------------------------------------------------
// Sink: the timeline renderer (registered by the timeline host)

export interface CategorySink {
  setCategoryData(id: string, env: CategoryEnvelope | null): void;
}
let sink: CategorySink | null = null;
/** Envelope currently shown per category id. */
const shown = new Map<string, CategoryEnvelope | null>();

export function registerCategorySink(s: CategorySink | null): void {
  sink = s;
  if (s) for (const [id, env] of shown) s.setCategoryData(id, env);
}

function push(id: string, env: CategoryEnvelope | null): void {
  if (shown.get(id) === env) return;
  shown.set(id, env);
  sink?.setCategoryData(id, env);
}

/** Push an envelope of a category defined elsewhere (the metric views) to the timeline. */
export const pushCategoryEnvelope = push;

/** Other category sources refreshed with the breakdown categories (view changes, plot width, modes). */
const laneRefreshers: (() => void)[] = [];
export function onCategoryLanesRefresh(f: () => void): void {
  laneRefreshers.push(f);
}

/** Device pixels of the timeline plot. */
export const timelinePlotDevicePx = (): number => plotDevicePx;

/** Device pixels of the timeline plot (set by the timeline pane). */
let plotDevicePx = 1600;
export function setTimelinePlotWidth(devicePx: number): void {
  if (devicePx > 0 && Math.abs(devicePx - plotDevicePx) > 1) {
    plotDevicePx = devicePx;
    scheduleCategoryLanes();
  }
}

// ---------------------------------------------------------------------------------------------------------
// Static definitions

let backendCats: BackendCategoryDef[] | null = null;
let catsPromise: Promise<BackendCategoryDef[] | null> | null = null;

function loadBackendCategories(): Promise<BackendCategoryDef[] | null> {
  catsPromise ??= api.getCategories().then(
    (c) => (backendCats = c),
    () => {
      catsPromise = null; // older backend: no categories; retried on the next trace
      return null;
    },
  );
  return catsPromise;
}

/** get_categories result (null until loaded / on an older backend). */
export function backendCategories(): BackendCategoryDef[] | null {
  return backendCats;
}

function sameStallTypes(a: readonly StallType[], b: readonly StallType[]): boolean {
  return a.length === b.length && a.every((x, i) => x.index === b[i].index && x.shortName === b[i].shortName && x.name === b[i].name && x.color.every((c, k) => c === b[i].color[k]));
}

function sameScale(a: StallScale | null, b: StallScale | null): boolean {
  return a === b || (!!a && !!b && a.smCount === b.smCount && a.clockMhz === b.clockMhz && a.cycleUnit === b.cycleUnit && a.rateFactor === b.rateFactor);
}

/** Set stall types and scale; rebuild the timeline definitions when they (or the backend categories) change. */
function applyStallTypes(types: StallType[], scale: StallScale | null, force = false): void {
  const s = app.get();
  if (!force && s.categoryDefs && sameStallTypes(s.stallTypes, types) && sameScale(s.stallScale, scale)) return;
  const categoryDefs = backendCats ? toTimelineCategories(backendCats, types, scale, s.occupancyShaders) : null;
  app.set({ stallTypes: types, stallScale: scale, categoryDefs });
}

/** get_occupancy_shaders ([] on an older backend / without occupancy data). */
const loadOccupancyShaders = (id: TraceId): Promise<OccupancyShader[]> => api.getOccupancyShaders(id).catch(() => [] as OccupancyShader[]);

/** Set the "Shaders in flight" shader list; a change rebuilds the definitions and drops cached envelopes (lane →
 *  series mapping) and a selection of a shader no longer listed. */
function applyOccupancyShaders(list: OccupancyShader[]): void {
  const s = app.get();
  if (sameOccupancyShaders(s.occupancyShaders, list)) return;
  const categoryDefs = backendCats ? toTimelineCategories(backendCats, s.stallTypes, s.stallScale, list) : s.categoryDefs;
  const keep = s.selectedShader !== null && list.some((x) => x.shaderIndex === s.selectedShader);
  resetCaches();
  app.set({ occupancyShaders: list, categoryDefs, ...(keep ? {} : { selectedShader: null }) });
}

/** get_stall_scale (null on an older backend). */
const loadScale = (id: TraceId): Promise<StallScale | null> => api.getStallScale(id).catch(() => null);

// ---------------------------------------------------------------------------------------------------------
// Trace lifecycle

let gen = 0;
let traceRef: OpenTrace | null = null;
let sortedStarts = false;
const cache = new Map<string, { t0: number; t1: number; bucketNs: number; env: CategoryEnvelope }[]>();
const inflight = new Map<string, Promise<{ t0: number; t1: number; bucketNs: number; env: CategoryEnvelope } | null>>();
const latest = new Map<string, number>();
let seq = 0;

function resetCaches(): void {
  cache.clear();
  inflight.clear();
  latest.clear();
}

/** A trace starts loading: drop everything of the previous one. */
export function breakdownTraceClosing(): void {
  gen++;
  activityGen++;
  lastActivityKey = "";
  traceRef = null;
  resetCaches();
  clearTimeout(laneTimer);
  clearTimeout(bdTimer);
  for (const id of [...shown.keys()]) push(id, null);
  app.set({
    analysis: analysisOf(null),
    analysedWindows: [],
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
  });
}

/** The trace is ready: analysis state, categories, stall types, bars, envelopes. */
export async function breakdownTraceOpened(t: OpenTrace): Promise<void> {
  const g = gen;
  traceRef = t;
  sortedStarts = isSorted(t.index.start);
  setAnalysis(analysisOf(t.detail.meta));
  const [, types, scale, shaders] = await Promise.all([
    loadBackendCategories(),
    api.getStallTypes(t.id).catch(() => [] as StallType[]),
    loadScale(t.id),
    loadOccupancyShaders(t.id),
  ]);
  if (g !== gen) return;
  app.set({ occupancyShaders: shaders });
  applyStallTypes(types, scale, true);
  refreshCategoryLanes();
  void loadStallBars(t, g);
  requestBreakdown();
}

function setAnalysis(a: ReturnType<typeof analysisOf>): void {
  const s = app.get();
  if (sameAnalysis(s.analysis, a)) return;
  const w = analysedWindowsOf(a);
  const cur = s.analysedWindows;
  const same = w.length === cur.length && w.every((x, i) => x.startNs === cur[i].startNs && x.endNs === cur[i].endNs);
  app.set({ analysis: a, analysedWindows: same ? cur : w });
}

function sameBytes(a: Uint8Array, b: Uint8Array): boolean {
  if (a.byteLength !== b.byteLength) return false;
  for (let i = 0; i < a.byteLength; i++) if (a[i] !== b[i]) return false;
  return true;
}

async function loadStallBars(t: OpenTrace, g: number): Promise<void> {
  if (app.get().analysis.state === "none") {
    if (app.get().actionStallBars !== null) app.set({ actionStallBars: null });
    return;
  }
  breakdownStats.barsRequests++;
  try {
    const buf = await api.getActionStallBars(t.id);
    if (g !== gen || traceRef !== t) return;
    const bars = decodeStallBars(buf, app.get().stallTypes);
    const cur = app.get().actionStallBars;
    if (bars && cur && bars.typeCount === cur.typeCount && sameBytes(bars.records, cur.records) && bars.typeColors.join() === cur.typeColors.join()) return;
    app.set({ actionStallBars: bars });
  } catch {
    /* no bars (older backend / not analysed): the category stays empty */
  }
}

// ---------------------------------------------------------------------------------------------------------
// Analysis progress

let lastRefreshAt = 0;
let refreshTimer: ReturnType<typeof setTimeout> | undefined;
let refreshing = false;
let refreshAgain = false;
const jobPhase = new Map<number, string>();

/** Refresh analysis state + derived data now (coalesced: one in flight, one queued). */
export async function refreshAnalysis(): Promise<void> {
  if (refreshing) {
    refreshAgain = true;
    return;
  }
  const t = traceRef;
  if (!t) return;
  const g = gen;
  refreshing = true;
  lastRefreshAt = Date.now();
  breakdownStats.analysisRefreshes++;
  try {
    const traces = await api.listTraces();
    if (g !== gen) return;
    app.set({ traces });
    const meta = traces.find((x) => x.id === t.id);
    if (meta) setAnalysis(analysisOf(meta));
    const [types, scale, shaders] = await Promise.all([api.getStallTypes(t.id).catch(() => app.get().stallTypes), loadScale(t.id), loadOccupancyShaders(t.id)]);
    if (g !== gen) return;
    applyStallTypes(types, scale ?? app.get().stallScale);
    applyOccupancyShaders(shaders);
    // the window's data grew: everything cached is stale
    resetCaches();
    refreshCategoryLanes();
    void loadStallBars(t, g);
    requestBreakdown(true);
  } catch {
    /* transient: the next phase change or job-done retries */
  } finally {
    refreshing = false;
    if (refreshAgain) {
      refreshAgain = false;
      void refreshAnalysis();
    }
  }
}

function scheduleRefresh(): void {
  if (refreshTimer !== undefined) return;
  const wait = Math.max(0, ANALYSIS_REFRESH_MS - (Date.now() - lastRefreshAt));
  refreshTimer = setTimeout(() => {
    refreshTimer = undefined;
    void refreshAnalysis();
  }, wait);
}

/** job-progress of an "analyze" job: refresh on every phase change (throttled). */
export function onAnalyzeProgress(p: JobProgress): void {
  if (p.kind !== "analyze") return;
  const prev = jobPhase.get(p.jobId);
  if (prev === p.phase) return;
  jobPhase.set(p.jobId, p.phase);
  if (prev !== undefined && p.phase !== "queued") scheduleRefresh();
}

/** job-done of an "analyze" job. */
export function onAnalyzeDone(jobId: number, traceId: TraceId | null): void {
  jobPhase.delete(jobId);
  if (traceId === null || traceRef?.id === traceId) {
    clearTimeout(refreshTimer);
    refreshTimer = undefined;
    void refreshAnalysis();
  } else void api.listTraces().then((traces) => app.set({ traces }), () => {});
}

// ---------------------------------------------------------------------------------------------------------
// Category modes / sources (persisted)

function persist(): void {
  const s = app.get();
  saveCategoryPrefs({ modes: s.categoryModes, sources: s.categorySources });
}

export function setCategoryMode(id: string, mode: CategoryMode): void {
  const s = app.get();
  if (s.categoryModes[id] === mode) return;
  app.set({ categoryModes: { ...s.categoryModes, [id]: mode } });
  persist();
  if (mode !== "hidden") refreshCategoryLanes();
}

export function setCategorySource(id: string, choice: SourceChoice): void {
  const s = app.get();
  if ((s.categorySources[id] ?? "auto") === choice) return;
  const categorySources = { ...s.categorySources };
  if (choice === "auto") delete categorySources[id];
  else categorySources[id] = choice;
  app.set({ categorySources });
  persist();
  refreshCategoryLanes();
}

/** Mode of a category (explicit, else its default). */
export function modeOf(id: string): CategoryMode {
  const s = app.get();
  return s.categoryModes[id] ?? s.categoryDefs?.find((d) => d.id === id)?.defaultMode ?? "hidden";
}

/** The source the auto rule picks for the current view. */
export function autoSourceNow(): "action" | "samples" {
  const s = app.get();
  const t = s.trace;
  if (!t) return "action";
  const v = s.visibleRange ?? { startNs: 0, endNs: t.detail.meta.durationNs };
  return chooseSource("auto", countVisibleActions(t.index.start, t.index.end, v, sortedStarts));
}

// ---------------------------------------------------------------------------------------------------------
// Category envelopes

let laneTimer: ReturnType<typeof setTimeout> | undefined;

/** Called from the timeline's throttled onViewChange. */
export function scheduleCategoryLanes(): void {
  clearTimeout(laneTimer);
  laneTimer = setTimeout(refreshCategoryLanes, CATEGORY_DEBOUNCE_MS);
}

function cacheKey(id: string, source: string): string {
  return `${id}|${source}`;
}

/** Buckets per device px for rows drawn from bucket means only (vs BUCKETS_PER_DEVICE_PX for min–max bands). */
export const MEAN_BUCKETS_PER_DEVICE_PX = 1;

/**
 * Does the category, in this mode, draw only bucket means? Stacked rows and argmax / max heat strips use the
 * mean per column; "lines" rows (expanded lanes, or a collapsed "row" summary of one) draw the min–max band too.
 */
export function meansOnly(def: TimelineCategoryDef, mode: CategoryMode): boolean {
  const rows = def.rows ?? (def.kind === "stacked" ? [{ kind: "stacked" as const }] : def.series.map(() => ({ kind: "lines" as const })));
  if (mode === "collapsed") {
    const sm = def.summary;
    if (!sm || sm.kind === "argmax" || sm.kind === "max") return true;
    return rows[sm.row]?.kind === "stacked";
  }
  return rows.every((r) => r.kind === "stacked");
}

export function refreshCategoryLanes(): void {
  clearTimeout(laneTimer);
  for (const f of laneRefreshers) f();
  const s = app.get();
  const t = s.trace;
  if (!t || !s.categoryDefs || traceRef !== t) return;
  const dur = t.detail.meta.durationNs;
  const view: ViewRange = s.visibleRange ?? { startNs: 0, endNs: dur };
  const plan = planBuckets(view, plotDevicePx, dur);
  // rows drawn from bucket means only (stacked rows, heat strips) get half the buckets: one per device px
  const meanPlan = planBuckets(view, (plotDevicePx * MEAN_BUCKETS_PER_DEVICE_PX) / BUCKETS_PER_DEVICE_PX, dur);
  if (!plan || !meanPlan) return;
  let visible = -1;
  for (const def of s.categoryDefs) {
    if (def.kind === "actionBars") continue;
    const mode = s.categoryModes[def.id] ?? def.defaultMode ?? "collapsed";
    if (mode === "hidden") continue;
    if (visible < 0) visible = countVisibleActions(t.index.start, t.index.end, view, sortedStarts);
    // "shaders" has one data source (the per-shader occupancy samples)
    const source = def.id === SHADERS_CATEGORY ? "samples" : chooseSource(s.categorySources[def.id], visible);
    fetchLanes(t, def.id, source, meansOnly(def, mode) ? meanPlan : plan, view, dur);
  }
}

function fetchLanes(t: OpenTrace, id: string, source: "action" | "samples", plan: BucketPlan, view: ViewRange, dur: number): void {
  const ck = cacheKey(id, source);
  const list = cache.get(ck);
  const hit = list?.find((e) => planCovers(e, plan, view, dur));
  if (hit) {
    breakdownStats.laneCacheHits++;
    latest.set(id, ++seq);
    push(id, hit.env);
    return;
  }
  const my = ++seq;
  latest.set(id, my);
  const rk = `${ck}|${plan.bucketNs}|${plan.t0}|${plan.t1}`;
  let p = inflight.get(rk);
  if (!p) {
    const g = gen;
    const t0 = performance.now();
    breakdownStats.laneRequests++;
    p = api.getCategoryLanes(t.id, id, plan.t0, plan.t1, plan.buckets, source).then(
      (buf) => {
        const ms = performance.now() - t0;
        breakdownStats.laneLastMs = ms;
        breakdownStats.laneMaxMs = Math.max(breakdownStats.laneMaxMs, ms);
        breakdownStats.laneBytes += buf.byteLength;
        const d = id === SHADERS_CATEGORY ? decodeShaderEnvelope(buf, app.get().occupancyShaders.map((x) => x.shaderIndex)) : decodeCategoryEnvelope(buf, source);
        if (!d || g !== gen) return null;
        const entry = { t0: d.env.t0, t1: d.env.t1, bucketNs: d.bucketNs, env: d.env };
        const l = cache.get(ck) ?? [];
        l.push(entry);
        if (l.length > CACHE_PER_KEY) l.shift();
        cache.set(ck, l);
        return entry;
      },
      () => null,
    );
    inflight.set(rk, p);
    void p.finally(() => inflight.delete(rk));
  }
  void p.then((entry) => {
    if (!entry || latest.get(id) !== my || traceRef !== t) return;
    push(id, entry.env);
  });
}

// ---------------------------------------------------------------------------------------------------------
// Pass breakdown + action stalls (follow selection, frame range and analysis)

let bdTimer: ReturnType<typeof setTimeout> | undefined;
let bdGen = 0;
let stallsGen = 0;
let rangeGen = 0;
let lastBdKey = "";
let lastStallsKey = "";
let lastRangeKey = "";
let shaderGen = 0;
let lastShaderKey = "";
let memPassGen = 0;
let memRangeGen = 0;
let lastMemPassKey = "";
let lastMemRangeKey = "";
let atomPassGen = 0;
let atomRangeGen = 0;
let lastAtomPassKey = "";
let lastAtomRangeKey = "";
let activityGen = 0;
let lastActivityKey = "";

/** Memory analyses follow the metric load: refetched at each tenth of the series stored and when it ends. */
function memLoadKey(s: ReturnType<typeof app.get>): string {
  const l = s.metricLoad;
  if (!l) return "-";
  return `${l.state}|${l.seriesTotal > 0 ? Math.floor((l.seriesDone / l.seriesTotal) * 10) : 0}`;
}

/** Select a shader of "Shaders in flight" (null = none); a selection shows its breakdown in the Breakdown tab. */
export function selectShader(shaderIndex: number | null): void {
  const s = app.get();
  if (s.selectedShader === shaderIndex) return;
  const toTab = shaderIndex !== null && s.bottomTab !== "breakdown";
  app.set({ selectedShader: shaderIndex, ...(toTab ? { bottomTab: "breakdown" as const } : {}) });
  if (toTab) saveUiPrefs(s.rows, "breakdown");
  requestBreakdown();
}

/** Time span [first frame start, last frame end] of a frame range (null when the frames are unknown). */
export { frameRangeNs } from "./selRange.ts";

/** Identity of what the analysis covers (state, default window, every analysed window): a change refetches. */
function analysisKey(a: AnalysisState): string {
  return `${a.state}|${a.frames}|${(a.windows ?? []).map((w) => `${w.startNs}-${w.endNs}`).join(",")}|${(a.partial ?? []).length}`;
}

/** The Breakdown's inputs still waiting for Nsight values (the Selection range's cycles, memory and atomics of the
 *  pass and of the range): asked for with the exact request while the Breakdown tab shows them. */
export function breakdownExactGroups(s: ReturnType<typeof app.get>): ExactGroup[] {
  const t = s.trace;
  if (!t || s.bottomTab !== "breakdown") return [];
  const out: ExactGroup[] = [];
  const span = selectionSpan(s);
  const rangeLanes = [...(s.rangeCycles?.pendingLanes ?? []), ...(s.memRange?.scope.pendingLanes ?? []), ...(s.atomRange?.scope.pendingLanes ?? [])];
  if (span && rangeLanes.length) out.push({ passes: [], lanes: rangeLanes, ranges: [span], tier: 0 });
  // the selected pass's instances cut by a precise selection: Nsight's values over their clipped spans
  const b = s.breakdown;
  if (b && s.selection.passKey === b.passKey && b.pendingLanes?.length && b.clippedSpans?.length)
    out.push({ passes: [], lanes: b.pendingLanes, ranges: b.clippedSpans, tier: 0 });
  const passLanes = [...(s.atomPass?.scope.pendingLanes ?? []), ...(s.memPass?.scope.pendingLanes ?? [])];
  if (s.selection.passKey !== null && passLanes.length) out.push({ passes: [s.selection.passKey], lanes: passLanes, ranges: [], tier: 1 });
  return out;
}

/** Whether a Breakdown block waits for Nsight values. */
export function breakdownPending(s: ReturnType<typeof app.get>): boolean {
  return [s.breakdown?.pending, s.rangeCycles?.pending, s.memPass?.scope.pending, s.memRange?.scope.pending, s.atomPass?.scope.pending, s.atomRange?.scope.pending].some((n) => (n ?? 0) > 0);
}

function updateBreakdownExact(): void {
  setExactExtra("breakdown", breakdownExactGroups(app.get()));
}

/** Re-request when the pass, frame range or analysis changed (`force`: the analysis data grew). */
/** Re-read only the Breakdown blocks still waiting for Nsight values (the load stored more of them). */
export function refreshBreakdownPending(): void {
  const s = app.get();
  if ((s.breakdown?.pending ?? 0) > 0) lastBdKey = "";
  if ((s.rangeCycles?.pending ?? 0) > 0) lastRangeKey = "";
  if ((s.memPass?.scope.pending ?? 0) > 0) lastMemPassKey = "";
  if ((s.memRange?.scope.pending ?? 0) > 0) lastMemRangeKey = "";
  if ((s.atomPass?.scope.pending ?? 0) > 0) lastAtomPassKey = "";
  if ((s.atomRange?.scope.pending ?? 0) > 0) lastAtomRangeKey = "";
  clearTimeout(bdTimer);
  bdTimer = setTimeout(runBreakdown, BREAKDOWN_DEBOUNCE_MS);
}

export function requestBreakdown(force = false): void {
  if (force) {
    lastBdKey = "";
    lastStallsKey = "";
    lastRangeKey = "";
    lastShaderKey = "";
    lastMemPassKey = "";
    lastMemRangeKey = "";
    lastAtomPassKey = "";
    lastAtomRangeKey = "";
  }
  clearTimeout(bdTimer);
  bdTimer = setTimeout(runBreakdown, BREAKDOWN_DEBOUNCE_MS);
}

async function runBreakdown(): Promise<void> {
  const s = app.get();
  const t = s.trace;
  if (!t || traceRef !== t) return;
  const passKey = s.selection.passKey;
  const range = scopeOf(s);
  const rk = scopeKey(range);
  const a = s.analysis;
  const ak = analysisKey(a);
  // the pass breakdown covers every frame (stats need many instances); a precise selection inside an instance picks
  // the slice of the pass taken from each of them
  const slice = passKey !== null ? passSliceOf(t.index, passKey, s.timeRange) : null;
  const key = `${t.id}|${passKey}|${slice ? slice.join("-") : "whole"}|${ak}`;
  if (passKey !== null && a.state !== "none" && key !== lastBdKey) {
    lastBdKey = key;
    const g = ++bdGen;
    app.set({ breakdownStatus: "loading" });
    const t0 = performance.now();
    breakdownStats.breakdownRequests++;
    api.getPassBreakdown(t.id, passKey, null, slice).then(
      (breakdown) => {
        breakdownStats.breakdownLastMs = performance.now() - t0;
        if (g !== bdGen || app.get().trace !== t) return;
        app.set({ breakdown, breakdownFor: { traceId: t.id, passKey, range: null, slice }, breakdownStatus: "ready", breakdownError: null });
        updateBreakdownExact();
      },
      (e) => {
        if (g !== bdGen || app.get().trace !== t) return;
        lastBdKey = "";
        app.set({ breakdownStatus: "error", breakdownError: errText(e) });
      },
    );
  } else if (passKey === null && s.breakdownStatus !== "idle") {
    bdGen++;
    lastBdKey = "";
    app.set({ breakdownStatus: "idle", breakdownError: null });
  }
  // range cycles of the selected time range (precise, or the frames' span)
  const span = selectionSpan(s);
  const rkey = `${t.id}|${span?.[0]}|${span?.[1]}|${ak}`;
  if (span && a.state !== "none" && rkey !== lastRangeKey) {
    lastRangeKey = rkey;
    const g = ++rangeGen;
    app.set({ rangeCyclesStatus: "loading" });
    const t0 = performance.now();
    breakdownStats.rangeRequests++;
    api.getRangeStallCycles(t.id, span[0], span[1]).then(
      (rangeCycles) => {
        breakdownStats.rangeLastMs = performance.now() - t0;
        if (g !== rangeGen || app.get().trace !== t) return;
        app.set({ rangeCycles, rangeCyclesFor: span, rangeCyclesStatus: "ready", rangeCyclesError: null });
        updateBreakdownExact();
      },
      (e) => {
        if (g !== rangeGen || app.get().trace !== t) return;
        lastRangeKey = "";
        app.set({ rangeCycles: null, rangeCyclesFor: null, rangeCyclesStatus: "error", rangeCyclesError: errText(e) });
      },
    );
  } else if ((!span || a.state === "none") && (s.rangeCycles !== null || s.rangeCyclesStatus !== "idle")) {
    rangeGen++;
    lastRangeKey = "";
    app.set({ rangeCycles: null, rangeCyclesFor: null, rangeCyclesStatus: "idle", rangeCyclesError: null });
  }
  // memory analysis (docs/MEMORY_ANALYSIS.md) of the pass and of the range: needs the metric series, not the analysis
  const lk = memLoadKey(s);
  const mpkey = `${t.id}|${passKey}|${rk}|${lk}`;
  if (passKey !== null && mpkey !== lastMemPassKey) {
    lastMemPassKey = mpkey;
    const g = ++memPassGen;
    app.set({ memPassStatus: "loading" });
    const t0 = performance.now();
    breakdownStats.memoryRequests++;
    api.getMemoryAnalysis(t.id, { passKey, frameRange: range }).then(
      (memPass) => {
        breakdownStats.memoryLastMs = performance.now() - t0;
        if (g !== memPassGen || app.get().trace !== t) return;
        app.set({ memPass, memPassStatus: "ready", memPassError: null });
        updateBreakdownExact();
      },
      (e) => {
        if (g !== memPassGen || app.get().trace !== t) return;
        lastMemPassKey = "";
        app.set({ memPass: null, memPassStatus: "error", memPassError: errText(e) });
      },
    );
  } else if (passKey === null && (s.memPass !== null || s.memPassStatus !== "idle")) {
    memPassGen++;
    lastMemPassKey = "";
    app.set({ memPass: null, memPassStatus: "idle", memPassError: null });
  }
  const mrkey = `${t.id}|${span?.[0]}|${span?.[1]}|${lk}`;
  if (span && mrkey !== lastMemRangeKey) {
    lastMemRangeKey = mrkey;
    const g = ++memRangeGen;
    app.set({ memRangeStatus: "loading" });
    api.getMemoryAnalysis(t.id, { t0Ns: span[0], t1Ns: span[1] }).then(
      (memRange) => {
        if (g !== memRangeGen || app.get().trace !== t) return;
        app.set({ memRange, memRangeStatus: "ready", memRangeError: null });
        updateBreakdownExact();
      },
      (e) => {
        if (g !== memRangeGen || app.get().trace !== t) return;
        lastMemRangeKey = "";
        app.set({ memRange: null, memRangeStatus: "error", memRangeError: errText(e) });
      },
    );
  } else if (!span && (s.memRange !== null || s.memRangeStatus !== "idle")) {
    memRangeGen++;
    lastMemRangeKey = "";
    app.set({ memRange: null, memRangeStatus: "idle", memRangeError: null });
  }
  // atomics analysis (docs/GPU_IDLE_AND_ATOMICS.md): same scopes and refetch rule as the memory analysis
  const apkey = `${t.id}|${passKey}|${rk}|${lk}`;
  if (passKey !== null && apkey !== lastAtomPassKey) {
    lastAtomPassKey = apkey;
    const g = ++atomPassGen;
    app.set({ atomPassStatus: "loading" });
    const t0 = performance.now();
    breakdownStats.atomicsRequests++;
    api.getAtomicsAnalysis(t.id, { passKey, frameRange: range }).then(
      (atomPass) => {
        breakdownStats.atomicsLastMs = performance.now() - t0;
        if (g !== atomPassGen || app.get().trace !== t) return;
        app.set({ atomPass, atomPassStatus: "ready", atomPassError: null });
        updateBreakdownExact();
      },
      (e) => {
        if (g !== atomPassGen || app.get().trace !== t) return;
        lastAtomPassKey = "";
        app.set({ atomPass: null, atomPassStatus: "error", atomPassError: errText(e) });
      },
    );
  } else if (passKey === null && (s.atomPass !== null || s.atomPassStatus !== "idle")) {
    atomPassGen++;
    lastAtomPassKey = "";
    app.set({ atomPass: null, atomPassStatus: "idle", atomPassError: null });
  }
  const arkey = `${t.id}|${span?.[0]}|${span?.[1]}|${lk}`;
  if (span && arkey !== lastAtomRangeKey) {
    lastAtomRangeKey = arkey;
    const g = ++atomRangeGen;
    app.set({ atomRangeStatus: "loading" });
    api.getAtomicsAnalysis(t.id, { t0Ns: span[0], t1Ns: span[1] }).then(
      (atomRange) => {
        if (g !== atomRangeGen || app.get().trace !== t) return;
        app.set({ atomRange, atomRangeStatus: "ready", atomRangeError: null });
        updateBreakdownExact();
      },
      (e) => {
        if (g !== atomRangeGen || app.get().trace !== t) return;
        lastAtomRangeKey = "";
        app.set({ atomRange: null, atomRangeStatus: "error", atomRangeError: errText(e) });
      },
    );
  } else if (!span && (s.atomRange !== null || s.atomRangeStatus !== "idle")) {
    atomRangeGen++;
    lastAtomRangeKey = "";
    app.set({ atomRange: null, atomRangeStatus: "idle", atomRangeError: null });
  }
  // GPU idle gaps + outside-app activity (whole trace; backend-cached per trace and engine-series state)
  const akey = `${t.id}|${lk}`;
  if (akey !== lastActivityKey) {
    lastActivityKey = akey;
    const g = ++activityGen;
    const t0 = performance.now();
    breakdownStats.activityRequests++;
    api.getGpuActivity(t.id).then(
      (cols) => {
        breakdownStats.activityLastMs = performance.now() - t0;
        if (g !== activityGen || app.get().trace !== t) return;
        app.set({ gpuActivity: buildActivityScene(cols) });
      },
      (e) => {
        breakdownStats.activityError = errText(e);
        if (g !== activityGen || app.get().trace !== t) return;
        lastActivityKey = "";
      },
    );
  }
  // selected shader of "Shaders in flight" over the frame range
  const shader = s.selectedShader;
  const shkey = `${t.id}|${shader}|${rk}|${ak}`;
  if (shader !== null && a.state !== "none" && shkey !== lastShaderKey) {
    lastShaderKey = shkey;
    const g = ++shaderGen;
    app.set({ shaderBreakdownStatus: "loading" });
    const t0 = performance.now();
    breakdownStats.shaderBreakdownRequests++;
    api.getShaderBreakdown(t.id, shader, range).then(
      (shaderBreakdown) => {
        breakdownStats.shaderBreakdownLastMs = performance.now() - t0;
        if (g !== shaderGen || app.get().trace !== t) return;
        app.set({ shaderBreakdown, shaderBreakdownStatus: "ready", shaderBreakdownError: null });
      },
      (e) => {
        if (g !== shaderGen || app.get().trace !== t) return;
        lastShaderKey = "";
        app.set({ shaderBreakdownStatus: "error", shaderBreakdownError: errText(e) });
      },
    );
  } else if (shader === null && (s.shaderBreakdown !== null || s.shaderBreakdownStatus !== "idle")) {
    shaderGen++;
    lastShaderKey = "";
    app.set({ shaderBreakdown: null, shaderBreakdownStatus: "idle", shaderBreakdownError: null });
  }
  const actionId = s.selection.actionId;
  const skey = `${t.id}|${actionId}|${ak}`;
  if (actionId !== null && a.state !== "none" && skey !== lastStallsKey) {
    lastStallsKey = skey;
    const g = ++stallsGen;
    app.set({ actionStallsStatus: "loading" });
    api.getActionStalls(t.id, actionId).then(
      (actionStalls) => {
        if (g !== stallsGen || app.get().trace !== t) return;
        app.set({ actionStalls, actionStallsStatus: "ready" });
      },
      () => {
        if (g !== stallsGen || app.get().trace !== t) return;
        lastStallsKey = "";
        app.set({ actionStalls: null, actionStallsStatus: "error" });
      },
    );
  } else if (actionId === null && s.actionStalls !== null) {
    stallsGen++;
    lastStallsKey = "";
    app.set({ actionStalls: null, actionStallsStatus: "idle" });
  }
}

let watching = false;
/** Follow selection / frame range / analysis changes (idempotent). */
export function initBreakdown(): void {
  if (watching) return;
  watching = true;
  let prev = app.get();
  app.subscribe(() => {
    const s = app.get();
    if (
      s.selection !== prev.selection ||
      s.frameRange !== prev.frameRange ||
      s.timeRange !== prev.timeRange ||
      s.analysis !== prev.analysis ||
      s.selectedShader !== prev.selectedShader ||
      (s.metricLoad !== prev.metricLoad && memLoadKey(s) !== memLoadKey(prev))
    )
      requestBreakdown();
    if (s.categoryDefs !== prev.categoryDefs && s.categoryDefs) refreshCategoryLanes();
    prev = s;
  });
}

/** Test hook: envelope currently pushed for a category. */
export function shownEnvelope(id: string): CategoryEnvelope | null | undefined {
  return shown.get(id);
}
