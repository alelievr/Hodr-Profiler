// "Analyse" for a "not analysed" text: analyses the selected time range, else the visible range (state/analyseWindow.ts),
// capped to the MCP-time budget; while an analysis runs, its progress and Cancel instead.

import { useEffect, useState } from "react";
import type { AnalysisEstimate } from "../api/types.ts";
import { useApp } from "../state/hooks.ts";
import { cancelJob } from "../state/actions.ts";
import { analyseSpan, analysingLabel, estimateLines, estimateSpan, runningAnalyze, selectionOrView } from "../state/analyseWindow.ts";

function fmtMs(ns: number): string {
  const v = ns / 1e6;
  return Math.abs(v) >= 100 ? v.toFixed(1) : v.toFixed(2);
}

/** `what`: the button text after "Analyse" (default: "the selection" / "the visible range"). */
export function AnalyseButton({ what, className }: { what?: string; className?: string }) {
  const trace = useApp((s) => s.trace);
  const timeRange = useApp((s) => s.timeRange);
  const view = useApp((s) => s.visibleRange);
  const job = useApp((s) => runningAnalyze(s));
  const err = useApp((s) => s.analyzeError);
  const sp = trace ? selectionOrView({ trace, timeRange, visibleRange: view }) : null;
  const [est, setEst] = useState<AnalysisEstimate | null>(null);
  const k0 = sp?.[0];
  const k1 = sp?.[1];
  useEffect(() => {
    let live = true;
    setEst(null);
    if (k0 === undefined || k1 === undefined) return;
    // the view moves often: estimate once it settles
    const t = setTimeout(() => void estimateSpan(k0, k1).then((e) => live && setEst(e)), 250);
    return () => {
      live = false;
      clearTimeout(t);
    };
  }, [k0, k1]);
  if (!trace) return null;
  if (job)
    return (
      <span className={`an-job ${className ?? ""}`}>
        <span className="spinner small" /> {analysingLabel(job)}
        {job.id > 0 ? (
          <button type="button" className="btn tiny" title="Cancel the analysis (keeps what it finished)" onClick={() => void cancelJob(job.id)}>
            Cancel
          </button>
        ) : null}
      </span>
    );
  if (!sp) return null;
  const label = what ?? (timeRange ? "the selection" : "the visible range");
  const tip = est ? estimateLines(est, false, false).join("\n") : `Analyse ${fmtMs(sp[0])}–${fmtMs(sp[1])} ms (estimating the cost…)`;
  return (
    <>
      <button type="button" className={`btn tiny primary ${className ?? ""}`} title={tip} onClick={() => void analyseSpan(sp[0], sp[1])}>
        Analyse {label}
        {est ? ` (${est.estimatedMs < 1000 ? "< 1 s" : `≈ ${Math.round(est.estimatedMs / 1000)} s`}${est.capped ? ", capped" : ""})` : ""}
      </button>
      {err ? <span className="err-inline">{err}</span> : null}
    </>
  );
}
