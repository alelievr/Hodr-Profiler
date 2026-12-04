// Hit testing against the laid-out rows (pure, node-testable).

import { HEADER_W, framePosAt, markerKey, rangeKey, rowAt, type Row, type TimelineModel } from "./model.ts";
import { hitTest } from "./spans.ts";
import { bucketMeans, categoryGaps, envBucketAt, envSeries, heatOf, stackSeriesAt, type CategoryScene, type HeatResult } from "./categories.ts";
import { CAT_Y } from "./instances.ts";
import { annotationAt, type AnnotationScene } from "./annotations.ts";
import { activityAt, gapAt, type ActivityScene } from "./activity.ts";

export type HoverKind = "action" | "marker" | "frame" | "context" | "range" | "category" | "stallBar" | "annotation" | "burst" | "preempt" | "gap";
export interface HoverTarget {
  kind: HoverKind;
  /** action id, marker position in data.markers, sorted frame position, context position, range id, category
   *  index (category), stall-bar record index (stallBar), annotation span id (annotation), or the burst / preemption
   *  span / idle gap index of the activity scene (burst, preempt, gap) */
  id: number;
  /** category / stallBar: the row slot hovered. */
  row?: number;
}

/**
 * What lies at content y (CSS px, scroll applied) and time t, with a time tolerance tol (ns).
 * `row` is the row index hit (-1 = gap / outside), whatever the target.
 */
export function hitAt(
  m: TimelineModel,
  rows: Row[],
  y: number,
  t: number,
  tol: number,
  cats?: CategoryScene | null,
  ann?: AnnotationScene | null,
  act?: ActivityScene | null,
): { row: number; target: HoverTarget | null } {
  const ri = rowAt(rows, y);
  if (ri < 0) return { row: -1, target: null };
  const r = rows[ri];
  if (!r.visible || r.h <= 0) return { row: -1, target: null };
  let target: HoverTarget | null = null;
  if (r.kind === "actions") {
    const idx = m.actionIndex.get(r.queueRow);
    const pos = idx ? hitTest(idx, t, tol) : -1;
    if (idx && pos >= 0) target = { kind: "action", id: idx.ids[pos] };
    else if (act) {
      // between actions: the idle gap there (hatched)
      const g = gapAt(act, t);
      if (g >= 0) target = { kind: "gap", id: g, row: ri };
    }
  } else if (r.kind === "activity") {
    const a = act ? activityAt(act, t, tol, y - r.y) : null;
    if (a) target = { kind: a.kind, id: a.id, row: ri };
  } else if (r.rangeKind >= 0) {
    const idx = m.rangeIndex.get(rangeKey(r.queueRow, r.rangeKind));
    const pos = idx ? hitTest(idx, t, tol) : -1;
    if (idx && pos >= 0) target = { kind: "range", id: idx.ids[pos] };
  } else if (r.kind === "markers") {
    const idx = m.markerIndex.get(markerKey(r.queueRow, r.depth));
    const pos = idx ? hitTest(idx, t, tol) : -1;
    if (idx && pos >= 0) target = { kind: "marker", id: idx.ids[pos] };
  } else if (r.kind === "frames") {
    const pos = framePosAt(m, t);
    if (pos >= 0) target = { kind: "frame", id: pos };
  } else if (r.kind === "catSummary" || r.kind === "catLane") {
    const c = cats?.cats[r.cat];
    if (c && c.kind === "actionBars") {
      const b = cats?.bars;
      const pos = b ? hitTest(b.index, t, tol) : -1;
      target = b && pos >= 0 ? { kind: "stallBar", id: b.index.ids[pos], row: ri } : { kind: "category", id: r.cat, row: ri };
    } else if (c) target = { kind: "category", id: r.cat, row: ri };
  } else if (r.kind === "annotations") {
    const sp = ann ? annotationAt(ann, t, tol, y - r.y, r.h) : -1;
    if (sp >= 0) target = { kind: "annotation", id: sp, row: ri };
  } else if (r.kind === "context") {
    let best = -1;
    m.contexts.forEach((c, i) => {
      if (t >= c.start - tol && t <= c.end + tol && (best < 0 || !c.target)) best = i;
    });
    if (best >= 0) target = { kind: "context", id: best };
  }
  return { row: ri, target };
}

/**
 * Series of a category under the cursor: row `ri` (a category row), `yIn` = CSS px from the row's top, time t.
 * Stacked rows (and a "row" summary drawing one): the band containing yIn; argmax / max strips: the winning
 * series of the bucket; "lines" rows and outside the data (not analysed, not loaded): -1.
 */
export function categorySeriesAt(cats: CategoryScene, rows: readonly Row[], ri: number, yIn: number, t: number): number {
  const r = rows[ri];
  if (!r || r.h <= 0 || (r.kind !== "catSummary" && r.kind !== "catLane")) return -1;
  const cat = cats.cats[r.cat];
  const env = cats.data[r.cat];
  if (!cat || !env || cat.kind === "actionBars" || categoryGaps(cats, r.cat).some(([a, b]) => t >= a && t < b)) return -1;
  const b = envBucketAt(env, t);
  if (b < 0) return -1;
  const S = envSeries(env);
  const means = new Float64Array(Math.max(S, cat.series.length)).fill(NaN);
  bucketMeans(env, S, b, means);
  const sm = cat.summary;
  const row = r.kind === "catLane" ? cat.rows[r.catRow] : sm.kind === "row" ? cat.rows[sm.row] : undefined;
  if (r.kind === "catSummary" && !row) {
    const h: HeatResult = { series: -1, value: 0 };
    return heatOf(means, cat, h).series;
  }
  if (!row || row.kind !== "stacked") return -1;
  const yr = r.kind === "catSummary" ? CAT_Y.strip : CAT_Y.stack;
  const frac = (yr[1] * r.h - yIn) / ((yr[1] - yr[0]) * r.h);
  return stackSeriesAt(means, row.series, row.normalize, row.maxValue, frac);
}

/** Actions containing t, one per queue (display order), as [queueRow, actionId]. */
export function actionsAt(m: TimelineModel, t: number): [number, number][] {
  const out: [number, number][] = [];
  for (const q of m.queueRows) {
    const idx = m.actionIndex.get(q);
    const pos = idx ? hitTest(idx, t, 0) : -1;
    if (idx && pos >= 0 && idx.start[pos] <= t && idx.end[pos] >= t) out.push([q, idx.ids[pos]]);
  }
  return out;
}

/** The action containing t on the first queue that has one, or null. */
export function actionAt(m: TimelineModel, t: number): number | null {
  const a = actionsAt(m, t);
  return a.length ? a[0][1] : null;
}

/** Plain drag selects the exact time range under the cursor; shift- or alt-drag pans (view + row scroll). A drag
 *  starting in the row gutter (x < HEADER_W, CSS px) pans too. */
export function dragModeOf(e: { shiftKey: boolean; altKey: boolean }, x: number): "pan" | "select" {
  return e.shiftKey || e.altKey || x < HEADER_W ? "pan" : "select";
}

/** Edge of the selected range grabbed at x (CSS px; xa / xb its start / end x): 0 = start, 1 = end, -1 = none. Within
 *  `tol` px of an edge; when both are that close (a narrow range), the nearer one, the end on a tie (so a zero-width
 *  range still grows to the right). Only in the plot (x ≥ HEADER_W). */
export function selectionEdgeAt(x: number, xa: number, xb: number, tol: number): 0 | 1 | -1 {
  if (x < HEADER_W) return -1;
  const da = Math.abs(x - xa);
  const db = Math.abs(x - xb);
  if (da > tol && db > tol) return -1;
  return db <= da ? 1 : 0;
}

/**
 * Exact time span [t0, t1] (ns) of a hit target that is a timed item: an action (or the action of a stall bar), a
 * queue range (pipeline, submit, barrier…), a debug marker, a frame, a context, an annotation span, an idle gap, a
 * burst or a preemption. null for targets without a span of their own (category bands) or a zero-length span.
 */
export function targetSpan(
  m: TimelineModel,
  h: HoverTarget,
  cats?: CategoryScene | null,
  ann?: AnnotationScene | null,
  act?: ActivityScene | null,
): [number, number] | null {
  let s: [number, number] | null = null;
  const a = m.actions;
  switch (h.kind) {
    case "action":
      if (h.id >= 0 && h.id < a.count) s = [a.start[h.id], a.end[h.id]];
      break;
    case "stallBar": {
      const id = cats?.bars ? cats.bars.actionId[h.id] : -1;
      if (id !== undefined && id >= 0 && id < a.count) s = [a.start[id], a.end[id]];
      break;
    }
    case "range":
      if (h.id >= 0 && h.id < m.ranges.count) s = [m.ranges.start[h.id], m.ranges.end[h.id]];
      break;
    case "marker": {
      const mk = m.data.markers[h.id];
      if (mk) s = [mk.startNs, mk.endNs];
      break;
    }
    case "frame":
      if (h.id >= 0 && h.id < m.frameStart.length) s = [m.frameStart[h.id], m.frameEnd[h.id]];
      break;
    case "context": {
      const c = m.contexts[h.id];
      if (c) s = [c.start, c.end];
      break;
    }
    case "annotation":
      if (ann && h.id >= 0 && h.id < ann.start.length) s = [ann.start[h.id], ann.end[h.id]];
      break;
    case "gap":
      if (act && h.id >= 0 && h.id < act.gapStart.length) s = [act.gapStart[h.id], act.gapEnd[h.id]];
      break;
    case "burst":
      if (act && h.id >= 0 && h.id < act.burstStart.length) s = [act.burstStart[h.id], act.burstEnd[h.id]];
      break;
    case "preempt":
      if (act && h.id >= 0 && h.id < act.preemptStart.length) s = [act.preemptStart[h.id], act.preemptEnd[h.id]];
      break;
    default:
      return null;
  }
  return s && Number.isFinite(s[0]) && Number.isFinite(s[1]) && s[1] > s[0] ? s : null;
}
