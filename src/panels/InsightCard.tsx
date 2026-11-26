// One insight: title, severity / confidence / category, finding, evidence chips (click = select + zoom the
// timeline + flash the metric's lane), headroom range, fix candidates, source references, doc citation.

import { memo, useEffect, useRef, useState } from "react";
import { api } from "../api/client.ts";
import type { Insight, SourceRef } from "../api/types.ts";
import { useApp, useSlice } from "../state/hooks.ts";
import { agent, deleteInsight, focusEvidence, passLabelOf, selectInsight } from "../state/agent.ts";
import {
  categoryLabel,
  evidenceLabel,
  evidenceTitle,
  evidenceVerified,
  fmtPct,
  severityColor,
  sourceLabel,
  sourceOrigin,
  sourcePath,
  vscodeUrl,
} from "../state/insights.ts";

function Headroom({ h }: { h: NonNullable<Insight["headroom"]> }) {
  const c = Math.max(0, Math.min(100, h.conservativePct));
  const o = Math.max(c, Math.min(100, h.optimisticPct));
  const title = `${h.rationale}${h.boundPct !== undefined ? `\n\nCap: ${fmtPct(h.boundPct)}% (stall fraction / next limiter, checked by the server)` : ""}`;
  return (
    <div className="ic-headroom" title={title}>
      <span className="ic-label">Headroom</span>
      <span className="hr-track" aria-hidden="true">
        <span className="hr-range" style={{ left: `${c}%`, width: `${Math.max(0.8, o - c)}%` }} />
        {h.boundPct !== undefined ? <span className="hr-cap" style={{ left: `${Math.min(100, h.boundPct)}%` }} /> : null}
      </span>
      <span className="hr-val num">
        [{fmtPct(c)}–{fmtPct(o)}]%
      </span>
    </div>
  );
}

const ORIGIN_TITLE: Record<string, string> = {
  trace: "Known only to the trace: a shader file / hot line Nsight reported (embedded source or SPIR-V), not a file of the engine repo",
  unresolved: "Not checked against the engine repo (stored before the check, or no repo configured)",
};

function SourceLink({ r, repo }: { r: SourceRef; repo: string | null }) {
  const [copied, setCopied] = useState(false);
  const origin = sourceOrigin(r);
  const path = origin === "repo" ? sourcePath(repo, r) : r.file;
  const url = vscodeUrl(repo, r);
  return (
    <li className={`ic-src origin-${origin}`}>
      {origin !== "repo" ? (
        <span className={`badge ic-origin ${origin}`} title={ORIGIN_TITLE[origin]}>
          {origin === "trace" ? "from trace" : "unresolved"}
        </span>
      ) : null}
      <button
        type="button"
        className="linkish mono"
        title={`Copy ${path}${r.line ? `:${r.line}` : ""}`}
        onClick={(e) => {
          e.stopPropagation();
          void navigator.clipboard?.writeText(`${path}${r.line ? `:${r.line}` : ""}`).then(
            () => {
              setCopied(true);
              setTimeout(() => setCopied(false), 1200);
            },
            () => undefined,
          );
        }}
      >
        {sourceLabel(r)}
      </button>
      {origin === "trace" && r.shader ? (
        <span className="dim mono ic-src-file" title={`Nsight's file for shader ${r.shader}`}>
          {" "}
          {r.file}
        </span>
      ) : null}
      {copied ? <span className="dim"> copied</span> : null}
      {url ? (
        <a
          className="ic-open"
          href={url}
          title="Open in VS Code"
          onClick={(e) => {
            // through the app (the OS's vscode:// handler); the webview itself does not navigate
            e.preventDefault();
            e.stopPropagation();
            void api.openSourceLocation(path, r.line ?? null).catch(() => undefined);
          }}
        >
          VS Code ↗
        </a>
      ) : null}
      {r.note ? <span className="dim"> {r.note}</span> : null}
      {origin === "trace" && r.lineText ? (
        <code className="ic-src-line" title="The line's text as the trace's shader hotspot recorded it">
          {r.lineText}
        </code>
      ) : null}
    </li>
  );
}

export const InsightCard = memo(function InsightCard({ insight: ins, compact = false }: { insight: Insight; compact?: boolean }) {
  const selected = useSlice(agent, (s) => s.selectedInsightId === ins.id);
  const repo = useSlice(agent, (s) => s.settings?.sourceRepo ?? null);
  const trace = useApp((s) => (s.trace && s.trace.id === ins.scope.traceId ? s.trace : null));
  const [expanded, setExpanded] = useState(!compact);
  const [confirm, setConfirm] = useState(false);
  const ref = useRef<HTMLElement>(null);
  useEffect(() => {
    if (selected && !compact) ref.current?.scrollIntoView({ block: "nearest" });
  }, [selected, compact]);
  useEffect(() => {
    if (!confirm) return;
    const t = setTimeout(() => setConfirm(false), 3000);
    return () => clearTimeout(t);
  }, [confirm]);
  const passLabel = (k: number) => (trace ? passLabelOf(trace, k) : null);
  const color = severityColor(ins.severity);
  const scopeText = [
    ins.scope.passKey !== undefined ? (passLabel(ins.scope.passKey) ?? `pass ${ins.scope.passKey}`) : null,
    ins.scope.actionId !== undefined ? `action #${ins.scope.actionId}` : null,
    ins.scope.frameRange ? (ins.scope.frameRange.start === ins.scope.frameRange.end ? `frame ${ins.scope.frameRange.start}` : `frames ${ins.scope.frameRange.start}–${ins.scope.frameRange.end}`) : null,
  ]
    .filter(Boolean)
    .join(" · ");
  return (
    <article
      ref={ref}
      className={`insight-card${selected ? " selected" : ""}`}
      style={{ ["--sev" as string]: color }}
      onClick={() => selectInsight(ins.id, { zoom: true })}
      title="Click: select this insight's scope and zoom the timeline to it"
    >
      <div className="ic-head">
        <span className="sev-badge">{ins.severity}</span>
        <span className="badge" title="Confidence the agent gave this finding">
          conf {ins.confidence}
        </span>
        <span className="badge cat">{categoryLabel(ins.category)}</span>
        <span className="spacer" />
        <span className="dim small">#{ins.id}</span>
        <button
          type="button"
          className={`btn tiny ghost${confirm ? " danger" : ""}`}
          title="Delete this insight"
          onClick={(e) => {
            e.stopPropagation();
            if (confirm) void deleteInsight(ins.id);
            else setConfirm(true);
          }}
        >
          {confirm ? "Delete?" : "×"}
        </button>
      </div>
      <div className="ic-title">{ins.title}</div>
      {scopeText ? <div className="ic-scope dim">{scopeText}</div> : null}
      <div className={`ic-finding${expanded ? "" : " clamp"}`}>{ins.finding}</div>
      {ins.evidence.length > 0 ? (
        <div className="ic-evidence">
          {ins.evidence.map((ev, i) => {
            const v = evidenceVerified(ev);
            return (
              <button
                key={i}
                type="button"
                className={`ev-chip ev-${ev.kind}${v === false ? " off" : ""}`}
                title={evidenceTitle(ev, ins.scope, passLabel)}
                onClick={(e) => {
                  e.stopPropagation();
                  focusEvidence(ev, ins);
                }}
              >
                {v === true ? <span className="ev-ok">✓</span> : null}
                {evidenceLabel(ev)}
              </button>
            );
          })}
        </div>
      ) : null}
      {ins.headroom ? <Headroom h={ins.headroom} /> : null}
      {expanded ? (
        <>
          {ins.fixCandidates.length > 0 ? (
            <div className="ic-sec">
              <div className="ic-label">Fix candidates</div>
              <ol className="ic-fixes">
                {ins.fixCandidates.map((f, i) => (
                  <li key={i}>{f}</li>
                ))}
              </ol>
            </div>
          ) : null}
          {ins.sourceRefs.length > 0 ? (
            <div className="ic-sec">
              <div className="ic-label">Source</div>
              <ul className="ic-srcs">
                {ins.sourceRefs.map((r, i) => (
                  <SourceLink key={i} r={r} repo={repo} />
                ))}
              </ul>
            </div>
          ) : null}
          {ins.docCitation ? <div className="ic-doc dim">Ref: {ins.docCitation}</div> : null}
        </>
      ) : null}
      {compact ? (
        <button
          type="button"
          className="linkish small"
          onClick={(e) => {
            e.stopPropagation();
            setExpanded((x) => !x);
          }}
        >
          {expanded ? "Less" : `More${ins.fixCandidates.length ? ` · ${ins.fixCandidates.length} fix candidate${ins.fixCandidates.length > 1 ? "s" : ""}` : ""}`}
        </button>
      ) : null}
    </article>
  );
});
