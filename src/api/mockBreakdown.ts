// Synthetic SM breakdown for the mock backend (feature 3): categories (mirror of model::CATEGORIES), stall types,
// per-action breakdown metric values, category envelopes (per action / samples), stall-sample bars, pass and
// action breakdowns, per-shader occupancy ("Shaders in flight") and shader breakdowns, all derived deterministically
// from the mock trace's actions and pass kinds. Profiles follow
// src/timeline/dev/synth.ts (ALU / memory / raster / vertex / copy work). Stall cycles, pipe busy cycles and range
// cycles follow model::StallScale / pipe_rows / integrate_range (an RTX 5090: 170 SMs, a per-action clock ≈ 2 GHz).

import type {
  ActionStalls,
  AnalysisState,
  BreakdownMetricStats,
  CategoryDef,
  EnvelopeSource,
  Frame,
  LaneDef,
  OccupancyShader,
  PassBreakdown,
  PipeCycles,
  RangeCycles,
  ShaderBreakdown,
  ShaderInFlight,
  ShaderStalls,
  StallScale,
  StallType,
  Stats,
  ShaderLine,
  ShaderLines,
  ShaderLineSort,
  SassCounters,
  ShaderHotspots,
  StallReason,
} from "./types.ts";
import { CLOCK_GROUP, ISSUING_METRIC, NO_STALL, SM_THROUGHPUT_METRIC } from "./types.ts";
import { computeStats } from "../state/math.ts";
import { packCategoryEnvelope, packShaderEnvelope, packStallBarsBuffer } from "../state/categories.ts";

// ---------------------------------------------------------------------------------------------------------
// Static definitions (mirror of crates/model/src/breakdown.rs)

const PCT = 100;
const WARPS = 48;
const lane = (metric: string, label: string, unit: string, maxValue: number | null, color: string, stallType: string | null = null, stack: string | null = null): LaneDef => ({
  metric,
  label,
  unit,
  maxValue,
  color,
  stallType,
  stack,
});

export const MOCK_CATEGORIES: CategoryDef[] = [
  {
    id: "pipes",
    label: "SM pipes",
    group: "pipes",
    lanesFromStallTypes: false,
    lanes: [
      lane("SM Issue Stage Throughput", "Issue", "%", PCT, "#9e9e9e"),
      lane("SM ALU Pipe Throughput", "ALU", "%", PCT, "#4e79a7"),
      lane("SM FMA Pipe Throughput", "FMA", "%", PCT, "#f28e2b"),
      lane("SM FMAHeavy Pipe Throughput", "FMAHeavy", "%", PCT, "#e15759"),
      lane("SM XU Pipe Throughput", "XU", "%", PCT, "#76b7b2"),
      lane("SM Uniform Pipe Active", "Uniform", "%", PCT, "#59a14f"),
      lane("SM ALU 64-bit Pipe Throughput", "ALU64", "%", PCT, "#edc948"),
      lane("SM Tensor Pipe Active", "Tensor", "%", PCT, "#b07aa1"),
    ],
  },
  {
    id: "stalls",
    label: "Stall cycles",
    group: "stalls",
    lanesFromStallTypes: false,
    lanes: (
      [
        ["Stalled on Long Scoreboard", "Long Scoreboard", "#ff7f1c", "LGSB"],
        ["Stalled on Short Scoreboard", "Short Scoreboard", "#c76730", "SHRTSB"],
        ["Stalled on Wait", "Wait", "#408ac6", "WAIT"],
        ["Stalled on Math Pipe Throttle", "Math Throttle", "#a153ac", "MATHTH"],
        ["Stalled on MIO Throttle", "MIO Throttle", "#cf6f38", "MIOT"],
        ["Stalled on LG Throttle", "LG Throttle", "#ff923e", "LGTHR"],
        ["Stalled on Tex Throttle", "Tex Throttle", "#ff892d", "TEXTHR"],
        ["Stalled on Branch Resolving", "Branch Resolving", "#3983bf", "BRANCH"],
        ["Stalled on Barrier", "Barrier", "#3273a8", "THDBAR"],
        ["Stalled on Membar", "Membar", "#ff750b", "MEMBAR"],
        ["Stalled on No Instructions", "No Instructions", "#4c91c9", "NOINST"],
        ["Stalled on Dispatch Stall", "Dispatch", "#5798cd", "DISPCH"],
        ["Stalled on Drain", "Drain", "#f96d00", "DRAIN"],
        ["Stalled on Sleeping", "Sleeping", "#367bb3", "SLEEP"],
        ["Stalled on Selected", "Issuing (Selected)", "#4cad49", "SELECT"],
        ["Stalled on Not Selected", "Not Selected", "#55b652", "NOTSEL"],
        ["Stalled on Misc", "Misc", "#999999", "MISC"],
        ["Stalled on Long Scoreboard (RTCore)", "Long Scoreboard (RT)", "#ffa060", "LGSB"],
        ["Stalled on MIO Throttle (RTCore)", "MIO Throttle (RT)", "#e09060", "MIOT"],
      ] as const
    ).map(([m, l, c, t]) => lane(m, l, "warps", WARPS, c, t, "stalls")),
  },
  { id: "shaders", label: "Shaders in flight", group: null, lanes: [], lanesFromStallTypes: false, lanesFromShaders: true },
  { id: "stallSamples", label: "Stall sample share", group: null, lanes: [], lanesFromStallTypes: true },
  {
    id: "memory",
    label: "Memory",
    group: "memory",
    lanesFromStallTypes: false,
    lanes: [
      lane("L1TEX Throughput", "L1TEX", "%", PCT, "#4e79a7"),
      lane("VidL2 Throughput", "L2", "%", PCT, "#f28e2b"),
      lane("VRAM Total Bandwidth", "VRAM", "%", PCT, "#e15759"),
      lane("L1TEX LSU Data-Stage Throughput", "L1TEX LSU", "%", PCT, "#76b7b2"),
      lane("L1TEX Texture Data-Stage Throughput", "L1TEX Tex", "%", PCT, "#59a14f"),
      lane("L1TEX Hit-Rate", "L1 hit rate", "%", PCT, "#edc948"),
      lane("VidL2 Sector Hit-Rate", "L2 hit rate", "%", PCT, "#b07aa1"),
      lane("SM Bandwidth to Global Memory", "Global", "%", PCT, "#4e79a7", null, "bandwidth"),
      lane("SM Bandwidth to Local Memory", "Local", "%", PCT, "#e15759", null, "bandwidth"),
      lane("L1TEX Shared Memory Bandwidth", "Shared", "%", PCT, "#59a14f", null, "bandwidth"),
      lane("SM Bandwidth to Texture Memory", "Texture", "%", PCT, "#f28e2b", null, "bandwidth"),
      lane("SM Bandwidth to Surface Memory", "Surface", "%", PCT, "#b07aa1", null, "bandwidth"),
    ],
  },
  {
    id: "divergence",
    label: "Divergence",
    group: "divergence",
    lanesFromStallTypes: false,
    lanes: [
      lane("Active Threads Per Warp", "Active threads", "threads", 32, "#4e79a7"),
      lane("Predicated-On Active Threads Per Warp", "Predicated-on threads", "threads", 32, "#f28e2b"),
      lane("Threads Launched Per Warp", "Launch packing (all stages)", "threads", 32, "#9e9e9e"),
    ],
  },
  {
    id: "occupancy",
    label: "Occupancy",
    group: "occupancy",
    lanesFromStallTypes: false,
    lanes: [
      lane("Vertex/Tess/Geometry Warps", "VTG warps", "warps", WARPS, "#4e79a7", null, "warps"),
      lane("Pixel Warps", "Pixel warps", "warps", WARPS, "#f28e2b", null, "warps"),
      lane("Sync CS SM Warps", "Compute warps", "warps", WARPS, "#59a14f", null, "warps"),
      lane("Unallocated Warps in Active SMs", "Unallocated warps", "warps", WARPS, "#555555", null, "warps"),
      lane("Pixel Register Allocation", "Pixel registers", "%", PCT, "#f28e2b"),
      lane("VTG Register Allocation", "VTG registers", "%", PCT, "#4e79a7"),
      lane("CS Register Allocation (Sync)", "CS registers", "%", PCT, "#59a14f"),
      lane("Shared Mem CLQ0 Allocated", "Shared memory", "bytes", 102_400, "#b07aa1"),
      lane("Active Thread Groups in SM (sync)", "Thread groups", "%", PCT, "#76b7b2"),
    ],
  },
];

/** model::BREAKDOWN_METRICS with the catalog sub-metric name used as unit. */
export const MOCK_BREAKDOWN_METRICS: { name: string; group: string; unit: string }[] = [
  ...[
    "SM Issue Stage Throughput",
    "SM ALU Pipe Throughput",
    "SM FMA Pipe Throughput",
    "SM FMAHeavy Pipe Throughput",
    "SM XU Pipe Throughput",
    "SM Uniform Pipe Active",
    "SM ALU 64-bit Pipe Throughput",
    "SM Tensor Pipe Active",
    "SM Throughput",
  ].map((name) => ({ name, group: "pipes", unit: "Throughput %" })),
  ...MOCK_CATEGORIES[1].lanes.map((l) => ({ name: l.metric, group: "stalls", unit: "Avg Warps" })),
  ...MOCK_CATEGORIES[5].lanes.map((l) => ({ name: l.metric, group: "divergence", unit: "Threads/Warp" })),
  ...[
    "L1TEX Throughput",
    "L1TEX LSU Data-Stage Throughput",
    "L1TEX Texture Data-Stage Throughput",
    "L1TEX Hit-Rate",
    "VidL2 Throughput",
    "VidL2 Sector Hit-Rate",
    "VRAM Total Bandwidth",
    "SM Bandwidth to Global Memory",
    "SM Bandwidth to Local Memory",
    "L1TEX Shared Memory Bandwidth",
    "SM Bandwidth to Texture Memory",
    "SM Bandwidth to Surface Memory",
  ].map((name) => ({ name, group: "memory", unit: /Hit-Rate/.test(name) ? "Ratio %" : "Throughput %" })),
  { name: "SM Inst. Latency per Local/Global Read", group: "memory", unit: "Cycles" },
  { name: "SM Inst. Latency per Texture/Surface Read", group: "memory", unit: "Cycles" },
  ...MOCK_CATEGORIES[6].lanes.map((l) => ({ name: l.metric, group: "occupancy", unit: l.unit === "warps" ? "Avg Warps" : l.unit === "bytes" ? "Bytes/SM" : "Occupancy %" })),
  // appended (model order differs; the mock only needs the names): pipe Active cycles, lane efficiency per pipe,
  // tensor instruction counts, the SM clock
  { name: "SM FMA Pipe Active", group: "pipes", unit: "Active %" },
  { name: "SM FMAHeavy Pipe Active", group: "pipes", unit: "Active %" },
  ...["ALU", "ALU 64-bit", "FMA", "FMA Heavy", "XU"].map((p) => ({ name: `Active Threads Per ${p} Instruction`, group: "pipes", unit: "Threads/Inst" })),
  { name: "SM Tensor Instructions with FP16 Output", group: "pipes", unit: "Total" },
  { name: "SM Tensor Instructions with Integer Output", group: "pipes", unit: "Total" },
  { name: "GPC Frequency", group: CLOCK_GROUP, unit: "MHz" },
];
/** Mock GPU: an RTX 5090 (model::sm_count_for_gpu). */
const MOCK_SMS = 170;
/** model::MATH_PIPES (label, ops, % of peak metric, Active metric, lanes metric, instruction counts). */
const MOCK_MATH_PIPES: { label: string; ops: string; metric: string; active: string | null; lanes: string | null; instructions: [string, string][] }[] = [
  { label: "ALU", ops: "int / logic / compare / conversion", metric: "SM ALU Pipe Throughput", active: null, lanes: "Active Threads Per ALU Instruction", instructions: [] },
  { label: "FMA", ops: "fp32 add / mul / fma", metric: "SM FMA Pipe Throughput", active: "SM FMA Pipe Active", lanes: "Active Threads Per FMA Instruction", instructions: [] },
  { label: "FMAHeavy", ops: "fp32 fma, int mul (heavy half of FMA)", metric: "SM FMAHeavy Pipe Throughput", active: "SM FMAHeavy Pipe Active", lanes: "Active Threads Per FMA Heavy Instruction", instructions: [] },
  { label: "XU", ops: "transcendentals / conversions", metric: "SM XU Pipe Throughput", active: null, lanes: "Active Threads Per XU Instruction", instructions: [] },
  { label: "ALU 64-bit", ops: "fp64", metric: "SM ALU 64-bit Pipe Throughput", active: null, lanes: "Active Threads Per ALU 64-bit Instruction", instructions: [] },
  { label: "Uniform", ops: "uniform datapath (warp-wide scalar ops)", metric: "SM Uniform Pipe Active", active: null, lanes: null, instructions: [] },
  {
    label: "Tensor",
    ops: "matrix multiply-accumulate",
    metric: "SM Tensor Pipe Active",
    active: null,
    lanes: null,
    instructions: [
      ["FP16-output instructions", "SM Tensor Instructions with FP16 Output"],
      ["integer-output instructions", "SM Tensor Instructions with Integer Output"],
    ],
  },
];
const ISSUE_METRIC = "SM Issue Stage Throughput";
/** model::StallScale::new. */
export function mockStallScale(smCount: number | null, clockMhz: number | null): StallScale {
  const c = clockMhz !== null && Number.isFinite(clockMhz) && clockMhz > 0 ? clockMhz : null;
  if (c === null) return { smCount, clockMhz: null, cycleUnit: "warps", rateUnit: "warps", rateFactor: 1 };
  if (smCount) return { smCount, clockMhz: c, cycleUnit: "cycles", rateUnit: "cycles/µs", rateFactor: c * smCount };
  return { smCount: null, clockMhz: c, cycleUnit: "cycles per SM", rateUnit: "cycles/µs per SM", rateFactor: c };
}
const median = (xs: number[]): number | null => {
  if (!xs.length) return null;
  const v = [...xs].sort((a, b) => a - b);
  const m = (v.length - 1) / 2;
  return (v[Math.floor(m)] + v[Math.ceil(m)]) / 2;
};
const NM = MOCK_BREAKDOWN_METRICS.length;
const METRIC_INDEX = new Map(MOCK_BREAKDOWN_METRICS.map((m, i) => [m.name, i]));
/** Mock catalog metric index of breakdown metric i (after the default catalog's indices). */
export const breakdownMetricIndex = (i: number): number => 100 + i;

const rgba = (hex: string): [number, number, number, number] => [parseInt(hex.slice(1, 3), 16) / 255, parseInt(hex.slice(3, 5), 16) / 255, parseInt(hex.slice(5, 7), 16) / 255, 1];
export const MOCK_STALL_TYPES: StallType[] = (
  [
    ["Selected", "SELECT", "#4cad49"],
    ["Not Selected", "NOTSEL", "#55b652"],
    ["Barrier", "THDBAR", "#3273a8"],
    ["Sleeping", "SLEEP", "#367bb3"],
    ["Branch Resolving", "BRANCH", "#3983bf"],
    ["Wait", "WAIT", "#408ac6"],
    ["Long Scoreboard", "LGSB", "#ff7f1c"],
    ["Short Scoreboard", "SHRTSB", "#c76730"],
    ["MIO Throttle", "MIOT", "#cf6f38"],
    ["LG Throttle", "LGTHR", "#ff923e"],
    ["Tex Throttle", "TEXTHR", "#ff892d"],
    ["Math Throttle", "MATHTH", "#a153ac"],
    ["No Instruction", "NOINST", "#4c91c9"],
    ["Dispatch", "DISPCH", "#5798cd"],
    ["Drain", "DRAIN", "#f96d00"],
    ["Membar", "MEMBAR", "#ff750b"],
    ["Misc", "MISC", "#999999"],
  ] as const
).map(([name, shortName, c], index) => ({ index, name, shortName, color: rgba(c) }));
const T = MOCK_STALL_TYPES.length;
/** Stall type of each PM stall metric (the 19 "stalls" metrics, in order). */
const PM_STALL_TYPE = MOCK_CATEGORIES[1].lanes.map((l) => MOCK_STALL_TYPES.findIndex((t) => t.shortName === l.stallType));
const STALL0 = METRIC_INDEX.get("Stalled on Long Scoreboard")!;
const NSTALL = PM_STALL_TYPE.length;
const CLOCK_I = METRIC_INDEX.get("GPC Frequency")!;
const COUNT_I = new Set(MOCK_BREAKDOWN_METRICS.flatMap((m, i) => (m.unit === "Total" ? [i] : [])));
const PIPE_PCT_I = new Set([ISSUE_METRIC, ...MOCK_MATH_PIPES.flatMap((p) => (p.active ? [p.metric, p.active] : [p.metric]))].map((n) => METRIC_INDEX.get(n)!));

// ---------------------------------------------------------------------------------------------------------
// Work profiles (MOCK_BREAKDOWN_METRICS order: pipes 9, stalls 19, divergence 3, memory 14, occupancy 9, then pipe Active 2,
// pipe lanes 5 (ALU, ALU 64-bit, FMA, FMA Heavy, XU), tensor instructions 2 (per action), clock 1)

export type WorkKind = "alu" | "memory" | "raster" | "vertex" | "copy";
const PROFILES: Record<WorkKind, number[]> = {
  alu: [
    ...[70, 45, 82, 58, 28, 15, 2, 0, 84],
    ...[0.8, 1.1, 2, 6.5, 0.6, 0.2, 0.1, 0.4, 0.3, 0.05, 0.3, 0.2, 0.05, 0.1, 3, 2, 0.2, 0, 0],
    ...[28, 26, 32],
    ...[25, 20, 5, 85, 15, 90, 8, 6.7, 0.3, 16.7, 1.1, 0.1, 300, 400],
    ...[0, 0, 36, 12, 0, 0, 60, 40_960, 37],
    ...[86, 62, 30, 24, 31, 30, 29, 0, 0, 2000],
  ],
  memory: [
    ...[22, 10, 14, 5, 3, 6, 0, 0, 30],
    ...[9, 0.6, 1, 0.2, 0.8, 1.5, 0.3, 0.1, 0.1, 0.3, 0.4, 0.2, 0.2, 0.1, 0.8, 0.4, 0.2, 0, 0],
    ...[31, 30, 32],
    ...[70, 62, 10, 40, 76, 55, 86, 50, 2.2, 3.3, 5.6, 1.7, 900, 700],
    ...[0, 0, 28, 20, 0, 0, 45, 20_480, 31],
    ...[15, 6, 31, 0, 31, 30, 30, 0, 0, 2000],
  ],
  raster: [
    ...[48, 32, 52, 30, 16, 10, 1, 0, 58],
    ...[3, 1.5, 1.5, 0.8, 1, 0.4, 3.2, 0.6, 0.6, 0.1, 0.4, 0.3, 0.2, 0.1, 1.5, 1, 0.2, 0, 0],
    ...[22, 19, 30],
    ...[56, 20, 52, 70, 40, 75, 36, 11, 0.6, 5.6, 39, 2.8, 500, 600],
    ...[10, 26, 0, 12, 55, 30, 0, 0, 0],
    ...[55, 33, 27, 30, 29, 28, 27, 0, 0, 2000],
  ],
  vertex: [
    ...[40, 38, 45, 20, 22, 12, 0, 0, 46],
    ...[1.6, 1, 2.2, 1.2, 1.4, 0.3, 0.2, 0.2, 0.3, 0.1, 0.6, 0.4, 0.3, 0.1, 1.6, 1, 0.2, 0, 0],
    ...[30, 29, 32],
    ...[34, 30, 6, 80, 30, 82, 22, 14, 0, 2.2, 1.1, 0, 400, 300],
    ...[30, 6, 0, 12, 18, 62, 0, 0, 0],
    ...[47, 21, 30, 0, 31, 31, 30, 0, 0, 2000],
  ],
  copy: [
    ...[6, 3, 2, 0, 0, 2, 0, 0, 12],
    ...[4, 0.2, 0.4, 0, 0.2, 3, 0.1, 0, 0, 0.1, 0.5, 0.1, 1, 0, 0.2, 0.1, 0.1, 0, 0],
    ...[32, 32, 32],
    ...[30, 26, 5, 20, 62, 30, 92, 64, 0, 0, 0, 12, 820, 0],
    ...[0, 0, 8, 40, 0, 0, 10, 0, 6],
    ...[2, 0, 32, 0, 32, 0, 0, 0, 0, 2000],
  ],
};
/** Between actions: no warps (stalls 0, divergence and hit rates undefined), everything unallocated. */
const IDLE: number[] = [
  ...[1, 0.5, 0.5, 0, 0, 0.3, 0, 0, 1],
  ...Array<number>(19).fill(0),
  ...[NaN, NaN, NaN],
  ...[1, 0.5, 0, NaN, 1, NaN, 2, 0.3, 0, 0, 0, 0, NaN, NaN],
  ...[0, 0, 0, 48, 0, 0, 0, 0, 0],
  ...[0, 0, NaN, NaN, NaN, NaN, NaN, 0, 0, 2000],
];
const MAXES: number[] = MOCK_BREAKDOWN_METRICS.map((m) => {
  for (const c of MOCK_CATEGORIES) {
    const l = c.lanes.find((x) => x.metric === m.name);
    if (l && l.maxValue) return l.maxValue;
  }
  if (m.unit === "Cycles") return 5000;
  if (m.unit === "Threads/Inst") return 32;
  if (m.unit === "Total") return 1e12;
  if (m.unit === "MHz") return 3000;
  return 100;
});

function hash01(x: number): number {
  let h = Math.imul((x ^ 0x9e3779b9) >>> 0, 0x85ebca6b) >>> 0;
  h ^= h >>> 13;
  h = Math.imul(h, 0xc2b2ae35) >>> 0;
  h ^= h >>> 16;
  return (h >>> 0) / 4294967296;
}

// ---------------------------------------------------------------------------------------------------------
// Per-trace model

export interface BreakdownTraceInput {
  seed: number;
  start: Float64Array;
  end: Float64Array;
  pass: Uint32Array;
  frame: Uint32Array;
  frames: Frame[];
  byPass: Map<number, Uint32Array>;
  durationNs: number;
  coverageEndNs: number | null;
  sampleIntervalNs: number;
  /** Per pass key: work class from the call ("compute" | "draw" | "copy"), marker and pipeline debug name. */
  passes: { kind: "compute" | "draw" | "copy"; marker: string | null; pipeName: string | null; pipeKey: string | null }[];
}

interface ShaderDef {
  index: number;
  name: string;
  stage: string;
  file: string;
}

/** Mutable analysis progress of one mock trace. */
export class MockBreakdown {
  readonly input: BreakdownTraceInput;
  /** The trace is a shader-profiling capture: lines and shaders carry SASS counters. */
  sass = false;
  analysis: AnalysisState = { state: "none", frames: 0, windowStartNs: null, windowEndNs: null };
  /** Which parts of the window are filled (the job fills them phase by phase). */
  valuesDone = false;
  stallsDone = false;
  seriesDone = false;
  private readonly kinds: WorkKind[];
  private readonly profiles: Float32Array;
  private readonly shaders: ShaderDef[] = [];
  private readonly passShaders: number[][] = [];
  private readonly maxDur: number;

  constructor(input: BreakdownTraceInput) {
    this.input = input;
    const s = input.seed;
    this.kinds = input.passes.map((p, k) => {
      if (p.kind === "copy") return "copy";
      if (p.kind === "compute") return hash01(s * 13 + k) < 0.5 ? "alu" : "memory";
      if (p.marker === "Shadows") return "vertex";
      return hash01(s * 7 + k * 7 + 1) < 0.25 ? "memory" : "raster";
    });
    this.profiles = new Float32Array(input.passes.length * NM);
    input.passes.forEach((_, k) => {
      const prof = PROFILES[this.kinds[k]];
      for (let m = 0; m < NM; m++) this.profiles[k * NM + m] = Math.min(MAXES[m], prof[m] * (0.75 + 0.5 * hash01(s * 131 + k * 131 + m)));
      if (this.kinds[k] === "alu" && hash01(k + 5) < 0.4) {
        this.profiles[k * NM + 7] = 55 + 30 * hash01(k + 9);
        this.profiles[k * NM + METRIC_INDEX.get("SM Tensor Instructions with FP16 Output")!] = 4e5 * (1 + hash01(k + 11));
      }
    });
    // shaders: one set per pipeline (passes without a pipeline share a "mixed" set)
    const byPipe = new Map<string, number[]>();
    input.passes.forEach((p, k) => {
      if (p.kind === "copy") {
        this.passShaders.push([]);
        return;
      }
      const key = `${p.pipeKey ?? `pass${k}`}|${p.kind}`;
      let ids = byPipe.get(key);
      if (!ids) {
        const base = (p.pipeName ?? p.marker ?? "shader").toLowerCase().replace(/[^a-z0-9]+/g, "_");
        const stages = p.kind === "compute" ? ["compute"] : ["fragment", "vertex"];
        ids = stages.map((stage) => {
          const index = this.shaders.length;
          this.shaders.push({ index, name: "main", stage, file: `${base}.${stage === "compute" ? "comp" : stage === "vertex" ? "vert" : "frag"}.glsl` });
          return index;
        });
        byPipe.set(key, ids);
      }
      this.passShaders.push(ids);
    });
    let md = 0;
    for (let i = 0; i < input.start.length; i++) md = Math.max(md, input.end[i] - input.start[i]);
    this.maxDur = md;
  }

  /** Frames with metric coverage. */
  coveredFrames(): number {
    const c = this.input.coverageEndNs;
    return c === null ? this.input.frames.length : this.input.frames.filter((f) => f.startNs < c).length;
  }

  /** Default window: as many frames as fit the 30 s budget (≈ 1 s per frame here), at least 1. */
  defaultFrames(): number {
    return Math.max(1, Math.min(this.coveredFrames(), 24));
  }

  /** Choose the window for `frames` (never shrinks an earlier, larger window). */
  setWindow(frames: number | undefined): AnalysisState {
    const f = Math.max(1, Math.min(this.coveredFrames(), frames ?? this.defaultFrames()), frames === undefined ? this.analysis.frames : 0);
    const fr = this.input.frames;
    const cov = this.input.coverageEndNs ?? this.input.durationNs;
    const ws = fr.length ? fr[0].startNs : 0;
    const we = fr.length ? Math.min(cov, fr[Math.min(fr.length, f) - 1].endNs) : cov;
    if (f !== this.analysis.frames) {
      this.valuesDone = false;
      this.stallsDone = false;
      this.seriesDone = false;
    }
    this.analysis = { state: "partial", frames: f, windowStartNs: ws, windowEndNs: we };
    this.syncWindows();
    return this.analysis;
  }

  /** Explicit windows (analyze_trace with t0Ns/t1Ns), in request order; `done` once their run finished. */
  extraWindows: { startNs: number; endNs: number; done: boolean }[] = [];

  /** Add an explicit window [t0, t1) clipped to the metric coverage (null when empty). */
  addWindow(t0: number, t1: number): { startNs: number; endNs: number; done: boolean } | null {
    const cov = this.input.coverageEndNs ?? this.input.durationNs;
    const a = Math.max(0, t0);
    const b = Math.min(cov, t1);
    if (!(b > a)) return null;
    const w = { startNs: a, endNs: b, done: false };
    this.extraWindows.push(w);
    this.syncWindows();
    return w;
  }

  /** AnalysisState.windows / partial from the default window and the explicit ones (merged, sorted). */
  syncWindows(): void {
    const merge = (ws: { startNs: number; endNs: number }[]) => {
      const s = ws.filter((x) => x.endNs > x.startNs).sort((x, y) => x.startNs - y.startNs);
      const out: { startNs: number; endNs: number }[] = [];
      for (const w of s) {
        const last = out[out.length - 1];
        if (last && w.startNs <= last.endNs) last.endNs = Math.max(last.endNs, w.endNs);
        else out.push({ ...w });
      }
      return out;
    };
    const a = this.analysis;
    const def = a.windowStartNs !== null && a.windowEndNs !== null ? [{ startNs: a.windowStartNs, endNs: a.windowEndNs }] : [];
    const partial = [...(a.state === "partial" ? def : []), ...this.extraWindows.filter((w) => !w.done)];
    const state = a.state === "none" && this.extraWindows.length ? (this.extraWindows.every((w) => w.done) ? "done" : "partial") : a.state;
    this.analysis = { ...a, state, windows: merge([...def, ...this.extraWindows]), partial: merge(partial), occupancyEndNs: a.windowEndNs };
  }

  inWindow(a: number): boolean {
    const s = this.input.start[a];
    const cov = this.input.coverageEndNs ?? Infinity;
    if (this.input.end[a] > cov) return false;
    const w = this.analysis;
    if (w.windowStartNs !== null && w.windowEndNs !== null && s >= w.windowStartNs && s < w.windowEndNs) return true;
    return this.extraWindows.some((x) => s >= x.startNs && s < x.endNs);
  }

  private hasShaderWork(a: number): boolean {
    return this.passShaders[this.input.pass[a]].length > 0;
  }

  /** Breakdown metric m of action a (NaN when not analysed). */
  value(a: number, m: number): number {
    if (!this.valuesDone || !this.inWindow(a)) return NaN;
    if (m === CLOCK_I) return 1950 + 100 * hash01(a * 17 + this.input.seed);
    const k = this.input.pass[a];
    const v = this.profiles[k * NM + m] * (0.85 + 0.3 * hash01(a * 61 + m * 7919 + this.input.seed));
    return Math.min(MAXES[m], v);
  }

  // ---- stalls

  private stallShares(a: number, vertex: boolean): Float64Array {
    const k = this.input.pass[a];
    const raw = new Float64Array(T);
    for (let j = 0; j < PM_STALL_TYPE.length; j++) {
      let v = this.profiles[k * NM + STALL0 + j] * (0.7 + 0.6 * hash01(a * 31 + j));
      if (vertex) v = j === 0 ? v * 0.3 : v * 1.4; // vertex shaders wait less on memory
      raw[PM_STALL_TYPE[j]] += v;
    }
    if (this.isMixed(a)) for (let t = 0; t < T; t++) raw[t] += 0.4 * hash01(a + t * 7);
    return raw;
  }

  isMixed(a: number): boolean {
    const p = this.input.passes[this.input.pass[a]];
    return p.pipeKey === null || a % 61 === 0;
  }

  /** Samples per shader of an analysed action ([] when not stall-analysed). */
  actionShaderSamples(a: number): { shader: number; samples: number; vertex: boolean }[] {
    if (!this.stallsDone || !this.inWindow(a) || !this.hasShaderWork(a)) return [];
    const durUs = (this.input.end[a] - this.input.start[a]) / 1000;
    const h = hash01(a * 3 + 17);
    let total = Math.round(durUs * 50 * (0.6 + 0.6 * h));
    if (a % 97 === 0) total = 40 + Math.round(150 * h);
    const ids = this.passShaders[this.input.pass[a]];
    if (ids.length === 1) return [{ shader: ids[0], samples: total, vertex: false }];
    const fs = Math.round(total * 0.85);
    return [
      { shader: ids[0], samples: fs, vertex: false },
      { shader: ids[1], samples: total - fs, vertex: true },
    ];
  }

  /** Per type sample counts of one shader of one action. */
  private reasonCounts(a: number, samples: number, vertex: boolean, into: Float64Array): void {
    const raw = this.stallShares(a, vertex);
    let tot = 0;
    for (let t = 0; t < T; t++) tot += raw[t];
    for (let t = 0; t < T; t++) into[t] += tot > 0 ? (samples * raw[t]) / tot : 0;
  }

  stallBars(): ArrayBuffer {
    const recs: { actionId: number; samples: number; mixed: boolean; permille: number[] }[] = [];
    const n = this.input.start.length;
    const counts = new Float64Array(T);
    for (let a = 0; a < n; a++) {
      const sh = this.actionShaderSamples(a);
      if (!sh.length) continue;
      counts.fill(0);
      let total = 0;
      for (const s of sh) {
        this.reasonCounts(a, s.samples, s.vertex, counts);
        total += s.samples;
      }
      const sum = counts.reduce((x, y) => x + y, 0) || 1;
      recs.push({ actionId: a, samples: total, mixed: this.isMixed(a), permille: Array.from(counts, (c) => Math.round((c * 1000) / sum)) });
    }
    return packStallBarsBuffer(T, recs);
  }

  stallColors(): ArrayBuffer {
    const n = this.input.start.length;
    const out = new Uint8Array(n).fill(NO_STALL);
    const counts = new Float64Array(T);
    for (let a = 0; a < n; a++) {
      const sh = this.actionShaderSamples(a);
      if (!sh.length) continue;
      counts.fill(0);
      for (const s of sh) this.reasonCounts(a, s.samples, s.vertex, counts);
      let best = 0;
      for (let t = 1; t < T; t++) if (counts[t] > counts[best]) best = t;
      out[a] = counts[best] > 0 ? best : NO_STALL;
    }
    return out.buffer;
  }

  /** `pm`: PM stall cycles per stall type over the same actions (model::pm_cycles_by_type); null = no clock. Each
   *  reason's estCycles = pm[type] × its samples / the type's samples over all shaders (model::apply_est_cycles). */
  private shaderStalls(perShader: Map<number, Float64Array>, samples: Map<number, number>, pm: Float64Array | null): ShaderStalls[] {
    const typeSamples = new Float64Array(T);
    for (const counts of perShader.values()) for (let t = 0; t < T; t++) typeSamples[t] += Math.round(counts[t]);
    const out: ShaderStalls[] = [];
    for (const [sid, counts] of perShader) {
      const sd = this.shaders[sid];
      const n = samples.get(sid) ?? 0;
      const reasons = Array.from(counts, (c, typeIndex) => {
        const r = Math.round(c);
        const estCycles = pm && typeSamples[typeIndex] > 0 ? (pm[typeIndex] * r) / typeSamples[typeIndex] : null;
        return { typeIndex, samples: r, pct: n > 0 ? (c * 100) / n : 0, estCycles };
      })
        .filter((r) => r.samples > 0)
        .sort((x, y) => y.samples - x.samples || x.typeIndex - y.typeIndex);
      out.push({ shaderIndex: sid, shaderName: sd.name, stage: sd.stage, file: sd.file, samples: n, reasons });
    }
    return out.sort((x, y) => y.samples - x.samples);
  }

  // ---- cycles (model::StallScale)

  private scaleCache: { key: string; scale: StallScale } | null = null;

  /** Trace scale: 170 SMs, median clock over the analysed window (warps until the values are analysed). */
  stallScale(): StallScale {
    const key = `${this.valuesDone}|${this.analysis.frames}`;
    if (this.scaleCache?.key === key) return { ...this.scaleCache.scale };
    let clock: number | null = null;
    if (this.valuesDone) {
      const cs: number[] = [];
      for (let a = 0; a < this.input.start.length; a++) if (this.inWindow(a)) cs.push(this.value(a, CLOCK_I));
      clock = median(cs);
    }
    this.scaleCache = { key, scale: mockStallScale(MOCK_SMS, clock) };
    return { ...this.scaleCache.scale };
  }

  /** SM-cycles elapsed during action a: duration µs × its clock × SMs. */
  private smCycles(a: number): number {
    return ((this.input.end[a] - this.input.start[a]) / 1000) * this.value(a, CLOCK_I) * MOCK_SMS;
  }

  /** PM stall cycles per stall type over some actions (null without values). */
  private pmTypeCycles(actions: Iterable<number>): Float64Array | null {
    if (!this.valuesDone) return null;
    const out = new Float64Array(T);
    for (const a of actions) {
      const c = this.smCycles(a);
      if (!Number.isFinite(c)) continue;
      for (let j = 0; j < NSTALL; j++) {
        const v = this.value(a, STALL0 + j);
        if (Number.isFinite(v) && PM_STALL_TYPE[j] >= 0) out[PM_STALL_TYPE[j]] += v * c;
      }
    }
    return out;
  }

  private accumulate(a: number, perShader: Map<number, Float64Array>, samples: Map<number, number>): number {
    let total = 0;
    for (const s of this.actionShaderSamples(a)) {
      let c = perShader.get(s.shader);
      if (!c) perShader.set(s.shader, (c = new Float64Array(T)));
      this.reasonCounts(a, s.samples, s.vertex, c);
      samples.set(s.shader, (samples.get(s.shader) ?? 0) + s.samples);
      total += s.samples;
    }
    return total;
  }

  actionStalls(a: number): ActionStalls {
    const perShader = new Map<number, Float64Array>();
    const samples = new Map<number, number>();
    const total = a >= 0 && a < this.input.start.length ? this.accumulate(a, perShader, samples) : 0;
    const analysed = perShader.size > 0;
    const own = analysed ? this.value(a, CLOCK_I) : NaN;
    const stallScale = Number.isFinite(own) ? mockStallScale(MOCK_SMS, own) : this.stallScale();
    const pm = analysed && stallScale.clockMhz !== null ? this.pmTypeCycles([a]) : null;
    return { actionId: a, analysed, mixed: analysed && this.isMixed(a), samples: total, stalls: this.shaderStalls(perShader, samples, pm), stallScale };
  }

  passBreakdown(passKey: number, frameStart?: number, frameEnd?: number, win: [number, number] | null = null, slice: [number, number] | null = null): PassBreakdown {
    const ids = this.input.byPass.get(passKey) ?? new Uint32Array(0);
    const sel: number[] = [];
    for (const a of ids) {
      const f = this.input.frame[a];
      const inWin = !win || (this.input.end[a] > win[0] && this.input.start[a] < win[1]);
      if ((frameStart === undefined || f >= frameStart) && (frameEnd === undefined || f <= frameEnd) && inWin && this.inWindow(a)) sel.push(a);
    }
    // the pass's own median clock (model::pass_clock), else the trace median; cycles use each action's clock
    const own = median(sel.map((a) => this.value(a, CLOCK_I)).filter(Number.isFinite));
    const stallScale = mockStallScale(MOCK_SMS, own ?? this.stallScale().clockMhz);
    const cycles = stallScale.clockMhz !== null;
    // a slice of every instance (model::pass_slice): it counts over the slice's span (the mock scales cycles and
    // counts by the slice's share; the real backend reads Nsight's values over each span)
    const sl = slice && Number.isFinite(slice[0]) && Number.isFinite(slice[1]) ? ([Math.max(0, slice[0]), Math.min(1, slice[1])] as const) : null;
    const sliced = sl !== null && sl[1] > sl[0] && (sl[0] > 0 || sl[1] < 1);
    const clippedSpans: [number, number][] = [];
    if (sliced)
      for (const a of sel) {
        const s0 = this.input.start[a];
        const d = this.input.end[a] - s0;
        if (d > 0) clippedSpans.push([s0 + sl![0] * d, s0 + sl![1] * d]);
      }
    const frac = (_a: number) => (sliced ? sl![1] - sl![0] : 1);
    const smCyc = (a: number) => this.smCycles(a) * frac(a);
    const byFrame = new Map<number, number[]>();
    for (const a of sel) {
      const f = this.input.frame[a];
      let l = byFrame.get(f);
      if (!l) byFrame.set(f, (l = []));
      l.push(a);
    }
    /** Per frame Σ f(action) (model::aggregate_pass_frames). */
    const perFrame = (f: (a: number) => number): number[] => [...byFrame.values()].map((as) => as.reduce((acc, a) => acc + f(a), 0));
    const fin = (v: number) => (Number.isFinite(v) ? v : 0);
    const metrics: BreakdownMetricStats[] = [];
    MOCK_BREAKDOWN_METRICS.forEach((m, i) => {
      if (m.group === CLOCK_GROUP) return;
      let stats: Stats | null;
      let unit = m.unit;
      if (m.group === "stalls" && cycles) {
        stats = computeStats(perFrame((a) => fin(this.value(a, i)) * smCyc(a)));
        unit = stallScale.cycleUnit;
      } else if (COUNT_I.has(i)) {
        stats = computeStats(perFrame((a) => fin(this.value(a, i)) * frac(a)));
      } else {
        stats = computeStats(sel.map((a) => {
          const v = this.value(a, i);
          return Number.isFinite(v) ? v : null;
        }));
      }
      metrics.push({ key: { metricIndex: breakdownMetricIndex(i), subIndex: 0 }, group: m.group, name: m.name, unit, stats });
    });
    const elapsedCycles = cycles ? computeStats(perFrame((a) => smCyc(a))) : null;
    const [issueCycles, pipeCycles] = cycles
      ? mockPipeRows(
          elapsedCycles?.median ?? null,
          (name) => {
            const i = METRIC_INDEX.get(name)!;
            const st = computeStats(perFrame((a) => (fin(this.value(a, i)) / 100) * smCyc(a)));
            return st ? [st.median, st] : null;
          },
          (name) => {
            const i = METRIC_INDEX.get(name)!;
            if (COUNT_I.has(i)) return median(perFrame((a) => fin(this.value(a, i)) * frac(a)));
            return median(sel.map((a) => this.value(a, i)).filter((v) => Number.isFinite(v) && v > 0));
          },
        )
      : [null, []];
    const perShader = new Map<number, Float64Array>();
    const samples = new Map<number, number>();
    let total = 0;
    let actionsAnalysed = 0;
    let mixed = false;
    const analysed: number[] = [];
    for (const a of sel) {
      const t = this.accumulate(a, perShader, samples);
      if (t > 0 || this.actionShaderSamples(a).length) {
        actionsAnalysed++;
        analysed.push(a);
        if (this.isMixed(a)) mixed = true;
      }
      total += t;
    }
    const frames = new Set(sel.map((a) => this.input.frame[a]));
    return {
      passKey,
      metrics,
      stallScale,
      elapsedCycles,
      pipeCycles,
      issueCycles,
      stalls: this.shaderStalls(perShader, samples, cycles ? this.pmTypeCycles(analysed) : null),
      stallTypes: this.stallsDone ? MOCK_STALL_TYPES.map((t) => ({ ...t, color: [...t.color] as StallType["color"] })) : [],
      framesAnalysed: this.valuesDone ? frames.size : 0,
      actionsAnalysed,
      samples: total,
      mixed,
      clippedSpans,
      pending: 0,
      pendingLanes: [],
    };
  }

  /** get_range_stall_cycles (model::integrate_range): the mock integrates the overlapping actions' values (the real
   *  backend integrates the PM series, idle included) over the analysed part of [t0, t1]. */
  rangeStallCycles(t0: number, t1: number): RangeCycles {
    if (!(t1 > t0)) throw new Error(`invalid range ${t0}..${t1}`);
    const scale = this.stallScale();
    const empty: RangeCycles = {
      t0Ns: t0,
      t1Ns: t1,
      coveredNs: 0,
      elapsedSmCycles: null,
      clockMhz: null,
      clockSource: "none",
      smCount: MOCK_SMS,
      perSm: false,
      cycleUnit: scale.cycleUnit,
      stalls: [],
      issuingCycles: null,
      issue: null,
      pipes: [],
      smThroughputPct: null,
    };
    const ws = this.analysis.windowStartNs;
    const we = this.analysis.windowEndNs;
    if (!this.seriesDone || !this.valuesDone || ws === null || we === null) return empty;
    const r0 = Math.max(t0, ws);
    const r1 = Math.min(t1, we);
    if (!(r1 > r0)) return empty;
    const { start, end } = this.input;
    const n = start.length;
    const sums = new Float64Array(NM);
    const wsum = new Float64Array(NM);
    let clockW = 0;
    let clockSum = 0;
    const touched: [number, number][] = [];
    for (let a = lowerBound(start, r0 - this.maxDur); a < n && start[a] < r1; a++) {
      const ov = Math.min(end[a], r1) - Math.max(start[a], r0);
      if (ov <= 0 || !this.inWindow(a)) continue;
      touched.push([a, ov]);
      clockSum += this.value(a, CLOCK_I) * ov;
      clockW += ov;
    }
    const clock = clockW > 0 ? clockSum / clockW : scale.clockMhz;
    if (clock === null) return empty;
    const perUs = clock * MOCK_SMS;
    for (const [a, ov] of touched) {
      const dur = end[a] - start[a];
      for (let i = 0; i < NM; i++) {
        const v = this.value(a, i);
        if (!Number.isFinite(v)) continue;
        if (i >= STALL0 && i < STALL0 + NSTALL) sums[i] += (v * ov * perUs) / 1000;
        else if (PIPE_PCT_I.has(i)) sums[i] += (((v / 100) * ov) / 1000) * perUs;
        else if (COUNT_I.has(i)) sums[i] += dur > 0 ? (v * ov) / dur : 0;
        else if (v !== 0) {
          sums[i] += v * ov;
          wsum[i] += ov;
        }
      }
    }
    const covered = r1 - r0;
    const elapsed = (covered / 1000) * perUs;
    const at = (name: string) => METRIC_INDEX.get(name)!;
    const stallLanes = MOCK_CATEGORIES[1].lanes;
    const stalls = stallLanes
      .map((l, j) => ({ metric: l.metric, label: l.label, cycles: sums[STALL0 + j] }))
      .filter((x) => x.metric !== ISSUING_METRIC)
      .sort((x, y) => y.cycles - x.cycles);
    const [issue, pipes] = mockPipeRows(
      elapsed,
      (name) => [Math.min(elapsed, sums[at(name)]), null],
      (name) => {
        const i = at(name);
        return COUNT_I.has(i) ? sums[i] : wsum[i] > 0 ? sums[i] / wsum[i] : null;
      },
    );
    const smt = at(SM_THROUGHPUT_METRIC);
    let smtSum = 0;
    for (const [a, ov] of touched) smtSum += fin0(this.value(a, smt)) * ov;
    return {
      ...empty,
      coveredNs: covered,
      elapsedSmCycles: elapsed,
      clockMhz: clock,
      clockSource: clockW > 0 ? "series" : "median",
      stalls,
      issuingCycles: sums[at(ISSUING_METRIC)],
      issue,
      pipes,
      smThroughputPct: Math.min(100, smtSum / covered),
    };
  }

  // ---- shaders in flight (per-shader warp occupancy, read with the series phase)

  /** % of the GPU's warp slots shader `sid` holds while action a runs (0 when it is not one of a's shaders). */
  private occupancyPct(a: number, sid: number): number {
    const ids = this.passShaders[this.input.pass[a]];
    const k = ids.indexOf(sid);
    if (k < 0) return 0;
    const stage = this.shaders[sid].stage;
    const h = hash01(sid * 41 + this.input.seed);
    const base = stage === "compute" ? 35 + 45 * h : stage === "fragment" ? 30 + 40 * h : 6 + 12 * h;
    return Math.min(100, base * (0.9 + 0.2 * hash01(a * 13 + sid)));
  }

  /** Per-shader occupancy rows of the window overlapping [t0, t1): [shader, start, end, pct] per (action, shader). */
  private occupancyRows(t0: number, t1: number): [number, number, number, number][] {
    const out: [number, number, number, number][] = [];
    if (!this.seriesDone) return out;
    const { start, end } = this.input;
    const n = start.length;
    for (let a = lowerBound(start, t0 - this.maxDur); a < n && start[a] < t1; a++) {
      if (end[a] <= t0 || !this.inWindow(a)) continue;
      for (const sid of this.passShaders[this.input.pass[a]]) out.push([sid, start[a], end[a], this.occupancyPct(a, sid)]);
    }
    return out;
  }

  /** get_occupancy_shaders: shaders resident somewhere in the window (shader index order). */
  occupancyShaders(): OccupancyShader[] {
    const ws = this.analysis.windowStartNs;
    const we = this.analysis.windowEndNs;
    if (ws === null || we === null) return [];
    const peak = new Map<number, number>();
    for (const [sid, , , pct] of this.occupancyRows(ws, we)) peak.set(sid, Math.max(peak.get(sid) ?? 0, pct));
    return [...peak.entries()]
      .sort((x, y) => x[0] - y[0])
      .map(([sid, peakPct]) => {
        const sd = this.shaders[sid];
        const name = sd.file.replace(/\.glsl$/, "").replace(/\./g, "_");
        return { shaderIndex: sid, name, metricName: `${name}_0x${(0x1000 + sid).toString(16)}`, stage: sd.stage, file: sd.file, maxWarps: WARPS, peakPct };
      });
  }

  /** model::shader_envelope over the window: K resident shaders × buckets × (min, mean, max), mean over the covered
   *  part of each bucket (0 where not resident), NaN outside the window; then the K shader indices. */
  private shaderLanes(t0: number, t1: number, buckets: number): ArrayBuffer {
    const B = Math.max(1, Math.min(20000, Math.floor(buckets)));
    const w = (t1 - t0) / B;
    const ws = this.analysis.windowStartNs ?? 0;
    const we = this.analysis.windowEndNs ?? 0;
    const rows = w > 0 ? this.occupancyRows(Math.max(t0, ws), Math.min(t1, we)) : [];
    const ids = [...new Set(rows.map((r) => r[0]))].sort((x, y) => x - y);
    const lane = new Map(ids.map((s, k) => [s, k]));
    const K = ids.length;
    const sum = new Float64Array(B * K);
    const mx = new Float64Array(B * K);
    for (const [sid, s0, s1, pct] of rows) {
      const k = lane.get(sid)!;
      const b0 = Math.max(0, Math.floor((s0 - t0) / w));
      const b1 = Math.min(B - 1, Math.floor((s1 - t0) / w));
      for (let b = b0; b <= b1; b++) {
        const ov = Math.min(s1, t0 + (b + 1) * w, we) - Math.max(s0, t0 + b * w, ws);
        if (ov <= 0) continue;
        sum[b * K + k] += pct * ov;
        mx[b * K + k] = Math.max(mx[b * K + k], pct);
      }
    }
    const out = new Float32Array(B * K * 3).fill(NaN);
    for (let b = 0; b < B; b++) {
      const cov = Math.min(t0 + (b + 1) * w, we) - Math.max(t0 + b * w, ws);
      if (!(cov > 0)) continue;
      for (let k = 0; k < K; k++) {
        const o = (b * K + k) * 3;
        out[o] = mx[b * K + k] > 0 && sum[b * K + k] / cov >= mx[b * K + k] - 1e-6 ? mx[b * K + k] : 0;
        out[o + 1] = sum[b * K + k] / cov;
        out[o + 2] = mx[b * K + k];
      }
    }
    return packShaderEnvelope(ids, B, t0, w > 0 ? w : 0, out);
  }

  /** model::shaders_in_flight for one shader over [t0, t1) (null when it holds no warp slot there). */
  private shaderInFlight(sid: number, t0: number, t1: number): ShaderInFlight | null {
    const ws = Math.max(t0, this.analysis.windowStartNs ?? 0);
    const we = Math.min(t1, this.analysis.windowEndNs ?? 0);
    if (!(we > ws)) return null;
    let area = 0;
    let present = 0;
    let max = 0;
    for (const [s, s0, s1, pct] of this.occupancyRows(ws, we)) {
      if (s !== sid) continue;
      const ov = Math.min(s1, we) - Math.max(s0, ws);
      if (ov <= 0) continue;
      area += pct * ov;
      present += ov;
      max = Math.max(max, pct);
    }
    if (!(present > 0)) return null;
    const sd = this.occupancyShaders().find((x) => x.shaderIndex === sid);
    const meanPct = area / (we - ws);
    return {
      shaderIndex: sid,
      name: sd?.name ?? this.shaders[sid].name,
      metricName: sd?.metricName ?? "",
      stage: this.shaders[sid].stage,
      meanPct,
      maxPct: max,
      meanWarps: (meanPct / 100) * WARPS,
      maxWarpsPerSm: (max / 100) * WARPS,
      maxWarps: WARPS,
      presentNs: Math.min(present, we - ws),
      meanPctWhilePresent: area / present,
    };
  }

  /** get_shader_breakdown: one shader over a frame range (the analysis window without one). */
  shaderBreakdown(sid: number, frameStart?: number, frameEnd?: number, win: [number, number] | null = null): ShaderBreakdown {
    const sd = this.shaders[sid];
    if (!sd) throw new Error(`unknown shader ${sid}`);
    const fr = this.input.frames;
    const inRange = (a: number) => {
      const f = this.input.frame[a];
      if (win && !(this.input.end[a] > win[0] && this.input.start[a] < win[1])) return false;
      return (frameStart === undefined || f >= frameStart) && (frameEnd === undefined || f <= frameEnd);
    };
    const perShader = new Map<number, Float64Array>();
    const samples = new Map<number, number>();
    const passSamples = new Map<number, number>();
    const actions: number[] = [];
    let mixed = false;
    for (let a = 0; a < this.input.start.length; a++) {
      if (!inRange(a)) continue;
      const mine = this.actionShaderSamples(a).find((x) => x.shader === sid);
      if (!mine) continue;
      actions.push(a);
      mixed ||= this.isMixed(a);
      this.accumulate(a, perShader, samples);
      const k = this.input.pass[a];
      passSamples.set(k, (passSamples.get(k) ?? 0) + mine.samples);
    }
    const stallScale = this.stallScale();
    const pm = actions.length && stallScale.clockMhz !== null ? this.pmTypeCycles(actions) : null;
    const stalls = this.shaderStalls(perShader, samples, pm).find((s) => s.shaderIndex === sid) ?? null;
    const ws = this.analysis.windowStartNs;
    const we = this.analysis.windowEndNs;
    let span: [number, number] | null = win;
    if (span) {
      // the window itself
    } else if (frameStart !== undefined && frameEnd !== undefined && fr[frameStart] && fr[Math.min(frameEnd, fr.length - 1)])
      span = [fr[frameStart].startNs, fr[Math.min(frameEnd, fr.length - 1)].endNs];
    else if (ws !== null && we !== null) span = [ws, we];
    const occ = this.occupancyShaders().find((x) => x.shaderIndex === sid);
    return {
      shaderIndex: sid,
      name: occ?.name ?? sd.name,
      metricName: occ?.metricName ?? sd.name,
      stage: sd.stage,
      file: sd.file,
      stalls,
      actionsAnalysed: actions.length,
      mixed,
      stallScale,
      passes: [...passSamples.entries()].sort((x, y) => y[1] - x[1] || x[0] - y[0]).map(([k]) => k),
      occupancy: span ? this.shaderInFlight(sid, span[0], span[1]) : null,
      spanNs: span,
      hotspots: this.hotspots(sid),
    };
  }

  /** Synthetic SPIR-V lines of a shader with data (deterministic): ≈ 1 line in 4 sampled, a few executed only. */
  private lineSet(sid: number): { lines: ShaderLine[]; samples: number; codeLines: number } {
    const codeLines = 200 + Math.floor(hash01(sid * 17 + 3) * 900);
    const lines: ShaderLine[] = [];
    let samples = 0;
    for (let l = 1; l <= codeLines; l++) {
      const h = hash01(sid * 1009 + l * 7);
      if (h > 0.3) continue;
      const n = h < 0.22 ? Math.round(2000 * Math.pow(hash01(l * 13 + sid), 3) * (l % 37 === 0 ? 40 : 1)) : 0;
      const inst = this.sass ? Math.round(500 + 50000 * hash01(l * 31 + sid * 3)) : 0;
      if (n === 0 && inst === 0) continue;
      samples += n;
      const t = (l * 5 + sid) % MOCK_STALL_TYPES.length;
      const stalls: StallReason[] = n
        ? [
            { typeIndex: t, samples: Math.round(n * 0.7), pct: 70, estCycles: null },
            { typeIndex: (t + 3) % MOCK_STALL_TYPES.length, samples: n - Math.round(n * 0.7), pct: 30, estCycles: null },
          ]
        : [];
      const active = l % 11 === 0 ? 4 + 8 * hash01(l) : 26 + 6 * hash01(l * 3);
      lines.push({
        fileIndex: 0,
        file: `comp.10000.spv (${(sid * 2654435761 % 0xffffffff).toString(16).padStart(8, "0")})`,
        line: l,
        text: `        %${300 + l} = ${["OpFMul %float", "OpLoad %v4float", "OpImageSampleExplicitLod %v4float", "OpFAdd %float", "OpBranchConditional"][l % 5]} %${l} %${l + 1}`,
        samples: n,
        pctOfShader: 0,
        stalls,
        sass: inst ? { instExecuted: inst, threadInstExecutedPredOn: Math.round(inst * active * 0.95), activeThreadsPerWarp: active } : null,
      });
    }
    for (const x of lines) x.pctOfShader = samples ? (100 * x.samples) / samples : 0;
    return { lines, samples, codeLines };
  }

  private shaderSass(lines: ShaderLine[]): SassCounters | null {
    if (!this.sass) return null;
    const inst = lines.reduce((a, l) => a + (l.sass?.instExecuted ?? 0), 0);
    const pred = lines.reduce((a, l) => a + (l.sass?.threadInstExecutedPredOn ?? 0), 0);
    const thr = lines.reduce((a, l) => a + (l.sass ? l.sass.activeThreadsPerWarp * l.sass.instExecuted : 0), 0);
    return { instExecuted: inst, threadInstExecutedPredOn: pred, activeThreadsPerWarp: inst ? thr / inst : 0 };
  }

  /** Hot lines of a shader (the 40 hottest of `lineSet`), once the window is analysed. */
  private hotspots(sid: number): ShaderHotspots | null {
    const ws = this.analysis.windowStartNs;
    const we = this.analysis.windowEndNs;
    if (ws === null || we === null || !this.stallsDone) return null;
    const { lines, samples } = this.lineSet(sid);
    const hot = lines.filter((l) => l.samples > 0).sort((a, b) => b.samples - a.samples || a.line - b.line).slice(0, 40);
    return {
      shaderIndex: sid,
      samples,
      totalLines: hot.length,
      windowStartNs: ws,
      windowEndNs: we,
      lines: hot.map((l, rank) => ({ rank, file: l.file, line: l.line, lineText: l.text, samples: l.samples, pctOfShader: l.pctOfShader, pctOfTotal: l.pctOfShader / 4, stalls: l.stalls, sass: l.sass })),
      sass: this.shaderSass(lines),
      linesStored: lines.length,
    };
  }

  /** get_shader_lines: every line with data of a shader, sorted, paged. */
  shaderLines(sid: number, sort: ShaderLineSort, offset: number, limit: number): ShaderLines | null {
    const ws = this.analysis.windowStartNs;
    const we = this.analysis.windowEndNs;
    if (ws === null || we === null || !this.stallsDone || !this.shaders[sid]) return null;
    const { lines, samples, codeLines } = this.lineSet(sid);
    const inst = (l: ShaderLine) => l.sass?.instExecuted ?? -1;
    const thr = (l: ShaderLine) => (l.sass ? l.sass.activeThreadsPerWarp : Infinity);
    const cmp: Record<ShaderLineSort, (a: ShaderLine, b: ShaderLine) => number> = {
      samples: (a, b) => b.samples - a.samples || a.line - b.line,
      inst_executed: (a, b) => inst(b) - inst(a) || b.samples - a.samples || a.line - b.line,
      divergence: (a, b) => thr(a) - thr(b) || inst(b) - inst(a) || a.line - b.line,
      line: (a, b) => a.line - b.line,
    };
    const sorted = [...lines].sort(cmp[sort]);
    return {
      shaderIndex: sid,
      sourceType: "intermediate",
      samples,
      sass: this.shaderSass(lines),
      windowStartNs: ws,
      windowEndNs: we,
      codeLines,
      total: lines.length,
      lines: sorted.slice(offset, offset + limit),
    };
  }

  // ---- envelopes

  /** "stalls" lanes are scaled by StallScale.rateFactor (stall cycles per µs, GPU-wide). "shaders": resident
   *  shaders only, then their indices (see shaderLanes). */
  categoryLanes(categoryId: string, t0: number, t1: number, buckets: number, source: EnvelopeSource): ArrayBuffer {
    if (categoryId === "shaders") return this.shaderLanes(t0, t1, buckets);
    const buf = this.categoryLanesRaw(categoryId, t0, t1, buckets, source);
    if (categoryId !== "stalls") return buf;
    const k = this.stallScale().rateFactor;
    if (k === 1) return buf;
    const head = new Uint32Array(buf, 0, 2);
    const L = head[0];
    const B = head[1];
    const vals = new Float32Array(buf, buf.byteLength - B * L * 3 * 4, B * L * 3);
    for (let i = 0; i < vals.length; i++) vals[i] *= k;
    return buf;
  }

  private categoryLanesRaw(categoryId: string, t0: number, t1: number, buckets: number, source: EnvelopeSource): ArrayBuffer {
    const cat = MOCK_CATEGORIES.find((c) => c.id === categoryId);
    if (!cat) throw new Error(`unknown category "${categoryId}"`);
    const lanes = cat.lanes.map((l) => METRIC_INDEX.get(l.metric) ?? -1);
    const L = lanes.length;
    const B = Math.max(1, Math.min(20000, Math.floor(buckets)));
    const w = (t1 - t0) / B;
    const out = new Float32Array(B * L * 3).fill(NaN);
    if (!(w > 0) || L === 0) return packCategoryEnvelope(L, B, t0, w > 0 ? w : 0, out);
    const usable = source === "action" ? this.valuesDone : this.seriesDone;
    if (!usable) return packCategoryEnvelope(L, B, t0, w, out);
    const { start, end } = this.input;
    const n = start.length;
    if (source === "action") {
      const sum = new Float64Array(B * L);
      const wsum = new Float64Array(B * L);
      const lo = lowerBound(start, t0 - this.maxDur);
      for (let a = lo; a < n && start[a] < t1; a++) {
        if (end[a] <= t0 || !this.inWindow(a)) continue;
        const b0 = Math.max(0, Math.floor((start[a] - t0) / w));
        const b1 = Math.min(B - 1, Math.floor((end[a] - t0) / w));
        for (let l = 0; l < L; l++) {
          const m = lanes[l];
          if (m < 0) continue;
          const v = this.value(a, m);
          if (!Number.isFinite(v)) continue;
          for (let b = b0; b <= b1; b++) {
            const ov = Math.min(end[a], t0 + (b + 1) * w) - Math.max(start[a], t0 + b * w);
            if (ov <= 0) continue;
            const o = (b * L + l) * 3;
            const j = b * L + l;
            sum[j] += v * ov;
            wsum[j] += ov;
            if (!(out[o] <= v)) out[o] = v;
            if (!(out[o + 2] >= v)) out[o + 2] = v;
          }
        }
      }
      for (let j = 0; j < B * L; j++) if (wsum[j] > 0) out[j * 3 + 1] = sum[j] / wsum[j];
      return packCategoryEnvelope(L, B, t0, w, out);
    }
    // samples: PM samples on a k × I grid inside the window (overlap-weighted action values + idle), step-bucketed
    const I = this.input.sampleIntervalNs;
    const ws = this.analysis.windowStartNs ?? 0;
    const we = this.analysis.windowEndNs ?? 0;
    const k0 = Math.max(Math.floor(t0 / I), Math.ceil(ws / I));
    const k1 = Math.min(Math.ceil(t1 / I), Math.floor(we / I));
    if (k1 <= k0) return packCategoryEnvelope(L, B, t0, w, out);
    const K = k1 - k0;
    const sv = new Float32Array(K * L);
    const acc = new Float64Array(L);
    let lo = lowerBound(start, k0 * I - this.maxDur);
    for (let k = 0; k < K; k++) {
      const s0 = (k0 + k) * I;
      const s1 = s0 + I;
      acc.fill(0);
      let cover = 0;
      while (lo < n && start[lo] < s0 - this.maxDur) lo++;
      for (let a = lo; a < n && start[a] < s1; a++) {
        const ov = Math.min(end[a], s1) - Math.max(start[a], s0);
        if (ov <= 0 || !this.inWindow(a)) continue;
        cover += ov / I;
        for (let l = 0; l < L; l++) if (lanes[l] >= 0) acc[l] += (ov / I) * this.value(a, lanes[l]);
      }
      const idle = Math.max(0, 1 - cover);
      for (let l = 0; l < L; l++) {
        const m = lanes[l];
        if (m < 0) {
          sv[k * L + l] = NaN;
          continue;
        }
        const idleV = IDLE[m];
        let v: number;
        if (cover < 0.05 && !Number.isFinite(idleV)) v = NaN;
        else if (!Number.isFinite(idleV)) v = acc[l] / Math.max(cover, 1e-9);
        else v = acc[l] + idle * idleV;
        const noise = 1 + 0.04 * (hash01((k0 + k) * 977 + m) - 0.5);
        sv[k * L + l] = Math.min(MAXES[m], Math.max(0, v * noise));
      }
    }
    for (let b = 0; b < B; b++) {
      const bs = t0 + b * w;
      const ka = Math.max(k0, Math.floor(bs / I));
      const kb = Math.min(k1, Math.ceil((bs + w) / I));
      for (let l = 0; l < L; l++) {
        let mn = Infinity;
        let mx = -Infinity;
        let sm = 0;
        let c = 0;
        for (let k = ka; k < kb; k++) {
          const v = sv[(k - k0) * L + l];
          if (v !== v) continue;
          if (v < mn) mn = v;
          if (v > mx) mx = v;
          sm += v;
          c++;
        }
        if (c === 0) continue;
        const o = (b * L + l) * 3;
        out[o] = mn;
        out[o + 1] = sm / c;
        out[o + 2] = mx;
      }
    }
    return packCategoryEnvelope(L, B, t0, w, out);
  }
}

const fin0 = (v: number) => (Number.isFinite(v) ? v : 0);

/** model::pipe_rows: Issue row and the math pipes with busy (or Active) cycles, largest first. `busy(metric)` =
 *  [busy SM-cycles, per-frame stats]; `value(metric)` = a lanes ratio or an instruction count. Never sums pipes. */
function mockPipeRows(
  elapsed: number | null,
  busy: (metric: string) => [number, Stats | null] | null,
  value: (metric: string) => number | null,
): [PipeCycles | null, PipeCycles[]] {
  const pct = (c: number) => (elapsed !== null && elapsed > 0 ? (100 * c) / elapsed : null);
  const kind = (metric: string) => (metric === "SM Tensor Pipe Active" || / Pipe Active$/.test(metric) && metric !== "SM Uniform Pipe Active" ? "active" : "issued");
  const ib = busy(ISSUE_METRIC);
  const issue: PipeCycles | null = ib
    ? {
        metric: ISSUE_METRIC,
        label: "Issue",
        kind: "issued",
        busyCycles: ib[0],
        pctOfElapsed: pct(ib[0]),
        stats: ib[1],
        ops: "warp instructions issued (4 schedulers × 1 per cycle per SM)",
        activeCycles: null,
        lanes: null,
        instructions: [],
      }
    : null;
  const pipes: PipeCycles[] = [];
  for (const d of MOCK_MATH_PIPES) {
    const b = busy(d.metric);
    const active = d.active ? (busy(d.active)?.[0] ?? null) : null;
    const c = b?.[0] ?? 0;
    if (c <= 0 && !(active !== null && active > 0)) continue;
    const instructions = d.instructions.flatMap(([label, metric]) => {
      const v = value(metric);
      return v !== null && v > 0 ? [{ label, metric, count: v }] : [];
    });
    pipes.push({
      metric: d.metric,
      label: d.label,
      kind: kind(d.metric),
      busyCycles: c,
      pctOfElapsed: pct(c),
      stats: b?.[1] ?? null,
      ops: d.ops,
      activeCycles: active,
      lanes: d.lanes ? value(d.lanes) : null,
      instructions,
    });
  }
  pipes.sort((x, y) => y.busyCycles - x.busyCycles);
  return [issue, pipes];
}

function lowerBound(a: ArrayLike<number>, x: number): number {
  let lo = 0;
  let hi = a.length;
  while (lo < hi) {
    const m = (lo + hi) >>> 1;
    if (a[m] < x) lo = m + 1;
    else hi = m;
  }
  return lo;
}
