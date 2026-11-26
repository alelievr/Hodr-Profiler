// Top bar: trace picker, Import… / Collect…, metric view switcher + "All metrics" browser, job progress, Claude.

import { ColResize, useColWidths } from "./ColResize.tsx";
import { colTrack } from "../state/colWidths.ts";
import { useDeferredValue, useEffect, useMemo, useRef, useState } from "react";
import { metricKeyId } from "../api/types.ts";
import { useApp } from "../state/hooks.ts";
import { cancelJob, deleteTrace, dismissJob, loadTraces, openDialog, openTrace, toggleLane, toggleTableMetric } from "../state/actions.ts";
import type { JobView } from "../state/app.ts";
import type { CatalogMetric, MetricLoadStatus } from "../api/types.ts";
import { loadAllMetrics, pinMetric, selectMetricView, unpinLane } from "../state/metricActions.ts";
import { laneForMetric, laneKey, searchCatalog } from "../state/metricViews.ts";
import { formatCount } from "./format.ts";
import { ClaudeToggle, InsightsChip } from "./ClaudePanel.tsx";
import { ShowInFolderButton } from "./TraceScreenshot.tsx";

function TracePicker() {
  const traces = useApp((s) => s.traces);
  const status = useApp((s) => s.tracesStatus);
  const error = useApp((s) => s.tracesError);
  const traceId = useApp((s) => s.traceId);
  const [confirm, setConfirm] = useState(false);
  useEffect(() => {
    if (!confirm) return;
    const t = setTimeout(() => setConfirm(false), 3000);
    return () => clearTimeout(t);
  }, [confirm]);

  if (status === "error" && traces.length === 0) {
    return (
      <span className="err-inline" title={error ?? ""}>
        Trace list failed: {error}
        <button type="button" className="btn tiny" onClick={() => void loadTraces()}>
          Retry
        </button>
      </span>
    );
  }
  const sorted = [...traces].sort((a, b) => b.importedAtMs - a.importedAtMs);
  return (
    <span className="trace-picker">
      <select
        className="select trace-select"
        value={traceId ?? ""}
        onChange={(e) => {
          const id = Number(e.target.value);
          if (Number.isFinite(id)) void openTrace(id);
        }}
        disabled={traces.length === 0}
        aria-label="Trace"
        title="Trace"
      >
        {traces.length === 0 ? <option value="">{status === "loading" ? "Loading traces…" : "No traces"}</option> : null}
        {traceId === null && traces.length > 0 ? <option value="">Choose a trace…</option> : null}
        {sorted.map((t) => (
          <option key={t.id} value={t.id}>
            {t.name} · {t.frameCount} frames · {formatCount(t.actionCount)} actions · {new Date(t.importedAtMs).toLocaleString()}
          </option>
        ))}
      </select>
      {traceId !== null ? (
        <button
          type="button"
          className={`btn tiny${confirm ? " danger" : ""}`}
          onClick={() => {
            if (confirm) {
              setConfirm(false);
              void deleteTrace(traceId);
            } else setConfirm(true);
          }}
          title="Delete this trace from the local store"
        >
          {confirm ? "Confirm delete" : "Delete"}
        </button>
      ) : null}
      {traceId !== null ? <ShowInFolderButton traceId={traceId} compact /> : null}
      {error && traces.length > 0 ? <span className="err-inline" title={error}>{error}</span> : null}
    </span>
  );
}

/** Share of the trace's metrics with every sample stored, e.g. "312/363 metrics with all samples". */
export function loadSummary(load: MetricLoadStatus | null, catalog: CatalogMetric[] | null): string {
  const total = catalog?.length ?? load?.seriesTotal ?? 0;
  const done = catalog ? catalog.filter((m) => m.state === "done" || m.state === "zero").length : (load?.seriesDone ?? 0);
  if (!total) return "";
  return `${done}/${total} metrics with all samples`;
}

export const LOAD_STATE_TEXT: Record<string, string> = {
  none: "Nsight bucket averages until zoomed in",
  running: "loading all samples",
  window: "loading what the view needs",
  queued: "load queued",
  partial: "samples partly loaded",
  done: "all samples loaded",
};

/** The browser's "Data" cell: what draws the metric (docs/ALL_METRICS.md "Bucket aggregates"). */
export function dataStateCell(m: CatalogMetric): { text: string; title: string; cls: string } {
  if (m.state === "zero") return { text: "0", title: "0 over the whole trace (not fetched)", cls: "" };
  if (m.state === "failed") return { text: "failed", title: "The load of this metric failed", cls: " err" };
  const pct = Math.round(m.loaded * 100);
  switch (m.dataState ?? (m.loaded >= 0.999 ? "full" : m.loaded > 0 ? "partial" : "none")) {
    case "full":
      return { text: "full", title: "Every sample stored: lanes and pass stats come from samples", cls: " ti-good" };
    case "partial":
      return { text: `${pct}%${m.hasBuckets ? " + ≈" : ""}`, title: `${pct} % of the trace's samples stored${m.hasBuckets ? "; Nsight bucket averages elsewhere" : ""}. Pin to load all its samples.`, cls: "" };
    case "buckets":
      return { text: "≈ buckets", title: "Nsight averages per bucket only: zoom in or pin to load its samples", cls: " dim" };
    default:
      return { text: "–", title: "Not fetched yet: shown by a view or pinned, it is fetched on demand", cls: " dim" };
  }
}

function rowTitle(m: CatalogMetric): string {
  const subs = m.subs.length > 1 ? `\nsub-metrics: ${m.subs.map((x) => `${x.name}${x.derivation ? "" : " (not derivable)"}`).join(", ")}` : "";
  return `${m.fullId}${m.description ? `\n${m.description}` : ""}${subs}`;
}

/** Metric browser columns: key and default grid track (resizable, ColResize). */
const MB_TABLE = "metricBrowser";
const MB_COLS: [string, string][] = [
  ["name", "minmax(220px, 2.2fr)"],
  ["view", "minmax(160px, 1.6fr)"],
  ["unit", "minmax(90px, 1fr)"],
  ["data", "72px"],
  ["pin", "64px"],
  ["lane", "38px"],
  ["col", "38px"],
];

/** The "All metrics" browser: search the trace's catalog, pin any metric as a timeline row + pass column; the
 *  imported metrics keep their lane / column checkboxes (per-action values). */
function MetricBrowser({ onClose }: { onClose: () => void }) {
  const trace = useApp((s) => s.trace);
  const catalog = useApp((s) => s.metricCatalog);
  const views = useApp((s) => s.metricViews);
  const pinned = useApp((s) => s.pinnedLanes);
  const load = useApp((s) => s.metricLoad);
  const laneIds = useApp((s) => s.laneIds);
  const tableIds = useApp((s) => s.tableIds);
  const mbWidths = useColWidths(MB_TABLE);
  const [q, setQ] = useState("");
  const dq = useDeferredValue(q);
  const hits = useMemo(() => searchCatalog(catalog ?? [], dq), [catalog, dq]);
  const viewLabel = useMemo(() => new Map((views ?? []).map((v) => [v.id, v.label])), [views]);
  const groupLabel = useMemo(() => {
    const m = new Map<string, string>();
    for (const v of views ?? []) for (const g of v.groups) m.set(g.id, g.label);
    return m;
  }, [views]);
  const imported = useMemo(() => new Map((trace?.detail.metrics ?? []).filter((m) => m.key.subIndex === 0).map((m) => [m.key.metricIndex, m])), [trace]);
  const pinnedIdx = useMemo(() => new Set(pinned.map((l) => l.lane.metricIndex)), [pinned]);
  const busy = load?.state === "running" || load?.state === "queued";
  if (!catalog) return <div className="empty">Loading the metric catalog…</div>;
  return (
    <div className="metric-browser">
      <div className="mb-head">
        <input
          className="filter"
          type="search"
          placeholder={`Search ${catalog.length} metrics (name, counter, view)`}
          value={q}
          onChange={(e) => setQ(e.target.value)}
          autoFocus
          spellCheck={false}
          aria-label="Search metrics"
        />
        <span className="dim mb-load" title={load?.message || undefined}>
          {loadSummary(load, catalog)} · {LOAD_STATE_TEXT[load?.state ?? "none"] ?? load?.state}
        </span>
        {!busy && load?.state !== "done" ? (
          <button type="button" className="btn tiny" onClick={() => void loadAllMetrics()} title="Load every sample of every metric in the background (resumable; ngfx-mcp workers sized to free RAM). Views draw from Nsight bucket averages without it.">
            Load all samples
          </button>
        ) : null}
        <button type="button" className="btn tiny ghost" onClick={onClose} aria-label="Close">
          ×
        </button>
      </div>
      {pinned.length ? (
        <div className="mb-pinned">
          <span className="dim">Pinned</span>
          {pinned.map((l) => (
            <span key={laneKey(l.lane)} className="chip" title={`${l.metricName} · ${l.unit}`}>
              {l.label} <span className="dim">{l.unit}</span>
              <button type="button" className="btn tiny ghost" onClick={() => unpinLane(laneKey(l.lane))} aria-label={`Unpin ${l.label}`}>
                ×
              </button>
            </span>
          ))}
        </div>
      ) : null}
      <div className="mb-list" role="list" data-colroot=".mb-row" style={{ ["--mb-cols" as string]: MB_COLS.map(([k, d]) => colTrack(mbWidths, k, d)).join(" ") }}>
        <div className="mb-row mb-th" role="listitem">
          <span>
            Metric
            <ColResize table={MB_TABLE} col="name" label="Metric" />
          </span>
          <span>
            View · group
            <ColResize table={MB_TABLE} col="view" label="View · group" />
          </span>
          <span>
            Unit
            <ColResize table={MB_TABLE} col="unit" label="Unit" />
          </span>
          <span title="What draws the metric: full = every sample stored, N% = part of the samples, ≈ buckets = Nsight averages per bucket only, – = not fetched">
            Data
            <ColResize table={MB_TABLE} col="data" label="Data" />
          </span>
          <span title="Pin as a timeline row and pass-stats column (loads its samples)">
            Pin
            <ColResize table={MB_TABLE} col="pin" label="Pin" />
          </span>
          <span title="Imported per-action metric: timeline lane">
            Lane
            <ColResize table={MB_TABLE} col="lane" label="Lane" />
          </span>
          <span title="Imported per-action metric: pass-stats column">Col</span>
        </div>
        {hits.map((m) => {
          const imp = imported.get(m.metricIndex);
          const id = imp ? metricKeyId(imp.key) : "";
          const lane = laneForMetric(m, views ?? []);
          const isPinnedRow = pinnedIdx.has(m.metricIndex);
          const togglePin = () => (isPinnedRow ? pinned.filter((l) => l.lane.metricIndex === m.metricIndex).forEach((l) => unpinLane(laneKey(l.lane))) : pinMetric(m.metricIndex));
          return (
            <div key={m.metricIndex} className="mb-row" role="listitem" title={rowTitle(m)}>
              <span className="ellip">{m.name}</span>
              <span className="dim ellip">
                {viewLabel.get(m.view) ?? m.view} · {groupLabel.get(m.group) ?? m.group}
              </span>
              <span className="dim ellip">{lane?.unit ?? m.subs[0]?.unit}</span>
              {(() => {
                const c = dataStateCell(m);
                return (
                  <span className={`mb-loaded${c.cls}`} title={c.title}>
                    {c.text}
                  </span>
                );
              })()}
              <span>
                <button type="button" className={`btn tiny${isPinnedRow ? " on" : ""}`} disabled={!lane} onClick={togglePin} aria-pressed={isPinnedRow} aria-label={`Pin ${m.name}`}>
                  {isPinnedRow ? "Pinned" : "Pin"}
                </button>
              </span>
              <span>{imp ? <input type="checkbox" checked={laneIds.includes(id)} disabled={!imp.hasSeries} onChange={() => toggleLane(id)} aria-label={`${m.name} lane`} /> : null}</span>
              <span>{imp ? <input type="checkbox" checked={tableIds.includes(id)} disabled={!imp.hasValues} onChange={() => toggleTableMetric(id)} aria-label={`${m.name} column`} /> : null}</span>
            </div>
          );
        })}
        {hits.length === 0 ? <div className="empty">No metric matches “{dq}”.</div> : null}
      </div>
    </div>
  );
}

/** The metric view switcher (Overview, Compute, …) and the "All metrics" browser (M). */
function MetricViewsMenu() {
  const [open, setOpen] = useState(false);
  const trace = useApp((s) => s.trace);
  const views = useApp((s) => s.metricViews);
  const viewId = useApp((s) => s.metricViewId);
  const pinned = useApp((s) => s.pinnedLanes.length);
  const load = useApp((s) => s.metricLoad);
  const catalog = useApp((s) => s.metricCatalog);
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) setOpen(false);
    };
    window.addEventListener("mousedown", onDown);
    return () => window.removeEventListener("mousedown", onDown);
  }, [open]);
  const cur = views?.find((v) => v.id === viewId);
  return (
    <div className="popover-host metric-views" ref={ref}>
      <select
        className="select view-select"
        value={cur ? viewId : ""}
        onChange={(e) => selectMetricView(e.target.value)}
        disabled={!trace || !views?.length}
        aria-label="Metric view"
        title={cur ? `${cur.label}: ${cur.description}` : "Metric view (timeline rows + pass-stats columns)"}
      >
        {!views?.length ? <option value="">{trace && views === null ? "Loading views…" : "No metric views"}</option> : null}
        {(views ?? []).map((v) => (
          <option key={v.id} value={v.id} title={v.description}>
            {v.label}
          </option>
        ))}
      </select>
      <button type="button" className={`btn${open ? " on" : ""}`} onClick={() => setOpen((o) => !o)} disabled={!trace} aria-expanded={open} title="All metrics: search the catalog, pin a metric as a timeline row (M)" id="metric-picker-btn">
        All metrics <span className="dim">{pinned ? `${pinned} pinned · ` : ""}{loadSummary(load, catalog)}</span>
      </button>
      {open ? (
        <div
          className="popover metric-popover"
          role="dialog"
          aria-label="All metrics"
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.stopPropagation();
              setOpen(false);
              document.getElementById("metric-picker-btn")?.focus();
            }
          }}
        >
          <MetricBrowser onClose={() => setOpen(false)} />
        </div>
      ) : null}
    </div>
  );
}

function JobChip({ job }: { job: JobView }) {
  const pct = job.total > 0 ? Math.min(100, (job.done / job.total) * 100) : null;
  const active = job.status === "starting" || job.status === "queued" || job.status === "running" || job.status === "cancelling";
  return (
    <div className={`job job-${job.status}`} title={job.error ?? `${job.label}\n${job.phase}: ${job.message}`}>
      <span className="job-label">{job.label}</span>
      {active ? (
        <>
          <span className="job-phase">{job.status === "queued" ? "queued" : job.phase}</span>
          <span className={`bar${pct === null ? " indeterminate" : ""}`}>
            <span style={{ width: pct === null ? undefined : `${pct}%` }} />
          </span>
          <span className="job-msg">{job.message}</span>
          {job.id > 0 && job.status !== "cancelling" ? (
            <button type="button" className="btn tiny" onClick={() => void cancelJob(job.id)} title="Cancel job">
              Cancel
            </button>
          ) : null}
        </>
      ) : (
        <>
          <span className="job-msg">{job.status === "done" ? "done" : job.status === "cancelled" ? "cancelled" : job.error}</span>
          <button type="button" className="btn tiny ghost" onClick={() => dismissJob(job.id)} aria-label="Dismiss">
            ×
          </button>
        </>
      )}
    </div>
  );
}

function JobsBar() {
  const jobs = useApp((s) => s.jobs);
  if (jobs.length === 0) return null;
  return (
    <div className="jobs" aria-live="polite">
      {jobs.map((j) => (
        <JobChip key={j.id} job={j} />
      ))}
    </div>
  );
}

/** App-level controls only: the trace (pick, delete, import, collect), the metric view, jobs, Claude. The trace's
 *  facts and warnings live in the status bar (TraceInfo), the timeline's row controls in its toolbar. */
export function TopBar() {
  return (
    <header className="topbar">
      <span className="brand">Hodr Profiler</span>
      <TracePicker />
      <button type="button" className="btn" onClick={() => openDialog("import")} title="Import an .ngfx-gputrace (Ctrl+O)">
        Import…
      </button>
      <button type="button" className="btn" onClick={() => openDialog("collect")} title="Collect a new trace (Ctrl+Shift+L)">
        Collect…
      </button>
      <span className="tb-sep" aria-hidden="true" />
      <MetricViewsMenu />
      <span className="spacer" />
      <JobsBar />
      <InsightsChip />
      <ClaudeToggle />
    </header>
  );
}
