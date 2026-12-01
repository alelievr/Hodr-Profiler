// Canvas2D overlay drawn on top of either scene backend: time axis, grid, labels, row headers, lane scales,
// selection / hover outlines, frame-range and drag-range shading, tooltip. Everything is culled to the view;
// label passes skip whole blocks of spans that are too narrow to carry text (SpanIndex.blockMaxDur).

import type { CategoryMode, MetricLane } from "./types.ts";
import type { PlotRect } from "./backend.ts";
import { AXIS_H, HEADER_W, frameStep, RK, rangeKey, rangeRow, visibleFrames, type Row, type TimelineModel } from "./model.ts";
import { RANGE_Y } from "./instances.ts";
import { actionsAt, type HoverTarget } from "./hit.ts";
import { CAT_Y } from "./instances.ts";
import {
  categoryGaps,
  approxBucketAt,
  bucketNote,
  formatBucketNs,
  laneFromBuckets,
  sourceTag,
  envBucketAt,
  envSeries,
  envValue,
  presentSeries,
  stackMeans,
  topStalls,
  BAR_MIXED,
  LOW_SAMPLES,
  type CategoryScene,
  type ResolvedCategory,
} from "./categories.ts";
import type { CategoryEnvelope } from "./types.ts";
import { SPAN_BLOCK, visibleRange, type SpanIndex } from "./spans.ts";
import { formatDuration, formatTick, formatTime, formatValue, generateTicks } from "./ticks.ts";
import { LANE_COLORS, css } from "./color.ts";
import type { View } from "./view.ts";
import { annotationLaneRect, type AnnotationScene } from "./annotations.ts";
import { ACTIVITY_BURST_Y, ACTIVITY_COLORS, ACTIVITY_PREEMPT_Y, burstColor, burstTip, gapTip, preemptTip, type ActivityScene } from "./activity.ts";
import { BURST_PLACE, NO_FRAME } from "../api/types.ts";

export type { HoverKind, HoverTarget } from "./hit.ts";

const RANGE_KIND_LABEL = ["Submit", "Command buffer", "Pipeline", "Barrier", "Sync event"];

export interface OverlayState {
  view: View;
  plot: PlotRect;
  cssW: number;
  cssH: number;
  dpr: number;
  scrollY: number;
  rows: Row[];
  lanes: MetricLane[];
  selectedAction: number | null;
  highlightPass: number | null;
  /** Highlighted range id and its row slot (-1 = none). */
  highlightRange: number | null;
  highlightRangeRow: number;
  hover: HoverTarget | null;
  mouse: { x: number; y: number } | null;
  /** Drag-select preview [t0, t1] (exact, any order), or null. */
  dragRange: [number, number] | null;
  /** The selected time range [t0, t1] in ns (precise, or the selected frames' span), or null. */
  selRange: [number, number] | null;
  cats: CategoryScene;
  /** Mode per category index. */
  catModes: CategoryMode[];
  /** Time under the mouse (ns), null outside the plot. */
  mouseT: number | null;
  /** Annotation row (optional; absent = none). */
  ann?: AnnotationScene | null;
  annRow?: number;
  /** Selected annotation id. */
  selectedAnn?: number | null;
  /** Rows showing the highlighted metric. */
  highlightRows?: number[];
  /** Rows of the metric charted by the stats panel: accent bar + tint in the gutter. */
  activeRows?: number[];
  /** Selected series of a selectable category (indices), or null. */
  selectedSeries?: { cat: number; series: number } | null;
  /** GPU idle gaps + "GPU outside app" row (optional) and that row's index (-1 = none). */
  act?: ActivityScene | null;
  actRow?: number;
  /** A running analysis: "analysing… n%" over the category rows in its window. */
  analysing?: { startNs: number; endNs: number; label: string } | null;
  /** "not analysed" labels are links (click analyses the gap). */
  gapLinks?: boolean;
  /** The gap whose label is hovered, and its tooltip lines. */
  hoverGap?: [number, number] | null;
  gapTip?: string[] | null;
}

/** A drawn "not analysed" label (CSS px) and its gap. */
interface GapLabel {
  x0: number;
  x1: number;
  y0: number;
  y1: number;
  gap: [number, number];
}

/** Present series listed in a `tipPresentOnly` tooltip; the rest are summarised. */
const TIP_PRESENT_MAX = 12;
/** Present series of the `residentsFrom` category listed in another category's tooltip. */
const TIP_RESIDENTS_MAX = 5;

const ANN_TIP_W = 440;

/** One tooltip line: text, optional right-aligned value and colour swatch. */
/** Tooltip note of the pipe lanes with a measured peak ("x / max IPC"). */
const IPC_NOTE = "IPC: warp instructions per cycle per SM / measured max on this GPU (memcal)";
/** Instructions per cycle: 2 significant digits below 1, else 2 decimals at most ("0.062", "0.5", "4"). */
const ipcText = (v: number): string => (v >= 1 ? String(Number(v.toFixed(2))) : String(Number(v.toPrecision(2))));

interface TipLine {
  text: string;
  value?: string;
  swatch?: string;
  title?: boolean;
  dim?: boolean;
}

const FONT = "11px system-ui, 'Segoe UI', sans-serif";
const ROW_H_ACTIONS = 26;
const FONT_SMALL = "10px system-ui, 'Segoe UI', sans-serif";
const C = {
  headerBg: "#1a1d23",
  axisBg: "#1a1d23",
  border: "rgba(255,255,255,0.10)",
  grid: "rgba(255,255,255,0.055)",
  text: "#c9ced8",
  textDim: "#8a919e",
  labelOnAction: "rgba(10,12,16,0.88)",
  labelOnDim: "rgba(255,255,255,0.40)",
  labelOnMarker: "rgba(235,238,245,0.9)",
  accent: "rgba(96,165,250,1)",
  accentFill: "rgba(96,165,250,0.13)",
  coverage: "rgba(200,200,210,0.55)",
  frameLine: "rgba(255,255,255,0.22)",
};


export class Overlay {
  private ctx: CanvasRenderingContext2D;
  private widths = new Map<string, number>();
  private widthsSmall = new Map<string, number>();
  private width = 1;
  private height = 1;

  constructor(private canvas: HTMLCanvasElement) {
    const ctx = canvas.getContext("2d");
    if (!ctx) throw new Error("Canvas2D unavailable");
    this.ctx = ctx;
  }

  resize(width: number, height: number): void {
    this.width = Math.max(1, width);
    this.height = Math.max(1, height);
  }

  private measure(s: string, small = false): number {
    const cache = small ? this.widthsSmall : this.widths;
    let w = cache.get(s);
    if (w === undefined) {
      w = this.ctx.measureText(s).width;
      if (cache.size > 50000) cache.clear();
      cache.set(s, w);
    }
    return w;
  }

  /** Draw text left-aligned at x, truncated with an ellipsis to fit avail px. Font must already be set. */
  private fitText(s: string, x: number, y: number, avail: number, small = false): void {
    if (avail < 8) return;
    const w = this.measure(s, small);
    if (w <= avail) {
      this.ctx.fillText(s, x, y);
      return;
    }
    const ell = this.measure("…", small);
    const n = Math.floor((s.length * (avail - ell)) / w);
    if (n < 2) return;
    this.ctx.fillText(s.slice(0, n) + "…", x, y);
  }

  draw(m: TimelineModel | null, s: OverlayState): void {
    const { ctx, canvas } = this;
    if (canvas.width !== this.width || canvas.height !== this.height) {
      canvas.width = this.width;
      canvas.height = this.height;
    }
    ctx.setTransform(s.dpr, 0, 0, s.dpr, 0, 0);
    ctx.clearRect(0, 0, s.cssW, s.cssH);
    ctx.textBaseline = "middle";
    ctx.font = FONT;
    const { plot, view } = s;
    const scale = plot.w / Math.max(view.end - view.start, 1e-9); // CSS px per ns
    const X = (t: number) => plot.x + (t - view.start) * scale;
    const rowTop = (r: Row) => plot.y + r.y - s.scrollY;
    const visibleRow = (r: Row) => r.h > 0 && rowTop(r) + r.h > plot.y && rowTop(r) < plot.y + plot.h;
    const ticks = generateTicks(view.start, view.end, plot.w, tickSpacing(view, plot.w));

    if (!m) {
      ctx.fillStyle = C.headerBg;
      ctx.fillRect(0, 0, HEADER_W, s.cssH);
      ctx.fillStyle = C.textDim;
      ctx.fillText("No trace loaded", plot.x + 16, plot.y + 20);
      return;
    }

    // ---------------------------------------------------------------------------------------- plot area
    ctx.save();
    ctx.beginPath();
    ctx.rect(plot.x, plot.y, plot.w, plot.h);
    ctx.clip();

    // grid
    ctx.fillStyle = C.grid;
    for (const t of ticks.ticks) ctx.fillRect(Math.round(X(t)), plot.y, 1, plot.h);

    // frame boundaries: dashed, full height, thinned like the frame labels when frames get narrow
    this.frameLines(m, view, scale, plot);

    // the selected time range
    if (s.selRange && !s.dragRange) shadeRange(ctx, X(s.selRange[0]), X(s.selRange[1]), plot, C.accentFill, C.accent, false);
    // drag-select preview: the exact range under the cursor, with its duration
    if (s.dragRange) {
      const a = Math.min(s.dragRange[0], s.dragRange[1]);
      const b = Math.max(s.dragRange[0], s.dragRange[1]);
      shadeRange(ctx, X(a), X(b), plot, "rgba(255,255,255,0.08)", "rgba(255,255,255,0.7)", true);
      ctx.fillStyle = C.text;
      ctx.fillText(formatDuration(b - a), Math.max(plot.x + 4, X(a) + 4), plot.y + 10);
    }

    // GPU idle gaps: hatched on the action rows, outliers outlined with their duration
    if (s.act) this.gapPlot(m, s, X);

    // labels per row
    for (let ri = 0; ri < s.rows.length; ri++) {
      const r = s.rows[ri];
      if (!visibleRow(r)) continue;
      const top = rowTop(r);
      const mid = top + r.h / 2 + 0.5;
      if (r.kind === "actions") {
        const idx = m.actionIndex.get(r.queueRow);
        if (!idx) continue;
        const a = m.actions;
        const names = m.data.actionNames;
        const hl = s.highlightPass;
        this.spanLabels(idx, view, scale, plot, mid, false, (id) => {
          ctx.fillStyle = hl === null || a.passKey[id] === hl ? C.labelOnAction : C.labelOnDim;
          return names[a.nameIdx[id]] ?? "";
        });
      } else if (r.rangeKind >= 0) {
        if (r.rangeKind === RK.barrier) continue; // API-call names on 11 px slivers: tooltip only
        const idx = m.rangeIndex.get(rangeKey(r.queueRow, r.rangeKind));
        if (!idx) continue;
        const rg = m.ranges;
        const names = m.data.rangeNames ?? [];
        const pipe = r.rangeKind === RK.pipeline;
        const hlr = s.highlightRange;
        const dimRow = hlr !== null && ri === s.highlightRangeRow;
        ctx.font = FONT_SMALL;
        this.spanLabels(idx, view, scale, plot, mid, true, (id) => {
          if (pipe && !rg.named[id]) return ""; // unnamed handles: hatched, no text
          ctx.fillStyle = dimRow && id !== hlr ? C.labelOnDim : pipe ? C.labelOnAction : C.labelOnMarker;
          return names[rg.nameIdx[id]] ?? "";
        });
        ctx.font = FONT;
      } else if (r.kind === "markers") {
        const idx = m.markerIndex.get(`${r.queueRow}:${r.depth}`);
        if (!idx) continue;
        ctx.font = FONT_SMALL;
        ctx.fillStyle = C.labelOnMarker;
        this.spanLabels(idx, view, scale, plot, mid, true, (id) => m.data.markers[id]?.name ?? "");
        ctx.font = FONT;
      } else if (r.kind === "frames") {
        this.frameLabels(m, view, scale, plot, mid);
      } else if (r.kind === "context") {
        ctx.font = FONT_SMALL;
        ctx.fillStyle = C.labelOnMarker;
        for (const c of m.contexts) {
          const x0 = Math.max(plot.x, X(c.start));
          const x1 = Math.min(plot.x + plot.w, X(c.end));
          if (x1 - x0 > 30) this.fitText(c.name, x0 + 3, mid, x1 - x0 - 6, true);
        }
        ctx.font = FONT;
      }
    }

    // metric coverage end
    const cov = m.data.metricCoverageEndNs;
    if (cov !== null) {
      const x = Math.round(X(cov)) + 0.5;
      if (x >= plot.x && x <= plot.x + plot.w) {
        ctx.strokeStyle = C.coverage;
        ctx.setLineDash([4, 3]);
        ctx.beginPath();
        ctx.moveTo(x, plot.y);
        ctx.lineTo(x, plot.y + plot.h);
        ctx.stroke();
        ctx.setLineDash([]);
        const lane0 = s.rows.find((r) => r.kind === "lane");
        if (lane0 && visibleRow(lane0)) {
          ctx.font = FONT_SMALL;
          ctx.fillStyle = C.coverage;
          ctx.fillText("metrics end", x + 4, rowTop(lane0) + 8);
          ctx.font = FONT;
        }
      }
    }

    // categories: "not analysed" labels over the greyed gaps, cursor line while hovering category rows
    this.categoryPlot(s, X);
    if (s.selectedSeries) this.selectedSeriesPlot(s, X, s.selectedSeries.cat, s.selectedSeries.series);
    // highlighted metric rows, annotation spans (+ the selected annotation's scope across the plot)
    if (s.highlightRows && s.highlightRows.length) {
      ctx.fillStyle = "rgba(76,159,254,0.10)";
      ctx.strokeStyle = C.accent;
      ctx.lineWidth = 2;
      for (const ri of s.highlightRows) {
        const r = s.rows[ri];
        if (!r || !visibleRow(r)) continue;
        ctx.fillRect(plot.x, rowTop(r), plot.w, r.h);
        ctx.strokeRect(plot.x + 1, rowTop(r) + 1, plot.w - 2, r.h - 2);
      }
    }
    if (s.ann && s.annRow !== undefined && s.annRow >= 0) this.annotationPlot(s, X);
    if (s.act && s.actRow !== undefined && s.actRow >= 0) this.activityPlot(s, X);

    // hover + selection outlines
    if (s.hover && s.hover.kind === "stallBar") this.outlineBar(m, s, s.hover.id, "rgba(255,255,255,0.7)", 1, X);
    if (s.selectedAction !== null && s.cats.bars) {
      const rec = s.selectedAction < s.cats.bars.recordOf.length ? s.cats.bars.recordOf[s.selectedAction] : -1;
      if (rec >= 0) this.outlineBar(m, s, rec, "#ffffff", 2, X);
    }
    if (s.hover && s.hover.kind === "action") this.outlineAction(m, s, s.hover.id, "rgba(255,255,255,0.55)", 1, X);
    if (s.hover && s.hover.kind === "range") this.outlineRange(m, s, s.hover.id, "rgba(255,255,255,0.55)", 1, X);
    if (s.selectedAction !== null) this.outlineAction(m, s, s.selectedAction, "#ffffff", 2, X);
    if (s.highlightRange !== null) this.outlineRange(m, s, s.highlightRange, "#ffffff", 2, X);
    ctx.restore();

    // group separators across the plot
    ctx.fillStyle = C.border;
    for (const r of s.rows) {
      if (!r.groupStart || r.h <= 0) continue;
      const y = Math.round(rowTop(r)) - 3;
      if (y > plot.y && y < plot.y + plot.h) ctx.fillRect(0, y, s.cssW, 1);
    }

    // ------------------------------------------------------------------------------------- header column
    ctx.fillStyle = C.headerBg;
    ctx.fillRect(0, plot.y, HEADER_W, plot.h);
    ctx.save();
    ctx.beginPath();
    ctx.rect(0, plot.y, HEADER_W, plot.h);
    ctx.clip();
    // queue blocks: queue name at the top-left of the block, sub-row names right-aligned beside/under it
    const queueName = new Map<number, string>();
    for (const r of s.rows) if (r.kind === "actions") queueName.set(r.queueRow, r.label);
    for (const r of s.rows) {
      if (!visibleRow(r)) continue;
      const top = rowTop(r);
      if (r.queueRow >= 0) {
        const sub = r.kind === "actions" ? (r.groupStart ? "" : "Actions") : r.label;
        let subW = 0;
        if (sub) {
          ctx.font = FONT_SMALL;
          ctx.fillStyle = C.textDim;
          ctx.textAlign = "right";
          ctx.fillText(sub, HEADER_W - 7, top + r.h / 2 + 0.5);
          ctx.textAlign = "left";
          subW = this.measure(sub, true) + 10;
        }
        if (r.groupStart) {
          ctx.font = FONT;
          ctx.fillStyle = C.text;
          this.fitText(queueName.get(r.queueRow) ?? "", 8, top + Math.min(r.h, ROW_H_ACTIONS) / 2 + 0.5, HEADER_W - 14 - subW);
        }
        continue;
      }
      if (r.kind === "catSummary" || r.kind === "catLane") {
        this.categoryHeader(s, r, top);
        continue;
      }
      if (r.kind === "annotations") {
        this.annotationHeader(s, r, top);
        continue;
      }
      if (r.kind === "activity") {
        this.activityHeader(s, r, top);
        continue;
      }
      if (r.kind === "lane") {
        const lane = s.lanes[r.lane];
        ctx.fillStyle = css(LANE_COLORS[r.lane % LANE_COLORS.length]);
        ctx.fillRect(6, top + 6, 3, r.h - 12);
        ctx.fillStyle = C.text;
        ctx.font = FONT;
        this.fitText(r.label, 14, top + 11, HEADER_W - 20);
        if (lane) {
          ctx.font = FONT_SMALL;
          ctx.fillStyle = C.textDim;
          ctx.textAlign = "right";
          ctx.fillText(formatValue(lane.maxValue), HEADER_W - 6, top + 7);
          ctx.fillText("0", HEADER_W - 6, top + r.h - 6);
          ctx.textAlign = "left";
          if (!lane.envelope) ctx.fillText("loading…", 14, top + 26);
          ctx.font = FONT;
        }
      } else if (r.label) {
        ctx.font = r.kind === "actions" ? FONT : FONT_SMALL;
        ctx.fillStyle = r.kind === "actions" ? C.text : C.textDim;
        this.fitText(r.label, 8, top + r.h / 2 + 0.5, HEADER_W - 14, r.kind !== "actions");
      }
    }
    // the stats panel's metric: accent bar + tint in the gutter (a few rects, only when set)
    if (s.activeRows && s.activeRows.length) {
      for (const ri of s.activeRows) {
        const r = s.rows[ri];
        if (!r || !visibleRow(r)) continue;
        ctx.fillStyle = "rgba(76,159,254,0.12)";
        ctx.fillRect(0, rowTop(r), HEADER_W - 1, r.h);
        ctx.fillStyle = C.accent;
        ctx.fillRect(0, rowTop(r), 3, r.h);
      }
    }
    // highlighted metric rows: accent bar in the gutter
    if (s.highlightRows && s.highlightRows.length) {
      for (const ri of s.highlightRows) {
        const r = s.rows[ri];
        if (!r || !visibleRow(r)) continue;
        ctx.fillStyle = "rgba(76,159,254,0.16)";
        ctx.fillRect(0, rowTop(r), HEADER_W, r.h);
        ctx.fillStyle = C.accent;
        ctx.fillRect(0, rowTop(r) + 1, 3, Math.max(2, r.h - 2));
      }
    }
    ctx.restore();
    ctx.font = FONT;
    ctx.fillStyle = C.border;
    ctx.fillRect(HEADER_W - 1, plot.y, 1, plot.h);

    // ---------------------------------------------------------------------------------------- time axis
    ctx.fillStyle = C.axisBg;
    ctx.fillRect(0, 0, s.cssW, AXIS_H);
    ctx.fillStyle = C.border;
    ctx.fillRect(0, AXIS_H - 1, s.cssW, 1);
    ctx.save();
    ctx.beginPath();
    ctx.rect(plot.x, 0, plot.w, AXIS_H);
    ctx.clip();
    if (s.selRange) {
      const tr = s.selRange;
      ctx.fillStyle = "rgba(96,165,250,0.35)";
      ctx.fillRect(X(tr[0]), AXIS_H - 4, Math.max(2, X(tr[1]) - X(tr[0])), 3);
    }
    ctx.fillStyle = C.textDim;
    for (const t of ticks.ticks) {
      const x = Math.round(X(t));
      ctx.fillRect(x, AXIS_H - 7, 1, 6);
      ctx.fillStyle = C.text;
      ctx.fillText(formatTick(t, ticks), x + 4, AXIS_H / 2 - 1);
      ctx.fillStyle = C.textDim;
    }
    ctx.restore();
    ctx.fillStyle = C.textDim;
    ctx.font = FONT_SMALL;
    ctx.fillText(`span ${formatDuration(view.end - view.start)}`, 8, AXIS_H / 2 - 1);
    ctx.font = FONT;

    // ------------------------------------------------------------------------------------------ tooltip
    if (s.gapTip && s.hoverGap && s.mouse) this.drawTip(s.gapTip.map((t, i) => ({ text: t, title: i === 0, dim: i > 1 })), s);
    else if (s.hover && s.mouse) this.tooltip(m, s);
  }

  /** Gutter of one category row: chevron + name on the strip, swatches / name / axis on lane rows. */
  private categoryHeader(s: OverlayState, r: Row, top: number): void {
    const ctx = this.ctx;
    const cat = s.cats.cats[r.cat];
    if (!cat) return;
    const mode = s.catModes[r.cat];
    if (r.kind === "catSummary") {
      ctx.font = FONT;
      ctx.fillStyle = C.text;
      const mid = top + r.h / 2 + 0.5;
      ctx.fillText(mode === "expanded" ? "▾" : "▸", 6, mid);
      const env = s.cats.data[r.cat];
      let tag = "";
      if (cat.kind !== "actionBars" && !env) tag = "loading…";
      else if (env && sourceTag(env, s.view.start, s.view.end)) tag = sourceTag(env, s.view.start, s.view.end);
      else if (env?.source) tag = env.source === "action" ? "per action" : "samples";
      let tagW = 0;
      if (tag) {
        ctx.font = FONT_SMALL;
        ctx.fillStyle = C.textDim;
        ctx.textAlign = "right";
        ctx.fillText(tag, HEADER_W - 7, mid);
        ctx.textAlign = "left";
        tagW = this.measure(tag, true) + 8;
        ctx.font = FONT;
        ctx.fillStyle = C.text;
      }
      this.fitText(cat.name, 18, mid, HEADER_W - 24 - tagW);
      return;
    }
    const row = cat.rows[r.catRow];
    if (!row) return;
    // colour swatches (one per series, max 6) on the left
    const sw = row.kind === "bars" ? [] : row.series.slice(0, 6);
    const bh = Math.max(4, r.h - 12);
    sw.forEach((si, k) => {
      ctx.fillStyle = css(cat.series[si].rgb);
      ctx.fillRect(6 + k * 4, top + 6, 3, bh);
    });
    const x = 10 + Math.max(1, sw.length) * 4;
    ctx.font = FONT_SMALL;
    const unit = row.unit && row.unit !== "%" ? ` ${row.unit}` : row.unit;
    const axis = row.kind === "bars" || row.normalize ? "100%" : `${formatValue(row.maxValue)}${unit}`;
    const axisW = this.measure(axis, true);
    // name on the first line when it fits beside the axis label, else the axis label drops to the second line
    const nameW = this.measure(row.name, true);
    const beside = nameW <= HEADER_W - x - axisW - 12;
    ctx.fillStyle = C.text;
    this.fitText(row.name, x, top + 9, beside ? HEADER_W - x - axisW - 10 : HEADER_W - x - 6, true);
    ctx.fillStyle = C.textDim;
    ctx.textAlign = "right";
    ctx.fillText(axis, HEADER_W - 6, beside ? top + 8 : top + 21);
    if (row.kind !== "bars") ctx.fillText("0", HEADER_W - 6, top + r.h - 7);
    ctx.textAlign = "left";
    if (row.kind !== "bars" && !s.cats.data[r.cat]) ctx.fillText("loading…", x, top + 22);
    ctx.font = FONT;
  }

  /** Annotation spans in their sub-lanes; the selected annotation's spans also shade the whole plot height. */
  private annotationPlot(s: OverlayState, X: (t: number) => number): void {
    const sc = s.ann;
    const r = sc && s.annRow !== undefined ? s.rows[s.annRow] : undefined;
    if (!sc || !r) return;
    const ctx = this.ctx;
    const { plot, view } = s;
    const selItem = s.selectedAnn !== null && s.selectedAnn !== undefined ? (sc.itemOf.get(s.selectedAnn) ?? -1) : -1;
    const hovItem = s.hover && s.hover.kind === "annotation" ? sc.spanItem[s.hover.id] : -1;
    const clampX = (x: number) => Math.max(plot.x - 4, Math.min(plot.x + plot.w + 4, x));
    // the selected annotation's scope, shaded across every row
    if (selItem >= 0) {
      ctx.fillStyle = "rgba(255,255,255,0.045)";
      for (let sp = 0; sp < sc.spanItem.length; sp++) {
        if (sc.spanItem[sp] !== selItem || sc.end[sp] < view.start || sc.start[sp] > view.end) continue;
        const x0 = clampX(X(sc.start[sp]));
        const x1 = clampX(X(sc.end[sp]));
        ctx.fillRect(x0, plot.y, Math.max(1, x1 - x0), plot.h);
      }
    }
    if (r.h <= 0) return;
    const top = plot.y + r.y - s.scrollY;
    if (top + r.h < plot.y || top > plot.y + plot.h) return;
    const outlines: [number, number, number, number, number][] = [];
    for (let l = 0; l < sc.lanes; l++) {
      const idx = sc.laneIndex[l];
      if (!idx || !idx.n) continue;
      const [ly, lh] = annotationLaneRect(sc, l, r.h);
      const y = top + ly;
      const [i0, i1] = visibleRange(idx, view.start, view.end);
      let lastX = -Infinity;
      let lastItem = -1;
      for (let i = i0; i < i1; i++) {
        const sp = idx.ids[i];
        const item = sc.spanItem[sp];
        let x0 = X(idx.start[i]);
        let x1 = X(idx.end[i]);
        if (x1 - x0 < 3) {
          const c = (x0 + x1) / 2;
          x0 = c - 1.5;
          x1 = c + 1.5;
        }
        // sub-pixel runs of the same item: one mark per pixel column
        if (item === lastItem && x1 <= lastX + 1) continue;
        x0 = clampX(x0);
        x1 = clampX(x1);
        lastX = x1;
        lastItem = item;
        ctx.fillStyle = sc.items[item]?.color ?? "#888888";
        ctx.globalAlpha = selItem >= 0 && item !== selItem ? 0.55 : 0.92;
        ctx.fillRect(x0, y, x1 - x0, lh);
        if (item === selItem) outlines.push([x0, y, x1 - x0, lh, 2]);
        else if (item === hovItem) outlines.push([x0, y, x1 - x0, lh, 1]);
      }
    }
    ctx.globalAlpha = 1;
    for (const [x, y, w, h, lw] of outlines) {
      ctx.strokeStyle = lw > 1 ? "#ffffff" : "rgba(255,255,255,0.75)";
      ctx.lineWidth = lw;
      ctx.strokeRect(x - lw / 2, y - lw / 2, w + lw, h + lw);
    }
  }

  /** Diagonal hatch pattern (created once). */
  private hatch: CanvasPattern | null | undefined;

  private hatchPattern(): CanvasPattern | null {
    if (this.hatch !== undefined) return this.hatch;
    this.hatch = null;
    if (typeof document === "undefined") return null;
    const c = document.createElement("canvas");
    c.width = c.height = 6;
    const g = c.getContext("2d");
    if (!g) return null;
    g.strokeStyle = ACTIVITY_COLORS.gapHatch;
    g.lineWidth = 1;
    g.beginPath();
    g.moveTo(-1, 7);
    g.lineTo(7, -1);
    g.moveTo(-1, 1);
    g.lineTo(1, -1);
    g.moveTo(5, 7);
    g.lineTo(7, 5);
    g.stroke();
    this.hatch = this.ctx.createPattern(c, "repeat");
    return this.hatch;
  }

  /** Idle gaps on every action row: hatched where ≥ 1 px wide; outliers tinted and outlined at any zoom, with their
   *  duration (inside the gap when it fits, else in a tag above it). */
  private gapPlot(m: TimelineModel, s: OverlayState, X: (t: number) => number): void {
    const sc = s.act;
    if (!sc || !sc.gapStart.length) return;
    const ctx = this.ctx;
    const { plot, view } = s;
    const pat = this.hatchPattern();
    const clampX = (x: number) => Math.max(plot.x - 4, Math.min(plot.x + plot.w + 4, x));
    const med = sc.stats.medianGapNs ?? 0;
    const [i0, i1] = visibleRange(sc.gapIndex, view.start, view.end);
    const hov = s.hover && s.hover.kind === "gap" ? s.hover.id : -1;
    for (const r of s.rows) {
      if (r.kind !== "actions" || r.h <= 0) continue;
      const top = plot.y + r.y - s.scrollY;
      if (top + r.h < plot.y || top > plot.y + plot.h) continue;
      const y = top + r.h * 0.1;
      const h = r.h * 0.8;
      // hatch (gaps narrower than a pixel are left out: at that zoom they read as the actions' own spacing)
      ctx.fillStyle = pat ?? ACTIVITY_COLORS.gapHatch;
      for (let i = i0; i < i1; i++) {
        const g = sc.gapIndex.ids[i];
        const x0 = X(sc.gapStart[g]);
        const x1 = X(sc.gapEnd[g]);
        if (x1 - x0 < 1 || sc.gapOutlier[g]) continue;
        ctx.fillRect(clampX(x0), y, clampX(x1) - clampX(x0), h);
      }
      // outliers: every one, however narrow
      let tagRight = -Infinity;
      for (let k = 0; k < sc.outliers.length; k++) {
        const g = sc.outliers[k];
        if (sc.gapEnd[g] < view.start || sc.gapStart[g] > view.end) continue;
        let x0 = X(sc.gapStart[g]);
        let x1 = X(sc.gapEnd[g]);
        if (x1 - x0 < 3) {
          const c = (x0 + x1) / 2;
          x0 = c - 1.5;
          x1 = c + 1.5;
        }
        x0 = clampX(x0);
        x1 = clampX(x1);
        ctx.fillStyle = "rgba(255,122,69,0.20)";
        ctx.fillRect(x0, y, x1 - x0, h);
        if (pat && x1 - x0 >= 4) {
          ctx.fillStyle = pat;
          ctx.fillRect(x0, y, x1 - x0, h);
        }
        ctx.strokeStyle = ACTIVITY_COLORS.outlier;
        ctx.lineWidth = g === hov ? 2 : 1.5;
        ctx.strokeRect(x0 + 0.75, y + 0.75, Math.max(1.5, x1 - x0 - 1.5), h - 1.5);
        const d = sc.gapEnd[g] - sc.gapStart[g];
        const label = `idle ${formatDuration(d)}${med > 0 ? ` · ${(d / med).toFixed(1)}×` : ""}`;
        ctx.font = FONT_SMALL;
        const lw = this.measure(label, true);
        const cx = (x0 + x1) / 2;
        if (x1 - x0 >= lw + 8) {
          ctx.fillStyle = "#ffd3c2";
          ctx.fillText(label, cx - lw / 2, y + h / 2 + 0.5);
        } else {
          // a tag above the gap (inside the row's top), skipped when it would cover the previous tag
          const short = formatDuration(d);
          const sw = this.measure(short, true) + 8;
          const tx = Math.max(plot.x + 2, Math.min(plot.x + plot.w - sw - 2, cx - sw / 2));
          if (tx > tagRight + 2) {
            ctx.fillStyle = "rgba(60,22,12,0.92)";
            ctx.fillRect(tx, top + 1, sw, 11);
            ctx.strokeStyle = ACTIVITY_COLORS.outlier;
            ctx.lineWidth = 1;
            ctx.strokeRect(tx + 0.5, top + 1.5, sw - 1, 10);
            ctx.fillStyle = "#ffd3c2";
            ctx.fillText(short, tx + 4, top + 6.5);
            tagRight = tx + sw;
          }
        }
        ctx.font = FONT;
      }
      if (hov >= 0 && !sc.gapOutlier[hov]) {
        const x0 = clampX(X(sc.gapStart[hov]));
        const x1 = clampX(X(sc.gapEnd[hov]));
        ctx.strokeStyle = "rgba(255,255,255,0.7)";
        ctx.lineWidth = 1;
        ctx.strokeRect(x0 + 0.5, y + 0.5, Math.max(1, x1 - x0 - 1), h - 1);
      }
    }
    void m;
  }

  /** "GPU outside app": bursts coloured by place (the app's own muted, elsewhere orange, periodic red) and the
   *  preemption marks under them. */
  private activityPlot(s: OverlayState, X: (t: number) => number): void {
    const sc = s.act;
    const r = sc && s.actRow !== undefined ? s.rows[s.actRow] : undefined;
    if (!sc || !r || r.h <= 0) return;
    const { plot, view } = s;
    const top = plot.y + r.y - s.scrollY;
    if (top + r.h < plot.y || top > plot.y + plot.h) return;
    const ctx = this.ctx;
    const clampX = (x: number) => Math.max(plot.x - 4, Math.min(plot.x + plot.w + 4, x));
    const [i0, i1] = visibleRange(sc.burstIndex, view.start, view.end);
    const by = top + ACTIVITY_BURST_Y[0];
    const bh = ACTIVITY_BURST_Y[1];
    // the app's own bursts first, the others on top (never hidden under a muted mark)
    for (const pass of [0, 1]) {
      let lastX = -Infinity;
      for (let i = i0; i < i1; i++) {
        const b = sc.burstIndex.ids[i];
        const own = sc.burstPlace[b] !== BURST_PLACE.elsewhere;
        if (own !== (pass === 0)) continue;
        let x0 = X(sc.burstStart[b]);
        let x1 = X(sc.burstEnd[b]);
        if (x1 - x0 < 2) {
          const c = (x0 + x1) / 2;
          x0 = c - 1;
          x1 = c + 1;
        }
        if (own && x1 <= lastX + 0.5) continue; // one muted mark per pixel column
        lastX = x1;
        ctx.fillStyle = burstColor(sc, b);
        ctx.fillRect(clampX(x0), by, clampX(x1) - clampX(x0), bh);
      }
    }
    const [p0, p1] = visibleRange(sc.preemptIndex, view.start, view.end);
    ctx.fillStyle = ACTIVITY_COLORS.preempt;
    for (let i = p0; i < p1; i++) {
      const p = sc.preemptIndex.ids[i];
      let x0 = X(sc.preemptStart[p]);
      let x1 = X(sc.preemptEnd[p]);
      if (x1 - x0 < 3) {
        const c = (x0 + x1) / 2;
        x0 = c - 1.5;
        x1 = c + 1.5;
      }
      ctx.fillRect(clampX(x0), top + ACTIVITY_PREEMPT_Y[0], clampX(x1) - clampX(x0), ACTIVITY_PREEMPT_Y[1]);
    }
    const hv = s.hover;
    if (hv && (hv.kind === "burst" || hv.kind === "preempt")) {
      const a = hv.kind === "burst" ? sc.burstStart[hv.id] : sc.preemptStart[hv.id];
      const b = hv.kind === "burst" ? sc.burstEnd[hv.id] : sc.preemptEnd[hv.id];
      const [ly, lh] = hv.kind === "burst" ? ACTIVITY_BURST_Y : ACTIVITY_PREEMPT_Y;
      let x0 = X(a);
      let x1 = X(b);
      if (x1 - x0 < 3) {
        const c = (x0 + x1) / 2;
        x0 = c - 1.5;
        x1 = c + 1.5;
      }
      ctx.strokeStyle = "#ffffff";
      ctx.lineWidth = 1;
      ctx.strokeRect(clampX(x0) - 0.5, top + ly - 0.5, clampX(x1) - clampX(x0) + 1, lh + 1);
    }
    // nothing to show: say why
    const st = sc.stats;
    const msg = st.engineStoredPct <= 0 ? (st.engines.length ? "engine counters not loaded yet" : "no engine counters in this capture") : sc.burstStart.length === 0 && sc.preemptStart.length === 0 ? "no GPU activity outside the app's actions" : "";
    if (msg) {
      ctx.font = FONT_SMALL;
      ctx.fillStyle = C.textDim;
      ctx.fillText(msg, plot.x + 8, top + r.h / 2 + 0.5);
      ctx.font = FONT;
    }
  }

  /** Gutter of the "GPU outside app" row: label + the bursts away from the app's submits. */
  private activityHeader(s: OverlayState, r: Row, top: number): void {
    const sc = s.act;
    if (!sc) return;
    const ctx = this.ctx;
    const mid = top + r.h / 2 + 0.5;
    const st = sc.stats;
    const n = st.burstsElsewhere ? `${st.burstsElsewhere} other` : `${st.bursts}`;
    ctx.font = FONT_SMALL;
    ctx.fillStyle = st.burstsElsewhere ? ACTIVITY_COLORS.elsewhere : C.textDim;
    ctx.textAlign = "right";
    ctx.fillText(n, HEADER_W - 7, mid);
    ctx.textAlign = "left";
    const nw = this.measure(n, true);
    ctx.font = FONT;
    ctx.fillStyle = C.text;
    this.fitText(r.label, 8, mid, HEADER_W - 24 - nw);
  }

  private activityTip(m: TimelineModel, sc: ActivityScene, kind: "burst" | "preempt" | "gap", id: number): TipLine[] {
    const actionName = (a: number) => (a >= 0 && a < m.actions.count ? `${m.data.actionNames[m.actions.nameIdx[a]] ?? `action ${a}`} (#${a})` : `action ${a}`);
    let lines: string[];
    let swatch: string | undefined;
    if (kind === "burst") {
      if (id < 0 || id >= sc.burstStart.length) return [];
      lines = burstTip(sc, id);
      swatch = burstColor(sc, id);
    } else if (kind === "preempt") {
      if (id < 0 || id >= sc.preemptStart.length) return [];
      lines = preemptTip(sc, id, actionName(sc.preemptAction[id]));
      swatch = ACTIVITY_COLORS.preempt;
    } else {
      if (id < 0 || id >= sc.gapStart.length) return [];
      const name = (what: "submit" | "action", x: number) => {
        if (what === "action") return actionName(x);
        const rg = m.ranges;
        return x >= 0 && x < rg.count ? ((m.data.rangeNames ?? [])[rg.nameIdx[x]] ?? `submit ${rg.index[x]}`) : `submit ${x}`;
      };
      lines = gapTip(sc, id, name);
      swatch = sc.gapOutlier[id] ? ACTIVITY_COLORS.outlier : undefined;
    }
    this.ctx.font = FONT;
    const out: TipLine[] = [];
    lines.forEach((t, i) => {
      if (i === 0) out.push({ text: t, title: true, swatch });
      else for (const w of this.wrap(t, ANN_TIP_W, 3)) out.push({ text: w, dim: i === lines.length - 1 && kind === "gap" });
    });
    return out;
  }

  /** Gutter of the annotation row: label + count. */
  private annotationHeader(s: OverlayState, r: Row, top: number): void {
    const sc = s.ann;
    if (!sc) return;
    const ctx = this.ctx;
    const mid = top + Math.min(r.h, 18) / 2 + 0.5;
    const n = String(sc.items.length);
    ctx.font = FONT_SMALL;
    ctx.fillStyle = C.textDim;
    ctx.textAlign = "right";
    ctx.fillText(n, HEADER_W - 7, mid);
    ctx.textAlign = "left";
    const nw = this.measure(n, true);
    ctx.font = FONT;
    ctx.fillStyle = C.text;
    this.fitText(sc.label, 8, mid, HEADER_W - 24 - nw);
  }

  /** Word-wrap text to lines of at most w px (current font), at most maxLines (the last one is cut by fitText). */
  private wrap(text: string, w: number, maxLines: number): string[] {
    const words = text.split(/\s+/).filter(Boolean);
    const out: string[] = [];
    let line = "";
    for (let i = 0; i < words.length; i++) {
      const next = line ? `${line} ${words[i]}` : words[i];
      if (!line || this.ctx.measureText(next).width <= w) {
        line = next;
        continue;
      }
      out.push(line);
      if (out.length === maxLines - 1) {
        line = words.slice(i).join(" ");
        break;
      }
      line = words[i];
    }
    if (line) out.push(line);
    return out.slice(0, maxLines);
  }

  private annotationTip(s: OverlayState, span: number): TipLine[] {
    const sc = s.ann;
    if (!sc || span < 0 || span >= sc.spanItem.length) return [];
    const it = sc.items[sc.spanItem[span]];
    if (!it) return [];
    this.ctx.font = FONT;
    const lines: TipLine[] = this.wrap(it.title, ANN_TIP_W, 2).map((t, i) => ({ text: t, title: true, swatch: i === 0 ? it.color : undefined }));
    if (it.detail) for (const t of this.wrap(it.detail, ANN_TIP_W, 4)) lines.push({ text: t });
    if (it.meta) lines.push({ text: it.meta, dim: true });
    lines.push({ text: "click: open in the Claude panel", dim: true });
    return lines;
  }

  /** "not analysed" labels drawn last frame (hit test of the links). */
  private gapLabels: GapLabel[] = [];

  /** The gap whose "not analysed" label is at (x, y) CSS px, or null. */
  gapLabelAt(x: number, y: number): [number, number] | null {
    for (const g of this.gapLabels) if (x >= g.x0 && x <= g.x1 && y >= g.y0 && y <= g.y1) return g.gap;
    return null;
  }

  /** "not analysed" labels (links when s.gapLinks), the running analysis and the hover cursor line over the
   *  category rows. */
  private categoryPlot(s: OverlayState, X: (t: number) => number): void {
    this.gapLabels = [];
    const sc = s.cats;
    if (!sc.cats.length) return;
    const ctx = this.ctx;
    const { plot } = s;
    const an = s.analysing ?? null;
    const anX0 = an ? Math.max(plot.x, X(an.startNs)) : 0;
    const anX1 = an ? Math.min(plot.x + plot.w, X(an.endNs)) : 0;
    {
      ctx.font = FONT_SMALL;
      ctx.fillStyle = C.coverage;
      sc.cats.forEach((cat, ci) => {
        const r = s.rows[sc.slot0[ci]];
        if (!r || r.h <= 0) return;
        const top = plot.y + r.y - s.scrollY;
        if (top + r.h < plot.y || top > plot.y + plot.h) return;
        const link = !!s.gapLinks && !cat.ownCoverage;
        for (const [a, b] of categoryGaps(sc, ci)) {
          const x0 = Math.max(plot.x, X(a));
          const x1 = Math.min(plot.x + plot.w, X(b));
          if (x1 - x0 <= 90) continue;
          // the running analysis' own label stands there instead
          if (an && anX1 - anX0 > 60 && x0 + 6 >= anX0 - 2 && x0 + 6 <= anX1) continue;
          const text = link ? `${cat.gapLabel} · analyse` : cat.gapLabel;
          const tx = x0 + 6;
          const ty = top + r.h / 2 + 0.5;
          if (!link) {
            ctx.fillText(text, tx, ty);
            continue;
          }
          const w = ctx.measureText(text).width;
          const hov = !!s.hoverGap && s.hoverGap[0] === a && s.hoverGap[1] === b;
          ctx.fillStyle = hov ? C.accent : C.coverage;
          ctx.fillText(text, tx, ty);
          // dotted underline: a link
          for (let x = Math.round(tx); x < tx + w; x += hov ? 1 : 3) ctx.fillRect(x, Math.round(ty + 6), 1, 1);
          ctx.fillStyle = C.coverage;
          this.gapLabels.push({ x0: tx - 3, x1: tx + w + 3, y0: top, y1: top + r.h, gap: [a, b] });
        }
        if (an && anX1 - anX0 > 60) {
          const text = an.label;
          const w = ctx.measureText(text).width + 8;
          const lx = anX0 + 4;
          ctx.fillStyle = "rgba(12,14,18,0.82)";
          ctx.fillRect(lx, top + 1, Math.min(w, anX1 - lx), Math.max(8, r.h - 3));
          ctx.fillStyle = C.accent;
          ctx.save();
          ctx.beginPath();
          ctx.rect(lx, top, Math.max(0, anX1 - lx), r.h);
          ctx.clip();
          ctx.fillText(text, lx + 4, top + r.h / 2 + 0.5);
          ctx.restore();
          ctx.fillStyle = C.coverage;
        }
        // spans drawn from Nsight's bucket averages: a dotted rule under the strip and, where wide, a label with the
        // bucket length (on a dark pill: the strips are bright)
        const ap = sc.data[ci]?.approx;
        if (ap && ap.length >= 3) {
          ctx.save();
          // spans are by start, the coarsest first where lanes of several levels overlap: each pixel once
          let drawnTo = -Infinity;
          for (let k = 0; k + 2 < ap.length; k += 3) {
            const x0 = Math.max(plot.x, X(ap[k]), drawnTo);
            const x1 = Math.min(plot.x + plot.w, X(ap[k + 1]));
            if (x1 <= x0) continue;
            drawnTo = x1;
            ctx.fillStyle = "rgba(12,14,18,0.85)";
            for (let x = Math.ceil(x0); x < x1; x += 4) ctx.fillRect(x, top + r.h - 2, 2, 2);
            if (x1 - x0 > 220) {
              const label = `Nsight avg / ${formatBucketNs(ap[k + 2])}`;
              const w = ctx.measureText(label).width + 8;
              const lx = x1 - 6 - w;
              ctx.fillStyle = "rgba(12,14,18,0.78)";
              ctx.fillRect(lx, top + 1, w, Math.max(8, r.h - 3));
              ctx.fillStyle = "rgba(225,230,240,0.92)";
              ctx.fillText(label, lx + 4, top + r.h / 2 + 0.5);
            }
          }
          ctx.restore();
          ctx.fillStyle = C.coverage;
        }
      });
      ctx.font = FONT;
    }
    const hv = s.hover;
    if (hv && (hv.kind === "category" || hv.kind === "stallBar") && s.mouse) {
      ctx.fillStyle = "rgba(255,255,255,0.35)";
      ctx.fillRect(Math.round(s.mouse.x), plot.y, 1, plot.h);
    }
  }

  /** Selected series of a selectable category: its band outlined in the stacked rows, its presence marked under
   *  an argmax / max summary strip. Buckets of the visible range only. */
  private selectedSeriesPlot(s: OverlayState, X: (t: number) => number, ci: number, si: number): void {
    const sc = s.cats;
    const cat = sc.cats[ci];
    const env = sc.data[ci];
    const mode = s.catModes[ci];
    if (!cat || !env || mode === "hidden" || env.buckets <= 0) return;
    const S = envSeries(env);
    const bd = (env.t1 - env.t0) / env.buckets;
    if (!(bd > 0) || si >= S) return;
    const b0 = Math.max(0, Math.floor((s.view.start - env.t0) / bd));
    const b1 = Math.min(env.buckets, Math.ceil((s.view.end - env.t0) / bd));
    if (b1 <= b0) return;
    const ctx = this.ctx;
    const { plot } = s;
    ctx.save();
    ctx.beginPath();
    ctx.rect(plot.x, plot.y, plot.w, plot.h);
    ctx.clip();
    const means = new Float64Array(S);
    const tops = new Float64Array(S);
    const slots: { row: number; strip: boolean; catRow: number }[] = [{ row: sc.slot0[ci], strip: true, catRow: -1 }];
    if (mode === "expanded") cat.rows.forEach((_, i) => slots.push({ row: sc.slot0[ci] + 1 + i, strip: false, catRow: i }));
    for (const sl of slots) {
      const r = s.rows[sl.row];
      if (!r || r.h <= 0) continue;
      const top = plot.y + r.y - s.scrollY;
      if (top + r.h < plot.y || top > plot.y + plot.h) continue;
      const rowDef = sl.strip ? (cat.summary.kind === "row" ? cat.rows[cat.summary.row] : undefined) : cat.rows[sl.catRow];
      if (sl.strip && !rowDef) {
        // argmax / max strip: white tick under the buckets where the series is present
        ctx.fillStyle = "rgba(255,255,255,0.92)";
        const y = top + r.h * CAT_Y.strip[1] - 1;
        let run = -1;
        for (let b = b0; b <= b1; b++) {
          const v = b < b1 ? envValue(env, S, b, si, 1) : NaN;
          const on = v === v && v > 0;
          if (on && run < 0) run = b;
          if (!on && run >= 0) {
            const xa = X(env.t0 + run * bd);
            ctx.fillRect(xa, y, Math.max(1, X(env.t0 + b * bd) - xa), 2);
            run = -1;
          }
        }
        continue;
      }
      if (!rowDef || rowDef.kind !== "stacked") continue;
      const k = rowDef.series.indexOf(si);
      if (k < 0) continue;
      const yr = sl.strip ? CAT_Y.strip : CAT_Y.stack;
      const yb = top + yr[1] * r.h;
      const hh = (yr[1] - yr[0]) * r.h;
      // runs of buckets where the band is non-empty: top edge left → right, bottom edge back
      let run: [number, number, number][] = [];
      const flush = () => {
        if (!run.length) return;
        ctx.beginPath();
        ctx.moveTo(X(env.t0 + run[0][0] * bd), yb - run[0][2] * hh);
        for (const [b, , hi] of run) {
          ctx.lineTo(X(env.t0 + b * bd), yb - hi * hh);
          ctx.lineTo(X(env.t0 + (b + 1) * bd), yb - hi * hh);
        }
        for (let i = run.length - 1; i >= 0; i--) {
          const [b, lo] = run[i];
          ctx.lineTo(X(env.t0 + (b + 1) * bd), yb - lo * hh);
          ctx.lineTo(X(env.t0 + b * bd), yb - lo * hh);
        }
        ctx.closePath();
        ctx.fillStyle = "rgba(255,255,255,0.30)";
        ctx.fill();
        ctx.strokeStyle = "rgba(255,255,255,0.95)";
        ctx.lineWidth = 1.25;
        ctx.stroke();
        run = [];
      };
      for (let b = b0; b < b1; b++) {
        for (let q = 0; q < S; q++) means[q] = envValue(env, S, b, q, 1);
        stackMeans(means, rowDef.series, rowDef.normalize, rowDef.maxValue, tops);
        const hi = tops[k];
        const lo = k > 0 ? tops[k - 1] : 0;
        if (hi > lo) run.push([b, lo, hi]);
        else flush();
      }
      flush();
    }
    ctx.restore();
  }

  /** Lines of the series present in the bucket at t (largest first): name + value (+ alt value), detail dim. */
  private presentLines(cat: ResolvedCategory, env: CategoryEnvelope, t: number, limit: number, details: boolean): { lines: TipLine[]; total: number; count: number } | null {
    const b = envBucketAt(env, t);
    if (b < 0) return null;
    const S = envSeries(env);
    const present = presentSeries(env, S, b).filter(([si]) => si < cat.series.length);
    const lines: TipLine[] = [];
    let total = 0;
    for (const [, v] of present) total += v;
    for (const [si, v] of present.slice(0, limit)) {
      const sr = cat.series[si];
      const u = sr.unit ? (sr.unit === "%" ? "%" : ` ${sr.unit}`) : "";
      let value = `${formatValue(v)}${u}`;
      if (sr.alt) value += `  ·  ${formatValue(v * sr.alt.factor)} ${sr.alt.unit}`;
      lines.push({ text: sr.name, value, swatch: css(sr.rgb) });
      if (details && sr.detail) lines.push({ text: `   ${sr.detail}`, dim: true });
    }
    if (present.length > limit) lines.push({ text: `+${present.length - limit} more`, dim: true });
    return { lines, total, count: present.length };
  }

  /** Outline a stall bar in every visible bars row of its category. */
  private outlineBar(m: TimelineModel, s: OverlayState, rec: number, color: string, lw: number, X: (t: number) => number): void {
    const b = s.cats.bars;
    if (!b || rec < 0 || rec >= b.count) return;
    const a = b.actionId[rec];
    if (a >= m.actions.count) return;
    let x0 = X(m.actions.start[a]);
    let x1 = X(m.actions.end[a]);
    if (x1 - x0 < 3) {
      const c = (x0 + x1) / 2;
      x0 = c - 1.5;
      x1 = c + 1.5;
    }
    const xa = Math.max(x0, s.plot.x - 4);
    const xb = Math.min(x1, s.plot.x + s.plot.w + 4);
    if (xb < xa) return;
    const ctx = this.ctx;
    ctx.strokeStyle = color;
    ctx.lineWidth = lw;
    s.cats.cats.forEach((c, ci) => {
      if (c.kind !== "actionBars") return;
      const mode = s.catModes[ci];
      const slots = mode === "expanded" ? [0, 1] : mode === "collapsed" ? [0] : [];
      for (const k of slots) {
        const r = s.rows[s.cats.slot0[ci] + k];
        if (!r || r.h <= 0) continue;
        const yr = k === 0 ? CAT_Y.strip : CAT_Y.bars;
        const top = s.plot.y + r.y - s.scrollY + r.h * yr[0];
        ctx.strokeRect(xa - lw / 2, top - lw / 2, xb - xa + lw, r.h * (yr[1] - yr[0]) + lw);
      }
    });
  }

  /** Actions under time t, one line per queue. */
  private actionLines(m: TimelineModel, t: number): TipLine[] {
    const out: TipLine[] = [];
    for (const [q, id] of actionsAt(m, t)) {
      const qn = m.data.queues.find((x) => x.row === q)?.name || `Queue ${q}`;
      out.push({ text: m.data.actionNames[m.actions.nameIdx[id]] ?? `action ${id}`, value: qn, dim: true });
    }
    return out;
  }

  private categoryTip(m: TimelineModel, s: OverlayState, ci: number): TipLine[] {
    // zoomed in, the lanes draw the PM samples themselves (per action: their mean over it)
    const cat = s.cats.cats[ci];
    const t = s.mouseT;
    if (!cat || t === null) return [];
    const env = s.cats.data[ci];
    // drawn from bucket means at t (Nsight's exact aggregate over each bucket): said on the title, the lanes and a note
    const approxNs = env ? approxBucketAt(env.approx, t) : 0;
    const srcTxt = approxNs > 0 ? ` · Nsight average per ${formatBucketNs(approxNs)}` : env?.source ? ` · ${env.source === "action" ? "per action" : "samples"}` : "";
    const lines: TipLine[] = [{ text: cat.name, value: `${formatTime(t, env ? (env.t1 - env.t0) / Math.max(1, env.buckets) : 1000)}${srcTxt}`, title: true }];
    const gap = categoryGaps(s.cats, ci).some(([a, b]) => t >= a && t < b);
    const b = env ? envBucketAt(env, t) : -1;
    const S = env ? envSeries(env) : 0;
    if (gap) lines.push({ text: cat.ownCoverage ? `${cat.gapLabel} (not stored yet)` : cat.gapLabel, dim: true });
    else if (!env) lines.push({ text: "loading…", dim: true });
    else if (b < 0) lines.push({ text: "no data here (outside the fetched range)", dim: true });
    else if (cat.tipPresentOnly && !cat.series.length) lines.push({ text: "no data for this trace (re-run the analysis)", dim: true });
    else if (cat.tipPresentOnly) {
      // sparse series (shaders in flight): only what is present, largest first, after a total line
      const p = this.presentLines(cat, env, t, TIP_PRESENT_MAX, true);
      if (p) {
        const u0 = cat.series[0]?.unit ?? "";
        lines.push({ text: cat.tipTotal, value: `${formatValue(p.total)}${u0 === "%" ? "%" : u0 ? ` ${u0}` : ""}` });
        if (!p.count) lines.push({ text: "nothing resident", dim: true });
        lines.push(...p.lines);
        if (cat.selectable && p.count) lines.push({ text: "click a band: select it", dim: true });
      }
    } else {
      let total = 0;
      for (let i = 0; i < cat.series.length; i++) {
        const v = envValue(env, S, b, i, 1);
        if (v === v && v > 0) total += v;
      }
      // a stack sorts largest first; a share of the stack only when it is drawn normalised (never a bare % of an
      // absolute stack such as stall cycles per µs)
      const stacked = cat.kind === "stacked";
      const shares = stacked && cat.rows.some((r) => r.kind === "stacked" && r.normalize);
      const items = cat.series.map((sr, i) => {
        const mean = envValue(env, S, b, i, 1);
        const lo = envValue(env, S, b, i, 0);
        const hi = envValue(env, S, b, i, 2);
        let value = "–";
        const approx = approxNs > 0 && laneFromBuckets(env, i);
        if (mean === mean) {
          const u = sr.unit ? (sr.unit === "%" ? "%" : ` ${sr.unit}`) : "";
          value = `${approx ? "≈ " : ""}${formatValue(mean)}${u}`;
          if (shares && total > 0) value += `  ${((Math.max(0, mean) * 100) / total).toFixed(1)}% of stack`;
          else if (!approx && lo === lo && hi === hi && hi - lo > Math.abs(mean) * 0.02) value += `  [${formatValue(lo)}–${formatValue(hi)}]`;
          if (sr.ipc) value += `  ·  ${ipcText(mean * sr.ipc.perValue)} / ${ipcText(sr.ipc.peak)} IPC`;
        } else if (sr.ipc) value += `  ·  max ${ipcText(sr.ipc.peak)} IPC`;
        return { line: { text: sr.name, value, swatch: css(sr.rgb) } as TipLine, mean };
      });
      // stacks read best sorted (largest first); lane categories keep their lane order
      if (stacked) items.sort((x, y) => (y.mean === y.mean ? y.mean : -1) - (x.mean === x.mean ? x.mean : -1));
      for (const it of items) lines.push(it.line);
      if (approxNs > 0) lines.push({ text: bucketNote(approxNs), dim: true });
      else if (env.source) lines.push({ text: SAMPLES_NOTE, dim: true });
      if (cat.series.some((sr) => sr.ipc)) lines.push({ text: IPC_NOTE, dim: true });
      // the series present at that time in another (visible) category, e.g. the shaders resident during a stall
      const ri = cat.residentsFrom ? s.cats.cats.findIndex((c) => c.id === cat.residentsFrom) : -1;
      const renv = ri >= 0 && s.catModes[ri] !== "hidden" ? s.cats.data[ri] : null;
      if (ri >= 0 && renv) {
        const p = this.presentLines(s.cats.cats[ri], renv, t, TIP_RESIDENTS_MAX, false);
        if (p && p.count) {
          lines.push({ text: `${s.cats.cats[ri].name} (${p.count})`, value: `${formatValue(p.total)}% in use`, dim: true });
          lines.push(...p.lines);
        }
      }
      if (cat.metricSeries) lines.push({ text: "click a lane: chart it in Selected range statistics", dim: true });
    }
    lines.push(...this.actionLines(m, t));
    return lines;
  }

  private barTip(m: TimelineModel, s: OverlayState, rec: number): TipLine[] {
    const b = s.cats.bars;
    if (!b || rec < 0 || rec >= b.count) return [];
    const a = b.actionId[rec];
    const lines: TipLine[] = [];
    const label = a < m.actions.count ? (m.data.actionNames[m.actions.nameIdx[a]] ?? `action ${a}`) : `action ${a}`;
    lines.push({ text: label, value: `#${a}`, title: true });
    if (a < m.actions.count) {
      const pl = m.data.passLabels.get(m.actions.passKey[a]);
      lines.push({ text: pl ?? "", value: formatDuration(m.actions.end[a] - m.actions.start[a]), dim: true });
    }
    lines.push({ text: "Shader-profiler samples", value: b.samples[rec].toLocaleString() });
    for (const st of topStalls(b, rec, 5)) {
      const c = b.rgb[st.type];
      lines.push({ text: b.names[st.type], value: `${st.pct.toFixed(1)}% of samples`, swatch: css(c) });
    }
    if (b.samples[rec] < LOW_SAMPLES) lines.push({ text: `low confidence: under ${LOW_SAMPLES} samples`, dim: true });
    if (b.flags[rec] & BAR_MIXED) lines.push({ text: "mixed: pipeline unknown, every shader with samples kept", dim: true });
    return lines;
  }

  /** Tooltip box for structured lines (swatch, text, right-aligned value). */
  private drawTip(lines: TipLine[], s: OverlayState): void {
    const ms = s.mouse;
    if (!ms) return;
    const ctx = this.ctx;
    ctx.font = FONT;
    let tw = 0;
    let vw = 0;
    for (const l of lines) {
      tw = Math.max(tw, this.measure(l.text) + (l.swatch ? 14 : 0));
      if (l.value) vw = Math.max(vw, this.measure(l.value));
    }
    const w = Math.min(tw + (vw ? vw + 24 : 0) + 16, 620);
    const lh = 16;
    const h = lines.length * lh + 8;
    let x = ms.x + 14;
    let y = ms.y + 16;
    if (x + w > s.cssW - 4) x = ms.x - w - 10;
    if (y + h > s.cssH - 4) y = ms.y - h - 10;
    x = Math.max(4, x);
    y = Math.max(4, y);
    ctx.fillStyle = "rgba(24,27,34,0.96)";
    ctx.fillRect(x, y, w, h);
    ctx.strokeStyle = "rgba(255,255,255,0.18)";
    ctx.lineWidth = 1;
    ctx.strokeRect(x + 0.5, y + 0.5, w - 1, h - 1);
    lines.forEach((l, i) => {
      const cy = y + 4 + lh / 2 + i * lh;
      let tx = x + 8;
      if (l.swatch) {
        ctx.fillStyle = l.swatch;
        ctx.fillRect(tx, cy - 4, 9, 9);
        tx += 14;
      }
      ctx.fillStyle = l.title ? "#eef1f6" : l.dim ? C.textDim : C.text;
      this.fitText(l.text, tx, cy, x + w - 8 - (l.value ? vw + 16 : 0) - tx);
      if (l.value) {
        ctx.fillStyle = l.title || l.dim ? C.textDim : "#eef1f6";
        ctx.textAlign = "right";
        ctx.fillText(l.value, x + w - 8, cy);
        ctx.textAlign = "left";
      }
    });
  }

  private spanLabels(
    idx: SpanIndex,
    view: View,
    scale: number,
    plot: PlotRect,
    y: number,
    small: boolean,
    textOf: (id: number) => string,
  ): void {
    const minPx = 30;
    if (idx.maxDur * scale < minPx) return;
    const minDur = minPx / scale;
    const [i0, i1] = visibleRange(idx, view.start, view.end);
    const right = plot.x + plot.w;
    for (let b = Math.floor(i0 / SPAN_BLOCK); b * SPAN_BLOCK < i1; b++) {
      if (idx.blockMaxDur[b] < minDur) continue;
      const end = Math.min(i1, (b + 1) * SPAN_BLOCK);
      for (let i = Math.max(i0, b * SPAN_BLOCK); i < end; i++) {
        const s0 = idx.start[i];
        const e0 = idx.end[i];
        if (e0 - s0 < minDur) continue;
        const x0 = Math.max(plot.x, plot.x + (s0 - view.start) * scale);
        const x1 = Math.min(right, plot.x + (e0 - view.start) * scale);
        if (x1 - x0 < minPx) continue;
        const text = textOf(idx.ids[i]);
        this.fitText(text, x0 + 4, y, x1 - x0 - 8, small);
      }
    }
  }

  private frameLines(m: TimelineModel, view: View, scale: number, plot: PlotRect): void {
    const [f0, f1] = visibleFrames(m, view.start, view.end);
    if (f1 <= f0) return;
    const step = frameStep(m, f0, f1, scale);
    const ctx = this.ctx;
    ctx.save();
    ctx.strokeStyle = C.frameLine;
    ctx.lineWidth = 1;
    ctx.setLineDash([3, 4]);
    ctx.beginPath();
    const line = (t: number) => {
      const x = Math.round(plot.x + (t - view.start) * scale) + 0.5;
      if (x < plot.x || x > plot.x + plot.w) return;
      ctx.moveTo(x, plot.y);
      ctx.lineTo(x, plot.y + plot.h);
    };
    for (let i = f0; i < f1; i++) if (m.frameNumber[i] % step === 0) line(m.frameStart[i]);
    // closing edge of the last frame (or of a frame followed by a gap)
    for (let i = f0; i < f1; i++) if (i + 1 >= m.frameStart.length || m.frameStart[i + 1] > m.frameEnd[i]) line(m.frameEnd[i]);
    ctx.stroke();
    ctx.restore();
  }

  private frameLabels(m: TimelineModel, view: View, scale: number, plot: PlotRect, y: number): void {
    const [f0, f1] = visibleFrames(m, view.start, view.end);
    if (f1 <= f0) return;
    const ctx = this.ctx;
    ctx.font = FONT_SMALL;
    ctx.fillStyle = C.text;
    const step = frameStep(m, f0, f1, scale);
    for (let i = f0; i < f1; i++) {
      const n = m.frameNumber[i];
      if (n % step !== 0) continue;
      const x0 = Math.max(plot.x, plot.x + (m.frameStart[i] - view.start) * scale);
      const avail = step === 1 ? Math.min(plot.x + plot.w, plot.x + (m.frameEnd[i] - view.start) * scale) - x0 - 6 : 60;
      this.fitText(String(n), x0 + 3, y, avail, true);
    }
    ctx.font = FONT;
  }

  private outlineAction(m: TimelineModel, s: OverlayState, id: number, color: string, lw: number, X: (t: number) => number): void {
    const a = m.actions;
    if (id < 0 || id >= a.count) return;
    const row = m.actionsRowOf.get(a.queueRow[id]);
    if (row === undefined) return;
    const r = s.rows[row];
    const top = s.plot.y + r.y - s.scrollY + r.h * 0.1;
    const h = r.h * 0.8;
    let x0 = X(a.start[id]);
    let x1 = X(a.end[id]);
    if (x1 - x0 < 3) {
      const c = (x0 + x1) / 2;
      x0 = c - 1.5;
      x1 = c + 1.5;
    }
    const ctx = this.ctx;
    ctx.strokeStyle = color;
    ctx.lineWidth = lw;
    ctx.strokeRect(Math.max(x0, s.plot.x - 4) - lw / 2, top - lw / 2, Math.min(x1, s.plot.x + s.plot.w + 4) - Math.max(x0, s.plot.x - 4) + lw, h + lw);
  }

  private outlineRange(m: TimelineModel, s: OverlayState, id: number, color: string, lw: number, X: (t: number) => number): void {
    const ri = rangeRow(m, id);
    const r = ri >= 0 ? s.rows[ri] : undefined;
    if (!r || r.h <= 0) return;
    const top = s.plot.y + r.y - s.scrollY + r.h * RANGE_Y[0];
    const h = r.h * (RANGE_Y[1] - RANGE_Y[0]);
    let x0 = X(m.ranges.start[id]);
    let x1 = X(m.ranges.end[id]);
    if (x1 - x0 < 3) {
      const c = (x0 + x1) / 2;
      x0 = c - 1.5;
      x1 = c + 1.5;
    }
    const a = Math.max(x0, s.plot.x - 4);
    const b = Math.min(x1, s.plot.x + s.plot.w + 4);
    if (b < a) return;
    const ctx = this.ctx;
    ctx.strokeStyle = color;
    ctx.lineWidth = lw;
    ctx.strokeRect(a - lw / 2, top - lw / 2, b - a + lw, h + lw);
  }

  private tooltip(m: TimelineModel, s: OverlayState): void {
    const hv = s.hover;
    const ms = s.mouse;
    if (!hv || !ms) return;
    if (hv.kind === "category" || hv.kind === "stallBar") {
      const tl = hv.kind === "category" ? this.categoryTip(m, s, hv.id) : this.barTip(m, s, hv.id);
      if (tl.length) this.drawTip(tl, s);
      return;
    }
    if (hv.kind === "annotation") {
      const tl = this.annotationTip(s, hv.id);
      if (tl.length) this.drawTip(tl, s);
      return;
    }
    if ((hv.kind === "burst" || hv.kind === "preempt" || hv.kind === "gap") && s.act) {
      const tl = this.activityTip(m, s.act, hv.kind, hv.id);
      if (tl.length) this.drawTip(tl, s);
      return;
    }
    const lines: string[] = [];
    if (hv.kind === "action") {
      const a = m.actions;
      const id = hv.id;
      lines.push(m.data.actionNames[a.nameIdx[id]] ?? `action ${id}`);
      const pl = m.data.passLabels.get(a.passKey[id]);
      if (pl) lines.push(pl);
      const note = m.data.passLabelNotes?.get(a.passKey[id]);
      if (note) lines.push(note);
      const fr = a.frame[id];
      lines.push(`${formatDuration(a.end[id] - a.start[id])}${fr !== NO_FRAME ? `  ·  frame ${fr}` : ""}  ·  #${id}`);
    } else if (hv.kind === "range") {
      const rg = m.ranges;
      const id = hv.id;
      if (id < 0 || id >= rg.count) return;
      const k = rg.kind[id];
      const kind = RANGE_KIND_LABEL[k] ?? "Range";
      lines.push((m.data.rangeNames ?? [])[rg.nameIdx[id]] ?? `${kind} ${rg.index[id]}`);
      // objects carry a debug name or are raw handles; submits and barriers are API calls (no object name)
      const isObject = k === RK.pipeline || k === RK.commandBuffer;
      lines.push(isObject ? `${kind}  ·  ${rg.named[id] ? "debug name" : "unnamed handle"}` : kind);
      const fr = rg.frame[id];
      lines.push(`${formatDuration(rg.end[id] - rg.start[id])}${fr !== NO_FRAME ? `  ·  frame ${fr}` : ""}  ·  #${rg.index[id]}`);
    } else if (hv.kind === "marker") {
      const mk = m.data.markers[hv.id];
      if (!mk) return;
      lines.push(mk.name);
      lines.push(`${formatDuration(mk.endNs - mk.startNs)}${mk.frame !== null ? `  ·  frame ${mk.frame}` : ""}`);
    } else if (hv.kind === "frame") {
      lines.push(`Frame ${m.frameNumber[hv.id]}`);
      lines.push(formatDuration(m.frameEnd[hv.id] - m.frameStart[hv.id]));
    } else {
      const c = m.contexts[hv.id];
      if (!c) return;
      lines.push(`${c.name}${c.target ? " (target)" : " — interference"}`);
      lines.push(formatDuration(c.end - c.start));
    }
    const ctx = this.ctx;
    ctx.font = FONT;
    let w = 0;
    for (const l of lines) w = Math.max(w, ctx.measureText(l).width);
    w = Math.min(w + 16, 520);
    const lh = 16;
    const h = lines.length * lh + 8;
    let x = ms.x + 14;
    let y = ms.y + 16;
    if (x + w > s.cssW - 4) x = ms.x - w - 10;
    if (y + h > s.cssH - 4) y = ms.y - h - 10;
    x = Math.max(4, x);
    y = Math.max(4, y);
    ctx.fillStyle = "rgba(24,27,34,0.96)";
    ctx.fillRect(x, y, w, h);
    ctx.strokeStyle = "rgba(255,255,255,0.18)";
    ctx.lineWidth = 1;
    ctx.strokeRect(x + 0.5, y + 0.5, w - 1, h - 1);
    lines.forEach((l, i) => {
      ctx.fillStyle = i === 0 ? "#eef1f6" : C.textDim;
      this.fitText(l, x + 8, y + 4 + lh / 2 + i * lh, w - 16);
    });
  }
}

/** Label spacing from the longest label we may draw at this zoom. */
function tickSpacing(view: View, width: number): number {
  const sample = generateTicks(view.start, view.end, width, 110);
  const longest = Math.max(formatTick(view.start, sample).length, formatTick(view.end, sample).length);
  return Math.max(90, longest * 6.5 + 24);
}

function shadeRange(ctx: CanvasRenderingContext2D, x0: number, x1: number, plot: PlotRect, fill: string, edge: string, dashed: boolean): void {
  const a = Math.max(plot.x - 2, Math.min(x0, x1));
  const b = Math.min(plot.x + plot.w + 2, Math.max(x0, x1));
  if (b < plot.x || a > plot.x + plot.w) return;
  ctx.fillStyle = fill;
  ctx.fillRect(a, plot.y, Math.max(1, b - a), plot.h);
  ctx.strokeStyle = edge;
  ctx.lineWidth = 1;
  if (dashed) ctx.setLineDash([4, 3]);
  ctx.beginPath();
  ctx.moveTo(Math.round(a) + 0.5, plot.y);
  ctx.lineTo(Math.round(a) + 0.5, plot.y + plot.h);
  ctx.moveTo(Math.round(b) - 0.5, plot.y);
  ctx.lineTo(Math.round(b) - 0.5, plot.y + plot.h);
  ctx.stroke();
  if (dashed) ctx.setLineDash([]);
}

/** Zoomed-in lane values come from the PM samples: labelled as such (docs/ALL_METRICS.md "Nsight-exact values"). */
export const SAMPLES_NOTE = "PM samples (sample-defined); Nsight's exact per-pass values: Pass stats";
