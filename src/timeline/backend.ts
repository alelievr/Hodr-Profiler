// Interface shared by the WebGPU and Canvas2D scene backends. The overlay (text, axis, selection, tooltip)
// is drawn separately by overlay.ts on its own canvas, for both backends.

import type { Row, TimelineModel } from "./model.ts";
import type { LaneInput } from "./instances.ts";
import type { View } from "./view.ts";
import type { CategoryMode, RowVisibility } from "./types.ts";
import type { CategoryScene } from "./categories.ts";

export interface PlotRect {
  /** CSS px within the canvas. */
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface FrameParams {
  view: View;
  plot: PlotRect;
  /** Canvas size, CSS px. */
  cssW: number;
  cssH: number;
  dpr: number;
  /** Vertical scroll, CSS px. */
  scrollY: number;
  /** All rows (static + lanes); identity changes when the layout changes. */
  rows: Row[];
  highlightPass: number | null;
  selectedAction: number | null;
  /** Highlighted range id and its row slot (-1 = none): the row is dimmed except that range. */
  highlightRange: number | null;
  highlightRangeRow: number;
  /** Which range sub-rows are on (hidden rows also have h = 0 in `rows`). */
  rowVisibility: RowVisibility;
  /** Mode per category index (hidden / collapsed rows also have h = 0 in `rows`). */
  catModes: CategoryMode[];
}

/** What changed in the category scene since the last call. */
export interface CategoryChange {
  /** Definitions / row slots / stall types changed: re-plan draws (no action re-upload). */
  layout?: boolean;
  /** Category indices whose envelope changed: re-upload that envelope only. */
  data?: number[];
  /** The stall-bar records changed (implies a re-plan). */
  bars?: boolean;
  /** Analysed windows changed: rebuild the veils. */
  gaps?: boolean;
}

export interface SceneBackend {
  readonly kind: "webgpu" | "canvas2d";
  setModel(model: TimelineModel | null): void;
  setLanes(lanes: LaneInput[]): void;
  /** Category definitions, envelopes, stall bars and analysed gaps (the scene object is shared, not copied). */
  setCategories(scene: CategoryScene, change: CategoryChange): void;
  /** Canvas backing size, device px. */
  resize(width: number, height: number): void;
  render(p: FrameParams): void;
  /** Last measured GPU time of the render pass, ms (WebGPU with timestamp-query only). */
  readonly gpuMs: number | null;
  destroy(): void;
}
