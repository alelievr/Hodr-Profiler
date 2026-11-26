// Analyse on demand (docs/FEATURE3_PASS_BREAKDOWN.md "Analysis job"): every "not analysed" text starts the analysis
// of what it stands for. A timeline veil label analyses its gap's visible part, the SM breakdown menu and the
// Breakdown tab the selected time range (else the visible range), capped to an MCP-time budget by the backend's
// estimate (estimate_analysis: store reads only). While the job runs, its window shows "analysing… n%" over the
// category rows and in the job chip; job-done refreshes the analysis state (breakdownActions.onAnalyzeDone).

import { api } from "../api/client.ts";
import type { AnalysisEstimate } from "../api/types.ts";
import type { AnalysingMark } from "../timeline/TimelineRenderer.ts";
import { app } from "./app.ts";
import type { AppState, JobView } from "./app.ts";
import { startAnalyzeWindow } from "./actions.ts";
import { selectionSpan } from "./selRange.ts";

/** Nsight-call budget of one click (the backend moves the window's end earlier to fit it). */
export const ANALYSE_BUDGET_MS = 120_000;
/** Hover estimates are asked this long after the hover settles. */
const ESTIMATE_DEBOUNCE_MS = 120;

/** Counters (UI automation). */
export const analyseStats = { estimates: 0, starts: 0, skippedDuplicates: 0 };

const ACTIVE = new Set(["starting", "queued", "running", "cancelling"]);

/** The analyze job of the open trace that is queued or running, or null. */
export function runningAnalyze(s: Pick<AppState, "jobs" | "trace">): JobView | null {
  const id = s.trace?.id ?? null;
  return s.jobs.find((j) => j.kind === "analyze" && ACTIVE.has(j.status) && (j.traceId === null || j.traceId === id)) ?? null;
}

/** "analysing… 42%" / "analysing · stalls 3/10" / "analysis queued" of a job. */
export function analysingLabel(j: JobView): string {
  if (j.status === "queued" || j.phase === "queued") return "analysis queued";
  if (j.status === "starting") return "analysing…";
  const pct = j.total > 0 ? ` ${Math.round((j.done / j.total) * 100)}%` : "";
  const ph = j.phase && j.phase !== "starting" ? ` · ${j.phase}` : "";
  return `analysing…${ph}${pct}`;
}

/** Where the running analysis is: its explicit window, else the partially analysed spans' hull (default window). */
export function analysingMark(s: Pick<AppState, "jobs" | "trace" | "analysis">): AnalysingMark | null {
  const j = runningAnalyze(s);
  if (!j) return null;
  let w = j.window ?? null;
  if (!w) {
    const p = s.analysis.partial ?? [];
    if (p.length) w = [Math.min(...p.map((x) => x.startNs)), Math.max(...p.map((x) => x.endNs))];
    else if (s.analysis.windowStartNs !== null && s.analysis.windowEndNs !== null && s.analysis.state !== "done") w = [s.analysis.windowStartNs, s.analysis.windowEndNs];
  }
  return w && w[1] > w[0] ? { startNs: w[0], endNs: w[1], label: analysingLabel(j) } : null;
}

/** [t0, t1) clipped to the trace and to `view` when given; null when empty. */
export function clipSpan(t0: number, t1: number, durationNs: number, view?: { startNs: number; endNs: number } | null): [number, number] | null {
  let a = Math.max(0, Math.min(t0, t1));
  let b = Math.min(durationNs, Math.max(t0, t1));
  if (view) {
    a = Math.max(a, view.startNs);
    b = Math.min(b, view.endNs);
  }
  return b > a ? [a, b] : null;
}

/** Whether a running analyze job already covers [t0, t1). */
export function coveredByRunning(s: Pick<AppState, "jobs" | "trace" | "analysis">, t0: number, t1: number): boolean {
  const m = analysingMark(s);
  return !!m && m.startNs <= t0 && m.endNs >= t1;
}

function fmtMs(ns: number): string {
  const v = ns / 1e6;
  return Math.abs(v) >= 100 ? v.toFixed(1) : v.toFixed(2);
}

function fmtCost(ms: number): string {
  if (ms < 1000) return "< 1 s";
  if (ms < 90_000) return `≈ ${Math.round(ms / 1000)} s`;
  return `≈ ${(ms / 60_000).toFixed(1)} min`;
}

/** Tooltip lines of an estimate (pure; tested in selftest). */
export function estimateLines(e: AnalysisEstimate, clippedToView: boolean, running: boolean): string[] {
  const lines = [`Click to analyse ${fmtMs(e.t0Ns)}–${fmtMs(e.capped ? e.t1Ns : e.requestedT1Ns)} ms${clippedToView ? " (the visible part)" : ""}`];
  if (running) lines.push("An analysis is running: this one queues after it.");
  lines.push(`${fmtCost(e.estimatedMs)} of Nsight calls · ${e.actions.toLocaleString()} action${e.actions === 1 ? "" : "s"} in ${e.frames} frame${e.frames === 1 ? "" : "s"}`);
  if (e.capped)
    lines.push(`Capped to the ${Math.round(ANALYSE_BUDGET_MS / 1000)} s budget: stops at ${fmtMs(e.t1Ns)} ms (the rest needs ${fmtCost(e.requestedMs)}); click again for more.`);
  if (e.estimatedMs <= 0 && e.actions === 0) lines.push("Nothing left to read here (no action with metric coverage).");
  if (e.occupancySkipped) lines.push("“Shaders in flight” is read from the trace start: too far away, it stays unread for this window.");
  lines.push("Runs in the background; cancel keeps what it read.");
  return lines;
}

// ---------------------------------------------------------------------------------------------------------
// The timeline sink (TimelineRenderer, registered by the timeline host)

export interface AnalyseSink {
  setAnalysing(a: AnalysingMark | null): void;
  setAnalyseTip(lines: string[] | null): void;
}
let sink: AnalyseSink | null = null;
let shownMark: AnalysingMark | null = null;

export function registerAnalyseSink(s: AnalyseSink | null): void {
  sink = s;
  s?.setAnalysing(shownMark);
}

// ---------------------------------------------------------------------------------------------------------
// Start

/** Analyse [t0, t1) of the open trace, capped to the budget. Duplicates (a running job covering it) are skipped. */
export async function analyseSpan(t0: number, t1: number): Promise<void> {
  const s = app.get();
  const t = s.trace;
  if (!t) return;
  const sp = clipSpan(t0, t1, t.detail.meta.durationNs);
  if (!sp) return;
  if (coveredByRunning(s, sp[0], sp[1])) {
    analyseStats.skippedDuplicates++;
    return;
  }
  let w: [number, number] = sp;
  try {
    const e = await api.estimateAnalysis(t.id, sp[0], sp[1], ANALYSE_BUDGET_MS);
    if (e.t1Ns > e.t0Ns) w = [e.t0Ns, e.t1Ns];
  } catch {
    /* older backend: the whole span (the backend clips it to the coverage) */
  }
  if (app.get().trace !== t) return;
  if (coveredByRunning(app.get(), w[0], w[1])) {
    analyseStats.skippedDuplicates++;
    return;
  }
  analyseStats.starts++;
  await startAnalyzeWindow(w[0], w[1]);
}

/** Click on a timeline "not analysed" label: the gap's visible part. */
export function analyseGap(gap: { startNs: number; endNs: number }): void {
  const s = app.get();
  const t = s.trace;
  if (!t) return;
  const sp = clipSpan(gap.startNs, gap.endNs, t.detail.meta.durationNs, s.visibleRange);
  if (sp) void analyseSpan(sp[0], sp[1]);
}

/** The selected time range, else the visible range: what the "Analyse" buttons analyse. */
export function selectionOrView(s: Pick<AppState, "trace" | "timeRange" | "visibleRange">): [number, number] | null {
  const t = s.trace;
  if (!t) return null;
  const sel = selectionSpan(s);
  const v = s.visibleRange;
  const sp = sel ?? (v ? [v.startNs, v.endNs] : [0, t.detail.meta.durationNs]);
  return clipSpan(sp[0], sp[1], t.detail.meta.durationNs);
}

/** "Analyse" in the SM breakdown menu / the Breakdown tab: the selection, else the visible range. */
export function analyseSelectionOrView(): void {
  const sp = selectionOrView(app.get());
  if (sp) void analyseSpan(sp[0], sp[1]);
}

// ---------------------------------------------------------------------------------------------------------
// Hover estimates

const estCache = new Map<string, AnalysisEstimate>();
let hoverKey = "";
let hoverTimer: ReturnType<typeof setTimeout> | undefined;

/** Estimate of [t0, t1) (cached per trace and span; analysis changes clear the cache). */
export async function estimateSpan(t0: number, t1: number): Promise<AnalysisEstimate | null> {
  const t = app.get().trace;
  if (!t) return null;
  const key = `${t.id}|${t0}|${t1}`;
  const hit = estCache.get(key);
  if (hit) return hit;
  analyseStats.estimates++;
  try {
    const e = await api.estimateAnalysis(t.id, t0, t1, ANALYSE_BUDGET_MS);
    estCache.set(key, e);
    return e;
  } catch {
    return null;
  }
}

/** Hover over a timeline "not analysed" label (null: left it): the tooltip shows the estimate. */
export function hoverGap(gap: { startNs: number; endNs: number } | null): void {
  clearTimeout(hoverTimer);
  const s = app.get();
  const t = s.trace;
  if (!gap || !t) {
    hoverKey = "";
    sink?.setAnalyseTip(null);
    return;
  }
  const sp = clipSpan(gap.startNs, gap.endNs, t.detail.meta.durationNs, s.visibleRange);
  if (!sp) {
    sink?.setAnalyseTip(["Nothing of this span is visible."]);
    return;
  }
  const clipped = sp[0] > Math.max(0, gap.startNs) || sp[1] < Math.min(t.detail.meta.durationNs, gap.endNs);
  const key = `${t.id}|${sp[0]}|${sp[1]}`;
  hoverKey = key;
  const running = runningAnalyze(s) !== null;
  sink?.setAnalyseTip([`Click to analyse ${fmtMs(sp[0])}–${fmtMs(sp[1])} ms${clipped ? " (the visible part)" : ""}`, "estimating the cost…"]);
  hoverTimer = setTimeout(() => {
    void estimateSpan(sp[0], sp[1]).then((e) => {
      if (hoverKey !== key) return;
      sink?.setAnalyseTip(e ? estimateLines(e, clipped, running) : [`Click to analyse ${fmtMs(sp[0])}–${fmtMs(sp[1])} ms`, "(no estimate from this backend)"]);
    });
  }, ESTIMATE_DEBOUNCE_MS);
}

let watching = false;
/** Follow jobs / analysis: the timeline's "analysing… n%" mark; analysis changes drop cached estimates. */
export function initAnalyseWindow(): void {
  if (watching) return;
  watching = true;
  let prev = app.get();
  app.subscribe(() => {
    const s = app.get();
    if (s.jobs !== prev.jobs || s.analysis !== prev.analysis || s.trace !== prev.trace) {
      const m = analysingMark(s);
      const c = shownMark;
      if (!(m === c || (m && c && m.startNs === c.startNs && m.endNs === c.endNs && m.label === c.label))) {
        shownMark = m;
        sink?.setAnalysing(m);
      }
    }
    if (s.analysis !== prev.analysis || s.trace !== prev.trace) estCache.clear();
    prev = s;
  });
}
