// Nsight-exact values (docs/ALL_METRICS.md "Nsight-exact values"; user rule 2026-11-20: every metric value shown
// equals what Nsight displays, no sample-derived estimate). Per-pass / per-frame / per-range values come from
// Nsight's `value` (cached in the store); what is not stored yet reads "…" and is asked for here, what is on screen
// first: the selection (selected pass × the charted lane and every table column, the Selection block's range), then
// the visible table rows × visible columns, then (sorted by a metric) that column for every pass. One request
// describes all of it; the backend's newest request replaces the queued work of the previous one, so a selection
// change deprioritises the old selection. Job progress of the load refreshes what is shown while anything is
// pending.

import { api } from "../api/client.ts";
import type { ExactGroup, ExactRequest, LaneSpec, MetricKey } from "../api/types.ts";
import { MEM_LANE_BASE } from "../api/types.ts";
import { app } from "./app.ts";
import type { AppState } from "./app.ts";
import { laneKey } from "./metricViews.ts";
import { scopeOf } from "./selRange.ts";

/** A request is gathered this long after the last change (selection, scroll, view). */
export const EXACT_REQUEST_DEBOUNCE_MS = 60;
/** The same request is sent again after this long while values are still pending (the load may have ended). */
export const EXACT_REQUEST_RETRY_MS = 6000;
/** Refresh of the shown values while a load stores them. */
export const EXACT_REFRESH_MS = 400;

/** Counters (globalThis.__exactStats for the CDP harness). */
export const exactStats = { requests: 0, lastRequestAt: 0, lastGroups: 0, lastLanes: 0 };
(globalThis as { __exactStats?: typeof exactStats }).__exactStats = exactStats;

/** What the pass table shows: its visible rows (pass keys, display order) and visible column ids. */
interface TableView {
  passes: number[];
  cols: string[];
  sortCol: string | null;
}
let tableView: TableView = { passes: [], cols: [], sortCol: null };
/** Extra blocks other panels need (the Breakdown's Selection range), by owner. */
const extra = new Map<string, ExactGroup[]>();
let timer: ReturnType<typeof setTimeout> | undefined;
let lastKey = "";
let lastSentAt = 0;

const lane = (metricIndex: number, subIndex: number): LaneSpec => ({ metricIndex, subIndex, scale: "none" });
const keyLane = (k: MetricKey): LaneSpec => lane(k.metricIndex, k.subIndex);

/** The pass table's viewport changed (scroll, resize, sort, filter). */
export function setTableViewport(passes: number[], cols: string[], sortCol: string | null): void {
  const next = { passes, cols, sortCol };
  if (JSON.stringify(next) === JSON.stringify(tableView)) return;
  tableView = next;
  scheduleExactRequest();
}

/** Blocks another panel needs (null clears them), sent with the next request. */
export function setExactExtra(owner: string, groups: ExactGroup[] | null): void {
  if (groups && groups.length) extra.set(owner, groups);
  else extra.delete(owner);
  scheduleExactRequest();
}

/** Every pass-table column of the state: imported metrics (`tableIds`), then the view's columns and pinned metrics. */
export function tableColumns(s: Pick<AppState, "trace" | "tableIds" | "metricColumns">): { id: string; lane: LaneSpec }[] {
  const out: { id: string; lane: LaneSpec }[] = [];
  for (const id of s.tableIds) {
    const m = s.trace?.index.metricById.get(id);
    if (m && m.hasValues) out.push({ id, lane: keyLane(m.key) });
  }
  for (const c of s.metricColumns) if (c.lane.metricIndex < MEM_LANE_BASE) out.push({ id: c.id, lane: c.lane });
  return out;
}

/** The charted lane of the Selected range statistics panel (a clicked view lane, else the imported metric). */
export function detailLaneOf(s: Pick<AppState, "trace" | "detailLane" | "detailMetricId">): LaneSpec | null {
  if (s.detailLane) return s.detailLane.lane.metricIndex < MEM_LANE_BASE ? s.detailLane.lane : null;
  const m = s.detailMetricId ? s.trace?.index.metricById.get(s.detailMetricId) : undefined;
  return m && m.hasValues ? keyLane(m.key) : null;
}

/** The request for what `s` shows (pure: tested in selftest). Lanes are deduplicated per block, visible ones first. */
export function buildExactRequest(
  s: Pick<AppState, "trace" | "tableIds" | "metricColumns" | "detailLane" | "detailMetricId" | "selection" | "frameRange"> & Partial<Pick<AppState, "timeRange">>,
  view: TableView,
  extraGroups: readonly ExactGroup[] = [],
): ExactRequest | null {
  if (!s.trace) return null;
  const cols = tableColumns(s);
  const visibleIds = new Set(view.cols);
  const visible = cols.filter((c) => visibleIds.has(c.id));
  const dedup = (ls: LaneSpec[]) => {
    const seen = new Set<string>();
    return ls.filter((l) => {
      const k = laneKey(l);
      if (seen.has(k)) return false;
      seen.add(k);
      return true;
    });
  };
  const groups: ExactGroup[] = [];
  const sel = s.selection.passKey;
  if (sel !== null) {
    const d = detailLaneOf(s);
    const lanes = dedup([...(d ? [d] : []), ...visible.map((c) => c.lane), ...cols.map((c) => c.lane)]);
    if (lanes.length) groups.push({ passes: [sel], lanes, ranges: [], tier: 0 });
  }
  for (const g of extraGroups) if (g.tier === 0) groups.push(g);
  const rows = view.passes.filter((p) => p !== sel);
  if (rows.length && visible.length) groups.push({ passes: rows, lanes: dedup(visible.map((c) => c.lane)), ranges: [], tier: 1 });
  for (const g of extraGroups) if (g.tier !== 0) groups.push(g);
  const sorted = view.sortCol ? cols.find((c) => c.id === view.sortCol) : undefined;
  if (sorted) {
    const all = s.trace.detail.passes.map((p) => p.key).filter((p) => p !== sel);
    if (all.length) groups.push({ passes: all, lanes: [sorted.lane], ranges: [], tier: 2 });
  }
  if (!groups.length) return null;
  // a precise selection: the passes' instances overlapping it (scopeOf); whole frames: the frames, as before
  const sc = scopeOf({ timeRange: s.timeRange ?? null, frameRange: s.frameRange });
  const req: ExactRequest = { frameStart: sc?.frames ? sc.frames[0] : null, frameEnd: sc?.frames ? sc.frames[1] : null, groups };
  if (sc?.window) {
    req.windowStartNs = sc.window[0];
    req.windowEndNs = sc.window[1];
  }
  return req;
}

export function scheduleExactRequest(): void {
  clearTimeout(timer);
  timer = setTimeout(sendExactRequest, EXACT_REQUEST_DEBOUNCE_MS);
}

/** Send the request for what is shown (unless the same one went out recently). `force`: resend anyway. */
export function sendExactRequest(force = false): void {
  const s = app.get();
  const t = s.trace;
  if (!t) return;
  // the Breakdown's blocks only while its tab shows them
  const groups = [...extra.entries()].filter(([owner]) => owner !== "breakdown" || s.bottomTab === "breakdown").flatMap(([, g]) => g);
  const req = buildExactRequest(s, tableView, groups);
  if (!req) return;
  const key = `${t.id}|${JSON.stringify(req)}`;
  const now = Date.now();
  if (!force && key === lastKey && now - lastSentAt < EXACT_REQUEST_RETRY_MS) return;
  lastKey = key;
  lastSentAt = now;
  exactStats.requests++;
  exactStats.lastRequestAt = now;
  exactStats.lastGroups = req.groups.length;
  exactStats.lastLanes = req.groups.reduce((n, g) => n + g.lanes.length, 0);
  void api.requestExactValues(t.id, req).catch(() => {});
}

/** Something shown is still pending (a table cell, a per-frame value): re-ask once the retry delay passed. */
export function exactStillPending(): void {
  if (Date.now() - lastSentAt >= EXACT_REQUEST_RETRY_MS) sendExactRequest(true);
}

/** Whether anything shown waits for Nsight values (the progress refresh only runs then). */
export function anyExactPending(s: AppState): boolean {
  if (s.metricPassStats?.rows.some((r) => (r.pending ?? []).some((n) => n > 0))) return true;
  if (s.passStats?.some((p) => (p.pending ?? []).some((n) => n > 0))) return true;
  if (s.passFrames?.some((f) => f.pending)) return true;
  return [s.rangeCycles?.pending, s.memPass?.scope.pending, s.memRange?.scope.pending, s.atomPass?.scope.pending, s.atomRange?.scope.pending].some(
    (n) => (n ?? 0) > 0,
  );
}

/** A trace closes: forget its viewport and blocks. */
export function exactTraceClosing(): void {
  clearTimeout(timer);
  tableView = { passes: [], cols: [], sortCol: null };
  extra.clear();
  lastKey = "";
}

let watching = false;
/** Ask again when what is shown changes (selection, frame range, columns, charted lane). Idempotent. */
export function initExact(): void {
  if (watching) return;
  watching = true;
  let prev = app.get();
  app.subscribe(() => {
    const s = app.get();
    if (
      s.trace !== prev.trace ||
      s.selection.passKey !== prev.selection.passKey ||
      s.frameRange !== prev.frameRange ||
      s.timeRange !== prev.timeRange ||
      s.metricColumns !== prev.metricColumns ||
      s.tableIds !== prev.tableIds ||
      s.detailLane !== prev.detailLane ||
      s.detailMetricId !== prev.detailMetricId ||
      s.bottomTab !== prev.bottomTab
    )
      scheduleExactRequest();
    prev = s;
  });
}
