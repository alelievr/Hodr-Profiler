// Canvas2D fallback scene backend (no WebGPU). Same output as the WebGPU path, drawn immediately each frame:
// every row is culled to the visible range by binary search and sub-pixel rects are merged into ≤ 2 px runs.
// Narrow runs are not drawn as rects: they are written into one scanline per row of an ImageData strip (plain
// typed-array fills), uploaded once and stretched to the row height with one drawImage per row. Only rects ≥ 3 px
// go through fillRect (grouped by style). Cost is bounded by the canvas width, not by the number of actions.

import type { CategoryChange, FrameParams, SceneBackend } from "./backend.ts";
import { brighten, css, DIM_FACTOR, HIGHLIGHT_MIX, LANE_COLORS, markerColor, packRGBA, passColor, scaleRGB, type RGB } from "./color.ts";
import { bucketEnd, CAT_Y, COLORS, RANGE_Y, rangeRGB, type LaneInput } from "./instances.ts";
import { RK, visibleFrames, type TimelineModel } from "./model.ts";
import {
  argmaxColor,
  barStack,
  emptyCategoryScene,
  categoryGaps,
  envSeries,
  heatOf,
  heatRamp,
  isLowConfidence,
  stackMeans,
  type CategoryScene,
  type HeatResult,
  type ResolvedCategory,
  type ResolvedRow,
} from "./categories.ts";
import { forEachMergedSpan, lowerBound, upperBound, type SpanIndex } from "./spans.ts";

/** Rects grouped by fill style: one fillStyle change per style instead of one per rect. */
class RectBatch {
  private byStyle = new Map<string, number[]>();
  add(style: string, x: number, y: number, w: number, h: number): void {
    let a = this.byStyle.get(style);
    if (!a) this.byStyle.set(style, (a = []));
    a.push(x, y, w, h);
  }
  flush(ctx: CanvasRenderingContext2D): void {
    for (const [style, a] of this.byStyle) {
      if (!a.length) continue;
      ctx.fillStyle = style;
      // fillRect stays on Skia's fast path; one big multi-rect path is much slower to rasterize
      for (let i = 0; i < a.length; i += 4) ctx.fillRect(a[i], a[i + 1], a[i + 2], a[i + 3]);
      a.length = 0;
    }
    if (this.byStyle.size > 512) this.byStyle.clear();
  }
}

interface Style {
  css: string;
  /** RGBA bytes as a little-endian u32, for ImageData. */
  u32: number;
}
interface PassStyle {
  normal: Style;
  bright: Style;
  dim: Style;
  selected: Style;
}
const style = (c: RGB): Style => ({ css: css(c), u32: packRGBA(c[0], c[1], c[2], 1) });
interface RangeStyle {
  normal: Style;
  bright: Style;
  dim: Style;
}

const NARROW_PX = 3;
/** Category rows are rasterized at ≤ this many columns (wider plots use 2+ device px per column). */
const CAT_MAX_COLS = 2048;

/** px[a..b) = v: a loop for short runs (cheaper than a native call), fill() for long ones. */
function run(px: Uint32Array, v: number, a: number, b: number): void {
  if (b - a < 24) for (let i = a; i < b; i++) px[i] = v;
  else px.fill(v, a, b);
}

export class CanvasBackend implements SceneBackend {
  readonly kind = "canvas2d";
  readonly gpuMs = null;
  private ctx: CanvasRenderingContext2D;
  private model: TimelineModel | null = null;
  private lanes: LaneInput[] = [];
  private passStyles = new Map<number, PassStyle>();
  private markerStyles = new Map<string, Style>();
  /** Key: kind, or 8 + nameIdx·2 + named for pipelines. */
  private rangeStyles = new Map<number, RangeStyle>();
  private stripes: CanvasPattern | null = null;
  private stripesDpr = 0;
  private unnamed: number[] = [];
  private strip: { canvas: HTMLCanvasElement; ctx: CanvasRenderingContext2D; img: ImageData; px: Uint32Array; w: number; h: number } | null = null;
  private hatch: CanvasPattern | null = null;
  private hatchDpr = 0;
  private width = 1;
  private height = 1;
  private batch = new RectBatch();
  private edges = new RectBatch();

  constructor(private canvas: HTMLCanvasElement) {
    const ctx = canvas.getContext("2d", { alpha: false });
    if (!ctx) throw new Error("Canvas2D unavailable");
    this.ctx = ctx;
  }

  setModel(model: TimelineModel | null): void {
    this.model = model;
    this.passStyles.clear();
    this.rangeStyles.clear();
  }

  setLanes(lanes: LaneInput[]): void {
    this.lanes = lanes;
  }

  private cats: CategoryScene = emptyCategoryScene();
  /** Per category: opaque / band rgba8 per series (ImageData byte order). */
  private catColors: { solid: Uint32Array; band: Uint32Array }[] = [];
  private barColors: Uint32Array = new Uint32Array(0);
  private catSurf: { canvas: HTMLCanvasElement; ctx: CanvasRenderingContext2D; img: ImageData; px: Uint32Array; w: number; h: number } | null = null;
  // per-column aggregates of one category: [s * W + c]
  private aMin = new Float32Array(0);
  private aMax = new Float32Array(0);
  private aMean = new Float32Array(0);
  private colMeans = new Float64Array(64);
  private tops = new Float64Array(64);
  private barYs = new Int32Array(64);
  private heat: HeatResult = { series: -1, value: 0 };

  setCategories(scene: CategoryScene, change: CategoryChange): void {
    this.cats = scene;
    if (change.layout || change.bars) {
      this.catColors = scene.cats.map((c) => ({
        solid: Uint32Array.from(c.series, (s) => packRGBA(s.rgb[0], s.rgb[1], s.rgb[2], 1)),
        band: Uint32Array.from(c.series, (s) => packRGBA(s.rgb[0], s.rgb[1], s.rgb[2], 0.3)),
      }));
      const b = scene.bars;
      this.barColors = b ? Uint32Array.from(b.rgb, (c) => packRGBA(c[0], c[1], c[2], 1)) : new Uint32Array(0);
      const n = Math.max(64, ...scene.cats.map((c) => c.series.length), b ? b.typeCount : 0);
      if (this.colMeans.length < n) {
        this.colMeans = new Float64Array(n);
        this.tops = new Float64Array(n);
        this.barYs = new Int32Array(n);
      }
    }
  }

  /** Transposed surface: w = stride (≥ total row height, grown in steps), h = plot width in device px. */
  private catSurface(w: number, h: number) {
    const s = this.catSurf;
    if (s && s.h === h && s.w >= w) return s;
    const cw = Math.max(w, s && s.h === h ? Math.min(s.w * 2, 8192) : 0, 256);
    const canvas = document.createElement("canvas");
    canvas.width = cw;
    canvas.height = h;
    const ctx = canvas.getContext("2d");
    if (!ctx) return null;
    const img = ctx.createImageData(cw, h);
    this.catSurf = { canvas, ctx, img, px: new Uint32Array(img.data.buffer), w: cw, h };
    return this.catSurf;
  }

  /** Per-column min / mean / max of every series of a category's envelope (NaN = no data). */
  private aggregate(ci: number, W: number, vs: number, scale: number): boolean {
    const env = this.cats.data[ci];
    if (!env || env.buckets <= 0) return false;
    const S = envSeries(env);
    if (S <= 0) return false;
    const need = S * W;
    if (this.aMean.length < need) {
      this.aMin = new Float32Array(need);
      this.aMax = new Float32Array(need);
      this.aMean = new Float32Array(need);
    }
    const aMin = this.aMin;
    const aMax = this.aMax;
    const aMean = this.aMean;
    aMean.fill(NaN, 0, need);
    const B = env.buckets;
    const bd = (env.t1 - env.t0) / B;
    const d = env.data;
    const bpp = bd * scale; // px per bucket
    for (let c = 0; c < W; c++) {
      // buckets overlapping this column (≥ 1: the one under the column centre)
      const ta = vs + c / scale;
      let ba: number;
      let bb: number;
      if (bpp >= 1) {
        ba = Math.floor((ta + 0.5 / scale - env.t0) / bd);
        bb = ba + 1;
      } else {
        ba = Math.floor((ta - env.t0) / bd);
        bb = Math.ceil((ta + 1 / scale - env.t0) / bd);
      }
      if (bb <= 0 || ba >= B) continue;
      ba = Math.max(0, ba);
      bb = Math.min(B, Math.max(bb, ba + 1));
      for (let s = 0; s < S; s++) {
        let mn = Infinity;
        let mx = -Infinity;
        let sum = 0;
        let n = 0;
        for (let b = ba; b < bb; b++) {
          const o = (b * S + s) * 3;
          const mean = d[o + 1];
          if (mean !== mean) continue;
          const lo = d[o];
          const hi = d[o + 2];
          if (lo < mn) mn = lo;
          if (hi > mx) mx = hi;
          sum += mean;
          n++;
        }
        const k = s * W + c;
        if (n) {
          aMin[k] = mn;
          aMax[k] = mx;
          aMean[k] = sum / n;
        }
      }
    }
    return true;
  }

  // The category surface is TRANSPOSED: one plot column per surface line (stride ST pixels), so every vertical
  // span of a column is one contiguous native fill(); a transposing drawImage puts each row back in place.

  /** Raster one category row (lines / stacked) or strip (heat) of height H at offset `top` of each column line. */
  private rasterCatRow(cat: ResolvedCategory, r: ResolvedRow | null, strip: boolean, px: Uint32Array, ST: number, W: number, top: number, H: number): void {
    const S = cat.series.length;
    const aMean = this.aMean;
    const cols = this.catColors[cat.index];
    if (!cols) return;
    const yr = strip || !r ? CAT_Y.strip : r.kind === "stacked" ? CAT_Y.stack : CAT_Y.lines;
    const ya = Math.round(yr[0] * H);
    const yb = Math.max(ya + 1, Math.round(yr[1] * H));
    const hh = yb - ya;
    const means = this.colMeans;
    if (!r) {
      // heat strip
      const max = cat.summary.kind === "max";
      const heat = this.heat;
      for (let c = 0, o = top; c < W; c++, o += ST) {
        let any = false;
        for (let s = 0; s < S; s++) {
          const v = aMean[s * W + c];
          means[s] = v;
          if (v === v) any = true;
        }
        if (!any) continue;
        heatOf(means, cat, heat);
        if (heat.series < 0) continue;
        const rgb = max ? heatRamp(heat.value) : argmaxColor(cat.series[heat.series].rgb, heat.value);
        run(px, packRGBA(rgb[0], rgb[1], rgb[2], 1), o + ya, o + yb);
      }
      return;
    }
    if (r.kind === "stacked") {
      const tops = this.tops;
      const n = r.series.length;
      for (let c = 0, o = top; c < W; c++, o += ST) {
        for (const s of r.series) means[s] = aMean[s * W + c];
        const total = stackMeans(means, r.series, r.normalize, r.maxValue, tops);
        if (total !== total) continue;
        let prev = yb;
        for (let k = 0; k < n; k++) {
          const y = Math.round(yb - tops[k] * hh);
          if (y < prev) {
            run(px, cols.solid[r.series[k]], o + y, o + prev);
            prev = y;
          }
        }
      }
      return;
    }
    // lines: band per series, then the mean lines on top
    const k = r.maxValue > 0 ? (hh - 1) / r.maxValue : 0;
    const top1 = yb - 1;
    const aMin = this.aMin;
    const aMax = this.aMax;
    for (const s of r.series) {
      const band = cols.band[s];
      const so = s * W;
      for (let c = 0, o = top; c < W; c++, o += ST) {
        const m = aMean[so + c];
        if (m !== m) continue;
        const y0 = Math.min(top1, Math.max(ya, Math.round(top1 - aMax[so + c] * k)));
        const y1 = Math.min(top1, Math.max(ya, Math.round(top1 - aMin[so + c] * k)));
        run(px, band, o + y0, o + y1 + 1);
      }
    }
    for (const s of r.series) {
      const line = cols.solid[s];
      const so = s * W;
      let prev = -1;
      for (let c = 0, o = top; c < W; c++, o += ST) {
        const m = aMean[so + c];
        if (m !== m) {
          prev = -1;
          continue;
        }
        const y = Math.min(top1, Math.max(ya, Math.round(top1 - m * k)));
        const a = prev < 0 ? y : Math.min(prev, y);
        const b = prev < 0 ? y : Math.max(prev, y);
        // connect to the previous column so steep segments stay continuous; ≥ 2 px thick
        run(px, line, o + a, o + Math.min(top1, b + 1) + 1);
        prev = y;
      }
    }
  }

  /** Stall bars (one stacked 100 % bar per action, merged to ≤ ~1 per pixel column) into the surface. */
  private rasterBars(px: Uint32Array, ST: number, W: number, top: number, H: number, strip: boolean, vs: number, scale: number, pw: number): void {
    const b = this.cats.bars;
    if (!b || !b.index.n) return;
    const yr = strip ? CAT_Y.strip : CAT_Y.bars;
    const ya = Math.round(yr[0] * H);
    const yb = Math.max(ya + 1, Math.round(yr[1] * H));
    const hh = yb - ya;
    const tops = this.tops;
    const T = b.typeCount;
    const cols = this.barColors;
    const ys = this.barYs;
    forEachMergedSpan(b.index, vs, scale, pw, 1, null, (x0, x1, pos) => {
      const rec = b.index.ids[pos];
      const c0 = Math.max(0, Math.floor(x0));
      const c1 = Math.min(W, Math.max(c0 + 1, Math.ceil(x1)));
      if (c1 <= c0) return;
      if (barStack(b, rec, tops) <= 0) return;
      for (let k = 0; k < T; k++) ys[k] = Math.round(yb - tops[k] * hh);
      const hatch = isLowConfidence(b, rec);
      for (let c = c0; c < c1; c++) {
        const o = c * ST + top;
        let prev = yb;
        for (let k = 0; k < T; k++) {
          const y = ys[k];
          if (y >= prev) continue;
          const col = cols[k];
          if (!hatch) run(px, col, o + y, o + prev);
          else {
            const dark = ((col & 0xff000000) | ((((col >>> 16) & 255) * 0.45) << 16) | ((((col >>> 8) & 255) * 0.45) << 8) | ((col & 255) * 0.45)) >>> 0;
            for (let yy = y; yy < prev; yy++) px[o + yy] = (((c - yy) % 6) + 6) % 6 < 2.5 ? dark : col;
          }
          prev = y;
        }
      }
    });
  }

  /** All visible category rows: rasterized (transposed) into one ImageData, then one drawImage per row; veils on top. */
  private drawCategories(ctx: CanvasRenderingContext2D, p: FrameParams, W: number, pw: number, ph: number, py: number, px0: number, vs: number, scale: number): void {
    const scene = this.cats;
    if (!scene.cats.length) return;
    const dpr = p.dpr;
    const slots: { ci: number; catRow: number; y: number; h: number; top: number }[] = [];
    let total = 0;
    scene.cats.forEach((cat, ci) => {
      const mode = p.catModes[ci];
      if (!mode || mode === "hidden") return;
      const s0 = scene.slot0[ci];
      const n = mode === "expanded" ? cat.rows.length + 1 : 1;
      for (let k = 0; k < n; k++) {
        const row = p.rows[s0 + k];
        if (!row || row.h <= 0) continue;
        const y = Math.round(py + (row.y - p.scrollY) * dpr);
        const h = Math.max(1, Math.round(row.h * dpr));
        if (y + h < py || y > py + ph) continue;
        slots.push({ ci, catRow: k - 1, y, h, top: total });
        total += h;
      }
    });
    if (!slots.length) return;
    // column scale: cs device px per raster column
    const cs = Math.max(1, Math.ceil(W / CAT_MAX_COLS));
    const Wd = W;
    W = Math.ceil(Wd / cs);
    scale /= cs;
    pw /= cs;
    const surf = this.catSurface(total, W);
    if (!surf) return;
    const ST = surf.w;
    surf.px.fill(0, 0, ST * W);
    let aggFor = -1;
    let aggOk = false;
    for (const sl of slots) {
      const cat = scene.cats[sl.ci];
      if (cat.kind === "actionBars") {
        this.rasterBars(surf.px, ST, W, sl.top, sl.h, sl.catRow < 0, vs, scale, pw);
        continue;
      }
      if (aggFor !== sl.ci) {
        aggFor = sl.ci;
        aggOk = this.aggregate(sl.ci, W, vs, scale);
      }
      if (!aggOk) continue;
      const sm = cat.summary;
      if (sl.catRow < 0) this.rasterCatRow(cat, sm.kind === "row" ? cat.rows[sm.row] : null, true, surf.px, ST, W, sl.top, sl.h);
      else this.rasterCatRow(cat, cat.rows[sl.catRow], false, surf.px, ST, W, sl.top, sl.h);
    }
    surf.ctx.putImageData(surf.img, 0, 0, 0, 0, total, W);
    ctx.imageSmoothingEnabled = false;
    // transpose back: surface (u = row offset, v = column) → device (x = px0 + v, y = row y + u)
    for (const sl of slots) {
      ctx.setTransform(0, 1, 1, 0, px0, sl.y);
      ctx.drawImage(surf.canvas, sl.top, 0, sl.h, W, 0, 0, sl.h, W * cs);
    }
    ctx.setTransform(1, 0, 0, 1, px0, 0);
    ctx.imageSmoothingEnabled = true;
    // not analysed / not loaded
    const gaps = scene.cats.map((_, ci) => categoryGaps(scene, ci));
    ctx.fillStyle = "rgba(10,10,13,0.62)";
    for (const sl of slots) {
      for (const [a, b] of gaps[sl.ci]) {
        const x0 = Math.max(-4, (a - vs) * scale * cs);
        const x1 = Math.min(Wd + 4, (b - vs) * scale * cs);
        if (x1 > x0) ctx.fillRect(x0, sl.y, x1 - x0, sl.h);
      }
    }
  }

  resize(width: number, height: number): void {
    this.width = Math.max(1, width);
    this.height = Math.max(1, height);
  }

  private passStyle(pk: number): PassStyle {
    let s = this.passStyles.get(pk);
    if (!s) {
      const c = passColor(pk);
      s = {
        normal: style(c),
        bright: style(brighten(c, HIGHLIGHT_MIX)),
        dim: style(scaleRGB(c, DIM_FACTOR)),
        selected: style(brighten(c, 0.55)),
      };
      this.passStyles.set(pk, s);
    }
    return s;
  }

  private rangeStyle(m: TimelineModel, id: number): RangeStyle {
    const r = m.ranges;
    const k = r.kind[id];
    const key = k === RK.pipeline ? 8 + r.nameIdx[id] * 2 + r.named[id] : k;
    let s = this.rangeStyles.get(key);
    if (!s) {
      const c = rangeRGB(r, m.data.rangeNames ?? [], id);
      s = { normal: style(c), bright: style(brighten(c, 0.3)), dim: style(scaleRGB(c, DIM_FACTOR)) };
      this.rangeStyles.set(key, s);
    }
    return s;
  }

  /** Dark diagonal stripes laid over unnamed pipeline handles (same look as the shader). */
  private stripePattern(dpr: number): CanvasPattern | null {
    if (this.stripes && this.stripesDpr === dpr) return this.stripes;
    const n = Math.max(2, Math.round(6 * dpr));
    const tile = document.createElement("canvas");
    tile.width = tile.height = n;
    const t = tile.getContext("2d");
    if (!t) return null;
    t.strokeStyle = "rgba(0,0,0,0.38)";
    t.lineWidth = 2 * dpr * Math.SQRT1_2;
    t.beginPath();
    for (let k = -1; k <= 1; k++) {
      t.moveTo(k * n, 0);
      t.lineTo(k * n + n, n);
    }
    t.stroke();
    this.stripes = this.ctx.createPattern(tile, "repeat");
    this.stripesDpr = dpr;
    return this.stripes;
  }

  private markerStyle(name: string): Style {
    let s = this.markerStyles.get(name);
    if (!s) this.markerStyles.set(name, (s = style(markerColor(name))));
    return s;
  }

  private laneSurf: { canvas: HTMLCanvasElement; ctx: CanvasRenderingContext2D; img: ImageData; px: Uint32Array; w: number; h: number } | null = null;
  private colMin = new Float32Array(0);
  private colMax = new Float32Array(0);
  private colMean = new Float32Array(0);

  private laneSurface(w: number, h: number) {
    const s = this.laneSurf;
    if (s && s.w === w && s.h === h) return s;
    const canvas = document.createElement("canvas");
    canvas.width = w;
    canvas.height = h;
    const ctx = canvas.getContext("2d");
    if (!ctx) return null;
    const img = ctx.createImageData(w, h);
    this.laneSurf = { canvas, ctx, img, px: new Uint32Array(img.data.buffer), w, h };
    return this.laneSurf;
  }

  /** Envelope band (min..max) and mean line for one lane, into rows [top, top + H) of a W-wide pixel buffer. */
  private rasterLane(l: LaneInput, px: Uint32Array, W: number, H: number, top: number, vs: number, scale: number): void {
    const env = l.envelope;
    if (!env) return;
    if (this.colMin.length !== W) {
      this.colMin = new Float32Array(W);
      this.colMax = new Float32Array(W);
      this.colMean = new Float32Array(W);
    }
    const cMin = this.colMin;
    const cMax = this.colMax;
    const cMean = this.colMean;
    cMin.fill(Infinity);
    cMax.fill(-Infinity);
    cMean.fill(NaN);
    const n = Math.min(env.t.length, env.min.length, env.max.length, env.mean.length);
    const ve = vs + W / scale;
    const i0 = Math.max(0, upperBound(env.t, vs) - 1);
    const i1 = Math.min(n, lowerBound(env.t, ve) + 1);
    for (let i = i0; i < i1; i++) {
      const x0 = (env.t[i] - vs) * scale;
      const x1 = (bucketEnd(env.t, i) - vs) * scale;
      if (x1 < 0 || x0 >= W) continue;
      const c0 = Math.max(0, Math.floor(x0));
      const c1 = Math.min(W, Math.max(c0 + 1, Math.ceil(x1)));
      const lo = env.min[i];
      const hi = env.max[i];
      const mean = env.mean[i];
      for (let c = c0; c < c1; c++) {
        if (lo < cMin[c]) cMin[c] = lo;
        if (hi > cMax[c]) cMax[c] = hi;
        if (isFinite(mean)) cMean[c] = mean;
      }
    }
    const rgb = LANE_COLORS[l.laneIndex % LANE_COLORS.length];
    const band = packRGBA(rgb[0], rgb[1], rgb[2], 0.33);
    const line = packRGBA(rgb[0], rgb[1], rgb[2], 1);
    const inv = l.maxValue > 0 ? 1 / l.maxValue : 1;
    const Y = (v: number) => Math.min(H - 1, Math.max(0, Math.round((1 - v * inv) * (H - 1))));
    let prev = -1;
    for (let c = 0; c < W; c++) {
      if (cMin[c] <= cMax[c]) {
        const ya = Y(cMax[c]);
        const yb = Y(cMin[c]);
        for (let y = ya; y <= yb; y++) px[(top + y) * W + c] = band;
      }
      const m = cMean[c];
      if (m === m) {
        const y = Y(m);
        const a = prev < 0 ? y : Math.min(prev, y);
        const b = prev < 0 ? y : Math.max(prev, y);
        // connect to the previous column so steep segments stay continuous; ≥ 2 px thick
        for (let yy = a; yy <= Math.min(H - 1, b + 1); yy++) px[(top + yy) * W + c] = line;
        prev = y;
      } else prev = -1;
    }
  }

  /** Scanline strip: one row of pixels per span row. */
  private stripFor(w: number, h: number) {
    const s = this.strip;
    if (s && s.w === w && s.h === h) return s;
    const canvas = document.createElement("canvas");
    canvas.width = w;
    canvas.height = h;
    const ctx = canvas.getContext("2d");
    if (!ctx) return null;
    const img = ctx.createImageData(w, h);
    this.strip = { canvas, ctx, img, px: new Uint32Array(img.data.buffer), w, h };
    return this.strip;
  }

  private hatchPattern(dpr: number): CanvasPattern | null {
    if (this.hatch && this.hatchDpr === dpr) return this.hatch;
    const n = Math.max(1, Math.round(9 * dpr));
    const tile = document.createElement("canvas");
    tile.width = tile.height = n;
    const t = tile.getContext("2d");
    if (!t) return null;
    t.fillStyle = css(COLORS.hatch, 0.07);
    t.fillRect(0, 0, n, n);
    t.strokeStyle = css(COLORS.hatch, 0.42);
    t.lineWidth = 2.5 * dpr * Math.SQRT1_2;
    t.beginPath();
    for (let k = -1; k <= 1; k++) {
      t.moveTo(k * n, n);
      t.lineTo(k * n + n, 0);
    }
    t.stroke();
    this.hatch = this.ctx.createPattern(tile, "repeat");
    this.hatchDpr = dpr;
    return this.hatch;
  }

  render(p: FrameParams): void {
    const { ctx, canvas } = this;
    if (canvas.width !== this.width || canvas.height !== this.height) {
      canvas.width = this.width;
      canvas.height = this.height;
    }
    const dpr = p.dpr;
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.fillStyle = css(COLORS.background);
    ctx.fillRect(0, 0, this.width, this.height);
    const m = this.model;
    if (!m) return;

    // device-pixel plot space: x relative to the plot's left edge
    const px = p.plot.x * dpr;
    const py = p.plot.y * dpr;
    const pw = p.plot.w * dpr;
    const ph = p.plot.h * dpr;
    const scale = pw / Math.max(p.view.end - p.view.start, 1e-9);
    const vs = p.view.start;
    const ve = p.view.end;
    const X = (t: number) => (t - vs) * scale;
    ctx.save();
    ctx.beginPath();
    ctx.rect(px, py, pw, ph);
    ctx.clip();
    ctx.translate(px, 0);
    const rowY = (r: number) => py + (p.rows[r].y - p.scrollY) * dpr;
    const rowVisible = (r: number) => {
      const row = p.rows[r];
      if (!row || row.h <= 0) return false;
      const y = rowY(r);
      return y + row.h * dpr >= py && y <= py + ph;
    };
    const clampX = (x: number) => Math.max(-4, Math.min(pw + 4, x));

    // alternate-frame bands + frames lane
    const [f0, f1] = visibleFrames(m, vs, ve);
    if (f1 > f0) {
      const avgW = ((m.frameEnd[f1 - 1] - m.frameStart[f0]) * scale) / (f1 - f0);
      const B = this.batch;
      if (avgW >= 4)
        for (let i = f0; i < f1; i++)
          if (m.frameNumber[i] & 1) {
            const x0 = clampX(X(m.frameStart[i]));
            B.add("rgba(255,255,255,0.035)", x0, py, clampX(X(m.frameEnd[i])) - x0, ph);
          }
      if (m.framesRow >= 0 && rowVisible(m.framesRow)) {
        const r = p.rows[m.framesRow];
        const y = rowY(m.framesRow) + r.h * dpr * 0.08;
        const h = r.h * dpr * 0.84;
        if (avgW >= 4) {
          const a = css(COLORS.frameLaneA);
          const b = css(COLORS.frameLaneB);
          for (let i = f0; i < f1; i++) {
            const x0 = clampX(X(m.frameStart[i]));
            B.add(m.frameNumber[i] & 1 ? b : a, x0, y, Math.max(1, clampX(X(m.frameEnd[i])) - x0), h);
          }
        } else {
          const x0 = clampX(X(m.frameStart[f0]));
          B.add(css(COLORS.frameLaneMean), x0, y, clampX(X(m.frameEnd[f1 - 1])) - x0, h);
        }
      }
      B.flush(ctx);
    }

    // contexts lane
    if (m.contextRow >= 0 && rowVisible(m.contextRow)) {
      const r = p.rows[m.contextRow];
      const y = rowY(m.contextRow) + r.h * dpr * 0.12;
      for (const c of m.contexts) {
        if (c.end < vs || c.start > ve) continue;
        ctx.fillStyle = css(c.target ? COLORS.contextTarget : COLORS.contextForeign);
        const x0 = clampX(X(c.start));
        ctx.fillRect(x0, y, Math.max(1, clampX(X(c.end)) - x0), r.h * dpr * 0.76);
      }
    }

    // markers, actions and queue ranges
    const hl = p.highlightPass;
    const hlRange = p.highlightRange;
    const a = m.actions;
    const W = Math.max(1, Math.ceil(pw));
    const strip = this.stripFor(W, Math.max(1, m.markerIndex.size + m.actionIndex.size + m.rangeIndex.size));
    const stripRows: [line: number, y: number, h: number][] = [];
    const unnamed = this.unnamed;
    unnamed.length = 0;
    const MARKER = 0;
    const ACTION = 1;
    const RANGE = 2;
    const drawRow = (rowIdx: number, idx: SpanIndex, what: number) => {
      if (!rowVisible(rowIdx)) return;
      const r = p.rows[rowIdx];
      const isMarker = what === MARKER;
      const [fy0, fy1] = what === MARKER ? [0.06, 0.94] : what === ACTION ? [0.1, 0.9] : RANGE_Y;
      const y = Math.round(rowY(rowIdx) + r.h * dpr * fy0);
      const h = Math.max(1, Math.round(r.h * dpr * (fy1 - fy0)));
      const hlRow = what === RANGE && hlRange !== null && rowIdx === p.highlightRangeRow;
      const flag =
        what === ACTION && hl !== null
          ? (pos: number) => a.passKey[idx.ids[pos]] === hl
          : hlRow
            ? (pos: number) => idx.ids[pos] === hlRange
            : null;
      const batch = this.batch;
      const line = stripRows.length;
      const px = strip ? strip.px : null;
      const base = line * W;
      if (px) px.fill(0, base, base + W);
      let narrow = false;
      forEachMergedSpan(idx, vs, scale, pw, 1, flag, (x0, x1, pos, _count, flagged) => {
        const id = idx.ids[pos];
        let st: Style;
        if (isMarker) st = this.markerStyle(m.data.markers[id].name);
        else if (what === RANGE) {
          const rs = this.rangeStyle(m, id);
          st = hlRow ? (flagged ? rs.bright : rs.dim) : rs.normal;
        } else {
          const ps = this.passStyle(a.passKey[id]);
          st = p.selectedAction === id ? ps.selected : hl === null ? ps.normal : flagged ? this.passStyle(hl).bright : ps.dim;
        }
        const cx0 = clampX(x0);
        const w = Math.max(1, clampX(x1) - cx0);
        if (w < NARROW_PX && px) {
          const a0 = Math.min(W - 1, Math.max(0, Math.floor(cx0)));
          const a1 = Math.min(W, Math.max(a0 + 1, Math.round(cx0 + w)));
          px.fill(st.u32, base + a0, base + a1);
          narrow = true;
          return;
        }
        batch.add(st.css, cx0, y, w, h);
        if (w > 4) this.edges.add("rgba(0,0,0,0.45)", cx0, y, 1, h);
        if (what === RANGE && w > 4 && m.ranges.kind[id] === RK.pipeline && !m.ranges.named[id]) unnamed.push(cx0, y, w, h);
      });
      if (narrow) stripRows.push([line, y, h]);
    };
    for (const [key, idx] of m.markerIndex) {
      const row = m.markerRowOf.get(key);
      if (row !== undefined) drawRow(row, idx, MARKER);
    }
    for (const [q, idx] of m.actionIndex) {
      const row = m.actionsRowOf.get(q);
      if (row !== undefined) drawRow(row, idx, ACTION);
    }
    for (const [key, idx] of m.rangeIndex) {
      const row = m.rangeRowOf.get(key);
      if (row !== undefined) drawRow(row, idx, RANGE);
    }
    if (strip && stripRows.length) {
      strip.ctx.putImageData(strip.img, 0, 0, 0, 0, W, stripRows[stripRows.length - 1][0] + 1);
      ctx.imageSmoothingEnabled = false;
      for (const [line, y, h] of stripRows) ctx.drawImage(strip.canvas, 0, line, W, 1, 0, y, W, h);
      ctx.imageSmoothingEnabled = true;
    }
    this.batch.flush(ctx);
    this.edges.flush(ctx);
    if (unnamed.length) {
      const pat = this.stripePattern(dpr);
      if (pat) {
        ctx.fillStyle = pat;
        for (let i = 0; i < unnamed.length; i += 4) ctx.fillRect(unnamed[i], unnamed[i + 1], unnamed[i + 2], unnamed[i + 3]);
      }
    }

    // metric lanes: buckets aggregated per pixel column, rasterized into ImageData (no paths, no AA strokes)
    const visLanes = this.lanes.filter((l) => l.envelope && l.envelope.t.length > 0 && rowVisible(l.row));
    if (visLanes.length) {
      const laneH = Math.max(1, Math.round(p.rows[visLanes[0].row].h * dpr));
      const ls = this.laneSurface(W, laneH * visLanes.length);
      if (ls) {
        ls.px.fill(0);
        visLanes.forEach((l, k) => this.rasterLane(l, ls.px, W, laneH, k * laneH, vs, scale));
        ls.ctx.putImageData(ls.img, 0, 0);
        visLanes.forEach((l, k) => ctx.drawImage(ls.canvas, 0, k * laneH, W, laneH, 0, Math.round(rowY(l.row)), W, laneH));
      }
    }

    this.drawCategories(ctx, p, W, pw, ph, py, px, vs, scale);

    // interference hatch over every row
    const pat = this.hatchPattern(dpr);
    if (pat) {
      ctx.fillStyle = pat;
      for (const c of m.contexts) {
        if (c.target || c.end < vs || c.start > ve) continue;
        const x0 = clampX(X(c.start));
        ctx.fillRect(x0, py, Math.max(1, clampX(X(c.end)) - x0), ph);
      }
    }
    // coverage veils
    const cov = m.data.metricCoverageEndNs;
    if (cov !== null && cov < ve) {
      const x0 = clampX(X(cov));
      ctx.fillStyle = "rgba(153,153,166,0.05)";
      ctx.fillRect(x0, py, pw + 4 - x0, ph);
      ctx.fillStyle = "rgba(10,10,13,0.6)";
      for (const l of this.lanes) {
        if (!rowVisible(l.row)) continue;
        ctx.fillRect(x0, rowY(l.row), pw + 4 - x0, p.rows[l.row].h * dpr);
      }
    }
    ctx.restore();
  }

  destroy(): void {
    this.model = null;
  }
}
