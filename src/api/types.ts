// Mirror of crates/model/src/lib.rs. Change both sides together (docs/CONTRACT.md).
// Times are ns relative to trace start.

export type TraceId = number;

export interface MetricKey {
  metricIndex: number;
  subIndex: number;
}

export interface TraceMeta {
  id: TraceId;
  path: string;
  name: string;
  importedAtMs: number;
  appName: string | null;
  gpuName: string | null;
  /** e.g. "Locked to Base". Always shown next to timings. */
  gpuClocks: string | null;
  metricSet: string | null;
  sampleIntervalNs: number | null;
  warpSamplingInterval: number | null;
  pmBandwidthMb: number | null;
  durationNs: number;
  frameCount: number;
  actionCount: number;
  /** Metrics are valid only for actions ending before this time; null = whole trace. */
  metricCoverageEndNs: number | null;
  /** "api" | "period" */
  frameSource: string;
  warnings: string[];
  /** SM breakdown analysis (feature 3), run as a separate "analyze" job after import. Older backends omit it. */
  analysis?: AnalysisState;
  /** Screenshots Nsight stored in the trace; null/missing = not read yet (`ensure_trace_screenshots` reads them). */
  screenshotCount?: number | null;
  /** Session setting "Collect Screenshot", when the trace reports it. */
  collectScreenshot?: string | null;
}

export interface Frame {
  index: number;
  startNs: number;
  endNs: number;
}

export interface Queue {
  deviceIndex: number;
  queueIndex: number;
  row: number;
  kind: string;
  name: string;
}

export interface Action {
  id: number;
  queueRow: number;
  queueRangeIndex: number;
  frame: number | null;
  name: string;
  baseName: string;
  startNs: number;
  endNs: number;
  passKey: number;
  marker: number | null;
  /** Pipeline binding (QueueRange id, kind "pipeline") the action ran under. */
  pipeline: number | null;
  /** Best display name: "<pipeline debug name> · <API call>" when named, else the API call. */
  label: string;
}

export type RangeKind = "submit" | "commandBuffer" | "pipeline" | "barrier" | "sync";
/** Kind codes used in the packed range buffer. */
export const RANGE_KIND_CODES: Record<number, RangeKind> = { 0: "submit", 1: "commandBuffer", 2: "pipeline", 3: "barrier", 4: "sync" };

export interface QueueRange {
  id: number;
  kind: RangeKind;
  queueRow: number;
  index: number;
  name: string;
  /** Object debug name when set; null for raw handles and API-call names. */
  debugName: string | null;
  startNs: number;
  endNs: number;
  frame: number | null;
}

/** One API call, in call order. Times = when its GPU work ran; rangeless calls have none. */
export interface ApiEvent {
  index: number;
  queueRow: number | null;
  frame: number | null;
  functionName: string;
  callType: string;
  marker: number | null;
  action: number | null;
  range: number | null;
  startNs: number | null;
  endNs: number | null;
}

export interface ApiEventPage {
  total: number;
  offset: number;
  events: ApiEvent[];
}

/**
 * Packed range buffer from `get_ranges_packed`, little endian, 32 bytes per range in id order:
 * f64 startNs | f64 endNs | u32 nameIndex | u32 frame (0xFFFFFFFF = none) | u16 queueRow | u8 kind code | u8 hasDebugName | u32 index
 */
export const RANGE_RECORD_BYTES = 32;

export interface Marker {
  id: number;
  queueRow: number;
  parent: number | null;
  depth: number;
  name: string;
  startNs: number;
  endNs: number;
  frame: number | null;
}

export interface PassKey {
  key: number;
  label: string;
  queueRow: number;
  orderNs: number;
}

export interface ContextRange {
  processName: string;
  pid: number | null;
  isTarget: boolean;
  startNs: number;
  endNs: number;
}

export interface MetricInfo {
  key: MetricKey;
  name: string;
  fullId: string;
  category: string;
  description: string;
  valueType: string | null;
  maxValue: number | null;
  hasSeries: boolean;
  hasValues: boolean;
}

export interface Stats {
  n: number;
  mean: number;
  median: number;
  p5: number;
  p95: number;
  min: number;
  max: number;
  /** stddev / mean */
  cv: number;
}

export interface PassStats {
  pass: PassKey;
  durationNs: Stats;
  /** Serialized from Rust Vec<(MetricKey, Option<Stats>)> as [key, stats|null] pairs. Stats of Nsight's exact
   *  per-action values; null while an instance is pending (`pending`) or when none has a value. */
  metrics: [MetricKey, Stats | null][];
  /** Per metric: instances in range without an exact value yet (0 = complete). Optional: older backends. */
  pending?: number[];
}

export interface PassFrameValue {
  frame: number;
  actionId: number;
  durationNs: number;
  /** Nsight's exact value (or the spot-checked local value of a stall metric); null = none (yet). */
  value: number | null;
  /** No exact value stored yet: fetched on demand, shown as "…" (never a sample estimate). */
  pending?: boolean;
}

export interface SeriesEnvelope {
  key: MetricKey;
  t: number[];
  min: number[];
  max: number[];
  mean: number[];
}

export interface TraceDetail {
  meta: TraceMeta;
  frames: Frame[];
  queues: Queue[];
  markers: Marker[];
  passes: PassKey[];
  contexts: ContextRange[];
  metrics: MetricInfo[];
  /** Unique action display labels; the packed action buffer refers to them by index. */
  actionNames: string[];
  /** Unique queue-range display names; the packed range buffer refers to them by index. */
  rangeNames: string[];
  apiEventCount: number;
  /** Passes whose label names the shaders they run (traces without debug names): the API-call label and where the
   *  names come from (model `PassLabelNote`). Absent / empty when no label was derived. */
  passLabelNotes?: PassLabelNote[];
  /** How the trace was captured (model::CaptureInfo); absent / null when nothing is known. */
  capture?: CaptureInfo | null;
}

/** Nsight's `sass_counters` of a shader or a line (model::SassCounters): only in shader-profiling captures. */
export interface SassCounters {
  /** Warp-level SASS instructions executed. */
  instExecuted: number;
  /** Thread-level instructions executed with the predicate on. */
  threadInstExecutedPredOn: number;
  /** Average active threads per warp (0–32), Nsight's value. */
  activeThreadsPerWarp: number;
}

/** model::CaptureInfo: the Collect preset with Nsight's effective settings, and whether the data has SASS counters. */
export interface CaptureInfo {
  preset: CollectPreset | null;
  pcSamplesPerPmIntervalPerSm: number | null;
  pcSamplingIntervalCycles: number | null;
  perLineSassCounters: boolean;
  sassCountersFound: boolean;
  timingsPerturbed: boolean;
  /** e.g. "Shader profiling capture: timings perturbed (…)". */
  note: string | null;
}

/** One line of a shader's code with data over the analysis window (model::ShaderLine). */
export interface ShaderLine {
  fileIndex: number;
  file: string;
  line: number;
  text: string | null;
  samples: number;
  pctOfShader: number;
  stalls: StallReason[];
  sass: SassCounters | null;
}

/** get_shader_lines (model::ShaderLines): every line with samples or executed instructions of one shader. */
export interface ShaderLines {
  shaderIndex: number;
  /** "source" | "intermediate" (SPIR-V / DXIL lines: no debug info in the trace). */
  sourceType: string;
  samples: number;
  sass: SassCounters | null;
  windowStartNs: number;
  windowEndNs: number;
  codeLines: number;
  /** Lines with data stored (before offset / limit). */
  total: number;
  lines: ShaderLine[];
}

/** Sort orders of get_shader_lines. */
export type ShaderLineSort = "samples" | "inst_executed" | "divergence" | "line";

/** Derived, not an Nsight value: predicated-on threads per executed warp instruction. */
export function predOnThreadsPerWarp(s: SassCounters): number | null {
  return s.instExecuted > 0 ? s.threadInstExecutedPredOn / s.instExecuted : null;
}

/** model `LABEL_SOURCE_*`: where a pass label's shader names come from. */
export const LABEL_SOURCE_PIPELINE = "pipeline";
export const LABEL_SOURCE_STALLS = "stall_samples";
export const LABEL_SOURCE_OCCUPANCY = "occupancy";

/** A pass label derived from its shaders ("#26 gather_far · vkCmdDispatch"). */
export interface PassLabelNote {
  passKey: number;
  /** The label from the API call alone ("#26 vkCmdDispatch"). */
  apiLabel: string;
  /** LABEL_SOURCE_*. */
  source: string;
  /** Display names of the shaders the label names, stage order. */
  shaders: string[];
}

/** One-line explanation of a label source (mirrors model `label_source_text`). */
export function labelSourceText(source: string): string {
  switch (source) {
    case LABEL_SOURCE_PIPELINE:
      return "the shaders of the pipeline bound for the pass (Nsight shader catalog)";
    case LABEL_SOURCE_STALLS:
      return "the shaders with shader-profiler stall samples in the pass's analysed actions (its pipeline's shaders)";
    case LABEL_SOURCE_OCCUPANCY:
      return "the dominant resident shader of the pass's stage during its actions (per-shader warp occupancy of the analysis window; PM samples are ≈ 6 µs, so neighbouring work can blend in)";
    default:
      return "the API call";
  }
}

/** One timeline-tooltip line: "name from the shader-profiler samples · API: #26 vkCmdDispatch". */
export function passLabelShortNote(note: PassLabelNote): string {
  const from = note.source === LABEL_SOURCE_PIPELINE ? "pipeline's shaders" : note.source === LABEL_SOURCE_STALLS ? "shader-profiler samples" : note.source === LABEL_SOURCE_OCCUPANCY ? "resident shader (occupancy)" : note.source;
  return `name from the ${from} · API: ${note.apiLabel}`;
}

/** Tooltip of a pass label that names its shaders; null when the label is the API call's / a debug name. */
export function passLabelTip(note: PassLabelNote | null | undefined): string | null {
  if (!note) return null;
  return (
    `Named after ${note.shaders.length === 1 ? "its shader" : "its shaders"} ${note.shaders.join(" / ")}: ${labelSourceText(note.source)}.\n` +
    `API call label: ${note.apiLabel}. The trace has no debug names (vkSetDebugUtilsObjectNameEXT / debug labels win when the app sets them).`
  );
}

/**
 * Packed action buffer from `get_actions_packed`, little endian, 32 bytes per action in id order:
 * f64 startNs | f64 endNs | u32 nameIndex | u32 passKey | u32 frame (0xFFFFFFFF = none) | u16 queueRow | u16 depth
 */
export const ACTION_RECORD_BYTES = 32;
export const NO_FRAME = 0xffffffff;

export interface ImportOptions {
  /** Metric display names; empty = backend defaults. */
  metrics: string[];
  exactValues: boolean;
  maxValueFrames: number;
}

/** model::CollectPreset. "shaderProfiling": every documented shader-profiling option (most PC samples, per-line SASS
 *  counters); timings perturbed. */
export type CollectPreset = "timing" | "metrics" | "shaderProfiling";

export interface CollectRequest {
  executable: string;
  arguments: string[];
  workingDir: string | null;
  triggerType: "frame" | "submit" | "timer";
  triggerValue: number;
  limitFrames: number | null;
  limitSubmits: number | null;
  preset: CollectPreset;
}

export interface JobProgress {
  jobId: number;
  /** "import" | "collect" | "analyze" */
  kind: string;
  label: string;
  /** import/collect: "collect", "open", "timeline", "metrics", "values", "stats"; analyze: "open", "metrics",
   *  "stalls", "series" (plus "queued" while waiting). */
  phase: string;
  done: number;
  total: number;
  message: string;
  /** Analyze jobs: the trace analysed (absent for other jobs). */
  traceId?: TraceId | null;
  /** Analyze jobs with an explicit window (analyze_trace with t0Ns/t1Ns or frameStart/frameEnd): the window
   *  [windowStartNs, windowEndNs) it analyses. Absent for the default window (its span is in
   *  AnalysisState.partial once the run starts). */
  windowStartNs?: number | null;
  windowEndNs?: number | null;
}

export interface JobDone {
  jobId: number;
  traceId: TraceId | null;
  error: string | null;
  /** True when ended by cancel_job (error is then null). */
  cancelled: boolean;
}

export interface Settings {
  ngfxMcpExe: string | null;
  storePath: string;
  traceOutputDir: string;
  /** Serve the agent's MCP tools while the app runs (applies at the next start). */
  mcpServer?: boolean;
  /** Source repository of the profiled application: the agent reads it (its working directory, read-only) and
   *  shaders are mapped to it. Empty = none set (the default): the agent works from the trace alone. */
  sourceRepo?: string;
  /** Shader include folders of the source repository (repo-relative, or absolute inside it), searched after the
   *  including file's folder when shaders are mapped to source. */
  shaderIncludeDirs?: string[];
  /** Run the agent's triage_frame after every completed analysis. */
  autoTriage?: boolean;
  /** Explicit `claude` executable; null = PATH, then ~/.local/bin. */
  claudePath?: string | null;
  /** `claude --model` (alias or full name); null = the CLI's default. */
  agentModel?: string | null;
  /** `--max-budget-usd` per run (0 < x ≤ 100). */
  agentMaxBudgetUsd?: number;
}

export const metricKeyId = (k: MetricKey): string => `${k.metricIndex}:${k.subIndex}`;

/** Metrics imported by default (mirror of model::DEFAULT_METRICS). */
export const DEFAULT_METRICS: readonly string[] = [
  "SM Throughput",
  "L1TEX Throughput",
  "VRAM Total Bandwidth",
  "SM Issue Stage Throughput",
  "CS Register Allocation (Sync)",
  "Pixel Register Allocation",
  "Active Thread Groups in SM (sync)",
];

// ---------------------------------------------------------------------------------------------------------
// Feature 3: per-pass SM breakdown. Mirror of crates/model/src/breakdown.rs (docs/FEATURE3_PASS_BREAKDOWN.md).

/** Breakdown metric groups (model::BREAKDOWN_GROUPS), in display order. */
export const BREAKDOWN_GROUPS = ["pipes", "stalls", "divergence", "memory", "occupancy"] as const;
export type BreakdownGroup = (typeof BREAKDOWN_GROUPS)[number];
/** model::CLOCK_GROUP: the SM clock ("GPC Frequency", MHz = cycles/µs), read for unit conversion only. */
export const CLOCK_GROUP = "clock";
/** model::ISSUING_METRIC: "Selected" = the warp issued (shown as Issuing, not a stall). */
export const ISSUING_METRIC = "Stalled on Selected";
/** model::SM_THROUGHPUT_METRIC: busiest SM unit's % of peak (not a sum of pipes). */
export const SM_THROUGHPUT_METRIC = "SM Throughput";
/** model::PIPES_NOTE. */
export const PIPES_NOTE =
  "Pipes run in parallel (an instruction occupies a pipe for several cycles while the scheduler issues to others), so their cycles overlap and are never added; Issue is the shared limit.";

/**
 * model::StallScale: how a trace's PM stall metrics (average warps per SM) become cycle counts
 * (get_stall_scale, PassBreakdown.stallScale). Stall cycles = warps × duration µs × clockMhz × smCount.
 */
export interface StallScale {
  /** SMs of the GPU (lookup by name); null = unknown GPU: counts are per SM. */
  smCount: number | null;
  /** Median SM clock, MHz (= cycles per µs); null = not imported (old analysis): values stay in warps. */
  clockMhz: number | null;
  /** "cycles" | "cycles per SM" | "warps". */
  cycleUnit: string;
  /** Unit of the timeline "stalls" lanes: "cycles/µs" | "cycles/µs per SM" | "warps". */
  rateUnit: string;
  /** Lane value = PM warps × rateFactor (clock × SMs; 1 without a clock). */
  rateFactor: number;
}

/** model::InstructionCount: an exact instruction count shown with a pipe (Tensor). */
export interface InstructionCount {
  label: string;
  metric: string;
  count: number;
}

/** model::PipeCycles: busy SM-cycles of the Issue stage or one math pipe. */
export interface PipeCycles {
  metric: string;
  label: string;
  /** "issued" (instructions issued at the pipe's peak rate) | "active" (counted busy cycles). */
  kind: string;
  /** % of peak / 100 × elapsed SM-cycles (a pass: median across frames). */
  busyCycles: number;
  /** busyCycles / elapsed × 100. */
  pctOfElapsed: number | null;
  /** A pass: busy cycles per frame across frames. */
  stats: Stats | null;
  ops: string;
  /** Counted busy cycles from the pipe's "Pipe Active" metric (FMA, FMAHeavy). */
  activeCycles: number | null;
  /** Lanes used per instruction of this pipe, of 32. */
  lanes: number | null;
  instructions: InstructionCount[];
}

/** model::RangeStall. */
export interface RangeStall {
  metric: string;
  label: string;
  cycles: number;
}

/** get_range_stall_cycles (model::RangeCycles): SM cycles of all work in a time range, from the PM series. */
export interface RangeCycles {
  t0Ns: number;
  t1Ns: number;
  /** Part of the range covered by the analysed stall series. */
  coveredNs: number;
  elapsedSmCycles: number | null;
  clockMhz: number | null;
  /** "series" | "median" | "none". */
  clockSource: string;
  smCount: number | null;
  perSm: boolean;
  cycleUnit: string;
  /** Stall reasons other than Selected, largest first. */
  stalls: RangeStall[];
  issuingCycles: number | null;
  issue: PipeCycles | null;
  pipes: PipeCycles[];
  smThroughputPct: number | null;
  /** Inputs over the range still loading from Nsight (the block reads "…" until 0). Optional: older backends. */
  pending?: number;
  /** Input lanes still pending (asked for with request_exact_values). */
  pendingLanes?: LaneSpec[];
}

export type AnalysisStatus = "none" | "partial" | "done";

/** TraceMeta.analysis: what the analyze job covered. Outside [windowStartNs, windowEndNs) lanes have no data. */
export interface AnalysisState {
  /** Of the last run: none, partial (running, cancelled or failed), done. */
  state: AnalysisStatus;
  /** Frames in the default window (the first `frames` frames with metric coverage). */
  frames: number;
  /** The default window (analyze_trace without an explicit window). */
  windowStartNs: number | null;
  windowEndNs: number | null;
  /** Every analysed window (the default one and the explicit ones; each run's, finished or not), merged and
   *  sorted: per-action values, stall samples and breakdown series cover these spans. Absent / [] = nothing. */
  windows?: AnalysedSpan[];
  /** Parts of `windows` no finished run covers (running, cancelled or failed): partial data, label it. */
  partial?: AnalysedSpan[];
  /** "Shaders in flight" (per-shader occupancy) is read over [0, occupancyEndNs) whatever the windows; beyond it,
   *  not read (not "no shader resident"). null / absent = not read. */
  occupancyEndNs?: number | null;
  /** Distinct spans the stored hot source lines / per-line shader data were read over (each shader's record says
   *  which one is its). */
  hotspotWindows?: AnalysedSpan[];
}

/** [startNs, endNs) in ns from the trace start (model::AnalysedSpan). */
export interface AnalysedSpan {
  startNs: number;
  endNs: number;
}

/** estimate_analysis: what analysing a window would cost (store reads only, no MCP). */
export interface AnalysisEstimate {
  /** The window estimated: clipped to the metric coverage, and to the budget when `capped`. */
  t0Ns: number;
  t1Ns: number;
  /** The end asked for (clipped to the metric coverage). */
  requestedT1Ns: number;
  /** t1Ns < requestedT1Ns: the budget moved the end earlier. */
  capped: boolean;
  /** Frames overlapping the window. */
  frames: number;
  /** Actions starting in the window (inside the metric coverage). */
  actions: number;
  /** Per-action value calls still to make. */
  valueCalls: number;
  /** Shader-work actions still without stall samples. */
  stallActions: number;
  /** Breakdown series samples still to read. */
  seriesSamples: number;
  /** Per-shader occupancy samples still to read (read from the trace start). */
  occupancySamples: number;
  /** The occupancy phase will not extend to this window ("Shaders in flight" stays unread there). */
  occupancySkipped: boolean;
  /** Estimated MCP time of the (possibly capped) window, ms. */
  estimatedMs: number;
  /** Estimated MCP time of the whole requested window, ms. */
  requestedMs: number;
}

export const NO_ANALYSIS: AnalysisState = Object.freeze({ state: "none", frames: 0, windowStartNs: null, windowEndNs: null }) as AnalysisState;

/** One lane of a backend timeline category (get_categories). */
export interface LaneDef {
  /** Breakdown metric display name. Lanes whose metric the trace lacks are all NaN. */
  metric: string;
  label: string;
  /** "%", "warps", "threads", "cycles", "bytes". */
  unit: string;
  /** Natural axis maximum; null = auto. */
  maxValue: number | null;
  /** CSS hex colour hint. */
  color: string;
  /** Shader-profiler stall type `shortName` this lane matches (use that type's colour when present). */
  stallType: string | null;
  /** Lanes with the same stack id are drawn stacked ("stalls", "bandwidth", "warps"). */
  stack: string | null;
}

/** Backend timeline category (get_categories); ids "pipes" | "stalls" | "shaders" | "stallSamples" | "memory" | "divergence" |
 *  "occupancy". */
export interface CategoryDef {
  id: string;
  label: string;
  /** Breakdown group of the lanes; null for "stallSamples" and "shaders". */
  group: string | null;
  /** In get_category_lanes lane order. */
  lanes: LaneDef[];
  /** "stallSamples": one lane per shader-profiler stall type of the trace; `lanes` is empty. */
  lanesFromStallTypes: boolean;
  /** "shaders" (Shaders in flight): one lane per shader resident in the requested range (% of the GPU's warp slots);
   *  get_category_lanes appends one u32 shader index per lane after the values (SHADER_LANE_ID_BYTES each); the
   *  shader list is get_occupancy_shaders. `lanes` is empty. Missing on older backends. */
  lanesFromShaders?: boolean;
}

/** Timeline category id of "Shaders in flight" (model::SHADERS_CATEGORY). */
export const SHADERS_CATEGORY = "shaders";
/** Bytes per lane id after the values of the "shaders" get_category_lanes buffer (model::SHADER_LANE_ID_BYTES). */
export const SHADER_LANE_ID_BYTES = 4;

/** get_occupancy_shaders (model::OccupancyShader): a shader with per-shader warp occupancy samples, shader index order. */
export interface OccupancyShader {
  shaderIndex: number;
  /** Display name (the shader catalog's, model `resolve_shader_display_names`): the entry point, e.g. "gather_far". */
  name: string;
  /** Nsight metric name with the hash, e.g. "gather_far_0xfaa5e3917b3fc3e4". */
  metricName: string;
  /** "vertex" | "fragment" | "compute" | … ("" when unknown). */
  stage: string;
  file: string;
  /** Warp slots per SM (48 on Blackwell): warps per SM = % / 100 × maxWarps. */
  maxWarps: number;
  /** Highest sample stored, % of warp slots. */
  peakPct: number;
}

/** model::ShaderInFlight: one shader's occupancy over a time range. */
export interface ShaderInFlight {
  shaderIndex: number;
  name: string;
  metricName: string;
  stage: string;
  /** Mean over the covered part of the range, % of the GPU's warp slots (0 where not resident). */
  meanPct: number;
  maxPct: number;
  meanWarps: number;
  maxWarpsPerSm: number;
  maxWarps: number;
  /** Time with a non-zero sample in the range, ns. */
  presentNs: number;
  meanPctWhilePresent: number;
}

/** One hot source line (model::HotspotLine). */
export interface HotspotLine {
  rank: number;
  file: string;
  line: number | null;
  lineText: string | null;
  samples: number;
  pctOfShader: number;
  pctOfTotal: number;
  stalls: StallReason[];
  /** Nsight SASS counters of the line (shader-profiling captures only). */
  sass?: SassCounters | null;
}

/** Hot lines of one shader over the analysis window (model::ShaderHotspots). */
export interface ShaderHotspots {
  shaderIndex: number;
  samples: number;
  totalLines: number;
  windowStartNs: number;
  windowEndNs: number;
  lines: HotspotLine[];
  /** The shader's SASS counters over the window (shader-profiling captures only). */
  sass?: SassCounters | null;
  /** Lines with data in the full per-line table (get_shader_lines); 0 when not read. */
  linesStored?: number;
}

/** get_shader_breakdown (model::ShaderBreakdown): one shader over a frame range. */
export interface ShaderBreakdown {
  shaderIndex: number;
  name: string;
  metricName: string;
  stage: string;
  file: string;
  /** Summed over the stall-analysed actions in range where it has samples; null = none. */
  stalls: ShaderStalls | null;
  actionsAnalysed: number;
  mixed: boolean;
  stallScale: StallScale;
  /** Pass keys of those actions, most samples first. */
  passes: number[];
  /** Occupancy over the frame range's span (the analysis window without a range). */
  occupancy: ShaderInFlight | null;
  spanNs: [number, number] | null;
  hotspots: ShaderHotspots | null;
}

/** Data source of get_category_lanes: per-action exact values (step lane) or the raw metric series. */
export type EnvelopeSource = "action" | "samples";

/** Shader-profiler stall reason type (get_stall_types), in type_index order. */
export interface StallType {
  index: number;
  name: string;
  shortName: string;
  /** RGBA 0..1. */
  color: [number, number, number, number];
}

export interface ShaderInfo {
  index: number;
  name: string;
  /** "vertex" | "fragment" | "compute" | … */
  stage: string;
  file: string;
  pipelines: number[];
  /** Entry point shown everywhere (model `resolve_shader_display_names`); absent before the store resolved it. */
  displayName?: string;
}

export interface StallReason {
  typeIndex: number;
  samples: number;
  /** 0–100 of the shader's samples (a share of profiler samples). */
  pct: number;
  /** Estimated cycles (unit StallScale.cycleUnit): the reason's exact PM stall cycles over the same actions × this
   *  shader's share of that reason's samples. null = no PM counterpart or no clock (show pct as "% of samples"). */
  estCycles: number | null;
}

/** Samples of one shader, summed over the actions in scope; reasons sorted by samples, largest first. */
export interface ShaderStalls {
  shaderIndex: number;
  /** Display name: the entry point ("gather_far"; "main (faa5e391)" / the file name when the entry point is generic). */
  shaderName: string;
  stage: string;
  /** Secondary text: Nsight main file, e.g. "comp.10000.spv (faa5e3917b3fc3e4)". */
  file: string;
  samples: number;
  reasons: StallReason[];
}

export interface BreakdownMetricStats {
  key: MetricKey;
  group: string;
  name: string;
  /** Catalog sub-metric name ("Throughput %", "Avg Warps", "Threads/Warp", "Cycles", "Bytes/SM", …); for the "stalls"
   *  group with a clock: StallScale.cycleUnit ("cycles" / "cycles per SM"), stats in cycles per frame. */
  unit: string;
  /** null when no analysed frame in range has a value. */
  stats: Stats | null;
}

/** get_pass_breakdown: one pass over a frame range. */
export interface PassBreakdown {
  passKey: number;
  /** One per resolved breakdown metric but the clock, BREAKDOWN_METRICS order. Stall metrics with a clock: per frame
   *  Σ over the pass's actions of warps × duration × clock × SMs (cycles). */
  metrics: BreakdownMetricStats[];
  stallScale: StallScale;
  /** SM-cycles elapsed per frame (Σ duration × clock × SMs over the actions with stall values); null without a clock. */
  elapsedCycles: Stats | null;
  /** Math pipes as busy SM-cycles (non-zero, largest first; never summed); empty without a clock. */
  pipeCycles: PipeCycles[];
  /** Issue stage busy SM-cycles: the shared limit of the pipes. */
  issueCycles: PipeCycles | null;
  /** Per shader, by samples (largest first). */
  stalls: ShaderStalls[];
  stallTypes: StallType[];
  /** Frames in range in which the pass ran inside the analysis window. */
  framesAnalysed: number;
  actionsAnalysed: number;
  /** Sum over `stalls`; < LOW_CONFIDENCE_SAMPLES = low confidence. */
  samples: number;
  /** Some action had no known pipeline: every shader active in its window was kept. */
  mixed: boolean;
  /** A precise selection cutting instances of the pass: their spans clipped to it ([t0, t1) ns). Those count with
   *  Nsight's values over the clipped span; `stalls` (profiler samples) still cover them whole. Optional: older backends. */
  clippedSpans?: [number, number][];
  /** Values over `clippedSpans` still loading from Nsight (the figures are incomplete until 0). */
  pending?: number;
  /** Lanes still pending over `clippedSpans` (asked for with request_exact_values). */
  pendingLanes?: LaneSpec[];
}

/** get_action_stalls: shader-profiler samples of one action. */
export interface ActionStalls {
  actionId: number;
  /** False when the analysis has not looked at this action (outside the window, or no shader work). */
  analysed: boolean;
  mixed: boolean;
  samples: number;
  stalls: ShaderStalls[];
  /** Scale of StallReason.estCycles (the action's own clock when it has one). */
  stallScale: StallScale;
}

/** Fewer shader-profiler samples than this: low confidence. */
export const LOW_CONFIDENCE_SAMPLES = 200;

/** get_category_lanes header: u32 laneCount | u32 bucketCount | f64 t0Ns | f64 bucketNs; then per bucket, per
 *  lane, f32 min | mean | max (NaN = no data). */
export const CATEGORY_ENVELOPE_HEADER_BYTES = 24;
/** get_action_stall_bars header: u32 typeCount | u32 recordCount. */
export const STALL_BARS_HEADER_BYTES = 8;
/** get_action_stall_bars record: u32 actionId | u32 samples | u8 flags (bit 0 mixed) | u8 0 | u16 per-mille × typeCount. */
export const stallBarRecordBytes = (typeCount: number): number => 10 + 2 * typeCount;
/** get_stall_colors: one u8 per action (top stall type index); this = none. */
export const NO_STALL = 255;
/** Backend cap on get_category_lanes buckets. */
export const MAX_CATEGORY_BUCKETS = 20000;

/** set_mcp_selection payload (crates/profile-mcp Selection): what the user is looking at; every field optional. */
export interface McpSelection {
  traceId?: TraceId | null;
  /** Inclusive frame range. */
  frameStart?: number | null;
  frameEnd?: number | null;
  /** Selected time range (ns from trace start): a precise range (timeline drag, double-clicked marker) or the selected
   *  frames' span. frameStart/frameEnd are the frames containing it. */
  t0Ns?: number | null;
  t1Ns?: number | null;
  /** True: t0Ns–t1Ns is a precise time range, not whole frames. */
  rangePrecise?: boolean | null;
  /** Visible timeline window (ns). */
  viewT0Ns?: number | null;
  viewT1Ns?: number | null;
  actionId?: number | null;
  passKey?: number | null;
  rangeId?: number | null;
  markerId?: number | null;
  /** API call position. */
  apiEvent?: number | null;
  metric?: MetricKey | null;
  /** Active panel, e.g. "Pass stats", "Breakdown". */
  view?: string | null;
}

// ---------------------------------------------------------------------------------------------------------
// Agent (docs/AGENT.md "Agent runner (phase 2)"). Mirror of crates/model/src/insight.rs and src-tauri/src/agent.rs.

export const INSIGHT_CATEGORIES = [
  "memory_latency",
  "memory_throughput",
  "shared_memory_mio",
  "alu_execution",
  "warp_sync",
  "front_end",
  "occupancy",
  "frame",
  "idle_gap",
  "sync",
] as const;
export type InsightCategory = (typeof INSIGHT_CATEGORIES)[number];
/** Least to most severe. */
export const INSIGHT_SEVERITIES = ["info", "low", "medium", "high"] as const;
export type InsightSeverity = (typeof INSIGHT_SEVERITIES)[number];
export type InsightConfidence = "low" | "medium" | "high";

/** Inclusive frame range. */
export interface FrameRangeJson {
  start: number;
  end: number;
}

export interface InsightScope {
  traceId: TraceId;
  passKey?: number;
  actionId?: number;
  frameRange?: FrameRangeJson;
  timeRange?: { t0Ns: number; t1Ns: number };
}

export type EvidenceKind = "pass_time" | "metric" | "stall" | "occupancy" | "gap";

/** One evidence row, recomputed and checked by the server. Pass / action / range / frames default to the scope. */
export interface Evidence {
  kind: EvidenceKind | string;
  /** Metric name / key (metric, occupancy) or stall type name / short name (stall). */
  metric?: string;
  passKey?: number;
  actionId?: number;
  shaderIndex?: number;
  t0Ns?: number;
  t1Ns?: number;
  frames?: FrameRangeJson;
  /** Value the agent claims, in `unit`. */
  value: number;
  unit: string;
  /** Server: the value recomputed from the store. */
  actual?: number;
  /** Server: accepted absolute deviation. */
  tolerance?: number;
}

/** Expected gain of a fix, % of the scope's GPU time (always a range). */
export interface Headroom {
  conservativePct: number;
  optimisticPct: number;
  rationale: string;
  /** Server: cap on optimisticPct (stall fraction / next limiter), when computable. */
  boundPct?: number;
}

/** Where a source reference was found: the engine repo, the trace only (embedded source / SPIR-V), or neither. */
export type SourceOrigin = "repo" | "trace" | "unresolved";

/** A source location: repo-relative path with "/" separators (origin "repo"), or a shader file of the trace. */
export interface SourceRef {
  file: string;
  line?: number;
  note: string;
  /** Checked by report_insight; absent only on insights stored before the check (shown as unresolved). */
  origin?: SourceOrigin | string;
  /** origin "trace": the line's text from the stored shader hotspot. */
  lineText?: string;
  /** origin "trace": the entry point of the shader whose file this is ("gather_far" for "comp.10000.spv (…)"). */
  shader?: string;
}

export interface Insight {
  id: number;
  runId?: string | null;
  /** Unix epoch ms. */
  createdAtMs: number;
  title: string;
  finding: string;
  category: InsightCategory | string;
  severity: InsightSeverity | string;
  scope: InsightScope;
  evidence: Evidence[];
  headroom?: Headroom;
  confidence: InsightConfidence | string;
  fixCandidates: string[];
  sourceRefs: SourceRef[];
  docCitation?: string;
}

/** agent_status. */
export interface AgentStatus {
  cliFound: boolean;
  cliPath: string | null;
  version: string | null;
  loggedIn: boolean;
  email?: string | null;
  authMethod?: string | null;
  loginInProgress: boolean;
  error?: string | null;
}

export type AgentMode = "explain_selection" | "why_slow" | "triage_frame" | "chat";

/** agent_run request. */
export interface AgentRunRequest {
  traceId: TraceId;
  mode: AgentMode;
  prompt?: string;
  passKey?: number;
  /** Resume an earlier session (follow-up). */
  sessionId?: string;
  frameStart?: number;
  frameEnd?: number;
}

export type AgentEventKind = "init" | "text" | "thinking" | "tool_use" | "tool_result" | "insight" | "done" | "error";
export type AgentErrorKind = "auth" | "cli_not_found" | "budget" | "cancelled" | "cli" | "spawn";

/** "agent-event" payload. Every run ends with exactly one "done" or "error". */
export interface AgentEvent {
  runId: string;
  /** 0, 1, 2… per run. */
  seq: number;
  /** Trace of the run (on every event of current backends). */
  traceId?: TraceId;
  /** Mode of the run (every event). */
  mode?: AgentMode | string;
  /** Pass of the run, when it has one. */
  passKey?: number;
  kind: AgentEventKind | string;
  sessionId?: string;
  /** text / thinking content; done: final answer (markdown); error: message; insight: its title; init: model. */
  text?: string;
  /** tool_use: app tools without the "mcp__hodr-profiler__" prefix, or Read / Grep / Glob. */
  toolName?: string;
  toolUseId?: string;
  toolInput?: Record<string, unknown>;
  /** tool_result text, cut at 600 chars. */
  resultPreview?: string;
  isError?: boolean;
  insight?: Insight;
  costUsd?: number;
  durationMs?: number;
  numTurns?: number;
  errorKind?: AgentErrorKind | string;
  detail?: Record<string, unknown>;
}

/** list_agent_runs: one stored run (newest first); get_agent_run_events re-parses its transcript. */
export interface AgentRunRecord {
  runId: string;
  traceId: TraceId;
  mode: AgentMode | string;
  /** The user's text (chat prompt / extra instructions). */
  prompt?: string;
  passKey?: number;
  passLabel?: string;
  frameStart?: number;
  frameEnd?: number;
  /** Resume it for a follow-up. */
  sessionId?: string;
  /** The session this run continued, if it was a follow-up. */
  resumedSession?: string;
  model?: string;
  startedAtMs: number;
  endedAtMs?: number;
  costUsd?: number;
  durationMs?: number;
  numTurns?: number;
  status: "running" | "done" | "error" | "cancelled" | "interrupted" | string;
  errorKind?: string;
  insights: number;
}

/** "insights-changed" payload. */
export interface InsightsChanged {
  traceId: TraceId;
}

// ---------------------------------------------------------------------------------------------------------
// All GPU metrics (roadmap item 4, docs/ALL_METRICS.md; model::allmetrics)

/** How a sub-metric is formed (from its counter suffix). */
export type SubKind = "perCycle" | "perTime" | "ratio" | "count" | "constant";
/** Clock domain whose elapsed cycles turn a per-cycle base into counts. */
export type ClockDomain = "gpc" | "sys" | "lts" | "dram";
/** Load state of a metric's base series. */
export type SeriesState = "pending" | "partial" | "done" | "zero" | "failed";

/** value = base × factor × cycles^cyclesExp × dur_ns^durExp (cycles of `domain` over the sample). */
export interface Derivation {
  factor: number;
  cyclesExp: number;
  durExp: number;
  domain: ClockDomain | null;
}

export interface MetricSub {
  subIndex: number;
  /** Catalog sub-metric name ("Throughput %", "Bytes", "GB/s"…). */
  name: string;
  fullId: string;
  kind: SubKind;
  /** Display unit; a % always says of what ("% of peak", "% hits", "% of warp slots"). */
  unit: string;
  /** null = not derivable from the stored base (not shown as a lane). */
  derivation: Derivation | null;
  checkError: number | null;
}

/** get_metric_catalog: one metric of the trace's catalog. */
export interface CatalogMetric {
  metricIndex: number;
  name: string;
  description: string;
  fullId: string;
  /** Home view id ("compute", "memory"…) and group id. */
  view: string;
  group: string;
  subs: MetricSub[];
  state: SeriesState;
  /** Stored fraction of the trace, 0..1. */
  loaded: number;
  zeroIsNoData: boolean;
  maxValue: number | null;
  /** Bucket aggregates of the metric are stored (zoomed-out views draw them). Optional: older backends. */
  hasBuckets?: boolean;
  /** model::MetricDataState: what is stored (the browser's state column). */
  dataState?: MetricDataState;
}

/** model::MetricDataState: nothing, bucket aggregates only, part of the samples, every sample. */
export type MetricDataState = "none" | "buckets" | "partial" | "full";

/** get_metric_load_status. state: none | running | window | queued | partial | done. */
export interface MetricLoadStatus {
  state: string;
  seriesTotal: number;
  seriesDone: number;
  samplesStored: number;
  gridSamples: number;
  jobId: number | null;
  workers: number;
  message: string;
}

/** none = as stored / derived; stall = PM stall warps → stall cycles per µs; pipe = % of peak → busy SM-cycles per µs. */
export type LaneScale = "none" | "stall" | "pipe";

export interface LaneSpec {
  metricIndex: number;
  subIndex: number;
  scale: LaneScale;
}

export interface ViewLane {
  lane: LaneSpec;
  metricName: string;
  label: string;
  unit: string;
  maxValue: number;
  color: string | null;
  /** Pass stats add up over a pass instance (counts, cycles); else a time-weighted mean. */
  sums: boolean;
  passUnit: string;
  /** Issue / math pipe lanes: the measured peak, warp instructions per cycle per SM (memcal "pipes"). */
  peakIpc?: number;
  /** Lane value × this = warp instructions per cycle per SM (with `peakIpc`). */
  ipcPerValue?: number;
}

export interface ViewGroup {
  id: string;
  label: string;
  stacked: boolean;
  lanes: ViewLane[];
  /** Lane indices shown as pass-table columns. */
  stats: number[];
}

/** get_metric_views: a layout view (Overview, Compute, …). */
export interface MetricView {
  id: string;
  label: string;
  description: string;
  groups: ViewGroup[];
}

/** get_metric_pass_stats row: one value per requested lane — stats across frames of Nsight's exact value of each
 *  instance; null while an instance is pending or when none has a value. */
export interface MetricPassStats {
  passKey: number;
  values: (Stats | null)[];
  /** Per lane: instances still without an exact value (fetched on demand; 0 = complete). Optional: older backends. */
  pending?: number[];
  /** Per lane: instances in range inside the metric coverage. */
  instances?: number[];
}

/** model::ExactGroup: lanes over the instances of these passes (in the request's frame range) and over these time
 *  ranges; tier 0 = what the selection shows, 1 = the rest on screen, 2 = the rest asked for. */
export interface ExactGroup {
  passes: number[];
  lanes: LaneSpec[];
  ranges: [number, number][];
  tier: number;
}

/** model::ExactRequest (request_exact_values): what the UI shows and lacks Nsight values for, blocks in priority
 *  order. The newest request replaces the queued work of the previous one. */
export interface ExactRequest {
  frameStart: number | null;
  frameEnd: number | null;
  /** Precise time selection [windowStartNs, windowEndNs): the groups' passes count only their instances overlapping it
   *  (and in the frames). Omitted / null = frames only. */
  windowStartNs?: number | null;
  windowEndNs?: number | null;
  groups: ExactGroup[];
}

/** What pass-scoped queries cover (get_pass_stats, get_pass_frames, get_pass_breakdown, get_shader_breakdown,
 *  get_metric_pass_stats/frames, the pass scope of get_memory_analysis / get_atomics_analysis, request_exact_values):
 *  the inclusive frames (null = all) and, for a precise time selection, the window [t0, t1) in ns: only the actions
 *  overlapping it count (whole actions: their full duration and Nsight's value over the whole action). */
export interface RangeScope {
  frames: [number, number] | null;
  window: [number, number] | null;
}

/** get_metric_lanes trailer after the category envelope: u32 count, then count × (f64 start_ns, f64 end_ns). */
export const METRIC_LANES_SPAN_BYTES = 16;
/** Then (model::pack_metric_lanes_ext, optional): f64 samples in range, u32 m, m × (f64 start, f64 end, f64 bucket
 *  length) spans drawn from bucket means, and one u8 source flag per lane. */
export const METRIC_LANES_APPROX_BYTES = 24;
/** Lane source flags (model::LANE_FROM_SAMPLES / LANE_FROM_BUCKETS). */
export const LANE_FROM_SAMPLES = 1;
export const LANE_FROM_BUCKETS = 2;
/** model::SAMPLE_ZOOM_SAMPLES: fewer PM samples than this in view → the samples are fetched, not bucket means. */
export const SAMPLE_ZOOM_SAMPLES = 2000;
/** model::TARGET_VIEW_BUCKETS: buckets a view aims for over its visible span. */
export const TARGET_VIEW_BUCKETS = 1024;

// ---- memory analysis (roadmap item 5, docs/MEMORY_ANALYSIS.md; mirrors crates/model/src/memory.rs) ----

/** model::NamedValue */
export interface NamedValue {
  label: string;
  value: number;
}

/** model::LatencyLevel: one unloaded-latency plateau of the calibration (Nsight counter cycles). */
export interface LatencyLevel {
  /** global_ld, global_ld_rw, tex_fetch, tex_linear, tex_nearest, shared_ld, const_ld. */
  access: string;
  /** L1, L2, VRAM, VRAM+TLB1, shared, constant. */
  level: string;
  cycles: number | null;
  shaderClockCycles: number | null;
}

/** model::MemUnit: one memory unit over the scope. */
export interface MemUnit {
  /** l1_lsu, l1_tex, shared, l1_xbar, l2, l2_xbar, vram. */
  id: string;
  label: string;
  what: string;
  bytes: number | null;
  bytesSplit: NamedValue[];
  /** Share of the scope's time the unit was active, %. */
  activePct: number | null;
  activeNs: number;
  gbsWhileActive: number | null;
  achievableGbs: number | null;
  requestedFullSpeed: string | null;
  /** Throughput while active vs the calibrated full speed, % (time-weighted over the active samples). */
  pctOfAchievable: number | null;
  p90PctOfAchievable: number | null;
  limiter: string;
  nsightPctWhileActive: number | null;
  calibrated: boolean;
  /** idle | full_speed | bursts | below | far_below | no_data. */
  verdict: string;
  summary: string;
}

/** model::LatencyCause */
export interface LatencyCause {
  /** l1_pipeline, l2_queue, vram_queue, links, bank_conflicts, filtering, request_queue. */
  id: string;
  label: string;
  /** Cycles per read attributed (null = outside the per-read latency, e.g. throttle stalls). */
  cycles: number | null;
  sharePct: number | null;
  evidence: string;
  estimate: boolean;
}

/** model::LatencyPath: latency per read of one access path, measured vs expected. */
export interface LatencyPath {
  /** global | texture | shared. */
  id: string;
  label: string;
  measured: number | null;
  expected: number | null;
  excess: number | null;
  ratio: number | null;
  readBytes: number;
  served: NamedValue[];
  levels: NamedValue[];
  filteredPct: number | null;
  causes: LatencyCause[];
  unexplained: number | null;
  /** as_expected | elevated | high | no_reads | uncalibrated. */
  verdict: string;
  summary: string;
  notes: string[];
}

/** model::MemPattern: one access-pattern indicator. */
export interface MemPattern {
  id: string;
  label: string;
  value: number | null;
  unit: string;
  /** ok | warn | bad | info | no_traffic | not_measurable. */
  status: string;
  text: string;
}

/** model::MemStall */
export interface MemStall {
  metric: string;
  label: string;
  cycles: number;
  meaning: string;
}

/** model::CalibrationRef */
export interface CalibrationRef {
  gpu: string;
  created: string;
  source: string;
  gpcMhz: number | null;
  l2Mhz: number | null;
  vramMhz: number | null;
  latency: LatencyLevel[];
  fullSpeed: NamedValue[];
}

/** model::MemScope */
export interface MemScope {
  /** "pass" | "range". */
  kind: string;
  passKey: number | null;
  frameStart: number | null;
  frameEnd: number | null;
  t0Ns: number;
  t1Ns: number;
  instances: number;
  durationNs: number;
  /** Share of the inputs (instances × input metrics) with Nsight's exact value stored, %. */
  storedPct: number;
  /** Inputs of the analysis: one per instance (pass) or 1 (range), each with Nsight's values over it. */
  samples: number;
  /** Instance × input values still loading (the analysis waits for all of them). Optional: older backends. */
  pending?: number;
  /** Input lanes with pending values (asked for with request_exact_values). */
  pendingLanes?: LaneSpec[];
}

/** model::MemClocks */
export interface MemClocks {
  gpcMhz: number | null;
  l2Mhz: number | null;
  vramMhz: number | null;
}

/** get_memory_analysis (model::MemoryAnalysis). */
export interface MemoryAnalysis {
  scope: MemScope;
  /** null = no calibration applies (calibrationNote says why). */
  calibration: CalibrationRef | null;
  calibrationNote: string | null;
  clocks: MemClocks;
  units: MemUnit[];
  latency: LatencyPath[];
  patterns: MemPattern[];
  stalls: MemStall[];
  verdict: string;
  notes: string[];
  activeThresholdPct: number;
}

/** Computed Memory-view lanes (model::MEM_LANE_BASE): virtual metric indices at or above this. */
export const MEM_LANE_BASE = 0xf000;

// ------------------------------------------------------------------------------------------------
// GPU idle gaps and outside-app activity (model::activity, docs/GPU_IDLE_AND_ATOMICS.md)
// ------------------------------------------------------------------------------------------------

/** model::ENGINES short names, in bit order of the burst engine masks. */
export const ENGINE_SHORT = ["3D front end", "sync compute", "async compute", "sync copy engine", "async copy engine", "2D engine"] as const;
/** model::BurstPlace codes. */
export const BURST_PLACE = { inSubmit: 0, boundary: 1, elsewhere: 2 } as const;
/** model::GapKind codes. */
export const GAP_KIND = { betweenSubmits: 0, insideSubmit: 1, betweenActions: 2 } as const;
/** model::OUTLIER_FACTOR, model::BOUNDARY_NS, model::ENGINE_ACTIVE_PCT, model::OUTSIDE_MAX_COVER, model::INSIDE_MIN_COVER. */
export const IDLE_OUTLIER_FACTOR = 3;
export const BURST_BOUNDARY_NS = 100_000;
export const ENGINE_ACTIVE_PCT = 1;
/** model::CPU_NOTE */
export const CPU_SIDE_NOTE =
  "GPU Trace records no CPU-side data: idle gaps show where the CPU did not feed the GPU in time (CPU-side stalls show here), but not why.";

/** model::ActivityStats (whole trace). */
export interface ActivityStats {
  engines: string[];
  engineMask: number;
  engineStoredPct: number;
  gridSamples: number;
  samplesOutside: number;
  samplesOutsideActive: number;
  samplesInside: number;
  samplesInsideIdle: number;
  bursts: number;
  burstsInSubmit: number;
  burstsBoundary: number;
  burstsElsewhere: number;
  burstsPeriodic: number;
  longestBurstNs: number;
  longestElsewhereNs: number;
  periodNs: number | null;
  hasSubmits: boolean;
  medianGapNs: number | null;
  p90GapNs: number | null;
  outlierThresholdNs: number | null;
  busySpanNs: number;
}

/** get_gpu_activity (model::GpuActivityCols): gaps, bursts and preemption spans as columns. */
export interface GpuActivityCols {
  stats: ActivityStats;
  notes: string[];
  gapStart: number[];
  gapEnd: number[];
  /** GAP_KIND code. */
  gapKind: number[];
  gapOutlier: number[];
  /** Between submits: queue-range id of the submit before / after; inside: action id; -1 = none. */
  gapPrev: number[];
  gapNext: number[];
  gapActiveNs: number[];
  burstStart: number[];
  burstEnd: number[];
  /** BURST_PLACE code. */
  burstPlace: number[];
  burstPeriodic: number[];
  /** Bit i = ENGINE_SHORT[i]. */
  burstEngines: number[];
  burstPeak: number[];
  /** Distance to the nearest submit edge, ns; -1 = unknown. */
  burstEdgeNs: number[];
  preemptStart: number[];
  preemptEnd: number[];
  preemptAction: number[];
}

// ------------------------------------------------------------------------------------------------
// Atomics (model::atomics)
// ------------------------------------------------------------------------------------------------

/** model::AtomTraffic */
export interface AtomTraffic {
  /** global | surface | shared. */
  id: string;
  label: string;
  bytes: number;
  sharePct: number;
  gbps: number;
  activePct: number;
}

/** model::AtomUnit: the L2 atomic unit (VidL2 / SysL2). */
export interface AtomUnit {
  id: string;
  label: string;
  busyPct: number | null;
  activePct: number;
  whileActivePct: number | null;
  p90WhileActivePct: number | null;
  /** saturated | bursts | busy | light | idle | no_data. */
  verdict: string;
}

/** model::AtomShared */
export interface AtomShared {
  requestedBytes: number;
  dataStageBytes: number;
  overheadBytes: number;
  overheadPct: number | null;
  conflictBytes: number;
  conflictSharePct: number | null;
  conflictsPerRequest: number | null;
  dataStagePct: number | null;
  dataStageWhileActivePct: number | null;
}

/** get_atomics_analysis (model::AtomicsAnalysis). */
export interface AtomicsAnalysis {
  scope: MemScope;
  hasTraffic: boolean;
  traffic: AtomTraffic[];
  totalBytes: number;
  /** The global counter read the surface atomics' bytes too: totalBytes counts them once. */
  globalIncludesSurface: boolean;
  l2: AtomUnit[];
  shared: AtomShared | null;
  vidl2HitPct: number | null;
  sysl2HitPct: number | null;
  stalls: MemStall[];
  /** none | light | l2_saturated | l2_bursts | shared_conflicts | moderate. */
  verdictKind: string;
  verdict: string;
  notes: string[];
}

// ---- trace screenshots and "Show in folder" (model::TraceScreenshot / TraceScreenshots / RevealResult)

/** A screenshot Nsight stored in the trace. Nsight reports no frame or time for it (trace-level). */
export interface TraceScreenshot {
  index: number;
  width: number;
  height: number;
  byteCount: number;
  /** A ≈ 320 px wide copy is stored too (`get_trace_screenshot` with thumb). */
  hasThumb: boolean;
}

/** `ensure_trace_screenshots`. */
export interface TraceScreenshots {
  /** null = unknown (file missing or read failed). */
  count: number | null;
  screenshots: TraceScreenshot[];
  /** The .ngfx-gputrace is no longer at TraceMeta.path. */
  fileMissing: boolean;
  error: string | null;
}

/** `show_trace_in_folder`. */
export interface RevealResult {
  /** false: the file is missing and `path` is its nearest existing parent folder. */
  fileFound: boolean;
  path: string;
}
