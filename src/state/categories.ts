// SM breakdown categories on the shell side (pure, node-testable): map the backend's get_categories definitions
// onto the timeline's CategoryDef, decode the packed get_category_lanes / get_action_stall_bars buffers, plan
// envelope requests (bucket width, padded + aligned range, data source) and persist the per-category UI choices.

import type { AnalysisState, CategoryDef as BackendCategoryDef, EnvelopeSource, LaneDef, OccupancyShader, StallScale, StallType, TraceMeta } from "../api/types.ts";
import {
  CATEGORY_ENVELOPE_HEADER_BYTES,
  MAX_CATEGORY_BUCKETS,
  NO_ANALYSIS,
  SHADER_LANE_ID_BYTES,
  STALL_BARS_HEADER_BYTES,
  stallBarRecordBytes,
} from "../api/types.ts";
import type { ActionStallBars, CategoryDef, CategoryEnvelope, CategoryMode, CategoryRow, CategorySeries, CategorySummary, ViewRange } from "../timeline/types.ts";
import { rgbHex, shaderColor } from "../timeline/color.ts";

// ---------------------------------------------------------------------------------------------------------
// Colours

const hex2 = (v: number) => Math.round(Math.min(1, Math.max(0, Number.isFinite(v) ? v : 0)) * 255).toString(16).padStart(2, "0");

/** Nsight colour_rgba (0..1) → "#rrggbb". */
export function rgbaToHex(c: readonly number[] | null | undefined): string {
  if (!c || c.length < 3) return "#888888";
  return `#${hex2(c[0])}${hex2(c[1])}${hex2(c[2])}`;
}

/** Colour of the stall type with this short name, else null. */
export function stallTypeColor(types: readonly StallType[], shortName: string | null | undefined): string | null {
  if (!shortName) return null;
  const t = types.find((x) => x.shortName === shortName);
  return t ? rgbaToHex(t.color) : null;
}

// ---------------------------------------------------------------------------------------------------------
// Backend → timeline category definitions

/** Default mode per category: the two most useful ones collapsed, the rest hidden (menu turns them on). */
export const DEFAULT_CATEGORY_MODES: Readonly<Record<string, CategoryMode>> = Object.freeze({
  pipes: "collapsed",
  stalls: "hidden",
  shaders: "collapsed",
  stallSamples: "collapsed",
  memory: "hidden",
  divergence: "hidden",
  occupancy: "hidden",
});

/** Expanded rows of known categories, by lane metric name (rows whose metrics are all missing are dropped). */
interface RowSpec {
  name: string;
  kind: "lines" | "stacked";
  metrics: string[];
  maxValue?: number;
  unit?: string;
}
const ROWS: Record<string, RowSpec[]> = {
  memory: [
    { name: "L1TEX · L2 · VRAM", kind: "lines", metrics: ["L1TEX Throughput", "VidL2 Throughput", "VRAM Total Bandwidth"] },
    { name: "L1TEX stages", kind: "lines", metrics: ["L1TEX LSU Data-Stage Throughput", "L1TEX Texture Data-Stage Throughput"] },
    { name: "Hit rates", kind: "lines", metrics: ["L1TEX Hit-Rate", "VidL2 Sector Hit-Rate"] },
  ],
  divergence: [{ name: "Threads / warp", kind: "lines", metrics: ["Active Threads Per Warp", "Predicated-On Active Threads Per Warp", "Threads Launched Per Warp"] }],
  occupancy: [
    { name: "Registers", kind: "lines", metrics: ["Pixel Register Allocation", "VTG Register Allocation", "CS Register Allocation (Sync)"] },
  ],
};
/** Summary strips of known categories. */
const MAX_SUMMARY: Record<string, string[]> = { memory: ["L1TEX Throughput", "VidL2 Throughput", "VRAM Total Bandwidth"] };
/** The pipes category's collapsed row: the Issue stage (the shared limit of the math pipes). */
const ISSUE_LANE = /issue/i;

const STACK_NAMES: Record<string, string> = { stalls: "Stall cycles", bandwidth: "Bandwidth by space", warps: "Warps by stage" };
/** Max warps per SM (model::MAX_WARPS_PER_SM): the stall stack's full scale before the rate factor. */
export const MAX_WARPS_PER_SM = 48;

/** `scale`: lanes of the "stalls" stack carry PM warps × StallScale.rateFactor (stall cycles per µs). */
function seriesOf(l: LaneDef, stallTypes: readonly StallType[], scale: StallScale | null): CategorySeries {
  let max = l.maxValue !== null && l.maxValue > 0 ? l.maxValue : l.unit === "%" ? 100 : 1;
  let unit = l.unit;
  if (l.stack === "stalls" && scale) {
    max *= scale.rateFactor;
    unit = scale.rateUnit;
  }
  return { key: l.metric, name: l.label, unit, maxValue: max, color: stallTypeColor(stallTypes, l.stallType) ?? l.color };
}

/** Rows: known layouts first (by metric name), then every stack group as one stacked row, then each remaining lane. */
function rowsOf(d: BackendCategoryDef): CategoryRow[] {
  const used = new Set<number>();
  const idx = (m: string) => d.lanes.findIndex((l) => l.metric === m);
  const rows: { at: number; row: CategoryRow }[] = [];
  for (const spec of ROWS[d.id] ?? []) {
    const series = spec.metrics.map(idx).filter((i) => i >= 0 && !used.has(i));
    if (!series.length) continue;
    series.forEach((i) => used.add(i));
    rows.push({ at: Math.min(...series), row: { kind: spec.kind, name: spec.name, series, maxValue: spec.maxValue, unit: spec.unit } });
  }
  const stacks = new Map<string, number[]>();
  d.lanes.forEach((l, i) => {
    if (used.has(i) || !l.stack) return;
    const g = stacks.get(l.stack) ?? [];
    g.push(i);
    stacks.set(l.stack, g);
  });
  for (const [id, series] of stacks) {
    series.forEach((i) => used.add(i));
    const maxValue = Math.max(...series.map((i) => d.lanes[i].maxValue ?? 0)) || undefined;
    rows.push({ at: series[0], row: { kind: "stacked", name: STACK_NAMES[id] ?? id, series, normalize: false, maxValue } });
  }
  d.lanes.forEach((l, i) => {
    if (!used.has(i)) rows.push({ at: i, row: { kind: "lines", name: l.label, series: [i] } });
  });
  return rows.sort((a, b) => a.at - b.at).map((r) => r.row);
}

/** Series key of a shader in "Shaders in flight". */
export const shaderSeriesKey = (shaderIndex: number): string => `shader:${shaderIndex}`;

/** Shader index of a "Shaders in flight" series key, or null. */
export function shaderOfSeriesKey(key: string | null | undefined): number | null {
  const m = key ? /^shader:(\d+)$/.exec(key) : null;
  return m ? Number(m[1]) : null;
}

/** Axis label of the "Shaders in flight" stacked row (Nsight's per-shader "Occupancy %": warps / warp slots). */
export const SHADERS_ROW_NAME = "% of warp slots";

/**
 * "Shaders in flight": one series per shader with occupancy data (shader index order, stable colours by rank), in %
 * of the GPU's warp slots (alt value: warps per SM). Expanded = one unnormalised stack up to 100 %; collapsed =
 * the dominant shader per bucket, brighter with the total occupancy. Clicks select a shader.
 */
function shadersCategory(d: BackendCategoryDef, shaders: readonly OccupancyShader[], defaultMode: CategoryMode): CategoryDef {
  const series: CategorySeries[] = shaders.map((sh, rank) => ({
    key: shaderSeriesKey(sh.shaderIndex),
    name: sh.name || sh.metricName || `shader ${sh.shaderIndex}`,
    unit: "%",
    maxValue: 100,
    color: rgbHex(shaderColor(rank)),
    detail: [sh.metricName !== sh.name ? sh.metricName : "", sh.stage].filter(Boolean).join(" · "),
    alt: sh.maxWarps > 0 ? { factor: sh.maxWarps / 100, unit: "warps/SM" } : undefined,
  }));
  return {
    id: d.id,
    name: d.label,
    kind: "stacked",
    series,
    normalize: false,
    rows: [{ kind: "stacked", name: SHADERS_ROW_NAME, series: series.map((_, i) => i), normalize: false, maxValue: 100, unit: "%" }],
    summary: { kind: "argmax", totalMax: 100 },
    defaultMode,
    selectable: true,
    tipPresentOnly: true,
    tipTotal: "Warp slots in use",
  };
}

/**
 * Timeline categories from get_categories + the trace's stall types (Nsight colours) and stall scale. Lane order =
 * series order = get_category_lanes lane order. "stallSamples" (lanesFromStallTypes) → an "actionBars" category.
 * "stalls" is an unnormalised stack of stall cycles per µs (get_category_lanes scales the PM warps by
 * `scale.rateFactor`; unit `scale.rateUnit`, full scale 48 warps × rateFactor); without a scale (not loaded) the
 * lanes stay in warps. "pipes" collapses to its Issue row (% of peak). "shaders" (lanesFromShaders): one series per
 * `shaders` entry (get_occupancy_shaders), see decodeShaderEnvelope; "stalls" then lists the resident shaders in
 * its tooltip.
 */
export function toTimelineCategories(
  defs: readonly BackendCategoryDef[],
  stallTypes: readonly StallType[],
  scale: StallScale | null = null,
  shaders: readonly OccupancyShader[] = [],
): CategoryDef[] {
  const shadersId = defs.find((d) => d.lanesFromShaders)?.id;
  return defs.map((d): CategoryDef => {
    const defaultMode = DEFAULT_CATEGORY_MODES[d.id] ?? "hidden";
    if (d.lanesFromStallTypes) return { id: d.id, name: d.label, kind: "actionBars", series: [], defaultMode };
    if (d.lanesFromShaders) return shadersCategory(d, shaders, defaultMode);
    const series = d.lanes.map((l) => seriesOf(l, stallTypes, scale));
    const stack0 = d.lanes[0]?.stack ?? null;
    if (stack0 && d.lanes.every((l) => l.stack === stack0)) {
      // one stack (stall cycles): absolute (not normalised) up to 48 warps' worth; strip = top state per bucket
      const full = stack0 === "stalls" ? MAX_WARPS_PER_SM * (scale?.rateFactor ?? 1) : undefined;
      const rows: CategoryRow[] | undefined =
        full !== undefined ? [{ kind: "stacked", name: d.label, series: series.map((_, i) => i), normalize: false, maxValue: full, unit: series[0]?.unit }] : undefined;
      const residentsFrom = stack0 === "stalls" ? shadersId : undefined;
      return { id: d.id, name: d.label, kind: "stacked", series, normalize: false, rows, summary: { kind: "argmax" }, defaultMode, residentsFrom };
    }
    const rows = rowsOf(d);
    const byMetric = (names: string[]) => names.map((m) => d.lanes.findIndex((l) => l.metric === m)).filter((i) => i >= 0);
    let summary: CategorySummary;
    if (d.id === "pipes") {
      const issue = d.lanes.findIndex((l) => ISSUE_LANE.test(l.label));
      const r = issue >= 0 ? rows.findIndex((x) => x.series.includes(issue)) : -1;
      summary = r >= 0 ? { kind: "row", row: r } : { kind: "argmax" };
    } else if (MAX_SUMMARY[d.id] && byMetric(MAX_SUMMARY[d.id]).length) summary = { kind: "max", series: byMetric(MAX_SUMMARY[d.id]) };
    else if (d.id === "occupancy") {
      const r = rows.findIndex((x) => x.kind === "stacked");
      summary = r >= 0 ? { kind: "row", row: r } : { kind: "row", row: 0 };
    } else if (d.id === "divergence") summary = { kind: "row", row: 0 };
    else summary = { kind: "argmax" };
    return { id: d.id, name: d.label, kind: "lanes", series, rows, summary, defaultMode };
  });
}

// ---------------------------------------------------------------------------------------------------------
// Packed buffers

export interface DecodedEnvelope {
  env: CategoryEnvelope;
  lanes: number;
  bucketNs: number;
}

/** get_category_lanes buffer → timeline envelope (the floats are viewed in place, not copied). null if malformed. */
export function decodeCategoryEnvelope(buf: ArrayBuffer, source?: EnvelopeSource): DecodedEnvelope | null {
  if (buf.byteLength < CATEGORY_ENVELOPE_HEADER_BYTES) return null;
  const dv = new DataView(buf);
  const lanes = dv.getUint32(0, true);
  const buckets = dv.getUint32(4, true);
  const t0 = dv.getFloat64(8, true);
  const bucketNs = dv.getFloat64(16, true);
  const n = lanes * buckets * 3;
  if (CATEGORY_ENVELOPE_HEADER_BYTES + n * 4 > buf.byteLength || !Number.isFinite(t0) || !(bucketNs >= 0)) return null;
  const data = new Float32Array(buf, CATEGORY_ENVELOPE_HEADER_BYTES, n);
  return { env: { t0, t1: t0 + buckets * bucketNs, buckets, data, source }, lanes, bucketNs };
}

/**
 * "Shaders in flight" get_category_lanes buffer → an envelope over every series of the category. The buffer holds
 * only the K shaders resident in the range, followed by their K u32 shader indices; `seriesShaders` = the shader
 * index of each series (get_occupancy_shaders order). Absent series read 0 where the range is covered (a resident
 * lane has a value) and NaN elsewhere, like the resident lanes; lanes of unknown shaders are dropped. null if
 * malformed.
 */
export function decodeShaderEnvelope(buf: ArrayBuffer, seriesShaders: readonly number[]): DecodedEnvelope | null {
  const d = decodeCategoryEnvelope(buf);
  if (!d) return null;
  const K = d.lanes;
  const B = d.env.buckets;
  const idOff = CATEGORY_ENVELOPE_HEADER_BYTES + K * B * 12;
  if (idOff + K * SHADER_LANE_ID_BYTES > buf.byteLength) return null;
  const dv = new DataView(buf);
  const pos = new Map<number, number>();
  seriesShaders.forEach((sh, i) => pos.set(sh, i));
  const laneSeries = Array.from({ length: K }, (_, k) => pos.get(dv.getUint32(idOff + k * SHADER_LANE_ID_BYTES, true)) ?? -1);
  const S = seriesShaders.length;
  const src = d.env.data;
  const data = new Float32Array(B * S * 3);
  for (let b = 0; b < B; b++) {
    // covered = some resident lane has a mean here (no lanes at all: treat as covered, the analysed window greys the rest)
    let covered = K === 0;
    for (let k = 0; k < K && !covered; k++) covered = src[(b * K + k) * 3 + 1] === src[(b * K + k) * 3 + 1];
    const o = b * S * 3;
    data.fill(covered ? 0 : NaN, o, o + S * 3);
    for (let k = 0; k < K; k++) {
      const s = laneSeries[k];
      if (s < 0) continue;
      const i = (b * K + k) * 3;
      data[o + s * 3] = src[i];
      data[o + s * 3 + 1] = src[i + 1];
      data[o + s * 3 + 2] = src[i + 2];
    }
  }
  return { env: { t0: d.env.t0, t1: d.env.t1, buckets: B, data }, lanes: S, bucketNs: d.bucketNs };
}

/** Pack a "Shaders in flight" buffer like the backend (mock, tests): K lanes of values then K u32 shader indices. */
export function packShaderEnvelope(shaderIds: readonly number[], buckets: number, t0: number, bucketNs: number, values: ArrayLike<number>): ArrayBuffer {
  const K = shaderIds.length;
  const base = packCategoryEnvelope(K, buckets, t0, bucketNs, values);
  const buf = new ArrayBuffer(base.byteLength + K * SHADER_LANE_ID_BYTES);
  new Uint8Array(buf).set(new Uint8Array(base));
  const dv = new DataView(buf);
  shaderIds.forEach((id, k) => dv.setUint32(base.byteLength + k * SHADER_LANE_ID_BYTES, id, true));
  return buf;
}

/** Same shader list (indices, names, warp slots): the "Shaders in flight" definitions need no rebuild. */
export function sameOccupancyShaders(a: readonly OccupancyShader[], b: readonly OccupancyShader[]): boolean {
  return (
    a.length === b.length &&
    a.every((x, i) => x.shaderIndex === b[i].shaderIndex && x.name === b[i].name && x.metricName === b[i].metricName && x.stage === b[i].stage && x.maxWarps === b[i].maxWarps)
  );
}

/** Inverse of decodeCategoryEnvelope (mock backend, tests). `values` = buckets × lanes × 3 floats. */
export function packCategoryEnvelope(lanes: number, buckets: number, t0: number, bucketNs: number, values: ArrayLike<number>): ArrayBuffer {
  const buf = new ArrayBuffer(CATEGORY_ENVELOPE_HEADER_BYTES + lanes * buckets * 12);
  const dv = new DataView(buf);
  dv.setUint32(0, lanes, true);
  dv.setUint32(4, buckets, true);
  dv.setFloat64(8, t0, true);
  dv.setFloat64(16, bucketNs, true);
  new Float32Array(buf, CATEGORY_ENVELOPE_HEADER_BYTES, lanes * buckets * 3).set(values as ArrayLike<number>);
  return buf;
}

/** get_action_stall_bars buffer → timeline bars (records viewed in place). null when nothing was analysed. */
export function decodeStallBars(buf: ArrayBuffer, stallTypes: readonly StallType[]): ActionStallBars | null {
  if (buf.byteLength < STALL_BARS_HEADER_BYTES) return null;
  const dv = new DataView(buf);
  const typeCount = dv.getUint32(0, true);
  const count = dv.getUint32(4, true);
  const rb = stallBarRecordBytes(typeCount);
  const avail = Math.floor((buf.byteLength - STALL_BARS_HEADER_BYTES) / rb);
  const n = Math.min(count, avail);
  if (n <= 0 || typeCount === 0) return null;
  const typeNames: string[] = [];
  const typeColors: string[] = [];
  for (let k = 0; k < typeCount; k++) {
    const t = stallTypes.find((x) => x.index === k) ?? stallTypes[k];
    typeNames.push(t ? t.name : `type ${k}`);
    typeColors.push(t ? rgbaToHex(t.color) : "#888888");
  }
  return { records: new Uint8Array(buf, STALL_BARS_HEADER_BYTES, n * rb), typeCount, typeNames, typeColors };
}

/** Pack stall bars like the backend (mock, tests). */
export function packStallBarsBuffer(typeCount: number, recs: readonly { actionId: number; samples: number; mixed: boolean; permille: ArrayLike<number> }[]): ArrayBuffer {
  const rb = stallBarRecordBytes(typeCount);
  const buf = new ArrayBuffer(STALL_BARS_HEADER_BYTES + recs.length * rb);
  const dv = new DataView(buf);
  dv.setUint32(0, typeCount, true);
  dv.setUint32(4, recs.length, true);
  recs.forEach((r, i) => {
    const o = STALL_BARS_HEADER_BYTES + i * rb;
    dv.setUint32(o, r.actionId, true);
    dv.setUint32(o + 4, r.samples, true);
    dv.setUint8(o + 8, r.mixed ? 1 : 0);
    for (let k = 0; k < typeCount; k++) dv.setUint16(o + 10 + 2 * k, r.permille[k] ?? 0, true);
  });
  return buf;
}

// ---------------------------------------------------------------------------------------------------------
// Analysis state

export function analysisOf(meta: Pick<TraceMeta, "analysis"> | null | undefined): AnalysisState {
  const a = meta?.analysis;
  if (!a) return NO_ANALYSIS;
  return {
    state: a.state === "done" || a.state === "partial" ? a.state : "none",
    frames: a.frames ?? 0,
    windowStartNs: a.windowStartNs ?? null,
    windowEndNs: a.windowEndNs ?? null,
    ...(a.windows ? { windows: a.windows.map((w) => ({ startNs: w.startNs, endNs: w.endNs })) } : {}),
    ...(a.partial ? { partial: a.partial.map((w) => ({ startNs: w.startNs, endNs: w.endNs })) } : {}),
    ...(a.occupancyEndNs !== undefined ? { occupancyEndNs: a.occupancyEndNs } : {}),
    ...(a.hotspotWindows ? { hotspotWindows: a.hotspotWindows.map((w) => ({ startNs: w.startNs, endNs: w.endNs })) } : {}),
  };
}

const spansKey = (w: readonly { startNs: number; endNs: number }[] | undefined): string => (w ?? []).map((x) => `${x.startNs}-${x.endNs}`).join(",");

export function sameAnalysis(a: AnalysisState, b: AnalysisState): boolean {
  return (
    a.state === b.state &&
    a.frames === b.frames &&
    a.windowStartNs === b.windowStartNs &&
    a.windowEndNs === b.windowEndNs &&
    spansKey(a.windows) === spansKey(b.windows) &&
    spansKey(a.partial) === spansKey(b.partial) &&
    (a.occupancyEndNs ?? null) === (b.occupancyEndNs ?? null) &&
    spansKey(a.hotspotWindows) === spansKey(b.hotspotWindows)
  );
}

/** Timeline analysedWindows: every analysed window (the default one and the explicit ones); [] = nothing analysed
 *  (everything greyed). Older backends without `windows`: the default window. */
export function analysedWindowsOf(a: AnalysisState): ViewRange[] {
  if (a.windows && a.windows.length) return a.windows.filter((w) => w.endNs > w.startNs).map((w) => ({ startNs: w.startNs, endNs: w.endNs }));
  if (a.state === "none" || a.windowStartNs === null || a.windowEndNs === null || !(a.windowEndNs > a.windowStartNs)) return [];
  return [{ startNs: a.windowStartNs, endNs: a.windowEndNs }];
}

/** "Shaders in flight" is read over [0, occupancyEndNs) whatever the windows: its own analysed windows (the analysed
 *  windows clipped there), or null when the backend does not say (older backend: the analysed windows apply). */
export function occupancyWindowsOf(a: AnalysisState): ViewRange[] | null {
  if (a.occupancyEndNs === undefined) return null;
  const end = a.occupancyEndNs;
  if (end === null) return [];
  return analysedWindowsOf(a)
    .map((w) => ({ startNs: w.startNs, endNs: Math.min(w.endNs, end) }))
    .filter((w) => w.endNs > w.startNs);
}

/** Whether [t0, t1) overlaps a partially analysed span (a running, cancelled or failed run): figures over it may
 *  change and are labelled. */
export function overlapsPartial(a: AnalysisState, t0: number, t1: number): boolean {
  return (a.partial ?? []).some((p) => p.endNs > t0 && p.startNs < t1);
}

// ---------------------------------------------------------------------------------------------------------
// Envelope requests

/** Per-category data source choice in the menu. */
export type SourceChoice = "auto" | EnvelopeSource;
/** More actions than this on screen → per-action step lanes, else raw samples. */
export const AUTO_SOURCE_ACTIONS = 20;
/** Buckets per device pixel of the plot. */
export const BUCKETS_PER_DEVICE_PX = 2;
/** Extra range fetched on each side, as a fraction of the view (short pans hit the cache). */
export const ENVELOPE_PAD = 0.25;

export function chooseSource(choice: SourceChoice | undefined, visibleActions: number): EnvelopeSource {
  if (choice === "action" || choice === "samples") return choice;
  return visibleActions > AUTO_SOURCE_ACTIONS ? "action" : "samples";
}

/** True when `start` is non-decreasing (then counts use binary search). */
export function isSorted(start: ArrayLike<number>): boolean {
  for (let i = 1; i < start.length; i++) if (start[i] < start[i - 1]) return false;
  return true;
}

function lowerBound(a: ArrayLike<number>, x: number): number {
  let lo = 0;
  let hi = a.length;
  while (lo < hi) {
    const m = (lo + hi) >>> 1;
    if (a[m] < x) lo = m + 1;
    else hi = m;
  }
  return lo;
}

/** Actions overlapping [view.startNs, view.endNs). Sorted starts: approximate by starts in range (+1 straddler);
 *  stops counting past `cap` otherwise. */
export function countVisibleActions(start: ArrayLike<number>, end: ArrayLike<number>, view: ViewRange, sorted: boolean, cap = AUTO_SOURCE_ACTIONS + 1): number {
  if (sorted) return lowerBound(start, view.endNs) - lowerBound(start, view.startNs) + 1;
  let n = 0;
  for (let i = 0; i < start.length && n < cap; i++) if (start[i] < view.endNs && end[i] > view.startNs) n++;
  return n;
}

export interface BucketPlan {
  t0: number;
  t1: number;
  buckets: number;
  bucketNs: number;
}

/** Bucket width quantised to powers of √2 so nearby zoom levels share cache entries. */
export function quantiseBucketNs(ns: number): number {
  if (!(ns > 0)) return 1;
  return Math.pow(2, Math.round(Math.log2(ns) * 2) / 2);
}

/**
 * Request for a view: ≈ BUCKETS_PER_DEVICE_PX buckets per device pixel (quantised), the view padded by
 * ENVELOPE_PAD on each side and aligned to 64 buckets, clamped to the trace, ≤ MAX_CATEGORY_BUCKETS buckets.
 */
export function planBuckets(view: ViewRange, devicePx: number, durationNs: number): BucketPlan | null {
  const s = Math.max(0, view.startNs);
  const e = Math.min(durationNs, view.endNs);
  if (!(e > s)) return null;
  const span = e - s;
  let bucketNs = quantiseBucketNs(span / Math.max(1, BUCKETS_PER_DEVICE_PX * devicePx));
  for (;;) {
    const align = bucketNs * 64;
    const t0 = Math.max(0, Math.floor((s - span * ENVELOPE_PAD) / align) * align);
    const t1raw = Math.min(durationNs, e + span * ENVELOPE_PAD);
    const buckets = Math.max(1, Math.ceil((t1raw - t0) / bucketNs));
    if (buckets <= MAX_CATEGORY_BUCKETS) return { t0, t1: t0 + buckets * bucketNs, buckets, bucketNs };
    bucketNs *= Math.SQRT2;
  }
}

/** A cached envelope serves a view when it covers it at the planned bucket width. */
export function planCovers(entry: { t0: number; t1: number; bucketNs: number }, plan: BucketPlan, view: ViewRange, durationNs: number): boolean {
  const s = Math.max(0, view.startNs);
  const e = Math.min(durationNs, view.endNs);
  const eps = plan.bucketNs * 1e-6;
  return Math.abs(entry.bucketNs - plan.bucketNs) <= eps && entry.t0 <= s + eps && entry.t1 >= e - eps;
}

// ---------------------------------------------------------------------------------------------------------
// Preferences

const PREFS_KEY = "hodr-profiler.categories.v1";
export interface CategoryPrefs {
  modes: Record<string, CategoryMode>;
  sources: Record<string, SourceChoice>;
}

const isMode = (m: unknown): m is CategoryMode => m === "hidden" || m === "collapsed" || m === "expanded";
const isSource = (m: unknown): m is SourceChoice => m === "auto" || m === "action" || m === "samples";

export function loadCategoryPrefs(): CategoryPrefs {
  const out: CategoryPrefs = { modes: { ...DEFAULT_CATEGORY_MODES }, sources: {} };
  try {
    if (typeof localStorage === "undefined") return out;
    const p = JSON.parse(localStorage.getItem(PREFS_KEY) ?? "{}") as Partial<CategoryPrefs>;
    for (const [k, v] of Object.entries(p.modes ?? {})) if (isMode(v)) out.modes[k] = v;
    for (const [k, v] of Object.entries(p.sources ?? {})) if (isSource(v)) out.sources[k] = v;
  } catch {
    /* storage unavailable or corrupt: defaults */
  }
  return out;
}

export function saveCategoryPrefs(p: CategoryPrefs): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.setItem(PREFS_KEY, JSON.stringify(p));
  } catch {
    /* storage unavailable */
  }
}
