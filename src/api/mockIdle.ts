// Mock get_gpu_activity (model::GpuActivityCols) and get_atomics_analysis (model::AtomicsAnalysis), modelled on the
// real rt_scene trace (docs/GPU_IDLE_AND_ATOMICS.md): idle gaps from the generated submits and actions, short 3D
// front-end bursts at submit boundaries, a periodic burst elsewhere, a few preemption spans. Browser mode only.

import type { ActivityStats, AtomicsAnalysis, GpuActivityCols, MemScope } from "./types.ts";
import { BURST_BOUNDARY_NS, BURST_PLACE, CPU_SIDE_NOTE, GAP_KIND, IDLE_OUTLIER_FACTOR } from "./types.ts";

function quantile(sorted: number[], q: number): number | null {
  if (sorted.length === 0) return null;
  const x = q * (sorted.length - 1);
  const i = Math.floor(x);
  const f = x - i;
  return i + 1 < sorted.length ? sorted[i] * (1 - f) + sorted[i + 1] * f : sorted[i];
}

/** `start` / `end`: action columns (id order); `submits`: [id, start, end] of the submit queue ranges. */
export function mockGpuActivity(start: Float64Array, end: Float64Array, submits: [number, number, number][]): GpuActivityCols {
  const cols: GpuActivityCols = {
    stats: {} as ActivityStats,
    notes: [CPU_SIDE_NOTE],
    gapStart: [],
    gapEnd: [],
    gapKind: [],
    gapOutlier: [],
    gapPrev: [],
    gapNext: [],
    gapActiveNs: [],
    burstStart: [],
    burstEnd: [],
    burstPlace: [],
    burstPeriodic: [],
    burstEngines: [],
    burstPeak: [],
    burstEdgeNs: [],
    preemptStart: [],
    preemptEnd: [],
    preemptAction: [],
  };
  const subs = [...submits].sort((a, b) => a[1] - b[1]);
  const order = Array.from(start.keys()).sort((a, b) => start[a] - start[b]);
  const gap = (s: number, e: number, kind: number, prev: number, next: number, active: number) => {
    cols.gapStart.push(s);
    cols.gapEnd.push(e);
    cols.gapKind.push(kind);
    cols.gapOutlier.push(0);
    cols.gapPrev.push(prev);
    cols.gapNext.push(next);
    cols.gapActiveNs.push(active);
  };
  const burst = (s: number, e: number, place: number, periodic: boolean, engines: number, edge: number) => {
    cols.burstStart.push(s);
    cols.burstEnd.push(e);
    cols.burstPlace.push(place);
    cols.burstPeriodic.push(periodic ? 1 : 0);
    cols.burstEngines.push(engines);
    cols.burstPeak.push(40 + ((s / 1000) % 50));
    cols.burstEdgeNs.push(edge);
  };
  const betweenKind = subs.length > 0 ? GAP_KIND.betweenSubmits : GAP_KIND.betweenActions;
  if (subs.length > 0) {
    let end0 = subs[0][2];
    let prevId = subs[0][0];
    for (let i = 1; i < subs.length; i++) {
      const [id, s, e] = subs[i];
      if (s > end0) {
        // a boundary burst of the 3D front end right before the submit (≤ 18 µs)
        const d = Math.min(18_000, (s - end0) / 4);
        burst(s - d - 2_000, s - 2_000, BURST_PLACE.boundary, false, 1, 2_000);
        gap(end0, s, betweenKind, prevId, id, d);
      }
      end0 = Math.max(end0, e);
      prevId = id;
    }
  } else {
    let e0 = -Infinity;
    let prev = -1;
    for (const a of order) {
      if (start[a] > e0 && prev >= 0) gap(e0, start[a], betweenKind, prev, a, 0);
      if (end[a] > e0) {
        e0 = end[a];
        prev = a;
      }
    }
  }
  // inside-submit gaps: action union holes ≥ 100 ns (first 4000 only, the mock does not need more)
  let e0 = -Infinity;
  let prev = -1;
  let si = 0;
  for (const a of order) {
    while (si < subs.length && subs[si][2] <= start[a]) si++;
    const sub = subs[si];
    if (sub && prev >= 0 && start[a] > e0 + 100 && e0 >= sub[1] && start[a] <= sub[2]) gap(e0, start[a], GAP_KIND.insideSubmit, prev, a, 0);
    if (end[a] > e0) {
      e0 = end[a];
      prev = a;
    }
  }
  // sort gaps by start
  const gi = cols.gapStart.map((_, i) => i).sort((a, b) => cols.gapStart[a] - cols.gapStart[b]);
  for (const k of ["gapStart", "gapEnd", "gapKind", "gapOutlier", "gapPrev", "gapNext", "gapActiveNs"] as const) {
    const v = cols[k];
    cols[k] = gi.map((i) => v[i]);
  }
  const between = cols.gapStart.map((s, i) => cols.gapEnd[i] - s).filter((_, i) => cols.gapKind[i] === betweenKind);
  between.sort((a, b) => a - b);
  const median = quantile(between, 0.5);
  const thr = between.length >= 3 && median ? median * IDLE_OUTLIER_FACTOR : null;
  if (thr) cols.gapOutlier = cols.gapStart.map((s, i) => (cols.gapEnd[i] - s > thr ? 1 : 0));
  // a periodic burst elsewhere every 16.67 ms (inside a submit when it lands there: then it is preemption)
  const t0 = order.length ? start[order[0]] : 0;
  let t1 = 0;
  for (let i = 0; i < end.length; i++) t1 = Math.max(t1, end[i]);
  let periodic = 0;
  // submits sorted by start; t increases: walk both lists with pointers
  let sp = 0;
  let ap = 0;
  let maxEnd = -Infinity;
  for (let t = t0 + 4e6; t < t1; t += 16.67e6) {
    while (sp < subs.length && subs[sp][1] <= t) maxEnd = Math.max(maxEnd, subs[sp++][2]);
    const inSub = t < maxEnd;
    if (inSub) {
      while (ap < order.length && start[order[ap]] <= t && end[order[ap]] <= t) ap++;
      const a = order[ap];
      cols.preemptStart.push(t);
      cols.preemptEnd.push(t + 12_200);
      cols.preemptAction.push(a !== undefined && start[a] <= t ? a : -1);
    } else {
      burst(t, t + 30_000, BURST_PLACE.elsewhere, true, 2, BURST_BOUNDARY_NS * 3);
      periodic++;
    }
  }
  const bi = cols.burstStart.map((_, i) => i).sort((a, b) => cols.burstStart[a] - cols.burstStart[b]);
  for (const k of ["burstStart", "burstEnd", "burstPlace", "burstPeriodic", "burstEngines", "burstPeak", "burstEdgeNs"] as const) {
    const v = cols[k];
    cols[k] = bi.map((i) => v[i]);
  }
  const count = (p: number) => cols.burstPlace.filter((x) => x === p).length;
  const durs = cols.burstStart.map((s, i) => cols.burstEnd[i] - s);
  cols.stats = {
    engines: ["3D Engine Activity", "Sync Compute in Flight"],
    engineMask: 3,
    engineStoredPct: 100,
    gridSamples: Math.round((t1 - t0) / 6100),
    samplesOutside: 0,
    samplesOutsideActive: cols.burstStart.length,
    samplesInside: 0,
    samplesInsideIdle: 0,
    bursts: cols.burstStart.length,
    burstsInSubmit: count(BURST_PLACE.inSubmit),
    burstsBoundary: count(BURST_PLACE.boundary),
    burstsElsewhere: count(BURST_PLACE.elsewhere),
    burstsPeriodic: periodic,
    longestBurstNs: durs.reduce((m, x) => Math.max(m, x), 0),
    longestElsewhereNs: periodic ? 30_000 : 0,
    periodNs: periodic >= 4 ? 16.67e6 : null,
    hasSubmits: subs.length > 0,
    medianGapNs: median,
    p90GapNs: quantile(between, 0.9),
    outlierThresholdNs: thr,
    busySpanNs: t1 - t0,
  };
  return cols;
}

/** Mock atomics: passes whose key is a multiple of 3 use atomics (one heavy with shared-memory conflicts). */
export function mockAtomicsAnalysis(seed: number, scope: MemScope): AtomicsAnalysis {
  const uses = seed % 3 === 0;
  const heavy = seed % 9 === 0;
  const dur = Math.max(1, scope.durationNs);
  const global = uses ? (heavy ? 48e6 : 2.1e6) * (dur / 1e6) : 0;
  const shared = uses ? (heavy ? 12e6 : 0.4e6) * (dur / 1e6) : 0;
  const total = global + shared;
  const gbps = (b: number) => b / dur;
  const busy = heavy ? 34 : uses ? 1.2 : 0;
  const cpr = heavy ? 1.8 : 0.05;
  return {
    scope,
    hasTraffic: uses,
    traffic: uses
      ? [
          { id: "global", label: "Global atomics", bytes: global, sharePct: (global / total) * 100, gbps: gbps(global), activePct: heavy ? 62 : 14 },
          { id: "shared", label: "Shared-memory atomics", bytes: shared, sharePct: (shared / total) * 100, gbps: gbps(shared), activePct: heavy ? 40 : 6 },
        ]
      : [],
    totalBytes: total,
    globalIncludesSurface: false,
    l2: uses
      ? [
          {
            id: "vidl2",
            label: "L2 atomic unit (video memory)",
            busyPct: busy,
            activePct: heavy ? 55 : 8,
            whileActivePct: heavy ? 61 : 15,
            p90WhileActivePct: heavy ? 92 : 22,
            verdict: heavy ? "bursts" : "light",
          },
        ]
      : [],
    shared: uses
      ? {
          requestedBytes: shared,
          dataStageBytes: shared * (1 + cpr),
          overheadBytes: shared * cpr,
          overheadPct: (cpr / (1 + cpr)) * 100,
          conflictBytes: shared * cpr * 0.9,
          conflictSharePct: ((cpr * 0.9) / (1 + cpr)) * 100,
          conflictsPerRequest: cpr,
          dataStagePct: heavy ? 18 : 0.6,
          dataStageWhileActivePct: heavy ? 44 : 9,
        }
      : null,
    vidl2HitPct: uses ? (heavy ? 97.5 : 88) : null,
    sysl2HitPct: null,
    stalls: uses
      ? [
          { metric: "Stalled on LG Throttle", label: "LG throttle", cycles: heavy ? 5.2e6 : 4e4, meaning: "global / local memory queue full" },
          { metric: "Stalled on MIO Throttle", label: "MIO throttle", cycles: heavy ? 2.4e6 : 1e4, meaning: "shared memory / special-function queue full" },
          { metric: "Stalled on Long Scoreboard", label: "Long scoreboard", cycles: heavy ? 9.1e6 : 2e5, meaning: "waiting on a global / local / surface / texture result" },
          { metric: "Stalled on Membar", label: "Membar", cycles: heavy ? 0.8e6 : 0, meaning: "waiting on a memory barrier" },
        ]
      : [],
    verdictKind: !uses ? "none" : heavy ? "shared_conflicts" : "light",
    verdict: !uses
      ? "No atomics"
      : heavy
        ? `Shared-memory atomics conflict: ${cpr.toFixed(1)} extra bank wavefronts per request; L2 atomic unit in bursts (61% of the L2 cycles while active)`
        : "Atomics light: L2 atomic unit busy 1.2% of the L2 cycles",
    notes: [],
  };
}
