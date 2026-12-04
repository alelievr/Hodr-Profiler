// Synthetic backend for `npm run dev` in a plain browser (no Tauri). Implements every command and event of
// docs/CONTRACT.md "Tauri commands" with realistic data and latency, so the UI can be built and profiled
// without Nsight. Loaded lazily by client.ts only when `window.__TAURI_INTERNALS__` is absent.
//
// Data model: per trace, 300 frames × 34 passes on 1–2 queues; pass durations log-spread from 0.3 µs to 1 ms;
// 8 metrics with a 6086 ns sample series and per-action values whose frame-to-frame CV grows as passes get
// shorter (≥ 10 µs: 1–5 %, < 5 µs: 20–300 %); a foreign-context interval; metrics end at ~45 % of the trace
// (dropped sampling data). Stats use the same math as the store (quantile_cont, stddev_pop).
//
// Queue ranges and API calls (feature 2) are derived from the generated actions with their own RNG, so the
// action timings above are unchanged: per frame and queue 1 submit, 1–2 command buffers, pipeline bindings
// (named "GBuffer", "SSAO", "TAA"… or raw "0x… | VkPipeline" handles) and barriers between marker phases;
// the API stream records, per frame, debug-label groups, binds, rangeless descriptor/push-constant calls,
// the actions, barriers, vkQueueSubmit2 per queue and vkQueuePresentKHR.
//
// SM breakdown (feature 3) lives in ./mockBreakdown.ts: the first trace starts analysed, the others are analysed
// by an "analyze" job queued after every import / collect (like the real job runner) or from the UI.

import type {
  Action,
  AgentEvent,
  AgentRunRequest,
  InsightsChanged,
  ApiEvent,
  ApiEventPage,
  CaptureInfo,
  CollectRequest,
  ShaderLineSort,
  ContextRange,
  Frame,
  ImportOptions,
  JobDone,
  JobProgress,
  Marker,
  MetricInfo,
  MetricKey,
  PassFrameValue,
  PassKey,
  PassStats,
  Queue,
  QueueRange,
  RangeKind,
  SeriesEnvelope,
  Settings,
  TraceDetail,
  TraceMeta,
} from "./types.ts";
import { ACTION_RECORD_BYTES, NO_FRAME, RANGE_RECORD_BYTES } from "./types.ts";
import { MOCK_CATEGORIES, MOCK_STALL_TYPES, MockBreakdown } from "./mockBreakdown.ts";
import { mockAgentCancel, mockAgentLogin, mockAgentRun, mockAgentStatus, mockAgentRunEvents, mockDeleteInsight, mockListAgentRuns, mockListInsights, type MockAgentTrace } from "./mockAgent.ts";
import { computeStats, gauss, lognormalUnitMean, rng } from "../state/math.ts";
import { MockMetrics } from "./mockMetrics.ts";
import { mockMemoryAnalysis } from "./mockMemory.ts";
import { mockAtomicsAnalysis, mockGpuActivity } from "./mockIdle.ts";
import type { GpuActivityCols, LaneSpec } from "./types.ts";

// ---------------------------------------------------------------------------------------------------------
// Metric catalog

interface CatalogEntry {
  metricIndex: number;
  name: string;
  fullId: string;
  category: string;
  description: string;
  valueType: string;
  max: number;
  /** Which passes produce real values: compute-only, draw-only or all. */
  applies: "all" | "compute" | "draw";
}

const CATALOG: CatalogEntry[] = [
  { metricIndex: 3, name: "SM Throughput", fullId: "sm__throughput.avg.pct_of_peak_sustained_elapsed", category: "Top-Level Triage", description: "SM throughput as % of peak sustained.", valueType: "percent", max: 100, applies: "all" },
  { metricIndex: 7, name: "L1TEX Throughput", fullId: "l1tex__throughput.avg.pct_of_peak_sustained_elapsed", category: "Top-Level Triage", description: "L1/TEX cache throughput as % of peak.", valueType: "percent", max: 100, applies: "all" },
  { metricIndex: 11, name: "VRAM Total Bandwidth", fullId: "dram__throughput.avg.pct_of_peak_sustained_elapsed", category: "Top-Level Triage", description: "Device memory bandwidth as % of peak.", valueType: "percent", max: 100, applies: "all" },
  { metricIndex: 14, name: "SM Issue Stage Throughput", fullId: "sm__inst_issued.avg.pct_of_peak_sustained_elapsed", category: "Top-Level Triage", description: "Instruction issue utilisation.", valueType: "percent", max: 100, applies: "all" },
  { metricIndex: 21, name: "CS Register Allocation (Sync)", fullId: "tpc__cs_registers_allocated_realtime.avg.pct_of_peak_sustained_elapsed", category: "Top-Level Triage", description: "Register file allocated to compute warps.", valueType: "percent", max: 100, applies: "compute" },
  { metricIndex: 22, name: "Pixel Register Allocation", fullId: "tpc__ps_registers_allocated_realtime.avg.pct_of_peak_sustained_elapsed", category: "Top-Level Triage", description: "Register file allocated to pixel warps.", valueType: "percent", max: 100, applies: "draw" },
  { metricIndex: 30, name: "Active Thread Groups in SM (sync)", fullId: "sm__ctas_active_realtime.avg", category: "Top-Level Triage", description: "Average resident thread groups per SM.", valueType: "count", max: 32, applies: "compute" },
  { metricIndex: 35, name: "Graphics/Compute Engine Active", fullId: "gr__cycles_active.avg.pct_of_peak_sustained_elapsed", category: "Top-Level Triage", description: "Cycles the graphics/compute engine was busy.", valueType: "percent", max: 100, applies: "all" },
];

export const MOCK_METRIC_NAMES = CATALOG.map((c) => c.name);

// ---------------------------------------------------------------------------------------------------------
// Trace generation

interface GenConfig {
  seed: number;
  name: string;
  path: string;
  appName: string;
  frames: number;
  queues: 1 | 2;
  markers: boolean;
  frameSource: "api" | "period";
  /** Present period for "api" traces; null = back-to-back frames (headless). */
  periodNs: number | null;
  foreign: boolean;
  coverageFrac: number;
  metricNames: string[];
  pmBandwidthMb: number;
  sampleIntervalNs: number;
  warnings: string[];
  importedAtMs: number;
  /** Start with the SM breakdown analysed (default window). */
  analysed?: boolean;
  /** How the app collected it (a collect job), else none. */
  capture?: CaptureInfo | null;
}

interface PassDef {
  key: number;
  queueRow: number;
  baseName: string;
  callIndex: number;
  marker: string | null;
  baseDurNs: number;
  durCv: number;
  metricCv: number;
  kind: "compute" | "draw" | "copy";
  /** Per catalog metric: baseline value. */
  base: number[];
  label: string;
  /** Pipeline binding key (null = no pipeline, e.g. copies); same key in a row = one bind. */
  pipeKey: string | null;
  /** Pipeline debug name; null for a raw handle. */
  pipeName: string | null;
  /** Nsight's pipeline range name ("GBuffer | VkPipeline" / "0x… | VkPipeline"). */
  pipeNsight: string | null;
  /** Action display label: "<pipeline> · <call>" when the pipeline is named, else the call. */
  actionLabel: string;
}

interface MockTrace {
  meta: TraceMeta;
  detail: TraceDetail;
  /** Action columns, id order. */
  start: Float64Array;
  end: Float64Array;
  pass: Uint32Array;
  frame: Uint32Array;
  queue: Uint16Array;
  nameIdx: Uint32Array;
  depth: Uint16Array;
  /** Per detail.metrics index: per-action value, NaN = null. */
  values: Float32Array[];
  /** Per detail.metrics index: lazily built sample series (grid-aligned at k × sampleIntervalNs). */
  series: (Float32Array | null)[];
  catalog: CatalogEntry[];
  byPass: Map<number, Uint32Array>;
  packed: ArrayBuffer | null;
  /** Queue ranges in id order ((kind, queue row, index) order). */
  ranges: QueueRange[];
  rangesPacked: ArrayBuffer | null;
  /** API events in call order. */
  apiEvents: ApiEvent[];
  /** API event index per action id / range id (-1 = none). */
  actionEvent: Int32Array;
  rangeEvent: Int32Array;
  cfg: GenConfig;
  rand: () => number;
  /** Pass definitions by pass key. */
  passDefs: PassDef[];
  /** get_gpu_activity result (built on first use). */
  gpuActivity?: GpuActivityCols;
  /** SM breakdown model (created on first use). */
  breakdown: MockBreakdown | null;
}

const MARKERS = ["Shadows", "GBuffer", "SSAO", "Lighting", "Transparency", "PostFX", "UI"];
const MARKER_OPS: Record<string, string[]> = {
  Shadows: ["vkCmdDrawIndexed"],
  GBuffer: ["vkCmdDrawIndexed", "vkCmdDrawIndexedIndirect"],
  SSAO: ["vkCmdDispatch"],
  Lighting: ["vkCmdDispatch", "vkCmdDraw"],
  Transparency: ["vkCmdDrawIndexed", "vkCmdClearColorImage"],
  PostFX: ["vkCmdDispatch", "vkCmdCopyImage"],
  UI: ["vkCmdDraw"],
};
const HEADLESS_OPS = ["vkCmdDispatch", "vkCmdDispatch", "vkCmdDispatch", "vkCmdCopyBuffer", "vkCmdFillBuffer"];

/** Pipeline debug name per marker phase and op kind: "" = unnamed (raw handle), absent = no pipeline. */
const PIPE_BY_MARKER: Record<string, Partial<Record<PassDef["kind"], string>>> = {
  Shadows: { draw: "ShadowDepth" },
  GBuffer: { draw: "GBuffer" },
  SSAO: { compute: "SSAO" },
  Lighting: { compute: "Lighting", draw: "LightingComposite" },
  Transparency: { draw: "" },
  PostFX: { compute: "TAA" },
  UI: { draw: "" },
};
const HEADLESS_PIPES = ["Integrate", "", "Collide", "Reduce"];

function pipelineHandle(key: string): string {
  let h = 2166136261;
  for (let i = 0; i < key.length; i++) h = Math.imul(h ^ key.charCodeAt(i), 16777619) >>> 0;
  return `0x000001ad${h.toString(16).padStart(8, "0")}`;
}

/** Pipeline of a pass: binding key, debug name and Nsight range name. */
function pipelineOf(marker: string | null, kind: PassDef["kind"], queueRow: number, key: number): Pick<PassDef, "pipeKey" | "pipeName" | "pipeNsight"> {
  let name: string | undefined;
  if (kind === "copy") name = undefined;
  else if (queueRow === 1) name = "AsyncCull";
  else if (marker) name = PIPE_BY_MARKER[marker]?.[kind];
  else name = HEADLESS_PIPES[key % HEADLESS_PIPES.length];
  if (name === undefined) return { pipeKey: null, pipeName: null, pipeNsight: null };
  if (name) return { pipeKey: name, pipeName: name, pipeNsight: `${name} | VkPipeline` };
  const scope = marker ? `${marker}/${kind}` : `headless/${key}`;
  return { pipeKey: `h:${scope}`, pipeName: null, pipeNsight: `${pipelineHandle(scope)} | VkPipeline` };
}

function opKind(op: string): PassDef["kind"] {
  if (op.includes("Dispatch")) return "compute";
  if (op.includes("Draw")) return "draw";
  return "copy";
}

/** Log-lerp helper: value at x between (x0,y0) and (x1,y1) in log-log space. */
function logLerp(x: number, x0: number, y0: number, x1: number, y1: number): number {
  const t = (Math.log(x) - Math.log(x0)) / (Math.log(x1) - Math.log(x0));
  return Math.exp(Math.log(y0) + (Math.log(y1) - Math.log(y0)) * Math.min(1, Math.max(0, t)));
}

/** Target frame-to-frame CV of a pass's per-action metric value, by its duration. */
export function metricCvForDuration(durNs: number, r: number): number {
  const us = durNs / 1000;
  if (us >= 10) return 0.01 + 0.035 * r;
  if (us < 5) return Math.min(3, Math.max(0.25, logLerp(us, 5, 0.27, 0.3, 3.0) * (0.9 + 0.2 * r)));
  return 0.05 + 0.15 * ((10 - us) / 5) * (0.8 + 0.2 * r);
}

function durCvForDuration(durNs: number, r: number): number {
  const us = durNs / 1000;
  if (us >= 10) return 0.005 + 0.025 * r;
  if (us < 5) return logLerp(us, 5, 0.06, 0.3, 0.35) * (0.8 + 0.4 * r);
  return 0.03 + 0.05 * r;
}

function generate(id: number, cfg: GenConfig): MockTrace {
  const R = rng(cfg.seed);
  const nPasses = 34;
  const q1Count = cfg.queues === 2 ? 6 : 0;
  const q0Count = nPasses - q1Count;

  // Durations log-spread over 0.3 µs .. 1 ms, then shuffled into frame order.
  const durs: number[] = [];
  for (let i = 0; i < nPasses; i++) durs.push(300 * Math.pow(1_000_000 / 300, i / (nPasses - 1)) * (0.9 + 0.2 * R()));
  for (let i = durs.length - 1; i > 0; i--) {
    const j = Math.floor(R() * (i + 1));
    [durs[i], durs[j]] = [durs[j], durs[i]];
  }

  const catalog = CATALOG.filter((c) => cfg.metricNames.includes(c.name));
  const passes: PassDef[] = [];
  const markerOrdinal = new Map<string, number>();
  for (let i = 0; i < nPasses; i++) {
    const q = i < q0Count ? 0 : 1;
    const pos = q === 0 ? i : i - q0Count;
    let marker: string | null = null;
    let op: string;
    if (q === 0 && cfg.markers) {
      marker = MARKERS[Math.min(MARKERS.length - 1, Math.floor((pos * MARKERS.length) / q0Count))];
      const ops = MARKER_OPS[marker];
      op = ops[Math.floor(R() * ops.length)];
    } else if (q === 1) {
      op = "vkCmdDispatch";
    } else {
      op = HEADLESS_OPS[Math.floor(R() * HEADLESS_OPS.length)];
    }
    const kind = opKind(op);
    const d = durs[i];
    const base = catalog.map((c) => {
      const applies = c.applies === "all" || c.applies === kind;
      if (!applies) return 0.2 + R() * 0.8;
      if (kind === "copy") return c.name.includes("VRAM") ? 40 + 50 * R() : 2 + 10 * R();
      return c.max === 100 ? 8 + 80 * R() : 2 + (c.max - 4) * R();
    });
    let label: string;
    if (marker) {
      const ord = (markerOrdinal.get(marker) ?? 0) + 1;
      markerOrdinal.set(marker, ord);
      label = `Frame/${marker}/${op} #${ord}`;
    } else {
      label = q === 1 ? `#${pos} ${op} (async)` : `#${pos} ${op}`;
    }
    const pipe = pipelineOf(marker, kind, q, i);
    passes.push({
      ...pipe,
      actionLabel: pipe.pipeName ? `${pipe.pipeName} · ${op}` : op,
      key: i,
      queueRow: q,
      baseName: op,
      callIndex: 4 + i * 3,
      marker,
      baseDurNs: d,
      durCv: durCvForDuration(d, R()),
      metricCv: metricCvForDuration(d, R()),
      kind,
      base,
      label,
    });
  }
  const q0 = passes.filter((p) => p.queueRow === 0);
  const q1 = passes.filter((p) => p.queueRow === 1);
  const asyncKickAfter = Math.min(q0.length - 1, 5);

  // Raw actions (generation order), later sorted by start time to assign ids.
  const rs: number[] = [];
  const re: number[] = [];
  const rp: number[] = [];
  const rf: number[] = [];
  const frames: Frame[] = [];
  const markers: Marker[] = [];
  const contexts: ContextRange[] = [];
  const foreign: [number, number][] = [];
  const frameMarkerSpans: { f: number; name: string; depth: number; s: number; e: number }[] = [];

  let frameStart = 0;
  for (let f = 0; f < cfg.frames; f++) {
    if (cfg.foreign && (f === Math.floor(cfg.frames * 0.3) || f === Math.floor(cfg.frames * 0.72))) {
      const fs = frameStart + 150_000 + R() * 200_000;
      foreign.push([fs, fs + (f < cfg.frames / 2 ? 1_800_000 : 700_000)]);
    }
    let t = frameStart + (cfg.periodNs ? 40_000 + R() * 60_000 : 2_000 + R() * 4_000);
    let q1Start = t;
    const phase = new Map<string, [number, number]>();
    let workEnd = t;
    const place = (p: PassDef, at: number): number => {
      let dur = p.baseDurNs * lognormalUnitMean(R, p.durCv);
      if (R() < 0.004) dur *= 1.5 + 2 * R(); // rare outlier (e.g. cache flush)
      dur = Math.max(150, dur);
      let s = at;
      for (const [fs, fe] of foreign) {
        if (s < fe && s + dur > fs) s = fe + 1_500 + R() * 2_000; // GPU held by another context
      }
      rs.push(s);
      re.push(s + dur);
      rp.push(p.key);
      rf.push(f);
      workEnd = Math.max(workEnd, s + dur);
      if (p.marker) {
        const span = phase.get(p.marker);
        phase.set(p.marker, span ? [span[0], s + dur] : [s, s + dur]);
      }
      return s + dur;
    };
    for (let i = 0; i < q0.length; i++) {
      t += 400 + R() * 2_000 + (R() < 0.03 ? 5_000 + R() * 15_000 : 0);
      t = place(q0[i], t);
      if (i === asyncKickAfter) q1Start = t;
    }
    let t1 = q1Start + 3_000;
    for (const p of q1) {
      t1 += 500 + R() * 1_000;
      t1 = place(p, t1);
    }
    if (cfg.markers) {
      let fs0 = Infinity;
      let fe0 = 0;
      for (const [name, [s, e]] of phase) {
        frameMarkerSpans.push({ f, name, depth: 1, s, e });
        fs0 = Math.min(fs0, s);
        fe0 = Math.max(fe0, e);
      }
      frameMarkerSpans.push({ f, name: "Frame", depth: 0, s: fs0 - 200, e: fe0 + 200 });
    }
    const frameEnd = cfg.periodNs
      ? Math.max(frameStart + cfg.periodNs * (1 + 0.002 * gauss(R)), workEnd + 20_000)
      : workEnd + 1_000 + R() * 3_000;
    frames.push({ index: f, startNs: frameStart, endNs: frameEnd });
    frameStart = frameEnd;
  }
  const durationNs = frameStart;

  // Markers: per frame, "Frame" (depth 0) parent of the phase markers (depth 1).
  frameMarkerSpans.sort((a, b) => a.f - b.f || a.depth - b.depth || a.s - b.s);
  let currentFrameMarker: number | null = null;
  for (const m of frameMarkerSpans) {
    const id2 = markers.length;
    if (m.depth === 0) currentFrameMarker = id2;
    markers.push({
      id: id2,
      queueRow: 0,
      parent: m.depth === 0 ? null : currentFrameMarker,
      depth: m.depth,
      name: m.name,
      startNs: m.s,
      endNs: m.e,
      frame: m.f,
    });
  }

  contexts.push({ processName: cfg.appName, pid: 4242, isTarget: true, startNs: 0, endNs: durationNs });
  for (const [fs, fe] of foreign) contexts.push({ processName: "dwm.exe", pid: 1337, isTarget: false, startNs: fs, endNs: fe });

  // Sort by start → ids.
  const n = rs.length;
  const order = Array.from({ length: n }, (_, i) => i).sort((a, b) => rs[a] - rs[b]);
  const start = new Float64Array(n);
  const end = new Float64Array(n);
  const pass = new Uint32Array(n);
  const frame = new Uint32Array(n);
  const queue = new Uint16Array(n);
  const nameIdx = new Uint32Array(n);
  const depth = new Uint16Array(n);
  // Unique action display labels (several passes share one).
  const actionNames: string[] = [];
  const nameOf = new Map<number, number>();
  const labelIdx = new Map<string, number>();
  for (const p of passes) {
    let li = labelIdx.get(p.actionLabel);
    if (li === undefined) {
      li = actionNames.length;
      labelIdx.set(p.actionLabel, li);
      actionNames.push(p.actionLabel);
    }
    nameOf.set(p.key, li);
  }
  for (let i = 0; i < n; i++) {
    const src = order[i];
    const p = passes[rp[src]];
    start[i] = rs[src];
    end[i] = re[src];
    pass[i] = p.key;
    frame[i] = rf[src];
    queue[i] = p.queueRow;
    nameIdx[i] = nameOf.get(p.key) ?? 0;
    depth[i] = p.marker ? 2 : 0;
  }
  const byPassLists = new Map<number, number[]>();
  for (let i = 0; i < n; i++) {
    let l = byPassLists.get(pass[i]);
    if (!l) byPassLists.set(pass[i], (l = []));
    l.push(i);
  }
  const byPass = new Map<number, Uint32Array>();
  for (const [k, l] of byPassLists) byPass.set(k, Uint32Array.from(l));

  const passKeys: PassKey[] = passes.map((p) => {
    const ids = byPass.get(p.key);
    const first = ids && ids.length ? ids[0] : 0;
    return { key: p.key, label: p.label, queueRow: p.queueRow, orderNs: start[first] - frames[0].startNs };
  });
  passKeys.sort((a, b) => a.orderNs - b.orderNs);

  const coverageEnd = cfg.coverageFrac < 1 ? Math.round(durationNs * cfg.coverageFrac) : null;

  // Per-action values.
  const values = catalog.map((c, ci) => {
    const v = new Float32Array(n);
    for (let i = 0; i < n; i++) {
      if (coverageEnd !== null && end[i] > coverageEnd) {
        v[i] = NaN;
        continue;
      }
      const p = passes[pass[i]];
      v[i] = Math.min(c.max, Math.max(0, p.base[ci] * lognormalUnitMean(R, p.metricCv)));
    }
    return v;
  });

  const queues: Queue[] = [{ deviceIndex: 0, queueIndex: 0, row: 0, kind: "graphics", name: "Graphics/Compute Queue 0" }];
  if (cfg.queues === 2) queues.push({ deviceIndex: 0, queueIndex: 2, row: 1, kind: "compute", name: "Async Compute Queue 2" });

  const metrics: MetricInfo[] = catalog.map((c) => ({
    key: { metricIndex: c.metricIndex, subIndex: 0 },
    name: c.name,
    fullId: c.fullId,
    category: c.category,
    description: c.description,
    valueType: c.valueType,
    maxValue: c.max,
    hasSeries: true,
    hasValues: true,
  }));

  const meta: TraceMeta = {
    id,
    path: cfg.path,
    name: cfg.name,
    importedAtMs: cfg.importedAtMs,
    appName: cfg.appName,
    gpuName: "NVIDIA GeForce RTX 5090",
    gpuClocks: "Locked to Base",
    metricSet: "Top-Level Triage",
    sampleIntervalNs: cfg.sampleIntervalNs,
    warpSamplingInterval: 13,
    pmBandwidthMb: cfg.pmBandwidthMb,
    durationNs,
    frameCount: frames.length,
    actionCount: n,
    metricCoverageEndNs: coverageEnd,
    frameSource: cfg.frameSource,
    warnings: cfg.warnings,
  };

  const apiModel = buildApiModel(cfg, passes, frames, markers, queues.length, start, end, pass, frame, queue);
  const detail: TraceDetail = {
    meta,
    frames,
    queues,
    markers,
    passes: passKeys,
    contexts,
    metrics,
    actionNames,
    rangeNames: apiModel.rangeNames,
    apiEventCount: apiModel.apiEvents.length,
    capture: cfg.capture ?? null,
  };
  return {
    ranges: apiModel.ranges,
    rangesPacked: null,
    apiEvents: apiModel.apiEvents,
    actionEvent: apiModel.actionEvent,
    rangeEvent: apiModel.rangeEvent,
    meta,
    detail,
    start,
    end,
    pass,
    frame,
    queue,
    nameIdx,
    depth,
    values,
    series: catalog.map(() => null),
    catalog,
    byPass,
    packed: null,
    cfg,
    rand: rng(cfg.seed ^ 0x5eed),
    passDefs: passes,
    breakdown: null,
  };
}

// ---------------------------------------------------------------------------------------------------------
// Queue ranges and API events

const RANGE_KINDS: RangeKind[] = ["submit", "commandBuffer", "pipeline", "barrier", "sync"];
const RANGE_CODE: Record<RangeKind, number> = { submit: 0, commandBuffer: 1, pipeline: 2, barrier: 3, sync: 4 };

interface RangeRec {
  kind: RangeKind;
  q: number;
  s: number;
  e: number;
  f: number;
  /** Nsight name without the per-queue index suffix (added once indices are known). */
  nsName: string;
  /** Append " (index)" to the Nsight name. */
  indexed: boolean;
  debugName: string | null;
  id: number;
}

interface EventRec {
  q: number | null;
  f: number;
  fn: string;
  callType: string;
  marker: number | null;
  action: number | null;
  range: RangeRec | null;
}

interface ApiModel {
  ranges: QueueRange[];
  rangeNames: string[];
  apiEvents: ApiEvent[];
  actionEvent: Int32Array;
  rangeEvent: Int32Array;
}

function buildApiModel(
  cfg: GenConfig,
  passes: PassDef[],
  frames: Frame[],
  markers: Marker[],
  nQueues: number,
  start: Float64Array,
  end: Float64Array,
  pass: Uint32Array,
  frame: Uint32Array,
  queue: Uint16Array,
): ApiModel {
  const R = rng(cfg.seed ^ 0x9a9e);
  const n = start.length;
  // Action ids per (frame, queue), in start order (ids are start-sorted).
  const groups: number[][] = Array.from({ length: frames.length * nQueues }, () => []);
  for (let i = 0; i < n; i++) groups[frame[i] * nQueues + queue[i]].push(i);
  const markerId = new Map<string, number>();
  for (const m of markers) if (m.frame !== null) markerId.set(`${m.frame}|${m.name}`, m.id);

  const recs: RangeRec[] = [];
  const evs: EventRec[] = [];
  const range = (kind: RangeKind, q: number, s: number, e: number, f: number, nsName: string, indexed: boolean, debugName: string | null = null): RangeRec => {
    const r: RangeRec = { kind, q, s, e, f, nsName, indexed, debugName, id: -1 };
    recs.push(r);
    return r;
  };
  const ev = (q: number | null, f: number, fn: string, callType: string, marker: number | null, action: number | null = null, r: RangeRec | null = null) => {
    evs.push({ q, f, fn, callType, marker, action, range: r });
  };

  for (let f = 0; f < frames.length; f++) {
    for (let q = 0; q < nQueues; q++) {
      const ids = groups[f * nQueues + q];
      if (ids.length === 0) continue;
      const first = start[ids[0]];
      let last = 0;
      for (const a of ids) last = Math.max(last, end[a]);
      const submit = range("submit", q, Math.max(0, first - 900), last + 400, f, "vkQueueSubmit2", true);
      // 1–2 command buffers.
      const split = q === 0 && ids.length > 4 && R() < 0.5 ? Math.floor(ids.length * (0.4 + 0.2 * R())) : ids.length;
      const cbEnd = (k0: number, k1: number) => {
        let e = 0;
        for (let k = k0; k < k1; k++) e = Math.max(e, end[ids[k]]);
        return e;
      };
      const cbName = q === 1 ? "AsyncCompute CB" : null;
      range("commandBuffer", q, start[ids[0]] - 300, cbEnd(0, split) + 150, f, "VkCommandBuffer", true, cbName);
      if (split < ids.length) range("commandBuffer", q, start[ids[split]] - 300, cbEnd(split, ids.length) + 150, f, "VkCommandBuffer", true, cbName);

      const frameMarker = q === 0 && cfg.markers ? (markerId.get(`${f}|Frame`) ?? null) : null;
      if (frameMarker !== null) ev(q, f, "vkCmdBeginDebugUtilsLabelEXT", "begin_marker", frameMarker);
      let phase: string | null = null;
      let phaseId: number | null = null;
      let pipe: RangeRec | null = null;
      let pipeKey: string | null = null;
      for (let k = 0; k < ids.length; k++) {
        const a = ids[k];
        const p = passes[pass[a]];
        const prev = k > 0 ? passes[pass[ids[k - 1]]] : null;
        if (q === 0 && cfg.markers && p.marker !== phase) {
          if (phaseId !== null) ev(q, f, "vkCmdEndDebugUtilsLabelEXT", "end_marker", phaseId);
          phase = p.marker;
          phaseId = phase ? (markerId.get(`${f}|${phase}`) ?? null) : null;
          if (phaseId !== null) ev(q, f, "vkCmdBeginDebugUtilsLabelEXT", "begin_marker", phaseId);
        }
        const inMarker = phaseId ?? frameMarker;
        // Barrier between phases (or between op kinds without markers), in the idle gap before the action.
        const phaseChange = prev !== null && (cfg.markers && q === 0 ? prev.marker !== p.marker : prev.kind !== p.kind);
        if (phaseChange) {
          const gs = end[ids[k - 1]];
          const gap = start[a] - gs;
          if (gap > 60) {
            const bs = gs + gap * 0.2;
            const b = range("barrier", q, bs, bs + Math.min(gap * 0.6, 150 + R() * 700), f, "vkCmdPipelineBarrier2", true);
            ev(q, f, "vkCmdPipelineBarrier2", "barrier", inMarker, null, b);
          }
        }
        let rebound = false;
        if (p.pipeKey !== pipeKey || p.pipeKey === null) {
          pipeKey = p.pipeKey;
          pipe = null;
          if (p.pipeKey !== null) {
            pipe = range("pipeline", q, start[a], end[a], f, p.pipeNsight ?? "", false, p.pipeName);
            ev(q, f, "vkCmdBindPipeline", "bind_pipeline", inMarker, null, pipe);
            rebound = true;
          }
        }
        if (pipe) pipe.e = Math.max(pipe.e, end[a]);
        if (pipe && (rebound || R() < 0.25)) ev(q, f, "vkCmdBindDescriptorSets", "generic_rangeless", inMarker);
        if (pipe && R() < 0.6) ev(q, f, "vkCmdPushConstants", "generic_rangeless", inMarker);
        ev(q, f, p.baseName, "action", inMarker, a);
      }
      if (phaseId !== null) ev(q, f, "vkCmdEndDebugUtilsLabelEXT", "end_marker", phaseId);
      if (frameMarker !== null) ev(q, f, "vkCmdEndDebugUtilsLabelEXT", "end_marker", frameMarker);
      ev(q, f, "vkQueueSubmit2", "submit", null, null, submit);
    }
    if (cfg.frameSource === "api") ev(0, f, "vkQueuePresentKHR", "generic_rangeless", null);
  }

  // Range ids in (kind, queue row, index) order; index = position in time within (kind, queue).
  const ranges: QueueRange[] = [];
  const rangeNames: string[] = [];
  const nameIdx = new Map<string, number>();
  for (const kind of RANGE_KINDS) {
    for (let q = 0; q < nQueues; q++) {
      const list = recs.filter((r) => r.kind === kind && r.q === q).sort((x, y) => x.s - y.s);
      list.forEach((r, index) => {
        r.id = ranges.length;
        const name = r.indexed ? `${r.nsName} (${index})` : r.nsName;
        const display = r.debugName ?? name;
        if (!nameIdx.has(display)) {
          nameIdx.set(display, rangeNames.length);
          rangeNames.push(display);
        }
        ranges.push({ id: r.id, kind, queueRow: q, index, name, debugName: r.debugName, startNs: r.s, endNs: r.e, frame: r.f });
      });
    }
  }
  const actionEvent = new Int32Array(n).fill(-1);
  const rangeEvent = new Int32Array(ranges.length).fill(-1);
  const apiEvents: ApiEvent[] = evs.map((e, index) => {
    let s: number | null = null;
    let t: number | null = null;
    if (e.action !== null) {
      s = start[e.action];
      t = end[e.action];
      actionEvent[e.action] = index;
    } else if (e.range) {
      s = e.range.s;
      t = e.range.e;
      rangeEvent[e.range.id] = index;
    }
    return {
      index,
      queueRow: e.q,
      frame: e.f,
      functionName: e.fn,
      callType: e.callType,
      marker: e.marker,
      action: e.action,
      range: e.range ? e.range.id : null,
      startNs: s,
      endNs: t,
    };
  });
  return { ranges, rangeNames, apiEvents, actionEvent, rangeEvent };
}

export function packRanges(ranges: QueueRange[], rangeNames: string[]): ArrayBuffer {
  const idx = new Map(rangeNames.map((nm, i) => [nm, i]));
  const buf = new ArrayBuffer(ranges.length * RANGE_RECORD_BYTES);
  const dv = new DataView(buf);
  ranges.forEach((r, i) => {
    const o = i * RANGE_RECORD_BYTES;
    dv.setFloat64(o, r.startNs, true);
    dv.setFloat64(o + 8, r.endNs, true);
    dv.setUint32(o + 16, idx.get(r.debugName ?? r.name) ?? 0, true);
    dv.setUint32(o + 20, r.frame ?? NO_FRAME, true);
    dv.setUint16(o + 24, r.queueRow, true);
    dv.setUint8(o + 26, RANGE_CODE[r.kind]);
    dv.setUint8(o + 27, r.debugName !== null ? 1 : 0);
    dv.setUint32(o + 28, r.index, true);
  });
  return buf;
}

/** Sample series for one metric: grid-aligned samples, overlap-weighted mix of the active actions + idle. */
function buildSeries(tr: MockTrace, mi: number): Float32Array {
  const I = tr.cfg.sampleIntervalNs;
  const limit = tr.meta.metricCoverageEndNs ?? tr.meta.durationNs;
  const count = Math.max(0, Math.floor(limit / I));
  const out = new Float32Array(count);
  const vals = tr.values[mi];
  const c = tr.catalog[mi];
  const R = rng(tr.cfg.seed * 31 + mi);
  const perQueue: Uint32Array[] = [];
  for (let q = 0; q < tr.detail.queues.length; q++) {
    const ids: number[] = [];
    for (let i = 0; i < tr.queue.length; i++) if (tr.queue[i] === q) ids.push(i);
    perQueue.push(Uint32Array.from(ids));
  }
  const ptr = new Uint32Array(perQueue.length);
  for (let k = 0; k < count; k++) {
    const t0 = k * I;
    const t1 = t0 + I;
    let acc = 0;
    let cover = 0;
    for (let q = 0; q < perQueue.length; q++) {
      const ids = perQueue[q];
      while (ptr[q] < ids.length && tr.end[ids[ptr[q]]] <= t0) ptr[q]++;
      for (let j = ptr[q]; j < ids.length && tr.start[ids[j]] < t1; j++) {
        const a = ids[j];
        const ov = Math.min(tr.end[a], t1) - Math.max(tr.start[a], t0);
        if (ov <= 0) continue;
        const v = vals[a];
        acc += (ov / I) * (Number.isFinite(v) ? v : c.max * 0.3);
        cover += ov / I;
      }
    }
    const idle = c.max * 0.004 * (1 + R());
    const v = (acc + Math.max(0, 1 - cover) * idle) * (1 + 0.02 * gauss(R));
    out[k] = Math.min(c.max, Math.max(0, v));
  }
  return out;
}

function packActions(tr: MockTrace): ArrayBuffer {
  const n = tr.start.length;
  const buf = new ArrayBuffer(n * ACTION_RECORD_BYTES);
  const dv = new DataView(buf);
  for (let i = 0; i < n; i++) {
    const o = i * ACTION_RECORD_BYTES;
    dv.setFloat64(o, tr.start[i], true);
    dv.setFloat64(o + 8, tr.end[i], true);
    dv.setUint32(o + 16, tr.nameIdx[i], true);
    dv.setUint32(o + 20, tr.pass[i], true);
    dv.setUint32(o + 24, tr.frame[i], true);
    dv.setUint16(o + 28, tr.queue[i], true);
    dv.setUint16(o + 30, tr.depth[i], true);
  }
  return buf;
}

// ---------------------------------------------------------------------------------------------------------
// Backend state

const DROPPED = "Some periodic sampling data was dropped. Metrics end before the trace does; raise the PM buffer or lower the bandwidth.";
const now = Date.now();
const traces = new Map<number, MockTrace>();
const pendingConfigs = new Map<number, GenConfig>();
let nextTraceId = 1;

function addConfig(cfg: GenConfig): number {
  const id = nextTraceId++;
  pendingConfigs.set(id, cfg);
  return id;
}

function getTrace(id: number): MockTrace {
  let tr = traces.get(id);
  if (!tr) {
    const cfg = pendingConfigs.get(id);
    if (!cfg) throw new Error(`trace ${id} not found`);
    tr = generate(id, cfg);
    traces.set(id, tr);
    if (cfg.analysed) {
      const bd = breakdownOf(tr);
      bd.setWindow(undefined);
      bd.valuesDone = bd.stallsDone = bd.seriesDone = true;
      bd.analysis = { ...bd.analysis, state: "done" };
      bd.syncWindows();
    }
  }
  return tr;
}

/** The trace's breakdown model (created on first use). */
function breakdownOf(tr: MockTrace): MockBreakdown {
  if (!tr.breakdown) {
    tr.breakdown = new MockBreakdown({
      seed: tr.cfg.seed,
      start: tr.start,
      end: tr.end,
      pass: tr.pass,
      frame: tr.frame,
      frames: tr.detail.frames,
      byPass: tr.byPass,
      durationNs: tr.meta.durationNs,
      coverageEndNs: tr.meta.metricCoverageEndNs,
      sampleIntervalNs: tr.cfg.sampleIntervalNs,
      passes: tr.passDefs.map((p) => ({ kind: p.kind, marker: p.marker, pipeName: p.pipeName, pipeKey: p.pipeKey })),
    });
    tr.breakdown.sass = tr.cfg.capture?.timingsPerturbed ?? false;
  }
  return tr.breakdown;
}

const mockMetrics = new Map<number, MockMetrics>();
/** Test hook: forget a trace's all-metrics state (stored coverage back to the first 10 %). */
export function mockResetMetrics(id: number): void {
  mockMetrics.delete(id);
}

/** The trace's all-metrics model (created on first use). */
function metricsOf(id: number): MockMetrics {
  let m = mockMetrics.get(id);
  if (!m) {
    const tr = getTrace(id);
    const instances: { pass: number; frame: number; start: number; end: number }[] = [];
    for (let i = 0; i < tr.start.length; i++) if (tr.frame[i] !== NO_FRAME) instances.push({ pass: tr.pass[i], frame: tr.frame[i], start: tr.start[i], end: tr.end[i] });
    m = new MockMetrics(
      { name: tr.meta.name, durationNs: tr.meta.durationNs, frames: tr.detail.frames, instances },
      { emit: emit as never, nextJobId: () => nextJobId++, speed: () => jobSpeed },
    );
    mockMetrics.set(id, m);
  }
  return m;
}

/** Meta with the current analysis state. */
function metaOf(tr: MockTrace): TraceMeta {
  return { ...tr.meta, warnings: [...tr.meta.warnings], analysis: tr.breakdown ? { ...tr.breakdown.analysis } : { state: "none", frames: 0, windowStartNs: null, windowEndNs: null } };
}

/** Test hook: the breakdown model of a trace. */
export function mockBreakdown(id: number): MockBreakdown {
  return breakdownOf(getTrace(id));
}

/** Last selection pushed with set_mcp_selection (test hook). */
export let mockMcpSelection: unknown = undefined;

addConfig({
  seed: 11,
  name: "vk_order_independent_transparency",
  path: "C:/traces/vk_order_independent_transparency.ngfx-gputrace",
  appName: "vk_order_independent_transparency.exe",
  frames: 300,
  queues: 2,
  markers: true,
  frameSource: "api",
  periodNs: 6_944_444,
  foreign: true,
  coverageFrac: 0.45,
  metricNames: MOCK_METRIC_NAMES,
  pmBandwidthMb: 16000,
  sampleIntervalNs: 6086,
  warnings: [DROPPED],
  importedAtMs: now - 3_600_000,
  analysed: true,
});
addConfig({
  seed: 27,
  name: "long16000",
  path: "C:/traces/long16000.ngfx-gputrace",
  appName: "rt_scene.exe",
  frames: 300,
  queues: 1,
  markers: false,
  frameSource: "period",
  periodNs: null,
  foreign: false,
  coverageFrac: 0.45,
  metricNames: MOCK_METRIC_NAMES,
  pmBandwidthMb: 16000,
  sampleIntervalNs: 6086,
  warnings: [DROPPED, "84 samples merged because their time ranges overlapped."],
  importedAtMs: now - 86_400_000,
});

let settings: Settings = {
  ngfxMcpExe: null,
  storePath: "C:/Users/me/AppData/Roaming/com.hodr.profiler/profiles.duckdb",
  traceOutputDir: "C:/Users/me/AppData/Roaming/com.hodr.profiler/traces",
  mcpServer: true,
  sourceRepo: "C:/src/engine",
  autoTriage: false,
  claudePath: null,
  agentModel: null,
  agentMaxBudgetUsd: 1.0,
};

/** The mock agent's view of a mock trace. */
function agentTrace(id: number): MockAgentTrace {
  const tr = getTrace(id);
  return {
    id,
    durationNs: tr.meta.durationNs,
    frames: tr.detail.frames,
    passLabel: (k) => tr.detail.passes.find((p) => p.key === k)?.label ?? null,
    heaviestPass: () => {
      let best = tr.detail.passes[0]?.key ?? 0;
      let bestDur = -1;
      for (const [k, ids] of tr.byPass) {
        let sum = 0;
        for (const a of ids) sum += tr.end[a] - tr.start[a];
        const per = sum / Math.max(1, ids.length);
        if (per > bestDur) {
          bestDur = per;
          best = k;
        }
      }
      return best;
    },
    idleGap: () => {
      // largest gap between consecutive actions (any queue) in frames 1..2
      const f = tr.detail.frames;
      if (f.length < 3) return null;
      const lo = f[1].startNs;
      const hi = f[2].endNs;
      const iv: [number, number][] = [];
      for (let a = 0; a < tr.start.length; a++) if (tr.end[a] > lo && tr.start[a] < hi) iv.push([tr.start[a], tr.end[a]]);
      iv.sort((x, y) => x[0] - y[0]);
      let best: [number, number] | null = null;
      let end = iv.length ? iv[0][1] : lo;
      for (const [s0, e0] of iv) {
        if (s0 > end && (!best || s0 - end > best[1] - best[0])) best = [end, s0];
        end = Math.max(end, e0);
      }
      return best;
    },
  };
}

// ---------------------------------------------------------------------------------------------------------
// Commands

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));
const latency = (base: number, jitter: number) => sleep(base + Math.random() * jitter);

function metricIdx(tr: MockTrace, key: MetricKey | null | undefined): number {
  if (!key) return -1;
  return tr.detail.metrics.findIndex((m) => m.key.metricIndex === key.metricIndex && m.key.subIndex === key.subIndex);
}

/** windowStartNs / windowEndNs of a pass-scoped command (a precise time selection), or null. */
function windowArg(args: Record<string, unknown>): [number, number] | null {
  const a = num(args.windowStartNs);
  const b = num(args.windowEndNs);
  return a !== undefined && b !== undefined && b > a ? [a, b] : null;
}

/** The backend's window rule: an action counts when it overlaps [t0, t1) (end > t0 and start < t1). */
function inWin(tr: { start: ArrayLike<number>; end: ArrayLike<number> }, a: number, w: [number, number] | null | undefined): boolean {
  return !w || (tr.end[a] > w[0] && tr.start[a] < w[1]);
}

function inRange(f: number, a: number | undefined, b: number | undefined): boolean {
  if (a === undefined && b === undefined) return true;
  if (f === NO_FRAME) return false;
  return (a === undefined || f >= a) && (b === undefined || f <= b);
}

export function seriesEnvelope(tr: MockTrace, key: MetricKey, t0: number, t1: number, buckets: number): SeriesEnvelope {
  const mi = metricIdx(tr, key);
  if (mi < 0) throw new Error(`metric ${key.metricIndex}:${key.subIndex} not in trace ${tr.meta.id}`);
  let s = tr.series[mi];
  if (!s) s = tr.series[mi] = buildSeries(tr, mi);
  const I = tr.cfg.sampleIntervalNs;
  const nb = Math.max(1, Math.min(20000, Math.floor(buckets)));
  const w = (t1 - t0) / nb;
  const env: SeriesEnvelope = { key: { ...key }, t: [], min: [], max: [], mean: [] };
  if (!(w > 0)) return env;
  for (let b = 0; b < nb; b++) {
    const b0 = t0 + b * w;
    const k0 = Math.max(0, Math.floor(b0 / I));
    const k1 = Math.min(s.length, Math.ceil((b0 + w) / I));
    if (k0 >= k1) continue;
    let mn = Infinity;
    let mx = -Infinity;
    let sum = 0;
    for (let k = k0; k < k1; k++) {
      const v = s[k];
      if (v < mn) mn = v;
      if (v > mx) mx = v;
      sum += v;
    }
    env.t.push(b0);
    env.min.push(mn);
    env.max.push(mx);
    env.mean.push(sum / (k1 - k0));
  }
  return env;
}

export function passStats(tr: MockTrace, frameStart: number | undefined, frameEnd: number | undefined, keys: MetricKey[], win: [number, number] | null = null): PassStats[] {
  const mis = keys.map((k) => metricIdx(tr, k));
  const out: PassStats[] = [];
  for (const p of tr.detail.passes) {
    const ids = tr.byPass.get(p.key);
    if (!ids) continue;
    const durs: number[] = [];
    const sel: number[] = [];
    for (const a of ids) {
      if (!inRange(tr.frame[a], frameStart, frameEnd) || (win && (tr.frame[a] === NO_FRAME || !inWin(tr, a, win)))) continue;
      sel.push(a);
      durs.push(tr.end[a] - tr.start[a]);
    }
    const d = computeStats(durs);
    if (!d) continue;
    out.push({
      pass: { ...p },
      durationNs: d,
      metrics: keys.map((k, j) => {
        const mi = mis[j];
        if (mi < 0) return [{ ...k }, null];
        const v = tr.values[mi];
        return [{ ...k }, computeStats(sel.map((a) => (Number.isFinite(v[a]) ? v[a] : null)))];
      }),
    });
  }
  return out;
}

export function passFrames(tr: MockTrace, passKey: number, key: MetricKey | null | undefined, frameStart?: number, frameEnd?: number, win: [number, number] | null = null): PassFrameValue[] {
  const ids = tr.byPass.get(passKey);
  if (!ids) return [];
  const mi = metricIdx(tr, key);
  const out: PassFrameValue[] = [];
  for (const a of ids) {
    if (!inRange(tr.frame[a], frameStart, frameEnd) || (win && (tr.frame[a] === NO_FRAME || !inWin(tr, a, win)))) continue;
    const v = mi >= 0 ? tr.values[mi][a] : NaN;
    out.push({
      frame: tr.frame[a],
      actionId: a,
      durationNs: tr.end[a] - tr.start[a],
      value: Number.isFinite(v) ? v : null,
    });
  }
  out.sort((x, y) => x.frame - y.frame || x.actionId - y.actionId);
  return out;
}

/** Test hook: the generated trace (forces generation). */
export function mockTrace(id: number): MockTrace {
  return getTrace(id);
}

/** Test hook: per-action value columns for a trace (NaN = null). */
export function mockActionColumns(id: number): Pick<MockTrace, "start" | "end" | "pass" | "frame" | "values" | "byPass"> {
  return getTrace(id);
}

export function mockActions(id: number): Action[] {
  const tr = getTrace(id);
  const out: Action[] = [];
  // The bind_pipeline call before the action's call (same queue, same submit) names its pipeline range.
  const pipeOf = (i: number): number | null => {
    for (let k = tr.actionEvent[i] - 1; k >= 0; k--) {
      const ev = tr.apiEvents[k];
      if (ev.queueRow !== tr.queue[i] || ev.callType === "submit") return null;
      if (ev.callType === "bind_pipeline") {
        const r = ev.range === null ? null : tr.ranges[ev.range];
        return r && r.startNs <= tr.start[i] && r.endNs >= tr.start[i] ? r.id : null;
      }
    }
    return null;
  };
  for (let i = 0; i < tr.start.length; i++) {
    const label = tr.detail.actionNames[tr.nameIdx[i]];
    const base = label.includes(" · ") ? label.slice(label.lastIndexOf(" · ") + 3) : label;
    out.push({
      id: i,
      queueRow: tr.queue[i],
      queueRangeIndex: i,
      frame: tr.frame[i] === NO_FRAME ? null : tr.frame[i],
      name: `${base} (${4 + tr.pass[i] * 3})`,
      baseName: base,
      startNs: tr.start[i],
      endNs: tr.end[i],
      passKey: tr.pass[i],
      marker: null,
      pipeline: pipeOf(i),
      label,
    });
  }
  return out;
}

/** Test hook: queue ranges and API events of a trace. */
export function mockApiModel(id: number): Pick<MockTrace, "ranges" | "apiEvents" | "actionEvent" | "rangeEvent"> {
  return getTrace(id);
}

type Args = Record<string, unknown>;
const num = (v: unknown): number | undefined => (typeof v === "number" && Number.isFinite(v) ? v : undefined);

export async function mockInvoke(cmd: string, args: Args = {}): Promise<unknown> {
  switch (cmd) {
    case "list_traces": {
      await latency(3, 4);
      const ids = [...pendingConfigs.keys()];
      return ids.map((id) => metaOf(getTrace(id)));
    }
    case "get_trace_detail": {
      const tr = getTrace(Number(args.traceId));
      await latency(12, 10);
      return { ...structuredClone(tr.detail), meta: metaOf(tr) };
    }
    case "get_actions_packed": {
      const tr = getTrace(Number(args.traceId));
      await latency(15, 15);
      if (!tr.packed) tr.packed = packActions(tr);
      return tr.packed.slice(0);
    }
    case "get_ranges_packed": {
      const tr = getTrace(Number(args.traceId));
      await latency(4, 6);
      if (!tr.rangesPacked) tr.rangesPacked = packRanges(tr.ranges, tr.detail.rangeNames);
      return tr.rangesPacked.slice(0);
    }
    case "get_api_events": {
      const tr = getTrace(Number(args.traceId));
      await latency(3, 6);
      const total = tr.apiEvents.length;
      const offset = Math.max(0, Math.min(total, Math.floor(num(args.offset) ?? 0)));
      const limit = Math.max(0, Math.min(5000, Math.floor(num(args.limit) ?? 500)));
      const page: ApiEventPage = { total, offset, events: tr.apiEvents.slice(offset, offset + limit).map((e) => ({ ...e })) };
      return page;
    }
    case "find_api_event": {
      const tr = getTrace(Number(args.traceId));
      await latency(1, 3);
      const a = num(args.actionId);
      const r = num(args.rangeId);
      let i = -1;
      if (a !== undefined) i = a >= 0 && a < tr.actionEvent.length ? tr.actionEvent[a] : -1;
      else if (r !== undefined) i = r >= 0 && r < tr.rangeEvent.length ? tr.rangeEvent[r] : -1;
      return i >= 0 ? i : null;
    }
    case "get_series": {
      const tr = getTrace(Number(args.traceId));
      await latency(5, 12);
      return seriesEnvelope(tr, args.key as MetricKey, Number(args.t0), Number(args.t1), Number(args.buckets));
    }
    case "get_pass_stats": {
      const tr = getTrace(Number(args.traceId));
      await latency(12, 25);
      return passStats(tr, num(args.frameStart), num(args.frameEnd), (args.keys as MetricKey[]) ?? [], windowArg(args));
    }
    case "get_pass_frames": {
      const tr = getTrace(Number(args.traceId));
      await latency(4, 8);
      return passFrames(tr, Number(args.passKey), args.key as MetricKey | null | undefined, num(args.frameStart), num(args.frameEnd), windowArg(args));
    }
    case "import_trace":
      await latency(2, 3);
      return enqueueImport(String(args.path ?? ""), (args.options as ImportOptions) ?? defaultOptions());
    case "collect_trace":
      await latency(2, 3);
      return enqueueCollect(args.request as CollectRequest, (args.options as ImportOptions) ?? defaultOptions());
    case "cancel_job": {
      await latency(1, 2);
      const id = Number(args.jobId);
      for (const m of mockMetrics.values()) if (m.cancel(id)) return null;
      if (running && running.id === id) running.cancelled = true;
      const qi = queue.findIndex((j) => j.id === id);
      if (qi >= 0) {
        queue.splice(qi, 1);
        emit("job-done", { jobId: id, traceId: null, error: null, cancelled: true });
      }
      return null;
    }
    case "delete_trace": {
      await latency(5, 10);
      const id = Number(args.traceId);
      if (!pendingConfigs.has(id)) throw new Error(`trace ${id} not found`);
      pendingConfigs.delete(id);
      traces.delete(id);
      return null;
    }
    case "analyze_trace": {
      const tr = getTrace(Number(args.traceId));
      await latency(2, 3);
      const t0 = num(args.t0Ns);
      const t1 = num(args.t1Ns);
      const f0 = num(args.frameStart);
      const f1 = num(args.frameEnd);
      if (t0 !== undefined || t1 !== undefined || f0 !== undefined || f1 !== undefined) {
        const fr = tr.detail.frames;
        let a = t0 ?? 0;
        let b = t1 ?? tr.detail.meta.durationNs;
        if (f0 !== undefined || f1 !== undefined) {
          const fa = fr[Math.max(0, f0 ?? 0)];
          const fb = fr[Math.min(fr.length - 1, f1 ?? fr.length - 1)];
          if (!fa || !fb) throw new Error("analyze_trace: no frame in that range");
          a = Math.max(a, fa.startNs);
          b = Math.min(b, fb.endNs);
        }
        if (!(b > a)) throw new Error("analyze_trace: empty window");
        return enqueueAnalyzeWindow(tr.meta.id, a, b);
      }
      return enqueueAnalyze(tr.meta.id, num(args.frames));
    }
    case "estimate_analysis": {
      const tr = getTrace(Number(args.traceId));
      await latency(1, 3);
      return mockEstimate(tr, Number(args.t0Ns), Number(args.t1Ns), num(args.budgetMs));
    }
    case "get_categories":
      await latency(1, 2);
      return structuredClone(MOCK_CATEGORIES);
    case "get_stall_types": {
      const tr = getTrace(Number(args.traceId));
      await latency(1, 3);
      return tr.breakdown?.stallsDone || tr.breakdown?.analysis.state === "done" ? structuredClone(MOCK_STALL_TYPES) : [];
    }
    case "get_stall_scale": {
      const tr = getTrace(Number(args.traceId));
      await latency(1, 2);
      return breakdownOf(tr).stallScale();
    }
    case "get_range_stall_cycles": {
      const tr = getTrace(Number(args.traceId));
      await latency(3, 6);
      return breakdownOf(tr).rangeStallCycles(Number(args.t0Ns), Number(args.t1Ns));
    }
    case "get_memory_analysis": {
      const tr = getTrace(Number(args.traceId));
      await latency(5, 12);
      const passKey = num(args.passKey) ?? null;
      const f0 = num(args.frameStart) ?? null;
      const f1 = num(args.frameEnd) ?? null;
      const frames = tr.detail.frames;
      const w = windowArg(args);
      const t0 = passKey !== null ? (w ? w[0] : (frames[f0 ?? 0]?.startNs ?? 0)) : Number(args.t0Ns);
      const t1 = passKey !== null ? (w ? w[1] : (frames[f1 ?? frames.length - 1]?.endNs ?? t0 + 1)) : Number(args.t1Ns);
      if (!(t1 > t0)) throw new Error("empty time range");
      return mockMemoryAnalysis(passKey ?? Math.round(t0 / 1000), { passKey, frameStart: f0, frameEnd: f1, t0Ns: t0, t1Ns: t1 });
    }
    case "get_atomics_analysis": {
      const tr = getTrace(Number(args.traceId));
      await latency(4, 10);
      const passKey = num(args.passKey) ?? null;
      const f0 = num(args.frameStart) ?? null;
      const f1 = num(args.frameEnd) ?? null;
      const frames = tr.detail.frames;
      const w = windowArg(args);
      const t0 = passKey !== null ? (w ? w[0] : (frames[f0 ?? 0]?.startNs ?? 0)) : Number(args.t0Ns);
      const t1 = passKey !== null ? (w ? w[1] : (frames[f1 ?? frames.length - 1]?.endNs ?? t0 + 1)) : Number(args.t1Ns);
      if (!(t1 > t0)) throw new Error("empty time range");
      const scope = { kind: passKey !== null ? "pass" : "range", passKey, frameStart: f0, frameEnd: f1, t0Ns: t0, t1Ns: t1, instances: 1, durationNs: passKey !== null ? (t1 - t0) / 20 : t1 - t0, storedPct: 100, samples: Math.round((t1 - t0) / 6100) };
      // the range has the traffic of its passes: atomics whenever it covers a frame
      return mockAtomicsAnalysis(passKey ?? (t1 - t0 > 1e6 ? 3 : 1), scope);
    }
    case "get_gpu_activity": {
      const tr = getTrace(Number(args.traceId));
      await latency(8, 20);
      if (!tr.gpuActivity) {
        const subs: [number, number, number][] = tr.ranges.filter((r) => r.kind === "submit").map((r) => [r.id, r.startNs, r.endNs]);
        tr.gpuActivity = mockGpuActivity(tr.start, tr.end, subs);
      }
      return tr.gpuActivity;
    }
    case "get_pass_breakdown": {
      const tr = getTrace(Number(args.traceId));
      await latency(6, 10);
      const ss = num(args.sliceStart);
      const se = num(args.sliceEnd);
      return breakdownOf(tr).passBreakdown(Number(args.passKey), num(args.frameStart), num(args.frameEnd), windowArg(args), ss !== undefined && se !== undefined ? [ss, se] : null);
    }
    case "get_action_stalls": {
      const tr = getTrace(Number(args.traceId));
      await latency(1, 3);
      return breakdownOf(tr).actionStalls(Number(args.actionId));
    }
    case "get_occupancy_shaders": {
      const tr = getTrace(Number(args.traceId));
      await latency(1, 3);
      return breakdownOf(tr).occupancyShaders();
    }
    case "get_shader_breakdown": {
      const tr = getTrace(Number(args.traceId));
      await latency(4, 8);
      return breakdownOf(tr).shaderBreakdown(Number(args.shaderIndex), num(args.frameStart), num(args.frameEnd), windowArg(args));
    }
    case "open_source_location": {
      await latency(1, 2);
      return null;
    }
    case "get_shader_lines": {
      const tr = getTrace(Number(args.traceId));
      await latency(2, 4);
      const sort = (args.sort as ShaderLineSort | undefined) ?? "samples";
      return breakdownOf(tr).shaderLines(Number(args.shaderIndex), sort, num(args.offset) ?? 0, Math.min(5000, num(args.limit) ?? 2000));
    }
    case "get_action_stall_bars": {
      const tr = getTrace(Number(args.traceId));
      await latency(5, 8);
      return breakdownOf(tr).stallBars();
    }
    case "get_stall_colors": {
      const tr = getTrace(Number(args.traceId));
      await latency(2, 4);
      return breakdownOf(tr).stallColors();
    }
    case "get_category_lanes": {
      const tr = getTrace(Number(args.traceId));
      await latency(3, 8);
      const source = args.source === "samples" ? "samples" : "action";
      return breakdownOf(tr).categoryLanes(String(args.category), Number(args.t0), Number(args.t1), Number(args.buckets), source);
    }
    // ---- all GPU metrics (roadmap item 4)
    case "get_metric_views":
      await latency(2, 3);
      return metricsOf(Number(args.traceId)).views();
    case "get_metric_catalog":
      await latency(2, 3);
      return metricsOf(Number(args.traceId)).catalog();
    case "get_metric_load_status":
      await latency(1, 2);
      return metricsOf(Number(args.traceId)).status();
    case "get_metric_lanes":
      await latency(3, 6);
      return metricsOf(Number(args.traceId)).lanes(args.lanes as LaneSpec[], Number(args.t0), Number(args.t1), Number(args.buckets));
    case "get_metric_pass_stats": {
      await latency(4, 6);
      const fs = num(args.frameStart);
      const fe = num(args.frameEnd);
      const frames: [number, number] | null = fs === undefined && fe === undefined ? null : [fs ?? 0, fe ?? Number.MAX_SAFE_INTEGER];
      return metricsOf(Number(args.traceId)).passStats(frames, args.lanes as LaneSpec[], windowArg(args));
    }
    case "get_metric_pass_frames": {
      await latency(4, 8);
      const tr = getTrace(Number(args.traceId));
      const mm = metricsOf(Number(args.traceId));
      const lane = args.lane as LaneSpec;
      const byFrame = new Map<number, PassFrameValue>();
      for (const a of tr.byPass.get(Number(args.passKey)) ?? []) {
        const f = tr.frame[a];
        if (f === NO_FRAME || !inRange(f, num(args.frameStart), num(args.frameEnd)) || !inWin(tr, a, windowArg(args))) continue;
        const v = mm.instanceValue(lane, tr.start[a], tr.end[a]);
        const row = byFrame.get(f);
        if (!row) byFrame.set(f, { frame: f, actionId: a, durationNs: tr.end[a] - tr.start[a], value: v });
        else {
          row.durationNs += tr.end[a] - tr.start[a];
          row.value = row.value === null || v === null ? null : lane.scale !== "none" || args.sum ? row.value + v : (row.value + v) / 2;
        }
      }
      return [...byFrame.values()].sort((x, y) => x.frame - y.frame);
    }
    case "request_metric_window":
      await latency(1, 2);
      return metricsOf(Number(args.traceId)).requestWindow(args.metrics as number[], Number(args.t0), Number(args.t1));
    case "set_metric_focus":
      return null;
    case "request_metric_buckets":
      await latency(1, 2);
      return metricsOf(Number(args.traceId)).requestBuckets(args.lanes as LaneSpec[]);
    case "request_exact_values":
      // the mock's values are its own synthetic ones: nothing to fetch
      await latency(1, 2);
      return 0;
    case "load_metric_samples":
      await latency(1, 2);
      return metricsOf(Number(args.traceId)).requestWindow(args.metrics as number[], 0, getTrace(Number(args.traceId)).detail.meta.durationNs);
    case "load_all_metrics":
      await latency(1, 2);
      return metricsOf(Number(args.traceId)).loadAll(Number(args.traceId));
    case "set_mcp_selection":
      mockMcpSelection = args.selection ?? null;
      return null;
    case "get_settings":
      await latency(1, 2);
      return { ...settings };
    case "set_settings": {
      await latency(2, 3);
      const next = { ...(args.settings as Settings) };
      const b = next.agentMaxBudgetUsd;
      if (b !== undefined && !(b > 0 && b <= 100)) throw new Error("agentMaxBudgetUsd must be in (0, 100].");
      settings = next;
      return { ...settings };
    }
    // ---- agent runner
    case "agent_status":
      await latency(250, 300);
      return mockAgentStatus();
    case "agent_login":
      await latency(5, 10);
      mockAgentLogin();
      return null;
    case "agent_run": {
      await latency(5, 10);
      const req = args.request as AgentRunRequest;
      return mockAgentRun(req, agentTrace(Number(req?.traceId)), agentEmit);
    }
    case "agent_cancel":
      mockAgentCancel(String(args.runId), agentEmit);
      return null;
    case "list_insights":
      await latency(2, 4);
      return mockListInsights(agentTrace(Number(args.traceId)));
    case "delete_insight": {
      await latency(2, 4);
      const traceId = mockDeleteInsight(Number(args.id));
      agentEmit("insights-changed", { traceId });
      return null;
    }
    case "list_agent_runs":
      await latency(2, 4);
      return mockListAgentRuns(Number(args.traceId));
    case "get_agent_run_events":
      await latency(3, 6);
      return mockAgentRunEvents(String(args.runId));
    case "ensure_trace_screenshots":
    case "get_trace_screenshot":
    case "show_trace_in_folder":
      return mockScreenshotCommand(cmd, args);
    default:
      throw new Error(`mock backend: unknown command "${cmd}"`);
  }
}

// ---------------------------------------------------------------------------------------------------------
// Events and jobs

type EventName = "job-progress" | "job-done" | "agent-event" | "insights-changed";
type Listener = (payload: unknown) => void;
const listeners: Record<EventName, Set<Listener>> = { "job-progress": new Set(), "job-done": new Set(), "agent-event": new Set(), "insights-changed": new Set() };

function emit(ev: "job-progress", p: JobProgress): void;
function emit(ev: "job-done", p: JobDone): void;
function emit(ev: "agent-event", p: AgentEvent): void;
function emit(ev: "insights-changed", p: InsightsChanged): void;
function emit(ev: EventName, p: JobProgress | JobDone | AgentEvent | InsightsChanged): void {
  for (const l of [...listeners[ev]]) l(p);
}

/** Agent events from mockAgent.ts. */
function agentEmit(ev: "agent-event" | "insights-changed", p: AgentEvent | InsightsChanged): void {
  for (const l of [...listeners[ev]]) l(p);
}

export function mockListen(ev: EventName, cb: Listener): () => void {
  listeners[ev].add(cb);
  return () => listeners[ev].delete(cb);
}

interface MockJob {
  id: number;
  kind: "import" | "collect" | "analyze";
  label: string;
  cancelled: boolean;
  run: (job: MockJob) => Promise<number>;
  /** Analyze jobs: the trace, and the explicit window when there is one. */
  traceId?: number;
  window?: [number, number];
}

let nextJobId = 1;
const queue: MockJob[] = [];
let running: MockJob | null = null;

class Cancelled extends Error {}

function defaultOptions(): ImportOptions {
  return { metrics: [], exactValues: true, maxValueFrames: 200 };
}

/** Speed multiplier for tests (0 = as fast as timers allow). */
let jobSpeed = 1;
export function setMockJobSpeed(s: number): void {
  jobSpeed = s;
}

async function phase(job: MockJob, name: string, total: number, ms: number, msg: (done: number) => string): Promise<void> {
  const steps = Math.max(1, Math.round(ms / 110));
  for (let s = 1; s <= steps; s++) {
    await sleep((ms / steps) * jobSpeed);
    if (job.cancelled) throw new Cancelled("Cancelled");
    const done = Math.round((total * s) / steps);
    emit("job-progress", {
      jobId: job.id,
      kind: job.kind,
      label: job.label,
      phase: name,
      done,
      total,
      message: msg(done),
      ...(job.traceId !== undefined ? { traceId: job.traceId } : {}),
      ...(job.window ? { windowStartNs: job.window[0], windowEndNs: job.window[1] } : {}),
    });
  }
}

async function pump(): Promise<void> {
  if (running || queue.length === 0) return;
  const job = queue.shift() as MockJob;
  running = job;
  try {
    const traceId = await job.run(job);
    emit("job-done", { jobId: job.id, traceId, error: null, cancelled: false });
    // like the real job runner: every import / collect is followed by an analysis of the new trace
    if (job.kind !== "analyze" && pendingConfigs.has(traceId)) enqueueAnalyze(traceId, undefined);
  } catch (e) {
    if (e instanceof Cancelled) emit("job-done", { jobId: job.id, traceId: null, error: null, cancelled: true });
    else emit("job-done", { jobId: job.id, traceId: null, error: e instanceof Error ? e.message : String(e), cancelled: false });
  } finally {
    running = null;
    void pump();
  }
}

function enqueue(kind: MockJob["kind"], label: string, run: MockJob["run"]): number {
  const job: MockJob = { id: nextJobId++, kind, label, cancelled: false, run };
  queue.push(job);
  if (running) {
    const id = job.id;
    setTimeout(
      () => emit("job-progress", { jobId: id, kind, label, phase: "queued", done: 0, total: 0, message: "Waiting for the running job" }),
      0,
    );
  }
  setTimeout(() => void pump(), 0);
  return job.id;
}

function fileName(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

function stem(path: string): string {
  const base = path.split(/[\\/]/).pop() ?? path;
  const dot = base.lastIndexOf(".");
  return dot > 0 ? base.slice(0, dot) : base;
}

async function importSteps(job: MockJob, path: string, opts: ImportOptions, extra: Partial<GenConfig>): Promise<number> {
  await phase(job, "open", 1, 500, () => `Opening ${stem(path)}`);
  if (!/\.ngfx-gputrace$/i.test(path) || /fail|missing/i.test(path)) {
    throw new Error(`gpu_trace.open_trace failed (error_code: file_not_found): ${path}`);
  }
  const metricNames = opts.metrics.length ? CATALOG.filter((c) => opts.metrics.includes(c.name)).map((c) => c.name) : MOCK_METRIC_NAMES.slice(0, 7);
  const cfg: GenConfig = {
    seed: 100 + job.id * 7,
    name: stem(path),
    path,
    appName: `${stem(path)}.exe`,
    frames: 300,
    queues: job.id % 2 === 0 ? 1 : 2,
    markers: job.id % 2 === 1,
    frameSource: job.id % 2 === 1 ? "api" : "period",
    periodNs: job.id % 2 === 1 ? 8_333_333 : null,
    foreign: true,
    coverageFrac: 0.45,
    metricNames,
    pmBandwidthMb: 16000,
    sampleIntervalNs: 6086,
    warnings: [DROPPED],
    importedAtMs: Date.now(),
    ...extra,
  };
  const actionCount = 34 * cfg.frames;
  await phase(job, "timeline", actionCount, 900, (d) => `Actions ${d.toLocaleString("en-US")} / ${actionCount.toLocaleString("en-US")}`);
  await phase(job, "metrics", metricNames.length, 1300, (d) => `Series ${metricNames[Math.max(0, d - 1)] ?? ""}`);
  const vf = Math.min(opts.maxValueFrames || 200, Math.round(cfg.frames * cfg.coverageFrac));
  await phase(job, "values", vf, opts.exactValues ? 1400 : 500, (d) => `${opts.exactValues ? "Exact" : "Derived"} values: frame ${d} / ${vf}`);
  await phase(job, "stats", 1, 200, () => "Finalising");
  const id = addConfig(cfg);
  getTrace(id);
  return id;
}

/** Analysis job: open → metrics (values) → stalls → series, filling the window phase by phase. */
function enqueueAnalyze(traceId: number, frames: number | undefined): number {
  const tr = getTrace(traceId);
  const id = enqueueAnalyzeDefault(tr, traceId, frames);
  const job = queue.find((j) => j.id === id);
  if (job) job.traceId = traceId;
  return id;
}

function enqueueAnalyzeDefault(tr: MockTrace, traceId: number, frames: number | undefined): number {
  return enqueue("analyze", tr.meta.name, async (job) => {
    const bd = breakdownOf(tr);
    await phase(job, "open", 1, 250, () => `Opening ${tr.meta.name}`);
    const w = bd.setWindow(frames);
    const actions = tr.start.length;
    const nWin = Array.from({ length: actions }, (_, a) => a).filter((a) => bd.inWindow(a)).length;
    await phase(job, "metrics", nWin, 700, (d) => `Values: action ${d} / ${nWin} (${w.frames} frames)`);
    bd.valuesDone = true;
    await phase(job, "stalls", nWin, 350, (d) => `Shader profile: action ${d} / ${nWin}`);
    bd.stallsDone = true;
    await phase(job, "series", 47, 600, (d) => `Series: metric ${d} / 47`);
    bd.seriesDone = true;
    bd.analysis = { ...bd.analysis, state: "done" };
    bd.syncWindows();
    return traceId;
  });
}

/** Mock cost model: every action still missing × 57 values × 0.6 ms + its stall samples; `budgetMs` moves the end
 *  earlier (bisection) until it fits. */
function mockEstimate(tr: MockTrace, t0: number, t1: number, budgetMs?: number) {
  const bd = breakdownOf(tr);
  const cov = tr.detail.meta.metricCoverageEndNs ?? tr.detail.meta.durationNs;
  const a = Math.max(0, t0);
  const reqEnd = Math.min(cov, t1);
  const cost = (end: number) => {
    let actions = 0;
    for (let i = 0; i < tr.start.length; i++) if (tr.start[i] >= a && tr.start[i] < end && tr.end[i] <= cov && !bd.inWindow(i)) actions++;
    return { actions, ms: actions * (57 * 0.6 + 4) };
  };
  const full = cost(reqEnd);
  let end = reqEnd;
  let capped = false;
  if (budgetMs !== undefined && full.ms > budgetMs) {
    let lo = a;
    let hi = reqEnd;
    for (let k = 0; k < 30; k++) {
      const mid = (lo + hi) / 2;
      if (cost(mid).ms > budgetMs) hi = mid;
      else lo = mid;
    }
    end = lo;
    capped = true;
  }
  const c = cost(end);
  const frames = tr.detail.frames.filter((f) => f.endNs > a && f.startNs < end).length;
  return {
    t0Ns: a,
    t1Ns: end,
    requestedT1Ns: reqEnd,
    capped,
    frames,
    actions: c.actions,
    valueCalls: c.actions * 57,
    stallActions: c.actions,
    seriesSamples: 0,
    occupancySamples: 0,
    occupancySkipped: a > (bd.analysis.windowEndNs ?? 0) * 5,
    estimatedMs: c.ms,
    requestedMs: full.ms,
  };
}

/** Queue the analysis of an explicit window (a running / queued job covering it is returned instead). */
function enqueueAnalyzeWindow(traceId: number, t0: number, t1: number): number {
  for (const j of [running, ...queue]) if (j && j.kind === "analyze" && j.traceId === traceId && j.window && j.window[0] <= t0 && j.window[1] >= t1) return j.id;
  const tr = getTrace(traceId);
  const id = enqueue("analyze", tr.meta.name, async (job) => {
    const bd = breakdownOf(tr);
    await phase(job, "open", 1, 200, () => `Opening ${tr.meta.name}`);
    const w = bd.addWindow(t0, t1);
    if (!w) throw new Error("analyze_trace: the window has no metric coverage");
    const n = Array.from({ length: tr.start.length }, (_, a) => a).filter((a) => tr.start[a] >= w.startNs && tr.start[a] < w.endNs).length;
    await phase(job, "metrics", n, 600, (d) => `Values: action ${d} / ${n}`);
    bd.valuesDone = true;
    await phase(job, "stalls", n, 300, (d) => `Shader profile: action ${d} / ${n}`);
    bd.stallsDone = true;
    await phase(job, "series", 47, 400, (d) => `Series: metric ${d} / 47`);
    bd.seriesDone = true;
    w.done = true;
    bd.syncWindows();
    return traceId;
  });
  const job = queue.find((j) => j.id === id);
  if (job) {
    job.traceId = traceId;
    job.window = [t0, t1];
  }
  return id;
}

function enqueueImport(path: string, opts: ImportOptions): number {
  return enqueue("import", fileName(path), (job) => importSteps(job, path, opts, {}));
}

function enqueueCollect(req: CollectRequest, opts: ImportOptions): number {
  return enqueue("collect", fileName(req.executable ?? ""), async (job) => {
    const msgs = ["Launching application", "Waiting for trigger", "Capturing", "Writing trace"];
    await phase(job, "collect", 100, 3500, (d) => msgs[Math.min(msgs.length - 1, Math.floor(d / 26))]);
    if (!req.executable || /fail/i.test(req.executable)) {
      throw new Error("gpu_trace.launch_session failed: the application exited before the trigger (exit code 1)");
    }
    const ts = new Date().toISOString().replace(/[-:]/g, "").slice(0, 15);
    const path = `${settings.traceOutputDir}/${stem(req.executable)}_${ts}.ngfx-gputrace`;
    const timing = req.preset === "timing";
    const shaderProf = req.preset === "shaderProfiling";
    return importSteps(job, path, opts, {
      capture: {
        preset: req.preset,
        pcSamplesPerPmIntervalPerSm: shaderProf ? 2000 : null,
        pcSamplingIntervalCycles: timing ? 8192 : 2048,
        perLineSassCounters: shaderProf,
        sassCountersFound: shaderProf,
        timingsPerturbed: shaderProf,
        note: shaderProf ? "Shader profiling capture: timings perturbed (per-line SASS counters patch the shaders). Use it for instruction-level data, not for timing comparisons." : null,
      },
      frames: Math.min(300, req.limitFrames ?? req.limitSubmits ?? 300),
      pmBandwidthMb: timing ? 4000 : 16000,
      sampleIntervalNs: timing ? 24344 : 6086,
      appName: req.executable.split(/[\\/]/).pop() ?? req.executable,
      frameSource: req.limitFrames !== null ? "api" : "period",
    });
  });
}

// ---------------------------------------------------------------------------------------------------------
// Trace screenshots and "Show in folder" (mock: the first trace has one generated screenshot; reveal only logs)

const mockShots = new Map<string, ArrayBuffer>();

async function mockScreenshotPng(traceId: number, w: number, h: number): Promise<ArrayBuffer> {
  const key = `${traceId}:${w}`;
  const hit = mockShots.get(key);
  if (hit) return hit.slice(0);
  if (typeof OffscreenCanvas === "undefined") throw new Error("mock backend: no OffscreenCanvas to draw a screenshot");
  const c = new OffscreenCanvas(w, h);
  const g = c.getContext("2d");
  if (!g) throw new Error("mock backend: no 2D context");
  const grad = g.createLinearGradient(0, 0, w, h);
  grad.addColorStop(0, "#1d3557");
  grad.addColorStop(1, "#e76f51");
  g.fillStyle = grad;
  g.fillRect(0, 0, w, h);
  for (let i = 0; i < 6; i++) {
    g.fillStyle = `hsla(${i * 60}, 70%, 60%, 0.55)`;
    g.beginPath();
    g.arc(w * (0.2 + 0.12 * i), h * (0.35 + 0.08 * (i % 3)), h * 0.18, 0, Math.PI * 2);
    g.fill();
  }
  g.fillStyle = "rgba(0,0,0,0.55)";
  g.fillRect(0, 0, w, Math.max(10, h * 0.06));
  g.fillStyle = "#fff";
  g.font = `${Math.max(8, Math.round(h * 0.04))}px sans-serif`;
  g.fillText(`mock screenshot · trace ${traceId}`, 6, Math.max(9, h * 0.045));
  const buf = await (await c.convertToBlob({ type: "image/png" })).arrayBuffer();
  mockShots.set(key, buf);
  return buf.slice(0);
}

async function mockScreenshotCommand(cmd: string, args: Args): Promise<unknown> {
  const traceId = Number(args.traceId);
  const has = traceId === Math.min(...pendingConfigs.keys());
  switch (cmd) {
    case "ensure_trace_screenshots":
      await latency(4, 6);
      return has
        ? { count: 1, screenshots: [{ index: 0, width: 1600, height: 1024, byteCount: 849_676, hasThumb: true }], fileMissing: false, error: null }
        : { count: 0, screenshots: [], fileMissing: false, error: null };
    case "get_trace_screenshot":
      await latency(3, 4);
      if (!has) throw new Error(`Trace ${traceId} has no stored screenshot 0.`);
      return args.thumb ? mockScreenshotPng(traceId, 320, 205) : mockScreenshotPng(traceId, 1600, 1024);
    case "show_trace_in_folder": {
      const path = getTrace(traceId).meta.path;
      console.log(`[mock] show_trace_in_folder: would open Explorer with ${path} selected`);
      return { fileFound: true, path };
    }
  }
  return null;
}
