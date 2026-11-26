// All GPU metrics (roadmap item 4) data flow: the open trace's views and catalog, the selected view's timeline
// categories and pinned metrics, their envelopes (get_metric_lanes, cached like the breakdown categories and pushed
// straight into the timeline renderer), on-demand window requests for the visible parts not stored yet, the
// load status and the views' pass-table columns. The UI reads only the store: a range that is not stored is
// greyed "loading…" (never drawn as 0) and asked for; job-progress of the "metrics" job refreshes what is shown
// (throttled). What is asked for (docs/ALL_METRICS.md "Bucket aggregates"): zoomed out, bucket aggregates of the
// view's lanes (one request per view, its lanes in display order: the visible categories first, then the hidden
// ones); zoomed in under SAMPLE_ZOOM_SAMPLES samples, the samples of the visible span. The pass columns show Nsight's
// exact per-instance values, "…" until stored (exactActions.ts asks for them, docs/ALL_METRICS.md "Nsight-exact
// values"). No full load starts on its own ("Load all samples").

import { scopeKey, scopeOf } from "./selRange.ts";
import { api } from "../api/client.ts";
import type { JobProgress, LaneSpec, TraceId, ViewLane } from "../api/types.ts";
import type { CategoryEnvelope, ViewRange } from "../timeline/types.ts";
import { app } from "./app.ts";
import type { OpenTrace } from "./app.ts";
import { MEAN_BUCKETS_PER_DEVICE_PX, breakdownPending, meansOnly, onCategoryLanesRefresh, pushCategoryEnvelope, refreshBreakdownPending, timelinePlotDevicePx } from "./breakdownActions.ts";
import { BUCKETS_PER_DEVICE_PX, type BucketPlan, planBuckets, planCovers } from "./categories.ts";
import {
  DEFAULT_METRIC_VIEW,
  decodeMetricLanes,
  laneForMetric,
  laneKey,
  loadMetricPrefs,
  metricCategories,
  metricColumns,
  metricFetchPlan,
  pinnedRefOf,
  resolvePinned,
  saveMetricPrefs,
} from "./metricViews.ts";
import { MEM_LANE_BASE, TARGET_VIEW_BUCKETS } from "../api/types.ts";
import { EXACT_REFRESH_MS, anyExactPending, exactStillPending, exactTraceClosing } from "./exactActions.ts";
import { requestPassFrames, requestStats } from "./actions.ts";

/** Minimum spacing of refreshes while a metrics job reports progress. */
export const METRIC_REFRESH_MS = 1500;
/** The same missing window is asked for again after this long (the request may have gone to a load that ended). */
export const WINDOW_REQUEST_RETRY_MS = 6000;
/** The categories' bucket needs of one refresh are gathered this long, then sent as one request per view. */
export const BUCKET_REQUEST_DEBOUNCE_MS = 40;
/** Pass columns without values are asked for again after this long. */
export const PASS_VALUES_RETRY_MS = 20000;
export const METRIC_STATS_DEBOUNCE_MS = 80;
const CACHE_PER_KEY = 6;

/** Counters (globalThis.__metricStats for the CDP harness). */
export const metricStats = {
  laneRequests: 0,
  laneCacheHits: 0,
  laneLastMs: 0,
  laneMaxMs: 0,
  laneBytes: 0,
  windowRequests: 0,
  bucketRequests: 0,
  statsRequests: 0,
  statsLastMs: 0,
  refreshes: 0,
};
(globalThis as { __metricStats?: typeof metricStats }).__metricStats = metricStats;

let gen = 0;
let traceRef: OpenTrace | null = null;
let lanesById = new Map<string, ViewLane[]>();
type Entry = { t0: number; t1: number; bucketNs: number; env: CategoryEnvelope };
const cache = new Map<string, Entry[]>();
const inflight = new Map<string, Promise<Entry | null>>();
const latest = new Map<string, number>();
let seq = 0;
/** Window / bucket / pass-values request key → when it was sent. */
const requested = new Map<string, number>();
/** Categories whose visible span needs bucket aggregates (gathered for one request per view). */
const bucketNeed = new Set<string>();
let bucketTimer: ReturnType<typeof setTimeout> | undefined;

function resetCaches(): void {
  cache.clear();
  inflight.clear();
  latest.clear();
}

/** A trace starts loading: drop the previous one's views (the breakdown side clears the pushed envelopes). */
export function metricTraceClosing(): void {
  gen++;
  if (traceRef) void stopWindowLoad(traceRef.id);
  traceRef = null;
  resetCaches();
  requested.clear();
  bucketNeed.clear();
  clearTimeout(bucketTimer);
  lanesById = new Map();
  clearTimeout(statsTimer);
  clearTimeout(exactTimer);
  exactTimer = undefined;
  exactTraceClosing();
  app.set({ metricViews: null, metricCatalog: null, pinnedLanes: [], metricCategoryDefs: [], metricLoad: null, metricColumns: [], metricPassStats: null });
}

/** Leaving a trace: its window-only load (the on-demand fetch of what was on screen) stops, keeping what it stored,
 *  so its ngfx-mcp workers do not keep fetching for a trace no longer shown. A full load goes on. */
async function stopWindowLoad(id: TraceId): Promise<void> {
  try {
    const st = await api.getMetricLoadStatus(id);
    if (st.state === "window" && st.jobId !== null) await api.cancelJob(st.jobId);
  } catch {
    // the load ended meanwhile
  }
}

/** The trace is ready: views, catalog, load status; then the selected view's categories. */
export async function metricTraceOpened(t: OpenTrace): Promise<void> {
  const g = gen;
  traceRef = t;
  const prefs = loadMetricPrefs();
  try {
    const [views, catalog, load] = await Promise.all([
      api.getMetricViews(t.id),
      api.getMetricCatalog(t.id),
      api.getMetricLoadStatus(t.id).catch(() => null),
    ]);
    if (g !== gen) return;
    const viewId = views.some((v) => v.id === prefs.view) ? prefs.view : DEFAULT_METRIC_VIEW;
    app.set({ metricViews: views, metricCatalog: catalog, metricViewId: viewId, pinnedLanes: resolvePinned(prefs.pinned, catalog, views), metricLoad: load });
    rebuild();
    sendFocus();
  } catch {
    if (g !== gen) return;
    app.set({ metricViews: [], metricCatalog: [] }); // older backend: no views
  }
}

/** The view lane shown as series `key` of timeline category `category` (null: not a metric view category). */
export function viewLaneOf(category: string, key: string): ViewLane | null {
  return lanesById.get(category)?.find((l) => laneKey(l.lane) === key) ?? null;
}

/** Categories and pass columns of the selected view + pinned metrics. */
function rebuild(): void {
  const s = app.get();
  const view = s.metricViews?.find((v) => v.id === s.metricViewId) ?? null;
  const mc = metricCategories(view, s.pinnedLanes);
  lanesById = mc.lanes;
  app.set({ metricCategoryDefs: mc.defs, metricColumns: metricColumns(view, s.pinnedLanes) });
  refreshMetricLanes();
  requestMetricPassStats();
}

function savePrefs(): void {
  const s = app.get();
  saveMetricPrefs({ view: s.metricViewId, pinned: s.pinnedLanes.map((l) => pinnedRefOf(l, s.metricCatalog ?? [])) });
}

/** The metrics of the view in focus (and the pinned ones) load first. */
function sendFocus(): void {
  const s = app.get();
  const t = s.trace;
  if (!t) return;
  const ids = new Set<number>();
  for (const l of s.pinnedLanes) ids.add(l.lane.metricIndex);
  for (const lanes of lanesById.values()) for (const l of lanes) ids.add(l.lane.metricIndex);
  if (ids.size) void api.setMetricFocus(t.id, [...ids]).catch(() => {});
}

export function selectMetricView(id: string): void {
  const s = app.get();
  if (s.metricViewId === id) return;
  app.set({ metricViewId: id });
  savePrefs();
  rebuild();
  sendFocus();
}

/** Pin a catalog metric (its home view's lane, or a given sub-metric) as a timeline row and pass column; its whole
 *  sample series loads (an on-demand load, or the running one). */
export function pinMetric(metricIndex: number, subIndex?: number): void {
  const s = app.get();
  const m = s.metricCatalog?.find((x) => x.metricIndex === metricIndex);
  if (!m) return;
  const l = laneForMetric(m, s.metricViews ?? [], subIndex);
  if (!l || s.pinnedLanes.some((x) => laneKey(x.lane) === laneKey(l.lane))) return;
  app.set({ pinnedLanes: [...s.pinnedLanes, l] });
  savePrefs();
  rebuild();
  sendFocus();
  loadMetricSamples(metricIndex);
}

/** Load the whole sample series of one metric (the browser's pin, or its "samples" button). */
export function loadMetricSamples(metricIndex: number): void {
  const t = app.get().trace;
  if (!t || metricIndex >= MEM_LANE_BASE) return;
  void api.loadMetricSamples(t.id, [metricIndex]).then(
    () => refreshLoadStatus(t.id),
    () => {},
  );
}

export function unpinLane(key: string): void {
  const s = app.get();
  const next = s.pinnedLanes.filter((l) => laneKey(l.lane) !== key);
  if (next.length === s.pinnedLanes.length) return;
  app.set({ pinnedLanes: next });
  savePrefs();
  rebuild();
}

export const isPinned = (metricIndex: number): boolean => app.get().pinnedLanes.some((l) => l.lane.metricIndex === metricIndex);

/** "Load all samples": the explicit, resumable full load of every metric's samples (≈ 12 min for 100 ray-tracing
 *  frames with 4 workers); the job reports on the job UI. Nothing loads every sample on its own. */
export async function loadAllMetrics(): Promise<void> {
  const t = app.get().trace;
  if (!t) return;
  try {
    await api.loadAllMetrics(t.id);
    void refreshLoadStatus(t.id);
  } catch (e) {
    app.set({ metricLoad: { ...(app.get().metricLoad ?? emptyLoad()), message: e instanceof Error ? e.message : String(e) } });
  }
}

const emptyLoad = () => ({ state: "none", seriesTotal: 0, seriesDone: 0, samplesStored: 0, gridSamples: 0, jobId: null, workers: 0, message: "" });

async function refreshLoadStatus(id: TraceId): Promise<void> {
  try {
    const load = await api.getMetricLoadStatus(id);
    if (app.get().trace?.id === id) app.set({ metricLoad: load });
  } catch {
    /* older backend */
  }
}

// ---------------------------------------------------------------------------------------------------------
// Envelopes

/** Fetch (or serve from cache) every visible view category for the current view; called with the breakdown
 *  categories' refresh (view changes, plot width, modes). */
export function refreshMetricLanes(): void {
  const s = app.get();
  const t = s.trace;
  if (!t || traceRef !== t || !s.metricCategoryDefs.length) return;
  const dur = t.detail.meta.durationNs;
  const view: ViewRange = s.visibleRange ?? { startNs: 0, endNs: dur };
  const px = timelinePlotDevicePx();
  const plan = planBuckets(view, px, dur);
  const meanPlan = planBuckets(view, (px * MEAN_BUCKETS_PER_DEVICE_PX) / BUCKETS_PER_DEVICE_PX, dur);
  if (!plan || !meanPlan) return;
  for (const def of s.metricCategoryDefs) {
    const mode = s.categoryModes[def.id] ?? def.defaultMode ?? "collapsed";
    if (mode === "hidden") continue;
    const lanes = lanesById.get(def.id);
    if (!lanes?.length) continue;
    fetchMetricLanes(t, def.id, lanes, meansOnly(def, mode) ? meanPlan : plan, view, dur);
  }
}

function fetchMetricLanes(t: OpenTrace, id: string, lanes: ViewLane[], plan: BucketPlan, view: ViewRange, dur: number): void {
  const px = plan.buckets;
  const ck = `${id}|${lanes.map((l) => laneKey(l.lane)).join(",")}`;
  const hit = cache.get(ck)?.find((e) => planCovers(e, plan, view, dur));
  if (hit) {
    metricStats.laneCacheHits++;
    latest.set(id, ++seq);
    pushCategoryEnvelope(id, hit.env);
    askMissing(t, id, lanes, hit.env, view, dur, px);
    return;
  }
  const my = ++seq;
  latest.set(id, my);
  const rk = `${ck}|${plan.bucketNs}|${plan.t0}|${plan.t1}`;
  let p = inflight.get(rk);
  if (!p) {
    const g = gen;
    const t0 = performance.now();
    metricStats.laneRequests++;
    const specs: LaneSpec[] = lanes.map((l) => l.lane);
    p = api.getMetricLanes(t.id, specs, plan.t0, plan.t1, plan.buckets).then(
      (buf) => {
        const ms = performance.now() - t0;
        metricStats.laneLastMs = ms;
        metricStats.laneMaxMs = Math.max(metricStats.laneMaxMs, ms);
        metricStats.laneBytes += buf.byteLength;
        const d = decodeMetricLanes(buf);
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
    pushCategoryEnvelope(id, entry.env);
    askMissing(t, id, lanes, entry.env, view, dur, px);
  });
}

/** What a category's visible span lacks: zoomed in, the samples of the visible span (one window request,
 *  deduplicated); zoomed out, bucket aggregates (gathered over the view's categories for one request). */
function askMissing(t: OpenTrace, id: string, lanes: ViewLane[], env: CategoryEnvelope, view: ViewRange, dur: number, px: number): void {
  // the bucket length the view wants: about span / 1,024 (or its pixel width), never finer than 8 samples
  const span = Math.max(1, Math.min(dur, view.endNs) - Math.max(0, view.startNs));
  // the envelope may be a cached, wider one: its sample count scaled to the visible span
  const envSpan = Math.max(1, Math.min(dur, env.t1) - Math.max(0, env.t0));
  const inView = env.samplesInRange === undefined ? undefined : (env.samplesInRange * Math.min(span, envSpan)) / envSpan;
  const sampleNs = inView && inView > 0 ? span / inView : 0;
  const wantNs = Math.max(span / Math.min(TARGET_VIEW_BUCKETS, Math.max(128, px)), sampleNs * 8);
  const plan = metricFetchPlan({ ...env, samplesInRange: inView }, view, dur, wantNs);
  if (plan.buckets) {
    bucketNeed.add(id);
    clearTimeout(bucketTimer);
    bucketTimer = setTimeout(() => sendBucketRequest(t, view, dur, px), BUCKET_REQUEST_DEBOUNCE_MS);
  }
  if (!plan.samples) return;
  // the whole visible span (the backend fetches only its gaps): the loader drops queued on-demand pages outside
  // the newest request's span, so every category of one view must ask for the same span
  const a = Math.max(0, view.startNs);
  const b = Math.min(dur, view.endNs);
  const metrics = [...new Set(lanes.map((l) => l.lane.metricIndex))].sort((x, y) => x - y);
  const key = `${t.id}|${metrics.join(",")}|${Math.round(a)}|${Math.round(b)}`;
  const now = Date.now();
  if (now - (requested.get(key) ?? -Infinity) < WINDOW_REQUEST_RETRY_MS) return;
  requested.set(key, now);
  metricStats.windowRequests++;
  void api.requestMetricWindow(t.id, metrics, a, b).catch(() => {});
}

/** One bucket request for the view: the lanes of every category of the selected view and the pinned metrics, in
 *  display order — the visible (not hidden) categories first, then the hidden ones — over the visible span. */
function sendBucketRequest(t: OpenTrace, view: ViewRange, dur: number, px: number): void {
  bucketNeed.clear();
  const s = app.get();
  if (traceRef !== t || s.trace !== t) return;
  const shown: LaneSpec[] = [];
  const hidden: LaneSpec[] = [];
  for (const def of s.metricCategoryDefs) {
    const mode = s.categoryModes[def.id] ?? def.defaultMode ?? "collapsed";
    for (const l of lanesById.get(def.id) ?? []) if (l.lane.metricIndex < MEM_LANE_BASE) (mode === "hidden" ? hidden : shown).push(l.lane);
  }
  const lanes = [...shown, ...hidden];
  if (!lanes.length) return;
  const a = Math.max(0, view.startNs);
  const b = Math.min(dur, view.endNs);
  const key = `b|${t.id}|${s.metricViewId}|${lanes.length}|${Math.round(a)}|${Math.round(b)}`;
  const now = Date.now();
  if (now - (requested.get(key) ?? -Infinity) < WINDOW_REQUEST_RETRY_MS) return;
  requested.set(key, now);
  metricStats.bucketRequests++;
  void api.requestMetricBuckets(t.id, lanes, a, b, Math.max(1, Math.round(px))).catch(() => {});
}

// ---------------------------------------------------------------------------------------------------------
// Load progress

let lastRefreshAt = 0;
let refreshTimer: ReturnType<typeof setTimeout> | undefined;
let refreshCount = 0;

/** Stored data grew: refetch what is shown (cache dropped), the load status, and now and then the catalog and pass
 *  stats. */
export function refreshAfterLoad(full = false): void {
  const t = traceRef;
  if (!t) return;
  lastRefreshAt = Date.now();
  metricStats.refreshes++;
  refreshCount++;
  resetCaches();
  refreshMetricLanes();
  void refreshLoadStatus(t.id);
  if (full || refreshCount % 4 === 0) {
    const g = gen;
    void Promise.all([api.getMetricCatalog(t.id), api.getMetricViews(t.id)]).then(
      ([catalog, views]) => {
        if (g !== gen) return;
        // views change when the load stores the clock of a trace never analysed (stalls / pipes → cycles) or
        // raises an axis maximum: re-resolve the pinned lanes and rebuild the categories then
        const s = app.get();
        if (JSON.stringify(views) === JSON.stringify(s.metricViews)) {
          app.set({ metricCatalog: catalog });
          return;
        }
        const pinned = resolvePinned(s.pinnedLanes.map((l) => pinnedRefOf(l, catalog)), catalog, views);
        app.set({ metricCatalog: catalog, metricViews: views, pinnedLanes: pinned });
        rebuild();
      },
      () => {},
    );
    requestMetricPassStats(true);
  }
}

let exactTimer: ReturnType<typeof setTimeout> | undefined;
let lastExactRefresh = 0;

/** While shown values wait for Nsight values, the load's progress refreshes them (pass columns, imported columns,
 *  the per-frame values of the Selected range statistics) every EXACT_REFRESH_MS. */
function refreshExact(): void {
  if (exactTimer !== undefined || !anyExactPending(app.get())) return;
  const wait = Math.max(0, EXACT_REFRESH_MS - (Date.now() - lastExactRefresh));
  exactTimer = setTimeout(() => {
    exactTimer = undefined;
    lastExactRefresh = Date.now();
    const s = app.get();
    if (!anyExactPending(s)) return;
    if (s.metricPassStats?.rows.some((r) => (r.pending ?? []).some((n) => n > 0))) requestMetricPassStats(true);
    if (s.passStats?.some((p) => (p.pending ?? []).some((n) => n > 0))) requestStats(true);
    if (s.passFrames?.some((f) => f.pending)) requestPassFrames();
    if (breakdownPending(s)) refreshBreakdownPending();
  }, wait);
}

/** job-progress of a "metrics" job (throttled refresh). */
export function onMetricsProgress(p: JobProgress): void {
  if (p.kind === "metrics") refreshExact();
  if (p.kind !== "metrics" || refreshTimer !== undefined) return;
  const wait = Math.max(0, METRIC_REFRESH_MS - (Date.now() - lastRefreshAt));
  refreshTimer = setTimeout(() => {
    refreshTimer = undefined;
    refreshAfterLoad();
  }, wait);
}

/** job-done of a "metrics" job. */
export function onMetricsDone(traceId: TraceId | null): void {
  if (traceId !== null && traceRef?.id !== traceId) return;
  clearTimeout(refreshTimer);
  refreshTimer = undefined;
  requested.clear();
  refreshAfterLoad(true);
}

// ---------------------------------------------------------------------------------------------------------
// Pass stats of the view columns

let statsTimer: ReturnType<typeof setTimeout> | undefined;
let statsGen = 0;
let lastStatsKey = "";

export function requestMetricPassStats(force = false): void {
  if (force) lastStatsKey = "";
  clearTimeout(statsTimer);
  statsTimer = setTimeout(runPassStats, METRIC_STATS_DEBOUNCE_MS);
}

function runPassStats(): void {
  const s = app.get();
  const t = s.trace;
  if (!t || traceRef !== t) return;
  const cols = s.metricColumns;
  const range = scopeOf(s);
  const ids = cols.map((c) => c.id);
  const key = `${t.id}|${scopeKey(range)}|${ids.join(",")}`;
  if (key === lastStatsKey) return;
  lastStatsKey = key;
  if (!cols.length) {
    app.set({ metricPassStats: null });
    return;
  }
  const g = ++statsGen;
  const t0 = performance.now();
  metricStats.statsRequests++;
  api.getMetricPassStats(t.id, range, cols.map((c) => c.lane), cols.map((c) => c.sums)).then(
    (rows) => {
      metricStats.statsLastMs = performance.now() - t0;
      if (g !== statsGen || app.get().trace !== t) return;
      app.set({ metricPassStats: { columns: ids, range, rows } });
      if (rows.some((r) => (r.pending ?? []).some((n) => n > 0))) exactStillPending();
    },
    () => {
      if (g === statsGen) lastStatsKey = "";
    },
  );
}

let watching = false;
/** Follow frame range changes; refresh with the breakdown categories (idempotent). */
export function initMetrics(): void {
  if (watching) return;
  watching = true;
  onCategoryLanesRefresh(refreshMetricLanes);
  let prev = app.get();
  app.subscribe(() => {
    const s = app.get();
    if (s.frameRange !== prev.frameRange || s.timeRange !== prev.timeRange) requestMetricPassStats();
    prev = s;
  });
}
