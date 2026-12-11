// Pure helpers of the Breakdown tab (node-testable): metric lookup, the verdict line, stall aggregation, stall /
// pipe cycle rows and their text, and the "Analyse N frames (≈ T s)" estimate.

import type {
  AnalysisState,
  BreakdownMetricStats,
  CategoryDef as BackendCategoryDef,
  LaneDef,
  PassBreakdown,
  PipeCycles,
  ShaderStalls,
  StallScale,
  StallType,
  Stats,
  TraceDetail,
} from "../api/types.ts";
import { ISSUING_METRIC } from "../api/types.ts";

/** Lane definition (label, unit, scale) per breakdown metric name, from get_categories. */
export function laneLookup(defs: readonly BackendCategoryDef[] | null | undefined): Map<string, LaneDef> {
  const m = new Map<string, LaneDef>();
  for (const d of defs ?? []) for (const l of d.lanes) if (!m.has(l.metric)) m.set(l.metric, l);
  return m;
}

/** Display unit of a breakdown metric: the lane unit, else from the catalog sub-metric name. */
export function unitOf(m: Pick<BreakdownMetricStats, "name" | "unit">, lanes: Map<string, LaneDef>): string {
  const l = lanes.get(m.name);
  if (l) return l.unit;
  const u = m.unit.toLowerCase();
  if (u.includes("%")) return "%";
  if (u.includes("cycle")) return "cycles";
  if (u.includes("warp") && !u.includes("thread")) return "warps";
  if (u.includes("thread")) return "threads";
  if (u.includes("byte")) return "bytes";
  return "";
}

/** Short label of a breakdown metric. */
export function labelOf(name: string, lanes: Map<string, LaneDef>): string {
  const l = lanes.get(name);
  if (l) return l.label;
  return name.replace(/^SM Inst\. Latency per /, "Latency ").replace(/^SM /, "").replace(/ Throughput$/, "");
}

export const med = (m: BreakdownMetricStats | undefined): number | null => (m && m.stats ? m.stats.median : null);

export function metricByName(b: PassBreakdown): Map<string, BreakdownMetricStats> {
  return new Map(b.metrics.map((m) => [m.name, m]));
}

/** Stall reasons summed over every shader: [{typeIndex, samples, pct}] by samples, largest first. */
export function totalStalls(stalls: readonly ShaderStalls[]): { typeIndex: number; samples: number; pct: number }[] {
  const by = new Map<number, number>();
  let total = 0;
  for (const s of stalls) {
    for (const r of s.reasons) by.set(r.typeIndex, (by.get(r.typeIndex) ?? 0) + r.samples);
    total += s.samples;
  }
  return [...by.entries()]
    .map(([typeIndex, samples]) => ({ typeIndex, samples, pct: total > 0 ? (samples * 100) / total : 0 }))
    .sort((a, b) => b.samples - a.samples || a.typeIndex - b.typeIndex);
}

// ---------------------------------------------------------------------------------------------------------
// Cycle counts

/** model "Stalled on Not Selected": eligible but another warp issued (not a latency stall). */
export const NOT_SELECTED_METRIC = "Stalled on Not Selected";

/** Big counts with 3 significant digits and a k / M / G / T suffix: "350 M", "4.12 G", "12.3 k", "512". */
export function fmtBig(v: number): string {
  if (!Number.isFinite(v)) return "–";
  const a = Math.abs(v);
  const sig = (x: number) => {
    const y = Math.abs(x);
    return y >= 100 ? x.toFixed(0) : y >= 10 ? x.toFixed(1) : x.toFixed(2);
  };
  if (a >= 1e12) return `${sig(v / 1e12)} T`;
  if (a >= 1e9) return `${sig(v / 1e9)} G`;
  if (a >= 1e6) return `${sig(v / 1e6)} M`;
  if (a >= 1e4) return `${sig(v / 1e3)} k`;
  return a >= 100 || a === 0 ? `${Math.round(v)}` : sig(v);
}

/** "4.12 G cycles", "2.06 M cycles per SM", "1.25 warps" (warps: no suffix). */
export function fmtCycles(v: number, unit: string): string {
  if (!Number.isFinite(v)) return "–";
  if (unit === "warps") return `${Math.abs(v) >= 10 ? v.toFixed(1) : v.toFixed(2)} warps`;
  return `${fmtBig(v)} ${unit}`;
}

/** Does this scale turn stall warps into cycles (the clock is known)? */
export const hasCycles = (s: StallScale | null | undefined): s is StallScale & { clockMhz: number } => !!s && s.clockMhz !== null;

/** Unit of elapsed SM-cycles: "SM-cycles" (GPU-wide) or "cycles per SM" (unknown SM count). */
export const smCycleUnit = (s: Pick<StallScale, "smCount"> | null | undefined): string => (s && s.smCount ? "SM-cycles" : "cycles per SM");

/** "2.06 GHz". */
export const fmtClock = (mhz: number): string => (mhz >= 1000 ? `${(mhz / 1000).toFixed(2)} GHz` : `${Math.round(mhz)} MHz`);

/** Context line: "pass: 350 M SM-cycles on 170 SMs at 2.06 GHz" / "… cycles per SM at 2.06 GHz (SM count unknown)". */
export function elapsedLine(scope: string, elapsed: number, scale: Pick<StallScale, "smCount" | "clockMhz">): string {
  const clock = scale.clockMhz !== null ? ` at ${fmtClock(scale.clockMhz)}` : "";
  if (scale.smCount) return `${scope}: ${fmtBig(elapsed)} SM-cycles on ${scale.smCount} SMs${clock}`;
  return `${scope}: ${fmtBig(elapsed)} cycles per SM${clock} (SM count unknown for this GPU)`;
}

/** Tooltip of stall cycle values. */
export const STALL_CYCLES_NOTE =
  "Stall cycles of a reason = PM \"Stalled on <reason>\" (average warps per SM in that state per cycle) × SM-cycles elapsed " +
  "(duration × SM clock) × SM count. Each stalled warp counts once per cycle (warp-cycles), so one reason can exceed the " +
  "elapsed SM-cycles and all 19 states (Issuing included) add up to the resident warps × elapsed SM-cycles. " +
  "Issuing (Selected) is the warp issuing an instruction; Not Selected is eligible but another warp issued (not a latency stall).";

/** Shown when a trace has no SM clock: analysed before the clock was read, or a GPU whose metric set has none (Jetson Thor). */
export const NO_CLOCK_NOTE =
  "Values are average warps per SM: no SM clock in this analysis. Re-run the analysis for cycle counts, unless the GPU's metric set has no clock counter (Jetson Thor).";

export interface StallRow {
  name: string;
  label: string;
  /** Median per frame (cycles in `unit`, or warps without a clock). */
  value: number;
  stats: Stats | null;
}

/**
 * The zero rule (model `shows_as_zero`): does a stall value display as 0? Cycle counts under half a cycle print as
 * 0 cycles; average warps (traces analysed before the clock) keep 2 decimals.
 */
export function showsAsZero(v: number | null | undefined, unit: string): boolean {
  if (v === null || v === undefined || !Number.isFinite(v)) return true;
  return !(v >= (unit === "warps" ? 0.005 : 0.5));
}

/** model `stall_visibility`: listed when the median per frame is not 0, apart ("non-zero in some frames only") when
 *  only the max is, hidden when 0 in every frame. */
export type StallVisibility = "shown" | "someFrames" | "hidden";
export function stallVisibility(s: Pick<Stats, "median" | "max">, unit: string): StallVisibility {
  if (!showsAsZero(s.median, unit)) return "shown";
  return showsAsZero(s.max, unit) ? "hidden" : "someFrames";
}

/** "warps" for stall metrics still in average warps (no clock), else "cycles". */
const stallUnitOf = (m: Pick<BreakdownMetricStats, "unit">): string => (/warp/i.test(m.unit) ? "warps" : "cycles");

/**
 * PM stall rows of a pass by the zero rule: every reason whose median per frame is not 0, largest first, and Issuing
 * (Selected) apart; `someFrames` = reasons whose median is 0 but some analysed frames are not (largest max first), so
 * they are not lost silently.
 */
export function stallRows(b: Pick<PassBreakdown, "metrics">, lanes: Map<string, LaneDef>): { rows: StallRow[]; issuing: StallRow | null; someFrames: StallRow[] } {
  let issuing: StallRow | null = null;
  const rows: StallRow[] = [];
  const someFrames: StallRow[] = [];
  for (const m of b.metrics) {
    if (m.group !== "stalls" || !m.stats) continue;
    const vis = stallVisibility(m.stats, stallUnitOf(m));
    if (vis === "hidden") continue;
    const r = { name: m.name, label: labelOf(m.name, lanes), value: m.stats.median, stats: m.stats };
    if (vis === "someFrames") someFrames.push(r);
    else if (m.name === ISSUING_METRIC) issuing = r;
    else rows.push(r);
  }
  rows.sort((x, y) => y.value - x.value || (y.stats?.p95 ?? 0) - (x.stats?.p95 ?? 0));
  someFrames.sort((x, y) => (y.stats?.max ?? 0) - (x.stats?.max ?? 0));
  return { rows, issuing, someFrames };
}

/** The dim line of reasons that are 0 in the median frame: "Math Throttle (max 1.20 M, p95 900 k), Dispatch (…)". */
export function someFramesText(rows: readonly StallRow[], unit: string): string {
  return rows
    .map((r) => (r.stats ? `${r.label} (max ${fmtCycles(r.stats.max, unit)}${showsAsZero(r.stats.p95, unit) ? "" : `, p95 ${fmtCycles(r.stats.p95, unit)}`})` : r.label))
    .join(", ");
}

/** "ALU 119 M of 350 M SM-cycles (34%)" (never a sum of pipes). */
export function pipeText(p: Pick<PipeCycles, "label" | "busyCycles" | "pctOfElapsed">, elapsed: number | null, unit: string): string {
  const of = elapsed !== null && elapsed > 0 ? ` of ${fmtBig(elapsed)} ${unit}` : ` ${unit}`;
  const pct = p.pctOfElapsed !== null ? ` (${Math.round(p.pctOfElapsed)}%)` : "";
  return `${p.label} ${fmtBig(p.busyCycles)}${of}${pct}`;
}

/** Collapsed "Math pipes" header: "Issue 233 M of 350 M SM-cycles, 67%". */
export function issueText(p: Pick<PipeCycles, "busyCycles" | "pctOfElapsed">, elapsed: number | null, unit: string): string {
  const of = elapsed !== null && elapsed > 0 ? ` of ${fmtBig(elapsed)} ${unit}` : ` ${unit}`;
  return `Issue ${fmtBig(p.busyCycles)}${of}${p.pctOfElapsed !== null ? `, ${Math.round(p.pctOfElapsed)}%` : ""}`;
}

/** "busiest SM unit at 84% of peak" (SM Throughput is the max over SM units, not a sum). */
export const smThroughputText = (pct: number): string => `busiest SM unit at ${Math.round(pct)}% of peak`;

/** Throughput units competing for "top unit by % of peak". */
export const UNIT_METRICS = [
  "SM Issue Stage Throughput",
  "SM ALU Pipe Throughput",
  "SM FMA Pipe Throughput",
  "SM FMAHeavy Pipe Throughput",
  "SM XU Pipe Throughput",
  "SM Uniform Pipe Active",
  "SM ALU 64-bit Pipe Throughput",
  "SM Tensor Pipe Active",
  "L1TEX Throughput",
  "L1TEX LSU Data-Stage Throughput",
  "L1TEX Texture Data-Stage Throughput",
  "VidL2 Throughput",
  "VRAM Total Bandwidth",
  "L2 Throughput",
  "GPU Reads",
  "GPU Writes",
];
const MEMORY_UNITS = new Set([
  "L1TEX Throughput", "L1TEX LSU Data-Stage Throughput", "L1TEX Texture Data-Stage Throughput", "VidL2 Throughput", "VRAM Total Bandwidth",
  "L2 Throughput", "GPU Reads", "GPU Writes",
]);
/** Thor GB10B has "CS SM Warp Occupancy" (both compute queues) instead of "Sync CS SM Warps": at most one is present. */
export const WARP_METRICS = ["Vertex/Tess/Geometry Warps", "Pixel Warps", "Sync CS SM Warps", "CS SM Warp Occupancy"];
export const WARPS_PER_SM = 48;

/** A unit at or above this % of peak makes the pass throughput bound. */
export const THROUGHPUT_BOUND_PCT = 70;
const MEMORY_STALLS = /long scoreboard|lg throttle|tex throttle|membar|drain|mio throttle/i;

export interface Verdict {
  /** e.g. "Memory latency bound". */
  title: string;
  /** e.g. ["Long Scoreboard 34% of stall cycles", "L2 60% of peak", "VRAM 12% of peak", "18/48 warps"]. */
  parts: string[];
  /** Top stall reason and its share; `basis` says of what ("of stall cycles", "of stalled warps", "of samples"). */
  topStall: { name: string; pct: number; basis: string } | null;
  topUnit: { label: string; pct: number } | null;
  warps: number | null;
}

/**
 * Verdict line: top unit by % of peak, top stall reason with its labelled share, and the occupancy hint. The stall
 * share is the reason's PM stall cycles over all stall cycles (every state but Issuing; Not Selected counts in the
 * total but is never the top reason); in warps without a clock; from shader-profiler samples without PM stalls.
 */
export function verdictOf(b: PassBreakdown, lanes: Map<string, LaneDef>, types: readonly StallType[] = b.stallTypes): Verdict {
  const byName = metricByName(b);
  const units = UNIT_METRICS.map((n) => ({ n, v: med(byName.get(n)) }))
    .filter((x): x is { n: string; v: number } => x.v !== null)
    .sort((a, c) => c.v - a.v);
  const top = units[0] ?? null;
  let topStall: Verdict["topStall"] = null;
  const pm = b.metrics.filter((m) => m.group === "stalls" && m.name !== ISSUING_METRIC && m.stats && m.stats.median > 0);
  const pmSum = pm.reduce((a, m) => a + m.stats!.median, 0);
  const best = pm.filter((m) => m.name !== NOT_SELECTED_METRIC).sort((a, c) => c.stats!.median - a.stats!.median)[0];
  if (best && pmSum > 0) {
    topStall = { name: labelOf(best.name, lanes), pct: (best.stats!.median * 100) / pmSum, basis: hasCycles(b.stallScale) ? "of stall cycles" : "of stalled warps" };
  } else {
    // no PM stall metrics: shader-profiler samples
    const stalls = totalStalls(b.stalls);
    if (stalls.length) {
      const t = types.find((x) => x.index === stalls[0].typeIndex);
      topStall = { name: t ? t.name : `type ${stalls[0].typeIndex}`, pct: stalls[0].pct, basis: "of samples" };
    }
  }
  const warpVals = WARP_METRICS.map((n) => med(byName.get(n)));
  const warps = warpVals.some((v) => v !== null) ? warpVals.reduce<number>((a, v) => a + (v ?? 0), 0) : null;

  let title: string;
  const unitPct = top ? top.v : 0;
  const memTop = top !== null && MEMORY_UNITS.has(top.n);
  if (!top && !topStall) title = "No breakdown data";
  else if (unitPct >= THROUGHPUT_BOUND_PCT) title = memTop ? "Memory throughput bound" : `${labelOf(top!.n, lanes)} throughput bound`;
  else if (topStall && MEMORY_STALLS.test(topStall.name) && topStall.pct >= 40) title = "Memory latency bound";
  else if (topStall && /math/i.test(topStall.name) && topStall.pct >= 30) title = "Math pipe bound";
  else if (topStall && /wait|short scoreboard|dispatch/i.test(topStall.name) && topStall.pct >= 30) title = "Instruction latency bound";
  else if (topStall && /barrier|membar/i.test(topStall.name) && topStall.pct >= 30) title = "Synchronisation bound";
  else if (topStall && /no instruction/i.test(topStall.name) && topStall.pct >= 30) title = "Instruction fetch bound";
  else if (topStall && /branch/i.test(topStall.name) && topStall.pct >= 30) title = "Branch bound";
  else if (warps !== null && warps < WARPS_PER_SM / 4) title = "Low occupancy";
  else title = "Mixed / latency limited";

  const parts: string[] = [];
  if (topStall) parts.push(`${topStall.name} ${Math.round(topStall.pct)}% ${topStall.basis}`);
  for (const u of units.slice(0, 2)) parts.push(`${labelOf(u.n, lanes)} ${Math.round(u.v)}% of peak`);
  if (warps !== null) parts.push(`${Math.round(warps)}/${WARPS_PER_SM} warps`);
  return { title, parts, topStall, topUnit: top ? { label: labelOf(top.n, lanes), pct: top.v } : null, warps };
}

// ---------------------------------------------------------------------------------------------------------
// Analysis estimate (mirrors ingest::analyze's window budget: actions × value metrics × 0.6 ms + samples ×
// series metrics × 0.18 ms; 57 metrics beyond the 7 imported defaults)

export const ANALYSIS_BUDGET_MS = 30_000;
const VALUE_MS = 0.6;
const SERIES_MS = 0.18;
const NEW_METRICS = 57;

/** Frames with metric coverage. */
export function coveredFrames(d: Pick<TraceDetail, "frames" | "meta">): number {
  const c = d.meta.metricCoverageEndNs;
  if (!d.frames.length) return 1;
  return c === null ? d.frames.length : Math.max(1, d.frames.filter((f) => f.startNs < c).length);
}

/** Estimated analysis time of frames [from, to) in ms. `actionsPerFrame` from the trace. */
export function estimateMs(d: Pick<TraceDetail, "frames" | "meta">, from: number, to: number): number {
  const n = Math.max(0, to - from);
  if (n === 0) return 0;
  const fr = d.frames;
  const frameNs = fr.length ? (fr[Math.min(fr.length, to) - 1].endNs - fr[Math.min(fr.length - 1, from)].startNs) / n : d.meta.durationNs;
  const actionsPerFrame = d.meta.actionCount / Math.max(1, fr.length);
  const samplesPerFrame = d.meta.sampleIntervalNs ? frameNs / d.meta.sampleIntervalNs : 0;
  return n * (actionsPerFrame * NEW_METRICS * VALUE_MS + samplesPerFrame * NEW_METRICS * SERIES_MS);
}

/** Default window: as many covered frames as fit the budget, at least 1. */
export function defaultFrames(d: Pick<TraceDetail, "frames" | "meta">): number {
  const max = coveredFrames(d);
  let n = 1;
  while (n < max && estimateMs(d, 0, n + 1) <= ANALYSIS_BUDGET_MS) n++;
  return n;
}

/** Frames to request so the frame range (or the selected action's frame) is analysed; always more than now. */
export function framesToAnalyse(d: Pick<TraceDetail, "frames" | "meta">, a: AnalysisState, range: [number, number] | null, actionFrame: number | null): number {
  const cur = a.state === "none" ? 0 : a.frames;
  let want = range ? range[1] + 1 : actionFrame !== null ? actionFrame + 1 : cur === 0 ? defaultFrames(d) : cur + 1;
  if (want <= cur) want = cur + 1;
  return Math.max(1, Math.min(coveredFrames(d), want));
}

/** "Analyse more frames": double the window (at least one more frame), within coverage. */
export function moreFrames(d: Pick<TraceDetail, "frames" | "meta">, a: AnalysisState): number {
  const cur = a.state === "none" ? 0 : a.frames;
  return Math.max(1, Math.min(coveredFrames(d), cur === 0 ? defaultFrames(d) : Math.max(cur * 2, cur + 1)));
}

/** "≈ 1.2 s" / "≈ 40 s" / "≈ 3 min". */
export function formatEstimate(ms: number): string {
  if (ms < 1000) return "< 1 s";
  if (ms < 10_000) return `≈ ${(ms / 1000).toFixed(1)} s`;
  if (ms < 120_000) return `≈ ${Math.round(ms / 1000)} s`;
  return `≈ ${Math.round(ms / 60_000)} min`;
}
