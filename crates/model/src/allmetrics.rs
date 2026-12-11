//! All GPU metrics of a capture (roadmap item 4). On Blackwell every GPU Trace records the whole
//! "Top-Level Triage" set (363 metrics, 718 sub-metrics); the app stores **one sub-metric per counter** (the
//! base, sub-metric 0) over the whole trace and derives the other sub-metrics from it.
//! See docs/ALL_METRICS.md for the mapping, the measurements behind it and the load job.
//!
//! - [`SubKind`] / [`derivation_shape`]: how a sub-metric relates to the base. Every derivation is
//!   `value = base × factor × cycles^q × dur_ns^p`, where `cycles` are the elapsed cycles of the counter's clock
//!   domain in that sample (the clock metrics "GPC / SYS / VidL2 / VRAM Frequency", sub-metric 1) and `dur_ns` the
//!   sample duration. `factor` is fitted per trace from Nsight's range aggregates (`get_metric_data query=value`).
//! - [`Coverage`]: which samples of a series are stored (sample-index intervals), merged as windows arrive.
//! - [`choose_workers`]: parallel ngfx-mcp workers from free RAM.
//! - [`home_group`] / [`build_views`]: the layout views (Overview, Compute, Stalls, …) and the group of every metric.

use serde::{Deserialize, Serialize};

use crate::{MetricKey, StallScale};

// ------------------------------------------------------------------------------------------------
// Sub-metric kinds and derivation
// ------------------------------------------------------------------------------------------------

/// What a sub-metric measures per PM sample, from its counter id suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SubKind {
    /// Per elapsed cycle: `.pct_of_peak_sustained_elapsed`, `.per_cycle_elapsed`.
    PerCycle,
    /// Per unit of time: `.per_second`.
    PerTime,
    /// Dimensionless ratio of two counters: `.ratio`, `.pct` (hit rates, threads per warp).
    Ratio,
    /// A count per sample: `.sum`, `.avg`, `.max`, `.min`.
    Count,
    /// A constant (`.peak_sustained`).
    Constant,
}

/// Kind of a sub-metric from its counter id (`dram__sectors.sum.per_second` → `PerTime`).
pub fn sub_kind(full_id: &str) -> SubKind {
    let f = full_id.trim();
    if f.ends_with(".peak_sustained") {
        SubKind::Constant
    } else if f.ends_with(".pct_of_peak_sustained_elapsed") || f.ends_with(".per_cycle_elapsed") {
        SubKind::PerCycle
    } else if f.ends_with(".per_second") {
        SubKind::PerTime
    } else if f.ends_with(".ratio") || f.ends_with(".pct") {
        SubKind::Ratio
    } else {
        SubKind::Count
    }
}

/// Clock domain of a counter: whose elapsed cycles turn its per-cycle forms into counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClockDomain {
    Gpc,
    Sys,
    Lts,
    Dram,
}

impl ClockDomain {
    pub const ALL: [ClockDomain; 4] = [ClockDomain::Gpc, ClockDomain::Sys, ClockDomain::Lts, ClockDomain::Dram];

    /// Catalog name of the clock metric of this domain (sub-metric 0 = MHz, sub-metric 1 = elapsed cycles).
    pub fn metric_name(self) -> &'static str {
        match self {
            ClockDomain::Gpc => "GPC Frequency",
            ClockDomain::Sys => "SYS Frequency",
            ClockDomain::Lts => "VidL2 Frequency",
            ClockDomain::Dram => "VRAM Frequency",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ClockDomain::Gpc => "gpc",
            ClockDomain::Sys => "sys",
            ClockDomain::Lts => "lts",
            ClockDomain::Dram => "dram",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.as_str() == s)
    }
}

/// Counter id without the `GPUTrace.` / `Top_Level_Triage.` / `PCSampler.` prefixes and the rollup suffix
/// (`GPUTrace.PCSampler.tpc__warps_issue_stalled_wait.avg.per_cycle_elapsed` → `tpc__warps_issue_stalled_wait`).
pub fn counter_base(full_id: &str) -> &str {
    let mut f = full_id.trim();
    for p in ["GPUTrace.", "Top_Level_Triage.", "PCSampler."] {
        while let Some(r) = f.strip_prefix(p) {
            f = r;
        }
    }
    match f.find('.') {
        Some(i) => &f[..i],
        None => f,
    }
}

/// Clock domain of a counter, by its unit prefix. Measured on rt_scene trace 4 (docs/ALL_METRICS.md): `dram__` →
/// VRAM clock, `lts__` → VidL2 clock, front end / PCIe / scheduler / primitive distributor → SYS clock, the rest
/// (SM, TPC, L1TEX, ROP, raster, caches) → GPC clock. The load job checks the domain on real samples and keeps
/// the derivation only when it matches.
pub fn clock_domain(full_id: &str) -> ClockDomain {
    let b = counter_base(full_id);
    let unit = b.split("__").next().unwrap_or(b);
    match unit {
        "dram" => ClockDomain::Dram,
        "lts" => ClockDomain::Lts,
        "fe" | "pcie" | "gpu" | "gr" | "sys" | "pda" | "syslts" | "cwd" => ClockDomain::Sys,
        _ => ClockDomain::Gpc,
    }
}

/// Exponents `(q, p)` of `target = base × factor × cycles^q × dur_ns^p`, or `None` when `target` cannot be
/// derived from `base` (a ratio from anything but a ratio, a constant).
pub fn derivation_shape(base: SubKind, target: SubKind) -> Option<(i8, i8)> {
    use SubKind::*;
    Some(match (base, target) {
        (Constant, _) | (_, Constant) => return None,
        (a, b) if a == b => (0, 0),
        (Ratio, _) | (_, Ratio) => return None,
        (PerCycle, Count) => (1, 0),
        (PerCycle, PerTime) => (1, -1),
        (PerTime, Count) => (0, 1),
        (PerTime, PerCycle) => (-1, 1),
        (Count, PerTime) => (0, -1),
        (Count, PerCycle) => (-1, 0),
        _ => return None,
    })
}

/// How a stored sub-metric is obtained.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Derivation {
    pub factor: f64,
    /// Exponent of the domain's elapsed cycles in the sample.
    pub cycles_exp: i8,
    /// Exponent of the sample duration (ns).
    pub dur_exp: i8,
    /// Clock domain used when `cycles_exp != 0`.
    pub domain: Option<ClockDomain>,
}

impl Derivation {
    pub const IDENTITY: Derivation = Derivation { factor: 1.0, cycles_exp: 0, dur_exp: 0, domain: None };

    /// The derived value of one sample. `cycles` = the domain's elapsed cycles in the sample (ignored when
    /// `cycles_exp == 0`). NaN when a needed input is missing or zero where it divides.
    #[inline]
    pub fn apply(&self, base: f64, cycles: f64, dur_ns: f64) -> f64 {
        let mut v = base * self.factor;
        v *= pow_i(cycles, self.cycles_exp);
        v *= pow_i(dur_ns, self.dur_exp);
        v
    }

    pub fn needs_cycles(&self) -> bool {
        self.cycles_exp != 0
    }
}

#[inline]
fn pow_i(x: f64, e: i8) -> f64 {
    match e {
        0 => 1.0,
        1 => x,
        -1 => {
            if x != 0.0 {
                1.0 / x
            } else {
                f64::NAN
            }
        }
        e => x.powi(i32::from(e)),
    }
}

/// Factor of a derivation fitted from Nsight's aggregates over one time range: `v_target` and `v_base` are the
/// sub-metrics' `value` over the range (a mean for per-cycle / per-time / ratio forms, a total for counts),
/// `cycles` the domain's elapsed cycles in it and `dur_ns` its length. `None` when the base is 0 over the range
/// (the factor cannot be told; the derived value is then 0 wherever the base is).
pub fn fit_factor(v_target: f64, v_base: f64, cycles: f64, dur_ns: f64, shape: (i8, i8)) -> Option<f64> {
    let d = v_base * pow_i(cycles, shape.0) * pow_i(dur_ns, shape.1);
    (d.is_finite() && d != 0.0 && v_target.is_finite()).then(|| v_target / d)
}

/// A ratio metric whose 0 means "nothing to measure" (Nsight reports 0/0 as 0: hit rate with no requests,
/// threads per warp with no instructions, latency with no warps). Those zeros are stored as no value (NULL),
/// as the breakdown metrics since schema v5. Bank-conflict ratios are the exception: 0 conflicts per request
/// is the normal value and is kept.
pub fn zero_is_no_data(name: &str, base_full_id: &str) -> bool {
    sub_kind(base_full_id) == SubKind::Ratio && !name.contains("Bank Conflict")
}

/// How a derived or scaled lane aggregates over a pass: counts add up, everything else is a time-weighted mean.
pub fn sums_over_time(kind: SubKind) -> bool {
    kind == SubKind::Count
}

// ------------------------------------------------------------------------------------------------
// Coverage of a stored series
// ------------------------------------------------------------------------------------------------

/// Stored samples of one series: sorted, disjoint, non-adjacent half-open sample-index intervals.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage(pub Vec<(u32, u32)>);

impl Coverage {
    pub fn full(n: u32) -> Self {
        if n == 0 { Self::default() } else { Self(vec![(0, n)]) }
    }

    /// Add `[a, b)`, merging with overlapping or touching intervals.
    pub fn insert(&mut self, a: u32, b: u32) {
        if b <= a {
            return;
        }
        let v = &mut self.0;
        // first interval ending at or after a, last starting at or before b
        let lo = v.partition_point(|&(_, e)| e < a);
        let hi = v.partition_point(|&(s, _)| s <= b);
        if lo >= hi {
            v.insert(lo, (a, b));
            return;
        }
        let s = v[lo].0.min(a);
        let e = v[hi - 1].1.max(b);
        v.splice(lo..hi, std::iter::once((s, e)));
    }

    pub fn merge(&mut self, other: &Coverage) {
        for &(a, b) in &other.0 {
            self.insert(a, b);
        }
    }

    /// Samples covered.
    pub fn len(&self) -> u64 {
        self.0.iter().map(|&(a, b)| u64::from(b - a)).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains(&self, i: u32) -> bool {
        let k = self.0.partition_point(|&(_, e)| e <= i);
        k < self.0.len() && self.0[k].0 <= i
    }

    /// Covers all of `[a, b)`.
    pub fn covers(&self, a: u32, b: u32) -> bool {
        b <= a || self.gaps(a, b).is_empty()
    }

    /// The parts of `[a, b)` not covered, in order.
    pub fn gaps(&self, a: u32, b: u32) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        let mut t = a;
        for &(s, e) in &self.0 {
            if e <= t {
                continue;
            }
            if s >= b {
                break;
            }
            if s > t {
                out.push((t, s.min(b)));
            }
            t = t.max(e);
            if t >= b {
                break;
            }
        }
        if t < b {
            out.push((t, b));
        }
        out
    }

    /// Intersection with another coverage.
    pub fn intersect(&self, other: &Coverage) -> Coverage {
        let (mut i, mut j) = (0, 0);
        let mut out = Vec::new();
        while i < self.0.len() && j < other.0.len() {
            let (a0, a1) = self.0[i];
            let (b0, b1) = other.0[j];
            let (s, e) = (a0.max(b0), a1.min(b1));
            if s < e {
                out.push((s, e));
            }
            if a1 < b1 { i += 1 } else { j += 1 }
        }
        Coverage(out)
    }

    pub fn to_json(&self) -> String {
        let mut s = String::from("[");
        for (k, (a, b)) in self.0.iter().enumerate() {
            if k > 0 {
                s.push(',');
            }
            s.push_str(&format!("[{a},{b}]"));
        }
        s.push(']');
        s
    }

    /// Parse `[[a,b],…]` (malformed text → empty).
    pub fn from_json(s: &str) -> Coverage {
        let mut c = Coverage::default();
        let nums: Vec<u32> = s.split(|ch: char| !ch.is_ascii_digit()).filter(|x| !x.is_empty()).filter_map(|x| x.parse().ok()).collect();
        for p in nums.chunks_exact(2) {
            c.insert(p[0], p[1]);
        }
        c
    }
}

// ------------------------------------------------------------------------------------------------
// Workers
// ------------------------------------------------------------------------------------------------

/// ngfx-mcp workers of a metric load: one. Nsight processes running in parallel destabilise the driver (captures
/// taken while an import and a load ran lost their NVIDIA markers), so the app runs one `ngfx-mcp.exe` at a time
/// ([`MAX_NGFX_PROCESSES`], 2026-12-04). Measured with parallel workers on 16 full series of rt_scene trace 4:
/// 1 → 164 s, 2 → 104 s, 4 → 56 s, 8 → 138 s; the speed-up is given up for stability.
pub const DEFAULT_LOAD_WORKERS: usize = 1;
/// ngfx-mcp processes the app runs at once, counting every one (jobs, screenshot reads, loads, analysis workers):
/// one. Every connection is refused while another process is alive (`metric_loader::open_mcp`); jobs and loads
/// take turns on it (`src-tauri/src/metric_loader.rs`: a job stops the running load, which resumes after it).
pub const MAX_NGFX_PROCESSES: usize = 1;
/// RAM one ngfx-mcp worker holds with a 100-frame ray-tracing trace (rt_scene) open: 4.95 GB working set / 5.04 GB private at
/// its peak while opening the trace (4.3 GB once open), measured on the trace-4 full load; rounded up.
pub const WORKER_RAM_BYTES: u64 = 5 << 30;
/// Available RAM the start rule keeps once every worker holds its peak: for the app, the OS, the profiled app and a
/// foreground job's own ngfx-mcp (≈ 5 GiB). 64 GB machine with nothing else open (≈ 50 GiB available): 4 workers.
pub const WORKER_RAM_HEADROOM_BYTES: u64 = 8 << 30;
/// During a load, available RAM below this retires one worker (it frees its ≈ 4.3 GiB after the page it is
/// fetching); the trace-4 load dipped to 1.6 GB available when another process grabbed ≈ 11 GB for 15 s.
pub const WORKER_RAM_FLOOR_BYTES: u64 = 6 << 30;
/// Minimum time between two worker-count changes of a running load (a retired worker's RAM takes a few seconds to
/// show as available).
pub const WORKER_CHANGE_INTERVAL_MS: u64 = 15_000;
/// A retired worker comes back only after this long with the start rule's room available again.
pub const WORKER_READD_AFTER_MS: u64 = 60_000;

/// Workers for a metric load: `requested`, fewer when the available RAM cannot hold each one's ≈ 5 GiB above the
/// 8 GiB headroom; at least one (it only makes progress slower). `free_bytes = None` (unknown) keeps `requested`.
pub fn choose_workers(requested: usize, free_bytes: Option<u64>) -> usize {
    let requested = requested.max(1);
    match free_bytes {
        None => requested,
        Some(free) => {
            let fit = free.saturating_sub(WORKER_RAM_HEADROOM_BYTES) / WORKER_RAM_BYTES;
            (fit as usize).clamp(1, requested)
        }
    }
}

/// ngfx-mcp processes for the analysis job's stall phase, its own connection included: the metric load's rule
/// ([`choose_workers`]: ≈ 5 GiB per worker above the 8 GiB headroom, at most [`DEFAULT_LOAD_WORKERS`]) for the extra
/// workers, measured once the analysis's own process holds the trace (`free_bytes` already excludes it). Always at
/// least 1 (the analysis's own connection); `None` (unknown RAM) = the maximum.
pub fn analysis_stall_workers(free_bytes: Option<u64>) -> usize {
    match free_bytes {
        None => DEFAULT_LOAD_WORKERS,
        Some(free) => {
            let fit = free.saturating_sub(WORKER_RAM_HEADROOM_BYTES) / WORKER_RAM_BYTES;
            1 + (fit as usize).min(DEFAULT_LOAD_WORKERS - 1)
        }
    }
}

/// The running load's worker-count change for the available RAM: -1 (retire one: available fell under the
/// 6 GiB floor and more than one runs), +1 (add one back: fewer than `max` run and the start rule's room is there
/// again, i.e. one more worker would still leave the 8 GiB headroom), else 0. The caller rate-limits changes
/// ([`WORKER_CHANGE_INTERVAL_MS`], [`WORKER_READD_AFTER_MS`]).
pub fn adjust_workers(alive: usize, max: usize, free_bytes: Option<u64>) -> i32 {
    let Some(free) = free_bytes else { return 0 };
    if free < WORKER_RAM_FLOOR_BYTES && alive > 1 {
        -1
    } else if alive < max && free >= WORKER_RAM_HEADROOM_BYTES + WORKER_RAM_BYTES {
        1
    } else {
        0
    }
}

// ------------------------------------------------------------------------------------------------
// Units
// ------------------------------------------------------------------------------------------------

/// Display unit of a sub-metric (its catalog sub-metric name), saying what a percentage is of.
pub fn display_unit(sub_name: &str, metric_name: &str) -> String {
    let n = metric_name;
    let u = match sub_name.trim() {
        "Throughput %" => "% of peak",
        "Occupancy %" => {
            if n.contains("Warps") {
                "% of warp slots"
            } else if n.contains("Register") {
                "% of register file"
            } else if n.contains("Thread Groups") {
                "% of thread-group slots"
            } else {
                "% of peak"
            }
        }
        "Overhead %" => "% of peak (overhead)",
        "Ratio %" => {
            if n.contains("Hit-Rate") {
                "% hits"
            } else {
                "%"
            }
        }
        "Coherence" => "% of 32 threads",
        "Avg Warps" => "warps/SM",
        "Avg Registers per SM" => "registers/SM",
        "Avg CTAs per SM" => "thread groups/SM",
        "Bytes/SM" => "bytes/SM",
        "Threads/Warp" => "threads/warp",
        "Conflicts/request" => "conflicts/request",
        "kB" => "kB/warp",
        "Bytes" => "bytes",
        "Quads-per-Cycle" => "quads/cycle",
        "Pixels-per-Cycle" => "pixels/cycle",
        "Rays/kCycles" => "rays/kcycle",
        "Requests/us" => "requests/µs",
        "Warps/us" => "warps/µs",
        "Threads/us" => "threads/µs",
        "CTAs/us" => "thread groups/µs",
        "Prim/GPC" => "primitives/GPC",
        "IPC" => "instructions/cycle",
        "Peak IPC" => "peak instructions/cycle",
        other => return other.to_string(),
    };
    u.to_string()
}

// ------------------------------------------------------------------------------------------------
// Catalog as stored
// ------------------------------------------------------------------------------------------------

/// One sub-metric of a catalog metric, with how the app obtains it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetricSub {
    pub sub_index: u32,
    /// Catalog sub-metric name ("Throughput %", "Bytes", "GB/s", "Avg Warps", …).
    pub name: String,
    pub full_id: String,
    pub kind: SubKind,
    /// Display unit (`display_unit`).
    pub unit: String,
    /// `None` = not derivable from the base (not stored); the base itself has the identity.
    pub derivation: Option<Derivation>,
    /// Median relative error of the derivation against fetched samples (`None` = not checked).
    pub check_error: Option<f64>,
}

/// Load state of one metric's base series.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SeriesState {
    /// Nothing stored yet.
    Pending,
    /// Part of the trace stored.
    Partial,
    /// Whole series stored.
    Done,
    /// Known to be 0 over the whole trace (catalog max 0): nothing fetched, reads as 0.
    Zero,
    /// Could not be read (errors).
    Failed,
}

impl SeriesState {
    pub fn as_str(self) -> &'static str {
        match self {
            SeriesState::Pending => "pending",
            SeriesState::Partial => "partial",
            SeriesState::Done => "done",
            SeriesState::Zero => "zero",
            SeriesState::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "partial" => SeriesState::Partial,
            "done" => SeriesState::Done,
            "zero" => SeriesState::Zero,
            "failed" => SeriesState::Failed,
            _ => SeriesState::Pending,
        }
    }
}

/// A metric of the catalog with its stored base series (`get_metric_catalog`, the "All metrics" browser).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogMetric {
    pub metric_index: u32,
    pub name: String,
    pub description: String,
    /// Sub-metric 0's counter id.
    pub full_id: String,
    /// View id and group id of the metric's home ([`home_group`]).
    pub view: String,
    pub group: String,
    pub subs: Vec<MetricSub>,
    pub state: SeriesState,
    /// Stored fraction of the trace's samples, 0..1 (1 for `Zero`).
    pub loaded: f64,
    /// Ratio metric whose zeros are "no data" (`zero_is_no_data`).
    pub zero_is_no_data: bool,
    /// Largest stored base value (`None` until something is stored).
    pub max_value: Option<f64>,
    /// Bucket aggregates of the metric are stored (zoomed-out views draw them; docs/ALL_METRICS.md).
    #[serde(default)]
    pub has_buckets: bool,
    /// What is stored, for the browser: nothing, bucket aggregates only, part of the samples, every sample.
    #[serde(default)]
    pub data_state: crate::MetricDataState,
}

/// State of the all-metrics load of a trace (`get_metric_load_state`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetricLoadStatus {
    /// "none" (never started), "running", "partial" (stopped or cancelled), "done".
    pub state: String,
    pub series_total: u32,
    /// Series complete (done or known zero).
    pub series_done: u32,
    pub samples_stored: u64,
    /// Samples per series (the trace's PM sample grid; 0 before the load read it).
    pub grid_samples: u32,
    /// The job running it, if any.
    pub job_id: Option<u64>,
    pub workers: u32,
    pub message: String,
}

// ------------------------------------------------------------------------------------------------
// Lanes
// ------------------------------------------------------------------------------------------------

/// Unit conversion of a lane on top of the sub-metric (the units rule: stalls and pipes are cycles).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LaneScale {
    /// The sub-metric as stored / derived.
    #[default]
    None,
    /// PM stall warps per SM → GPU-wide stall cycles per µs (× `StallScale::rate_factor`).
    Stall,
    /// % of peak of an SM pipe / issue → busy SM-cycles per µs (/ 100 × `StallScale::rate_factor`).
    Pipe,
}

/// One lane requested from `get_metric_lanes`: a metric's sub-metric (derived when not the base) and a scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneSpec {
    pub metric_index: u32,
    pub sub_index: u32,
    #[serde(default)]
    pub scale: LaneScale,
}

impl LaneSpec {
    pub fn key(&self) -> MetricKey {
        MetricKey { metric_index: self.metric_index, sub_index: self.sub_index }
    }
}

/// `get_metric_lanes` buffer: the category envelope layout (`pack_category_envelope`) followed by the time spans
/// where every lane is stored: `u32 count`, then `count × (f64 start_ns, f64 end_ns)`. Outside them the lanes are
/// still loading (NaN there means "not loaded", inside it means "no data").
pub fn pack_metric_lanes(lane_count: u32, buckets: u32, t0: f64, bucket_ns: f64, values: &[f32], loaded: &[(f64, f64)]) -> Vec<u8> {
    let mut out = crate::pack_category_envelope(lane_count, buckets, t0, bucket_ns, values);
    out.extend_from_slice(&(loaded.len() as u32).to_le_bytes());
    for &(a, b) in loaded {
        out.extend_from_slice(&a.to_le_bytes());
        out.extend_from_slice(&b.to_le_bytes());
    }
    out
}

// ------------------------------------------------------------------------------------------------
// Views
// ------------------------------------------------------------------------------------------------

/// A layout view (the header's view switcher).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewDef {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
}

pub const VIEWS: &[ViewDef] = &[
    ViewDef { id: "overview", label: "Overview", description: "A bit of everything: unit throughput, issue, stalls, warps, bandwidth, graphics pipes, clock" },
    ViewDef { id: "compute", label: "Compute", description: "SM issue and math pipes (busy cycles), tensor, lanes per instruction, launches, latencies, ray tracing" },
    ViewDef { id: "stalls", label: "Stalls", description: "The 19 PM warp states as stall cycles" },
    ViewDef { id: "occupancy", label: "Occupancy", description: "Warps by stage, shader type and shader; registers, thread groups, shared memory" },
    ViewDef { id: "memory", label: "Memory", description: "Bandwidth: VRAM, L2, L1TEX by space, shared memory, links, system memory, instruction latency" },
    ViewDef { id: "caches", label: "Caches", description: "Hit rates and hit / miss traffic of L1TEX, L2, SysL2, texture descriptor, constant and instruction caches" },
    ViewDef { id: "atomics", label: "Atomics", description: "Global / surface atomics to L2, the L2 atomic unit, shared-memory atomics and their bank conflicts, hit rates, related stalls (curated: metrics stay in their home view too)" },
    ViewDef { id: "raytracing", label: "Ray tracing", description: "RT core throughput, API and HW rays cast, ray tracing shader-stage warps, RT core stalls, SM / L1TEX context (curated: metrics stay in their home view too)" },
    ViewDef { id: "graphics", label: "Graphics", description: "ROP, raster and Z-cull, pixels, geometry, texture quads, screen / world pipes" },
    ViewDef { id: "system", label: "System", description: "Clocks, PCIe, engines, front end and synchronisation" },
];

/// A group of lanes (one timeline category). `prefer`: sub-metric names shown instead of the base when
/// derivable (e.g. "GB/s"). `stats`: how many of the group's first lanes are pass-table columns.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroupDef {
    pub id: &'static str,
    pub view: &'static str,
    pub label: &'static str,
    pub stacked: bool,
    pub prefer: &'static [&'static str],
    pub scale: LaneScale,
    pub stats: usize,
}

const fn g(id: &'static str, view: &'static str, label: &'static str, stacked: bool, prefer: &'static [&'static str], scale: LaneScale, stats: usize) -> GroupDef {
    GroupDef { id, view, label, stacked, prefer, scale, stats }
}

const GBS: &[&str] = &["GB/s"];
const N: LaneScale = LaneScale::None;

/// Home groups, in view order. Every catalog metric belongs to exactly one ([`home_group`]).
pub const GROUPS: &[GroupDef] = &[
    g("cp_pipes", "compute", "Issue & math pipes (busy cycles)", false, &[], LaneScale::Pipe, 3),
    g("cp_tensor", "compute", "Tensor instructions (busy cycles)", false, &[], LaneScale::Pipe, 0),
    g("cp_sm", "compute", "SM throughput (busiest SM unit)", false, &[], N, 1),
    g("cp_lanes", "compute", "Active threads per instruction", false, &[], N, 1),
    g("cp_launch", "compute", "Warps & threads launched", false, &[], N, 0),
    g("cp_ctas", "compute", "Thread groups launched", false, &[], N, 0),
    g("cp_packing", "compute", "Launch packing", false, &[], N, 0),
    g("cp_latency", "compute", "Warp & thread-group latency", false, &[], N, 0),
    g("cp_rt", "compute", "Ray tracing", false, &[], N, 0),
    g("st_cycles", "stalls", "Stall cycles", true, &[], LaneScale::Stall, 6),
    g("oc_stage", "occupancy", "Warps by stage", true, &[], N, 3),
    g("oc_shader_type", "occupancy", "Warps by shader type (PC sampler)", true, &[], N, 0),
    g("oc_shaders", "occupancy", "Warps per shader", true, &[], N, 0),
    g("oc_regs", "occupancy", "Register allocation", false, &[], N, 1),
    g("oc_ctas", "occupancy", "Thread groups resident", false, &[], N, 1),
    g("oc_smem", "occupancy", "Shared memory & L1 allocation", false, &[], N, 0),
    g("mem_vram", "memory", "VRAM bandwidth", false, GBS, N, 3),
    g("mem_l2", "memory", "L2 bandwidth", false, GBS, N, 2),
    g("mem_l2_src", "memory", "L2 traffic by source", true, GBS, N, 0),
    g("mem_l1", "memory", "L1TEX bandwidth by space", true, GBS, N, 3),
    g("mem_l1_tag", "memory", "L1TEX tag stage", false, GBS, N, 0),
    g("mem_shared", "memory", "Shared memory", false, GBS, N, 1),
    g("mem_links", "memory", "Links (XBAR)", false, &[], N, 0),
    g("mem_l1_stages", "memory", "L1TEX stage throughput", false, &[], N, 1),
    g("mem_l2_stages", "memory", "L2 stage throughput", false, &[], N, 1),
    g("mem_sysl2", "memory", "SysL2 & system memory", false, GBS, N, 0),
    g("mem_latency", "memory", "Instruction latency per read", false, &[], N, 2),
    g("ca_l1_hit", "caches", "L1TEX hit rates", false, &[], N, 2),
    g("ca_l1_bytes", "caches", "L1TEX hit / miss traffic", false, GBS, N, 0),
    g("ca_l2_hit", "caches", "L2 hit rates", false, &[], N, 2),
    g("ca_sysl2_hit", "caches", "SysL2 hit rates", false, &[], N, 0),
    g("ca_tex", "caches", "Texture descriptor cache (TSL1)", false, &[], N, 1),
    g("ca_const", "caches", "Constant & instruction caches", false, GBS, N, 1),
    g("ca_banks", "caches", "Shared memory bank conflicts", false, &[], N, 1),
    g("gx_pipes", "graphics", "Screen / world pipes", false, &[], N, 2),
    g("gx_rop", "graphics", "ROP (CROP / ZROP / PROP)", false, &[], N, 2),
    g("gx_raster", "graphics", "Raster & Z-cull", false, &[], N, 0),
    g("gx_pixels", "graphics", "Pixels", false, &[], N, 1),
    g("gx_geometry", "graphics", "Geometry (PDA / VAF / VPC)", false, &[], N, 1),
    g("gx_texture", "graphics", "Texture quads", false, &[], N, 0),
    g("sy_clocks", "system", "Clocks", false, &[], N, 1),
    g("sy_pcie", "system", "PCIe", false, GBS, N, 1),
    g("sy_engines", "system", "Engines", false, &[], N, 1),
    g("sy_fe", "system", "Front end & synchronisation", false, &[], N, 0),
    g("other", "system", "Other metrics", false, &[], N, 0),
];

pub fn group_def(id: &str) -> Option<&'static GroupDef> {
    GROUPS.iter().find(|x| x.id == id)
}

/// Home group id of a metric, from its name and sub-metric 0's counter id. Rules in order; "other" when none
/// matches (no metric of the Blackwell Top-Level Triage set lands there).
pub fn home_group(name: &str, full_id: &str) -> &'static str {
    let n = name.trim();
    let raw = full_id.trim();
    let b = counter_base(raw);
    let pcs = raw.contains("PCSampler.");
    let starts = |p: &str| b.starts_with(p);
    if b.contains("warps_active_shader_node") {
        return "oc_shaders";
    }
    if starts("tpc__warps_issue_stalled") {
        return "st_cycles";
    }
    if n.ends_with(" Frequency") && b.ends_with("cycles_elapsed") {
        return "sy_clocks";
    }
    if starts("pcie__") {
        return "sy_pcie";
    }
    if n.contains("Engine") || n.contains("Compute in Flight") {
        return "sy_engines";
    }
    if n == "Draw Started" || b.contains("input_prims") || starts("pda__") || starts("vaf__") || starts("vpc__") {
        return "gx_geometry";
    }
    if starts("fe__") || starts("gpu__scheduler") {
        return "sy_fe";
    }
    if b.contains("tsl1") || b.contains("texin_") {
        return "ca_tex";
    }
    if n.contains("Hit-Rate") {
        return if starts("l1tex__") {
            "ca_l1_hit"
        } else if starts("syslts__") {
            "ca_sysl2_hit"
        } else if starts("lts__") {
            "ca_l2_hit"
        } else {
            "ca_const"
        };
    }
    if starts("sm__dcc") || starts("idc__") || starts("gcc__") || b.contains("srcunit_gcc_op_read_lookup_miss") {
        return "ca_const";
    }
    if n.contains("Bank Conflict Ratio") {
        return "ca_banks";
    }
    if n.starts_with("L1TEX ") && n.ends_with(" Bytes") {
        return "ca_l1_bytes";
    }
    if starts("l1tex__samp_input_quads") {
        return "gx_texture";
    }
    if n.contains("Pixels") {
        return "gx_pixels";
    }
    if starts("stri__") || starts("raster__") {
        return "gx_raster";
    }
    if starts("crop__") || starts("zrop__") || starts("prop__") {
        return "gx_rop";
    }
    if n.contains("Screen Pipe") || n.contains("World Pipe") {
        return "gx_pipes";
    }
    if starts("rtcore__") {
        return "cp_rt";
    }
    if starts("sm__inst_executed_pipe_tensor") {
        return "cp_tensor";
    }
    if starts("sm__inst_executed") || starts("sm__pipe_") {
        return "cp_pipes";
    }
    if b == "sm__throughput" {
        return "cp_sm";
    }
    if n.starts_with("Active Threads Per") || n.starts_with("Predicated-On") {
        return "cp_lanes";
    }
    if n.contains("Launched Per") {
        return "cp_packing";
    }
    if starts("tpc__warps_launched") || starts("tpc__threads_") {
        return "cp_launch";
    }
    if n.contains("CTAs launched") || starts("cwd__") || starts("gr__ctas_launched") {
        return "cp_ctas";
    }
    if n.contains("Latency") {
        return if n.contains("Inst. Latency") { "mem_latency" } else { "cp_latency" };
    }
    if pcs && (starts("tpc__warps_active_shader") || starts("tpc__warps_inactive")) {
        return "oc_shader_type";
    }
    if starts("tpc__warps_active_shader") || starts("tpc__warps_inactive") {
        return "oc_stage";
    }
    if starts("tpc__sm_rf_registers") {
        return "oc_regs";
    }
    if starts("tpc__ctas_active") {
        return "oc_ctas";
    }
    if starts("tpc__l1tex_sram_bytes") || b == "l1tex__average_cache_bytes_per_warp" {
        return "oc_smem";
    }
    if starts("dram__") {
        return "mem_vram";
    }
    if b.contains("2xbar") || b.contains("xbar2") {
        return "mem_links";
    }
    if starts("syslts__") {
        return "mem_sysl2";
    }
    if starts("lts__") {
        if starts("lts__t_sectors_srcunit") && !b.contains("lookup_miss") {
            return "mem_l2_src";
        }
        return if b == "lts__t_sectors_realtime" || b.contains("lookup_miss") { "mem_l2" } else { "mem_l2_stages" };
    }
    if n.starts_with("SM Shared") {
        return "mem_shared";
    }
    if n.starts_with("SM Bandwidth to") || n == "L1TEX Shared Memory Bandwidth" {
        return "mem_l1";
    }
    if starts("l1tex__t_sectors") {
        return "mem_l1_tag";
    }
    if starts("l1tex__") {
        return "mem_l1_stages";
    }
    "other"
}

/// Overview: a curated pick from the other views, by metric name (missing names are skipped).
/// `(group label, stacked, scale, preferred sub-metric names, metric names)`.
pub const OVERVIEW: &[(&str, &str, bool, LaneScale, &[&str], &[&str])] = &[
    ("ov_units", "Unit throughput (% of peak)", false, LaneScale::None, &[], &[
        "SM Throughput", "L1TEX Throughput", "VidL2 Throughput", "VRAM Total Bandwidth", "PCIe Throughput",
        "L2 Throughput", "GPU Reads", "GPU Writes",
    ]),
    ("ov_issue", "Issue (busy cycles)", false, LaneScale::Pipe, &[], &["SM Issue Stage Throughput"]),
    ("ov_stalls", "Main stalls (cycles)", false, LaneScale::Stall, &[], &[
        "Stalled on Long Scoreboard", "Stalled on Wait", "Stalled on Short Scoreboard", "Stalled on MIO Throttle", "Stalled on Selected",
    ]),
    ("ov_warps", "Warps by stage", true, LaneScale::None, &[], &[
        "Vertex/Tess/Geometry Warps", "Pixel Warps", "Sync CS SM Warps", "Async CS SM Warps", "CS SM Warp Occupancy",
    ]),
    ("ov_bw", "Bandwidth", false, LaneScale::None, GBS, &["VRAM Total Bandwidth", "VidL2 Sectors", "L1TEX Tag-Stage Bandwidth"]),
    ("ov_gfx", "Graphics pipes (% of peak)", false, LaneScale::None, &[], &["Screen Pipe Throughput", "World Pipe Throughput", "CROP Throughput", "ZROP Throughput"]),
    ("ov_clock", "GPC clock", false, LaneScale::None, &[], &["GPC Frequency"]),
];

/// One lane of a view group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewLane {
    pub lane: LaneSpec,
    pub metric_name: String,
    /// Short label (metric name, "Stalled on " dropped).
    pub label: String,
    pub unit: String,
    /// Axis maximum (100 for %, 48 warps × rate for stalls, else the stored maximum).
    pub max_value: f64,
    /// Nsight stall colour hint (stall lanes), CSS hex.
    pub color: Option<String>,
    /// Pass stats: counts add up over a pass, the rest is a time-weighted mean; stall / pipe lanes add up cycles.
    pub sums: bool,
    /// Unit of the per-pass value ("cycles" for stall / pipe lanes, `unit` for means, the count unit for sums).
    pub pass_unit: String,
    /// Issue / math pipe lanes with a measured peak (`tools/mem-calibration` group "pipes", [`apply_pipe_peaks`]):
    /// the warp instructions per cycle per SM that the counter's 100 % stands for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_ipc: Option<f64>,
    /// Lane value × this = warp instructions per cycle per SM (set with `peak_ipc`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipc_per_value: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewGroup {
    pub id: String,
    pub label: String,
    pub stacked: bool,
    pub lanes: Vec<ViewLane>,
    /// Lane indices shown as pass-table columns.
    pub stats: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetricView {
    pub id: String,
    pub label: String,
    pub description: String,
    pub groups: Vec<ViewGroup>,
}

/// Short lane label of a metric.
pub fn lane_label(name: &str) -> String {
    let n = name.trim();
    if n == crate::ISSUING_METRIC {
        return "Issuing (Selected)".into();
    }
    n.strip_prefix("Stalled on ").unwrap_or(n).to_string()
}

/// The sub-metric a lane shows: the first of `prefer` that is derivable, else the base.
fn display_sub<'a>(m: &'a CatalogMetric, prefer: &[&str]) -> Option<&'a MetricSub> {
    prefer
        .iter()
        .find_map(|p| m.subs.iter().find(|s| s.name == *p && s.derivation.is_some()))
        .or_else(|| m.subs.iter().find(|s| s.sub_index == 0))
        .or_else(|| m.subs.first())
}

/// Lane of `m` in a group with `scale` and `prefer`. `typical`: maps a base max to the display sub's max
/// (derivation at the trace's median sample duration / cycles).
pub(crate) fn view_lane(m: &CatalogMetric, prefer: &[&str], scale: LaneScale, stall: &StallScale, typical: &dyn Fn(&CatalogMetric, &MetricSub) -> Option<f64>) -> Option<ViewLane> {
    let sub = display_sub(m, prefer)?;
    // stall / pipe scales only apply to their base forms (warps per SM, % of peak)
    let scale = match scale {
        LaneScale::Stall if sub.sub_index == 0 && sub.kind == SubKind::PerCycle => LaneScale::Stall,
        LaneScale::Pipe if sub.sub_index == 0 && sub.kind == SubKind::PerCycle && sub.unit.starts_with('%') => LaneScale::Pipe,
        _ => LaneScale::None,
    };
    let (unit, max_value, pass_unit, sums) = match scale {
        LaneScale::Stall => (stall.rate_unit.clone(), crate::MAX_WARPS_PER_SM * stall.rate_factor, stall.cycle_unit.clone(), true),
        LaneScale::Pipe => (stall.rate_unit.clone(), stall.rate_factor, stall.cycle_unit.clone(), true),
        LaneScale::None => {
            let pct = sub.unit.starts_with('%');
            let max = if pct { 100.0 } else { typical(m, sub).filter(|v| v.is_finite() && *v > 0.0).unwrap_or(1.0) };
            let sums = sums_over_time(sub.kind);
            (sub.unit.clone(), max, sub.unit.clone(), sums)
        }
    };
    let color = crate::category("stalls").and_then(|c| c.lanes.iter().find(|l| l.metric == m.name)).map(|l| l.color.to_string());
    Some(ViewLane {
        lane: LaneSpec { metric_index: m.metric_index, sub_index: sub.sub_index, scale },
        metric_name: m.name.clone(),
        label: lane_label(&m.name),
        unit,
        max_value,
        color,
        sums,
        pass_unit,
        peak_ipc: None,
        ipc_per_value: None,
    })
}

/// Sets the measured peak of every issue / math pipe lane (a "% of peak" counter, shown either as % or, with
/// [`LaneScale::Pipe`], as busy SM-cycles per µs = % / 100 × `stall.rate_factor`) whose metric the calibration
/// measured. `ipc_per_value` turns the lane's value back into warp instructions per cycle per SM.
pub fn apply_pipe_peaks(views: &mut [MetricView], cal: &crate::MemCalibration, stall: &StallScale) {
    for lane in views.iter_mut().flat_map(|v| v.groups.iter_mut()).flat_map(|g| g.lanes.iter_mut()) {
        let Some(p) = cal.pipe_peak(&lane.metric_name) else { continue };
        let per_pct = match lane.lane.scale {
            LaneScale::Pipe if stall.rate_factor > 0.0 => 100.0 / stall.rate_factor,
            LaneScale::None if lane.lane.sub_index == 0 && lane.unit.starts_with('%') => 1.0,
            _ => continue,
        };
        lane.peak_ipc = Some(p.peak_ipc);
        lane.ipc_per_value = Some(per_pct / 100.0 * p.peak_ipc);
    }
}

/// The views of a trace from its catalog: Overview (curated), then each view's home groups in [`GROUPS`] order
/// with their metrics in catalog order. Groups without metrics are left out; "other" goes to System when
/// non-empty. `typical(metric, sub)`: the display sub-metric's usual maximum (axis scale), when known.
pub fn build_views(catalog: &[CatalogMetric], stall: &StallScale, typical: &dyn Fn(&CatalogMetric, &MetricSub) -> Option<f64>) -> Vec<MetricView> {
    let by_name = |n: &str| catalog.iter().find(|m| m.name == n);
    let mut views = Vec::new();
    for v in VIEWS {
        let mut groups = Vec::new();
        if v.id == "atomics" {
            groups = crate::atomics::atomics_view_groups(catalog, stall, typical);
        } else if v.id == "raytracing" {
            groups = crate::raytracing::raytracing_view_groups(catalog, stall, typical);
        } else if v.id == "overview" {
            for (id, label, stacked, scale, prefer, names) in OVERVIEW {
                let lanes: Vec<ViewLane> = names.iter().filter_map(|n| by_name(n)).filter_map(|m| view_lane(m, prefer, *scale, stall, typical)).collect();
                if lanes.is_empty() {
                    continue;
                }
                let stats = (0..lanes.len().min(2) as u32).collect();
                groups.push(ViewGroup { id: (*id).into(), label: (*label).into(), stacked: *stacked, lanes, stats });
            }
        } else {
            for gd in GROUPS.iter().filter(|x| x.view == v.id) {
                let lanes: Vec<ViewLane> =
                    catalog.iter().filter(|m| m.group == gd.id).filter_map(|m| view_lane(m, gd.prefer, gd.scale, stall, typical)).collect();
                if lanes.is_empty() {
                    continue;
                }
                let stats = (0..lanes.len().min(gd.stats) as u32).collect();
                groups.push(ViewGroup { id: gd.id.into(), label: gd.label.into(), stacked: gd.stacked, lanes, stats });
            }
        }
        views.push(MetricView { id: v.id.into(), label: v.label.into(), description: v.description.into(), groups });
    }
    views
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_and_shapes() {
        assert_eq!(sub_kind("dram__sectors.avg.pct_of_peak_sustained_elapsed"), SubKind::PerCycle);
        assert_eq!(sub_kind("dram__sectors.sum"), SubKind::Count);
        assert_eq!(sub_kind("dram__sectors.sum.per_second"), SubKind::PerTime);
        assert_eq!(sub_kind("lts__average_t_sector_hit_rate_realtime.pct"), SubKind::Ratio);
        assert_eq!(sub_kind("tpc__average_threads_launched_per_warp.ratio"), SubKind::Ratio);
        assert_eq!(sub_kind("sm__inst_executed_pipe_tensor_subpipe_hmma_realtime.avg.peak_sustained"), SubKind::Constant);
        assert_eq!(sub_kind("gpc__cycles_elapsed.avg"), SubKind::Count);
        use SubKind::*;
        assert_eq!(derivation_shape(PerCycle, Count), Some((1, 0))); // % of peak → bytes
        assert_eq!(derivation_shape(PerCycle, PerTime), Some((1, -1))); // % of peak → GB/s
        assert_eq!(derivation_shape(PerCycle, PerCycle), Some((0, 0))); // warps → % of warp slots
        assert_eq!(derivation_shape(PerTime, Count), Some((0, 1))); // MHz → cycles, warps/µs → warps
        assert_eq!(derivation_shape(Ratio, Ratio), Some((0, 0))); // threads/warp → %
        assert_eq!(derivation_shape(Ratio, Count), None);
        assert_eq!(derivation_shape(PerCycle, Constant), None);
    }

    #[test]
    fn clock_domains_by_unit() {
        assert_eq!(clock_domain("dram__sectors.avg.pct_of_peak_sustained_elapsed"), ClockDomain::Dram);
        assert_eq!(clock_domain("lts__t_sectors_realtime.sum"), ClockDomain::Lts);
        assert_eq!(clock_domain("fe__cycles_active_queue_sync_subchannel_3d.sum"), ClockDomain::Sys);
        assert_eq!(clock_domain("pda__input_prims_realtime.avg"), ClockDomain::Sys);
        assert_eq!(clock_domain("prop__prop2crop_pixels_realtime.sum"), ClockDomain::Gpc);
        assert_eq!(clock_domain("GPUTrace.l1tex__throughput.avg.pct_of_peak_sustained_elapsed"), ClockDomain::Gpc);
        assert_eq!(counter_base("GPUTrace.PCSampler.tpc__warps_issue_stalled_wait.avg.per_cycle_elapsed"), "tpc__warps_issue_stalled_wait");
    }

    /// Real values of rt_scene trace 4 (docs/ALL_METRICS.md): VRAM Total Bandwidth over the whole trace.
    #[test]
    fn factor_fit_and_apply() {
        let dur = 262_073_216.0;
        // bytes from % of peak through the VRAM clock: range values 21,891,586,080 B, 4.733 %, VRAM cycles
        let vram_cycles = 13_788.0 * dur / 1000.0;
        let f = fit_factor(21_891_586_080.0, 4.733_004_512_818_368, vram_cycles, dur, (1, 0)).unwrap();
        let d = Derivation { factor: f, cycles_exp: 1, dur_exp: 0, domain: Some(ClockDomain::Dram) };
        let per_sample = d.apply(4.733_004_512_818_368, 13_788.0 * 6080.0 / 1000.0, 6080.0);
        assert!((per_sample / (21_891_586_080.0 * 6080.0 / dur) - 1.0).abs() < 1e-9);
        // GB/s from bytes over a sample: bytes / ns
        let gbs = Derivation { factor: 1.0, cycles_exp: 0, dur_exp: -1, domain: None };
        assert!((gbs.apply(6080.0, 0.0, 6080.0) - 1.0).abs() < 1e-12);
        // an idle base: no factor
        assert_eq!(fit_factor(0.0, 0.0, 1.0, 1.0, (0, 0)), None);
        // warps launched: count = per-µs rate × dur × 1e-3
        let f = fit_factor(36_856_652.0, 140.634_943_786_090_67, 1.0, dur, (0, 1)).unwrap();
        assert!((f - 1e-3).abs() < 1e-9, "{f}");
    }

    #[test]
    fn coverage_merges_windows() {
        let mut c = Coverage::default();
        c.insert(100, 200);
        c.insert(300, 400);
        assert_eq!(c.0, vec![(100, 200), (300, 400)]);
        c.insert(200, 250); // touching → merged
        assert_eq!(c.0, vec![(100, 250), (300, 400)]);
        c.insert(50, 120);
        assert_eq!(c.0, vec![(50, 250), (300, 400)]);
        c.insert(240, 310); // bridges both
        assert_eq!(c.0, vec![(50, 400)]);
        c.insert(500, 600);
        c.insert(0, 10);
        assert_eq!(c.0, vec![(0, 10), (50, 400), (500, 600)]);
        assert_eq!(c.len(), 10 + 350 + 100);
        assert!(c.contains(0) && c.contains(399) && !c.contains(400) && !c.contains(10) && c.contains(599));
        assert_eq!(c.gaps(0, 700), vec![(10, 50), (400, 500), (600, 700)]);
        assert_eq!(c.gaps(60, 300), Vec::<(u32, u32)>::new());
        assert!(c.covers(60, 300) && !c.covers(60, 450));
        let other = Coverage(vec![(5, 60), (390, 550)]);
        assert_eq!(c.intersect(&other).0, vec![(5, 10), (50, 60), (390, 400), (500, 550)]);
        let j = c.to_json();
        assert_eq!(j, "[[0,10],[50,400],[500,600]]");
        assert_eq!(Coverage::from_json(&j), c);
        assert_eq!(Coverage::from_json("garbage"), Coverage::default());
        let mut d = Coverage::default();
        d.insert(5, 5); // empty
        assert!(d.is_empty());
        d.merge(&c);
        assert_eq!(d, c);
    }

    #[test]
    fn workers_from_free_ram() {
        const G: u64 = 1 << 30;
        assert_eq!(choose_workers(4, None), 4);
        assert_eq!(choose_workers(4, Some(60 * G)), 4); // (60 - 8) / 5 = 10 → 4
        assert_eq!(choose_workers(4, Some(25 * G)), 3); // (25 - 8) / 5 = 3
        assert_eq!(choose_workers(4, Some(18 * G)), 2);
        assert_eq!(choose_workers(4, Some(12 * G)), 1);
        assert_eq!(choose_workers(4, Some(2 * G)), 1); // never 0
        assert_eq!(choose_workers(0, Some(60 * G)), 1);
        assert_eq!(choose_workers(8, Some(63 * G)), 8);
        // the headroom rule: what the workers leave available at their peak is >= 8 GiB
        for free_gib in 9..64u64 {
            let n = choose_workers(4, Some(free_gib * G)) as u64;
            if n > 1 {
                assert!(free_gib * G - n * WORKER_RAM_BYTES >= WORKER_RAM_HEADROOM_BYTES, "{free_gib} GiB -> {n}");
            }
        }
        // 64 GB machine with nothing else open (≈ 50 GiB available) and this dev box's usual ≈ 29.5 GiB: 4 workers
        assert_eq!(choose_workers(4, Some(50 * G)), 4);
        assert_eq!(choose_workers(4, Some(29 * G)), 4);
        assert_eq!(choose_workers(4, Some(27 * G)), 3);
        // the analysis's stall phase: its own process (already holding the trace) + what the rule fits, ≤ 4 in all
        // one ngfx-mcp process at a time: the analysis samples stalls on its own connection, whatever the RAM
        assert_eq!(MAX_NGFX_PROCESSES, 1);
        assert_eq!(analysis_stall_workers(None), 1);
        assert_eq!(analysis_stall_workers(Some(2 * G)), 1, "no room: its own connection only");
        assert_eq!(analysis_stall_workers(Some(12 * G)), 1);
        assert_eq!(analysis_stall_workers(Some(14 * G)), 1);
        assert_eq!(analysis_stall_workers(Some(60 * G)), 1);
    }

    #[test]
    fn running_load_keeps_the_ram_floor() {
        const G: u64 = 1 << 30;
        // the trace-4 dip: 1.6 GB available with 4 workers -> retire one
        assert_eq!(adjust_workers(4, 4, Some(1_617 << 20)), -1);
        assert_eq!(adjust_workers(4, 4, Some(6 * G - 1)), -1);
        assert_eq!(adjust_workers(4, 4, Some(6 * G)), 0);
        // never below one worker
        assert_eq!(adjust_workers(1, 4, Some(G)), 0);
        // back up once one more worker still leaves the 8 GiB headroom
        assert_eq!(adjust_workers(3, 4, Some(12 * G)), 0);
        assert_eq!(adjust_workers(3, 4, Some(13 * G)), 1);
        assert_eq!(adjust_workers(4, 4, Some(40 * G)), 0);
        assert_eq!(adjust_workers(2, 4, None), 0);
        // the recorded trace-4 load (available RAM every 2 s with 4 workers, median 13.2 GB): only the 15 s dip
        // under 6 GiB retires a worker; the rest of the load keeps all 4
        let recorded_mb = [14_591u64, 12_241, 13_542, 12_752, 8_184, 7_519, 6_996, 6_747, 5_400, 4_826, 3_852, 1_617, 13_230];
        let retire: Vec<bool> = recorded_mb.iter().map(|mb| adjust_workers(4, 4, Some(mb << 20)) == -1).collect();
        assert_eq!(retire, [false, false, false, false, false, false, false, false, true, true, true, true, false]);
    }

    #[test]
    fn units_say_percent_of_what() {
        assert_eq!(display_unit("Throughput %", "VRAM Total Bandwidth"), "% of peak");
        assert_eq!(display_unit("Occupancy %", "Pixel Shader Warps"), "% of warp slots");
        assert_eq!(display_unit("Occupancy %", "CS Register Allocation (Sync)"), "% of register file");
        assert_eq!(display_unit("Ratio %", "L1TEX Hit-Rate"), "% hits");
        assert_eq!(display_unit("Coherence", "Active Threads Per Warp"), "% of 32 threads");
        assert_eq!(display_unit("GB/s", "VRAM Total Bandwidth"), "GB/s");
        assert_eq!(display_unit("Avg Warps", "Stalled on Wait"), "warps/SM");
        assert!(zero_is_no_data("L1TEX Hit-Rate", "l1tex__t_sector_hit_rate.pct"));
        assert!(!zero_is_no_data("SM Shared Bank Conflict Ratio for Reads", "l1tex__average_data_bank_conflicts_per_request_mem_shared_op_ld.ratio"));
        assert!(!zero_is_no_data("VRAM Total Bandwidth", "dram__sectors.avg.pct_of_peak_sustained_elapsed"));
    }

    #[test]
    fn home_groups_by_rule() {
        let cases = [
            ("VRAM Total Bandwidth", "dram__sectors.avg.pct_of_peak_sustained_elapsed", "mem_vram"),
            ("Stalled on Wait", "GPUTrace.PCSampler.tpc__warps_issue_stalled_wait.avg.per_cycle_elapsed", "st_cycles"),
            ("SM FMA Pipe Throughput", "sm__inst_executed_pipe_fma_realtime.avg.pct_of_peak_sustained_elapsed", "cp_pipes"),
            ("L1TEX Hit-Rate", "l1tex__t_sector_hit_rate.pct", "ca_l1_hit"),
            ("TSL1 Hit-Rate", "l1tex__average_texin_tsl1_hit_rate_realtime.pct", "ca_tex"),
            ("VidL2 Bandwidth from PE", "lts__t_sectors_srcunit_pe_realtime.avg.pct_of_peak_sustained_elapsed", "mem_l2_src"),
            ("VidL2 Misses from L1TEX", "lts__t_sectors_srcunit_tex_lookup_miss_realtime.avg.pct_of_peak_sustained_elapsed", "mem_l2"),
            ("SysL2-to-XBAR Active", "syslts__syslts2xbar_cycles_active.avg.pct_of_peak_sustained_elapsed", "mem_links"),
            ("Draw Started", "fe__draw_count.sum", "gx_geometry"),
            ("Pixel Warps", "tpc__warps_active_shader_ps_realtime.avg.per_cycle_elapsed", "oc_stage"),
            ("Pixel Shader Warps", "GPUTrace.PCSampler.tpc__warps_active_shader_pixel.avg.per_cycle_elapsed", "oc_shader_type"),
            ("gather_far_0xfaa5e3917b3fc3e4", "GPUTrace.PCSampler.tpc__warps_active_shader_node_device-0-shader-20.avg.per_cycle_elapsed", "oc_shaders"),
            ("GPC Frequency", "gpc__cycles_elapsed.avg.per_second", "sy_clocks"),
            ("Something new", "xyz__foo.sum", "other"),
        ];
        for (n, f, want) in cases {
            assert_eq!(home_group(n, f), want, "{n}");
            assert!(group_def(want).is_some(), "{want}");
        }
        // every group belongs to a view
        for gd in GROUPS {
            assert!(VIEWS.iter().any(|v| v.id == gd.view), "{}", gd.id);
        }
    }

    #[test]
    fn metric_lanes_trailer() {
        let b = pack_metric_lanes(1, 2, 0.0, 10.0, &[0.0; 6], &[(0.0, 5.0), (7.0, 20.0)]);
        let base = crate::CATEGORY_ENVELOPE_HEADER_BYTES + 2 * 12;
        assert_eq!(b.len(), base + 4 + 2 * 16);
        assert_eq!(u32::from_le_bytes(b[base..base + 4].try_into().unwrap()), 2);
        assert_eq!(f64::from_le_bytes(b[base + 20..base + 28].try_into().unwrap()), 7.0);
    }
}
