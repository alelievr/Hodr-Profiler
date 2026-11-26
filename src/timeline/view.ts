// View-range math (pure, node-testable). A view is a [start, end) time window in ns.

export interface View {
  start: number;
  end: number;
}

/** Narrowest allowed view, ns. */
export const MIN_SPAN_NS = 50;

/** Zoom by `factor` (> 1 = zoom out) keeping `anchor` (ns) at the same screen position. */
export function zoomAround(v: View, anchor: number, factor: number): View {
  return { start: anchor - (anchor - v.start) * factor, end: anchor + (v.end - anchor) * factor };
}

export function panBy(v: View, deltaNs: number): View {
  return { start: v.start + deltaNs, end: v.end + deltaNs };
}

/** Margin around the trace that views may show. */
export function margin(extentNs: number): number {
  return extentNs * 0.02;
}

/** View showing the whole trace plus a small margin. */
export function fitAll(extentNs: number): View {
  const m = margin(extentNs);
  return { start: -m, end: extentNs + m };
}

/** View showing [t0, t1] with `pad` (fraction of the span) on each side. */
export function fitRange(t0: number, t1: number, pad = 0.15): View {
  const span = Math.max(t1 - t0, MIN_SPAN_NS);
  const c = (t0 + t1) / 2;
  const half = (span * (1 + 2 * pad)) / 2;
  return { start: c - half, end: c + half };
}

/**
 * Clamp span to [MIN_SPAN_NS, extent + 2·margin] and keep the view inside [-margin, extent + margin],
 * preserving the span (and therefore the zoom anchor whenever possible).
 */
export function clampView(v: View, extentNs: number): View {
  const m = margin(extentNs);
  const lo = -m;
  const hi = extentNs + m;
  let span = v.end - v.start;
  if (!(span > 0) || !isFinite(span)) return fitAll(extentNs);
  let start = v.start;
  if (span < MIN_SPAN_NS) {
    const c = (v.start + v.end) / 2;
    span = MIN_SPAN_NS;
    start = c - span / 2;
  }
  if (span >= hi - lo) return { start: lo, end: hi };
  if (start < lo) start = lo;
  if (start + span > hi) start = hi - span;
  return { start, end: start + span };
}

/** Exponential approach of `cur` to `target`; k in 0..1 per step. Returns null when it has converged. */
export function approach(cur: View, target: View, k: number, epsNs: number): View | null {
  const s = cur.start + (target.start - cur.start) * k;
  const e = cur.end + (target.end - cur.end) * k;
  if (Math.abs(target.start - s) < epsNs && Math.abs(target.end - e) < epsNs) return null;
  return { start: s, end: e };
}

export function sameView(a: View, b: View): boolean {
  return a.start === b.start && a.end === b.end;
}
