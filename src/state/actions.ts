// All state mutations and data loading. Every async load is tagged with a generation number; a response
// that is no longer the latest for its slot (or belongs to another trace) is dropped. Requests driven by
// fast-changing input are debounced: stats and pass frames 50 ms, lane envelopes 60 ms after the last view
// change (the timeline already throttles view changes to ≤ 10 Hz).

import { api, events } from "../api/client.ts";
import type { ApiEvent, CollectRequest, ImportOptions, JobDone, JobProgress, MetricInfo, RangeScope, TraceId, ViewLane } from "../api/types.ts";
import { metricKeyId, passLabelShortNote } from "../api/types.ts";
import type { MetricRowTarget, RowVisibility, TimelineData, ViewRange } from "../timeline/types.ts";
import { app, BOTTOM_TABS, NO_ENVELOPES, NO_SELECTION, saveUiPrefs } from "./app.ts";
import type { BottomTab, DialogKind, JobKind, JobView } from "./app.ts";
import { clearApiFocus, focusApiEvent, followRange, initApiLink } from "./apiEvents.ts";
import { buildRangeIndex, EMPTY_RANGES } from "./rangeIndex.ts";
import { actionInWindow, buildTraceIndex, frameOf, pickPassAction } from "./traceIndex.ts";
import { frameRangeNs, preciseSelection, scopeOf, type TimeSelection } from "./selRange.ts";
import type { SeriesEnvelope } from "../api/types.ts";
import { breakdownTraceClosing, breakdownTraceOpened, initBreakdown, onAnalyzeDone, onAnalyzeProgress, scheduleCategoryLanes } from "./breakdownActions.ts";
import { initMcpSelection } from "./mcpSelection.ts";
import { initAnalyseWindow } from "./analyseWindow.ts";
import { initMetrics, metricTraceClosing, metricTraceOpened, onMetricsDone, onMetricsProgress, viewLaneOf } from "./metricActions.ts";
import { exactStillPending, initExact } from "./exactActions.ts";
import { laneKey } from "./metricViews.ts";

export const STATS_DEBOUNCE_MS = 50;
export const FRAMES_DEBOUNCE_MS = 50;
export const ENVELOPE_DEBOUNCE_MS = 60;
export const LANE_BUCKETS = 2000;

const errText = (e: unknown): string => (e instanceof Error ? e.message : String(e));

/** requestAnimationFrame when available (browser), else a macrotask (tests). */
const nextFrame = (cb: () => void): void => {
  if (typeof requestAnimationFrame === "function") requestAnimationFrame(() => cb());
  else setTimeout(cb, 0);
};

// ---------------------------------------------------------------------------------------------------------
// Preferences (per viewer, best effort)

const PREFS_KEY = "hodr-profiler.prefs.v1";
interface Prefs {
  lanes?: string[];
  table?: string[];
  detail?: string;
}
function loadPrefs(): Prefs {
  try {
    if (typeof localStorage === "undefined") return {};
    return JSON.parse(localStorage.getItem(PREFS_KEY) ?? "{}") as Prefs;
  } catch {
    return {};
  }
}
function savePrefs(): void {
  try {
    if (typeof localStorage === "undefined") return;
    const s = app.get();
    const idx = s.trace?.index;
    if (!idx) return;
    const name = (id: string) => idx.metricById.get(id)?.name;
    const p: Prefs = {
      lanes: s.laneIds.map(name).filter((n): n is string => !!n),
      table: s.tableIds.map(name).filter((n): n is string => !!n),
      detail: s.detailMetricId ? name(s.detailMetricId) : undefined,
    };
    localStorage.setItem(PREFS_KEY, JSON.stringify(p));
  } catch {
    /* storage unavailable */
  }
}

// ---------------------------------------------------------------------------------------------------------
// Init, trace list, open trace

let inited = false;

export function initApp(): void {
  if (inited) return;
  inited = true;
  initApiLink();
  initBreakdown();
  initMetrics();
  initExact();
  initMcpSelection();
  initAnalyseWindow();
  events.onJobProgress(onJobProgress);
  events.onJobDone(onJobDone);
  void loadTraces().then(() => {
    const s = app.get();
    if (s.traceId === null && s.traces.length > 0) {
      const latest = [...s.traces].sort((a, b) => b.importedAtMs - a.importedAtMs)[0];
      void openTrace(latest.id);
    }
  });
}

let tracesGen = 0;
export async function loadTraces(): Promise<void> {
  const gen = ++tracesGen;
  app.set({ tracesStatus: "loading" });
  try {
    const traces = await api.listTraces();
    if (gen !== tracesGen) return;
    app.set({ traces, tracesStatus: "ready", tracesError: null });
  } catch (e) {
    if (gen !== tracesGen) return;
    app.set({ tracesStatus: "error", tracesError: errText(e) });
  }
}

let traceGen = 0;

function pickIds(metrics: MetricInfo[], names: string[] | undefined, fallback: number, want: (m: MetricInfo) => boolean): string[] {
  const usable = metrics.filter(want);
  if (names && names.length) {
    const ids = names.map((n) => usable.find((m) => m.name === n)).filter((m): m is MetricInfo => !!m).map((m) => metricKeyId(m.key));
    if (ids.length) return ids;
  }
  return usable.slice(0, fallback).map((m) => metricKeyId(m.key));
}

export async function openTrace(id: TraceId): Promise<void> {
  const gen = ++traceGen;
  // Invalidate every per-trace request in flight.
  statsGen++;
  framesGen++;
  clearTimeout(statsTimer);
  clearTimeout(framesTimer);
  clearTimeout(envTimer);
  // Names of the current metric choices survive a trace switch.
  const prev = app.get();
  const prevName = (mid: string) => prev.trace?.index.metricById.get(mid)?.name;
  const prefs = loadPrefs();
  const carry = {
    lanes: prev.trace ? (prev.laneIds.map(prevName).filter(Boolean) as string[]) : prefs.lanes,
    table: prev.trace ? (prev.tableIds.map(prevName).filter(Boolean) as string[]) : prefs.table,
    detail: prev.trace ? (prev.detailMetricId ? prevName(prev.detailMetricId) : undefined) : prefs.detail,
  };
  app.set({
    traceId: id,
    trace: null,
    traceStatus: "loading",
    traceError: null,
    selection: NO_SELECTION,
    timeRange: null,
    frameRange: null,
    visibleRange: null,
    hoverActionId: null,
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
    detailLane: null,
    highlightRangeId: null,
    apiFocus: null,
  });
  breakdownTraceClosing();
  metricTraceClosing();
  try {
    // Ranges are optional for the trace to open: an older backend without them still works.
    const [detail, actions, rangesBuf] = await Promise.all([
      api.getTraceDetail(id),
      api.getActionsPacked(id),
      api.getRangesPacked(id).catch(() => EMPTY_RANGES),
    ]);
    if (gen !== traceGen) return;
    const index = buildTraceIndex(detail, actions);
    const rangeNames = detail.rangeNames ?? [];
    const ranges = buildRangeIndex(rangesBuf, rangeNames);
    const timeline: TimelineData = {
      durationNs: detail.meta.durationNs,
      actions,
      actionNames: detail.actionNames,
      frames: detail.frames,
      queues: detail.queues,
      markers: detail.markers,
      contexts: detail.contexts,
      metricCoverageEndNs: detail.meta.metricCoverageEndNs,
      passLabels: new Map(detail.passes.map((p) => [p.key, p.label])),
      passLabelNotes: new Map((detail.passLabelNotes ?? []).map((n) => [n.passKey, passLabelShortNote(n)])),
      ranges: rangesBuf,
      rangeNames,
    };
    const laneIds = pickIds(detail.metrics, carry.lanes, 3, (m) => m.hasSeries);
    const tableIds = pickIds(detail.metrics, carry.table, 3, (m) => m.hasValues);
    const detailIds = pickIds(detail.metrics, carry.detail ? [carry.detail] : undefined, 1, (m) => m.hasValues);
    const trace = { id, detail, actions, timeline, index, ranges };
    app.set({
      trace,
      traceStatus: "ready",
      laneIds,
      tableIds,
      detailMetricId: detailIds[0] ?? null,
      visibleRange: { startNs: 0, endNs: detail.meta.durationNs },
    });
    requestStats(true);
    refreshEnvelopes();
    void breakdownTraceOpened(trace);
    void metricTraceOpened(trace);
  } catch (e) {
    if (gen !== traceGen) return;
    app.set({ traceStatus: "error", traceError: errText(e) });
  }
}

export function retryTrace(): void {
  const id = app.get().traceId;
  if (id !== null) void openTrace(id);
}

export async function deleteTrace(id: TraceId): Promise<void> {
  try {
    await api.deleteTrace(id);
  } catch (e) {
    app.set({ tracesError: `Delete failed: ${errText(e)}` });
    return;
  }
  await loadTraces();
  const s = app.get();
  if (s.traceId === id) {
    const next = s.traces[0];
    if (next) void openTrace(next.id);
    else {
      traceGen++;
      breakdownTraceClosing();
      app.set({ traceId: null, trace: null, traceStatus: "idle", selection: NO_SELECTION, passStats: null, passFrames: null });
    }
  }
}

// ---------------------------------------------------------------------------------------------------------
// Selection, frame range, view

function setSelection(actionId: number | null, passKey: number | null): void {
  const cur = app.get().selection;
  if (cur.actionId === actionId && cur.passKey === passKey) return;
  app.set({ selection: { actionId, passKey } });
  if (cur.passKey !== passKey) requestPassFrames();
}

/** Timeline click (null = empty space). */
export function selectAction(actionId: number | null): void {
  const t = app.get().trace;
  if (actionId === null || !t || actionId < 0 || actionId >= t.index.count) {
    setSelection(null, null);
    return;
  }
  setSelection(actionId, t.index.pass[actionId]);
}

/** Table row / keyboard: select a pass, keeping the frame of the current selection when possible. */
export function selectPass(passKey: number | null): void {
  const s = app.get();
  const t = s.trace;
  if (passKey === null || !t) {
    setSelection(null, null);
    return;
  }
  const curFrame = s.selection.actionId !== null ? frameOf(t.index, s.selection.actionId) : null;
  const win = s.timeRange && !s.timeRange.wholeFrames ? ([s.timeRange.startNs, s.timeRange.endNs] as [number, number]) : null;
  // a precise selection: prefer the instance overlapping it over the current frame's
  const cur = s.selection.actionId;
  const keep = win && cur !== null && t.index.pass[cur] === passKey && actionInWindow(t.index, cur, win) ? cur : null;
  const actionId = keep ?? pickPassAction(t.index, passKey, win ? null : curFrame, s.frameRange, win);
  setSelection(actionId, passKey);
  if (actionId !== null) revealAction(actionId);
}

/** Select one instance from outside the timeline (e.g. a sparkline point) and bring it into view. */
export function selectAndReveal(actionId: number): void {
  selectAction(actionId);
  revealAction(actionId);
}

// ---------------------------------------------------------------------------------------------------------
// Timeline view control (optional: registered by the timeline host through TimelineView's onRenderer)

export interface TimelineControl {
  getView(): ViewRange;
  setView(v: ViewRange): void;
  fitSelection(): void;
}
let timeline: TimelineControl | null = null;

export function registerTimeline(c: TimelineControl | null): void {
  timeline = c;
}

/** Pan (keeping the zoom) so the action is visible; zoom out only if it is wider than the view. */
export function revealAction(actionId: number): void {
  const t = app.get().trace;
  if (!t || actionId < 0 || actionId >= t.index.count) return;
  revealSpan(t.index.start[actionId], t.index.end[actionId]);
}

/** Same for a queue range (pipeline, barrier, submit…). */
export function revealRange(rangeId: number): void {
  const t = app.get().trace;
  if (!t || rangeId < 0 || rangeId >= t.ranges.count) return;
  revealSpan(t.ranges.start[rangeId], t.ranges.end[rangeId]);
}

function revealSpan(s: number, e: number): void {
  if (!timeline || !(e >= s)) return;
  const v = timeline.getView();
  const w = v.endNs - v.startNs;
  if (s >= v.startNs && e <= v.endNs) return;
  if (e - s > w * 0.9) {
    const pad = (e - s) * 0.3;
    timeline.setView({ startNs: s - pad, endNs: e + pad });
  } else {
    const mid = (s + e) / 2;
    timeline.setView({ startNs: mid - w / 2, endNs: mid + w / 2 });
  }
}

/** Zoom the timeline to [t0, t1] with `pad` × its width on each side (at least 1 µs wide). */
export function zoomToRange(t0: number, t1: number, pad = 0.1): void {
  if (!timeline || !(t1 >= t0)) return;
  const w = Math.max(t1 - t0, 1000);
  const mid = (t0 + t1) / 2;
  const half = w / 2 + w * pad;
  timeline.setView({ startNs: mid - half, endNs: mid + half });
}

/** Zoom the timeline to the selected action (or the frame range). */
export function zoomToSelection(): void {
  timeline?.fitSelection();
}

export function clearSelection(): void {
  setSelection(null, null);
  clearApiFocus();
  app.set({ highlightRangeId: null });
}

// ---------------------------------------------------------------------------------------------------------
// API calls ⇄ timeline

/**
 * Click in the API list. Focus first (so the resulting selection change is recognised as ours), then:
 * action call → select + reveal the action; ranged call → highlight + reveal its range; rangeless call →
 * nothing on the timeline.
 */
export function selectApiEvent(ev: ApiEvent): void {
  focusApiEvent(ev.index, ev);
  const t = app.get().trace;
  if (ev.action !== null && t && ev.action < t.index.count) {
    app.set({ highlightRangeId: null });
    selectAction(ev.action);
    revealAction(ev.action);
  } else if (ev.range !== null && t && ev.range < t.ranges.count) {
    app.set({ highlightRangeId: ev.range });
    revealRange(ev.range);
  } else {
    app.set({ highlightRangeId: null });
  }
}

/** Timeline click on a queue range (null = empty space in a range row). */
export function selectRange(rangeId: number | null): void {
  followRange(rangeId);
}

// ---------------------------------------------------------------------------------------------------------
// Layout preferences

export function setRowVisibility(patch: Partial<RowVisibility>): void {
  const s = app.get();
  const rows = { ...s.rows, ...patch };
  if (rows.submits === s.rows.submits && rows.commandBuffers === s.rows.commandBuffers && rows.pipelines === s.rows.pipelines && rows.barriers === s.rows.barriers) return;
  app.set({ rows });
  saveUiPrefs(rows, s.bottomTab);
}

/** Cycle Pass stats → API calls → Breakdown (T key). */
export function cycleBottomTab(): void {
  const cur = app.get().bottomTab;
  setBottomTab(BOTTOM_TABS[(BOTTOM_TABS.indexOf(cur) + 1) % BOTTOM_TABS.length]);
}

export function setBottomTab(tab: BottomTab): void {
  const s = app.get();
  if (s.bottomTab === tab) return;
  app.set({ bottomTab: tab });
  saveUiPrefs(s.rows, tab);
}

/** Select whole frames (inclusive; null = all frames, i.e. no selection). Its time range is the frames' span. */
export function setFrameRange(range: [number, number] | null): void {
  const s = app.get();
  let r = range;
  if (r) {
    const n = s.trace?.detail.frames.length ?? 0;
    let a = Math.round(Math.min(r[0], r[1]));
    let b = Math.round(Math.max(r[0], r[1]));
    if (n > 0) {
      a = Math.max(0, Math.min(n - 1, a));
      b = Math.max(0, Math.min(n - 1, b));
      if (a === 0 && b === n - 1) r = null;
      else r = [a, b];
    } else r = [a, b];
  }
  const cur = s.frameRange;
  const wasFrames = !s.timeRange || s.timeRange.wholeFrames;
  if (wasFrames && (cur === r || (cur && r && cur[0] === r[0] && cur[1] === r[1]))) return;
  const span = r && s.trace ? frameRangeNs(s.trace.detail.frames, r) : null;
  const timeRange: TimeSelection | null = r ? { startNs: span ? span[0] : 0, endNs: span ? span[1] : 0, wholeFrames: true } : null;
  // Keep the selected pass, but move the selected instance into the new range.
  const sel = s.selection;
  let selection = sel;
  if (r && s.trace && sel.passKey !== null) {
    const f = sel.actionId !== null ? frameOf(s.trace.index, sel.actionId) : null;
    if (f === null || f < r[0] || f > r[1]) selection = { actionId: pickPassAction(s.trace.index, sel.passKey, null, r), passKey: sel.passKey };
  }
  app.set({ timeRange, frameRange: r, selection });
  requestStats();
  requestPassFrames();
}

/**
 * Select a precise time range [t0, t1) in ns (timeline drag, double-clicked marker / action / frame span); null clears
 * the selection (frames too). Pass-scoped data then covers the actions overlapping it, even when it is a frame's exact
 * span (whole frames go through setFrameRange). The selected pass stays; its selected instance moves into the range
 * when it is outside.
 */
export function setTimeRange(range: [number, number] | null): void {
  const s = app.get();
  const t = s.trace;
  if (!range || !t) {
    if (s.timeRange || s.frameRange) {
      app.set({ timeRange: null, frameRange: null });
      requestStats();
      requestPassFrames();
    }
    return;
  }
  const frames = t.detail.frames;
  const p = preciseSelection(frames, range[0], range[1], t.detail.meta.durationNs);
  if (!p) return;
  const cur = s.timeRange;
  if (cur && !cur.wholeFrames && cur.startNs === p.timeRange.startNs && cur.endNs === p.timeRange.endNs) return;
  const sel = s.selection;
  let selection = sel;
  const win: [number, number] = [p.timeRange.startNs, p.timeRange.endNs];
  if (sel.passKey !== null && (sel.actionId === null || !actionInWindow(t.index, sel.actionId, win))) {
    const a = pickPassAction(t.index, sel.passKey, null, null, win);
    if (a !== null && actionInWindow(t.index, a, win)) selection = { actionId: a, passKey: sel.passKey };
  }
  app.set({ timeRange: p.timeRange, frameRange: p.frameRange, selection });
  requestStats();
  requestPassFrames();
}

/** The scope of pass-scoped queries for the current selection. */
export function currentScope(): RangeScope | null {
  return scopeOf(app.get());
}

export function setHoverAction(actionId: number | null): void {
  app.set({ hoverActionId: actionId });
}

export function onViewChange(view: ViewRange): void {
  app.set({ visibleRange: view });
  clearTimeout(envTimer);
  envTimer = setTimeout(refreshEnvelopes, ENVELOPE_DEBOUNCE_MS);
  scheduleCategoryLanes();
}

// ---------------------------------------------------------------------------------------------------------
// Metric choices

export function toggleLane(id: string): void {
  const s = app.get();
  const laneIds = s.laneIds.includes(id) ? s.laneIds.filter((x) => x !== id) : [...s.laneIds, id];
  app.set({ laneIds });
  savePrefs();
  refreshEnvelopes();
}

export function toggleTableMetric(id: string): void {
  const s = app.get();
  const tableIds = s.tableIds.includes(id) ? s.tableIds.filter((x) => x !== id) : [...s.tableIds, id];
  app.set({ tableIds });
  savePrefs();
}

/** Chart an imported metric in the Selected range statistics panel (drops a lane chosen in the timeline). */
export function setDetailMetric(id: string | null): void {
  const s = app.get();
  if (s.detailMetricId === id && !s.detailLane) return;
  app.set({ detailMetricId: id, detailLane: null });
  savePrefs();
  requestPassFrames();
}

/** Chart a view lane in the Selected range statistics panel (null: back to the imported metric). */
export function setDetailLane(lane: ViewLane | null): void {
  const cur = app.get().detailLane;
  if (cur === lane || (cur && lane && laneKey(cur.lane) === laneKey(lane.lane) && cur.sums === lane.sums)) return;
  app.set({ detailLane: lane });
  requestPassFrames();
}

/** A metric row clicked in the timeline becomes the panel's metric. */
export function selectTimelineMetric(t: MetricRowTarget): void {
  if (t.kind === "lane") {
    setDetailMetric(metricKeyId(t.key));
    return;
  }
  const lane = viewLaneOf(t.category, t.key);
  if (lane) setDetailLane(lane);
}

/** Identity of the charted metric (lane, else imported metric id), as in PassFramesQuery.metricId. */
export function detailMetricKey(s: { detailLane: ViewLane | null; detailMetricId: string | null }): string | null {
  return s.detailLane ? `lane:${laneKey(s.detailLane.lane)}${s.detailLane.sums ? ":sum" : ""}` : s.detailMetricId;
}

// ---------------------------------------------------------------------------------------------------------
// Pass stats (debounced 50 ms; previous result stays until the new one lands)

let statsTimer: ReturnType<typeof setTimeout> | undefined;
let statsGen = 0;

export function requestStats(immediate = false): void {
  const s = app.get();
  if (!s.trace) return;
  app.set({ passStatsStatus: "loading" });
  clearTimeout(statsTimer);
  statsTimer = setTimeout(runStats, immediate ? 0 : STATS_DEBOUNCE_MS);
}

async function runStats(): Promise<void> {
  const gen = ++statsGen;
  const s = app.get();
  const t = s.trace;
  if (!t) return;
  const range = scopeOf(s);
  const keys = t.detail.metrics.filter((m) => m.hasValues).map((m) => m.key);
  try {
    const passStats = await api.getPassStats(t.id, range, keys);
    if (gen !== statsGen || app.get().trace !== t) return;
    app.set({ passStats, passStatsRange: range, passStatsStatus: "ready", passStatsError: null });
    if (passStats.some((p) => (p.pending ?? []).some((n) => n > 0))) exactStillPending();
  } catch (e) {
    if (gen !== statsGen || app.get().trace !== t) return;
    app.set({ passStatsStatus: "error", passStatsError: errText(e) });
  }
}

// ---------------------------------------------------------------------------------------------------------
// Pass frames for the detail panel

let framesTimer: ReturnType<typeof setTimeout> | undefined;
let framesGen = 0;

export function requestPassFrames(): void {
  const s = app.get();
  clearTimeout(framesTimer);
  if (!s.trace || s.selection.passKey === null) {
    framesGen++;
    app.set({ passFramesStatus: "idle", passFramesError: null });
    return;
  }
  app.set({ passFramesStatus: "loading" });
  framesTimer = setTimeout(runPassFrames, FRAMES_DEBOUNCE_MS);
}

async function runPassFrames(): Promise<void> {
  const gen = ++framesGen;
  const s = app.get();
  const t = s.trace;
  const passKey = s.selection.passKey;
  if (!t || passKey === null) return;
  const lane = s.detailLane;
  const metricId = s.detailMetricId;
  const metric = metricId ? t.index.metricById.get(metricId) ?? null : null;
  const range = scopeOf(s);
  try {
    const passFrames = lane ? await api.getMetricPassFrames(t.id, passKey, lane.lane, lane.sums, range) : await api.getPassFrames(t.id, passKey, metric ? metric.key : null, range);
    if (gen !== framesGen || app.get().trace !== t) return;
    app.set({
      passFrames,
      passFramesFor: { traceId: t.id, passKey, metricId: lane || metric ? detailMetricKey(s) : null, range },
      passFramesStatus: "ready",
      passFramesError: null,
    });
    if (passFrames.some((f) => f.pending)) exactStillPending();
  } catch (e) {
    if (gen !== framesGen || app.get().trace !== t) return;
    app.set({ passFramesStatus: "error", passFramesError: errText(e) });
  }
}

// ---------------------------------------------------------------------------------------------------------
// Lane envelopes: ~2000 buckets over the visible range, fetched padded by half a view on each side so short
// pans hit the cache; results of one round are applied in a single store update per animation frame.

interface EnvEntry {
  t0: number;
  t1: number;
  bucketNs: number;
  env: SeriesEnvelope;
}
const ENV_CACHE_PER_LANE = 8;
let envTimer: ReturnType<typeof setTimeout> | undefined;
let envTraceId: TraceId | null = null;
const envCache = new Map<string, EnvEntry[]>();
const envLatest = new Map<string, number>();
let envSeq = 0;
let envPending: Record<string, SeriesEnvelope> | null = null;

function flushEnvelopes(): void {
  const p = envPending;
  envPending = null;
  if (!p) return;
  app.set((s) => ({ envelopes: { ...s.envelopes, ...p }, envelopeError: null }));
}

function applyEnvelope(id: string, env: SeriesEnvelope): void {
  if (!envPending) {
    envPending = {};
    nextFrame(flushEnvelopes);
  }
  envPending[id] = env;
}

/** Cached envelope covering `view` at a bucket width within 1.5× of `wantNs`. */
export function findCachedEnvelope(entries: readonly EnvEntry[] | undefined, view: ViewRange, wantNs: number): EnvEntry | null {
  if (!entries) return null;
  const eps = wantNs * 0.5;
  for (let i = entries.length - 1; i >= 0; i--) {
    const e = entries[i];
    if (e.t0 <= view.startNs + eps && e.t1 >= view.endNs - eps && e.bucketNs <= wantNs * 1.5 && e.bucketNs >= wantNs / 1.5) return e;
  }
  return null;
}

export function refreshEnvelopes(): void {
  clearTimeout(envTimer);
  const s = app.get();
  const t = s.trace;
  if (!t) return;
  if (envTraceId !== t.id) {
    envCache.clear();
    envLatest.clear();
    envTraceId = t.id;
  }
  const dur = t.detail.meta.durationNs;
  const v = s.visibleRange ?? { startNs: 0, endNs: dur };
  const view = { startNs: Math.max(0, v.startNs), endNs: Math.min(dur, v.endNs) };
  if (!(view.endNs > view.startNs)) return;
  const width = view.endNs - view.startNs;
  const want = width / LANE_BUCKETS;
  for (const id of s.laneIds) {
    const m = t.index.metricById.get(id);
    if (!m || !m.hasSeries) continue;
    const hit = findCachedEnvelope(envCache.get(id), view, want);
    if (hit) {
      envLatest.set(id, ++envSeq); // supersede any slower request in flight
      if (s.envelopes[id] !== hit.env) applyEnvelope(id, hit.env);
      continue;
    }
    const t0 = Math.max(0, view.startNs - width / 2);
    const t1 = Math.min(dur, view.endNs + width / 2);
    const buckets = Math.min(LANE_BUCKETS * 2, Math.max(1, Math.round((t1 - t0) / want)));
    const seq = ++envSeq;
    envLatest.set(id, seq);
    api.getSeries(t.id, m.key, t0, t1, buckets).then(
      (env) => {
        if (envTraceId !== t.id) return;
        const list = envCache.get(id) ?? [];
        list.push({ t0, t1, bucketNs: (t1 - t0) / buckets, env });
        if (list.length > ENV_CACHE_PER_LANE) list.shift();
        envCache.set(id, list);
        if (envLatest.get(id) !== seq || app.get().trace !== t) return;
        applyEnvelope(id, env);
      },
      (e) => {
        if (envLatest.get(id) !== seq || app.get().trace !== t) return;
        app.set({ envelopeError: `${m.name}: ${errText(e)}` });
      },
    );
  }
}

// ---------------------------------------------------------------------------------------------------------
// Jobs

let placeholderId = 0;
let jobsPending: Map<number, JobProgress> | null = null;

function patchJob(id: number, patch: Partial<JobView>, create?: () => JobView): void {
  app.set((s) => {
    const i = s.jobs.findIndex((j) => j.id === id);
    if (i < 0) {
      if (!create) return {};
      return { jobs: [...s.jobs, { ...create(), ...patch }] };
    }
    const jobs = s.jobs.slice();
    jobs[i] = { ...jobs[i], ...patch };
    return { jobs };
  });
}

function flushProgress(): void {
  const p = jobsPending;
  jobsPending = null;
  if (!p) return;
  for (const ev of p.values()) {
    const status = ev.phase === "queued" ? "queued" : "running";
    const win: Partial<JobView> =
      ev.windowStartNs !== undefined && ev.windowStartNs !== null && ev.windowEndNs !== undefined && ev.windowEndNs !== null ? { window: [ev.windowStartNs, ev.windowEndNs] } : {};
    const tid: Partial<JobView> = ev.traceId !== undefined && ev.traceId !== null ? { traceId: ev.traceId } : {};
    patchJob(
      ev.jobId,
      { phase: ev.phase, done: ev.done, total: ev.total, message: ev.message, ...win, ...tid },
      () => ({ id: ev.jobId, kind: jobKindOf(ev.kind), label: ev.label || `Job ${ev.jobId}`, phase: "", done: 0, total: 0, message: "", status, error: null, traceId: null }),
    );
    const j = app.get().jobs.find((x) => x.id === ev.jobId);
    if (j && j.status !== "cancelling") patchJob(ev.jobId, { status });
  }
}

const jobKindOf = (k: string): JobKind => (k === "collect" || k === "analyze" || k === "metrics" ? k : "import");
/** Kind of every job seen in a progress event (job-done does not carry it). */
const jobKinds = new Map<number, JobKind>();

/** Progress events are coalesced to one store update per animation frame. */
function onJobProgress(p: JobProgress): void {
  jobKinds.set(p.jobId, jobKindOf(p.kind));
  onAnalyzeProgress(p);
  onMetricsProgress(p);
  if (!jobsPending) {
    jobsPending = new Map();
    nextFrame(flushProgress);
  }
  jobsPending.set(p.jobId, p);
}

const doneTimers = new Map<number, ReturnType<typeof setTimeout>>();

function onJobDone(d: JobDone): void {
  flushProgress();
  const status = d.cancelled ? "cancelled" : d.error === null ? "done" : "error";
  patchJob(
    d.jobId,
    { status, error: d.error, traceId: d.traceId },
    () => ({ id: d.jobId, kind: "import", label: `Job ${d.jobId}`, phase: "", done: 0, total: 0, message: "", status, error: null, traceId: null }),
  );
  if (status !== "error") doneTimers.set(d.jobId, setTimeout(() => dismissJob(d.jobId), status === "done" ? 6000 : 3000));
  const kind = jobKinds.get(d.jobId) ?? app.get().jobs.find((j) => j.id === d.jobId)?.kind;
  jobKinds.delete(d.jobId);
  if (kind === "analyze") {
    onAnalyzeDone(d.jobId, d.traceId);
    return;
  }
  if (kind === "metrics") {
    onMetricsDone(d.traceId);
    return;
  }
  if (d.traceId !== null) {
    const traceId = d.traceId;
    void loadTraces().then(() => openTrace(traceId));
  }
}

async function startJob(kind: JobKind, label: string, start: () => Promise<number>): Promise<void> {
  const tmp = --placeholderId;
  app.set((s) => ({
    jobs: [...s.jobs, { id: tmp, kind, label, phase: "starting", done: 0, total: 0, message: "Starting…", status: "starting", error: null, traceId: null }],
  }));
  try {
    const id = await start();
    app.set((s) => {
      const existing = s.jobs.find((j) => j.id === id);
      const ph = s.jobs.find((j) => j.id === tmp);
      const rest = s.jobs.filter((j) => j.id !== tmp && j.id !== id);
      const merged: JobView = existing
        ? { ...existing, kind, label }
        : { ...(ph as JobView), id, status: "queued", message: "Queued" };
      return { jobs: [...rest, merged] };
    });
  } catch (e) {
    patchJob(tmp, { status: "error", error: errText(e), phase: "start" });
  }
}

export function startImport(path: string, options: ImportOptions): Promise<void> {
  const name = path.split(/[\\/]/).pop() ?? path;
  return startJob("import", `Import ${name}`, () => api.importTrace(path, options));
}

export function startCollect(request: CollectRequest, options: ImportOptions): Promise<void> {
  const name = request.executable.split(/[\\/]/).pop() ?? request.executable;
  return startJob("collect", `Collect ${name}`, () => api.collectTrace(request, options));
}

/** Queue an SM breakdown analysis of the open trace; `frames` omitted = the backend's default window. */
export function startAnalyze(frames?: number): Promise<void> {
  const t = app.get().trace;
  if (!t) return Promise.resolve();
  app.set({ analyzeError: null });
  return startJob("analyze", t.detail.meta.name, async () => {
    try {
      const id = await api.analyzeTrace(t.id, frames ?? null);
      jobKinds.set(id, "analyze");
      return id;
    } catch (e) {
      app.set({ analyzeError: errText(e) });
      throw e;
    }
  });
}

/**
 * Queue the analysis of an explicit window [t0Ns, t1Ns) of the open trace (a "not analysed" label, the selection or
 * the view). A queued or running analyze job covering it is returned by the backend instead of a duplicate; the job
 * shows in the job chip with its window.
 */
export function startAnalyzeWindow(t0Ns: number, t1Ns: number): Promise<void> {
  const t = app.get().trace;
  if (!t || !(t1Ns > t0Ns)) return Promise.resolve();
  app.set({ analyzeError: null });
  return startJob("analyze", t.detail.meta.name, async () => {
    try {
      const id = await api.analyzeWindow(t.id, { t0Ns, t1Ns });
      jobKinds.set(id, "analyze");
      // shown at once over the timeline (job-progress repeats it)
      if (!app.get().jobs.some((j) => j.id === id)) pendingWindows.set(id, [t0Ns, t1Ns]);
      return id;
    } catch (e) {
      app.set({ analyzeError: errText(e) });
      throw e;
    }
  }).then(() => {
    for (const [id, w] of pendingWindows) {
      pendingWindows.delete(id);
      const j = app.get().jobs.find((x) => x.id === id);
      if (j && !j.window) patchJob(id, { window: w, traceId: t.id });
    }
  });
}
const pendingWindows = new Map<number, [number, number]>();

export async function cancelJob(id: number): Promise<void> {
  if (id < 0) return;
  patchJob(id, { status: "cancelling", message: "Cancelling…" });
  try {
    await api.cancelJob(id);
  } catch (e) {
    patchJob(id, { status: "error", error: `Cancel failed: ${errText(e)}` });
  }
}

export function dismissJob(id: number): void {
  clearTimeout(doneTimers.get(id));
  doneTimers.delete(id);
  app.set((s) => ({ jobs: s.jobs.filter((j) => j.id !== id) }));
}

// ---------------------------------------------------------------------------------------------------------
// Dialogs

export function openDialog(kind: DialogKind): void {
  app.set({ dialog: kind });
}

export function closeDialog(): void {
  app.set({ dialog: null });
}
