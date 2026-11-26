// Annotation row (e.g. agent insights): lane packing, span indices, hit testing, row height and the metric
// highlight match. Pure (no DOM), node-testable. Drawn by the Canvas2D overlay (a handful to a few thousand
// spans: no GPU upload needed).

import type { ActiveMetric, MetricRowTarget, TimelineAnnotation, TimelineAnnotations } from "./types.ts";
import type { MetricKey } from "../api/types.ts";
import { buildSpanIndex, hitTest, type SpanIndex } from "./spans.ts";
import { GROUP_GAP, type Row } from "./model.ts";
import type { CategoryScene } from "./categories.ts";

/** Most sub-lanes; further overlapping annotations share the last lane. */
export const ANN_MAX_LANES = 4;
/** Height of one sub-lane, CSS px. */
export const ANN_LANE_H = 8;
/** Vertical padding above / below the lanes, CSS px. */
export const ANN_PAD = 3;
/** Smallest row height (one lane), CSS px. */
export const ANN_MIN_H = 18;

export interface AnnotationScene {
  label: string;
  items: readonly TimelineAnnotation[];
  /** Sub-lane per item. */
  lane: Uint8Array;
  /** Sub-lanes used (0 when there are no spans). */
  lanes: number;
  /** All spans, flat: span s = [start[s], end[s]] of item spanItem[s]. */
  start: Float64Array;
  end: Float64Array;
  spanItem: Uint32Array;
  /** One index per sub-lane over span ids. */
  laneIndex: SpanIndex[];
  /** Item index by annotation id. */
  itemOf: Map<number, number>;
}

/** Sorted, merged [t0, t1] pairs of one item (overlaps merged; NaN dropped; t1 ≥ t0). */
function itemSpans(spans: ArrayLike<number>): [number, number][] {
  const out: [number, number][] = [];
  for (let i = 0; i + 1 < spans.length; i += 2) {
    const a = spans[i];
    const b = spans[i + 1];
    if (!(a === a) || !(b === b)) continue;
    out.push(a <= b ? [a, b] : [b, a]);
  }
  out.sort((x, y) => x[0] - y[0] || x[1] - y[1]);
  return out;
}

/** True when two sorted interval lists overlap (touching ends count as overlap). */
function overlaps(a: [number, number][], b: [number, number][]): boolean {
  let i = 0;
  let j = 0;
  while (i < a.length && j < b.length) {
    if (a[i][1] < b[j][0]) i++;
    else if (b[j][1] < a[i][0]) j++;
    else return true;
  }
  return false;
}

function mergeInto(lane: [number, number][], add: [number, number][]): [number, number][] {
  return lane.concat(add).sort((x, y) => x[0] - y[0]);
}

/** Build the scene: greedy lane packing (items whose spans overlap go to different lanes, in item order). */
export function buildAnnotationScene(a: TimelineAnnotations | null | undefined): AnnotationScene | null {
  if (!a) return null;
  const items = a.items;
  const lane = new Uint8Array(items.length);
  const laneSpans: [number, number][][] = [];
  const perItem = items.map((it) => itemSpans(it.spans));
  let total = 0;
  perItem.forEach((sp, i) => {
    total += sp.length;
    if (!sp.length) return;
    let l = 0;
    while (l < laneSpans.length && overlaps(laneSpans[l], sp)) l++;
    if (l >= ANN_MAX_LANES) l = ANN_MAX_LANES - 1;
    if (l >= laneSpans.length) laneSpans.push([]);
    laneSpans[l] = mergeInto(laneSpans[l], sp);
    lane[i] = l;
  });
  const start = new Float64Array(total);
  const end = new Float64Array(total);
  const spanItem = new Uint32Array(total);
  const byLane: number[][] = laneSpans.map(() => []);
  let s = 0;
  perItem.forEach((sp, i) => {
    for (const [t0, t1] of sp) {
      start[s] = t0;
      end[s] = t1;
      spanItem[s] = i;
      byLane[lane[i]].push(s);
      s++;
    }
  });
  const laneIndex = byLane.map((ids) => buildSpanIndex(ids, (id) => start[id], (id) => end[id]));
  const itemOf = new Map<number, number>();
  items.forEach((it, i) => itemOf.set(it.id, i));
  return { label: a.label, items, lane, lanes: laneSpans.length, start, end, spanItem, laneIndex, itemOf };
}

/** Row height for a scene: 0 without spans (the slot stays, collapsed). */
export function annotationRowHeight(sc: AnnotationScene | null): number {
  if (!sc || sc.lanes === 0) return 0;
  return Math.max(ANN_MIN_H, 2 * ANN_PAD + sc.lanes * ANN_LANE_H);
}

/** The annotation row slot laid out below `bottom` (CSS px): a group gap above it when it has spans, else h = 0. */
export function annotationRow(bottom: number, sc: AnnotationScene | null, label: string): Row {
  const h = annotationRowHeight(sc);
  return {
    kind: "annotations",
    y: bottom + (h > 0 ? GROUP_GAP : 0),
    h,
    label,
    queueRow: -1,
    depth: -1,
    lane: -1,
    groupStart: h > 0,
    rangeKind: -1,
    blockStart: false,
    visible: h > 0,
    cat: -1,
    catRow: -1,
  };
}

/** Top (CSS px, relative to the row top) and height of sub-lane `l` in a row of height h. */
export function annotationLaneRect(sc: AnnotationScene, l: number, h: number): [number, number] {
  const n = Math.max(1, sc.lanes);
  const lh = (h - 2 * ANN_PAD) / n;
  return [ANN_PAD + l * lh + 1, Math.max(2, lh - 2)];
}

/**
 * Span at time t (tolerance tol ns) at y (CSS px from the row top) in a row of height h: the lane under y first,
 * then any lane. Returns the span id or -1.
 */
export function annotationAt(sc: AnnotationScene, t: number, tol: number, y: number, h: number): number {
  if (!sc.lanes) return -1;
  const n = sc.lanes;
  const l = Math.max(0, Math.min(n - 1, Math.floor(((y - ANN_PAD) / Math.max(1, h - 2 * ANN_PAD)) * n)));
  const order = [l];
  for (let k = 0; k < n; k++) if (k !== l) order.push(k);
  for (const k of order) {
    const idx = sc.laneIndex[k];
    const pos = idx ? hitTest(idx, t, tol) : -1;
    if (pos >= 0) return idx.ids[pos];
  }
  return -1;
}

/** Time hull [min t0, max t1] of an item, or null. */
export function annotationHull(sc: AnnotationScene, item: number): [number, number] | null {
  let a = Infinity;
  let b = -Infinity;
  for (let s = 0; s < sc.spanItem.length; s++) {
    if (sc.spanItem[s] !== item) continue;
    if (sc.start[s] < a) a = sc.start[s];
    if (sc.end[s] > b) b = sc.end[s];
  }
  return a <= b ? [a, b] : null;
}

// ------------------------------------------------------------------------------------------ metric highlight

const norm = (s: string) => s.trim().toLowerCase();

/**
 * Rows showing `metric`: metric lanes by name, category rows whose series key / name matches (the summary strip
 * and the expanded rows that draw that series), and "actionBars" categories when it names a stall type
 * (name or short name, "Stalled on X" accepted). Returns row indices.
 */
export function rowsShowingMetric(
  metric: string | null | undefined,
  rows: readonly Row[],
  laneNames: readonly string[],
  cats: CategoryScene | null,
): number[] {
  if (!metric) return [];
  const m = norm(metric);
  const stall = m.startsWith("stalled on ") ? m.slice("stalled on ".length) : m;
  const out: number[] = [];
  rows.forEach((r, ri) => {
    if (!r.visible || r.h <= 0) return;
    if (r.kind === "lane") {
      if (laneNames[r.lane] !== undefined && norm(laneNames[r.lane]) === m) out.push(ri);
      return;
    }
    if ((r.kind !== "catSummary" && r.kind !== "catLane") || !cats) return;
    const c = cats.cats[r.cat];
    if (!c) return;
    if (c.kind === "actionBars") {
      const b = cats.bars;
      if (b && b.names.some((n) => norm(n) === stall)) out.push(ri);
      return;
    }
    const hit = c.series.map((s, i) => (norm(s.key) === m || norm(s.name) === m || norm(s.name) === stall ? i : -1)).filter((i) => i >= 0);
    if (!hit.length) return;
    if (r.kind === "catSummary") out.push(ri);
    else {
      const row = c.rows[r.catRow];
      if (row && row.series.some((i) => hit.includes(i))) out.push(ri);
    }
  });
  return out;
}

const sameKey = (a: MetricKey, b: MetricKey) => a.metricIndex === b.metricIndex && a.subIndex === b.subIndex;

/** Metric of row `ri` for a click: a metric lane, or the series of a `metricSeries` category's lane row (`series`:
 *  the stacked band under the cursor, -1 when unknown, e.g. in the gutter of a stacked row). Null for other rows. */
export function metricTargetOf(
  ri: number,
  rows: readonly Row[],
  laneKeys: readonly MetricKey[],
  cats: CategoryScene | null,
  series = -1,
): MetricRowTarget | null {
  const r = rows[ri];
  if (!r || !r.visible || r.h <= 0) return null;
  if (r.kind === "lane") return laneKeys[r.lane] ? { kind: "lane", key: laneKeys[r.lane] } : null;
  if (r.kind !== "catLane" || !cats) return null;
  const c = cats.cats[r.cat];
  const row = c?.rows[r.catRow];
  if (!c || !c.metricSeries || !row) return null;
  const si = row.series.length === 1 ? row.series[0] : row.series.includes(series) ? series : -1;
  return si >= 0 && c.series[si] ? { kind: "series", category: c.id, key: c.series[si].key } : null;
}

/** Rows showing the active metric: matching metric lanes, and the lane rows of `metricSeries` categories that show
 *  the series (a collapsed category: its summary strip). */
export function activeMetricRows(active: ActiveMetric | null, rows: readonly Row[], laneKeys: readonly MetricKey[], cats: CategoryScene | null): number[] {
  if (!active || (!active.laneKey && !active.seriesKey)) return [];
  const out: number[] = [];
  const shownLane = new Set<number>();
  rows.forEach((r, ri) => {
    if (!r.visible || r.h <= 0) return;
    if (r.kind === "lane") {
      const k = laneKeys[r.lane];
      if (active.laneKey && k && sameKey(k, active.laneKey)) out.push(ri);
      return;
    }
    if (r.kind !== "catLane" || !cats || !active.seriesKey) return;
    const c = cats.cats[r.cat];
    const row = c?.rows[r.catRow];
    if (c?.metricSeries && row && row.series.some((i) => c.series[i]?.key === active.seriesKey)) {
      out.push(ri);
      shownLane.add(r.cat);
    }
  });
  if (cats && active.seriesKey)
    rows.forEach((r, ri) => {
      if (r.kind !== "catSummary" || !r.visible || r.h <= 0 || shownLane.has(r.cat)) return;
      const c = cats.cats[r.cat];
      if (!c?.metricSeries || !c.series.some((x) => x.key === active.seriesKey)) return;
      // collapsed: no lane row of this category is visible
      if (!rows.some((x) => x.kind === "catLane" && x.cat === r.cat && x.visible && x.h > 0)) out.push(ri);
    });
  return out.sort((a, b) => a - b);
}
