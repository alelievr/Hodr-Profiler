//! Feature 3 analysis job: per-action breakdown metric values, shader-profiler stall samples,
//! breakdown metric series inside an analysis window, the per-shader warp occupancy series ("Shaders in
//! flight", roadmap item 3), and (agent phase 2) the hot source lines of every shader with samples in the
//! window. See docs/FEATURE3_PASS_BREAKDOWN.md and docs/AGENT.md.
//!
//! Runs after import on an already stored trace (re-opening the `.ngfx-gputrace` through the MCP).
//! Append-only and resumable: per-action values and stall rows already stored are skipped, a series
//! already reaching the window end is not paged again. Cancellation keeps what was finished. Any failing
//! MCP call (tool / RPC / protocol error) is logged and skipped; timeouts and I/O errors abort.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use model::{
    Action, AnalysisState, AnalysisStatus, CatalogSub, Frame, MetricInfo, MetricKey, QueueRange, RangeKind, ResolvedMetric,
    SeriesState, ShaderInfo, ShaderOccupancyMetric, StallType, TraceId,
};
use serde_json::{Value, json};
use store::{ActionStallRecord, HotspotRecord, SeriesRecord, ShaderOccupancyRecord, ShaderSamples};

use crate::metrics_load::{RamProbe, WorkerFactory};
use crate::{Ctx, Error, PAGE, Result, T_CATALOG, T_DATA, T_OPEN, f, file_name, is_gt_result, need, s, skippable, u, u32_of};

const T_SHADER_CATALOG: &str = "gpu_trace.get_shader_catalog";
const T_SHADER_PROFILE: &str = "gpu_trace.get_shader_profile";

/// MCP time budget used by `choose_window` when it is asked to fit a budget (tests, quick looks).
pub const DEFAULT_BUDGET_MS: f64 = 30_000.0;
/// Default analysis window: the first covered frames, at most this many. A few frames are not enough to
/// judge frame-to-frame variation (user decision 2026-11-20: 100 frames, never just 4); the run is a
/// background job, cancellable and resumable, so it is not limited by a time budget.
pub const DEFAULT_MAX_FRAMES: u32 = 100;
/// Measured cost of one per-action `value` call.
pub const VALUE_CALL_MS: f64 = 0.6;
/// Measured cost of one series sample when paging `samples` (10k samples ≈ 1.8 s).
pub const SAMPLE_MS: f64 = 0.18;
/// Prior cost of one shader-profiler range switch (`get_shader_profile` on a new range), per ms of trace
/// duration: GTAPI re-filters the trace's samples on every range change, so the cost grows with the trace
/// and barely with the range (measured 2026-11-19: rt_scene, a 1.25 s ray-tracing trace, 118–180 ms per switch for
/// ranges from 2 µs to 15 ms, ~1 ms for a repeat on the same range; OIT, 2.7 ms trace, < 1 ms). The stall
/// phase measures the real cost on its first actions and adapts.
pub const STALL_SWITCH_MS_PER_TRACE_MS: f64 = 0.1;
/// Cost of one `get_shader_profile` call on an unchanged range.
pub const STALL_CALL_MS: f64 = 1.0;
/// Range switches at least this costly make the stall phase skip actions shorter than
/// [`MIN_STALL_ACTION_NS`]: they cannot reach the 200-sample confidence threshold anyway.
pub const EXPENSIVE_SWITCH_MS: f64 = 20.0;
/// See [`EXPENSIVE_SWITCH_MS`].
pub const MIN_STALL_ACTION_NS: f64 = 1_000.0;
/// Actions timed before the stall phase checks its cost against the plan.
const STALL_PROBE_ACTIONS: usize = 4;
/// Buffered value rows written to the store at once.
const VALUE_FLUSH_ROWS: usize = 4_000;
/// Analysed actions written to the store at once.
const STALL_FLUSH_ACTIONS: usize = 64;
/// A metric whose `value` calls fail this many times in a row is skipped for the rest of the run.
const MAX_KEY_FAILURES: u32 = 5;
/// The stall phase stops after this many actions in a row whose calls all failed.
const MAX_STALL_FAILURES: u32 = 10;
/// The hotspot phase stops after this many shaders in a row whose calls failed.
const MAX_HOTSPOT_FAILURES: u32 = 3;
/// The occupancy phase stops after this many shaders in a row whose series could not be read.
const MAX_OCCUPANCY_FAILURES: u32 = 5;
/// Hot source lines kept per shader.
pub const HOTSPOT_LINES: u32 = 40;
/// An explicit window extends the per-shader occupancy ("Shaders in flight", read from the trace start) only when
/// the unread part before it is at most this many times the window's length; otherwise the occupancy phase is
/// skipped for the window (`AnalysisState::occupancy_end_ns` says how far it is read).
pub const OCCUPANCY_EXTEND_FACTOR: f64 = 4.0;

#[derive(Debug, Clone, PartialEq)]
pub struct AnalyzeOptions {
    /// Analyse the first `frames` frames with metric coverage; `None` = the first
    /// [`DEFAULT_MAX_FRAMES`] covered frames (and at least the window of an earlier analysis).
    pub frames: Option<u32>,
    /// Analyse this explicit window `[t0, t1)` ns instead (actions starting in it, clipped to the metric coverage);
    /// `frames` is then ignored. Recorded as one more analysed window (`AnalysisState::windows`).
    pub window: Option<(f64, f64)>,
    /// Estimated MCP time budget, ms: only used by `choose_window` when no frame count is given, which
    /// `analyze_trace_with` no longer does (kept for callers that want a quick window).
    pub budget_ms: f64,
    /// Final phase "hotspots": the hottest source lines of every shader with samples in the window
    /// (intermediate-code lines, e.g. SPIR-V, when the trace has no source for the shader).
    pub hotspots: bool,
    /// Read the per-shader occupancy from the all-metrics store ("Avg Warps" × 100 / warp slots, fetching only
    /// what is missing) instead of paging "Occupancy %" in the analysis's own session. Off by default: a
    /// per-shader counter (`…shader-<N>…`) means the shader at catalog index N *of the session that fetched it*,
    /// the catalog order is not stable between ngfx-mcp sessions, and the metric load fetches with several
    /// sessions, so a stored per-shader series can mix two shaders (rt_scene trace 4: `vert_2` / `frag_1`).
    pub occupancy_from_store: bool,
}

impl Default for AnalyzeOptions {
    fn default() -> Self {
        Self { frames: None, window: None, budget_ms: DEFAULT_BUDGET_MS, hotspots: true, occupancy_from_store: false }
    }
}

/// What an analysis run did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AnalysisReport {
    pub window: AnalysisState,
    /// Estimated MCP time of the window (value calls + series samples), ms.
    pub estimated_ms: f64,
    pub metrics_resolved: usize,
    pub metrics_missing: Vec<String>,
    pub window_actions: usize,
    pub value_calls: u64,
    pub value_errors: u64,
    /// Breakdown series that needed samples for the window in this run.
    pub series_metrics: usize,
    /// Series samples fetched from the MCP in this run.
    pub series_samples: u64,
    /// Of `series_metrics`, the series whose window part was entirely in the all-metrics store (`metric_values`,
    /// or known zero): nothing fetched.
    pub series_reused: usize,
    /// Samples copied from the all-metrics store into the breakdown series table (`samples`).
    pub series_copied: u64,
    pub stall_actions: u64,
    /// Estimated stall-phase time of the window (part of `estimated_ms`), ms.
    pub stall_estimate_ms: f64,
    /// Measured stall-phase cost per action in one ngfx-mcp process (range switch + calls), ms; 0 when nothing was
    /// sampled.
    pub stall_ms_per_action: f64,
    /// Stall-phase wall time per sampled action, ms (`stall_ms_per_action` / the workers that sampled).
    pub stall_wall_ms_per_action: f64,
    /// ngfx-mcp processes that sampled stalls (the analysis's own connection included).
    pub stall_workers: usize,
    /// Shader-work actions shorter than `MIN_STALL_ACTION_NS` not sampled (expensive range switches).
    pub stall_skipped_short: u64,
    /// Window actions left without stall samples because the measured cost exceeded the plan.
    pub stall_skipped_budget: u64,
    pub stall_calls: u64,
    pub stall_rows: u64,
    pub stall_errors: u64,
    pub mixed_actions: u64,
    pub hotspot_shaders: u64,
    pub hotspot_lines: u64,
    pub hotspot_errors: u64,
    /// Shaders whose every line with data was read (`line_performance`), lines stored, shaders that failed.
    pub line_shaders: u64,
    pub line_rows: u64,
    pub line_errors: u64,
    /// Shaders whose hotspots carry Nsight SASS counters (shader-profiling captures).
    pub sass_shaders: u64,
    /// Per-shader occupancy metrics in the catalog (of every device).
    pub occupancy_metrics: usize,
    /// Of those, never resident in the whole trace (catalog max 0): not fetched.
    pub occupancy_skipped_idle: usize,
    /// Occupancy series read in this run (shaders of the analysed device).
    pub occupancy_series: u64,
    /// Occupancy samples read / non-zero samples stored.
    pub occupancy_samples: u64,
    pub occupancy_nonzero: u64,
    /// Series read that are all zero in the window (recorded as empty).
    pub occupancy_empty: u64,
    pub occupancy_errors: u64,
    /// Occupancy series read from the all-metrics store with nothing fetched (their base "Avg Warps" was stored).
    pub occupancy_reused: u64,
    /// Occupancy base samples fetched from the MCP in this run (into the all-metrics store).
    pub occupancy_fetched: u64,
}

/// Extra ngfx-mcp processes for the stall phase (`analyze_trace_workers`).
pub struct AnalysisWorkers<'a> {
    /// Opens one worker's connection (the metric load's factory; `cancel` interrupts its calls).
    pub factory: &'a WorkerFactory<'a>,
    /// Processes sampling stalls, the analysis's own connection included (1 = none extra). See
    /// [`model::analysis_stall_workers`].
    pub count: usize,
    /// Polled while the stall phase runs: a worker retires when the available RAM falls under the metric load's
    /// floor (`model::adjust_workers`).
    pub ram: Option<RamProbe>,
}

/// The analysis window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub frames: u32,
    pub start_ns: f64,
    pub end_ns: f64,
    pub estimated_ms: f64,
    /// The stall phase's part of `estimated_ms`.
    pub stall_ms: f64,
}

/// What the window estimate charges per unit of work.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowCost {
    /// Metrics still needing per-action values.
    pub value_metrics: usize,
    /// Metrics still needing series.
    pub series_metrics: usize,
    /// PM sample interval, ns.
    pub sample_ns: f64,
    /// Stall phase per shader-work action (one range switch + one call per shader), ms; 0 = no stalls.
    pub stall_action_ms: f64,
}

impl WindowCost {
    /// Prior stall cost per action for a trace of `duration_ns` (see [`STALL_SWITCH_MS_PER_TRACE_MS`]).
    pub fn stall_prior_ms(duration_ns: f64) -> f64 {
        (duration_ns / 1e6 * STALL_SWITCH_MS_PER_TRACE_MS).max(0.0) + STALL_CALL_MS
    }
}

/// True when the stall phase samples this action, given the cost of one range switch.
pub fn stall_worthwhile(a: &Action, switch_ms: f64) -> bool {
    has_shader_work(&a.base_name) && (switch_ms < EXPENSIVE_SWITCH_MS || a.end_ns - a.start_ns >= MIN_STALL_ACTION_NS)
}

/// Choose the analysis window: the first covered frames (frames starting before the metric coverage
/// end), `requested` of them, or by default as many as fit `budget_ms` of estimated MCP time
/// (`actions × value_metrics × 0.6 ms + samples × series_metrics × 0.18 ms + stall actions ×
/// stall_action_ms`, samples = covered frame time / `sample_ns`, stall actions = shader work not in
/// `stall_done` and worth sampling), at least one. Without frames the whole covered trace is one frame.
/// `None` when nothing is covered.
#[allow(clippy::too_many_arguments)]
pub fn choose_window(
    frames: &[Frame],
    actions: &[Action],
    duration_ns: f64,
    coverage_end: Option<f64>,
    cost: &WindowCost,
    stall_done: &HashSet<u32>,
    requested: Option<u32>,
    budget_ms: f64,
) -> Option<Window> {
    let WindowCost { value_metrics, series_metrics, sample_ns, stall_action_ms } = *cost;
    let cov = coverage_end.unwrap_or(f64::INFINITY);
    let whole = [Frame { index: 0, start_ns: 0.0, end_ns: duration_ns.max(actions.iter().map(|a| a.end_ns).fold(0.0, f64::max)) }];
    let frames = if frames.is_empty() { &whole[..] } else { frames };
    let covered: Vec<&Frame> = frames.iter().filter(|fr| fr.start_ns < cov).collect();
    if covered.is_empty() {
        return None;
    }
    let mut per_frame = vec![0u64; covered.len()];
    let mut stall_frame = vec![0u64; covered.len()];
    for a in actions {
        if a.end_ns > cov {
            continue;
        }
        // frame by time, so a missing `frame` (e.g. before the first API frame) still counts
        let i = covered.partition_point(|fr| fr.start_ns <= a.start_ns);
        if i > 0 && a.start_ns < covered[i - 1].end_ns {
            per_frame[i - 1] += 1;
            if stall_action_ms > 0.0 && !stall_done.contains(&a.id) && stall_worthwhile(a, stall_action_ms) {
                stall_frame[i - 1] += 1;
            }
        }
    }
    let sample_ns = if sample_ns > 0.0 { sample_ns } else { 10_000.0 };
    let stall_cost = |k: usize| stall_frame[k] as f64 * stall_action_ms;
    let cost = |k: usize| -> f64 {
        let fr = covered[k];
        let t = (fr.end_ns.min(cov) - fr.start_ns).max(0.0);
        per_frame[k] as f64 * value_metrics as f64 * VALUE_CALL_MS
            + (t / sample_ns) * series_metrics as f64 * SAMPLE_MS
            + stall_cost(k)
    };
    let n = match requested {
        Some(r) => (r.max(1) as usize).min(covered.len()),
        None => {
            let mut total = 0.0;
            let mut n = 0;
            while n < covered.len() {
                let c = cost(n);
                if n > 0 && total + c > budget_ms {
                    break;
                }
                total += c;
                n += 1;
            }
            n
        }
    };
    let estimated_ms = (0..n).map(cost).sum();
    Some(Window {
        frames: n as u32,
        start_ns: covered[0].start_ns,
        end_ns: covered[n - 1].end_ns.min(cov),
        estimated_ms,
        stall_ms: (0..n).map(stall_cost).sum(),
    })
}

/// The analysis window for an explicit span `[t0, t1)` (clipped to the trace start and the metric coverage), with
/// the same cost model as [`choose_window`]: the actions starting in it inside the coverage, its PM samples, its
/// shader-work actions without stall samples. `None` when nothing of it is covered.
pub fn span_window(
    frames: &[Frame],
    actions: &[Action],
    coverage_end: Option<f64>,
    cost: &WindowCost,
    stall_done: &HashSet<u32>,
    t0: f64,
    t1: f64,
) -> Option<Window> {
    let WindowCost { value_metrics, series_metrics, sample_ns, stall_action_ms } = *cost;
    let cov = coverage_end.unwrap_or(f64::INFINITY);
    let (t0, t1) = (t0.max(0.0), t1.min(cov));
    if !(t1 > t0) || !t0.is_finite() || !t1.is_finite() {
        return None;
    }
    let mut n = 0u64;
    let mut stall = 0u64;
    for a in actions.iter().filter(|a| a.start_ns >= t0 && a.start_ns < t1 && a.end_ns <= cov) {
        n += 1;
        if stall_action_ms > 0.0 && !stall_done.contains(&a.id) && stall_worthwhile(a, stall_action_ms) {
            stall += 1;
        }
    }
    let sample_ns = if sample_ns > 0.0 { sample_ns } else { 10_000.0 };
    let stall_ms = stall as f64 * stall_action_ms;
    let estimated_ms = n as f64 * value_metrics as f64 * VALUE_CALL_MS + (t1 - t0) / sample_ns * series_metrics as f64 * SAMPLE_MS + stall_ms;
    let frames = frames.iter().filter(|f| f.end_ns > t0 && f.start_ns < t1).count() as u32;
    Some(Window { frames, start_ns: t0, end_ns: t1, estimated_ms, stall_ms })
}

/// What analysing `[t0, t1)` would cost, from the store alone (no MCP call): `model::AnalysisEstimate`. Counts the
/// per-action `value` calls still missing (actions x resolved breakdown metrics without a stored value; every
/// breakdown metric before the first analysis), the shader-work actions without stall samples, the breakdown
/// series samples missing in the window and the per-shader occupancy samples from where they are read up to the
/// window end (0 when [`OCCUPANCY_EXTEND_FACTOR`] skips them). With `budget_ms`, the end moves earlier until the
/// estimate fits (at least the first action).
pub fn estimate_analysis(store: &store::Store, trace: TraceId, t0: f64, t1: f64, budget_ms: Option<f64>) -> store::Result<model::AnalysisEstimate> {
    let detail = store.trace_detail(trace)?;
    let meta = &detail.meta;
    let cov = meta.metric_coverage_end_ns.unwrap_or(f64::INFINITY);
    let t0 = t0.max(0.0);
    let t1 = t1.min(cov);
    let mut out = model::AnalysisEstimate { t0_ns: t0, t1_ns: t1.max(t0), requested_t1_ns: t1.max(t0), ..Default::default() };
    if !(t1 > t0) || !t0.is_finite() || !t1.is_finite() {
        return Ok(out);
    }
    let actions: Vec<Action> = store.actions(trace)?.into_iter().filter(|a| a.start_ns >= t0 && a.start_ns < t1 && a.end_ns <= cov).collect();
    let resolved = store.breakdown_metrics(trace)?;
    let keys: Vec<MetricKey> = resolved.iter().map(|m| m.key).collect();
    let mut done: Vec<HashSet<u32>> = Vec::with_capacity(keys.len());
    for k in &keys {
        done.push(store.exact_value_actions(trace, *k)?.into_iter().collect());
    }
    let unresolved = if resolved.is_empty() { model::BREAKDOWN_METRICS.len() } else { 0 };
    let stall_done: HashSet<u32> = store.stall_analysed_actions(trace)?.into_iter().collect();
    let stall_ms = WindowCost::stall_prior_ms(meta.duration_ns);
    // per action, in start order: (start, value calls, stall action)
    let mut per: Vec<(f64, u64, bool)> = actions
        .iter()
        .map(|a| {
            let missing = done.iter().filter(|d| !d.contains(&a.id)).count() + unresolved;
            (a.start_ns, missing as u64, !stall_done.contains(&a.id) && stall_worthwhile(a, stall_ms))
        })
        .collect();
    per.sort_by(|a, b| a.0.total_cmp(&b.0));
    let sample_ns = meta.sample_interval_ns.filter(|&s| s > 0.0).unwrap_or(10_000.0);
    // breakdown series: the share of the window's grid samples each series lacks in `samples`
    let grid = store.metric_timings(trace)?;
    let (k0, k1) = (grid.partition_point(|&(_, e)| e <= t0) as u32, grid.partition_point(|&(s, _)| s < t1) as u32);
    let mut series_missing = unresolved as f64;
    if grid.is_empty() || k1 <= k0 {
        for k in &keys {
            let (n, end) = store.series_extent(trace, *k)?;
            if n == 0 || end.unwrap_or(0.0) < t1 {
                series_missing += 1.0;
            }
        }
    } else {
        let all = f64::from(k1 - k0);
        for k in &keys {
            series_missing += store.samples_missing(trace, *k, k0, k1)? as f64 / all;
        }
    }
    // per-shader occupancy: read from the trace start, so from the least-read shader's end
    let occ = store.shader_occupancy_state(trace)?;
    let read_end = if occ.is_empty() { 0.0 } else { occ.iter().map(|r| r.checked_end_ns).fold(f64::INFINITY, f64::min) };
    let occ_shaders = occ.len().max(1) as f64;
    let cost = |end: f64| -> (f64, u64, u64, u64, u64, bool) {
        let (mut calls, mut stalls) = (0u64, 0u64);
        for p in per.iter().take_while(|p| p.0 < end) {
            calls += p.1;
            stalls += u64::from(p.2);
        }
        let series = ((end - t0) / sample_ns * series_missing).ceil().max(0.0) as u64;
        let occ_skip = t0 > read_end && (end - read_end) > OCCUPANCY_EXTEND_FACTOR * (end - t0);
        let occ_samples = if occ_skip || end <= read_end { 0 } else { ((end - read_end) / sample_ns * occ_shaders).ceil() as u64 };
        let ms = calls as f64 * VALUE_CALL_MS + stalls as f64 * stall_ms + (series + occ_samples) as f64 * SAMPLE_MS;
        (ms, calls, stalls, series, occ_samples, occ_skip)
    };
    let full = cost(t1);
    out.requested_ms = full.0;
    let mut end = t1;
    if let Some(b) = budget_ms.filter(|&b| b > 0.0 && full.0 > b) {
        // the cost grows with the end: bisect it
        let (mut lo, mut hi) = (t0, t1);
        for _ in 0..48 {
            let mid = 0.5 * (lo + hi);
            if cost(mid).0 <= b {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        // at least the first action (or a sample's worth of time)
        let floor = per.first().map_or(t0 + sample_ns, |p| p.0 + 1.0).min(t1);
        end = lo.max(floor);
        out.capped = end < t1;
    }
    let c = if out.capped { cost(end) } else { full };
    out.t1_ns = end;
    out.estimated_ms = c.0;
    out.value_calls = c.1;
    out.stall_actions = c.2;
    out.series_samples = c.3;
    out.occupancy_samples = c.4;
    out.occupancy_skipped = c.5;
    out.actions = per.iter().take_while(|p| p.0 < end).count() as u32;
    out.frames = detail.frames.iter().filter(|f| f.end_ns > t0 && f.start_ns < end).count() as u32;
    Ok(out)
}

/// True for actions that run shaders (draws, dispatches, ray tracing, kernel launches).
pub fn has_shader_work(base_name: &str) -> bool {
    let n = base_name.to_ascii_lowercase();
    ["draw", "dispatch", "traceray", "launch", "executeindirect", "meshtask"].iter().any(|k| n.contains(k))
}

/// Rank of a catalog entry for a repeated metric name: `Top_Level_Triage.` first, then `GPUTrace.`.
fn variant_rank(full_id: &str) -> u8 {
    if full_id.starts_with("Top_Level_Triage.") {
        0
    } else if full_id.starts_with("GPUTrace.") {
        1
    } else {
        2
    }
}

/// Resolve `BREAKDOWN_METRICS` against a metric catalog: sub-metric `sub_index` (0 but for counts) of the entry with that
/// name (exact, else case-insensitive), preferring the `Top_Level_Triage.` / `GPUTrace.` variant when
/// the name repeats. Returns the resolved metrics and the names not found.
pub fn resolve_breakdown_metrics(catalog: &[Value]) -> (Vec<ResolvedMetric>, Vec<String>) {
    let first_sub = |m: &Value, want: u32| -> Option<(MetricKey, String, String)> {
        let mi = u32_of(m, "metric_index")?;
        let subs = m.get("sub_metrics").and_then(Value::as_array)?;
        // the wanted sub-metric (0 for all but the "(Total)" counts)
        let sm = subs.iter().find(|x| u32_of(x, "sub_metric_index") == Some(want)).or_else(|| subs.get(want as usize))?;
        let si = u32_of(sm, "sub_metric_index").unwrap_or(0);
        Some((
            MetricKey { metric_index: mi, sub_index: si },
            s(sm, "name").unwrap_or("").trim().to_string(),
            s(sm, "full_id").unwrap_or("").to_string(),
        ))
    };
    let mut out: Vec<ResolvedMetric> = Vec::new();
    let mut missing = Vec::new();
    for bm in model::BREAKDOWN_METRICS {
        let mut hits: Vec<&Value> = catalog.iter().filter(|m| s(m, "name").map(str::trim) == Some(bm.name)).collect();
        if hits.is_empty() {
            hits = catalog.iter().filter(|m| s(m, "name").is_some_and(|n| n.trim().eq_ignore_ascii_case(bm.name))).collect();
        }
        let best = hits
            .iter()
            .filter_map(|m| first_sub(m, bm.sub_index))
            .enumerate()
            .min_by_key(|(i, (_, _, full))| (variant_rank(full), *i))
            .map(|(_, x)| x);
        match best {
            Some((key, unit, full_id)) if !out.iter().any(|r| r.key == key) => out.push(ResolvedMetric {
                name: bm.name.to_string(),
                group: bm.group.to_string(),
                unit,
                key,
                full_id,
            }),
            Some(_) => {}
            None if model::THOR_ONLY_METRICS.contains(&bm.name) => {}
            None => missing.push(bm.name.to_string()),
        }
    }
    (out, missing)
}

/// Resolve the per-shader warp occupancy metrics ("Per Shader Warp Occupancy": one per shader, counter id
/// `…shader_node_device-<D>-shader-<N>…`, `N` = the device's shader catalog index) of a metric catalog
/// (`model::resolve_shader_occupancy`): their "Occupancy %" sub-metric, sorted by (device, shader).
pub fn resolve_shader_occupancy_metrics(catalog: &[Value]) -> Vec<ShaderOccupancyMetric> {
    model::resolve_shader_occupancy(
        catalog,
        |m| s(m, "name"),
        |m| {
            m.get("sub_metrics")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| {
                            Some(CatalogSub {
                                index: u32_of(x, "sub_metric_index")?,
                                name: s(x, "name").unwrap_or(""),
                                full_id: s(x, "full_id")?,
                                max_value: f(x, "max_value"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default()
        },
        |m| u32_of(m, "metric_index"),
    )
}

/// The same resolution from the catalog stored at import (`TraceDetail::metrics`, one row per sub-metric),
/// when the MCP catalog call fails.
pub fn resolve_shader_occupancy_stored(metrics: &[MetricInfo]) -> Vec<ShaderOccupancyMetric> {
    let mut by_metric: Vec<(u32, Vec<&MetricInfo>)> = Vec::new();
    for m in metrics.iter().filter(|m| m.full_id.contains(model::SHADER_OCCUPANCY_ID)) {
        match by_metric.iter_mut().find(|x| x.0 == m.key.metric_index) {
            Some(x) => x.1.push(m),
            None => by_metric.push((m.key.metric_index, vec![m])),
        }
    }
    model::resolve_shader_occupancy(
        &by_metric,
        // the metric's name is the sub-metric 0 row's (sub-metric rows are "<name> (<sub name>)")
        |x| x.1.iter().find(|m| m.key.sub_index == 0).or(x.1.first()).map(|m| m.name.as_str()),
        |x| {
            x.1.iter()
                .map(|m| CatalogSub {
                    index: m.key.sub_index,
                    name: if m.name.ends_with("(Occupancy %)") { model::OCCUPANCY_PCT_SUB } else { "" },
                    full_id: &m.full_id,
                    max_value: m.max_value,
                })
                .collect()
        },
        |x| Some(x.0),
    )
}

/// The device running most of the window's shader work (shader indices are per device), and how many
/// devices have shader work.
fn shader_device(targets: &[Target<'_>]) -> (Option<u32>, usize) {
    let mut per_device: HashMap<u32, usize> = HashMap::new();
    for t in targets.iter().filter(|t| has_shader_work(&t.action.base_name)) {
        *per_device.entry(t.device).or_insert(0) += 1;
    }
    let device = per_device.iter().max_by_key(|(d, n)| (**n, std::cmp::Reverse(**d))).map(|(d, _)| *d);
    (device, per_device.len())
}

/// Pipeline name as `get_shader_catalog query=pipelines` reports it: the debug name, else the handle
/// before " | " ("0x000001ad80729cd0 | VkPipeline" → "0x000001ad80729cd0").
fn pipeline_catalog_name(r: &QueueRange) -> &str {
    match &r.debug_name {
        Some(d) => d.as_str(),
        None => r.name.split(" | ").next().unwrap_or(&r.name).trim(),
    }
}

/// Run the analysis with default options except `frames`.
pub fn analyze_trace(
    mcp: &mut dyn ngfx_client::McpCall,
    store: &mut store::Store,
    trace: TraceId,
    frames: Option<u32>,
    progress: &mut dyn FnMut(&str, u64, u64, &str),
    cancel: &AtomicBool,
) -> Result<AnalysisReport> {
    analyze_trace_with(mcp, store, trace, &AnalyzeOptions { frames, ..AnalyzeOptions::default() }, progress, cancel)
}

/// Analyse an imported trace (progress phases "open", "metrics", "stalls", "series", "occupancy", "hotspots"). The trace's
/// analysis state is "partial" while running or after a failure / cancellation, "done" at the end.
pub fn analyze_trace_with(
    mcp: &mut dyn ngfx_client::McpCall,
    store: &mut store::Store,
    trace: TraceId,
    opts: &AnalyzeOptions,
    progress: &mut dyn FnMut(&str, u64, u64, &str),
    cancel: &AtomicBool,
) -> Result<AnalysisReport> {
    analyze_trace_workers(mcp, store, trace, opts, None, progress, cancel)
}

/// [`analyze_trace_with`] with the stall phase spread over `workers` (their processes open the trace while the
/// per-action values are read, then sample actions from a shared queue next to the analysis's own connection).
pub fn analyze_trace_workers(
    mcp: &mut dyn ngfx_client::McpCall,
    store: &mut store::Store,
    trace: TraceId,
    opts: &AnalyzeOptions,
    workers: Option<&AnalysisWorkers<'_>>,
    progress: &mut dyn FnMut(&str, u64, u64, &str),
    cancel: &AtomicBool,
) -> Result<AnalysisReport> {
    let mut ctx = Ctx { mcp, progress, cancel, tid: String::new() };
    let mut a = Analysis { trace, report: AnalysisReport::default(), warnings: Vec::new() };
    let r = a.run(&mut ctx, store, opts, workers);
    if a.alive(store).is_ok() {
        // this run's warnings replace earlier runs' (all of them when it completed); import warnings stay
        if let Err(e) = store.replace_analysis_warnings(trace, &a.warnings, r.is_ok()) {
            log::warn!("analyze: trace {trace}: recording warnings: {e}");
        }
        // shader display names (the occupancy phase may have read more metric names) and pass labels naming
        // their shaders (traces without debug names), from what is analysed now
        if let Err(e) = store.refresh_shader_names(trace) {
            log::warn!("analyze: trace {trace}: shader names: {e}");
        }
        match store.derive_pass_labels(trace) {
            Ok(n) => log::info!("analyze: trace {trace}: {n} pass labels name their shaders"),
            Err(e) => log::warn!("analyze: trace {trace}: deriving pass labels: {e}"),
        }
    }
    r.map(|()| a.report)
}

struct Analysis {
    trace: TraceId,
    report: AnalysisReport,
    warnings: Vec<String>,
}

/// A window action with what the calls need.
struct Target<'a> {
    action: &'a Action,
    device: u32,
    queue: u32,
}

impl Analysis {
    fn run(&mut self, ctx: &mut Ctx<'_>, store: &mut store::Store, opts: &AnalyzeOptions, workers: Option<&AnalysisWorkers<'_>>) -> Result<()> {
        let id = self.trace;
        ctx.check()?;
        let detail = store.trace_detail(id)?;
        let meta = detail.meta.clone();
        let actions = store.actions(id)?;
        let ranges = store.ranges(id)?;

        // ---- open ---------------------------------------------------------------------------------
        ctx.report("open", 0, 1, &format!("Opening {}", file_name(&meta.path)));
        let opened = ctx.mcp.call(T_OPEN, json!({ "path": meta.path }))?;
        ctx.tid = need(s(&opened, "trace_id"), "open_trace.trace_id")?.to_string();
        ctx.report("open", 1, 1, "Trace opened");

        // ---- metric resolution and window ---------------------------------------------------------
        ctx.check()?;
        ctx.report("metrics", 0, 0, "Reading the metric catalog");
        let occupancy: Vec<ShaderOccupancyMetric>;
        // metrics whose series are 0 over the whole trace (the metric load's catalog rule): never fetched
        let mut zero_metrics: HashSet<u32> = HashSet::new();
        let resolved = match ctx.list(T_CATALOG, json!({ "query": "metrics" }), crate::CATALOG_PAGE) {
            Ok(catalog) => {
                occupancy = resolve_shader_occupancy_metrics(&catalog);
                zero_metrics = crate::metrics_load::zero_metrics(&catalog);
                let (resolved, missing) = resolve_breakdown_metrics(&catalog);
                for m in &missing {
                    log::warn!("analyze: trace {id}: breakdown metric \"{m}\" not in the catalog; skipped");
                }
                if !missing.is_empty() {
                    self.warnings.push(format!(
                        "{} breakdown metric(s) are not in this trace's catalog: {}",
                        missing.len(),
                        missing.join(", ")
                    ));
                }
                self.report.metrics_missing = missing;
                store.set_breakdown_metrics(id, &resolved)?;
                resolved
            }
            Err(e) if skippable(&e) => {
                log::warn!("analyze: trace {id}: metric catalog failed, using the stored resolution: {e}");
                occupancy = resolve_shader_occupancy_stored(&detail.metrics);
                store.breakdown_metrics(id)?
            }
            Err(e) => return Err(e),
        };
        self.report.metrics_resolved = resolved.len();
        let keys: Vec<MetricKey> = resolved.iter().map(|m| m.key).collect();
        let has_values: HashSet<MetricKey> = detail.metrics.iter().filter(|m| m.has_values).map(|m| m.key).collect();
        let has_series: HashSet<MetricKey> = detail.metrics.iter().filter(|m| m.has_series).map(|m| m.key).collect();
        let value_metrics = keys.iter().filter(|k| !has_values.contains(k)).count();
        // per-shader occupancy series not read yet count as series (never-resident shaders are not fetched)
        let occ_state: HashMap<u32, ShaderOccupancyRecord> =
            store.shader_occupancy_state(id)?.into_iter().map(|r| (r.shader_index, r)).collect();
        self.report.occupancy_metrics = occupancy.len();
        self.report.occupancy_skipped_idle = occupancy.iter().filter(|m| m.trace_max_pct == Some(0.0)).count();
        let occ_pending = occupancy.iter().filter(|m| m.trace_max_pct != Some(0.0) && !occ_state.contains_key(&m.shader_index)).count();
        let series_metrics = keys.iter().filter(|k| !has_series.contains(k)).count() + occ_pending;
        let stall_done: HashSet<u32> = store.stall_analysed_actions(id)?.into_iter().collect();
        let cost = WindowCost {
            value_metrics,
            series_metrics,
            sample_ns: meta.sample_interval_ns.unwrap_or(0.0),
            stall_action_ms: WindowCost::stall_prior_ms(meta.duration_ns),
        };

        // an explicit window (`opts.window`), else the default one: the first covered frames
        let explicit = opts.window;
        let window = match explicit {
            Some((t0, t1)) => span_window(&detail.frames, &actions, meta.metric_coverage_end_ns, &cost, &stall_done, t0, t1),
            None => choose_window(
                &detail.frames,
                &actions,
                meta.duration_ns,
                meta.metric_coverage_end_ns,
                &cost,
                &stall_done,
                Some(opts.frames.unwrap_or(DEFAULT_MAX_FRAMES)),
                opts.budget_ms,
            ),
        };
        let Some(mut window) = window else {
            if let Some((t0, t1)) = explicit {
                log::warn!("analyze: trace {id}: window [{t0:.0}, {t1:.0}) ns has no metric coverage; nothing to analyse");
                self.report.window = meta.analysis.clone();
                return Ok(());
            }
            log::warn!("analyze: trace {id}: no frame with metric coverage; nothing to analyse");
            let st = AnalysisState { state: AnalysisStatus::Done, frames: 0, window_start_ns: None, window_end_ns: None, ..Default::default() };
            store.set_analysis_state(id, &st)?;
            self.report.window = st;
            return Ok(());
        };
        // Never shrink an earlier, larger window by default.
        if explicit.is_none() && opts.frames.is_none() && meta.analysis.state != AnalysisStatus::None && meta.analysis.frames > window.frames {
            if let Some(w) = choose_window(
                &detail.frames,
                &actions,
                meta.duration_ns,
                meta.metric_coverage_end_ns,
                &cost,
                &stall_done,
                Some(meta.analysis.frames),
                opts.budget_ms,
            ) {
                window = w;
            }
        }
        self.report.estimated_ms = window.estimated_ms;
        self.report.stall_estimate_ms = window.stall_ms;
        // the default window is the trace's `frames` / `window_*`; an explicit one leaves them as they are
        let mut state = match explicit {
            Some(_) => AnalysisState { state: AnalysisStatus::Partial, ..meta.analysis.clone() },
            None => AnalysisState {
                state: AnalysisStatus::Partial,
                frames: window.frames,
                window_start_ns: Some(window.start_ns),
                window_end_ns: Some(window.end_ns),
                ..Default::default()
            },
        };
        if explicit.is_some() {
            // one more analysed window (partial until this run finishes)
            store.set_analysis_status(id, AnalysisStatus::Partial)?;
            store.record_analysis_window(id, window.start_ns, window.end_ns, window.frames, false)?;
        } else {
            store.set_analysis_state(id, &state)?;
        }
        self.report.window = state.clone();
        log::info!(
            "analyze: trace {id}: window {} frames [{:.0}, {:.0}) ns, estimate {:.1} s ({} value metrics, {} series metrics, \
             stalls {:.1} s at {:.0} ms per action)",
            window.frames,
            window.start_ns,
            window.end_ns,
            window.estimated_ms / 1e3,
            value_metrics,
            series_metrics,
            window.stall_ms / 1e3,
            cost.stall_action_ms
        );

        let cov = meta.metric_coverage_end_ns.unwrap_or(f64::INFINITY);
        let queue_of: HashMap<u32, (u32, u32)> = detail.queues.iter().map(|q| (q.row, (q.device_index, q.queue_index))).collect();
        let targets: Vec<Target<'_>> = actions
            .iter()
            .filter(|a| a.start_ns >= window.start_ns && a.start_ns < window.end_ns && a.end_ns <= cov)
            .filter_map(|a| queue_of.get(&a.queue_row).map(|&(device, queue)| Target { action: a, device, queue }))
            .collect();
        self.report.window_actions = targets.len();

        // The stall workers open the trace while the per-action values are read (8–14 s each), when there is
        // shader work left to sample.
        // How many: the caller's maximum, fewer when the available RAM (the trace now open in this process) cannot
        // hold them (`model::analysis_stall_workers`).
        let extra = workers.map_or(0, |w| {
            let fit = w.ram.as_ref().map_or(w.count, |p| model::analysis_stall_workers((p.0)()));
            w.count.min(fit).saturating_sub(1)
        });
        let stall_work = targets.iter().any(|t| has_shader_work(&t.action.base_name) && !stall_done.contains(&t.action.id));
        let pool = StallPool::new(if stall_work { extra } else { 0 });
        let device = std::thread::scope(|scope| -> Result<Option<u32>> {
            if let Some(w) = workers.filter(|_| pool.extra > 0) {
                for k in 1..=pool.extra {
                    let (pool, path) = (&pool, meta.path.as_str());
                    scope.spawn(move || pool.worker(k, w.factory, path));
                }
            }
            // whatever happens, the workers stop before the scope joins them
            let _close = PoolClose(&pool);
            // ---- per-action values ----------------------------------------------------------------
            self.values(ctx, store, &targets, &resolved)?;
            // ---- stall samples ----------------------------------------------------------------------
            self.stalls(ctx, store, &targets, &ranges, cost.stall_action_ms, window.stall_ms, &pool, workers.and_then(|w| w.ram.as_ref()))
        })?;

        // ---- series: from the all-metrics store when the trace has its PM grid -------------------------
        let grid = self.grid(ctx, store)?;
        self.series(ctx, store, &resolved, &window, meta.sample_interval_ns.unwrap_or(0.0), grid.as_deref(), &zero_metrics)?;

        // ---- shaders in flight (per-shader warp occupancy series) -------------------------------------
        let occ_device = device.or_else(|| shader_device(&targets).0).unwrap_or(0);
        let occ_grid = grid.as_deref().filter(|_| opts.occupancy_from_store);
        // read from the trace start: an explicit window far after what is read is not worth the gap before it
        let occ_read_end = occ_state
            .values()
            .filter(|r| r.device_index == occ_device)
            .map(|r| r.checked_end_ns)
            .fold(None, |m: Option<f64>, e| Some(m.map_or(e, |m| m.min(e))))
            .unwrap_or(0.0);
        let occ_skip = explicit.is_some()
            && window.start_ns > occ_read_end
            && (window.end_ns - occ_read_end) > OCCUPANCY_EXTEND_FACTOR * (window.end_ns - window.start_ns);
        if occ_skip {
            log::info!(
                "analyze: trace {id}: occupancy read up to {occ_read_end:.0} ns, window starts at {:.0} ns: phase skipped",
                window.start_ns
            );
            ctx.report("occupancy", 0, 0, "Shaders in flight: not read this far (skipped for this window)");
        } else {
            self.occupancy(ctx, store, &occupancy, &occ_state, occ_device, &window, meta.sample_interval_ns.unwrap_or(0.0), occ_grid, &zero_metrics)?;
        }

        // ---- hot source lines -----------------------------------------------------------------------
        if opts.hotspots {
            if let Some(device) = device {
                self.hotspots(ctx, store, &window, device, explicit.is_some())?;
            }
        }

        ctx.check()?;
        state.state = AnalysisStatus::Done;
        if explicit.is_some() {
            store.set_analysis_status(id, AnalysisStatus::Done)?;
            store.record_analysis_window(id, window.start_ns, window.end_ns, window.frames, true)?;
        } else {
            store.set_analysis_state(id, &state)?;
        }
        self.report.window = state;
        ctx.report(
            "series",
            1,
            1,
            &format!(
                "Analysed {} frames: {} actions, {} with stall samples, hotspots of {} shaders",
                window.frames,
                targets.len(),
                self.report.stall_actions,
                self.report.hotspot_shaders
            ),
        );
        Ok(())
    }

    /// Error unless the trace still exists (it may be deleted while the job runs).
    fn alive(&self, store: &store::Store) -> Result<()> {
        match store.trace_complete(self.trace)? {
            Some(_) => Ok(()),
            None => Err(Error::Data(format!("trace {} was deleted during analysis", self.trace))),
        }
    }

    fn values(&mut self, ctx: &mut Ctx<'_>, store: &mut store::Store, targets: &[Target<'_>], resolved: &[ResolvedMetric]) -> Result<()> {
        let id = self.trace;
        let mut done: HashMap<MetricKey, HashSet<u32>> = HashMap::new();
        for m in resolved {
            done.insert(m.key, store.exact_value_actions(id, m.key)?.into_iter().collect());
        }
        let total: u64 = targets
            .iter()
            .map(|t| resolved.iter().filter(|m| done.get(&m.key).is_none_or(|d| !d.contains(&t.action.id))).count() as u64)
            .sum();
        ctx.report("metrics", 0, total, &format!("{} metrics × {} actions", resolved.len(), targets.len()));
        let mut buf: HashMap<MetricKey, Vec<(u32, Option<f64>)>> = HashMap::new();
        let mut buffered = 0usize;
        let mut failures: HashMap<MetricKey, u32> = HashMap::new();
        let mut disabled: HashSet<MetricKey> = HashSet::new();
        let mut calls = 0u64;
        let r = (|| -> Result<()> {
            for t in targets {
                for m in resolved {
                    if disabled.contains(&m.key) || done.get(&m.key).is_some_and(|d| d.contains(&t.action.id)) {
                        continue;
                    }
                    ctx.check()?;
                    let args = json!({
                        "query": "value",
                        "metric_index": m.key.metric_index,
                        "sub_metric_index": m.key.sub_index,
                        "range_selector": {
                            "type": "queue_range",
                            "device_index": t.device,
                            "queue_index": t.queue,
                            "queue_range_kind": "actions",
                            "queue_range_index": t.action.queue_range_index,
                        },
                    });
                    calls += 1;
                    match ctx.call(T_DATA, args) {
                        Ok(v) => {
                            failures.remove(&m.key);
                            // a ratio is 0 when its denominator is: nothing to measure in this action
                            let x = f(&v, "value").filter(|&x| !(m.is_ratio() && x == 0.0));
                            buf.entry(m.key).or_default().push((t.action.id, x));
                            buffered += 1;
                        }
                        // gt_result 5: beyond metric coverage → "no value"
                        Err(e) if is_gt_result(&e, 5) => {
                            buf.entry(m.key).or_default().push((t.action.id, None));
                            buffered += 1;
                        }
                        Err(e) => {
                            let e = Error::from(e);
                            if !skippable(&e) {
                                return Err(e);
                            }
                            self.report.value_errors += 1;
                            log::warn!("analyze: value {} action {}: {e}", m.name, t.action.id);
                            let n = failures.entry(m.key).or_insert(0);
                            *n += 1;
                            if *n >= MAX_KEY_FAILURES {
                                log::warn!("analyze: {} failed {n} times in a row; skipped for this run", m.name);
                                disabled.insert(m.key);
                            }
                        }
                    }
                    if calls % 200 == 0 {
                        ctx.report("metrics", calls, total, &m.name);
                    }
                }
                if buffered >= VALUE_FLUSH_ROWS {
                    self.alive(store)?;
                    flush_values(store, id, &mut buf)?;
                    buffered = 0;
                }
            }
            Ok(())
        })();
        self.report.value_calls += calls;
        // keep what was fetched, also on cancel or failure
        let flushed = flush_values(store, id, &mut buf);
        r?;
        flushed?;
        ctx.report("metrics", total, total, &format!("{calls} values"));
        Ok(())
    }

    /// Returns the device whose shaders were sampled (`None` when there was no shader work or the
    /// shader profiler is unavailable).
    ///
    /// Cost control: every action is a shader-profiler range switch (`prior_ms` each, as estimated in the
    /// window; `planned_ms` for the whole phase). With expensive switches actions shorter than
    /// `MIN_STALL_ACTION_NS` are skipped. After `STALL_PROBE_ACTIONS` actions the measured cost per action
    /// is checked (see `adapt_stall_plan`).
    ///
    /// Parallel: the actions go into `pool`'s queue; the analysis's own connection and the pool's worker
    /// processes (each with the trace open) take one action at a time, all its shaders on the same connection
    /// (GTAPI re-filters its samples on every range change, per process: the cost scales with processes).
    /// Results are written here, so the stored rows are the same whoever sampled the action.
    #[allow(clippy::too_many_arguments)]
    fn stalls(
        &mut self,
        ctx: &mut Ctx<'_>,
        store: &mut store::Store,
        targets: &[Target<'_>],
        ranges: &[QueueRange],
        prior_ms: f64,
        planned_ms: f64,
        pool: &StallPool,
        ram: Option<&RamProbe>,
    ) -> Result<Option<u32>> {
        let id = self.trace;
        ctx.check()?;
        let shader_targets: Vec<&Target<'_>> = targets.iter().filter(|t| has_shader_work(&t.action.base_name)).collect();
        // One device: the one running most of the window's shader work (shader indices are per device).
        let (device, devices) = shader_device(targets);
        let Some(device) = device else {
            ctx.report("stalls", 0, 0, "No shader work in the window");
            return Ok(None);
        };
        if devices > 1 {
            log::warn!("analyze: trace {id}: shader work on {devices} devices; stall samples only for device {device}");
        }
        ctx.report("stalls", 0, 0, "Reading the shader catalog");
        let catalog = |ctx: &mut Ctx<'_>, query: &str| ctx.list(T_SHADER_CATALOG, json!({ "device_index": device, "query": query }), PAGE);

        let types_raw = match catalog(ctx, "stall_reason_types") {
            Ok(v) => v,
            Err(e) if skippable(&e) => {
                log::warn!("analyze: trace {id}: stall reason types unavailable, stall samples skipped: {e}");
                self.warnings.push(format!("Shader profiler stall samples are not available: {e}"));
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let types: Vec<StallType> = types_raw
            .iter()
            .filter_map(|t| {
                let c = t.get("color_rgba").and_then(Value::as_array);
                let ch = |i: usize| c.and_then(|c| c.get(i)).and_then(Value::as_f64).unwrap_or(1.0) as f32;
                Some(StallType {
                    index: u32_of(t, "type_index")?,
                    name: s(t, "name").unwrap_or("").to_string(),
                    short_name: s(t, "short_name").unwrap_or("").to_string(),
                    color: [ch(0), ch(1), ch(2), ch(3)],
                })
            })
            .collect();
        store.set_stall_types(id, &types)?;

        let shaders_raw = match catalog(ctx, "shaders") {
            Ok(v) => v,
            Err(e) if skippable(&e) => {
                log::warn!("analyze: trace {id}: shader catalog unavailable, stall samples skipped: {e}");
                self.warnings.push(format!("Shader catalog not available; stall samples skipped: {e}"));
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let pipelines_raw = match catalog(ctx, "pipelines") {
            Ok(v) => v,
            Err(e) if skippable(&e) => {
                log::warn!("analyze: trace {id}: pipeline catalog unavailable; every action is analysed as mixed: {e}");
                Vec::new()
            }
            Err(e) => return Err(e),
        };
        // pipeline name → shader indices; shader → pipeline indices
        let mut by_name: HashMap<String, Vec<u32>> = HashMap::new();
        let mut shader_pipes: HashMap<u32, Vec<u32>> = HashMap::new();
        for p in &pipelines_raw {
            let sh: Vec<u32> = p
                .get("shader_indices")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_u64).filter_map(|x| u32::try_from(x).ok()).collect())
                .unwrap_or_default();
            if let Some(pi) = u32_of(p, "pipeline_index") {
                for &x in &sh {
                    shader_pipes.entry(x).or_default().push(pi);
                }
            }
            if let Some(n) = s(p, "name").map(str::trim).filter(|n| !n.is_empty()) {
                let e = by_name.entry(n.to_string()).or_default();
                for x in sh {
                    if !e.contains(&x) {
                        e.push(x);
                    }
                }
            }
        }
        let shaders: Vec<ShaderInfo> = shaders_raw
            .iter()
            .filter_map(|r| {
                let index = u32_of(r, "shader_index")?;
                Some(ShaderInfo {
                    index,
                    name: s(r, "name").unwrap_or("").to_string(),
                    stage: s(r, "type").unwrap_or("").to_string(),
                    file: s(r, "main_filename").unwrap_or("").to_string(),
                    pipelines: shader_pipes.get(&index).cloned().unwrap_or_default(),
                    display_name: String::new(),
                })
            })
            .collect();
        store.set_shaders(id, &shaders)?;
        // catalog pipeline names (debug name or handle): pass labels map a pipeline binding to its shaders
        let pipe_names: Vec<(u32, String)> = pipelines_raw
            .iter()
            .filter_map(|p| Some((u32_of(p, "pipeline_index")?, s(p, "name").map(str::trim).filter(|n| !n.is_empty())?.to_string())))
            .collect();
        store.set_shader_pipelines(id, &pipe_names)?;
        let all_shaders: Vec<u32> = shaders.iter().map(|s| s.index).collect();

        let pipeline_shaders = |a: &Action| -> Option<&Vec<u32>> {
            let r = ranges.get(a.pipeline? as usize).filter(|r| r.kind == RangeKind::Pipeline)?;
            by_name.get(pipeline_catalog_name(r))
        };
        let analysed: HashSet<u32> = store.stall_analysed_actions(id)?.into_iter().collect();
        let mut todo: Vec<&Target<'_>> =
            shader_targets.into_iter().filter(|t| t.device == device && !analysed.contains(&t.action.id)).collect();
        let before = todo.len();
        todo.retain(|t| stall_worthwhile(t.action, prior_ms));
        self.report.stall_skipped_short += (before - todo.len()) as u64;
        let mut total = todo.len() as u64;
        ctx.report("stalls", 0, total, &format!("{} shaders, {} actions to sample", shaders.len(), total));

        // one task per action: the shaders of its pipeline, or every shader when the pipeline is unknown
        let tasks: VecDeque<StallTask> = todo
            .iter()
            .enumerate()
            .map(|(k, t)| {
                let (list, mixed) = match pipeline_shaders(t.action) {
                    Some(l) => (l.clone(), false),
                    None => (all_shaders.clone(), true),
                };
                StallTask { k, action_id: t.action.id, device, queue: t.queue, qri: t.action.queue_range_index, shaders: list, mixed, attempt: 0 }
            })
            .collect();
        let mut run = StallRun::default();
        let started = Instant::now();
        // No time cap: the window was chosen by frame count and every frame in it gets stall samples
        // (the job is cancellable and resumable). Only actions too short to reach the sample threshold
        // are dropped once range switches turn out expensive (`adapt_stall_plan`).
        let _ = planned_ms;
        let allowance_ms = f64::INFINITY;
        let cancel = ctx.cancel;
        pool.start(tasks, device, &shaders_raw);
        let r = (|| -> Result<()> {
            let mut probed = false;
            let mut idle = false;
            let mut ram_poll = Instant::now();
            let mut last_change: Option<Instant> = None;
            loop {
                ctx.check()?;
                // the workers' results
                for msg in pool.messages(idle) {
                    if let Some(o) = self.stall_message(&mut run, pool, msg)? {
                        let label = todo[o.k].action.label.clone();
                        self.stall_outcome(store, &mut run, o)?;
                        ctx.report("stalls", run.done, total, &label);
                    }
                }
                if run.stop {
                    pool.clear();
                    run.main_only.clear();
                }
                // after the probe actions: drop what is not worth a range switch at the measured cost
                if !probed && run.costs.len() >= STALL_PROBE_ACTIONS {
                    probed = true;
                    let per_action = run.costs.iter().take(STALL_PROBE_ACTIONS).sum::<f64>() / STALL_PROBE_ACTIONS as f64;
                    self.report.stall_ms_per_action = per_action;
                    let mut q = lock(&pool.q);
                    let mut rest: Vec<&Target<'_>> = q.tasks.iter().map(|t| todo[t.k]).collect();
                    let n0 = rest.len();
                    self.adapt_stall_plan(&mut rest, 0, per_action, prior_ms, allowance_ms, started.elapsed().as_secs_f64() * 1e3);
                    let keep: HashSet<u32> = rest.iter().map(|t| t.action.id).collect();
                    q.tasks.retain(|t| keep.contains(&t.action_id));
                    total = total.saturating_sub((n0 - rest.len()) as u64);
                }
                // RAM floor: retire a worker when the available RAM falls under the metric load's floor
                if let Some(probe) = ram.filter(|_| pool.extra > 0 && ram_poll.elapsed() >= crate::metrics_load::RAM_POLL) {
                    ram_poll = Instant::now();
                    let allowed = pool.allowed.load(Ordering::SeqCst);
                    let free = (probe.0)();
                    let rested = last_change.is_none_or(|t| t.elapsed() >= Duration::from_millis(model::WORKER_CHANGE_INTERVAL_MS));
                    if allowed > 1 && rested && model::adjust_workers((run.alive + 1).min(allowed), pool.extra + 1, free) < 0 {
                        pool.allowed.store(allowed - 1, Ordering::SeqCst);
                        pool.cv.notify_all();
                        last_change = Some(Instant::now());
                        log::warn!(
                            "analyze: trace {id}: available RAM {:.1} GiB under the floor: retiring stall worker {}",
                            free.unwrap_or(0) as f64 / (1u64 << 30) as f64,
                            allowed - 1
                        );
                    }
                }
                // the analysis's own connection samples too
                let next = run.main_only.pop_front().or_else(|| if run.stop { None } else { pool.pop() });
                match next {
                    Some(t) => {
                        idle = false;
                        let o = sample_action(&mut |args| ctx.call(T_SHADER_PROFILE, args), &|| cancel.load(Ordering::Relaxed), &t)?;
                        let label = todo[o.k].action.label.clone();
                        self.stall_outcome(store, &mut run, o)?;
                        ctx.report("stalls", run.done, total, &label);
                    }
                    None if pool.in_flight.load(Ordering::SeqCst) == 0 => break,
                    None => idle = true,
                }
            }
            Ok(())
        })();
        // keep what the workers finished, also on cancel or failure
        pool.halt();
        for msg in pool.messages(false) {
            if let Ok(Some(o)) = self.stall_message(&mut run, pool, msg) {
                let _ = self.stall_outcome(store, &mut run, o);
            }
        }
        self.report.stall_workers = 1 + run.ready;
        if !run.costs.is_empty() {
            self.report.stall_ms_per_action = run.costs.iter().sum::<f64>() / run.costs.len() as f64;
        }
        if self.report.stall_actions > 0 {
            self.report.stall_wall_ms_per_action = started.elapsed().as_secs_f64() * 1e3 / self.report.stall_actions as f64;
        }
        log::info!(
            "analyze: trace {id}: stalls {:.1} s for {} actions on {} ngfx-mcp processes ({:.1} ms each per process, {:.1} ms wall; \
             planned {:.1} s at {prior_ms:.0} ms), skipped {} short and {} over budget",
            started.elapsed().as_secs_f64(),
            self.report.stall_actions,
            self.report.stall_workers,
            self.report.stall_ms_per_action,
            self.report.stall_wall_ms_per_action,
            planned_ms / 1e3,
            self.report.stall_skipped_short,
            self.report.stall_skipped_budget
        );
        let flushed = store.insert_action_stalls(id, &run.buf);
        // a budget-limited run: restate its coverage warning for the whole window (earlier runs' samples too)
        if let Some(i) = self.warnings.iter().position(|w| model::analysis_warning_kind(w) == Some("stall_coverage")) {
            let ms = model::stall_coverage_ms(&self.warnings[i]).unwrap_or(self.report.stall_ms_per_action);
            match store.stall_frame_coverage(id) {
                Ok((covered, frames)) if frames > 0 && covered >= frames => {
                    self.warnings.remove(i);
                }
                Ok((covered, frames)) if frames > 0 => self.warnings[i] = model::stall_coverage_warning(covered, frames, ms),
                Ok(_) => {}
                Err(e) => log::warn!("analyze: trace {id}: stall coverage: {e}"),
            }
        }
        match r {
            Err(Error::Data(m)) if m.contains("shader profiler") => {
                log::warn!("analyze: trace {id}: {m}; stall samples skipped");
                self.warnings.push("Shader profiler data is not available in this trace; stall samples skipped.".into());
                flushed?;
                return Ok(None);
            }
            other => other?,
        }
        flushed?;
        ctx.report("stalls", total, total, &format!("{} actions sampled", self.report.stall_actions));
        Ok(Some(device))
    }

    /// A message from a stall worker: an action's result to record (`Some`), or bookkeeping. A worker whose
    /// connection failed (timeout, I/O) stops and its action goes back to the queue once; the shader profiler
    /// being unavailable ends the phase.
    fn stall_message(&mut self, run: &mut StallRun, pool: &StallPool, msg: PoolMsg) -> Result<Option<ActionOutcome>> {
        match msg {
            PoolMsg::Ready(worker) => {
                log::info!("analyze: trace {}: stall worker {worker} has the trace open", self.trace);
                run.ready += 1;
                run.alive += 1;
                Ok(None)
            }
            PoolMsg::Gone { worker, error } => {
                log::warn!("analyze: trace {}: stall worker {worker} could not start: {error}", self.trace);
                Ok(None)
            }
            PoolMsg::Retired(worker) => {
                run.alive = run.alive.saturating_sub(1);
                log::info!("analyze: trace {}: stall worker {worker} retired (available RAM)", self.trace);
                Ok(None)
            }
            PoolMsg::MainOnly { worker, task } => {
                pool.in_flight.fetch_sub(1, Ordering::SeqCst);
                log::info!("analyze: trace {}: action {} left to the analysis's own connection by worker {worker} (shader not identified in its session)", self.trace, task.action_id);
                run.main_only.push_back(task);
                Ok(None)
            }
            PoolMsg::Done { worker, task, result } => {
                pool.in_flight.fetch_sub(1, Ordering::SeqCst);
                match result {
                    Ok(o) => Ok(Some(o)),
                    Err(Error::Data(m)) if m.contains("shader profiler") => Err(Error::Data(m)),
                    Err(e) if task.attempt == 0 && !pool.halted() => {
                        run.alive = run.alive.saturating_sub(1);
                        log::warn!("analyze: trace {}: stall worker {worker} failed on action {}: {e}; action requeued", self.trace, task.action_id);
                        pool.requeue(StallTask { attempt: task.attempt + 1, ..task });
                        Ok(None)
                    }
                    Err(e) => Err(e),
                }
            }
        }
    }

    /// Record one sampled action (buffered, written every `STALL_FLUSH_ACTIONS`).
    fn stall_outcome(&mut self, store: &mut store::Store, run: &mut StallRun, o: ActionOutcome) -> Result<()> {
        run.done += 1;
        run.costs.push(o.ms);
        self.report.stall_calls += o.calls;
        self.report.stall_errors += u64::from(o.failed);
        if o.ok == 0 && o.failed > 0 {
            run.failing += 1;
            if run.failing >= MAX_STALL_FAILURES && !run.stop {
                log::warn!("analyze: trace {}: {} actions in a row without stall samples; stopping", self.trace, run.failing);
                self.warnings.push("Stall samples could not be read for part of the analysis window.".into());
                run.stop = true;
            }
            return Ok(());
        }
        run.failing = 0;
        self.report.stall_actions += 1;
        self.report.mixed_actions += u64::from(o.record.mixed);
        self.report.stall_rows += o.record.shaders.iter().map(|s| s.reasons.len() as u64).sum::<u64>();
        run.buf.push(o.record);
        if run.buf.len() >= STALL_FLUSH_ACTIONS {
            self.alive(store)?;
            store.insert_action_stalls(self.trace, &run.buf)?;
            run.buf.clear();
        }
        Ok(())
    }

    /// After the probe actions `todo[..done]`: drop actions not worth a range switch at the measured cost,
    /// then, if the rest would overrun `allowance_ms`, keep only the whole frames that fit (at least the
    /// frame of the next action).
    fn adapt_stall_plan(&mut self, todo: &mut Vec<&Target<'_>>, done: usize, per_action: f64, prior_ms: f64, allowance_ms: f64, spent_ms: f64) {
        if per_action >= EXPENSIVE_SWITCH_MS && prior_ms < EXPENSIVE_SWITCH_MS {
            let before = todo.len();
            let rest: Vec<&Target<'_>> = todo.split_off(done);
            todo.extend(rest.into_iter().filter(|t| stall_worthwhile(t.action, per_action)));
            self.report.stall_skipped_short += (before - todo.len()) as u64;
        }
        let left = todo.len() - done;
        let affordable = ((allowance_ms - spent_ms) / per_action.max(1e-3)).floor().max(0.0) as usize;
        if left <= affordable {
            return;
        }
        let frame = |t: &Target<'_>| t.action.frame;
        let first_frame = todo.get(done).and_then(|t| frame(t));
        let keep = match (first_frame, todo.get(done + affordable).and_then(|t| frame(t))) {
            // whole frames: everything before the frame of the first unaffordable action, but at least
            // the frame the phase is in
            (Some(f0), Some(cut)) => {
                let last = cut.saturating_sub(1).max(f0);
                done + todo[done..].iter().take_while(|t| frame(t).is_some_and(|f| f <= last)).count()
            }
            _ => done + affordable.max(1),
        };
        let keep = keep.min(todo.len());
        let dropped = todo.len() - keep;
        todo.truncate(keep);
        self.report.stall_skipped_budget += dropped as u64;
        let frames: HashSet<u32> = todo.iter().filter_map(|t| frame(t)).collect();
        log::warn!(
            "analyze: trace {}: shader-profiler range switches cost {per_action:.0} ms per action (planned {prior_ms:.0}); \
             stall samples limited to {} actions ({} frames), {dropped} skipped",
            self.trace,
            todo.len(),
            frames.len()
        );
        self.warnings.push(format!(
            "Stall samples cover {} of the analysed frames: shader-profiler range switches cost about {per_action:.0} ms per \
             action on this trace. Re-run the analysis to sample the rest.",
            if frames.is_empty() { "part".to_string() } else { format!("{}", frames.len()) }
        ));
    }

    /// Hot source lines of every shader with stall samples in the window, over the window as a time
    /// range (`get_shader_profile query=hotspots_shader`), plus the shader's samples over the same range
    /// (`query=performance`) for "% of shader". All calls use the same range, so they stay cheap.
    /// Shaders already read for the same window are skipped; with `keep_read` (an explicit window) every shader
    /// already read over any window is (its lines keep their window: each record names it), so a window inside or
    /// next to an earlier one adds the shaders it is the first to see and never narrows what was read.
    fn hotspots(&mut self, ctx: &mut Ctx<'_>, store: &mut store::Store, window: &Window, device: u32, keep_read: bool) -> Result<()> {
        let id = self.trace;
        ctx.check()?;
        let (w0, w1) = (window.start_ns.max(0.0).floor(), window.end_ns.ceil());
        let done: HashSet<u32> = store
            .hotspot_shaders(id)?
            .into_iter()
            .filter(|&(_, s0, s1)| keep_read || ((s0 - w0).abs() < 1.0 && (s1 - w1).abs() < 1.0))
            .map(|(si, _, _)| si)
            .collect();
        let todo: Vec<u32> = store
            .shaders_with_samples(id, window.start_ns, window.end_ns)?
            .into_iter()
            .map(|x| x.0)
            .filter(|si| !done.contains(si))
            .collect();
        let total = todo.len() as u64;
        ctx.report("hotspots", 0, total, &format!("{total} shaders"));
        let range = json!({"type": "time_range", "start_ns": w0 as u64, "end_ns": w1 as u64});
        let mut buf: Vec<HotspotRecord> = Vec::new();
        let mut failing = 0u32;
        let r = (|| -> Result<()> {
            for (k, &si) in todo.iter().enumerate() {
                ctx.check()?;
                let perf = ctx.call(
                    T_SHADER_PROFILE,
                    json!({"device_index": device, "query": "performance", "kind": "shader", "shader_index": si, "range_selector": range}),
                );
                let hotspots = |ctx: &mut Ctx<'_>, source_type: &str| {
                    ctx.call(
                        T_SHADER_PROFILE,
                        json!({
                            "device_index": device,
                            "query": "hotspots_shader",
                            "shader_index": si,
                            "source_type": source_type,
                            "include_source_line_text": true,
                            "limit": HOTSPOT_LINES,
                            "range_selector": range,
                        }),
                    )
                };
                let both = perf.and_then(|p| {
                    let mut h = hotspots(ctx, "source")?;
                    // no source in the trace (shader compiled without debug info): the SPIR-V / DXIL lines,
                    // same range, so cheap. Their file is the module ("comp.10000.spv (hash)").
                    if h.get("available").and_then(Value::as_bool) != Some(false) && parse_hotspot_lines(&h).is_empty() {
                        match hotspots(ctx, "intermediate") {
                            Ok(ih) if !parse_hotspot_lines(&ih).is_empty() => h = ih,
                            Ok(_) => {}
                            // a failing fallback keeps the (empty) source answer
                            Err(e @ (ngfx_client::Error::Tool { .. } | ngfx_client::Error::Rpc { .. } | ngfx_client::Error::Protocol(_))) => {
                                log::warn!("analyze: intermediate hotspots of shader {si}: {e}");
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    Ok((p, h))
                });
                let (perf, hot) = match both {
                    Ok(x) => x,
                    Err(e) => {
                        let e = Error::from(e);
                        if !skippable(&e) {
                            return Err(e);
                        }
                        self.report.hotspot_errors += 1;
                        failing += 1;
                        log::warn!("analyze: hotspots of shader {si}: {e}");
                        if failing >= MAX_HOTSPOT_FAILURES {
                            log::warn!("analyze: trace {id}: hotspots failed for {failing} shaders in a row; stopping");
                            self.warnings.push("Shader source hotspots could not be read.".into());
                            break;
                        }
                        continue;
                    }
                };
                failing = 0;
                if hot.get("available").and_then(Value::as_bool) == Some(false) {
                    log::warn!("analyze: trace {id}: shader hotspots not available; phase skipped");
                    break;
                }
                let samples = perf.get("performance").and_then(|p| u(p, "sample_count")).unwrap_or(0);
                let sass = perf.get("performance").and_then(|p| p.get("sass_counters")).and_then(model::SassCounters::from_nsight);
                self.report.sass_shaders += u64::from(sass.is_some());
                let lines = parse_hotspot_lines(&hot);
                self.report.hotspot_shaders += 1;
                self.report.hotspot_lines += lines.len() as u64;
                buf.push(HotspotRecord {
                    shader_index: si,
                    samples,
                    total_lines: u(&hot, "total").map_or(lines.len() as u32, |t| t.min(u64::from(u32::MAX)) as u32),
                    window_start_ns: w0,
                    window_end_ns: w1,
                    lines,
                    sass,
                });
                ctx.report("hotspots", k as u64 + 1, total, &format!("shader {si}"));
            }
            Ok(())
        })();
        if !buf.is_empty() {
            self.alive(store)?;
            store.set_shader_hotspots(id, &buf)?;
        }
        r?;
        ctx.report("hotspots", total, total, &format!("{} shaders", self.report.hotspot_shaders));
        self.shader_lines(ctx, store, (w0, w1), &range, device, keep_read)
    }

    /// Every line with samples or executed instructions of each shader with stall samples in the window
    /// (`shader_lines::read_shader_lines`), same range as the hotspots. Shaders already read for the same window
    /// are skipped. A call the server does not answer (`Protocol`, e.g. a fixture recorded before this step) ends
    /// the step without a warning; 3 failing shaders in a row end it with one.
    fn shader_lines(&mut self, ctx: &mut Ctx<'_>, store: &mut store::Store, w: (f64, f64), range: &Value, device: u32, keep_read: bool) -> Result<()> {
        let id = self.trace;
        let done: HashSet<u32> = store
            .shader_line_shaders(id)?
            .into_iter()
            .filter(|&(_, s0, s1)| keep_read || ((s0 - w.0).abs() < 1.0 && (s1 - w.1).abs() < 1.0))
            .map(|(si, _, _)| si)
            .collect();
        let todo: Vec<u32> =
            store.shaders_with_samples(id, w.0, w.1)?.into_iter().map(|x| x.0).filter(|si| !done.contains(si)).collect();
        let total = todo.len() as u64;
        if total == 0 {
            return Ok(());
        }
        ctx.report("lines", 0, total, &format!("{total} shaders"));
        let mut buf: Vec<store::ShaderLinesRecord> = Vec::new();
        let mut failing = 0u32;
        let r = (|| -> Result<()> {
            for (k, &si) in todo.iter().enumerate() {
                ctx.check()?;
                match crate::shader_lines::read_shader_lines(ctx, device, si, range, w) {
                    Ok(Some(rec)) => {
                        failing = 0;
                        self.report.line_shaders += 1;
                        self.report.line_rows += rec.lines.len() as u64;
                        buf.push(rec);
                    }
                    Ok(None) => failing = 0,
                    Err(ngfx_client::Error::Protocol(e)) => {
                        log::warn!("analyze: trace {id}: per-line data of shader {si} not answered ({e}); step skipped");
                        break;
                    }
                    Err(e @ (ngfx_client::Error::Tool { .. } | ngfx_client::Error::Rpc { .. })) => {
                        self.report.line_errors += 1;
                        failing += 1;
                        log::warn!("analyze: per-line data of shader {si}: {e}");
                        if failing >= MAX_HOTSPOT_FAILURES {
                            self.warnings.push("Per-line shader data could not be read.".into());
                            break;
                        }
                    }
                    Err(e) => return Err(e.into()),
                }
                ctx.report("lines", k as u64 + 1, total, &format!("shader {si}"));
            }
            Ok(())
        })();
        if !buf.is_empty() {
            self.alive(store)?;
            store.set_shader_lines(id, &buf)?;
        }
        r?;
        ctx.report("lines", total, total, &format!("{} shaders, {} lines", self.report.line_shaders, self.report.line_rows));
        Ok(())
    }

    /// The trace's PM sample grid (`metric_timings`), read from the MCP and stored when the all-metrics load has
    /// not stored it yet. `None` when the trace has none or it cannot be read (the series are then paged into
    /// `samples` directly, as before the all-metrics store).
    fn grid(&mut self, ctx: &mut Ctx<'_>, store: &mut store::Store) -> Result<Option<Vec<(f64, f64)>>> {
        ctx.check()?;
        match crate::metrics_load::ensure_grid(ctx, store, self.trace) {
            Ok(g) if !g.is_empty() => Ok(Some(g)),
            Ok(_) => Ok(None),
            Err(e) if skippable(&e) => {
                log::warn!("analyze: trace {}: PM sample grid unavailable, series fetched directly: {e}", self.trace);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// True when the base series of `metric` is known to be zero over the trace: stored as such by the metric
    /// load, or (nothing stored yet) zero by the catalog maxima (`zero`), which is then recorded the same way.
    fn known_zero(&self, store: &mut store::Store, metric: u32, zero: &HashSet<u32>) -> Result<bool> {
        match store.metric_series_record(self.trace, metric)? {
            Some(r) if r.state == SeriesState::Zero => Ok(true),
            Some(r) if !r.coverage.is_empty() => Ok(false),
            _ if zero.contains(&metric) => {
                let mut rec = SeriesRecord::new(metric);
                rec.state = SeriesState::Zero;
                store.set_metric_series(self.trace, &rec)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Make the all-metrics store (`metric_values`) hold the base series (sub-metric 0) of `metric` over grid
    /// samples `[k0, k1)`: only the gaps of its stored coverage are fetched (`samples` pages by sample index,
    /// stored as the metric load stores them: f32, a ratio's 0/0 as no data, coverage merged with whatever the
    /// load stored meanwhile). Returns the samples fetched; `None` when a call failed (logged, series skipped).
    #[allow(clippy::too_many_arguments)]
    fn fill_base(
        &mut self,
        ctx: &mut Ctx<'_>,
        store: &mut store::Store,
        metric: u32,
        zero_no_data: bool,
        (k0, k1): (u32, u32),
        grid: u32,
        progress: (&str, &mut u64, u64, &str),
    ) -> Result<Option<u64>> {
        let id = self.trace;
        let (phase, done, est, msg) = progress;
        let mut rec = store.metric_series_record(id, metric)?.unwrap_or_else(|| SeriesRecord::new(metric));
        let mut fetched = 0u64;
        for (a, b) in rec.coverage.gaps(k0, k1) {
            let mut s0 = a;
            while s0 < b {
                ctx.check()?;
                let e0 = (s0 + PAGE).min(b);
                let args = json!({"query": "samples", "metric_index": metric, "sub_metric_index": 0, "offset": s0, "limit": e0 - s0});
                let payload = match ctx.call(T_DATA, args) {
                    Ok(p) => p,
                    Err(e) => {
                        let e = Error::from(e);
                        if !skippable(&e) {
                            return Err(e);
                        }
                        log::warn!("analyze: series of metric {metric} [{s0}, {e0}): {e}; skipped");
                        return Ok(None);
                    }
                };
                let Some(records) = payload.get("records").and_then(Value::as_array) else {
                    log::warn!("analyze: series of metric {metric}: page without records; skipped");
                    return Ok(None);
                };
                let rows: Vec<(u32, Option<f32>)> = records
                    .iter()
                    .filter_map(|r| Some((u32::try_from(u(r, "sample_index")?).ok()?, f(r, "value")?)))
                    .filter(|(i, _)| *i >= s0 && *i < e0)
                    .map(|(i, v)| (i, crate::metrics_load::stored_value(v, zero_no_data)))
                    .collect();
                for x in rows.iter().filter_map(|r| r.1) {
                    rec.max_value = Some(rec.max_value.map_or(f64::from(x), |m| m.max(f64::from(x))));
                }
                rec.coverage.insert(s0, e0);
                // a series shorter than the grid ends early: nothing beyond its end
                if let Some(t) = u(&payload, "total").and_then(|t| u32::try_from(t).ok()).filter(|&t| t < grid) {
                    rec.coverage.insert(t, grid);
                }
                self.alive(store)?;
                rec = store.store_metric_page(id, &rec, &rows)?;
                fetched += records.len() as u64;
                *done += records.len() as u64;
                ctx.report(phase, (*done).min(est), est, msg);
                s0 = e0;
            }
        }
        Ok(Some(fetched))
    }

    /// Per-shader warp occupancy series of `device` over the window ("Shaders in flight"), from where each
    /// shader's last read stopped (`next_offset`) up to the window end. Only non-zero samples are stored (a
    /// shader is resident for a small part of a frame); a series that is all zero in the window is recorded as
    /// read and empty. Shaders whose catalog max over the whole trace is 0 are never fetched.
    ///
    /// With the trace's PM grid, "Occupancy %" is read from the all-metrics store: its base sub-metric "Avg Warps"
    /// (fetched there first where missing, as the breakdown series) × 100 / the warp slots per SM, which is how
    /// Nsight defines it (`pct_of_peak_sustained`; equal to the fetched sub-metric within f32 rounding). Without a
    /// grid the "Occupancy %" sub-metric is paged, each page writing the shader's progress and its samples in one
    /// transaction, so a cancelled run resumes per page.
    #[allow(clippy::too_many_arguments)]
    fn occupancy(
        &mut self,
        ctx: &mut Ctx<'_>,
        store: &mut store::Store,
        metrics: &[ShaderOccupancyMetric],
        state: &HashMap<u32, ShaderOccupancyRecord>,
        device: u32,
        window: &Window,
        sample_ns: f64,
        grid: Option<&[(f64, f64)]>,
        zero: &HashSet<u32>,
    ) -> Result<()> {
        let id = self.trace;
        ctx.check()?;
        let sample_ns = if sample_ns > 0.0 { sample_ns } else { 10_000.0 };
        let tolerance = sample_ns.max(1_000.0);
        let todo: Vec<(&ShaderOccupancyMetric, Option<&ShaderOccupancyRecord>)> = metrics
            .iter()
            .filter(|m| m.device_index == device && m.trace_max_pct != Some(0.0))
            .map(|m| (m, state.get(&m.shader_index)))
            .filter(|(_, st)| st.is_none_or(|st| st.checked_end_ns + tolerance < window.end_ns))
            .collect();
        let est: u64 = todo
            .iter()
            .map(|(_, st)| ((window.end_ns - st.map_or(0.0, |s| s.checked_end_ns)).max(0.0) / sample_ns).ceil() as u64 + 1)
            .sum();
        ctx.report("occupancy", 0, est, &format!("{} shaders", todo.len()));
        let mut done = 0u64;
        let mut failing = 0u32;
        for (i, (m, st)) in todo.iter().enumerate() {
            ctx.check()?;
            let msg = format!("{} ({}/{})", model::shader_entry_name(&m.name), i + 1, todo.len());
            let mut rec = match st {
                Some(s) => ShaderOccupancyRecord { key: m.key, name: m.name.clone(), full_id: m.full_id.clone(), max_warps: m.max_warps, ..(*s).clone() },
                None => ShaderOccupancyRecord {
                    shader_index: m.shader_index,
                    device_index: m.device_index,
                    key: m.key,
                    name: m.name.clone(),
                    full_id: m.full_id.clone(),
                    max_warps: m.max_warps,
                    next_offset: 0,
                    checked_end_ns: 0.0,
                    nonzero: 0,
                    peak_pct: 0.0,
                },
            };
            let ok = match grid.filter(|_| m.max_warps > 0.0) {
                Some(g) => self.occupancy_from_store(ctx, store, m, &mut rec, window, g, zero, (&mut done, est, &msg))?,
                None => self.occupancy_paged(ctx, store, m, &mut rec, window, sample_ns, (&mut done, est, &msg))?,
            };
            if ok {
                failing = 0;
                self.report.occupancy_series += 1;
                if rec.nonzero == 0 {
                    self.report.occupancy_empty += 1;
                }
            } else {
                failing += 1;
                if failing >= MAX_OCCUPANCY_FAILURES {
                    log::warn!("analyze: trace {id}: occupancy series failed for {failing} shaders in a row; stopping");
                    self.warnings.push("Per-shader occupancy (Shaders in flight) could not be read completely.".into());
                    break;
                }
            }
        }
        log::info!(
            "analyze: trace {id}: occupancy of {} shaders on device {device} ({} never resident, not fetched; {} from the \
             all-metrics store as stored, {} base samples fetched): {} samples, {} non-zero, {} empty in the window",
            self.report.occupancy_series,
            self.report.occupancy_skipped_idle,
            self.report.occupancy_reused,
            self.report.occupancy_fetched,
            self.report.occupancy_samples,
            self.report.occupancy_nonzero,
            self.report.occupancy_empty
        );
        ctx.report("occupancy", est, est, &format!("{} shaders", self.report.occupancy_series));
        Ok(())
    }

    /// One shader's occupancy over grid samples `[next_offset, window end]` from the all-metrics store. False when
    /// its base series could not be fetched.
    #[allow(clippy::too_many_arguments)]
    fn occupancy_from_store(
        &mut self,
        ctx: &mut Ctx<'_>,
        store: &mut store::Store,
        m: &ShaderOccupancyMetric,
        rec: &mut ShaderOccupancyRecord,
        window: &Window,
        g: &[(f64, f64)],
        zero: &HashSet<u32>,
        progress: (&mut u64, u64, &str),
    ) -> Result<bool> {
        let id = self.trace;
        let (done, est, msg) = progress;
        let base = m.key.metric_index;
        let k1 = grid_end(g, window.end_ns);
        let k0 = u32::try_from(rec.next_offset).unwrap_or(u32::MAX).min(k1);
        let is_zero = self.known_zero(store, base, zero)?;
        if !is_zero {
            match self.fill_base(ctx, store, base, false, (k0, k1), g.len() as u32, ("occupancy", &mut *done, est, msg))? {
                Some(fetched) => {
                    self.report.occupancy_fetched += fetched;
                    if fetched == 0 {
                        self.report.occupancy_reused += 1;
                    }
                }
                None => {
                    self.report.occupancy_errors += 1;
                    return Ok(false);
                }
            }
        } else {
            self.report.occupancy_reused += 1;
        }
        let rows: Vec<(f64, f64, f64)> = if is_zero {
            Vec::new()
        } else {
            store
                .metric_base_rows(id, base, k0, k1)?
                .into_iter()
                .filter_map(|(s0, e0, v)| {
                    let pct = v? * 100.0 / m.max_warps;
                    (pct > 0.0 && pct.is_finite()).then_some((s0, e0, pct))
                })
                .collect()
        };
        let read = u64::from(k1 - k0);
        rec.next_offset = u64::from(k1);
        rec.checked_end_ns = rec.checked_end_ns.max(g.get(k1 as usize - 1).map_or(0.0, |x| x.1));
        if k1 as usize >= g.len() {
            // the grid ends at or before the window end: nothing more to read
            rec.checked_end_ns = rec.checked_end_ns.max(window.end_ns);
        }
        rec.nonzero += rows.len() as u64;
        rec.peak_pct = rows.iter().fold(rec.peak_pct, |p, r| p.max(r.2));
        self.report.occupancy_samples += read;
        self.report.occupancy_nonzero += rows.len() as u64;
        self.alive(store)?;
        store.set_shader_occupancy(id, rec, &rows)?;
        ctx.report("occupancy", (*done).min(est), est, msg);
        Ok(true)
    }

    /// One shader's "Occupancy %" paged from the MCP (no PM grid). False when nothing could be read.
    #[allow(clippy::too_many_arguments)]
    fn occupancy_paged(
        &mut self,
        ctx: &mut Ctx<'_>,
        store: &mut store::Store,
        m: &ShaderOccupancyMetric,
        rec: &mut ShaderOccupancyRecord,
        window: &Window,
        sample_ns: f64,
        progress: (&mut u64, u64, &str),
    ) -> Result<bool> {
        let id = self.trace;
        let (done, est, msg) = progress;
        let mut ok = false;
        loop {
            ctx.check()?;
            let remaining = ((window.end_ns - rec.checked_end_ns).max(0.0) / sample_ns).ceil() as u64 + 16;
            let args = json!({
                "query": "samples",
                "metric_index": m.key.metric_index,
                "sub_metric_index": m.key.sub_index,
                "offset": rec.next_offset,
                "limit": remaining.clamp(1, u64::from(PAGE)),
            });
            let payload = match ctx.call(T_DATA, args) {
                Ok(p) => p,
                Err(e) => {
                    let e = Error::from(e);
                    if !skippable(&e) {
                        return Err(e);
                    }
                    self.report.occupancy_errors += 1;
                    log::warn!("analyze: occupancy of shader {} ({}): {e}; skipped", m.shader_index, m.name);
                    break;
                }
            };
            let Some(records) = payload.get("records").and_then(Value::as_array) else {
                self.report.occupancy_errors += 1;
                log::warn!("analyze: occupancy of shader {}: page without records; skipped", m.shader_index);
                break;
            };
            ok = true;
            let mut rows = Vec::new();
            for r in records {
                let (Some((s0, e0)), Some(v)) = (crate::time_range(r, "time_range"), f(r, "value")) else { continue };
                rec.checked_end_ns = rec.checked_end_ns.max(e0);
                if v > 0.0 && v.is_finite() {
                    rows.push((s0, e0, v));
                    rec.peak_pct = rec.peak_pct.max(v);
                }
            }
            let got = records.len() as u64;
            rec.next_offset += got;
            rec.nonzero += rows.len() as u64;
            *done += got;
            self.report.occupancy_samples += got;
            self.report.occupancy_fetched += got;
            self.report.occupancy_nonzero += rows.len() as u64;
            let total = u(&payload, "total");
            let ended = total.is_some_and(|t| rec.next_offset >= t);
            if ended {
                // the series ended before the window did (metric coverage end): nothing more to read
                rec.checked_end_ns = rec.checked_end_ns.max(window.end_ns);
            }
            self.alive(store)?;
            store.set_shader_occupancy(id, rec, &rows)?;
            ctx.report("occupancy", (*done).min(est), est, msg);
            if got == 0 || ended || rec.checked_end_ns >= window.end_ns {
                break;
            }
        }
        Ok(ok)
    }

    /// Breakdown series over the window into `samples` (the breakdown readers' table), each continued from where
    /// its stored samples end.
    ///
    /// One copy per series: with the trace's PM grid, a base series (sub-metric 0) lives in the all-metrics store
    /// (`metric_values`, shared with the metric load). Only the grid samples it does not hold yet are fetched,
    /// into it, then the window part is copied into `samples`, so fetched and reused series give the same rows.
    /// Series known to be zero (catalog max 0) are written as zeros without a fetch. Without a grid, and for a
    /// non-zero sub-metric other than the base (the load stores only the base), the series is paged into
    /// `samples` directly.
    #[allow(clippy::too_many_arguments)]
    fn series(
        &mut self,
        ctx: &mut Ctx<'_>,
        store: &mut store::Store,
        resolved: &[ResolvedMetric],
        window: &Window,
        sample_ns: f64,
        grid: Option<&[(f64, f64)]>,
        zero: &HashSet<u32>,
    ) -> Result<()> {
        let id = self.trace;
        let sample_ns = if sample_ns > 0.0 { sample_ns } else { 10_000.0 };
        let tolerance = sample_ns.max(1_000.0);
        // the window's grid samples (the series are copied into `samples` per window, so a window anywhere in the
        // trace reads only itself; without a grid a series is paged from its stored end, i.e. from the trace start)
        let (g0, g1) = grid.map_or((0, 0), |g| (g.partition_point(|&(_, e)| e <= window.start_ns) as u32, grid_end(g, window.end_ns)));
        // (metric, samples already stored, where they end)
        let mut todo: Vec<(&ResolvedMetric, u64, f64)> = Vec::new();
        for m in resolved {
            let (n, end) = store.series_extent(id, m.key)?;
            let end = end.unwrap_or(0.0);
            let needed = match grid {
                Some(_) if m.key.sub_index == 0 || zero.contains(&m.key.metric_index) => store.samples_missing(id, m.key, g0, g1)? > 0,
                _ => n == 0 || end + tolerance < window.end_ns,
            };
            if needed {
                todo.push((m, n, end));
            }
        }
        self.report.series_metrics = todo.len();
        let est: u64 = todo
            .iter()
            .map(|(m, _, end)| match grid {
                Some(_) if m.key.sub_index == 0 => u64::from(g1 - g0),
                _ => ((window.end_ns - end).max(0.0) / sample_ns).ceil() as u64 + 1,
            })
            .sum();
        let mut done = 0u64;
        ctx.report("series", 0, est, &format!("{} series", todo.len()));
        for (i, (m, n0, end0)) in todo.iter().enumerate() {
            ctx.check()?;
            let msg = format!("{} ({}/{})", m.name, i + 1, todo.len());
            if let Some(g) = grid {
                // the window's grid samples that `samples` lacks
                let (k0, k1) = (g0, g1.min(g.len() as u32));
                let mi = m.key.metric_index;
                if self.known_zero(store, mi, zero)? {
                    self.report.series_reused += 1;
                    let n = store.copy_missing_metric_values_to_samples(id, m.key, k0, k1, true)?;
                    self.report.series_copied += n;
                    done += n;
                    ctx.report("series", done.min(est), est, &msg);
                    continue;
                }
                if m.key.sub_index == 0 {
                    let zero_no_data = model::zero_is_no_data(&m.name, &m.full_id);
                    let Some(fetched) = self.fill_base(ctx, store, mi, zero_no_data, (k0, k1), g.len() as u32, ("series", &mut done, est, &msg))? else {
                        continue;
                    };
                    self.report.series_samples += fetched;
                    if fetched == 0 {
                        self.report.series_reused += 1;
                    }
                    let n = store.copy_missing_metric_values_to_samples(id, m.key, k0, k1, false)?;
                    self.report.series_copied += n;
                    if fetched == 0 {
                        done += n;
                    }
                    ctx.report("series", done.min(est), est, &msg);
                    continue;
                }
            }
            self.page_series(ctx, store, m, (*n0, *end0), window, sample_ns, (&mut done, est, &msg))?;
        }
        Ok(())
    }

    /// One breakdown series paged from the MCP straight into `samples`, from offset `n0` (its stored samples, which
    /// end at `end0`) until the window end.
    #[allow(clippy::too_many_arguments)]
    fn page_series(
        &mut self,
        ctx: &mut Ctx<'_>,
        store: &mut store::Store,
        m: &ResolvedMetric,
        (n0, end0): (u64, f64),
        window: &Window,
        sample_ns: f64,
        progress: (&mut u64, u64, &str),
    ) -> Result<()> {
        let id = self.trace;
        let (done, est, msg) = progress;
        let mut offset = n0;
        let mut last_end = end0;
        loop {
            ctx.check()?;
            let remaining = ((window.end_ns - last_end).max(0.0) / sample_ns).ceil() as u64 + 16;
            let limit = remaining.clamp(1, u64::from(PAGE));
            let args = json!({
                "query": "samples",
                "metric_index": m.key.metric_index,
                "sub_metric_index": m.key.sub_index,
                "offset": offset,
                "limit": limit,
            });
            let payload = match ctx.call(T_DATA, args) {
                Ok(p) => p,
                Err(e) => {
                    let e = Error::from(e);
                    if !skippable(&e) {
                        return Err(e);
                    }
                    log::warn!("analyze: series {}: {e}; skipped", m.name);
                    break;
                }
            };
            let Some(records) = payload.get("records").and_then(Value::as_array) else {
                log::warn!("analyze: series {}: page without records; skipped", m.name);
                break;
            };
            let mut rows = Vec::with_capacity(records.len());
            for r in records {
                let (Some((s0, e0)), Some(v)) = (crate::time_range(r, "time_range"), f(r, "value")) else { continue };
                rows.push((s0, e0, v));
                last_end = last_end.max(e0);
            }
            self.alive(store)?;
            store.insert_samples(id, m.key, &rows)?;
            let got = records.len() as u64;
            offset += got;
            *done += got;
            self.report.series_samples += got;
            ctx.report("series", (*done).min(est), est, msg);
            let total = u(&payload, "total");
            if got == 0 || last_end >= window.end_ns || total.is_some_and(|t| offset >= t) {
                break;
            }
        }
        Ok(())
    }
}

/// End (exclusive) of the grid samples up to the one holding `end_ns`: the first sample ending at or after it,
/// included; the whole grid when it ends before.
fn grid_end(g: &[(f64, f64)], end_ns: f64) -> u32 {
    g.iter().position(|&(_, e)| e >= end_ns).map_or(g.len(), |k| k + 1) as u32
}

/// `hotspots_shader` records → lines (hottest first, as Nsight orders them). `pct_of_shader` and the
/// stall `pct`s are left at 0 (the store recomputes them on read).
pub fn parse_hotspot_lines(payload: &Value) -> Vec<model::HotspotLine> {
    let Some(records) = payload.get("records").and_then(Value::as_array) else { return Vec::new() };
    records
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let perf = r.get("performance")?;
            let loc = r.get("source_location");
            let stalls = perf
                .get("stall_reasons")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| Some(model::StallReason { type_index: u32_of(x, "type_index")?, samples: u(x, "sample_count")?, pct: 0.0, est_cycles: None }))
                        .filter(|x| x.samples > 0)
                        .collect()
                })
                .unwrap_or_default();
            Some(model::HotspotLine {
                rank: u32_of(r, "hotspot_index").unwrap_or(i as u32),
                file: loc.and_then(|l| s(l, "file_name")).unwrap_or("").to_string(),
                line: loc.and_then(|l| u32_of(l, "line_number")),
                line_text: loc.and_then(|l| l.get("source_line")).and_then(|x| s(x, "text")).map(str::to_string),
                samples: u(perf, "sample_count").unwrap_or(0),
                pct_of_shader: 0.0,
                pct_of_total: f(perf, "percent_of_total").unwrap_or(0.0),
                stalls,
                sass: perf.get("sass_counters").and_then(model::SassCounters::from_nsight),
            })
        })
        .collect()
}

// ------------------------------------------------------------------------------------------------
// Stall phase over several ngfx-mcp processes
// ------------------------------------------------------------------------------------------------

/// One action to sample: every shader of its list on the same range (one range switch).
#[derive(Debug, Clone)]
struct StallTask {
    /// Index in the phase's action list.
    k: usize,
    action_id: u32,
    device: u32,
    queue: u32,
    qri: u32,
    shaders: Vec<u32>,
    mixed: bool,
    /// Times a worker's connection failed on it (it goes back to the queue once).
    attempt: u32,
}

/// What sampling one action gave.
#[derive(Debug)]
struct ActionOutcome {
    k: usize,
    record: ActionStallRecord,
    ok: u32,
    failed: u32,
    calls: u64,
    /// Time spent on the action by the process that sampled it, ms.
    ms: f64,
}

/// Sample one action: `get_shader_profile query=performance` for each shader of the task on the action's range,
/// through `call` (one connection). Skippable call errors are counted and logged; a range without any sample ends
/// the action early; Nsight saying the profiler data is unavailable is an `Error::Data` ending the phase; any other
/// error (timeout, I/O, cancel) is returned.
fn sample_action(
    call: &mut dyn FnMut(Value) -> std::result::Result<Value, ngfx_client::Error>,
    stop: &dyn Fn() -> bool,
    t: &StallTask,
) -> Result<ActionOutcome> {
    let started = Instant::now();
    let mut kept: Vec<ShaderSamples> = Vec::new();
    let (mut ok, mut failed, mut calls) = (0u32, 0u32, 0u64);
    // calls on the same range stay consecutive (range changes update GTAPI state)
    for &si in &t.shaders {
        if stop() {
            return Err(Error::Cancelled);
        }
        let args = json!({
            "device_index": t.device,
            "query": "performance",
            "kind": "shader",
            "shader_index": si,
            "range_selector": {
                "type": "queue_range",
                "queue_range_kind": "actions",
                "queue_index": t.queue,
                "queue_range_index": t.qri,
                "device_index": t.device,
            },
        });
        calls += 1;
        let v = match call(args) {
            Ok(v) => v,
            Err(e) => {
                let e = Error::from(e);
                if !skippable(&e) {
                    return Err(e);
                }
                failed += 1;
                log::warn!("analyze: shader profile action {} shader {si}: {e}", t.action_id);
                continue;
            }
        };
        if v.get("available").and_then(Value::as_bool) == Some(false) {
            return Err(Error::Data("shader profiler data is not available in this trace".into()));
        }
        ok += 1;
        let perf = v.get("performance");
        let n = perf.and_then(|p| u(p, "sample_count")).unwrap_or(0);
        if n > 0 {
            let reasons: Vec<(u32, u32)> = perf
                .and_then(|p| p.get("stall_reasons"))
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|r| {
                            let c = u(r, "sample_count")?;
                            Some((u32_of(r, "type_index")?, c.min(u64::from(u32::MAX)) as u32))
                        })
                        .filter(|r| r.1 > 0)
                        .collect()
                })
                .unwrap_or_default();
            kept.push(ShaderSamples { shader_index: si, samples: n.min(u64::from(u32::MAX)) as u32, reasons });
        }
        // nothing sampled in this range at all: the other shaders have nothing either
        let range_total = v.get("sample_summary").and_then(|x| u(x, "total_sample_count"));
        if range_total == Some(0) {
            break;
        }
    }
    Ok(ActionOutcome {
        k: t.k,
        record: ActionStallRecord { action_id: t.action_id, mixed: t.mixed, shaders: kept },
        ok,
        failed,
        calls,
        ms: started.elapsed().as_secs_f64() * 1e3,
    })
}

/// Stall-phase bookkeeping on the coordinating thread.
#[derive(Default)]
struct StallRun {
    buf: Vec<ActionStallRecord>,
    /// Actions in a row whose calls all failed.
    failing: u32,
    /// Results recorded.
    done: u64,
    /// Per-action cost in the process that sampled it, ms, in completion order.
    costs: Vec<f64>,
    /// Too many failing actions: sample nothing more.
    stop: bool,
    /// Workers that opened the trace, and of those still sampling.
    ready: usize,
    alive: usize,
    /// Actions only the analysis's own connection can sample (a shader a worker's session does not identify).
    main_only: VecDeque<StallTask>,
}

/// A worker's message to the coordinating thread.
enum PoolMsg {
    /// Trace open, ready for actions.
    Ready(usize),
    /// Could not start (spawn or open failed).
    Gone { worker: usize, error: String },
    /// Stopped for the RAM floor.
    Retired(usize),
    /// One action's result (a connection failure stops the worker: the coordinator requeues the action).
    Done { worker: usize, task: StallTask, result: Result<ActionOutcome> },
    /// An action with a shader the worker's session cannot identify: for the analysis's own connection.
    MainOnly { worker: usize, task: StallTask },
}

struct PoolQueue {
    tasks: VecDeque<StallTask>,
    /// The analysis session's shader catalog, set with the tasks: `(device, identity → shader index)`.
    shaders: Option<Arc<(u32, HashMap<String, u32>)>>,
    closed: bool,
}

/// What identifies a shader across ngfx-mcp sessions. The shader catalog's order is not stable between sessions
/// (rt_scene trace 4: `vert_2` and `frag_1` swap indices 31 and 32 in about one session in three; pipeline indices
/// differ every time), so a worker maps the analysis session's shader indices to its own by this key.
fn shader_key(r: &Value) -> String {
    format!(
        "{}|{}|{}|{}",
        s(r, "type").unwrap_or(""),
        s(r, "name").unwrap_or(""),
        s(r, "main_filename").unwrap_or(""),
        s(r, "shader_module_hash").unwrap_or("")
    )
}

/// Shader identity → index of a catalog, for the keys that occur once.
fn unique_shader_keys(shaders: &[Value]) -> HashMap<String, u32> {
    let mut seen: HashMap<String, Option<u32>> = HashMap::new();
    for r in shaders {
        if let Some(i) = u32_of(r, "shader_index") {
            seen.entry(shader_key(r)).and_modify(|x| *x = None).or_insert(Some(i));
        }
    }
    seen.into_iter().filter_map(|(k, v)| Some((k, v?))).collect()
}

/// A worker session's shader index for each of the analysis session's (only shaders identified in both).
fn shader_map(main: &HashMap<String, u32>, worker: &HashMap<String, u32>) -> HashMap<u32, u32> {
    main.iter().filter_map(|(k, &m)| Some((m, *worker.get(k)?))).collect()
}

/// The stall phase's action queue, shared by the analysis's own connection (the coordinating thread, which also
/// writes every result) and `extra` worker threads, each owning an ngfx-mcp process with the trace open.
struct StallPool {
    extra: usize,
    q: Mutex<PoolQueue>,
    cv: Condvar,
    /// Set when the phase ends or is cancelled: interrupts the workers' calls (their connections' cancel flag).
    stop: Arc<AtomicBool>,
    /// Worker ids at or above this stop before their next action (RAM floor); ids are 1..=extra.
    allowed: AtomicUsize,
    /// Actions taken by workers whose result the coordinator has not received yet.
    in_flight: AtomicUsize,
    tx: Mutex<mpsc::Sender<PoolMsg>>,
    rx: Mutex<mpsc::Receiver<PoolMsg>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl StallPool {
    fn new(extra: usize) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            extra,
            q: Mutex::new(PoolQueue { tasks: VecDeque::new(), shaders: None, closed: false }),
            cv: Condvar::new(),
            stop: Arc::new(AtomicBool::new(false)),
            allowed: AtomicUsize::new(extra + 1),
            in_flight: AtomicUsize::new(0),
            tx: Mutex::new(tx),
            rx: Mutex::new(rx),
        }
    }

    /// Queue the phase's actions (in time order) with the analysis session's shader catalog of `device`; the
    /// workers map it to their own sessions' and start taking them.
    fn start(&self, tasks: VecDeque<StallTask>, device: u32, shaders: &[Value]) {
        let mut q = lock(&self.q);
        q.tasks.extend(tasks);
        q.shaders = Some(Arc::new((device, unique_shader_keys(shaders))));
        drop(q);
        self.cv.notify_all();
    }

    /// Next action for the analysis's own connection.
    fn pop(&self) -> Option<StallTask> {
        lock(&self.q).tasks.pop_front()
    }

    fn requeue(&self, t: StallTask) {
        lock(&self.q).tasks.push_front(t);
        self.cv.notify_all();
    }

    /// Drop the actions not taken yet.
    fn clear(&self) {
        lock(&self.q).tasks.clear();
    }

    /// End of the phase (or of the job): queue closed, workers' calls interrupted.
    fn halt(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let mut q = lock(&self.q);
        q.closed = true;
        q.tasks.clear();
        drop(q);
        self.cv.notify_all();
    }

    fn halted(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// The workers' messages so far; with `wait`, first wait up to 100 ms for one.
    fn messages(&self, wait: bool) -> Vec<PoolMsg> {
        let rx = lock(&self.rx);
        let mut out = Vec::new();
        if wait {
            if let Ok(m) = rx.recv_timeout(Duration::from_millis(100)) {
                out.push(m);
            }
        }
        out.extend(rx.try_iter());
        out
    }

    fn send(&self, m: PoolMsg) {
        let _ = lock(&self.tx).send(m);
    }

    /// Worker `id` (1..=extra): open the trace on its own connection, then sample actions until the queue closes.
    fn worker(&self, id: usize, factory: &WorkerFactory<'_>, path: &str) {
        let mut mcp = match factory(Arc::clone(&self.stop)) {
            Ok(m) => m,
            Err(e) => return self.send(PoolMsg::Gone { worker: id, error: e.to_string() }),
        };
        let opened = mcp.call(T_OPEN, json!({ "path": path })).map_err(Error::from);
        let tid = match opened.and_then(|o| need(s(&o, "trace_id").map(str::to_string), "open_trace.trace_id")) {
            Ok(t) => t,
            Err(_) if self.halted() => return,
            Err(e) => return self.send(PoolMsg::Gone { worker: id, error: e.to_string() }),
        };
        let call = |mcp: &mut Box<dyn ngfx_client::McpCall + Send>, tool: &str, mut args: Value| {
            if let Value::Object(m) = &mut args {
                m.insert("trace_id".into(), Value::String(tid.clone()));
            }
            mcp.call(tool, args)
        };
        self.send(PoolMsg::Ready(id));
        // this session's shader indices for the analysis session's ones
        let main = {
            let mut q = lock(&self.q);
            loop {
                if self.halted() || q.closed {
                    return;
                }
                if let Some(m) = &q.shaders {
                    break Arc::clone(m);
                }
                q = self.cv.wait_timeout(q, Duration::from_millis(200)).map(|r| r.0).unwrap_or_else(|e| e.into_inner().0);
            }
        };
        let mut own = Vec::new();
        loop {
            let args = json!({"device_index": main.0, "query": "shaders", "offset": own.len(), "limit": PAGE});
            let page = match call(&mut mcp, T_SHADER_CATALOG, args) {
                Ok(p) => p,
                Err(_) if self.halted() => return,
                Err(e) => return self.send(PoolMsg::Gone { worker: id, error: format!("shader catalog: {e}") }),
            };
            let recs = page.get("records").and_then(Value::as_array).cloned().unwrap_or_default();
            let n = recs.len();
            own.extend(recs);
            if n == 0 || u(&page, "total").is_none_or(|t| own.len() as u64 >= t) {
                break;
            }
        }
        let to_own = shader_map(&main.1, &unique_shader_keys(&own));
        let to_main: HashMap<u32, u32> = to_own.iter().map(|(&m, &w)| (w, m)).collect();
        let moved = to_own.iter().filter(|(m, w)| m != w).count();
        if moved > 0 {
            log::info!("analyze: stall worker {id}: {moved} shaders have other catalog indices in its session; mapped by identity");
        }
        loop {
            let task = {
                let mut q = lock(&self.q);
                loop {
                    if self.halted() || q.closed {
                        return;
                    }
                    if id >= self.allowed.load(Ordering::SeqCst) {
                        drop(q);
                        return self.send(PoolMsg::Retired(id));
                    }
                    if let Some(t) = q.tasks.pop_front() {
                        self.in_flight.fetch_add(1, Ordering::SeqCst);
                        break t;
                    }
                    q = self.cv.wait_timeout(q, Duration::from_millis(200)).map(|r| r.0).unwrap_or_else(|e| e.into_inner().0);
                }
            };
            // the action's shaders in this session's indices (all of them, or the action is the analysis's own)
            let Some(shaders) = task.shaders.iter().map(|i| to_own.get(i).copied()).collect::<Option<Vec<u32>>>() else {
                self.send(PoolMsg::MainOnly { worker: id, task });
                continue;
            };
            let stop = || self.halted();
            let own_task = StallTask { shaders, ..task.clone() };
            let mut result = sample_action(&mut |args| call(&mut mcp, T_SHADER_PROFILE, args), &stop, &own_task);
            if self.halted() {
                return;
            }
            // results in the analysis session's shader indices
            if let Ok(o) = &mut result {
                for sh in &mut o.record.shaders {
                    sh.shader_index = to_main.get(&sh.shader_index).copied().unwrap_or(sh.shader_index);
                }
            }
            // this connection is unusable after a timeout or an I/O error
            let fatal = result.as_ref().is_err_and(|e| !skippable(e));
            self.send(PoolMsg::Done { worker: id, task, result });
            if fatal {
                return;
            }
        }
    }
}

/// Halts the pool when dropped, so the scope joining the workers never waits on an open queue.
struct PoolClose<'a>(&'a StallPool);

impl Drop for PoolClose<'_> {
    fn drop(&mut self) {
        self.0.halt();
    }
}

/// Write buffered per-action values (exact rows), one transaction per metric.
fn flush_values(store: &mut store::Store, id: TraceId, buf: &mut HashMap<MetricKey, Vec<(u32, Option<f64>)>>) -> Result<()> {
    let mut keys: Vec<MetricKey> = buf.keys().copied().collect();
    keys.sort();
    for k in keys {
        if let Some(rows) = buf.get_mut(&k) {
            if !rows.is_empty() {
                store.insert_action_values(id, k, rows, true)?;
                rows.clear();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(i: u32, s0: f64, e0: f64) -> Frame {
        Frame { index: i, start_ns: s0, end_ns: e0 }
    }

    fn action(id: u32, s0: f64, e0: f64) -> Action {
        Action {
            id,
            queue_row: 0,
            queue_range_index: id,
            frame: None,
            name: "vkCmdDispatch (0)".into(),
            base_name: "vkCmdDispatch".into(),
            start_ns: s0,
            end_ns: e0,
            pass_key: 0,
            marker: None,
            pipeline: None,
            label: "vkCmdDispatch".into(),
        }
    }

    fn cost(value_metrics: usize, series_metrics: usize, stall_action_ms: f64) -> WindowCost {
        WindowCost { value_metrics, series_metrics, sample_ns: 6086.0, stall_action_ms }
    }

    /// rt_scene-like: 2.5 ms frames of 34 actions, 6086 ns samples, 47 + 47 metrics → 6 frames in 30 s
    /// without stalls.
    #[test]
    fn window_fits_the_budget() {
        let frames: Vec<Frame> = (0..500).map(|i| frame(i, i as f64 * 2.5e6, (i + 1) as f64 * 2.5e6)).collect();
        let actions: Vec<Action> =
            (0..17_000).map(|i| action(i, (i / 34) as f64 * 2.5e6 + (i % 34) as f64 * 7e4, (i / 34) as f64 * 2.5e6 + (i % 34) as f64 * 7e4 + 5e4)).collect();
        let none = HashSet::new();
        let c = cost(47, 47, 0.0);
        let w = choose_window(&frames, &actions, 1.25e9, Some(339e6), &c, &none, None, DEFAULT_BUDGET_MS).unwrap();
        assert_eq!(w.frames, 6, "{w:?}");
        assert_eq!((w.start_ns, w.end_ns, w.stall_ms), (0.0, 6.0 * 2.5e6, 0.0));
        assert!(w.estimated_ms <= DEFAULT_BUDGET_MS && w.estimated_ms > 25_000.0, "{w:?}");
        // requested frames are capped by coverage (136 frames start before 339 ms)
        let w = choose_window(&frames, &actions, 1.25e9, Some(339e6), &c, &none, Some(1000), DEFAULT_BUDGET_MS).unwrap();
        assert_eq!(w.frames, 136);
        assert_eq!(w.end_ns, 339e6);
        // the default request: the first 100 covered frames
        let w = choose_window(&frames, &actions, 1.25e9, None, &c, &none, Some(DEFAULT_MAX_FRAMES), DEFAULT_BUDGET_MS).unwrap();
        assert_eq!(w.frames, 100);
        // nothing to fetch: every covered frame fits
        let w = choose_window(&frames, &actions, 1.25e9, None, &cost(0, 0, 0.0), &none, None, DEFAULT_BUDGET_MS).unwrap();
        assert_eq!(w.frames, 500);
        // a tiny budget still analyses one frame
        let w = choose_window(&frames, &actions, 1.25e9, None, &c, &none, None, 1.0).unwrap();
        assert_eq!(w.frames, 1);
        // no frames: the whole covered trace
        let w = choose_window(&[], &actions, 1.25e9, Some(1e6), &c, &none, None, DEFAULT_BUDGET_MS).unwrap();
        assert_eq!((w.frames, w.start_ns, w.end_ns), (1, 0.0, 1e6));
        // no coverage at all
        assert!(choose_window(&frames, &actions, 1.25e9, Some(-1.0), &cost(1, 1, 0.0), &none, None, 1.0).is_none());
    }

    /// The stall phase's range switches are part of the estimate: rt_scene's prior (1.25 s trace → 126 ms
    /// per action) halves the window; already sampled actions and (with expensive switches) actions under
    /// 1 µs are not charged.
    #[test]
    fn window_charges_stall_range_switches() {
        let frames: Vec<Frame> = (0..500).map(|i| frame(i, i as f64 * 2.5e6, (i + 1) as f64 * 2.5e6)).collect();
        let actions: Vec<Action> =
            (0..17_000).map(|i| action(i, (i / 34) as f64 * 2.5e6 + (i % 34) as f64 * 7e4, (i / 34) as f64 * 2.5e6 + (i % 34) as f64 * 7e4 + 5e4)).collect();
        let prior = WindowCost::stall_prior_ms(1.25e9);
        assert!((prior - 126.0).abs() < 1e-9, "{prior}");
        assert!((WindowCost::stall_prior_ms(2.7e6) - 1.27).abs() < 1e-9);
        let none = HashSet::new();
        let w = choose_window(&frames, &actions, 1.25e9, Some(339e6), &cost(47, 47, prior), &none, None, DEFAULT_BUDGET_MS).unwrap();
        assert_eq!(w.frames, 3, "{w:?}");
        assert!((w.stall_ms - 3.0 * 34.0 * prior).abs() < 1e-6, "{w:?}");
        assert!(w.estimated_ms <= DEFAULT_BUDGET_MS, "{w:?}");
        // the first two frames already sampled: only frame 2+ is charged for stalls
        let done: HashSet<u32> = (0..68).collect();
        let w2 = choose_window(&frames, &actions, 1.25e9, Some(339e6), &cost(47, 47, prior), &done, Some(3), DEFAULT_BUDGET_MS).unwrap();
        assert!((w2.stall_ms - 34.0 * prior).abs() < 1e-6, "{w2:?}");
        // short actions are not worth an expensive switch
        let mut short = action(1, 0.0, 500.0);
        assert!(stall_worthwhile(&short, 1.0));
        assert!(!stall_worthwhile(&short, prior));
        short.end_ns = 1_000.0;
        assert!(stall_worthwhile(&short, prior));
        short.base_name = "vkCmdCopyBuffer".into();
        assert!(!stall_worthwhile(&short, 1.0));
    }

    /// After the probe, a measured cost far over the plan keeps whole frames only (at least one).
    #[test]
    fn stall_plan_adapts_to_measured_cost() {
        // 4 frames × 10 actions of 50 µs
        let actions: Vec<Action> = (0..40)
            .map(|i| Action { frame: Some(i / 10), ..action(i, i as f64 * 1e5, i as f64 * 1e5 + 5e4) })
            .collect();
        let targets: Vec<Target<'_>> = actions.iter().map(|a| Target { action: a, device: 0, queue: 0 }).collect();
        let mut a = Analysis { trace: 1, report: AnalysisReport::default(), warnings: Vec::new() };
        // as planned (1 ms per action): nothing dropped
        let mut todo: Vec<&Target<'_>> = targets.iter().collect();
        a.adapt_stall_plan(&mut todo, 4, 1.0, 1.0, 40.0 * 1.5 + 1_000.0, 4.0);
        assert_eq!((todo.len(), a.report.stall_skipped_budget), (40, 0));
        assert!(a.warnings.is_empty());
        // 100 ms per action with an allowance of ~1.06 s: 6 more actions fit → only the rest of frame 0
        let mut todo: Vec<&Target<'_>> = targets.iter().collect();
        a.adapt_stall_plan(&mut todo, 4, 100.0, 1.0, 1_060.0, 400.0);
        assert_eq!(todo.len(), 10, "frame 0 only");
        assert_eq!(a.report.stall_skipped_budget, 30);
        assert_eq!(a.warnings.len(), 1);
        // 20 more fit: frames 0 and 1 (the cut is at a frame boundary)
        let mut a = Analysis { trace: 1, report: AnalysisReport::default(), warnings: Vec::new() };
        let mut todo: Vec<&Target<'_>> = targets.iter().collect();
        a.adapt_stall_plan(&mut todo, 4, 100.0, 100.0, 2_900.0, 400.0);
        assert_eq!(todo.len(), 20);
        // no time cap (the default since 2026-11-20): every frame of the window keeps its stall samples
        let mut a = Analysis { trace: 1, report: AnalysisReport::default(), warnings: Vec::new() };
        let mut todo: Vec<&Target<'_>> = targets.iter().collect();
        a.adapt_stall_plan(&mut todo, 4, 100.0, 100.0, f64::INFINITY, 400.0);
        assert_eq!((todo.len(), a.report.stall_skipped_budget), (40, 0));
        assert!(a.warnings.is_empty());
        // nothing affordable: still the frame in progress
        let mut a = Analysis { trace: 1, report: AnalysisReport::default(), warnings: Vec::new() };
        let mut todo: Vec<&Target<'_>> = targets.iter().collect();
        a.adapt_stall_plan(&mut todo, 4, 100.0, 100.0, 100.0, 400.0);
        assert_eq!(todo.len(), 10);
        // expensive switches discovered late: short actions dropped from the rest
        let mut acts = actions.clone();
        acts[20].end_ns = acts[20].start_ns + 100.0;
        let targets: Vec<Target<'_>> = acts.iter().map(|a| Target { action: a, device: 0, queue: 0 }).collect();
        let mut a = Analysis { trace: 1, report: AnalysisReport::default(), warnings: Vec::new() };
        let mut todo: Vec<&Target<'_>> = targets.iter().collect();
        a.adapt_stall_plan(&mut todo, 4, 50.0, 1.0, 1e9, 200.0);
        assert_eq!((todo.len(), a.report.stall_skipped_short, a.report.stall_skipped_budget), (39, 1, 0));
    }

    #[test]
    fn shader_work() {
        for n in ["vkCmdDraw", "vkCmdDrawIndexed", "vkCmdDrawIndirect", "vkCmdDispatch", "vkCmdTraceRaysKHR", "DrawIndexedInstanced", "DispatchRays", "cuLaunchKernel", "vkCmdDrawMeshTasksEXT"] {
            assert!(has_shader_work(n), "{n}");
        }
        for n in ["vkCmdClearColorImage", "CopyResource", "vkCmdCopyBuffer", "vkCmdBlitImage", "vkCmdPipelineBarrier2"] {
            assert!(!has_shader_work(n), "{n}");
        }
    }

    #[test]
    fn resolution_prefers_triage_variants() {
        let cat = vec![
            json!({"metric_index": 147, "name": "Unallocated Warps in Active SMs", "sub_metrics": [{"sub_metric_index": 0, "name": "Avg Warps", "full_id": "GPUTrace.PCSampler.tpc__warps_inactive_sm_active.avg.per_cycle_elapsed"}]}),
            json!({"metric_index": 184, "name": "Unallocated Warps in Active SMs", "sub_metrics": [{"sub_metric_index": 0, "name": "Avg Warps", "full_id": "Top_Level_Triage.tpc__warps_inactive_sm_active_realtime.avg.per_cycle_elapsed"}]}),
            json!({"metric_index": 10, "name": "SM Throughput ", "sub_metrics": [{"sub_metric_index": 0, "name": "Throughput %", "full_id": "GPUTrace.sm__throughput.avg.pct_of_peak_sustained_elapsed"}]}),
            json!({"metric_index": 33, "name": "sm alu pipe throughput", "sub_metrics": [{"sub_metric_index": 0, "name": "Throughput %", "full_id": "x"}]}),
        ];
        let (r, missing) = resolve_breakdown_metrics(&cat);
        assert_eq!(r.len(), 3);
        assert_eq!(missing.len(), model::BREAKDOWN_METRICS.len() - 3 - model::THOR_ONLY_METRICS.len());
        let un = r.iter().find(|m| m.name == "Unallocated Warps in Active SMs").unwrap();
        assert_eq!((un.key.metric_index, un.unit.as_str(), un.group.as_str()), (184, "Avg Warps", "occupancy"));
        assert!(un.full_id.starts_with("Top_Level_Triage."));
        assert!(r.iter().any(|m| m.name == "SM Throughput" && m.key.metric_index == 10));
        assert!(r.iter().any(|m| m.name == "SM ALU Pipe Throughput" && m.key.metric_index == 33));
        // order follows BREAKDOWN_METRICS
        assert_eq!(r[0].name, "SM ALU Pipe Throughput");
    }

    /// Per-shader occupancy metrics: shader index and device from the counter id (not the catalog order),
    /// the "Occupancy %" sub-metric, warp slots from the "Avg Warps" max, never-resident shaders flagged.
    #[test]
    fn resolves_per_shader_occupancy() {
        let sub = |i: u32, name: &str, id: &str, max: f64| json!({"sub_metric_index": i, "name": name, "full_id": id, "max_value": max});
        let shader = |mi: u32, name: &str, dev: u32, sh: u32, pct_max: f64| {
            let base = format!("GPUTrace.PCSampler.tpc__warps_active_shader_node_device-{dev}-shader-{sh}");
            json!({"metric_index": mi, "name": name, "category": "Per Shader Warp Occupancy", "sub_metrics": [
                sub(0, "Avg Warps", &format!("{base}.avg.per_cycle_elapsed"), 48.0),
                sub(1, "Occupancy %", &format!("{base}.avg.pct_of_peak_sustained_elapsed"), pct_max),
            ]})
        };
        let cat = vec![
            json!({"metric_index": 144, "name": "Workgraph Node Warps", "category": "", "sub_metrics": [sub(0, "Avg Warps", "GPUTrace.PCSampler.tpc__warps_active_shader_node.avg.per_cycle_elapsed", 48.0)]}),
            json!({"metric_index": 10, "name": "SM Throughput", "sub_metrics": [sub(0, "Throughput %", "GPUTrace.sm__throughput.avg.pct_of_peak_sustained_elapsed", 100.0)]}),
            shader(342, "gather_far_0xfaa5e3917b3fc3e4", 0, 20, 99.99),
            shader(341, "enumerate_0xf834f6a7f5e15bcd", 0, 2, 2.2),
            shader(350, "frag_debug_text_0xe99db2938f3d9981", 0, 28, 0.0),
            shader(362, "Internal Function", 1, 0, 0.0),
        ];
        let m = resolve_shader_occupancy_metrics(&cat);
        assert_eq!(m.len(), 4);
        let keys: Vec<(u32, u32, u32)> = m.iter().map(|x| (x.device_index, x.shader_index, x.key.metric_index)).collect();
        assert_eq!(keys, vec![(0, 2, 341), (0, 20, 342), (0, 28, 350), (1, 0, 362)]);
        let g = &m[1];
        assert_eq!((g.key.sub_index, g.max_warps, g.trace_max_pct), (1, 48.0, Some(99.99)));
        assert_eq!(model::shader_entry_name(&g.name), "gather_far");
        assert!(g.full_id.ends_with("pct_of_peak_sustained_elapsed"));
        assert_eq!(m[2].trace_max_pct, Some(0.0), "never resident: not fetched");

        // the same from the catalog stored at import (one row per sub-metric)
        let info = |mi: u32, si: u32, name: &str, id: &str, max: f64| MetricInfo {
            key: MetricKey { metric_index: mi, sub_index: si },
            name: name.into(),
            full_id: id.into(),
            category: "Per Shader Warp Occupancy".into(),
            description: String::new(),
            value_type: None,
            max_value: Some(max),
            has_series: false,
            has_values: false,
        };
        let stored = vec![
            info(342, 0, "gather_far_0xfaa5e3917b3fc3e4", "GPUTrace.PCSampler.tpc__warps_active_shader_node_device-0-shader-20.avg.per_cycle_elapsed", 48.0),
            info(342, 1, "gather_far_0xfaa5e3917b3fc3e4 (Occupancy %)", "GPUTrace.PCSampler.tpc__warps_active_shader_node_device-0-shader-20.avg.pct_of_peak_sustained_elapsed", 99.99),
            info(10, 0, "SM Throughput", "GPUTrace.sm__throughput.avg.pct_of_peak_sustained_elapsed", 100.0),
        ];
        let s = resolve_shader_occupancy_stored(&stored);
        assert_eq!(s.len(), 1);
        assert_eq!((s[0].shader_index, s[0].key, s[0].name.as_str(), s[0].trace_max_pct), (20, MetricKey { metric_index: 342, sub_index: 1 }, "gather_far_0xfaa5e3917b3fc3e4", Some(99.99)));
    }

    #[test]
    fn pipeline_names() {
        let r = |name: &str, dbg: Option<&str>| QueueRange {
            id: 0,
            kind: RangeKind::Pipeline,
            queue_row: 0,
            index: 0,
            name: name.into(),
            debug_name: dbg.map(str::to_string),
            start_ns: 0.0,
            end_ns: 1.0,
            frame: None,
        };
        assert_eq!(pipeline_catalog_name(&r("InterlockColor | VkPipeline", Some("InterlockColor"))), "InterlockColor");
        assert_eq!(pipeline_catalog_name(&r("0x000001ad80729cd0 | VkPipeline", None)), "0x000001ad80729cd0");
    }

    /// Shader indices map between sessions by identity (type, name, file, module hash); a shader whose identity is
    /// ambiguous (two catalog entries) or missing in the other session is not mapped.
    #[test]
    fn shader_indices_map_by_identity() {
        let sh = |i: u32, name: &str, hash: &str| json!({"shader_index": i, "type": "vertex", "name": name, "main_filename": "a.slang", "shader_module_hash": hash});
        let main = [sh(0, "a", "1"), sh(1, "b", "2"), sh(2, "c", "3"), sh(3, "dup", "4"), sh(4, "dup", "4"), sh(5, "gone", "5")];
        let worker = [sh(0, "b", "2"), sh(1, "a", "1"), sh(2, "c", "3"), sh(3, "dup", "4"), sh(4, "dup", "4"), sh(5, "new", "6")];
        let keys = unique_shader_keys(&main);
        assert_eq!(keys.len(), 4, "the duplicated identity is left out");
        let mut m: Vec<(u32, u32)> = shader_map(&keys, &unique_shader_keys(&worker)).into_iter().collect();
        m.sort_unstable();
        assert_eq!(m, vec![(0, 1), (1, 0), (2, 2)]);
        // another module hash is another shader
        let rebuilt = [sh(0, "a", "9")];
        assert!(shader_map(&keys, &unique_shader_keys(&rebuilt)).is_empty());
    }
}
