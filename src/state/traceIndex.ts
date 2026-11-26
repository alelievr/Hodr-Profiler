// Per-trace lookup tables decoded once from the packed action buffer: action → pass/frame/time, pass → its
// actions in frame order. Built when a trace is opened; immutable afterwards.

import type { MetricInfo, PassKey, TraceDetail } from "../api/types.ts";
import { ACTION_RECORD_BYTES, NO_FRAME, metricKeyId } from "../api/types.ts";

export interface TraceIndex {
  count: number;
  start: Float64Array;
  end: Float64Array;
  nameIdx: Uint32Array;
  pass: Uint32Array;
  /** NO_FRAME when the action is outside any frame. */
  frame: Uint32Array;
  queueRow: Uint16Array;
  /** Action ids per pass key, ascending (= frame order). */
  byPass: Map<number, Uint32Array>;
  passByKey: Map<number, PassKey>;
  metricById: Map<string, MetricInfo>;
}

export function buildTraceIndex(detail: TraceDetail, packed: ArrayBuffer): TraceIndex {
  const count = Math.floor(packed.byteLength / ACTION_RECORD_BYTES);
  const dv = new DataView(packed);
  const start = new Float64Array(count);
  const end = new Float64Array(count);
  const nameIdx = new Uint32Array(count);
  const pass = new Uint32Array(count);
  const frame = new Uint32Array(count);
  const queueRow = new Uint16Array(count);
  const perPassCount = new Map<number, number>();
  for (let i = 0; i < count; i++) {
    const o = i * ACTION_RECORD_BYTES;
    start[i] = dv.getFloat64(o, true);
    end[i] = dv.getFloat64(o + 8, true);
    nameIdx[i] = dv.getUint32(o + 16, true);
    const p = dv.getUint32(o + 20, true);
    pass[i] = p;
    frame[i] = dv.getUint32(o + 24, true);
    queueRow[i] = dv.getUint16(o + 28, true);
    perPassCount.set(p, (perPassCount.get(p) ?? 0) + 1);
  }
  const byPass = new Map<number, Uint32Array>();
  const fill = new Map<number, number>();
  for (const [k, c] of perPassCount) {
    byPass.set(k, new Uint32Array(c));
    fill.set(k, 0);
  }
  for (let i = 0; i < count; i++) {
    const k = pass[i];
    const arr = byPass.get(k) as Uint32Array;
    const j = fill.get(k) as number;
    arr[j] = i;
    fill.set(k, j + 1);
  }
  const passByKey = new Map<number, PassKey>();
  for (const p of detail.passes) passByKey.set(p.key, p);
  const metricById = new Map<string, MetricInfo>();
  for (const m of detail.metrics) metricById.set(metricKeyId(m.key), m);
  return { count, start, end, nameIdx, pass, frame, queueRow, byPass, passByKey, metricById };
}

/**
 * The action of `passKey` to select when a pass is picked from the table: the one in `preferFrame` if any,
 * else the first overlapping `window` (a precise time selection, ns), else the first inside `frameRange`, else the
 * first overall. null when the pass has no actions.
 */
export function pickPassAction(
  idx: TraceIndex,
  passKey: number,
  preferFrame: number | null,
  frameRange: [number, number] | null,
  window: [number, number] | null = null,
): number | null {
  const ids = idx.byPass.get(passKey);
  if (!ids || ids.length === 0) return null;
  if (preferFrame !== null) {
    for (let i = 0; i < ids.length; i++) if (idx.frame[ids[i]] === preferFrame) return ids[i];
  }
  if (window) {
    for (let i = 0; i < ids.length; i++) if (actionInWindow(idx, ids[i], window)) return ids[i];
  }
  if (frameRange) {
    for (let i = 0; i < ids.length; i++) {
      const f = idx.frame[ids[i]];
      if (f !== NO_FRAME && f >= frameRange[0] && f <= frameRange[1]) return ids[i];
    }
  }
  return ids[0];
}

/** Display label of a pass's actions (from its first action), or null. */
export function passActionLabel(idx: TraceIndex, actionNames: string[], passKey: number): string | null {
  const ids = idx.byPass.get(passKey);
  if (!ids || ids.length === 0) return null;
  return actionNames[idx.nameIdx[ids[0]]] ?? null;
}

export function frameOf(idx: TraceIndex, actionId: number): number | null {
  if (actionId < 0 || actionId >= idx.count) return null;
  const f = idx.frame[actionId];
  return f === NO_FRAME ? null : f;
}

/** Whether an action overlaps a time window [t0, t1) (the backend's window rule: end > t0 and start < t1). */
export function actionInWindow(idx: TraceIndex, actionId: number, w: [number, number]): boolean {
  return idx.end[actionId] > w[0] && idx.start[actionId] < w[1];
}
