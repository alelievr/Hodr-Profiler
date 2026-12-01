// All GPU metrics (roadmap item 4) on the shell side, pure and node-testable: the layout views (get_metric_views)
// as timeline categories, the packed get_metric_lanes buffer (category envelope + stored time spans), the parts of
// a view that are not stored yet (on-demand window requests), pinned metrics and the views' pass-table columns.

import type { CatalogMetric, LaneSpec, MetricView, ViewGroup, ViewLane } from "../api/types.ts";
import { CATEGORY_ENVELOPE_HEADER_BYTES, MEM_LANE_BASE, METRIC_LANES_APPROX_BYTES, METRIC_LANES_SPAN_BYTES, SAMPLE_ZOOM_SAMPLES } from "../api/types.ts";
import type { CategoryDef, CategoryEnvelope, CategoryMode, CategoryRow, CategorySeries, ViewRange } from "../timeline/types.ts";
import { decodeCategoryEnvelope } from "./categories.ts";

/** Category id prefix of the view groups ("mv:<view>:<group>") and the pinned metrics ("mv:pinned"). */
export const METRIC_CATEGORY_PREFIX = "mv:";
export const PINNED_CATEGORY = "mv:pinned";
/** Label of a view row's parts that are not stored yet. */
export const NOT_LOADED_LABEL = "loading…";
/** Gap label of a group with computed memory lanes: they are computed from samples (no bucket averages). */
export const NEEDS_SAMPLES_LABEL = "computed from samples: zoom in";
/** The view switcher's default. */
export const DEFAULT_METRIC_VIEW = "overview";

export const isMetricCategory = (id: string): boolean => id.startsWith(METRIC_CATEGORY_PREFIX);

/** Stable key of a lane (no ':' — also a pass-table sort column id). */
export const laneKey = (l: LaneSpec): string => `${l.metricIndex}.${l.subIndex}${l.scale === "none" ? "" : `.${l.scale}`}`;

export const groupCategoryId = (view: string, group: string): string => `${METRIC_CATEGORY_PREFIX}${view}:${group}`;

/** Lanes of a timeline category built here, in envelope lane order (null for other categories). */
export function categoryLanes(def: CategoryDef, lanesById: ReadonlyMap<string, ViewLane[]>): ViewLane[] | null {
  return lanesById.get(def.id) ?? null;
}

function seriesOf(l: ViewLane): CategorySeries {
  const detail = l.label !== l.metricName ? l.metricName : "";
  const ipc = l.peakIpc && l.ipcPerValue ? { perValue: l.ipcPerValue, peak: l.peakIpc } : undefined;
  return { key: laneKey(l.lane), name: l.label, unit: l.unit, maxValue: l.maxValue > 0 ? l.maxValue : 1, color: l.color ?? undefined, detail, ipc };
}

/** One view group as a timeline category: stacked (stall cycles) → one stacked row up to the full scale; otherwise
 *  one row per lane, collapsed to a heat strip of the highest lane relative to its axis. */
export function groupCategory(view: MetricView, g: ViewGroup, defaultMode: CategoryMode): CategoryDef {
  const series = g.lanes.map(seriesOf);
  // metricSeries: a click on a lane makes it the stats panel's metric
  const gapLabel = g.lanes.some((l) => l.lane.metricIndex >= MEM_LANE_BASE) ? NEEDS_SAMPLES_LABEL : NOT_LOADED_LABEL;
  const base = { id: groupCategoryId(view.id, g.id), name: g.label, series, defaultMode, gapLabel, metricSeries: true };
  if (g.stacked) {
    const full = Math.max(...g.lanes.map((l) => l.maxValue), 1);
    const rows: CategoryRow[] = [{ kind: "stacked", name: g.label, series: series.map((_, i) => i), normalize: false, maxValue: full, unit: series[0]?.unit }];
    return { ...base, kind: "stacked", normalize: false, rows, summary: { kind: "argmax" } };
  }
  return { ...base, kind: "lanes", summary: { kind: "max" } };
}

/** Default mode of a view's groups: the Overview fully expanded, other views their first two groups. */
export function defaultGroupMode(view: MetricView, groupIndex: number): CategoryMode {
  return view.id === DEFAULT_METRIC_VIEW || groupIndex < 2 ? "expanded" : "collapsed";
}

export interface MetricCategories {
  defs: CategoryDef[];
  /** Lanes of each category id, in series order. */
  lanes: Map<string, ViewLane[]>;
}

/** Timeline categories of the selected view (none = null) plus the pinned metrics (when any), pinned first. */
export function metricCategories(view: MetricView | null, pinned: readonly ViewLane[]): MetricCategories {
  const defs: CategoryDef[] = [];
  const lanes = new Map<string, ViewLane[]>();
  if (pinned.length) {
    const p: ViewGroup = { id: "pinned", label: "Pinned metrics", stacked: false, lanes: [...pinned], stats: [] };
    const def = { ...groupCategory({ id: "pinned", label: "Pinned", description: "", groups: [p] }, p, "expanded"), id: PINNED_CATEGORY };
    defs.push(def);
    lanes.set(def.id, p.lanes);
  }
  view?.groups.forEach((g, i) => {
    const def = groupCategory(view, g, defaultGroupMode(view, i));
    defs.push(def);
    lanes.set(def.id, g.lanes);
  });
  return { defs, lanes };
}

// ---------------------------------------------------------------------------------------------------------
// Packed lanes

export interface DecodedMetricLanes {
  env: CategoryEnvelope;
  lanes: number;
  bucketNs: number;
}

/** get_metric_lanes buffer → envelope with `loaded` = the time spans where every lane has a value source (flat
 *  [t0, t1, …]) and, when the backend sends the source trailer, `approx` (spans drawn from bucket means, flat
 *  [t0, t1, bucketNs, …]), `laneSources` and `samplesInRange`. null if malformed. */
export function decodeMetricLanes(buf: ArrayBuffer): DecodedMetricLanes | null {
  const d = decodeCategoryEnvelope(buf);
  if (!d) return null;
  const off = CATEGORY_ENVELOPE_HEADER_BYTES + d.lanes * d.env.buckets * 12;
  if (off + 4 > buf.byteLength) return null;
  const dv = new DataView(buf);
  const n = dv.getUint32(off, true);
  if (off + 4 + n * METRIC_LANES_SPAN_BYTES > buf.byteLength) return null;
  const loaded = new Float64Array(n * 2);
  for (let k = 0; k < n * 2; k++) loaded[k] = dv.getFloat64(off + 4 + k * 8, true);
  const env = { ...d.env, loaded };
  // the source trailer (model::pack_metric_lanes_ext), when present and whole
  let o = off + 4 + n * METRIC_LANES_SPAN_BYTES;
  if (o + 12 <= buf.byteLength) {
    const samplesInRange = dv.getFloat64(o, true);
    const m = dv.getUint32(o + 8, true);
    o += 12;
    if (o + m * METRIC_LANES_APPROX_BYTES + d.lanes <= buf.byteLength) {
      const approx = new Float64Array(m * 3);
      for (let k = 0; k < m * 3; k++) approx[k] = dv.getFloat64(o + k * 8, true);
      o += m * METRIC_LANES_APPROX_BYTES;
      const laneSources = new Uint8Array(buf.slice(o, o + d.lanes));
      return { env: { ...env, approx, laneSources, samplesInRange: Number.isFinite(samplesInRange) ? samplesInRange : undefined }, lanes: d.lanes, bucketNs: d.bucketNs };
    }
  }
  return { env, lanes: d.lanes, bucketNs: d.bucketNs };
}

/** The source trailer of packMetricLanes (optional). */
export interface LaneSourcesIn {
  samplesInRange: number;
  /** [start, end, bucketNs] spans drawn from bucket means. */
  approx: readonly [number, number, number][];
  /** One flag per lane (LANE_FROM_SAMPLES | LANE_FROM_BUCKETS). */
  flags: readonly number[];
}

/** Inverse of decodeMetricLanes (mock backend, tests). `values` = buckets × lanes × 3 floats. */
export function packMetricLanes(lanes: number, buckets: number, t0: number, bucketNs: number, values: ArrayLike<number>, loaded: readonly [number, number][], src?: LaneSourcesIn): ArrayBuffer {
  const off = CATEGORY_ENVELOPE_HEADER_BYTES + lanes * buckets * 12;
  const ext = src ? 12 + src.approx.length * METRIC_LANES_APPROX_BYTES + lanes : 0;
  const base = off + 4 + loaded.length * METRIC_LANES_SPAN_BYTES;
  const buf = new ArrayBuffer(base + ext);
  const dv = new DataView(buf);
  dv.setUint32(0, lanes, true);
  dv.setUint32(4, buckets, true);
  dv.setFloat64(8, t0, true);
  dv.setFloat64(16, bucketNs, true);
  new Float32Array(buf, CATEGORY_ENVELOPE_HEADER_BYTES, lanes * buckets * 3).set(values);
  dv.setUint32(off, loaded.length, true);
  loaded.forEach(([a, b], k) => {
    dv.setFloat64(off + 4 + k * 16, a, true);
    dv.setFloat64(off + 12 + k * 16, b, true);
  });
  if (src) {
    dv.setFloat64(base, src.samplesInRange, true);
    dv.setUint32(base + 8, src.approx.length, true);
    src.approx.forEach(([a, b, w], k) => {
      dv.setFloat64(base + 12 + k * 24, a, true);
      dv.setFloat64(base + 20 + k * 24, b, true);
      dv.setFloat64(base + 28 + k * 24, w, true);
    });
    const fo = base + 12 + src.approx.length * METRIC_LANES_APPROX_BYTES;
    for (let k = 0; k < lanes; k++) dv.setUint8(fo + k, src.flags[k] ?? 0);
  }
  return buf;
}

// ---------------------------------------------------------------------------------------------------------
// Bucket means vs samples (docs/ALL_METRICS.md "Bucket aggregates")

export { approxBucketAt, bucketNote, formatBucketNs, laneFromBuckets } from "../timeline/categories.ts";

/** Flat spans of `loaded` not in `approx`: where every lane is drawn from samples. */
export function sampleSpans(loaded: ArrayLike<number> | undefined, approx: ArrayLike<number> | undefined): Float64Array {
  if (!loaded) return new Float64Array(0);
  const out: number[] = [];
  for (let i = 0; i + 1 < loaded.length; i += 2) {
    let t = loaded[i];
    const e = loaded[i + 1];
    if (approx)
      for (let k = 0; k + 2 < approx.length; k += 3) {
        const a = approx[k];
        const b = approx[k + 1];
        if (b <= t || a >= e) continue;
        if (a > t) out.push(t, a);
        t = Math.max(t, b);
      }
    if (e > t) out.push(t, e);
  }
  return Float64Array.from(out);
}

export interface MetricFetchPlan {
  /** Ask for the samples of the visible span (zoomed in under SAMPLE_ZOOM_SAMPLES samples). */
  samples: boolean;
  /** Ask for bucket aggregates of the visible span. */
  buckets: boolean;
}

/** What a view category needs after its envelope arrived: the samples when zoomed in far enough (fewer than
 *  SAMPLE_ZOOM_SAMPLES samples in view) and some part of the span is not drawn from samples; else bucket aggregates
 *  when some part has no source, or is drawn from buckets much coarser than the view wants (`wantNs`: the bucket
 *  length the view would like, about span / 1024). `samplesInRange` unknown (older backend): the old rule, samples
 *  for whatever is missing. */
export function metricFetchPlan(
  env: { loaded?: ArrayLike<number>; approx?: ArrayLike<number>; samplesInRange?: number; t0?: number; t1?: number; buckets?: number },
  view: ViewRange,
  durationNs: number,
  wantNs: number,
): MetricFetchPlan {
  const missing = missingSpans(env.loaded, view, durationNs).length > 0;
  if (env.samplesInRange === undefined) return { samples: missing, buckets: false };
  if (env.samplesInRange <= SAMPLE_ZOOM_SAMPLES) {
    // an output bucket straddling the view's edge may stay a bucket mean (its samples reach past the window): the
    // view is drawn from samples when only its edge buckets are not
    const edge = env.t0 !== undefined && env.t1 !== undefined && env.buckets ? (env.t1 - env.t0) / env.buckets : 0;
    const inner = view.endNs - view.startNs > 4 * edge ? { startNs: view.startNs + edge, endNs: view.endNs - edge } : view;
    const notSamples = missingSpans(sampleSpans(env.loaded, env.approx), inner, durationNs).length > 0;
    return { samples: notSamples, buckets: false };
  }
  let coarse = false;
  const a = Math.max(0, view.startNs);
  const b = Math.min(durationNs, view.endNs);
  if (env.approx)
    for (let k = 0; k + 2 < env.approx.length; k += 3)
      if (env.approx[k + 1] > a && env.approx[k] < b && env.approx[k + 2] > wantNs * 2.5) coarse = true;
  return { samples: false, buckets: missing || coarse };
}

/** Parts of [view.startNs, view.endNs) (clamped to the trace) not covered by the flat stored spans. */
export function missingSpans(loaded: ArrayLike<number> | undefined, view: ViewRange, durationNs: number): [number, number][] {
  const a = Math.max(0, view.startNs);
  const b = Math.min(durationNs, view.endNs);
  if (!(b > a)) return [];
  if (!loaded) return [];
  const out: [number, number][] = [];
  let t = a;
  for (let i = 0; i + 1 < loaded.length; i += 2) {
    const s = loaded[i];
    const e = loaded[i + 1];
    if (e <= t) continue;
    if (s >= b) break;
    if (s > t) out.push([t, s]);
    t = Math.max(t, e);
    if (t >= b) break;
  }
  if (t < b) out.push([t, b]);
  return out;
}

/** Merge a fetched window into flat stored spans (sorted, touching spans joined): what the UI expects once an
 *  on-demand request is served. */
export function mergeSpans(loaded: ArrayLike<number>, add: [number, number]): Float64Array {
  const spans: [number, number][] = [];
  for (let i = 0; i + 1 < loaded.length; i += 2) spans.push([loaded[i], loaded[i + 1]]);
  spans.push(add);
  spans.sort((x, y) => x[0] - y[0]);
  const out: number[] = [];
  for (const [s, e] of spans) {
    if (!(e > s)) continue;
    const n = out.length;
    if (n && s <= out[n - 1]) out[n - 1] = Math.max(out[n - 1], e);
    else out.push(s, e);
  }
  return Float64Array.from(out);
}

// ---------------------------------------------------------------------------------------------------------
// Pinned metrics and pass columns

/** A pinned metric, persisted by name (metric indices may differ between GPUs / catalogs). */
export interface PinnedRef {
  name: string;
  sub: string;
  scale: LaneSpec["scale"];
}

/** The lane of a metric as its home view shows it (unit, scale, axis), else its base sub-metric. */
export function laneForMetric(m: CatalogMetric, views: readonly MetricView[], subIndex?: number): ViewLane | null {
  for (const v of views)
    for (const g of v.groups)
      for (const l of g.lanes) if (l.lane.metricIndex === m.metricIndex && (subIndex === undefined || l.lane.subIndex === subIndex)) return l;
  const sub = m.subs.find((s) => s.subIndex === (subIndex ?? 0)) ?? m.subs[0];
  if (!sub || (sub.subIndex !== 0 && !sub.derivation)) return null;
  const pct = sub.unit.startsWith("%");
  const max = pct ? 100 : sub.subIndex === 0 && m.maxValue && m.maxValue > 0 ? m.maxValue : 1;
  return {
    lane: { metricIndex: m.metricIndex, subIndex: sub.subIndex, scale: "none" },
    metricName: m.name,
    label: m.name,
    unit: sub.unit,
    maxValue: max,
    color: null,
    sums: sub.kind === "count",
    passUnit: sub.unit,
  };
}

export function pinnedRefOf(l: ViewLane, catalog: readonly CatalogMetric[]): PinnedRef {
  const m = catalog.find((x) => x.metricIndex === l.lane.metricIndex);
  const sub = m?.subs.find((s) => s.subIndex === l.lane.subIndex)?.name ?? String(l.lane.subIndex);
  return { name: l.metricName, sub, scale: l.lane.scale };
}

/** Pinned refs → lanes of this trace (unknown metrics dropped). */
export function resolvePinned(refs: readonly PinnedRef[], catalog: readonly CatalogMetric[], views: readonly MetricView[]): ViewLane[] {
  const out: ViewLane[] = [];
  for (const r of refs) {
    const m = catalog.find((x) => x.name === r.name);
    if (!m) {
      // a computed lane of a view (the Memory view's calibrated lanes, metric index >= MEM_LANE_BASE) has no catalog entry
      const v = views.flatMap((x) => x.groups.flatMap((g) => g.lanes)).find((l) => l.metricName === r.name && l.lane.metricIndex >= MEM_LANE_BASE);
      if (v && !out.some((x) => laneKey(x.lane) === laneKey(v.lane))) out.push(v);
      continue;
    }
    const sub = m.subs.find((s) => s.name === r.sub) ?? m.subs[0];
    const l = laneForMetric(m, views, sub?.subIndex);
    if (l && !out.some((x) => laneKey(x.lane) === laneKey(l.lane))) out.push(l);
  }
  return out;
}

export interface MetricColumn {
  /** Column id (laneKey). */
  id: string;
  name: string;
  /** Unit of the per-pass value. */
  unit: string;
  lane: LaneSpec;
  sums: boolean;
}

/** Pass-table columns of a view (each group's `stats` lanes) and the pinned metrics, without duplicates. */
export function metricColumns(view: MetricView | null, pinned: readonly ViewLane[]): MetricColumn[] {
  const out: MetricColumn[] = [];
  const add = (l: ViewLane) => {
    const id = laneKey(l.lane);
    if (!out.some((c) => c.id === id)) out.push({ id, name: l.label, unit: l.passUnit, lane: l.lane, sums: l.sums });
  };
  pinned.forEach(add);
  view?.groups.forEach((g) => g.stats.forEach((i) => g.lanes[i] && add(g.lanes[i])));
  return out;
}

// ---------------------------------------------------------------------------------------------------------
// Browser search

/** Catalog metrics matching every whitespace-separated word (name, counter id, description, view, group). */
export function searchCatalog(catalog: readonly CatalogMetric[], query: string): CatalogMetric[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (!words.length) return catalog.slice();
  return catalog.filter((m) => {
    const hay = `${m.name} ${m.fullId} ${m.description} ${m.view} ${m.group}`.toLowerCase();
    return words.every((w) => hay.includes(w));
  });
}

// ---------------------------------------------------------------------------------------------------------
// Preferences

const PREFS_KEY = "hodr-profiler.metrics.v1";
export interface MetricPrefs {
  view: string;
  pinned: PinnedRef[];
}

export function loadMetricPrefs(): MetricPrefs {
  const out: MetricPrefs = { view: DEFAULT_METRIC_VIEW, pinned: [] };
  try {
    if (typeof localStorage === "undefined") return out;
    const p = JSON.parse(localStorage.getItem(PREFS_KEY) ?? "{}") as Partial<MetricPrefs>;
    if (typeof p.view === "string") out.view = p.view;
    if (Array.isArray(p.pinned))
      out.pinned = p.pinned.filter((x): x is PinnedRef => !!x && typeof x.name === "string" && typeof x.sub === "string").map((x) => ({ name: x.name, sub: x.sub, scale: x.scale === "stall" || x.scale === "pipe" ? x.scale : "none" }));
  } catch {
    /* storage unavailable or corrupt: defaults */
  }
  return out;
}

export function saveMetricPrefs(p: MetricPrefs): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.setItem(PREFS_KEY, JSON.stringify(p));
  } catch {
    /* storage unavailable */
  }
}
