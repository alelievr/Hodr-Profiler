// Canvas charts for the Selected range statistics panel: per-frame sparkline and histogram. Drawing is imperative; hover is
// handled with refs and redraws, never with React state.

import { useCallback, useEffect, useRef } from "react";
import type { RefObject } from "react";
import { histogram } from "../state/math.ts";

type Draw = (ctx: CanvasRenderingContext2D, w: number, h: number) => void;

function cssVar(el: Element, name: string, fallback: string): string {
  const v = getComputedStyle(el).getPropertyValue(name).trim();
  return v || fallback;
}

/** Keeps the canvas backing store matched to its CSS size × DPR and redraws on resize or when `draw` changes. */
function useCanvas(draw: Draw): [RefObject<HTMLCanvasElement | null>, () => void] {
  const ref = useRef<HTMLCanvasElement | null>(null);
  const drawRef = useRef(draw);
  drawRef.current = draw;
  const frame = useRef(0);
  const redraw = useCallback(() => {
    if (frame.current) return;
    frame.current = requestAnimationFrame(() => {
      frame.current = 0;
      const c = ref.current;
      if (!c) return;
      const dpr = window.devicePixelRatio || 1;
      const w = c.clientWidth;
      const h = c.clientHeight;
      if (w === 0 || h === 0) return;
      const bw = Math.round(w * dpr);
      const bh = Math.round(h * dpr);
      if (c.width !== bw || c.height !== bh) {
        c.width = bw;
        c.height = bh;
      }
      const ctx = c.getContext("2d");
      if (!ctx) return;
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, w, h);
      drawRef.current(ctx, w, h);
    });
  }, []);
  useEffect(() => {
    const c = ref.current;
    if (!c) return;
    const ro = new ResizeObserver(redraw);
    ro.observe(c);
    return () => {
      ro.disconnect();
      if (frame.current) cancelAnimationFrame(frame.current);
      frame.current = 0;
    };
  }, [redraw]);
  useEffect(redraw, [draw, redraw]);
  return [ref, redraw];
}

export interface Band {
  median: number;
  p5: number;
  p95: number;
}

export interface SparklineProps {
  /** x values (frame indices), ascending. */
  xs: ArrayLike<number>;
  ys: ArrayLike<number | null>;
  colorVar: string;
  band: Band | null;
  /** Highlighted x (selected frame). */
  markX: number | null;
  format: (v: number) => string;
  label: string;
  /** Click on a point (index into xs). */
  onPick?: (i: number) => void;
  /** Shift-drag across x values (inclusive). */
  onRange?: (x0: number, x1: number) => void;
}

const PAD = { l: 44, r: 8, t: 14, b: 14 };

export function Sparkline({ xs, ys, colorVar, band, markX, format, label, onPick, onRange }: SparklineProps) {
  const hover = useRef<number | null>(null);
  const drag = useRef<{ x0: number; x1: number } | null>(null);
  const geom = useRef({ x0: 0, x1: 1, w: 1 });

  const draw = useCallback<Draw>(
    (ctx, w, h) => {
      const el = ctx.canvas;
      const line = cssVar(el, colorVar, "#4c9ffe");
      const muted = cssVar(el, "--muted", "#8a93a3");
      const grid = cssVar(el, "--chart-grid", "#262b36");
      const bandC = cssVar(el, "--chart-band", "rgba(255,255,255,0.06)");
      const markC = cssVar(el, "--accent", "#4c9ffe");
      ctx.font = "10px ui-monospace, Consolas, monospace";
      ctx.textBaseline = "middle";
      ctx.fillStyle = muted;
      ctx.fillText(label, PAD.l, 6);
      const n = xs.length;
      if (n === 0) return;
      let lo = Infinity;
      let hi = -Infinity;
      for (let i = 0; i < n; i++) {
        const y = ys[i];
        if (y === null || !Number.isFinite(y)) continue;
        if (y < lo) lo = y;
        if (y > hi) hi = y;
      }
      const x0 = xs[0];
      const x1 = n > 1 ? xs[n - 1] : x0 + 1;
      geom.current = { x0, x1, w };
      const pw = w - PAD.l - PAD.r;
      const ph = h - PAD.t - PAD.b;
      const sx = (x: number) => PAD.l + ((x - x0) / Math.max(1e-9, x1 - x0)) * pw;
      if (!Number.isFinite(lo)) {
        ctx.fillText("no values in range", PAD.l, PAD.t + ph / 2);
        return;
      }
      if (hi === lo) {
        hi = lo + Math.max(1e-9, Math.abs(lo) * 0.05);
        lo = lo - Math.max(1e-9, Math.abs(lo) * 0.05);
      }
      const sy = (y: number) => PAD.t + ph - ((y - lo) / (hi - lo)) * ph;
      // axes labels
      ctx.fillStyle = muted;
      ctx.textAlign = "right";
      ctx.fillText(format(hi), PAD.l - 4, PAD.t);
      ctx.fillText(format(lo), PAD.l - 4, PAD.t + ph);
      ctx.textAlign = "left";
      ctx.fillText(`f${x0}`, PAD.l, h - 5);
      ctx.textAlign = "right";
      ctx.fillText(`f${x1}`, w - PAD.r, h - 5);
      ctx.textAlign = "left";
      ctx.strokeStyle = grid;
      ctx.lineWidth = 1;
      ctx.strokeRect(PAD.l + 0.5, PAD.t + 0.5, pw - 1, ph - 1);
      if (band) {
        ctx.fillStyle = bandC;
        const top = sy(Math.min(hi, band.p95));
        const bot = sy(Math.max(lo, band.p5));
        ctx.fillRect(PAD.l, top, pw, Math.max(1, bot - top));
        ctx.strokeStyle = muted;
        ctx.setLineDash([3, 3]);
        ctx.beginPath();
        ctx.moveTo(PAD.l, Math.round(sy(band.median)) + 0.5);
        ctx.lineTo(PAD.l + pw, Math.round(sy(band.median)) + 0.5);
        ctx.stroke();
        ctx.setLineDash([]);
      }
      const d = drag.current;
      if (d) {
        ctx.fillStyle = cssVar(el, "--sel-bg", "rgba(76,159,254,0.18)");
        const a = sx(Math.min(d.x0, d.x1));
        const b = sx(Math.max(d.x0, d.x1));
        ctx.fillRect(a, PAD.t, Math.max(2, b - a), ph);
      }
      ctx.strokeStyle = line;
      ctx.lineWidth = 1.25;
      ctx.beginPath();
      let pen = false;
      for (let i = 0; i < n; i++) {
        const y = ys[i];
        if (y === null || !Number.isFinite(y)) {
          pen = false;
          continue;
        }
        const px = sx(xs[i]);
        const py = sy(y);
        if (pen) ctx.lineTo(px, py);
        else ctx.moveTo(px, py);
        pen = true;
      }
      ctx.stroke();
      if (n <= 400) {
        ctx.fillStyle = line;
        for (let i = 0; i < n; i++) {
          const y = ys[i];
          if (y === null || !Number.isFinite(y)) continue;
          ctx.fillRect(sx(xs[i]) - 1, sy(y) - 1, 2, 2);
        }
      }
      if (markX !== null && markX >= x0 && markX <= x1) {
        ctx.strokeStyle = markC;
        ctx.lineWidth = 1;
        const px = Math.round(sx(markX)) + 0.5;
        ctx.beginPath();
        ctx.moveTo(px, PAD.t);
        ctx.lineTo(px, PAD.t + ph);
        ctx.stroke();
      }
      const hv = hover.current;
      if (hv !== null && hv < n) {
        const y = ys[hv];
        const px = sx(xs[hv]);
        ctx.strokeStyle = muted;
        ctx.beginPath();
        ctx.moveTo(Math.round(px) + 0.5, PAD.t);
        ctx.lineTo(Math.round(px) + 0.5, PAD.t + ph);
        ctx.stroke();
        const text = `f${xs[hv]}  ${y === null || !Number.isFinite(y) ? "–" : format(y)}`;
        const tw = ctx.measureText(text).width + 8;
        const tx = Math.min(w - PAD.r - tw, Math.max(PAD.l, px + 6));
        ctx.fillStyle = cssVar(el, "--panel-2", "#1b1f29");
        ctx.fillRect(tx, PAD.t + 2, tw, 14);
        ctx.fillStyle = cssVar(el, "--text", "#d7dce5");
        ctx.fillText(text, tx + 4, PAD.t + 9);
      }
    },
    [xs, ys, colorVar, band, markX, format, label],
  );
  const [ref, redraw] = useCanvas(draw);

  const xAt = (clientX: number): number | null => {
    const c = ref.current;
    if (!c || xs.length === 0) return null;
    const r = c.getBoundingClientRect();
    const { x0, x1, w } = geom.current;
    const pw = w - PAD.l - PAD.r;
    const t = (clientX - r.left - PAD.l) / pw;
    return Math.max(x0, Math.min(x1, Math.round(x0 + t * (x1 - x0))));
  };
  const indexOf = (x: number): number => {
    // xs ascending: nearest by binary search
    let lo = 0;
    let hi = xs.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (xs[mid] < x) lo = mid + 1;
      else hi = mid;
    }
    if (lo > 0 && Math.abs(xs[lo - 1] - x) <= Math.abs(xs[lo] - x)) return lo - 1;
    return lo;
  };

  return (
    <canvas
      ref={ref}
      className="chart"
      onPointerMove={(e) => {
        const x = xAt(e.clientX);
        if (x === null) return;
        if (drag.current) drag.current.x1 = x;
        hover.current = indexOf(x);
        redraw();
      }}
      onPointerLeave={() => {
        hover.current = null;
        redraw();
      }}
      onPointerDown={(e) => {
        const x = xAt(e.clientX);
        if (x === null) return;
        if (e.shiftKey && onRange) {
          drag.current = { x0: x, x1: x };
          e.currentTarget.setPointerCapture(e.pointerId);
          redraw();
        } else if (onPick) onPick(indexOf(x));
      }}
      onPointerUp={() => {
        const d = drag.current;
        drag.current = null;
        if (d && onRange) onRange(Math.min(d.x0, d.x1), Math.max(d.x0, d.x1));
        redraw();
      }}
    />
  );
}

export interface HistogramProps {
  values: ArrayLike<number | null>;
  bins: number;
  colorVar: string;
  band: Band | null;
  format: (v: number) => string;
  label: string;
}

export function HistogramChart({ values, bins, colorVar, band, format, label }: HistogramProps) {
  const draw = useCallback<Draw>(
    (ctx, w, h) => {
      const el = ctx.canvas;
      const fill = cssVar(el, colorVar, "#4c9ffe");
      const muted = cssVar(el, "--muted", "#8a93a3");
      const grid = cssVar(el, "--chart-grid", "#262b36");
      ctx.font = "10px ui-monospace, Consolas, monospace";
      ctx.textBaseline = "middle";
      ctx.fillStyle = muted;
      ctx.fillText(label, PAD.l, 6);
      const hgm = histogram(values, bins);
      let maxC = 0;
      let total = 0;
      for (const c of hgm.counts) {
        if (c > maxC) maxC = c;
        total += c;
      }
      const pw = w - PAD.l - PAD.r;
      const ph = h - PAD.t - PAD.b;
      ctx.strokeStyle = grid;
      ctx.strokeRect(PAD.l + 0.5, PAD.t + 0.5, pw - 1, ph - 1);
      if (total === 0) {
        ctx.fillText("no values in range", PAD.l + 6, PAD.t + ph / 2);
        return;
      }
      const bw = pw / hgm.counts.length;
      ctx.fillStyle = fill;
      ctx.globalAlpha = 0.8;
      for (let i = 0; i < hgm.counts.length; i++) {
        const c = hgm.counts[i];
        if (!c) continue;
        const bh = Math.max(1, (c / maxC) * (ph - 2));
        ctx.fillRect(PAD.l + i * bw + 0.5, PAD.t + ph - bh, Math.max(1, bw - 1), bh);
      }
      ctx.globalAlpha = 1;
      const sx = (v: number) => PAD.l + ((v - hgm.lo) / (hgm.hi - hgm.lo)) * pw;
      if (band) {
        ctx.strokeStyle = cssVar(el, "--text", "#d7dce5");
        ctx.beginPath();
        const m = Math.round(sx(band.median)) + 0.5;
        ctx.moveTo(m, PAD.t);
        ctx.lineTo(m, PAD.t + ph);
        ctx.stroke();
        ctx.strokeStyle = muted;
        ctx.setLineDash([3, 3]);
        ctx.beginPath();
        for (const v of [band.p5, band.p95]) {
          const x = Math.round(sx(v)) + 0.5;
          ctx.moveTo(x, PAD.t);
          ctx.lineTo(x, PAD.t + ph);
        }
        ctx.stroke();
        ctx.setLineDash([]);
      }
      ctx.fillStyle = muted;
      ctx.textAlign = "right";
      ctx.fillText(String(maxC), PAD.l - 4, PAD.t);
      ctx.fillText("0", PAD.l - 4, PAD.t + ph);
      ctx.textAlign = "left";
      ctx.fillText(format(hgm.lo), PAD.l, h - 5);
      ctx.textAlign = "right";
      ctx.fillText(format(hgm.hi), w - PAD.r, h - 5);
      ctx.textAlign = "left";
    },
    [values, bins, colorVar, band, format, label],
  );
  const [ref] = useCanvas(draw);
  return <canvas ref={ref} className="chart" />;
}
