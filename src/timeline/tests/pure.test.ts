// Unit tests for the pure timeline modules. Run: node src/timeline/tests/pure.test.ts
// (Node ≥ 22.18 / 23.6 strips TypeScript types natively; no test framework or @types/node needed.)

import { brighten, hash32, hashString, packRGBA, passColor, pipelineColor, rgbHex, shaderColor, unnamedPipelineColor, unpackRGBA } from "../color.ts";
import { decimalsFor, formatDuration, formatTick, generateTicks, niceStep, unitForStep } from "../ticks.ts";
import { buildSpanIndex, forEachMergedSpan, hitTest, visibleRange, lowerBound, upperBound } from "../spans.ts";
import {
  ALL_ROWS,
  buildModel,
  contentHeight,
  DEFAULT_ROWS,
  GROUP_GAP,
  HEADER_W,
  frameRangeTime,
  framePosAt,
  layoutRows,
  RANGE_ROW_KIND,
  rangeKey,
  rangeRow,
  RK,
  rowAt,
  snapRangeToFrames,
  unpackActions,
  unpackRanges,
  withLaneRows,
} from "../model.ts";
import {
  barWords,
  buildCategoryVeils,
  buildLaneInstances,
  buildStaticInstances,
  CAT_DESC_STRIDE,
  CAT_KIND,
  K,
  NONE,
  packCatDescs,
  packStallBarsGpu,
  packUnorm16x2,
  planCategoryDraws,
  splitTime,
  TIME_SPLIT,
  WORDS,
} from "../instances.ts";
import { categorySeriesAt, dragModeOf, hitAt, selectionEdgeAt, targetSpan } from "../hit.ts";
import { frameStep } from "../model.ts";
import {
  ANN_LANE_H,
  ANN_MAX_LANES,
  ANN_MIN_H,
  ANN_PAD,
  annotationAt,
  annotationHull,
  annotationLaneRect,
  annotationRow,
  annotationRowHeight,
  buildAnnotationScene,
  rowsShowingMetric,
  activeMetricRows,
  metricTargetOf,
} from "../annotations.ts";
import { NO_FRAME, RANGE_RECORD_BYTES } from "../../api/types.ts";
import { clampView, fitAll, MIN_SPAN_NS, zoomAround } from "../view.ts";
import { rng, STALL_TYPES, synthCategories, synthCategoryDefs, synthCategoryEnvelopes, synthEnvelope, synthTrace } from "../dev/synth.ts";
import {
  analysedGaps,
  categoryGaps,
  spanGaps,
  argmaxColor,
  barStack,
  bucketDur,
  bucketMeans,
  buildCategorySlots,
  CAT_GAP,
  CAT_ROW_H,
  envBucketAt,
  envSeries,
  envValue,
  heatOf,
  heatRamp,
  indexStallBars,
  isLowConfidence,
  layoutCategoryRows,
  LOW_SAMPLES,
  packStallBars,
  parseColor,
  presentSeries,
  resolveCategories,
  resolveModes,
  stackMeans,
  stackSeriesAt,
  stallRecordBytes,
  toggledMode,
  topStalls,
  unpackStallBars,
  veilBounds,
  type CategoryScene,
} from "../categories.ts";
import type { ActionStallBars, CategoryEnvelope, CategoryMode } from "../types.ts";
import { formatTime } from "../ticks.ts";
import { activityAt, activityRow, buildActivityScene, burstColor, ACTIVITY_COLORS, ACTIVITY_PREEMPT_Y, gapAt, gapTip, idleTotals, burstTip } from "../activity.ts";
import type { GpuActivityCols } from "../../api/types.ts";

let passed = 0;
let failed = 0;
const failures: string[] = [];
function test(name: string, fn: () => void): void {
  try {
    fn();
    passed++;
  } catch (e) {
    failed++;
    failures.push(`${name}: ${(e as Error).message}`);
  }
}
function ok(cond: unknown, msg = "assertion failed"): void {
  if (!cond) throw new Error(msg);
}
function eq<T>(a: T, b: T, msg = ""): void {
  if (JSON.stringify(a) !== JSON.stringify(b)) throw new Error(`${msg} expected ${JSON.stringify(b)}, got ${JSON.stringify(a)}`);
}
function near(a: number, b: number, eps: number, msg = ""): void {
  if (!(Math.abs(a - b) <= eps)) throw new Error(`${msg} expected ${b} ± ${eps}, got ${a}`);
}

// ------------------------------------------------------------------------------------------------ colour
test("hash32 is stable and spreads", () => {
  eq(hash32(0), hash32(0));
  const seen = new Set<number>();
  for (let i = 0; i < 1000; i++) seen.add(hash32(i) >>> 24);
  ok(seen.size > 200, `poor spread: ${seen.size}`);
  ok(hashString("Shadows") === hashString("Shadows") && hashString("Shadows") !== hashString("Lighting"));
});

test("passColor in range, stable, distinct across 34 passes, readable on dark", () => {
  const cols = Array.from({ length: 34 }, (_, i) => passColor(1000 + i));
  for (const c of cols) {
    for (const v of c) ok(v >= 0 && v <= 1, "channel out of range");
    const lum = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
    ok(lum > 0.3 && lum < 0.9, `luminance ${lum}`);
  }
  eq(passColor(1003), passColor(1003));
  let distinct = 0;
  for (let i = 0; i < cols.length; i++)
    for (let j = i + 1; j < cols.length; j++) if (Math.hypot(cols[i][0] - cols[j][0], cols[i][1] - cols[j][1], cols[i][2] - cols[j][2]) > 0.04) distinct++;
  ok(distinct / ((34 * 33) / 2) > 0.95, `too many near-identical colours: ${distinct}`);
});

test("packRGBA round-trips in unpack4x8unorm order", () => {
  const p = packRGBA(1, 0.5, 0, 0.25);
  eq(p & 255, 255);
  eq((p >>> 24) & 255, 64);
  const u = unpackRGBA(p);
  near(u[1], 0.5, 1 / 255);
  const b = brighten([0, 0, 0], 0.5);
  near(b[0], 0.5, 1e-9);
});

// ------------------------------------------------------------------------------------------------- ticks
test("niceStep picks 1/2/5 × 10^k", () => {
  eq(niceStep(1), 1);
  eq(niceStep(1.2), 2);
  eq(niceStep(3), 5);
  eq(niceStep(7), 10);
  eq(niceStep(4500), 5000);
  near(niceStep(0.03), 0.05, 1e-12);
});

test("generateTicks: spacing, alignment, range, units", () => {
  for (const [s, e, w] of [
    [0, 1e9, 3600],
    [123_456, 124_000, 800],
    [2.4e10 - 5_000, 2.4e10 + 5_000, 3600],
    [-1e6, 5e10, 1920],
  ]) {
    const tk = generateTicks(s, e, w, 100);
    ok(tk.ticks.length <= Math.floor(w / 100) + 2, `too many ticks ${tk.ticks.length}`);
    ok(tk.ticks.length >= 1, "no ticks");
    for (const t of tk.ticks) {
      ok(t >= s && t <= e, "tick outside range");
      near(t / tk.step, Math.round(t / tk.step), 1e-6, "tick not aligned");
    }
    ok((tk.step * w) / (e - s) >= 100 - 1e-6, "ticks closer than min spacing");
  }
  eq(unitForStep(500).name, "ns");
  eq(unitForStep(2000).name, "µs");
  eq(unitForStep(5e6).name, "ms");
  eq(unitForStep(2e9).name, "s");
  eq(decimalsFor(500_000, unitForStep(500_000)), 0);
  const tk = generateTicks(0, 2e6, 1000, 100); // step 200 µs
  eq(formatTick(400_000, tk), "400 µs");
  const tk2 = generateTicks(1e6, 1.0001e6, 1000, 100); // step 10 ns
  eq(tk2.unit.name, "ns");
  const tk3 = generateTicks(0, 5e6, 1000, 100); // 500 µs steps
  eq(formatTick(1.5e6, tk3), "1500 µs");
});

test("formatDuration", () => {
  eq(formatDuration(850), "850 ns");
  eq(formatDuration(12_345), "12.3 µs");
  eq(formatDuration(1_250_000), "1.25 ms");
  eq(formatDuration(2.5e9), "2.50 s");
});

// ------------------------------------------------------------------------------------------------- spans
function randomSpans(n: number, seed: number, overlap: boolean) {
  const r = rng(seed);
  const start: number[] = [];
  const end: number[] = [];
  let t = 0;
  for (let i = 0; i < n; i++) {
    t += overlap ? r() * 50 : 5 + r() * 50;
    start.push(t);
    end.push(t + (overlap ? r() * 400 : 1 + r() * 4));
    if (!overlap) t = end[i];
  }
  // shuffle ids so the index has to sort
  const ids = Array.from({ length: n }, (_, i) => i);
  for (let i = n - 1; i > 0; i--) {
    const j = Math.floor(r() * (i + 1));
    [ids[i], ids[j]] = [ids[j], ids[i]];
  }
  return { start, end, idx: buildSpanIndex(ids, (i) => start[i], (i) => end[i]) };
}

test("bounds", () => {
  const a = [1, 2, 2, 2, 5];
  eq(lowerBound(a, 2), 1);
  eq(upperBound(a, 2), 4);
  eq(lowerBound(a, 6), 5);
  eq(upperBound(a, 0), 0);
});

test("visibleRange contains every intersecting span (overlapping and not)", () => {
  for (const overlap of [false, true]) {
    const { start, end, idx } = randomSpans(3000, overlap ? 7 : 8, overlap);
    const r = rng(99);
    for (let q = 0; q < 200; q++) {
      const t0 = r() * idx.maxEnd[idx.n - 1];
      const t1 = t0 + r() * 2000;
      const [i0, i1] = visibleRange(idx, t0, t1);
      const inRange = new Set<number>();
      for (let i = i0; i < i1; i++) inRange.add(idx.ids[i]);
      for (let id = 0; id < start.length; id++) {
        const hits = end[id] > t0 && start[id] < t1;
        if (hits) ok(inRange.has(id), `missing ${id} (overlap=${overlap})`);
      }
      ok(i1 - i0 <= 3000);
    }
  }
});

test("hitTest matches brute force (innermost containing span, else nearest within tolerance)", () => {
  for (const overlap of [false, true]) {
    const { start, end, idx } = randomSpans(2000, overlap ? 11 : 12, overlap);
    const r = rng(5);
    for (let q = 0; q < 500; q++) {
      const t = r() * idx.maxEnd[idx.n - 1];
      const tol = r() * 5;
      let best = -1;
      let bestD = Infinity;
      let bestDur = Infinity;
      for (let id = 0; id < start.length; id++) {
        if (end[id] < t - tol || start[id] > t + tol) continue;
        const d = t < start[id] ? start[id] - t : t > end[id] ? t - end[id] : 0;
        const dur = end[id] - start[id];
        if (d < bestD || (d === bestD && dur < bestDur)) {
          best = id;
          bestD = d;
          bestDur = dur;
        }
      }
      const pos = hitTest(idx, t, tol);
      const got = pos >= 0 ? idx.ids[pos] : -1;
      if (got !== best) {
        // ties on (distance, duration) may resolve to a different but equivalent span
        ok(got >= 0 && best >= 0, `hit ${got} vs ${best} at ${t}`);
        const dGot = t < start[got] ? start[got] - t : t > end[got] ? t - end[got] : 0;
        eq(dGot, bestD, "distance");
        eq(end[got] - start[got], bestDur, "duration");
      }
    }
  }
});

test("forEachMergedSpan covers every visible span and bounds the draw count", () => {
  const { start, end, idx } = randomSpans(100_000, 3, false);
  const total = idx.maxEnd[idx.n - 1];
  for (const [vs, span, W] of [
    [0, total, 3840],
    [total * 0.3, total * 0.01, 3840],
    [total * 0.5, 2000, 1000],
  ]) {
    const scale = W / span;
    const runs: [number, number, number, number][] = [];
    forEachMergedSpan(idx, vs, scale, W, 1, null, (x0, x1, first, count) => runs.push([x0, x1, first, count]));
    let members = 0;
    for (let i = 1; i < runs.length; i++) ok(runs[i][0] >= runs[i - 1][0] - 1e-9, "runs out of order");
    for (const r of runs) members += r[3];
    // runs are emitted in index order and each covers its next `count` visible spans
    let ri = 0;
    let left = runs.length ? runs[0][3] : 0;
    let checked = 0;
    for (let p = 0; p < idx.n; p++) {
      const id = idx.ids[p];
      if (end[id] < vs || start[id] >= vs + span) continue;
      while (left === 0 && ri + 1 < runs.length) left = runs[++ri][3];
      const x0 = (start[id] - vs) * scale;
      const x1 = Math.max((end[id] - vs) * scale, x0 + 1);
      ok(left > 0 && runs[ri][0] <= x0 + 1e-6 && runs[ri][1] >= x1 - 1e-6, `span ${id} not covered`);
      ok(runs[ri][3] === 1 || runs[ri][1] - runs[ri][0] < 2 + 1e-6, "merged run wider than 2 px");
      left--;
      checked++;
    }
    eq(members, checked, "every visible span counted once");
    ok(runs.length <= 2 * W + 4, `too many draws: ${runs.length} for width ${W}`);
  }
});

test("forEachMergedSpan reports flagged members (highlight)", () => {
  const { idx } = randomSpans(10_000, 4, false);
  let flagged = 0;
  forEachMergedSpan(idx, 0, 3840 / idx.maxEnd[idx.n - 1], 3840, 1, (pos) => idx.ids[pos] === 5000, (_a, _b, _c, _d, f) => {
    if (f) flagged++;
  });
  eq(flagged, 1);
});

// ------------------------------------------------------------------------------------------------- model
const small = synthTrace({ frames: 40 });
const model = buildModel(small.data);

test("synth trace shape and packed layout", () => {
  const big = synthTrace({ frames: 3000 });
  const a = unpackActions(big.data.actions);
  eq(a.count, 3000 * 34);
  for (let i = 1; i < a.count; i++) ok(a.start[i] >= a.start[i - 1], "packed actions not in trace order");
  ok(big.data.markers.length > 3000 * 5, "markers");
  ok(big.data.contexts.some((c) => !c.isTarget), "foreign context");
  near(big.data.metricCoverageEndNs ?? 0, big.data.durationNs * 0.4, 1);
  const r = unpackRanges(big.data.ranges);
  eq(r.count, 3000 * 34, "ranges");
  const perKind = [0, 0, 0, 0, 0];
  for (let i = 0; i < r.count; i++) perKind[r.kind[i]]++;
  eq(perKind, [3000 * 3, 3000 * 4, 3000 * 17, 3000 * 10, 0], "ranges per kind");
  // labels carry the pipeline debug name when the pipeline has one
  ok(big.data.actionNames.some((n) => n.startsWith("InterlockColor · vkCmd")), "named action labels");
  ok(big.data.actionNames.some((n) => n.startsWith("vkCmd")), "unnamed action labels");
});

test("unpackRanges decodes the packed RANGE_RECORD_BYTES layout", () => {
  eq(RANGE_RECORD_BYTES, 32);
  const recs = [
    { s: 1.5, e: 1e9 + 0.25, name: 7, frame: 3, q: 2, kind: RK.pipeline, named: 1, index: 41 },
    { s: 2e10, e: 2e10 + 5, name: 0, frame: NO_FRAME, q: 65535, kind: RK.sync, named: 0, index: 0xfffffffe },
    { s: 0, e: 0, name: 0xffffffff, frame: 0, q: 0, kind: RK.barrier, named: 0, index: 1 },
  ];
  const buf = new ArrayBuffer(recs.length * RANGE_RECORD_BYTES);
  const dv = new DataView(buf);
  recs.forEach((r, i) => {
    const o = i * RANGE_RECORD_BYTES;
    dv.setFloat64(o, r.s, true);
    dv.setFloat64(o + 8, r.e, true);
    dv.setUint32(o + 16, r.name, true);
    dv.setUint32(o + 20, r.frame, true);
    dv.setUint16(o + 24, r.q, true);
    dv.setUint8(o + 26, r.kind);
    dv.setUint8(o + 27, r.named);
    dv.setUint32(o + 28, r.index, true);
  });
  const u = unpackRanges(buf);
  eq(u.count, 3);
  recs.forEach((r, i) => {
    eq([u.start[i], u.end[i], u.nameIdx[i], u.frame[i], u.queueRow[i], u.kind[i], u.named[i], u.index[i]], [r.s, r.e, r.name, r.frame, r.q, r.kind, r.named, r.index], `record ${i}`);
  });
  eq(unpackRanges(new ArrayBuffer(0)).count, 0);
  eq(unpackRanges(undefined).count, 0);
  // a trailing partial record is ignored
  eq(unpackRanges(new ArrayBuffer(RANGE_RECORD_BYTES + 5)).count, 1);
});

test("pipeline colours: stable per name, named and unnamed look different", () => {
  eq(pipelineColor("InterlockColor"), pipelineColor("InterlockColor"));
  ok(JSON.stringify(pipelineColor("InterlockColor")) !== JSON.stringify(pipelineColor("TAAResolve")));
  const lum = (c: number[]) => 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
  const sat = (c: number[]) => Math.max(...c) - Math.min(...c);
  for (const n of ["ShadowDepth", "GBufferOpaque", "Bloom", "FullscreenTri"]) {
    ok(lum(pipelineColor(n)) > lum(unnamedPipelineColor(n)) + 0.1, `unnamed not dimmer (${n})`);
    ok(sat(pipelineColor(n)) > sat(unnamedPipelineColor(n)), `unnamed not desaturated (${n})`);
  }
});

const kindsOf = (rows: { kind: string; depth: number; queueRow: number }[]) =>
  rows.map((r) => `${r.kind}${r.depth >= 0 ? r.depth : ""}${r.queueRow >= 0 ? "@" + r.queueRow : ""}`);

test("model rows: per queue submits, cmd buffers, markers, pipelines, actions, barriers", () => {
  eq(kindsOf(model.staticRows), [
    "context",
    "frames",
    "submits@0",
    "commandBuffers@0",
    "markers0@0",
    "markers1@0",
    "markers2@0",
    "pipelines@0",
    "actions@0",
    "barriers@0",
    "submits@1",
    "commandBuffers@1",
    "pipelines@1",
    "actions@1",
    "barriers@1",
  ]);
  // a trace without ranges keeps the old layout
  const plain = buildModel(synthTrace({ frames: 10, ranges: false }).data);
  eq(kindsOf(plain.staticRows), ["context", "frames", "markers0@0", "markers1@0", "markers2@0", "actions@0", "actions@1"]);
  eq(plain.ranges.count, 0);
  const rows = withLaneRows(model.staticRows, ["a", "b"]);
  eq(rows.length, model.staticRows.length + 2);
  for (let i = 1; i < rows.length; i++) ok(rows[i].y >= rows[i - 1].y + rows[i - 1].h, "rows overlap");
  const r = rows[5];
  eq(rowAt(rows, r.y + 1), 5);
  eq(rowAt(rows, r.y + r.h - 0.5), 5);
  eq(rowAt(rows, -1), -1);
  eq(rowAt(rows, 1e9), -1);
  // the gap above a queue group is not a row
  eq(rowAt(rows, rows[2].y - 1), -1);
});

test("layout with toggled rows: stable slots, hidden rows take no space and are never hit", () => {
  const slots = model.staticRows;
  const visCases = [
    DEFAULT_ROWS,
    ALL_ROWS,
    { submits: false, commandBuffers: false, pipelines: false, barriers: false },
    { submits: false, commandBuffers: true, pipelines: false, barriers: true },
  ];
  for (const vis of visCases) {
    const rows = withLaneRows(layoutRows(slots, vis), ["lane a"]);
    eq(rows.length, slots.length + 1, "slot count");
    rows.forEach((r, i) => {
      if (i < slots.length) {
        eq([r.kind, r.queueRow, r.depth, r.rangeKind], [slots[i].kind, slots[i].queueRow, slots[i].depth, slots[i].rangeKind], "slot identity");
      }
      const hidden = r.rangeKind >= 0 && !vis[RANGE_ROW_KIND[r.rangeKind]!];
      eq(r.visible, !hidden, `visible ${r.kind}`);
      eq(r.h === 0, hidden, `height ${r.kind}`);
      if (i > 0) ok(r.y >= rows[i - 1].y + rows[i - 1].h, "rows overlap / not monotone");
    });
    // each queue block: exactly one separator, on its first visible row
    for (const q of [0, 1]) {
      const block = rows.filter((r) => r.queueRow === q);
      eq(block.filter((r) => r.groupStart).length, 1, "one separator per block");
      eq(block.find((r) => r.groupStart), block.find((r) => r.visible), "separator on first visible row");
    }
    // rowAt never lands on a hidden row; every visible row is reachable
    const H = contentHeight(rows);
    for (let y = 0; y < H; y += 0.5) {
      const ri = rowAt(rows, y);
      if (ri >= 0) ok(rows[ri].visible && rows[ri].h > 0, `hidden row hit at y=${y}`);
    }
    for (let i = 0; i < rows.length; i++) if (rows[i].visible) eq(rowAt(rows, rows[i].y + rows[i].h / 2), i, "visible row reachable");
  }
  // all rows on = the static layout; hiding rows shrinks the content by exactly their heights
  const all = layoutRows(slots, ALL_ROWS);
  eq(all.map((r) => [r.y, r.h]), slots.map((r) => [r.y, r.h]));
  const none = layoutRows(slots, { submits: false, commandBuffers: false, pipelines: false, barriers: false });
  const removed = slots.filter((r) => r.rangeKind >= 0).reduce((a, r) => a + r.h, 0);
  eq(contentHeight(all) - contentHeight(none), removed, "content height");
  // default: pipelines + submits on, command buffers + barriers off
  const def = layoutRows(slots, DEFAULT_ROWS);
  eq(
    def.filter((r) => r.rangeKind >= 0 && r.visible).map((r) => r.kind),
    ["submits", "pipelines", "submits", "pipelines"],
  );
});

test("hit testing on range rows", () => {
  const rg = model.ranges;
  const rows = layoutRows(model.staticRows, ALL_ROWS);
  const tolFor = 0;
  let checked = 0;
  let exact = 0;
  for (let id = 0; id < rg.count; id += 7) {
    if (!RANGE_ROW_KIND[rg.kind[id]]) continue;
    const ri = rangeRow(model, id);
    ok(ri >= 0, "range has a row");
    const r = rows[ri];
    eq([r.queueRow, r.rangeKind], [rg.queueRow[id], rg.kind[id]], "row of range");
    const t = (rg.start[id] + rg.end[id]) / 2;
    const h = hitAt(model, rows, r.y + r.h / 2, t, tolFor);
    eq(h.row, ri, "row hit");
    ok(h.target && h.target.kind === "range", "range target");
    const hid = h.target!.id;
    // ranges of one row may overlap (synth frames overrun into the next one): the innermost containing t wins
    eq([rg.queueRow[hid], rg.kind[hid]], [rg.queueRow[id], rg.kind[id]], "same row");
    ok(rg.start[hid] <= t && rg.end[hid] >= t, "hit contains t");
    if (hid !== id) ok(rg.end[hid] - rg.start[hid] <= rg.end[id] - rg.start[id], "not the innermost");
    else exact++;
    checked++;
  }
  ok(checked > 100 && exact > checked * 0.9, `checked ${checked}, exact ${exact}`);
  // empty space in a range row: row reported, no target (click clears the range)
  const pr = model.rangeRowOf.get(rangeKey(0, RK.pipeline))!;
  const miss = hitAt(model, rows, rows[pr].y + 2, -5e6, 0);
  eq([miss.row, miss.target], [pr, null]);
  // with command buffers hidden, their old y hits something else (never a command buffer)
  const def = layoutRows(model.staticRows, DEFAULT_ROWS);
  const cb = model.rangeRowOf.get(rangeKey(0, RK.commandBuffer))!;
  const cbId = model.rangeIndex.get(rangeKey(0, RK.commandBuffer))!.ids[3];
  const h2 = hitAt(model, def, rows[cb].y + rows[cb].h / 2, (rg.start[cbId] + rg.end[cbId]) / 2, 0);
  ok(h2.row !== cb, "hidden row hit");
  ok(!(h2.target?.kind === "range" && rg.kind[h2.target.id] === RK.commandBuffer), "hidden kind hit");
  // actions rows still hit actions
  const ar = model.actionsRowOf.get(0)!;
  const a0 = model.actionIndex.get(0)!.ids[10];
  const ha = hitAt(model, def, def[ar].y + 5, (model.actions.start[a0] + model.actions.end[a0]) / 2, 0);
  eq(ha.target, { kind: "action", id: a0 });
});

test("snapRangeToFrames and frame lookups", () => {
  const P = 8_000_000;
  eq(snapRangeToFrames(model, 2.5 * P, 2.6 * P), [2, 2]);
  eq(snapRangeToFrames(model, 2.5 * P, 5.1 * P), [2, 5]);
  eq(snapRangeToFrames(model, 5.1 * P, 2.5 * P), [2, 5]);
  eq(snapRangeToFrames(model, 3 * P, 5 * P), [3, 4]); // exact boundaries: frames fully inside
  eq(snapRangeToFrames(model, -5, -1), null);
  eq(snapRangeToFrames(model, 100 * P, 101 * P), null);
  eq(framePosAt(model, 7.5 * P), 7);
  eq(framePosAt(model, -1), -1);
  eq(frameRangeTime(model, [3, 4]), [3 * P, 5 * P]);
});

test("model hit test via action index", () => {
  const a = model.actions;
  const idx = model.actionIndex.get(0);
  ok(idx, "graphics queue index");
  if (!idx) return;
  for (let k = 0; k < 50; k++) {
    const id = Math.floor((k / 50) * a.count);
    const q = a.queueRow[id];
    const qi = model.actionIndex.get(q);
    if (!qi) continue;
    const pos = hitTest(qi, (a.start[id] + a.end[id]) / 2, 0);
    ok(pos >= 0, "no hit");
    const hid = qi.ids[pos];
    ok(a.start[hid] <= (a.start[id] + a.end[id]) / 2 && a.end[hid] >= (a.start[id] + a.end[id]) / 2, "hit does not contain t");
  }
});

// --------------------------------------------------------------------------------------------- instances
test("time split keeps sub-ns precision in f32 emulation of the shader", () => {
  const f = Math.fround;
  const r = rng(42);
  for (let q = 0; q < 2000; q++) {
    const viewStart = r() * 5e10; // up to 50 s
    const zoomed = q % 2 === 0;
    const spanNs = zoomed ? MIN_SPAN_NS : 1e6;
    const scale = 3840 / spanNs; // 4K plot; deepest zoom on even iterations
    const t = viewStart + (r() * 1.4 - 0.2) * spanNs; // on screen (± 20 %)
    const [vh, vl] = splitTime(viewStart);
    const [th, tl] = splitTime(t);
    ok(tl >= 0 && tl < TIME_SPLIT, "lo out of range");
    const x = f(f(f(th - vh) * TIME_SPLIT) + f(f(tl) - f(vl))) * scale;
    near(x, (t - viewStart) * scale, 0.5, `px error (span ${spanNs} ns)`);
  }
  const w = packUnorm16x2(0.1, 0.9);
  near((w & 0xffff) / 65535, 0.1, 1e-4);
  near((w >>> 16) / 65535, 0.9, 1e-4);
});

test("static instances: one per action/marker/frame, ids and kinds right", () => {
  const st = buildStaticInstances(model);
  const n = st.words.length / WORDS;
  eq(st.segA[0], 0);
  eq(st.segA[1] + st.segB[1] + st.rangeSegs.reduce((a, sgm) => a + sgm[1], 0), n);
  const kinds = new Map<number, number>();
  const seenIds = new Set<number>();
  const seenRanges = new Set<number>();
  for (let i = 0; i < n; i++) {
    const kind = (st.words[i * WORDS + 4] >>> 16) & 0xff;
    kinds.set(kind, (kinds.get(kind) ?? 0) + 1);
    if (kind === K.action) {
      const id = st.words[i * WORDS + 7];
      seenIds.add(id);
      eq(st.words[i * WORDS + 6], model.actions.passKey[id], "pass key");
      const row = st.words[i * WORDS + 4] & 0xffff;
      eq(row, model.actionsRowOf.get(model.actions.queueRow[id]), "row");
    } else if (kind === K.range || kind === K.rangeUnnamed) {
      const id = st.words[i * WORDS + 7];
      seenRanges.add(id);
      eq(st.words[i * WORDS + 4] & 0xffff, rangeRow(model, id), "range row");
      eq(kind === K.rangeUnnamed, model.ranges.kind[id] === RK.pipeline && !model.ranges.named[id], "unnamed kind");
      // inside the segment of its kind
      const [f0, n0] = st.rangeSegs[model.ranges.kind[id]];
      ok(i >= f0 && i < f0 + n0, "range outside its kind segment");
    } else eq(st.words[i * WORDS + 7], NONE);
  }
  eq(seenRanges.size, model.ranges.count, "every range once");
  eq(st.rangeSegs.length, RANGE_ROW_KIND.length);
  eq(st.rangeSegs[0][0], st.segA[1], "ranges right after segA");
  eq(st.segB[0], st.rangeSegs[st.rangeSegs.length - 1][0] + st.rangeSegs[st.rangeSegs.length - 1][1], "segB after ranges");
  eq(kinds.get(K.action), model.actions.count);
  eq(seenIds.size, model.actions.count);
  eq(kinds.get(K.marker), small.data.markers.length);
  eq(kinds.get(K.frameLane), small.data.frames.length);
  eq(kinds.get(K.hatch) ?? 0, small.data.contexts.filter((c) => !c.isTarget).length);
  eq(kinds.get(K.coverage), 1);
});

test("lane instances: band per bucket, line per consecutive pair, coverage veil per lane", () => {
  const D = small.data.durationNs;
  const env = synthEnvelope({ maxValue: 100, seed: 3 }, { metricIndex: 0, subIndex: 0 }, 0, D, 500, D * 0.4);
  ok(env.t.length > 150 && env.t.length <= 201, `buckets ${env.t.length}`);
  for (let i = 0; i < env.t.length; i++) ok(env.min[i] <= env.mean[i] && env.mean[i] <= env.max[i], "envelope order");
  const li = buildLaneInstances(
    [
      { row: 7, laneIndex: 0, maxValue: 100, envelope: env },
      { row: 8, laneIndex: 1, maxValue: 100, envelope: null },
    ],
    model.extentNs,
    D * 0.4,
  );
  eq(li.rectCount, env.t.length + 2);
  eq(li.lineCount, env.t.length - 1);
});

// ------------------------------------------------------------------------------------------------- view
test("zoomAround keeps the anchor fixed; clampView invariants", () => {
  const v = { start: 1000, end: 5000 };
  const anchor = 2000;
  const z = zoomAround(v, anchor, 0.5);
  near((anchor - z.start) / (z.end - z.start), (anchor - v.start) / (v.end - v.start), 1e-12);
  const ext = 1e9;
  const r = rng(1);
  for (let q = 0; q < 500; q++) {
    const s = (r() - 0.5) * 3e9;
    const c = clampView({ start: s, end: s + r() * 3e9 }, ext);
    const fa = fitAll(ext);
    ok(c.end - c.start >= MIN_SPAN_NS - 1e-9, "span too small");
    ok(c.start >= fa.start - 1e-6 && c.end <= fa.end + 1e-6, "outside bounds");
  }
  const tiny = clampView({ start: 500, end: 501 }, ext);
  near(tiny.end - tiny.start, MIN_SPAN_NS, 1e-9);
});

// -------------------------------------------------------------------------------------------- perf smoke
test("perf: model build and label/merge passes at 100k actions", () => {
  const big = synthTrace({ frames: 3000 });
  const t0 = performance.now();
  const m = buildModel(big.data);
  const tBuild = performance.now() - t0;
  const t1 = performance.now();
  const st = buildStaticInstances(m);
  const tInst = performance.now() - t1;
  ok(st.words.length / WORDS >= 204_000);
  // fallback merge pass over all actions at fit-all, 3840 px
  const t2 = performance.now();
  let draws = 0;
  for (const idx of m.actionIndex.values()) forEachMergedSpan(idx, 0, 3840 / m.extentNs, 3840, 1, null, () => draws++);
  const tMerge = performance.now() - t2;
  ok(draws > 3840 && draws <= 2 * (3840 + 2), `draws ${draws}`);
  const t3 = performance.now();
  let rdraws = 0;
  for (const idx of m.rangeIndex.values()) forEachMergedSpan(idx, 0, 3840 / m.extentNs, 3840, 1, null, () => rdraws++);
  const tRange = performance.now() - t3;
  console.log(
    `  build ${tBuild.toFixed(1)} ms · instances ${tInst.toFixed(1)} ms (${st.words.length / WORDS} rects) · fallback merge @fit-all actions ${tMerge.toFixed(2)} ms (${draws} draws), ranges ${tRange.toFixed(2)} ms (${rdraws} draws)`,
  );
  ok(rdraws <= m.rangeIndex.size * 2 * (3840 + 2), `range draws ${rdraws}`);
});

// -------------------------------------------------------------------------------------------- categories
const catDefs = synthCategoryDefs();
const cats = resolveCategories(catDefs);

function env(t0: number, t1: number, B: number, S: number, f: (b: number, s: number) => [number, number, number]): CategoryEnvelope {
  const data = new Float32Array(B * S * 3);
  for (let b = 0; b < B; b++) for (let s = 0; s < S; s++) data.set(f(b, s), (b * S + s) * 3);
  return { t0, t1, buckets: B, data };
}

test("resolveCategories: defaults, rows, summaries, colours", () => {
  eq(cats.map((c) => c.id), ["pipes", "stalls", "samples", "memory", "divergence", "occupancy"]);
  eq(cats.reduce((a, c) => a + c.series.length, 0), 54);
  // "lanes" without rows: one lines row per series; summary argmax over the given series
  const pipes = cats[0];
  eq(pipes.rows.length, 9);
  ok(pipes.rows.every((r, i) => r.kind === "lines" && r.series.length === 1 && r.series[0] === i));
  eq([pipes.summary.kind, pipes.summary.series], ["argmax", [1, 2, 3, 4, 5, 6, 7]]);
  // "stacked" normalised: one stacked row, 100 %; argmax summary uses shares
  const st = cats[1];
  eq(st.rows.map((r) => [r.kind, r.series.length, r.normalize, r.unit]), [["stacked", 19, true, "%"]]);
  eq([st.summary.kind, st.summary.normalize], ["argmax", true]);
  eq(st.series[0].rgb, parseColor("#e53935"));
  // actionBars: one bars row, bars summary
  eq([cats[2].rows.map((r) => r.kind), cats[2].summary.kind, cats[2].series.length], [["bars"], "bars", 0]);
  // mixed: explicit rows, max summary, stacked non-normalised axis
  eq(cats[3].rows.map((r) => r.kind), ["lines", "lines", "lines", "stacked", "lines"]);
  eq([cats[3].rows[3].maxValue, cats[3].rows[3].normalize, cats[3].rows[0].maxValue], [2400, false, 100]);
  eq([cats[3].summary.kind, cats[3].summary.series], ["max", [0, 4, 6]]);
  // summary row
  eq([cats[4].summary.kind, cats[4].summary.row], ["row", 0]);
  // invalid series indices dropped; empty rows dropped; out-of-range summary row → argmax
  const odd = resolveCategories([
    { id: "x", name: "X", kind: "lanes", series: [{ key: "a", name: "a", unit: "", maxValue: 0 }], rows: [{ kind: "lines", name: "r", series: [0, 5, -1] }, { kind: "stacked", name: "e", series: [9] }], summary: { kind: "row", row: 3 } },
  ])[0];
  eq(odd.rows.map((r) => r.series), [[0]]);
  eq([odd.series[0].maxValue, odd.series[0].inv], [1, 1]);
  eq(odd.summary.kind, "argmax");
  eq(parseColor("#fff"), [1, 1, 1]);
  eq(parseColor("rgb(255, 0, 51)"), [1, 0, 0.2]);
  eq(parseColor("nope"), null);
  eq(resolveModes(cats, { stalls: "expanded", pipes: "bogus" as CategoryMode }), ["collapsed", "expanded", "collapsed", "collapsed", "collapsed", "collapsed"]);
  eq([toggledMode("collapsed"), toggledMode("expanded")], ["expanded", "collapsed"]);
});

test("category layout with modes: stable slots, hidden rows take no space and are never hit", () => {
  const slots = buildCategorySlots(cats);
  eq(slots.length, cats.reduce((a, c) => a + 1 + c.rows.length, 0));
  const kinds: CategoryMode[][] = [
    cats.map(() => "collapsed"),
    cats.map(() => "expanded"),
    cats.map(() => "hidden"),
    ["expanded", "hidden", "collapsed", "expanded", "hidden", "collapsed"],
  ];
  for (const modes of kinds) {
    const st = layoutRows(model.staticRows, DEFAULT_ROWS);
    const y0 = contentHeight(st);
    const cr = layoutCategoryRows(slots, cats, modes, y0);
    eq(cr.length, slots.length, "slot count");
    cr.forEach((r, i) => {
      eq([r.kind, r.cat, r.catRow], [slots[i].kind, slots[i].cat, slots[i].catRow], "slot identity");
      const mode = modes[r.cat];
      const vis = mode !== "hidden" && (r.catRow < 0 || mode === "expanded");
      eq(r.visible, vis, `visible ${r.kind}`);
      eq(r.h === 0, !vis, "height");
      if (vis) eq(r.h, r.catRow < 0 ? CAT_ROW_H.summary : cats[r.cat].rows[r.catRow].height, "natural height");
      eq(r.groupStart, vis && r.catRow < 0, "separator on visible strips");
      ok(r.y >= y0, "below the static rows");
      if (i > 0) ok(r.y >= cr[i - 1].y + cr[i - 1].h, "rows overlap / not monotone");
    });
    const rows = withLaneRows(st.concat(cr), ["lane"]);
    const H = contentHeight(rows);
    for (let y = y0; y < H; y += 0.5) {
      const ri = rowAt(rows, y);
      if (ri >= 0) ok(rows[ri].visible && rows[ri].h > 0, `hidden row hit at ${y}`);
    }
    for (let i = st.length; i < rows.length; i++) if (rows[i].visible) eq(rowAt(rows, rows[i].y + rows[i].h / 2), i, "visible row reachable");
  }
  // all collapsed: 6 strips + gaps; expanded adds exactly the row heights
  const col = layoutCategoryRows(slots, cats, cats.map(() => "collapsed"), 0);
  const exp = layoutCategoryRows(slots, cats, cats.map(() => "expanded"), 0);
  eq(contentHeight(col), GROUP_GAP + (cats.length - 1) * CAT_GAP + cats.length * CAT_ROW_H.summary);
  eq(contentHeight(exp) - contentHeight(col), cats.reduce((a, c) => a + c.rows.reduce((b, r) => b + r.height, 0), 0));
  eq(contentHeight(layoutCategoryRows(slots, cats, cats.map(() => "hidden"), 10)), 10);
});

test("category envelope unpacking: layout, bucket lookup, NaN", () => {
  const e = env(1000, 2000, 10, 3, (b, s) => (b === 4 && s === 1 ? [NaN, NaN, NaN] : [b * 10 + s, b * 10 + s + 0.5, b * 10 + s + 1]));
  eq(envSeries(e), 3);
  eq(bucketDur(e), 100);
  eq([envBucketAt(e, 999), envBucketAt(e, 1000), envBucketAt(e, 1099.9), envBucketAt(e, 1100), envBucketAt(e, 1999), envBucketAt(e, 2000)], [-1, 0, 0, 1, 9, -1]);
  eq([envValue(e, 3, 7, 2, 0), envValue(e, 3, 7, 2, 1), envValue(e, 3, 7, 2, 2)], [72, 72.5, 73]);
  ok(Number.isNaN(envValue(e, 3, 4, 1, 1)), "NaN kept");
  ok(Number.isNaN(envValue(e, 3, 10, 0, 1)) && Number.isNaN(envValue(e, 3, 0, 3, 1)), "out of range → NaN");
  const m = new Float64Array(3);
  bucketMeans(e, 3, 2, m);
  eq(Array.from(m), [20.5, 21.5, 22.5]);
  // a short buffer gives fewer series (draws needing more are skipped)
  eq(envSeries({ t0: 0, t1: 1, buckets: 4, data: new Float32Array(4 * 2 * 3 + 2) }), 2);
  eq(envSeries({ t0: 0, t1: 1, buckets: 0, data: new Float32Array(0) }), 0);
});

test("stacked normalisation", () => {
  const out = new Float64Array(4);
  // normalised: tops are cumulative shares; NaN and negatives count as 0
  let total = stackMeans([2, NaN, 6, -1], [0, 1, 2, 3], true, 99, out);
  eq(total, 8);
  eq(Array.from(out), [0.25, 0.25, 1, 1]);
  // series order follows the row (first = bottom)
  stackMeans([2, 0, 6, 0], [2, 0], true, 1, out);
  eq([out[0], out[1]], [0.75, 1]);
  // not normalised: value / maxValue, clamped
  total = stackMeans([10, 20, 40], [0, 1, 2], false, 50, out);
  eq(total, 70);
  near(out[0], 0.2, 1e-12);
  near(out[1], 0.6, 1e-12);
  eq(out[2], 1);
  // all missing → NaN total; zero total normalised → flat
  ok(Number.isNaN(stackMeans([NaN, NaN], [0, 1], true, 1, out)));
  eq(stackMeans([0, 0], [0, 1], true, 1, out), 0);
  eq([out[0], out[1]], [0, 0]);
});

test("argmax / max heat", () => {
  const h = { series: -1, value: 0 };
  const pipes = cats[0]; // argmax over 1..7, maxValue 100
  const means = [99, 10, 80, 5, NaN, 0, 0, 30, 100];
  heatOf(means, pipes, h);
  eq([h.series, h.value], [2, 0.8]); // series 0 and 8 are not in the summary set
  // normalised (stalls): winner by raw mean, value = its share of the total
  const st = cats[1];
  const sm = new Array(19).fill(0);
  sm[0] = 6;
  sm[3] = 2;
  heatOf(sm, st, h);
  eq([h.series, h.value], [0, 0.75]);
  // per-series maxValue matters when not normalised
  const mixed = resolveCategories([
    { id: "m", name: "m", kind: "lanes", series: [{ key: "a", name: "a", unit: "", maxValue: 10 }, { key: "b", name: "b", unit: "", maxValue: 1000 }], summary: { kind: "max" } },
  ])[0];
  heatOf([5, 900], mixed, h);
  eq([h.series, h.value], [1, 0.9]);
  heatOf([NaN, NaN], mixed, h);
  eq([h.series, h.value], [-1, 0]);
  // ramp endpoints and monotone brightness; argmax colour brighter with value
  const lum = (c: number[]) => 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
  for (let v = 0; v < 1; v += 0.1) ok(lum(heatRamp(v + 0.1)) >= lum(heatRamp(v)) - 1e-9, "ramp not monotone");
  eq(heatRamp(-1), heatRamp(0));
  ok(lum(argmaxColor([1, 0, 0], 1)) > lum(argmaxColor([1, 0, 0], 0.2)));
});

test("tooltip time keeps the bucket resolution", () => {
  eq(formatTime(12_017_512_345, 4000), "12.017512 s");
  eq(formatTime(12_017_512_345, 3e6), "12.018 s");
  eq(formatTime(843_210_000, 1e4), "843.21 ms");
  eq(formatTime(51_300, 100), "51.3 µs");
  eq(formatTime(512, 1), "512 ns");
});

test("analysed gaps", () => {
  const E = 1000;
  const [lo, hi] = veilBounds(E);
  eq(analysedGaps(null, E), []);
  eq(analysedGaps([], E), [[lo, hi]]);
  eq(analysedGaps([{ startNs: 200, endNs: 800 }], E), [[lo, 200], [800, hi]]);
  // unsorted, overlapping, empty windows merge
  eq(analysedGaps([{ startNs: 500, endNs: 600 }, { startNs: 100, endNs: 300 }, { startNs: 250, endNs: 400 }, { startNs: 700, endNs: 700 }], E), [[lo, 100], [400, 500], [600, hi]]);
  eq(analysedGaps([{ startNs: lo - 5, endNs: hi + 5 }], E), []);
});

test("action stall bars: unpack (with header offset), index, hit test, top stalls", () => {
  const T = 17;
  const a = model.actions;
  const recs = [
    { actionId: 5, samples: 15000, flags: 0, shares: [20, 0, 0, 0, 0, 50, 870, 0, 0, 0, 0, 0, 0, 0, 0, 0, 60] },
    { actionId: 2, samples: 150, flags: 0, shares: [500, 500] },
    { actionId: 9, samples: 9000, flags: 1, shares: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1000] },
    { actionId: 1e9, samples: 1, flags: 0, shares: [1000] }, // unknown action: dropped from the index
  ];
  const packed = packStallBars(recs, T);
  eq(packed.byteLength, recs.length * stallRecordBytes(T));
  eq(stallRecordBytes(T), 44);
  // the shell may hand a view that starts after a header, plus a trailing partial record
  const withHeader = new Uint8Array(7 + packed.byteLength + 5);
  withHeader.set(packed, 7);
  const u = unpackStallBars(withHeader.subarray(7), T);
  eq(u.count, 4);
  eq(Array.from(u.actionId), [5, 2, 9, 1e9]);
  eq(Array.from(u.samples), [15000, 150, 9000, 1]);
  eq(Array.from(u.flags), [0, 0, 1, 0]);
  eq(Array.from(u.shares.subarray(0, T)), recs[0].shares);
  eq(Array.from(u.shares.subarray(T, T + 3)), [500, 500, 0]);
  const bars: ActionStallBars = { records: withHeader.subarray(7), typeCount: T, typeNames: STALL_TYPES.map((x) => x[0]), typeColors: STALL_TYPES.map((x) => x[1]) };
  const idx = indexStallBars(bars, a);
  eq(idx.index.n, 3, "unknown action dropped");
  eq(Array.from(idx.index.ids), [1, 0, 2], "sorted by action start");
  eq([idx.recordOf[5], idx.recordOf[2], idx.recordOf[9], idx.recordOf[3]], [0, 1, 2, -1]);
  eq([isLowConfidence(idx, 0), isLowConfidence(idx, 1), isLowConfidence(idx, 2)], [false, true, true]);
  eq(topStalls(idx, 0, 5).map((x) => [x.type, Math.round(x.pct)]), [[6, 87], [16, 6], [5, 5], [0, 2]]);
  eq(topStalls(idx, 1, 1).map((x) => x.type), [0], "ties: lower type first");
  const tops = new Float64Array(T);
  eq(barStack(idx, 0, tops), 1000);
  near(tops[5], 0.07, 1e-9);
  near(tops[6], 0.94, 1e-9);
  near(tops[T - 1], 1, 1e-9);
  // GPU packing: tops as unorm16, monotone, last = 1; hatched bit for low-confidence records
  const words = packStallBarsGpu(idx, a);
  const W = barWords(T);
  eq(words.length, 3 * W);
  for (let p = 0; p < 3; p++) {
    const rec = idx.index.ids[p];
    eq(words[p * W + 3] >>> 24, isLowConfidence(idx, rec) ? 1 : 0, "hatch bit");
    let prev = 0;
    for (let k = 0; k < T; k++) {
      const q = (words[p * W + 4 + (k >> 1)] >>> ((k & 1) * 16)) & 0xffff;
      ok(q >= prev, "tops not monotone");
      prev = q;
    }
    eq(prev, 65535, "last top");
    const [hi, lo] = splitTime(a.start[idx.actionId[rec]]);
    eq(new Int32Array(words.buffer, words.byteOffset)[p * W], hi);
    near(new Float32Array(words.buffer, words.byteOffset)[p * W + 1], lo, 0.01);
  }
  // hit testing on the bars rows (strip and expanded), then a lane category row
  const slots = buildCategorySlots(cats);
  const st = layoutRows(model.staticRows, DEFAULT_ROWS);
  const cr = layoutCategoryRows(slots, cats, cats.map(() => "expanded"), contentHeight(st));
  const rows = st.concat(cr);
  const scene: CategoryScene = { cats, slot0: [], data: cats.map(() => null), bars: idx, gaps: [] };
  cr.forEach((r, i) => {
    if (r.kind === "catSummary") scene.slot0[r.cat] = st.length + i;
  });
  for (const k of [0, 1]) {
    const r = rows[scene.slot0[2] + k];
    const t = (a.start[9] + a.end[9]) / 2;
    eq(hitAt(model, rows, r.y + r.h / 2, t, 0, scene).target, { kind: "stallBar", id: 2, row: scene.slot0[2] + k });
    // no bar (action 3 has none) → the category itself
    eq(hitAt(model, rows, r.y + r.h / 2, (a.start[3] + a.end[3]) / 2, 0, scene).target, { kind: "category", id: 2, row: scene.slot0[2] + k });
  }
  const pr = rows[scene.slot0[0] + 3];
  eq(hitAt(model, rows, pr.y + 2, 1000, 0, scene).target, { kind: "category", id: 0, row: scene.slot0[0] + 3 });
  // without a scene, category rows hit nothing
  eq(hitAt(model, rows, pr.y + 2, 1000, 0).target, null);
});

test("category draw plan and descriptors", () => {
  const scene: CategoryScene = { cats, slot0: [], data: cats.map(() => null), bars: null, gaps: [] };
  let s0 = 100;
  cats.forEach((c, i) => {
    scene.slot0[i] = s0;
    s0 += 1 + c.rows.length;
  });
  const { draws, table } = planCategoryDraws(scene);
  eq(draws.length, buildCategorySlots(cats).length, "one draw per slot");
  eq(draws.map((d) => d.row), draws.map((_, i) => 100 + i), "rows in slot order");
  const kinds = draws.filter((d) => d.catRow < 0).map((d) => d.kind);
  eq(kinds, [CAT_KIND.argmax, CAT_KIND.argmax, CAT_KIND.bars, CAT_KIND.max, CAT_KIND.lines, CAT_KIND.stack]);
  const stall = draws.find((d) => d.cat === 1 && d.catRow === 0)!;
  eq([stall.kind, stall.n, stall.flags, stall.maxSeries], [CAT_KIND.stack, 19, 1, 18]);
  // table: series index + colour per entry
  for (let k = 0; k < stall.n; k++) {
    eq(table[(stall.tabOff + k) * 4], k);
    eq(table[(stall.tabOff + k) * 4 + 1], cats[1].series[k].u32);
  }
  const mem = draws.find((d) => d.cat === 3 && d.catRow === 0)!;
  eq([mem.n, Array.from(table.subarray(mem.tabOff * 4, mem.tabOff * 4 + 12)).filter((_, i) => i % 4 === 0)], [3, [0, 4, 6]]);
  near(mem.invMax, 0.01, 1e-12);
  eq(draws.find((d) => d.cat === 2 && d.catRow < 0)!.n, 0, "no bars yet");
  // descriptors: envelope timing per category, 256 B apart
  const e = env(5e9 + 123.25, 5e9 + 1e6, 2000, 19, () => [1, 2, 3]);
  scene.data[1] = e;
  const buf = packCatDescs(draws, scene.data, 13);
  eq(buf.byteLength, draws.length * CAT_DESC_STRIDE);
  const i = draws.indexOf(stall);
  const o = (i * CAT_DESC_STRIDE) / 4;
  const [hi, lo] = splitTime(e.t0);
  eq(new Int32Array(buf)[o], hi);
  near(new Float32Array(buf)[o + 1], lo, 1e-3);
  near(new Float32Array(buf)[o + 2], (e.t1 - e.t0) / 2000, 1e-3);
  eq(Array.from(new Uint32Array(buf).subarray(o + 3, o + 10)), [2000, 19, stall.tabOff, 19, stall.row, CAT_KIND.stack, 1]);
  eq(new Uint32Array(buf)[o + 11], 13);
  // veils: one rect per gap per slot
  scene.gaps = analysedGaps([{ startNs: 10, endNs: 20 }], 100);
  eq(buildCategoryVeils(scene, draws.length).length / WORDS, 2 * draws.length);
});

test("synth categories: realistic correlations, windows, bars", () => {
  const tr = synthTrace({ frames: 60 });
  const sc = synthCategories(tr);
  const m = buildModel(tr.data);
  const D = tr.data.durationNs;
  eq(sc.windows, [{ startNs: D * 0.2, endNs: D * 0.8 }]);
  const B = 4000;
  const envs = synthCategoryEnvelopes(sc, 0, D, B, 2);
  eq(Object.keys(envs), ["pipes", "stalls", "memory", "divergence", "occupancy"]);
  for (const [id, e] of Object.entries(envs)) {
    const S = catDefs.find((d) => d.id === id)!.series.length;
    eq(e.data.length, B * S * 3, id);
    eq(envSeries(e), S);
  }
  // outside the analysed window: no data; inside: min ≤ mean ≤ max
  const st = envs.stalls;
  ok(Number.isNaN(envValue(st, 19, 10, 0, 1)) && Number.isNaN(envValue(st, 19, B - 10, 0, 1)), "data outside window");
  let ordered = 0;
  for (let b = 0; b < B; b++)
    for (let s = 0; s < 19; s++) {
      const [lo, mean, hi] = [0, 1, 2].map((k) => envValue(st, 19, b, s, k as 0 | 1 | 2));
      if (mean === mean) {
        ok(lo <= mean + 1e-4 && mean <= hi + 1e-4, "envelope order");
        ordered++;
      }
    }
  ok(ordered > B * 19 * 0.3, `too little data ${ordered}`);
  // top stall per bucket follows the pass type: long scoreboard in memory passes, math throttle in ALU passes
  const h = { series: -1, value: 0 };
  const means = new Float64Array(19);
  const votes = { memory: [0, 0], alu: [0, 0] };
  const bd = D / B;
  const gfx = m.actionIndex.get(0)!;
  const comp = m.actionIndex.get(1)!;
  for (let b = 0; b < B; b++) {
    const t = (b + 0.5) * bd;
    if (t < D * 0.2 || t >= D * 0.8) continue;
    const pg = hitTest(gfx, t, 0);
    const pc = hitTest(comp, t, 0);
    if (pg < 0 || pc >= 0) continue; // graphics only (no async overlap)
    const id = gfx.ids[pg];
    if (!(m.actions.start[id] <= t && t < m.actions.end[id])) continue;
    const kind = sc.kinds[sc.queues[0].prof[pg]];
    if (kind !== "memory" && kind !== "alu") continue;
    bucketMeans(st, 19, b, means);
    heatOf(means, cats[1], h);
    const want = kind === "memory" ? 0 : 3; // Long Scoreboard / Math Pipe Throttle
    votes[kind][h.series === want ? 0 : 1]++;
  }
  ok(votes.memory[0] > 20 && votes.memory[0] > votes.memory[1] * 4, `memory passes: ${votes.memory}`);
  ok(votes.alu[0] > 0 && votes.alu[0] > votes.alu[1] * 4, `alu passes: ${votes.alu}`);
  // bars: inside the window only, some low-sample and mixed ones
  const bi = indexStallBars(sc.bars, m.actions);
  ok(bi.count > 300, `bars ${bi.count}`);
  let low = 0;
  let mixed = 0;
  for (let r = 0; r < bi.count; r++) {
    const a = bi.actionId[r];
    ok(m.actions.start[a] >= D * 0.2 && m.actions.end[a] <= D * 0.8, "bar outside window");
    if (bi.samples[r] < LOW_SAMPLES) low++;
    if (bi.flags[r] & 1) mixed++;
    const sum = Array.from(bi.shares.subarray(r * 17, r * 17 + 17)).reduce((x, y) => x + y, 0);
    ok(Math.abs(sum - 1000) <= 17, `shares sum ${sum}`);
  }
  ok(low > 0 && mixed > 0 && low + mixed < bi.count * 0.1, `low ${low} mixed ${mixed}`);
});

test("perf: category envelopes and stall bars at 100k actions, 54 series × 7.6k buckets", () => {
  const big = synthTrace({ frames: 3000 });
  const t0 = performance.now();
  const sc = synthCategories(big);
  const tCat = performance.now() - t0;
  const m = buildModel(big.data);
  const t1 = performance.now();
  const bi = indexStallBars(sc.bars, m.actions);
  const words = packStallBarsGpu(bi, m.actions);
  const tBars = performance.now() - t1;
  const D = big.data.durationNs;
  const t2 = performance.now();
  const envs = synthCategoryEnvelopes(sc, D * 0.3, D * 0.4, 7600, 2);
  const tEnv = performance.now() - t2;
  const bytes = Object.values(envs).reduce((a, e) => a + e.data.byteLength, 0);
  console.log(
    `  categories: synth ${tCat.toFixed(1)} ms · ${bi.count} stall bars index+pack ${tBars.toFixed(1)} ms (${((words.byteLength / 1024) | 0)} KiB) · envelopes 54 × 7600 synth ${tEnv.toFixed(1)} ms (${(bytes / 1048576).toFixed(1)} MiB)`,
  );
  ok(bi.count > 20_000, `bars ${bi.count}`);
});

// ------------------------------------------------------------------------------------------- annotations

test("annotations: lane packing, row height, hit testing, row slot between queues and categories", () => {
  eq(buildAnnotationScene(null), null);
  const empty = buildAnnotationScene({ label: "Insights", items: [] })!;
  eq([empty.lanes, annotationRowHeight(empty)], [0, 0], "no spans: height 0");
  const sc = buildAnnotationScene({
    label: "Insights",
    items: [
      { id: 10, spans: [100, 200, 1000, 1100], color: "#f85149", title: "A" },
      { id: 11, spans: [150, 180], color: "#e3b341", title: "B" }, // overlaps A → lane 1
      { id: 12, spans: [300, 400], color: "#4c9ffe", title: "C" }, // free in lane 0
      { id: 13, spans: [500, 450, NaN, 1], color: "#4c9ffe", title: "D" }, // reversed pair fixed, NaN dropped
      { id: 14, spans: [], color: "#4c9ffe", title: "E" },
    ],
  })!;
  eq(Array.from(sc.lane), [0, 1, 0, 0, 0]);
  eq(sc.lanes, 2);
  eq(sc.start.length, 5, "spans kept");
  eq([sc.itemOf.get(12), sc.itemOf.get(14)], [2, 4]);
  eq(annotationRowHeight(sc), Math.max(ANN_MIN_H, 2 * ANN_PAD + 2 * ANN_LANE_H));
  eq(annotationHull(sc, 0), [100, 1100]);
  eq(annotationHull(sc, 4), null);
  const h = annotationRowHeight(sc);
  // lane under the mouse wins; the other lane is the fallback
  const top = annotationLaneRect(sc, 0, h)[0] + 1;
  const bottom = annotationLaneRect(sc, 1, h)[0] + 1;
  eq(sc.spanItem[annotationAt(sc, 160, 0, top, h)], 0);
  eq(sc.spanItem[annotationAt(sc, 160, 0, bottom, h)], 1);
  eq(sc.spanItem[annotationAt(sc, 350, 0, bottom, h)], 2, "fallback to lane 0");
  eq(sc.spanItem[annotationAt(sc, 470, 0, top, h)], 3);
  eq(annotationAt(sc, 2000, 10, top, h), -1);
  eq(sc.spanItem[annotationAt(sc, 1105, 10, top, h)], 0, "tolerance");
  // more overlapping items than lanes share the last lane
  const many = buildAnnotationScene({ label: "x", items: Array.from({ length: 7 }, (_, i) => ({ id: i, spans: [0, 10], color: "#fff", title: "" })) })!;
  eq([many.lanes, Math.max(...many.lane)], [ANN_MAX_LANES, ANN_MAX_LANES - 1]);

  // row slot: under the static rows, categories after it, hit tested as "annotation"
  const st = layoutRows(model.staticRows, DEFAULT_ROWS);
  const ar = annotationRow(contentHeight(st), sc, "Insights");
  eq([ar.kind, ar.h, ar.visible, ar.groupStart], ["annotations", h, true, true]);
  eq(ar.y, contentHeight(st) + GROUP_GAP);
  const collapsed = annotationRow(contentHeight(st), empty, "Insights");
  eq([collapsed.h, collapsed.visible, collapsed.y], [0, false, contentHeight(st)], "empty: zero height, no gap");
  const head = st.concat(ar);
  const slots = buildCategorySlots(cats);
  const cr = layoutCategoryRows(slots, cats, cats.map(() => "collapsed"), ar.y + ar.h);
  const rows = withLaneRows(head.concat(cr), ["SM Throughput"]);
  ok(cr.every((r) => r.y >= ar.y + ar.h), "categories below the annotation row");
  const t = 160;
  eq(hitAt(model, rows, ar.y + top, t, 0, null, sc).target, { kind: "annotation", id: annotationAt(sc, t, 0, top, h), row: st.length });
  eq(hitAt(model, rows, ar.y + top, t, 0, null, null).target, null, "no scene: nothing");
  eq(hitAt(model, rows, ar.y + top, 5000, 0, null, sc).target, null, "empty space");
  const rows0 = st.concat(collapsed, layoutCategoryRows(slots, cats, cats.map(() => "collapsed"), collapsed.y));
  ok(rowAt(rows0, collapsed.y) !== st.length, "zero-height annotation row is never returned by rowAt");
});

test("rowsShowingMetric: lanes, category series, stall-bar types", () => {
  const st = layoutRows(model.staticRows, DEFAULT_ROWS);
  const slots = buildCategorySlots(cats);
  const modes: CategoryMode[] = cats.map(() => "expanded");
  const cr = layoutCategoryRows(slots, cats, modes, contentHeight(st));
  const rows = withLaneRows(st.concat(cr), ["SM Throughput", "VRAM Total Bandwidth"]);
  const scene: CategoryScene = { cats, slot0: [], data: cats.map(() => null), bars: null, gaps: [] };
  eq(rowsShowingMetric(null, rows, ["SM Throughput"], scene), []);
  const laneRow = rows.findIndex((r) => r.kind === "lane" && r.lane === 1);
  ok(rowsShowingMetric("vram total bandwidth", rows, ["SM Throughput", "VRAM Total Bandwidth"], scene).includes(laneRow), "lane matched case-insensitively");
  // a category series: its summary strip and the expanded rows drawing it
  const ci = cats.findIndex((c) => c.kind !== "actionBars" && c.series.length > 0);
  const series = cats[ci].series[0];
  const hit = rowsShowingMetric(series.key, rows, [], scene);
  const summary = rows.findIndex((r) => r.kind === "catSummary" && r.cat === ci);
  ok(hit.includes(summary), "summary strip of the category");
  ok(hit.every((ri) => rows[ri].cat === ci || rows[ri].kind === "lane"), "only that category");
  const withRow = rows.findIndex((r) => r.kind === "catLane" && r.cat === ci && cats[ci].rows[r.catRow].series.includes(0));
  if (withRow >= 0) ok(hit.includes(withRow), "expanded row drawing the series");
  // hidden category rows are never returned
  const hidden = layoutCategoryRows(slots, cats, cats.map(() => "hidden"), contentHeight(st));
  eq(rowsShowingMetric(series.key, st.concat(hidden), [], scene), []);
});

test("metric rows: click targets and the active metric's rows", () => {
  const defs = [
    {
      id: "mv:overview:units",
      name: "Unit throughput",
      kind: "lanes" as const,
      series: ["3.0", "5.0", "7.0.stall"].map((key) => ({ key, name: key, unit: "%", maxValue: 100 })),
      metricSeries: true,
    },
    { id: "mv:overview:warps", name: "Warps", kind: "stacked" as const, series: ["8.0", "9.0"].map((key) => ({ key, name: key, unit: "warps", maxValue: 48 })), metricSeries: true },
    { id: "plain", name: "Plain", kind: "lanes" as const, series: [{ key: "3.0", name: "same key, not a metric category", unit: "%", maxValue: 100 }] },
  ];
  const mc = resolveCategories(defs);
  ok(mc[0].metricSeries && mc[1].metricSeries && !mc[2].metricSeries, "metricSeries resolved");
  const st = layoutRows(model.staticRows, DEFAULT_ROWS);
  const slots = buildCategorySlots(mc);
  const rowsOf = (modes: CategoryMode[]) => withLaneRows(st.concat(layoutCategoryRows(slots, mc, modes, contentHeight(st))), ["A", "B"]);
  const rows = rowsOf(["expanded", "expanded", "expanded"]);
  const scene: CategoryScene = { cats: mc, slot0: [], data: mc.map(() => null), bars: null, gaps: [] };
  const keys = [{ metricIndex: 1, subIndex: 0 }, { metricIndex: 3, subIndex: 0 }];
  const laneRow = (cat: number, series: number) => rows.findIndex((r) => r.kind === "catLane" && r.cat === cat && mc[cat].rows[r.catRow].series.includes(series));
  // click targets
  eq(metricTargetOf(laneRow(0, 1), rows, keys, scene), { kind: "series", category: "mv:overview:units", key: "5.0" });
  eq(metricTargetOf(laneRow(1, 0), rows, keys, scene), null, "stacked row: no band known (gutter)");
  eq(metricTargetOf(laneRow(1, 0), rows, keys, scene, 1), { kind: "series", category: "mv:overview:warps", key: "9.0" });
  eq(metricTargetOf(laneRow(2, 0), rows, keys, scene), null, "not a metric category");
  eq(metricTargetOf(rows.findIndex((r) => r.kind === "catSummary" && r.cat === 0), rows, keys, scene), null, "the header strip toggles, never selects");
  const lane1 = rows.findIndex((r) => r.kind === "lane" && r.lane === 1);
  eq(metricTargetOf(lane1, rows, keys, scene), { kind: "lane", key: keys[1] });
  // the active metric: lanes by key, metric categories by series key (never the plain category)
  eq(activeMetricRows(null, rows, keys, scene), []);
  eq(activeMetricRows({ laneKey: keys[1], seriesKey: "3.0" }, rows, keys, scene), [laneRow(0, 0), lane1].sort((a, b) => a - b));
  eq(activeMetricRows({ laneKey: null, seriesKey: "9.0" }, rows, keys, scene), [laneRow(1, 1)]);
  // collapsed category: its summary strip carries the mark
  const col = rowsOf(["collapsed", "expanded", "expanded"]);
  eq(activeMetricRows({ laneKey: null, seriesKey: "5.0" }, col, keys, scene), [col.findIndex((r) => r.kind === "catSummary" && r.cat === 0)]);
  eq(activeMetricRows({ laneKey: null, seriesKey: "5.0" }, rowsOf(["hidden", "expanded", "expanded"]), keys, scene), [], "hidden: nothing");
});

test("shaders in flight: total-intensity strip, band lookup, present series, selection hit, GPU flag", () => {
  // three shaders in % of warp slots, unnormalised stack up to 100 %, strip = dominant shader by total occupancy
  const defs = [
    {
      id: "shaders",
      name: "Shaders in flight",
      kind: "stacked" as const,
      series: [0, 1, 2].map((i) => ({ key: `shader:${i}`, name: `s${i}`, unit: "%", maxValue: 100, color: rgbHex(shaderColor(i)), detail: `s${i}_0xabc`, alt: { factor: 0.48, unit: "warps/SM" } })),
      rows: [{ kind: "stacked" as const, name: "% of warp slots", series: [0, 1, 2], normalize: false, maxValue: 100, unit: "%" }],
      summary: { kind: "argmax" as const, totalMax: 100 },
      selectable: true,
      tipPresentOnly: true,
      tipTotal: "Warp slots in use",
    },
  ];
  const [c] = resolveCategories(defs);
  ok(c.selectable && c.tipPresentOnly && c.tipTotal === "Warp slots in use" && c.residentsFrom === "", "flags resolved");
  eq([c.summary.kind, c.summary.totalMax, c.summary.normalize], ["argmax", 100, false]);
  eq([c.series[0].detail, c.series[0].alt], ["s0_0xabc", { factor: 0.48, unit: "warps/SM" }]);
  ok(resolveCategories([{ ...defs[0], summary: { kind: "argmax" } }])[0].summary.totalMax === 0, "no totalMax by default");
  // dominant = shader 1 (30 %), brightness = total 50 % / 100
  const h = { series: -1, value: 0 };
  heatOf([15, 30, 5], c, h);
  eq([h.series, h.value], [1, 0.5]);
  heatOf([NaN, NaN, NaN], c, h);
  eq([h.series, h.value], [-1, 0]);
  // band lookup: stack 15 | 30 | 5 of 100
  const row = c.rows[0];
  eq(stackSeriesAt([15, 30, 5], row.series, false, 100, 0.1), 0);
  eq(stackSeriesAt([15, 30, 5], row.series, false, 100, 0.2), 1);
  eq(stackSeriesAt([15, 30, 5], row.series, false, 100, 0.47), 2);
  eq(stackSeriesAt([15, 30, 5], row.series, false, 100, 0.6), -1); // above the stack
  eq(stackSeriesAt([0, 30, 5], row.series, false, 100, 0.0), 1); // empty bands are skipped
  eq(stackSeriesAt([15, 30, 5], row.series, false, 100, -0.1), -1);
  // envelope with 2 buckets: present series sorted by mean
  const data = new Float32Array([0, 15, 20, 0, 30, 40, 0, 5, 5, 0, 0, 0, NaN, NaN, NaN, 0, 0, 0]);
  const env: CategoryEnvelope = { t0: 0, t1: 200, buckets: 2, data };
  eq(presentSeries(env, 3, 0), [[1, 30], [0, 15], [2, 5]]);
  eq(presentSeries(env, 3, 1), []);
  eq(presentSeries(env, 3, 5), []);
  // hit: summary strip → dominant; expanded stacked row → band under the cursor; gap → none
  const slots = buildCategorySlots([c]);
  const rows = layoutCategoryRows(slots, [c], ["expanded"], 0);
  const scene: CategoryScene = { cats: [c], slot0: [0], data: [env], bars: null, gaps: [[150, 1e9]] };
  eq(categorySeriesAt(scene, rows, 0, rows[0].h / 2, 50), 1);
  const lane = rows[1];
  const yAt = (frac: number) => lane.h * 0.96 - frac * lane.h * 0.92; // CAT_Y.stack = [0.04, 0.96]
  eq(categorySeriesAt(scene, rows, 1, yAt(0.05), 50), 0);
  eq(categorySeriesAt(scene, rows, 1, yAt(0.3), 50), 1);
  eq(categorySeriesAt(scene, rows, 1, yAt(0.9), 50), -1);
  eq(categorySeriesAt(scene, rows, 1, yAt(0.3), 160), -1); // not analysed
  eq(categorySeriesAt({ ...scene, data: [null] }, rows, 1, yAt(0.3), 50), -1); // not loaded
  // GPU strip: bit 1 = total intensity, invMax = 1 / totalMax
  const { draws } = planCategoryDraws(scene);
  const strip = draws.find((d) => d.catRow === -1)!;
  eq([strip.kind, strip.flags, strip.invMax], [CAT_KIND.argmax, 2, 0.01]);
  // shader colours: distinct neighbours, valid hex
  const hexes = Array.from({ length: 24 }, (_, i) => rgbHex(shaderColor(i)));
  ok(hexes.every((x) => /^#[0-9a-f]{6}$/.test(x)), "hex colours");
  ok(new Set(hexes).size === 24, "24 distinct shader colours");
  eq(shaderColor(5), shaderColor(5));
});

test("frameStep: every frame when wide, thinned to 1/2/5 steps when narrow", () => {
  const n = 100, d = 1000;
  const m = { frameStart: new Float64Array(n).map((_, i) => i * d), frameEnd: new Float64Array(n).map((_, i) => (i + 1) * d) };
  eq(frameStep(m, 0, n, 40 / d), 1); // 40 px per frame
  eq(frameStep(m, 0, n, 34 / d), 1);
  eq(frameStep(m, 0, n, 20 / d), 2); // 20 px: 40/20 = 2
  eq(frameStep(m, 0, n, 3 / d), 20); // 40/3 ≈ 13.3 → 20
  eq(frameStep(m, 5, 5, 1), 1); // empty range
});

test("metric view categories: greyed where not stored (own coverage, 'loading…')", () => {
  eq(spanGaps([10, 20, 30, 40], 0, 50), [[0, 10], [20, 30], [40, 50]]);
  eq(spanGaps([0, 25, 20, 50], 0, 50), [], "overlapping spans cover it");
  eq(spanGaps([], 5, 9), [[5, 9]], "nothing stored");
  eq(spanGaps([0, 100], 30, 30), [], "empty range");
  const defs = [
    { id: "pipes", name: "SM pipes", kind: "lanes" as const, series: [{ key: "a", name: "a", unit: "%", maxValue: 100 }] },
    { id: "mv:memory:mem_vram", name: "VRAM", kind: "lanes" as const, series: [{ key: "7.0", name: "VRAM", unit: "% of peak", maxValue: 100 }, { key: "8.0", name: "Read", unit: "% of peak", maxValue: 100 }], gapLabel: "loading…" },
  ];
  const cats = resolveCategories(defs);
  eq([cats[0].ownCoverage, cats[0].gapLabel, cats[1].ownCoverage, cats[1].gapLabel], [false, "not analysed", true, "loading…"]);
  const e = (loaded?: number[]) => ({ t0: 0, t1: 100, buckets: 10, data: new Float32Array(10 * 2 * 3), ...(loaded ? { loaded } : {}) });
  const scene: CategoryScene = { cats, slot0: [50, 52], data: [null, null], bars: null, gaps: analysedGaps([{ startNs: 10, endNs: 20 }], 100) };
  eq(categoryGaps(scene, 0), scene.gaps, "breakdown category: the analysis gaps");
  eq(categoryGaps(scene, 1), [], "view category without an envelope: nothing greyed (the row says loading…)");
  scene.data[1] = e([0, 40, 60, 80]);
  eq(categoryGaps(scene, 1), [[40, 60], [80, 100]], "view category: the parts of its envelope not stored");
  scene.data[1] = e();
  eq(categoryGaps(scene, 1), [], "no `loaded` spans: all stored");
  // veils: the analysis gaps on the breakdown category's rows, the not-stored spans on the view category's rows
  scene.data[1] = e([0, 40]);
  const v = buildCategoryVeils(scene, 2 + 3);
  eq(v.length / WORDS, scene.gaps.length * 2 + 1 * 3, "per category: its gaps × its row slots");
  // hit testing skips greyed spans of the view category only
  const rows: Parameters<typeof categorySeriesAt>[1][number][] = [];
  for (let i = 0; i < 55; i++) rows.push({ kind: "queue", y: i * 10, h: 10 } as unknown as Parameters<typeof categorySeriesAt>[1][number]);
  rows[52] = { kind: "catLane", cat: 1, catRow: 0, y: 520, h: 30 } as unknown as Parameters<typeof categorySeriesAt>[1][number];
  eq(categorySeriesAt(scene, rows, 52, 15, 70), -1, "inside a not-stored span: nothing under the cursor");
});

function activityCols(): GpuActivityCols {
  // submits [0,100) [300,400) [1300,1400) [1600,1700) µs-ish (ns units ×1000 below); gaps 200, 900 (outlier), 200
  const k = 1000;
  return {
    stats: {
      engines: ["3D Engine Activity"], engineMask: 1, engineStoredPct: 100, gridSamples: 300, samplesOutside: 50, samplesOutsideActive: 8,
      samplesInside: 200, samplesInsideIdle: 2, bursts: 3, burstsInSubmit: 0, burstsBoundary: 2, burstsElsewhere: 1, burstsPeriodic: 0,
      longestBurstNs: 18 * k, longestElsewhereNs: 12 * k, periodNs: null, hasSubmits: true, medianGapNs: 200 * k, p90GapNs: 900 * k,
      outlierThresholdNs: 600 * k, busySpanNs: 1700 * k,
    },
    notes: [],
    gapStart: [50 * k, 100 * k, 400 * k, 1400 * k],
    gapEnd: [60 * k, 300 * k, 1300 * k, 1600 * k],
    gapKind: [1, 0, 0, 0],
    gapOutlier: [0, 0, 1, 0],
    gapPrev: [3, 0, 1, 2],
    gapNext: [4, 1, 2, 3],
    gapActiveNs: [0, 18 * k, 12 * k, 0],
    burstStart: [280 * k, 700 * k, 1280 * k],
    burstEnd: [298 * k, 712 * k, 1298 * k],
    burstPlace: [1, 2, 1],
    burstPeriodic: [0, 0, 0],
    burstEngines: [1, 9, 1],
    burstPeak: [40, 60, 50],
    burstEdgeNs: [2 * k, 300 * k, 2 * k],
    preemptStart: [20 * k],
    preemptEnd: [32 * k],
    preemptAction: [7],
  };
}

test("GPU activity: scene, idle totals, outlier gap, hit testing, row slot", () => {
  eq(buildActivityScene(null), null, "no columns: no scene");
  const sc = buildActivityScene(activityCols())!;
  eq([...sc.outliers], [2], "the outlier gap is indexed (drawn at every zoom)");
  // gap lookup: inside gaps, none on actions
  eq(gapAt(sc, 55_000), 0, "inside-submit gap");
  eq(gapAt(sc, 800_000), 2, "the outlier gap");
  eq(gapAt(sc, 350_000), -1, "inside a submit's action: no gap");
  // idle totals over the whole trace and clipped
  const all = idleTotals(sc, 0, 1_700_000);
  eq(all.betweenNs, 200_000 + 900_000 + 200_000, "between submits");
  eq(all.betweenCount, 3);
  eq(all.insideNs, 10_000, "inside submits");
  eq(all.insideCount, 1);
  eq(all.longest, 2, "longest = the outlier");
  eq(all.outliers, [2]);
  eq(all.bursts, 3);
  eq(all.burstsElsewhere, 1);
  eq(all.preemptSpans, 1);
  const part = idleTotals(sc, 500_000, 1_350_000);
  eq(part.betweenNs, 800_000, "the outlier clipped to the range");
  eq(part.betweenCount, 1);
  eq(part.longest, 2, "longest is the whole gap overlapping the range");
  eq(part.bursts, 2, "bursts overlapping the range");
  eq(idleTotals(sc, 2_000_000, 3_000_000).betweenCount, 0, "after the trace: nothing");
  // burst / preemption hit test: upper lane prefers bursts, lower lane prefers preemption spans
  eq(activityAt(sc, 705_000, 0, 5), { kind: "burst", id: 1 });
  eq(activityAt(sc, 25_000, 0, ACTIVITY_PREEMPT_Y[0] + 1), { kind: "preempt", id: 0 });
  eq(activityAt(sc, 25_000, 0, 2), { kind: "preempt", id: 0 }, "no burst there: the preemption span");
  eq(activityAt(sc, 1_000_000, 0, 5), null);
  // colours: boundary vs elsewhere
  eq(burstColor(sc, 0), ACTIVITY_COLORS.boundary);
  eq(burstColor(sc, 1), ACTIVITY_COLORS.elsewhere);
  // tooltips
  const gt = gapTip(sc, 2, (w, id) => `${w} ${id}`);
  ok(gt[0].includes("between submits") && gt[1].startsWith("OUTLIER: 4.5×"), gt.join(" | "));
  ok(gt[2] === "after submit 1 · before submit 2", gt[2]);
  ok(gt.some((l) => l.includes("no CPU-side data")), "CPU note");
  const bt = burstTip(sc, 1);
  ok(bt[1].startsWith("away from the app's submits") && bt[2].includes("3D front end, sync copy engine"), bt.join(" | "));
  // the row slot: kind "activity", a group gap above
  const r = activityRow(100);
  eq(r.kind, "activity");
  ok(r.y > 100 && r.h === 22 && r.label === "GPU outside app");
});

test("GPU activity on the renderer's hit test: gaps under the action rows, the activity row", () => {
  const sc = buildActivityScene(activityCols())!;
  const st = [0, 300_000];
  const en = [100_000, 400_000];
  const idx = buildSpanIndex([0, 1], (i) => st[i], (i) => en[i]);
  const rows = [
    { kind: "actions", y: 0, h: 20, queueRow: 0, depth: 0, lane: -1, rangeKind: -1, cat: -1, catRow: -1, visible: true },
    activityRow(20),
  ] as unknown as Parameters<typeof hitAt>[1];
  const m = { actionIndex: new Map([[0, idx]]) } as unknown as Parameters<typeof hitAt>[0];
  eq(hitAt(m, rows, 10, 50_000, 0, null, null, sc).target, { kind: "action", id: 0 }, "an action wins over the gap");
  eq(hitAt(m, rows, 10, 800_000, 0, null, null, sc).target, { kind: "gap", id: 2, row: 0 }, "between actions: the idle gap");
  eq(hitAt(m, rows, 10, 800_000, 0, null, null, null).target, null, "no scene: nothing");
  const ay = rows[1].y + 4;
  eq(hitAt(m, rows, ay, 1_290_000, 0, null, null, sc).target, { kind: "burst", id: 2, row: 1 }, "the activity row: a burst");
  eq(hitAt(m, rows, rows[1].y + ACTIVITY_PREEMPT_Y[0] + 1, 25_000, 0, null, null, sc).target, { kind: "preempt", id: 0, row: 1 }, "the preemption lane");
});

test("drag modes: plain drag selects, shift / alt drag pans, the gutter pans", () => {
  const x = HEADER_W + 50;
  eq(dragModeOf({ shiftKey: false, altKey: false }, x), "select");
  eq(dragModeOf({ shiftKey: true, altKey: false }, x), "pan");
  eq(dragModeOf({ shiftKey: false, altKey: true }, x), "pan");
  eq(dragModeOf({ shiftKey: false, altKey: false }, HEADER_W - 1), "pan");
});

test("selection edges: grabbed within the tolerance, nearer edge of a narrow range, none in the gutter", () => {
  const a = HEADER_W + 100;
  const b = HEADER_W + 300;
  eq(selectionEdgeAt(a + 3, a, b, 4), 0, "start");
  eq(selectionEdgeAt(b - 4, a, b, 4), 1, "end");
  eq(selectionEdgeAt(a + 5, a, b, 4), -1, "inside, off the edges");
  eq(selectionEdgeAt(b + 10, a, b, 4), -1, "outside");
  eq(selectionEdgeAt(a + 1, a, a + 3, 4), 0, "narrow: the nearer edge");
  eq(selectionEdgeAt(a, a, a, 4), 1, "zero width: the end");
  eq(selectionEdgeAt(HEADER_W - 1, HEADER_W - 2, b, 4), -1, "the gutter");
});

test("double-click spans: action, queue range, marker, frame, annotation, gap; none for categories", () => {
  const a = model.actions;
  const a0 = model.actionIndex.get(0)!.ids[10];
  eq(targetSpan(model, { kind: "action", id: a0 }), [a.start[a0], a.end[a0]]);
  const rg = model.ranges;
  const r0 = model.rangeIndex.get(rangeKey(0, RK.pipeline))!.ids[2];
  eq(targetSpan(model, { kind: "range", id: r0 }), [rg.start[r0], rg.end[r0]]);
  const mk = model.data.markers.findIndex((x) => x.endNs > x.startNs);
  if (mk >= 0) eq(targetSpan(model, { kind: "marker", id: mk }), [model.data.markers[mk].startNs, model.data.markers[mk].endNs]);
  eq(targetSpan(model, { kind: "frame", id: 3 }), [model.frameStart[3], model.frameEnd[3]]);
  eq(targetSpan(model, { kind: "frame", id: 1e9 }), null, "unknown frame");
  eq(targetSpan(model, { kind: "category", id: 0, row: 0 }), null, "a category band has no span of its own");
  const ann = { start: Float64Array.of(10, 40), end: Float64Array.of(20, 40) } as unknown as Parameters<typeof targetSpan>[3];
  eq(targetSpan(model, { kind: "annotation", id: 0, row: 0 }, null, ann), [10, 20]);
  eq(targetSpan(model, { kind: "annotation", id: 1, row: 0 }, null, ann), null, "zero-length span: nothing to select");
  const act = { gapStart: Float64Array.of(100), gapEnd: Float64Array.of(250) } as unknown as Parameters<typeof targetSpan>[4];
  eq(targetSpan(model, { kind: "gap", id: 0, row: 0 }, null, null, act), [100, 250]);
});

for (const f of failures) console.log(`FAIL ${f}`);
console.log(`${passed} passed, ${failed} failed`);
if (failed) throw new Error(`${failed} test(s) failed`);
