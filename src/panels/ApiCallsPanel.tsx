// API calls list: every API call in call order, virtualised (only rows in and around the viewport are
// mounted) and paged (500 events per get_api_events request, fetched for the visible window only, throttled
// while scrolling, cached in state/apiEvents.ts). Rows are memoised: a focus change re-renders the few rows
// whose highlight changed; a page landing re-renders only rows that were placeholders.
//
// Filter: function-name / marker-name substring, client-side over the pages loaded so far, plus an
// explicit "search all" that scans the whole stream in the background keeping only the matches.

import { ColResize, useColWidths } from "./ColResize.tsx";
import { colMin, colTrack } from "../state/colWidths.ts";
import { memo, useCallback, useDeferredValue, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ApiEvent, Marker } from "../api/types.ts";
import { useApp, useSlice } from "../state/hooks.ts";
import { selectApiEvent, zoomToSelection } from "../state/actions.ts";
import { API_PAGE, apiPages, apiScan, ensureApiRange, getApiEvent, loadedPages, retryApiPages, startScan, stopScan } from "../state/apiEvents.ts";
import type { OpenTrace } from "../state/app.ts";
import { rangeKind, rangeName } from "../state/rangeIndex.ts";
import { formatCount, formatUs } from "./format.ts";
import { PanelTabs } from "./PanelTabs.tsx";

const ROW_H = 20;
const OVERSCAN = 12;
/** Extra events fetched on each side of the window. */
const PREFETCH = 200;
const FETCH_THROTTLE_MS = 50;
const INDENT_PX = 14;
/** Columns: key, default grid track, minimum width for the min-width sum. Resizable (ColResize). */
const API_COLS: [string, string, number][] = [
  ["index", "60px", 60],
  ["frame", "44px", 44],
  ["call", "minmax(240px, 1.5fr)", 240],
  ["type", "80px", 80],
  ["gpu", "66px", 66],
  ["linked", "minmax(160px, 1fr)", 160],
];
const API_TABLE = "apiCalls";
const rsApi = (col: string, label: string) => <ColResize table={API_TABLE} col={col} label={label} />;

interface Ctx {
  trace: OpenTrace;
  markers: Map<number, Marker>;
}

const RANGE_KIND_LABEL: Record<string, string> = { submit: "submit", commandBuffer: "cmd buffer", pipeline: "pipeline", barrier: "barrier", sync: "sync" };

function badgeOf(ev: ApiEvent): [string, string] {
  switch (ev.callType) {
    case "action": {
      const f = ev.functionName;
      if (/Dispatch|TraceRays/i.test(f)) return ["dispatch", "dispatch"];
      if (/Draw/i.test(f)) return ["draw", "draw"];
      if (/Copy|Fill|Clear|Blit|Resolve|Update/i.test(f)) return ["copy", "copy"];
      return ["action", "action"];
    }
    case "bind_pipeline":
      return ["bind", "bind"];
    case "barrier":
      return ["barrier", "barrier"];
    case "begin_marker":
    case "end_marker":
      return ["marker", "marker"];
    case "submit":
      return ["submit", "submit"];
    case "generic_rangeless":
      return ["call", "call"];
    default:
      return ["call", ev.callType.replace(/_/g, " ")];
  }
}

function markerDepth(ctx: Ctx, id: number | null): number {
  if (id === null) return -1;
  return ctx.markers.get(id)?.depth ?? 0;
}

/** Lower-cased text the filter matches: function name, plus the marker name for begin/end rows. */
function searchText(ctx: Ctx, ev: ApiEvent): string {
  if ((ev.callType === "begin_marker" || ev.callType === "end_marker") && ev.marker !== null) {
    return `${ev.functionName} ${ctx.markers.get(ev.marker)?.name ?? ""}`.toLowerCase();
  }
  return ev.functionName.toLowerCase();
}

interface RowProps {
  ev: ApiEvent | undefined;
  index: number;
  pos: number;
  sel: boolean;
  rel: boolean;
  ctx: Ctx;
}

const Row = memo(function Row({ ev, index, pos, sel, rel, ctx }: RowProps) {
  const style = { transform: `translateY(${pos * ROW_H}px)` };
  if (!ev) {
    return (
      <div className="tr api-row pending" style={style} role="row">
        <div className="td num dim">{index}</div>
        <div className="td" />
        <div className="td dim">…</div>
      </div>
    );
  }
  const t = ctx.trace;
  const isBegin = ev.callType === "begin_marker";
  const isEnd = ev.callType === "end_marker";
  const group = isBegin || isEnd;
  const depth = group ? Math.max(0, markerDepth(ctx, ev.marker)) : markerDepth(ctx, ev.marker) + 1;
  const markerName = group && ev.marker !== null ? (ctx.markers.get(ev.marker)?.name ?? `marker ${ev.marker}`) : null;
  const [badgeCls, badgeText] = badgeOf(ev);
  const dur = ev.startNs !== null && ev.endNs !== null ? formatUs(ev.endNs - ev.startNs) : "";
  let linked: React.ReactNode = null;
  let linkedTitle = "";
  if (ev.action !== null && ev.action < t.index.count) {
    linkedTitle = t.detail.actionNames[t.index.nameIdx[ev.action]] ?? "";
    linked = linkedTitle;
  } else if (ev.range !== null && ev.range < t.ranges.count) {
    const kind = rangeKind(t.ranges, ev.range);
    linkedTitle = rangeName(t.ranges, ev.range);
    linked = (
      <>
        <span className="dim kind">{kind ? RANGE_KIND_LABEL[kind] : "range"}</span> {linkedTitle}
      </>
    );
  }
  const cls = `tr api-row${sel ? " sel" : rel ? " rel" : ""}${group ? " group" : ""}${isEnd ? " end" : ""}`;
  return (
    <div
      className={cls}
      style={style}
      role="row"
      aria-selected={sel}
      onMouseDown={(e) => {
        if (e.button === 0) selectApiEvent(ev);
      }}
      onDoubleClick={ev.action !== null ? zoomToSelection : undefined}
    >
      <div className="td num dim">{ev.index}</div>
      <div className="td num dim">{ev.frame ?? ""}</div>
      <div className="td fn" title={markerName ? `${ev.functionName}: ${markerName}` : ev.functionName}>
        <span className="indent" style={{ width: depth * INDENT_PX }} />
        {ev.queueRow !== null ? <span className={`q q${ev.queueRow % 4}`} /> : <span className="q none" />}
        {group ? (
          <span className="ellip">
            <span className="caret">{isBegin ? "▾" : "▴"}</span> {markerName}
          </span>
        ) : (
          <span className="ellip mono">{ev.functionName}</span>
        )}
      </div>
      <div className="td">
        <span className={`badge call-${badgeCls}`}>{badgeText}</span>
      </div>
      <div className="td num">{dur}</div>
      <div className="td linked" title={linkedTitle}>
        {linked}
      </div>
    </div>
  );
});

/** Position of event `index` in an ascending match list, or -1. */
function posInMatches(matches: ApiEvent[], index: number): number {
  let lo = 0;
  let hi = matches.length - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    const v = matches[mid].index;
    if (v === index) return mid;
    if (v < index) lo = mid + 1;
    else hi = mid - 1;
  }
  return -1;
}

export function ApiCallsPanel({ active }: { active: boolean }) {
  const trace = useApp((s) => s.trace);
  const focus = useApp((s) => s.apiFocus);
  const widths = useColWidths(API_TABLE);
  const grid = API_COLS.map(([k, d]) => colTrack(widths, k, d)).join(" ");
  const minW = API_COLS.reduce((n, [k, , m]) => n + colMin(widths, k, m), 0);
  const version = useSlice(apiPages, (s) => s.version);
  const loading = useSlice(apiPages, (s) => s.loading);
  const pageError = useSlice(apiPages, (s) => s.error);
  const scan = useSlice(apiScan, (s) => s.scan);
  const total = trace?.detail.apiEventCount ?? 0;

  const [filter, setFilter] = useState("");
  const deferredFilter = useDeferredValue(filter);
  const query = deferredFilter.trim().toLowerCase();

  const ctx = useMemo<Ctx | null>(() => (trace ? { trace, markers: new Map(trace.detail.markers.map((m) => [m.id, m])) } : null), [trace]);
  const match = useMemo(() => (ctx && query ? (ev: ApiEvent) => searchText(ctx, ev).includes(query) : null), [ctx, query]);

  // A scan for another query is stale.
  useEffect(() => {
    if (scan.query && scan.query !== query) stopScan();
  }, [query, scan.query]);

  const matches = useMemo<ApiEvent[] | null>(() => {
    if (!match) return null;
    if (scan.query === query && scan.done) return scan.hits;
    const byIndex = new Map<number, ApiEvent>();
    for (const [, evs] of loadedPages()) for (const ev of evs) if (match(ev)) byIndex.set(ev.index, ev);
    if (scan.query === query) for (const ev of scan.hits) byIndex.set(ev.index, ev);
    return [...byIndex.values()].sort((a, b) => a.index - b.index);
  }, [match, version, scan, query]); // `version`: pages landed

  const rowCount = matches ? matches.length : total;

  // ---- virtualisation
  const scrollRef = useRef<HTMLDivElement>(null);
  const [win, setWin] = useState({ first: 0, last: 60 });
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
  // New trace: back to the top.
  useLayoutEffect(() => {
    if (scrollRef.current) scrollRef.current.scrollTop = 0;
    setFilter("");
  }, [trace]);
  // New filter query: top of the results (the focus effect below re-centres on the focus if it matches).
  useLayoutEffect(() => {
    if (scrollRef.current) scrollRef.current.scrollTop = 0;
    measure();
  }, [query, measure]);

  // ---- page fetching for the window (throttled: leading + trailing, ≤ 1 round per 50 ms)
  const throttle = useRef<{ timer: ReturnType<typeof setTimeout> | undefined; last: number; want: [number, number] | null }>({ timer: undefined, last: 0, want: null });
  useEffect(() => {
    if (!active || matches || total === 0) return;
    const th = throttle.current;
    th.want = [win.first - PREFETCH, win.last + PREFETCH];
    const run = () => {
      th.timer = undefined;
      th.last = performance.now();
      if (th.want) ensureApiRange(th.want[0], th.want[1]);
    };
    const wait = FETCH_THROTTLE_MS - (performance.now() - th.last);
    if (wait <= 0 && th.timer === undefined) run();
    else if (th.timer === undefined) th.timer = setTimeout(run, Math.max(0, wait));
  }, [active, matches, total, win.first, win.last, trace, pageError]);
  useEffect(() => () => clearTimeout(throttle.current.timer), []);

  // ---- keep the focused event in view (focus may come from the timeline)
  const focusPos = useMemo(() => {
    if (!focus) return -1;
    if (!matches) return focus.index < total ? focus.index : -1;
    return posInMatches(matches, focus.index);
  }, [focus, matches, total]);
  const fromPos = useMemo(() => {
    if (!focus || focusPos < 0) return -1;
    if (!matches) return focus.from;
    const p = posInMatches(matches, focus.from);
    return p >= 0 ? p : focusPos;
  }, [focus, focusPos, matches]);
  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (!active || !el || focusPos < 0) return;
    const viewTop = el.scrollTop;
    const viewH = el.clientHeight - ROW_H; // header is sticky, ROW_H tall
    if (viewH <= 0) return;
    const bottom = (focusPos + 1) * ROW_H;
    // Only when the focused row itself is off-screen (a click just above its binds must not jump).
    if (focusPos * ROW_H >= viewTop && bottom <= viewTop + viewH) return;
    // Bring the run (binds … call) into view, its first row about a third from the top.
    const top = Math.min(fromPos, focusPos) * ROW_H;
    let want = top - viewH / 3;
    if (bottom - want > viewH) want = bottom - viewH;
    el.scrollTop = Math.max(0, want);
    measure();
  }, [focusPos, fromPos, active, measure]);

  const eventAt = useCallback((pos: number): ApiEvent | undefined => (matches ? matches[pos] : getApiEvent(pos)), [matches]);

  const onKeyDown = (e: React.KeyboardEvent) => {
    if (rowCount === 0) return;
    const page = Math.max(1, Math.floor((scrollRef.current?.clientHeight ?? 200) / ROW_H) - 2);
    if (e.key === "Enter") {
      e.preventDefault();
      zoomToSelection();
      return;
    }
    let p = focusPos;
    switch (e.key) {
      case "ArrowDown":
        p = p < 0 ? win.first + OVERSCAN : Math.min(rowCount - 1, p + 1);
        break;
      case "ArrowUp":
        p = p < 0 ? win.first + OVERSCAN : Math.max(0, p - 1);
        break;
      case "PageDown":
        p = Math.min(rowCount - 1, Math.max(0, p) + page);
        break;
      case "PageUp":
        p = Math.max(0, p - page);
        break;
      case "Home":
        p = 0;
        break;
      case "End":
        p = rowCount - 1;
        break;
      default:
        return;
    }
    e.preventDefault();
    const ev = eventAt(p);
    if (ev) selectApiEvent(ev);
    else {
      // Not loaded yet: scroll there; the page arrives shortly.
      const el = scrollRef.current;
      if (el) el.scrollTop = Math.max(0, p * ROW_H - el.clientHeight / 3);
      if (!matches) ensureApiRange(p - API_PAGE / 2, p + API_PAGE / 2);
    }
  };

  let body: React.ReactNode = null;
  if (!trace || !ctx) body = <div className="empty">No trace open.</div>;
  else if (total === 0) body = <div className="empty">This trace has no API calls.</div>;
  else if (matches && matches.length === 0) {
    body = <div className="empty">{scan.query === query && scan.done ? `No API call matches “${deferredFilter}”.` : `No loaded API call matches “${deferredFilter}” — search all to scan the whole trace.`}</div>;
  }

  const first = Math.max(0, win.first);
  const last = Math.min(rowCount, win.last);
  const rows: React.ReactNode[] = [];
  if (!body && ctx) {
    const fi = focus ? focus.index : -1;
    const ff = focus ? focus.from : -1;
    for (let pos = first; pos < last; pos++) {
      const ev = eventAt(pos);
      const index = ev ? ev.index : pos;
      rows.push(<Row key={index} ev={ev} index={index} pos={pos} sel={index === fi} rel={index >= ff && index < fi} ctx={ctx} />);
    }
  }

  const scanThis = scan.query === query && query !== "";
  const searchAll = match && !(scanThis && scan.done) ? (
    scanThis && scan.running ? (
      <span className="dim count" title="Scanning all API calls">
        scanning {Math.round((scan.scanned / Math.max(1, scan.total)) * 100)}%
        <button type="button" className="btn tiny" onClick={stopScan}>Stop</button>
      </span>
    ) : (
      <button type="button" className="btn tiny" onClick={() => match && void startScan(query, match)} title="Scan every API call for matches (pages are not kept)">
        Search all {formatCount(total)}
      </button>
    )
  ) : null;

  return (
    <section className={`panel api-panel${loading > 0 ? " updating" : ""}`} aria-label="API calls">
      <div className="panel-bar">
        <PanelTabs />
        <input
          id="api-filter"
          className="filter"
          type="search"
          placeholder="Filter calls  ( / )"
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
          aria-label="Filter API calls by function name"
        />
        <span className="dim count">{trace ? (matches ? `${formatCount(matches.length)}${scanThis && scan.done ? "" : "+"} / ${formatCount(total)}` : formatCount(total)) : ""}</span>
        {searchAll}
        <span className="spacer" />
        {pageError ? (
          <span className="err-inline" title={pageError}>
            load failed <button type="button" className="btn tiny" onClick={retryApiPages}>Retry</button>
          </span>
        ) : null}
        {scanThis && scan.error ? <span className="err-inline" title={scan.error}>search failed</span> : null}
      </div>
      <div className="progress-line" />
      <div className="table-scroll" ref={scrollRef} tabIndex={0} onScroll={measure} onKeyDown={onKeyDown} role="grid" aria-rowcount={rowCount} data-colroot=".tr">
        <div className="thead api-head" style={{ gridTemplateColumns: grid, minWidth: minW }}>
          <div className="th num">#{rsApi("index", "#")}</div>
          <div className="th num" title="Frame">fr{rsApi("frame", "frame")}</div>
          <div className="th">Call{rsApi("call", "Call")}</div>
          <div className="th">Type{rsApi("type", "Type")}</div>
          <div className="th num" title="GPU duration of the linked work (µs); blank for rangeless calls">GPU µs{rsApi("gpu", "GPU µs")}</div>
          <div className="th">Action / range{rsApi("linked", "Action / range")}</div>
        </div>
        {body ?? (
          <div className="tbody" style={{ height: rowCount * ROW_H, minWidth: minW, ["--cols" as string]: grid }}>
            {rows}
          </div>
        )}
      </div>
    </section>
  );
}
