// GPU instance packing (pure, node-testable). Built once per trace (static rects) or once per lane update.
//
// Rect instance, 8 × 32-bit words (32 bytes), matching `struct Rect` in gpuShaders.ts:
//   0 hi    i32  floor(start / 2^16)          — start time split so the shader subtracts the big part exactly
//   1 lo    f32  start - hi·2^16 (0..65536 ns) — f32 keeps 1/256 ns here, whatever the absolute time
//   2 dur   f32  duration, ns
//   3 color u32  rgba8 (unpack4x8unorm)
//   4 rowKind u32  row (16 bits; ROW_FULL = whole plot height) | kind << 16
//   5 yr    u32  unorm16x2: top / bottom of the rect as fractions of the row height
//   6 passKey u32 pass key (highlight), 0xFFFFFFFF for non-actions
//   7 id    u32  action id (selection) or range id (range highlight), 0xFFFFFFFF otherwise
//
// Line instance (metric mean), 8 words, matching `struct Line`:
//   0 hi i32 | 1 lo f32 | 2 dt f32 (t1 - t0) | 3 v0 f32 | 4 v1 f32 (fractions of row height from the bottom)
//   5 color u32 | 6 row u32 | 7 pad

import { LANE_COLORS, markerColor, packRGBA, passColor, pipelineColor, RANGE_COLORS, unnamedPipelineColor, type RGB } from "./color.ts";
import { RANGE_ROW_KIND, rangeKey, RK, type ActionArrays, type RangeArrays, type TimelineModel } from "./model.ts";
import type { SeriesEnvelope } from "../api/types.ts";
import type { CategoryEnvelope } from "./types.ts";
import { barStack, categoryGaps, envSeries, isLowConfidence, type CategoryScene, type ResolvedCategory, type ResolvedRow, type StallBarsIndex } from "./categories.ts";

export const WORDS = 8;
export const TIME_SPLIT = 65536; // 2^16 ns
export const ROW_FULL = 0xffff;
export const NONE = 0xffffffff;

/** Instance kinds; the shader switches on these. */
export const K = {
  action: 0,
  marker: 1,
  frameLane: 2,
  frameBand: 3,
  context: 4,
  hatch: 5,
  coverage: 6,
  band: 7,
  /** Queue range (submit, command buffer, named pipeline, barrier). */
  range: 8,
  /** Pipeline without a debug name: drawn hatched. */
  rangeUnnamed: 9,
} as const;

/** Range rect vertical extent within its row. */
export const RANGE_Y: readonly [number, number] = [0.12, 0.88];

export function splitTime(t: number): [number, number] {
  const hi = Math.floor(t / TIME_SPLIT);
  return [hi, t - hi * TIME_SPLIT];
}

export function packUnorm16x2(a: number, b: number): number {
  const q = (v: number) => Math.max(0, Math.min(65535, Math.round(v * 65535)));
  return (q(a) | (q(b) << 16)) >>> 0;
}

/** Growable instance array (32-byte records). */
export class InstanceWriter {
  u32: Uint32Array;
  i32: Int32Array;
  f32: Float32Array;
  n = 0;
  constructor(capacity: number) {
    const buf = new ArrayBuffer(Math.max(1, capacity) * WORDS * 4);
    this.u32 = new Uint32Array(buf);
    this.i32 = new Int32Array(buf);
    this.f32 = new Float32Array(buf);
  }
  private grow(): void {
    const buf = new ArrayBuffer(this.u32.byteLength * 2);
    const u = new Uint32Array(buf);
    u.set(this.u32);
    this.u32 = u;
    this.i32 = new Int32Array(buf);
    this.f32 = new Float32Array(buf);
  }
  rect(start: number, dur: number, color: number, row: number, kind: number, y0: number, y1: number, pass = NONE, id = NONE): void {
    if (this.n * WORDS >= this.u32.length) this.grow();
    const o = this.n * WORDS;
    const [hi, lo] = splitTime(start);
    this.i32[o] = hi;
    this.f32[o + 1] = lo;
    this.f32[o + 2] = Math.max(0, dur);
    this.u32[o + 3] = color;
    this.u32[o + 4] = ((row & 0xffff) | (kind << 16)) >>> 0;
    this.u32[o + 5] = packUnorm16x2(y0, y1);
    this.u32[o + 6] = pass >>> 0;
    this.u32[o + 7] = id >>> 0;
    this.n++;
  }
  line(t0: number, t1: number, v0: number, v1: number, color: number, row: number): void {
    if (this.n * WORDS >= this.u32.length) this.grow();
    const o = this.n * WORDS;
    const [hi, lo] = splitTime(t0);
    this.i32[o] = hi;
    this.f32[o + 1] = lo;
    this.f32[o + 2] = t1 - t0;
    this.f32[o + 3] = v0;
    this.f32[o + 4] = v1;
    this.u32[o + 5] = color;
    this.u32[o + 6] = row;
    this.u32[o + 7] = 0;
    this.n++;
  }
  /** The used part, as words. */
  words(): Uint32Array {
    return this.u32.subarray(0, this.n * WORDS);
  }
}

// Palette for structural elements (gamma-encoded sRGB 0..1).
export const COLORS = {
  background: [0.075, 0.082, 0.098] as RGB,
  frameLaneA: [0.2, 0.218, 0.255] as RGB,
  frameLaneB: [0.145, 0.157, 0.184] as RGB,
  /** Mean of the two, used when frames are too narrow to alternate without flicker. */
  frameLaneMean: [0.172, 0.187, 0.22] as RGB,
  contextTarget: [0.22, 0.28, 0.36] as RGB,
  contextForeign: [0.82, 0.24, 0.24] as RGB,
  hatch: [0.92, 0.25, 0.25] as RGB,
};

const c = (rgb: RGB, a = 1) => packRGBA(rgb[0], rgb[1], rgb[2], a);

export interface StaticInstances {
  words: Uint32Array;
  /** Drawn before the metric lanes: bands, lanes, markers, actions. */
  segA: [first: number, count: number];
  /** Drawn after the lanes: hatch and coverage veils. */
  segB: [first: number, count: number];
  /** Range rects per RK code (submit, command buffer, pipeline, barrier), drawn only when that row kind is on. */
  rangeSegs: [first: number, count: number][];
}

/** Colour of one range (rgba8 for the instance buffer). Cached per name by the caller for pipelines. */
export function rangeRGB(r: RangeArrays, names: string[], id: number): RGB {
  switch (r.kind[id]) {
    case RK.submit:
      return RANGE_COLORS.submit;
    case RK.commandBuffer:
      return RANGE_COLORS.commandBuffer;
    case RK.barrier:
      return RANGE_COLORS.barrier;
    case RK.pipeline: {
      const name = names[r.nameIdx[id]] ?? "";
      return r.named[id] ? pipelineColor(name) : unnamedPipelineColor(name);
    }
    default:
      return RANGE_COLORS.sync;
  }
}

/** All per-trace rects, in draw order. Rows are indices into model.staticRows. */
export function buildStaticInstances(m: TimelineModel): StaticInstances {
  const a = m.actions;
  const w = new InstanceWriter(a.count + m.ranges.count + m.data.markers.length + m.frameStart.length * 2 + m.contexts.length * 2 + 8);

  // full-height alternate-frame bands (faded out by the shader when frames get narrow)
  const band = packRGBA(1, 1, 1, 0.035);
  for (let i = 1; i < m.frameStart.length; i += 2)
    w.rect(m.frameStart[i], m.frameEnd[i] - m.frameStart[i], band, ROW_FULL, K.frameBand, 0, 1);
  // frames lane
  if (m.framesRow >= 0) {
    const ca = c(COLORS.frameLaneA);
    const cb = c(COLORS.frameLaneB);
    for (let i = 0; i < m.frameStart.length; i++)
      w.rect(m.frameStart[i], m.frameEnd[i] - m.frameStart[i], (m.frameNumber[i] & 1) === 0 ? ca : cb, m.framesRow, K.frameLane, 0.08, 0.92);
  }
  // contexts lane
  if (m.contextRow >= 0)
    for (const ctx of m.contexts)
      w.rect(ctx.start, ctx.end - ctx.start, c(ctx.target ? COLORS.contextTarget : COLORS.contextForeign), m.contextRow, K.context, 0.12, 0.88);
  // markers
  const markerCache = new Map<string, number>();
  m.data.markers.forEach((mk) => {
    const row = m.markerRowOf.get(`${mk.queueRow}:${mk.depth}`);
    if (row === undefined) return;
    let col = markerCache.get(mk.name);
    if (col === undefined) markerCache.set(mk.name, (col = c(markerColor(mk.name))));
    w.rect(mk.startNs, mk.endNs - mk.startNs, col, row, K.marker, 0.06, 0.94);
  });
  // actions, in id order
  const passCache = new Map<number, number>();
  for (let i = 0; i < a.count; i++) {
    const row = m.actionsRowOf.get(a.queueRow[i]);
    if (row === undefined) continue;
    const pk = a.passKey[i];
    let col = passCache.get(pk);
    if (col === undefined) passCache.set(pk, (col = c(passColor(pk))));
    w.rect(a.start[i], a.end[i] - a.start[i], col, row, K.action, 0.1, 0.9, pk, i);
  }
  const segA: [number, number] = [0, w.n];

  // queue ranges, one segment per kind (in id order within it)
  const rg = m.ranges;
  const names = m.data.rangeNames ?? [];
  const rangeSegs: [number, number][] = [];
  const pipeCache = new Map<number, number>();
  for (let k = 0; k < RANGE_ROW_KIND.length; k++) {
    const first = w.n;
    if (RANGE_ROW_KIND[k])
      for (const q of m.queueRows) {
        const idx = m.rangeIndex.get(rangeKey(q, k));
        const row = m.rangeRowOf.get(rangeKey(q, k));
        if (!idx || row === undefined) continue;
        const fixed = k === RK.pipeline ? 0 : c(rangeRGB(rg, names, idx.ids[0] ?? 0));
        for (let p = 0; p < idx.n; p++) {
          const id = idx.ids[p];
          let col = fixed;
          if (k === RK.pipeline) {
            const key = rg.nameIdx[id] * 2 + rg.named[id];
            const cached = pipeCache.get(key);
            if (cached === undefined) pipeCache.set(key, (col = c(rangeRGB(rg, names, id))));
            else col = cached;
          }
          const kind = k === RK.pipeline && !rg.named[id] ? K.rangeUnnamed : K.range;
          w.rect(rg.start[id], rg.end[id] - rg.start[id], col, row, kind, RANGE_Y[0], RANGE_Y[1], NONE, id);
        }
      }
    rangeSegs.push([first, w.n - first]);
  }
  const rangesEnd = w.n;

  // interference hatch over every row
  const hatch = c(COLORS.hatch);
  for (const ctx of m.contexts) if (!ctx.target) w.rect(ctx.start, ctx.end - ctx.start, hatch, ROW_FULL, K.hatch, 0, 1);
  // light veil over everything after metric coverage (lanes get a darker one in the lane buffer)
  const cov = m.data.metricCoverageEndNs;
  if (cov !== null && cov < m.extentNs) w.rect(cov, coverageVeilDur(m.extentNs, cov), packRGBA(0.6, 0.6, 0.65, 0.05), ROW_FULL, K.coverage, 0, 1);
  const segB: [number, number] = [rangesEnd, w.n - rangesEnd];
  return { words: w.words(), segA, segB, rangeSegs };
}

function coverageVeilDur(extent: number, cov: number): number {
  return extent * 1.1 - cov + 1e6;
}

export interface LaneInput {
  /** Row index (static rows + lane index). */
  row: number;
  laneIndex: number;
  maxValue: number;
  envelope: SeriesEnvelope | null;
}

export interface LaneInstances {
  rects: Uint32Array;
  lines: Uint32Array;
  rectCount: number;
  lineCount: number;
}

/** Bucket end for bucket i: next bucket start, or start + previous width. */
export function bucketEnd(t: ArrayLike<number>, i: number): number {
  if (i + 1 < t.length) return t[i + 1];
  if (i > 0) return t[i] + (t[i] - t[i - 1]);
  return t[i] + 1;
}

/** Envelope bands (min..max) as rects, mean as line segments between bucket centres, coverage veil per lane. */
export function buildLaneInstances(lanes: LaneInput[], extentNs: number, coverageEndNs: number | null): LaneInstances {
  let total = 0;
  for (const l of lanes) total += l.envelope ? l.envelope.t.length : 0;
  const rects = new InstanceWriter(total + lanes.length + 1);
  const lines = new InstanceWriter(total + 1);
  for (const l of lanes) {
    const env = l.envelope;
    if (!env) continue;
    const rgb = LANE_COLORS[l.laneIndex % LANE_COLORS.length];
    const bandCol = c(rgb, 0.33);
    const lineCol = c(rgb, 1);
    const inv = l.maxValue > 0 ? 1 / l.maxValue : 1;
    const n = Math.min(env.t.length, env.min.length, env.max.length, env.mean.length);
    let prevX = NaN;
    let prevV = NaN;
    for (let i = 0; i < n; i++) {
      const t0 = env.t[i];
      const t1 = bucketEnd(env.t, i);
      const lo = env.min[i];
      const hi = env.max[i];
      const mean = env.mean[i];
      if (isFinite(lo) && isFinite(hi)) rects.rect(t0, t1 - t0, bandCol, l.row, K.band, 1 - Math.min(1, Math.max(0, hi * inv)), 1 - Math.min(1, Math.max(0, lo * inv)));
      const x = (t0 + t1) / 2;
      if (isFinite(mean)) {
        const v = Math.min(1, Math.max(0, mean * inv));
        if (isFinite(prevV)) lines.line(prevX, x, prevV, v, lineCol, l.row);
        prevX = x;
        prevV = v;
      } else {
        prevV = NaN;
      }
    }
  }
  if (coverageEndNs !== null && coverageEndNs < extentNs)
    for (const l of lanes) rects.rect(coverageEndNs, coverageVeilDur(extentNs, coverageEndNs), packRGBA(0.04, 0.04, 0.05, 0.6), l.row, K.coverage, 0, 1);
  return { rects: rects.words(), lines: lines.words(), rectCount: rects.n, lineCount: lines.n };
}

// ------------------------------------------------------------------------------------------- categories

/** Category draw kinds (same values as CK in gpuShaders.ts). */
export const CAT_KIND = { lines: 0, stack: 1, argmax: 2, max: 3, bars: 4 } as const;
/** Bytes per CatDesc slot in the uniform buffer (dynamic-offset alignment). */
export const CAT_DESC_STRIDE = 256;
export const CAT_DESC_BYTES = 64;

/** Vertical extent (fractions of the row) per draw kind. */
export const CAT_Y = {
  strip: [0.1, 0.9] as const,
  lines: [0.08, 0.94] as const,
  stack: [0.04, 0.96] as const,
  bars: [0.08, 0.92] as const,
};

/** One category draw: a row slot (summary strip or expanded row) and what to draw there. */
export interface CatDraw {
  cat: number;
  /** Absolute row slot. */
  row: number;
  /** Expanded row index within the category; -1 = the summary strip. */
  catRow: number;
  kind: number;
  /** First entry in the series table and entry count (bars: the stall types). */
  tabOff: number;
  n: number;
  /** bit 0: normalised; bit 1 (argmax): intensity = total × invMax. */
  flags: number;
  invMax: number;
  y0: number;
  y1: number;
  /** Highest series index read (the envelope must have more series), -1 for bars. */
  maxSeries: number;
}

/**
 * Draw list (one per category row slot, in slot order) and the series table (vec4u per entry: series index,
 * rgba8, f32 bits of 1/maxValue, 0) for the categories. Depends on the definitions and the stall types only.
 */
export function planCategoryDraws(scene: CategoryScene): { draws: CatDraw[]; table: Uint32Array } {
  const tab: number[] = [];
  const f = new Float32Array(1);
  const u = new Uint32Array(f.buffer);
  const addTab = (cat: ResolvedCategory, series: number[]): number => {
    const off = tab.length / 4;
    for (const s of series) {
      f[0] = cat.series[s].inv;
      tab.push(s, cat.series[s].u32, u[0], 0);
    }
    return off;
  };
  const draws: CatDraw[] = [];
  scene.cats.forEach((cat, ci) => {
    const slot0 = scene.slot0[ci];
    const rowDraw = (r: ResolvedRow, row: number, catRow: number, strip: boolean): CatDraw => {
      if (r.kind === "bars") {
        const bars = scene.bars;
        const off = tab.length / 4;
        if (bars) for (let k = 0; k < bars.typeCount; k++) tab.push(k, bars.u32[k], 0, 0);
        const y = strip ? CAT_Y.strip : CAT_Y.bars;
        return { cat: ci, row, catRow, kind: CAT_KIND.bars, tabOff: off, n: bars ? bars.typeCount : 0, flags: 1, invMax: 1, y0: y[0], y1: y[1], maxSeries: -1 };
      }
      const y = strip ? CAT_Y.strip : r.kind === "stacked" ? CAT_Y.stack : CAT_Y.lines;
      return {
        cat: ci,
        row,
        catRow,
        kind: r.kind === "stacked" ? CAT_KIND.stack : CAT_KIND.lines,
        tabOff: addTab(cat, r.series),
        n: r.series.length,
        flags: r.normalize ? 1 : 0,
        invMax: r.maxValue > 0 ? 1 / r.maxValue : 1,
        y0: y[0],
        y1: y[1],
        maxSeries: Math.max(-1, ...r.series),
      };
    };
    const sm = cat.summary;
    if (sm.kind === "bars" || sm.kind === "row") draws.push(rowDraw(cat.rows[sm.row], slot0, -1, true));
    else
      draws.push({
        cat: ci,
        row: slot0,
        catRow: -1,
        kind: sm.kind === "max" ? CAT_KIND.max : CAT_KIND.argmax,
        tabOff: addTab(cat, sm.series),
        n: sm.series.length,
        flags: (sm.normalize ? 1 : 0) | (sm.totalMax > 0 ? 2 : 0),
        invMax: sm.totalMax > 0 ? 1 / sm.totalMax : 1,
        y0: CAT_Y.strip[0],
        y1: CAT_Y.strip[1],
        maxSeries: Math.max(-1, ...sm.series),
      });
    cat.rows.forEach((r, i) => draws.push(rowDraw(r, slot0 + 1 + i, i, false)));
  });
  if (!tab.length) tab.push(0, 0, 0, 0);
  return { draws, table: Uint32Array.from(tab) };
}

/** CatDesc uniforms for every draw, CAT_DESC_STRIDE apart (layout: `struct D` in gpuShaders.ts CAT_WGSL). */
export function packCatDescs(draws: CatDraw[], data: (CategoryEnvelope | null)[], barsWords: number): ArrayBuffer {
  const buf = new ArrayBuffer(Math.max(1, draws.length) * CAT_DESC_STRIDE);
  const i32 = new Int32Array(buf);
  const u32 = new Uint32Array(buf);
  const f32 = new Float32Array(buf);
  draws.forEach((d, i) => {
    const o = (i * CAT_DESC_STRIDE) / 4;
    const env = d.kind === CAT_KIND.bars ? null : data[d.cat];
    if (env) {
      const [hi, lo] = splitTime(env.t0);
      i32[o] = hi;
      f32[o + 1] = lo;
      f32[o + 2] = env.buckets > 0 ? (env.t1 - env.t0) / env.buckets : 0;
      u32[o + 3] = env.buckets;
      u32[o + 4] = envSeries(env);
    }
    u32[o + 5] = d.tabOff;
    u32[o + 6] = d.n;
    u32[o + 7] = d.row;
    u32[o + 8] = d.kind;
    u32[o + 9] = d.flags;
    f32[o + 10] = d.invMax;
    u32[o + 11] = barsWords;
    f32[o + 12] = d.y0;
    f32[o + 13] = d.y1;
  });
  return buf;
}

/** Words per stall-bar record in the GPU buffer: hi, lo, dur, flags, then typeCount unorm16 stack tops. */
export function barWords(typeCount: number): number {
  return 4 + Math.ceil(typeCount / 2);
}

/** Stall bars in index (start) order for the GPU (see CAT_WGSL). Built once per bars object / trace. */
export function packStallBarsGpu(b: StallBarsIndex, actions: ActionArrays): Uint32Array {
  const T = b.typeCount;
  const W = barWords(T);
  const n = b.index.n;
  const buf = new ArrayBuffer(Math.max(1, n) * W * 4);
  const u32 = new Uint32Array(buf);
  const i32 = new Int32Array(buf);
  const f32 = new Float32Array(buf);
  const tops = new Float64Array(T);
  for (let p = 0; p < n; p++) {
    const rec = b.index.ids[p];
    const a = b.actionId[rec];
    const o = p * W;
    const [hi, lo] = splitTime(actions.start[a]);
    i32[o] = hi;
    f32[o + 1] = lo;
    f32[o + 2] = Math.max(0, actions.end[a] - actions.start[a]);
    u32[o + 3] = (isLowConfidence(b, rec) ? 1 : 0) << 24;
    barStack(b, rec, tops);
    for (let k = 0; k < T; k++) {
      const q = Math.max(0, Math.min(65535, Math.round(tops[k] * 65535)));
      u32[o + 4 + (k >> 1)] |= q << ((k & 1) * 16);
    }
  }
  return u32.subarray(0, Math.max(1, n) * W);
}

/** "not analysed" / "not loaded" veils: one rect per gap (categoryGaps) per row slot of each category. */
export function buildCategoryVeils(scene: CategoryScene, slotCount: number): Uint32Array {
  if (!scene.cats.length) return new Uint32Array(0);
  const gaps = scene.cats.map((_, ci) => categoryGaps(scene, ci));
  const first = scene.slot0[0];
  const slots = (ci: number) => (ci + 1 < scene.cats.length ? scene.slot0[ci + 1] : first + slotCount) - scene.slot0[ci];
  let n = 0;
  gaps.forEach((g, ci) => (n += g.length * Math.max(0, slots(ci))));
  if (!n) return new Uint32Array(0);
  const w = new InstanceWriter(n + 1);
  const col = packRGBA(0.04, 0.04, 0.05, 0.62);
  gaps.forEach((g, ci) => {
    const s0 = scene.slot0[ci];
    for (let r = s0; r < s0 + slots(ci); r++) for (const [s, e] of g) w.rect(s, e - s, col, r, K.coverage, 0, 1);
  });
  return w.words();
}
