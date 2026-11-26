// Synthetic all-metrics backend (roadmap item 4) for the browser dev server and the self-tests: a small catalog
// across the eight views, deterministic waveforms, a per-metric stored coverage that a mock "metrics" job grows,
// on-demand windows, bucket aggregates (whole-trace means of 1,024 buckets, drawn where the samples are not stored),
// get_metric_lanes' packed layout (envelope + stored spans + source trailer) and per-pass stats.

import type { CatalogMetric, JobDone, JobProgress, LaneSpec, MetricLoadStatus, MetricPassStats, MetricSub, MetricView, SubKind, ViewGroup, ViewLane } from "./types.ts";
import { LANE_FROM_BUCKETS, LANE_FROM_SAMPLES } from "./types.ts";
import { computeStats } from "../state/math.ts";
import { packMetricLanes } from "../state/metricViews.ts";

interface MockMetricDef {
  name: string;
  view: string;
  group: string;
  groupLabel: string;
  unit: string;
  kind: SubKind;
  max: number;
  /** Extra derivable sub-metric (e.g. GB/s). */
  alt?: { name: string; unit: string; factor: number; max: number };
  stacked?: boolean;
  scale?: LaneSpec["scale"];
  zero?: boolean;
}

const D = (name: string, view: string, group: string, groupLabel: string, unit: string, max = 100, extra: Partial<MockMetricDef> = {}): MockMetricDef => ({
  name,
  view,
  group,
  groupLabel,
  unit,
  kind: unit.startsWith("% hits") ? "ratio" : "perCycle",
  max,
  ...extra,
});

export const MOCK_METRIC_DEFS: MockMetricDef[] = [
  D("SM Throughput", "compute", "cp_sm", "SM units", "% of peak"),
  D("SM Issue Active", "compute", "cp_pipes", "Issue + math pipes", "% of peak", 100, { scale: "pipe" }),
  D("SM FMA Pipe Throughput", "compute", "cp_pipes", "Issue + math pipes", "% of peak", 100, { scale: "pipe" }),
  D("SM ALU Pipe Throughput", "compute", "cp_pipes", "Issue + math pipes", "% of peak", 100, { scale: "pipe" }),
  D("SM Tensor Pipe Throughput", "compute", "cp_tensor", "Tensor", "% of peak", 100, { scale: "pipe" }),
  D("Active Threads Per Warp", "compute", "cp_lanes", "Lanes per instruction", "threads/warp", 32, { kind: "ratio" }),
  D("Warp Stall Long Scoreboard", "stalls", "st_cycles", "Stall cycles", "warps/SM", 48, { stacked: true, scale: "stall" }),
  D("Warp Stall Barrier", "stalls", "st_cycles", "Stall cycles", "warps/SM", 48, { stacked: true, scale: "stall" }),
  D("Warp Stall Math Pipe Throttle", "stalls", "st_cycles", "Stall cycles", "warps/SM", 48, { stacked: true, scale: "stall" }),
  D("Warp Stall Selected", "stalls", "st_cycles", "Stall cycles", "warps/SM", 48, { stacked: true, scale: "stall" }),
  D("Compute Warps In Flight", "occupancy", "oc_stage", "Warps by stage", "% of warp slots"),
  D("Pixel Warps In Flight", "occupancy", "oc_stage", "Warps by stage", "% of warp slots"),
  D("CS Register Allocation (Sync)", "occupancy", "oc_regs", "Registers", "% of register file"),
  D("VRAM Total Bandwidth", "memory", "mem_vram", "VRAM", "% of peak", 100, { alt: { name: "GB/s", unit: "GB/s", factor: 17.9, max: 1790 } }),
  D("VRAM Read Bandwidth", "memory", "mem_vram", "VRAM", "% of peak", 100, { alt: { name: "GB/s", unit: "GB/s", factor: 17.9, max: 1790 } }),
  D("VidL2 Throughput", "memory", "mem_l2", "L2", "% of peak"),
  D("L1TEX Throughput", "memory", "mem_l1", "L1TEX", "% of peak"),
  D("PCIe Read Bandwidth", "system", "sy_pcie", "PCIe", "% of peak", 100, { alt: { name: "GB/s", unit: "GB/s", factor: 0.64, max: 64 } }),
  D("L1TEX Hit-Rate", "caches", "ca_l1_hit", "L1 hit rates", "% hits", 100, { kind: "ratio" }),
  D("VidL2 Sector Hit-Rate", "caches", "ca_l2_hit", "L2 hit rates", "% hits", 100, { kind: "ratio" }),
  D("Shared Memory Bank Conflicts", "caches", "ca_banks", "Bank conflicts", "conflicts/request", 8, { kind: "ratio" }),
  D("Pixel Shader Throughput", "graphics", "gx_pipes", "Graphics pipes", "% of peak"),
  D("ROP Throughput", "graphics", "gx_rop", "ROP", "% of peak"),
  D("Raster Throughput", "graphics", "gx_raster", "Raster", "% of peak", 100, { zero: true }),
  D("GPC Frequency", "system", "sy_clocks", "Clocks", "MHz", 3000, { kind: "perTime" }),
  D("VRAM Frequency", "system", "sy_clocks", "Clocks", "MHz", 15000, { kind: "perTime" }),
  D("3D Engine Activity", "system", "sy_engines", "Engines", "% of peak"),
];

const VIEW_LABELS: [string, string][] = [
  ["overview", "Overview"],
  ["compute", "Compute"],
  ["stalls", "Stalls"],
  ["occupancy", "Occupancy"],
  ["memory", "Memory"],
  ["caches", "Caches"],
  ["graphics", "Graphics"],
  ["system", "System"],
];
const OVERVIEW = ["SM Throughput", "SM Issue Active", "Warp Stall Long Scoreboard", "Compute Warps In Flight", "VRAM Total Bandwidth", "VidL2 Throughput", "Pixel Shader Throughput", "GPC Frequency"];

/** Stall / pipe lanes in cycles per µs: warps × this (mock SM count × clock). */
const MOCK_RATE = 170 * 2.4;

function wave(m: number, t: number, dur: number): number {
  const x = t / Math.max(1, dur);
  const v = 0.5 + 0.35 * Math.sin(2 * Math.PI * (x * (6 + (m % 5)) + m * 0.37)) + 0.15 * Math.sin(2 * Math.PI * x * (41 + m));
  return Math.max(0, Math.min(1, v));
}

export interface MockMetricHost {
  emit(ev: "job-progress", p: JobProgress): void;
  emit(ev: "job-done", p: JobDone): void;
  nextJobId(): number;
  speed(): number;
}

interface TraceShape {
  name: string;
  durationNs: number;
  frames: { startNs: number; endNs: number }[];
  /** Pass instances: (pass key, frame, start, end). */
  instances: { pass: number; frame: number; start: number; end: number }[];
}

/** Per trace: stored coverage per metric (flat spans), the running load. */
export class MockMetrics {
  private loaded: [number, number][][];
  /** Metrics with bucket aggregates (1,024 buckets over the whole trace). */
  private bucketed = new Set<number>();
  private job: { id: number; full: boolean; cancelled: boolean } | null = null;
  private idleTimer: ReturnType<typeof setTimeout> | undefined;
  private tr: TraceShape;
  private host: MockMetricHost;
  constructor(tr: TraceShape, host: MockMetricHost) {
    this.tr = tr;
    this.host = host;
    // the analysis window's metrics are already stored (first 10 % of the trace)
    this.loaded = MOCK_METRIC_DEFS.map((d) => (d.zero ? [[0, tr.durationNs]] : [[0, tr.durationNs * 0.1]]));
  }

  private lane(d: MockMetricDef, i: number, sub: number, scale: LaneSpec["scale"]): ViewLane {
    const pct = d.unit.startsWith("%");
    const unit = scale === "stall" || scale === "pipe" ? "cycles/µs" : sub ? (d.alt?.unit ?? d.unit) : d.unit;
    const max = scale === "stall" ? 48 * MOCK_RATE : scale === "pipe" ? MOCK_RATE : sub ? (d.alt?.max ?? d.max) : pct ? 100 : d.max;
    return {
      lane: { metricIndex: i, subIndex: sub, scale },
      metricName: d.name,
      label: d.name.replace(/^Warp Stall /, "").replace(/ Throughput$/, ""),
      unit,
      maxValue: max,
      color: null,
      sums: scale !== "none",
      passUnit: scale !== "none" ? "cycles" : unit,
    };
  }

  catalog(): CatalogMetric[] {
    const dur = this.tr.durationNs;
    return MOCK_METRIC_DEFS.map((d, i) => {
      const stored = this.loaded[i].reduce((a, [s, e]) => a + (e - s), 0) / dur;
      const subs: MetricSub[] = [{ subIndex: 0, name: d.unit.startsWith("%") ? "Throughput %" : d.unit, fullId: `mock__m${i}.avg.pct_of_peak_sustained_elapsed`, kind: d.kind, unit: d.unit, derivation: { factor: 1, cyclesExp: 0, durExp: 0, domain: null }, checkError: null }];
      if (d.alt) subs.push({ subIndex: 1, name: d.alt.name, fullId: `mock__m${i}.sum.per_second`, kind: "perTime", unit: d.alt.unit, derivation: { factor: d.alt.factor, cyclesExp: 0, durExp: 0, domain: null }, checkError: 1e-6 });
      return {
        metricIndex: i,
        name: d.name,
        description: `Mock ${d.name}`,
        fullId: subs[0].fullId,
        view: d.view,
        group: d.group,
        subs,
        state: d.zero ? "zero" : stored >= 0.999 ? "done" : stored > 0 ? "partial" : "pending",
        loaded: d.zero ? 1 : Math.min(1, stored),
        zeroIsNoData: d.kind === "ratio" && !d.name.includes("Bank"),
        maxValue: d.zero ? 0 : d.max,
        hasBuckets: this.bucketed.has(i),
        dataState: d.zero || stored >= 0.999 ? "full" : stored > 0 ? "partial" : this.bucketed.has(i) ? "buckets" : "none",
      };
    });
  }

  views(): MetricView[] {
    const lanes = MOCK_METRIC_DEFS.map((d, i) => this.lane(d, i, d.alt ? 1 : 0, d.scale ?? "none"));
    return VIEW_LABELS.map(([id, label]) => {
      const groups: ViewGroup[] = [];
      if (id === "overview") {
        const ls = OVERVIEW.map((n) => lanes[MOCK_METRIC_DEFS.findIndex((d) => d.name === n)]).filter(Boolean);
        groups.push({ id: "ov_all", label: "Overview", stacked: false, lanes: ls, stats: [0, 1] });
      } else {
        MOCK_METRIC_DEFS.forEach((d, i) => {
          if (d.view !== id) return;
          let g = groups.find((x) => x.id === d.group);
          if (!g) groups.push((g = { id: d.group, label: d.groupLabel, stacked: !!d.stacked, lanes: [], stats: [0] }));
          g.lanes.push(lanes[i]);
        });
      }
      return { id, label, description: `${label} (mock)`, groups };
    });
  }

  status(): MetricLoadStatus {
    const cat = this.catalog();
    return {
      state: this.job ? (this.job.full ? "running" : "window") : cat.every((m) => m.state === "done" || m.state === "zero") ? "done" : "partial",
      seriesTotal: cat.length,
      seriesDone: cat.filter((m) => m.state === "done" || m.state === "zero").length,
      samplesStored: 0,
      gridSamples: 0,
      jobId: this.job?.id ?? null,
      workers: this.job ? 4 : 0,
      message: "",
    };
  }

  private add(i: number, a: number, b: number): void {
    const spans = [...this.loaded[i], [a, b] as [number, number]].sort((x, y) => x[0] - y[0]);
    const out: [number, number][] = [];
    for (const [s, e] of spans) {
      const last = out[out.length - 1];
      if (last && s <= last[1]) last[1] = Math.max(last[1], e);
      else out.push([s, e]);
    }
    this.loaded[i] = out;
  }

  private covered(i: number, t: number): boolean {
    return this.loaded[i].some(([s, e]) => t >= s && t < e);
  }

  /** get_metric_lanes: values (NaN where neither stored nor bucketed), the spans where every lane has a source and
   *  the source trailer (bucket means where the samples are not stored). */
  lanes(specs: LaneSpec[], t0: number, t1: number, buckets: number): ArrayBuffer {
    const dur = this.tr.durationNs;
    const w = (t1 - t0) / Math.max(1, buckets);
    const L = specs.length;
    const vals = new Float32Array(buckets * L * 3);
    const bw = dur / 1024;
    const flags = specs.map(() => 0);
    const ok = new Uint8Array(buckets).fill(1);
    const approx: [number, number, number][] = [];
    for (let b = 0; b < buckets; b++) {
      // the trace's last (partial) output bucket: its source is the source just before the end
      const t = Math.min(t0 + (b + 0.5) * w, Math.max(t0 + b * w, dur - 1));
      specs.forEach((l, k) => {
        const d = MOCK_METRIC_DEFS[l.metricIndex];
        const o = (b * L + k) * 3;
        const fromSamples = !!d && t < dur && this.covered(l.metricIndex, t);
        const fromBuckets = !fromSamples && !!d && t < dur && this.bucketed.has(l.metricIndex);
        if (!fromSamples && !fromBuckets) {
          vals.fill(NaN, o, o + 3);
          ok[b] = 0;
          return;
        }
        flags[k] |= fromSamples ? LANE_FROM_SAMPLES : LANE_FROM_BUCKETS;
        // a bucket mean: the wave at the bucket's centre, no envelope
        const tb = fromBuckets ? (Math.floor(t / bw) + 0.5) * bw : t;
        if (fromBuckets) approx.push([t0 + b * w, t0 + (b + 1) * w, bw]);
        const x = d.zero ? 0 : wave(l.metricIndex, tb, dur);
        let v = d.unit.startsWith("%") ? x * 100 * (d.stacked ? 0.2 : 1) : x * d.max * (d.stacked ? 0.2 : 1);
        if (l.subIndex === 1 && d.alt) v *= d.alt.factor;
        if (l.scale === "stall") v = x * 10 * MOCK_RATE;
        else if (l.scale === "pipe") v = (v / 100) * MOCK_RATE;
        vals[o] = fromBuckets ? v : v * 0.8;
        vals[o + 1] = v;
        vals[o + 2] = fromBuckets ? v : v * 1.15;
      });
    }
    // spans of [t0, t1) where every requested lane has a source: exactly where all are stored, plus the output
    // buckets where some lane is drawn from bucket means
    let stored: [number, number][] = [[Math.max(0, t0), Math.min(dur, t1)]];
    for (const l of specs) {
      const own = this.loaded[l.metricIndex] ?? [];
      const next: [number, number][] = [];
      for (const [a, b] of stored) for (const [s, e] of own) if (Math.min(b, e) > Math.max(a, s)) next.push([Math.max(a, s), Math.min(b, e)]);
      stored = next;
    }
    const all: [number, number][] = [...stored];
    for (let b = 0; b < buckets; b++) if (ok[b] && t0 + b * w < dur) all.push([t0 + b * w, Math.min(dur, t0 + (b + 1) * w)]);
    all.sort((x, y) => x[0] - y[0]);
    const spans: [number, number][] = [];
    for (const [a, e] of all) {
      if (e <= a) continue;
      const last = spans[spans.length - 1];
      if (last && a <= last[1] + 1e-6) last[1] = Math.max(last[1], e);
      else spans.push([a, e]);
    }
    const merged: [number, number, number][] = [];
    for (const s of approx) {
      const last = merged[merged.length - 1];
      if (last && s[0] <= last[1] + 1e-6) last[1] = Math.max(last[1], s[1]);
      else merged.push([...s]);
    }
    const inView = Math.max(0, Math.min(dur, t1) - Math.max(0, t0)) / 6086;
    return packMetricLanes(L, buckets, t0, w, vals, spans, { samplesInRange: inView, approx: merged, flags });
  }

  /** request_metric_buckets: the lanes' metrics get bucket aggregates after a short delay (an on-demand job). */
  requestBuckets(lanes: LaneSpec[]): number {
    // nothing to fetch (every lane bucketed or fully stored) and no job: none started (the backend's
    // view_buckets_pending)
    const pending = lanes.some((l) => MOCK_METRIC_DEFS[l.metricIndex] && !this.bucketed.has(l.metricIndex) && !this.loaded[l.metricIndex]?.some(([s, e]) => s <= 0 && e >= this.tr.durationNs));
    if (!pending && !this.job) return 0;
    if (!this.job) this.job = { id: this.host.nextJobId(), full: false, cancelled: false };
    const job = this.job;
    setTimeout(
      () => {
        if (job.cancelled) return;
        for (const l of lanes) if (MOCK_METRIC_DEFS[l.metricIndex]) this.bucketed.add(l.metricIndex);
        this.host.emit("job-progress", { jobId: job.id, kind: "metrics", label: this.tr.name, phase: "window", done: 1, total: 1, message: `${lanes.length * 1024} buckets` });
        if (job.full) return;
        clearTimeout(this.idleTimer);
        this.idleTimer = setTimeout(() => {
          if (this.job !== job || job.full || job.cancelled) return;
          this.job = null;
          this.host.emit("job-done", { jobId: job.id, traceId: null, error: null, cancelled: false });
        }, Math.max(1, 400 * this.host.speed()));
      },
      Math.max(1, 40 * this.host.speed()),
    );
    return job.id;
  }

  passStats(frames: [number, number] | null, specs: LaneSpec[], win: [number, number] | null = null): MetricPassStats[] {
    const dur = this.tr.durationNs;
    const keys = [...new Set(this.tr.instances.map((x) => x.pass))];
    return keys.map((pass) => {
      const inst = this.tr.instances.filter(
        (x) => x.pass === pass && (!frames || (x.frame >= frames[0] && x.frame <= frames[1])) && (!win || (x.end > win[0] && x.start < win[1])),
      );
      const values = specs.map((l) => {
        if (!MOCK_METRIC_DEFS[l.metricIndex]) return null;
        return computeStats(inst.map((x) => this.instanceValue(l, x.start, x.end, dur)).filter((v): v is number => v !== null));
      });
      return { passKey: pass, values };
    });
  }

  /** One pass instance's lane value (null: unknown metric or not stored over the whole instance). */
  instanceValue(l: LaneSpec, start: number, end: number, dur = this.tr.durationNs): number | null {
    const d = MOCK_METRIC_DEFS[l.metricIndex];
    if (!d || !this.covered(l.metricIndex, start) || !this.covered(l.metricIndex, Math.max(start, end - 1))) return null;
    const m = wave(l.metricIndex, (start + end) / 2, dur) * (d.unit.startsWith("%") ? 100 : d.max);
    return l.scale === "none" ? m : (m / 100) * MOCK_RATE * ((end - start) / 1000);
  }

  /** request_metric_window: stored after a short delay, by the running load or by a window-only job that ends
   *  after a short idle time (like the backend's 90 s) or on cancel. */
  requestWindow(metrics: number[], t0: number, t1: number): number {
    if (!this.job) this.job = { id: this.host.nextJobId(), full: false, cancelled: false };
    const job = this.job;
    setTimeout(
      () => {
        if (job.cancelled) return;
        for (const m of metrics) if (this.loaded[m]) this.add(m, Math.max(0, t0), Math.min(this.tr.durationNs, t1));
        this.host.emit("job-progress", { jobId: job.id, kind: "metrics", label: this.tr.name, phase: "window", done: 1, total: 1, message: "window stored" });
        if (job.full) return;
        clearTimeout(this.idleTimer);
        this.idleTimer = setTimeout(() => {
          if (this.job !== job || job.full || job.cancelled) return;
          this.job = null;
          this.host.emit("job-done", { jobId: job.id, traceId: null, error: null, cancelled: false });
        }, Math.max(1, 400 * this.host.speed()));
      },
      Math.max(1, 60 * this.host.speed()),
    );
    return job.id;
  }

  /** load_all_metrics: a "metrics" job that stores everything in ten steps. */
  loadAll(traceId: number): number {
    if (this.job?.full) return this.job.id;
    // a running window-only job becomes the full load
    const job = this.job ?? { id: this.host.nextJobId(), full: true, cancelled: false };
    job.full = true;
    clearTimeout(this.idleTimer);
    this.job = job;
    const dur = this.tr.durationNs;
    const steps = 10;
    let k = 0;
    const tick = () => {
      if (job.cancelled) {
        this.job = null;
        this.host.emit("job-done", { jobId: job.id, traceId, error: null, cancelled: true });
        return;
      }
      k++;
      MOCK_METRIC_DEFS.forEach((_, i) => this.add(i, 0, (dur * k) / steps));
      this.host.emit("job-progress", { jobId: job.id, kind: "metrics", label: this.tr.name, phase: k < 2 ? "window" : "series", done: k, total: steps, message: `${k * 10}% of the samples` });
      if (k < steps) setTimeout(tick, Math.max(1, 150 * this.host.speed()));
      else {
        this.job = null;
        this.host.emit("job-done", { jobId: job.id, traceId, error: null, cancelled: false });
      }
    };
    setTimeout(tick, Math.max(1, 150 * this.host.speed()));
    return job.id;
  }

  cancel(jobId: number): boolean {
    const job = this.job;
    if (job?.id !== jobId) return false;
    job.cancelled = true;
    if (!job.full) {
      // a window-only job stops at once (a full one at its next step)
      clearTimeout(this.idleTimer);
      this.job = null;
      this.host.emit("job-done", { jobId: job.id, traceId: null, error: null, cancelled: true });
    }
    return true;
  }
}
