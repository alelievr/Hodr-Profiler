// GPU idle gaps and GPU activity outside the captured app (docs/GPU_IDLE_AND_ATOMICS.md): the timeline's
// "GPU outside app" row (bursts by place, preemption marks), the hatched idle gaps on the queue rows, their hit
// tests and tooltips, and the idle totals of a time range (the stats panel and the Selection block). Pure (no DOM),
// node-testable. Mirrors model::activity (the backend computes the gaps and bursts; this only indexes them).

import { BURST_PLACE, CPU_SIDE_NOTE, ENGINE_SHORT, GAP_KIND, type ActivityStats, type GpuActivityCols } from "../api/types.ts";
import { GROUP_GAP, type Row } from "./model.ts";
import { buildSpanIndex, hitTest, lowerBound, upperBound, type SpanIndex } from "./spans.ts";
import { formatDuration } from "./ticks.ts";

/** Height of the "GPU outside app" row, CSS px: bursts on top, preemption marks at the bottom. */
export const ACTIVITY_ROW_H = 22;
/** Burst lane and preemption lane, CSS px from the row top: [y, h]. */
export const ACTIVITY_BURST_Y: [number, number] = [3, 11];
export const ACTIVITY_PREEMPT_Y: [number, number] = [16, 4];
/** Colours: the app's own bursts (in a submit / at its boundary) muted, elsewhere orange, periodic red, preemption magenta. */
export const ACTIVITY_COLORS = {
  inSubmit: "#5b6b82",
  boundary: "#7f93b3",
  elsewhere: "#f0a03c",
  periodic: "#ff5a4f",
  preempt: "#e05bd6",
  gapHatch: "rgba(150,160,180,0.42)",
  outlier: "#ff7a45",
} as const;

export interface ActivityScene {
  stats: ActivityStats;
  notes: string[];
  /** Gaps, sorted by start (the backend sorts them). */
  gapStart: Float64Array;
  gapEnd: Float64Array;
  gapKind: Uint8Array;
  gapOutlier: Uint8Array;
  gapPrev: Float64Array;
  gapNext: Float64Array;
  gapActive: Float64Array;
  gapIndex: SpanIndex;
  /** Outlier gap ids (sorted by start): drawn at every zoom. */
  outliers: Uint32Array;
  burstStart: Float64Array;
  burstEnd: Float64Array;
  burstPlace: Uint8Array;
  burstPeriodic: Uint8Array;
  burstEngines: Uint32Array;
  burstPeak: Float64Array;
  burstEdge: Float64Array;
  burstIndex: SpanIndex;
  preemptStart: Float64Array;
  preemptEnd: Float64Array;
  preemptAction: Uint32Array;
  preemptIndex: SpanIndex;
}

const iota = (n: number) => Uint32Array.from({ length: n }, (_, i) => i);

/** Index the backend's columns (once per trace / refresh). */
export function buildActivityScene(c: GpuActivityCols | null | undefined): ActivityScene | null {
  if (!c) return null;
  const gapStart = Float64Array.from(c.gapStart);
  const gapEnd = Float64Array.from(c.gapEnd);
  const burstStart = Float64Array.from(c.burstStart);
  const burstEnd = Float64Array.from(c.burstEnd);
  const preemptStart = Float64Array.from(c.preemptStart);
  const preemptEnd = Float64Array.from(c.preemptEnd);
  const gapOutlier = Uint8Array.from(c.gapOutlier);
  const out: number[] = [];
  for (let i = 0; i < gapOutlier.length; i++) if (gapOutlier[i]) out.push(i);
  return {
    stats: c.stats,
    notes: c.notes,
    gapStart,
    gapEnd,
    gapKind: Uint8Array.from(c.gapKind),
    gapOutlier,
    gapPrev: Float64Array.from(c.gapPrev),
    gapNext: Float64Array.from(c.gapNext),
    gapActive: Float64Array.from(c.gapActiveNs),
    gapIndex: buildSpanIndex(iota(gapStart.length), (i) => gapStart[i], (i) => gapEnd[i]),
    outliers: Uint32Array.from(out),
    burstStart,
    burstEnd,
    burstPlace: Uint8Array.from(c.burstPlace),
    burstPeriodic: Uint8Array.from(c.burstPeriodic),
    burstEngines: Uint32Array.from(c.burstEngines),
    burstPeak: Float64Array.from(c.burstPeak),
    burstEdge: Float64Array.from(c.burstEdgeNs),
    burstIndex: buildSpanIndex(iota(burstStart.length), (i) => burstStart[i], (i) => burstEnd[i]),
    preemptStart,
    preemptEnd,
    preemptAction: Uint32Array.from(c.preemptAction),
    preemptIndex: buildSpanIndex(iota(preemptStart.length), (i) => preemptStart[i], (i) => preemptEnd[i]),
  };
}

/** The row slot laid out below `bottom`: a group gap above it. */
export function activityRow(bottom: number): Row {
  return {
    kind: "activity",
    y: bottom + GROUP_GAP,
    h: ACTIVITY_ROW_H,
    label: "GPU outside app",
    queueRow: -1,
    depth: -1,
    lane: -1,
    groupStart: true,
    rangeKind: -1,
    blockStart: false,
    visible: true,
    cat: -1,
    catRow: -1,
  };
}

/** Colour of burst `i`. */
export function burstColor(sc: ActivityScene, i: number): string {
  if (sc.burstPeriodic[i]) return ACTIVITY_COLORS.periodic;
  const p = sc.burstPlace[i];
  return p === BURST_PLACE.elsewhere ? ACTIVITY_COLORS.elsewhere : p === BURST_PLACE.boundary ? ACTIVITY_COLORS.boundary : ACTIVITY_COLORS.inSubmit;
}

/** What is under the cursor in the activity row: `yIn` = CSS px from the row top. Burst lane first, then the preemption lane. */
export function activityAt(sc: ActivityScene, t: number, tol: number, yIn: number): { kind: "burst" | "preempt"; id: number } | null {
  const lower = yIn >= ACTIVITY_PREEMPT_Y[0] - 1;
  const tryBurst = () => {
    const p = hitTest(sc.burstIndex, t, tol);
    return p >= 0 ? { kind: "burst" as const, id: sc.burstIndex.ids[p] } : null;
  };
  const tryPre = () => {
    const p = hitTest(sc.preemptIndex, t, tol);
    return p >= 0 ? { kind: "preempt" as const, id: sc.preemptIndex.ids[p] } : null;
  };
  return lower ? (tryPre() ?? tryBurst()) : (tryBurst() ?? tryPre());
}

/** The idle gap containing t (no tolerance: gaps sit between actions, which win the hit test), or -1. */
export function gapAt(sc: ActivityScene, t: number): number {
  const i = upperBound(sc.gapStart, t) - 1;
  return i >= 0 && t < sc.gapEnd[i] ? i : -1;
}

/** Engine short names of a mask. */
export function engineNames(mask: number): string[] {
  return ENGINE_SHORT.filter((_, i) => (mask & (1 << i)) !== 0);
}

const placeText = (p: number): string =>
  p === BURST_PLACE.inSubmit ? "inside a submit, between the app's actions" : p === BURST_PLACE.boundary ? "at the app's submit boundary" : "away from the app's submits";

/** Bursts and idle spans inside actions come from the PM engine-activity samples (docs/ALL_METRICS.md "Nsight-exact
 *  values": sample-defined things are labelled; the gaps themselves are exact timing from the trace). */
export const SAMPLE_DEFINED_NOTE = "sample-defined: from the PM engine-activity samples (edges at sample resolution)";

/** Tooltip lines of a burst: [title, …details]. */
export function burstTip(sc: ActivityScene, i: number): string[] {
  const d = sc.burstEnd[i] - sc.burstStart[i];
  const p = sc.burstPlace[i];
  const lines = [`GPU activity outside the app's actions · ${formatDuration(d)}`];
  const edge = sc.burstEdge[i];
  lines.push(`${placeText(p)}${edge >= 0 && p !== BURST_PLACE.inSubmit ? ` (${formatDuration(edge)} from a submit edge)` : ""}`);
  lines.push(`engines: ${engineNames(sc.burstEngines[i]).join(", ") || "–"} · peak ${sc.burstPeak[i].toFixed(1)}% of peak`);
  const st = sc.stats;
  if (sc.burstPeriodic[i] && st.periodNs) lines.push(`periodic: repeats every ${formatDuration(st.periodNs)} (${(1e9 / st.periodNs).toFixed(0)} Hz), like a compositor or another process at the display refresh`);
  else if (p === BURST_PLACE.elsewhere) lines.push("not periodic: not a display-refresh pattern");
  else lines.push("the app's own front-end / synchronisation work, not another process");
  lines.push(
    `trace: ${st.bursts} bursts (${st.burstsInSubmit} in submits, ${st.burstsBoundary} at submit boundaries, ${st.burstsElsewhere} elsewhere${st.burstsPeriodic ? `, ${st.burstsPeriodic} periodic` : ""}), longest ${formatDuration(st.longestBurstNs)}`,
  );
  lines.push(SAMPLE_DEFINED_NOTE);
  return lines;
}

/** Tooltip lines of a preemption span. */
export function preemptTip(sc: ActivityScene, i: number, actionName: string): string[] {
  const n = Math.max(1, Math.round((sc.preemptEnd[i] - sc.preemptStart[i]) / 6100));
  return [
    `Every engine idle inside ${actionName} · ${formatDuration(sc.preemptEnd[i] - sc.preemptStart[i])}`,
    `≈ ${n} PM sample${n === 1 ? "" : "s"} inside a draw / dispatch with no engine in flight: preemption or a stall outside the app`,
    `trace: ${sc.stats.samplesInsideIdle} of ${sc.stats.samplesInside} samples inside draws / dispatches idle`,
    SAMPLE_DEFINED_NOTE,
  ];
}

/** Tooltip lines of an idle gap. `name(kind, id)` names the submit (queue-range id) or action around it. */
export function gapTip(sc: ActivityScene, i: number, name: (what: "submit" | "action", id: number) => string): string[] {
  const d = sc.gapEnd[i] - sc.gapStart[i];
  const k = sc.gapKind[i];
  const med = sc.stats.medianGapNs;
  const kind = k === GAP_KIND.insideSubmit ? "inside a submit (no action running)" : k === GAP_KIND.betweenSubmits ? "between submits" : "between actions";
  const lines = [`GPU idle ${kind} · ${formatDuration(d)}`];
  if (med && med > 0) {
    const x = d / med;
    lines.push(
      sc.gapOutlier[i]
        ? `OUTLIER: ${x.toFixed(1)}× the median gap between submits (${formatDuration(med)}; flagged above ${formatDuration(sc.stats.outlierThresholdNs ?? 3 * med)})`
        : `${x.toFixed(2)}× the median gap between submits (${formatDuration(med)})`,
    );
  }
  const what = k === GAP_KIND.betweenSubmits ? "submit" : "action";
  const prev = sc.gapPrev[i];
  const next = sc.gapNext[i];
  const parts: string[] = [];
  if (prev >= 0) parts.push(`after ${name(what, prev)}`);
  if (next >= 0) parts.push(`before ${name(what, next)}`);
  if (parts.length) lines.push(parts.join(" · "));
  const act = sc.gapActive[i];
  lines.push(act > 0 ? `GPU-wide engine activity inside: ${formatDuration(act)} (see "GPU outside app"; from PM samples)` : "no GPU-wide engine activity inside (PM samples)");
  lines.push(CPU_SIDE_NOTE);
  return lines;
}

/** GPU idle over [t0, t1) (mirrors model::idle_summary): time clipped to the range, gaps / bursts overlapping it. */
export interface IdleTotals {
  spanNs: number;
  betweenNs: number;
  betweenCount: number;
  insideNs: number;
  insideCount: number;
  /** Longest gap overlapping the range (whole gap): its id, or -1. */
  longest: number;
  outliers: number[];
  bursts: number;
  burstsElsewhere: number;
  burstsPeriodic: number;
  burstNs: number;
  preemptSpans: number;
}

export function idleTotals(sc: ActivityScene, t0: number, t1: number): IdleTotals {
  const r: IdleTotals = { spanNs: Math.max(0, t1 - t0), betweenNs: 0, betweenCount: 0, insideNs: 0, insideCount: 0, longest: -1, outliers: [], bursts: 0, burstsElsewhere: 0, burstsPeriodic: 0, burstNs: 0, preemptSpans: 0 };
  const clip = (a: number, b: number) => Math.max(0, Math.min(b, t1) - Math.max(a, t0));
  // gaps are disjoint and sorted: the first one ending after t0
  for (let i = upperBound(sc.gapEnd, t0); i < sc.gapStart.length && sc.gapStart[i] < t1; i++) {
    const d = clip(sc.gapStart[i], sc.gapEnd[i]);
    if (d <= 0) continue;
    if (sc.gapKind[i] === GAP_KIND.insideSubmit) {
      r.insideNs += d;
      r.insideCount++;
    } else {
      r.betweenNs += d;
      r.betweenCount++;
    }
    if (r.longest < 0 || sc.gapEnd[i] - sc.gapStart[i] > sc.gapEnd[r.longest] - sc.gapStart[r.longest]) r.longest = i;
    if (sc.gapOutlier[i]) r.outliers.push(i);
  }
  r.outliers.sort((a, b) => sc.gapEnd[b] - sc.gapStart[b] - (sc.gapEnd[a] - sc.gapStart[a]));
  for (let i = upperBound(sc.burstEnd, t0); i < sc.burstStart.length && sc.burstStart[i] < t1; i++) {
    const d = clip(sc.burstStart[i], sc.burstEnd[i]);
    if (d <= 0) continue;
    r.bursts++;
    r.burstNs += d;
    if (sc.burstPlace[i] === BURST_PLACE.elsewhere) r.burstsElsewhere++;
    if (sc.burstPeriodic[i]) r.burstsPeriodic++;
  }
  const p0 = lowerBound(sc.preemptEnd, t0 + 1e-9);
  for (let i = p0; i < sc.preemptStart.length && sc.preemptStart[i] < t1; i++) if (sc.preemptEnd[i] > t0) r.preemptSpans++;
  return r;
}
