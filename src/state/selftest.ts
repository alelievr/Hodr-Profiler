// Self-test of the pure logic and of the store + actions flow against the mock backend.
// Run with `npm test` (plain Node ≥ 23 strips the TypeScript types; no test framework, no DOM).

import * as AW from "./analyseWindow.ts";
import { migrateLegacyStorage } from "./storageMigration.ts";
import * as SR from "./selRange.ts";
import { computeStats, histogram, quantileSorted } from "./math.ts";
import { classifyCv, fileStem, formatCv, formatDuration, formatUs, formatValue, parseArgs } from "../panels/format.ts";
import { buildPassRows, filterPassRows, metricSortCol, passDisplayLabel, sortPassRows } from "./passRows.ts";
import { createStore } from "./store.ts";
import { buildTraceIndex, passActionLabel, pickPassAction } from "./traceIndex.ts";
import { buildRangeIndex, pipelineAt, rangeDebugName, rangeKind, rangeName } from "./rangeIndex.ts";
import { mockInvoke, mockActionColumns, mockActions, mockApiModel, passStats, seriesEnvelope, mockTrace, setMockJobSpeed } from "../api/mock.ts";
import type { ApiEventPage, PassBreakdown, PassStats, TraceDetail, TraceMeta } from "../api/types.ts";
import { LABEL_SOURCE_PIPELINE, LABEL_SOURCE_STALLS, RANGE_RECORD_BYTES, passLabelShortNote, passLabelTip } from "../api/types.ts";
import * as AE from "./apiEvents.ts";
import * as SL from "./sourceLinks.ts";
import { metricKeyId } from "../api/types.ts";
import { app } from "./app.ts";
import * as A from "./actions.ts";
import { api } from "../api/client.ts";
import * as C from "./categories.ts";
import * as BD from "./breakdown.ts";
import * as BA from "./breakdownActions.ts";
import { selectionOf } from "./mcpSelection.ts";
import { MOCK_BREAKDOWN_METRICS, MOCK_CATEGORIES, MOCK_STALL_TYPES, mockStallScale } from "../api/mockBreakdown.ts";
import { mockBreakdown, mockMcpSelection } from "../api/mock.ts";
import { CATEGORY_ENVELOPE_HEADER_BYTES, MAX_CATEGORY_BUCKETS, NO_ANALYSIS, NO_STALL, STALL_BARS_HEADER_BYTES, stallBarRecordBytes } from "../api/types.ts";
import type { CategoryDef as TLCategoryDef, CategoryEnvelope } from "../timeline/types.ts";
import { resolveCategories, sourceTag, unpackStallBars } from "../timeline/categories.ts";
import * as IN from "./insights.ts";
import * as AG from "./agent.ts";
import { agent, agentPerf } from "./agent.ts";
import { setMockAgentSpeed, setMockAgentStatus } from "../api/mockAgent.ts";
import type { Insight } from "../api/types.ts";
import * as MV from "./metricViews.ts";
import * as MA from "./metricActions.ts";
import * as EX from "./exactActions.ts";
const stats0 = () => ({ pass: { key: 0, label: "p", queueRow: 0, orderNs: 0 }, durationNs: null, metrics: [] });
import { MOCK_METRIC_DEFS } from "../api/mockMetrics.ts";
import * as CAP from "./capture.ts";
import { predOnThreadsPerWarp, type ShaderBreakdown } from "../api/types.ts";
import { mockResetMetrics } from "../api/mock.ts";

let failures = 0;
let passes = 0;
function check(cond: boolean, what: string): void {
  if (cond) passes++;
  else {
    failures++;
    console.log(`FAIL ${what}`);
  }
}
const near = (a: number, b: number, eps = 1e-9) => Math.abs(a - b) <= eps * Math.max(1, Math.abs(a), Math.abs(b));
const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));
async function until(cond: () => boolean, what: string, timeoutMs = 10000): Promise<void> {
  const t0 = Date.now();
  while (!cond()) {
    if (Date.now() - t0 > timeoutMs) {
      check(false, `timeout waiting for ${what}`);
      return;
    }
    await sleep(5);
  }
}

// ---- math ------------------------------------------------------------------------------------------------
{
  check(quantileSorted([1, 2, 3, 4], 0.5) === 2.5, "median of 1..4");
  check(near(quantileSorted([1, 2, 3, 4], 0.05), 1.15), "p5 linear interpolation");
  check(near(quantileSorted([10], 0.95), 10), "quantile of single value");
  const s = computeStats([4, 1, 3, 2, null, NaN])!;
  check(s.n === 4 && s.min === 1 && s.max === 4 && s.mean === 2.5, "stats basic");
  check(near(s.cv, Math.sqrt(1.25) / 2.5), "stats cv = stddev_pop / mean");
  check(computeStats([]) === null && computeStats([null]) === null, "stats empty → null");
  check(computeStats([0, 0])!.cv === 0, "cv of all-zero values is 0");
  const h = histogram([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10], 5);
  check(h.counts.reduce((a, b) => a + b, 0) === 11 && h.counts[4] === 3, "histogram counts incl. max in last bin");
}

// ---- formatting / classification -------------------------------------------------------------------------
{
  check(formatUs(312) === "0.312", `formatUs 312 → ${formatUs(312)}`);
  check(formatUs(5234) === "5.23", `formatUs 5234 → ${formatUs(5234)}`);
  check(formatUs(45_640) === "45.6", `formatUs 45640 → ${formatUs(45_640)}`);
  check(formatUs(999_600) === "1000", `formatUs 999600 → ${formatUs(999_600)}`);
  check(formatUs(null) === "–", "formatUs null");
  check(formatDuration(6086) === "6.09 µs", `formatDuration 6086 → ${formatDuration(6086)}`);
  check(formatDuration(2.1e9) === "2.100 s", `formatDuration 2.1e9 → ${formatDuration(2.1e9)}`);
  check(formatValue(87.345) === "87.3" && formatValue(3.14159) === "3.14" && formatValue(null) === "–", "formatValue");
  check(formatCv(0.032) === "3.2%" && formatCv(1.42) === "142%", "formatCv");
  check(classifyCv(0.05, 50_000, 6086).cls === "ok", "cv 5% ok");
  check(classifyCv(0.099, 50_000, 6086).cls === "ok", "cv 9.9% ok");
  check(classifyCv(0.15, 50_000, 6086).cls === "rough", "cv 15% rough");
  check(classifyCv(0.25, 50_000, 6086).cls === "rough", "cv 25% rough");
  check(classifyCv(0.26, 50_000, 6086).cls === "noise", "cv 26% noise");
  check(classifyCv(0.01, 12_000, 6086).cls === "noise", "short pass (< 2 sample intervals) is noise even at low cv");
  check(classifyCv(0.01, 12_200, 6086).cls === "ok", "pass of 2 sample intervals is ok");
  check(classifyCv(0.01, 1_000, null).cls === "ok", "no sample interval → cv only");
  check(classifyCv(null, 50_000, 6086).cls === "na", "no stats → n/a");
  check(JSON.stringify(parseArgs(`-w 1920 --scene "C:/my scenes/a.json" -v`)) === JSON.stringify(["-w", "1920", "--scene", "C:/my scenes/a.json", "-v"]), "parseArgs quotes");
  check(JSON.stringify(parseArgs(`  `)) === "[]" && JSON.stringify(parseArgs(`""`)) === `[""]`, "parseArgs empty");
  check(fileStem("C:\\t\\long16000.ngfx-gputrace") === "long16000", "fileStem");
  {
    // renamed localStorage keys: old values copied once, never over a newer value; old keys removed
    const m = new Map<string, string>([["gpu-profiler.colwidths.v1", "{\"a\":1}"], ["gpu-profiler.ui.v1", "old"], ["hodr-profiler.ui.v1", "new"], ["other", "x"]]);
    const ls = {
      get length() { return m.size; },
      key: (i: number) => [...m.keys()][i] ?? null,
      getItem: (k: string) => m.get(k) ?? null,
      setItem: (k: string, v: string) => void m.set(k, v),
      removeItem: (k: string) => void m.delete(k),
    };
    check(migrateLegacyStorage(ls) === 1, "one legacy value copied");
    check(m.get("hodr-profiler.colwidths.v1") === "{\"a\":1}" && m.get("hodr-profiler.ui.v1") === "new" && m.get("other") === "x", "values migrated, newer kept");
    check(![...m.keys()].some((k) => k.startsWith("gpu-profiler.")) && migrateLegacyStorage(ls) === 0, "legacy keys removed, second run a no-op");
    const broken = { get length(): number { throw new Error("denied"); }, key: () => null, getItem: () => null, setItem: () => {}, removeItem: () => {} };
    check(migrateLegacyStorage(broken) === 0, "throwing storage tolerated");
  }
  check(passDisplayLabel("#5 vkCmdDispatch", "TAA · vkCmdDispatch") === "#5 TAA · vkCmdDispatch", "pass label gets the pipeline name");
  check(passDisplayLabel("Frame/GBuffer/vkCmdDrawIndexed #2", "GBuffer · vkCmdDrawIndexed") === "Frame/GBuffer/GBuffer · vkCmdDrawIndexed #2", "marker pass label gets the action label");
  check(passDisplayLabel("#3 vkCmdCopyBuffer", "vkCmdCopyBuffer") === "#3 vkCmdCopyBuffer", "unnamed pipeline: label unchanged");
  check(passDisplayLabel("#3 TAA · vkCmdDispatch", "TAA · vkCmdDispatch") === "#3 TAA · vkCmdDispatch", "label already present: unchanged");
  // labels naming their shaders (store-derived): unchanged by the action label, explained in the tooltip
  check(passDisplayLabel("#26 gather_far · vkCmdDispatch", "gather_far · vkCmdDispatch") === "#26 gather_far · vkCmdDispatch", "shader-named label: unchanged");
  const note = { passKey: 26, apiLabel: "#26 vkCmdDispatch", source: LABEL_SOURCE_STALLS, shaders: ["gather_far"] };
  const tip = passLabelTip(note)!;
  check(tip.startsWith("Named after its shader gather_far: the shaders with shader-profiler stall samples") && tip.includes("API call label: #26 vkCmdDispatch"), tip);
  check(passLabelTip(null) === null && passLabelTip({ ...note, shaders: ["vert_2", "frag"], source: LABEL_SOURCE_PIPELINE })!.startsWith("Named after its shaders vert_2 / frag: the shaders of the pipeline"), "label tip: none / two shaders");
  check(passLabelShortNote(note) === "name from the shader-profiler samples · API: #26 vkCmdDispatch", passLabelShortNote(note));
  const lrows = buildPassRows(
    [{ pass: { key: 26, label: "#26 gather_far · vkCmdDispatch", queueRow: 0, orderNs: 0 }, durationNs: { n: 1, mean: 1, median: 1, p5: 1, p95: 1, min: 1, max: 1, cv: 0 }, metrics: [] }],
    [],
    null,
    undefined,
    (k) => (k === 26 ? tip : null),
  );
  check(lrows[0].labelTip === tip && lrows[0].label === "#26 gather_far · vkCmdDispatch", "pass rows carry the label tooltip");
}

// ---- store -----------------------------------------------------------------------------------------------
{
  const st = createStore({ a: 1, b: [1] });
  let calls = 0;
  const off = st.subscribe(() => calls++);
  st.set({ a: 1 });
  check(calls === 0, "no notify when nothing changed");
  st.set({ a: 2 });
  check(calls === 1 && st.get().a === 2, "notify on change");
  const b = st.get().b;
  st.set((s) => ({ a: s.a + 1 }));
  check(st.get().b === b, "untouched slices keep identity");
  off();
  st.set({ a: 9 });
  check(calls === 2, "unsubscribe");
}

// ---- mock backend math ------------------------------------------------------------------------------------
{
  const list = (await mockInvoke("list_traces")) as TraceMeta[];
  check(list.length >= 2, "mock has traces");
  const meta = list[0];
  const detail = (await mockInvoke("get_trace_detail", { traceId: meta.id })) as TraceDetail;
  check(detail.frames.length === 300 && detail.passes.length === 34, `300 frames × 34 passes (${detail.frames.length} × ${detail.passes.length})`);
  check(detail.metrics.length === 8, "8 metrics");
  check(detail.queues.length === 2, "trace 1 has 2 queues");
  check(detail.contexts.some((c) => !c.isTarget), "foreign context interval");
  check(meta.gpuClocks === "Locked to Base" && meta.sampleIntervalNs === 6086, "clocks + sample interval");
  check(meta.warnings.some((w) => w.startsWith("Some periodic sampling data was dropped")), "dropped-samples warning");
  const cov = (meta.metricCoverageEndNs ?? 0) / meta.durationNs;
  check(cov > 0.44 && cov < 0.46, `coverage ≈ 45% (${(cov * 100).toFixed(1)}%)`);

  const packed = (await mockInvoke("get_actions_packed", { traceId: meta.id })) as ArrayBuffer;
  const idx = buildTraceIndex(detail, packed);
  const cols = mockActionColumns(meta.id);
  check(idx.count === meta.actionCount && idx.count === 300 * 34, "packed count");
  let packOk = true;
  for (let i = 0; i < idx.count; i += 97) {
    if (idx.start[i] !== cols.start[i] || idx.end[i] !== cols.end[i] || idx.pass[i] !== cols.pass[i] || idx.frame[i] !== cols.frame[i]) packOk = false;
  }
  check(packOk, "packed round trip");
  let sorted = true;
  for (let i = 1; i < idx.count; i++) if (idx.start[i] < idx.start[i - 1]) sorted = false;
  check(sorted, "actions sorted by start (id = trace order)");
  check(pickPassAction(idx, detail.passes[3].key, 17, null) !== null && idx.frame[pickPassAction(idx, detail.passes[3].key, 17, null)!] === 17, "pickPassAction prefers frame");
  check(idx.frame[pickPassAction(idx, detail.passes[3].key, null, [40, 50])!] === 40, "pickPassAction honours frame range");

  const keys = detail.metrics.map((m) => m.key);
  const stats = (await mockInvoke("get_pass_stats", { traceId: meta.id, keys })) as PassStats[];
  check(stats.length === 34, "stats for every pass");
  const meds = stats.map((s) => s.durationNs.median);
  check(Math.min(...meds) >= 250 && Math.min(...meds) < 500, `shortest pass ~0.3 µs (${Math.min(...meds).toFixed(0)} ns)`);
  check(Math.max(...meds) > 800_000 && Math.max(...meds) < 1_300_000, `longest pass ~1 ms (${Math.max(...meds).toFixed(0)} ns)`);

  // CV vs duration class.
  const longCv: number[] = [];
  const shortCv: number[] = [];
  for (const s of stats) {
    for (const [, m] of s.metrics) {
      if (!m) continue;
      if (s.durationNs.median >= 10_000) longCv.push(m.cv);
      else if (s.durationNs.median < 5_000) shortCv.push(m.cv);
    }
  }
  const lo = (a: number[]) => Math.min(...a);
  const hi = (a: number[]) => Math.max(...a);
  console.log(`  metric CV: ≥10 µs passes ${(lo(longCv) * 100).toFixed(1)}–${(hi(longCv) * 100).toFixed(1)}%  (n=${longCv.length}); <5 µs passes ${(lo(shortCv) * 100).toFixed(0)}–${(hi(shortCv) * 100).toFixed(0)}% (n=${shortCv.length})`);
  check(lo(longCv) >= 0.005 && hi(longCv) <= 0.055, "≥ 10 µs passes CV within ~1–5%");
  check(lo(shortCv) >= 0.2 && hi(shortCv) <= 3.2, "< 5 µs passes CV within ~20–300%");
  check(hi(shortCv) > 1.0, "some very noisy short passes");

  // pass_stats math matches a direct computation; frame range is inclusive; values null beyond coverage.
  const p = detail.passes[5];
  const ids = cols.byPass.get(p.key)!;
  const sel = Array.from(ids).filter((a) => cols.frame[a] >= 10 && cols.frame[a] <= 20);
  const direct = computeStats(sel.map((a) => cols.end[a] - cols.start[a]))!;
  const ranged = passStats(mockTrace(meta.id), 10, 20, keys).find((s) => s.pass.key === p.key)!;
  check(ranged.durationNs.n === 11 && near(ranged.durationNs.median, direct.median) && near(ranged.durationNs.cv, direct.cv), "ranged stats = direct computation (inclusive range)");
  const late = passStats(mockTrace(meta.id), 250, 299, keys);
  check(late.every((s) => s.metrics.every(([, m]) => m === null)), "no metric values beyond coverage");
  const mixed = passStats(mockTrace(meta.id), 0, 299, keys)[0];
  check(mixed.metrics[0][1] !== null && mixed.metrics[0][1]!.n < mixed.durationNs.n, "values only for frames inside coverage");

  // Series envelope.
  const env = seriesEnvelope(mockTrace(meta.id), keys[0], 0, meta.durationNs, 2000);
  check(env.t.length > 800 && env.t.length <= 2000, `envelope buckets (${env.t.length}) cover ~45%`);
  let envOk = true;
  for (let i = 0; i < env.t.length; i++) {
    if (env.min[i] > env.mean[i] + 1e-4 || env.mean[i] > env.max[i] + 1e-4) envOk = false;
    if (i && env.t[i] <= env.t[i - 1]) envOk = false;
    if (env.t[i] > (meta.metricCoverageEndNs ?? Infinity)) envOk = false;
  }
  check(envOk, "envelope min ≤ mean ≤ max, ascending, within coverage");
  const zoom = seriesEnvelope(mockTrace(meta.id), keys[0], 1_000_000, 1_100_000, 2000);
  check(zoom.t.length > 0 && zoom.t.length <= 2000, "zoomed envelope (bucket < sample interval)");

  // Pass rows.
  const ids2 = detail.metrics.slice(0, 2).map((m) => metricKeyId(m.key));
  const rows = buildPassRows(stats, ids2, meta.sampleIntervalNs);
  const byDur = sortPassRows(rows, { col: "dur", dir: -1 }, ids2);
  check(byDur[0].dur.median >= byDur[1].dur.median && byDur[33].dur.median <= byDur[32].dur.median, "sort by duration desc");
  const byCv = sortPassRows(rows, { col: metricSortCol(ids2[0], "cv"), dir: 1 }, ids2);
  check(byCv[0].metrics[0]!.cv <= byCv[1].metrics[0]!.cv, "sort by metric cv");
  const short = rows.filter((r) => r.dur.median < 2 * 6086);
  check(short.length > 0 && short.every((r) => r.verdicts.every((v) => v.cls === "noise")), "short passes flagged noise");
  const f = filterPassRows(rows, rows[0].label.split("/").pop()!.split(" ")[0].toUpperCase());
  check(f.length > 0 && f.length <= rows.length, "case-insensitive filter");
  check(filterPassRows(rows, "zzzz-none").length === 0, "filter with no match");
  const withNull = buildPassRows(late, ids2, 6086);
  check(sortPassRows(withNull, { col: metricSortCol(ids2[0], "median"), dir: -1 }, ids2).length === withNull.length, "sort with null metrics");
  // pending Nsight values: the cell has no stats and says how many instances wait (never a stand-in)
  const pend = stats.map((p, i) => (i === 0 ? { ...p, metrics: p.metrics.map(([k]) => [k, null] as [typeof k, null]), pending: p.metrics.map(() => 7) } : p));
  const prow = buildPassRows(pend, ids2, 6086);
  check(prow[0].pending.length === ids2.length && prow[0].pending.every((n) => n === 7) && prow[0].metrics.every((m) => m === null), "pending pass row");
  check(prow[1].pending.every((n) => n === 0), "complete pass row has nothing pending");
}

// ---- Nsight-exact values: what the UI asks for, selection first ------------------------------------------
{
  const meta = (await mockInvoke("list_traces", {}) as TraceMeta[])[0];
  const detail = (await mockInvoke("get_trace_detail", { traceId: meta.id })) as TraceDetail;
  const packed = (await mockInvoke("get_actions_packed", { traceId: meta.id })) as ArrayBuffer;
  const index = buildTraceIndex(detail, packed);
  const withVals = detail.metrics.filter((m) => m.hasValues).slice(0, 3);
  const ids = withVals.map((m) => metricKeyId(m.key));
  const trace = { id: meta.id, detail, index } as unknown as Parameters<typeof EX.buildExactRequest>[0]["trace"];
  const base = { trace, tableIds: ids, metricColumns: [], detailLane: null, detailMetricId: ids[1], selection: { passKey: null } as never, frameRange: null };
  check(EX.buildExactRequest({ ...base, trace: null }, { passes: [], cols: [], sortCol: null }) === null, "no trace: no request");
  const passes = detail.passes.map((p) => p.key);
  const sel = passes[3];
  const r = EX.buildExactRequest({ ...base, selection: { passKey: sel } as never, frameRange: [2, 5] }, { passes: passes.slice(0, 4), cols: [ids[0]], sortCol: ids[2] })!;
  check(r.frameStart === 2 && r.frameEnd === 5, "request carries the frame range");
  check(r.groups[0].tier === 0 && JSON.stringify(r.groups[0].passes) === `[${sel}]`, "selected pass first, tier 0");
  check(r.groups[0].lanes[0].metricIndex === withVals[1].key.metricIndex && r.groups[0].lanes.length === 3, "selected pass: charted lane first, then every column once");
  check(r.groups[1].tier === 1 && !r.groups[1].passes.includes(sel) && r.groups[1].passes.length === 3 && r.groups[1].lanes.length === 1, "visible rows x visible columns, tier 1");
  const last = r.groups[r.groups.length - 1];
  check(last.tier === 2 && last.lanes.length === 1 && last.lanes[0].metricIndex === withVals[2].key.metricIndex && last.passes.length === passes.length - 1, "sorted column: every pass, tier 2");
  const span = { passes: [], lanes: [r.groups[0].lanes[0]], ranges: [[0, 100]] as [number, number][], tier: 0 };
  const r2 = EX.buildExactRequest({ ...base, selection: { passKey: sel } as never }, { passes: [], cols: [], sortCol: null }, [span])!;
  check(r2.groups.length === 2 && r2.groups[1].ranges.length === 1 && r2.frameStart === null, "extra range block after the selection");
  check(EX.buildExactRequest({ ...base, tableIds: [], detailMetricId: null }, { passes, cols: [], sortCol: null }) === null, "nothing shown: no request");
  check(!EX.anyExactPending({ ...app.get(), metricPassStats: null, passStats: [{ ...stats0(), pending: [0] }] as never, passFrames: null } as never), "nothing pending");
  check(EX.anyExactPending({ ...app.get(), metricPassStats: null, passStats: [{ ...stats0(), pending: [2] }] as never, passFrames: null } as never), "pending pass stats");
  check(EX.anyExactPending({ ...app.get(), metricPassStats: null, passStats: null, passFrames: null, rangeCycles: { pending: 3 } as never } as never), "pending Breakdown range");
}

// ---- queue ranges + API events (mock model, packed ranges, paging, find) ----------------------------------
{
  for (const traceId of [1, 2]) {
    const detail = (await mockInvoke("get_trace_detail", { traceId })) as TraceDetail;
    const packed = (await mockInvoke("get_actions_packed", { traceId })) as ArrayBuffer;
    const idx = buildTraceIndex(detail, packed);
    const model = mockApiModel(traceId);
    const tag = `[trace ${traceId}]`;
    // Packed ranges round trip, id order = (kind, queue row, index).
    const rbuf = (await mockInvoke("get_ranges_packed", { traceId })) as ArrayBuffer;
    check(rbuf.byteLength === model.ranges.length * RANGE_RECORD_BYTES && model.ranges.length > 0, `${tag} packed range size (${model.ranges.length} ranges)`);
    const ri = buildRangeIndex(rbuf, detail.rangeNames);
    let rOk = true;
    let orderOk = true;
    const code = { submit: 0, commandBuffer: 1, pipeline: 2, barrier: 3, sync: 4 } as const;
    for (let i = 0; i < model.ranges.length; i++) {
      const r = model.ranges[i];
      if (r.id !== i || ri.start[i] !== r.startNs || ri.end[i] !== r.endNs || ri.queueRow[i] !== r.queueRow || rangeKind(ri, i) !== r.kind || ri.index[i] !== r.index) rOk = false;
      if (rangeName(ri, i) !== (r.debugName ?? r.name) || rangeDebugName(ri, i) !== r.debugName) rOk = false;
      if (i > 0) {
        const p = model.ranges[i - 1];
        const a = [code[p.kind], p.queueRow, p.index];
        const b = [code[r.kind], r.queueRow, r.index];
        if (a[0] > b[0] || (a[0] === b[0] && (a[1] > b[1] || (a[1] === b[1] && a[2] >= b[2])))) orderOk = false;
      }
    }
    check(rOk, `${tag} packed ranges decode = model (times, kind, queue, index, names)`);
    check(orderOk, `${tag} range ids in (kind, queue row, index) order`);
    // Per frame and queue: 1 submit, 1–2 command buffers.
    const per = new Map<string, number>();
    for (const r of model.ranges) {
      if (r.kind !== "submit" && r.kind !== "commandBuffer") continue;
      const k = `${r.kind}|${r.frame}|${r.queueRow}`;
      per.set(k, (per.get(k) ?? 0) + 1);
    }
    const subs = [...per].filter(([k]) => k.startsWith("submit|"));
    const cbs = [...per].filter(([k]) => k.startsWith("commandBuffer|"));
    check(subs.length === detail.frames.length * detail.queues.length && subs.every(([, c]) => c === 1), `${tag} one submit per frame and queue`);
    check(cbs.every(([, c]) => c >= 1 && c <= 2) && cbs.some(([, c]) => c === 2) && cbs.some(([, c]) => c === 1), `${tag} 1–2 command buffers per frame`);
    const pipes = model.ranges.filter((r) => r.kind === "pipeline");
    check(pipes.some((r) => r.debugName !== null) && pipes.some((r) => r.debugName === null && /^0x[0-9a-f]{16} \| VkPipeline$/.test(r.name)), `${tag} named and unnamed (0x… | VkPipeline) pipelines`);
    const barriers = model.ranges.filter((r) => r.kind === "barrier");
    check(barriers.length > 0, `${tag} barriers between passes`);
    // Barriers sit in idle gaps: no overlap with an action on the same queue.
    let gapOk = true;
    for (const b of barriers.slice(0, 300)) {
      for (let a = 0; a < idx.count; a++) {
        if (idx.start[a] > b.endNs) break;
        if (idx.queueRow[a] === b.queueRow && idx.start[a] < b.endNs && idx.end[a] > b.startNs) gapOk = false;
      }
    }
    check(gapOk, `${tag} barriers do not overlap actions`);
    // Action labels: "<pipeline> · <call>" iff the action's pipeline (range containing its start) is named.
    const acts = mockActions(traceId);
    let labelOk = true;
    let pipeOk = true;
    for (let a = 0; a < idx.count; a += 13) {
      const label = detail.actionNames[idx.nameIdx[a]];
      const p = pipelineAt(ri, idx.queueRow[a], idx.start[a]);
      const dn = p === null ? null : rangeDebugName(ri, p);
      if (dn ? label !== `${dn} · ${acts[a].baseName}` : label !== acts[a].baseName) labelOk = false;
      if (acts[a].pipeline !== p || acts[a].label !== label) pipeOk = false;
    }
    check(labelOk, `${tag} action labels follow the pipeline debug name`);
    check(pipeOk, `${tag} Action.pipeline = pipeline range containing the action start`);
    check(new Set(detail.actionNames).size === detail.actionNames.length, `${tag} actionNames unique`);
    // API events: every action linked exactly once, in call order, rangeless calls have no times.
    const evs = model.apiEvents;
    check(detail.apiEventCount === evs.length && evs.length > idx.count, `${tag} api event count (${evs.length})`);
    const seen = new Int32Array(idx.count);
    let evOk = true;
    let depth = 0;
    let balanced = true;
    for (const e of evs) {
      if (e.action !== null) {
        seen[e.action]++;
        if (e.startNs !== idx.start[e.action] || e.callType !== "action") evOk = false;
      }
      if (e.range !== null && (e.startNs !== model.ranges[e.range].startNs || e.endNs !== model.ranges[e.range].endNs)) evOk = false;
      if (e.callType === "generic_rangeless" && (e.startNs !== null || e.action !== null || e.range !== null)) evOk = false;
      if (e.callType === "bind_pipeline" && (e.range === null || model.ranges[e.range].kind !== "pipeline")) evOk = false;
      if (e.callType === "barrier" && (e.range === null || model.ranges[e.range].kind !== "barrier")) evOk = false;
      if (e.callType === "begin_marker") depth++;
      if (e.callType === "end_marker" && --depth < 0) balanced = false;
    }
    check(seen.every((c) => c === 1), `${tag} each action has exactly one API event`);
    check(evOk, `${tag} event links and times consistent`);
    check(balanced && depth === 0, `${tag} begin/end markers balanced`);
    const fns = new Set(evs.map((e) => e.functionName));
    for (const fn of ["vkQueueSubmit2", "vkCmdBindPipeline", "vkCmdBindDescriptorSets", "vkCmdPushConstants", "vkCmdPipelineBarrier2"]) check(fns.has(fn), `${tag} stream has ${fn}`);
    if (detail.meta.frameSource === "api") check(fns.has("vkQueuePresentKHR") && fns.has("vkCmdBeginDebugUtilsLabelEXT"), `${tag} present + debug labels`);
    // Paging and find.
    const page = (await mockInvoke("get_api_events", { traceId, offset: 500, limit: 500 })) as ApiEventPage;
    check(page.total === evs.length && page.offset === 500 && page.events.length === 500 && page.events[0].index === 500 && page.events[499].index === 999, `${tag} page 500..999`);
    const big = (await mockInvoke("get_api_events", { traceId, offset: 0, limit: 999999 })) as ApiEventPage;
    check(big.events.length === Math.min(5000, evs.length), `${tag} limit capped at 5000`);
    const a7 = idx.byPass.get(detail.passes[7].key)![3];
    const fa = (await mockInvoke("find_api_event", { traceId, actionId: a7 })) as number;
    check(evs[fa].action === a7, `${tag} find_api_event(action)`);
    const rb = barriers[3].id;
    const fr = (await mockInvoke("find_api_event", { traceId, rangeId: rb })) as number;
    check(evs[fr].range === rb && evs[fr].callType === "barrier", `${tag} find_api_event(range)`);
    check((await mockInvoke("find_api_event", { traceId, actionId: 10 ** 9 })) === null, `${tag} find_api_event(unknown) → null`);
    // Walk back over rangeless calls stops at the previous ranged call.
    const get = (i: number) => evs[i];
    let walkOk = true;
    let walked = 0;
    for (let i = 1; i < evs.length; i += 7) {
      if (evs[i].callType !== "action") continue;
      const from = AE.walkBackFrom(i, get)!;
      for (let k = from; k < i; k++) if (!AE.isRangeless(evs[k])) walkOk = false;
      if (from > 0 && AE.isRangeless(evs[from - 1]) && evs[from - 1].queueRow === evs[i].queueRow && i - from < 64) walkOk = false;
      if (from < i) walked++;
    }
    check(walkOk && walked > 0, `${tag} walk back covers exactly the rangeless run (${walked} actions with binds)`);
    // Pass labels pick up the pipeline names.
    const named = detail.passes.find((p) => (passActionLabel(idx, detail.actionNames, p.key) ?? "").includes(" · "));
    check(!!named, `${tag} some pass has a named pipeline`);
  }
}

// ---- SM breakdown: packed buffers, category mapping, request planning, verdict (pure) --------------------
{
  // category envelope: header + per bucket per lane min|mean|max
  const vals = Float32Array.from({ length: 2 * 3 * 3 }, (_, i) => i);
  vals[4] = NaN;
  const buf = C.packCategoryEnvelope(3, 2, 10, 5, vals);
  check(buf.byteLength === CATEGORY_ENVELOPE_HEADER_BYTES + 18 * 4, "envelope size");
  const d = C.decodeCategoryEnvelope(buf, "samples")!;
  check(d.lanes === 3 && d.env.buckets === 2 && d.env.t0 === 10 && d.env.t1 === 20 && d.bucketNs === 5 && d.env.source === "samples", "envelope header decoded");
  check(d.env.data[(1 * 3 + 2) * 3 + 2] === 17 && Number.isNaN(d.env.data[4]), "bucket 1, lane 2, max = 17; NaN kept");
  check(C.decodeCategoryEnvelope(buf.slice(0, 40)) === null && C.decodeCategoryEnvelope(new ArrayBuffer(8)) === null, "truncated envelope rejected");

  // stall bars: 10 + 2t records (u8 pad), shared by the timeline unpacker
  check(stallBarRecordBytes(17) === 44 && stallBarRecordBytes(3) === 16, "stall bar record = 10 + 2t bytes");
  const recs = [
    { actionId: 7, samples: 100, mixed: true, permille: [500, 0, 500] },
    { actionId: 9, samples: 0, mixed: false, permille: [] },
  ];
  const bb = C.packStallBarsBuffer(3, recs);
  const raw = new Uint8Array(bb);
  check(bb.byteLength === STALL_BARS_HEADER_BYTES + 2 * 16 && raw[16] === 1 && raw[17] === 0 && new DataView(bb).getUint16(22, true) === 500, "packed like model::pack_action_stall_bars");
  const types3 = MOCK_STALL_TYPES.slice(0, 3);
  const bars = C.decodeStallBars(bb, types3)!;
  check(bars.typeCount === 3 && bars.records.byteOffset === STALL_BARS_HEADER_BYTES && bars.records.byteLength === 32, "bars records view after the header");
  check(bars.typeNames[0] === "Selected" && bars.typeColors[0] === C.rgbaToHex(MOCK_STALL_TYPES[0].color) && /^#[0-9a-f]{6}$/.test(bars.typeColors[2]), "type names + colours from stall types");
  const u = unpackStallBars(bars.records, bars.typeCount);
  check(u.count === 2 && u.actionId[0] === 7 && u.samples[0] === 100 && u.flags[0] === 1 && u.shares[0] === 500 && u.shares[2] === 500 && u.actionId[1] === 9, "timeline unpacks backend records");
  check(C.decodeStallBars(C.packStallBarsBuffer(17, []), MOCK_STALL_TYPES) === null, "no analysed action → null bars");
  check(C.rgbaToHex([1, 0.5, 0, 1]) === "#ff8000", "rgba → hex");

  // backend → timeline categories
  const defs = C.toTimelineCategories(MOCK_CATEGORIES, MOCK_STALL_TYPES);
  const by = (id: string) => defs.find((x) => x.id === id) as TLCategoryDef;
  check(defs.map((x) => x.id).join() === "pipes,stalls,shaders,stallSamples,memory,divergence,occupancy", "category order kept");
  const pipes = by("pipes");
  check(pipes.kind === "lanes" && pipes.series.length === 8 && pipes.summary?.kind === "row" && (pipes.summary as { row: number }).row === 0 && pipes.rows![0].series[0] === 0 && pipes.series[0].name === "Issue", "pipes: lanes, collapsed row = Issue");
  const stalls = by("stalls");
  const lgsb = MOCK_STALL_TYPES.find((t) => t.shortName === "LGSB")!;
  check(
    stalls.kind === "stacked" && stalls.normalize === false && stalls.rows![0].normalize === false && stalls.rows![0].maxValue === 48 && stalls.series.length === 19 && stalls.series[0].color === C.rgbaToHex(lgsb.color),
    "stalls: absolute stack (warps without a scale), Nsight colours",
  );
  check(stalls.name === "Stall cycles" && stalls.series.find((x) => x.key === "Stalled on Selected")!.name === "Issuing (Selected)", "stalls: label, Selected shown as Issuing");
  {
    const sc = mockStallScale(170, 2000);
    const st2 = C.toTimelineCategories(MOCK_CATEGORIES, MOCK_STALL_TYPES, sc).find((x) => x.id === "stalls")!;
    check(sc.rateFactor === 340_000 && sc.cycleUnit === "cycles" && sc.rateUnit === "cycles/µs", "scale: 170 SMs × 2000 MHz");
    check(st2.series.every((x) => x.unit === "cycles/µs" && x.maxValue === 48 * 340_000) && st2.rows![0].maxValue === 48 * 340_000 && st2.rows![0].unit === "cycles/µs" && !st2.rows![0].normalize, "stalls with a clock: cycles/µs, unnormalised, full scale 48 warps × rate");
    const perSm = mockStallScale(null, 2000);
    const st3 = C.toTimelineCategories(MOCK_CATEGORIES, MOCK_STALL_TYPES, perSm).find((x) => x.id === "stalls")!;
    check(perSm.cycleUnit === "cycles per SM" && st3.series[0].unit === "cycles/µs per SM" && st3.rows![0].maxValue === 48 * 2000, "unknown GPU: per SM units");
    check(mockStallScale(170, null).cycleUnit === "warps" && mockStallScale(170, null).rateFactor === 1, "no clock: warps");
    const memOther = C.toTimelineCategories(MOCK_CATEGORIES, MOCK_STALL_TYPES, sc).find((x) => x.id === "memory")!;
    check(memOther.series[0].unit === "%" && memOther.series[0].maxValue === 100, "the scale touches only the stall stack");
  }
  check(by("stallSamples").kind === "actionBars" && by("stallSamples").series.length === 0, "stallSamples → actionBars");
  const mem = by("memory");
  const bw = mem.rows!.find((r) => r.kind === "stacked")!;
  check(mem.rows!.length === 4 && bw.series.length === 5 && bw.maxValue === 100 && !bw.normalize && mem.summary?.kind === "max", "memory: 3 line rows + stacked bandwidth, max strip");
  const occ = by("occupancy");
  check(occ.rows![0].kind === "stacked" && occ.rows![0].maxValue === 48 && occ.summary?.kind === "row" && (occ.summary as { row: number }).row === 0, "occupancy: warps stack summary");
  check(by("divergence").rows!.length === 1 && by("divergence").rows![0].series.length === 3, "divergence: one threads/warp row");
  const used = new Set<number>();
  for (const r of mem.rows!) r.series.forEach((i) => used.add(i));
  check(used.size === 12, "every memory lane in some row");
  check(pipes.defaultMode === "collapsed" && by("stallSamples").defaultMode === "collapsed" && by("memory").defaultMode === "hidden", "default modes");
  check(
    !BA.meansOnly(pipes, "collapsed") && !BA.meansOnly(pipes, "expanded") && BA.meansOnly(stalls, "expanded") && BA.meansOnly(stalls, "collapsed") && !BA.meansOnly(mem, "expanded") && BA.meansOnly(mem, "collapsed") && BA.meansOnly(occ, "collapsed") && !BA.meansOnly(by("divergence"), "collapsed"),
    "mean-only rows: stacked rows and heat strips (not line rows / line-row summaries such as the pipes' Issue row)",
  );
  const res = resolveCategories(defs);
  check(res.every((c, i) => c.rows.length === (defs[i].kind === "lanes" && defs[i].rows ? defs[i].rows!.length : c.rows.length)) && res[4].summary.kind === "max", "timeline resolves every row");
  // shaders in flight: no shader list yet → no series; with one → one stacked % of warp slots row, selectable
  {
    const empty = by("shaders");
    check(empty.kind === "stacked" && empty.series.length === 0 && empty.selectable === true && empty.defaultMode === "collapsed" && by("stalls").residentsFrom === "shaders", "shaders: empty without a shader list; stalls list its residents");
    const list = [
      { shaderIndex: 3, name: "gather_far", metricName: "gather_far_0xfaa5", stage: "compute", file: "", maxWarps: 48, peakPct: 70 },
      { shaderIndex: 9, name: "main", metricName: "main_0x1234", stage: "fragment", file: "a.frag", maxWarps: 48, peakPct: 40 },
    ];
    const sh = C.toTimelineCategories(MOCK_CATEGORIES, MOCK_STALL_TYPES, null, list).find((x) => x.id === "shaders")!;
    const row = sh.rows![0];
    check(
      sh.series.map((x) => x.key).join() === "shader:3,shader:9" && sh.series[0].name === "gather_far" && sh.series[0].detail === "gather_far_0xfaa5 · compute" && sh.series[0].alt!.factor === 0.48 && sh.series[0].unit === "%" && sh.series[0].maxValue === 100,
      "shaders: one series per shader (hash in the detail, warps/SM alt value)",
    );
    check(row.kind === "stacked" && row.name === C.SHADERS_ROW_NAME && row.maxValue === 100 && row.normalize === false && row.series.length === 2, "shaders: unnormalised stack, axis = % of warp slots");
    check(sh.summary?.kind === "argmax" && (sh.summary as { totalMax?: number }).totalMax === 100 && sh.tipPresentOnly === true, "shaders: dominant shader strip, brightness = total occupancy");
    check(sh.series[0].color !== sh.series[1].color && /^#[0-9a-f]{6}$/.test(sh.series[0].color!), "shaders: distinct colours");
    check(C.shaderOfSeriesKey("shader:9") === 9 && C.shaderOfSeriesKey("bogus") === null && C.shaderOfSeriesKey(null) === null, "shader series keys");
    check(C.sameOccupancyShaders(list, list.map((x) => ({ ...x }))) && !C.sameOccupancyShaders(list, list.slice(1)), "shader list comparison");
    // envelope: resident lanes + trailer → every series (absent = 0 where covered, NaN where not)
    const vals = [
      // bucket 0: shader 9 resident (lane 0), bucket 1: not covered
      10, 20, 30,
      NaN, NaN, NaN,
    ];
    const d = C.decodeShaderEnvelope(C.packShaderEnvelope([9], 2, 1000, 50, vals), [3, 9])!;
    check(d.lanes === 2 && d.env.buckets === 2 && d.env.t1 === 1100 && d.env.data.length === 12, "shader envelope: expanded to every series");
    check(d.env.data[0] === 0 && d.env.data[1] === 0 && d.env.data[3] === 10 && d.env.data[4] === 20 && d.env.data[5] === 30 && Number.isNaN(d.env.data[6]) && Number.isNaN(d.env.data[10]), "shader envelope: lane → series by shader index, absent 0 / NaN");
    const unknown = C.decodeShaderEnvelope(C.packShaderEnvelope([77], 1, 0, 10, [5, 5, 5]), [3, 9])!;
    check(unknown.env.data.every((v) => v === 0), "shader envelope: unknown shader dropped");
    check(C.decodeShaderEnvelope(C.packCategoryEnvelope(1, 1, 0, 10, [1, 2, 3]), [3]) === null, "shader envelope: missing trailer = malformed");
  }

  // planning
  const view = { startNs: 1e6, endNs: 2e6 };
  const plan = C.planBuckets(view, 2000, 1e7)!;
  check(plan.buckets >= 2000 * 2 * 1.5 / Math.SQRT2 && plan.buckets <= 2000 * 2 * 1.5 * Math.SQRT2 + 128, `≈2 buckets/px over the padded view (${plan.buckets})`);
  check(plan.t0 <= view.startNs - 0.25e6 + 1 && plan.t1 >= view.endNs + 0.25e6 - 1, "padded by 25 %");
  check(Math.abs(Math.log2(plan.bucketNs) * 2 - Math.round(Math.log2(plan.bucketNs) * 2)) < 1e-9, "bucket width quantised to √2 steps");
  check(Math.abs(plan.t0 / (plan.bucketNs * 64) - Math.round(plan.t0 / (plan.bucketNs * 64))) < 1e-6, "range aligned to 64 buckets");
  check(C.planCovers(plan, C.planBuckets({ startNs: 1.1e6, endNs: 2.1e6 }, 2000, 1e7)!, { startNs: 1.1e6, endNs: 2.1e6 }, 1e7), "small pan served by the same entry");
  check(!C.planCovers(plan, C.planBuckets({ startNs: 1e6, endNs: 1.3e6 }, 2000, 1e7)!, { startNs: 1e6, endNs: 1.3e6 }, 1e7), "zoom needs a new entry");
  const big = C.planBuckets({ startNs: 0, endNs: 1e9 }, 20000, 1e9)!;
  check(big.buckets <= MAX_CATEGORY_BUCKETS && big.t0 === 0, `bucket cap (${big.buckets})`);
  check(C.planBuckets({ startNs: 5, endNs: 5 }, 100, 10) === null, "empty view → no request");
  check(C.chooseSource("auto", 21) === "action" && C.chooseSource("auto", 20) === "samples" && C.chooseSource("samples", 500) === "samples", "auto source: > 20 actions → per action");
  const st = Float64Array.from([0, 10, 20, 30, 40]);
  const en = Float64Array.from([5, 15, 25, 35, 45]);
  check(C.countVisibleActions(st, en, { startNs: 12, endNs: 33 }, true) === 3 && C.countVisibleActions(st, en, { startNs: 12, endNs: 33 }, false) === 3, "visible action count (sorted / unsorted)");
  check(C.isSorted(st) && !C.isSorted(Float64Array.from([1, 0])), "sortedness");
  check(C.analysedWindowsOf(NO_ANALYSIS).length === 0 && JSON.stringify(C.analysedWindowsOf({ state: "partial", frames: 3, windowStartNs: 5, windowEndNs: 9 })) === '[{"startNs":5,"endNs":9}]', "analysed windows");
  check(C.analysisOf({}).state === "none" && C.analysisOf({ analysis: { state: "done", frames: 2, windowStartNs: 0, windowEndNs: 1 } }).frames === 2, "analysisOf tolerates older metas");

  // verdict
  const lanes = BD.laneLookup(MOCK_CATEGORIES);
  const stats = (median: number) => ({ n: 3, mean: median, median, p5: median * 0.9, p95: median * 1.1, min: median * 0.8, max: median * 1.2, cv: 0.05 });
  const metric = (name: string, v: number | null) => {
    const m = MOCK_BREAKDOWN_METRICS.find((x) => x.name === name)!;
    return { key: { metricIndex: 0, subIndex: 0 }, group: m.group, name, unit: m.unit, stats: v === null ? null : stats(v) };
  };
  const pb: PassBreakdown = {
    passKey: 1,
    metrics: [metric("SM ALU Pipe Throughput", 10), metric("VidL2 Throughput", 75.4), metric("VRAM Total Bandwidth", 12), metric("Pixel Warps", 18), metric("Unallocated Warps in Active SMs", 20)],
    stallScale: mockStallScale(170, null),
    elapsedCycles: null,
    pipeCycles: [],
    issueCycles: null,
    stalls: [{ shaderIndex: 1, shaderName: "main", stage: "fragment", file: "oit.frag", samples: 1000, reasons: [{ typeIndex: 6, samples: 870, pct: 87, estCycles: null }, { typeIndex: 5, samples: 130, pct: 13, estCycles: null }] }],
    stallTypes: MOCK_STALL_TYPES,
    framesAnalysed: 3,
    actionsAnalysed: 3,
    samples: 1000,
    mixed: false,
  };
  const v = BD.verdictOf(pb, lanes);
  check(v.title === "Memory throughput bound" && v.parts.join(" · ") === "Long Scoreboard 87% of samples · L2 75% of peak · VRAM 12% of peak · 18/48 warps", `verdict: ${v.title}: ${v.parts.join(" · ")}`);
  pb.metrics[1] = metric("VidL2 Throughput", 60);
  check(BD.verdictOf(pb, lanes).title === "Memory latency bound", "LGSB-dominated, nothing saturated → latency bound");
  check(BD.unitOf({ name: "SM Inst. Latency per Local/Global Read", unit: "Cycles" }, lanes) === "cycles" && BD.labelOf("VidL2 Throughput", lanes) === "L2", "unit / label lookup");
  check(BD.totalStalls([pb.stalls[0], { ...pb.stalls[0], samples: 1000, reasons: [{ typeIndex: 5, samples: 1000, pct: 100, estCycles: null }] }])[0].typeIndex === 5, "stalls summed over shaders");

  // PM stall cycles: verdict share of stall cycles (Issuing out of the total, Not Selected never the top reason)
  const cyc = (name: string, v: number) => ({ ...metric(name, v), unit: "cycles" });
  const pc: PassBreakdown = {
    ...pb,
    stallScale: mockStallScale(170, 2000),
    elapsedCycles: stats(350e6),
    metrics: [
      metric("SM ALU Pipe Throughput", 10),
      metric("VidL2 Throughput", 60),
      cyc("Stalled on Not Selected", 5e9),
      cyc("Stalled on Long Scoreboard", 4e9),
      cyc("Stalled on Wait", 1e9),
      cyc("Stalled on Selected", 9e8),
      cyc("Stalled on Barrier", 0),
    ],
  };
  const vc = BD.verdictOf(pc, lanes);
  check(vc.topStall?.name === "Long Scoreboard" && Math.round(vc.topStall.pct) === 40 && vc.parts[0] === "Long Scoreboard 40% of stall cycles" && vc.title === "Memory latency bound", `verdict from PM cycles: ${vc.parts.join(" · ")}`);
  check([...vc.parts, ...v.parts].every((x) => !x.includes("%") || x.includes("% of ")), "verdict: every % labelled");
  check(BD.verdictOf({ ...pc, stallScale: mockStallScale(170, null) }, lanes).topStall?.basis === "of stalled warps", "verdict without a clock: share of stalled warps");
  const sr = BD.stallRows(pc, lanes);
  check(
    sr.issuing?.label === "Issuing (Selected)" && sr.issuing.value === 9e8 && sr.rows.map((r) => r.label).join() === "Not Selected,Long Scoreboard,Wait",
    `stall rows: Issuing apart, zero reasons dropped, sorted (${sr.rows.map((r) => r.label).join()})`,
  );
  // the zero rule: a median that reads 0 is not listed; non-zero in some frames → kept apart with its max / p95
  const sometimes = (name: string, median: number, p95: number, max: number) => ({ ...cyc(name, median), stats: { ...stats(median), p95, max } });
  const pz: PassBreakdown = { ...pc, metrics: [...pc.metrics, sometimes("Stalled on Math Pipe Throttle", 0, 0.2, 1.2e6), sometimes("Stalled on Dispatch Stall", 0.3, 0.3, 0.4), sometimes("Stalled on Drain", 0, 2e3, 3e3)] };
  const sz = BD.stallRows(pz, lanes);
  check(sz.rows.every((r) => !BD.showsAsZero(r.value, "cycles")) && !sz.rows.some((r) => r.name === "Stalled on Math Pipe Throttle" || r.name === "Stalled on Dispatch Stall"), "zero rule: reasons reading 0 cycles are not listed");
  check(sz.someFrames.map((r) => r.label).join() === "Math Throttle,Drain", `zero rule: non-zero in some frames, largest max first (${sz.someFrames.map((r) => r.label).join()})`);
  check(BD.someFramesText(sz.someFrames, "cycles") === "Math Throttle (max 1.20 M cycles), Drain (max 3000 cycles, p95 2000 cycles)", BD.someFramesText(sz.someFrames, "cycles"));
  check(BD.showsAsZero(0.4, "cycles") && !BD.showsAsZero(0.5, "cycles") && !BD.showsAsZero(0.01, "warps") && BD.showsAsZero(0.004, "warps") && BD.showsAsZero(NaN, "cycles"), "showsAsZero: half a cycle, 2 decimals of warps");
  check(BD.stallVisibility({ median: 0, max: 0 }, "cycles") === "hidden" && BD.stallVisibility({ median: 0, max: 5 }, "cycles") === "someFrames" && BD.stallVisibility({ median: 5, max: 5 }, "cycles") === "shown", "stall visibility");

  // number / line formatting
  check(BD.fmtBig(350e6) === "350 M" && BD.fmtBig(4.123e9) === "4.12 G" && BD.fmtBig(12_345) === "12.3 k" && BD.fmtBig(512) === "512" && BD.fmtBig(3.25) === "3.25" && BD.fmtBig(2.5e12) === "2.50 T", "fmtBig");
  check(BD.fmtCycles(3.6e9, "cycles") === "3.60 G cycles" && BD.fmtCycles(2.06e6, "cycles per SM") === "2.06 M cycles per SM" && BD.fmtCycles(1.25, "warps") === "1.25 warps", "fmtCycles");
  check(BD.elapsedLine("pass", 350e6, { smCount: 170, clockMhz: 2059 }) === "pass: 350 M SM-cycles on 170 SMs at 2.06 GHz", BD.elapsedLine("pass", 350e6, { smCount: 170, clockMhz: 2059 }));
  check(BD.elapsedLine("pass", 2.06e6, { smCount: null, clockMhz: 2059 }).startsWith("pass: 2.06 M cycles per SM at 2.06 GHz"), "elapsed line per SM");
  check(BD.pipeText({ label: "ALU", busyCycles: 119e6, pctOfElapsed: 34 }, 350e6, "SM-cycles") === "ALU 119 M of 350 M SM-cycles (34%)", "pipe text");
  check(BD.issueText({ busyCycles: 233e6, pctOfElapsed: 66.6 }, 350e6, "SM-cycles") === "Issue 233 M of 350 M SM-cycles, 67%", "issue text");
  check(BD.smThroughputText(84.2) === "busiest SM unit at 84% of peak", "SM throughput text");
  check(BD.smCycleUnit({ smCount: 170 }) === "SM-cycles" && BD.smCycleUnit({ smCount: null }) === "cycles per SM" && BD.hasCycles(mockStallScale(170, 1)) && !BD.hasCycles(mockStallScale(170, null)), "units");
  const frames = [
    { index: 0, startNs: 0, endNs: 10 },
    { index: 1, startNs: 10, endNs: 25 },
    { index: 2, startNs: 25, endNs: 40 },
  ];
  check(JSON.stringify(BA.frameRangeNs(frames, [1, 2])) === "[10,40]" && JSON.stringify(BA.frameRangeNs(frames, [0, 0])) === "[0,10]" && BA.frameRangeNs([], [0, 1]) === null, "frame range → time span");
}

// ---- actions flow against the mock (store + debouncing + stale responses + jobs) ------------------------
{
  setMockJobSpeed(0.05);
  let seriesCalls = 0;
  let statsCalls = 0;
  const origSeries = api.getSeries;
  const origStats = api.getPassStats;
  api.getSeries = (...a) => {
    seriesCalls++;
    return origSeries(...a);
  };
  api.getPassStats = (...a) => {
    statsCalls++;
    return origStats(...a);
  };

  A.initApp();
  await until(() => app.get().traceStatus === "ready", "trace ready");
  const s0 = app.get();
  const t = s0.trace!;
  check(s0.traces.length >= 2, "traces listed");
  check(s0.laneIds.length === 3 && s0.tableIds.length === 3 && s0.detailMetricId !== null, "default lanes / columns / detail metric");
  check(t.timeline.passLabels.size === t.detail.passes.length, "timeline data built");
  await until(() => app.get().passStatsStatus === "ready", "stats ready");
  check(app.get().passStats!.length > 0, "stats landed");
  await until(() => Object.keys(app.get().envelopes).length === 3, "lane envelopes");

  // Ranges loaded with the trace; row visibility defaults.
  check(t.timeline.ranges.byteLength === t.ranges.count * RANGE_RECORD_BYTES && t.ranges.count > 0 && t.timeline.rangeNames === t.detail.rangeNames, "ranges loaded into TimelineData");
  check(s0.rows.pipelines && s0.rows.submits && !s0.rows.barriers && !s0.rows.commandBuffers, "default row visibility");
  A.setRowVisibility({ barriers: true });
  check(app.get().rows.barriers && app.get().rows.pipelines, "row toggle");
  A.setRowVisibility({ barriers: false });

  // API list <-> timeline linking.
  {
    const model = mockApiModel(t.id);
    const evs = model.apiEvents;
    const f0 = AE.apiStats.findRequests;
    const act = t.index.byPass.get(t.detail.passes[12].key)![6];
    A.selectAction(act);
    A.selectAction(t.index.byPass.get(t.detail.passes[12].key)![7]);
    A.selectAction(act); // rapid changes: one debounced find
    await until(() => app.get().apiFocus?.index === model.actionEvent[act], "timeline selection → API focus");
    check(AE.apiStats.findRequests - f0 === 1, `find debounced to one request (${AE.apiStats.findRequests - f0})`);
    await until(() => AE.getApiEvent(app.get().apiFocus!.index) !== undefined, "focused page loaded");
    await sleep(30);
    const fc = app.get().apiFocus!;
    check(fc.from <= fc.index && fc.from === AE.walkBackFrom(fc.index, (i) => evs[i]), `focus covers the rangeless calls before the action (${fc.index - fc.from})`);

    // Click an action-linked event in the list → selects the action, no extra find.
    const f1 = AE.apiStats.findRequests;
    const evA = evs[model.actionEvent[t.index.byPass.get(t.detail.passes[3].key)![20]]];
    A.selectApiEvent(evA);
    check(app.get().selection.actionId === evA.action && app.get().selection.passKey === t.index.pass[evA.action!], "API click selects the action + pass");
    check(app.get().apiFocus?.index === evA.index && app.get().highlightRangeId === null, "API click focuses the event");
    await sleep(AE.FIND_DEBOUNCE_MS + 30);
    check(AE.apiStats.findRequests === f1, "API click does not loop back into find");

    // Click a range-linked event → highlight its range, selection unchanged.
    const evR = evs.find((e) => e.callType === "bind_pipeline" && e.index > 2000)!;
    const selBefore = app.get().selection;
    A.selectApiEvent(evR);
    check(app.get().highlightRangeId === evR.range && app.get().selection === selBefore && app.get().apiFocus?.index === evR.index, "API click on a bind highlights its pipeline range");
    // Rangeless → nothing on the timeline.
    const evN = evs.find((e) => e.callType === "generic_rangeless" && e.index > 2000)!;
    A.selectApiEvent(evN);
    check(app.get().highlightRangeId === null && app.get().apiFocus?.index === evN.index && app.get().apiFocus?.from === evN.index, "rangeless click: focus only");

    // Timeline range click → highlight + list follows.
    const bar = model.ranges.find((r) => r.kind === "barrier" && r.frame === 40)!;
    A.selectRange(bar.id);
    check(app.get().highlightRangeId === bar.id, "range click highlights");
    await until(() => app.get().apiFocus?.index === model.rangeEvent[bar.id], "range click → API focus");
    A.selectRange(null);
    check(app.get().highlightRangeId === null && app.get().apiFocus === null, "empty range-row click clears");

    // Paging: one request per page, cached.
    const p0 = AE.apiStats.pageRequests;
    AE.ensureApiRange(5000, 6200);
    AE.ensureApiRange(5100, 6100);
    await until(() => AE.getApiEvent(6199) !== undefined && AE.getApiEvent(5000) !== undefined, "pages 10..12 loaded");
    check(AE.apiStats.pageRequests - p0 <= 3, `pages fetched once (${AE.apiStats.pageRequests - p0} requests)`);
    const p1 = AE.apiStats.pageRequests;
    AE.ensureApiRange(5000, 6200);
    check(AE.apiStats.pageRequests === p1, "cached pages not refetched");
    check(AE.getApiEvent(5432)?.index === 5432, "cached event lookup");

    // Search all: matches only, complete.
    await AE.startScan("pushconstants", (e) => e.functionName.toLowerCase().includes("pushconstants"));
    const sc = AE.apiScan.get().scan;
    check(sc.done && sc.hits.length === evs.filter((e) => e.functionName === "vkCmdPushConstants").length, `scan finds every match (${sc.hits.length})`);
    AE.stopScan();
    A.clearSelection();
    check(app.get().apiFocus === null && app.get().selection.actionId === null, "Esc clears selection + API focus");
  }

  // Selecting an action selects its pass and loads its frames.
  const someAction = t.index.byPass.get(t.detail.passes[7].key)![4];
  A.selectAction(someAction);
  check(app.get().selection.actionId === someAction && app.get().selection.passKey === t.detail.passes[7].key, "action → pass selection");
  check(app.get().passFramesStatus === "loading", "pass frames loading state is immediate");
  await until(() => app.get().passFramesStatus === "ready", "pass frames");
  check(app.get().passFrames!.length === 300 && app.get().passFramesFor!.passKey === t.detail.passes[7].key, "pass frames for selected pass");

  // Row click keeps the frame of the current selection.
  A.selectPass(t.detail.passes[9].key);
  const sel = app.get().selection;
  check(sel.passKey === t.detail.passes[9].key && t.index.frame[sel.actionId!] === t.index.frame[someAction], "pass select keeps frame");

  // Rapid frame-range changes: one debounced request, stale result never shown, previous rows kept meanwhile.
  await until(() => app.get().passStatsStatus === "ready", "stats idle");
  const before = statsCalls;
  const prevRows = app.get().passStats;
  A.setFrameRange([0, 10]);
  A.setFrameRange([0, 20]);
  A.setFrameRange([5, 30]);
  check(app.get().passStatsStatus === "loading" && app.get().passStats === prevRows, "updating state keeps previous rows");
  await until(() => app.get().passStatsStatus === "ready", "ranged stats");
  check(statsCalls - before === 1, `debounced to one stats request (${statsCalls - before})`);
  check(JSON.stringify(app.get().passStatsRange) === JSON.stringify({ frames: [5, 30], window: null }), "stats for the latest range");
  check(app.get().timeRange?.wholeFrames === true && app.get().timeRange?.startNs === t.detail.frames[5].startNs && app.get().timeRange?.endNs === t.detail.frames[30].endNs, "frame selection: its time range is the frames' span");
  check(app.get().passStats![0].durationNs.n === 26, "inclusive frame range n");
  const selF = t.index.frame[app.get().selection.actionId!];
  check(selF >= 5 && selF <= 30 && app.get().selection.passKey === t.detail.passes[9].key, "selection moved into the new frame range");
  A.setFrameRange([0, 299]);
  check(app.get().frameRange === null && app.get().timeRange === null, "full range normalises to null");

  // Precise time range (timeline drag / double-clicked marker): exact window, frames derived, stats over the actions
  // overlapping it (docs/CONTRACT.md "Precise time selection").
  {
    await until(() => app.get().passStatsStatus === "ready", "stats idle (precise)");
    const f7 = t.detail.frames[7];
    const w0 = f7.startNs + (f7.endNs - f7.startNs) * 0.25;
    const w1 = f7.endNs + (t.detail.frames[8].endNs - t.detail.frames[8].startNs) * 0.1;
    A.setTimeRange([w1, w0]); // any order
    const tr0 = app.get().timeRange!;
    check(!!tr0 && !tr0.wholeFrames && tr0.startNs === w0 && tr0.endNs === w1, "precise: exact range kept (ordered, not snapped)");
    check(JSON.stringify(app.get().frameRange) === "[7,8]", `precise: frames containing it (${JSON.stringify(app.get().frameRange)})`);
    check(JSON.stringify(SR.scopeOf(app.get())) === JSON.stringify({ frames: null, window: [w0, w1] }), "precise: queries use the window, not the frames");
    await until(() => app.get().passStatsStatus === "ready" && app.get().passStatsRange?.window?.[0] === w0, "precise stats");
    const expect = passStats(mockTrace(t.id), undefined, undefined, [], [w0, w1]);
    const got = app.get().passStats!;
    check(got.length === expect.length && got.every((p, i) => p.durationNs.n === expect[i].durationNs.n), "precise: stats over the actions overlapping the window");
    const nOverlap = (() => {
      let n = 0;
      for (let a = 0; a < t.index.count; a++) if (t.index.frame[a] !== 0xffffffff && t.index.end[a] > w0 && t.index.start[a] < w1) n++;
      return n;
    })();
    check(got.reduce((s, p) => s + p.durationNs.n, 0) <= nOverlap && got.length > 0, "precise: only overlapping instances counted");
    const framesWhole = passStats(mockTrace(t.id), 7, 8, []);
    check(framesWhole.reduce((s, p) => s + p.durationNs.n, 0) > got.reduce((s, p) => s + p.durationNs.n, 0), "precise: fewer instances than its whole frames");
    // the selected instance moves into the window
    const sa = app.get().selection.actionId;
    check(sa === null || (t.index.end[sa] > w0 && t.index.start[sa] < w1) || !t.index.byPass.get(app.get().selection.passKey!)!.some((x) => t.index.end[x] > w0 && t.index.start[x] < w1), "precise: selected instance inside the window when the pass has one");
    // exact request: the window
    const req = EX.buildExactRequest({ ...app.get() }, { passes: [], cols: [], sortCol: null });
    check(!req || (req.windowStartNs === w0 && req.windowEndNs === w1 && req.frameStart === null), "precise: exact request carries the window");
    // MCP selection: the range, precise, frames containing it, visible window apart
    const ms = selectionOf(app.get())!;
    check(ms.t0Ns === w0 && ms.t1Ns === w1 && ms.rangePrecise === true && ms.frameStart === 7 && ms.frameEnd === 8, "precise: MCP selection reports the exact range");
    // labels
    const lbl = SR.selectionText(app.get(), t.detail.frames.length);
    check(lbl.includes("ms") && !lbl.startsWith("frames"), `precise: label is a time range (${lbl})`);
    check(SR.frameCoverageText(app.get(), t.detail.frames.length).includes("contain the selection"), "precise: frame-only data labelled as the frames containing it");
    // whole frames again: frames scope, wholeFrames
    A.setFrameRange([7, 8]);
    check(app.get().timeRange?.wholeFrames === true && JSON.stringify(SR.scopeOf(app.get())) === JSON.stringify({ frames: [7, 8], window: null }), "frames after precise: frame scope");
    A.setTimeRange([w0, w1]);
    A.setTimeRange(null);
    check(app.get().timeRange === null && app.get().frameRange === null, "clear: time range and frames");
    // pure helpers
    const fr = [
      { index: 0, startNs: 0, endNs: 10 },
      { index: 1, startNs: 10, endNs: 20 },
      { index: 2, startNs: 25, endNs: 30 },
    ];
    check(JSON.stringify(SR.framesCovering(fr, 5, 12)) === "[0,1]", "framesCovering: overlap");
    check(JSON.stringify(SR.framesCovering(fr, 10, 20)) === "[1,1]", "framesCovering: touching ends excluded");
    check(SR.framesCovering(fr, 21, 24) === null, "framesCovering: gap → none");
    check(JSON.stringify(SR.framesCovering(fr, 26, 26)) === "[2,2]", "framesCovering: zero-length inside a frame");
    check(SR.preciseSelection(fr, 5, 5, 30) === null, "preciseSelection: empty → null");
    check(SR.scopeKey(null) === "all" && SR.scopeKey({ frames: [1, 2], window: null }) !== SR.scopeKey({ frames: null, window: [1, 2] }), "scopeKey distinguishes frames and windows");
    await until(() => app.get().passStatsStatus === "ready", "stats idle (after precise)");
  }

  // Envelopes: small pan within the padded range hits the cache; zoom refetches.
  await until(() => app.get().passStatsStatus === "ready", "stats idle 2");
  const dur = t.detail.meta.durationNs;
  A.onViewChange({ startNs: dur * 0.2, endNs: dur * 0.3 });
  await sleep(A.ENVELOPE_DEBOUNCE_MS + 10);
  const afterZoom = seriesCalls;
  await until(() => Object.values(app.get().envelopes).every((e) => e.t[0] >= dur * 0.15 - 1), "zoomed envelopes");
  A.onViewChange({ startNs: dur * 0.21, endNs: dur * 0.31 });
  A.onViewChange({ startNs: dur * 0.22, endNs: dur * 0.32 });
  await sleep(A.ENVELOPE_DEBOUNCE_MS + 30);
  check(seriesCalls === afterZoom, `pan inside padded range served from cache (${seriesCalls - afterZoom} extra calls)`);
  A.onViewChange({ startNs: dur * 0.25, endNs: dur * 0.26 });
  await sleep(A.ENVELOPE_DEBOUNCE_MS + 10);
  check(seriesCalls === afterZoom + 3, "zoom-in refetches each lane once");
  const z = app.get().envelopes;
  // every lane's zoomed-in envelope applied (one may answer later than the others under load)
  await until(() => app.get().envelopes !== z && Object.keys(z).every((k) => app.get().envelopes[k] !== z[k]), "zoomed-in envelopes applied");
  const anyEnv = Object.values(app.get().envelopes)[0];
  check(anyEnv.t.length > 1000 && anyEnv.t.length <= 4000, `~2000 buckets per view (${anyEnv.t.length} incl. padding)`);

  // Lane toggle fetches only the new lane.
  const extra = t.detail.metrics.map((m) => metricKeyId(m.key)).find((id) => !app.get().laneIds.includes(id))!;
  const c0 = seriesCalls;
  A.toggleLane(extra);
  check(seriesCalls === c0 + 1, `toggling a lane fetches one envelope (${seriesCalls - c0})`);

  // Import job → progress → done → new trace opened.
  const nTraces = app.get().traces.length;
  await A.startImport("C:/traces/new_capture.ngfx-gputrace", { metrics: ["SM Throughput", "VRAM Total Bandwidth"], exactValues: true, maxValueFrames: 200 });
  check(app.get().jobs.some((j) => j.label.includes("new_capture") && j.id > 0), "job registered with backend id");
  await until(() => app.get().jobs.some((j) => j.status === "running"), "job running");
  await until(() => app.get().traces.length === nTraces + 1 && app.get().traceStatus === "ready" && app.get().trace?.detail.meta.name === "new_capture", "new trace opened", 20000);
  check(app.get().trace!.detail.metrics.length === 2, "import honoured metric choice");
  check(app.get().jobs.some((j) => j.status === "done"), "job done");

  // Failing import shows an error job; a cancelled one ends cancelled.
  await A.startImport("C:/traces/missing.ngfx-gputrace", { metrics: [], exactValues: false, maxValueFrames: 50 });
  await until(() => app.get().jobs.some((j) => j.status === "error"), "failed job");
  check(/file_not_found/.test(app.get().jobs.find((j) => j.status === "error")!.error ?? ""), "error message surfaced");
  await A.startCollect(
    { executable: "C:/apps/game.exe", arguments: [], workingDir: null, triggerType: "frame", triggerValue: 100, limitFrames: 3, limitSubmits: null, preset: "metrics" },
    { metrics: [], exactValues: true, maxValueFrames: 200 },
  );
  const cj = app.get().jobs.find((j) => j.kind === "collect")!;
  await until(() => app.get().jobs.find((j) => j.id === cj.id)?.status === "running", "collect running");
  await A.cancelJob(cj.id);
  await until(() => app.get().jobs.find((j) => j.id === cj.id)?.status === "cancelled", "collect cancelled");

  // Switching traces drops in-flight results of the old trace.
  const other = app.get().traces.find((x) => x.id !== app.get().traceId)!;
  A.setFrameRange([1, 2]);
  void A.openTrace(other.id);
  await until(() => app.get().traceStatus === "ready", "switched trace");
  await sleep(120);
  check(app.get().frameRange === null && app.get().trace!.id === other.id, "trace switch resets range");
  await until(() => app.get().passStatsStatus === "ready", "stats after switch");
  check(app.get().passStatsRange === null, "no stale stats from previous trace");
  check(app.get().laneIds.length >= 1, "lane choices carried by name");
}

// ---- SM breakdown flow against the mock (categories, envelopes, bars, breakdown, analysis job, selection) ---
{
  const pushes: [string, CategoryEnvelope | null][] = [];
  BA.registerCategorySink({ setCategoryData: (id, env) => pushes.push([id, env]) });
  BA.setTimelinePlotWidth(1500);
  const analysed = app.get().traces.find((x) => x.analysis?.state === "done")!;
  check(!!analysed, "mock has an analysed trace");
  void A.openTrace(analysed.id);
  await until(() => app.get().traceStatus === "ready" && app.get().trace?.id === analysed.id, "analysed trace open");
  await until(() => app.get().categoryDefs !== null && app.get().actionStallBars !== null, "categories + stall bars");
  const s1 = app.get();
  const win = s1.analysis;
  check(win.state === "done" && win.frames > 0 && s1.analysedWindows.length === 1 && s1.analysedWindows[0].endNs === win.windowEndNs, `analysis state + window (${win.frames} frames)`);
  check(s1.stallTypes.length === 17 && s1.categoryDefs!.length === 7 && s1.actionStallBars!.typeCount === 17, "stall types, categories, bars");
  const bars = unpackStallBars(s1.actionStallBars!.records, 17);
  const tr = s1.trace!;
  check(bars.count > 0 && Array.from(bars.actionId).every((a) => tr.index.start[a] >= win.windowStartNs! && tr.index.start[a] < win.windowEndNs!), `bars only inside the window (${bars.count})`);
  const colors = new Uint8Array(await api.getStallColors(tr.id));
  check(colors.length === tr.index.count && colors[bars.actionId[0]] !== NO_STALL && colors[tr.index.count - 1] === NO_STALL, "stall colours: one byte per action");

  // envelopes for the visible (non-hidden, non-bar) categories only: pipes by default
  const zoom = { startNs: win.windowStartNs!, endNs: win.windowStartNs! + (win.windowEndNs! - win.windowStartNs!) / 2 };
  pushes.length = 0;
  A.onViewChange(zoom);
  await until(() => pushes.some(([id, e]) => id === "pipes" && e !== null), "pipes envelope pushed");
  check(!pushes.some(([id]) => id === "stalls" || id === "memory" || id === "stallSamples"), "hidden / bar categories not fetched");
  const pe = pushes.find(([id, e]) => id === "pipes" && e !== null)![1]!;
  check(pe.source === "action" && pe.buckets >= 1500 && pe.data.length === pe.buckets * 8 * 3, `per-action source when zoomed out (${pe.buckets} buckets × 8 lanes; collapsed Issue row: 2 per px)`);
  let withData = 0;
  for (let bk = 0; bk < pe.buckets; bk++) if (pe.data[(bk * 8 + 1) * 3 + 1] > 0) withData++;
  check(withData > pe.buckets * 0.2, `envelope has values inside the window (${withData}/${pe.buckets} buckets)`);
  const req0 = BA.breakdownStats.laneRequests;
  const span = zoom.endNs - zoom.startNs;
  A.onViewChange({ startNs: zoom.startNs + span * 0.05, endNs: zoom.endNs + span * 0.05 });
  await sleep(BA.CATEGORY_DEBOUNCE_MS + 30);
  check(BA.breakdownStats.laneRequests === req0 && BA.shownEnvelope("pipes") === pe, "small pan: cache hit, same envelope object");
  BA.setCategoryMode("memory", "expanded");
  await until(() => !!BA.shownEnvelope("memory"), "memory envelope after enabling it");
  check(BA.shownEnvelope("memory")!.data.length === BA.shownEnvelope("memory")!.buckets * 12 * 3, "memory: 12 lanes");
  check(Math.abs(BA.shownEnvelope("memory")!.buckets - BA.shownEnvelope("pipes")!.buckets) <= 0.1 * BA.shownEnvelope("pipes")!.buckets && BA.shownEnvelope("pipes")!.buckets >= 2 * 1500 * 0.9, `line rows and the pipes' Issue summary row get 2 buckets per px (${BA.shownEnvelope("memory")!.buckets} vs ${BA.shownEnvelope("pipes")!.buckets})`);
  // zoom in on one action: samples source
  const a0 = bars.actionId[Math.floor(bars.count / 2)];
  A.onViewChange({ startNs: tr.index.start[a0] - 2000, endNs: tr.index.end[a0] + 2000 });
  await until(() => BA.shownEnvelope("pipes")?.source === "samples", "samples source when zoomed in");
  BA.setCategorySource("pipes", "action");
  await until(() => BA.shownEnvelope("pipes")?.source === "action", "per-category source override");
  BA.setCategorySource("pipes", "auto");
  BA.setCategoryMode("memory", "hidden");
  // stall cycles lanes: PM warps × rate factor (cycles/µs, GPU-wide), unit from the scale
  BA.setCategoryMode("stalls", "expanded");
  await until(() => !!BA.shownEnvelope("stalls"), "stalls envelope");
  {
    const se = BA.shownEnvelope("stalls")!;
    let mx = 0;
    for (let i = 0; i < se.data.length; i++) if (se.data[i] === se.data[i]) mx = Math.max(mx, se.data[i]);
    const sdef = app.get().categoryDefs!.find((x) => x.id === "stalls")!;
    check(mx > 48 && mx <= 48 * app.get().stallScale!.rateFactor && sdef.series[0].unit === "cycles/µs" && !sdef.normalize, `stall lanes in cycles/µs (max ${mx.toExponential(2)})`);
  }
  BA.setCategoryMode("stalls", "hidden");

  // shaders in flight: shader list → series, envelope remapped to them, a selection fetches the shader breakdown
  {
    const shaders = app.get().occupancyShaders;
    const sdef = app.get().categoryDefs!.find((x) => x.id === "shaders")!;
    check(shaders.length > 0 && sdef.series.length === shaders.length && sdef.series.every((x, i) => x.key === C.shaderSeriesKey(shaders[i].shaderIndex)), `occupancy shaders loaded (${shaders.length})`);
    await until(() => !!BA.shownEnvelope("shaders"), "shaders envelope (collapsed by default)");
    const se = BA.shownEnvelope("shaders")!;
    const S = shaders.length;
    let maxTotal = 0;
    let present = 0;
    for (let bk = 0; bk < se.buckets; bk++) {
      let tot = 0;
      for (let s = 0; s < S; s++) {
        const v = se.data[(bk * S + s) * 3 + 1];
        if (v > 0) tot += v;
      }
      if (tot > 0) present++;
      maxTotal = Math.max(maxTotal, tot);
    }
    check(se.data.length === se.buckets * S * 3 && present > 0 && maxTotal <= 100 * S, `shaders envelope over every series (${present}/${se.buckets} buckets with residents)`);
    const pick = shaders[0].shaderIndex;
    A.setBottomTab("stats");
    BA.selectShader(pick);
    check(app.get().selectedShader === pick && app.get().bottomTab === "breakdown", "selecting a shader opens the Breakdown tab");
    await until(() => app.get().shaderBreakdownStatus === "ready" && app.get().shaderBreakdown?.shaderIndex === pick, "shader breakdown");
    const sb = app.get().shaderBreakdown!;
    check(sb.occupancy !== null && sb.occupancy.meanPct > 0 && sb.occupancy.maxPct <= 100 && sb.passes.length > 0 && sb.spanNs !== null, `shader breakdown: occupancy ${sb.occupancy?.meanPct.toFixed(1)}%, ${sb.passes.length} passes`);
    check(sb.stalls !== null && sb.stalls.shaderIndex === pick && sb.actionsAnalysed > 0, "shader breakdown: its stalls");
    A.setFrameRange([0, 0]);
    await until(() => app.get().shaderBreakdownStatus === "ready" && app.get().shaderBreakdown!.spanNs![1] <= tr.detail.frames[0].endNs + 1, "shader breakdown follows the frame range");
    A.setFrameRange(null);
    BA.selectShader(null);
    await until(() => app.get().shaderBreakdown === null && app.get().shaderBreakdownStatus === "idle", "shader selection cleared");
    A.setBottomTab("stats");
  }

  // breakdown + action stalls follow the selection
  A.selectAction(a0);
  check(app.get().bottomTab !== undefined, "tab state present");
  await until(() => app.get().breakdownStatus === "ready" && app.get().breakdownFor?.passKey === tr.index.pass[a0], "pass breakdown");
  const b = app.get().breakdown!;
  check(b.framesAnalysed > 0 && b.framesAnalysed <= win.frames && b.metrics.length === MOCK_BREAKDOWN_METRICS.length - 1 && b.stalls.length > 0 && b.samples > 0, `breakdown: ${b.framesAnalysed} frames, ${b.stalls.length} shaders, ${b.samples} samples`);
  check(!b.metrics.some((m) => m.group === "clock"), "the clock is not a breakdown row");
  check(b.stalls.every((sh) => Math.abs(sh.reasons.reduce((x, r) => x + r.pct, 0) - 100) < 1.5), "stall reasons sum to 100 % per shader");
  // cycles: stall metrics per frame in cycles, elapsed SM-cycles, Σ19 / elapsed = resident warps (≤ 48), pipes
  check(b.stallScale.smCount === 170 && b.stallScale.clockMhz !== null && b.stallScale.cycleUnit === "cycles" && s1.stallScale?.cycleUnit === "cycles", "pass + trace stall scale");
  const bStalls = b.metrics.filter((m) => m.group === "stalls");
  check(bStalls.length === 19 && bStalls.every((m) => m.unit === "cycles"), "stall metrics in cycles");
  const resident = bStalls.reduce((x, m) => x + (m.stats?.median ?? 0), 0) / b.elapsedCycles!.median;
  check(resident > 0.1 && resident <= 48, `Σ stall states / elapsed = ${resident.toFixed(2)} warps`);
  check(b.issueCycles !== null && b.issueCycles.busyCycles <= b.elapsedCycles!.max && b.pipeCycles.every((p, i, a) => i === 0 || a[i - 1].busyCycles >= p.busyCycles) && b.pipeCycles.every((p) => p.busyCycles > 0 || (p.activeCycles ?? 0) > 0), "issue + math pipes, sorted, non-zero");
  // est cycles: per reason, Σ over shaders = the pass's PM cycles of that type (over the stall-analysed actions)
  const estSum = new Map<number, number>();
  for (const sh of b.stalls) for (const r of sh.reasons) if (r.estCycles !== null) estSum.set(r.typeIndex, (estSum.get(r.typeIndex) ?? 0) + r.estCycles);
  check(estSum.size > 0 && b.stalls.every((sh) => sh.reasons.every((r) => r.estCycles === null || r.estCycles >= 0)), `est cycles present (${estSum.size} types)`);
  await until(() => app.get().actionStalls?.actionId === a0, "action stalls");
  check(app.get().actionStalls!.analysed && app.get().actionStalls!.samples > 0, "selected action analysed");
  check(app.get().actionStalls!.stallScale.cycleUnit === "cycles" && app.get().actionStalls!.stalls.some((sh) => sh.reasons.some((r) => r.estCycles !== null && r.estCycles > 0)), "action est cycles");
  // a frame range: selection cycles of its time span
  A.setFrameRange([0, Math.min(win.frames - 1, 3)]);
  await until(() => app.get().rangeCyclesStatus === "ready" && app.get().rangeCycles !== null, "range cycles");
  {
    const rc = app.get().rangeCycles!;
    const sp = BA.frameRangeNs(tr.detail.frames, app.get().frameRange ?? [0, Math.min(win.frames - 1, 3)])!;
    check(rc.t0Ns === sp[0] && rc.t1Ns === sp[1] && rc.coveredNs > 0 && rc.coveredNs <= sp[1] - sp[0] && rc.elapsedSmCycles! > 0 && rc.clockSource === "series" && rc.smCount === 170, "range: span, coverage, elapsed, clock");
    check(rc.stalls.every((x, i, a) => x.metric !== "Stalled on Selected" && (i === 0 || a[i - 1].cycles >= x.cycles)) && rc.issuingCycles! > 0, "range: stalls sorted, Issuing apart");
    check(rc.issue !== null && rc.issue.busyCycles <= rc.elapsedSmCycles! && rc.pipes.every((p) => p.busyCycles <= rc.elapsedSmCycles!) && rc.smThroughputPct !== null, "range: pipes within elapsed");
  }
  // memory analysis (docs/MEMORY_ANALYSIS.md): of the pass over the range and of the range's span
  await until(() => app.get().memPassStatus === "ready" && app.get().memPass?.scope.passKey === tr.index.pass[a0] && app.get().memPass?.scope.frameStart === 0, "pass memory analysis");
  await until(() => app.get().memRangeStatus === "ready" && app.get().memRange !== null, "range memory analysis");
  {
    const sp = BA.frameRangeNs(tr.detail.frames, app.get().frameRange!)!;
    const mr = app.get().memRange!;
    check(mr.scope.kind === "range" && mr.scope.t0Ns === sp[0] && mr.scope.t1Ns === sp[1], "memory: range scope = the span");
    const mp = app.get().memPass!;
    check(mp.units.length > 0 && mp.latency.some((l) => l.id === "texture") && mp.patterns.some((x) => x.status === "not_measurable"), "memory: units, latency, patterns");
  }
  // atomics (docs/GPU_IDLE_AND_ATOMICS.md): pass and range scopes like memory; GPU idle scene of the whole trace
  await until(() => app.get().atomPassStatus === "ready" && app.get().atomPass?.scope.passKey === tr.index.pass[a0], "pass atomics analysis");
  await until(() => app.get().atomRangeStatus === "ready" && app.get().atomRange !== null, "range atomics analysis");
  await until(() => app.get().gpuActivity !== null, `GPU activity scene (${BA.breakdownStats.activityRequests} requests, ${BA.breakdownStats.activityError})`);
  {
    const sp = BA.frameRangeNs(tr.detail.frames, app.get().frameRange!)!;
    const ar = app.get().atomRange!;
    check(ar.scope.kind === "range" && ar.scope.t0Ns === sp[0] && ar.scope.t1Ns === sp[1] && ar.hasTraffic && ar.traffic.length > 0, "atomics: range scope = the span, traffic");
    const ap = app.get().atomPass!;
    check(ap.hasTraffic === (ap.verdictKind !== "none") && (ap.hasTraffic || (ap.traffic.length === 0 && ap.shared === null)), "atomics: no traffic = verdict none, nothing listed");
    const sc = app.get().gpuActivity!;
    check(sc.gapStart.length > 0 && sc.stats.hasSubmits && sc.stats.medianGapNs !== null, "GPU activity: gaps between submits, median");
    check(sc.gapStart.every((x, i) => i === 0 || sc.gapStart[i - 1] <= x) && sc.burstStart.every((x, i) => i === 0 || sc.burstStart[i - 1] <= x), "GPU activity: gaps and bursts sorted");
    const tl = (globalThis as { __timeline?: { activityScene: unknown } }).__timeline;
    check(!tl || tl.activityScene === sc, "timeline shows the activity scene");
  }
  A.setFrameRange(null);
  await until(() => app.get().rangeCyclesStatus === "idle" && app.get().rangeCycles === null, "range cleared");
  await until(() => app.get().memRangeStatus === "idle" && app.get().memRange === null, "range memory cleared");
  await until(() => app.get().atomRangeStatus === "idle" && app.get().atomRange === null, "range atomics cleared");
  // the pass breakdown covers every analysed frame whatever frames are selected (stats need many instances)
  const bdAll = app.get().breakdown;
  A.setFrameRange([win.frames + 5, win.frames + 9]);
  await sleep(150);
  check(app.get().breakdownStatus === "ready" && app.get().breakdownFor?.range === null && !app.get().breakdownFor?.slice, "a frame range keeps the pass breakdown over all frames");
  check(app.get().breakdown === bdAll && (bdAll?.framesAnalysed ?? 0) > 0, "frame range: no refetch, analysed frames kept");
  // a precise selection inside an instance: that part of the pass, taken from every instance
  {
    const pk = tr.index.pass[a0];
    const s = tr.index.start[a0];
    const d = tr.index.end[a0] - s;
    A.setTimeRange([s + 0.25 * d, s + 0.5 * d]);
    await until(() => app.get().breakdownStatus === "ready" && !!app.get().breakdownFor?.slice, "breakdown of a slice");
    const sl = app.get().breakdownFor!.slice!;
    check(Math.abs(sl[0] - 0.25) < 1e-9 && Math.abs(sl[1] - 0.5) < 1e-9, `slice of the instance (${sl})`);
    const bs = app.get().breakdown!;
    check(bs.framesAnalysed === bdAll!.framesAnalysed && (bs.clippedSpans?.length ?? 0) > 1, "slice: one span per analysed instance, every frame");
    const ea = bdAll!.elapsedCycles?.median;
    const es = bs.elapsedCycles?.median;
    check(ea === undefined || es === undefined || (es! < ea! && es! > 0), "slice: fewer SM-cycles than the whole instances");
    check(SR.passSliceOf(tr.index, pk, { startNs: s - 1, endNs: tr.index.end[a0] + 1, wholeFrames: false }) === null, "an instance held whole = whole instances");
    check(SR.passSliceOf(tr.index, pk, { startNs: s, endNs: s + d, wholeFrames: true }) === null, "whole frames = whole instances");
    check(SR.sliceText([0.25, 0.5]) === "25–50% of each instance", "slice text");
    A.setTimeRange(null);
    await until(() => app.get().breakdownStatus === "ready" && !app.get().breakdownFor?.slice, "slice cleared");
  }
  const nMore = BD.framesToAnalyse(tr.detail, win, [win.frames + 5, win.frames + 9], null);
  check(nMore === win.frames + 10, `Analyse N frames covers the range (${nMore})`);
  check(BD.moreFrames(tr.detail, win) === Math.min(BD.coveredFrames(tr.detail), win.frames * 2), "more frames doubles the window");
  A.setFrameRange(null);

  // selection pushed to the MCP server (debounced)
  A.setBottomTab("breakdown");
  await sleep(200);
  const sel = mockMcpSelection as Record<string, unknown>;
  check(!!sel && sel.traceId === tr.id && sel.actionId === app.get().selection.actionId && sel.passKey === tr.index.pass[a0] && sel.view === "Breakdown" && typeof sel.viewT0Ns === "number" && sel.t0Ns === null, "selection pushed (trace, action, pass, view range, tab; no time range)");
  check(JSON.stringify(selectionOf(app.get())) === JSON.stringify(sel), "pushed payload = selectionOf(state)");
  A.setBottomTab("stats");

  // a trace without analysis: analyse it from the UI, data appears progressively
  const fresh = app.get().traces.find((x) => (x.analysis?.state ?? "none") === "none")!;
  void A.openTrace(fresh.id);
  await until(() => app.get().traceStatus === "ready" && app.get().trace?.id === fresh.id && app.get().categoryDefs !== null, "unanalysed trace open");
  await sleep(60);
  check(app.get().analysis.state === "none" && app.get().actionStallBars === null && app.get().analysedWindows.length === 0, "not analysed: no bars, everything greyed");
  const ft = app.get().trace!;
  A.selectAction(ft.index.byPass.get(ft.detail.passes[3].key)![0]);
  const refreshes = BA.breakdownStats.analysisRefreshes;
  await A.startAnalyze(2);
  check(app.get().jobs.some((j) => j.kind === "analyze" && j.id > 0), "analyze job registered");
  await until(() => app.get().analysis.state === "partial", "partial while running");
  await until(() => app.get().analysis.state === "done", "analysis done", 20000);
  await until(() => app.get().actionStallBars !== null && app.get().breakdownStatus === "ready" && (app.get().breakdown?.framesAnalysed ?? 0) > 0, "bars + breakdown after analysis");
  check(app.get().analysis.frames === 2 && BA.breakdownStats.analysisRefreshes - refreshes >= 2, `progressive refreshes (${BA.breakdownStats.analysisRefreshes - refreshes}), 2 frames`);
  check(app.get().trace?.id === fresh.id && app.get().selection.actionId !== null, "analysis job-done does not reopen the trace");
  check(mockBreakdown(fresh.id).analysis.state === "done", "mock analysis state");

  // analyse on demand: a "not analysed" span (veil label / Analyse button) → one window job, capped, no duplicate
  {
    const dur = ft.detail.meta.durationNs;
    const cov = ft.detail.meta.metricCoverageEndNs ?? dur;
    const t0 = Math.min(cov * 0.6, dur * 0.6);
    const t1 = t0 + (cov - t0) * 0.05;
    const before = app.get().analysedWindows.length;
    check(AW.clipSpan(t1, t0, dur, { startNs: t0 + 10, endNs: dur * 2 })?.[0] === t0 + 10, "clipSpan: ordered, clipped to the view");
    check(AW.clipSpan(-5, -1, dur) === null, "clipSpan: outside the trace → null");
    const est = await api.estimateAnalysis(ft.id, t0, t1, AW.ANALYSE_BUDGET_MS);
    const lines = AW.estimateLines(est, true, false);
    check(lines[0].startsWith("Click to analyse") && lines[0].includes("visible part") && lines.some((l) => /Nsight calls/.test(l)), `estimate tooltip (${lines.join(" | ")})`);
    const capped = AW.estimateLines({ ...est, capped: true, t1Ns: (t0 + t1) / 2, requestedMs: est.estimatedMs * 3 }, false, true);
    check(capped.some((l) => l.startsWith("Capped to the")) && capped.some((l) => /queues after/.test(l)), "capped / queued estimate said");
    const starts = AW.analyseStats.starts;
    const p1 = AW.analyseSpan(t0, t1);
    await p1;
    const dup = AW.analyseSpan(t0, t1); // a running job covers it: skipped
    await dup;
    check(AW.analyseStats.starts - starts === 1 && AW.analyseStats.skippedDuplicates >= 1, `one job for two clicks (${AW.analyseStats.starts - starts} starts)`);
    const job = AW.runningAnalyze(app.get());
    check(!!job && !!job.window && Math.abs(job.window[0] - t0) < 1, `the job carries its window (${JSON.stringify(job?.window)})`);
    const mark = AW.analysingMark(app.get());
    check(!!mark && /analys/.test(mark.label), `timeline mark (${mark?.label})`);
    await until(() => !AW.runningAnalyze(app.get()), "window analysis done", 20000);
    await until(() => app.get().analysedWindows.length > before || app.get().analysedWindows.some((w) => w.startNs <= t0 + 1 && w.endNs >= t1 - 1), "analysed windows list the new window");
    check(app.get().analysedWindows.some((w) => w.startNs <= t0 + 1 && w.endNs >= t1 - 1), `every analysed window listed (${JSON.stringify(app.get().analysedWindows)})`);
    check(!C.overlapsPartial(app.get().analysis, t0, t1), "finished window: not partial");
    check(C.overlapsPartial({ ...app.get().analysis, partial: [{ startNs: t0, endNs: t1 }] }, t1 - 1, t1 + 5), "overlapsPartial");
    const ow = C.occupancyWindowsOf({ ...app.get().analysis, occupancyEndNs: t0 });
    check(!!ow && ow.every((w) => w.endNs <= t0), "Shaders in flight windows end at occupancyEndNs");
    check(C.occupancyWindowsOf({ state: "done", frames: 1, windowStartNs: 0, windowEndNs: 10 }) === null, "older backend: no per-category windows");
    check(JSON.stringify(C.analysedWindowsOf({ state: "done", frames: 1, windowStartNs: 0, windowEndNs: 10, windows: [{ startNs: 0, endNs: 10 }, { startNs: 50, endNs: 60 }] })) === JSON.stringify([{ startNs: 0, endNs: 10 }, { startNs: 50, endNs: 60 }]), "analysedWindowsOf: every window");
  }
  BA.registerCategorySink(null);
}

// ---- shader profiling capture: preset cards, capture line, per-line SASS data (pure + mock flow) ----------
{
  check(CAP.PRESETS.map((p) => p.id).join() === "timing,metrics,shaderProfiling", "three collect presets, shader profiling last");
  const sp = CAP.PRESETS.find((p) => p.id === "shaderProfiling")!;
  check(/replay/i.test(sp.text) && /unperturbed/i.test(sp.text) && sp.mb === 16000, "shader profiling card: SASS counters need a replay, live timings unperturbed, Metrics bandwidth");
  check(CAP.captureText(null) === null && CAP.captureText(undefined) === null, "no capture info: no line");
  const metrics = CAP.captureText({ preset: "metrics", pcSamplesPerPmIntervalPerSm: null, pcSamplingIntervalCycles: 2048, perLineSassCounters: false, sassCountersFound: false, timingsPerturbed: false, note: null })!;
  check(metrics.text === "Metrics preset" && !metrics.warn && metrics.tip.includes("2048 cycles"), `metrics capture line (${metrics.text})`);
  const shader = CAP.captureText({ preset: "shaderProfiling", pcSamplesPerPmIntervalPerSm: 2000, pcSamplingIntervalCycles: 2048, perLineSassCounters: true, sassCountersFound: true, timingsPerturbed: true, note: "N" })!;
  check(shader.warn && shader.text.startsWith("Shader profiling capture: timings perturbed") && shader.text.includes("2,000 PC samples") && shader.text.endsWith("per-line SASS counters"), `shader profiling line (${shader.text})`);
  const off = CAP.captureText({ preset: "shaderProfiling", pcSamplesPerPmIntervalPerSm: 2000, pcSamplingIntervalCycles: null, perLineSassCounters: false, sassCountersFound: false, timingsPerturbed: true, note: null })!;
  check(off.text.endsWith("SASS counters off"), "Nsight turned the SASS counters off: said");
  const live = CAP.captureText({ preset: "shaderProfiling", pcSamplesPerPmIntervalPerSm: 100, pcSamplingIntervalCycles: 512, perLineSassCounters: false, sassCountersFound: false, timingsPerturbed: false, note: "L" })!;
  check(!live.warn && live.text.startsWith("Shader profiling preset") && live.text.endsWith("no SASS counters (live capture: replay only)"), `live shader profiling line (${live.text})`);
  const imported = CAP.captureText({ preset: null, pcSamplesPerPmIntervalPerSm: null, pcSamplingIntervalCycles: null, perLineSassCounters: false, sassCountersFound: true, timingsPerturbed: true, note: null })!;
  check(imported.warn && imported.tip.startsWith("Imported file"), "imported file with SASS counters: perturbed, says why");
  check(predOnThreadsPerWarp({ instExecuted: 10, threadInstExecutedPredOn: 250, activeThreadsPerWarp: 26 }) === 25, "derived pred-on threads per warp");
  check(predOnThreadsPerWarp({ instExecuted: 0, threadInstExecutedPredOn: 0, activeThreadsPerWarp: 0 }) === null, "no executed instructions: no derived value");

  // collect with the preset → the new trace is marked; its analysis gives SASS hot lines and every line
  const n0 = app.get().traces.length;
  await A.startCollect(
    { executable: "C:/apps/scene_viewer.exe", arguments: [], workingDir: null, triggerType: "frame", triggerValue: 30, limitFrames: 4, limitSubmits: null, preset: "shaderProfiling" },
    { metrics: [], exactValues: true, maxValueFrames: 200 },
  );
  await until(() => app.get().traces.length === n0 + 1 && app.get().traceStatus === "ready" && /scene_viewer/.test(app.get().trace?.detail.meta.name ?? ""), "shader profiling trace opened", 20000);
  const cap = app.get().trace!.detail.capture!;
  check(!!cap && cap.preset === "shaderProfiling" && cap.timingsPerturbed && cap.pcSamplesPerPmIntervalPerSm === 2000, "collected trace carries its capture info");
  const id = app.get().trace!.id;
  await A.startAnalyze(2);
  await until(() => app.get().analysis.state === "done", "shader profiling trace analysed", 20000);
  const sb = (await mockInvoke("get_shader_breakdown", { traceId: id, shaderIndex: 0 })) as ShaderBreakdown;
  const hs = sb.hotspots!;
  check(!!hs && hs.lines.length > 0 && hs.lines.length <= 40 && !!hs.sass && (hs.linesStored ?? 0) > hs.lines.length, `hot lines with SASS counters, more lines stored (${hs?.lines.length} of ${hs?.linesStored})`);
  check(hs.lines.every((l, i) => i === 0 || hs.lines[i - 1].samples >= l.samples), "hot lines hottest first");
  const all = (await api.getShaderLines(id, 0, "samples", 0, 5000))!;
  check(all.total === hs.linesStored && all.lines.length === all.total && all.sourceType === "intermediate", "every line with data, SPIR-V lines");
  check(all.lines.some((l) => l.samples === 0 && l.sass !== null), "lines executed without samples are kept");
  const div = (await api.getShaderLines(id, 0, "divergence", 0, 20))!;
  check(div.lines.length === 20 && div.lines.every((l, i) => i === 0 || l.sass!.activeThreadsPerWarp >= div.lines[i - 1].sass!.activeThreadsPerWarp), "divergence sort: fewest active threads first");
  const page = (await api.getShaderLines(id, 0, "line", 5, 10))!;
  check(page.lines.length === 10 && page.lines[0].line === all.lines.map((l) => l.line).sort((a, b) => a - b)[5], "line sort with offset");
  // a trace collected with the Metrics preset: no SASS counters, not perturbed
  const plain = app.get().traces.find((x) => x.id !== id)!;
  const pd = (await mockInvoke("get_trace_detail", { traceId: plain.id })) as TraceDetail;
  check(!pd.capture?.timingsPerturbed, "other traces are not marked");
}

// ---- all GPU metrics: packed lanes, coverage, view categories, pass columns (pure) ------------------------
{
  // packed lanes: envelope + stored spans; round trip
  const vals = Float32Array.from({ length: 2 * 4 * 3 }, (_, i) => i);
  const buf = MV.packMetricLanes(2, 4, 1000, 250, vals, [[1000, 1500], [1750, 2000]]);
  const d = MV.decodeMetricLanes(buf)!;
  check(!!d && d.lanes === 2 && d.env.buckets === 4 && d.env.t0 === 1000 && d.env.t1 === 2000 && d.env.data[5] === 5, "metric lanes: envelope decoded");
  check(Array.from(d.env.loaded!).join() === "1000,1500,1750,2000", "metric lanes: stored spans decoded");
  check(MV.decodeMetricLanes(buf.slice(0, buf.byteLength - 8)) === null, "metric lanes: truncated trailer rejected");
  // what a view still misses → one on-demand window; once served, the merged spans cover it
  const miss = MV.missingSpans(d.env.loaded, { startNs: 1200, endNs: 1900 }, 5000);
  check(JSON.stringify(miss) === JSON.stringify([[1500, 1750]]), `missing part of the view (${JSON.stringify(miss)})`);
  check(MV.missingSpans(d.env.loaded, { startNs: 1100, endNs: 1400 }, 5000).length === 0, "stored view: nothing missing");
  check(JSON.stringify(MV.missingSpans(new Float64Array(0), { startNs: -50, endNs: 300 }, 200)) === JSON.stringify([[0, 200]]), "nothing stored: the whole (clamped) view is missing");
  const merged = MV.mergeSpans(d.env.loaded!, [1450, 1800]);
  check(Array.from(merged).join() === "1000,2000", `window merge joins the spans (${Array.from(merged).join()})`);
  check(Array.from(MV.mergeSpans([0, 10, 20, 30], [10, 20])).join() === "0,30" && Array.from(MV.mergeSpans([0, 10], [40, 50])).join() === "0,10,40,50", "touching spans join, distant ones stay apart");
  check(MV.missingSpans(merged, { startNs: 1200, endNs: 1900 }, 5000).length === 0, "after the merge the view is covered");
  // the source trailer: bucket-mean spans, per-lane sources, samples in range (model::pack_metric_lanes_ext)
  {
    const src = { samplesInRange: 12345, approx: [[1500, 1750, 250]] as [number, number, number][], flags: [3, 2] };
    const bx = MV.decodeMetricLanes(MV.packMetricLanes(2, 4, 1000, 250, vals, [[1000, 2000]], src))!;
    check(bx.env.samplesInRange === 12345 && Array.from(bx.env.approx!).join() === "1500,1750,250" && Array.from(bx.env.laneSources!).join() === "3,2", "metric lanes: source trailer decoded");
    check(d.env.approx === undefined && d.env.samplesInRange === undefined, "metric lanes: no trailer, no sources (older backend)");
    check(MV.approxBucketAt(bx.env.approx, 1600) === 250 && MV.approxBucketAt(bx.env.approx, 1200) === 0 && MV.approxBucketAt(bx.env.approx, 1750) === 0, "bucket-mean time lookup");
    check(MV.bucketNote(262_144) === "Nsight average over 262 µs buckets; zoom in for samples" && MV.formatBucketNs(2_064_000) === "2.06 ms" && MV.formatBucketNs(640) === "640 ns", `bucket note (${MV.bucketNote(262_144)})`);
    check(MV.laneFromBuckets(bx.env, 0) && MV.laneFromBuckets(bx.env, 1) && !MV.laneFromBuckets(d.env, 0), "lanes drawn from buckets");
    check(sourceTag(bx.env) === "≈ partly" && sourceTag({ approx: [0, 1, 1], laneSources: Uint8Array.from([2, 2]) }) === "≈ avg" && sourceTag(d.env) === "", "mixed / bucket-only / sample lanes labelled");
    check(sourceTag(bx.env, 1000, 1500) === "" && sourceTag(bx.env, 1600, 1700) === "≈ partly", "the tag follows the visible span");
    check(Array.from(MV.sampleSpans(bx.env.loaded, bx.env.approx)).join() === "1000,1500,1750,2000", "sample spans exclude the bucket means");
    // zoom level → source: zoomed out (≫ 2,000 samples) → buckets where nothing or too coarse; zoomed in → samples
    const view = { startNs: 1000, endNs: 2000 };
    const out = (e: Parameters<typeof MV.metricFetchPlan>[0], want = 1) => JSON.stringify(MV.metricFetchPlan(e, view, 5000, want));
    check(out({ loaded: [1000, 1500], samplesInRange: 1e6 }) === '{"samples":false,"buckets":true}', "zoomed out, part unloaded → buckets, never samples");
    check(out({ loaded: [1000, 2000], approx: [1500, 2000, 250], samplesInRange: 1e6 }, 200) === '{"samples":false,"buckets":false}', "zoomed out, bucket means fine enough → nothing");
    check(out({ loaded: [1000, 2000], approx: [1500, 2000, 250], samplesInRange: 1e6 }, 10) === '{"samples":false,"buckets":true}', "zoomed out, bucket means too coarse → finer buckets");
    check(out({ loaded: [1000, 2000], approx: [1500, 2000, 250], samplesInRange: 1500 }) === '{"samples":true,"buckets":false}', "zoomed in (< 2,000 samples) over bucket means → samples");
    check(out({ loaded: [1000, 2000], samplesInRange: 1500 }) === '{"samples":false,"buckets":false}', "zoomed in, all samples → nothing");
    check(out({ loaded: [1000, 2000], approx: [1990, 2000, 250], samplesInRange: 1500, t0: 1000, t1: 2000, buckets: 100 }) === '{"samples":false,"buckets":false}', "an edge bucket left as a mean is no reason to refetch");
    check(out({ loaded: [1000, 1500] }) === '{"samples":true,"buckets":false}', "older backend: samples for what is missing");
  }

  // views → timeline categories
  const lane = (m: number, label: string, unit: string, max: number, scale: "none" | "stall" | "pipe" = "none") => ({
    lane: { metricIndex: m, subIndex: 0, scale },
    metricName: `Metric ${label}`,
    label,
    unit,
    maxValue: max,
    color: null,
    sums: scale !== "none",
    passUnit: scale !== "none" ? "cycles" : unit,
  });
  const view = {
    id: "stalls",
    label: "Stalls",
    description: "",
    groups: [
      { id: "st_cycles", label: "Stall cycles", stacked: true, lanes: [lane(1, "Long Scoreboard", "cycles/µs", 48 * 400, "stall"), lane(2, "Barrier", "cycles/µs", 48 * 400, "stall")], stats: [0, 1] },
      { id: "st_misc", label: "Misc", stacked: false, lanes: [lane(3, "VRAM", "% of peak", 100), lane(4, "Clock", "MHz", 3000)], stats: [0] },
      { id: "st_more", label: "More", stacked: false, lanes: [lane(5, "L2", "% of peak", 100)], stats: [] },
    ],
  };
  const mc = MV.metricCategories(view, []);
  check(mc.defs.length === 3 && mc.defs.every((c) => c.id.startsWith(MV.METRIC_CATEGORY_PREFIX) && c.gapLabel === MV.NOT_LOADED_LABEL), "one category per group, greyed 'loading…' where not stored");
  const st = mc.defs[0];
  check(st.kind === "stacked" && st.rows![0].kind === "stacked" && st.rows![0].maxValue === 48 * 400 && st.series[0].unit === "cycles/µs" && !st.normalize, "stall group: one unnormalised stack in cycles/µs");
  check(mc.defs[1].kind === "lanes" && mc.defs[1].summary?.kind === "max" && mc.defs[1].series[1].maxValue === 3000, "lane group: one row per lane, max strip");
  check(mc.defs[0].defaultMode === "expanded" && mc.defs[1].defaultMode === "expanded" && mc.defs[2].defaultMode === "collapsed", "first two groups expanded, the rest collapsed");
  check(mc.lanes.get(mc.defs[1].id)!.map((l) => l.lane.metricIndex).join() === "3,4", "lanes per category in series order");
  const pinned = [lane(9, "Pinned one", "GB/s", 900), lane(3, "VRAM", "% of peak", 100)];
  const mp = MV.metricCategories(view, pinned);
  check(mp.defs[0].id === MV.PINNED_CATEGORY && mp.defs[0].series.length === 2 && mp.defs.length === 4, "pinned metrics: their own category first");
  check(MV.metricCategories(null, []).defs.length === 0, "no view, nothing pinned: no categories");
  const cols = MV.metricColumns(view, pinned);
  check(cols.map((c) => c.id).join() === "9.0,3.0,1.0.stall,2.0.stall" && cols[2].unit === "cycles" && cols[2].sums && !cols[0].sums, `pass columns: pinned then the groups' stats lanes, no duplicates (${cols.map((c) => c.id).join()})`);
  check(!cols.some((c) => c.id.includes(":")), "column ids are sort-safe (no ':')");
  // pass rows with the view columns appended after the imported metric columns
  const ps: PassStats[] = [
    { pass: { key: 7, label: "Pass A", queueRow: 0, instances: 2, order: 0 } as unknown as PassStats["pass"], durationNs: computeStats([10, 12])!, metrics: [] },
    { pass: { key: 8, label: "Pass B", queueRow: 0, instances: 2, order: 1 } as unknown as PassStats["pass"], durationNs: computeStats([20, 22])!, metrics: [] },
  ];
  const extra = { ids: ["9.0", "3.0"], byPass: new Map([[8, [computeStats([5, 7]), null]]]) };
  const rows = buildPassRows(ps, [], 1000, undefined, undefined, extra);
  check(rows[0].metrics.length === 2 && rows[0].metrics.every((m) => m === null) && rows[1].metrics[0]!.median === 6 && rows[1].metrics[1] === null, "view columns: values by pass, missing = null");
  const sorted = sortPassRows(rows, { col: metricSortCol("9.0", "median"), dir: -1 }, ["9.0", "3.0"]);
  check(sorted[0].key === 8, "sort by a view column");

  // catalog search, pinned refs by name, home lane of a metric
  const cat = [
    { metricIndex: 3, name: "VRAM Total Bandwidth", description: "dram sectors", fullId: "dram__sectors.avg.pct_of_peak_sustained_elapsed", view: "memory", group: "mem_vram", subs: [{ subIndex: 0, name: "Throughput %", fullId: "x", kind: "perCycle" as const, unit: "% of peak", derivation: { factor: 1, cyclesExp: 0, durExp: 0, domain: null }, checkError: null }, { subIndex: 2, name: "GB/s", fullId: "y", kind: "perTime" as const, unit: "GB/s", derivation: { factor: 2, cyclesExp: 1, durExp: -1, domain: "dram" as const }, checkError: 1e-8 }], state: "done" as const, loaded: 1, zeroIsNoData: false, maxValue: 40 },
    { metricIndex: 4, name: "GPC Frequency", description: "", fullId: "gpc__cycles_elapsed.avg.per_second", view: "system", group: "sy_clocks", subs: [{ subIndex: 0, name: "MHz", fullId: "z", kind: "perTime" as const, unit: "MHz", derivation: null, checkError: null }], state: "partial" as const, loaded: 0.4, zeroIsNoData: false, maxValue: 2100 },
  ];
  check(MV.searchCatalog(cat, "vram dram").length === 1 && MV.searchCatalog(cat, "SYSTEM").length === 1 && MV.searchCatalog(cat, "").length === 2, "catalog search: all words, any field, case-insensitive");
  const home = MV.laneForMetric(cat[1], [view]);
  check(home?.lane.metricIndex === 4 && home.label === "Clock" && home.unit === "MHz", "a metric's lane comes from its home view");
  const gbs = MV.laneForMetric(cat[0], [], 2);
  check(gbs?.unit === "GB/s" && gbs.lane.subIndex === 2, "a derivable sub-metric can be pinned");
  const refs = [MV.pinnedRefOf(gbs!, cat), { name: "Not In This Trace", sub: "x", scale: "none" as const }];
  const back = MV.resolvePinned(refs, cat, []);
  check(back.length === 1 && back[0].lane.subIndex === 2 && refs[0].sub === "GB/s", "pinned refs resolve by name (unknown ones dropped)");
}

// ---- all GPU metrics flow against the mock (views, lanes, on-demand windows, load job, pass columns) --------
{
  const pushes: [string, CategoryEnvelope | null][] = [];
  BA.registerCategorySink({ setCategoryData: (id, env) => pushes.push([id, env]) });
  BA.setTimelinePlotWidth(1200);
  const t = app.get().traces[0];
  const req0 = MA.metricStats.windowRequests;
  const breq0 = MA.metricStats.bucketRequests;
  mockResetMetrics(t.id);
  void A.openTrace(t.id);
  pushes.length = 0; // the previous trace's pushes (the closing pushed null for each category synchronously)
  await until(() => app.get().traceStatus === "ready" && app.get().trace?.id === t.id, "trace open (metrics)");
  await until(() => (app.get().metricViews?.length ?? 0) === 8 && app.get().metricCategoryDefs.length > 0, "views + categories");
  const s0 = app.get();
  check(s0.metricViewId === "overview" && s0.metricCatalog!.length === MOCK_METRIC_DEFS.length, "overview by default, catalog loaded");
  const ov = s0.metricCategoryDefs[0];
  check(ov.id.startsWith("mv:overview:") && ov.gapLabel === MV.NOT_LOADED_LABEL, "overview group category");
  // whole trace visible at open: only the first 10 % is stored → envelope with stored spans, a window request for the rest
  const dur = s0.trace!.detail.meta.durationNs;
  await until(() => pushes.some(([id, e]) => id === ov.id && e !== null), "overview envelope pushed");
  const e0 = pushes.find(([id, e]) => id === ov.id && e !== null)![1]!;
  check(!!e0.loaded && e0.loaded.length === 2 && near(e0.loaded[1], dur * 0.1, 1e-6), `stored spans: the first 10 % (${Array.from(e0.loaded ?? []).map((x) => Math.round(x)).join()} of ${dur}, env ${e0.t0}..${e0.t1})`);
  {
    // NaN (not zero) where not stored
    const S = ov.series.length;
    const late = Math.floor(e0.buckets * 0.8);
    check(Number.isNaN(e0.data[(late * S) * 3 + 1]) && e0.data[(1 * S) * 3 + 1] === e0.data[(1 * S) * 3 + 1], "not stored reads NaN, never a fake 0");
  }
  // zoomed out (≫ 2,000 samples in view): bucket aggregates for the view, never the samples, never a full load
  await until(() => MA.metricStats.bucketRequests > breq0, "buckets requested for the unloaded part");
  await until(() => {
    const e = BA.shownEnvelope(ov.id);
    return !!e?.loaded && MV.missingSpans(e.loaded, { startNs: 0, endNs: dur }, dur).length === 0;
  }, "view drawn at once from bucket aggregates", 8000);
  {
    const e = BA.shownEnvelope(ov.id)!;
    check(MA.metricStats.windowRequests === req0, `zoomed out: no sample window requested (${MA.metricStats.windowRequests - req0})`);
    check(!!e.approx && e.approx.length >= 3 && near(e.approx[0], dur * 0.1, 0.01) && near(e.approx[2], dur / 1024, 1e-6), `bucket spans after the stored 10 % (${Array.from(e.approx ?? []).slice(0, 3).map((x) => Math.round(x)).join()})`);
    check(MV.laneFromBuckets(e, 0) && (e.laneSources![0] & 1) !== 0, "lane 0: samples then buckets");
    check(sourceTag(e) === "≈ partly", `mixed lane labelled (${sourceTag(e)})`);
    check(MV.approxBucketAt(e.approx, dur * 0.05) === 0 && MV.approxBucketAt(e.approx, dur * 0.5) > 0, "the tooltip knows which times are bucket averages");
    const late = Math.floor(e.buckets * 0.8);
    const S = ov.series.length;
    check(e.data[(late * S) * 3] === e.data[(late * S) * 3 + 2], "a bucket mean has no min/max envelope");
  }
  {
    const st = (await api.getMetricLoadStatus(t.id)).state;
    check(st !== "running" && st !== "done" && app.get().metricCatalog!.some((m) => m.state === "partial" || m.state === "pending"), `no automatic full load (${st})`);
  }
  // zoom in to 10 ms (< 2,000 samples): the samples of the visible span replace the bucket means
  {
    const z = { startNs: dur * 0.5, endNs: dur * 0.5 + 10e6 };
    A.onViewChange(z);
    await until(() => MA.metricStats.windowRequests > req0, "zoomed in: the visible span's samples requested");
    await until(() => {
      const e = BA.shownEnvelope(ov.id);
      return !!e && e.t0 >= z.startNs - 1e7 && !MV.metricFetchPlan({ ...e, samplesInRange: 1500 }, z, dur, 1e4).samples;
    }, "zoomed in: drawn from samples", 8000);
    const e = BA.shownEnvelope(ov.id)!;
    check(MV.approxBucketAt(e.approx, z.startNs + 5e6) === 0 && sourceTag(e, z.startNs + 1e6, z.endNs - 1e6) === "", `samples replaced the bucket means in view (${Array.from(e.approx ?? []).map(Math.round).join()} ${sourceTag(e)} ${e.t0}..${e.t1})`);
    const w1 = MA.metricStats.windowRequests;
    await new Promise((r) => setTimeout(r, 300));
    check(MA.metricStats.windowRequests === w1, "drawn from samples: no further window request");
    A.onViewChange({ startNs: 0, endNs: dur });
  }
  // the on-demand fetch runs as a window-only job until idle
  await api.requestMetricWindow(t.id, [0], 0, dur);
  check((await api.getMetricLoadStatus(t.id)).state === "window", "on-demand fetch: a window-only load");
  // switching views: new categories, focus, columns; pass stats arrive for the columns
  MA.selectMetricView("memory");
  await until(() => app.get().metricCategoryDefs.some((d) => d.id.startsWith("mv:memory:")), "memory view categories");
  check(!app.get().metricCategoryDefs.some((d) => d.id.startsWith("mv:overview:")), "previous view's categories gone");
  await until(() => (app.get().metricPassStats?.rows.length ?? 0) > 0 && app.get().metricPassStats!.columns.join() === app.get().metricColumns.map((c) => c.id).join(), "memory pass stats for its columns");
  // pin a metric from the browser: a pinned category first, a column, persisted by name
  const hit = app.get().metricCatalog!.find((m) => m.name === "VidL2 Sector Hit-Rate")!;
  MA.pinMetric(hit.metricIndex);
  await until(() => app.get().metricCategoryDefs[0]?.id === MV.PINNED_CATEGORY, "pinned category");
  check(app.get().pinnedLanes.length === 1 && app.get().pinnedLanes[0].unit === "% hits" && app.get().metricColumns[0].id === MV.laneKey(app.get().pinnedLanes[0].lane), "pinned lane: % hits, first pass column");
  check(MV.loadMetricPrefs().pinned[0]?.name === "VidL2 Sector Hit-Rate" || typeof localStorage === "undefined", "pinned metric persisted by name");
  // "Load all metrics": a metrics job on the job UI; job-done does not reopen the trace; everything stored after
  const selBefore = app.get().selection;
  await MA.loadAllMetrics();
  await until(() => app.get().jobs.some((j) => j.kind === "metrics"), "metrics job on the job UI");
  await until(() => app.get().metricLoad?.state === "done" && app.get().metricCatalog!.every((m) => m.state === "done" || m.state === "zero"), "everything stored after the load", 10000);
  check(app.get().trace?.id === t.id && app.get().selection === selBefore, "metrics job-done keeps the open trace and selection");
  MA.unpinLane(MV.laneKey(app.get().pinnedLanes[0].lane));
  check(app.get().pinnedLanes.length === 0 && app.get().metricCategoryDefs[0]?.id !== MV.PINNED_CATEGORY, "unpinned");
  MA.selectMetricView("overview");
  // a metric lane clicked in the timeline becomes the stats panel's metric (per-frame values from its series)
  {
    await until(() => app.get().metricCategoryDefs.some((d) => d.id.startsWith("mv:overview:")), "overview categories again");
    const pass = app.get().trace!.detail.passes[3].key;
    A.selectPass(pass);
    await until(() => app.get().passFramesStatus === "ready" && app.get().passFramesFor?.passKey === pass, "pass frames (imported metric)");
    const defId = app.get().detailMetricId;
    check(defId !== null && app.get().passFramesFor?.metricId === defId, "default: the imported metric");
    const cat = app.get().metricCategoryDefs.find((d) => d.kind === "lanes")!;
    const key = cat.series[0].key;
    check(cat.metricSeries === true, "view categories are metric rows");
    A.selectTimelineMetric({ kind: "series", category: cat.id, key });
    check(app.get().detailLane !== null && MV.laneKey(app.get().detailLane!.lane) === key && app.get().detailMetricId === defId, "lane click → the panel's metric (default kept)");
    await until(() => app.get().passFramesStatus === "ready" && app.get().passFramesFor?.metricId === A.detailMetricKey(app.get()), "pass frames of the lane");
    const pf = app.get().passFrames!;
    check(pf.length > 0 && pf.some((r) => r.value !== null) && pf.every((r, i) => i === 0 || r.frame > pf[i - 1].frame), "per-frame lane values, one per frame");
    check(selectionOf(app.get())?.metric?.metricIndex === app.get().detailLane!.lane.metricIndex, "MCP selection reports the lane's metric");
    A.selectTimelineMetric({ kind: "series", category: "mv:none", key });
    check(app.get().detailLane !== null && MV.laneKey(app.get().detailLane!.lane) === key, "a click outside the metric views changes nothing");
    const imported = app.get().trace!.detail.metrics.find((m) => m.hasSeries && metricKeyId(m.key) !== defId)!;
    A.selectTimelineMetric({ kind: "lane", key: imported.key });
    check(app.get().detailLane === null && app.get().detailMetricId === metricKeyId(imported.key), "a metric lane click → that imported metric");
    A.setDetailMetric(defId);
    await until(() => app.get().passFramesStatus === "ready" && app.get().passFramesFor?.metricId === defId, "back to the default metric");
    A.selectPass(null);
  }
  // leaving a trace stops its window-only load (no fetching for a trace no longer shown); a full load goes on
  const wjob = await api.requestMetricWindow(t.id, [0], 0, dur);
  check((await api.getMetricLoadStatus(t.id)).state === "window", "window-only load before leaving the trace");
  const other = app.get().traces.find((x) => x.id !== t.id)!;
  void A.openTrace(other.id);
  await until(() => app.get().jobs.some((j) => j.id === wjob && j.status !== "running"), "the left trace's window load ended", 4000);
  check(app.get().jobs.find((j) => j.id === wjob)?.status === "cancelled", `the left trace's window load was stopped, not left to idle (${app.get().jobs.find((j) => j.id === wjob)?.status})`);
  await until(() => app.get().traceStatus === "ready" && app.get().trace?.id === other.id, "other trace open");
  BA.registerCategorySink(null);
}

// ---- insights + transcripts (pure) ----------------------------------------------------------------------
{
  const tr = mockTrace(1);
  const idx = buildTraceIndex(tr.detail, await api.getActionsPacked(1));
  const times = { index: idx, frames: tr.detail.frames, durationNs: tr.meta.durationNs };
  const pk = tr.detail.passes[5].key;
  const all = Array.from(idx.byPass.get(pk)!);
  const sp = IN.scopeSpans({ traceId: 1, passKey: pk }, times);
  check(sp.length === all.length * 2 && sp[0] === idx.start[all[0]] && sp[1] === idx.end[all[0]], "pass scope: one span per instance");
  const sp2 = IN.scopeSpans({ traceId: 1, passKey: pk, frameRange: { start: 0, end: 2 } }, times);
  check(sp2.length === 6 && all.slice(0, 3).every((a, i) => sp2[2 * i] === idx.start[a]), `pass scope in frames 0..2: 3 spans (${sp2.length / 2})`);
  check(JSON.stringify(IN.scopeSpans({ traceId: 1, timeRange: { t0Ns: 5, t1Ns: 9 }, passKey: pk }, times)) === "[5,9]", "time range wins");
  check(JSON.stringify(IN.scopeSpans({ traceId: 1, actionId: 3 }, times)) === JSON.stringify([idx.start[3], idx.end[3]]), "action scope");
  const fr = IN.scopeSpans({ traceId: 1, frameRange: { start: 1, end: 2 } }, times);
  check(fr[0] === tr.detail.frames[1].startNs && fr[1] === tr.detail.frames[2].endNs, "frame-range scope");
  check(JSON.stringify(IN.scopeSpans({ traceId: 1 }, times)) === JSON.stringify([0, tr.meta.durationNs]), "trace-wide scope");
  check(IN.spansOverlap([10, 20], { startNs: 19, endNs: 30 }) && !IN.spansOverlap([10, 20], { startNs: 21, endNs: 30 }), "spansOverlap");
  check(JSON.stringify(IN.spansHull([30, 40, 10, 20])) === "[10,40]" && IN.spansHull([]) === null, "spansHull");

  const ins = (id: number, severity: string, passKey: number | undefined, created: number): Insight => ({
    id,
    createdAtMs: created,
    title: `t${id}`,
    finding: "f",
    category: "memory_latency",
    severity,
    scope: { traceId: 1, passKey },
    evidence: [{ kind: "metric", metric: "SM Throughput", passKey: id === 3 ? 7 : undefined, value: 10, unit: "%" }],
    confidence: "high",
    fixCandidates: [],
    sourceRefs: [],
  });
  const list = [ins(1, "low", pk, 1), ins(2, "high", undefined, 2), ins(3, "medium", 99, 3), ins(4, "high", pk, 4)];
  check(IN.sortInsights(list).map((i) => i.id).join() === "4,2,3,1", "sorted by severity then newest");
  check(JSON.stringify(IN.severityCounts(list)) === JSON.stringify([["high", 2], ["medium", 1], ["low", 1]]), "severity counts");
  const spansOf = (i: Insight) => IN.scopeSpans(i.scope, times);
  check(IN.filterInsights(list, "pass", { passKey: pk, view: null, spansOf }).map((i) => i.id).join() === "1,4", "filter by pass");
  check(IN.filterInsights(list, "pass", { passKey: 7, view: null, spansOf }).map((i) => i.id).join() === "3", "evidence pass counts");
  check(IN.filterInsights(list, "pass", { passKey: null, view: null, spansOf }).length === 0, "no pass selected: none");
  const a0 = all[0];
  const inView = IN.filterInsights(list, "view", { passKey: null, view: { startNs: idx.start[a0], endNs: idx.end[a0] }, spansOf }).map((i) => i.id);
  check(inView.includes(1) && inView.includes(4) && inView.includes(2), `in view: pass instances + trace-wide (${inView})`);
  const ann = IN.insightAnnotations(list, times);
  check(ann.label === "Insights" && ann.items.length === 4 && ann.items[1].color === IN.SEVERITY_COLOR.high && ann.items[0].spans.length === all.length * 2, "annotation items");

  // evidence targets / labels
  const scope = { traceId: 1, passKey: 2, frameRange: { start: 0, end: 2 } };
  const t1 = IN.evidenceTarget({ kind: "metric", metric: "VidL2 Throughput", value: 60, unit: "%" }, scope);
  check(t1.passKey === 2 && JSON.stringify(t1.frames) === "[0,2]" && t1.metric === "VidL2 Throughput" && t1.timeRange === null, "evidence defaults to the scope");
  const t2 = IN.evidenceTarget({ kind: "gap", t0Ns: 100, t1Ns: 200, value: 0.1, unit: "us" }, { traceId: 1, timeRange: { t0Ns: 1, t1Ns: 2 } });
  check(JSON.stringify(t2.timeRange) === "[100,200]" && t2.metric === null, "gap evidence: its own range, no metric");
  const t3 = IN.evidenceTarget({ kind: "pass_time", actionId: 8, value: 1, unit: "us" }, scope);
  check(t3.actionId === 8 && t3.passKey === 2, "action evidence");
  check(IN.evidenceLabel({ kind: "pass_time", value: 423.74, unit: "us" }) === "GPU time 423.74 µs", IN.evidenceLabel({ kind: "pass_time", value: 423.74, unit: "us" }));
  check(IN.evidenceLabel({ kind: "stall", metric: "Long Scoreboard", shaderIndex: 0, value: 86.8, unit: "%" }) === "Long Scoreboard 86.8% · shader 0", "stall label");
  check(IN.evidenceLabel({ kind: "metric", metric: "L1TEX Hit-Rate", value: 18.47, unit: "ratio_percent" }) === "L1TEX Hit-Rate 18.47%", "ratio_percent → %");
  check(IN.evidenceLabel({ kind: "metric", metric: "Lat", value: 950.5, unit: "ratio" }) === "Lat 950.5", "ratio: no unit");
  check(IN.evidenceVerified({ kind: "metric", value: 10, unit: "%", actual: 10.1, tolerance: 0.2 }) === true, "verified");
  check(IN.evidenceVerified({ kind: "metric", value: 10, unit: "%", actual: 11, tolerance: 0.2 }) === false && IN.evidenceVerified({ kind: "metric", value: 1, unit: "%" }) === null, "not verified / unchecked");

  // source links
  check(IN.vscodeUrl("C:\\src\\engine", { file: "src/a b.cpp", line: 12, note: "", origin: "repo" }) === "vscode://file/C:/src/engine/src/a%20b.cpp:12", "vscode url");
  check(
    IN.vscodeUrl("C:/engine", { file: "oitSpinlock.frag.glsl", line: 87, note: "", origin: "trace", lineText: "if(old == 0u)" }) === null && IN.vscodeUrl("C:/engine", { file: "a.cpp", note: "" }) === null,
    "no VS Code link for trace / unchecked refs",
  );
  // shader line source files (debug-info captures: absolute HLSL paths with DXC's mixed separators)
  const dxc = "C:\\src\\engine\\shaders/rt//ray_tracing_helpers.hlsl";
  check(SL.isSourceFile(dxc) && !SL.isSourceFile("comp.10000.spv (0x1f2e)") && !SL.isSourceFile("hlsl.hlsl") && !SL.isSourceFile("main"), "source file detection");
  check(SL.normalizeSourcePath(dxc) === "C:/src/engine/shaders/rt/ray_tracing_helpers.hlsl", SL.normalizeSourcePath(dxc));
  check(SL.normalizeSourcePath("a/./b/../c.hlsl") === "a/c.hlsl", "dot segments");
  check(SL.absoluteSourcePath(dxc, null) === "C:/src/engine/shaders/rt/ray_tracing_helpers.hlsl", "absolute kept");
  check(SL.absoluteSourcePath("shaders\\rt\\x.compute", "C:\\engine\\") === "C:/engine/shaders/rt/x.compute" && SL.absoluteSourcePath("shaders/x.compute", null) === null, "relative joined to the repo");
  check(SL.absoluteSourcePath("comp.10000.spv (0x1)", "C:/engine") === null, "no path for SPIR-V modules");
  check(SL.shortSourcePath(dxc, "c:\\SRC\\Engine") === "shaders/rt/ray_tracing_helpers.hlsl", SL.shortSourcePath(dxc, "c:\\SRC\\Engine"));
  check(IN.sourceOrigin({ file: "a", note: "" }) === "unresolved" && IN.sourceOrigin({ file: "a", note: "", origin: "trace" }) === "trace", "source origin");
  check(
    IN.sourceLabel({ file: "comp.10000.spv (faa5e3917b3fc3e4)", line: 425, note: "", origin: "trace", shader: "gather_far" }) === "gather_far:425" &&
      IN.sourceLabel({ file: "src/a.cpp", line: 3, note: "", origin: "repo", shader: "x" }) === "src/a.cpp:3" &&
      IN.sourceLabel({ file: "comp.10000.spv (faa5)", note: "", origin: "trace" }) === "comp.10000.spv (faa5)",
    "source label: a trace shader file shows its entry point",
  );
  check(IN.vscodeUrl(null, { file: "x", note: "" }) === null && IN.sourcePath("C:/r/", { file: "\\x\\y.h", note: "" }) === "C:/r/x/y.h", "source path joins");

  // tool summaries
  const pl = (k: number) => (k === 2 ? "LockColor" : null);
  check(IN.toolSummary("pass_stats", { pass_key: 2, frame_start: 0, frame_end: 2, trace: 1 }, pl) === "LockColor (pass 2) · frames 0–2", IN.toolSummary("pass_stats", { pass_key: 2, frame_start: 0, frame_end: 2 }, pl));
  check(IN.toolSummary("Grep", { pattern: "oitSpinlock|Interlock", output_mode: "files_with_matches" }) === "/oitSpinlock|Interlock/", "grep summary");
  check(IN.toolSummary("Glob", { pattern: "**/oit*" }) === "**/oit*" && IN.toolSummary("report_insight", { title: "T" }) === "T", "glob / report_insight");
  check(IN.toolSummary("triage_guide", {}) === "" && IN.toolDisplayName("mcp__hodr-profiler__frame_summary") === "frame_summary", "empty input, prefix dropped");

  // markdown-lite
  const md = IN.parseMarkdown("Pass is **slow**: `x` and *y*.\n\n**Evidence**\n- one\n- two `c`\n  continued\n1. a\n2. b\n\n```\ncode **not bold**\n```\n# Head");
  check(md.map((b) => b.type).join() === "p,p,ul,ol,code,h", `md blocks ${md.map((b) => b.type)}`);
  const p0 = md[0] as { inl: { t: string; s: string }[] };
  check(JSON.stringify(p0.inl) === JSON.stringify([{ t: "text", s: "Pass is " }, { t: "b", s: "slow" }, { t: "text", s: ": " }, { t: "code", s: "x" }, { t: "text", s: " and " }, { t: "i", s: "y" }, { t: "text", s: "." }]), "inline spans");
  const ul = md[2] as { items: { t: string; s: string }[][] };
  check(ul.items.length === 2 && ul.items[1].map((x) => x.s).join("") === "two c continued", "list continuation");
  check((md[4] as { text: string }).text === "code **not bold**", "code block kept verbatim");
  check(IN.parseInline("see [docs](http://x.y/z) now").map((x) => x.s).join("") === "see docs now", "links → text");
  check(IN.parseInline("snake_case_name stays").length === 1, "underscores inside words are not italic");
}

// ---- Claude agent flow against the mock (status, run streaming, insights, cancel, follow-up, errors) ------
{
  setMockAgentSpeed(0.03);
  AG.initAgent();
  void A.openTrace(1);
  await until(() => app.get().traceStatus === "ready" && app.get().trace?.id === 1, "trace 1 open");
  await until(() => agent.get().insightsTraceId === 1, "insights of trace 1 loaded");
  const tr = app.get().trace!;
  const seeded = agent.get().insights;
  check(seeded.length === 3 && seeded.every((i) => i.scope.traceId === 1), `seeded insights (${seeded.length})`);
  const ann0 = agent.get().annotations!;
  check(!!ann0 && ann0.items.length === 3 && ann0.items.map((i) => i.id).join() === seeded.map((i) => i.id).join(), "annotation row built from the insights");
  const heavy = seeded[0].scope.passKey!;
  check(ann0.items[0].spans.length === 6, `pass insight over frames 0..2: 3 spans (${ann0.items[0].spans.length / 2})`);

  // status + settings
  await AG.refreshStatus();
  check(agent.get().status?.cliFound === true && agent.get().status?.loggedIn === true, "agent status");
  await AG.loadSettings();
  check(agent.get().settings?.agentMaxBudgetUsd === 1 && agent.get().settings?.autoTriage === false, "agent settings fields");
  check((await AG.saveSettings({ agentMaxBudgetUsd: 2.5, agentModel: "sonnet" })) && agent.get().settings?.agentMaxBudgetUsd === 2.5, "save settings");
  check(!(await AG.saveSettings({ agentMaxBudgetUsd: 0 })) && agent.get().settingsError !== null, "invalid budget rejected");
  await AG.saveSettings({ agentMaxBudgetUsd: 1, agentModel: null });

  // quick-action availability follows the selection
  A.clearSelection();
  A.setFrameRange(null);
  check(!AG.canRun("why_slow", AG.runContext()) && !AG.canRun("explain_selection", AG.runContext()) && AG.canRun("triage_frame", AG.runContext()), "nothing selected: only triage");
  check((await AG.startRun("why_slow")) === null, "why_slow refused without a pass");
  A.selectPass(heavy);
  check(AG.canRun("why_slow", AG.runContext()) && AG.canRun("explain_selection", AG.runContext()), "pass selected: investigate + explain");
  check(AG.describeRun("why_slow", AG.runContext()!).text === `Investigate ${AG.passLabelOf(tr, heavy)}`, "investigate label names the pass");
  check(AG.shortPassLabel("Sample::onRender/Main Render Pass/LockColor/InterlockColor · vkCmdDrawIndexed #0") === "LockColor/InterlockColor · vkCmdDrawIndexed #0" && AG.shortPassLabel("#3 Copy") === "#3 Copy", "short pass label");

  // a streamed run: batched flushes, transcript, insights, app store untouched
  await until(() => app.get().breakdownStatus === "ready" && app.get().passFramesStatus === "ready" && app.get().passStatsStatus === "ready", "selection loads settled");
  // finished jobs of earlier steps are dismissed by a timer (6 s, 3 s when cancelled): let those land first
  await until(() => app.get().jobs.every((j) => j.status !== "done" && j.status !== "cancelled"), "finished jobs dismissed", 15000);
  await sleep(250);
  let appChanges = 0;
  const changedKeys = new Set<string>();
  let prevApp = app.get();
  const offApp = app.subscribe(() => {
    appChanges++;
    const cur = app.get();
    for (const k of Object.keys(cur) as (keyof typeof cur)[]) if (cur[k] !== prevApp[k]) changedKeys.add(k);
    prevApp = cur;
  });
  let convChanges = 0;
  const offAg = agent.subscribe(() => convChanges++);
  agentPerf.reset();
  const runId = (await AG.startRun("why_slow"))!;
  check(typeof runId === "string" && agent.get().convs[1].activeRunId === runId, "run started, active");
  check(appChanges === 0, `no app-store change from starting a run (${appChanges})`);
  check(agent.get().panelOpen && agent.get().tab === "run", "panel opened on the conversation");
  check((await AG.startRun("triage_frame")) === null, "one run at a time per trace");
  await until(() => agent.get().convs[1].activeRunId === null, "run done", 15000);
  const items = agent.get().convs[1].items;
  const kinds = items.map((i) => i.kind);
  check(kinds[0] === "user" && (items[0] as { model: string | null }).model === "claude-opus-5-5", "user item carries the model from init");
  check(kinds.filter((k) => k === "tool").length === 9, `9 tool calls (${kinds.filter((k) => k === "tool").length})`);
  check(items.every((i) => i.kind !== "tool" || i.result !== null), "every tool call got its result");
  const rejected = items.filter((i) => i.kind === "tool" && i.isError && i.name === "report_insight");
  check(rejected.length === 1, "the rejected report_insight is marked");
  check(kinds.filter((k) => k === "insight").length === 2 && kinds.includes("thinking"), "2 insight items + thinking");
  check(kinds[kinds.length - 1] === "done" && kinds.filter((k) => k === "text").length === 1, `final text shown once, then done (${kinds.join(",")})`);
  check(agent.get().convs[1].sessionId === "mock-session-" + runId, "session kept for follow-ups");
  check(agentPerf.events === 24 && agentPerf.flushes <= agentPerf.events && agentPerf.flushMsMax < 20, `events ${agentPerf.events}, flushes ${agentPerf.flushes}, max flush ${agentPerf.flushMsMax.toFixed(2)} ms`);
  await until(() => agent.get().insights.length === 5, "2 new insights merged + reloaded");
  check(appChanges === 0, `agent events never touch the app store (${appChanges} changes: ${[...changedKeys].join(", ")})`);
  check(agent.get().annotations!.items.length === 5 && agent.get().annotations !== ann0, "annotations rebuilt with the new insights");
  offApp();
  offAg();
  check(convChanges > 0, "agent store notified");

  // follow-up chat resumes the session
  const sid = agent.get().convs[1].sessionId;
  const chatRun = (await AG.startRun("chat", { prompt: "and the occupancy?" }))!;
  await until(() => agent.get().convs[1].activeRunId === null, "chat done", 10000);
  const chatItems = agent.get().convs[1].items.filter((i) => i.runId === chatRun);
  check(chatItems.some((i) => i.kind === "text" && i.text.includes("and the occupancy?")), "chat answered");
  check(agent.get().convs[1].sessionId === sid, "follow-up resumed the same session");

  // cancel
  const r2 = (await AG.startRun("triage_frame"))!;
  await until(() => agent.get().convs[1].items.some((i) => i.runId === r2 && i.kind === "tool"), "triage running");
  await AG.cancelRun(1);
  await until(() => agent.get().convs[1].activeRunId === null, "cancelled run ended");
  const last = agent.get().convs[1].items[agent.get().convs[1].items.length - 1];
  check(last.kind === "error" && last.errorKind === "cancelled", "cancel → cancelled error item");
  await sleep(200);
  check(agent.get().convs[1].items[agent.get().convs[1].items.length - 1] === last, "no events after cancel");

  // logged out: the run is refused up front with a Log in action; login polls status until logged in
  setMockAgentStatus({ loggedIn: false });
  await AG.refreshStatus();
  check((await AG.startRun("triage_frame")) === null, "logged out: no run");
  const e1 = agent.get().convs[1].items[agent.get().convs[1].items.length - 1];
  check(e1.kind === "error" && e1.errorKind === "auth", "auth error item");
  await AG.login(20);
  await until(() => agent.get().status?.loggedIn === true && !agent.get().loginPolling, "login polled to logged in", 5000);
  // logged out mid-flight (status still says logged in): the backend's auth error event
  setMockAgentStatus({ loggedIn: false });
  const r3 = (await AG.startRun("triage_frame"))!;
  await until(() => agent.get().convs[1].activeRunId === null, "auth-failed run ended");
  const e2 = agent.get().convs[1].items[agent.get().convs[1].items.length - 1];
  check(e2.kind === "error" && e2.errorKind === "auth" && e2.runId === r3, "auth error event from the run");
  setMockAgentStatus({ loggedIn: true });
  await AG.refreshStatus();

  // events of an unknown run (auto-triage started by the backend) go to their traceId at once (no hold)
  const before = agent.get().convs[1].items.length;
  AG.onAgentEvent({ runId: "bg-1", seq: 0, traceId: 1, mode: "triage_frame", kind: "init", text: "claude-x", sessionId: "s-bg" });
  AG.onAgentEvent({ runId: "bg-1", seq: 1, traceId: 1, mode: "triage_frame", kind: "text", text: "background" });
  AG.onAgentEvent({ runId: "bg-1", seq: 2, traceId: 1, mode: "triage_frame", kind: "done", text: "background", costUsd: 0.1 });
  AG.flushAgentEvents();
  const bg = agent.get().convs[1].items.slice(before);
  check(bg.length >= 3 && bg[0].kind === "user" && bg[0].text.includes("auto-triage") && bg.some((i) => i.kind === "text") && bg[bg.length - 1].kind === "done", `background run shown in the same flush (${bg.map((i) => i.kind)})`);
  // a run on another trace (not open) lands in that trace's conversation, not the open one
  const n1 = agent.get().convs[1].items.length;
  AG.onAgentEvent({ runId: "bg-2", seq: 0, traceId: 77, mode: "why_slow", kind: "init", text: "m" });
  AG.flushAgentEvents();
  check(agent.get().convs[1].items.length === n1 && agent.get().convs[77]?.items[0]?.kind === "user" && agent.get().convs[77].activeRunId === "bg-2", "events routed by their traceId");
  // duplicates and out-of-order seq
  AG.onAgentEvent({ runId: "bg-1", seq: 1, kind: "text", text: "dup" });
  AG.flushAgentEvents();
  check(!agent.get().convs[1].items.some((i) => i.kind === "text" && i.text === "dup"), "duplicate seq dropped");
  AG.onAgentEvent({ runId: "bg-1", seq: 4, kind: "text", text: "second" });
  AG.onAgentEvent({ runId: "bg-1", seq: 3, kind: "text", text: "first" });
  AG.flushAgentEvents();
  const tail2 = agent.get().convs[1].items.slice(-2).map((i) => (i.kind === "text" ? i.text : i.kind));
  check(tail2.join() === "first,second", `out-of-order events applied in seq order (${tail2})`);

  // selecting an insight / evidence drives the app selection and the metric flash
  const target = agent.get().insights.find((i) => i.scope.passKey === heavy && i.evidence.some((e) => e.kind === "metric"))!;
  A.clearSelection();
  AG.selectInsight(target.id, { zoom: true });
  check(agent.get().selectedInsightId === target.id && app.get().selection.passKey === heavy && JSON.stringify(app.get().frameRange) === "[0,2]", "insight click selects its pass and frames");
  const ev = target.evidence.find((e) => e.kind === "metric")!;
  AG.focusEvidence(ev, target);
  check(agent.get().highlightMetric === ev.metric, "evidence click flashes its metric");
  AG.onTimelineInsight(null);
  check(agent.get().selectedInsightId === null, "timeline empty click clears the insight");
  AG.onTimelineInsight(target.id);
  check(agent.get().tab === "insights" && agent.get().selectedInsightId === target.id, "timeline insight click reveals the card");

  // delete
  await AG.deleteInsight(target.id);
  await until(() => !agent.get().insights.some((i) => i.id === target.id), "insight deleted");
  check(agent.get().selectedInsightId === null && agent.get().annotations!.items.length === agent.get().insights.length, "selection + annotations follow the delete");

  // past runs: stored per trace (newest first), a run's conversation (its session chain) restored, follow-up resumes it
  await AG.loadRuns();
  const runs = agent.get().runs;
  check(agent.get().runsTraceId === 1 && runs.length >= 4 && runs[0].startedAtMs >= runs[runs.length - 1].startedAtMs, `runs listed newest first (${runs.length})`);
  const rec = runs.find((r) => r.runId === runId)!;
  check(!!rec && rec.mode === "why_slow" && rec.status === "done" && rec.insights === 2 && rec.sessionId === sid && rec.passKey === heavy, "why_slow run recorded (status, insights, session, pass)");
  check(runs.find((r) => r.runId === chatRun)?.resumedSession === sid && runs.find((r) => r.runId === r2)?.status === "cancelled", "follow-up and cancelled runs recorded");
  check(AG.sessionChain(runs, runId).map((r) => r.runId).join() === [runId, chatRun].join(), "session chain: the run and its follow-up");
  AG.clearConversation(1);
  check(agent.get().convs[1].items.length === 0, "conversation cleared");
  check(await AG.openPastRun(runId), "past run reopened");
  const restored = agent.get().convs[1];
  const rk = restored.items.map((i) => i.kind);
  check(restored.items[0].kind === "user" && restored.items[0].text.startsWith("Investigate") && restored.items.filter((i) => i.kind === "user").length === 2, `restored: the run + its follow-up (${rk.filter((k) => k === "user").length} user items)`);
  check(rk.filter((k) => k === "insight").length === 2 && rk.filter((k) => k === "done").length === 2 && restored.items.filter((i) => i.kind === "tool").every((i) => i.kind === "tool" && i.result !== null), "restored transcript: insights, results, done");
  check(restored.sessionId === sid && restored.activeRunId === null && agent.get().restoredRunId === runId, "restored session ready for a follow-up");
  const fu = (await AG.startRun("chat", { prompt: "follow-up after reopening" }))!;
  await until(() => agent.get().convs[1].activeRunId === null, "follow-up after reopen done", 10000);
  const fuRec = (await api.listAgentRuns(1)).find((r) => r.runId === fu);
  check(fuRec?.resumedSession === sid, "follow-up of a reopened run resumes its session");

  // switching traces swaps the insight list and keeps conversations per trace
  const other = app.get().traces.find((t) => t.id !== 1)!;
  void A.openTrace(other.id);
  await until(() => agent.get().insightsTraceId === other.id, "insights of the other trace");
  check(agent.get().insights.length === 0 && agent.get().annotations!.items.length === 0, "other trace: no insights, empty row object");
  check(agent.get().convs[1].items.length > 0 && !agent.get().convs[other.id], "conversations are per trace");
  AG.setPanelOpen(false);
}

console.log(`${passes} passed, ${failures} failed`);
if (failures > 0) throw new Error(`${failures} self-test check(s) failed`);
