//! Feature 3: per-pass SM breakdown (pipes, stalls, memory, divergence, occupancy).
//! See docs/FEATURE3_PASS_BREAKDOWN.md. Mirrored by hand in `src/api/types.ts`.

use serde::{Deserialize, Serialize};

use crate::{MetricKey, Stats};

// ------------------------------------------------------------------------------------------------
// Breakdown metric set
// ------------------------------------------------------------------------------------------------

/// One breakdown metric: its display name in the GPU Trace metric catalog and its UI group
/// (one of [`BREAKDOWN_GROUPS`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakdownMetric {
    pub name: &'static str,
    pub group: &'static str,
    /// A ratio of two counters (threads per warp, hit rate, cycles per request). Nsight reports such a
    /// ratio as 0 when its denominator is 0 (no warps launched, no instructions, no requests in the
    /// range), so a 0 means "nothing to measure" and is stored as no value (actions) / skipped (series)
    /// rather than averaged in. A genuine 0% hit rate is indistinguishable and is dropped too.
    pub ratio: bool,
    /// Sub-metric read (0 for all but the counts, e.g. 1 = "(Total)").
    pub sub_index: u32,
    /// A count over the range (a "(Total)" sub-metric): summed over actions / samples, never averaged.
    pub count: bool,
}

/// Group ids of [`BREAKDOWN_METRICS`] shown as UI sections, in display order. [`CLOCK_GROUP`] is read
/// for unit conversion only and has no section.
pub const BREAKDOWN_GROUPS: &[&str] = &["pipes", "stalls", "divergence", "memory", "occupancy"];

/// Group of the SM clock metric ([`CLOCK_METRIC`]): imported per action by the analyze job to turn the
/// stall metrics into cycles, never shown as a breakdown section.
pub const CLOCK_GROUP: &str = "clock";

/// SM clock: catalog metric "GPC Frequency", sub-metric 0 = `gpc__cycles_elapsed.avg.per_second`. Its
/// values are **cycles per µs** (i.e. MHz; ≈ 2059 on an RTX 5090 locked to base): Nsight's "per_second"
/// rates in the GPU Trace catalog are scaled per µs (12,520 cycles in a 6.086 µs PM sample = 2057).
pub const CLOCK_METRIC: &str = "GPC Frequency";

/// The PM stall state "Selected": the warp issued an instruction that cycle. Not a stall; shown as
/// "Issuing", apart from the stall reasons.
pub const ISSUING_METRIC: &str = "Stalled on Selected";

/// The PM stall state "Not Selected": eligible, but another warp was picked. Not a latency stall.
pub const NOT_SELECTED_METRIC: &str = "Stalled on Not Selected";

/// Maximum resident warps per SM (Ampere GA10x / Ada / Blackwell GB20x consumer parts: 48).
pub const MAX_WARPS_PER_SM: f64 = 48.0;

const fn bm(name: &'static str, group: &'static str) -> BreakdownMetric {
    BreakdownMetric { name, group, ratio: false, sub_index: 0, count: false }
}

const fn ratio(name: &'static str, group: &'static str) -> BreakdownMetric {
    BreakdownMetric { name, group, ratio: true, sub_index: 0, count: false }
}

/// The "(Total)" count sub-metric (index `sub`) of a catalog entry.
const fn total(name: &'static str, group: &'static str, sub: u32) -> BreakdownMetric {
    BreakdownMetric { name, group, ratio: false, sub_index: sub, count: true }
}

/// True for a count breakdown metric (see [`BreakdownMetric::count`]).
pub fn is_count_metric(name: &str) -> bool {
    breakdown_metric(name).is_some_and(|m| m.count)
}

/// The breakdown metric with this name.
pub fn breakdown_metric(name: &str) -> Option<&'static BreakdownMetric> {
    BREAKDOWN_METRICS.iter().find(|m| m.name == name)
}

/// True for a ratio breakdown metric (see [`BreakdownMetric::ratio`]): its 0 values mean "no data".
pub fn is_ratio_metric(name: &str) -> bool {
    breakdown_metric(name).is_some_and(|m| m.ratio)
}

/// Metrics the analyze job reads per action (and as series inside the analysis window). Names as in the
/// Top-Level Triage catalog; each resolves to the first sub-metric of the matching catalog entry
/// (preferring the `Top_Level_Triage.` / `GPUTrace.` variant when a name repeats). Missing names are
/// skipped (older architectures have fewer metrics; Thor GB10B has its own names: `THOR_ONLY_METRICS`).
pub const BREAKDOWN_METRICS: &[BreakdownMetric] = &[
    // pipes: % of peak sustained issue rate
    bm("SM Issue Stage Throughput", "pipes"),
    bm("SM ALU Pipe Throughput", "pipes"),
    bm("SM FMA Pipe Throughput", "pipes"),
    bm("SM FMAHeavy Pipe Throughput", "pipes"),
    bm("SM XU Pipe Throughput", "pipes"),
    bm("SM Uniform Pipe Active", "pipes"),
    bm("SM ALU 64-bit Pipe Throughput", "pipes"),
    bm("SM Tensor Pipe Active", "pipes"),
    bm("SM Throughput", "pipes"),
    // pipes: counted busy cycles of FMA / FMAHeavy (sm__pipe_*_cycles_active), lane efficiency per pipe
    // (active predicated-on threads per instruction of that pipe, of 32), tensor instruction counts
    bm("SM FMA Pipe Active", "pipes"),
    bm("SM FMAHeavy Pipe Active", "pipes"),
    ratio("Active Threads Per ALU Instruction", "pipes"),
    ratio("Active Threads Per ALU 64-bit Instruction", "pipes"),
    ratio("Active Threads Per FMA Instruction", "pipes"),
    ratio("Active Threads Per FMA Heavy Instruction", "pipes"),
    ratio("Active Threads Per XU Instruction", "pipes"),
    total("SM Tensor Instructions with FP16 Output", "pipes", 1),
    total("SM Tensor Instructions with Integer Output", "pipes", 1),
    // stalls: average warps per SM in this state per cycle (sub-metric 0 =
    // `GPUTrace.PCSampler.tpc__warps_issue_stalled_<x>.avg.per_cycle_elapsed`). Stored as read; reported
    // as stall cycles = value × SM cycles elapsed × SM count (see `StallScale`). The 19 states sum to the
    // resident warps per SM.
    bm("Stalled on Long Scoreboard", "stalls"),
    bm("Stalled on Short Scoreboard", "stalls"),
    bm("Stalled on Wait", "stalls"),
    bm("Stalled on Math Pipe Throttle", "stalls"),
    bm("Stalled on MIO Throttle", "stalls"),
    bm("Stalled on LG Throttle", "stalls"),
    bm("Stalled on Tex Throttle", "stalls"),
    bm("Stalled on Branch Resolving", "stalls"),
    bm("Stalled on Barrier", "stalls"),
    bm("Stalled on Membar", "stalls"),
    bm("Stalled on No Instructions", "stalls"),
    bm("Stalled on Dispatch Stall", "stalls"),
    bm("Stalled on Drain", "stalls"),
    bm("Stalled on Sleeping", "stalls"),
    bm("Stalled on Selected", "stalls"),
    bm("Stalled on Not Selected", "stalls"),
    bm("Stalled on Misc", "stalls"),
    bm("Stalled on Long Scoreboard (RTCore)", "stalls"),
    bm("Stalled on MIO Throttle (RTCore)", "stalls"),
    // divergence: threads per warp, out of 32. Active / predicated-on are averaged per executed warp
    // instruction; "launched" is (threads launched) / (warps launched) over every stage (VTG + pixel +
    // compute), so it is not comparable with them. Its pixel-thread counters can miss most of a pass's
    // fragment threads (OIT `InterlockColor`: 231k pixel threads counted for 354k pixel warps, the rest
    // reported as "Threads Launched Masked Off"): Nsight's own value is then far below the active count.
    ratio("Active Threads Per Warp", "divergence"),
    ratio("Predicated-On Active Threads Per Warp", "divergence"),
    ratio("Threads Launched Per Warp", "divergence"),
    // memory
    bm("L1TEX Throughput", "memory"),
    bm("L1TEX LSU Data-Stage Throughput", "memory"),
    bm("L1TEX Texture Data-Stage Throughput", "memory"),
    ratio("L1TEX Hit-Rate", "memory"),
    bm("VidL2 Throughput", "memory"),
    ratio("VidL2 Sector Hit-Rate", "memory"),
    bm("VRAM Total Bandwidth", "memory"),
    bm("SM Bandwidth to Global Memory", "memory"),
    bm("SM Bandwidth to Local Memory", "memory"),
    bm("L1TEX Shared Memory Bandwidth", "memory"),
    bm("SM Bandwidth to Texture Memory", "memory"),
    bm("SM Bandwidth to Surface Memory", "memory"),
    ratio("SM Inst. Latency per Local/Global Read", "memory"),
    ratio("SM Inst. Latency per Texture/Surface Read", "memory"),
    // memory, Thor GB10B (integrated GPU): one L2 ("L2", not VidL2 / SysL2) and no VRAM; DRAM is the SoC's
    // LPDDR5X behind the memory controller, whose throughput is split by source (GPU, CPU, SoC peripherals),
    // % of the controller's peak
    bm("L2 Throughput", "memory"),
    ratio("L2 Sector Hit-Rate", "memory"),
    ratio("L2 Hit-Rate for L1TEX", "memory"),
    bm("L2 Total from L1TEX", "memory"),
    bm("GPU Reads", "memory"),
    bm("GPU Writes", "memory"),
    // occupancy
    bm("Vertex/Tess/Geometry Warps", "occupancy"),
    bm("Pixel Warps", "occupancy"),
    bm("Sync CS SM Warps", "occupancy"),
    bm("Unallocated Warps in Active SMs", "occupancy"),
    bm("Pixel Register Allocation", "occupancy"),
    bm("VTG Register Allocation", "occupancy"),
    bm("CS Register Allocation (Sync)", "occupancy"),
    bm("Shared Mem CLQ0 Allocated", "occupancy"),
    bm("Active Thread Groups in SM (sync)", "occupancy"),
    // occupancy, Thor GB10B: compute warps of both queues, and the share of cycles a compute warp launch waited
    // for registers (no register / shared memory allocation metrics)
    bm("CS SM Warp Occupancy", "occupancy"),
    bm("CS Warp Can't Launch - Register Limited", "occupancy"),
    // clock (no UI section): SM clock in cycles per µs, to convert stall warps into cycles
    bm(CLOCK_METRIC, CLOCK_GROUP),
];

/// Breakdown metrics only Thor GB10B's catalog has: a trace of another GPU lacks them without a warning.
pub const THOR_ONLY_METRICS: &[&str] = &[
    "L2 Throughput",
    "L2 Sector Hit-Rate",
    "L2 Hit-Rate for L1TEX",
    "L2 Total from L1TEX",
    "GPU Reads",
    "GPU Writes",
    "CS SM Warp Occupancy",
    "CS Warp Can't Launch - Register Limited",
];

// ------------------------------------------------------------------------------------------------
// Stall cycles
// ------------------------------------------------------------------------------------------------

/// SM count of an NVIDIA GPU by its name (trace meta `gpu_name`, e.g. "NVIDIA GeForce RTX 5090").
/// The trace does not record it, so this is a lookup table of known parts; `None` for anything else
/// (stall cycles are then reported per SM). The most specific name wins ("4080 SUPER" before "4080").
pub fn sm_count_for_gpu(name: &str) -> Option<u32> {
    // (name fragment, SMs), most specific first within a family
    const TABLE: &[(&str, u32)] = &[
        ("RTX PRO 6000 BLACKWELL", 188),
        ("RTX 6000 ADA", 142),
        ("RTX 5090", 170),
        ("RTX 5080", 84),
        ("RTX 5070 TI", 70),
        ("RTX 5070", 48),
        ("RTX 5060 TI", 36),
        ("RTX 5060", 30),
        ("RTX 4090", 128),
        ("RTX 4080 SUPER", 80),
        ("RTX 4080", 76),
        ("RTX 4070 TI SUPER", 66),
        ("RTX 4070 TI", 60),
        ("RTX 4070 SUPER", 56),
        ("RTX 4070", 46),
        ("RTX 4060 TI", 34),
        ("RTX 4060", 24),
        ("RTX 3090 TI", 84),
        ("RTX 3090", 82),
        ("RTX 3080 TI", 80),
        ("RTX 3080", 68),
        ("RTX 3070 TI", 48),
        ("RTX 3070", 46),
        // Jetson AGX Thor (Vulkan "NVIDIA Thor"): 20 SMs (CUDA multiProcessorCount, L4T R39.2)
        ("THOR", 20),
    ];
    // normalise: upper case, single spaces, so "GeForce RTX 4080 Super" and "RTX  4080 SUPER" match
    let n = name.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_uppercase();
    // a fragment must end at a word boundary ("RTX 5070" must not match "RTX 50700")
    let hit = |frag: &str| {
        n.match_indices(frag).any(|(i, _)| n[i + frag.len()..].chars().next().is_none_or(|c| !c.is_ascii_alphanumeric()))
    };
    // laptop parts share names with fewer SMs: unknown rather than wrong
    if n.contains("LAPTOP") || n.contains("MOBILE") || n.contains("MAX-Q") {
        return None;
    }
    TABLE.iter().find(|(frag, _)| hit(frag)).map(|&(_, sms)| sms)
}

/// Stall cycles of one action: `warps` (a PM stall metric: average warps per SM in that state per
/// cycle) × SM cycles elapsed (`dur_ns / 1000 × clock_mhz`) × `sms` (1 = per SM). Each stalled warp
/// counts once per cycle (warp-cycles).
pub fn stall_cycles(warps: f64, dur_ns: f64, clock_mhz: f64, sms: f64) -> f64 {
    warps * dur_ns / 1000.0 * clock_mhz * sms
}

/// Unit of stall counts with a known SM count: warp-cycles over the whole GPU.
pub const UNIT_CYCLES: &str = "cycles";
/// Unit of stall counts when the GPU's SM count is unknown: warp-cycles of one (average) SM.
pub const UNIT_CYCLES_PER_SM: &str = "cycles per SM";
/// Timeline rate unit with a known SM count: GPU-wide stall cycles per µs.
pub const UNIT_CYCLES_PER_US: &str = "cycles/µs";
/// Timeline rate unit when the SM count is unknown.
pub const UNIT_CYCLES_PER_US_PER_SM: &str = "cycles/µs per SM";
/// Fallback unit (trace analysed before the clock was imported): Nsight's average warps per SM.
pub const UNIT_WARPS: &str = "warps";

/// How a trace's PM stall metrics (average warps per SM) are turned into cycle counts.
/// `get_stall_scale`, and `PassBreakdown::stall_scale`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StallScale {
    /// SMs of the GPU ([`sm_count_for_gpu`] of the trace's GPU name); `None` = unknown GPU: counts are
    /// per SM.
    pub sm_count: Option<u32>,
    /// Median SM clock over the trace's analysed actions, MHz (= cycles per µs) from [`CLOCK_METRIC`];
    /// `None` = the clock was not imported (analysed before it existed: re-run the analysis): stall
    /// values stay in warps.
    pub clock_mhz: Option<f64>,
    /// Unit of stall counts in `get_pass_breakdown`: "cycles", "cycles per SM", or "warps" (no clock).
    pub cycle_unit: String,
    /// Unit of the timeline's "stalls" lanes: "cycles/µs", "cycles/µs per SM", or "warps" (no clock).
    pub rate_unit: String,
    /// Timeline lane value = PM warps × `rate_factor` (= clock × SMs; 1 without a clock).
    pub rate_factor: f64,
}

impl Default for StallScale {
    /// No clock, unknown GPU: warps.
    fn default() -> Self {
        Self::new(None, None)
    }
}

impl StallScale {
    pub fn new(sm_count: Option<u32>, clock_mhz: Option<f64>) -> Self {
        let clock_mhz = clock_mhz.filter(|c| c.is_finite() && *c > 0.0);
        let sm_count = sm_count.filter(|n| *n > 0);
        let (cycle_unit, rate_unit, rate_factor) = match (clock_mhz, sm_count) {
            (None, _) => (UNIT_WARPS, UNIT_WARPS, 1.0),
            (Some(c), Some(n)) => (UNIT_CYCLES, UNIT_CYCLES_PER_US, c * f64::from(n)),
            (Some(c), None) => (UNIT_CYCLES_PER_SM, UNIT_CYCLES_PER_US_PER_SM, c),
        };
        Self { sm_count, clock_mhz, cycle_unit: cycle_unit.into(), rate_unit: rate_unit.into(), rate_factor }
    }

    /// Scale of a trace from its GPU name and median clock.
    pub fn for_gpu(gpu_name: Option<&str>, clock_mhz: Option<f64>) -> Self {
        Self::new(gpu_name.and_then(sm_count_for_gpu), clock_mhz)
    }

    /// Stall metrics can be reported in cycles (the clock is known).
    pub fn has_cycles(&self) -> bool {
        self.clock_mhz.is_some()
    }

    /// SMs multiplied in (1 when unknown: per SM).
    pub fn sms(&self) -> f64 {
        f64::from(self.sm_count.unwrap_or(1))
    }
}

/// True for the 19 PM stall-state metrics (group "stalls").
pub fn is_stall_metric(name: &str) -> bool {
    breakdown_metric(name).is_some_and(|m| m.group == "stalls")
}

/// "SM Issue Stage Throughput": warp instructions issued, % of the issue peak (4 schedulers × 1 warp
/// instruction per cycle per SM). The shared limit of every math pipe.
pub const ISSUE_METRIC: &str = "SM Issue Stage Throughput";

/// One math pipe of the "Math pipes" view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PipeDef {
    pub label: &'static str,
    /// What runs on it.
    pub ops: &'static str,
    /// % of peak metric giving its busy cycles (instructions issued at its peak rate, or active cycles).
    pub metric: &'static str,
    /// "Pipe Active" metric: counted busy cycles (`PipeCycles::active_cycles`).
    pub active: Option<&'static str>,
    /// "Active Threads Per <pipe> Instruction" ratio (lanes used, of 32).
    pub lanes: Option<&'static str>,
    /// Exact instruction counts ("(Total)" sub-metrics): (label, metric).
    pub instructions: &'static [(&'static str, &'static str)],
}

/// The math pipes, in display order before sorting by cycles.
pub const MATH_PIPES: &[PipeDef] = &[
    PipeDef { label: "ALU", ops: "int / logic / compare / conversion", metric: "SM ALU Pipe Throughput", active: None, lanes: Some("Active Threads Per ALU Instruction"), instructions: &[] },
    PipeDef { label: "FMA", ops: "fp32 add / mul / fma", metric: "SM FMA Pipe Throughput", active: Some("SM FMA Pipe Active"), lanes: Some("Active Threads Per FMA Instruction"), instructions: &[] },
    PipeDef { label: "FMAHeavy", ops: "fp32 fma, int mul (heavy half of FMA)", metric: "SM FMAHeavy Pipe Throughput", active: Some("SM FMAHeavy Pipe Active"), lanes: Some("Active Threads Per FMA Heavy Instruction"), instructions: &[] },
    PipeDef { label: "XU", ops: "transcendentals / conversions", metric: "SM XU Pipe Throughput", active: None, lanes: Some("Active Threads Per XU Instruction"), instructions: &[] },
    PipeDef { label: "ALU 64-bit", ops: "fp64", metric: "SM ALU 64-bit Pipe Throughput", active: None, lanes: Some("Active Threads Per ALU 64-bit Instruction"), instructions: &[] },
    PipeDef { label: "Uniform", ops: "uniform datapath (warp-wide scalar ops)", metric: "SM Uniform Pipe Active", active: None, lanes: None, instructions: &[] },
    PipeDef {
        label: "Tensor",
        ops: "matrix multiply-accumulate",
        metric: "SM Tensor Pipe Active",
        active: None,
        lanes: None,
        instructions: &[("FP16-output instructions", "SM Tensor Instructions with FP16 Output"), ("integer-output instructions", "SM Tensor Instructions with Integer Output")],
    },
];

/// Shown with the math pipes: they run in parallel, so their cycles overlap and are never added.
pub const PIPES_NOTE: &str = "Pipes run in parallel (an instruction occupies a pipe for several cycles while the scheduler \
issues to others), so their cycles overlap and are never added; Issue is the shared limit.";

/// An exact instruction count shown with a pipe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionCount {
    pub label: String,
    pub metric: String,
    pub count: f64,
}

/// Issue row and math pipe rows from per-key values of one scope (a pass: medians across frames; a range:
/// totals): `busy(key)` = busy SM-cycles of a % of peak metric (and its per-frame stats), `value(key)` = a
/// ratio's mean or a count's total. Pipes with no busy and no active cycles are left out; the rest are
/// sorted by busy cycles, largest first. Never sums pipes.
pub fn pipe_rows(
    metrics: &[ResolvedMetric],
    elapsed: Option<f64>,
    busy: &dyn Fn(MetricKey) -> Option<(f64, Option<Stats>)>,
    value: &dyn Fn(MetricKey) -> Option<f64>,
) -> (Option<PipeCycles>, Vec<PipeCycles>) {
    let find = |name: &str| metrics.iter().find(|m| m.name == name);
    let pct = |c: f64| elapsed.filter(|e| *e > 0.0).map(|e| 100.0 * c / e);
    let issue = find(ISSUE_METRIC).and_then(|m| {
        busy(m.key).map(|(c, st)| PipeCycles {
            metric: m.name.clone(),
            label: "Issue".into(),
            kind: pipe_kind(&m.full_id).into(),
            busy_cycles: c,
            pct_of_elapsed: pct(c),
            stats: st,
            ops: "warp instructions issued (4 schedulers × 1 per cycle per SM)".into(),
            active_cycles: None,
            lanes: None,
            instructions: Vec::new(),
        })
    });
    let mut pipes: Vec<PipeCycles> = Vec::new();
    for d in MATH_PIPES {
        let Some(m) = find(d.metric) else { continue };
        let b = busy(m.key);
        let active = d.active.and_then(find).and_then(|a| busy(a.key)).map(|x| x.0);
        let c = b.as_ref().map_or(0.0, |x| x.0);
        if c <= 0.0 && active.is_none_or(|a| a <= 0.0) {
            continue;
        }
        let instructions = d
            .instructions
            .iter()
            .filter_map(|(label, metric)| {
                let m = find(metric)?;
                value(m.key).filter(|v| *v > 0.0).map(|count| InstructionCount { label: (*label).into(), metric: m.name.clone(), count })
            })
            .collect();
        pipes.push(PipeCycles {
            metric: m.name.clone(),
            label: d.label.into(),
            kind: pipe_kind(&m.full_id).into(),
            busy_cycles: c,
            pct_of_elapsed: pct(c),
            stats: b.and_then(|x| x.1),
            ops: d.ops.into(),
            active_cycles: active,
            lanes: d.lanes.and_then(find).and_then(|l| value(l.key)),
            instructions,
        });
    }
    pipes.sort_by(|a, b| b.busy_cycles.total_cmp(&a.busy_cycles));
    (issue, pipes)
}

/// `Stats` of some values as the store's SQL stats: `quantile_cont` (linear interpolation),
/// `stddev_pop`, cv = sd / mean (0 when the mean is 0). `None` when empty.
pub fn stats_of(mut v: Vec<f64>) -> Option<Stats> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    let q = |p: f64| {
        let pos = p * (n - 1) as f64;
        let lo = pos.floor() as usize;
        let hi = (lo + 1).min(n - 1);
        v[lo] + (v[hi] - v[lo]) * (pos - lo as f64)
    };
    let mean = v.iter().sum::<f64>() / n as f64;
    let sd = (v.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / n as f64).sqrt();
    Some(Stats {
        n: n.min(u32::MAX as usize) as u32,
        mean,
        median: q(0.5),
        p5: q(0.05),
        p95: q(0.95),
        min: v[0],
        max: v[n - 1],
        cv: if mean == 0.0 { 0.0 } else { sd / mean },
    })
}

/// "SM Throughput": the max over the SM sub-unit throughputs, not a sum of pipes. Shown as "busiest SM
/// unit at X% of peak", never turned into pipe cycles or added to them.
pub const SM_THROUGHPUT_METRIC: &str = "SM Throughput";

/// % of peak metrics turned into busy SM-cycles: Issue, every math pipe and its "Pipe Active" metric
/// ("SM Throughput", the lane ratios and the counts are not).
pub fn is_pipe_cycle_metric(name: &str) -> bool {
    name == ISSUE_METRIC || MATH_PIPES.iter().any(|d| d.metric == name || d.active == Some(name))
}

/// How a pipe metric's busy cycles were obtained, from its counter id: "active" for
/// `sm__pipe_*_cycles_active` (counted busy cycles: Tensor), "issued" for `sm__inst_executed_*`
/// (instructions issued, expressed at the pipe's peak issue rate: it assumes peak rate while busy).
pub fn pipe_kind(full_id: &str) -> &'static str {
    if full_id.contains("cycles_active") { "active" } else { "issued" }
}

/// Short label of a breakdown metric from its timeline lane ("ALU", "Long Scoreboard", "Issuing
/// (Selected)"), else the name.
pub fn metric_label(name: &str) -> String {
    CATEGORIES.iter().flat_map(|c| c.lanes.iter()).find(|l| l.metric == name).map_or_else(|| name.to_string(), |l| l.label.to_string())
}

/// Busy SM-cycles of one SM pipe (a pass: medians across frames; a range: totals).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipeCycles {
    /// Breakdown metric name, e.g. "SM ALU Pipe Throughput".
    pub metric: String,
    /// Short label, e.g. "ALU".
    pub label: String,
    /// "issued" (instructions issued at the pipe's peak rate) or "active" (counted busy cycles).
    pub kind: String,
    /// Busy SM-cycles (unit `StallScale::cycle_unit`): % of peak / 100 × elapsed SM-cycles. A pass: median
    /// across frames.
    pub busy_cycles: f64,
    /// `busy_cycles` / elapsed SM-cycles × 100 (= the pipe's % of peak over the same span).
    pub pct_of_elapsed: Option<f64>,
    /// A pass: busy cycles per frame across frames.
    pub stats: Option<Stats>,
    /// What runs on the pipe.
    #[serde(default)]
    pub ops: String,
    /// Counted busy SM-cycles from the pipe's "Pipe Active" metric (FMA, FMAHeavy), when the catalog has one.
    #[serde(default)]
    pub active_cycles: Option<f64>,
    /// Lanes used per instruction of this pipe ("Active Threads Per <pipe> Instruction", of 32).
    #[serde(default)]
    pub lanes: Option<f64>,
    /// Exact instruction counts (Tensor), non-zero only.
    #[serde(default)]
    pub instructions: Vec<InstructionCount>,
}

/// Cycles of one PM stall reason over a time range.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RangeStall {
    /// "Stalled on <reason>".
    pub metric: String,
    pub label: String,
    pub cycles: f64,
}

/// `get_range_stall_cycles`: SM cycles of all work in a time range, from the PM series (overlapping work
/// and idle time included), only over the part of the range where the stall series exist (inside the
/// analysis window): Σ over samples of value × overlap µs × clock at that sample × SMs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RangeCycles {
    pub t0_ns: f64,
    pub t1_ns: f64,
    /// Part of `[t0, t1)` covered by stall series samples (the analysed part).
    pub covered_ns: f64,
    /// Σ overlap × clock × SMs over the covered part; `None` without a clock.
    pub elapsed_sm_cycles: Option<f64>,
    /// Covered-time-weighted mean SM clock (MHz): the "GPC Frequency" series, else the trace median.
    pub clock_mhz: Option<f64>,
    /// "series" (GPC Frequency samples), "median" (trace median of per-action values) or "none".
    pub clock_source: String,
    pub sm_count: Option<u32>,
    /// Counts are per SM (unknown GPU).
    pub per_sm: bool,
    /// "cycles" | "cycles per SM" | "warps" (no clock: nothing is reported in cycles).
    pub cycle_unit: String,
    /// The 18 stall reasons other than Selected that have samples, largest first (zeros included).
    pub stalls: Vec<RangeStall>,
    /// "Stalled on Selected": cycles a warp issued an instruction.
    pub issuing_cycles: Option<f64>,
    /// Issue stage as busy SM-cycles: the shared limit of the math pipes.
    pub issue: Option<PipeCycles>,
    /// Math pipes as busy SM-cycles ([`pipe_rows`]: non-zero, largest first; never summed).
    pub pipes: Vec<PipeCycles>,
    /// "SM Throughput" over the covered part (overlap-weighted %): the busiest SM unit's % of peak.
    pub sm_throughput_pct: Option<f64>,
    /// Input values over the range not stored yet (Nsight's values over the range, fetched on demand): the block
    /// shows "…" until 0 (docs/ALL_METRICS.md "Nsight-exact values").
    #[serde(default)]
    pub pending: u32,
    /// The input lanes still pending (what the UI asks Nsight for).
    #[serde(default)]
    pub pending_lanes: Vec<crate::LaneSpec>,
}

/// One PM series sample for [`integrate_range`]: `(key, start ns, end ns, value)`.
pub type RangeSampleRow = (MetricKey, f64, f64, f64);

/// Integrate the PM series over `[t0, t1)` ([`RangeCycles`]). `metrics` = the trace's resolved
/// breakdown metrics (stall, pipe, SM Throughput and clock keys are taken from it); `fallback_clock` is
/// used for samples without a clock sample at the same start (`None` and no clock series: no cycles).
pub fn integrate_range(
    rows: &[RangeSampleRow],
    metrics: &[ResolvedMetric],
    fallback_clock: Option<f64>,
    sm_count: Option<u32>,
    t0: f64,
    t1: f64,
) -> RangeCycles {
    use std::collections::{HashMap, HashSet};
    let by_key: HashMap<MetricKey, &ResolvedMetric> = metrics.iter().map(|m| (m.key, m)).collect();
    let clock_key = metrics.iter().find(|m| m.group == CLOCK_GROUP).map(|m| m.key);
    let ov = |s: f64, e: f64| (e.min(t1) - s.max(t0)).max(0.0);
    // clock sample per start time (PM series share the sample timings)
    let clocks: HashMap<u64, f64> = rows
        .iter()
        .filter(|r| Some(r.0) == clock_key && r.3 > 0.0)
        .map(|r| (r.1.to_bits(), r.3))
        .collect();
    let scale = StallScale::new(sm_count, if clocks.is_empty() { fallback_clock } else { Some(1.0) });
    let sms = scale.sms();
    let clock_at = |s: f64| clocks.get(&s.to_bits()).copied().or(fallback_clock);
    // covered intervals: distinct sample ranges of any stall series
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let (mut covered, mut elapsed, mut clock_w) = (0.0, 0.0, 0.0);
    let mut stall: HashMap<MetricKey, f64> = HashMap::new();
    let mut pipe: HashMap<MetricKey, f64> = HashMap::new();
    // ratio: (Σ v·overlap, Σ overlap) without zeros; count: Σ v × overlap / sample length
    let mut ratio_acc: HashMap<MetricKey, (f64, f64)> = HashMap::new();
    let mut count_acc: HashMap<MetricKey, f64> = HashMap::new();
    let (mut thr_w, mut thr_t) = (0.0, 0.0);
    for &(key, s, e, v) in rows {
        let Some(m) = by_key.get(&key) else { continue };
        let o = ov(s, e);
        if o <= 0.0 {
            continue;
        }
        let clk = clock_at(s);
        let cyc = clk.map_or(0.0, |c| o / 1000.0 * c * sms);
        if m.group == "stalls" {
            if seen.insert((s.to_bits(), e.to_bits())) {
                covered += o;
                elapsed += cyc;
                clock_w += clk.unwrap_or(0.0) * o;
            }
            *stall.entry(key).or_insert(0.0) += v * cyc;
        } else if m.name == SM_THROUGHPUT_METRIC {
            thr_w += v * o;
            thr_t += o;
        } else if is_count_metric(&m.name) {
            if e > s {
                *count_acc.entry(key).or_insert(0.0) += v * o / (e - s);
            }
        } else if is_ratio_metric(&m.name) {
            if v != 0.0 {
                let a = ratio_acc.entry(key).or_insert((0.0, 0.0));
                a.0 += v * o;
                a.1 += o;
            }
        } else if is_pipe_cycle_metric(&m.name) {
            *pipe.entry(key).or_insert(0.0) += v / 100.0 * cyc;
        }
    }
    let has_clock = scale.has_cycles() && covered > 0.0;
    let elapsed_sm_cycles = has_clock.then_some(elapsed);
    let mut out = RangeCycles {
        t0_ns: t0,
        t1_ns: t1,
        covered_ns: covered,
        elapsed_sm_cycles,
        clock_mhz: (has_clock && covered > 0.0).then(|| clock_w / covered),
        clock_source: if !clocks.is_empty() { "series" } else if fallback_clock.is_some() { "median" } else { "none" }.into(),
        sm_count: scale.sm_count,
        per_sm: scale.sm_count.is_none(),
        cycle_unit: if has_clock { scale.cycle_unit.clone() } else { UNIT_WARPS.into() },
        sm_throughput_pct: (thr_t > 0.0).then(|| thr_w / thr_t),
        ..RangeCycles::default()
    };
    if has_clock {
        for m in metrics.iter().filter(|m| m.group == "stalls") {
            let Some(&c) = stall.get(&m.key) else { continue };
            if m.name == ISSUING_METRIC {
                out.issuing_cycles = Some(c);
            } else {
                out.stalls.push(RangeStall { metric: m.name.clone(), label: metric_label(&m.name), cycles: c });
            }
        }
        out.stalls.sort_by(|a, b| b.cycles.total_cmp(&a.cycles));
        let busy = |k: MetricKey| pipe.get(&k).map(|&c| (c, None));
        let value = |k: MetricKey| count_acc.get(&k).copied().or_else(|| ratio_acc.get(&k).filter(|a| a.1 > 0.0).map(|a| a.0 / a.1));
        let (issue, pipes) = pipe_rows(metrics, Some(elapsed), &busy, &value);
        out.issue = issue;
        out.pipes = pipes;
    }
    out
}

/// Shader-profiler stall type `short_name` of a PM stall metric (its "stalls" lane's `stall_type`, e.g.
/// "Stalled on Long Scoreboard" and "Stalled on Long Scoreboard (RTCore)" → "LGSB").
pub fn stall_type_of_metric(name: &str) -> Option<&'static str> {
    STALL_LANES.iter().find(|l| l.metric == name).and_then(|l| l.stall_type)
}

/// PM stall cycles per shader-profiler stall type (`StallType::index`): the cycles of every PM stall metric
/// whose lane maps to that type's `short_name` ([`stall_type_of_metric`]), summed (Long Scoreboard and
/// its RTCore variant both count as "LGSB"). Types without a PM counterpart are absent. `pm` = (PM metric
/// name, cycles).
pub fn pm_cycles_by_type<'a>(types: &[StallType], pm: impl IntoIterator<Item = (&'a str, f64)>) -> std::collections::HashMap<u32, f64> {
    let mut by_short: std::collections::HashMap<&'static str, f64> = std::collections::HashMap::new();
    for (name, c) in pm {
        if let Some(t) = stall_type_of_metric(name) {
            if c.is_finite() {
                *by_short.entry(t).or_insert(0.0) += c;
            }
        }
    }
    types.iter().filter_map(|t| by_short.get(t.short_name.as_str()).map(|&c| (t.index, c))).collect()
}

/// Estimated cycles of one (shader, reason): the reason's PM cycles over the scope × `samples` /
/// `type_samples` (that reason's profiler samples over every shader of the scope). `None` without PM
/// cycles for the reason or without samples of it.
pub fn est_stall_cycles(pm_type_cycles: Option<f64>, samples: u64, type_samples: u64) -> Option<f64> {
    let c = pm_type_cycles?;
    (type_samples > 0).then(|| c * samples as f64 / type_samples as f64)
}

/// Fill `StallReason::est_cycles` of every shader: [`est_stall_cycles`] with the reason's samples summed
/// over all `stalls` (the same scope as `by_type`, from [`pm_cycles_by_type`]). Reasons whose type has no
/// PM cycles get `None` (shown as a share of samples).
pub fn apply_est_cycles(stalls: &mut [ShaderStalls], by_type: &std::collections::HashMap<u32, f64>) {
    let mut type_samples: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
    for s in stalls.iter() {
        for r in &s.reasons {
            *type_samples.entry(r.type_index).or_insert(0) += r.samples;
        }
    }
    for s in stalls.iter_mut() {
        for r in &mut s.reasons {
            let total = type_samples.get(&r.type_index).copied().unwrap_or(0);
            r.est_cycles = est_stall_cycles(by_type.get(&r.type_index).copied(), r.samples, total);
        }
    }
}

/// A slice of a pass instance as fractions of its duration, clamped to `[0, 1]`: `None` when invalid or empty, or when
/// it is the whole instance (no slicing).
pub fn pass_slice((a, b): (f64, f64)) -> Option<(f64, f64)> {
    if !(a.is_finite() && b.is_finite()) {
        return None;
    }
    let (a, b) = (a.clamp(0.0, 1.0), b.clamp(0.0, 1.0));
    (b > a && (a > 0.0 || b < 1.0)).then_some((a, b))
}

/// One per-action value of a pass, as read from the store: `(frame, duration ns, action id, metric key,
/// value)`. Input of [`aggregate_pass_frames`].
pub type PassValueRow = (u32, f64, u32, MetricKey, f64);

/// Per-frame values of one pass ([`aggregate_pass_frames`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PassFrameValues {
    /// Per metric key, one value per frame holding a value (frame order).
    pub per_key: std::collections::HashMap<MetricKey, Vec<f64>>,
    /// With a clock: SM-cycles elapsed per frame (frame order) over the actions holding a stall value.
    pub elapsed: Option<Vec<f64>>,
    /// With a clock, per pipe key: busy SM-cycles per frame (frame order), Σ value / 100 × dur × clock × sms.
    pub pipe_cycles: std::collections::HashMap<MetricKey, Vec<f64>>,
}

/// Median of the pass's own per-action clock values (`clock` key, values > 0); `None` when none.
pub fn pass_clock(rows: &[PassValueRow], clock: MetricKey) -> Option<f64> {
    let mut v: Vec<f64> = rows.iter().filter(|r| r.3 == clock && r.4 > 0.0).map(|r| r.4).collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 })
}

/// Total PM stall cycles per stall metric key over the actions of `rows` accepted by `include` (the
/// stall-analysed ones, so the per-shader split covers the actions that have profiler samples): Σ
/// [`stall_cycles`]`(value, dur, clock, sms)` with each action's own clock, else the fallback `cycles.1`.
pub fn pm_stall_cycles(
    rows: &[PassValueRow],
    stall_keys: &std::collections::HashSet<MetricKey>,
    cycles: (MetricKey, f64),
    sms: f64,
    include: impl Fn(u32) -> bool,
) -> std::collections::HashMap<MetricKey, f64> {
    let clocks: U32Map<f64> = rows.iter().filter(|r| r.3 == cycles.0 && r.4 > 0.0).map(|r| (r.2, r.4)).collect();
    let mut out = std::collections::HashMap::new();
    for &(_, dur, action, key, v) in rows {
        if stall_keys.contains(&key) && include(action) {
            let clock = clocks.get(&action).copied().unwrap_or(cycles.1);
            *out.entry(key).or_insert(0.0) += stall_cycles(v, dur, clock, sms);
        }
    }
    out
}

/// The per-frame values behind `get_pass_breakdown` (and the MCP server's `pass_breakdown` / insight
/// checks, so both report the same numbers):
/// - every metric: per frame, the duration-weighted mean of the pass's action values (the plain mean when
///   every action has zero duration), as `pass_stats`;
/// - with `cycles = (clock key, fallback clock MHz)`, stall metrics (`stall_keys`) instead: per frame, the
///   sum of [`stall_cycles`]`(value, dur, clock, sms)` with each action's own clock value (the fallback
///   when it has none); and `elapsed` = per frame Σ dur × clock × sms over the actions holding a stall
///   value; and `pipe_cycles` = per frame, for `pipe_keys` (% of peak), Σ value / 100 × dur × clock × sms
///   (busy SM-cycles at the pipe's peak rate);
/// - `count_keys` (counts over the action, e.g. tensor instructions): per frame, the plain sum.
///
/// Keys outside `keys` (and the clock itself) yield no output.
pub fn aggregate_pass_frames(
    rows: &[PassValueRow],
    keys: &[MetricKey],
    stall_keys: &std::collections::HashSet<MetricKey>,
    pipe_keys: &std::collections::HashSet<MetricKey>,
    count_keys: &std::collections::HashSet<MetricKey>,
    cycles: Option<(MetricKey, f64)>,
    sms: f64,
) -> PassFrameValues {
    use std::collections::HashMap;
    // Hot loop over every (action, metric) row of the pass (27k for 500 frames × 55 metrics): keys and
    // frames map to dense slots, per-action maps use a multiplicative u32 hash (SipHash per row was ~6 ms).
    let clock_key = cycles.map(|c| c.0);
    let clocks: U32Map<f64> = match clock_key {
        Some(ck) => rows.iter().filter(|r| r.3 == ck && r.4 > 0.0).map(|r| (r.2, r.4)).collect(),
        None => U32Map::default(),
    };
    let sm_cycles = |action: u32, dur: f64| -> f64 {
        let clock = clocks.get(&action).copied().or(cycles.map(|c| c.1)).unwrap_or(0.0);
        stall_cycles(1.0, dur, clock, sms)
    };
    let mut slot_keys: Vec<MetricKey> = Vec::new();
    for k in keys {
        if Some(*k) != clock_key && !slot_keys.contains(k) {
            slot_keys.push(*k);
        }
    }
    let lut = KeySlots::new(&slot_keys);
    let nk = slot_keys.len();
    let is_stall: Vec<bool> = slot_keys.iter().map(|k| cycles.is_some() && stall_keys.contains(k)).collect();
    let is_pipe: Vec<bool> = slot_keys.iter().map(|k| cycles.is_some() && pipe_keys.contains(k)).collect();
    let is_count: Vec<bool> = slot_keys.iter().map(|k| count_keys.contains(k)).collect();
    let (fmin, fmax) = rows.iter().fold((u32::MAX, 0u32), |(lo, hi), r| (lo.min(r.0), hi.max(r.0)));
    let nf = if rows.is_empty() { 0 } else { (fmax - fmin) as usize + 1 };
    // (frame slot × key slot) → (Σ v·dur, Σ dur, Σ v, n, Σ v·cycles)
    let mut acc: Vec<(f64, f64, f64, u32, f64)> = vec![(0.0, 0.0, 0.0, 0, 0.0); nf * nk];
    // action holding a stall value → (frame, SM-cycles)
    let mut stalled: U32Map<(u32, f64)> = U32Map::default();
    for &(frame, dur, action, key, v) in rows {
        let Some(k) = lut.get(key) else { continue };
        let c = if cycles.is_some() { sm_cycles(action, dur) } else { 0.0 };
        if is_stall[k] {
            stalled.entry(action).or_insert((frame, c));
        }
        let e = &mut acc[(frame - fmin) as usize * nk + k];
        e.0 += v * dur;
        e.1 += dur;
        e.2 += v;
        e.3 += 1;
        e.4 += v * c;
    }
    let mut per_key: HashMap<MetricKey, Vec<f64>> = HashMap::new();
    let mut pipe_cycles: HashMap<MetricKey, Vec<f64>> = HashMap::new();
    for k in 0..nk {
        let mut vals: Vec<f64> = Vec::new();
        let mut pipe: Vec<f64> = Vec::new();
        for f in 0..nf {
            let (sw, sd, s, n, sc) = acc[f * nk + k];
            if n == 0 {
                continue;
            }
            if is_pipe[k] {
                pipe.push(sc / 100.0);
            }
            vals.push(if is_stall[k] {
                sc
            } else if is_count[k] {
                s
            } else if sd > 0.0 {
                sw / sd
            } else {
                s / f64::from(n)
            });
        }
        if !vals.is_empty() {
            per_key.insert(slot_keys[k], vals);
        }
        if !pipe.is_empty() {
            pipe_cycles.insert(slot_keys[k], pipe);
        }
    }
    let elapsed = cycles.map(|_| {
        let mut by_frame = vec![(false, 0.0f64); nf];
        for (frame, c) in stalled.into_values() {
            let e = &mut by_frame[(frame - fmin) as usize];
            e.0 = true;
            e.1 += c;
        }
        by_frame.into_iter().filter(|x| x.0).map(|x| x.1).collect()
    });
    PassFrameValues { per_key, elapsed, pipe_cycles }
}

/// u32 keys (action ids) hashed by one multiplication instead of SipHash.
#[derive(Default, Clone, Copy)]
struct U32Hasher(u64);

impl std::hash::Hasher for U32Hasher {
    fn finish(&self) -> u64 {
        self.0.wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 << 8) | u64::from(b);
        }
    }
    fn write_u32(&mut self, n: u32) {
        self.0 = u64::from(n);
    }
}

type U32Map<V> = std::collections::HashMap<u32, V, std::hash::BuildHasherDefault<U32Hasher>>;

/// Metric key → dense slot, by metric index (a short list of sub-indices per index).
struct KeySlots(Vec<Vec<(u32, usize)>>);

impl KeySlots {
    fn new(keys: &[MetricKey]) -> Self {
        let n = keys.iter().map(|k| k.metric_index as usize + 1).max().unwrap_or(0);
        let mut v: Vec<Vec<(u32, usize)>> = vec![Vec::new(); n];
        for (i, k) in keys.iter().enumerate() {
            v[k.metric_index as usize].push((k.sub_index, i));
        }
        Self(v)
    }
    fn get(&self, k: MetricKey) -> Option<usize> {
        self.0.get(k.metric_index as usize)?.iter().find(|x| x.0 == k.sub_index).map(|x| x.1)
    }
}

/// A breakdown metric resolved against one trace's catalog (stored by the analyze job).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedMetric {
    /// `BreakdownMetric::name`.
    pub name: String,
    pub group: String,
    /// Sub-metric name from the catalog, used as the unit ("Throughput %", "Avg Warps", "Threads/Warp",
    /// "Cycles", "Bytes/SM", "Occupancy %", "Ratio %").
    pub unit: String,
    pub key: MetricKey,
    /// Counter id actually used, e.g. "Top_Level_Triage.tpc__warps_inactive_sm_active_realtime…".
    pub full_id: String,
}

impl ResolvedMetric {
    /// A ratio metric: its 0 values mean "no data" (see [`BreakdownMetric::ratio`]).
    pub fn is_ratio(&self) -> bool {
        is_ratio_metric(&self.name)
    }
}

// ------------------------------------------------------------------------------------------------
// Timeline categories
// ------------------------------------------------------------------------------------------------

/// One lane of a timeline category.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneDef {
    /// Breakdown metric name (`BreakdownMetric::name`). Lanes whose metric the trace lacks are all NaN.
    pub metric: &'static str,
    /// Short lane label.
    pub label: &'static str,
    /// Display unit: "%", "warps", "threads", "cycles", "bytes". The "stalls" lanes say "warps" (the
    /// stored PM value); `get_category_lanes` scales them by `StallScale::rate_factor`, so their display
    /// unit is the trace's `StallScale::rate_unit` ("cycles/µs", "cycles/µs per SM", or "warps").
    pub unit: &'static str,
    /// Natural scale maximum (100 for percentages, 48 warps per SM, 32 threads per warp); `None` = auto.
    pub max_value: Option<f64>,
    /// Colour hint, CSS hex.
    pub color: &'static str,
    /// Shader-profiler stall type `short_name` this lane corresponds to (use that type's colour from
    /// `get_stall_types` when present).
    pub stall_type: Option<&'static str>,
    /// Lanes with the same stack id are drawn stacked (e.g. "warps", "bandwidth", "stalls").
    pub stack: Option<&'static str>,
}

/// A collapsible group of timeline lanes. Ids: "pipes", "stalls", "shaders", "stallSamples", "memory",
/// "divergence", "occupancy".
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryDef {
    pub id: &'static str,
    pub label: &'static str,
    /// Breakdown group the lanes come from (`None` for "stallSamples").
    pub group: Option<&'static str>,
    /// Metric lanes, in `get_category_lanes` lane order.
    pub lanes: &'static [LaneDef],
    /// True for "stallSamples": one lane per shader-profiler stall type of the trace (`get_stall_types`
    /// order, % of the action's samples); `lanes` is empty.
    pub lanes_from_stall_types: bool,
    /// True for "shaders" ("Shaders in flight"): one lane per shader resident in the requested range (% of
    /// the GPU's warp slots, stacked, not normalised); `get_category_lanes` appends the lanes' shader
    /// indices (`pack_shader_envelope`); the shader list is `get_occupancy_shaders`. `lanes` is empty.
    #[serde(default)]
    pub lanes_from_shaders: bool,
}

const fn lane(
    metric: &'static str,
    label: &'static str,
    unit: &'static str,
    max_value: Option<f64>,
    color: &'static str,
    stall_type: Option<&'static str>,
    stack: Option<&'static str>,
) -> LaneDef {
    LaneDef { metric, label, unit, max_value, color, stall_type, stack }
}

const PCT: Option<f64> = Some(100.0);
const WARPS: Option<f64> = Some(48.0);

const PIPE_LANES: &[LaneDef] = &[
    lane("SM Issue Stage Throughput", "Issue", "%", PCT, "#9e9e9e", None, None),
    lane("SM ALU Pipe Throughput", "ALU", "%", PCT, "#4e79a7", None, None),
    lane("SM FMA Pipe Throughput", "FMA", "%", PCT, "#f28e2b", None, None),
    lane("SM FMAHeavy Pipe Throughput", "FMAHeavy", "%", PCT, "#e15759", None, None),
    lane("SM XU Pipe Throughput", "XU", "%", PCT, "#76b7b2", None, None),
    lane("SM Uniform Pipe Active", "Uniform", "%", PCT, "#59a14f", None, None),
    lane("SM ALU 64-bit Pipe Throughput", "ALU64", "%", PCT, "#edc948", None, None),
    lane("SM Tensor Pipe Active", "Tensor", "%", PCT, "#b07aa1", None, None),
];

const STALL_LANES: &[LaneDef] = &[
    lane("Stalled on Long Scoreboard", "Long Scoreboard", "warps", WARPS, "#ff7f1c", Some("LGSB"), Some("stalls")),
    lane("Stalled on Short Scoreboard", "Short Scoreboard", "warps", WARPS, "#c76730", Some("SHRTSB"), Some("stalls")),
    lane("Stalled on Wait", "Wait", "warps", WARPS, "#408ac6", Some("WAIT"), Some("stalls")),
    lane("Stalled on Math Pipe Throttle", "Math Throttle", "warps", WARPS, "#a153ac", Some("MATHTH"), Some("stalls")),
    lane("Stalled on MIO Throttle", "MIO Throttle", "warps", WARPS, "#cf6f38", Some("MIOT"), Some("stalls")),
    lane("Stalled on LG Throttle", "LG Throttle", "warps", WARPS, "#ff923e", Some("LGTHR"), Some("stalls")),
    lane("Stalled on Tex Throttle", "Tex Throttle", "warps", WARPS, "#ff892d", Some("TEXTHR"), Some("stalls")),
    lane("Stalled on Branch Resolving", "Branch Resolving", "warps", WARPS, "#3983bf", Some("BRANCH"), Some("stalls")),
    lane("Stalled on Barrier", "Barrier", "warps", WARPS, "#3273a8", Some("THDBAR"), Some("stalls")),
    lane("Stalled on Membar", "Membar", "warps", WARPS, "#ff750b", Some("MEMBAR"), Some("stalls")),
    lane("Stalled on No Instructions", "No Instructions", "warps", WARPS, "#4c91c9", Some("NOINST"), Some("stalls")),
    lane("Stalled on Dispatch Stall", "Dispatch", "warps", WARPS, "#5798cd", Some("DISPCH"), Some("stalls")),
    lane("Stalled on Drain", "Drain", "warps", WARPS, "#f96d00", Some("DRAIN"), Some("stalls")),
    lane("Stalled on Sleeping", "Sleeping", "warps", WARPS, "#367bb3", Some("SLEEP"), Some("stalls")),
    lane("Stalled on Selected", "Issuing (Selected)", "warps", WARPS, "#4cad49", Some("SELECT"), Some("stalls")),
    lane("Stalled on Not Selected", "Not Selected", "warps", WARPS, "#55b652", Some("NOTSEL"), Some("stalls")),
    lane("Stalled on Misc", "Misc", "warps", WARPS, "#999999", Some("MISC"), Some("stalls")),
    lane("Stalled on Long Scoreboard (RTCore)", "Long Scoreboard (RT)", "warps", WARPS, "#ffa060", Some("LGSB"), Some("stalls")),
    lane("Stalled on MIO Throttle (RTCore)", "MIO Throttle (RT)", "warps", WARPS, "#e09060", Some("MIOT"), Some("stalls")),
];

const MEMORY_LANES: &[LaneDef] = &[
    lane("L1TEX Throughput", "L1TEX", "%", PCT, "#4e79a7", None, None),
    lane("VidL2 Throughput", "L2", "%", PCT, "#f28e2b", None, None),
    lane("VRAM Total Bandwidth", "VRAM", "%", PCT, "#e15759", None, None),
    lane("L1TEX LSU Data-Stage Throughput", "L1TEX LSU", "%", PCT, "#76b7b2", None, None),
    lane("L1TEX Texture Data-Stage Throughput", "L1TEX Tex", "%", PCT, "#59a14f", None, None),
    lane("L1TEX Hit-Rate", "L1 hit rate", "%", PCT, "#edc948", None, None),
    lane("VidL2 Sector Hit-Rate", "L2 hit rate", "%", PCT, "#b07aa1", None, None),
    lane("SM Bandwidth to Global Memory", "Global", "%", PCT, "#4e79a7", None, Some("bandwidth")),
    lane("SM Bandwidth to Local Memory", "Local", "%", PCT, "#e15759", None, Some("bandwidth")),
    lane("L1TEX Shared Memory Bandwidth", "Shared", "%", PCT, "#59a14f", None, Some("bandwidth")),
    lane("SM Bandwidth to Texture Memory", "Texture", "%", PCT, "#f28e2b", None, Some("bandwidth")),
    lane("SM Bandwidth to Surface Memory", "Surface", "%", PCT, "#b07aa1", None, Some("bandwidth")),
];

const DIVERGENCE_LANES: &[LaneDef] = &[
    lane("Active Threads Per Warp", "Active threads", "threads", Some(32.0), "#4e79a7", None, None),
    lane("Predicated-On Active Threads Per Warp", "Predicated-on threads", "threads", Some(32.0), "#f28e2b", None, None),
    lane("Threads Launched Per Warp", "Launch packing (all stages)", "threads", Some(32.0), "#9e9e9e", None, None),
];

const OCCUPANCY_LANES: &[LaneDef] = &[
    lane("Vertex/Tess/Geometry Warps", "VTG warps", "warps", WARPS, "#4e79a7", None, Some("warps")),
    lane("Pixel Warps", "Pixel warps", "warps", WARPS, "#f28e2b", None, Some("warps")),
    lane("Sync CS SM Warps", "Compute warps", "warps", WARPS, "#59a14f", None, Some("warps")),
    lane("Unallocated Warps in Active SMs", "Unallocated warps", "warps", WARPS, "#555555", None, Some("warps")),
    lane("Pixel Register Allocation", "Pixel registers", "%", PCT, "#f28e2b", None, None),
    lane("VTG Register Allocation", "VTG registers", "%", PCT, "#4e79a7", None, None),
    lane("CS Register Allocation (Sync)", "CS registers", "%", PCT, "#59a14f", None, None),
    lane("Shared Mem CLQ0 Allocated", "Shared memory", "bytes", Some(102_400.0), "#b07aa1", None, None),
    lane("Active Thread Groups in SM (sync)", "Thread groups", "%", PCT, "#76b7b2", None, None),
];

/// Timeline categories (`get_categories`), top to bottom.
pub const CATEGORIES: &[CategoryDef] = &[
    cat("pipes", "SM pipes", Some("pipes"), PIPE_LANES),
    cat("stalls", "Stall cycles", Some("stalls"), STALL_LANES),
    CategoryDef { lanes_from_shaders: true, ..cat(crate::SHADERS_CATEGORY, "Shaders in flight", None, &[]) },
    CategoryDef { lanes_from_stall_types: true, ..cat("stallSamples", "Stall sample share", None, &[]) },
    cat("memory", "Memory", Some("memory"), MEMORY_LANES),
    cat("divergence", "Divergence", Some("divergence"), DIVERGENCE_LANES),
    cat("occupancy", "Occupancy", Some("occupancy"), OCCUPANCY_LANES),
];

const fn cat(id: &'static str, label: &'static str, group: Option<&'static str>, lanes: &'static [LaneDef]) -> CategoryDef {
    CategoryDef { id, label, group, lanes, lanes_from_stall_types: false, lanes_from_shaders: false }
}

/// The category with this id.
pub fn category(id: &str) -> Option<&'static CategoryDef> {
    CATEGORIES.iter().find(|c| c.id == id)
}

/// Data source of `get_category_lanes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EnvelopeSource {
    /// Step lane: one exact value per action, bucketed by time (overlap-weighted mean).
    Action,
    /// Raw metric series (imported only inside the analysis window).
    Samples,
}

// ------------------------------------------------------------------------------------------------
// Shader profiler
// ------------------------------------------------------------------------------------------------

/// A shader-profiler stall reason type (`get_shader_catalog query=stall_reason_types`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StallType {
    /// Nsight `type_index` (0-based, dense; 17 on Blackwell).
    pub index: u32,
    /// e.g. "Long Scoreboard".
    pub name: String,
    /// e.g. "LGSB".
    pub short_name: String,
    /// Nsight's colour, RGBA 0..1.
    pub color: [f32; 4],
}

/// A shader from `get_shader_catalog query=shaders` (of the device whose actions were analysed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShaderInfo {
    /// Nsight `shader_index`.
    pub index: u32,
    /// Entry point, e.g. "main".
    pub name: String,
    /// "vertex" | "fragment" | "compute" | … (Nsight `type`).
    pub stage: String,
    /// Main source file, e.g. "oitSpinlock.frag.glsl" (may be empty).
    pub file: String,
    /// `pipeline_index` of every catalog pipeline using this shader.
    pub pipelines: Vec<u32>,
    /// What the app shows: the entry point resolved through the per-shader occupancy metric names
    /// (`model::resolve_shader_display_names`; filled by the store). Empty = not resolved yet.
    #[serde(default)]
    pub display_name: String,
}

impl ShaderInfo {
    /// `display_name`, else the catalog name.
    pub fn shown_name(&self) -> &str {
        if self.display_name.is_empty() { &self.name } else { &self.display_name }
    }
}

/// Samples of one stall reason.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StallReason {
    pub type_index: u32,
    pub samples: u64,
    /// Percent (0–100) of the shader's samples.
    pub pct: f64,
    /// Estimated stall cycles of this shader for this reason (unit `StallScale::cycle_unit`): the exact PM
    /// stall cycles of the reason over the same actions × this shader's share of the profiler samples of
    /// that reason ([`apply_est_cycles`]). `None` when the reason has no PM counterpart or the trace has
    /// no clock (then only `pct`, a share of samples, is meaningful).
    #[serde(default)]
    pub est_cycles: Option<f64>,
}

/// Shader-profiler samples of one shader, summed over the actions in scope. Reasons sorted by samples,
/// largest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShaderStalls {
    pub shader_index: u32,
    pub shader_name: String,
    pub stage: String,
    pub file: String,
    pub samples: u64,
    pub reasons: Vec<StallReason>,
}

/// Stats of one breakdown metric for a pass across frames.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakdownMetricStats {
    pub key: MetricKey,
    pub group: String,
    pub name: String,
    pub unit: String,
    /// `None` when no analysed frame in range has a value.
    pub stats: Option<Stats>,
}

/// `get_pass_breakdown`: one pass over a frame range.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PassBreakdown {
    pub pass_key: u32,
    /// One entry per resolved breakdown metric, in `BREAKDOWN_METRICS` order (the clock group
    /// excluded). Stall metrics (group "stalls"): with a clock, per frame the sum over the pass's actions
    /// of `stall_cycles(value, duration, action clock, SMs)`, unit `stall_scale.cycle_unit`; without one,
    /// the duration-weighted mean of the warps as for every other metric (catalog unit "Avg Warps").
    pub metrics: Vec<BreakdownMetricStats>,
    /// How the stall metrics were scaled (SM count, clock, units).
    pub stall_scale: StallScale,
    /// SM-cycles elapsed by the pass per frame, across frames: Σ over its actions holding stall values of
    /// duration × clock × SMs (unit `stall_scale.cycle_unit`). The 19 stall states sum to about the
    /// resident warps per SM × this. `None` without a clock.
    pub elapsed_cycles: Option<Stats>,
    /// SM pipes as busy SM-cycles over the same actions (`is_pipe_cycle_metric`, BREAKDOWN_METRICS order);
    /// empty without a clock. "SM Throughput" stays a % in `metrics` (busiest SM unit, not a pipe sum).
    #[serde(default)]
    pub pipe_cycles: Vec<PipeCycles>,
    /// Issue stage as busy SM-cycles (warp instructions issued): the shared limit of the math pipes.
    #[serde(default)]
    pub issue_cycles: Option<PipeCycles>,
    /// Per shader, sorted by samples (largest first).
    pub stalls: Vec<ShaderStalls>,
    pub stall_types: Vec<StallType>,
    /// Frames in range in which this pass ran inside the analysis window (`TraceMeta::analysis`).
    pub frames_analysed: u32,
    /// Stall-analysed actions of this pass in range.
    pub actions_analysed: u32,
    /// Total shader-profiler samples (sum over `stalls`). Under 200: low confidence.
    pub samples: u64,
    /// Some analysed action had no known pipeline: samples of every shader active in its time window
    /// were kept, so overlapping work may have leaked in.
    pub mixed: bool,
    /// A slice of the pass (`get_pass_breakdown` `sliceStart / sliceEnd`): the slice's span in each instance,
    /// `[t0, t1)` ns. Every instance counts with Nsight's values over its span and the span's duration, not the whole
    /// instance; `stalls` (profiler samples, no timestamps) still cover the whole instances. Empty = whole instances.
    #[serde(default)]
    pub clipped_spans: Vec<(f64, f64)>,
    /// Values over `clipped_spans` not stored yet (fetched on demand): the figures are incomplete until 0.
    #[serde(default)]
    pub pending: u32,
    /// The lanes still pending over `clipped_spans` (what the UI asks Nsight for, `request_exact_values`).
    #[serde(default)]
    pub pending_lanes: Vec<crate::LaneSpec>,
}

/// `get_action_stalls`: shader-profiler samples of one action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionStalls {
    pub action_id: u32,
    /// False when the analyze job has not looked at this action (outside the window, or no shader work).
    pub analysed: bool,
    pub mixed: bool,
    pub samples: u64,
    pub stalls: Vec<ShaderStalls>,
    /// Scale of `StallReason::est_cycles` (the action's own clock when it has one).
    #[serde(default)]
    pub stall_scale: StallScale,
}

// ------------------------------------------------------------------------------------------------
// Analysis state
// ------------------------------------------------------------------------------------------------

/// Progress of the analyze job on a trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AnalysisStatus {
    /// Never analysed.
    #[default]
    None,
    /// Started; cancelled, failed or still running. Re-running resumes (analysed actions are skipped).
    Partial,
    Done,
}

impl AnalysisStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AnalysisStatus::None => "none",
            AnalysisStatus::Partial => "partial",
            AnalysisStatus::Done => "done",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "partial" => AnalysisStatus::Partial,
            "done" => AnalysisStatus::Done,
            _ => AnalysisStatus::None,
        }
    }
}

/// `TraceMeta::analysis`: what the analyze job covered. Outside `windows` the breakdown lanes have no data
/// ("not analysed").
///
/// `frames` / `window_start_ns` / `window_end_ns` describe the default window (the first `frames` covered frames,
/// `analyze_trace` without an explicit window); `windows` lists every analysed window, the default one and the
/// explicit ones (`analyze_trace` with `t0Ns`/`t1Ns` or `frameStart`/`frameEnd`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AnalysisState {
    /// Of the last run: none, partial (running, cancelled or failed), done.
    pub state: AnalysisStatus,
    /// Frames in the default window (the first `frames` frames with metric coverage).
    pub frames: u32,
    pub window_start_ns: Option<f64>,
    pub window_end_ns: Option<f64>,
    /// Every analysed window (each run's, finished or not), merged and sorted: the per-action phases (metric
    /// values, stall samples) and the breakdown series cover these spans. Empty = nothing analysed.
    pub windows: Vec<AnalysedSpan>,
    /// The parts of `windows` no finished run covers (a run still going, cancelled or failed): their data is
    /// partial, label anything summarising them. Merged and sorted.
    pub partial: Vec<AnalysedSpan>,
    /// "Shaders in flight" (per-shader occupancy) is read from the trace start up to here, whatever the windows:
    /// outside `[0, occupancy_end_ns)` it is not read (not "no shader resident"). `None` = not read at all.
    pub occupancy_end_ns: Option<f64>,
    /// Distinct spans the stored hot source lines and per-line shader data were read over (each shader's are
    /// over one of them: the latest window that read it; its record says which). Sorted.
    pub hotspot_windows: Vec<AnalysedSpan>,
}

/// A time span `[start_ns, end_ns)`, ns from the trace start.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalysedSpan {
    pub start_ns: f64,
    pub end_ns: f64,
}

/// Union of spans, merged (touching spans join) and sorted; empty spans are dropped.
pub fn merge_spans(spans: impl IntoIterator<Item = (f64, f64)>) -> Vec<AnalysedSpan> {
    let mut v: Vec<(f64, f64)> = spans.into_iter().filter(|s| s.1 > s.0 && s.0.is_finite() && s.1.is_finite()).collect();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<AnalysedSpan> = Vec::new();
    for (a, b) in v {
        match out.last_mut() {
            Some(l) if a <= l.end_ns => l.end_ns = l.end_ns.max(b),
            _ => out.push(AnalysedSpan { start_ns: a, end_ns: b }),
        }
    }
    out
}

/// `a` minus the union of `b` (both merged and sorted, as `merge_spans` returns them).
pub fn subtract_spans(a: &[AnalysedSpan], b: &[AnalysedSpan]) -> Vec<AnalysedSpan> {
    let mut out = Vec::new();
    for s in a {
        let mut cur = s.start_ns;
        for c in b.iter().filter(|c| c.end_ns > s.start_ns && c.start_ns < s.end_ns) {
            if c.start_ns > cur {
                out.push(AnalysedSpan { start_ns: cur, end_ns: c.start_ns });
            }
            cur = cur.max(c.end_ns);
        }
        if cur < s.end_ns {
            out.push(AnalysedSpan { start_ns: cur, end_ns: s.end_ns });
        }
    }
    out
}

/// What analysing a window would cost (`estimate_analysis`): MCP time, ms, and the work behind it. When a budget
/// was given and the window does not fit it, `t1_ns` is moved earlier (`capped`) so the estimate fits.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalysisEstimate {
    /// The window estimated (clipped to the metric coverage, and to the budget when `capped`).
    pub t0_ns: f64,
    pub t1_ns: f64,
    /// The end asked for (clipped to the metric coverage).
    pub requested_t1_ns: f64,
    /// `t1_ns` < `requested_t1_ns` because of the budget.
    pub capped: bool,
    /// Frames overlapping the window.
    pub frames: u32,
    /// Actions starting in the window (inside the metric coverage).
    pub actions: u32,
    /// Per-action `value` calls still to make (actions × breakdown metrics without a stored value).
    pub value_calls: u64,
    /// Shader-work actions still without stall samples.
    pub stall_actions: u64,
    /// Breakdown series samples still to read.
    pub series_samples: u64,
    /// Per-shader occupancy samples still to read ("Shaders in flight", read from the trace start).
    pub occupancy_samples: u64,
    /// The occupancy phase will not extend to this window (it is read from the trace start and the gap up to the
    /// window would cost much more than the window): "Shaders in flight" stays unread there.
    pub occupancy_skipped: bool,
    /// Estimated MCP time, ms (of the possibly capped window).
    pub estimated_ms: f64,
    /// Estimated MCP time of the whole requested window, ms.
    pub requested_ms: f64,
}

// ------------------------------------------------------------------------------------------------
// Packed buffers
// ------------------------------------------------------------------------------------------------

/// Header of the `get_category_lanes` buffer: `u32 lane_count | u32 bucket_count | f64 t0_ns | f64 bucket_ns`.
pub const CATEGORY_ENVELOPE_HEADER_BYTES: usize = 24;

/// Binary layout of `get_category_lanes`, little endian: the header above, then for each bucket `b` in
/// time order, for each lane `l` in category lane order, three `f32`: `min | mean | max`
/// (offset `24 + (b * lane_count + l) * 12`). NaN = no data in that bucket for that lane. Bucket `b`
/// covers `[t0 + b * bucket_ns, t0 + (b + 1) * bucket_ns)`. `values` must hold
/// `bucket_count * lane_count * 3` floats in that order.
pub fn pack_category_envelope(lane_count: u32, bucket_count: u32, t0_ns: f64, bucket_ns: f64, values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(CATEGORY_ENVELOPE_HEADER_BYTES + values.len() * 4);
    out.extend_from_slice(&lane_count.to_le_bytes());
    out.extend_from_slice(&bucket_count.to_le_bytes());
    out.extend_from_slice(&t0_ns.to_le_bytes());
    out.extend_from_slice(&bucket_ns.to_le_bytes());
    for v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Header of the `get_action_stall_bars` buffer: `u32 type_count | u32 record_count`.
pub const STALL_BARS_HEADER_BYTES: usize = 8;

/// Bytes per record of `get_action_stall_bars` for `type_count` stall types: `10 + 2 * type_count`
/// (44 for the 17 Blackwell types).
pub const fn stall_bar_record_bytes(type_count: usize) -> usize {
    10 + 2 * type_count
}

/// One stall-analysed action for [`pack_action_stall_bars`] (not sent as JSON).
#[derive(Debug, Clone, PartialEq)]
pub struct StallBar {
    pub action_id: u32,
    /// Shader-profiler samples kept for the action (its pipeline's shaders).
    pub samples: u32,
    pub mixed: bool,
    /// Per stall type (`get_stall_types` order), share of the samples in per mille (0–1000).
    pub permille: Vec<u16>,
}

/// Binary layout of `get_action_stall_bars`, little endian: the header above, then one record per
/// stall-analysed action in action id order:
/// `u32 action_id | u32 samples | u8 flags (bit 0 = mixed) | u8 0 | u16 per-mille share × type_count`.
/// Shares are rounded, so they sum to 1000 ± a few (all 0 when `samples` is 0).
pub fn pack_action_stall_bars(type_count: usize, bars: &[StallBar]) -> Vec<u8> {
    let rec = stall_bar_record_bytes(type_count);
    let mut out = Vec::with_capacity(STALL_BARS_HEADER_BYTES + bars.len() * rec);
    out.extend_from_slice(&(type_count as u32).to_le_bytes());
    out.extend_from_slice(&(bars.len() as u32).to_le_bytes());
    for b in bars {
        out.extend_from_slice(&b.action_id.to_le_bytes());
        out.extend_from_slice(&b.samples.to_le_bytes());
        out.push(u8::from(b.mixed));
        out.push(0);
        for t in 0..type_count {
            out.extend_from_slice(&b.permille.get(t).copied().unwrap_or(0).to_le_bytes());
        }
    }
    out
}

/// `get_stall_colors`: one `u8` per action in id order, the index of the action's top stall type
/// (most samples, ties to the lower index); this value means "not analysed / no samples".
pub const NO_STALL: u8 = 255;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breakdown_metrics_and_categories_are_consistent() {
        assert_eq!(BREAKDOWN_METRICS.len(), 72);
        for d in MATH_PIPES {
            for n in [Some(d.metric), d.active, d.lanes].into_iter().flatten().chain(d.instructions.iter().map(|i| i.1)) {
                assert!(breakdown_metric(n).is_some_and(|m| m.group == "pipes"), "{n}");
            }
            assert!(d.lanes.is_none_or(is_ratio_metric) && d.instructions.iter().all(|i| is_count_metric(i.1)));
        }
        assert!(is_pipe_cycle_metric(ISSUE_METRIC) && is_pipe_cycle_metric("SM FMA Pipe Active") && !is_pipe_cycle_metric(SM_THROUGHPUT_METRIC));
        assert!(BREAKDOWN_METRICS.iter().all(|m| BREAKDOWN_GROUPS.contains(&m.group) || m.group == CLOCK_GROUP));
        assert_eq!(BREAKDOWN_METRICS.iter().filter(|m| m.group == CLOCK_GROUP).map(|m| m.name).collect::<Vec<_>>(), [CLOCK_METRIC]);
        assert!(!BREAKDOWN_GROUPS.contains(&CLOCK_GROUP));
        assert_eq!(BREAKDOWN_METRICS.iter().filter(|m| m.group == "stalls").count(), 19);
        assert!(is_stall_metric(ISSUING_METRIC) && is_stall_metric(NOT_SELECTED_METRIC) && !is_stall_metric(CLOCK_METRIC));
        let mut names: Vec<&str> = BREAKDOWN_METRICS.iter().map(|m| m.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), BREAKDOWN_METRICS.len(), "duplicate breakdown metric");
        for c in CATEGORIES {
            assert!(c.lanes.len() <= 20, "{}", c.id);
            for l in c.lanes {
                let m = BREAKDOWN_METRICS.iter().find(|m| m.name == l.metric).expect(l.metric);
                assert_eq!(Some(m.group), c.group, "{} in {}", l.metric, c.id);
            }
        }
        assert_eq!(category("stalls").map(|c| c.lanes.len()), Some(19));
        let ratios: Vec<&str> = BREAKDOWN_METRICS.iter().filter(|m| m.ratio).map(|m| m.name).collect();
        assert_eq!(ratios.len(), 14, "{ratios:?}");
        assert!(THOR_ONLY_METRICS.iter().all(|n| breakdown_metric(n).is_some()), "{THOR_ONLY_METRICS:?}");
        assert!(is_ratio_metric("Threads Launched Per Warp") && is_ratio_metric("L1TEX Hit-Rate"));
        assert!(!is_ratio_metric("SM Throughput") && !is_ratio_metric("nope"));
        assert!(category("stallSamples").is_some_and(|c| c.lanes_from_stall_types));
        assert!(category("nope").is_none());
    }

    #[test]
    fn sm_count_lookup() {
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 5090"), Some(170));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 5070 Ti"), Some(70));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 5070"), Some(48));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 5060 Ti"), Some(36));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 4080 SUPER"), Some(80));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 4080 Super"), Some(80));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 4080"), Some(76));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 4070 Ti SUPER"), Some(66));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 4070 Ti"), Some(60));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 4070 SUPER"), Some(56));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX  4070"), Some(46));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 4060"), Some(24));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 3090 Ti"), Some(84));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 3090"), Some(82));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 3080 Ti"), Some(80));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 3070"), Some(46));
        assert_eq!(sm_count_for_gpu("NVIDIA RTX 6000 Ada Generation"), Some(142));
        assert_eq!(sm_count_for_gpu("NVIDIA RTX PRO 6000 Blackwell Workstation Edition"), Some(188));
        // unknown parts, laptops (same names, fewer SMs) and look-alikes: unknown
        assert_eq!(sm_count_for_gpu("NVIDIA Thor"), Some(20));
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 2080 Ti"), None);
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 4090 Laptop GPU"), None);
        assert_eq!(sm_count_for_gpu("NVIDIA GeForce RTX 50900"), None);
        assert_eq!(sm_count_for_gpu(""), None);
    }

    #[test]
    fn stall_scale_units() {
        // 2.695 warps per SM for 1 ms at 2059 MHz on 170 SMs
        let c = stall_cycles(2.695, 1_000_000.0, 2059.0, 170.0);
        assert!((c - 2.695 * 1000.0 * 2059.0 * 170.0).abs() < 1.0, "{c}");
        let s = StallScale::for_gpu(Some("NVIDIA GeForce RTX 5090"), Some(2059.0));
        assert_eq!((s.sm_count, s.cycle_unit.as_str(), s.rate_unit.as_str()), (Some(170), UNIT_CYCLES, UNIT_CYCLES_PER_US));
        assert!((s.rate_factor - 2059.0 * 170.0).abs() < 1e-6 && s.has_cycles() && s.sms() == 170.0);
        let s = StallScale::for_gpu(Some("Some Future GPU"), Some(2000.0));
        assert_eq!((s.sm_count, s.cycle_unit.as_str(), s.rate_unit.as_str(), s.rate_factor), (None, UNIT_CYCLES_PER_SM, UNIT_CYCLES_PER_US_PER_SM, 2000.0));
        assert_eq!(s.sms(), 1.0);
        for clock in [None, Some(0.0), Some(f64::NAN)] {
            let s = StallScale::for_gpu(Some("NVIDIA GeForce RTX 5090"), clock);
            assert_eq!((s.clock_mhz, s.cycle_unit.as_str(), s.rate_unit.as_str(), s.rate_factor), (None, UNIT_WARPS, UNIT_WARPS, 1.0));
            assert!(!s.has_cycles());
        }
        let j = serde_json::to_value(StallScale::new(Some(170), Some(2059.0))).unwrap();
        assert_eq!((j["smCount"].as_u64(), j["clockMhz"].as_f64(), j["cycleUnit"].as_str()), (Some(170), Some(2059.0), Some("cycles")));
    }

    #[test]
    fn est_cycles_split() {
        let st = |i: u32, short: &str| StallType { index: i, name: short.into(), short_name: short.into(), color: [0.0; 4] };
        // type 5 has no PM counterpart ("NOPM")
        let types = vec![st(0, "LGSB"), st(1, "WAIT"), st(2, "SELECT"), st(5, "NOPM")];
        let pm = [
            ("Stalled on Long Scoreboard", 900.0),
            ("Stalled on Long Scoreboard (RTCore)", 100.0),
            ("Stalled on Wait", 300.0),
            ("Stalled on Selected", 50.0),
            ("SM Throughput", 7.0),
        ];
        let by = pm_cycles_by_type(&types, pm);
        assert_eq!(by.get(&0), Some(&1000.0), "both Long Scoreboard metrics map to LGSB");
        assert_eq!((by.get(&1), by.get(&2), by.get(&5)), (Some(&300.0), Some(&50.0), None));
        assert_eq!(stall_type_of_metric("Stalled on MIO Throttle (RTCore)"), Some("MIOT"));
        assert_eq!(stall_type_of_metric("SM Throughput"), None);
        let r = |t: u32, n: u64| StallReason { type_index: t, samples: n, pct: 0.0, est_cycles: None };
        let sh = |i: u32, reasons: Vec<StallReason>| ShaderStalls {
            shader_index: i,
            shader_name: "main".into(),
            stage: "compute".into(),
            file: String::new(),
            samples: reasons.iter().map(|r| r.samples).sum(),
            reasons,
        };
        let mut stalls = vec![sh(0, vec![r(0, 75), r(1, 10), r(5, 4), r(2, 0)]), sh(1, vec![r(0, 25), r(1, 0)])];
        apply_est_cycles(&mut stalls, &by);
        let est = |s: usize, k: usize| stalls[s].reasons[k].est_cycles;
        assert_eq!(est(0, 0), Some(750.0), "LGSB: 75 of 100 samples × 1000 cycles");
        assert_eq!(est(1, 0), Some(250.0));
        assert_eq!(est(0, 1), Some(300.0), "all Wait samples in shader 0");
        assert_eq!(est(1, 1), Some(0.0), "zero samples of a reason others have");
        assert_eq!(est(0, 2), None, "no PM counterpart: sample share only");
        assert_eq!(est(0, 3), None, "no samples of the reason anywhere");
        // no clock: nothing to split
        let mut again = stalls.clone();
        apply_est_cycles(&mut again, &std::collections::HashMap::new());
        assert!(again.iter().flat_map(|s| &s.reasons).all(|r| r.est_cycles.is_none()));
        assert_eq!(est_stall_cycles(Some(10.0), 1, 0), None);
    }

    #[test]
    fn range_integration() {
        let rm = |name: &str, group: &str, mi: u32, full: &str| ResolvedMetric {
            name: name.into(),
            group: group.into(),
            unit: String::new(),
            key: MetricKey { metric_index: mi, sub_index: 0 },
            full_id: full.into(),
        };
        let ms = vec![
            rm("Stalled on Long Scoreboard", "stalls", 1, ""),
            rm("Stalled on Selected", "stalls", 2, ""),
            rm("Stalled on Wait", "stalls", 3, ""),
            rm("SM ALU Pipe Throughput", "pipes", 4, "sm__inst_executed_pipe_aluheavy_realtime.avg.pct_of_peak_sustained_elapsed"),
            rm("SM Tensor Pipe Active", "pipes", 5, "sm__pipe_tensor_cycles_active_realtime.avg.pct_of_peak_sustained_elapsed"),
            rm(SM_THROUGHPUT_METRIC, "pipes", 6, ""),
            rm(CLOCK_METRIC, CLOCK_GROUP, 7, ""),
            rm("Active Threads Per ALU Instruction", "pipes", 8, ""),
            rm("SM Tensor Instructions with FP16 Output", "pipes", 9, ""),
        ];
        let k = |mi: u32| MetricKey { metric_index: mi, sub_index: 0 };
        // two 1 µs samples [0, 1000) and [1000, 2000); range [500, 2000): overlaps 0.5 µs and 1 µs
        let rows = vec![
            (k(1), 0.0, 1000.0, 10.0),
            (k(1), 1000.0, 2000.0, 20.0),
            (k(2), 0.0, 1000.0, 2.0),
            (k(2), 1000.0, 2000.0, 2.0),
            (k(3), 0.0, 1000.0, 0.0),
            (k(4), 0.0, 1000.0, 50.0),
            (k(4), 1000.0, 2000.0, 25.0),
            (k(5), 1000.0, 2000.0, 10.0),
            (k(6), 0.0, 1000.0, 40.0),
            (k(6), 1000.0, 2000.0, 70.0),
            (k(7), 0.0, 1000.0, 2000.0),
            (k(7), 1000.0, 2000.0, 1000.0),
            (k(1), 3000.0, 4000.0, 99.0), // outside
            (k(8), 0.0, 1000.0, 24.0),
            (k(8), 1000.0, 2000.0, 0.0), // ratio 0: nothing to measure
            (k(9), 0.0, 1000.0, 600.0),
            (k(9), 1000.0, 2000.0, 400.0),
        ];
        let r = integrate_range(&rows, &ms, Some(1500.0), Some(10), 500.0, 2000.0);
        assert_eq!((r.covered_ns, r.clock_source.as_str(), r.cycle_unit.as_str(), r.per_sm), (1500.0, "series", UNIT_CYCLES, false));
        // elapsed: 0.5 µs × 2000 × 10 + 1 µs × 1000 × 10 = 20000
        assert_eq!(r.elapsed_sm_cycles, Some(20_000.0));
        assert!((r.clock_mhz.unwrap() - (2000.0 * 500.0 + 1000.0 * 1000.0) / 1500.0).abs() < 1e-9);
        assert_eq!(r.stalls[0].label, "Long Scoreboard");
        assert_eq!(r.stalls[0].cycles, 10.0 * 10_000.0 + 20.0 * 10_000.0);
        assert_eq!(r.stalls[1].cycles, 0.0);
        assert_eq!(r.issuing_cycles, Some(2.0 * 20_000.0));
        let alu = &r.pipes[0];
        assert_eq!((alu.label.as_str(), alu.kind.as_str(), alu.busy_cycles), ("ALU", "issued", 0.5 * 10_000.0 + 0.25 * 10_000.0));
        assert!((alu.pct_of_elapsed.unwrap() - 37.5).abs() < 1e-9);
        assert_eq!(alu.lanes, Some(24.0), "ratio mean over the covered time, zeros skipped");
        let tensor = &r.pipes[1];
        assert_eq!((tensor.label.as_str(), tensor.kind.as_str(), tensor.busy_cycles), ("Tensor", "active", 0.1 * 10_000.0));
        assert_eq!(tensor.instructions.len(), 1);
        assert_eq!(tensor.instructions[0].count, 600.0 * 0.5 + 400.0, "counts: by overlap fraction of each sample");
        assert_eq!(r.pipes.len(), 2, "SM Throughput is not a pipe");
        assert!(r.issue.is_none());
        assert!((r.sm_throughput_pct.unwrap() - (40.0 * 500.0 + 70.0 * 1000.0) / 1500.0).abs() < 1e-9);
        // no clock series: the fallback; unknown GPU: per SM
        let no_clock: Vec<RangeSampleRow> = rows.iter().copied().filter(|r| r.0 != k(7)).collect();
        let r = integrate_range(&no_clock, &ms, Some(1000.0), None, 0.0, 2000.0);
        assert_eq!((r.clock_source.as_str(), r.per_sm, r.cycle_unit.as_str(), r.elapsed_sm_cycles), ("median", true, UNIT_CYCLES_PER_SM, Some(2000.0)));
        // no clock at all: no cycles
        let r = integrate_range(&no_clock, &ms, None, Some(10), 0.0, 2000.0);
        assert!(r.elapsed_sm_cycles.is_none() && r.stalls.is_empty() && r.pipes.is_empty() && r.issuing_cycles.is_none());
        assert_eq!((r.covered_ns, r.cycle_unit.as_str()), (2000.0, UNIT_WARPS));
        // outside the analysed part
        let r = integrate_range(&rows, &ms, Some(1000.0), Some(10), 5000.0, 9000.0);
        assert_eq!((r.covered_ns, r.elapsed_sm_cycles), (0.0, None));
    }

    #[test]
    fn category_envelope_layout() {
        let v: Vec<f32> = (0..2 * 3 * 3).map(|i| i as f32).collect();
        let b = pack_category_envelope(3, 2, 10.0, 5.0, &v);
        assert_eq!(b.len(), CATEGORY_ENVELOPE_HEADER_BYTES + 18 * 4);
        assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()), 3);
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 2);
        assert_eq!(f64::from_le_bytes(b[8..16].try_into().unwrap()), 10.0);
        assert_eq!(f64::from_le_bytes(b[16..24].try_into().unwrap()), 5.0);
        // bucket 1, lane 2, max
        let at = 24 + (3 + 2) * 12 + 8;
        assert_eq!(f32::from_le_bytes(b[at..at + 4].try_into().unwrap()), 17.0);
    }

    #[test]
    fn stall_bar_layout() {
        let bars = vec![
            StallBar { action_id: 7, samples: 100, mixed: true, permille: vec![500, 0, 500] },
            StallBar { action_id: 9, samples: 0, mixed: false, permille: vec![] },
        ];
        let b = pack_action_stall_bars(3, &bars);
        let rec = stall_bar_record_bytes(3);
        assert_eq!(rec, 16);
        assert_eq!(b.len(), STALL_BARS_HEADER_BYTES + 2 * rec);
        assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()), 3);
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(b[8..12].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(b[12..16].try_into().unwrap()), 100);
        assert_eq!((b[16], b[17]), (1, 0));
        assert_eq!(u16::from_le_bytes(b[22..24].try_into().unwrap()), 500);
        assert_eq!(u32::from_le_bytes(b[24..28].try_into().unwrap()), 9);
        assert_eq!(u16::from_le_bytes(b[34..36].try_into().unwrap()), 0);
        assert_eq!(stall_bar_record_bytes(17), 44);
    }

    #[test]
    fn analysis_state_json() {
        let s = AnalysisState {
            state: AnalysisStatus::Partial,
            frames: 6,
            window_start_ns: Some(1.0),
            window_end_ns: Some(2.0),
            windows: vec![AnalysedSpan { start_ns: 1.0, end_ns: 2.0 }],
            ..Default::default()
        };
        let j = serde_json::to_value(s).unwrap();
        assert_eq!(j["state"], "partial");
        assert_eq!(j["windowEndNs"], 2.0);
        assert_eq!(j["windows"][0]["endNs"], 2.0);
        assert_eq!(j["occupancyEndNs"], serde_json::Value::Null);
        // older JSON without the window list still reads
        let old: AnalysisState = serde_json::from_value(serde_json::json!({"state": "done", "frames": 2})).unwrap();
        assert!(old.windows.is_empty() && old.partial.is_empty());
        let back: AnalysisState = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(back.state, AnalysisStatus::None);
        assert_eq!(AnalysisStatus::parse(AnalysisStatus::Done.as_str()), AnalysisStatus::Done);
    }

    #[test]
    fn spans_merge_and_subtract() {
        let s = |a: f64, b: f64| AnalysedSpan { start_ns: a, end_ns: b };
        let m = merge_spans([(5.0, 7.0), (0.0, 2.0), (1.0, 3.0), (3.0, 4.0), (9.0, 9.0)]);
        assert_eq!(m, vec![s(0.0, 4.0), s(5.0, 7.0)]);
        assert_eq!(subtract_spans(&m, &[s(1.0, 2.0), s(6.0, 10.0)]), vec![s(0.0, 1.0), s(2.0, 4.0), s(5.0, 6.0)]);
        assert_eq!(subtract_spans(&m, &[]), m);
        assert!(subtract_spans(&m, &[s(-1.0, 10.0)]).is_empty());
    }
}
