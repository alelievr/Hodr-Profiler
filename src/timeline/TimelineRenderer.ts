// Imperative timeline controller: owns the view state, input handling, the scene backend (WebGPU, or Canvas2D
// fallback) and the text overlay. Renders on demand (requestAnimationFrame only while dirty or animating).
// View changes never go through React: they only touch a uniform and redraw the overlay. The shell hears
// about them through onViewChange, throttled to ≤ 10 Hz.

import type {
  ActionStallBars,
  CategoryDef,
  CategoryEnvelope,
  CategoryId,
  CategoryMode,
  MetricLane,
  RowVisibility,
  TimelineProps,
  TimelineSelection,
  TimelineAnnotations,
  TimelineData,
  ViewRange,
  ActiveMetric,
  MetricRowTarget,
} from "./types.ts";
import type { CategoryChange, FrameParams, PlotRect, SceneBackend } from "./backend.ts";
import {
  analysedGaps,
  buildCategorySlots,
  emptyCategoryScene,
  indexStallBars,
  layoutCategoryRows,
  resolveCategories,
  resolveModes,
  toggledMode,
  type CategoryScene,
} from "./categories.ts";
import { CanvasBackend } from "./canvasBackend.ts";
import { GpuBackend } from "./gpuBackend.ts";
import type { LaneInput } from "./instances.ts";
import {
  AXIS_H,
  DEFAULT_ROWS,
  HEADER_W,
  buildModel,
  contentHeight,
  layoutRows,
  rangeRow,
  rowAt,
  withLaneRows,
  type Row,
  type TimelineModel,
} from "./model.ts";
import { Overlay } from "./overlay.ts";
import { activeMetricRows, annotationRow, buildAnnotationScene, metricTargetOf, rowsShowingMetric, type AnnotationScene } from "./annotations.ts";
import { activityRow, type ActivityScene } from "./activity.ts";
import { actionAt, categorySeriesAt, dragModeOf, hitAt, selectionEdgeAt, targetSpan, type HoverTarget } from "./hit.ts";
import { approach, clampView, fitAll, fitRange, panBy, sameView, zoomAround, type View } from "./view.ts";

export type TimelineCallbacks = Pick<
  TimelineProps,
  | "onSelectAction"
  | "onSelectFrameRange"
  | "onSelectTimeRange"
  | "onViewChange"
  | "onHoverAction"
  | "onSelectRange"
  | "onCategoryModeChange"
  | "onSelectAnnotation"
  | "onSelectCategorySeries"
  | "onSelectMetric"
  | "onAnalyseGap"
  | "onHoverAnalyseGap"
>;

/** A running analysis shown over the category rows ("analysing… 42%"). */
export interface AnalysingMark {
  startNs: number;
  endNs: number;
  label: string;
}

export interface FrameStats {
  /** CPU time of the last render (scene encode + overlay), ms. */
  cpuMs: number;
  /** GPU time of the last measured scene pass, ms (WebGPU + timestamp-query only). */
  gpuMs: number | null;
  backend: "webgpu" | "canvas2d" | "pending";
}

export interface RendererOptions {
  /** Skip WebGPU even when available (testing the fallback). */
  forceCanvas2D?: boolean;
}

const VIEW_EMIT_MS = 100;
const DRAG_THRESHOLD_PX = 3;
const HIT_TOLERANCE_PX = 3;
/** A plain drag starting this close (CSS px) to an edge of the selected time range resizes it from that edge. */
const SEL_EDGE_PX = 4;
/** A double-click this soon after a drag ended is ignored (two quick drags must not fit-all / select an item). */
const DBLCLICK_AFTER_DRAG_MS = 500;

interface DragState {
  mode: "pan" | "select";
  x0: number;
  y0: number;
  view0: View;
  scroll0: number;
  moved: boolean;
  t0: number;
  pointerId: number;
}

export class TimelineRenderer {
  /** Called after every render; for FPS / frame-time readouts. */
  onFrame: ((s: FrameStats) => void) | null = null;

  private backend: SceneBackend | null = null;
  private overlay: Overlay;
  private model: TimelineModel | null = null;
  private data: TimelineData | null = null;
  private lanes: MetricLane[] = [];
  private rows: Row[] = [];
  private view: View = { start: 0, end: 1 };
  private target: View | null = null;
  private scrollY = 0;
  private cssW = 1;
  private cssH = 1;
  private dpr = 1;
  private devW = 1;
  private devH = 1;
  private selection: TimelineSelection = { actionId: null, passKey: null };
  /** The selected time range (ns), drawn as the selection band. */
  private timeRange: [number, number] | null = null;
  /** performance.now() when the last drag (pan or select) ended. */
  private lastDragEnd = -Infinity;
  private rowVis: RowVisibility = { ...DEFAULT_ROWS };
  private highlightRange: number | null = null;
  /** Row slot of highlightRange, -1 when none / not drawn. */
  private highlightRangeRow = -1;
  private cb: TimelineCallbacks;
  private sceneDirty = true;
  private overlayDirty = true;
  private raf = 0;
  private lastTick = 0;
  private held = new Set<string>();
  private mouse: { x: number; y: number } | null = null;
  private hover: HoverTarget | null = null;
  private hoverAction: number | null = null;
  private drag: DragState | null = null;
  private dragRange: [number, number] | null = null;
  private lastEmitted: View | null = null;
  private lastEmitAt = 0;
  private emitTimer: ReturnType<typeof setTimeout> | null = null;
  private destroyed = false;
  private lastStats: FrameStats = { cpuMs: 0, gpuMs: null, backend: "pending" };
  private listeners: [EventTarget, string, EventListener, AddEventListenerOptions | undefined][] = [];
  // categories
  private catDefs: readonly CategoryDef[] | null = null;
  private cats: CategoryScene = emptyCategoryScene();
  private catSlots: Row[] = [];
  private catModes: CategoryMode[] = [];
  /** Last `categoryModes` prop, resolved: a prop equal to it is ignored, so optimistic header toggles persist. */
  private catModesProp: CategoryMode[] = [];
  private catModesInput: Record<CategoryId, CategoryMode> | undefined;
  private catData = new Map<CategoryId, CategoryEnvelope | null>();
  private barsInput: ActionStallBars | null = null;
  private windows: ViewRange[] | null = null;
  /** Per category id: own analysed windows (categoryWindows prop). */
  private catWindows: Record<string, ViewRange[]> | null = null;
  /** Running analysis drawn over the category rows, the tooltip of the hovered "not analysed" label and that gap. */
  private analysing: AnalysingMark | null = null;
  private analyseTip: string[] | null = null;
  private hoverGap: [number, number] | null = null;
  // annotations
  private annInput: TimelineAnnotations | null = null;
  private ann: AnnotationScene | null = null;
  /** Row index of the annotation row, -1 when there is none. */
  private annRow = -1;
  private selectedAnn: number | null = null;
  private highlightMetric: string | null = null;
  /** Rows showing highlightMetric (recomputed on relayout). */
  private highlightRows: number[] = [];
  /** Metric charted by the stats panel, and the rows showing it (recomputed on relayout). */
  private activeMetric: ActiveMetric | null = null;
  private activeRows: number[] = [];
  /** Selected series of a selectable category (by key). */
  private selSeries: { category: CategoryId; key: string } | null = null;
  /** GPU idle gaps + "GPU outside app" row, and that row's index (-1 = none). */
  private activity: ActivityScene | null = null;
  private actRow = -1;

  constructor(
    private base: HTMLCanvasElement,
    private input: HTMLCanvasElement,
    callbacks: TimelineCallbacks,
    opts: RendererOptions = {},
  ) {
    this.cb = callbacks;
    this.overlay = new Overlay(input);
    this.attachInput();
    const hasGpu = typeof navigator !== "undefined" && "gpu" in navigator && !!(navigator as Navigator & { gpu?: GPU }).gpu;
    if (opts.forceCanvas2D || !hasGpu) this.useBackend(new CanvasBackend(base));
    else this.initGpu();
  }

  // ------------------------------------------------------------------------------------------ public API

  get stats(): FrameStats {
    return this.lastStats;
  }

  get backendKind(): FrameStats["backend"] {
    return this.backend ? this.backend.kind : "pending";
  }

  setCallbacks(cb: TimelineCallbacks): void {
    this.cb = cb;
  }

  /** CSS size and devicePixelRatio; device size defaults to round(css · dpr). */
  setSize(cssW: number, cssH: number, dpr: number, devW?: number, devH?: number): void {
    this.cssW = Math.max(1, cssW);
    this.cssH = Math.max(1, cssH);
    this.dpr = dpr > 0 ? dpr : 1;
    this.devW = devW ?? Math.round(this.cssW * this.dpr);
    this.devH = devH ?? Math.round(this.cssH * this.dpr);
    this.backend?.resize(this.devW, this.devH);
    this.overlay.resize(this.devW, this.devH);
    this.scrollY = this.clampScroll(this.scrollY);
    this.invalidate();
  }

  setData(data: TimelineData | null): void {
    if (data === this.data) return;
    this.data = data;
    this.model = data ? buildModel(data) : null;
    this.highlightRangeRow = this.model && this.highlightRange !== null ? rangeRow(this.model, this.highlightRange) : -1;
    this.rebuildBars();
    this.cats.gaps = this.model ? analysedGaps(this.windows, this.model.extentNs) : [];
    this.rebuildCatGaps();
    this.relayout();
    this.backend?.setModel(this.model);
    this.backend?.setLanes(this.laneInputs());
    this.pushCategories({ layout: true, bars: true, gaps: true, data: this.cats.cats.map((_, i) => i) });
    this.hover = null;
    this.setHoverAction(null);
    this.scrollY = 0;
    this.target = null;
    this.view = this.model ? fitAll(this.model.extentNs) : { start: 0, end: 1 };
    this.invalidate();
    this.emitView(true);
  }

  setLanes(lanes: MetricLane[]): void {
    const relayout = lanes.length !== this.lanes.length || lanes.some((l, i) => l.name !== this.lanes[i].name);
    this.lanes = lanes;
    if (relayout) this.relayout();
    else this.updateHighlightRows();
    this.backend?.setLanes(this.laneInputs());
    this.invalidate();
  }

  // ---------------------------------------------------------------------------------------- categories

  /** Category definitions (identity-compared). Re-lays out rows and re-plans category draws; actions untouched. */
  setCategories(defs: readonly CategoryDef[] | null | undefined): void {
    const d = defs ?? null;
    if (d === this.catDefs) return;
    this.catDefs = d;
    const cats = resolveCategories(d);
    this.cats.cats = cats;
    this.cats.data = cats.map((c) => this.catData.get(c.id) ?? null);
    const slotsBefore = this.catSlots.length;
    this.catSlots = buildCategorySlots(cats);
    this.catModesProp = resolveModes(cats, this.catModesInput);
    this.catModes = this.catModesProp.slice();
    this.rebuildCatGaps();
    this.relayout();
    // metric lanes sit after the category slots: their row indices move with the slot count
    if (this.catSlots.length !== slotsBefore) this.backend?.setLanes(this.laneInputs());
    this.pushCategories({ layout: true, data: cats.map((_, i) => i) });
    this.hover = null;
    this.invalidate();
  }

  /** Modes by category id. Only the row layout changes (no upload). */
  setCategoryModes(modes: Record<CategoryId, CategoryMode> | null | undefined): void {
    this.catModesInput = modes ?? undefined;
    const next = resolveModes(this.cats.cats, modes);
    if (next.length === this.catModesProp.length && next.every((m, i) => m === this.catModesProp[i])) return;
    this.catModesProp = next;
    this.applyModes(next.slice());
  }

  /** Current mode per category id. */
  get categoryModes(): Record<CategoryId, CategoryMode> {
    const out: Record<CategoryId, CategoryMode> = {};
    this.cats.cats.forEach((c, i) => (out[c.id] = this.catModes[i]));
    return out;
  }

  private applyModes(modes: CategoryMode[]): void {
    this.catModes = modes;
    this.relayout();
    this.hover = null;
    this.invalidate();
  }

  /** Push one category envelope (no React needed). Re-uploads that envelope only. */
  setCategoryData(id: CategoryId, env: CategoryEnvelope | null | undefined): void {
    const e = env ?? null;
    if (this.catData.get(id) === e) return;
    this.catData.set(id, e);
    const i = this.cats.cats.findIndex((c) => c.id === id);
    if (i < 0) return;
    this.cats.data[i] = e;
    this.pushCategories({ data: [i] });
    this.invalidate();
  }

  /** Envelopes by id; entries are compared by identity (unchanged ones cost nothing). */
  setCategoryDataMap(map: Record<CategoryId, CategoryEnvelope | null> | null | undefined): void {
    const changed: number[] = [];
    for (const [id, env] of Object.entries(map ?? {})) {
      const e = env ?? null;
      if (this.catData.get(id) === e) continue;
      this.catData.set(id, e);
      const i = this.cats.cats.findIndex((c) => c.id === id);
      if (i >= 0) {
        this.cats.data[i] = e;
        changed.push(i);
      }
    }
    if (!changed.length) return;
    this.pushCategories({ data: changed });
    this.invalidate();
  }

  /** Per-action stall bars (identity-compared; unpacked, indexed and uploaded once). */
  setActionStallBars(bars: ActionStallBars | null | undefined): void {
    const b = bars ?? null;
    if (b === this.barsInput) return;
    this.barsInput = b;
    this.rebuildBars();
    this.pushCategories({ bars: true });
    this.updateHighlightRows();
    this.invalidate();
  }

  /** Analysed windows (compared by value). */
  setAnalysedWindows(w: readonly ViewRange[] | null | undefined): void {
    const next = w ? w.map((x) => ({ startNs: x.startNs, endNs: x.endNs })) : null;
    const cur = this.windows;
    if (next === cur || (next && cur && next.length === cur.length && next.every((x, i) => x.startNs === cur[i].startNs && x.endNs === cur[i].endNs))) return;
    this.windows = next;
    this.cats.gaps = this.model ? analysedGaps(next, this.model.extentNs) : [];
    this.pushCategories({ gaps: true });
    this.invalidate();
  }

  /** Per-category analysed windows (compared by value): those categories are greyed outside their own windows. */
  setCategoryWindows(w: Record<string, readonly ViewRange[]> | null | undefined): void {
    const next = w && Object.keys(w).length ? Object.fromEntries(Object.entries(w).map(([k, v]) => [k, v.map((x) => ({ startNs: x.startNs, endNs: x.endNs }))])) : null;
    if (JSON.stringify(next) === JSON.stringify(this.catWindows)) return;
    this.catWindows = next;
    this.rebuildCatGaps();
    this.pushCategories({ gaps: true });
    this.invalidate();
  }

  private rebuildCatGaps(): void {
    const w = this.catWindows;
    const m = this.model;
    this.cats.catGaps = w && m ? this.cats.cats.map((c) => (w[c.id] ? analysedGaps(w[c.id], m.extentNs) : null)) : undefined;
  }

  /** The running analysis over the category rows (overlay only), or null. */
  setAnalysing(a: AnalysingMark | null | undefined): void {
    const v = a ?? null;
    const c = this.analysing;
    if (v === c || (v && c && v.startNs === c.startNs && v.endNs === c.endNs && v.label === c.label)) return;
    this.analysing = v ? { ...v } : null;
    this.invalidate(false);
  }

  /** Tooltip lines of the hovered "not analysed" label (the shell's cost estimate), or null. */
  setAnalyseTip(lines: string[] | null | undefined): void {
    const v = lines ?? null;
    if (JSON.stringify(v) === JSON.stringify(this.analyseTip)) return;
    this.analyseTip = v;
    if (this.hoverGap) this.invalidate(false);
  }

  /** The "not analysed" gap under the label at (x, y), CSS px, when those labels are links. */
  private gapLabelAt(x: number, y: number): [number, number] | null {
    return this.cb.onAnalyseGap ? this.overlay.gapLabelAt(x, y) : null;
  }

  // --------------------------------------------------------------------------------------- annotations

  /** Annotation row (identity-compared). Adding / removing the row shifts the category and lane slots. */
  setAnnotations(a: TimelineAnnotations | null | undefined): void {
    const next = a ?? null;
    if (next === this.annInput) return;
    const slotChange = (next === null) !== (this.annInput === null);
    this.annInput = next;
    this.ann = buildAnnotationScene(next);
    this.relayout();
    if (slotChange) {
      this.pushCategories({ layout: true });
      this.backend?.setLanes(this.laneInputs());
    }
    if (this.hover?.kind === "annotation") this.hover = null;
    this.invalidate();
  }

  /** GPU idle gaps and the "GPU outside app" row (identity-compared). Adding / removing the row shifts the
   *  category and lane slots like the annotation row. */
  setActivity(a: ActivityScene | null | undefined): void {
    const next = a ?? null;
    if (next === this.activity) return;
    const slotChange = (next === null) !== (this.activity === null);
    this.activity = next;
    this.relayout();
    if (slotChange) {
      this.pushCategories({ layout: true });
      this.backend?.setLanes(this.laneInputs());
    }
    if (this.hover && (this.hover.kind === "burst" || this.hover.kind === "preempt" || this.hover.kind === "gap")) this.hover = null;
    this.invalidate();
  }

  /** The activity scene shown (UI automation). */
  get activityScene(): ActivityScene | null {
    return this.activity;
  }

  setSelectedAnnotation(id: number | null | undefined): void {
    const v = id ?? null;
    if (v === this.selectedAnn) return;
    this.selectedAnn = v;
    this.invalidate(false);
  }

  setHighlightMetric(metric: string | null | undefined): void {
    const v = metric ?? null;
    if (v === this.highlightMetric) return;
    this.highlightMetric = v;
    this.updateHighlightRows();
    this.invalidate(false);
  }

  /** Selected series of a selectable category (compared by value; overlay redraw only). */
  setSelectedSeries(sel: { category: CategoryId; key: string } | null | undefined): void {
    const v = sel ? { category: sel.category, key: sel.key } : null;
    const cur = this.selSeries;
    if (v === cur || (v && cur && v.category === cur.category && v.key === cur.key)) return;
    this.selSeries = v;
    this.invalidate(false);
  }

  /** selSeries resolved against the current categories: { category index, series index } or null. */
  private selectedSeriesIdx(): { cat: number; series: number } | null {
    const s = this.selSeries;
    if (!s) return null;
    const cat = this.cats.cats.findIndex((c) => c.id === s.category);
    const series = cat >= 0 ? this.cats.cats[cat].series.findIndex((x) => x.key === s.key) : -1;
    return series >= 0 ? { cat, series } : null;
  }

  private updateHighlightRows(): void {
    this.highlightRows = rowsShowingMetric(this.highlightMetric, this.rows, this.lanes.map((l) => l.name), this.cats);
    this.activeRows = activeMetricRows(this.activeMetric, this.rows, this.lanes.map((l) => l.key), this.cats);
  }

  /** Metric charted by the stats panel (compared by value; overlay redraw only). */
  setActiveMetric(m: ActiveMetric | null | undefined): void {
    const v = m && (m.laneKey || m.seriesKey) ? { laneKey: m.laneKey ? { ...m.laneKey } : null, seriesKey: m.seriesKey } : null;
    const c = this.activeMetric;
    const same =
      v === c ||
      (!!v &&
        !!c &&
        v.seriesKey === c.seriesKey &&
        (v.laneKey === c.laneKey || (!!v.laneKey && !!c.laneKey && v.laneKey.metricIndex === c.laneKey.metricIndex && v.laneKey.subIndex === c.laneKey.subIndex)));
    if (same) return;
    this.activeMetric = v;
    this.activeRows = activeMetricRows(v, this.rows, this.lanes.map((l) => l.key), this.cats);
    this.invalidate(false);
  }

  private rebuildBars(): void {
    this.cats.bars = this.barsInput && this.model ? indexStallBars(this.barsInput, this.model.actions) : null;
  }

  private pushCategories(change: CategoryChange): void {
    this.backend?.setCategories(this.cats, change);
  }

  setSelection(sel: TimelineSelection): void {
    if (sel.actionId === this.selection.actionId && sel.passKey === this.selection.passKey) return;
    this.selection = { actionId: sel.actionId, passKey: sel.passKey };
    this.invalidate();
  }

  /** Sub-row visibility. Only the row layout changes: per-trace instance data is not rebuilt or re-uploaded. */
  setRows(vis: RowVisibility | undefined): void {
    const v = vis ?? DEFAULT_ROWS;
    const c = this.rowVis;
    if (v.submits === c.submits && v.commandBuffers === c.commandBuffers && v.pipelines === c.pipelines && v.barriers === c.barriers) return;
    this.rowVis = { submits: v.submits, commandBuffers: v.commandBuffers, pipelines: v.pipelines, barriers: v.barriers };
    this.relayout();
    this.hover = null;
    this.invalidate();
  }

  get rowVisibility(): RowVisibility {
    return { ...this.rowVis };
  }

  /** Highlighted range (outlined; the rest of its row dimmed). */
  setHighlightRange(id: number | null | undefined): void {
    const v = id ?? null;
    if (v === this.highlightRange) return;
    this.highlightRange = v;
    this.highlightRangeRow = this.model && v !== null ? rangeRow(this.model, v) : -1;
    this.invalidate();
  }

  /** The selected time range (precise, or the selected frames' span); overlay redraw only. */
  setTimeRange(r: ViewRange | null | undefined): void {
    const cur = this.timeRange;
    const next: [number, number] | null = r && r.endNs >= r.startNs ? [r.startNs, r.endNs] : null;
    if (next === cur || (next && cur && next[0] === cur[0] && next[1] === cur[1])) return;
    this.timeRange = next;
    this.invalidate(false);
  }

  /** The selected time range drawn (UI automation). */
  get selectedTimeRange(): ViewRange | null {
    return this.timeRange ? { startNs: this.timeRange[0], endNs: this.timeRange[1] } : null;
  }

  getView(): ViewRange {
    return { startNs: this.view.start, endNs: this.view.end };
  }

  /** Programmatic view change (no animation). */
  setView(v: ViewRange): void {
    this.target = null;
    this.view = this.clamp({ start: v.startNs, end: v.endNs });
    this.invalidate();
  }

  fitAll(animate = true): void {
    if (!this.model) return;
    this.goTo(fitAll(this.model.extentNs), animate);
  }

  /** Fit the selected action, else the highlighted range, else the selected time range. */
  fitSelection(): void {
    const m = this.model;
    if (!m) return;
    const id = this.selection.actionId;
    if (id !== null && id >= 0 && id < m.actions.count) {
      this.goTo(fitRange(m.actions.start[id], m.actions.end[id], 0.3), true);
      return;
    }
    const rid = this.highlightRange;
    if (rid !== null && rid >= 0 && rid < m.ranges.count) {
      this.goTo(fitRange(m.ranges.start[rid], m.ranges.end[rid], 0.3), true);
      return;
    }
    if (this.timeRange) this.goTo(fitRange(this.timeRange[0], this.timeRange[1], 0.05), true);
  }

  /** Render synchronously now (benchmarks); normally rendering happens on the next animation frame. */
  renderNow(): void {
    this.sceneDirty = this.overlayDirty = true;
    this.render();
  }

  destroy(): void {
    if (this.destroyed) return;
    this.destroyed = true;
    if (this.raf) cancelAnimationFrame(this.raf);
    if (this.emitTimer) clearTimeout(this.emitTimer);
    for (const [t, type, fn, o] of this.listeners) t.removeEventListener(type, fn, o);
    this.listeners = [];
    this.backend?.destroy();
    this.backend = null;
  }

  // ---------------------------------------------------------------------------------------- backend

  private initGpu(): void {
    GpuBackend.create(this.base, () => {
      // device lost (driver reset, …): try a fresh device on the same canvas
      this.backend = null;
      this.lastStats = { ...this.lastStats, backend: "pending" };
      if (!this.destroyed) this.initGpu();
    }).then((b) => {
      if (this.destroyed) {
        b?.destroy();
        return;
      }
      if (b) this.useBackend(b);
      else {
        try {
          this.useBackend(new CanvasBackend(this.base));
        } catch (e) {
          console.error("timeline: no renderer available", e);
        }
      }
    });
  }

  private useBackend(b: SceneBackend): void {
    this.backend = b;
    b.resize(this.devW, this.devH);
    b.setModel(this.model);
    b.setLanes(this.laneInputs());
    b.setCategories(this.cats, { layout: true, bars: true, gaps: true, data: this.cats.cats.map((_, i) => i) });
    this.invalidate();
  }

  // ----------------------------------------------------------------------------------------- layout

  private relayout(): void {
    if (!this.model) {
      this.rows = [];
      this.cats.slot0 = [];
      this.annRow = -1;
      this.actRow = -1;
      this.highlightRows = [];
      this.activeRows = [];
      return;
    }
    let head = layoutRows(this.model.staticRows, this.rowVis);
    const last = head[head.length - 1];
    let bottom = last ? last.y + last.h : 0;
    this.actRow = -1;
    if (this.activity) {
      // "GPU outside app": right under the queues
      const r = activityRow(bottom);
      this.actRow = head.length;
      head = head.concat(r);
      bottom = r.y + r.h;
    }
    this.annRow = -1;
    if (this.annInput) {
      // one slot while annotations are set (height 0 without spans), between the queues and the categories
      const ar = annotationRow(bottom, this.ann, this.annInput.label);
      this.annRow = head.length;
      head = head.concat(ar);
      bottom = ar.y + ar.h;
    }
    const cr = layoutCategoryRows(this.catSlots, this.cats.cats, this.catModes, bottom);
    this.rows = withLaneRows(head.concat(cr), this.lanes.map((l) => l.name));
    const slot0: number[] = [];
    cr.forEach((r, i) => {
      if (r.kind === "catSummary") slot0[r.cat] = head.length + i;
    });
    this.cats.slot0 = slot0;
    this.scrollY = this.clampScroll(this.scrollY);
    this.updateHighlightRows();
  }

  private laneInputs(): LaneInput[] {
    const base = this.model ? this.model.staticRows.length + (this.activity ? 1 : 0) + (this.annInput ? 1 : 0) + this.catSlots.length : 0;
    return this.lanes.map((l, i) => ({ row: base + i, laneIndex: i, maxValue: l.maxValue, envelope: l.envelope }));
  }

  private plot(): PlotRect {
    return { x: HEADER_W, y: AXIS_H, w: Math.max(1, this.cssW - HEADER_W), h: Math.max(1, this.cssH - AXIS_H) };
  }

  private clampScroll(y: number): number {
    const max = Math.max(0, contentHeight(this.rows) + 8 - this.plot().h);
    return Math.max(0, Math.min(max, y));
  }

  private clamp(v: View): View {
    return this.model ? clampView(v, this.model.extentNs) : v;
  }

  private timeAt(x: number, v: View = this.view): number {
    const p = this.plot();
    return v.start + ((x - p.x) / p.w) * (v.end - v.start);
  }

  /** Edge of the selected time range under x (0 = start, 1 = end, -1 = none), grabbed to resize it. */
  private selectionEdge(x: number): 0 | 1 | -1 {
    const r = this.timeRange;
    if (!r || !this.model) return -1;
    const p = this.plot();
    const v = this.view;
    const k = p.w / Math.max(1e-9, v.end - v.start);
    return selectionEdgeAt(x, p.x + (r[0] - v.start) * k, p.x + (r[1] - v.start) * k, SEL_EDGE_PX);
  }

  private goTo(v: View, animate: boolean): void {
    const c = this.clamp(v);
    if (animate) this.target = c;
    else {
      this.target = null;
      this.view = c;
    }
    this.invalidate();
  }

  // ----------------------------------------------------------------------------------------- render loop

  /** Mark dirty and schedule a frame. scene=false redraws only the overlay. */
  private invalidate(scene = true): void {
    if (scene) this.sceneDirty = true;
    this.overlayDirty = true;
    this.request();
  }

  private request(): void {
    if (!this.raf && !this.destroyed) this.raf = requestAnimationFrame(this.onAnimationFrame);
  }

  private onAnimationFrame = (now: number): void => {
    this.raf = 0;
    if (this.destroyed) return;
    const animating = this.step(now);
    if (this.sceneDirty || this.overlayDirty) this.render();
    if (animating) this.request();
  };

  /** Advance key-driven motion and smooth zoom. Returns true while more frames are needed. */
  private step(now: number): boolean {
    const dt = this.lastTick ? Math.min(0.05, (now - this.lastTick) / 1000) : 1 / 60;
    this.lastTick = now;
    let active = false;
    if (this.held.size && this.model) {
      const h = this.held;
      let v = this.target ?? this.view;
      const span = v.end - v.start;
      const zoom = (h.has("s") ? 1 : 0) - (h.has("w") ? 1 : 0);
      if (zoom) {
        const p = this.plot();
        const anchor = this.mouse && this.mouse.x >= p.x ? this.timeAt(this.mouse.x, v) : (v.start + v.end) / 2;
        v = zoomAround(v, anchor, Math.exp(zoom * 3 * dt));
      }
      const pan = (h.has("d") || h.has("arrowright") ? 1 : 0) - (h.has("a") || h.has("arrowleft") ? 1 : 0);
      if (pan) v = panBy(v, pan * span * 0.9 * dt);
      const vert = (h.has("arrowdown") ? 1 : 0) - (h.has("arrowup") ? 1 : 0);
      if (vert) this.scrollY = this.clampScroll(this.scrollY + vert * 700 * dt);
      v = this.clamp(v);
      if (this.target) this.target = v;
      else this.view = v;
      this.sceneDirty = this.overlayDirty = true;
      active = true;
    }
    if (this.target) {
      const k = 1 - Math.exp(-dt / 0.055);
      const span = this.target.end - this.target.start;
      const next = approach(this.view, this.target, k, (span / this.plot().w) * 0.05);
      if (next) {
        this.view = next;
        active = true;
      } else {
        this.view = this.target;
        this.target = null;
      }
      this.sceneDirty = this.overlayDirty = true;
    }
    if (!active) this.lastTick = 0;
    return active;
  }

  private render(): void {
    const t0 = performance.now();
    const plot = this.plot();
    const highlight = this.selection.passKey;
    if (this.sceneDirty && this.backend) {
      const p: FrameParams = {
        view: this.view,
        plot,
        cssW: this.cssW,
        cssH: this.cssH,
        dpr: this.dpr,
        scrollY: this.scrollY,
        rows: this.rows,
        highlightPass: highlight,
        selectedAction: this.selection.actionId,
        highlightRange: this.highlightRange,
        highlightRangeRow: this.highlightRangeRow,
        rowVisibility: this.rowVis,
        catModes: this.catModes,
      };
      this.backend.render(p);
    }
    this.overlay.draw(this.model, {
      view: this.view,
      plot,
      cssW: this.cssW,
      cssH: this.cssH,
      dpr: this.dpr,
      scrollY: this.scrollY,
      rows: this.rows,
      lanes: this.lanes,
      selectedAction: this.selection.actionId,
      highlightPass: highlight,
      highlightRange: this.highlightRange,
      highlightRangeRow: this.highlightRangeRow,
      hover: this.drag ? null : this.hover,
      mouse: this.mouse,
      dragRange: this.dragRange,
      selRange: this.timeRange,
      cats: this.cats,
      catModes: this.catModes,
      mouseT: this.mouse && this.mouse.x >= plot.x ? this.timeAt(this.mouse.x) : null,
      ann: this.ann,
      annRow: this.annRow,
      selectedAnn: this.selectedAnn,
      highlightRows: this.highlightRows,
      activeRows: this.activeRows,
      selectedSeries: this.selectedSeriesIdx(),
      act: this.activity,
      actRow: this.actRow,
      analysing: this.analysing,
      gapLinks: !!this.cb.onAnalyseGap,
      hoverGap: this.drag ? null : this.hoverGap,
      gapTip: this.hoverGap && !this.drag ? (this.analyseTip ?? ["Click to analyse this span", "estimating the cost…"]) : null,
    });
    this.sceneDirty = this.overlayDirty = false;
    this.lastStats = { cpuMs: performance.now() - t0, gpuMs: this.backend?.gpuMs ?? null, backend: this.backendKind };
    this.onFrame?.(this.lastStats);
    this.emitView(false);
  }

  /** Throttled onViewChange (≤ 10 Hz, trailing call guaranteed). */
  private emitView(force: boolean): void {
    if (!this.model) return;
    if (this.lastEmitted && sameView(this.lastEmitted, this.view) && !force) return;
    const now = performance.now();
    const wait = VIEW_EMIT_MS - (now - this.lastEmitAt);
    if (force || wait <= 0) {
      if (this.emitTimer) {
        clearTimeout(this.emitTimer);
        this.emitTimer = null;
      }
      this.lastEmitAt = now;
      this.lastEmitted = { ...this.view };
      this.cb.onViewChange({ startNs: this.view.start, endNs: this.view.end });
    } else if (!this.emitTimer) {
      this.emitTimer = setTimeout(() => {
        this.emitTimer = null;
        if (!this.destroyed) this.emitView(false);
      }, wait);
    }
  }

  // ------------------------------------------------------------------------------------------- input

  private on<K extends keyof HTMLElementEventMap>(
    t: HTMLElement,
    type: K,
    fn: (e: HTMLElementEventMap[K]) => void,
    o?: AddEventListenerOptions,
  ): void {
    t.addEventListener(type, fn as EventListener, o);
    this.listeners.push([t, type, fn as EventListener, o]);
  }

  private local(e: MouseEvent): { x: number; y: number } {
    const r = this.input.getBoundingClientRect();
    return { x: e.clientX - r.left, y: e.clientY - r.top };
  }

  private attachInput(): void {
    const el = this.input;
    this.on(el, "wheel", (e) => this.onWheel(e), { passive: false });
    this.on(el, "pointerdown", (e) => this.onPointerDown(e));
    this.on(el, "pointermove", (e) => this.onPointerMove(e));
    this.on(el, "pointerup", (e) => this.onPointerUp(e));
    this.on(el, "pointercancel", () => this.endDrag());
    this.on(el, "pointerleave", () => {
      if (this.drag) return;
      this.mouse = null;
      this.setHover(null);
      if (this.hoverGap) {
        this.hoverGap = null;
        this.cb.onHoverAnalyseGap?.(null);
        this.invalidate(false);
      }
    });
    this.on(el, "dblclick", (e) => {
      e.preventDefault();
      this.onDoubleClick(e);
    });
    this.on(el, "keydown", (e) => this.onKeyDown(e));
    this.on(el, "keyup", (e) => {
      // a lone Alt press / release (alt-drag pans) must not focus the window menu or trigger access keys
      if (e.key === "Alt") e.preventDefault();
      this.held.delete(e.key.toLowerCase());
    });
    this.on(el, "blur", () => this.held.clear());
    this.on(el, "contextmenu", (e) => e.preventDefault());
  }

  private onWheel(e: WheelEvent): void {
    e.preventDefault();
    if (!this.model) return;
    const k = e.deltaMode === 1 ? 16 : e.deltaMode === 2 ? this.cssH : 1;
    let dx = e.deltaX * k;
    let dy = e.deltaY * k;
    const { x } = this.local(e);
    const p = this.plot();
    if (e.ctrlKey || x < p.x) {
      // vertical scroll of the rows
      const ns = this.clampScroll(this.scrollY + dy + dx);
      if (ns !== this.scrollY) {
        this.scrollY = ns;
        this.invalidate();
      }
      return;
    }
    if (e.shiftKey && dx === 0) {
      dx = dy;
      dy = 0;
    }
    let v = this.target ?? this.view;
    if (dx !== 0) v = panBy(v, (dx / p.w) * (v.end - v.start));
    if (dy !== 0) v = zoomAround(v, this.timeAt(x, v), Math.exp(Math.max(-600, Math.min(600, dy)) * 0.0018));
    this.target = this.clamp(v);
    this.invalidate();
  }

  private onPointerDown(e: PointerEvent): void {
    this.input.focus({ preventScroll: true });
    if (e.button !== 0 || !this.model) return;
    // alt-drag: no text selection / drag-and-drop / OS gesture from the webview
    if (e.altKey || e.shiftKey) e.preventDefault();
    const { x, y } = this.local(e);
    const mode = dragModeOf(e, x);
    // a plain drag from an edge of the selected range resizes it: the other edge stays put
    const edge = mode === "select" ? this.selectionEdge(x) : -1;
    this.drag = {
      mode,
      x0: x,
      y0: y,
      view0: { ...this.view },
      scroll0: this.scrollY,
      moved: false,
      t0: edge >= 0 && this.timeRange ? this.timeRange[1 - edge] : this.timeAt(Math.max(x, HEADER_W)),
      pointerId: e.pointerId,
    };
    this.target = null;
    try {
      this.input.setPointerCapture(e.pointerId);
    } catch {
      /* ignore */
    }
  }

  private onPointerMove(e: PointerEvent): void {
    const pos = this.local(e);
    this.mouse = pos;
    const d = this.drag;
    if (!d) {
      // a "not analysed" label: a link (click analyses the gap)
      const g = this.gapLabelAt(pos.x, pos.y);
      const prevG = this.hoverGap;
      if (g || prevG) {
        const same = !!g && !!prevG && g[0] === prevG[0] && g[1] === prevG[1];
        if (!same) {
          this.hoverGap = g;
          this.cb.onHoverAnalyseGap?.(g ? { startNs: g[0], endNs: g[1] } : null);
        }
        if (g) {
          this.setHover(null);
          this.input.style.cursor = "pointer";
          this.invalidate(false);
          return;
        }
        this.invalidate(false);
      }
      // an edge of the selected range: drag to resize it
      if (this.selectionEdge(pos.x) >= 0) {
        this.setHover(null);
        this.input.style.cursor = "col-resize";
        return;
      }
      const h = this.hit(pos.x, pos.y);
      this.setHover(h);
      const selectable = h?.kind === "category" && !!this.cats.cats[h.id]?.selectable;
      this.input.style.cursor = h?.kind === "annotation" || selectable || (!h && this.headerCategory(pos.x, pos.y) >= 0) || this.metricRowAt(pos.x, pos.y) ? "pointer" : "";
      return;
    }
    if (!d.moved && Math.hypot(pos.x - d.x0, pos.y - d.y0) < DRAG_THRESHOLD_PX) return;
    if (!d.moved) {
      d.moved = true;
      this.setHover(null);
      this.input.style.cursor = d.mode === "pan" ? "grabbing" : "col-resize";
      // the overlay shows the drag preview, not a stale selection band
      if (d.mode === "select") this.dragRange = [d.t0, d.t0];
    }
    if (d.mode === "pan") {
      const p = this.plot();
      const span = d.view0.end - d.view0.start;
      this.view = this.clamp(panBy(d.view0, (-(pos.x - d.x0) / p.w) * span));
      this.scrollY = this.clampScroll(d.scroll0 - (pos.y - d.y0));
      this.invalidate();
    } else {
      // the exact range under the cursor (clamped to the plot), overlay redraw only
      const p = this.plot();
      this.dragRange = [d.t0, this.timeAt(Math.max(p.x, Math.min(p.x + p.w, pos.x)))];
      this.invalidate(false);
    }
  }

  private onPointerUp(e: PointerEvent): void {
    const d = this.drag;
    if (!d) return;
    const pos = this.local(e);
    if (!d.moved) {
      this.endDrag();
      this.click(pos.x, pos.y);
      return;
    }
    if (d.mode === "select" && this.model && this.dragRange) {
      const a = Math.max(0, Math.min(this.dragRange[0], this.dragRange[1]));
      const b = Math.min(this.model.extentNs, Math.max(this.dragRange[0], this.dragRange[1]));
      if (b > a) {
        // shown at once (the shell confirms it through setTimeRange)
        this.timeRange = [a, b];
        this.cb.onSelectTimeRange({ startNs: a, endNs: b });
      }
    }
    this.lastDragEnd = performance.now();
    this.endDrag();
  }

  private endDrag(): void {
    if (this.drag) {
      try {
        this.input.releasePointerCapture(this.drag.pointerId);
      } catch {
        /* ignore */
      }
    }
    this.drag = null;
    this.input.style.cursor = "";
    if (this.dragRange) {
      this.dragRange = null;
      this.invalidate(false);
    }
  }

  /** Category index whose header (summary strip gutter) is at (x, y), or -1. */
  private headerCategory(x: number, y: number): number {
    if (x >= HEADER_W || y < AXIS_H || !this.model) return -1;
    const ri = rowAt(this.rows, y - AXIS_H + this.scrollY);
    const r = ri >= 0 ? this.rows[ri] : null;
    return r && r.kind === "catSummary" && r.visible ? r.cat : -1;
  }

  /** Metric row under (x, y) when a click there would report it (gutter label or plot), else null. */
  private metricRowAt(x: number, y: number): MetricRowTarget | null {
    if (y < AXIS_H || !this.model || !this.cb.onSelectMetric) return null;
    const ri = rowAt(this.rows, y - AXIS_H + this.scrollY);
    if (ri < 0) return null;
    const r = this.rows[ri];
    if (r.kind !== "lane" && !(r.kind === "catLane" && this.cats.cats[r.cat]?.metricSeries)) return null;
    const keys = this.lanes.map((l) => l.key);
    const t = metricTargetOf(ri, this.rows, keys, this.cats);
    if (t || x < HEADER_W) return t;
    // a stacked metric row: the band under the cursor
    const p = this.plot();
    return metricTargetOf(ri, this.rows, keys, this.cats, categorySeriesAt(this.cats, this.rows, ri, y - p.y + this.scrollY - r.y, this.timeAt(x)));
  }

  /** Header click: collapsed ↔ expanded, applied now and reported to the shell. */
  toggleCategory(index: number): void {
    const c = this.cats.cats[index];
    if (!c) return;
    const next = toggledMode(this.catModes[index] ?? c.defaultMode);
    const modes = this.catModes.slice();
    modes[index] = next;
    this.applyModes(modes);
    this.cb.onCategoryModeChange?.(c.id, next);
  }

  private click(x: number, y: number): void {
    const gap = this.gapLabelAt(x, y);
    if (gap) {
      this.cb.onAnalyseGap?.({ startNs: gap[0], endNs: gap[1] });
      return;
    }
    const hc = this.headerCategory(x, y);
    if (hc >= 0) {
      this.toggleCategory(hc);
      return;
    }
    // a metric row (lane label or plot): it becomes the stats panel's metric; the selection is kept
    const mt = this.metricRowAt(x, y);
    if (mt) {
      this.cb.onSelectMetric?.(mt);
      return;
    }
    const { row, target: h } = this.hitFull(x, y);
    const sc = h?.kind === "category" ? this.cats.cats[h.id] : undefined;
    if (h && sc?.selectable && row >= 0) {
      // selectable category: the series under the cursor (band / dominant), or none on empty space
      const p = this.plot();
      const r = this.rows[row];
      const si = categorySeriesAt(this.cats, this.rows, row, y - p.y + this.scrollY - r.y, this.timeAt(x));
      this.cb.onSelectCategorySeries?.(sc.id, si >= 0 ? sc.series[si].key : null);
      return;
    }
    if (h?.kind === "action") this.cb.onSelectAction(h.id);
    else if (h?.kind === "stallBar" && this.cats.bars) this.cb.onSelectAction(this.cats.bars.actionId[h.id]);
    else if (h?.kind === "range") this.cb.onSelectRange?.(h.id);
    else if (h?.kind === "annotation" && this.ann) {
      const it = this.ann.items[this.ann.spanItem[h.id]];
      if (it) this.cb.onSelectAnnotation?.(it.id);
    }
    else if (h?.kind === "frame" && this.model) {
      const n = this.model.frameNumber[h.id];
      this.cb.onSelectFrameRange([n, n]);
    } else if (x >= HEADER_W && y >= AXIS_H) {
      // empty space: in a range row it clears the range, elsewhere the action selection
      if (row >= 0 && this.rows[row].rangeKind >= 0) this.cb.onSelectRange?.(null);
      else if (row >= 0 && row === this.annRow) this.cb.onSelectAnnotation?.(null);
      else this.cb.onSelectAction(null);
    }
  }

  /** Double-click: a timed item (marker, queue range, action, frame, annotation span, idle gap…) selects its exact
   *  time range; empty space fits everything (as 0 / Home). The item's own single clicks already ran. */
  private onDoubleClick(e: MouseEvent): void {
    if (performance.now() - this.lastDragEnd < DBLCLICK_AFTER_DRAG_MS) return;
    const { x, y } = this.local(e);
    if (this.gapLabelAt(x, y)) return; // its clicks started the analysis
    const m = this.model;
    if (m && x >= HEADER_W && y >= AXIS_H && !this.metricRowAt(x, y)) {
      const h = this.hit(x, y);
      const span = h ? targetSpan(m, h, this.cats, this.ann, this.activity) : null;
      if (span) {
        this.timeRange = span;
        this.invalidate(false);
        this.cb.onSelectTimeRange({ startNs: span[0], endNs: span[1] });
        return;
      }
    }
    this.fitAll(true);
  }

  private onKeyDown(e: KeyboardEvent): void {
    if (e.key === "Alt") {
      // alt-drag pans: keep Alt from reaching the webview / window menu
      e.preventDefault();
      return;
    }
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    const k = e.key.toLowerCase();
    switch (k) {
      case "w":
      case "a":
      case "s":
      case "d":
      case "arrowleft":
      case "arrowright":
      case "arrowup":
      case "arrowdown":
        e.preventDefault();
        if (!this.held.has(k)) {
          this.held.add(k);
          this.request();
        }
        break;
      case "f":
        e.preventDefault();
        this.fitSelection();
        break;
      case "escape":
        e.preventDefault();
        if (this.drag) this.endDrag();
        this.cb.onSelectAction(null);
        if (this.highlightRange !== null) this.cb.onSelectRange?.(null);
        if (this.timeRange) {
          this.timeRange = null;
          this.invalidate(false);
          this.cb.onSelectTimeRange(null);
        }
        break;
      case "0":
      case "home":
        e.preventDefault();
        this.fitAll(true);
        break;
    }
  }

  private setHover(h: HoverTarget | null): void {
    const prev = this.hover;
    this.hover = h;
    if (h || prev) this.invalidate(false); // tooltip follows the mouse
    let a: number | null = null;
    if (h?.kind === "action") a = h.id;
    else if (h?.kind === "stallBar" && this.cats.bars) a = this.cats.bars.actionId[h.id];
    else if (h?.kind === "category" && this.model && this.mouse) a = actionAt(this.model, this.timeAt(this.mouse.x));
    this.setHoverAction(a);
  }

  private setHoverAction(id: number | null): void {
    if (id === this.hoverAction) return;
    this.hoverAction = id;
    this.cb.onHoverAction?.(id);
  }

  /** Hit test at CSS px (x, y) in the canvas. */
  private hit(x: number, y: number): HoverTarget | null {
    return this.hitFull(x, y).target;
  }

  private hitFull(x: number, y: number): { row: number; target: HoverTarget | null } {
    const m = this.model;
    const p = this.plot();
    if (!m || x < p.x || y < p.y || x > p.x + p.w) return { row: -1, target: null };
    const tol = (HIT_TOLERANCE_PX / p.w) * (this.view.end - this.view.start);
    return hitAt(m, this.rows, y - p.y + this.scrollY, this.timeAt(x), tol, this.cats, this.ann, this.activity);
  }
}
