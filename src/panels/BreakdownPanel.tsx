// "Breakdown" tab: where the selected pass's SM cycles went over the current frame range (get_pass_breakdown):
// verdict line, math pipes (busy SM-cycles), stall cycles per reason (PM) and per shader (estimated from the
// shader-profiler samples), memory, divergence, occupancy, and the selected instance's own stalls
// (get_action_stalls). A frame range also gets a "Selection" block: the SM cycles of all work in its time span
// (get_range_stall_cycles). A shader selected in the timeline's "Shaders in flight" row gets a "Shader" block
// (get_shader_breakdown): its occupancy, passes, stalls and hot lines over the frame range. The pass and the
// Selection block also get a memory analysis (get_memory_analysis, docs/MEMORY_ANALYSIS.md). Reads only what the
// store already holds, so switching to the tab paints immediately; content renders only while the tab is active.

import { AnalyseButton } from "./AnalyseButton.tsx";
import { overlapsPartial } from "../state/categories.ts";
import { memo, useMemo, useState } from "react";
import { ShaderLinesTable, formatSassShort, DIVERGENT_THREADS } from "./ShaderLinesTable.tsx";
import { SourceLineLink } from "./SourceLineLink.tsx";
import type {
  ActionStalls,
  BreakdownMetricStats,
  LaneDef,
  MemoryAnalysis,
  PassBreakdown,
  PipeCycles,
  RangeCycles,
  ShaderBreakdown,
  ShaderStalls,
  StallScale,
  StallType,
  Stats,
} from "../api/types.ts";
import { LOW_CONFIDENCE_SAMPLES, PIPES_NOTE, SM_THROUGHPUT_METRIC, passLabelTip } from "../api/types.ts";
import { useApp } from "../state/hooks.ts";
import { selectPass } from "../state/actions.ts";
import { backendCategories, selectShader } from "../state/breakdownActions.ts";
import { scopeOf, selectionSpan, selectionText, sliceText } from "../state/selRange.ts";
import {
  elapsedLine,
  fmtBig,
  fmtCycles,
  hasCycles,
  issueText,
  labelOf,
  laneLookup,
  med,
  metricByName,
  NO_CLOCK_NOTE,
  NOT_SELECTED_METRIC,
  pipeText,
  smCycleUnit,
  showsAsZero,
  smThroughputText,
  someFramesText,
  STALL_CYCLES_NOTE,
  type StallRow,
  stallRows,
  unitOf,
  verdictOf,
  WARP_METRICS,
  WARPS_PER_SM,
} from "../state/breakdown.ts";
import { rgbaToHex, stallTypeColor } from "../state/categories.ts";
import { frameOf, passActionLabel } from "../state/traceIndex.ts";
import { passDisplayLabel } from "../state/passRows.ts";
import { formatCount, formatDuration } from "./format.ts";
import { PanelTabs } from "./PanelTabs.tsx";
import { MemoryState } from "./MemoryAnalysis.tsx";
import { IdleSection, PassAtomics, RangeAtomics } from "./IdleAtomics.tsx";

type Lanes = Map<string, LaneDef>;

/** Tooltip of "Threads Launched Per Warp" (Nsight's own ratio; see FEATURE3 implementation notes). */
export const LAUNCH_PACKING_NOTE =
  "Launch packing (all stages): threads launched per warp launched, over every shader stage (VTG + pixel + compute) of the pass. " +
  "It says how full warps are when they start, not divergence: pixel passes launch many partly empty warps (quads at triangle edges, " +
  "and the pixel-thread counter misses most fragment threads), so it can sit far below the active count. " +
  "Divergence is read from Active and Predicated-On threads (per executed instruction).";

function fmtNum(v: number, unit: string): string {
  if (!Number.isFinite(v)) return "–";
  if (unit === "bytes") return v >= 1024 ? `${(v / 1024).toFixed(v >= 10240 ? 0 : 1)} KiB` : `${Math.round(v)} B`;
  if (unit === "cycles") return `${Math.round(v)} cyc`;
  const a = Math.abs(v);
  const s = a >= 100 ? v.toFixed(0) : a >= 10 ? v.toFixed(1) : v.toFixed(2);
  if (unit === "%") return `${s}%`;
  if (unit === "threads") return `${v.toFixed(1)}/32`;
  if (unit === "warps") return `${a >= 10 ? v.toFixed(1) : v.toFixed(2)} warps`;
  return s;
}

function statsTitle(label: string, s: Stats | null, unit: string): string {
  if (!s) return `${label}: no value in range`;
  const f = (v: number) => fmtNum(v, unit);
  return `${label}\nmedian ${f(s.median)} over ${s.n} frame${s.n === 1 ? "" : "s"}\np5–p95 ${f(s.p5)} – ${f(s.p95)}\nmin ${f(s.min)}  max ${f(s.max)}`;
}

/** Horizontal bar: median fill, p5–p95 whisker (Stats carries p5/p95, not p10/p90). */
function StatBar({ m, lanes, max, color, label, note }: { m: BreakdownMetricStats | undefined; lanes: Lanes; max?: number; color?: string; label?: string; note?: string }) {
  if (!m) return null;
  const unit = unitOf(m, lanes);
  const lane = lanes.get(m.name);
  const scale = max ?? lane?.maxValue ?? (unit === "%" ? 100 : 1);
  const name = label ?? labelOf(m.name, lanes);
  const s = m.stats;
  const pct = (v: number) => `${Math.max(0, Math.min(100, (v / scale) * 100))}%`;
  return (
    <div className="bd-bar" title={note ? `${statsTitle(m.name, s, unit)}

${note}` : statsTitle(m.name, s, unit)}>
      <span className="bd-bar-label">{name}</span>
      <span className="bd-track">
        {s ? (
          <>
            <span className="bd-fill" style={{ width: pct(s.median), background: color ?? lane?.color }} />
            <span className="bd-whisker" style={{ left: pct(s.p5), width: `calc(${pct(s.p95)} - ${pct(s.p5)})` }} />
          </>
        ) : null}
      </span>
      <span className="bd-val num">{s ? fmtNum(s.median, unit) : <span className="dim">–</span>}</span>
    </div>
  );
}

function typeOf(types: readonly StallType[], i: number): StallType | undefined {
  return types.find((t) => t.index === i) ?? types[i];
}

const STAGE_SHORT: Record<string, string> = { vertex: "VS", fragment: "FS", pixel: "PS", compute: "CS", geometry: "GS", mesh: "MS", task: "TS", raygen: "RG" };

/** Tooltip of a per-shader estimated cycle value. */
const EST_NOTE = "estimated: exact PM stall cycles of the pass × this shader's share of the profiler samples for that reason";

/** Legend / tooltip value of one reason of one shader: "≈ 3.6 G cycles", else "12% of samples". */
function reasonValue(r: ShaderStalls["reasons"][number], unit: string | null): string {
  if (r.estCycles !== null && r.estCycles !== undefined && unit) return `≈ ${fmtCycles(r.estCycles, unit)}`;
  return `${r.pct.toFixed(r.pct >= 10 ? 0 : 1)}% of samples`;
}

/** The zero rule for the legend: does this reason's shown value read 0 ("≈ 0 cycles", "0.0% of samples")? */
function reasonShowsZero(r: ShaderStalls["reasons"][number], unit: string | null): boolean {
  if (r.estCycles !== null && r.estCycles !== undefined && unit) return showsAsZero(r.estCycles, unit);
  return !(r.pct >= 0.05);
}

/** One shader's stacked stall bar (share of its profiler samples) with every reason's estimated cycles, its sample
 *  count and confidence badges. `unit`: cycle unit of `estCycles` (null without a clock: shares of samples). */
const ShaderStallBar = memo(function ShaderStallBar({ s, types, mixed, unit }: { s: ShaderStalls; types: readonly StallType[]; mixed: boolean; unit: string | null }) {
  const low = s.samples < LOW_CONFIDENCE_SAMPLES;
  // the zero rule: a reason whose value reads 0 is not listed with that value (kept apart, not lost)
  const withSamples = s.reasons.filter((r) => r.samples > 0);
  const shown = withSamples.filter((r) => !reasonShowsZero(r, unit));
  const zero = withSamples.filter((r) => reasonShowsZero(r, unit));
  const tip = (r: ShaderStalls["reasons"][number]) => {
    const name = typeOf(types, r.typeIndex)?.name ?? `type ${r.typeIndex}`;
    const n = `${formatCount(r.samples)} sample${r.samples === 1 ? "" : "s"} (${r.pct.toFixed(1)}% of this shader's samples)`;
    return r.estCycles !== null && r.estCycles !== undefined && unit ? `${name}: ${reasonValue(r, unit)}\n${EST_NOTE}; ${n}` : `${name}: ${n}${unit ? "\nno PM counter for this reason: share of samples only" : ""}`;
  };
  return (
    <div className="bd-shader">
      <div className="bd-shader-head">
        <span className="badge bd-stage" title={s.stage}>
          {STAGE_SHORT[s.stage] ?? s.stage.slice(0, 2).toUpperCase()}
        </span>
        <button
          type="button"
          className="linkish ellip bd-shader-name"
          title={`${s.shaderName} (shader ${s.shaderIndex}${s.file ? ` · ${s.file}` : ""})\nOpen the shader: occupancy, hot lines, every line with data`}
          onClick={() => selectShader(s.shaderIndex)}
        >
          {s.shaderName}
        </button>
        {s.file && s.file !== s.shaderName ? (
          <span className="dim ellip bd-shader-file" title={`Nsight main file: ${s.file}`}>
            {s.file}
          </span>
        ) : null}
        <span className="dim num">{formatCount(s.samples)} samples</span>
        {low ? (
          <span className="badge bd-low" title={`Fewer than ${LOW_CONFIDENCE_SAMPLES} shader-profiler samples: shares are noisy.`}>
            low confidence
          </span>
        ) : null}
        {mixed ? (
          <span className="badge bd-mixed" title="The pipeline was unknown for some actions: samples of every shader active in their time window were kept, so overlapping work may leak in.">
            mixed
          </span>
        ) : null}
      </div>
      <div className={`bd-stack${low || mixed ? " hatched" : ""}`}>
        {s.reasons.map((r) => {
          const t = typeOf(types, r.typeIndex);
          return <span key={r.typeIndex} style={{ width: `${r.pct}%`, background: t ? rgbaToHex(t.color) : "#888" }} title={tip(r)} />;
        })}
      </div>
      <div className="bd-legend">
        {shown.map((r) => {
          const t = typeOf(types, r.typeIndex);
          return (
            <span key={r.typeIndex} className="bd-legend-item" title={tip(r)}>
              <i style={{ background: t ? rgbaToHex(t.color) : "#888" }} />
              {t?.name ?? `type ${r.typeIndex}`} <b className="num">{reasonValue(r, unit)}</b>
            </span>
          );
        })}
      </div>
      {zero.length ? (
        <div className="dim bd-zero-line" title="These reasons have profiler samples, but their estimate reads 0 (the PM counter of the reason was 0 over these actions, or the share rounds to 0): not listed with a value.">
          ≈ 0{unit ? ` ${unit}` : ""}: {zero.map((r) => `${typeOf(types, r.typeIndex)?.name ?? `type ${r.typeIndex}`} (${formatCount(r.samples)} sample${r.samples === 1 ? "" : "s"})`).join(", ")}
        </div>
      ) : null}
    </div>
  );
});

/** One block of the column flow. `breakable`: a long list that may continue in the next column. */
function Section({ title, children, note, breakable }: { title: string; children: React.ReactNode; note?: React.ReactNode; breakable?: boolean }) {
  return (
    <section className={`bd-section${breakable ? " breakable" : ""}`}>
      <h3>
        {title}
        {note ? <span className="dim bd-note">{note}</span> : null}
      </h3>
      {children}
    </section>
  );
}

/** A cycles bar: fill = value / max, p5–p95 whisker when per-frame stats exist. */
function CyclesBar({ label, value, stats, max, unit, color, title, dim }: { label: string; value: number; stats?: Stats | null; max: number; unit: string; color?: string; title: string; dim?: boolean }) {
  const pct = (v: number) => `${max > 0 ? Math.max(0, Math.min(100, (v / max) * 100)) : 0}%`;
  return (
    <div className={`bd-bar bd-cyc${dim ? " dimmed" : ""}`} title={title}>
      <span className="bd-bar-label">{label}</span>
      <span className="bd-track">
        <span className="bd-fill" style={{ width: pct(value), background: color }} />
        {stats ? <span className="bd-whisker" style={{ left: pct(stats.p5), width: `calc(${pct(stats.p95)} - ${pct(stats.p5)})` }} /> : null}
      </span>
      <span className="bd-val num">{fmtCycles(value, unit)}</span>
    </div>
  );
}

/** Tooltip of one stall row. */
function stallTip(r: StallRow, unit: string, elapsed: number | null, perFrame: boolean): string {
  const f = (v: number) => fmtCycles(v, unit);
  const lines = [r.name];
  if (r.stats && perFrame) {
    lines.push(`median ${f(r.stats.median)} per frame over ${r.stats.n} frame${r.stats.n === 1 ? "" : "s"}`, `p5–p95 ${f(r.stats.p5)} – ${f(r.stats.p95)}`);
  } else lines.push(f(r.value));
  if (unit !== "warps" && elapsed !== null && elapsed > 0) lines.push(`= ${(r.value / elapsed).toFixed(2)} warps per SM in this state on average`);
  if (r.name === NOT_SELECTED_METRIC) lines.push("eligible, but another warp issued: not a latency stall");
  return `${lines.join("\n")}\n\n${STALL_CYCLES_NOTE}`;
}

/** Issuing row, then every stall reason whose value is not 0 (the zero rule), largest first; reasons that are 0 in
 *  the median frame but not in every analysed frame follow on a dim line with their max / p95. */
function StallList({ rows, issuing, someFrames = [], unit, elapsed, perFrame, colorOf }: { rows: StallRow[]; issuing: StallRow | null; someFrames?: StallRow[]; unit: string; elapsed: number | null; perFrame: boolean; colorOf: (metric: string) => string | undefined }) {
  const max = Math.max(1e-30, ...rows.map((r) => (perFrame && r.stats ? r.stats.p95 : r.value)), ...(issuing ? [perFrame && issuing.stats ? issuing.stats.p95 : issuing.value] : []));
  const sometimes = someFrames.length ? someFramesText(someFrames, unit) : "";
  return (
    <>
      {issuing ? <CyclesBar label={issuing.label} value={issuing.value} stats={perFrame ? issuing.stats : null} max={max} unit={unit} color={colorOf(issuing.name)} title={stallTip(issuing, unit, elapsed, perFrame)} /> : null}
      <div className="bd-subhead">Stall reasons{rows.length ? "" : sometimes ? ": 0 in the median frame" : ": none"}</div>
      {rows.map((r) => (
        <CyclesBar key={r.name} label={r.label} value={r.value} stats={perFrame ? r.stats : null} max={max} unit={unit} color={colorOf(r.name)} title={stallTip(r, unit, elapsed, perFrame)} dim={r.name === NOT_SELECTED_METRIC} />
      ))}
      {sometimes ? (
        <div
          className="dim bd-zero-line"
          title={`0 in the median frame, non-zero in some analysed frames (median per frame shown above; these would read 0):\n${someFrames
            .map((r) => (r.stats ? `${r.label}: max ${fmtCycles(r.stats.max, unit)}, p95 ${fmtCycles(r.stats.p95, unit)}, mean ${fmtCycles(r.stats.mean, unit)} over ${r.stats.n} frame${r.stats.n === 1 ? "" : "s"}` : r.label))
            .join("\n")}`}
        >
          Non-zero in some frames only: {sometimes}
        </div>
      ) : null}
    </>
  );
}

/** One math pipe: busy SM-cycles of the elapsed, kind, Active cycles, lane efficiency, instruction counts. */
function PipeRow({ p, elapsed, unit }: { p: PipeCycles; elapsed: number | null; unit: string }) {
  const pct = elapsed !== null && elapsed > 0 ? Math.max(0, Math.min(100, (p.busyCycles / elapsed) * 100)) : 0;
  const kind = p.kind === "active" ? "counted busy cycles" : "instructions issued at the pipe's peak rate";
  const extra: string[] = [];
  if (p.activeCycles !== null) extra.push(`active ${fmtBig(p.activeCycles)}`);
  if (p.lanes !== null) extra.push(`${p.lanes.toFixed(1)} of 32 lanes`);
  for (const i of p.instructions) extra.push(`${fmtBig(i.count)} ${i.label}`);
  const title = [
    pipeText(p, elapsed, unit),
    `${p.metric} (${p.kind}: ${kind})`,
    `ops: ${p.ops}`,
    p.stats ? `per frame p5–p95 ${fmtBig(p.stats.p5)} – ${fmtBig(p.stats.p95)} over ${p.stats.n} frame${p.stats.n === 1 ? "" : "s"}` : "",
    p.activeCycles !== null ? `Pipe Active: ${fmtBig(p.activeCycles)} ${unit} (counted busy cycles; an instruction can keep the pipe busy several cycles)` : "",
    p.lanes !== null ? `lane efficiency: ${p.lanes.toFixed(1)} of 32 threads active per instruction of this pipe` : "",
    PIPES_NOTE,
  ]
    .filter(Boolean)
    .join("\n");
  return (
    <div className="bd-pipe" title={title}>
      <div className="bd-bar">
        <span className="bd-bar-label">{p.label}</span>
        <span className="bd-track">
          <span className="bd-fill" style={{ width: `${pct}%` }} />
        </span>
        <span className="bd-val num">{p.pctOfElapsed !== null ? `${Math.round(p.pctOfElapsed)}%` : fmtBig(p.busyCycles)}</span>
      </div>
      <div className="bd-pipe-sub dim">
        {fmtBig(p.busyCycles)}
        {elapsed !== null ? ` of ${fmtBig(elapsed)}` : ""} {unit} · {p.kind}
        {extra.length ? ` · ${extra.join(" · ")}` : ""}
      </div>
    </div>
  );
}

/** The Issue stage (shared limit of the math pipes), SM Throughput as the busiest SM unit, then every busy math
 *  pipe. Never sums pipes. */
function MathPipes({ issue, pipes, elapsed, unit, smThroughput }: { issue: PipeCycles | null; pipes: PipeCycles[]; elapsed: number | null; unit: string; smThroughput: number | null }) {
  // the zero rule: a pipe whose busy (and Active) cycles read 0 is not listed
  const busy = pipes.filter((p) => !showsAsZero(p.busyCycles, unit) || (p.activeCycles !== null && !showsAsZero(p.activeCycles, unit)));
  return (
    <>
      {issue ? (
        <div title={`${issueText(issue, elapsed, unit)}\n${issue.ops}\n\n${PIPES_NOTE}`}>
          <PipeRow p={issue} elapsed={elapsed} unit={unit} />
        </div>
      ) : null}
      {smThroughput !== null ? (
        <div className="bd-kv" title="SM Throughput: the busiest SM unit's % of its peak (a max over units, not a sum of pipes)">
          <span>SM Throughput</span>
          <span className="num">{smThroughputText(smThroughput)}</span>
        </div>
      ) : null}
      <div className="bd-subhead">Math pipes</div>
      {busy.length ? busy.map((p) => <PipeRow key={p.metric} p={p} elapsed={elapsed} unit={unit} />) : <div className="dim bd-pad">No math pipe was busy.</div>}
      <div className="dim bd-pipes-note">{PIPES_NOTE}</div>
    </>
  );
}

/** Collapsed line of the Pipes fold: "Issue 34% · SM Throughput 52%". */
function pipesHint(issue: PipeCycles | null, smThroughput: number | null): string {
  const parts: string[] = [];
  if (issue?.pctOfElapsed != null) parts.push(`Issue ${Math.round(issue.pctOfElapsed)}%`);
  if (smThroughput !== null) parts.push(`SM Throughput ${smThroughputText(smThroughput)}`);
  return parts.join(" · ");
}

// ---- folds: the Breakdown's collapsible groups (Stalls, Pipes, Memory), open state kept across sessions ----

const FOLDS_KEY = "hodr.breakdown.folds";
const folds: Record<string, boolean> = (() => {
  try {
    const v = JSON.parse(localStorage.getItem(FOLDS_KEY) ?? "{}");
    return v && typeof v === "object" ? v : {};
  } catch {
    return {};
  }
})();

function useFold(id: string, defaultOpen: boolean): [boolean, (open: boolean) => void] {
  const [open, setOpen] = useState<boolean>(folds[id] ?? defaultOpen);
  const set = (o: boolean) => {
    if (o === open) return;
    folds[id] = o;
    try {
      localStorage.setItem(FOLDS_KEY, JSON.stringify(folds));
    } catch {
      /* storage unavailable: the state lasts the session */
    }
    setOpen(o);
  };
  return [open, set];
}

/** A collapsible group (collapsed by default): title, a one-line summary while collapsed, the content (rendered only
 *  while open). `id` keys the remembered open state (shared by the pass and the Selection block). */
function Fold({ id, title, hint, defaultOpen = false, children }: { id: string; title: string; hint?: React.ReactNode; defaultOpen?: boolean; children: React.ReactNode }) {
  const [open, setOpen] = useFold(id, defaultOpen);
  return (
    <details className="bd-fold" data-fold={id} open={open} onToggle={(e) => setOpen((e.currentTarget as HTMLDetailsElement).open)}>
      <summary>
        <span className="bd-fold-title">{title}</span>
        {!open && hint ? <span className="dim ellip bd-fold-hint">{hint}</span> : null}
      </summary>
      {open ? <div className="bd-fold-body">{children}</div> : null}
    </details>
  );
}

/** Pipes of a trace analysed before the clock was read: % of peak (no cycles). */
const PIPE_PCT_METRICS = [
  "SM Issue Stage Throughput",
  "SM ALU Pipe Throughput",
  "SM FMA Pipe Throughput",
  "SM FMAHeavy Pipe Throughput",
  "SM XU Pipe Throughput",
  "SM Uniform Pipe Active",
  "SM ALU 64-bit Pipe Throughput",
  "SM Tensor Pipe Active",
];

/** "Selection" block: SM cycles of all work in the frame range's time span (analysed part only). */
function SelectionBlock({ rc, spanNs, lanes, types, idle, memory }: { rc: RangeCycles; spanNs: number; lanes: Lanes; types: readonly StallType[]; idle: React.ReactNode; memory: React.ReactNode }) {
  const unit = rc.cycleUnit;
  const elapsed = rc.elapsedSmCycles;
  const scale = { smCount: rc.smCount, clockMhz: rc.clockMhz };
  const colorOf = (m: string) => stallTypeColor(types, lanes.get(m)?.stallType) ?? lanes.get(m)?.color;
  if ((rc.pending ?? 0) > 0)
    return (
      <>
        <div className="dim bd-pad pending" title="The span's SM cycles use Nsight's value of each metric over the whole span (one Nsight call per metric); no estimate is shown meanwhile.">
          Selection: … Nsight values for the span loading ({rc.pending} metric{rc.pending === 1 ? "" : "s"} left)
        </div>
        {idle}
        {memory}
      </>
    );
  const cover =
    rc.coveredNs <= 0
      ? "nothing in it was analysed"
      : rc.coveredNs >= spanNs * 0.999
        ? `covers all ${formatDuration(spanNs)} (analysed)`
        : `cycles cover only the analysed ${formatDuration(rc.coveredNs)} of ${formatDuration(spanNs)}`;
  if (elapsed === null || rc.coveredNs <= 0)
    return (
      <>
        <div className="dim bd-pad">Selection: {cover}.</div>
        {idle}
        {memory}
      </>
    );
  const stall = (x: { metric: string; label: string; cycles: number }): StallRow => ({ name: x.metric, label: x.label, value: x.cycles, stats: null });
  // the zero rule: a reason whose cycles read 0 is not listed
  const rows = rc.stalls.filter((x) => !showsAsZero(x.cycles, unit)).map(stall);
  const issuing = rc.issuingCycles !== null && !showsAsZero(rc.issuingCycles, unit) ? stall({ metric: "Stalled on Selected", label: labelOf("Stalled on Selected", lanes), cycles: rc.issuingCycles }) : null;
  const stallSum = rows.filter((r) => r.name !== NOT_SELECTED_METRIC).reduce((a, r) => a + r.value, 0);
  const top = rows.find((r) => r.name !== NOT_SELECTED_METRIC);
  const stallHint = top && stallSum > 0 ? `${top.label} ${Math.round((top.value / stallSum) * 100)}% of stall cycles` : "no stall cycles";
  return (
    <div className="bd-selection-body">
      <div className="bd-context" title={`${STALL_CYCLES_NOTE}\n\nAll work in the time span (overlapping passes and idle gaps included): Nsight's value of each metric over the whole span × the span's SM-cycles. Clock: ${rc.clockSource === "series" ? "Nsight's GPC Frequency over the span" : rc.clockSource === "median" ? "the trace's median clock" : "none"}.`}>
        {elapsedLine("selection", elapsed, scale)} <span className="dim">· {cover}</span>
      </div>
      {idle}
      <Fold id="stalls" title="Stalls" hint={stallHint}>
        <div className="bd-flow">
          <Section title="Stall cycles" note={unit} breakable>
            <StallList rows={rows} issuing={issuing} unit={unit} elapsed={elapsed} perFrame={false} colorOf={colorOf} />
          </Section>
        </div>
      </Fold>
      <Fold id="pipes" title="Pipes" hint={pipesHint(rc.issue, rc.smThroughputPct)}>
        <div className="bd-flow">
          <Section title="Issue and math pipes" note={`busy ${smCycleUnit(scale)}`} breakable>
            <MathPipes issue={rc.issue} pipes={rc.pipes} elapsed={elapsed} unit={smCycleUnit(scale)} smThroughput={rc.smThroughputPct} />
          </Section>
        </div>
      </Fold>
      {memory}
    </div>
  );
}

/** The selected time range's "Selection" block (null without a selection). `open`: expanded (no pass selected). */
function Selection({ open, lanes }: { open: boolean; lanes: Lanes }) {
  const trace = useApp((s) => s.trace);
  const range = useApp((s) => s.frameRange);
  const timeRange = useApp((s) => s.timeRange);
  const rc = useApp((s) => s.rangeCycles);
  const rcFor = useApp((s) => s.rangeCyclesFor);
  const status = useApp((s) => s.rangeCyclesStatus);
  const error = useApp((s) => s.rangeCyclesError);
  const types = useApp((s) => s.stallTypes);
  const analysisState = useApp((s) => s.analysis.state);
  const mem = useApp((s) => s.memRange);
  const memStatus = useApp((s) => s.memRangeStatus);
  const memError = useApp((s) => s.memRangeError);
  if (!trace || !timeRange) return null;
  // the exact time range: precise, or the selected frames' span
  const span = selectionSpan({ timeRange });
  const memFresh = mem !== null && span !== null && mem.scope.kind === "range" && mem.scope.t0Ns === span[0] && mem.scope.t1Ns === span[1];
  const fresh = rc !== null && rcFor !== null && span !== null && rcFor[0] === span[0] && rcFor[1] === span[1];
  const sel = { timeRange, frameRange: range };
  const title = `Selection · ${selectionText(sel, trace.detail.frames.length)}${span && timeRange.wholeFrames ? ` · ${formatDuration(span[1] - span[0])}` : ""}`;
  const idle = (
    <div className="bd-flow">
      <IdleSection t0={span?.[0] ?? null} t1={span?.[1] ?? null} />
    </div>
  );
  const memory = <MemoryFold note="All work in the span." ma={mem} fresh={memFresh} status={memStatus} error={memError} atomics={<RangeAtomics span={span} />} />;
  const memOnly = (note: React.ReactNode) => (
    <>
      {note}
      {idle}
      {memory}
    </>
  );
  let content: React.ReactNode;
  if (analysisState === "none") content = memOnly(<div className="dim bd-pad">SM cycles of the span need the analysis.</div>);
  else if (status === "error" && !fresh) content = memOnly(<div className="err-inline bd-pad">Selection cycles failed: {error}</div>);
  else if (!fresh || !span) content = memOnly(<div className="dim bd-pad">{status === "loading" ? "Loading…" : ""}</div>);
  else content = <SelectionBlock rc={rc!} spanNs={span[1] - span[0]} lanes={lanes} types={types} idle={idle} memory={memory} />;
  const head = fresh && rc!.elapsedSmCycles !== null ? ` · ${fmtBig(rc!.elapsedSmCycles)} ${smCycleUnit(rc!)}${rc!.issue?.pctOfElapsed != null ? ` · Issue ${Math.round(rc!.issue.pctOfElapsed)}%` : ""}` : "";
  return (
    <details className="bd-selection" open={open}>
      <summary>
        <b>{title}</b>
        <span className="dim">{head}</span>
      </summary>
      {content}
    </details>
  );
}

/** The "Memory & atomics" fold: the memory analysis (verdict and calibration, units, latency per read, access
 *  patterns) and the atomics analysis, together in one column flow. */
function MemoryFold({ note, ma, fresh, status, error, atomics }: { note: string; ma: MemoryAnalysis | null; fresh: boolean; status: string; error: string | null; atomics: React.ReactNode }) {
  const hint = ma && fresh ? ((ma.scope.pending ?? 0) > 0 ? "Nsight values loading…" : ma.verdict) : status === "loading" ? "loading…" : status === "error" ? "failed" : undefined;
  return (
    <Fold id="memory" title="Memory & atomics" hint={hint}>
      <div className="dim bd-fold-note">{note}</div>
      <div className="bd-flow">
        <MemoryState ma={ma} fresh={fresh} status={status} error={error} title="Memory" />
        {atomics}
      </div>
    </Fold>
  );
}

/** The selected pass's memory and atomics analyses over the selection's frames (need the metric series, not the
 *  analysis). */
function PassMemory({ passKey }: { passKey: number }) {
  const timeRange = useApp((s) => s.timeRange);
  const frameRange = useApp((s) => s.frameRange);
  const scope = scopeOf({ timeRange, frameRange });
  const ma = useApp((s) => s.memPass);
  const status = useApp((s) => s.memPassStatus);
  const error = useApp((s) => s.memPassError);
  const sc = ma?.scope;
  const fr = scope?.frames ?? null;
  const fresh = !!sc && sc.kind === "pass" && sc.passKey === passKey && sc.frameStart === (fr?.[0] ?? null) && sc.frameEnd === (fr?.[1] ?? null);
  const note = `This pass over ${scope?.window ? "its whole instances overlapping the selection" : scope ? "the selected frames" : "all frames"}.`;
  return <MemoryFold note={note} ma={ma} fresh={fresh} status={status} error={error} atomics={<PassAtomics passKey={passKey} />} />;
}

/** A "not analysed" reason and its "Analyse" button: the selected time range, else the visible range (the selected
 *  pass's instances there), capped to the MCP-time budget (state/analyseWindow.ts). */
function AnalyseCta({ reason }: { reason: string }) {
  const trace = useApp((s) => s.trace);
  if (!trace) return null;
  return (
    <div className="bd-cta">
      <span>{reason}</span>
      <AnalyseButton />
    </div>
  );
}

function InstanceStalls({ st, types, label }: { st: ActionStalls; types: readonly StallType[]; label: string }) {
  if (!st.analysed)
    return (
      <div className="dim bd-pad">
        {label}: not stall-analysed (outside the analysis window, or no shader work). <AnalyseButton />
      </div>
    );
  const unit = st.stallScale && hasCycles(st.stallScale) ? st.stallScale.cycleUnit : null;
  return (
    <>
      <div className="bd-subhead">
        {label} · {formatCount(st.samples)} samples{unit ? " · ≈ cycles of this instance" : " · share of profiler samples"}
      </div>
      {st.stalls.length ? st.stalls.map((s) => <ShaderStallBar key={s.shaderIndex} s={s} types={types} mixed={st.mixed} unit={unit} />) : <div className="dim bd-pad">No shader samples.</div>}
    </>
  );
}

/** The pass breakdown over every analysed frame: verdict line and scope, Occupancy and Divergence always shown (a
 *  column flow), then the Stalls (cycles per reason, per shader, the selected instance), Pipes and `memory` folds,
 *  collapsed by default. */
function Content({ b, lanes, memory, slice }: { b: PassBreakdown; lanes: Lanes; memory?: React.ReactNode; slice: [number, number] | null }) {
  const by = useMemo(() => metricByName(b), [b]);
  const verdict = useMemo(() => verdictOf(b, lanes), [b, lanes]);
  const types = b.stallTypes;
  const g = (n: string) => by.get(n);
  const scale: StallScale | null = b.stallScale ?? null;
  const cycles = hasCycles(scale);
  const cycleUnit = cycles ? scale.cycleUnit : "warps";
  const elapsed = b.elapsedCycles?.median ?? null;
  const smUnit = smCycleUnit(scale);
  const { rows: stallList, issuing, someFrames } = useMemo(() => stallRows(b, lanes), [b, lanes]);
  const colorOf = (m: string) => stallTypeColor(types, lanes.get(m)?.stallType) ?? lanes.get(m)?.color;
  const pipesPct = PIPE_PCT_METRICS.map((n) => g(n)).filter((m): m is BreakdownMetricStats => !!m);
  const smThroughput = med(g(SM_THROUGHPUT_METRIC));
  const hasPipeCycles = cycles && (b.issueCycles !== null || (b.pipeCycles?.length ?? 0) > 0);
  const active = med(g("Active Threads Per Warp"));
  const predicated = med(g("Predicated-On Active Threads Per Warp"));
  // divergence verdict: active / predicated-on threads per executed instruction only (launch packing is not divergence)
  const divergent = [active, predicated].filter((v): v is number => v !== null);
  const lowThreads = divergent.length ? Math.min(...divergent) : null;
  const warps = WARP_METRICS.map((n) => g(n));
  const unalloc = g("Unallocated Warps in Active SMs");
  const warpSum = warps.reduce((a, m) => a + (med(m) ?? 0), 0);

  // instance stalls of the selected action (when it belongs to this pass)
  const actionId = useApp((s) => s.selection.actionId);
  const actionStalls = useApp((s) => s.actionStalls);
  const trace = useApp((s) => s.trace);
  const inst = actionStalls && actionId !== null && actionStalls.actionId === actionId && trace && trace.index.pass[actionId] === b.passKey ? actionStalls : null;
  const instFrame = inst && trace ? frameOf(trace.index, inst.actionId) : null;
  const stallHint = verdict.topStall ? `${verdict.topStall.name} ${Math.round(verdict.topStall.pct)}% ${verdict.topStall.basis}` : "no stall data";
  const pipeHint = hasPipeCycles ? pipesHint(b.issueCycles, smThroughput) : smThroughput !== null ? `SM Throughput ${smThroughputText(smThroughput)}` : "";

  return (
    <div className="bd-body">
      <div className="bd-verdict" title="Top stall reason (share of all stall cycles but Issuing) · top units by % of peak · resident warps (medians across analysed frames)">
        <b>{verdict.title}</b>
        {verdict.parts.length ? <span>: {verdict.parts.join(" · ")}</span> : null}
      </div>
      <div
        className="bd-scope dim"
        title={
          slice
            ? "The selection covers part of an instance of this pass: that part (as a share of the instance's duration) is taken from every analysed instance, with Nsight's values over it, so the medians and p5–p95 are across frames. Stalls by shader (profiler samples) cover the whole instances."
            : "Every analysed instance of this pass, whatever frames are selected: medians and p5–p95 across frames. Drag inside an instance to break down a part of the pass."
        }
      >
        {b.framesAnalysed} analysed frame{b.framesAnalysed === 1 ? "" : "s"} · {slice ? <b>{sliceText(slice)}</b> : "whole instances"} · median per frame, p5–p95
      </div>
      <div className="bd-flow">
        <Section title="Occupancy" note={`warps per SM, of ${WARPS_PER_SM}`}>
          <div className="bd-bar" title="Resident warps by stage (medians) and unallocated warps">
            <span className="bd-bar-label">Warps</span>
            <span className="bd-track stacked">
              {warps.map((m, i) => {
                const v = med(m);
                return v ? <span key={i} style={{ width: `${(v / WARPS_PER_SM) * 100}%`, background: lanes.get(WARP_METRICS[i])?.color ?? lanes.get("Sync CS SM Warps")?.color }} title={`${labelOf(WARP_METRICS[i], lanes)}: ${v.toFixed(1)}`} /> : null;
              })}
              {med(unalloc) ? <span className="unalloc" style={{ width: `${Math.min(100, (med(unalloc)! / WARPS_PER_SM) * 100)}%` }} title={`Unallocated: ${med(unalloc)!.toFixed(1)}`} /> : null}
            </span>
            <span className="bd-val num">{warpSum.toFixed(1)}/{WARPS_PER_SM}</span>
          </div>
          {warps.map((m, i) => (
            <StatBar key={WARP_METRICS[i]} m={m} lanes={lanes} max={WARPS_PER_SM} />
          ))}
          <StatBar m={unalloc} lanes={lanes} max={WARPS_PER_SM} />
          {["Pixel Register Allocation", "VTG Register Allocation", "CS Register Allocation (Sync)", "Shared Mem CLQ0 Allocated", "Active Thread Groups in SM (sync)", "CS Warp Can't Launch - Register Limited"].map((n) => (
            <StatBar key={n} m={g(n)} lanes={lanes} />
          ))}
        </Section>
        <Section title="Divergence" note="threads per warp, of 32">
          {["Active Threads Per Warp", "Predicated-On Active Threads Per Warp"].map((n) => (
            <StatBar key={n} m={g(n)} lanes={lanes} max={32} />
          ))}
          <StatBar m={g("Threads Launched Per Warp")} lanes={lanes} max={32} note={LAUNCH_PACKING_NOTE} />
          {lowThreads !== null && lowThreads < 24 ? (
            <div className="bd-hint">
              Only {lowThreads.toFixed(1)} of 32 threads {predicated !== null && predicated === lowThreads && (active === null || predicated < active) ? "predicated on" : "active"} per executed instruction: divergent branches or partial warps.
            </div>
          ) : null}
        </Section>
      </div>
      <Fold id="stalls" title="Stalls" hint={stallHint}>
        <div className="bd-flow">
          <Section title="Stall cycles" note={cycles ? `${cycleUnit} · median per frame, p5–p95` : "avg warps per SM"} breakable>
            {cycles && elapsed !== null ? (
              <div className="bd-context" title={STALL_CYCLES_NOTE}>
                {elapsedLine(slice ? "slice" : "pass", elapsed, scale)} <span className="dim">· median per frame</span>
              </div>
            ) : (
              <div className="bd-hint">{NO_CLOCK_NOTE}</div>
            )}
            {stallList.length || issuing || someFrames.length ? (
              <StallList rows={stallList} issuing={issuing} someFrames={someFrames} unit={cycleUnit} elapsed={elapsed} perFrame colorOf={colorOf} />
            ) : (
              <div className="dim bd-pad">No PM stall values for this pass.</div>
            )}
          </Section>
        </div>
        <section className="bd-section bd-wide">
          <h3 title={cycles ? `${EST_NOTE}. Summed over the ${b.actionsAnalysed} stall-analysed action${b.actionsAnalysed === 1 ? "" : "s"} (not per frame).` : undefined}>
            Stalls by shader
            <span className="dim bd-note">
              share of profiler samples · {formatCount(b.samples)} samples · {b.actionsAnalysed} action{b.actionsAnalysed === 1 ? "" : "s"}
              {cycles ? ` · ≈ cycles summed over ${b.actionsAnalysed === 1 ? "it" : "them"}` : ""}
              {slice ? " · whole instances (samples carry no time)" : ""}
            </span>
          </h3>
          {b.stalls.length ? (
            b.stalls.map((s) => <ShaderStallBar key={s.shaderIndex} s={s} types={types} mixed={b.mixed} unit={cycles ? cycleUnit : null} />)
          ) : (
            <div className="dim bd-pad">
              No shader-profiler samples for this pass (no shader work, or stalls not analysed yet). <AnalyseButton />
            </div>
          )}
          {inst ? <InstanceStalls st={inst} types={types} label={`Instance #${inst.actionId}${instFrame !== null ? ` (frame ${instFrame})` : ""}`} /> : null}
        </section>
      </Fold>
      <Fold id="pipes" title="Pipes" hint={pipeHint}>
        <div className="bd-flow">
          <Section title={hasPipeCycles ? "Issue and math pipes" : "Pipes"} note={hasPipeCycles ? `busy ${smUnit} · median per frame` : "% of peak · median, p5–p95"} breakable>
            {hasPipeCycles ? (
              <MathPipes issue={b.issueCycles} pipes={b.pipeCycles} elapsed={elapsed} unit={smUnit} smThroughput={smThroughput} />
            ) : (
              <>
                {pipesPct.map((m) => (
                  <StatBar key={m.name} m={m} lanes={lanes} max={100} />
                ))}
                {smThroughput !== null ? (
                  <div className="bd-kv" title="SM Throughput: the busiest SM unit's % of its peak (a max over units, not a sum of pipes)">
                    <span>SM Throughput</span>
                    <span className="num">{smThroughputText(smThroughput)}</span>
                  </div>
                ) : null}
              </>
            )}
          </Section>
        </div>
      </Fold>
      {memory}
    </div>
  );
}

/** Pass keys listed in the Shader block (most samples first). */
const SHADER_PASSES_SHOWN = 6;
/** Hot lines listed in the Shader block. */
const SHADER_HOT_LINES = 5;

function ShaderBody({ sb, types }: { sb: ShaderBreakdown; types: readonly StallType[] }) {
  const trace = useApp((s) => s.trace);
  const occ = sb.occupancy;
  const span = sb.spanNs ? sb.spanNs[1] - sb.spanNs[0] : 0;
  const unit = hasCycles(sb.stallScale) ? sb.stallScale.cycleUnit : null;
  const passes = sb.passes.slice(0, SHADER_PASSES_SHOWN);
  const lines = sb.hotspots?.lines.slice(0, SHADER_HOT_LINES) ?? [];
  const stored = sb.hotspots?.linesStored ?? 0;
  const sass = sb.hotspots?.sass ?? null;
  const [allLines, setAllLines] = useState(false);
  return (
    <div className="bd-selection-body">
      <div className="bd-context" title="Nsight per-shader warp occupancy: this shader's resident warps as a share of the GPU's warp slots (no per-SM data exists in GPU Trace).">
        {occ ? (
          <>
            Occupancy over {formatDuration(span)}: mean <b className="num">{occ.meanPct.toFixed(1)}%</b> of warp slots ({occ.meanWarps.toFixed(1)} warps/SM), max{" "}
            <b className="num">{occ.maxPct.toFixed(1)}%</b> ({occ.maxWarpsPerSm.toFixed(1)}/{occ.maxWarps}); resident {formatDuration(occ.presentNs)}
            {span > 0 ? ` (${Math.round((occ.presentNs / span) * 100)}% of the span)` : ""}, {occ.meanPctWhilePresent.toFixed(1)}% while resident.
          </>
        ) : (
          <span className="dim">No occupancy samples for this shader in the range (outside the analysis window, or not resident).</span>
        )}
      </div>
      {passes.length ? (
        <div className="bd-pad">
          <span className="dim">Passes: </span>
          {passes.map((k, i) => {
            const p = trace?.index.passByKey.get(k);
            const label = p && trace ? passDisplayLabel(p.label, passActionLabel(trace.index, trace.detail.actionNames, k)) : `pass ${k}`;
            const tip = passLabelTip(trace?.detail.passLabelNotes?.find((n) => n.passKey === k));
            return (
              <span key={k}>
                {i ? ", " : ""}
                <button type="button" className="linkish" onClick={() => selectPass(k)} title={tip ? `Select this pass\n\n${tip}` : "Select this pass"}>
                  {label}
                </button>
              </span>
            );
          })}
          {sb.passes.length > passes.length ? <span className="dim"> +{sb.passes.length - passes.length} more</span> : null}
        </div>
      ) : null}
      <div className="bd-subhead">
        Stalls · {sb.actionsAnalysed} analysed action{sb.actionsAnalysed === 1 ? "" : "s"}
        {unit ? " · ≈ cycles of this shader" : " · share of profiler samples"}
      </div>
      {sb.stalls ? <ShaderStallBar s={sb.stalls} types={types} mixed={sb.mixed} unit={unit} /> : <div className="dim bd-pad">No shader-profiler samples for this shader in the range.</div>}
      {lines.length ? (
        <>
          <div className="bd-subhead" title={sass ? `Nsight SASS counters of this shader over the analysis window: ${formatSassShort(sass)}` : undefined}>
            Hot lines{" "}
            <span className="dim" title="Hot lines are read once per shader, over the first analysed window that ran it: they cover that window, not the selection.">
              ({sb.hotspots ? `read over ${(sb.hotspots.windowStartNs / 1e6).toFixed(2)}–${(sb.hotspots.windowEndNs / 1e6).toFixed(2)} ms` : "analysis window"})
            </span>
            {sass ? <span className="dim"> · {formatSassShort(sass)}</span> : null}
          </div>
          {lines.map((l) => {
            const div = l.sass && l.sass.instExecuted > 0 ? l.sass.activeThreadsPerWarp : null;
            return (
              <div
                key={l.rank}
                className={`bd-hotline${sass ? " sass" : ""}`}
                title={`${l.file}${l.line !== null ? `:${l.line}` : ""}\n${formatCount(l.samples)} samples · ${l.pctOfShader.toFixed(1)}% of this shader${l.sass ? `\n${formatSassShort(l.sass)} (Nsight)` : ""}`}
              >
                <span className="num">{l.pctOfShader.toFixed(1)}%</span>
                <span className="ellip mono">{l.lineText?.trim() || `${l.file}${l.line !== null ? `:${l.line}` : ""}`}</span>
                {sass ? (
                  <span className={`num${div !== null && div < DIVERGENT_THREADS ? " ti-warn" : " dim"}`} title="Active threads per warp on this line (Nsight)">
                    {div !== null ? `${div.toFixed(1)} thr` : "–"}
                  </span>
                ) : null}
                <SourceLineLink file={l.file} line={l.line} />
              </div>
            );
          })}
        </>
      ) : null}
      {stored > 0 && trace ? (
        <details className="sl-details" open={allLines} onToggle={(e) => setAllLines((e.target as HTMLDetailsElement).open)}>
          <summary className="bd-subhead">
            All {formatCount(stored)} lines with data{sass ? " · executed instructions, active threads per warp" : ""}
          </summary>
          {allLines ? <ShaderLinesTable traceId={trace.detail.meta.id} shaderIndex={sb.shaderIndex} types={types} /> : null}
        </details>
      ) : null}
    </div>
  );
}

/** The "Shader" block of the shader selected in "Shaders in flight" (null without one). */
function ShaderBlock() {
  const trace = useApp((s) => s.trace);
  const shader = useApp((s) => s.selectedShader);
  const shaders = useApp((s) => s.occupancyShaders);
  const sb = useApp((s) => s.shaderBreakdown);
  const status = useApp((s) => s.shaderBreakdownStatus);
  const error = useApp((s) => s.shaderBreakdownError);
  const range = useApp((s) => s.frameRange);
  const timeRange = useApp((s) => s.timeRange);
  const types = useApp((s) => s.stallTypes);
  if (!trace || shader === null) return null;
  const info = shaders.find((x) => x.shaderIndex === shader);
  const fresh = sb !== null && sb.shaderIndex === shader;
  const name = fresh ? sb!.name : (info?.name ?? `shader ${shader}`);
  const stage = fresh ? sb!.stage : (info?.stage ?? "");
  let content: React.ReactNode;
  if (status === "error" && !fresh) content = <div className="err-inline bd-pad">Shader breakdown failed: {error}</div>;
  else if (!fresh) content = <div className="dim bd-pad">{status === "loading" ? "Loading…" : ""}</div>;
  else content = <ShaderBody sb={sb!} types={types.length ? types : []} />;
  return (
    <details className="bd-selection bd-shader-sel" open>
      <summary>
        <b>Shader · {name}</b>
        {stage ? <span className="badge bd-stage">{STAGE_SHORT[stage] ?? stage.slice(0, 2).toUpperCase()}</span> : null}
        <span className="dim ellip" title={info?.metricName}>
          {selectionText({ timeRange, frameRange: range }, trace.detail.frames.length)}
          {fresh && sb!.occupancy ? ` · ${sb!.occupancy.meanPct.toFixed(1)}% of warp slots` : ""}
        </span>
        <span className="spacer" />
        <button
          type="button"
          className="icon-btn"
          title="Clear the shader selection"
          aria-label="Clear the shader selection"
          onClick={(e) => {
            e.preventDefault();
            selectShader(null);
          }}
        >
          ×
        </button>
      </summary>
      {content}
    </details>
  );
}

export function BreakdownPanel({ active }: { active: boolean }) {
  const trace = useApp((s) => s.trace);
  const passKey = useApp((s) => s.selection.passKey);
  const frameRange = useApp((s) => s.frameRange);
  const timeRange = useApp((s) => s.timeRange);
  const analysis = useApp((s) => s.analysis);
  const b = useApp((s) => s.breakdown);
  const forQ = useApp((s) => s.breakdownFor);
  const status = useApp((s) => s.breakdownStatus);
  const error = useApp((s) => s.breakdownError);
  const selectedShader = useApp((s) => s.selectedShader);
  const defs = useApp((s) => s.categoryDefs);
  const lanes = useMemo(() => laneLookup(backendCategories()), [defs]);

  const pass = passKey !== null ? trace?.index.passByKey.get(passKey) ?? null : null;
  const label = pass && trace ? passDisplayLabel(pass.label, passActionLabel(trace.index, trace.detail.actionNames, pass.key)) : null;
  const labelTip = pass && trace ? passLabelTip(trace.detail.passLabelNotes?.find((n) => n.passKey === pass.key)) : null;
  const fresh = b !== null && forQ !== null && trace !== null && forQ.traceId === trace.id && forQ.passKey === passKey;
  const nFrames = trace?.detail.frames.length ?? 0;
  const selText = selectionText({ timeRange, frameRange }, nFrames);
  const selSpan = selectionSpan({ timeRange });
  const partialSel = !!trace && overlapsPartial(analysis, selSpan ? selSpan[0] : 0, selSpan ? selSpan[1] : trace.detail.meta.durationNs);

  let body: React.ReactNode;
  const selection = active && trace && timeRange ? <Selection open={passKey === null} lanes={lanes} /> : null;
  if (!active) body = null;
  else if (!trace) body = <div className="empty">No trace open.</div>;
  else if (passKey === null && analysis.state === "none" && timeRange)
    body = (
      <>
        <AnalyseCta reason="This trace has no SM breakdown yet." />
        {selection}
      </>
    );
  else if (passKey === null)
    body = selection ?? <div className="empty">Select a pass in the timeline or the Pass stats table to see where its SM cycles went, or drag on the timeline for the cycles of a time range.</div>;
  else if (analysis.state === "none") body = <AnalyseCta reason="This trace has no SM breakdown yet." />;
  else if (status === "error" && !fresh) body = <div className="empty err-inline">Breakdown failed: {error}</div>;
  else if (!fresh) body = <div className="empty">{status === "loading" ? "Loading…" : ""}</div>;
  else if (b!.framesAnalysed === 0)
    body = (
      <AnalyseCta
        reason={`This pass did not run inside the analysed window (${analysis.frames} frame${analysis.frames === 1 ? "" : "s"}${analysis.state === "partial" ? ", partial" : ""}).`}
      />
    );
  else if ((b!.pending ?? 0) > 0)
    body = (
      <div className="bd-body">
        <div
          className="dim bd-pad pending"
          title="A part of the pass is selected: each analysed instance counts over that part, with Nsight's value of each metric over it (one value per instance and metric, loaded on demand); no estimate is shown meanwhile."
        >
          {forQ?.slice ? sliceText(forQ.slice) : "Slice"}: … Nsight values loading ({formatCount(b!.pending!)} left over {formatCount(b!.clippedSpans?.length ?? 0)} instance
          {(b!.clippedSpans?.length ?? 0) === 1 ? "" : "s"})
        </div>
      </div>
    );
  else body = <Content b={b!} lanes={lanes} slice={forQ?.slice ?? null} memory={passKey !== null ? <PassMemory passKey={passKey} /> : null} />;
  // the pass's memory fold sits at the end of Content; without Content (not analysed, loading) it follows the message
  const inContent = passKey !== null && analysis.state !== "none" && fresh && b!.framesAnalysed > 0 && !((b!.pending ?? 0) > 0);
  if (active && trace && passKey !== null && !inContent)
    body = (
      <>
        {body}
        <div className="bd-body">
          <PassMemory passKey={passKey} />
        </div>
      </>
    );
  if (selection && passKey !== null) body = (
    <>
      {selection}
      {body}
    </>
  );
  // shader selected in "Shaders in flight": its block first (alone when nothing else is selected)
  if (active && trace && selectedShader !== null)
    body =
      passKey === null && !selection ? (
        <ShaderBlock />
      ) : (
        <>
          <ShaderBlock />
          {body}
        </>
      );

  return (
    <section className={`panel bd-panel${status === "loading" ? " updating" : ""}`} aria-label="Breakdown">
      <div className="panel-bar">
        <PanelTabs />
        {label ? (
          <span className="bd-title ellip" title={labelTip ? `${label}\n\n${labelTip}` : label}>
            {label}
          </span>
        ) : null}
        <span className="dim">{trace ? selText : ""}</span>
        {partialSel ? (
          <span className="badge warn" title="Part of this range is only partly analysed (an analysis is running, or was cancelled / failed there): the figures cover what was read and may change.">
            partly analysed
          </span>
        ) : null}
        <span className="spacer" />
        {status === "loading" ? <span className="updating-label">updating…</span> : null}
      </div>
      <div className="progress-line" />
      <div className="bd-scroll">{body}</div>
    </section>
  );
}
