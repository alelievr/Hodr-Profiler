// Public interface of the timeline. The app shell (src/App.tsx, src/panels) uses only this file and
// `TimelineView` from ./TimelineView.tsx. Internals are free to change.

import type { ContextRange, Frame, Marker, MetricKey, Queue, SeriesEnvelope } from "../api/types";
import type { ActivityScene } from "./activity.ts";

export type { ActivityScene } from "./activity.ts";

/** Everything the timeline draws for one trace. Built once per trace by the shell, then mutated never. */
export interface TimelineData {
  durationNs: number;
  /** Packed actions (src/api/types.ts ACTION_RECORD_BYTES layout), sorted by id = trace order. */
  actions: ArrayBuffer;
  actionNames: string[];
  frames: Frame[];
  queues: Queue[];
  markers: Marker[];
  contexts: ContextRange[];
  /** Metrics invalid after this time (greyed); null = all covered. */
  metricCoverageEndNs: number | null;
  /** Labels per pass key, for tooltips. */
  passLabels: Map<number, string>;
  /** Pass labels that name the pass's shaders: a short note per pass key on where the names come from (tooltips). */
  passLabelNotes?: Map<number, string>;
  /** Packed queue ranges (src/api/types.ts RANGE_RECORD_BYTES layout): submits, command buffers,
   *  pipelines, barriers, sync events, in id order. Empty buffer when the trace has none. */
  ranges: ArrayBuffer;
  rangeNames: string[];
}

/** Which per-queue sub-rows are visible (user toggles; markers and actions are always shown). */
export interface RowVisibility {
  submits: boolean;
  commandBuffers: boolean;
  pipelines: boolean;
  barriers: boolean;
}

/** One metric lane under the actions. The shell fetches envelopes for the visible range and pushes them in. */
export interface MetricLane {
  key: MetricKey;
  name: string;
  /** Upper bound of the axis (e.g. 100 for percentages). */
  maxValue: number;
  envelope: SeriesEnvelope | null;
}

export interface ViewRange {
  startNs: number;
  endNs: number;
}

export interface TimelineSelection {
  /** Selected action id, or null. */
  actionId: number | null;
  /** Pass of the selected action; highlighted in every frame. */
  passKey: number | null;
}

export interface TimelineProps {
  data: TimelineData | null;
  lanes: MetricLane[];
  selection: TimelineSelection;
  /** The selected time range (precise, or the selected frames' span), drawn as the selection band; null = none. */
  timeRange: ViewRange | null;
  /** Click on an action (or empty space → null). */
  onSelectAction: (actionId: number | null) => void;
  /** Click on a frame in the frames row: that whole frame ([n, n]); Escape: null. */
  onSelectFrameRange: (range: [number, number] | null) => void;
  /** Drag on the plot: the exact range under the cursor. Double-click on a timed item (debug marker / queue range,
   *  action, frame, annotation span): its exact span. Escape: null. */
  onSelectTimeRange: (range: ViewRange | null) => void;
  /** Visible range changed (throttled by the timeline to ≤ 10 Hz); the shell refetches lane envelopes. */
  onViewChange: (view: ViewRange) => void;
  /** Hover over an action, for the shell's status bar; null when leaving. */
  onHoverAction?: (actionId: number | null) => void;
  /** Visible per-queue sub-rows; default: pipelines and submits on, the others off. */
  rows?: RowVisibility;
  /** Highlighted queue range id (e.g. the pipeline or barrier of the selected API call), or null. */
  highlightRangeId?: number | null;
  /** Click on a queue range (pipeline, barrier, submit…), or null on empty space in a range row. */
  onSelectRange?: (rangeId: number | null) => void;

  // ---- SM breakdown categories (feature 3, docs/FEATURE3_PASS_BREAKDOWN.md "Timeline categories") ----
  /** Category groups drawn under the queue rows (above the metric lanes), in this order. Default: none.
   *  Changing the definitions re-lays out the rows; keep the array identity stable between renders. */
  categories?: CategoryDef[];
  /** Mode per category id; ids missing here use `CategoryDef.defaultMode` (default "collapsed").
   *  Compared by value: a fresh object with the same modes costs nothing. */
  categoryModes?: Record<CategoryId, CategoryMode>;
  /** The user clicked a category header in the left gutter (collapsed ↔ expanded). The timeline applies the new
   *  mode immediately (optimistic); the shell should persist it and pass it back through `categoryModes`. */
  onCategoryModeChange?: (id: CategoryId, mode: CategoryMode) => void;
  /** Envelope per category id for (about) the visible range; null/missing = not loaded yet ("loading…").
   *  Fetch it in `onViewChange` like `MetricLane.envelope`. Only entries whose object identity changed are
   *  re-uploaded, so keep unchanged entries identical. Without React, push with
   *  `TimelineRenderer.setCategoryData(id, env)` (from `onRenderer`). Not used by "actionBars" categories. */
  categoryData?: Record<CategoryId, CategoryEnvelope | null>;
  /** Per-action stall-sample bars (get_action_stall_bars), for "actionBars" categories. Uploaded once per
   *  object identity; pass the same object until the trace or the analysis changes. */
  actionStallBars?: ActionStallBars | null;
  /** Time windows that were analysed. Category rows are greyed with a "not analysed" label outside them.
   *  null/undefined = everything analysed; [] = nothing analysed. */
  analysedWindows?: ViewRange[] | null;
  /** Per category id: its own analysed windows instead of `analysedWindows` (e.g. "Shaders in flight", read over
   *  [0, occupancyEndNs) only). Compared by value. */
  categoryWindows?: Record<CategoryId, ViewRange[]> | null;
  /** Click on a "not analysed" label: the gap's span (the shell clips it to the view and starts the analysis). With
   *  it, the labels are links (pointer cursor; tooltip from `TimelineRenderer.setAnalyseTip`). */
  onAnalyseGap?: (gap: ViewRange) => void;
  /** Hover over a "not analysed" label (null when leaving it): the shell answers with setAnalyseTip (cost estimate). */
  onHoverAnalyseGap?: (gap: ViewRange | null) => void;

  // ---- annotations (e.g. agent insights): one row under the queue rows, above the categories ----
  /** Annotation row. null/undefined = no row at all; an object with no items keeps the row's slot at height 0
   *  (pass an object for the whole life of a trace so insights arriving later only re-lay out the rows).
   *  Identity-compared: keep the object identical while nothing changed. */
  annotations?: TimelineAnnotations | null;
  /** Annotation drawn as selected (outlined), by `TimelineAnnotation.id`. */
  selectedAnnotation?: number | null;
  /** Click on an annotation span (null = empty space in the annotation row). */
  onSelectAnnotation?: (id: number | null) => void;
  /** Metric name to highlight: lanes and category rows showing it get an accent mark in the gutter and a tint
   *  over the plot (matched against lane names, category series keys / names and stall-bar type names). */
  highlightMetric?: string | null;
  /** Selected series of a `selectable` category (e.g. a shader of "Shaders in flight"), by series key: its band is
   *  outlined in the stacked rows and its presence is marked under the summary strip. null = none. */
  selectedSeries?: { category: CategoryId; key: string } | null;
  /** Click on a `selectable` category: the series under the cursor (stacked band, or the strip's dominant series),
   *  or null on empty space in it. */
  onSelectCategorySeries?: (category: CategoryId, key: string | null) => void;
  /** Metric charted elsewhere (the stats panel): the rows showing it get an accent bar in the gutter.
   *  Compared by value. null = none. */
  activeMetric?: ActiveMetric | null;
  /** Click on a metric row (its gutter label or its plot): a metric lane, or a lane of a `metricSeries` category. */
  onSelectMetric?: (target: MetricRowTarget) => void;
  /** GPU idle gaps (hatched on the queues' action rows, outliers outlined) and the "GPU outside app" row under the
   *  queues (`buildActivityScene` of get_gpu_activity). Identity-compared; null = no row, no hatching. */
  activity?: ActivityScene | null;
}

/** The metric shown as active: legacy lanes match `laneKey`, `metricSeries` categories match `seriesKey`. */
export interface ActiveMetric {
  laneKey: MetricKey | null;
  seriesKey: string | null;
}

/** A clicked metric row. */
export type MetricRowTarget = { kind: "lane"; key: MetricKey } | { kind: "series"; category: CategoryId; key: string };

/** One annotation: a coloured mark per time span, a tooltip and a click target. */
export interface TimelineAnnotation {
  /** Stable id reported by `onSelectAnnotation`. */
  id: number;
  /** Flat [t0, t1, t0, t1, …] spans in ns (any order). Zero-length spans are drawn as 3 px ticks. */
  spans: ArrayLike<number>;
  /** CSS colour "#rrggbb". */
  color: string;
  /** Tooltip title. */
  title: string;
  /** Tooltip body (wrapped, up to 4 lines). */
  detail?: string;
  /** Tooltip footer line, dim (e.g. "high · memory latency"). */
  meta?: string;
}

export interface TimelineAnnotations {
  /** Gutter label, e.g. "Insights". */
  label: string;
  items: TimelineAnnotation[];
}

// ------------------------------------------------------------------------------------- breakdown categories

/** Category id, e.g. "pipes" | "stalls" | "samples" | "memory" | "divergence" | "occupancy" (free-form, unique). */
export type CategoryId = string;

/** hidden = no rows; collapsed = one summary strip (18 px); expanded = the summary strip plus every lane row. */
export type CategoryMode = "hidden" | "collapsed" | "expanded";

/**
 * Default expanded layout of a category:
 * - "lanes": one lane per series (min–max band + mean line per bucket);
 * - "stacked": one lane with all series stacked (normalised to 100 % per bucket when `normalize`);
 * - "actionBars": one stacked 100 % bar per analysed action, from `TimelineProps.actionStallBars` (no series,
 *   no envelope). Collapsed = the same bars at strip height.
 * `CategoryDef.rows` overrides the layout of "lanes" / "stacked" categories (mixed categories such as Memory).
 */
export type CategoryKind = "lanes" | "stacked" | "actionBars";

/** One series (= one metric) of a category. Its index in `CategoryDef.series` is its lane index in the envelope. */
export interface CategorySeries {
  /** Stable key (e.g. the metric display name or "metricIndex:subIndex"); not shown. */
  key: string;
  /** Shown in the gutter and tooltip. */
  name: string;
  /** Unit shown after values ("%", "warps", "GB/s", "threads", "cycles"…); "" = none. */
  unit: string;
  /** Axis maximum of its lane (e.g. 100 for %, 32 for threads per warp). Also scales heat strips. */
  maxValue: number;
  /** CSS colour "#rrggbb" (e.g. Nsight's stall colour); default: a palette colour by index. */
  color?: string;
  /** Dim second tooltip line (e.g. the full metric name and the shader stage). */
  detail?: string;
  /** Second value in the tooltip: value × factor in `unit` (e.g. % of warp slots → warps per SM). */
  alt?: { factor: number; unit: string };
  /** Issue / math pipe lanes with a measured peak: value × `perValue` = warp instructions per cycle per SM, of at most
   *  `peak` (tools/mem-calibration group "pipes"). */
  ipc?: { perValue: number; peak: number };
}

/** One expanded lane row of a category (override of the default layout given by `CategoryDef.kind`). */
export interface CategoryRow {
  /** "lines": each series as band + mean line, overlaid on one axis; "stacked": series stacked bottom-up. */
  kind: "lines" | "stacked";
  /** Gutter label. */
  name: string;
  /** Indices into `CategoryDef.series`; for "stacked" the first one is at the bottom. */
  series: number[];
  /** "stacked" only: normalise each bucket to 100 % of the stack. Default: `CategoryDef.normalize`. */
  normalize?: boolean;
  /** Axis maximum. Default: "lines" → max of the series' maxValue; "stacked" → sum of them (or 100 % when normalised). */
  maxValue?: number;
  /** Unit of the axis label. Default: the first series' unit ("%" when normalised). */
  unit?: string;
}

/** What the collapsed strip shows. Default: "argmax" over all series (actionBars: the bars). */
export type CategorySummary =
  /** Each bucket coloured by the series with the highest mean / maxValue (or highest share when normalised); brightness = that
   *  value, or the sum of the series' means / `totalMax` when given (e.g. the dominant shader, brighter with total occupancy). */
  | { kind: "argmax"; series?: number[]; totalMax?: number }
  /** Each bucket coloured on a heat ramp by the highest mean / maxValue among `series` (default all). */
  | { kind: "max"; series?: number[] }
  /** Expanded row `row` (index into the resolved rows), drawn at strip height (e.g. Divergence, Occupancy). */
  | { kind: "row"; row: number };

export interface CategoryDef {
  id: CategoryId;
  /** Header text in the gutter, e.g. "SM pipes". */
  name: string;
  kind: CategoryKind;
  /** Series in envelope lane order ([] for "actionBars"). */
  series: CategorySeries[];
  /** "stacked": normalise the stack to 100 % per bucket (e.g. warp stalls). Default false. */
  normalize?: boolean;
  /** Expanded rows; default from `kind`: "lanes" → one "lines" row per series, "stacked" → one "stacked" row. */
  rows?: CategoryRow[];
  /** Collapsed strip; see CategorySummary. */
  summary?: CategorySummary;
  /** Mode when `categoryModes` has no entry for this id. Default "collapsed". */
  defaultMode?: CategoryMode;
  /** Clicks select a series (`TimelineProps.onSelectCategorySeries`). Default false. */
  selectable?: boolean;
  /** Each series is a metric: a click on one of its rows reports it (`TimelineProps.onSelectMetric`) and the row of
   *  `TimelineProps.activeMetric` is marked. Default false. */
  metricSeries?: boolean;
  /** Tooltip lists only the series present in the bucket (mean > 0), largest first, with a total line (categories
   *  with many sparse series, e.g. "Shaders in flight"). Default false: every series in lane order (stacks sorted). */
  tipPresentOnly?: boolean;
  /** Tooltip label of the total line of `tipPresentOnly` (default "Total"). */
  tipTotal?: string;
  /** This category's tooltip also lists the top present series of category `residentsFrom` at the hovered time,
   *  when that category's envelope is loaded (e.g. warp stalls → the shaders in flight then). */
  residentsFrom?: CategoryId;
  /** Set for categories whose data is loaded per time span (all-metrics views): instead of the "not analysed" gaps,
   *  the parts of the envelope range outside `CategoryEnvelope.loaded` are greyed with this label (e.g. "loading…").
   *  Default: unset (greyed outside `TimelineProps.analysedWindows`). */
  gapLabel?: string;
}

/**
 * Multi-series envelope of one category over [t0, t1), `buckets` equal buckets (bucket i starts at
 * t0 + i·(t1 − t0)/buckets). `data` = get_category_lanes' packed buffer: for bucket b, series s,
 * data[(b·S + s)·3 + 0 | 1 | 2] = min | mean | max, with S = CategoryDef.series.length. NaN = no data (bucket
 * outside the analysed window, or no sample). Uploaded as is (no CPU repacking); fetch ~2 buckets per device px.
 */
export interface CategoryEnvelope {
  t0: number;
  t1: number;
  buckets: number;
  data: Float32Array;
  /** Shown in the strip's gutter and tooltip ("per action" / "samples"); optional. */
  source?: "action" | "samples";
  /** Categories with `gapLabel`: flat [t0, t1, t0, t1, …] spans of [t0, t1) where the data is stored (sorted); the
   *  rest is greyed as not loaded. Missing = all stored. */
  loaded?: ArrayLike<number>;
  /** Flat [t0, t1, bucketNs, …] spans (sorted) where at least one lane is drawn from bucket means (Nsight's exact
   *  aggregate over buckets of bucketNs) instead of samples: the tooltip says so. Missing = none. */
  approx?: ArrayLike<number>;
  /** Per series: bit 0 = some values from samples, bit 1 = some from bucket means (a lane with both is mixed). */
  laneSources?: ArrayLike<number>;
  /** PM samples in [t0, t1) (the shell fetches samples rather than buckets when few). */
  samplesInRange?: number;
}

/**
 * get_action_stall_bars, without its header. Records are packed back to back, little-endian:
 * u32 actionId, u32 total samples, u8 flags (bit 0 = mixed: pipeline unknown, every shader kept), u8 pad (0), then
 * `typeCount` × u16 per-mille share of each stall type (stall_reason_types order). Record size 10 + 2·typeCount
 * (model::stall_bar_record_bytes; 44 for 17 types).
 * Bars with < 200 samples or the mixed flag are hatched (low confidence).
 */
export interface ActionStallBars {
  /** The records (a view may start after the header: byteOffset is honoured). */
  records: Uint8Array;
  typeCount: number;
  /** Stall type names (`name`), typeCount entries. */
  typeNames: string[];
  /** CSS colours "#rrggbb" from Nsight's `color_rgba`, typeCount entries. */
  typeColors: string[];
}
