// The selected time range (pure helpers; tested in selftest). The selection is a time range in trace ns:
// - a precise range (timeline drag, double-clicked marker / action / frame / annotation), or
// - whole frames (the frame-range control, a per-frame chart, the agent), whose time range is the frames' span.
// `frameRange` is derived: the frames containing the range (what frame-only consumers use, labelled as such).
// Pass-scoped queries take a RangeScope: whole frames → the frames (as before), precise → the window (the actions
// overlapping it), so a frame selection's results are unchanged and a precise one is exact.

import type { RangeScope } from "../api/types.ts";

export interface TimeSelection {
  startNs: number;
  endNs: number;
  /** True: the selection is exactly the frames `frameRange` (pass-scoped data is filtered by frames). False: a
   *  precise time range (pass-scoped data covers the actions overlapping it). */
  wholeFrames: boolean;
}

type FrameSpan = { startNs: number; endNs: number; index?: number };

/** Time span [first frame start, last frame end] of an inclusive frame range (null when the frames are unknown). */
export function frameRangeNs(frames: readonly FrameSpan[], range: [number, number]): [number, number] | null {
  const a = frames[Math.max(0, Math.min(range[0], range[1]))];
  const b = frames[Math.min(frames.length - 1, Math.max(range[0], range[1]))];
  return a && b && b.endNs > a.startNs ? [a.startNs, b.endNs] : null;
}

/** Inclusive frame indices (`Frame.index`, else the position in `frames`, sorted by time) overlapping [t0, t1); null when none does. A
 *  zero-length range selects the frame containing it. */
export function framesCovering(frames: readonly FrameSpan[], t0: number, t1: number): [number, number] | null {
  if (t1 < t0) [t0, t1] = [t1, t0];
  let a = -1;
  let b = -1;
  // binary search: first frame ending after t0
  let lo = 0;
  let hi = frames.length;
  while (lo < hi) {
    const m = (lo + hi) >> 1;
    if (frames[m].endNs <= t0) lo = m + 1;
    else hi = m;
  }
  for (let i = lo; i < frames.length; i++) {
    const f = frames[i];
    if (f.startNs >= t1 && !(t1 === t0 && f.startNs === t0)) break;
    if (f.endNs > t0 || (t1 === t0 && f.startNs <= t0 && f.endNs >= t0)) {
      if (a < 0) a = i;
      b = i;
    }
  }
  return a >= 0 ? [frames[a].index ?? a, frames[b].index ?? b] : null;
}

/** The scope of pass-scoped queries for a selection (null = everything). */
export function scopeOf(s: { timeRange: TimeSelection | null; frameRange: [number, number] | null }): RangeScope | null {
  const r = s.timeRange;
  if (r && !r.wholeFrames) return { frames: null, window: [r.startNs, r.endNs] };
  return s.frameRange ? { frames: s.frameRange, window: null } : null;
}

/**
 * The slice of a pass a precise selection picks, as fractions of an instance's duration: the part of the instance it
 * overlaps most, e.g. [0.25, 0.5]. null (whole instances) for a whole-frame selection, a selection that misses the
 * pass, or one that holds an instance whole. The Breakdown applies the slice to every instance of the pass, so a
 * part selected in one frame gets stats over all frames.
 */
export function passSliceOf(
  idx: { start: ArrayLike<number>; end: ArrayLike<number>; byPass: Map<number, ArrayLike<number>> },
  passKey: number,
  t: TimeSelection | null,
): [number, number] | null {
  if (!t || t.wholeFrames) return null;
  const ids = idx.byPass.get(passKey);
  if (!ids) return null;
  let best = -1;
  let bestOv = 0;
  for (let i = 0; i < ids.length; i++) {
    const a = ids[i];
    const s = idx.start[a];
    const e = idx.end[a];
    if (e <= t.startNs || s >= t.endNs) continue;
    if (s >= t.startNs && e <= t.endNs) return null;
    const ov = Math.min(e, t.endNs) - Math.max(s, t.startNs);
    if (ov > bestOv) {
      bestOv = ov;
      best = a;
    }
  }
  if (best < 0) return null;
  const s = idx.start[best];
  const d = idx.end[best] - s;
  if (!(d > 0)) return null;
  const a = Math.max(0, (Math.max(s, t.startNs) - s) / d);
  const b = Math.min(1, (Math.min(idx.end[best], t.endNs) - s) / d);
  return b > a && (a > 0 || b < 1) ? [a, b] : null;
}

/** "25–50% of each instance". */
export function sliceText(sl: [number, number]): string {
  const p = (v: number) => (v * 100).toFixed(v * 100 >= 10 || v === 0 ? 0 : 1);
  return `${p(sl[0])}–${p(sl[1])}% of each instance`;
}

/** Stable key of a scope (request de-duplication, staleness checks). */
export function scopeKey(sc: RangeScope | null | undefined): string {
  if (!sc) return "all";
  return `${sc.frames ? `f${sc.frames[0]}-${sc.frames[1]}` : ""}${sc.window ? `w${sc.window[0]}-${sc.window[1]}` : ""}` || "all";
}

export function sameScope(a: RangeScope | null | undefined, b: RangeScope | null | undefined): boolean {
  return scopeKey(a) === scopeKey(b);
}

/** Time span of the selection (precise range or the frames' span), null = none. */
export function selectionSpan(s: { timeRange: TimeSelection | null }): [number, number] | null {
  const r = s.timeRange;
  return r && r.endNs > r.startNs ? [r.startNs, r.endNs] : null;
}

/** A precise selection from [t0, t1) (ordered, clamped to [0, durationNs]); its frames are those overlapping it. */
export function preciseSelection(
  frames: readonly FrameSpan[],
  t0: number,
  t1: number,
  durationNs: number,
): { timeRange: TimeSelection; frameRange: [number, number] | null } | null {
  let a = Math.min(t0, t1);
  let b = Math.max(t0, t1);
  if (durationNs > 0) {
    a = Math.max(0, Math.min(durationNs, a));
    b = Math.max(0, Math.min(durationNs, b));
  }
  if (!(b > a) || !Number.isFinite(a) || !Number.isFinite(b)) return null;
  return { timeRange: { startNs: a, endNs: b, wholeFrames: false }, frameRange: framesCovering(frames, a, b) };
}

function ms(ns: number): string {
  const v = ns / 1e6;
  const a = Math.abs(v);
  return a >= 100 ? v.toFixed(2) : a >= 10 ? v.toFixed(3) : v.toFixed(4);
}

function durText(ns: number): string {
  const a = Math.abs(ns);
  if (a < 1000) return `${ns.toFixed(0)} ns`;
  if (a < 1e6) return `${(ns / 1e3).toFixed(a < 1e4 ? 2 : 1)} µs`;
  if (a < 1e9) return `${(ns / 1e6).toFixed(a < 1e7 ? 3 : 2)} ms`;
  return `${(ns / 1e9).toFixed(3)} s`;
}

/** "frame 3" / "frames 3–5 (3)". */
export function framesText(r: [number, number]): string {
  return r[0] === r[1] ? `frame ${r[0]}` : `frames ${r[0]}–${r[1]} (${r[1] - r[0] + 1})`;
}

/** "12.3456–12.9000 ms (0.554 ms)": a precise range. */
export function timeRangeText(r: { startNs: number; endNs: number }): string {
  return `${ms(r.startNs)}–${ms(r.endNs)} ms (${durText(r.endNs - r.startNs)})`;
}

/**
 * Label of what the selection covers: "all N frames", "frames 3–5 (3)", or for a precise range
 * "12.3456–12.9000 ms (0.554 ms)".
 */
export function selectionText(s: { timeRange: TimeSelection | null; frameRange: [number, number] | null }, frameCount: number): string {
  const r = s.timeRange;
  if (r && !r.wholeFrames) return timeRangeText(r);
  if (s.frameRange) return framesText(s.frameRange);
  return frameCount > 0 ? `all ${frameCount} frames` : "whole trace";
}

/**
 * Label of frame-only data for the selection: the same as selectionText for whole frames; for a precise range,
 * "frames 3–4, which contain the selection" (null frames: "no frame overlaps the selection").
 */
export function frameCoverageText(s: { timeRange: TimeSelection | null; frameRange: [number, number] | null }, frameCount: number): string {
  const r = s.timeRange;
  if (!r || r.wholeFrames) return selectionText(s, frameCount);
  return s.frameRange ? `${framesText(s.frameRange)}, which contain the selection` : "no frame overlaps the selection";
}

/** Label of a query scope (what a result was computed for). */
export function scopeText(sc: RangeScope | null | undefined, frameCount: number): string {
  if (sc?.window) return timeRangeText({ startNs: sc.window[0], endNs: sc.window[1] });
  if (sc?.frames) return framesText(sc.frames);
  return frameCount > 0 ? `all ${frameCount} frames` : "whole trace";
}
