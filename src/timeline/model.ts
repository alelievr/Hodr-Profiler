// CPU-side model built once per trace: unpacked actions, per-row span indices, row layout, frame lookups.
// Pure (no DOM), node-testable.

import { niceStep } from "./ticks.ts";
import { ACTION_RECORD_BYTES, RANGE_RECORD_BYTES } from "../api/types.ts";
import type { Marker } from "../api/types.ts";
import type { RowVisibility, TimelineData } from "./types.ts";
import { buildSpanIndex, lowerBound, upperBound, type SpanIndex } from "./spans.ts";

export interface ActionArrays {
  count: number;
  start: Float64Array;
  end: Float64Array;
  nameIdx: Uint32Array;
  passKey: Uint32Array;
  /** NO_FRAME = none */
  frame: Uint32Array;
  queueRow: Uint16Array;
  depth: Uint16Array;
}

/** Decode the packed action buffer (src/api/types.ts layout) into struct-of-arrays. */
export function unpackActions(buf: ArrayBuffer): ActionArrays {
  const count = Math.floor(buf.byteLength / ACTION_RECORD_BYTES);
  const start = new Float64Array(count);
  const end = new Float64Array(count);
  const nameIdx = new Uint32Array(count);
  const passKey = new Uint32Array(count);
  const frame = new Uint32Array(count);
  const queueRow = new Uint16Array(count);
  const depth = new Uint16Array(count);
  const dv = new DataView(buf);
  for (let i = 0, o = 0; i < count; i++, o += ACTION_RECORD_BYTES) {
    start[i] = dv.getFloat64(o, true);
    end[i] = dv.getFloat64(o + 8, true);
    nameIdx[i] = dv.getUint32(o + 16, true);
    passKey[i] = dv.getUint32(o + 20, true);
    frame[i] = dv.getUint32(o + 24, true);
    queueRow[i] = dv.getUint16(o + 28, true);
    depth[i] = dv.getUint16(o + 30, true);
  }
  return { count, start, end, nameIdx, passKey, frame, queueRow, depth };
}

/** Range kind codes (src/api/types.ts RANGE_KIND_CODES). */
export const RK = { submit: 0, commandBuffer: 1, pipeline: 2, barrier: 3, sync: 4 } as const;

export interface RangeArrays {
  count: number;
  start: Float64Array;
  end: Float64Array;
  nameIdx: Uint32Array;
  /** NO_FRAME = none */
  frame: Uint32Array;
  queueRow: Uint16Array;
  /** RK code */
  kind: Uint8Array;
  /** 1 when the object has a debug name (the display name is then that debug name). */
  named: Uint8Array;
  /** Index within the queue's ranges of that kind (Nsight's index). */
  index: Uint32Array;
}

/** Decode the packed range buffer (src/api/types.ts RANGE_RECORD_BYTES layout) into struct-of-arrays. */
export function unpackRanges(buf: ArrayBuffer | null | undefined): RangeArrays {
  const count = buf ? Math.floor(buf.byteLength / RANGE_RECORD_BYTES) : 0;
  const start = new Float64Array(count);
  const end = new Float64Array(count);
  const nameIdx = new Uint32Array(count);
  const frame = new Uint32Array(count);
  const queueRow = new Uint16Array(count);
  const kind = new Uint8Array(count);
  const named = new Uint8Array(count);
  const index = new Uint32Array(count);
  if (buf && count) {
    const dv = new DataView(buf);
    for (let i = 0, o = 0; i < count; i++, o += RANGE_RECORD_BYTES) {
      start[i] = dv.getFloat64(o, true);
      end[i] = dv.getFloat64(o + 8, true);
      nameIdx[i] = dv.getUint32(o + 16, true);
      frame[i] = dv.getUint32(o + 20, true);
      queueRow[i] = dv.getUint16(o + 24, true);
      kind[i] = dv.getUint8(o + 26);
      named[i] = dv.getUint8(o + 27);
      index[i] = dv.getUint32(o + 28, true);
    }
  }
  return { count, start, end, nameIdx, frame, queueRow, kind, named, index };
}

// ---------------------------------------------------------------------------------------------- layout

export type RangeRowKind = "submits" | "commandBuffers" | "pipelines" | "barriers";
export type RowKind = "context" | "frames" | "markers" | "actions" | "lane" | RangeRowKind | "catSummary" | "catLane" | "annotations" | "activity";

/** Range kind code -> its row kind (sync events have no row). */
export const RANGE_ROW_KIND: readonly (RangeRowKind | null)[] = ["submits", "commandBuffers", "pipelines", "barriers", null];
export const RANGE_ROW_LABEL: Record<RangeRowKind, string> = {
  submits: "Submits",
  commandBuffers: "Cmd buffers",
  pipelines: "Pipelines",
  barriers: "Barriers",
};
export const DEFAULT_ROWS: RowVisibility = { submits: true, commandBuffers: false, pipelines: true, barriers: false };
export const ALL_ROWS: RowVisibility = { submits: true, commandBuffers: true, pipelines: true, barriers: true };

export interface Row {
  kind: RowKind;
  /** Top, CSS px, in content coordinates (before vertical scroll, below the axis). */
  y: number;
  h: number;
  label: string;
  /** Queue row (Queue.row) for markers/actions rows, else -1. */
  queueRow: number;
  /** Marker depth for markers rows, else -1. */
  depth: number;
  /** Lane index for lane rows, else -1. */
  lane: number;
  /** First visible row of a group: draw a separator above it. */
  groupStart: boolean;
  /** RK code for range rows, else -1. */
  rangeKind: number;
  /** First slot of a queue block (a gap goes above it). */
  blockStart: boolean;
  /** False for toggled-off sub-rows: they keep their slot (instances refer to slots) but get h = 0. */
  visible: boolean;
  /** Category index (catSummary / catLane rows), else -1. */
  cat: number;
  /** Expanded row index within the category (catLane), -1 for the summary strip and non-category rows. */
  catRow: number;
}

export const AXIS_H = 24;
export const HEADER_W = 168;
export const ROW_H = {
  context: 16,
  frames: 18,
  markers: 15,
  actions: 26,
  lane: 56,
  submits: 15,
  commandBuffers: 15,
  pipelines: 17,
  barriers: 11,
  /** Category rows: the summary strip; lane rows take their height from the category layout (categories.ts). */
  catSummary: 18,
  catLane: 40,
  /** Annotation row: minimum; the real height follows its sub-lanes (annotations.ts). */
  annotations: 18,
  /** "GPU outside app" row (activity.ts). */
  activity: 22,
} as const;
export const GROUP_GAP = 6;

export interface QueueLayoutInput {
  queueRow: number;
  name: string;
  markerDepths: number;
  /** RK codes present on this queue (a sub-row slot is created only for those). */
  rangeKinds?: ReadonlySet<number>;
}

export function isRowVisible(kind: RowKind, vis: RowVisibility): boolean {
  switch (kind) {
    case "submits":
    case "commandBuffers":
    case "pipelines":
    case "barriers":
      return vis[kind];
    default:
      return true;
  }
}

/**
 * Re-layout row slots for a sub-row visibility: same slots in the same order (GPU instances refer to slots),
 * hidden rows get h = 0 and no separator; y stays non-decreasing so rowAt never returns a hidden row.
 */
export function layoutRows(slots: Row[], vis: RowVisibility): Row[] {
  let y = 0;
  let pendingGroup = false;
  return slots.map((s) => {
    if (s.blockStart) {
      y += GROUP_GAP;
      pendingGroup = true;
    }
    const visible = isRowVisible(s.kind, vis);
    const h = visible ? ROW_H[s.kind] : 0;
    let groupStart = s.groupStart;
    if (s.queueRow >= 0) {
      groupStart = visible && pendingGroup;
      if (groupStart) pendingGroup = false;
    }
    const r: Row = { ...s, y, h, visible, groupStart };
    y += h;
    return r;
  });
}

/**
 * Row slots, all visible. Per queue block, top to bottom: submits, command buffers, markers (one per depth),
 * pipelines, actions, barriers. Range sub-rows exist only for kinds the queue has.
 */
export function buildStaticRows(hasContexts: boolean, hasFrames: boolean, queues: QueueLayoutInput[]): Row[] {
  const rows: Row[] = [];
  const base = { y: 0, h: 0, queueRow: -1, depth: -1, lane: -1, rangeKind: -1, blockStart: false, visible: true, groupStart: false, cat: -1, catRow: -1 };
  if (hasContexts) rows.push({ ...base, kind: "context", label: "GPU contexts", groupStart: true });
  if (hasFrames) rows.push({ ...base, kind: "frames", label: "Frames", groupStart: true });
  for (const q of queues) {
    const first = rows.length;
    const sub = (code: number) => {
      const kind = RANGE_ROW_KIND[code];
      if (kind && q.rangeKinds?.has(code)) rows.push({ ...base, kind, label: RANGE_ROW_LABEL[kind], queueRow: q.queueRow, rangeKind: code });
    };
    sub(RK.submit);
    sub(RK.commandBuffer);
    for (let d = 0; d < q.markerDepths; d++)
      rows.push({ ...base, kind: "markers", label: d === 0 ? "Markers" : "", queueRow: q.queueRow, depth: d });
    sub(RK.pipeline);
    rows.push({ ...base, kind: "actions", label: q.name, queueRow: q.queueRow });
    sub(RK.barrier);
    rows[first].blockStart = true;
  }
  return layoutRows(rows, ALL_ROWS);
}

/** Static rows followed by one row per metric lane. */
export function withLaneRows(staticRows: Row[], laneNames: string[]): Row[] {
  const last = staticRows[staticRows.length - 1];
  let y = last ? last.y + last.h + GROUP_GAP : 0;
  const out = staticRows.slice();
  laneNames.forEach((name, i) => {
    out.push({
      kind: "lane",
      y,
      h: ROW_H.lane,
      label: name,
      queueRow: -1,
      depth: -1,
      lane: i,
      groupStart: true,
      rangeKind: -1,
      blockStart: false,
      visible: true,
      cat: -1,
      catRow: -1,
    });
    y += ROW_H.lane;
  });
  return out;
}

export function contentHeight(rows: Row[]): number {
  const last = rows[rows.length - 1];
  return last ? last.y + last.h : 0;
}

/** Row index at content y (CSS px, scroll already applied by the caller), or -1 (gap / outside). */
export function rowAt(rows: Row[], y: number): number {
  let lo = 0;
  let hi = rows.length;
  while (lo < hi) {
    const m = (lo + hi) >>> 1;
    if (rows[m].y + rows[m].h <= y) lo = m + 1;
    else hi = m;
  }
  return lo < rows.length && y >= rows[lo].y ? lo : -1;
}

// ----------------------------------------------------------------------------------------------- model

export interface TimelineModel {
  data: TimelineData;
  actions: ActionArrays;
  ranges: RangeArrays;
  /** Key rangeKey(queueRow, RK code) -> index over range ids (sync events excluded: no row). */
  rangeIndex: Map<string, SpanIndex>;
  /** rangeKey -> index into staticRows of that range sub-row. */
  rangeRowOf: Map<string, number>;
  /** Display order of queues (Queue.row values). */
  queueRows: number[];
  actionIndex: Map<number, SpanIndex>;
  /** Key `${queueRow}:${depth}` → index over positions in data.markers. */
  markerIndex: Map<string, SpanIndex>;
  /** Frames sorted by start. */
  frameStart: Float64Array;
  frameEnd: Float64Array;
  /** Frame.index of each sorted frame. */
  frameNumber: Uint32Array;
  /** Frame.index → sorted position. */
  framePos: Map<number, number>;
  /** Contexts sorted by start (target and foreign). */
  contexts: { start: number; end: number; name: string; target: boolean }[];
  staticRows: Row[];
  /** queueRow → index into staticRows of its actions row. */
  actionsRowOf: Map<number, number>;
  /** `${queueRow}:${depth}` → index into staticRows. */
  markerRowOf: Map<string, number>;
  contextRow: number;
  framesRow: number;
  /** Max end over everything (≥ data.durationNs). */
  extentNs: number;
}

export function markerKey(queueRow: number, depth: number): string {
  return `${queueRow}:${depth}`;
}

export function rangeKey(queueRow: number, kind: number): string {
  return `${queueRow}:${kind}`;
}

/** Row slot of a range id, or -1 (unknown id, sync event). */
export function rangeRow(m: Pick<TimelineModel, "ranges" | "rangeRowOf">, id: number): number {
  if (id < 0 || id >= m.ranges.count) return -1;
  return m.rangeRowOf.get(rangeKey(m.ranges.queueRow[id], m.ranges.kind[id])) ?? -1;
}

export function buildModel(data: TimelineData): TimelineModel {
  const actions = unpackActions(data.actions);

  // queues: listed queues in row order, plus any row referenced only by actions/markers
  const names = new Map<number, string>();
  for (const q of [...data.queues].sort((a, b) => a.row - b.row)) names.set(q.row, q.name || `Queue ${q.row}`);
  const byQueue = new Map<number, number[]>();
  for (let i = 0; i < actions.count; i++) {
    const q = actions.queueRow[i];
    let l = byQueue.get(q);
    if (!l) byQueue.set(q, (l = []));
    l.push(i);
  }
  const markersBy = new Map<string, number[]>();
  const depthOf = new Map<number, number>();
  data.markers.forEach((m: Marker, i) => {
    const k = markerKey(m.queueRow, m.depth);
    let l = markersBy.get(k);
    if (!l) markersBy.set(k, (l = []));
    l.push(i);
    depthOf.set(m.queueRow, Math.max(depthOf.get(m.queueRow) ?? 0, m.depth + 1));
  });
  const ranges = unpackRanges(data.ranges);
  const rangesBy = new Map<string, number[]>();
  const kindsOf = new Map<number, Set<number>>();
  for (let i = 0; i < ranges.count; i++) {
    const k = ranges.kind[i];
    if (!RANGE_ROW_KIND[k]) continue;
    const q = ranges.queueRow[i];
    const key = rangeKey(q, k);
    let l = rangesBy.get(key);
    if (!l) rangesBy.set(key, (l = []));
    l.push(i);
    let ks = kindsOf.get(q);
    if (!ks) kindsOf.set(q, (ks = new Set()));
    ks.add(k);
  }
  for (const q of [...byQueue.keys(), ...depthOf.keys(), ...kindsOf.keys()]) if (!names.has(q)) names.set(q, `Queue ${q}`);
  const queueRows = [...names.keys()].sort((a, b) => a - b);

  const actionIndex = new Map<number, SpanIndex>();
  for (const [q, ids] of byQueue)
    actionIndex.set(
      q,
      buildSpanIndex(ids, (i) => actions.start[i], (i) => actions.end[i]),
    );
  const markerIndex = new Map<string, SpanIndex>();
  for (const [k, ids] of markersBy)
    markerIndex.set(
      k,
      buildSpanIndex(ids, (i) => data.markers[i].startNs, (i) => data.markers[i].endNs),
    );

  const rangeIndex = new Map<string, SpanIndex>();
  for (const [k, ids] of rangesBy)
    rangeIndex.set(
      k,
      buildSpanIndex(ids, (i) => ranges.start[i], (i) => ranges.end[i]),
    );

  const frames = [...data.frames].sort((a, b) => a.startNs - b.startNs);
  const frameStart = Float64Array.from(frames, (f) => f.startNs);
  const frameEnd = Float64Array.from(frames, (f) => f.endNs);
  const frameNumber = Uint32Array.from(frames, (f) => f.index);
  const framePos = new Map<number, number>();
  frames.forEach((f, i) => framePos.set(f.index, i));

  const contexts = data.contexts
    .map((c) => ({ start: c.startNs, end: c.endNs, name: c.processName, target: c.isTarget }))
    .sort((a, b) => a.start - b.start);

  const staticRows = buildStaticRows(
    data.contexts.length > 0,
    frames.length > 0,
    queueRows.map((q) => ({ queueRow: q, name: names.get(q) ?? `Queue ${q}`, markerDepths: depthOf.get(q) ?? 0, rangeKinds: kindsOf.get(q) })),
  );
  const actionsRowOf = new Map<number, number>();
  const rangeRowOf = new Map<string, number>();
  const markerRowOf = new Map<string, number>();
  let contextRow = -1;
  let framesRow = -1;
  staticRows.forEach((r, i) => {
    if (r.kind === "actions") actionsRowOf.set(r.queueRow, i);
    else if (r.kind === "markers") markerRowOf.set(markerKey(r.queueRow, r.depth), i);
    else if (r.rangeKind >= 0) rangeRowOf.set(rangeKey(r.queueRow, r.rangeKind), i);
    else if (r.kind === "context") contextRow = i;
    else if (r.kind === "frames") framesRow = i;
  });

  let extentNs = data.durationNs;
  for (const idx of actionIndex.values()) if (idx.n) extentNs = Math.max(extentNs, idx.maxEnd[idx.n - 1]);
  for (const idx of rangeIndex.values()) if (idx.n) extentNs = Math.max(extentNs, idx.maxEnd[idx.n - 1]);
  if (frames.length) extentNs = Math.max(extentNs, frameEnd[frameEnd.length - 1]);
  if (!(extentNs > 0)) extentNs = 1;

  return {
    data,
    actions,
    ranges,
    rangeIndex,
    rangeRowOf,
    queueRows,
    actionIndex,
    markerIndex,
    frameStart,
    frameEnd,
    frameNumber,
    framePos,
    contexts,
    staticRows,
    actionsRowOf,
    markerRowOf,
    contextRow,
    framesRow,
    extentNs,
  };
}

/** Sorted frame position containing t, or -1. */
export function framePosAt(m: Pick<TimelineModel, "frameStart" | "frameEnd">, t: number): number {
  const i = upperBound(m.frameStart, t) - 1;
  return i >= 0 && t < m.frameEnd[i] ? i : -1;
}

/**
 * Snap a time range to whole frames: every frame overlapping [t0, t1] (inclusive Frame.index range).
 * A range inside one frame selects that frame. Null when no frame overlaps.
 */
export function snapRangeToFrames(
  m: Pick<TimelineModel, "frameStart" | "frameEnd" | "frameNumber">,
  t0: number,
  t1: number,
): [number, number] | null {
  if (t1 < t0) [t0, t1] = [t1, t0];
  const n = m.frameStart.length;
  if (!n) return null;
  const a = upperBound(m.frameEnd, t0); // first frame ending after t0
  const b = lowerBound(m.frameStart, t1) - 1; // last frame starting before t1
  if (a >= n || b < 0 || a > b) return null;
  const f0 = m.frameNumber[a];
  const f1 = m.frameNumber[b];
  return f0 <= f1 ? [f0, f1] : [f1, f0];
}

/** Time span of an inclusive frame-index range, or null when unknown. */
export function frameRangeTime(
  m: Pick<TimelineModel, "framePos" | "frameStart" | "frameEnd">,
  r: [number, number],
): [number, number] | null {
  const a = m.framePos.get(Math.min(r[0], r[1]));
  const b = m.framePos.get(Math.max(r[0], r[1]));
  if (a === undefined || b === undefined) return null;
  return [m.frameStart[a], m.frameEnd[b]];
}

/** Visible frame positions [i0, i1) for [t0, t1). */
/** Every `step`-th frame number gets a label and a boundary line; 1 when frames are ≥ 34 px wide. */
export function frameStep(m: Pick<TimelineModel, "frameStart" | "frameEnd">, f0: number, f1: number, scale: number): number {
  if (f1 <= f0) return 1;
  const avgW = ((m.frameEnd[f1 - 1] - m.frameStart[f0]) * scale) / (f1 - f0);
  return avgW >= 34 ? 1 : Math.max(1, niceStep(40 / Math.max(avgW, 1e-6)));
}

export function visibleFrames(m: Pick<TimelineModel, "frameStart" | "frameEnd">, t0: number, t1: number): [number, number] {
  const i0 = upperBound(m.frameEnd, t0);
  const i1 = lowerBound(m.frameStart, t1, i0);
  return [i0, i1];
}
