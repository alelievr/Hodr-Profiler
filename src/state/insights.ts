// Insights and agent transcripts on the shell side, pure (no DOM, node-testable): insight scope → timeline spans,
// filters, evidence targets and labels, tool-call summaries, source links, and the markdown-lite parser used by
// the Claude panel.

import type { Evidence, Frame, Insight, InsightScope, SourceRef } from "../api/types.ts";
import { INSIGHT_SEVERITIES, NO_FRAME } from "../api/types.ts";
import type { TimelineAnnotation, TimelineAnnotations, ViewRange } from "../timeline/types.ts";
import type { TraceIndex } from "./traceIndex.ts";

// ---------------------------------------------------------------------------------------------------------
// Severity / category

export const SEVERITY_COLOR: Record<string, string> = {
  high: "#f85149",
  medium: "#f0883e",
  low: "#d29922",
  info: "#4c9ffe",
};

export function severityRank(s: string): number {
  const i = (INSIGHT_SEVERITIES as readonly string[]).indexOf(s);
  return i < 0 ? 0 : i;
}

export function severityColor(s: string): string {
  return SEVERITY_COLOR[s] ?? SEVERITY_COLOR.info;
}

const CATEGORY_LABEL: Record<string, string> = {
  memory_latency: "memory latency",
  memory_throughput: "memory throughput",
  shared_memory_mio: "shared memory / MIO",
  alu_execution: "ALU / execution",
  warp_sync: "warp sync",
  front_end: "front end",
  occupancy: "occupancy",
  frame: "frame",
  idle_gap: "idle gap",
  sync: "sync",
};

export function categoryLabel(c: string): string {
  return CATEGORY_LABEL[c] ?? c.replace(/_/g, " ");
}

/** Count per severity, most severe first, e.g. [["high", 1], ["low", 2]] (zero counts omitted). */
export function severityCounts(list: readonly Insight[]): [string, number][] {
  const m = new Map<string, number>();
  for (const i of list) m.set(i.severity, (m.get(i.severity) ?? 0) + 1);
  return [...m.entries()].sort((a, b) => severityRank(b[0]) - severityRank(a[0]));
}

// ---------------------------------------------------------------------------------------------------------
// Scope → time spans

/** Most spans drawn per insight (a pass over thousands of frames). */
export const MAX_SPANS_PER_INSIGHT = 5000;

export interface TraceTimes {
  index: TraceIndex;
  frames: readonly Frame[];
  durationNs: number;
}

/** [t0, t1] of an inclusive frame range (frames looked up by index, clamped), or null. */
export function framesTime(frames: readonly Frame[], a: number, b: number): [number, number] | null {
  if (!frames.length) return null;
  const lo = Math.max(0, Math.min(frames.length - 1, Math.min(a, b)));
  const hi = Math.max(0, Math.min(frames.length - 1, Math.max(a, b)));
  return [frames[lo].startNs, frames[hi].endNs];
}

/**
 * Flat [t0, t1, …] spans of a scope: time range > action > pass instances (inside the frame range when given) >
 * frame range > the whole trace.
 */
export function scopeSpans(scope: Partial<InsightScope>, t: TraceTimes): number[] {
  const { index: idx } = t;
  if (scope.timeRange) return [scope.timeRange.t0Ns, scope.timeRange.t1Ns];
  if (scope.actionId !== undefined && scope.actionId !== null && scope.actionId >= 0 && scope.actionId < idx.count) {
    return [idx.start[scope.actionId], idx.end[scope.actionId]];
  }
  if (scope.passKey !== undefined && scope.passKey !== null) {
    const ids = idx.byPass.get(scope.passKey);
    const out: number[] = [];
    if (ids) {
      const fr = scope.frameRange;
      for (let i = 0; i < ids.length && out.length < 2 * MAX_SPANS_PER_INSIGHT; i++) {
        const a = ids[i];
        if (fr) {
          const f = idx.frame[a];
          if (f === NO_FRAME || f < fr.start || f > fr.end) continue;
        }
        out.push(idx.start[a], idx.end[a]);
      }
    }
    if (out.length) return out;
  }
  if (scope.frameRange) {
    const tr = framesTime(t.frames, scope.frameRange.start, scope.frameRange.end);
    if (tr) return tr;
  }
  return [0, t.durationNs];
}

/** Time hull of flat spans, or null. */
export function spansHull(spans: ArrayLike<number>): [number, number] | null {
  let a = Infinity;
  let b = -Infinity;
  for (let i = 0; i + 1 < spans.length; i += 2) {
    a = Math.min(a, spans[i], spans[i + 1]);
    b = Math.max(b, spans[i], spans[i + 1]);
  }
  return a <= b ? [a, b] : null;
}

export function spansOverlap(spans: ArrayLike<number>, v: ViewRange): boolean {
  for (let i = 0; i + 1 < spans.length; i += 2) if (Math.max(spans[i], spans[i + 1]) >= v.startNs && Math.min(spans[i], spans[i + 1]) <= v.endNs) return true;
  return false;
}

/** The timeline's annotation row for a trace's insights (one item per insight, id = insight id). */
export function insightAnnotations(list: readonly Insight[], t: TraceTimes): TimelineAnnotations {
  const items: TimelineAnnotation[] = list.map((ins) => ({
    id: ins.id,
    spans: Float64Array.from(scopeSpans(ins.scope, t)),
    color: severityColor(ins.severity),
    title: ins.title,
    detail: ins.finding,
    meta: `${ins.severity} · ${categoryLabel(ins.category)} · confidence ${ins.confidence}${ins.headroom ? ` · headroom ${fmtPct(ins.headroom.conservativePct)}–${fmtPct(ins.headroom.optimisticPct)}%` : ""}`,
  }));
  return { label: "Insights", items };
}

// ---------------------------------------------------------------------------------------------------------
// Filters

export type InsightFilter = "all" | "pass" | "view";

/** Passes an insight is about: its scope's pass and every evidence pass. */
export function insightPasses(ins: Insight): Set<number> {
  const s = new Set<number>();
  if (ins.scope.passKey !== undefined && ins.scope.passKey !== null) s.add(ins.scope.passKey);
  for (const e of ins.evidence) if (e.passKey !== undefined && e.passKey !== null) s.add(e.passKey);
  return s;
}

export function filterInsights(
  list: readonly Insight[],
  filter: InsightFilter,
  ctx: { passKey: number | null; view: ViewRange | null; spansOf: (ins: Insight) => ArrayLike<number> },
): Insight[] {
  if (filter === "pass") return ctx.passKey === null ? [] : list.filter((i) => insightPasses(i).has(ctx.passKey as number));
  if (filter === "view") {
    const v = ctx.view;
    return v ? list.filter((i) => spansOverlap(ctx.spansOf(i), v)) : [...list];
  }
  return [...list];
}

/** Most severe first, then newest. */
export function sortInsights(list: readonly Insight[]): Insight[] {
  return [...list].sort((a, b) => severityRank(b.severity) - severityRank(a.severity) || b.createdAtMs - a.createdAtMs || b.id - a.id);
}

// ---------------------------------------------------------------------------------------------------------
// Evidence

export interface EvidenceTarget {
  passKey: number | null;
  actionId: number | null;
  frames: [number, number] | null;
  timeRange: [number, number] | null;
  metric: string | null;
}

/** What an evidence chip selects: its own pass / action / range / frames, defaulting to the insight's scope. */
export function evidenceTarget(ev: Evidence, scope: InsightScope): EvidenceTarget {
  const pk = ev.passKey ?? scope.passKey ?? null;
  const act = ev.actionId ?? (ev.passKey === undefined ? (scope.actionId ?? null) : null);
  const fr = ev.frames ?? scope.frameRange ?? null;
  const tr =
    ev.t0Ns !== undefined && ev.t1Ns !== undefined
      ? ([ev.t0Ns, ev.t1Ns] as [number, number])
      : ev.passKey === undefined && ev.actionId === undefined && scope.timeRange
        ? ([scope.timeRange.t0Ns, scope.timeRange.t1Ns] as [number, number])
        : null;
  const metric = ev.kind === "metric" || ev.kind === "occupancy" || ev.kind === "stall" ? (ev.metric ?? null) : null;
  return { passKey: pk, actionId: act, frames: fr ? [fr.start, fr.end] : null, timeRange: tr, metric };
}

const UNIT_LABEL: Record<string, string> = { us: "µs", ns: "ns", ms: "ms", "%": "%", ratio_percent: "%", ratio: "", percent: "%" };

export function unitLabel(u: string): string {
  return UNIT_LABEL[u] ?? u;
}

export function fmtNum(v: number): string {
  if (!Number.isFinite(v)) return "–";
  if (Math.abs(v) >= 10000) return Math.round(v).toLocaleString("en-US");
  const t = v.toFixed(2);
  return t.includes(".") ? t.replace(/0+$/, "").replace(/\.$/, "") : t;
}

export function fmtPct(v: number): string {
  return Number.isFinite(v) ? (Math.abs(v) >= 10 ? v.toFixed(0) : v.toFixed(1).replace(/\.0$/, "")) : "–";
}

function withUnit(v: number, unit: string): string {
  const u = unitLabel(unit);
  return u === "%" ? `${fmtNum(v)}%` : u ? `${fmtNum(v)} ${u}` : fmtNum(v);
}

/** Chip text, e.g. "GPU time 423.74 µs", "Long Scoreboard 86.8%", "idle 654.6 µs". */
export function evidenceLabel(ev: Evidence): string {
  const v = withUnit(ev.value, ev.unit);
  switch (ev.kind) {
    case "pass_time":
      return `GPU time ${v}`;
    case "gap":
      return `idle ${v}`;
    case "stall":
      return `${ev.metric ?? "stall"} ${v}${ev.shaderIndex !== undefined ? ` · shader ${ev.shaderIndex}` : ""}`;
    default:
      return `${ev.metric ?? ev.kind} ${v}`;
  }
}

/** Checked by the server: |claimed − actual| ≤ tolerance. null when not checked. */
export function evidenceVerified(ev: Evidence): boolean | null {
  if (ev.actual === undefined || ev.actual === null) return null;
  const tol = ev.tolerance ?? 0;
  return Math.abs(ev.value - ev.actual) <= tol + 1e-9;
}

/** Tooltip of an evidence chip. */
export function evidenceTitle(ev: Evidence, scope: InsightScope, passLabel: (k: number) => string | null): string {
  const t = evidenceTarget(ev, scope);
  const lines = [`${ev.kind}: ${evidenceLabel(ev)}`];
  if (ev.actual !== undefined) lines.push(`checked: ${withUnit(ev.actual, ev.unit)}${ev.tolerance !== undefined ? ` ± ${fmtNum(ev.tolerance)}` : ""}`);
  if (t.passKey !== null) lines.push(`pass ${t.passKey}${passLabel(t.passKey) ? ` · ${passLabel(t.passKey)}` : ""}`);
  if (t.actionId !== null) lines.push(`action #${t.actionId}`);
  if (t.frames) lines.push(t.frames[0] === t.frames[1] ? `frame ${t.frames[0]}` : `frames ${t.frames[0]}–${t.frames[1]}`);
  if (t.timeRange) lines.push(`${fmtNum(t.timeRange[0] / 1000)}–${fmtNum(t.timeRange[1] / 1000)} µs`);
  lines.push("click: select and zoom the timeline");
  return lines.join("\n");
}

// ---------------------------------------------------------------------------------------------------------
// Source references

/** Repo-relative path joined to the repo root, "/" separators. */
export function sourcePath(repo: string | null | undefined, ref: SourceRef): string {
  const file = ref.file.replace(/\\/g, "/").replace(/^\/+/, "");
  if (!repo) return file;
  return `${repo.replace(/\\/g, "/").replace(/\/+$/, "")}/${file}`;
}

/** Where a reference was found ("unresolved" for references stored without a check). */
export function sourceOrigin(ref: SourceRef): "repo" | "trace" | "unresolved" {
  return ref.origin === "repo" || ref.origin === "trace" ? ref.origin : "unresolved";
}

/** `vscode://file/<abs path>:<line>`: only for references found in the repo (null otherwise / without a repo). */
export function vscodeUrl(repo: string | null | undefined, ref: SourceRef): string | null {
  if (!repo || sourceOrigin(ref) !== "repo") return null;
  const p = sourcePath(repo, ref);
  return `vscode://file/${encodeURI(p)}${ref.line ? `:${ref.line}` : ""}`;
}

/** "gather_far:425" for a trace shader file named by its entry point (the module name goes to the tooltip), else
 *  "path/file.ext:line". */
export function sourceLabel(ref: SourceRef): string {
  const line = ref.line ? `:${ref.line}` : "";
  if (ref.shader && sourceOrigin(ref) === "trace") return `${ref.shader}${line}`;
  return `${ref.file.replace(/\\/g, "/")}${line}`;
}

// ---------------------------------------------------------------------------------------------------------
// Tool calls

const str = (v: unknown): string | null => (typeof v === "string" ? v : typeof v === "number" || typeof v === "boolean" ? String(v) : null);

function framesOf(i: Record<string, unknown>): string {
  const a = i.frame_start ?? i.frameStart;
  const b = i.frame_end ?? i.frameEnd;
  const f = i.frame;
  if (typeof a === "number" && typeof b === "number") return a === b ? `frame ${a}` : `frames ${a}–${b}`;
  if (typeof f === "number") return `frame ${f}`;
  return "";
}

/** One-line summary of a tool call's input. */
export function toolSummary(name: string, input: Record<string, unknown> | null | undefined, passLabel?: (k: number) => string | null): string {
  const i = input ?? {};
  const parts: string[] = [];
  const pk = i.pass_key ?? i.passKey;
  if (name === "Read") return [str(i.file_path), i.offset !== undefined ? `from line ${str(i.offset)}` : ""].filter(Boolean).join(" · ");
  if (name === "Grep") return [str(i.pattern) ? `/${str(i.pattern)}/` : "", str(i.path) ?? "", str(i.glob) ?? ""].filter(Boolean).join(" · ");
  if (name === "Glob") return [str(i.pattern) ?? "", str(i.path) ?? ""].filter(Boolean).join(" · ");
  if (name === "report_insight") return str(i.title) ?? "";
  if (typeof pk === "number") {
    const l = passLabel?.(pk);
    parts.push(l ? `${l} (pass ${pk})` : `pass ${pk}`);
  } else if (typeof i.pass_label === "string") parts.push(i.pass_label);
  if (typeof i.action_id === "number") parts.push(`action #${i.action_id}`);
  if (typeof i.metric === "string") parts.push(i.metric);
  if (typeof i.t0_ns === "number" && typeof i.t1_ns === "number") parts.push(`${fmtNum(i.t0_ns / 1000)}–${fmtNum(i.t1_ns / 1000)} µs`);
  const fr = framesOf(i);
  if (fr) parts.push(fr);
  if (typeof i.shader_index === "number") parts.push(`shader ${i.shader_index}`);
  if (typeof i.entry_point === "string") parts.push(`entry ${i.entry_point}`);
  if (parts.length) return parts.join(" · ");
  const rest = Object.entries(i)
    .filter(([k]) => k !== "trace")
    .map(([k, v]) => `${k}=${str(v) ?? JSON.stringify(v)}`)
    .join(" ");
  return rest.length > 90 ? `${rest.slice(0, 89)}…` : rest;
}

/** Tool display name (MCP prefix dropped if any). */
export function toolDisplayName(name: string): string {
  return name.replace(/^mcp__hodr-profiler__/, "");
}

// ---------------------------------------------------------------------------------------------------------
// Markdown-lite (paragraphs, headings, bold, italic, inline code, code blocks, lists)

export type Inline = { t: "text" | "b" | "i" | "code"; s: string };
export type MdBlock = { type: "p" | "h"; inl: Inline[] } | { type: "ul" | "ol"; items: Inline[][] } | { type: "code"; text: string };

/** Inline spans: `code`, **bold**, *italic* / _italic_; links [t](u) become their text. */
export function parseInline(src: string): Inline[] {
  const out: Inline[] = [];
  const s = src.replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, "$1");
  const re = /(`[^`]+`)|(\*\*[^*]+\*\*)|(__[^_]+__)|(\*[^*\s][^*]*\*)|(\b_[^_\s][^_]*_\b)/g;
  let last = 0;
  let m: RegExpExecArray | null;
  const push = (t: Inline["t"], v: string) => {
    if (!v) return;
    const prev = out[out.length - 1];
    if (prev && prev.t === t && t === "text") prev.s += v;
    else out.push({ t, s: v });
  };
  while ((m = re.exec(s))) {
    push("text", s.slice(last, m.index));
    const tok = m[0];
    if (m[1]) push("code", tok.slice(1, -1));
    else if (m[2] || m[3]) push("b", tok.slice(2, -2));
    else push("i", tok.slice(1, -1));
    last = m.index + tok.length;
  }
  push("text", s.slice(last));
  return out;
}

export function parseMarkdown(src: string): MdBlock[] {
  const lines = src.replace(/\r\n?/g, "\n").split("\n");
  const blocks: MdBlock[] = [];
  let para: string[] = [];
  let list: { type: "ul" | "ol"; items: string[] } | null = null;
  const flushPara = () => {
    if (para.length) blocks.push({ type: "p", inl: parseInline(para.join(" ")) });
    para = [];
  };
  const flushList = () => {
    if (list) blocks.push({ type: list.type, items: list.items.map(parseInline) });
    list = null;
  };
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const fence = /^\s*```/.exec(line);
    if (fence) {
      flushPara();
      flushList();
      const body: string[] = [];
      i++;
      while (i < lines.length && !/^\s*```/.test(lines[i])) body.push(lines[i++]);
      blocks.push({ type: "code", text: body.join("\n") });
      continue;
    }
    if (!line.trim()) {
      flushPara();
      flushList();
      continue;
    }
    const h = /^\s{0,3}#{1,6}\s+(.*)$/.exec(line);
    if (h) {
      flushPara();
      flushList();
      blocks.push({ type: "h", inl: parseInline(h[1]) });
      continue;
    }
    const ul = /^\s*[-*+]\s+(.*)$/.exec(line);
    const ol = /^\s*\d+[.)]\s+(.*)$/.exec(line);
    if (ul || ol) {
      flushPara();
      const type = ul ? "ul" : "ol";
      if (list && list.type !== type) flushList();
      if (!list) list = { type, items: [] };
      list.items.push((ul ?? ol)![1]);
      continue;
    }
    if (list && /^\s{2,}\S/.test(line)) {
      list.items[list.items.length - 1] += ` ${line.trim()}`;
      continue;
    }
    flushList();
    para.push(line.trim());
  }
  flushPara();
  flushList();
  return blocks;
}
