// Sorted span index: binary-search culling, hit testing and sub-pixel merging (pure, node-testable).

/** Items per block for the label-culling max-duration summary. */
export const SPAN_BLOCK = 32;

export interface SpanIndex {
  n: number;
  /** Item ids, in start order. */
  ids: Uint32Array;
  /** Sorted start times. */
  start: Float64Array;
  end: Float64Array;
  /** Prefix max of `end` (monotone): lets overlapping spans be culled and hit-tested by binary search. */
  maxEnd: Float64Array;
  /** Max duration per SPAN_BLOCK items: lets label passes skip blocks with nothing wide enough. */
  blockMaxDur: Float64Array;
  maxDur: number;
}

/** First index i with a[i] >= x (a ascending). */
export function lowerBound(a: ArrayLike<number>, x: number, lo = 0, hi = a.length): number {
  while (lo < hi) {
    const m = (lo + hi) >>> 1;
    if (a[m] < x) lo = m + 1;
    else hi = m;
  }
  return lo;
}

/** First index i with a[i] > x (a ascending). */
export function upperBound(a: ArrayLike<number>, x: number, lo = 0, hi = a.length): number {
  while (lo < hi) {
    const m = (lo + hi) >>> 1;
    if (a[m] <= x) lo = m + 1;
    else hi = m;
  }
  return lo;
}

/** Build an index over the given ids; startOf/endOf read the item times. Sorts only if needed. */
export function buildSpanIndex(
  idsIn: ArrayLike<number>,
  startOf: (id: number) => number,
  endOf: (id: number) => number,
): SpanIndex {
  const n = idsIn.length;
  const ids = Uint32Array.from(idsIn);
  let sorted = true;
  for (let i = 1; i < n; i++) {
    if (startOf(ids[i]) < startOf(ids[i - 1])) {
      sorted = false;
      break;
    }
  }
  if (!sorted) {
    const tmp = Array.from(ids);
    tmp.sort((a, b) => startOf(a) - startOf(b) || a - b);
    ids.set(tmp);
  }
  const start = new Float64Array(n);
  const end = new Float64Array(n);
  const maxEnd = new Float64Array(n);
  const blockMaxDur = new Float64Array(Math.ceil(n / SPAN_BLOCK));
  let me = -Infinity;
  let maxDur = 0;
  for (let i = 0; i < n; i++) {
    const s = startOf(ids[i]);
    const e = Math.max(s, endOf(ids[i]));
    start[i] = s;
    end[i] = e;
    if (e > me) me = e;
    maxEnd[i] = me;
    const d = e - s;
    const b = (i / SPAN_BLOCK) | 0;
    if (d > blockMaxDur[b]) blockMaxDur[b] = d;
    if (d > maxDur) maxDur = d;
  }
  return { n, ids, start, end, maxEnd, blockMaxDur, maxDur };
}

/**
 * Index range [i0, i1) that may intersect [t0, t1). Every intersecting item is inside; items inside may still
 * end before t0 when spans overlap (callers check `end`).
 */
export function visibleRange(idx: SpanIndex, t0: number, t1: number): [number, number] {
  const i0 = upperBound(idx.maxEnd, t0);
  const i1 = lowerBound(idx.start, t1, i0);
  return [i0, i1];
}

/**
 * Hit test at time t with tolerance tol (ns). Returns the position (index into ids) of the best item or -1:
 * an item containing t wins (shortest first, i.e. innermost); otherwise the nearest one within tol.
 */
export function hitTest(idx: SpanIndex, t: number, tol: number): number {
  let i = upperBound(idx.start, t + tol) - 1;
  let best = -1;
  let bestD = Infinity;
  let bestDur = Infinity;
  for (let guard = 0; i >= 0 && idx.maxEnd[i] >= t - tol && guard < 4096; i--, guard++) {
    const s = idx.start[i];
    const e = idx.end[i];
    if (e < t - tol) continue;
    const d = t < s ? s - t : t > e ? t - e : 0;
    const dur = e - s;
    if (d < bestD || (d === bestD && dur < bestDur)) {
      best = i;
      bestD = d;
      bestDur = dur;
    }
  }
  return best;
}

/**
 * Walk the visible spans in pixel space (x relative to the plot's left edge), merging spans narrower than
 * minPx that start within the same minPx column into one run, so a row needs at most ~1 draw per pixel column
 * plus one per wide span.
 * emit(x0, x1, firstPos, count, flagged): firstPos = position of the first span of the run; flagged = some
 * member satisfied `flag` (e.g. belongs to the highlighted pass).
 */
export function forEachMergedSpan(
  idx: SpanIndex,
  viewStart: number,
  pxPerNs: number,
  widthPx: number,
  minPx: number,
  flag: ((pos: number) => boolean) | null,
  emit: (x0: number, x1: number, firstPos: number, count: number, flagged: boolean) => void,
): void {
  const t1 = viewStart + widthPx / pxPerNs;
  const [i0, i1] = visibleRange(idx, viewStart, t1);
  let rx0 = 0;
  let rx1 = -Infinity;
  let rFirst = -1;
  let rCount = 0;
  let rFlag = false;
  for (let i = i0; i < i1; i++) {
    const x1 = (idx.end[i] - viewStart) * pxPerNs;
    if (x1 < 0) continue;
    const x0 = (idx.start[i] - viewStart) * pxPerNs;
    if (x1 - x0 < minPx) {
      const e = Math.max(x1, x0 + minPx);
      // merge only while the run stays within ~one pixel column, so colours keep their per-pixel pattern
      if (rCount > 0 && x0 < rx0 + minPx) {
        if (e > rx1) rx1 = e;
        rCount++;
        if (!rFlag && flag !== null && flag(i)) rFlag = true;
        continue;
      }
      if (rCount > 0) emit(rx0, rx1, rFirst, rCount, rFlag);
      rx0 = x0;
      rx1 = e;
      rFirst = i;
      rCount = 1;
      rFlag = flag !== null && flag(i);
    } else {
      if (rCount > 0) {
        emit(rx0, rx1, rFirst, rCount, rFlag);
        rCount = 0;
      }
      emit(x0, x1, i, 1, flag !== null && flag(i));
    }
  }
  if (rCount > 0) emit(rx0, rx1, rFirst, rCount, rFlag);
}
