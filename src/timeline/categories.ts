// SM breakdown categories (pure, node-testable): resolve CategoryDef[] into rows, lay out the category row slots
// for a mode map, read the packed multi-series envelopes (stacking, argmax / max heat), and unpack + index the
// per-action stall-sample bars. Both scene backends and the overlay use these.
//
// Row slots: per category, one summary strip slot then one slot per expanded row. Slots never change with the
// modes (GPU draws refer to slots); hidden slots get h = 0, exactly like toggled-off queue sub-rows.

import type { ActionStallBars, CategoryDef, CategoryEnvelope, CategoryKind, CategoryMode, CategoryRow, ViewRange } from "./types.ts";
import { GROUP_GAP, type ActionArrays, type Row } from "./model.ts";
import { buildSpanIndex, type SpanIndex } from "./spans.ts";
import { LANE_COLORS, packRGBA, type RGB } from "./color.ts";

/** Natural heights, CSS px. */
export const CAT_ROW_H = { summary: 18, lines: 40, stacked: 64, bars: 44 } as const;
/** Gap between two visible categories, CSS px (GROUP_GAP above the first one). */
export const CAT_GAP = 4;
/** Bars with fewer samples are low-confidence (hatched). */
export const LOW_SAMPLES = 200;
/** Flags bit 0 of a stall-bar record. */
export const BAR_MIXED = 1;

export interface ResolvedSeries {
  key: string;
  name: string;
  unit: string;
  maxValue: number;
  /** 1 / maxValue (1 when maxValue ≤ 0). */
  inv: number;
  rgb: RGB;
  /** rgba8, opaque. */
  u32: number;
  /** Dim tooltip line ("" = none). */
  detail: string;
  /** Second tooltip value (value × factor, unit), or null. */
  alt: { factor: number; unit: string } | null;
  /** Measured pipe peak (value × perValue = instructions per cycle per SM), or null. */
  ipc: { perValue: number; peak: number } | null;
}

export type ResolvedRowKind = "lines" | "stacked" | "bars";

export interface ResolvedRow {
  kind: ResolvedRowKind;
  name: string;
  /** Indices into the category's series (empty for bars). */
  series: number[];
  normalize: boolean;
  /** Axis maximum (stacked: of the sum; ignored when normalised). */
  maxValue: number;
  unit: string;
  /** Natural height, CSS px. */
  height: number;
}

export type SummaryKind = "argmax" | "max" | "row" | "bars";

export interface ResolvedSummary {
  kind: SummaryKind;
  /** Series considered by argmax / max. */
  series: number[];
  /** Row drawn at strip height for kind "row", else -1. */
  row: number;
  /** argmax: intensity = share of the summed series instead of value / maxValue. */
  normalize: boolean;
  /** argmax: intensity = sum of the series' means / totalMax when > 0 (overrides normalize). */
  totalMax: number;
}

export interface ResolvedCategory {
  id: string;
  name: string;
  kind: CategoryKind;
  index: number;
  series: ResolvedSeries[];
  rows: ResolvedRow[];
  summary: ResolvedSummary;
  defaultMode: CategoryMode;
  selectable: boolean;
  /** Series are metrics (CategoryDef.metricSeries). */
  metricSeries: boolean;
  tipPresentOnly: boolean;
  tipTotal: string;
  /** Category id whose present series the tooltip lists too ("" = none). */
  residentsFrom: string;
  /** Greyed spans come from the envelope's `loaded` spans (label `gapLabel`), not the analysed windows. */
  ownCoverage: boolean;
  /** Label of the greyed spans ("not analysed", or CategoryDef.gapLabel). */
  gapLabel: string;
}

/** "#rgb", "#rrggbb", "#rrggbbaa" (alpha ignored) or "rgb(r, g, b)" → 0..1 RGB, else null. */
export function parseColor(s: string | undefined | null): RGB | null {
  if (!s) return null;
  const t = s.trim();
  if (t[0] === "#") {
    const h = t.slice(1);
    if (/^[0-9a-f]{3}$/i.test(h)) return [0, 1, 2].map((i) => parseInt(h[i] + h[i], 16) / 255) as RGB;
    if (/^[0-9a-f]{6}([0-9a-f]{2})?$/i.test(h)) return [0, 2, 4].map((i) => parseInt(h.slice(i, i + 2), 16) / 255) as RGB;
    return null;
  }
  const m = /^rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)/i.exec(t);
  return m ? [Number(m[1]) / 255, Number(m[2]) / 255, Number(m[3]) / 255] : null;
}

/** Extra palette after LANE_COLORS for categories with many series. */
const MORE_COLORS: RGB[] = [
  [0.55, 0.8, 0.65],
  [0.98, 0.62, 0.45],
  [0.6, 0.7, 0.85],
  [0.8, 0.65, 0.5],
  [0.7, 0.45, 0.75],
  [0.45, 0.6, 0.55],
  [0.85, 0.8, 0.7],
  [0.6, 0.6, 0.6],
];
export const CATEGORY_PALETTE: RGB[] = [...LANE_COLORS, ...MORE_COLORS];

const rangeIdx = (n: number) => Array.from({ length: n }, (_, i) => i);

/** Resolve definitions (defaults, colours, rows, summary). Invalid series indices are dropped. */
export function resolveCategories(defs: readonly CategoryDef[] | null | undefined): ResolvedCategory[] {
  if (!defs) return [];
  return defs.map((d, index) => {
    const series: ResolvedSeries[] = (d.kind === "actionBars" ? [] : d.series).map((s, i) => {
      const rgb = parseColor(s.color) ?? CATEGORY_PALETTE[i % CATEGORY_PALETTE.length];
      const maxValue = s.maxValue > 0 && isFinite(s.maxValue) ? s.maxValue : 1;
      const alt = s.alt && s.alt.factor > 0 && isFinite(s.alt.factor) ? { factor: s.alt.factor, unit: s.alt.unit ?? "" } : null;
      const ipc = s.ipc && s.ipc.peak > 0 && isFinite(s.ipc.perValue) ? { perValue: s.ipc.perValue, peak: s.ipc.peak } : null;
      return { key: s.key, name: s.name, unit: s.unit ?? "", maxValue, inv: 1 / maxValue, rgb, u32: packRGBA(rgb[0], rgb[1], rgb[2], 1), detail: s.detail ?? "", alt, ipc };
    });
    const valid = (l: number[] | undefined) => (l ?? []).filter((i) => Number.isInteger(i) && i >= 0 && i < series.length);
    const norm = !!d.normalize;
    let rows: ResolvedRow[];
    if (d.kind === "actionBars") {
      rows = [{ kind: "bars", name: d.name, series: [], normalize: true, maxValue: 1, unit: "%", height: CAT_ROW_H.bars }];
    } else {
      const src: CategoryRow[] =
        d.rows && d.rows.length
          ? d.rows
          : d.kind === "stacked"
            ? [{ kind: "stacked" as const, name: d.name, series: rangeIdx(series.length) }]
            : series.map((s, i) => ({ kind: "lines" as const, name: s.name, series: [i] }));
      rows = src
        .map((r) => {
          const sr = valid(r.series);
          const normalize = r.kind === "stacked" && (r.normalize ?? norm);
          const maxes = sr.map((i) => series[i].maxValue);
          const maxValue =
            r.maxValue !== undefined && r.maxValue > 0
              ? r.maxValue
              : r.kind === "stacked"
                ? maxes.reduce((a, b) => a + b, 0) || 1
                : Math.max(1e-30, ...maxes);
          const unit = r.unit ?? (normalize ? "%" : (sr.length ? series[sr[0]].unit : ""));
          return { kind: r.kind, name: r.name, series: sr, normalize, maxValue: normalize ? 1 : maxValue, unit, height: r.kind === "stacked" ? CAT_ROW_H.stacked : CAT_ROW_H.lines };
        })
        .filter((r) => r.series.length > 0);
    }
    let summary: ResolvedSummary;
    const sm = d.summary;
    if (d.kind === "actionBars") summary = { kind: "bars", series: [], row: 0, normalize: true, totalMax: 0 };
    else if (sm && sm.kind === "row" && sm.row >= 0 && sm.row < rows.length)
      summary = { kind: "row", series: rows[sm.row].series, row: sm.row, normalize: rows[sm.row].normalize, totalMax: 0 };
    else {
      const kind = sm && sm.kind === "max" ? "max" : "argmax";
      const sel = sm && sm.kind !== "row" && sm.series ? valid(sm.series) : rangeIdx(series.length);
      const tm = sm && sm.kind === "argmax" && sm.totalMax !== undefined && sm.totalMax > 0 && isFinite(sm.totalMax) ? sm.totalMax : 0;
      summary = { kind, series: sel.length ? sel : rangeIdx(series.length), row: -1, normalize: kind === "argmax" && norm && tm === 0, totalMax: tm };
    }
    return {
      id: d.id,
      name: d.name,
      kind: d.kind,
      index,
      series,
      rows,
      summary,
      defaultMode: d.defaultMode ?? "collapsed",
      selectable: !!d.selectable && d.kind !== "actionBars",
      metricSeries: !!d.metricSeries && d.kind !== "actionBars",
      tipPresentOnly: !!d.tipPresentOnly,
      tipTotal: d.tipTotal ?? "Total",
      residentsFrom: d.residentsFrom ?? "",
      ownCoverage: !!d.gapLabel,
      gapLabel: d.gapLabel || "not analysed",
    };
  });
}

/** Mode per category index: the explicit map, else the category default. */
export function resolveModes(cats: readonly ResolvedCategory[], modes: Record<string, CategoryMode> | null | undefined): CategoryMode[] {
  return cats.map((c) => {
    const m = modes?.[c.id];
    return m === "hidden" || m === "collapsed" || m === "expanded" ? m : c.defaultMode;
  });
}

/** Header click: collapsed ↔ expanded (a hidden category has no header). */
export function toggledMode(m: CategoryMode): CategoryMode {
  return m === "expanded" ? "collapsed" : "expanded";
}

/** Row slots for the categories (summary, then expanded rows, per category), all at y = 0. */
export function buildCategorySlots(cats: readonly ResolvedCategory[]): Row[] {
  const base = { y: 0, queueRow: -1, depth: -1, lane: -1, rangeKind: -1, blockStart: false, visible: true, groupStart: false };
  const out: Row[] = [];
  for (const c of cats) {
    out.push({ ...base, kind: "catSummary", h: CAT_ROW_H.summary, label: c.name, cat: c.index, catRow: -1, blockStart: true });
    c.rows.forEach((r, i) => out.push({ ...base, kind: "catLane", h: r.height, label: r.name, cat: c.index, catRow: i }));
  }
  return out;
}

/**
 * Lay out category slots below startY (the end of the rows above) for a mode per category: same slots in the
 * same order; hidden rows get h = 0 and visible = false; y never decreases, so rowAt never returns a hidden row.
 */
export function layoutCategoryRows(slots: readonly Row[], cats: readonly ResolvedCategory[], modes: readonly CategoryMode[], startY: number): Row[] {
  let y = startY;
  let first = true;
  return slots.map((s) => {
    const mode = modes[s.cat] ?? "collapsed";
    const visible = mode !== "hidden" && (s.catRow < 0 || mode === "expanded");
    if (visible && s.catRow < 0) {
      y += first ? GROUP_GAP : CAT_GAP;
      first = false;
    }
    const h = !visible ? 0 : s.catRow < 0 ? CAT_ROW_H.summary : (cats[s.cat]?.rows[s.catRow]?.height ?? CAT_ROW_H.lines);
    const r: Row = { ...s, y, h, visible, groupStart: visible && s.catRow < 0 };
    y += h;
    return r;
  });
}

// ------------------------------------------------------------------------------------------- envelopes

/** Series count of an envelope for a category (S in the packed layout). */
export function envSeries(env: CategoryEnvelope): number {
  return env.buckets > 0 ? Math.floor(env.data.length / (env.buckets * 3)) : 0;
}

export function bucketDur(env: CategoryEnvelope): number {
  return env.buckets > 0 ? (env.t1 - env.t0) / env.buckets : 0;
}

/** Bucket containing t, or -1. */
export function envBucketAt(env: CategoryEnvelope, t: number): number {
  const d = bucketDur(env);
  if (!(d > 0) || t < env.t0 || t >= env.t1) return -1;
  return Math.min(env.buckets - 1, Math.floor((t - env.t0) / d));
}

/** k: 0 = min, 1 = mean, 2 = max. NaN when missing. */
export function envValue(env: CategoryEnvelope, S: number, b: number, s: number, k: 0 | 1 | 2): number {
  if (b < 0 || b >= env.buckets || s < 0 || s >= S) return NaN;
  const v = env.data[(b * S + s) * 3 + k];
  return v === undefined ? NaN : v;
}

/**
 * Stack of `series` from per-series means (indexable by series index). out[k] = top of the k-th series as a
 * fraction of the axis (out.length ≥ series.length); missing values count as 0. Normalised: fractions of the
 * total; else value / maxValue, clamped to 1. Returns the raw total (NaN when every value is missing).
 */
export function stackMeans(means: ArrayLike<number>, series: readonly number[], normalize: boolean, maxValue: number, out: Float64Array | number[]): number {
  let total = 0;
  let any = false;
  for (const s of series) {
    const v = means[s];
    if (v === v && v > 0) total += v;
    if (v === v) any = true;
  }
  const scale = normalize ? (total > 0 ? 1 / total : 0) : maxValue > 0 ? 1 / maxValue : 0;
  let acc = 0;
  series.forEach((s, k) => {
    const v = means[s];
    if (v === v && v > 0) acc += v * scale;
    out[k] = Math.min(1, acc);
  });
  return any ? total : NaN;
}

/** Means of every series of bucket b into out (length ≥ S). */
export function bucketMeans(env: CategoryEnvelope, S: number, b: number, out: Float64Array | number[]): void {
  const o = b * S * 3;
  for (let s = 0; s < S; s++) out[s] = env.data[o + s * 3 + 1];
}

export interface HeatResult {
  /** Winning series (argmax) or the series with the max value (max); -1 = no data. */
  series: number;
  /** 0..1: value / maxValue, or the share of the total for normalised argmax. */
  value: number;
}

/** Heat of one bucket / column from its series means. */
export function heatOf(means: ArrayLike<number>, cat: ResolvedCategory, out: HeatResult): HeatResult {
  const sm = cat.summary;
  let best = -1;
  let bestV = -Infinity;
  let total = 0;
  for (const s of sm.series) {
    const raw = means[s];
    if (raw !== raw) continue;
    const v = sm.normalize ? raw : raw * cat.series[s].inv;
    if (raw > 0) total += raw;
    if (v > bestV) {
      bestV = v;
      best = s;
    }
  }
  out.series = best;
  if (best < 0) out.value = 0;
  else if (sm.totalMax > 0) out.value = Math.min(1, total / sm.totalMax);
  else if (sm.normalize) out.value = total > 0 ? Math.max(0, means[best]) / total : 0;
  else out.value = Math.min(1, Math.max(0, bestV));
  return out;
}

/**
 * Series whose band of a stacked row contains `frac` (0 = bottom of the stack area, 1 = top), from the bucket's
 * means; -1 above the stack or with no data. Same stacking as stackMeans.
 */
export function stackSeriesAt(means: ArrayLike<number>, series: readonly number[], normalize: boolean, maxValue: number, frac: number): number {
  if (!(frac >= 0)) return -1;
  const tops: number[] = [];
  stackMeans(means, series, normalize, maxValue, tops);
  let below = 0;
  for (let k = 0; k < series.length; k++) {
    const top = tops[k];
    if (top > below && frac >= below && frac < top) return series[k];
    below = Math.max(below, top);
  }
  return -1;
}

/** Series present (mean > 0) in bucket b, largest mean first: [series, mean]. */
export function presentSeries(env: CategoryEnvelope, S: number, b: number): [number, number][] {
  const out: [number, number][] = [];
  if (b < 0 || b >= env.buckets) return out;
  const o = b * S * 3;
  for (let s = 0; s < S; s++) {
    const v = env.data[o + s * 3 + 1];
    if (v === v && v > 0) out.push([s, v]);
  }
  return out.sort((x, y) => y[1] - x[1] || x[0] - y[0]);
}

/** Heat ramp for "max" strips (dark blue → magenta → orange → light yellow), v in 0..1. */
const RAMP: RGB[] = [
  [0.1, 0.12, 0.22],
  [0.24, 0.2, 0.52],
  [0.62, 0.26, 0.58],
  [0.95, 0.47, 0.32],
  [1.0, 0.86, 0.5],
];
export const HEAT_RAMP: readonly RGB[] = RAMP;
export function heatRamp(v: number): RGB {
  const x = Math.min(1, Math.max(0, v)) * (RAMP.length - 1);
  const i = Math.min(RAMP.length - 2, Math.floor(x));
  const f = x - i;
  const a = RAMP[i];
  const b = RAMP[i + 1];
  return [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f, a[2] + (b[2] - a[2]) * f];
}

/** Background the argmax strip fades from (matches the scene background). */
export const HEAT_BG: RGB = [0.075, 0.082, 0.098];
/** argmax strip colour: the series colour, brighter with the value. */
export function argmaxColor(rgb: RGB, v: number): RGB {
  const k = 0.3 + 0.7 * Math.min(1, Math.max(0, v));
  return [HEAT_BG[0] + (rgb[0] - HEAT_BG[0]) * k, HEAT_BG[1] + (rgb[1] - HEAT_BG[1]) * k, HEAT_BG[2] + (rgb[2] - HEAT_BG[2]) * k];
}

// ------------------------------------------------------------------------------------------ analysed windows

/** Far-left / far-right bounds of the "not analysed" veils. */
export function veilBounds(extentNs: number): [number, number] {
  return [-extentNs * 0.1 - 1e6, extentNs * 1.1 + 1e6];
}

/** Complement of the analysed windows (sorted, merged) within veilBounds; null windows → nothing greyed. */
export function analysedGaps(windows: readonly ViewRange[] | null | undefined, extentNs: number): [number, number][] {
  if (!windows) return [];
  const [lo, hi] = veilBounds(extentNs);
  const w = windows.filter((x) => x.endNs > x.startNs).map((x) => [x.startNs, x.endNs] as [number, number]).sort((a, b) => a[0] - b[0]);
  const gaps: [number, number][] = [];
  let t = lo;
  for (const [s, e] of w) {
    if (s > t) gaps.push([t, Math.min(s, hi)]);
    if (e > t) t = e;
    if (t >= hi) break;
  }
  if (t < hi) gaps.push([t, hi]);
  return gaps.filter(([a, b]) => b > a);
}

/** Complement of the flat sorted spans [t0, t1, …] within [a, b) (touching or overlapping spans merge). */
export function spanGaps(spans: ArrayLike<number> | null | undefined, a: number, b: number): [number, number][] {
  if (!(b > a)) return [];
  if (!spans || spans.length < 2) return [[a, b]];
  const out: [number, number][] = [];
  let t = a;
  for (let i = 0; i + 1 < spans.length; i += 2) {
    const s = spans[i];
    const e = spans[i + 1];
    if (!(e > s)) continue;
    if (s > t) out.push([t, Math.min(s, b)]);
    if (e > t) t = e;
    if (t >= b) break;
  }
  if (t < b) out.push([t, b]);
  return out.filter(([x, y]) => y > x);
}

/** Greyed intervals of category `ci`: for `ownCoverage` categories the parts of its envelope's range outside the
 *  envelope's `loaded` spans (nothing while it has no envelope: the row says "loading…"), else the global gaps. */
export function categoryGaps(scene: CategoryScene, ci: number): [number, number][] {
  const cat = scene.cats[ci];
  if (!cat || !cat.ownCoverage) return scene.catGaps?.[ci] ?? scene.gaps;
  const env = scene.data[ci];
  if (!env || env.loaded === undefined) return [];
  return spanGaps(env.loaded, env.t0, env.t1);
}

// ------------------------------------------------------------------------------- bucket means (all metrics)

/** Lane source flag: some values are bucket means (types.ts LANE_FROM_BUCKETS, model::LANE_FROM_BUCKETS). */
const FROM_BUCKETS = 2;

/** Bucket length of the bucket-mean span containing t (flat [t0, t1, w, …]), or 0 when t is drawn from samples. */
export function approxBucketAt(approx: ArrayLike<number> | undefined, t: number): number {
  if (!approx) return 0;
  for (let i = 0; i + 2 < approx.length; i += 3) if (t >= approx[i] && t < approx[i + 1]) return approx[i + 2];
  return 0;
}

/** "257 µs", "2.06 ms", "640 ns". */
export function formatBucketNs(ns: number): string {
  if (ns >= 1e6) return `${(ns / 1e6).toFixed(ns >= 1e7 ? 1 : 2)} ms`;
  if (ns >= 1e3) return `${Math.round(ns / 1e3)} µs`;
  return `${Math.round(ns)} ns`;
}

/** The tooltip line of a time drawn from bucket aggregates (Nsight's `value` over each bucket's time range). */
export function bucketNote(bucketNs: number): string {
  return `Nsight average over ${formatBucketNs(bucketNs)} buckets; zoom in for samples`;
}

/** Series `s` of an envelope is drawn from bucket means somewhere (its tooltip value reads "≈" there). */
export function laneFromBuckets(env: { laneSources?: ArrayLike<number> }, s: number): boolean {
  return ((env.laneSources?.[s] ?? 0) & FROM_BUCKETS) !== 0;
}

/** Gutter tag of a metric category's envelope over the visible span [t0, t1) (the whole envelope when omitted):
 *  "≈ avg" when it is drawn from Nsight's bucket averages only, "≈ partly" when samples and bucket averages mix,
 *  "" when no bucket average is in view (the tooltip says which times and lanes). */
export function sourceTag(
  env: { approx?: ArrayLike<number>; laneSources?: ArrayLike<number>; t0?: number; t1?: number; buckets?: number } | null | undefined,
  t0 = -Infinity,
  t1 = Infinity,
): string {
  const ap = env?.approx;
  if (!ap || ap.length < 3) return "";
  // an output bucket straddling the view's edge may stay an average (the samples of a zoomed-in window end there)
  if (Number.isFinite(t0) && Number.isFinite(t1) && env.t0 !== undefined && env.t1 !== undefined && env.buckets) {
    const edge = (env.t1 - env.t0) / env.buckets;
    if (t1 - t0 > 4 * edge) {
      t0 += edge;
      t1 -= edge;
    }
  }
  let inView = 0;
  for (let k = 0; k + 2 < ap.length; k += 3) inView += Math.max(0, Math.min(t1, ap[k + 1]) - Math.max(t0, ap[k]));
  if (inView <= 0) return "";
  const src = env.laneSources;
  const anySamples = !!src && Array.from(src).some((f) => (f & 1) !== 0);
  return anySamples ? "≈ partly" : "≈ avg";
}

// --------------------------------------------------------------------------------------------- stall bars

export interface StallBarsUnpacked {
  count: number;
  typeCount: number;
  actionId: Uint32Array;
  samples: Uint32Array;
  flags: Uint8Array;
  /** count × typeCount per-mille shares. */
  shares: Uint16Array;
}

/** Bytes per get_action_stall_bars record: u32 id | u32 samples | u8 flags | u8 pad | u16 × typeCount. */
export function stallRecordBytes(typeCount: number): number {
  return 10 + 2 * typeCount;
}

/** Decode the packed get_action_stall_bars records (see ActionStallBars). A trailing partial record is ignored. */
export function unpackStallBars(records: Uint8Array, typeCount: number): StallBarsUnpacked {
  const T = Math.max(0, typeCount | 0);
  const rb = stallRecordBytes(T);
  const count = Math.floor(records.byteLength / rb);
  const actionId = new Uint32Array(count);
  const samples = new Uint32Array(count);
  const flags = new Uint8Array(count);
  const shares = new Uint16Array(count * T);
  const dv = new DataView(records.buffer, records.byteOffset, records.byteLength);
  for (let i = 0, o = 0; i < count; i++, o += rb) {
    actionId[i] = dv.getUint32(o, true);
    samples[i] = dv.getUint32(o + 4, true);
    flags[i] = dv.getUint8(o + 8);
    for (let k = 0; k < T; k++) shares[i * T + k] = dv.getUint16(o + 10 + 2 * k, true);
  }
  return { count, typeCount: T, actionId, samples, flags, shares };
}

/** Inverse of unpackStallBars (tests, dev harness). */
export function packStallBars(recs: { actionId: number; samples: number; flags: number; shares: number[] }[], typeCount: number): Uint8Array {
  const rb = stallRecordBytes(typeCount);
  const out = new Uint8Array(recs.length * rb);
  const dv = new DataView(out.buffer);
  recs.forEach((r, i) => {
    const o = i * rb;
    dv.setUint32(o, r.actionId, true);
    dv.setUint32(o + 4, r.samples, true);
    dv.setUint8(o + 8, r.flags);
    for (let k = 0; k < typeCount; k++) dv.setUint16(o + 10 + 2 * k, r.shares[k] ?? 0, true);
  });
  return out;
}

export interface StallBarsIndex extends StallBarsUnpacked {
  names: string[];
  rgb: RGB[];
  u32: number[];
  /** Records with an unknown action id are dropped; index over record ids by action start. */
  index: SpanIndex;
  /** actionId → record, or -1. */
  recordOf: Int32Array;
}

export function isLowConfidence(b: Pick<StallBarsUnpacked, "samples" | "flags">, rec: number): boolean {
  return b.samples[rec] < LOW_SAMPLES || (b.flags[rec] & BAR_MIXED) !== 0;
}

/** Unpack and index the bars against the trace's actions (time spans come from the actions). */
export function indexStallBars(bars: ActionStallBars, actions: ActionArrays): StallBarsIndex {
  const u = unpackStallBars(bars.records, bars.typeCount);
  const ids: number[] = [];
  const recordOf = new Int32Array(actions.count).fill(-1);
  for (let i = 0; i < u.count; i++) {
    const a = u.actionId[i];
    if (a < actions.count) {
      ids.push(i);
      recordOf[a] = i;
    }
  }
  const index = buildSpanIndex(ids, (i) => actions.start[u.actionId[i]], (i) => actions.end[u.actionId[i]]);
  const rgb = Array.from({ length: u.typeCount }, (_, k) => parseColor(bars.typeColors[k]) ?? CATEGORY_PALETTE[k % CATEGORY_PALETTE.length]);
  return {
    ...u,
    names: Array.from({ length: u.typeCount }, (_, k) => bars.typeNames[k] ?? `type ${k}`),
    rgb,
    u32: rgb.map((c) => packRGBA(c[0], c[1], c[2], 1)),
    index,
    recordOf,
  };
}

/** Stack tops (fractions 0..1) of a bar, normalised by the sum of its shares; out.length ≥ typeCount. Returns the sum. */
export function barStack(b: Pick<StallBarsUnpacked, "shares" | "typeCount">, rec: number, out: Float64Array | number[]): number {
  const T = b.typeCount;
  const o = rec * T;
  let total = 0;
  for (let k = 0; k < T; k++) total += b.shares[o + k];
  const inv = total > 0 ? 1 / total : 0;
  let acc = 0;
  for (let k = 0; k < T; k++) {
    acc += b.shares[o + k] * inv;
    out[k] = Math.min(1, acc);
  }
  return total;
}

/** The n largest shares of a bar, descending: { type, pct (0..100) }. */
export function topStalls(b: Pick<StallBarsUnpacked, "shares" | "typeCount">, rec: number, n: number): { type: number; pct: number }[] {
  const T = b.typeCount;
  const o = rec * T;
  let total = 0;
  for (let k = 0; k < T; k++) total += b.shares[o + k];
  const all: { type: number; pct: number }[] = [];
  for (let k = 0; k < T; k++) if (b.shares[o + k] > 0) all.push({ type: k, pct: total > 0 ? (b.shares[o + k] * 100) / total : 0 });
  all.sort((x, y) => y.pct - x.pct || x.type - y.type);
  return all.slice(0, n);
}

// ----------------------------------------------------------------------------------------- scene state

/** Everything the scene backends need to draw categories. Row slots are absolute row indices. */
export interface CategoryScene {
  cats: ResolvedCategory[];
  /** Absolute row index of each category's summary slot (its expanded rows follow). */
  slot0: number[];
  /** Envelope per category index (null = not loaded / none). */
  data: (CategoryEnvelope | null)[];
  bars: StallBarsIndex | null;
  /** "not analysed" intervals. */
  gaps: [number, number][];
  /** Per category index: its own "not analysed" intervals (TimelineProps.categoryWindows), else null = `gaps`. */
  catGaps?: ([number, number][] | null)[];
}

export function emptyCategoryScene(): CategoryScene {
  return { cats: [], slot0: [], data: [], bars: null, gaps: [] };
}
