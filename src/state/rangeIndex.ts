// Per-trace lookup tables decoded once from the packed queue-range buffer (get_ranges_packed): range →
// kind/queue/time/name, and per queue the pipeline ranges in time order (an action's pipeline is the
// pipeline range on its queue containing its start). Immutable after the trace is opened.

import type { RangeKind } from "../api/types.ts";
import { NO_FRAME, RANGE_KIND_CODES, RANGE_RECORD_BYTES } from "../api/types.ts";

export interface RangeIndex {
  count: number;
  start: Float64Array;
  end: Float64Array;
  nameIdx: Uint32Array;
  /** NO_FRAME when outside any frame. */
  frame: Uint32Array;
  queueRow: Uint16Array;
  /** RANGE_KIND_CODES code. */
  kind: Uint8Array;
  hasDebugName: Uint8Array;
  /** Nsight index within (queue, kind). */
  index: Uint32Array;
  names: string[];
  /** Pipeline range ids per queue row, sorted by start. */
  pipelinesByQueue: Map<number, Uint32Array>;
}

export const PIPELINE_CODE = 2;

export function buildRangeIndex(packed: ArrayBuffer, names: string[]): RangeIndex {
  const count = Math.floor(packed.byteLength / RANGE_RECORD_BYTES);
  const dv = new DataView(packed);
  const start = new Float64Array(count);
  const end = new Float64Array(count);
  const nameIdx = new Uint32Array(count);
  const frame = new Uint32Array(count);
  const queueRow = new Uint16Array(count);
  const kind = new Uint8Array(count);
  const hasDebugName = new Uint8Array(count);
  const index = new Uint32Array(count);
  const pipes = new Map<number, number[]>();
  for (let i = 0; i < count; i++) {
    const o = i * RANGE_RECORD_BYTES;
    start[i] = dv.getFloat64(o, true);
    end[i] = dv.getFloat64(o + 8, true);
    nameIdx[i] = dv.getUint32(o + 16, true);
    frame[i] = dv.getUint32(o + 20, true);
    queueRow[i] = dv.getUint16(o + 24, true);
    kind[i] = dv.getUint8(o + 26);
    hasDebugName[i] = dv.getUint8(o + 27);
    index[i] = dv.getUint32(o + 28, true);
    if (kind[i] === PIPELINE_CODE) {
      let l = pipes.get(queueRow[i]);
      if (!l) pipes.set(queueRow[i], (l = []));
      l.push(i);
    }
  }
  const pipelinesByQueue = new Map<number, Uint32Array>();
  for (const [q, l] of pipes) {
    l.sort((a, b) => start[a] - start[b] || a - b);
    pipelinesByQueue.set(q, Uint32Array.from(l));
  }
  return { count, start, end, nameIdx, frame, queueRow, kind, hasDebugName, index, names, pipelinesByQueue };
}

export const EMPTY_RANGES = new ArrayBuffer(0);

export function rangeKind(ri: RangeIndex, id: number): RangeKind | null {
  if (id < 0 || id >= ri.count) return null;
  return RANGE_KIND_CODES[ri.kind[id]] ?? null;
}

/** Display name (debug name when set, else Nsight's name). */
export function rangeName(ri: RangeIndex, id: number): string {
  if (id < 0 || id >= ri.count) return "";
  return ri.names[ri.nameIdx[id]] ?? "";
}

/** Object debug name, or null for raw handles and API-call names. */
export function rangeDebugName(ri: RangeIndex, id: number): string | null {
  if (id < 0 || id >= ri.count || !ri.hasDebugName[id]) return null;
  return ri.names[ri.nameIdx[id]] ?? null;
}

export function rangeFrame(ri: RangeIndex, id: number): number | null {
  if (id < 0 || id >= ri.count) return null;
  return ri.frame[id] === NO_FRAME ? null : ri.frame[id];
}

/** The pipeline range on `queueRow` containing time `t` (latest start ≤ t whose end ≥ t), or null. */
export function pipelineAt(ri: RangeIndex, queueRow: number, t: number): number | null {
  const ids = ri.pipelinesByQueue.get(queueRow);
  if (!ids || ids.length === 0) return null;
  let lo = 0;
  let hi = ids.length - 1;
  let best = -1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    if (ri.start[ids[mid]] <= t) {
      best = mid;
      lo = mid + 1;
    } else hi = mid - 1;
  }
  if (best < 0) return null;
  const id = ids[best];
  return ri.end[id] >= t ? id : null;
}
