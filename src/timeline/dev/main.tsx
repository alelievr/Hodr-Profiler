// Timeline dev harness (timeline-dev.html): synthetic 100k-action + 100k-range trace, full-screen TimelineView,
// FPS / frame-time readout, sub-row toggles. Query params: ?frames=N (default 3000), ?canvas=1 (force Canvas2D
// fallback), ?bench=1 (scripted pan/zoom benchmark; results in window.__bench and the HUD; all rows on),
// ?rows=all|default|none (initial sub-row visibility), ?ranges=0 (no queue ranges),
// ?cats=expanded|collapsed|hidden (initial mode of every breakdown category; bench default: expanded),
// ?cats=0 (no categories). Category envelopes are pushed with TimelineRenderer.setCategoryData (no React).

import { useCallback, useMemo, useRef, useState, type CSSProperties } from "react";
import { createRoot } from "react-dom/client";
import { TimelineView } from "../TimelineView";
import type { FrameStats, TimelineRenderer } from "../TimelineRenderer";
import type { CategoryMode, MetricLane, RowVisibility, TimelineSelection, ViewRange } from "../types";
import { synthCategories, synthCategoryEnvelopes, synthLanes, synthTrace, type SynthTrace } from "./synth";
import { HEADER_W } from "../model";
import { stallRecordBytes } from "../categories";

const params = new URLSearchParams(location.search);
const FRAMES = Number(params.get("frames") ?? 3000);
const FORCE_CANVAS = params.get("canvas") === "1";
const BENCH = params.get("bench") === "1";
const ROWS_PARAM = params.get("rows") ?? (BENCH ? "all" : "default");
const INITIAL_ROWS: RowVisibility =
  ROWS_PARAM === "all"
    ? { submits: true, commandBuffers: true, pipelines: true, barriers: true }
    : ROWS_PARAM === "none"
      ? { submits: false, commandBuffers: false, pipelines: false, barriers: false }
      : { submits: true, commandBuffers: false, pipelines: true, barriers: false };

const CATS_PARAM = params.get("cats") ?? (BENCH ? "expanded" : "collapsed");
const genT0 = performance.now();
const TRACE = synthTrace({ frames: FRAMES, ranges: params.get("ranges") !== "0" });
const GEN_MS = performance.now() - genT0;
const catT0 = performance.now();
const CATS = CATS_PARAM === "0" ? null : synthCategories(TRACE);
const CAT_GEN_MS = performance.now() - catT0;
const INITIAL_MODES: Record<string, CategoryMode> = Object.fromEntries(
  (CATS?.defs ?? []).map((d) => [d.id, (["hidden", "collapsed", "expanded"].includes(CATS_PARAM) ? CATS_PARAM : "collapsed") as CategoryMode]),
);
const CAT_SERIES = (CATS?.defs ?? []).reduce((a, d) => a + d.series.length, 0);
/** Envelope pushes: synth time (stands in for the IPC fetch) and push time (renderer + upload). */
const catPush = { n: 0, synthMs: 0, pushMs: 0, buckets: 0 };
const ACTION_COUNT = TRACE.data.actions.byteLength / 32;
const RANGE_COUNT = TRACE.data.ranges.byteLength / 32;
const ROW_TOGGLES: [keyof RowVisibility, string][] = [
  ["submits", "Submits"],
  ["commandBuffers", "Cmd buffers"],
  ["pipelines", "Pipelines"],
  ["barriers", "Barriers"],
];

interface BenchPhase {
  name: string;
  frames: number;
  cpuAvg: number;
  cpuP95: number;
  cpuMax: number;
  gpuAvg: number | null;
  intervalAvg: number;
  intervalP95: number;
}

declare global {
  interface Window {
    __bench?: {
      done: boolean;
      backend: string;
      width: number;
      height: number;
      dpr: number;
      actions: number;
      ranges: number;
      rows: RowVisibility;
      categories: Record<string, CategoryMode>;
      categorySeries: number;
      categoryBuckets: number;
      stallBars: number;
      envelopePushes: { n: number; synthMsAvg: number; pushMsAvg: number };
      phases: BenchPhase[];
    };
    __setRows?: (v: RowVisibility) => void;
    __setHighlightRange?: (id: number | null) => void;
    __setCatModes?: (m: Record<string, CategoryMode>) => void;
  }
}

const pct = (a: number[], p: number) => {
  if (!a.length) return 0;
  const s = [...a].sort((x, y) => x - y);
  return s[Math.min(s.length - 1, Math.floor(p * s.length))];
};
const avg = (a: number[]) => (a.length ? a.reduce((x, y) => x + y, 0) / a.length : 0);

/** Scripted continuous pan/zoom, one view change per animation frame. */
async function runBench(r: TimelineRenderer, trace: SynthTrace, report: (s: string) => void) {
  const D = trace.data.durationNs;
  const frame = () => new Promise<number>((res) => requestAnimationFrame(res));
  // wait for the backend and a few warm-up frames
  while (r.backendKind === "pending") await frame();
  for (let i = 0; i < 30; i++) await frame();
  const lerp = (a: number, b: number, k: number) => a + (b - a) * k;
  const fullSpan = D * 1.04;
  const phases: { name: string; n: number; view: (k: number) => ViewRange }[] = [
    {
      name: "fit-all pan (all 100k visible)",
      n: 240,
      view: (k) => {
        const c = D / 2 + Math.sin(k * Math.PI * 4) * D * 0.01;
        return { startNs: c - fullSpan / 2, endNs: c + fullSpan / 2 };
      },
    },
    {
      name: "zoom in full → 2 frames",
      n: 240,
      view: (k) => {
        const span = Math.exp(lerp(Math.log(fullSpan), Math.log(16e6), k));
        const c = lerp(D / 2, D * 0.3, k);
        return { startNs: c - span / 2, endNs: c + span / 2 };
      },
    },
    {
      name: "pan at 2 frames (labels)",
      n: 240,
      view: (k) => {
        const c = lerp(D * 0.3, D * 0.6, k);
        return { startNs: c - 8e6, endNs: c + 8e6 };
      },
    },
    {
      name: "zoom out 2 frames → 1/3 trace",
      n: 240,
      view: (k) => {
        const span = Math.exp(lerp(Math.log(16e6), Math.log(D / 3), k));
        const c = lerp(D * 0.6, D * 0.45, k);
        return { startNs: c - span / 2, endNs: c + span / 2 };
      },
    },
  ];
  const results: BenchPhase[] = [];
  let cur: number[] = [];
  let gpu: number[] = [];
  const prevOnFrame = r.onFrame;
  r.onFrame = (s) => {
    prevOnFrame?.(s);
    cur.push(s.cpuMs);
    if (s.gpuMs !== null) gpu.push(s.gpuMs);
  };
  for (const ph of phases) {
    cur = [];
    gpu = [];
    const intervals: number[] = [];
    let last = await frame();
    for (let i = 0; i < ph.n; i++) {
      r.setView(ph.view(i / (ph.n - 1)));
      const now = await frame();
      intervals.push(now - last);
      last = now;
    }
    results.push({
      name: ph.name,
      frames: cur.length,
      cpuAvg: avg(cur),
      cpuP95: pct(cur, 0.95),
      cpuMax: Math.max(0, ...cur),
      gpuAvg: gpu.length ? avg(gpu) : null,
      intervalAvg: avg(intervals),
      intervalP95: pct(intervals, 0.95),
    });
    report(results.map(fmtPhase).join("\n"));
  }
  r.onFrame = prevOnFrame;
  const c = document.querySelector("canvas");
  window.__bench = {
    done: true,
    backend: r.backendKind,
    width: c?.width ?? 0,
    height: c?.height ?? 0,
    dpr: window.devicePixelRatio,
    actions: ACTION_COUNT,
    ranges: RANGE_COUNT,
    rows: r.rowVisibility,
    categories: r.categoryModes,
    categorySeries: CAT_SERIES,
    categoryBuckets: catPush.buckets,
    stallBars: CATS ? CATS.bars.records.byteLength / stallRecordBytes(CATS.bars.typeCount) : 0,
    envelopePushes: { n: catPush.n, synthMsAvg: catPush.n ? catPush.synthMs / catPush.n : 0, pushMsAvg: catPush.n ? catPush.pushMs / catPush.n : 0 },
    phases: results,
  };
  document.title = "BENCH_DONE";
}

const f2 = (v: number) => v.toFixed(2);
const fmtPhase = (p: BenchPhase) =>
  `${p.name}: cpu avg ${f2(p.cpuAvg)} p95 ${f2(p.cpuP95)} max ${f2(p.cpuMax)} ms` +
  (p.gpuAvg !== null ? ` · gpu ${f2(p.gpuAvg)} ms` : "") +
  ` · interval avg ${f2(p.intervalAvg)} p95 ${f2(p.intervalP95)} ms`;

function Harness() {
  const trace = TRACE;
  const [lanes, setLanes] = useState<MetricLane[]>(() => synthLanes(trace, null));
  const [selection, setSelection] = useState<TimelineSelection>({ actionId: null, passKey: null });
  const [timeRange, setTimeRange] = useState<ViewRange | null>(null);
  // a frame click selects that frame's span
  const setFrameRange = (fr: [number, number] | null) => {
    const f = fr ? trace.data.frames.filter((x) => x.index >= fr[0] && x.index <= fr[1]) : [];
    setTimeRange(f.length ? { startNs: f[0].startNs, endNs: f[f.length - 1].endNs } : null);
  };
  const [rows, setRows] = useState<RowVisibility>(INITIAL_ROWS);
  const [highlightRangeId, setHighlightRangeId] = useState<number | null>(null);
  const [catModes, setCatModes] = useState<Record<string, CategoryMode>>(INITIAL_MODES);
  window.__setCatModes = setCatModes;
  const rendererRef = useRef<TimelineRenderer | null>(null);
  const catTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  window.__setRows = setRows;
  window.__setHighlightRange = setHighlightRangeId;
  const hudRef = useRef<HTMLPreElement>(null);
  const benchRef = useRef<HTMLPreElement>(null);
  const hoverRef = useRef<number | null>(null);
  const lanesTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const dv = useMemo(() => new DataView(trace.data.actions), [trace]);

  const onSelectAction = useCallback(
    (id: number | null) => setSelection({ actionId: id, passKey: id === null ? null : dv.getUint32(id * 32 + 20, true) }),
    [dv],
  );
  // like the shell: refetch lane envelopes for the visible range (async, off the render path)
  const onViewChange = useCallback(
    (v: ViewRange) => {
      const w = window as unknown as { __viewChanges?: number[] };
      (w.__viewChanges ??= []).push(performance.now());
      if (lanesTimer.current) clearTimeout(lanesTimer.current);
      lanesTimer.current = setTimeout(() => setLanes(synthLanes(trace, v)), 0);
      // categories: ~2 buckets per device px of the plot, pushed straight into the renderer (no React render)
      if (CATS) {
        if (catTimer.current) clearTimeout(catTimer.current);
        catTimer.current = setTimeout(() => {
          const r = rendererRef.current;
          if (!r) return;
          const buckets = Math.max(16, Math.round(2 * (window.innerWidth - HEADER_W) * window.devicePixelRatio));
          const t0 = performance.now();
          const envs = synthCategoryEnvelopes(CATS, v.startNs, v.endNs, buckets);
          const t1 = performance.now();
          for (const [id, env] of Object.entries(envs)) r.setCategoryData(id, env);
          const t2 = performance.now();
          catPush.n++;
          catPush.synthMs += t1 - t0;
          catPush.pushMs += t2 - t1;
          catPush.buckets = buckets;
        }, 0);
      }
    },
    [trace],
  );
  const onHoverAction = useCallback((id: number | null) => {
    hoverRef.current = id;
  }, []);

  const onRenderer = useCallback(
    (r: TimelineRenderer | null) => {
      rendererRef.current = r;
      if (!r) return;
      (window as unknown as { __timeline: TimelineRenderer }).__timeline = r;
      let frames = 0;
      let cpuSum = 0;
      let cpuMax = 0;
      let lastStats: FrameStats | null = null;
      let t0 = performance.now();
      r.onFrame = (s) => {
        frames++;
        cpuSum += s.cpuMs;
        cpuMax = Math.max(cpuMax, s.cpuMs);
        lastStats = s;
      };
      const tick = () => {
        const now = performance.now();
        if (now - t0 >= 500 && hudRef.current) {
          const dt = (now - t0) / 1000;
          const s = lastStats;
          const c = document.querySelector("canvas");
          hudRef.current.textContent =
            `${s?.backend ?? r.backendKind} · ${ACTION_COUNT.toLocaleString()} actions · ${RANGE_COUNT.toLocaleString()} ranges · ${c?.width}×${c?.height}px\n` +
            `renders/s ${(frames / dt).toFixed(0)} · cpu/frame avg ${frames ? f2(cpuSum / frames) : "–"} max ${f2(cpuMax)} ms` +
            (s?.gpuMs != null ? ` · gpu ${f2(s.gpuMs)} ms` : "") +
            `\nsynth ${GEN_MS.toFixed(0)} ms + categories ${CAT_GEN_MS.toFixed(0)} ms · hover ${hoverRef.current ?? "–"}` +
            (catPush.n ? `\nenvelopes ${CAT_SERIES} series × ${catPush.buckets} buckets · push avg ${f2(catPush.pushMs / catPush.n)} ms (synth ${f2(catPush.synthMs / catPush.n)} ms)` : "");
          frames = 0;
          cpuSum = 0;
          cpuMax = 0;
          t0 = now;
        }
        requestAnimationFrame(tick);
      };
      requestAnimationFrame(tick);
      if (BENCH) {
        // exercise the highlight paths during the benchmark (pass highlight + a highlighted pipeline range)
        setSelection({ actionId: 5000, passKey: dv.getUint32(5000 * 32 + 20, true) });
        const rdv = new DataView(trace.data.ranges);
        for (let i = 0; i < RANGE_COUNT; i++)
          if (rdv.getUint8(i * 32 + 26) === 2) {
            setHighlightRangeId(i + 1000);
            break;
          }
        void runBench(r, trace, (t) => {
          if (benchRef.current) benchRef.current.textContent = t;
        });
      }
    },
    [trace, dv],
  );

  return (
    <div style={{ position: "fixed", inset: 0, display: "flex", flexDirection: "column", background: "#13151a" }}>
      <div style={{ flex: 1, minHeight: 0 }}>
        <TimelineView
          data={trace.data}
          lanes={lanes}
          selection={selection}
          timeRange={timeRange}
          onSelectAction={onSelectAction}
          onSelectFrameRange={setFrameRange}
          onSelectTimeRange={setTimeRange}
          onViewChange={onViewChange}
          onHoverAction={onHoverAction}
          rows={rows}
          highlightRangeId={highlightRangeId}
          onSelectRange={setHighlightRangeId}
          categories={CATS?.defs}
          categoryModes={catModes}
          onCategoryModeChange={(id, mode) => setCatModes((m) => ({ ...m, [id]: mode }))}
          actionStallBars={CATS?.bars}
          analysedWindows={CATS?.windows}
          forceCanvas2D={FORCE_CANVAS}
          onRenderer={onRenderer}
        />
      </div>
      <pre ref={hudRef} style={hud} />
      <div style={{ ...hud, top: "auto", bottom: 36, right: "auto", left: 8, pointerEvents: "auto", display: "flex", gap: 10, alignItems: "center" }}>
        <span style={{ opacity: 0.7 }}>rows</span>
        {ROW_TOGGLES.map(([k, label]) => (
          <label key={k} style={{ display: "flex", gap: 3, alignItems: "center", cursor: "pointer" }}>
            <input type="checkbox" checked={rows[k]} onChange={(e) => setRows((r) => ({ ...r, [k]: e.target.checked }))} />
            {label}
          </label>
        ))}
        {CATS && <span style={{ opacity: 0.7, marginLeft: 8 }}>categories</span>}
        {CATS?.defs.map((d) => (
          <label key={d.id} style={{ display: "flex", gap: 3, alignItems: "center" }}>
            {d.name}
            <select
              value={catModes[d.id] ?? "collapsed"}
              onChange={(e) => setCatModes((m) => ({ ...m, [d.id]: e.target.value as CategoryMode }))}
              style={{ background: "#1a1d23", color: "#d6dbe4", border: "1px solid rgba(255,255,255,0.15)", font: "inherit" }}
            >
              <option value="hidden">hidden</option>
              <option value="collapsed">collapsed</option>
              <option value="expanded">expanded</option>
            </select>
          </label>
        ))}
        {CATS && (
          <>
            <button style={btn} onClick={() => setCatModes(Object.fromEntries(CATS.defs.map((d) => [d.id, "expanded" as CategoryMode])))}>
              expand all
            </button>
            <button style={btn} onClick={() => setCatModes(Object.fromEntries(CATS.defs.map((d) => [d.id, "collapsed" as CategoryMode])))}>
              collapse all
            </button>
          </>
        )}
      </div>
      <pre ref={benchRef} style={{ ...hud, top: "auto", bottom: 8, right: 8, maxWidth: "70vw", whiteSpace: "pre-wrap" }} />
      <div style={{ ...hud, top: "auto", bottom: 8, left: 8, right: "auto", opacity: 0.7 }}>
        wheel zoom · drag select range (drag its edges to resize) · shift/alt-drag pan · ctrl+wheel scroll · WASD/arrows · dblclick item: its range, empty: fit · F fit selection · Esc
        {timeRange ? ` · ${(timeRange.startNs / 1e6).toFixed(4)}–${(timeRange.endNs / 1e6).toFixed(4)} ms` : ""}
        {selection.actionId !== null ? ` · action ${selection.actionId}` : ""}
        {highlightRangeId !== null ? ` · range ${highlightRangeId}` : ""}
      </div>
    </div>
  );
}

const btn: CSSProperties = { background: "#232731", color: "#d6dbe4", border: "1px solid rgba(255,255,255,0.15)", font: "inherit", padding: "1px 6px", cursor: "pointer" };

const hud: CSSProperties = {
  position: "fixed",
  top: 30,
  right: 8,
  margin: 0,
  padding: "6px 8px",
  font: "11px ui-monospace, Consolas, monospace",
  color: "#d6dbe4",
  background: "rgba(16,18,22,0.85)",
  border: "1px solid rgba(255,255,255,0.12)",
  pointerEvents: "none",
  zIndex: 10,
};

const root = document.getElementById("root");
// no StrictMode: its double mount would run two HUD loops / benchmarks (TimelineView itself is StrictMode-safe)
if (root) createRoot(root).render(<Harness />);
