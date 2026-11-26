// Pure numeric helpers shared by the mock backend and the panels. No DOM, no React.
// Stats follow the store's SQL: quantile_cont (linear interpolation), stddev_pop, cv = stddev / mean.

import type { Stats } from "../api/types.ts";

/** Linear-interpolated quantile of an ascending-sorted array (DuckDB quantile_cont / numpy "linear"). */
export function quantileSorted(sorted: ArrayLike<number>, q: number): number {
  const n = sorted.length;
  if (n === 0) return NaN;
  if (n === 1) return sorted[0];
  const pos = (n - 1) * Math.min(1, Math.max(0, q));
  const lo = Math.floor(pos);
  const hi = Math.min(n - 1, lo + 1);
  return sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo);
}

/** Stats over the finite values; null when there are none. cv is 0 when mean and stddev are both 0. */
export function computeStats(values: ArrayLike<number | null>): Stats | null {
  const buf = new Float64Array(values.length);
  let n = 0;
  for (let i = 0; i < values.length; i++) {
    const v = values[i];
    if (v !== null && Number.isFinite(v)) buf[n++] = v;
  }
  if (n === 0) return null;
  const s = buf.subarray(0, n).sort();
  let sum = 0;
  for (let i = 0; i < n; i++) sum += s[i];
  const mean = sum / n;
  let ss = 0;
  for (let i = 0; i < n; i++) ss += (s[i] - mean) * (s[i] - mean);
  const sd = Math.sqrt(ss / n);
  const cv = mean !== 0 ? sd / Math.abs(mean) : sd === 0 ? 0 : Infinity;
  return {
    n,
    mean,
    median: quantileSorted(s, 0.5),
    p5: quantileSorted(s, 0.05),
    p95: quantileSorted(s, 0.95),
    min: s[0],
    max: s[n - 1],
    cv,
  };
}

export interface Histogram {
  lo: number;
  hi: number;
  counts: Uint32Array;
}

/** Fixed-width histogram over [lo, hi] (defaults: data min/max). Non-finite values are skipped. */
export function histogram(values: ArrayLike<number | null>, bins: number, lo?: number, hi?: number): Histogram {
  let mn = Infinity;
  let mx = -Infinity;
  for (let i = 0; i < values.length; i++) {
    const v = values[i];
    if (v === null || !Number.isFinite(v)) continue;
    if (v < mn) mn = v;
    if (v > mx) mx = v;
  }
  const a = lo ?? (Number.isFinite(mn) ? mn : 0);
  let b = hi ?? (Number.isFinite(mx) ? mx : 1);
  if (b <= a) b = a + (Math.abs(a) > 0 ? Math.abs(a) * 1e-3 : 1);
  const counts = new Uint32Array(Math.max(1, bins));
  const w = (b - a) / counts.length;
  for (let i = 0; i < values.length; i++) {
    const v = values[i];
    if (v === null || !Number.isFinite(v) || v < a || v > b) continue;
    counts[Math.min(counts.length - 1, Math.floor((v - a) / w))]++;
  }
  return { lo: a, hi: b, counts };
}

/** Deterministic PRNG (mulberry32). */
export function rng(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/** Standard normal from a uniform source (Box-Muller). */
export function gauss(rand: () => number): number {
  const u = Math.max(rand(), 1e-12);
  return Math.sqrt(-2 * Math.log(u)) * Math.cos(2 * Math.PI * rand());
}

/** Log-normal multiplier with mean 1 and the given coefficient of variation. */
export function lognormalUnitMean(rand: () => number, cv: number): number {
  const sigma = Math.sqrt(Math.log(1 + cv * cv));
  return Math.exp(-0.5 * sigma * sigma + sigma * gauss(rand));
}

/** Binary search: first index i with arr[i] >= x (arr ascending). */
export function lowerBound(arr: ArrayLike<number>, x: number): number {
  let lo = 0;
  let hi = arr.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (arr[mid] < x) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}
