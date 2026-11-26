// "Selected range statistics": the selected pass's instances over the frame range (or the whole trace), per frame:
// sparklines of the duration and of the panel's metric, a histogram, and the numbers. The metric is chosen by
// clicking a metric lane in the timeline (default: the first imported metric with per-action values).

import { ColResize, fixedTable, useColWidths } from "./ColResize.tsx";
import { useMemo, useState } from "react";
import type { Frame, Stats } from "../api/types.ts";
import { passLabelTip } from "../api/types.ts";
import { useApp } from "../state/hooks.ts";
import { detailMetricKey, requestPassFrames, selectAndReveal, setDetailMetric, setFrameRange } from "../state/actions.ts";
import { computeStats } from "../state/math.ts";
import { frameOf, passActionLabel } from "../state/traceIndex.ts";
import { pipelineAt, rangeDebugName } from "../state/rangeIndex.ts";
import { passDisplayLabel } from "../state/passRows.ts";
import { HistogramChart, Sparkline } from "./charts.tsx";
import { classifyCv, formatCv, formatUs, formatValue } from "./format.ts";
import { ErrorBox } from "./PassStatsTable.tsx";
import { AskInvestigate } from "./ClaudePanel.tsx";
import { IdleLine } from "./IdleAtomics.tsx";
import { frameCoverageText, scopeText, selectionSpan, selectionText } from "../state/selRange.ts";

const fmtUs = (v: number) => formatUs(v * 1000);

function NumbersRow({ label, s, fmt, extra, pending = 0, of = 0 }: { label: string; s: Stats | null; fmt: (v: number) => string; extra?: React.ReactNode; pending?: number; of?: number }) {
  return (
    <tr>
      <th>{label}</th>
      {pending > 0 ? (
        <td colSpan={7} className="dim pending" title="Nsight's exact value of each instance is loading (one Nsight call per frame); no estimate is shown meanwhile.">
          … Nsight values loading ({of - pending} of {of} frames)
        </td>
      ) : s ? (
        <>
          <td>{s.n}</td>
          <td>{fmt(s.median)}</td>
          <td>{fmt(s.p5)}</td>
          <td>{fmt(s.p95)}</td>
          <td>{fmt(s.min)}</td>
          <td>{fmt(s.max)}</td>
          <td>
            {formatCv(s.cv)} {extra}
          </td>
        </>
      ) : (
        <td colSpan={7} className="dim">
          no values in range
        </td>
      )}
    </tr>
  );
}

/** No pass selected: the frame times of the range (all frames without one), from the frame list (no request). */
function FrameTimes({ frames, range }: { frames: readonly Frame[]; range: [number, number] | null }) {
  const series = useMemo(() => {
    const sel = range ? frames.filter((f) => f.index >= range[0] && f.index <= range[1]) : frames;
    const xs = new Float64Array(sel.length);
    const dur = new Float64Array(sel.length);
    sel.forEach((f, i) => {
      xs[i] = f.index;
      dur[i] = (f.endNs - f.startNs) / 1000;
    });
    return { xs, dur, stats: computeStats(dur) };
  }, [frames, range]);
  if (series.xs.length === 0) return <div className="empty">No frames in this range.</div>;
  const pick = (i: number) => setFrameRange([series.xs[i], series.xs[i]]);
  const toRange = (a: number, b: number) => setFrameRange([a, b]);
  return (
    <div className="detail-body">
      <div className="charts">
        <Sparkline xs={series.xs} ys={series.dur} colorVar="--chart-dur" band={series.stats} markX={null} format={fmtUs} label="frame time µs per frame" onPick={pick} onRange={toRange} />
        <div className="hist-wrap">
          <HistogramChart values={series.dur} bins={28} colorVar="--chart-dur" band={series.stats} format={fmtUs} label="frame time µs histogram" />
        </div>
      </div>
      <NumbersTable>
        <thead>
          <NumbersHead />
        </thead>
        <tbody>
          <NumbersRow label="frame time µs" s={series.stats} fmt={fmtUs} />
        </tbody>
      </NumbersTable>
      <div className="detail-foot dim">
        {series.xs.length} frame{series.xs.length === 1 ? "" : "s"} · select a pass (table ↑/↓ or click an action) for its per-frame statistics · click a point for that frame, shift-drag for a range
      </div>
    </div>
  );
}

/** The statistics tables (frame times, duration / metric): resizable columns, shared widths. */
const NUM_TABLE = "detailNumbers";
const NUM_KEYS = ["label", "n", "median", "p5", "p95", "min", "max", "cv"];
const NUM_LABELS = ["", "n", "median", "p5", "p95", "min", "max", "CV"];

function NumbersTable({ children }: { children: React.ReactNode }) {
  const w = useColWidths(NUM_TABLE);
  return (
    <div className="numbers-wrap">
      <table className="numbers" style={fixedTable(w, NUM_KEYS).table} data-colroot="tr">
        {children}
      </table>
    </div>
  );
}

function NumbersHead() {
  const w = useColWidths(NUM_TABLE);
  const fx = fixedTable(w, NUM_KEYS);
  return (
    <tr>
      {NUM_KEYS.map((k, i) => (
        <th key={k} style={fx.col(k)}>
          {NUM_LABELS[i]}
          <ColResize table={NUM_TABLE} col={k} label={NUM_LABELS[i] || "row label"} />
        </th>
      ))}
    </tr>
  );
}

const TITLE = "Selected range statistics";
const METRIC_TIP = "Metric charted per frame below. Click a metric lane in the timeline (its name or the lane) to chart another one.";

export function PassDetail() {
  const passKey = useApp((s) => s.selection.passKey);
  const actionId = useApp((s) => s.selection.actionId);
  const trace = useApp((s) => s.trace);
  const data = useApp((s) => s.passFrames);
  const forQ = useApp((s) => s.passFramesFor);
  const status = useApp((s) => s.passFramesStatus);
  const error = useApp((s) => s.passFramesError);
  const metricId = useApp((s) => s.detailMetricId);
  const lane = useApp((s) => s.detailLane);
  const frameRange = useApp((s) => s.frameRange);
  const timeRange = useApp((s) => s.timeRange);
  const [histOf, setHistOf] = useState<"value" | "duration">("value");

  // the charted metric: a lane clicked in the timeline, else the imported metric
  const imported = metricId ? trace?.index.metricById.get(metricId) ?? null : null;
  const metric = lane ? { name: lane.label, unit: lane.passUnit, full: lane.metricName } : imported ? { name: imported.name, unit: "", full: imported.name } : null;
  const metricKey = lane || imported ? detailMetricKey({ detailLane: lane, detailMetricId: metricId }) : null;
  const metricLabel = metric ? `${metric.name}${metric.unit ? ` (${metric.unit})` : ""}` : null;
  const pass = passKey !== null ? trace?.index.passByKey.get(passKey) ?? null : null;
  const markFrame = trace && actionId !== null ? frameOf(trace.index, actionId) : null;
  // Pipeline debug name of the selected instance (else of the pass's first instance).
  const pipelineName = useMemo(() => {
    if (!trace || passKey === null) return null;
    const ids = trace.index.byPass.get(passKey);
    const a = actionId !== null && trace.index.pass[actionId] === passKey ? actionId : ids && ids.length ? ids[0] : null;
    if (a === null) return null;
    const p = pipelineAt(trace.ranges, trace.index.queueRow[a], trace.index.start[a]);
    return p === null ? null : rangeDebugName(trace.ranges, p);
  }, [trace, passKey, actionId]);

  const series = useMemo(() => {
    if (!data) return null;
    const xs = new Float64Array(data.length);
    const dur = new Float64Array(data.length);
    const val: (number | null)[] = new Array(data.length);
    let pending = 0;
    for (let i = 0; i < data.length; i++) {
      xs[i] = data[i].frame;
      dur[i] = data[i].durationNs / 1000;
      val[i] = data[i].value;
      if (data[i].pending) pending++;
    }
    const durStats = computeStats(dur);
    // stats of Nsight's exact values once every frame has its own (never over a partial set)
    const valStats = pending > 0 ? null : computeStats(val);
    return { xs, dur, val, durStats, valStats, pending };
  }, [data]);

  if (!trace)
    return (
      <section className="panel detail-panel" aria-label={TITLE}>
        <div className="panel-bar">
          <span className="panel-title">{TITLE}</span>
        </div>
        <div className="empty">No trace open.</div>
      </section>
    );

  const sel = { timeRange, frameRange };
  const precise = !!timeRange && !timeRange.wholeFrames;
  // pass instances: exact for a precise range (the instances overlapping it); frame times: the frames containing it
  const rangeText = precise ? `instances overlapping ${selectionText(sel, trace.detail.frames.length)}` : selectionText(sel, trace.detail.frames.length);
  const framesLabel = frameCoverageText(sel, trace.detail.frames.length);
  // GPU idle over the selected time range (the whole trace without one)
  const fr = trace.detail.frames;
  const span = selectionSpan(sel);
  const idleSpan: [number | null, number | null] = span ? span : fr.length ? [fr[0].startNs, fr[fr.length - 1].endNs] : [null, null];
  const header = (
    <div className="panel-bar">
      <span className="panel-title">{TITLE}</span>
      <span className="detail-metric ellip" title={metric ? `${metric.full}${metric.unit ? ` · ${metric.unit}` : ""}\n\n${METRIC_TIP}` : METRIC_TIP}>
        {metricLabel ?? <span className="dim">duration only</span>}
      </span>
      {lane && imported ? (
        <button type="button" className="icon-btn" title={`Back to ${imported.name}`} aria-label="Back to the default metric" onClick={() => setDetailMetric(metricId)}>
          ×
        </button>
      ) : null}
      <span className="spacer" />
      {status === "loading" && data ? <span className="updating-label">updating…</span> : null}
    </div>
  );

  if (passKey === null || !pass) {
    return (
      <section className="panel detail-panel" aria-label={TITLE}>
        {header}
        <div className="detail-title">
          <span className="ellip" title={precise ? "Frame times are per whole frame: these are the frames containing the selected time range." : undefined}>
            Frames · {framesLabel}
          </span>
        </div>
        <FrameTimes frames={trace.detail.frames} range={frameRange} />
        <IdleLine t0={idleSpan[0]} t1={idleSpan[1]} />
      </section>
    );
  }

  const stale = !forQ || forQ.passKey !== passKey || forQ.metricId !== metricKey;
  const sampleInterval = trace.detail.meta.sampleIntervalNs;
  const verdict = series?.valStats ? classifyCv(series.valStats.cv, (series.durStats?.median ?? 0) * 1000, sampleInterval) : null;

  let content: React.ReactNode;
  if (!series && status === "error") content = <ErrorBox message={error} onRetry={requestPassFrames} />;
  else if (!series) content = <div className="empty">Loading frames…</div>;
  else if (series.xs.length === 0) content = <div className="empty">This pass has no actions in {rangeText}.</div>;
  else {
    const durBand = series.durStats;
    const valBand = series.valStats;
    const pick = (i: number) => {
      const row = data?.[i];
      if (row) selectAndReveal(row.actionId);
    };
    const range = (a: number, b: number) => setFrameRange([a, b]);
    content = (
      <div className={`detail-body${stale || status === "loading" ? " is-stale" : ""}`}>
        <div className="charts">
          <Sparkline xs={series.xs} ys={series.dur} colorVar="--chart-dur" band={durBand} markX={markFrame} format={fmtUs} label="duration µs per frame" onPick={pick} onRange={range} />
          {metric ? (
            <Sparkline xs={series.xs} ys={series.val} colorVar="--chart-val" band={valBand} markX={markFrame} format={formatValue} label={`${metricLabel} per frame`} onPick={pick} onRange={range} />
          ) : null}
          <div className="hist-wrap">
            <HistogramChart
              values={histOf === "value" && metric ? series.val : series.dur}
              bins={28}
              colorVar={histOf === "value" && metric ? "--chart-val" : "--chart-dur"}
              band={histOf === "value" && metric ? valBand : durBand}
              format={histOf === "value" && metric ? formatValue : fmtUs}
              label={histOf === "value" && metric ? `${metricLabel} histogram` : "duration µs histogram"}
            />
            {metric ? (
              <div className="seg" role="radiogroup" aria-label="Histogram of">
                <button type="button" className={histOf === "value" ? "on" : ""} onClick={() => setHistOf("value")}>value</button>
                <button type="button" className={histOf === "duration" ? "on" : ""} onClick={() => setHistOf("duration")}>duration</button>
              </div>
            ) : null}
          </div>
        </div>
        <NumbersTable>
          <thead>
            <NumbersHead />
          </thead>
          <tbody>
            <NumbersRow label="duration µs" s={series.durStats} fmt={fmtUs} />
            {metric ? (
              <NumbersRow
                label={metricLabel ?? metric.name}
                s={series.valStats}
                pending={series.pending}
                of={series.xs.length}
                fmt={formatValue}
                extra={verdict ? <span className={`badge cv-${verdict.cls}`} title={verdict.reason}>{verdict.cls}</span> : null}
              />
            ) : null}
          </tbody>
        </NumbersTable>
        <div className="detail-foot dim">
          {series.xs.length} instance{series.xs.length === 1 ? "" : "s"}
          {series.valStats && series.valStats.n < series.xs.length ? ` · ${series.xs.length - series.valStats.n} without metric value (beyond coverage or no data)` : ""}
          {metric ? " · values: Nsight's per instance" : ""}
          {" · click a point to select that frame, shift-drag to set the frame range"}
        </div>
      </div>
    );
  }

  const labelTip = passLabelTip(trace.detail.passLabelNotes?.find((n) => n.passKey === pass.key));
  return (
    <section className="panel detail-panel" aria-label={TITLE}>
      {header}
      <div className="detail-title" title={labelTip ? `${pass.label}\n\n${labelTip}` : pass.label}>
        <span className={`q q${pass.queueRow % 4}`} />
        <span className="ellip">{passDisplayLabel(pass.label, passActionLabel(trace.index, trace.detail.actionNames, pass.key))}</span>
        {pipelineName ? (
          <span className="pipe-chip" title="Pipeline debug name (vkSetDebugUtilsObjectNameEXT)">
            {pipelineName}
          </span>
        ) : null}
        <span className="dim detail-range" title={markFrame !== null ? `Statistics over ${rangeText}; the selected instance is in frame ${markFrame}` : `Statistics over ${rangeText}`}>
          · {forQ ? `${forQ.range?.window ? "instances overlapping " : ""}${scopeText(forQ.range, trace.detail.frames.length)}` : rangeText}
          {markFrame !== null ? ` · instance in frame ${markFrame}` : ""}
        </span>
        <span className="spacer" />
        <AskInvestigate />
      </div>
      {content}
      <IdleLine t0={idleSpan[0]} t1={idleSpan[1]} />
    </section>
  );
}
