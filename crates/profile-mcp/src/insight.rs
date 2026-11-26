//! `report_insight`: the agent's only writable tool. Every evidence value is recomputed from the store
//! and compared with the claim; a claim off by more than max(2% relative, the p10–p90 spread across
//! frames, a rounding floor) — or naming unknown ids — rejects the whole insight with the actual values,
//! so the agent can correct itself. Headroom must be a range whose optimistic end stays under the bound
//! implied by the cited stall fraction (t_new ≥ t·(1−f)) and the pass's busiest unit (t_new ≥ t·u).
//!
//! Accepted insights go to the [`InsightSink`] (the app stores them and notifies the agent runner);
//! without a sink (stdio / read-only) the validated insight is returned but not stored.

use std::collections::HashMap;
use std::sync::Arc;

use duckdb::{Connection, params};
use model::{Evidence, FrameRange, Headroom, Insight, InsightScope, SourceRef, TimeRange, TraceId};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::analysis::{self, scope_stalls, stall_group, stall_types};
use crate::db::{ToolError, ToolResult, row, rows};
use crate::fmt::{Dist, sig};
use crate::tools::{Ctx, metrics, resolve_metric, resolve_trace};

/// Stores an accepted insight (its `run_id` is already set) and returns the new id.
pub type InsightSink = Arc<dyn Fn(&Insight) -> Result<i64, String> + Send + Sync>;

/// Relative tolerance of every evidence value.
pub const REL_TOLERANCE: f64 = 0.02;
/// Headroom may exceed its computed bound by this many percentage points (rounding).
pub const HEADROOM_SLACK_PCT: f64 = 1.0;

// ------------------------------------------------------------------------------------------------
// arguments (camelCase: the stored / UI shape)
// ------------------------------------------------------------------------------------------------

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    /// Long Scoreboard / LG / Tex throttle dominant, units far from peak.
    MemoryLatency,
    /// L1TEX / L2 / VRAM near peak.
    MemoryThroughput,
    /// Short Scoreboard / MIO throttle.
    SharedMemoryMio,
    /// Math pipe throttle, Wait, Dispatch; or a pipe near peak.
    AluExecution,
    /// Barrier / Membar.
    WarpSync,
    /// No Instruction, Branch Resolving, Drain, divergence.
    FrontEnd,
    /// Too few resident warps to hide latency.
    Occupancy,
    /// Frame-level: frame time, pass ordering, overall budget.
    Frame,
    /// GPU idle between work (CPU / submission / present bound).
    IdleGap,
    /// GPU synchronisation: barriers, semaphores, queue waits.
    Sync,
}

impl Category {
    fn id(self) -> &'static str {
        match self {
            Category::MemoryLatency => "memory_latency",
            Category::MemoryThroughput => "memory_throughput",
            Category::SharedMemoryMio => "shared_memory_mio",
            Category::AluExecution => "alu_execution",
            Category::WarpSync => "warp_sync",
            Category::FrontEnd => "front_end",
            Category::Occupancy => "occupancy",
            Category::Frame => "frame",
            Category::IdleGap => "idle_gap",
            Category::Sync => "sync",
        }
    }
}

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Low,
    Medium,
    High,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Low,
    Medium,
    High,
}

fn level(l: Level) -> &'static str {
    match l {
        Level::Low => "low",
        Level::Medium => "medium",
        Level::High => "high",
    }
}

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    /// GPU time: of an action (actionId), or the pass's median per frame (passKey + frames). Units ns,
    /// us, ms, or "%" = % of the median frame time.
    PassTime,
    /// A metric (name, counter id or key "m:s"): of an action, the pass's median across frames, or the
    /// duration-weighted mean over [t0Ns, t1Ns).
    Metric,
    /// Shader-profiler stall share: metric = stall type name / short name (e.g. "Long Scoreboard",
    /// "LGSB") or a taxonomy group (e.g. "memory_latency"); unit "%" (of samples) or "samples"; scope =
    /// action, pass (+ frames) or the actions starting in [t0Ns, t1Ns); shaderIndex picks one shader.
    Stall,
    /// An occupancy metric (e.g. "Pixel Warps", "Unallocated Warps in Active SMs"), checked like metric.
    Occupancy,
    /// A GPU-idle gap [t0Ns, t1Ns) on some queue; value = its duration (ns / us / ms).
    Gap,
}

impl EvidenceKind {
    fn id(self) -> &'static str {
        match self {
            EvidenceKind::PassTime => "pass_time",
            EvidenceKind::Metric => "metric",
            EvidenceKind::Stall => "stall",
            EvidenceKind::Occupancy => "occupancy",
            EvidenceKind::Gap => "gap",
        }
    }
}

#[derive(Deserialize, JsonSchema, Clone, Copy, Debug)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct FrameRangeArg {
    /// First frame (inclusive).
    pub start: u32,
    /// Last frame (inclusive).
    pub end: u32,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, Debug)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TimeRangeArg {
    pub t0_ns: f64,
    pub t1_ns: f64,
}

#[derive(Deserialize, JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ScopeArg {
    pub trace_id: i64,
    #[serde(default)]
    pub pass_key: Option<u32>,
    #[serde(default)]
    pub action_id: Option<u32>,
    #[serde(default)]
    pub frame_range: Option<FrameRangeArg>,
    #[serde(default)]
    pub time_range: Option<TimeRangeArg>,
}

#[derive(Deserialize, JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct EvidenceArg {
    pub kind: EvidenceKind,
    /// Metric name / key (metric, occupancy) or stall type / group (stall).
    #[serde(default)]
    pub metric: Option<String>,
    /// Defaults to scope.passKey.
    #[serde(default)]
    pub pass_key: Option<u32>,
    /// Defaults to scope.actionId.
    #[serde(default)]
    pub action_id: Option<u32>,
    /// Stall evidence of one shader (default: all shaders of the scope).
    #[serde(default)]
    pub shader_index: Option<u32>,
    /// Defaults to scope.timeRange.
    #[serde(default)]
    pub t0_ns: Option<f64>,
    #[serde(default)]
    pub t1_ns: Option<f64>,
    /// Defaults to scope.frameRange, else every frame.
    #[serde(default)]
    pub frames: Option<FrameRangeArg>,
    /// The value claimed, as read from a tool result.
    pub value: f64,
    /// Unit of `value`: "us", "ns", "ms", "%", "samples", or the metric's unit.
    pub unit: String,
}

#[derive(Deserialize, JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct HeadroomArg {
    /// Lower end of the expected saving, % of the scope's GPU time.
    pub conservative_pct: f64,
    /// Upper end; must not exceed the stall-fraction / next-limiter bound.
    pub optimistic_pct: f64,
    /// Assumptions behind the range.
    pub rationale: String,
}

#[derive(Deserialize, JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SourceRefArg {
    /// Path relative to the source repo root, e.g. "shaders/post/dof/gather.hlsl" (checked:
    /// must exist, line inside the file → origin "repo"); or a shader file of the trace as shader_hotspots
    /// names it, with one of its hot lines (Nsight-embedded source / SPIR-V → origin "trace").
    pub file: String,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Deserialize, JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ReportInsightArgs {
    /// One line, < 120 chars.
    pub title: String,
    /// The finding in 1-4 sentences: what limits the scope and why, with the numbers.
    pub finding: String,
    pub category: Category,
    pub severity: Severity,
    pub scope: ScopeArg,
    /// 1-12 checked values backing the finding.
    pub evidence: Vec<EvidenceArg>,
    #[serde(default)]
    pub headroom: Option<HeadroomArg>,
    pub confidence: Level,
    /// Concrete changes to try, most promising first.
    #[serde(default)]
    pub fix_candidates: Vec<String>,
    /// Engine source locations (repo-relative), e.g. the shader or pass setup; each is checked against
    /// the repo (or the trace's shader files) and stored with its origin.
    #[serde(default)]
    pub source_refs: Vec<SourceRefArg>,
    /// Documentation backing the reasoning (e.g. "NVIDIA P3 triage: Long Scoreboard").
    #[serde(default)]
    pub doc_citation: Option<String>,
}

// ------------------------------------------------------------------------------------------------
// checks
// ------------------------------------------------------------------------------------------------

/// Nanoseconds per unit for time units.
fn time_unit(u: &str) -> Option<f64> {
    match u.trim().to_ascii_lowercase().as_str() {
        "ns" => Some(1.0),
        "us" | "µs" | "μs" | "usec" => Some(1e3),
        "ms" => Some(1e6),
        "s" => Some(1e9),
        _ => None,
    }
}

fn is_pct(u: &str) -> bool {
    let u = u.trim().to_ascii_lowercase();
    u == "%" || u.starts_with("% ") || u.starts_with("pct") || u.contains("percent")
}

/// One recomputed value: (actual, tolerance, what was compared, other values worth listing).
struct Checked {
    actual: f64,
    tolerance: f64,
    basis: String,
    alternatives: Vec<(String, f64)>,
}

fn tol(actual: f64, spread: f64, floor: f64) -> f64 {
    (REL_TOLERANCE * actual.abs()).max(spread.max(0.0)).max(floor)
}

/// Rounding floor of a unit: 0.1 for percentages, 10 ns for times, else 1e-9.
fn floor_of(unit: &str) -> f64 {
    if is_pct(unit) {
        0.1
    } else if let Some(f) = time_unit(unit) {
        10.0 / f
    } else {
        1e-9
    }
}

struct Frames {
    f0: u32,
    f1: u32,
}

fn frames_of(conn: &Connection, trace: TraceId) -> ToolResult<Vec<(u32, f64, f64)>> {
    rows(conn, "SELECT idx, start_ns, end_ns FROM frames WHERE trace_id = ? ORDER BY idx", params![trace], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
}

fn check_frames(all: &[(u32, f64, f64)], fr: Option<FrameRangeArg>) -> Result<Frames, String> {
    let last = all.last().map_or(0, |f| f.0);
    match fr {
        None => Ok(Frames { f0: 0, f1: last }),
        Some(r) if r.start <= r.end && r.end <= last => Ok(Frames { f0: r.start, f1: r.end }),
        Some(r) => Err(format!("frame range {}..={} is outside 0..={last}", r.start, r.end)),
    }
}

fn pass_exists(conn: &Connection, trace: TraceId, pk: u32) -> ToolResult<bool> {
    Ok(row(conn, "SELECT count(*) FROM passes WHERE trace_id = ? AND key = ?", params![trace, pk], |r| r.get::<_, i64>(0))?.unwrap_or(0) > 0)
}

fn action_span(conn: &Connection, trace: TraceId, a: u32) -> ToolResult<Option<(f64, f64, u32)>> {
    row(conn, "SELECT start_ns, end_ns, pass_key FROM actions WHERE trace_id = ? AND id = ?", params![trace, a], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
}

/// Resolved scope of one evidence.
struct EvScope {
    pass: Option<u32>,
    action: Option<u32>,
    range: Option<(f64, f64)>,
    frames: Frames,
}

fn check_pass_time(conn: &Connection, trace: TraceId, s: &EvScope, unit: &str, all_frames: &[(u32, f64, f64)]) -> Result<Checked, String> {
    let pct_of_frame = is_pct(unit);
    let scale = if pct_of_frame { 1.0 } else { time_unit(unit).ok_or_else(|| format!("unit \"{unit}\" is not a time unit (ns, us, ms) or \"%\" of frame"))? };
    let fl = floor_of(unit);
    let frame_median = || -> Result<f64, String> {
        let d: Vec<f64> = all_frames.iter().filter(|f| f.0 >= s.frames.f0 && f.0 <= s.frames.f1).map(|f| f.2 - f.1).collect();
        Dist::of(&d).map(|d| d.median).filter(|m| *m > 0.0).ok_or_else(|| "no frames in range for a % of frame".to_string())
    };
    if let Some(a) = s.action {
        let (t0, t1, _) = action_span(conn, trace, a).map_err(|e| e.to_string())?.ok_or_else(|| format!("unknown actionId {a}"))?;
        let d = t1 - t0;
        let actual = if pct_of_frame { 100.0 * d / frame_median()? } else { d / scale };
        return Ok(Checked { actual, tolerance: tol(actual, 0.0, fl), basis: format!("action {a} duration"), alternatives: vec![] });
    }
    let Some(pk) = s.pass else { return Err("pass_time needs passKey or actionId (in the evidence or the scope)".into()) };
    let per = rows(
        conn,
        "SELECT sum(end_ns - start_ns) FROM actions WHERE trace_id = ? AND pass_key = ? AND frame BETWEEN ? AND ? GROUP BY frame",
        params![trace, pk, s.frames.f0, s.frames.f1],
        |r| r.get::<_, f64>(0),
    )
    .map_err(|e| e.to_string())?;
    let d = Dist::of(&per).ok_or_else(|| format!("pass {pk} has no actions in frames {}..={}", s.frames.f0, s.frames.f1))?;
    let k = if pct_of_frame { 100.0 / frame_median()? } else { 1.0 / scale };
    let spread = if d.n > 1 { (d.p90 - d.p10) * k } else { 0.0 };
    Ok(Checked {
        actual: d.median * k,
        tolerance: tol(d.median * k, spread, fl),
        basis: format!("pass {pk} median GPU time per frame over frames {}..={} (n={})", s.frames.f0, s.frames.f1, d.n),
        alternatives: vec![("p10".into(), d.p10 * k), ("p90".into(), d.p90 * k), ("mean".into(), d.mean * k)],
    })
}

/// A unit in cycles ("cycles", "cycles per SM", "SM-cycles").
fn is_cycles(u: &str) -> bool {
    u.to_ascii_lowercase().contains("cycle")
}

/// Stall metric (or Issue / math pipe busy cycles) evidence in cycles, computed exactly as
/// `pass_breakdown` / `action_stalls` / `range_stall_cycles` report it.
fn check_metric_cycles(conn: &Connection, trace: TraceId, s: &EvScope, name: &str) -> Result<Checked, String> {
    let stall = model::is_stall_metric(name);
    if !stall && !model::is_pipe_cycle_metric(name) {
        return Err(format!("{name} has no cycle form (only the PM stall metrics and the Issue / math pipe metrics do); cite it in its own unit"));
    }
    let no_clock = || "no SM clock in this trace's analysis: cycles are unavailable (re-run the analysis)".to_string();
    if let Some(a) = s.action {
        if !stall {
            return Err("pipe cycles are reported per pass or time range, not per action".into());
        }
        let (scale, pm, _) = analysis::action_cycles(conn, trace, a).map_err(|e| e.to_string())?;
        if !scale.has_cycles() {
            return Err(no_clock());
        }
        let x = pm.get(name).copied().ok_or_else(|| format!("{name} has no value for action {a}"))?;
        return Ok(Checked { actual: x, tolerance: tol(x, 0.0, 0.5), basis: format!("{name} cycles of action {a} ({})", scale.cycle_unit), alternatives: vec![] });
    }
    if let Some(pk) = s.pass {
        let pc = analysis::pass_cycles(conn, trace, pk, s.frames.f0, s.frames.f1).map_err(|e| e.to_string())?;
        if !pc.scale.has_cycles() {
            return Err(no_clock());
        }
        let d = if stall {
            pc.stalls.iter().find(|x| x.0 == name).and_then(|x| Dist::of(&x.1))
        } else {
            pc.issue.iter().chain(pc.pipes.iter()).find(|p| p.metric == name).and_then(|p| p.stats).map(|st| Dist {
                n: st.n as usize,
                mean: st.mean,
                median: st.median,
                p10: st.p5,
                p90: st.p95,
                min: st.min,
                max: st.max,
                cv: st.cv,
            })
        }
        .ok_or_else(|| format!("{name} has no cycles for pass {pk} in frames {}..={} (outside the analysis window?)", s.frames.f0, s.frames.f1))?;
        let spread = if d.n > 1 { d.p90 - d.p10 } else { 0.0 };
        return Ok(Checked {
            actual: d.median,
            tolerance: tol(d.median, spread, 0.5),
            basis: format!("{name} cycles per frame, median across frames {}..={} of pass {pk} (n={}, {})", s.frames.f0, s.frames.f1, d.n, pc.scale.cycle_unit),
            alternatives: vec![("p10".into(), d.p10), ("p90".into(), d.p90), ("mean".into(), d.mean)],
        });
    }
    if let Some((t0, t1)) = s.range {
        let r = analysis::range_cycles(conn, trace, t0, t1).map_err(|e| e.to_string())?;
        if r.elapsed_sm_cycles.is_none() {
            return Err(if r.covered_ns > 0.0 { no_clock() } else { format!("no analysed PM series in [{t0:.0}, {t1:.0}) ns") });
        }
        let x = if name == model::ISSUING_METRIC {
            r.issuing_cycles
        } else if stall {
            r.stalls.iter().find(|x| x.metric == name).map(|x| x.cycles)
        } else {
            r.issue.iter().chain(r.pipes.iter()).find(|p| p.metric == name).map(|p| p.busy_cycles)
        }
        .ok_or_else(|| format!("{name} has no cycles in [{t0:.0}, {t1:.0}) ns"))?;
        return Ok(Checked {
            actual: x,
            tolerance: tol(x, 0.0, 0.5),
            basis: format!("{name} cycles over the analysed {:.0} ns of [{t0:.0}, {t1:.0}) ns, from the PM series ({})", r.covered_ns, r.cycle_unit),
            alternatives: vec![],
        });
    }
    Err(format!("{name} evidence needs actionId, passKey or t0Ns/t1Ns"))
}

fn check_metric(conn: &Connection, trace: TraceId, s: &EvScope, metric: &str, unit: &str) -> Result<Checked, String> {
    let all = metrics(conn, trace).map_err(|e| e.to_string())?;
    let m = resolve_metric(&all, metric).map_err(|e| e.message)?;
    if is_cycles(unit) {
        return check_metric_cycles(conn, trace, s, m.name.trim());
    }
    let fl = if is_pct(unit) { 0.1 } else { 1e-9 };
    let name = &m.name;
    if let Some(a) = s.action {
        let shown = crate::exact::shown_filter(conn, trace).map_err(|e| e.to_string())?;
        let v: Option<Option<f64>> = row(
            conn,
            &format!("SELECT value FROM action_values v WHERE trace_id = ? AND action_id = ? AND metric_index = ? AND sub_index = ? AND {shown} LIMIT 1"),
            params![trace, a, m.key.metric_index, m.key.sub_index],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
        let x = v.flatten().ok_or_else(|| format!("{name} has no value for action {a}"))?;
        return Ok(Checked { actual: x, tolerance: tol(x, 0.0, fl), basis: format!("{name} of action {a}"), alternatives: vec![] });
    }
    if let Some(pk) = s.pass {
        let vals = analysis::pass_metric_frames(conn, trace, pk, s.frames.f0, s.frames.f1, &[m.key]).map_err(|e| e.to_string())?;
        let d = vals
            .get(&m.key)
            .and_then(|v| Dist::of(v))
            .ok_or_else(|| format!("{name} has no values for pass {pk} in frames {}..={} (outside the analysis window?)", s.frames.f0, s.frames.f1))?;
        let spread = if d.n > 1 { d.p90 - d.p10 } else { 0.0 };
        return Ok(Checked {
            actual: d.median,
            tolerance: tol(d.median, spread, fl),
            basis: format!("{name} median across frames {}..={} of pass {pk} (n={})", s.frames.f0, s.frames.f1, d.n),
            alternatives: vec![("p10".into(), d.p10), ("p90".into(), d.p90), ("mean".into(), d.mean)],
        });
    }
    if let Some((t0, t1)) = s.range {
        let agg: Option<(i64, Option<f64>)> = row(
            conn,
            "WITH a AS (SELECT id, start_ns, end_ns FROM actions WHERE trace_id = ?1 AND end_ns > ?4 AND start_ns < ?5)
             SELECT count(*), CASE WHEN sum(a.end_ns - a.start_ns) > 0 THEN sum(v.value * (a.end_ns - a.start_ns)) / sum(a.end_ns - a.start_ns)
                               ELSE avg(v.value) END
             FROM a JOIN action_values v ON v.trace_id = ?1 AND v.action_id = a.id AND v.metric_index = ?2 AND v.sub_index = ?3
             WHERE v.value IS NOT NULL",
            params![trace, m.key.metric_index, m.key.sub_index, t0, t1],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
        let series: Option<Option<f64>> = row(
            conn,
            "WITH s AS (SELECT value, least(end_ns, ?5) - greatest(start_ns, ?4) AS ov FROM samples
                        WHERE trace_id = ?1 AND metric_index = ?2 AND sub_index = ?3 AND end_ns > ?4 AND start_ns < ?5
                          AND NOT (?6 AND value = 0))
             SELECT CASE WHEN sum(ov) > 0 THEN sum(value * ov) / sum(ov) ELSE avg(value) END FROM s",
            params![trace, m.key.metric_index, m.key.sub_index, t0, t1, model::is_ratio_metric(name.trim())],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
        let per_action = agg.and_then(|(n, v)| if n > 0 { v } else { None });
        let series = series.flatten();
        // Nsight's value over the range when stored (what metric_stats / metric_in_range report)
        let nsight = store::Store::from_connection(conn.try_clone().map_err(|e| e.to_string())?)
            .ok()
            .and_then(|st| st.exact_range_value(trace, m.key.metric_index, m.key.sub_index, t0, t1).ok().flatten().flatten());
        let (actual, basis) = match (nsight, per_action, series) {
            (Some(v), _, _) => (v, format!("{name} Nsight value over [{t0:.0}, {t1:.0}) ns")),
            (None, Some(v), _) => (v, format!("{name} duration-weighted per-action mean over [{t0:.0}, {t1:.0}) ns")),
            (None, None, Some(v)) => (v, format!("{name} series mean over [{t0:.0}, {t1:.0}) ns")),
            (None, None, None) => return Err(format!("{name} has no values or samples in [{t0:.0}, {t1:.0}) ns")),
        };
        let mut alternatives = Vec::new();
        if let (Some(_), Some(pv)) = (nsight, per_action) {
            alternatives.push(("per-action mean".into(), pv));
        }
        if let (true, Some(sv)) = (nsight.is_some() || per_action.is_some(), series) {
            alternatives.push(("series mean".into(), sv));
        }
        return Ok(Checked { actual, tolerance: tol(actual, 0.0, fl), basis, alternatives });
    }
    Err(format!("{} evidence needs actionId, passKey or t0Ns/t1Ns", metric))
}

/// Stall-type evidence in cycles: the PM cycles of the type's PM metrics over the scope's stall-analysed
/// actions (totals), or with `shader` that shader's estimated cycles (PM total × its share of the type's
/// samples), as `pass_breakdown` / `action_stalls` report `est_cycles`.
fn check_stall_cycles(conn: &Connection, trace: TraceId, s: &EvScope, what: &str, wanted: &[u32], shader: Option<u32>) -> Result<Checked, String> {
    let (scale, by_type, ids): (model::StallScale, HashMap<u32, f64>, Vec<u32>) = if let Some(a) = s.action {
        let (scale, _, by_type) = analysis::action_cycles(conn, trace, a).map_err(|e| e.to_string())?;
        (scale, by_type, vec![a])
    } else if let Some(pk) = s.pass {
        let pc = analysis::pass_cycles(conn, trace, pk, s.frames.f0, s.frames.f1).map_err(|e| e.to_string())?;
        let ids = analysis::pass_actions(conn, trace, pk, s.frames.f0, s.frames.f1).map_err(|e| e.to_string())?.into_iter().map(|a| a.0).collect();
        (pc.scale, pc.pm_by_type, ids)
    } else {
        return Err("stall evidence in cycles needs actionId or passKey (use a \"Stalled on <reason>\" metric with t0Ns/t1Ns for a time range)".into());
    };
    if !scale.has_cycles() {
        return Err("no SM clock in this trace's analysis: cycles are unavailable (re-run the analysis)".into());
    }
    let pm: f64 = wanted.iter().filter_map(|t| by_type.get(t)).sum();
    let actual = match shader {
        None => pm,
        Some(si) => {
            let sc = scope_stalls(conn, trace, &ids).map_err(|e| e.to_string())?;
            let tot = sc.by_type();
            let sh = sc.shaders.iter().find(|x| x.0 == si).ok_or_else(|| format!("shader {si} has no samples in this scope"))?;
            wanted
                .iter()
                .filter_map(|t| {
                    let n = sh.2.iter().find(|r| r.0 == *t).map_or(0, |r| r.1);
                    model::est_stall_cycles(by_type.get(t).copied(), n, tot.get(t).copied().unwrap_or(0))
                })
                .sum()
        }
    };
    Ok(Checked {
        actual,
        tolerance: tol(actual, 0.0, 0.5),
        basis: format!(
            "{what}: {} ({}; PM cycles summed over the stall-analysed actions in scope)",
            if shader.is_some() { "estimated cycles of the shader" } else { "PM stall cycles" },
            scale.cycle_unit
        ),
        alternatives: vec![],
    })
}

fn check_stall(conn: &Connection, trace: TraceId, s: &EvScope, what: &str, unit: &str, shader: Option<u32>) -> Result<Checked, String> {
    let types = stall_types(conn, trace).map_err(|e| e.to_string())?;
    if types.is_empty() {
        return Err("no shader-profiler stall data for this trace (not analysed)".into());
    }
    let q = what.trim().to_ascii_lowercase().replace([' ', '-'], "_");
    let wanted: Vec<u32> = types
        .iter()
        .filter(|(_, (n, short))| {
            n.to_ascii_lowercase().replace([' ', '-'], "_") == q || short.to_ascii_lowercase() == q || stall_group(short, n) == q
        })
        .map(|(t, _)| *t)
        .collect();
    if wanted.is_empty() {
        let mut names: Vec<String> = types.values().map(|(n, s)| format!("{n} ({s})")).collect();
        names.sort();
        return Err(format!("unknown stall type \"{what}\"; known: {}", names.join(", ")));
    }
    let samples_unit = unit.trim().eq_ignore_ascii_case("samples");
    if is_cycles(unit) {
        return check_stall_cycles(conn, trace, s, what, &wanted, shader);
    }
    if !samples_unit && !is_pct(unit) {
        return Err(format!("stall unit must be \"%\" (of samples), \"samples\" or \"cycles\", got \"{unit}\""));
    }
    // actions in scope, grouped by frame for the spread
    let acts: Vec<(u32, Option<u32>)> = if let Some(a) = s.action {
        vec![(a, None)]
    } else if let Some(pk) = s.pass {
        analysis::pass_actions(conn, trace, pk, s.frames.f0, s.frames.f1).map_err(|e| e.to_string())?.into_iter().map(|a| (a.0, Some(a.1))).collect()
    } else if let Some((t0, t1)) = s.range {
        rows(conn, "SELECT id, frame FROM actions WHERE trace_id = ? AND start_ns >= ? AND start_ns < ?", params![trace, t0, t1], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(|e| e.to_string())?
    } else {
        return Err("stall evidence needs actionId, passKey or t0Ns/t1Ns".into());
    };
    let ids: Vec<u32> = acts.iter().map(|a| a.0).collect();
    let sc = scope_stalls(conn, trace, &ids).map_err(|e| e.to_string())?;
    let share = |sc: &analysis::ScopeStalls, shader: Option<u32>| -> Option<(f64, f64)> {
        let (n, hit): (u64, u64) = match shader {
            Some(si) => {
                let s = sc.shaders.iter().find(|x| x.0 == si)?;
                (s.1, s.2.iter().filter(|r| wanted.contains(&r.0)).map(|r| r.1).sum())
            }
            None => (sc.samples(), sc.by_type().iter().filter(|(t, _)| wanted.contains(t)).map(|(_, n)| *n).sum()),
        };
        (n > 0).then(|| (hit as f64, 100.0 * hit as f64 / n as f64))
    };
    let (hit, p) = share(&sc, shader).ok_or_else(|| match shader {
        Some(si) => format!("shader {si} has no samples in this scope"),
        None => "no shader-profiler samples in this scope (outside the analysis window, or not shader work)".to_string(),
    })?;
    let actual = if samples_unit { hit } else { p };
    // spread across frames (percent only)
    let mut spread = 0.0;
    if !samples_unit {
        let mut by_frame: HashMap<u32, Vec<u32>> = HashMap::new();
        for (a, f) in &acts {
            if let Some(f) = f {
                by_frame.entry(*f).or_default().push(*a);
            }
        }
        if by_frame.len() > 1 {
            let mut per = Vec::new();
            for ids in by_frame.values() {
                if let Ok(scf) = scope_stalls(conn, trace, ids) {
                    if let Some((_, pf)) = share(&scf, shader) {
                        per.push(pf);
                    }
                }
            }
            if let Some(d) = Dist::of(&per).filter(|d| d.n > 1) {
                spread = d.p90 - d.p10;
            }
        }
    }
    let mut alternatives = Vec::new();
    if shader.is_none() {
        for (si, n, rs) in sc.shaders.iter().take(3) {
            let h: u64 = rs.iter().filter(|r| wanted.contains(&r.0)).map(|r| r.1).sum();
            alternatives.push((format!("shader {si}"), if samples_unit { h as f64 } else { 100.0 * h as f64 / (*n).max(1) as f64 }));
        }
    }
    let floor = if samples_unit { 0.5 } else { 0.1 };
    let scope_txt = match (s.action, s.pass) {
        (Some(a), _) => format!("action {a}"),
        (None, Some(pk)) => format!("pass {pk}, frames {}..={}", s.frames.f0, s.frames.f1),
        _ => "time range".into(),
    };
    Ok(Checked {
        actual,
        tolerance: tol(actual, spread, floor),
        basis: format!(
            "{what}: {} of {} samples{} ({scope_txt}, {} analysed actions)",
            if samples_unit { "count" } else { "share" },
            sc.samples(),
            shader.map(|s| format!(" of shader {s}")).unwrap_or_default(),
            sc.analysed_actions
        ),
        alternatives,
    })
}

fn check_gap(conn: &Connection, trace: TraceId, s: &EvScope, unit: &str) -> Result<Checked, String> {
    let scale = time_unit(unit).ok_or_else(|| format!("gap unit must be a time unit (ns, us, ms), got \"{unit}\""))?;
    let (t0, t1) = s.range.ok_or("gap evidence needs t0Ns and t1Ns")?;
    if t1 <= t0 {
        return Err(format!("gap needs t0Ns < t1Ns, got [{t0}, {t1})"));
    }
    let dur = t1 - t0;
    let slack = (dur * REL_TOLERANCE).max(1_000.0);
    let acts = rows(conn, "SELECT queue_row, start_ns, end_ns FROM actions WHERE trace_id = ? ORDER BY queue_row, start_ns", params![trace], |r| {
        Ok((r.get::<_, u32>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?))
    })
    .map_err(|e| e.to_string())?;
    let mut by_q: HashMap<u32, Vec<(f64, f64)>> = HashMap::new();
    for (q, a, b) in acts {
        by_q.entry(q).or_default().push((a, b));
    }
    let mid = 0.5 * (t0 + t1);
    let mut best: Option<(u32, f64, f64)> = None;
    let mut busy_txt = Vec::new();
    let mut queues: Vec<_> = by_q.into_iter().collect();
    queues.sort_by_key(|q| q.0);
    for (q, iv) in &queues {
        let busy: f64 = iv.iter().map(|&(a, b)| (b.min(t1 - slack) - a.max(t0 + slack)).max(0.0)).sum();
        if busy > 0.0 {
            busy_txt.push(format!("queue {q} busy {:.1}%", 100.0 * busy / dur));
            continue;
        }
        // the idle interval around the midpoint
        let g0 = iv.iter().filter(|x| x.0 <= mid).map(|x| x.1).fold(f64::NEG_INFINITY, f64::max);
        let g1 = iv.iter().filter(|x| x.0 >= mid).map(|x| x.0).fold(f64::INFINITY, f64::min);
        if g0.is_finite() && g1.is_finite() && g1 > g0 && best.is_none_or(|b| g1 - g0 > b.2 - b.1) {
            best = Some((*q, g0, g1));
        }
    }
    let (q, g0, g1) = best.ok_or_else(|| format!("[{t0:.0}, {t1:.0}) ns is not idle on any queue ({})", busy_txt.join(", ")))?;
    let actual = (g1 - g0) / scale;
    Ok(Checked {
        actual,
        tolerance: tol(actual, 0.0, 10.0 / scale),
        basis: format!("idle gap on queue {q}: [{g0:.0}, {g1:.0}) ns"),
        alternatives: vec![("claimed range length".into(), dur / scale)],
    })
}

fn push_bad(p: &mut Vec<Value>, field: String, msg: String) {
    p.push(json!({"field": field, "problem": msg}));
}

fn relative_path(f: &str) -> Result<String, String> {
    let p = f.trim().replace('\\', "/");
    let p = p.trim_start_matches("./").to_string();
    if p.is_empty() {
        return Err("empty file".into());
    }
    let b = p.as_bytes();
    if p.starts_with('/') || (b.len() > 1 && b[1] == b':') {
        return Err(format!("\"{f}\" is absolute; give the path relative to the engine repo root"));
    }
    if p.split('/').any(|s| s == "..") {
        return Err(format!("\"{f}\" leaves the repo (..)"));
    }
    Ok(p)
}

/// Validate `a` against the store. On success the insight (with `actual` / `tolerance` / headroom
/// bound filled) is returned; on failure every problem is listed.
pub fn validate(ctx: &Ctx<'_>, a: &ReportInsightArgs) -> ToolResult<Insight> {
    let c = ctx.conn;
    let meta = resolve_trace(ctx, Some(a.scope.trace_id))?;
    let trace = meta.id;
    let mut problems: Vec<Value> = Vec::new();

    if a.title.trim().is_empty() || a.title.chars().count() > 200 {
        push_bad(&mut problems, "title".into(), "must be 1-200 characters".into());
    }
    if a.finding.trim().is_empty() {
        push_bad(&mut problems, "finding".into(), "must not be empty".into());
    }
    if a.evidence.is_empty() || a.evidence.len() > 12 {
        push_bad(&mut problems, "evidence".into(), format!("give 1-12 evidence items, got {}", a.evidence.len()));
    }
    let all_frames = frames_of(c, trace)?;
    if let Some(pk) = a.scope.pass_key {
        if !pass_exists(c, trace, pk)? {
            push_bad(&mut problems, "scope.passKey".into(), format!("unknown pass key {pk} in trace {trace} (frame_summary / top_passes list them)"));
        }
    }
    if let Some(aid) = a.scope.action_id {
        if action_span(c, trace, aid)?.is_none() {
            push_bad(&mut problems, "scope.actionId".into(), format!("unknown action id {aid} in trace {trace}"));
        }
    }
    let scope_frames = check_frames(&all_frames, a.scope.frame_range);
    if let Err(e) = &scope_frames {
        push_bad(&mut problems, "scope.frameRange".into(), e.clone());
    }
    if let Some(r) = a.scope.time_range {
        if !(r.t0_ns.is_finite() && r.t1_ns.is_finite() && r.t1_ns > r.t0_ns && r.t0_ns >= 0.0 && r.t1_ns <= meta.duration_ns * 1.001 + 1.0) {
            push_bad(&mut problems, "scope.timeRange".into(), format!("need 0 <= t0Ns < t1Ns <= {:.0} (trace duration)", meta.duration_ns));
        }
    }

    let mut evidence: Vec<Evidence> = Vec::new();
    let mut stall_pct: Vec<f64> = Vec::new();
    for (i, e) in a.evidence.iter().enumerate() {
        let field = format!("evidence[{i}]");
        let frames = match check_frames(&all_frames, e.frames.or(a.scope.frame_range)) {
            Ok(f) => f,
            Err(m) => {
                push_bad(&mut problems, field, m);
                continue;
            }
        };
        let pass = e.pass_key.or(a.scope.pass_key);
        let action = e.action_id.or(if e.pass_key.is_some() { None } else { a.scope.action_id });
        if let Some(pk) = e.pass_key {
            if !pass_exists(c, trace, pk)? {
                push_bad(&mut problems, field, format!("unknown pass key {pk}"));
                continue;
            }
        }
        if let Some(aid) = e.action_id {
            if action_span(c, trace, aid)?.is_none() {
                push_bad(&mut problems, field, format!("unknown action id {aid}"));
                continue;
            }
        }
        let range = match (e.t0_ns, e.t1_ns) {
            (Some(x), Some(y)) => Some((x, y)),
            (None, None) => a.scope.time_range.map(|r| (r.t0_ns, r.t1_ns)),
            _ => {
                push_bad(&mut problems, field, "give both t0Ns and t1Ns".into());
                continue;
            }
        };
        if !e.value.is_finite() {
            push_bad(&mut problems, field, "value must be a finite number".into());
            continue;
        }
        let s = EvScope { pass, action, range, frames };
        let checked = match e.kind {
            EvidenceKind::PassTime => check_pass_time(c, trace, &s, &e.unit, &all_frames),
            EvidenceKind::Metric | EvidenceKind::Occupancy => match e.metric.as_deref() {
                Some(m) => check_metric(c, trace, &s, m, &e.unit),
                None => Err("metric evidence needs `metric`".into()),
            },
            EvidenceKind::Stall => match e.metric.as_deref() {
                Some(m) if m.trim().to_ascii_lowercase().starts_with("stalled on") => check_metric(c, trace, &s, m, &e.unit),
                Some(m) => check_stall(c, trace, &s, m, &e.unit, e.shader_index),
                None => Err("stall evidence needs `metric` (stall type, e.g. \"Long Scoreboard\")".into()),
            },
            EvidenceKind::Gap => check_gap(c, trace, &s, &e.unit),
        };
        match checked {
            Err(m) => push_bad(&mut problems, field, m),
            Ok(k) => {
                let off = (e.value - k.actual).abs();
                if off > k.tolerance {
                    let mut msg = format!(
                        "claimed {} {} but the store has {} {} ({}); accepted ±{}",
                        sig(e.value),
                        e.unit,
                        sig(k.actual),
                        e.unit,
                        k.basis,
                        sig(k.tolerance)
                    );
                    if !k.alternatives.is_empty() {
                        let alts: Vec<String> = k.alternatives.iter().map(|(n, v)| format!("{n} {}", sig(*v))).collect();
                        msg.push_str(&format!("; also: {}", alts.join(", ")));
                    }
                    problems.push(json!({"field": field, "problem": msg, "claimed": e.value, "actual": sig(k.actual), "tolerance": sig(k.tolerance)}));
                    continue;
                }
                if e.kind == EvidenceKind::Stall && is_pct(&e.unit) && !e.metric.as_deref().unwrap_or("").to_ascii_lowercase().starts_with("stalled on") {
                    stall_pct.push(k.actual);
                }
                evidence.push(Evidence {
                    kind: e.kind.id().to_string(),
                    metric: e.metric.clone(),
                    pass_key: pass,
                    action_id: action,
                    shader_index: e.shader_index,
                    t0_ns: range.map(|r| r.0),
                    t1_ns: range.map(|r| r.1),
                    frames: e.frames.or(a.scope.frame_range).map(|f| FrameRange { start: f.start, end: f.end }),
                    value: e.value,
                    unit: e.unit.trim().to_string(),
                    actual: Some(sig(k.actual)),
                    tolerance: Some(sig(k.tolerance)),
                });
            }
        }
    }

    // headroom: a range, capped by the cited stall fraction and the busiest unit of the pass
    let mut headroom: Option<Headroom> = None;
    if let Some(h) = &a.headroom {
        let ok_range = h.conservative_pct.is_finite()
            && h.optimistic_pct.is_finite()
            && 0.0 <= h.conservative_pct
            && h.conservative_pct <= h.optimistic_pct
            && h.optimistic_pct <= 100.0;
        if !ok_range {
            push_bad(&mut problems, "headroom".into(), "need 0 <= conservativePct <= optimisticPct <= 100".into());
        }
        let mut bounds: Vec<(f64, String)> = Vec::new();
        if !stall_pct.is_empty() {
            let f: f64 = stall_pct.iter().sum::<f64>().min(100.0);
            bounds.push((f, format!("removing the cited stalls ({f:.1}% of samples) gives at best t_new >= t*(1-{:.3})", f / 100.0)));
        }
        let pass = a.scope.pass_key.or_else(|| a.scope.action_id.and_then(|x| action_span(c, trace, x).ok().flatten().map(|s| s.2)));
        if let (Some(pk), Ok(fr)) = (pass, &scope_frames) {
            if let Some((unit, u)) = analysis::top_throughput(c, trace, pk, fr.f0, fr.f1)? {
                if u > 0.0 && u < 100.0 {
                    bounds.push((100.0 - u, format!("{unit} already runs at {u:.1}% of peak, so t_new >= t*{:.3}", u / 100.0)));
                }
            }
        }
        let bound = bounds.iter().map(|b| b.0).fold(f64::INFINITY, f64::min);
        if bound.is_finite() && h.optimistic_pct > bound + HEADROOM_SLACK_PCT {
            let why: Vec<&str> = bounds.iter().map(|b| b.1.as_str()).collect();
            push_bad(&mut problems, "headroom.optimisticPct".into(), format!("{:.1}% exceeds the bound {:.1}% ({})", h.optimistic_pct, bound, why.join("; ")));
        }
        if h.rationale.trim().is_empty() {
            push_bad(&mut problems, "headroom.rationale".into(), "state the assumptions behind the range".into());
        }
        headroom = Some(Headroom {
            conservative_pct: h.conservative_pct,
            optimistic_pct: h.optimistic_pct,
            rationale: h.rationale.trim().to_string(),
            bound_pct: bound.is_finite().then(|| sig(bound)),
        });
    }

    // source refs: in the repo (origin repo), else a shader file / hot line of the trace (origin trace),
    // else rejected with similar file names; without a configured repo, unknown files are "unresolved"
    let mut refs = Vec::new();
    for (i, r) in a.source_refs.iter().enumerate() {
        let field = format!("sourceRefs[{i}]");
        let file = match relative_path(&r.file) {
            Ok(f) => f,
            Err(m) => {
                push_bad(&mut problems, format!("{field}.file"), m);
                continue;
            }
        };
        let sr = SourceRef { file, line: r.line, note: r.note.clone().unwrap_or_default().trim().to_string(), origin: String::new(), line_text: None, shader: None };
        match crate::source::check_source_ref(c, trace, ctx.source_repo, sr)? {
            crate::source::RefCheck::Ok(sr) => refs.push(sr),
            crate::source::RefCheck::Bad(m) => push_bad(&mut problems, field, m),
        }
    }

    if !problems.is_empty() {
        let n = problems.len();
        let summary: Vec<String> = problems.iter().map(|p| format!("{}: {}", p["field"].as_str().unwrap_or("?"), p["problem"].as_str().unwrap_or("?"))).collect();
        return Err(ToolError::new("evidence_rejected", format!("insight rejected ({n} problem(s)): {}", summary.join(" | ")))
            .hint("use the actual values (or drop the claim), keep headroom under the bound, then call report_insight again")
            .details(json!({"problems": problems})));
    }
    Ok(Insight {
        id: 0,
        run_id: None,
        created_at_ms: 0,
        title: a.title.trim().to_string(),
        finding: a.finding.trim().to_string(),
        category: a.category.id().to_string(),
        severity: match a.severity {
            Severity::Info => "info",
            Severity::Low => "low",
            Severity::Medium => "medium",
            Severity::High => "high",
        }
        .to_string(),
        scope: InsightScope {
            trace_id: trace,
            pass_key: a.scope.pass_key,
            action_id: a.scope.action_id,
            frame_range: a.scope.frame_range.map(|f| FrameRange { start: f.start, end: f.end }),
            time_range: a.scope.time_range.map(|r| TimeRange { t0_ns: r.t0_ns, t1_ns: r.t1_ns }),
        },
        evidence,
        headroom,
        confidence: level(a.confidence).to_string(),
        fix_candidates: a.fix_candidates.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        source_refs: refs,
        doc_citation: a.doc_citation.clone().filter(|d| !d.trim().is_empty()),
    })
}

/// The `report_insight` tool: validate, then store through the sink when there is one.
pub fn report_insight(ctx: &Ctx<'_>, a: ReportInsightArgs) -> ToolResult<Value> {
    let mut ins = validate(ctx, &a)?;
    ins.run_id = ctx.run_id.map(str::to_string);
    ins.created_at_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let Some(sink) = ctx.insights else {
        return Ok(json!({"accepted": true, "stored": false, "insight": ins,
                         "note": "validated but not stored: this server is read-only (stdio); the app stores insights"}));
    };
    let id = sink(&ins).map_err(|e| ToolError::new("store_error", format!("insight validated but not stored: {e}")))?;
    ins.id = id;
    Ok(json!({"accepted": true, "stored": true, "id": id, "insight": ins}))
}
