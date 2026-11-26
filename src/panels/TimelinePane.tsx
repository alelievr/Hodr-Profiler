// Centre pane: a slim toolbar (per-queue row toggles, SM breakdown categories) over the timeline. <TimelineHost>
// subscribes exactly to the timeline's props, so the timeline re-renders only when its data, lanes, selection, time
// range, row visibility, highlighted range, SM breakdown categories (definitions, modes, stall bars, analysed window)
// or the stats panel's metric change; category envelopes are pushed into the renderer directly (breakdownActions),
// never through React. Status overlays, the row toggles and the category menu live in sibling components.

import { useEffect, useMemo, useRef, useState } from "react";
import { TimelineView } from "../timeline/TimelineView";
import type { TimelineRenderer } from "../timeline/TimelineRenderer";
import type { ActiveMetric, CategoryMode, RowVisibility } from "../timeline/types.ts";
import { useApp, useLanes } from "../state/hooks.ts";
import {
  onViewChange,
  openDialog,
  registerTimeline,
  retryTrace,
  selectAction,
  selectRange,
  selectTimelineMetric,
  setFrameRange,
  setHoverAction,
  setTimeRange,
  setRowVisibility,
} from "../state/actions.ts";
import { laneKey } from "../state/metricViews.ts";
import { autoSourceNow, registerCategorySink, selectShader, setCategoryMode, setCategorySource, setTimelinePlotWidth } from "../state/breakdownActions.ts";
import { occupancyWindowsOf, shaderOfSeriesKey, shaderSeriesKey, type SourceChoice } from "../state/categories.ts";
import { analyseGap, hoverGap, registerAnalyseSink } from "../state/analyseWindow.ts";
import { AnalyseButton } from "./AnalyseButton.tsx";
import { SHADERS_CATEGORY } from "../api/types.ts";
import { useSlice } from "../state/hooks.ts";
import { agent, agentPerf, onTimelineInsight } from "../state/agent.ts";

const onSelectTimeRange = (r: { startNs: number; endNs: number } | null) => setTimeRange(r ? [r.startNs, r.endNs] : null);

const onRenderer = (r: TimelineRenderer | null) => {
  registerTimeline(r);
  registerCategorySink(r);
  registerAnalyseSink(r);
  // read-only handle for profiling / UI automation (CDP harness)
  (globalThis as { __timeline?: TimelineRenderer | null }).__timeline = r;
};

/** Left gutter of the timeline (queue / category names), CSS px; the plot is the rest. */
const GUTTER_CSS_PX = 170;

function TimelineHost() {
  const data = useApp((s) => s.trace?.timeline ?? null);
  const lanes = useLanes();
  const selection = useApp((s) => s.selection);
  const timeRange = useApp((s) => s.timeRange);
  const rows = useApp((s) => s.rows);
  const highlightRangeId = useApp((s) => s.highlightRangeId);
  const breakdownDefs = useApp((s) => s.categoryDefs);
  const metricDefs = useApp((s) => s.metricCategoryDefs);
  // the SM breakdown categories, then the selected metric view's groups (identity kept while neither changes)
  const categories = useMemo(() => (breakdownDefs || metricDefs.length ? [...(breakdownDefs ?? []), ...metricDefs] : null), [breakdownDefs, metricDefs]);
  const categoryModes = useApp((s) => s.categoryModes);
  const actionStallBars = useApp((s) => s.actionStallBars);
  const analysedWindows = useApp((s) => s.analysedWindows);
  // "Shaders in flight" is read over [0, occupancyEndNs) only: greyed beyond it whatever the windows
  const analysis = useApp((s) => s.analysis);
  const categoryWindows = useMemo(() => {
    const w = occupancyWindowsOf(analysis);
    return w ? { [SHADERS_CATEGORY]: w } : null;
  }, [analysis]);
  const selectedShader = useApp((s) => s.selectedShader);
  const selectedSeries = selectedShader !== null ? { category: SHADERS_CATEGORY, key: shaderSeriesKey(selectedShader) } : null;
  // agent: only the annotation row (changes with the insight list), the selected insight and the flashed metric
  const annotations = useSlice(agent, (s) => s.annotations);
  const selectedInsight = useSlice(agent, (s) => s.selectedInsightId);
  const highlightMetric = useSlice(agent, (s) => s.highlightMetric);
  // the Selected range statistics panel's metric: a clicked view lane, else the imported metric (its lane and the
  // view lane of the same sub-metric)
  const detailLane = useApp((s) => s.detailLane);
  const detailId = useApp((s) => s.detailMetricId);
  const metricIndex = useApp((s) => s.trace?.index.metricById ?? null);
  const activity = useApp((s) => s.gpuActivity);
  const activeMetric = useMemo((): ActiveMetric | null => {
    if (detailLane) return { laneKey: null, seriesKey: laneKey(detailLane.lane) };
    const k = detailId ? metricIndex?.get(detailId)?.key : undefined;
    return k ? { laneKey: k, seriesKey: laneKey({ metricIndex: k.metricIndex, subIndex: k.subIndex, scale: "none" }) } : null;
  }, [detailLane, detailId, metricIndex]);
  agentPerf.timelineHostRenders++;
  return (
    <TimelineView
      data={data}
      lanes={lanes}
      selection={selection}
      timeRange={timeRange}
      rows={rows}
      highlightRangeId={highlightRangeId}
      onSelectAction={selectAction}
      onSelectFrameRange={setFrameRange}
      onSelectTimeRange={onSelectTimeRange}
      onViewChange={onViewChange}
      onHoverAction={setHoverAction}
      onSelectRange={selectRange}
      onRenderer={onRenderer}
      categories={categories ?? undefined}
      categoryModes={categoryModes}
      onCategoryModeChange={setCategoryMode}
      actionStallBars={actionStallBars}
      analysedWindows={analysedWindows}
      categoryWindows={categoryWindows}
      onAnalyseGap={analyseGap}
      onHoverAnalyseGap={hoverGap}
      annotations={annotations}
      selectedAnnotation={selectedInsight}
      onSelectAnnotation={onTimelineInsight}
      highlightMetric={highlightMetric}
      selectedSeries={selectedSeries}
      onSelectCategorySeries={onSelectCategorySeries}
      activeMetric={activeMetric}
      onSelectMetric={selectTimelineMetric}
      activity={activity}
    />
  );
}

/** Click in a selectable category: "Shaders in flight" selects / clears a shader. */
function onSelectCategorySeries(category: string, key: string | null): void {
  if (category === SHADERS_CATEGORY) selectShader(shaderOfSeriesKey(key));
}

const ROW_TOGGLES: [keyof RowVisibility, string, string][] = [
  ["submits", "Submits", "vkQueueSubmit ranges per queue"],
  ["commandBuffers", "Cmd buffers", "Command buffer ranges per queue"],
  ["pipelines", "Pipelines", "Pipeline bindings (debug names when set)"],
  ["barriers", "Barriers", "Pipeline barriers"],
];

/** Compact toggle group for the per-queue sub-rows; subscribes only to the row visibility. */
export function RowToggles() {
  const rows = useApp((s) => s.rows);
  const hasRanges = useApp((s) => (s.trace ? s.trace.ranges.count > 0 : true));
  return (
    <span className={`row-toggles${hasRanges ? "" : " none"}`} role="group" aria-label="Timeline rows" title={hasRanges ? "Per-queue rows shown in the timeline" : "This trace has no queue ranges"}>
      {ROW_TOGGLES.map(([k, label, title], i) => (
        <span key={k} className="row-toggle-item">
          {i > 0 ? <span className="sep">·</span> : null}
          <button type="button" className={rows[k] ? "on" : ""} aria-pressed={rows[k]} title={title} onClick={() => setRowVisibility({ [k]: !rows[k] })}>
            {label}
          </button>
        </span>
      ))}
    </span>
  );
}

const MODES: [CategoryMode, string, string][] = [
  ["hidden", "Off", "Hidden"],
  ["collapsed", "Strip", "Collapsed: one summary strip"],
  ["expanded", "Lanes", "Expanded: every lane"],
];
const SOURCES: [SourceChoice, string][] = [
  ["auto", "Auto"],
  ["action", "Per action"],
  ["samples", "Samples"],
];

/** Compact menu of the SM breakdown categories (mode + data source), next to the row toggles. */
export function CategoryMenu() {
  const defs = useApp((s) => s.categoryDefs);
  const modes = useApp((s) => s.categoryModes);
  const sources = useApp((s) => s.categorySources);
  const analysis = useApp((s) => s.analysis.state);
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLSpanElement>(null);
  useEffect(() => {
    if (!open) return;
    const close = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) setOpen(false);
    };
    const esc = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        setOpen(false);
      }
    };
    window.addEventListener("mousedown", close);
    window.addEventListener("keydown", esc, true);
    return () => {
      window.removeEventListener("mousedown", close);
      window.removeEventListener("keydown", esc, true);
    };
  }, [open]);
  if (!defs || defs.length === 0) return null;
  const shown = defs.filter((d) => (modes[d.id] ?? d.defaultMode ?? "collapsed") !== "hidden").length;
  const auto = open ? autoSourceNow() : "action";
  return (
    <span className="cat-menu" ref={ref}>
      <button type="button" className={`cat-menu-btn${open ? " on" : ""}`} aria-expanded={open} aria-haspopup="true" onClick={() => setOpen((o) => !o)} title="SM breakdown categories shown under the queues">
        SM breakdown <b>{shown}</b>/{defs.length} ▾
      </button>
      {open ? (
        <div className="cat-pop" role="menu" aria-label="SM breakdown categories">
          {analysis === "none" ? (
            <div className="cat-note">
              Not analysed yet: rows show “not analysed” (click one to analyse that span). <AnalyseButton />
            </div>
          ) : null}
          {defs.map((d) => {
            const mode = modes[d.id] ?? d.defaultMode ?? "collapsed";
            const src = sources[d.id] ?? "auto";
            return (
              <div key={d.id} className="cat-row">
                <span className="cat-name">{d.name}</span>
                <span className="seg" role="group" aria-label={`${d.name} mode`}>
                  {MODES.map(([m, label, title]) => (
                    <button key={m} type="button" className={mode === m ? "on" : ""} aria-pressed={mode === m} title={title} onClick={() => setCategoryMode(d.id, m)}>
                      {label}
                    </button>
                  ))}
                </span>
                {d.kind === "actionBars" ? (
                  <span className="cat-src dim" title="One stacked bar per analysed action (shader-profiler samples)">
                    per action
                  </span>
                ) : d.id === SHADERS_CATEGORY ? (
                  <span className="cat-src dim" title="Per-shader warp occupancy series (Nsight PM samples) of the analysis window">
                    samples
                  </span>
                ) : (
                  <select
                    className="cat-src"
                    value={src}
                    onChange={(e) => setCategorySource(d.id, e.target.value as SourceChoice)}
                    title="Per action: exact per-action values (step lane). Samples: the raw metric series (shape inside a pass). Auto: per action when more than 20 actions are on screen."
                  >
                    {SOURCES.map(([v, label]) => (
                      <option key={v} value={v}>
                        {v === "auto" ? `Auto (${auto === "action" ? "per action" : "samples"})` : label}
                      </option>
                    ))}
                  </select>
                )}
              </div>
            );
          })}
        </div>
      ) : null}
    </span>
  );
}

function TimelineOverlay() {
  const status = useApp((s) => s.traceStatus);
  const error = useApp((s) => s.traceError);
  const tracesStatus = useApp((s) => s.tracesStatus);
  const nTraces = useApp((s) => s.traces.length);
  const envError = useApp((s) => s.envelopeError);
  if (status === "loading") return <div className="overlay"><div className="spinner" /> Loading trace…</div>;
  if (status === "error") {
    return (
      <div className="overlay">
        <div className="error-box" role="alert">
          <span>Could not open the trace: {error}</span>
          <button type="button" className="btn" onClick={retryTrace}>
            Retry
          </button>
        </div>
      </div>
    );
  }
  if (status === "idle" && tracesStatus !== "loading" && nTraces === 0) {
    return (
      <div className="overlay">
        <div className="empty-hero">
          <div className="empty-title">No traces yet</div>
          <div className="dim">Import an existing Nsight GPU Trace or collect a new one.</div>
          <div className="row">
            <button type="button" className="btn primary" onClick={() => openDialog("import")}>
              Import… <kbd>Ctrl+O</kbd>
            </button>
            <button type="button" className="btn" onClick={() => openDialog("collect")}>
              Collect… <kbd>Ctrl+Shift+L</kbd>
            </button>
          </div>
        </div>
      </div>
    );
  }
  if (envError) return <div className="overlay-chip warn" title={envError}>Metric lane failed: {envError}</div>;
  return null;
}

export function TimelinePane() {
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const measure = () => setTimelinePlotWidth(Math.max(100, el.clientWidth - GUTTER_CSS_PX) * (window.devicePixelRatio || 1));
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  return (
    <section className="timeline-pane" aria-label="Timeline">
      <div className="tl-toolbar" role="toolbar" aria-label="Timeline rows">
        <span className="tl-toolbar-label">Rows</span>
        <RowToggles />
        <CategoryMenu />
      </div>
      <div className="tl-host" ref={ref}>
        <TimelineHost />
        <TimelineOverlay />
      </div>
    </section>
  );
}
