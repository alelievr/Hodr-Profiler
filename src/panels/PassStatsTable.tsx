// Virtualised, sortable, filterable pass statistics table. Only the rows in (and just around) the viewport
// are mounted; rows are memoised so a selection change re-renders two rows. Typing in the filter uses a
// deferred value so keystrokes never wait for the table.

import { ColResize, useColWidths } from "./ColResize.tsx";
import { colMin, colTrack } from "../state/colWidths.ts";
import { selectionText } from "../state/selRange.ts";
import { memo, useCallback, useDeferredValue, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { Stats } from "../api/types.ts";
import { passLabelTip } from "../api/types.ts";
import { useApp } from "../state/hooks.ts";
import { requestStats, selectPass, setFrameRange, setTimeRange, zoomToSelection } from "../state/actions.ts";
import { buildPassRows, filterPassRows, metricSortCol, sortPassRows } from "../state/passRows.ts";
import type { ExtraColumns, PassRow, SortColumn, SortSpec } from "../state/passRows.ts";
import { formatCv, formatFrameRange, formatUs, formatValue } from "./format.ts";
import type { CvVerdict } from "./format.ts";
import { passActionLabel } from "../state/traceIndex.ts";
import { setTableViewport } from "../state/exactActions.ts";
import { PanelTabs } from "./PanelTabs.tsx";

const ROW_H = 22;
const OVERSCAN = 10;
const EMPTY_IDS: string[] = [];

interface MetricCol {
  id: string;
  name: string;
  /** Unit of the per-pass value (metric view columns). */
  unit?: string;
}

function CvBadge({ v, cv }: { v: CvVerdict; cv: number | null }) {
  const text = v.cls === "na" ? "n/a" : v.cls;
  return (
    <span className={`badge cv-${v.cls}`} title={v.reason}>
      {text}
      {cv !== null && v.cls !== "na" ? <span className="badge-num">{formatCv(cv)}</span> : null}
    </span>
  );
}

function statsTitle(label: string, s: Stats | null, fmt: (v: number) => string): string {
  if (!s) return `${label}: no values in range`;
  return `${label}\nn ${s.n}\nmedian ${fmt(s.median)}\np5 ${fmt(s.p5)}  p95 ${fmt(s.p95)}\nmin ${fmt(s.min)}  max ${fmt(s.max)}\nmean ${fmt(s.mean)}  CV ${formatCv(s.cv)}`;
}

const fmtUs = (v: number) => `${formatUs(v)} µs`;

/** Tooltip of a cell still waiting for Nsight's values (docs/ALL_METRICS.md "Nsight-exact values"). */
export const PENDING_TIP = "Loading Nsight's exact values (one Nsight call per frame of this pass); no estimate is shown meanwhile.";
/** Column header note: where the values come from. */
const EXACT_TIP = "Nsight's value of each instance (per frame); median [p5, p95] across frames. Stall metrics are computed from Nsight's PM samples (equal to Nsight's value; spot-checked per trace).";

interface RowProps {
  row: PassRow;
  index: number;
  selected: boolean;
  cols: MetricCol[];
}

const Row = memo(function Row({ row, index, selected, cols }: RowProps) {
  return (
    <div
      className={`tr${selected ? " sel" : ""}`}
      style={{ transform: `translateY(${index * ROW_H}px)` }}
      onMouseDown={() => selectPass(row.key)}
      onDoubleClick={zoomToSelection}
      role="row"
      aria-selected={selected}
    >
      <div className="td num dim">{row.order}</div>
      <div className="td label" title={`${row.label}\nqueue ${row.queueRow}${row.labelTip ? `\n\n${row.labelTip}` : ""}`}>
        <span className={`q q${row.queueRow % 4}`} />
        {row.label}
      </div>
      <div className="td num" title={statsTitle("Duration", row.dur, fmtUs)}>
        {formatUs(row.dur.median)}
      </div>
      <div className="td num dim">
        {formatUs(row.dur.p5)}–{formatUs(row.dur.p95)}
      </div>
      {cols.map((c, i) => {
        const m = row.metrics[i];
        return (
          <div key={c.id} className="td metric" title={statsTitle(c.unit ? `${c.name} (${c.unit})` : c.name, m, formatValue)}>
            {row.pending[i] > 0 ? (
              <span className="dim pending" title={`${PENDING_TIP}
${row.pending[i]} instance${row.pending[i] === 1 ? "" : "s"} still loading`}>
                …
              </span>
            ) : m ? (
              <>
                <span className="num">{formatValue(m.median)}</span>
                <span className="num dim">
                  [{formatValue(m.p5)}, {formatValue(m.p95)}]
                </span>
                <CvBadge v={row.verdicts[i]} cv={m.cv} />
              </>
            ) : (
              <span className="dim">no values</span>
            )}
          </div>
        );
      })}
    </div>
  );
});

function SortHead({ col, sort, onSort, children, className, title, resize }: { col: SortColumn; sort: SortSpec; onSort: (c: SortColumn) => void; children: React.ReactNode; className?: string; title?: string; resize?: React.ReactNode }) {
  const active = sort.col === col;
  return (
    <button type="button" className={`th-btn${active ? " active" : ""} ${className ?? ""}`} onClick={() => onSort(col)} title={title ?? "Sort"}>
      {children}
      <span className="sort-ind">{active ? (sort.dir === 1 ? "▲" : "▼") : ""}</span>
      {resize}
    </button>
  );
}

/** Table id of the column widths (state/colWidths.ts). */
const COLS_TABLE = "passStats";
const rs = (col: string, label: string) => <ColResize table={COLS_TABLE} col={col} label={label} />;

function FrameRangeControl() {
  const range = useApp((s) => s.frameRange);
  const timeRange = useApp((s) => s.timeRange);
  const precise = !!timeRange && !timeRange.wholeFrames;
  const frameCount = useApp((s) => s.trace?.detail.frames.length ?? 0);
  const [a, setA] = useState("");
  const [b, setB] = useState("");
  useEffect(() => {
    setA(range ? String(range[0]) : "");
    setB(range ? String(range[1]) : "");
  }, [range]);
  if (frameCount === 0) return <span className="dim">no frames</span>;
  const commit = () => {
    const x = parseInt(a, 10);
    const y = parseInt(b, 10);
    if (Number.isFinite(x) && Number.isFinite(y)) setFrameRange([x, y]);
    else if (a === "" && b === "") setFrameRange(null);
    else if (Number.isFinite(x)) setFrameRange([x, frameCount - 1]);
    else if (Number.isFinite(y)) setFrameRange([0, y]);
  };
  const onKey = (e: React.KeyboardEvent) => {
    if (e.key === "Enter") commit();
  };
  return (
    <span
      className="frame-range"
      title={
        precise
          ? "Stats cover the pass instances overlapping the selected time range (drag on the timeline, double-click a marker). The frame boxes show the frames containing it; edit them to select whole frames."
          : "Frames used for stats (inclusive). Drag on the timeline for a precise time range, or shift-drag across a sparkline for frames."
      }
    >
      <span className="dim">Frames</span>
      <input className="num-input" inputMode="numeric" placeholder="0" value={a} onChange={(e) => setA(e.target.value)} onBlur={commit} onKeyDown={onKey} aria-label="First frame" />
      <span className="dim">–</span>
      <input className="num-input" inputMode="numeric" placeholder={String(frameCount - 1)} value={b} onChange={(e) => setB(e.target.value)} onBlur={commit} onKeyDown={onKey} aria-label="Last frame" />
      <span className={precise ? "sel-precise" : "dim"}>{precise ? selectionText({ timeRange, frameRange: range }, frameCount) : formatFrameRange(range, frameCount)}</span>
      {range || timeRange ? (
        <button type="button" className="btn tiny" onClick={() => setTimeRange(null)} title="Clear the selection: all frames (Esc in the timeline)">
          All
        </button>
      ) : null}
    </span>
  );
}

export function PassStatsTable() {
  const trace = useApp((s) => s.trace);
  const stats = useApp((s) => s.passStats);
  const status = useApp((s) => s.passStatsStatus);
  const error = useApp((s) => s.passStatsError);
  const tableIds = useApp((s) => (s.trace ? s.tableIds : EMPTY_IDS));
  const selectedPass = useApp((s) => s.selection.passKey);
  const viewCols = useApp((s) => s.metricColumns);
  const viewStats = useApp((s) => s.metricPassStats);
  const widths = useColWidths(COLS_TABLE);

  const [sort, setSort] = useState<SortSpec>({ col: "order", dir: 1 });
  const [filter, setFilter] = useState("");
  const deferredFilter = useDeferredValue(filter);

  const sampleIntervalNs = trace?.detail.meta.sampleIntervalNs ?? null;
  // imported metrics (per-action values), then the metric view's columns and the pinned metrics (PM series per pass)
  const extra = useMemo<ExtraColumns | null>(() => {
    if (!viewCols.length) return null;
    const pos = new Map((viewStats?.columns ?? []).map((id, i) => [id, i]));
    const byPass = new Map<number, (Stats | null)[]>();
    const pendingByPass = new Map<number, number[]>();
    for (const r of viewStats?.rows ?? []) {
      byPass.set(r.passKey, viewCols.map((c) => { const i = pos.get(c.id); return i === undefined ? null : (r.values[i] ?? null); }));
      // a column not computed yet (view just switched) counts as pending too
      pendingByPass.set(r.passKey, viewCols.map((c) => { const i = pos.get(c.id); return i === undefined ? 1 : (r.pending?.[i] ?? 0); }));
    }
    return { ids: viewCols.map((c) => c.id), byPass, pendingByPass };
  }, [viewCols, viewStats]);
  const allIds = useMemo(() => (extra ? [...tableIds, ...extra.ids] : tableIds), [tableIds, extra]);
  const cols = useMemo<MetricCol[]>(
    () => [...tableIds.map((id) => ({ id, name: trace?.index.metricById.get(id)?.name ?? id })), ...viewCols.map((c) => ({ id: c.id, name: c.name, unit: c.unit }))],
    [tableIds, trace, viewCols],
  );
  // Pass labels carry the action display label ("<pipeline> · <call>") where the pipeline is named.
  const actionLabelOf = useMemo(() => (trace ? (key: number) => passActionLabel(trace.index, trace.detail.actionNames, key) : undefined), [trace]);
  const labelTipOf = useMemo(() => {
    const notes = new Map((trace?.detail.passLabelNotes ?? []).map((n) => [n.passKey, n]));
    return (key: number) => passLabelTip(notes.get(key));
  }, [trace]);
  const rows = useMemo(() => (stats ? buildPassRows(stats, tableIds, sampleIntervalNs, actionLabelOf, labelTipOf, extra) : []), [stats, tableIds, sampleIntervalNs, actionLabelOf, labelTipOf, extra]);
  const visibleRows = useMemo(() => sortPassRows(filterPassRows(rows, deferredFilter), sort, allIds), [rows, deferredFilter, sort, allIds]);

  const onSort = useCallback((col: SortColumn) => {
    setSort((s) => (s.col === col ? { col, dir: s.dir === 1 ? -1 : 1 } : { col, dir: col === "label" || col === "order" ? 1 : -1 }));
  }, []);

  // ---- virtualisation
  const scrollRef = useRef<HTMLDivElement>(null);
  const [win, setWin] = useState({ first: 0, last: 40 });
  const measure = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const top = Math.max(0, el.scrollTop - ROW_H);
    const first = Math.max(0, Math.floor(top / ROW_H) - OVERSCAN);
    const last = Math.ceil((top + el.clientHeight) / ROW_H) + OVERSCAN;
    setWin((w) => (w.first === first && w.last === last ? w : { first, last }));
  }, []);
  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, [measure]);

  // ---- keep the selected row in view (selection may come from the timeline)
  const selIndex = useMemo(() => (selectedPass === null ? -1 : visibleRows.findIndex((r) => r.key === selectedPass)), [visibleRows, selectedPass]);
  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (!el || selIndex < 0) return;
    const top = selIndex * ROW_H; // body coordinates (header is sticky, ROW_H tall)
    const viewTop = el.scrollTop;
    const viewH = el.clientHeight - ROW_H;
    if (top < viewTop) el.scrollTop = top;
    else if (top + ROW_H > viewTop + viewH) el.scrollTop = top + ROW_H - viewH;
  }, [selIndex]);

  const onKeyDown = (e: React.KeyboardEvent) => {
    if (visibleRows.length === 0) return;
    const page = Math.max(1, Math.floor((scrollRef.current?.clientHeight ?? 200) / ROW_H) - 2);
    if (e.key === "Enter") {
      e.preventDefault();
      zoomToSelection();
      return;
    }
    let i = selIndex;
    switch (e.key) {
      case "ArrowDown":
        i = i < 0 ? 0 : Math.min(visibleRows.length - 1, i + 1);
        break;
      case "ArrowUp":
        i = i < 0 ? 0 : Math.max(0, i - 1);
        break;
      case "PageDown":
        i = Math.min(visibleRows.length - 1, Math.max(0, i) + page);
        break;
      case "PageUp":
        i = Math.max(0, i - page);
        break;
      case "Home":
        i = 0;
        break;
      case "End":
        i = visibleRows.length - 1;
        break;
      default:
        return;
    }
    e.preventDefault();
    selectPass(visibleRows[i].key);
  };

  // what is on screen (rows and metric columns) asks for its Nsight values first (exactActions.ts)
  const [hscroll, setHscroll] = useState({ left: 0, width: 0 });
  useEffect(() => {
    const el = scrollRef.current;
    let x0 = colMin(widths, "order", 40) + colMin(widths, "label", 220) + colMin(widths, "dur", 64) + colMin(widths, "spread", 112);
    const ids = cols.filter((c) => {
      const w = colMin(widths, c.id, 214);
      const vis = x0 + w > hscroll.left && x0 < hscroll.left + (hscroll.width || el?.clientWidth || 1600);
      x0 += w;
      return vis;
    }).map((c) => c.id);
    const firstRow = Math.max(0, Math.floor((el?.scrollTop ?? 0) / ROW_H) - 1);
    const lastRow = Math.ceil(((el?.scrollTop ?? 0) + (el?.clientHeight ?? 600)) / ROW_H);
    const passes = visibleRows.slice(firstRow, lastRow).map((r) => r.key);
    const sortCol = cols.find((c) => sort.col === metricSortCol(c.id, "median") || sort.col === metricSortCol(c.id, "cv"))?.id ?? null;
    setTableViewport(passes, ids, sortCol);
  }, [visibleRows, cols, win, hscroll, sort, widths]);

  // column widths: the defaults, or what the user dragged (persisted per column key)
  const gridCols = [
    colTrack(widths, "order", "40px"),
    colTrack(widths, "label", "minmax(220px, 1fr)"),
    colTrack(widths, "dur", "64px"),
    colTrack(widths, "spread", "112px"),
    ...cols.map((c) => colTrack(widths, c.id, "214px")),
  ].join(" ");
  const minWidth = colMin(widths, "order", 40) + colMin(widths, "label", 220) + colMin(widths, "dur", 64) + colMin(widths, "spread", 112) + cols.reduce((s, c) => s + colMin(widths, c.id, 214), 0);
  const updating = status === "loading" && stats !== null;

  let body: React.ReactNode;
  if (!trace) body = <div className="empty">No trace open.</div>;
  else if (stats === null && status === "error") body = <ErrorBox message={error} onRetry={() => requestStats(true)} />;
  else if (stats === null) body = <div className="empty">Computing pass stats…</div>;
  else if (rows.length === 0) body = <div className="empty">No passes in this frame range.</div>;
  else if (visibleRows.length === 0) body = <div className="empty">No pass matches “{deferredFilter}”.</div>;
  else body = null;

  const slice = visibleRows.slice(win.first, Math.min(visibleRows.length, win.last));

  return (
    <section className={`panel stats-panel${updating ? " updating" : ""}`} aria-label="Pass stats">
      <div className="panel-bar">
        <PanelTabs />
        <input
          id="pass-filter"
          className="filter"
          type="search"
          placeholder="Filter passes  ( / )"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "ArrowDown" || e.key === "Enter") {
              e.preventDefault();
              scrollRef.current?.focus();
            } else if (e.key === "Escape") {
              if (filter) {
                e.stopPropagation();
                setFilter("");
              } else (e.target as HTMLInputElement).blur();
            }
          }}
          spellCheck={false}
        />
        <span className="dim count">
          {stats ? `${visibleRows.length}/${rows.length}` : ""}
        </span>
        <FrameRangeControl />
        <span className="spacer" />
        {updating ? <span className="updating-label">updating…</span> : null}
        {status === "error" && stats !== null ? (
          <span className="err-inline" title={error ?? ""}>
            stats failed <button type="button" className="btn tiny" onClick={() => requestStats(true)}>Retry</button>
          </span>
        ) : null}
      </div>
      <div className="progress-line" />
      <div
        className="table-scroll"
        ref={scrollRef}
        tabIndex={0}
        onScroll={(e) => {
          measure();
          const el = e.currentTarget;
          if (el.scrollLeft !== hscroll.left || el.clientWidth !== hscroll.width) setHscroll({ left: el.scrollLeft, width: el.clientWidth });
        }}
        onKeyDown={onKeyDown}
        role="grid"
        aria-rowcount={visibleRows.length}
        data-colroot=".tr"
      >
        <div className="thead" style={{ gridTemplateColumns: gridCols, minWidth }}>
          <SortHead col="order" sort={sort} onSort={onSort} className="num" title="Trace order" resize={rs("order", "#")}>#</SortHead>
          <SortHead col="label" sort={sort} onSort={onSort} resize={rs("label", "Pass")}>Pass</SortHead>
          <SortHead col="dur" sort={sort} onSort={onSort} className="num" title="Median duration (µs)" resize={rs("dur", "median duration")}>med µs</SortHead>
          <SortHead col="spread" sort={sort} onSort={onSort} className="num" title="p5–p95 duration (µs); sorts by spread" resize={rs("spread", "p5–p95")}>p5–p95 µs</SortHead>
          {cols.map((c) => (
            <div key={c.id} className="th-metric">
              <SortHead col={metricSortCol(c.id, "median")} sort={sort} onSort={onSort} className="grow" title={`${c.name}${c.unit ? ` (${c.unit})` : ""}: median [p5, p95] across frames — sort by median

${EXACT_TIP}`}>
                <span className="ellip">{c.name}</span>
                {c.unit ? <span className="dim th-unit">{c.unit}</span> : null}
              </SortHead>
              <SortHead col={metricSortCol(c.id, "cv")} sort={sort} onSort={onSort} title="Sort by CV (frame-to-frame variation)">
                CV
              </SortHead>
              {rs(c.id, c.name)}
            </div>
          ))}
        </div>
        {body ?? (
          <div className="tbody" style={{ height: visibleRows.length * ROW_H, minWidth, ["--cols" as string]: gridCols }}>
            {slice.map((r, k) => (
              <Row key={r.key} row={r} index={win.first + k} selected={r.key === selectedPass} cols={cols} />
            ))}
          </div>
        )}
      </div>
    </section>
  );
}

export function ErrorBox({ message, onRetry }: { message: string | null; onRetry?: () => void }) {
  return (
    <div className="error-box" role="alert">
      <span>{message ?? "Something went wrong."}</span>
      {onRetry ? (
        <button type="button" className="btn" onClick={onRetry}>
          Retry
        </button>
      ) : null}
    </div>
  );
}
