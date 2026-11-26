// Thin React wrapper around the imperative TimelineRenderer. The renderer is created once per mount; prop
// changes are forwarded to it. Nothing here re-renders on pan/zoom/hover.

import { useEffect, useLayoutEffect, useRef, type CSSProperties } from "react";
import type { TimelineProps } from "./types";
import { TimelineRenderer } from "./TimelineRenderer";

export interface TimelineViewProps extends TimelineProps {
  className?: string;
  style?: CSSProperties;
  /** Force the Canvas2D fallback (testing). Read once at mount. */
  forceCanvas2D?: boolean;
  /** Access to the imperative renderer (dev harness, programmatic view control). */
  onRenderer?: (r: TimelineRenderer | null) => void;
}

const fill: CSSProperties = { position: "absolute", left: 0, top: 0, width: "100%", height: "100%", display: "block" };

export function TimelineView(props: TimelineViewProps) {
  const containerRef = useRef<HTMLDivElement>(null);
  const baseRef = useRef<HTMLCanvasElement>(null);
  const inputRef = useRef<HTMLCanvasElement>(null);
  const rendererRef = useRef<TimelineRenderer | null>(null);
  const propsRef = useRef(props);
  propsRef.current = props;

  // create once
  useLayoutEffect(() => {
    const container = containerRef.current;
    const base = baseRef.current;
    const input = inputRef.current;
    if (!container || !base || !input) return;
    // callbacks always read the latest props, so parents may pass fresh closures every render
    const r = new TimelineRenderer(
      base,
      input,
      {
        onSelectAction: (id) => propsRef.current.onSelectAction(id),
        onSelectFrameRange: (fr) => propsRef.current.onSelectFrameRange(fr),
        onSelectTimeRange: (tr) => propsRef.current.onSelectTimeRange(tr),
        onAnalyseGap: propsRef.current.onAnalyseGap ? (g) => propsRef.current.onAnalyseGap?.(g) : undefined,
        onHoverAnalyseGap: (g) => propsRef.current.onHoverAnalyseGap?.(g),
        onViewChange: (v) => propsRef.current.onViewChange(v),
        onHoverAction: (id) => propsRef.current.onHoverAction?.(id),
        onSelectRange: (id) => propsRef.current.onSelectRange?.(id),
        onCategoryModeChange: (id, mode) => propsRef.current.onCategoryModeChange?.(id, mode),
        onSelectAnnotation: (id) => propsRef.current.onSelectAnnotation?.(id),
        onSelectCategorySeries: (cat, key) => propsRef.current.onSelectCategorySeries?.(cat, key),
        // only metric rows of a timeline that handles them are clickable
        onSelectMetric: propsRef.current.onSelectMetric ? (t) => propsRef.current.onSelectMetric?.(t) : undefined,
      },
      { forceCanvas2D: propsRef.current.forceCanvas2D },
    );
    rendererRef.current = r;
    const p = propsRef.current;
    r.setLanes(p.lanes);
    r.setSelection(p.selection);
    r.setTimeRange(p.timeRange);
    r.setRows(p.rows);
    r.setHighlightRange(p.highlightRangeId);
    r.setCategoryModes(p.categoryModes);
    r.setCategories(p.categories);
    r.setCategoryDataMap(p.categoryData);
    r.setActionStallBars(p.actionStallBars);
    r.setAnalysedWindows(p.analysedWindows);
    r.setCategoryWindows(p.categoryWindows);
    r.setAnnotations(p.annotations);
    r.setSelectedAnnotation(p.selectedAnnotation);
    r.setHighlightMetric(p.highlightMetric);
    r.setSelectedSeries(p.selectedSeries);
    r.setActiveMetric(p.activeMetric);
    r.setActivity(p.activity);
    r.setData(p.data);

    const measure = (entry?: ResizeObserverEntry) => {
      const dpr = window.devicePixelRatio || 1;
      const rect = container.getBoundingClientRect();
      const dev = entry?.devicePixelContentBoxSize?.[0];
      const cssW = entry ? entry.contentRect.width : rect.width;
      const cssH = entry ? entry.contentRect.height : rect.height;
      r.setSize(cssW, cssH, dpr, dev ? dev.inlineSize : undefined, dev ? dev.blockSize : undefined);
    };
    measure();
    const ro = new ResizeObserver((entries) => measure(entries[entries.length - 1]));
    try {
      ro.observe(container, { box: "device-pixel-content-box" });
    } catch {
      ro.observe(container);
    }
    // devicePixelRatio changes without a size change (moving between monitors, browser zoom)
    let mq: MediaQueryList | null = null;
    const onDpr = () => {
      measure();
      watchDpr();
    };
    const watchDpr = () => {
      mq?.removeEventListener("change", onDpr);
      mq = window.matchMedia(`(resolution: ${window.devicePixelRatio || 1}dppx)`);
      mq.addEventListener("change", onDpr);
    };
    watchDpr();
    p.onRenderer?.(r);
    return () => {
      ro.disconnect();
      mq?.removeEventListener("change", onDpr);
      propsRef.current.onRenderer?.(null);
      r.destroy();
      rendererRef.current = null;
    };
  }, []);

  const { data, lanes, selection, timeRange, rows, highlightRangeId } = props;
  useEffect(() => rendererRef.current?.setData(data), [data]);
  useEffect(() => rendererRef.current?.setLanes(lanes), [lanes]);
  useEffect(() => rendererRef.current?.setSelection(selection), [selection.actionId, selection.passKey]);
  useEffect(() => rendererRef.current?.setTimeRange(timeRange), [timeRange?.startNs, timeRange?.endNs]);
  // row toggles re-layout only (no instance rebuild / upload); compared by value, so fresh objects are free
  useEffect(() => rendererRef.current?.setRows(rows), [rows?.submits, rows?.commandBuffers, rows?.pipelines, rows?.barriers]);
  useEffect(() => rendererRef.current?.setHighlightRange(highlightRangeId), [highlightRangeId]);
  // categories: definitions by identity, modes by value, envelopes per entry identity, bars by identity
  const { categories, categoryModes, categoryData, actionStallBars, analysedWindows } = props;
  const modesKey = categoryModes ? Object.keys(categoryModes).sort().map((k) => `${k}=${categoryModes[k]}`).join("|") : "";
  useEffect(() => rendererRef.current?.setCategories(categories), [categories]);
  useEffect(() => rendererRef.current?.setCategoryModes(categoryModes), [modesKey, categories]);
  useEffect(() => rendererRef.current?.setCategoryDataMap(categoryData), [categoryData, categories]);
  useEffect(() => rendererRef.current?.setActionStallBars(actionStallBars), [actionStallBars]);
  const windowsKey = analysedWindows ? analysedWindows.map((w) => `${w.startNs}:${w.endNs}`).join(",") : "null";
  useEffect(() => rendererRef.current?.setAnalysedWindows(analysedWindows), [windowsKey]);
  const catWindows = props.categoryWindows;
  const catWindowsKey = catWindows ? JSON.stringify(catWindows) : "null";
  useEffect(() => rendererRef.current?.setCategoryWindows(catWindows), [catWindowsKey]);
  // annotations by identity; selection and metric highlight by value (overlay redraw only)
  const { annotations, selectedAnnotation, highlightMetric } = props;
  useEffect(() => rendererRef.current?.setAnnotations(annotations), [annotations]);
  useEffect(() => rendererRef.current?.setSelectedAnnotation(selectedAnnotation), [selectedAnnotation]);
  useEffect(() => rendererRef.current?.setHighlightMetric(highlightMetric), [highlightMetric]);
  const { selectedSeries } = props;
  useEffect(() => rendererRef.current?.setSelectedSeries(selectedSeries), [selectedSeries?.category, selectedSeries?.key]);
  const { activeMetric } = props;
  useEffect(() => rendererRef.current?.setActiveMetric(activeMetric), [activeMetric]);
  const { activity } = props;
  useEffect(() => rendererRef.current?.setActivity(activity), [activity]);

  return (
    <div
      ref={containerRef}
      className={props.className}
      style={{ position: "relative", overflow: "hidden", width: "100%", height: "100%", background: "#13151a", ...props.style }}
    >
      <canvas ref={baseRef} style={fill} />
      <canvas ref={inputRef} style={{ ...fill, outline: "none", touchAction: "none" }} tabIndex={0} aria-label="GPU timeline" />
    </div>
  );
}

export default TimelineView;
