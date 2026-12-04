// The open trace's facts and warnings, out of the app bar: a compact "ⓘ" summary in the status bar that opens the
// Trace info panel (GPU, clocks, sampling, metric set, coverage, frames, actions, SM breakdown analysis + "Analyse
// more frames"), and a "⚠ N" indicator that opens the full warning texts. Each subscribes only to its own slices.

import { memo, useEffect, useRef, useState, type ReactNode } from "react";
import { useApp } from "../state/hooks.ts";
import { cancelJob, startAnalyze } from "../state/actions.ts";
import { loadAllMetrics } from "../state/metricActions.ts";
import { coveredFrames, estimateMs, formatEstimate, moreFrames } from "../state/breakdown.ts";
import { app } from "../state/app.ts";
import type { AppState } from "../state/app.ts";
import { captureText } from "../state/capture.ts";
import { formatBandwidth, formatCount, formatDuration } from "./format.ts";
import { ShowInFolderButton, TraceScreenshotBlock } from "./TraceScreenshot.tsx";

/** Open / close with outside click and Esc (the popover's button toggles). */
function usePopover(): [boolean, (v: boolean | ((o: boolean) => boolean)) => void, React.RefObject<HTMLSpanElement | null>] {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLSpanElement>(null);
  useEffect(() => {
    if (!open) return;
    const down = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) setOpen(false);
    };
    const esc = (e: KeyboardEvent) => {
      // an open screenshot lightbox takes Esc first (it closes itself)
      if (e.key === "Escape" && !document.querySelector(".shot-lb")) {
        e.stopPropagation();
        setOpen(false);
      }
    };
    window.addEventListener("mousedown", down);
    window.addEventListener("keydown", esc, true);
    return () => {
      window.removeEventListener("mousedown", down);
      window.removeEventListener("keydown", esc, true);
    };
  }, [open]);
  return [open, setOpen, ref];
}

const isLocked = (clocks: string | null) => /locked/i.test(clocks ?? "");

/** Every warning about the open trace, full text: import warnings, unlocked clocks, partial metric coverage, foreign
 *  GPU contexts, a failed analysis. */
export function traceWarnings(s: Pick<AppState, "trace" | "analyzeError">): string[] {
  const d = s.trace?.detail;
  if (!d) return [];
  const m = d.meta;
  const out: string[] = [...new Set(m.warnings)];
  if (!isLocked(m.gpuClocks)) out.push(`GPU clocks were not locked (${m.gpuClocks ?? "unknown"}): timings drift with boost / thermal state and are not comparable across runs.`);
  const cov = m.metricCoverageEndNs;
  if (cov !== null && cov < m.durationNs)
    out.push(`Metrics stop at ${formatDuration(cov)} of ${formatDuration(m.durationNs)} (${((cov / m.durationNs) * 100).toFixed(0)}%): actions after that have no metric values (greyed in the timeline).`);
  for (const c of d.contexts.filter((x) => !x.isTarget))
    out.push(`Foreign GPU context ${c.processName}${c.pid !== null ? ` (${c.pid})` : ""} held the GPU ${formatDuration(c.startNs)} – ${formatDuration(c.endNs)} (hatched in the timeline).`);
  if (d.capture?.timingsPerturbed) out.push(d.capture.note ?? "Shader profiling capture: timings perturbed.");
  if (s.analyzeError) out.push(`SM breakdown analysis: ${s.analyzeError}`);
  return out;
}

function Row({ k, children, tip }: { k: string; children: ReactNode; tip?: string }) {
  return (
    <>
      <dt title={tip}>{k}</dt>
      <dd title={tip}>{children}</dd>
    </>
  );
}

/** SM breakdown analysis: state, running job, "Analyse more frames". */
function AnalysisRow() {
  const a = useApp((s) => s.analysis);
  const trace = useApp((s) => s.trace);
  const job = useApp((s) => s.jobs.find((j) => j.kind === "analyze" && (j.status === "running" || j.status === "queued" || j.status === "starting" || j.status === "cancelling")) ?? null);
  if (!trace) return null;
  const d = trace.detail;
  const covered = coveredFrames(d);
  const n = moreFrames(d, a);
  const canMore = a.state === "none" || a.frames < covered;
  const est = estimateMs(d, a.state === "none" ? 0 : a.frames, n);
  const text =
    a.state === "none"
      ? "not analysed"
      : `${a.frames} of ${covered} frame${covered === 1 ? "" : "s"}${a.windowStartNs !== null && a.windowEndNs !== null ? ` (${formatDuration(a.windowStartNs)} – ${formatDuration(a.windowEndNs)})` : ""}${a.state === "partial" ? " · partial" : ""}`;
  const startTip = `Analyse the first ${n} frame${n === 1 ? "" : "s"} (${formatEstimate(est)}, in the background; resumes what is done)`;
  const nWin = a.windows?.length ?? 0;
  return (
    <Row k="SM breakdown" tip="Pipes, stalls, memory, divergence and occupancy per action: read by the analysis job for the first frames (resumable). Any other span: click a “not analysed” label in the timeline.">
      {a.state === "none" && !job ? (
        <button type="button" className="link-btn ti-link" onClick={() => void startAnalyze(n)} title={startTip}>
          not analysed · analyse
        </button>
      ) : (
        <span className={a.state === "done" ? "ti-good" : a.state === "partial" ? "ti-warn" : "dim"}>
          {text}
          {nWin > 1 ? <span className="dim"> · {nWin} windows</span> : null}
        </span>
      )}
      {job ? (
        <span className="ti-job">
          <span className="spinner small" />
          analysing{job.phase && job.phase !== "starting" && job.phase !== "queued" ? ` · ${job.phase}` : job.status === "queued" ? " · queued" : ""}
          {job.total > 0 ? <span className="num"> {Math.round((job.done / job.total) * 100)}%</span> : null}
          {job.id > 0 ? (
            <button type="button" className="btn tiny" title="Cancel the analysis (keeps what it finished)" onClick={() => void cancelJob(job.id)}>
              Cancel
            </button>
          ) : null}
        </span>
      ) : canMore ? (
        <button type="button" className="btn tiny" onClick={() => void startAnalyze(n)} title={startTip}>
          {a.state === "none" ? `Analyse ${n} frame${n === 1 ? "" : "s"}` : "Analyse more frames"}
        </button>
      ) : null}
    </Row>
  );
}

/** Metric samples: the views draw from Nsight's bucket averages until zoomed in; "Load all samples" is the explicit,
 *  resumable full load (progress on the job UI). */
function SamplesRow() {
  const load = useApp((s) => s.metricLoad);
  const catalog = useApp((s) => s.metricCatalog);
  const trace = useApp((s) => s.trace);
  if (!trace) return null;
  const total = catalog?.length ?? load?.seriesTotal ?? 0;
  const done = catalog ? catalog.filter((m) => m.state === "done" || m.state === "zero").length : (load?.seriesDone ?? 0);
  const full = load?.state === "running" || load?.state === "queued";
  const text = total ? (done >= total ? "all samples loaded" : `${done} of ${total} metrics with all samples`) : "–";
  return (
    <Row k="Metric samples" tip="Views draw from Nsight's average over each bucket until zoomed in to under 2,000 samples; the full load stores every sample on the app's single ngfx-mcp worker (one Nsight process at a time; ≈ 12 min for 100 frames of a ray-tracing trace were measured with 4 workers).">
      <span className={total && done >= total ? "ti-good" : "dim"}>{text}</span>
      {full ? (
        <span className="ti-job">
          <span className="spinner small" />
          loading all samples
          {load?.message ? <span className="dim"> · {load.message}</span> : null}
          {load?.jobId ? (
            <button type="button" className="btn tiny" title="Cancel the load (keeps what it stored; Load all samples resumes)" onClick={() => void cancelJob(load.jobId as number)}>
              Cancel
            </button>
          ) : null}
        </span>
      ) : total && done < total ? (
        <button type="button" className="btn tiny" onClick={() => void loadAllMetrics()} title="Load every sample of every metric in the background (resumable; workers sized to free RAM)">
          Load all samples
        </button>
      ) : null}
    </Row>
  );
}

function TraceInfoPanel() {
  const meta = useApp((s) => s.trace?.detail.meta ?? null);
  const contexts = useApp((s) => s.trace?.detail.contexts ?? null);
  const capture = captureText(useApp((s) => s.trace?.detail.capture ?? null));
  if (!meta) return null;
  const locked = isLocked(meta.gpuClocks);
  const cov = meta.metricCoverageEndNs;
  const partial = cov !== null && cov < meta.durationNs;
  const foreign = contexts?.filter((c) => !c.isTarget).length ?? 0;
  return (
    <div className="popover ti-pop" role="dialog" aria-label="Trace info">
      <div className="ti-head">Trace info</div>
      <dl className="ti-list">
        <Row k="File">
          <span className="ti-path">
            {meta.path}
          </span>
          <ShowInFolderButton traceId={meta.id} />
        </Row>
        <Row k="Screenshot" tip="The image Nsight stored in the trace: the frame the application presented when the capture ended (Nsight reports no frame number or time for it).">
          <TraceScreenshotBlock traceId={meta.id} />
        </Row>
        {meta.appName ? <Row k="Application">{meta.appName}</Row> : null}
        <Row k="GPU">{meta.gpuName ?? "unknown"}</Row>
        <Row k="GPU clocks" tip={locked ? "Locked during capture: timings are comparable across runs." : "Not locked: timings drift with boost / thermal state."}>
          <span className={locked ? "ti-good" : "ti-warn"}>{meta.gpuClocks ?? "unknown"}</span>
        </Row>
        <Row k="Sampling" tip="Performance-monitor sample interval and bandwidth limit">
          PM every {meta.sampleIntervalNs !== null ? formatDuration(meta.sampleIntervalNs) : "–"} · PM bandwidth {formatBandwidth(meta.pmBandwidthMb)}
        </Row>
        <Row k="Metric set">{meta.metricSet ?? "–"}</Row>
        {capture ? (
          <Row k="Capture" tip={capture.tip}>
            <span className={capture.warn ? "ti-warn" : undefined}>{capture.text}</span>
          </Row>
        ) : null}
        <Row k="Metric coverage" tip={partial ? "Actions after the coverage end have no metric values (greyed in the timeline)." : undefined}>
          {partial ? <span className="ti-warn">0 – {formatDuration(cov)} ({((cov / meta.durationNs) * 100).toFixed(0)}%)</span> : "whole trace"}
        </Row>
        <Row k="Frames" tip={meta.frameSource === "api" ? "Frames from present calls" : "Frames detected from the repeating action sequence (headless app)"}>
          {meta.frameCount} · {meta.frameSource === "api" ? "from present calls" : "period-detected"}
        </Row>
        <Row k="Actions">
          {formatCount(meta.actionCount)} · {formatDuration(meta.durationNs)}
        </Row>
        {foreign ? (
          <Row k="GPU contexts">
            <span className="ti-warn">
              {foreign} foreign-context interval{foreign > 1 ? "s" : ""}
            </span>
          </Row>
        ) : null}
        <Row k="Imported">{new Date(meta.importedAtMs).toLocaleString()}</Row>
        <AnalysisRow />
        <SamplesRow />
      </dl>
    </div>
  );
}

/** Status-bar summary of the trace (GPU · clocks · SM breakdown frames); click: the Trace info panel. */
export const TraceInfoButton = memo(function TraceInfoButton() {
  const meta = useApp((s) => s.trace?.detail.meta ?? null);
  const a = useApp((s) => s.analysis);
  const job = useApp((s) => s.jobs.some((j) => j.kind === "analyze" && (j.status === "running" || j.status === "queued" || j.status === "starting")));
  const perturbed = useApp((s) => s.trace?.detail.capture?.timingsPerturbed ?? false);
  const [open, setOpen, ref] = usePopover();
  if (!meta) return null;
  const locked = isLocked(meta.gpuClocks);
  return (
    <span className="popover-host sb-pop" ref={ref}>
      <button type="button" className={`sb-btn${open ? " on" : ""}`} aria-expanded={open} onClick={() => setOpen((o) => !o)} title="Trace info: GPU, clocks, sampling, coverage, frames, SM breakdown analysis">
        <span className="ti-i">i</span>
        <span className="ellip">{meta.gpuName ?? "GPU unknown"}</span>
        <span className={`ti-dot ${locked ? "good" : "warn"}`} />
        <span>{meta.gpuClocks ?? "clocks unknown"}</span>
        {perturbed ? (
          <span className="badge warn" title="Shader profiling capture: the per-line SASS counters patch the shaders, so timings are perturbed. Not for timing comparison.">
            timings perturbed
          </span>
        ) : null}
        <span className="dim">·</span>
        {job ? <span className="spinner small" /> : null}
        {a.state === "none" && !job ? (
          <span
            className="ti-link"
            role="link"
            tabIndex={-1}
            title="Analyse the first frames now (in the background; Trace info has the details)"
            onClick={(e) => {
              e.stopPropagation();
              const tr = app.get().trace;
              if (tr) void startAnalyze(moreFrames(tr.detail, app.get().analysis));
            }}
          >
            SM breakdown not analysed · analyse
          </span>
        ) : (
          <span className={a.state === "none" ? "dim" : ""}>SM breakdown {a.state === "none" ? "not analysed" : `${a.frames} frame${a.frames === 1 ? "" : "s"}${a.state === "partial" ? " (partial)" : ""}`}</span>
        )}
      </button>
      {open ? <TraceInfoPanel /> : null}
    </span>
  );
});

/** "⚠ N" indicator (nothing without warnings); click: the full warning texts. */
export const WarningsButton = memo(function WarningsButton() {
  const trace = useApp((s) => s.trace);
  const err = useApp((s) => s.analyzeError);
  const [open, setOpen, ref] = usePopover();
  const list = trace ? traceWarnings({ trace, analyzeError: err }) : [];
  if (!list.length) return null;
  return (
    <span className="popover-host sb-pop" ref={ref}>
      <button type="button" className={`sb-btn sb-warn${open ? " on" : ""}`} aria-expanded={open} onClick={() => setOpen((o) => !o)} title={`${list.length} warning${list.length > 1 ? "s" : ""} about this trace`}>
        ⚠ {list.length}
      </button>
      {open ? (
        <div className="popover ti-pop warn-pop" role="dialog" aria-label="Warnings">
          <div className="ti-head">
            {list.length} warning{list.length > 1 ? "s" : ""}
          </div>
          <ul className="warn-list">
            {list.map((w, i) => (
              <li key={i}>{w}</li>
            ))}
          </ul>
        </div>
      ) : null}
    </span>
  );
});
