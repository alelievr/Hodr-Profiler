// Synthetic trace for the timeline dev harness and tests (pure, deterministic, node-runnable).
// Defaults: 3,000 frames × 34 passes ≈ 102k actions on 2 queues, nested markers on the graphics queue,
// a foreign-context interval, 8 metric lanes, metric coverage ending at 40 % of the trace, and 34 queue
// ranges per frame ≈ 102k ranges: submits, command buffers (some named), pipelines (named and raw
// handles, one per pair of passes) and barriers between passes.

import { RANGE_RECORD_BYTES } from "../../api/types.ts";
import type { ContextRange, Frame, Marker, Queue, SeriesEnvelope } from "../../api/types.ts";
import type { ActionStallBars, CategoryDef, CategoryEnvelope, MetricLane, TimelineData } from "../types.ts";
import { packStallBars } from "../categories.ts";

export interface SynthOptions {
  frames?: number;
  passesGraphics?: number;
  passesCompute?: number;
  framePeriodNs?: number;
  seed?: number;
  /** Generate queue ranges (default true). */
  ranges?: boolean;
}

/** Small deterministic PRNG (mulberry32). */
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

const GFX_NAMES = ["vkCmdDrawIndexed", "vkCmdDraw", "vkCmdDispatch", "vkCmdCopyImage", "vkCmdBlitImage", "vkCmdClearColorImage"];
const GROUPS = ["Shadows", "GBuffer", "Lighting", "Post", "UI"];
/** Graphics pipelines, one per pair of passes; null = no debug name (raw handle). "FullscreenTri" is bound twice. */
const GFX_PIPES: (string | null)[] = [
  "ShadowDepth",
  "ShadowDepthAlpha",
  null,
  "GBufferOpaque",
  "GBufferMasked",
  null,
  "FullscreenTri",
  "InterlockColor",
  "DeferredLighting",
  null,
  "TAAResolve",
  "Bloom",
  null,
  "FullscreenTri",
];
const COMP_PIPES: (string | null)[] = ["ClusterCull", null, "AsyncSSAO"];

/** Packed range record (src/api/types.ts RANGE_RECORD_BYTES layout). */
interface SynthRange {
  s: number;
  e: number;
  name: string;
  frame: number;
  q: number;
  kind: number;
  named: boolean;
}

export interface SynthTrace {
  data: TimelineData;
  laneDefs: { name: string; maxValue: number; seed: number }[];
}

export function synthTrace(o: SynthOptions = {}): SynthTrace {
  const nFrames = o.frames ?? 3000;
  const pG = o.passesGraphics ?? 28;
  const pC = o.passesCompute ?? 6;
  const period = o.framePeriodNs ?? 8_000_000;
  const rand = rng(o.seed ?? 1234);

  // pass definitions: base duration, name, group
  const gfx = Array.from({ length: pG }, (_, i) => ({
    key: 1000 + i,
    base: GFX_NAMES[i % GFX_NAMES.length],
    dur: 20_000 + Math.pow(rand(), 2.2) * 600_000,
    group: GROUPS[Math.min(GROUPS.length - 1, Math.floor((i / pG) * GROUPS.length))],
  }));
  const comp = Array.from({ length: pC }, (_, i) => ({
    key: 2000 + i,
    base: "vkCmdDispatch",
    dur: 40_000 + rand() * 500_000,
    group: "Async",
  }));
  const names: string[] = [];
  const nameIdx = new Map<string, number>();
  const nameOf = (s: string) => {
    let i = nameIdx.get(s);
    if (i === undefined) {
      i = names.length;
      names.push(s);
      nameIdx.set(s, i);
    }
    return i;
  };
  const passLabels = new Map<number, string>();
  gfx.forEach((p, i) => passLabels.set(p.key, `Frame/${p.group} #${i} ${p.base}`));
  comp.forEach((p, i) => passLabels.set(p.key, `Async #${i} ${p.base}`));

  const withRanges = o.ranges ?? true;
  const ranges: SynthRange[] = [];
  const handle = (j: number, q: number) => `0x000001ad${(0x80729cd0 + j * 0x1c40 + q * 0x100000).toString(16)} | VkPipeline`;
  const pipeName = (q: number, j: number) => (q === 0 ? GFX_PIPES[j % GFX_PIPES.length] : COMP_PIPES[j % COMP_PIPES.length]);
  const labelFor = (q: number, passIdx: number, call: string) => {
    if (!withRanges) return call;
    const pn = pipeName(q, passIdx >> 1);
    return pn ? `${pn} · ${call}` : call;
  };
  const counters = new Map<string, number>();
  const nextIndex = (q: number, kind: number) => {
    const k = `${q}:${kind}`;
    const v = counters.get(k) ?? 0;
    counters.set(k, v + 1);
    return v;
  };
  const RANGE_NAMES = ["vkQueueSubmit2", "VkCommandBuffer", "", "vkCmdPipelineBarrier2"];
  const addRange = (s: number, e: number, frame: number, q: number, kind: number, debugName: string | null, pipeIdx = 0) => {
    const idx = nextIndex(q, kind);
    const name = debugName ?? (kind === 2 ? handle(pipeIdx, q) : `${RANGE_NAMES[kind]} (${idx})`);
    ranges.push({ s, e: Math.max(s, e), name, frame, q, kind, named: debugName !== null });
  };
  // per-frame pass times, for the ranges
  const gs = new Float64Array(pG);
  const ge = new Float64Array(pG);
  const cs = new Float64Array(pC);
  const ce = new Float64Array(pC);

  const total = nFrames * (pG + pC);
  const buf = new ArrayBuffer(total * 32);
  const dv = new DataView(buf);
  let n = 0;
  const push = (s: number, e: number, name: number, pass: number, frame: number, q: number, depth: number) => {
    const o = n * 32;
    dv.setFloat64(o, s, true);
    dv.setFloat64(o + 8, e, true);
    dv.setUint32(o + 16, name, true);
    dv.setUint32(o + 20, pass, true);
    dv.setUint32(o + 24, frame, true);
    dv.setUint16(o + 28, q, true);
    dv.setUint16(o + 30, depth, true);
    n++;
  };

  const frames: Frame[] = [];
  const markers: Marker[] = [];
  const contexts: ContextRange[] = [];
  const durationNs = nFrames * period;
  // foreign context: a burst of short intervals around 55 % of the trace; actions there get delayed
  const foreign: [number, number][] = [];
  {
    let t = durationNs * 0.55;
    for (let i = 0; i < 24; i++) {
      const d = 600_000 + rand() * 2_500_000;
      foreign.push([t, t + d]);
      t += d + 3_000_000 + rand() * 9_000_000;
    }
  }
  let fi = 0;
  const delayAt = (t: number) => {
    while (fi < foreign.length && foreign[fi][1] < t) fi++;
    return fi < foreign.length && foreign[fi][0] <= t ? foreign[fi][1] - t : 0;
  };

  let markerId = 0;
  for (let f = 0; f < nFrames; f++) {
    const f0 = f * period;
    frames.push({ index: f, startNs: f0, endNs: f0 + period });
    const jitter = 0.9 + rand() * 0.2;
    // graphics queue
    let t = f0 + 150_000 + rand() * 50_000;
    const groupSpans = new Map<string, [number, number]>();
    for (let pi = 0; pi < gfx.length; pi++) {
      const p = gfx[pi];
      t += delayAt(t);
      const d = p.dur * jitter * (0.95 + rand() * 0.1);
      const s = t;
      const e = s + d;
      // markers on a subset: only frames where f % 4 != 3, so some frames have none
      const marked = f % 4 !== 3;
      push(s, e, nameOf(labelFor(0, pi, `${p.base} (${Math.floor(rand() * 40)})`)), p.key, f, 0, marked ? (p.group === "Shadows" ? 3 : 2) : 0);
      gs[pi] = s;
      ge[pi] = e;
      const g = groupSpans.get(p.group);
      if (g) g[1] = e;
      else groupSpans.set(p.group, [s, e]);
      t = e + 2_000 + rand() * 6_000;
    }
    if (f % 4 !== 3) {
      const frameMarker = markerId++;
      const first = [...groupSpans.values()][0];
      markers.push({ id: frameMarker, queueRow: 0, parent: null, depth: 0, name: "Frame", startNs: first[0] - 1000, endNs: t, frame: f });
      for (const [g, [s, e]] of groupSpans) {
        const id = markerId++;
        markers.push({ id, queueRow: 0, parent: frameMarker, depth: 1, name: g, startNs: s, endNs: e, frame: f });
        if (g === "Shadows") {
          const mid = (s + e) / 2;
          markers.push({ id: markerId++, queueRow: 0, parent: id, depth: 2, name: "Cascade 0", startNs: s, endNs: mid, frame: f });
          markers.push({ id: markerId++, queueRow: 0, parent: id, depth: 2, name: "Cascade 1", startNs: mid, endNs: e, frame: f });
        }
      }
    }
    // compute queue (async, overlapping the graphics work)
    let tc = f0 + 1_000_000 + rand() * 400_000;
    for (let pi = 0; pi < comp.length; pi++) {
      const p = comp[pi];
      tc += delayAt(tc);
      const d = p.dur * jitter;
      push(tc, tc + d, nameOf(labelFor(1, pi, `${p.base} (${Math.floor(rand() * 8)})`)), p.key, f, 1, 0);
      cs[pi] = tc;
      ce[pi] = tc + d;
      tc += d + 20_000 + rand() * 300_000;
    }
    if (withRanges && pG >= 2) {
      // graphics: 2 submits (first half / second half), 3 command buffers, a pipeline per pair of passes,
      // a barrier before every third pass
      const half = pG >> 1;
      const s1 = gs[0] - 20_000;
      const e1 = ge[half - 1] + 1_000;
      addRange(s1, e1, f, 0, 0, null);
      addRange(e1 + 500, ge[pG - 1] + 5_000, f, 0, 0, null);
      addRange(s1 + 4_000, ge[half - 1], f, 0, 1, f % 2 === 0 ? "MainCmd" : null);
      const mid = half + ((pG - half) >> 1);
      addRange(gs[half] - 200, ge[mid - 1], f, 0, 1, "PostCmd");
      addRange(gs[mid] - 200, ge[pG - 1], f, 0, 1, null);
      for (let j = 0; 2 * j < pG; j++) {
        const a = 2 * j;
        const b = Math.min(pG - 1, a + 1);
        const end = b + 1 < pG ? gs[b + 1] - 400 : ge[b];
        addRange(gs[a] - 300, end, f, 0, 2, pipeName(0, j), j);
      }
      for (let i = 3; i < pG; i += 3) addRange(ge[i - 1] + 300, Math.max(ge[i - 1] + 1_200, gs[i] - 400), f, 0, 3, null);
    }
    if (withRanges && pC >= 1) {
      addRange(cs[0] - 15_000, ce[pC - 1] + 4_000, f, 1, 0, null);
      addRange(cs[0] - 10_000, ce[pC - 1], f, 1, 1, null);
      for (let j = 0; 2 * j < pC; j++) {
        const a = 2 * j;
        const b = Math.min(pC - 1, a + 1);
        addRange(cs[a] - 500, ce[b] + 200, f, 1, 2, pipeName(1, j), j);
      }
      if (pC >= 4) addRange(ce[2] + 1_000, ce[2] + 9_000, f, 1, 3, null);
    }
  }
  contexts.push({ processName: "rt_scene.exe", pid: 4242, isTarget: true, startNs: 0, endNs: durationNs });
  for (const [s, e] of foreign) contexts.push({ processName: "dwm.exe", pid: 1337, isTarget: false, startNs: s, endNs: e });

  // packed buffer must be in id order = trace order: sort records by start time
  const starts = new Float64Array(n);
  for (let i = 0; i < n; i++) starts[i] = dv.getFloat64(i * 32, true);
  const order = Array.from({ length: n }, (_, i) => i).sort((a, b) => starts[a] - starts[b]);
  const sorted = new ArrayBuffer(n * 32);
  const src = new Uint8Array(buf);
  const dst = new Uint8Array(sorted);
  order.forEach((from, to) => dst.set(src.subarray(from * 32, from * 32 + 32), to * 32));

  // packed ranges, ids ordered by (kind, queue, start) like the backend's per-kind import
  ranges.sort((a, b) => a.kind - b.kind || a.q - b.q || a.s - b.s);
  const rangeNames: string[] = [];
  const rangeNameIdx = new Map<string, number>();
  const rbuf = new ArrayBuffer(ranges.length * RANGE_RECORD_BYTES);
  {
    const rdv = new DataView(rbuf);
    const kindIdx = new Map<string, number>();
    ranges.forEach((r, i) => {
      let ni = rangeNameIdx.get(r.name);
      if (ni === undefined) {
        ni = rangeNames.length;
        rangeNames.push(r.name);
        rangeNameIdx.set(r.name, ni);
      }
      const k = `${r.q}:${r.kind}`;
      const idx = kindIdx.get(k) ?? 0;
      kindIdx.set(k, idx + 1);
      const o = i * RANGE_RECORD_BYTES;
      rdv.setFloat64(o, r.s, true);
      rdv.setFloat64(o + 8, r.e, true);
      rdv.setUint32(o + 16, ni, true);
      rdv.setUint32(o + 20, r.frame, true);
      rdv.setUint16(o + 24, r.q, true);
      rdv.setUint8(o + 26, r.kind);
      rdv.setUint8(o + 27, r.named ? 1 : 0);
      rdv.setUint32(o + 28, idx, true);
    });
  }

  const queues: Queue[] = [
    { deviceIndex: 0, queueIndex: 0, row: 0, kind: "graphics", name: "Graphics queue 0" },
    { deviceIndex: 0, queueIndex: 1, row: 1, kind: "compute", name: "Compute queue 1" },
  ];
  const laneNames = [
    ["SM Throughput %", 100],
    ["DRAM Throughput %", 100],
    ["L2 Hit Rate %", 100],
    ["Warp Occupancy %", 100],
    ["Graphics Busy %", 100],
    ["PCIe Read MB/s", 20000],
    ["Tensor Active %", 100],
    ["VRAM Bandwidth GB/s", 1800],
  ] as const;
  return {
    data: {
      durationNs,
      actions: sorted,
      actionNames: names,
      frames,
      queues,
      markers,
      contexts,
      metricCoverageEndNs: durationNs * 0.4,
      passLabels,
      ranges: rbuf,
      rangeNames,
    },
    laneDefs: laneNames.map(([name, maxValue], i) => ({ name, maxValue, seed: 77 + i * 13 })),
  };
}

const SAMPLE_NS = 6086;

/** Deterministic sample value at sample index k for a lane (smooth trend + per-frame periodicity + noise). */
function sampleValue(k: number, seed: number, maxValue: number): number {
  const t = k * SAMPLE_NS;
  let h = Math.imul((k ^ (seed * 2654435761)) >>> 0, 0x9e3779b1) >>> 0;
  h ^= h >>> 15;
  h = Math.imul(h, 0x85ebca77) >>> 0;
  const noise = (h >>> 8) / 16777216;
  const frame = Math.sin((t / 8_000_000) * Math.PI * 2 + seed) * 0.5 + 0.5;
  const trend = Math.sin(t / 3.1e9 + seed * 0.7) * 0.5 + 0.5;
  const v = 0.15 + 0.45 * frame * (0.4 + 0.6 * trend) + 0.3 * noise;
  return Math.min(1, v) * maxValue;
}

/**
 * Envelope over [t0, t1) in `buckets` buckets, like the backend's get_series. Samples stop at coverageEnd.
 * Each bucket evaluates at most `perBucket` samples (strided) so wide views stay cheap.
 */
export function synthEnvelope(
  def: { maxValue: number; seed: number },
  key: { metricIndex: number; subIndex: number },
  t0: number,
  t1: number,
  buckets: number,
  coverageEnd: number,
  perBucket = 12,
): SeriesEnvelope {
  const env: SeriesEnvelope = { key, t: [], min: [], max: [], mean: [] };
  const end = Math.min(t1, coverageEnd);
  if (end <= t0) return env;
  const w = (t1 - t0) / buckets;
  for (let b = 0; b < buckets; b++) {
    const bs = t0 + b * w;
    if (bs >= end) break;
    const be = Math.min(bs + w, end);
    const k0 = Math.max(0, Math.floor(bs / SAMPLE_NS));
    const k1 = Math.max(k0 + 1, Math.ceil(be / SAMPLE_NS));
    const stride = Math.max(1, Math.floor((k1 - k0) / perBucket));
    let mn = Infinity;
    let mx = -Infinity;
    let sum = 0;
    let c = 0;
    for (let k = k0; k < k1; k += stride) {
      const v = sampleValue(k, def.seed, def.maxValue);
      if (v < mn) mn = v;
      if (v > mx) mx = v;
      sum += v;
      c++;
    }
    env.t.push(bs);
    env.min.push(mn);
    env.max.push(mx);
    env.mean.push(sum / c);
  }
  return env;
}

export function synthLanes(
  trace: SynthTrace,
  view: { startNs: number; endNs: number } | null,
  buckets = 2000,
): MetricLane[] {
  const cov = trace.data.metricCoverageEndNs ?? Infinity;
  return trace.laneDefs.map((d, i) => {
    const key = { metricIndex: i, subIndex: 0 };
    const envelope = view ? synthEnvelope(d, key, Math.max(0, view.startNs), Math.max(0, view.endNs), buckets, cov) : null;
    return { key, name: d.name, maxValue: d.maxValue, envelope };
  });
}

// ------------------------------------------------------------------------------------- breakdown categories

/** Shader-profiler stall types (get_shader_catalog stall_reason_types order) with Nsight-like colours. */
export const STALL_TYPES: [name: string, color: string][] = [
  ["Selected", "#4caf50"],
  ["Not Selected", "#8bc34a"],
  ["Barrier", "#ab47bc"],
  ["Sleeping", "#78909c"],
  ["Branch Resolving", "#ff9800"],
  ["Wait", "#ffca28"],
  ["Long Scoreboard", "#e53935"],
  ["Short Scoreboard", "#f06292"],
  ["MIO Throttle", "#5c6bc0"],
  ["LG Throttle", "#42a5f5"],
  ["Tex Throttle", "#26c6da"],
  ["Math Pipe Throttle", "#d4e157"],
  ["No Instruction", "#8d6e63"],
  ["Dispatch Stall", "#bdbdbd"],
  ["Drain", "#90a4ae"],
  ["Membar", "#7e57c2"],
  ["Misc", "#546e7a"],
];
/** PM stall metrics (19): name + index of the matching shader-profiler type (colour). */
const PM_STALLS: [string, number][] = [
  ["Long Scoreboard", 6],
  ["Short Scoreboard", 7],
  ["Wait", 5],
  ["Math Pipe Throttle", 11],
  ["MIO Throttle", 8],
  ["LG Throttle", 9],
  ["Tex Throttle", 10],
  ["Branch Resolving", 4],
  ["Barrier", 2],
  ["Membar", 15],
  ["No Instructions", 12],
  ["Dispatch Stall", 13],
  ["Drain", 14],
  ["Sleeping", 3],
  ["Selected", 0],
  ["Not Selected", 1],
  ["Misc", 16],
  ["Long Scoreboard (RTCore)", 6],
  ["MIO Throttle (RTCore)", 8],
];

const series = (names: string[], unit: string, maxValue: number) => names.map((name) => ({ key: name, name, unit, maxValue }));

/** The six categories of FEATURE3 (54 series), as the shell would build them from get_category_lanes. */
export function synthCategoryDefs(): CategoryDef[] {
  return [
    {
      id: "pipes",
      name: "SM pipes",
      kind: "lanes",
      series: series(["Issue", "ALU", "FMA", "FMAHeavy", "XU", "Uniform", "ALU64", "Tensor", "SM Throughput"], "%", 100),
      summary: { kind: "argmax", series: [1, 2, 3, 4, 5, 6, 7] },
    },
    {
      id: "stalls",
      name: "Warp stalls",
      kind: "stacked",
      normalize: true,
      series: PM_STALLS.map(([name, t]) => ({ key: name, name, unit: "warps", maxValue: 8, color: STALL_TYPES[t][1] })),
    },
    { id: "samples", name: "Stall samples", kind: "actionBars", series: [] },
    {
      id: "memory",
      name: "Memory",
      kind: "lanes",
      series: [
        ...series(["L1TEX Throughput", "L1TEX LSU Data-Stage", "L1TEX Texture Data-Stage", "L1TEX Hit-Rate", "VidL2 Throughput", "VidL2 Sector Hit-Rate", "VRAM Bandwidth"], "%", 100),
        ...series(["Global", "Local", "Shared", "Texture", "Surface"], "GB/s", 1800),
        ...series(["Latency Local/Global Read", "Latency Texture/Surface Read"], "cycles", 1200),
      ],
      rows: [
        { kind: "lines", name: "L1TEX · L2 · VRAM", series: [0, 4, 6] },
        { kind: "lines", name: "L1TEX stages", series: [1, 2] },
        { kind: "lines", name: "Hit rates", series: [3, 5] },
        { kind: "stacked", name: "Bandwidth by space", series: [7, 8, 9, 10, 11], maxValue: 2400 },
        { kind: "lines", name: "Read latency", series: [12, 13] },
      ],
      summary: { kind: "max", series: [0, 4, 6] },
    },
    {
      id: "divergence",
      name: "Divergence",
      kind: "lanes",
      series: series(["Active Threads / Warp", "Predicated-On Threads / Warp", "Threads Launched / Warp"], "threads", 32),
      rows: [{ kind: "lines", name: "Threads per warp", series: [0, 1, 2] }],
      summary: { kind: "row", row: 0 },
    },
    {
      id: "occupancy",
      name: "Occupancy",
      kind: "lanes",
      series: [
        ...series(["VTG Warps", "Pixel Warps", "CS Warps", "Unallocated Warps"], "warps", 48),
        ...series(["Pixel Registers", "VTG Registers", "CS Registers", "Shared Memory"], "%", 100),
        ...series(["Active Thread Groups"], "", 32),
      ],
      rows: [
        { kind: "stacked", name: "Warps by stage", series: [0, 1, 2, 3], maxValue: 48 },
        { kind: "lines", name: "Register allocation", series: [4, 5, 6] },
        { kind: "lines", name: "Shared memory", series: [7] },
        { kind: "lines", name: "Thread groups", series: [8] },
      ],
      summary: { kind: "row", row: 0 },
    },
  ];
}

type WorkKind = "alu" | "memory" | "raster" | "vertex" | "copy";
// per kind: values for the 54 series, in category order (pipes 9, stalls 19, memory 14, divergence 3, occupancy 9)
const PROFILES: Record<WorkKind, number[]> = {
  alu: [
    ...[70, 45, 82, 58, 28, 15, 2, 0, 84],
    ...[0.8, 1.1, 2, 6.5, 0.6, 0.2, 0.1, 0.4, 0.3, 0.05, 0.3, 0.2, 0.05, 0.1, 3, 2, 0.2, 0, 0],
    ...[25, 20, 5, 85, 15, 90, 8, 120, 5, 300, 20, 2, 300, 400],
    ...[28, 26, 32],
    ...[0, 0, 36, 12, 0, 0, 60, 40, 12],
  ],
  memory: [
    ...[22, 10, 14, 5, 3, 6, 0, 0, 30],
    ...[9, 0.6, 1, 0.2, 0.8, 1.5, 0.3, 0.1, 0.1, 0.3, 0.4, 0.2, 0.2, 0.1, 0.8, 0.4, 0.2, 0, 0],
    ...[70, 62, 10, 40, 76, 55, 86, 900, 40, 60, 100, 30, 900, 700],
    ...[31, 30, 32],
    ...[0, 0, 28, 20, 0, 0, 45, 20, 10],
  ],
  raster: [
    ...[48, 32, 52, 30, 16, 10, 1, 0, 58],
    ...[3, 1.5, 1.5, 0.8, 1, 0.4, 3.2, 0.6, 0.6, 0.1, 0.4, 0.3, 0.2, 0.1, 1.5, 1, 0.2, 0, 0],
    ...[56, 20, 52, 70, 40, 75, 36, 200, 10, 100, 700, 50, 500, 600],
    ...[22, 19, 30],
    ...[10, 26, 0, 12, 55, 30, 0, 0, 0],
  ],
  vertex: [
    ...[40, 38, 45, 20, 22, 12, 0, 0, 46],
    ...[1.6, 1, 2.2, 1.2, 1.4, 0.3, 0.2, 0.2, 0.3, 0.1, 0.6, 0.4, 0.3, 0.1, 1.6, 1, 0.2, 0, 0],
    ...[34, 30, 6, 80, 30, 82, 22, 260, 0, 40, 20, 0, 400, 300],
    ...[30, 29, 32],
    ...[30, 6, 0, 12, 18, 62, 0, 0, 0],
  ],
  copy: [
    ...[6, 3, 2, 0, 0, 2, 0, 0, 12],
    ...[4, 0.2, 0.4, 0, 0.2, 3, 0.1, 0, 0, 0.1, 0.5, 0.1, 1, 0, 0.2, 0.1, 0.1, 0, 0],
    ...[30, 26, 5, 20, 62, 30, 92, 1150, 0, 0, 0, 220, 820, 0],
    ...[32, 32, 32],
    ...[0, 0, 8, 40, 0, 0, 10, 0, 2],
  ],
};
/** Between actions: no warps (stalls 0, divergence and hit rates undefined), everything unallocated. */
const IDLE: number[] = [
  ...[1, 0.5, 0.5, 0, 0, 0.3, 0, 0, 1],
  ...Array<number>(19).fill(0),
  ...[1, 0.5, 0, NaN, 1, NaN, 2, 5, 0, 0, 0, 0, NaN, NaN],
  ...[NaN, NaN, NaN],
  ...[0, 0, 0, 48, 0, 0, 0, 0, 0],
];
const N_SERIES = 54;

function hash01(x: number): number {
  let h = Math.imul((x ^ 0x9e3779b9) >>> 0, 0x85ebca6b) >>> 0;
  h ^= h >>> 13;
  h = Math.imul(h, 0xc2b2ae35) >>> 0;
  h ^= h >>> 16;
  return (h >>> 0) / 4294967296;
}

function passKind(base: string, group: string, key: number): WorkKind {
  if (base === "vkCmdCopyImage" || base === "vkCmdBlitImage" || base === "vkCmdClearColorImage") return "copy";
  if (base === "vkCmdDispatch") return hash01(key) < 0.5 ? "alu" : "memory";
  if (group === "Shadows") return "vertex";
  return hash01(key * 7 + 1) < 0.25 ? "memory" : "raster";
}

/** Everything needed to synthesise category envelopes and stall bars for a synthetic trace (built once). */
export interface SynthCategories {
  defs: CategoryDef[];
  /** Analysed window: 20 % → 80 % of the trace. */
  windows: { startNs: number; endNs: number }[];
  /** Per queue: action starts / ends / profile index, sorted by start. */
  queues: { start: Float64Array; end: Float64Array; prof: Uint16Array }[];
  /** Profile per pass (N_SERIES values each, with a per-pass jitter). */
  profiles: Float32Array;
  /** Work kind per profile index. */
  kinds: WorkKind[];
  bars: ActionStallBars;
}

export function synthCategories(trace: SynthTrace): SynthCategories {
  const d = trace.data;
  const defs = synthCategoryDefs();
  const n = d.actions.byteLength / 32;
  const dv = new DataView(d.actions);
  const passIndex = new Map<number, number>();
  const kinds: WorkKind[] = [];
  const profList: number[][] = [];
  const passOf = (pk: number, nameIdx: number): number => {
    let i = passIndex.get(pk);
    if (i === undefined) {
      i = profList.length;
      passIndex.set(pk, i);
      const label = d.actionNames[nameIdx] ?? "";
      const base = (label.split(" · ").pop() ?? "").replace(/\s*\(\d+(-\d+)?\)$/, "");
      const group = ((d.passLabels.get(pk) ?? "").split("/")[1] ?? "").split(" ")[0];
      const kind = passKind(base, group, pk);
      kinds.push(kind);
      // per-pass variation: ±25 % per series; tensor work in some ALU passes
      const p = PROFILES[kind].map((v, s) => v * (0.75 + 0.5 * hash01(pk * 131 + s)));
      if (kind === "alu" && hash01(pk + 5) < 0.4) p[7] = 55 + 30 * hash01(pk + 9);
      profList.push(p);
    }
    return i;
  };
  const perQ = new Map<number, { s: number[]; e: number[]; p: number[] }>();
  const profOf = new Uint16Array(n);
  for (let i = 0; i < n; i++) {
    const o = i * 32;
    const q = dv.getUint16(o + 28, true);
    let l = perQ.get(q);
    if (!l) perQ.set(q, (l = { s: [], e: [], p: [] }));
    const pi = passOf(dv.getUint32(o + 20, true), dv.getUint32(o + 16, true));
    profOf[i] = pi;
    l.s.push(dv.getFloat64(o, true));
    l.e.push(dv.getFloat64(o + 8, true));
    l.p.push(pi);
  }
  const queues = [...perQ.keys()]
    .sort((a, b) => a - b)
    .map((q) => {
      const l = perQ.get(q)!;
      return { start: Float64Array.from(l.s), end: Float64Array.from(l.e), prof: Uint16Array.from(l.p) };
    });
  const profiles = new Float32Array(profList.length * N_SERIES);
  profList.forEach((p, i) => profiles.set(p, i * N_SERIES));
  const D = d.durationNs;
  const windows = [{ startNs: D * 0.2, endNs: D * 0.8 }];

  // stall bars: actions with shader work inside the window; a few low-sample and mixed ones
  const T = STALL_TYPES.length;
  const recs: { actionId: number; samples: number; flags: number; shares: number[] }[] = [];
  for (let i = 0; i < n; i++) {
    const o = i * 32;
    const s = dv.getFloat64(o, true);
    const e = dv.getFloat64(o + 8, true);
    if (s < windows[0].startNs || e > windows[0].endNs) continue;
    const pi = profOf[i];
    if (kinds[pi] === "copy") continue;
    const h = hash01(i * 3 + 17);
    let samples = Math.round(((e - s) / 1000) * 50 * (0.6 + 0.6 * h));
    if (i % 97 === 0) samples = 40 + Math.round(150 * h);
    const flags = i % 61 === 0 ? 1 : 0;
    const raw = new Array<number>(T).fill(0);
    for (let k = 0; k < PM_STALLS.length; k++) raw[PM_STALLS[k][1]] += profiles[pi * N_SERIES + 9 + k] * (0.7 + 0.6 * hash01(i * 31 + k));
    if (flags) for (let k = 0; k < T; k++) raw[k] += 0.4 * hash01(i + k * 7);
    const tot = raw.reduce((a, b) => a + b, 0) || 1;
    recs.push({ actionId: i, samples, flags, shares: raw.map((v) => Math.round((v * 1000) / tot)) });
  }
  const bars: ActionStallBars = {
    records: packStallBars(recs, T),
    typeCount: T,
    typeNames: STALL_TYPES.map((x) => x[0]),
    typeColors: STALL_TYPES.map((x) => x[1]),
  };
  return { defs, windows, queues, profiles, kinds, bars };
}

/**
 * Envelopes of every category for [t0, t1) in `buckets` buckets, like get_category_lanes (samples): each
 * bucket evaluates `perBucket` points; value = active graphics pass profile + 0.6 × active async-compute
 * profile (clamped to maxValue), with noise. NaN outside the analysed window and where undefined (idle).
 */
export function synthCategoryEnvelopes(sc: SynthCategories, t0: number, t1: number, buckets: number, perBucket = 2): Record<string, CategoryEnvelope> {
  const B = Math.max(1, Math.floor(buckets));
  const all = new Float32Array(B * N_SERIES * 3);
  const vals = new Float64Array(N_SERIES);
  const cnt = new Uint8Array(N_SERIES);
  const w = (t1 - t0) / B;
  const win = sc.windows[0];
  const maxes = sc.defs.flatMap((c) => c.series.map((s) => s.maxValue));
  const pos = sc.queues.map(() => -1);
  for (let b = 0; b < B; b++) {
    const o = b * N_SERIES * 3;
    for (let s = 0; s < N_SERIES; s++) {
      all[o + s * 3] = Infinity;
      all[o + s * 3 + 1] = 0;
      all[o + s * 3 + 2] = -Infinity;
    }
    cnt.fill(0);
    for (let k = 0; k < perBucket; k++) {
      const t = t0 + (b + (k + 0.5) / perBucket) * w;
      if (t < win.startNs || t >= win.endNs) continue;
      vals.set(IDLE);
      let active = 0;
      sc.queues.forEach((q, qi) => {
        // t only increases: advance the cursor, binary search on big jumps
        let i = pos[qi];
        const nq = q.start.length;
        if (i < 0 || (i + 8 < nq && q.start[i + 8] <= t)) {
          let lo = 0;
          let hi = nq;
          while (lo < hi) {
            const m = (lo + hi) >>> 1;
            if (q.start[m] <= t) lo = m + 1;
            else hi = m;
          }
          i = lo - 1;
        } else while (i + 1 < nq && q.start[i + 1] <= t) i++;
        pos[qi] = i;
        if (i < 0 || t >= q.end[i]) return;
        const base = q.prof[i] * N_SERIES;
        for (let s = 0; s < N_SERIES; s++) {
          const v = sc.profiles[base + s];
          if (active === 0 || vals[s] !== vals[s]) vals[s] = v;
          else vals[s] += 0.6 * v;
        }
        active++;
      });
      const ks = Math.floor(t / 6086);
      for (let s = 0; s < N_SERIES; s++) {
        let v = vals[s];
        if (v !== v) continue;
        v = Math.min(maxes[s] ?? Infinity, v * (0.85 + 0.3 * hash01(ks * 64 + s)));
        const p = o + s * 3;
        if (v < all[p]) all[p] = v;
        all[p + 1] += v;
        if (v > all[p + 2]) all[p + 2] = v;
        cnt[s]++;
      }
    }
    for (let s = 0; s < N_SERIES; s++) {
      const p = o + s * 3;
      if (!cnt[s]) all[p] = all[p + 1] = all[p + 2] = NaN;
      else all[p + 1] /= cnt[s];
    }
  }
  // one packed buffer per category
  const out: Record<string, CategoryEnvelope> = {};
  let first = 0;
  for (const c of sc.defs) {
    if (c.kind === "actionBars") continue;
    const S = c.series.length;
    const data = new Float32Array(B * S * 3);
    for (let b = 0; b < B; b++) data.set(all.subarray((b * N_SERIES + first) * 3, (b * N_SERIES + first + S) * 3), b * S * 3);
    out[c.id] = { t0, t1, buckets: B, data, source: "samples" };
    first += S;
  }
  return out;
}
