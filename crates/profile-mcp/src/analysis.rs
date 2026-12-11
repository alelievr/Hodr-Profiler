//! Feature-3 adapter: per-pass SM breakdown, stall samples, occupancy limiter, shaders and source
//! hotspots (docs/FEATURE3_PASS_BREAKDOWN.md), as SQL over the store's analysis tables (schema v3+;
//! hotspots v4+). Older or never-analysed stores answer `analysis_not_available`.

use std::collections::{HashMap, HashSet};

use duckdb::{Connection, params};
use model::{MetricKey, ResolvedMetric, StallScale, TraceId};
use serde_json::{Value, json};

use crate::db::{ToolError, ToolResult, has_table, int_list, row, rows, shader_name_sql};
use crate::fmt::{Dist, metric_reliability, ns, pct, sig, us};

/// Shader-profiler sample counts under this are low confidence (FEATURE3 spec).
pub const LOW_CONFIDENCE_SAMPLES: u64 = 200;

// ------------------------------------------------------------------------------------------------
// shared lookups
// ------------------------------------------------------------------------------------------------

/// The trace's analysis state (`traces.analysis_*`, schema v3+).
#[derive(Debug, Clone, PartialEq)]
pub struct AnalysisInfo {
    pub state: &'static str,
    pub frames: u32,
    pub window: Option<(f64, f64)>,
    /// Every analysed window (the default one and those analysed on demand), merged and sorted.
    pub windows: Vec<(f64, f64)>,
}

fn has_analysis_columns(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT count(*) FROM information_schema.columns WHERE table_name = 'traces' AND column_name = 'analysis_state'",
        [],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

pub fn analysis_info(conn: &Connection, trace: TraceId) -> ToolResult<Option<AnalysisInfo>> {
    if !has_analysis_columns(conn) || !has_table(conn, "analysed_actions") {
        return Ok(None);
    }
    let r = row(
        conn,
        "SELECT coalesce(analysis_state, 'none'), coalesce(analysis_frames, 0), analysis_start_ns, analysis_end_ns FROM traces WHERE trace_id = ?",
        params![trace],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, Option<f64>>(2)?, r.get::<_, Option<f64>>(3)?)),
    )?;
    let windows: Vec<(f64, f64)> = if has_table(conn, "analysis_windows") {
        let v: Vec<(f64, f64)> =
            rows(conn, "SELECT start_ns, end_ns FROM analysis_windows WHERE trace_id = ?", params![trace], |r| Ok((r.get(0)?, r.get(1)?)))?;
        model::merge_spans(v).into_iter().map(|s| (s.start_ns, s.end_ns)).collect()
    } else {
        Vec::new()
    };
    Ok(r.map(|(s, frames, a, b)| AnalysisInfo {
        state: match s.as_str() {
            "partial" => "partial",
            "done" => "done",
            _ => "none",
        },
        frames,
        window: a.zip(b),
        windows: if windows.is_empty() { a.zip(b).into_iter().collect() } else { windows },
    }))
}

/// The analysis must exist (any state but "none").
fn require_analysis(conn: &Connection, trace: TraceId, what: &str) -> ToolResult<AnalysisInfo> {
    match analysis_info(conn, trace)? {
        Some(a) if a.state != "none" => Ok(a),
        Some(_) => Err(ToolError::new("analysis_not_available", format!("{what}: trace {trace} has not been analysed yet"))
            .hint("the app analyses every trace after import (job \"analyze\"); start it from the Breakdown tab, or use pass_stats meanwhile")),
        None => Err(ToolError::new("analysis_not_available", format!("{what}: this store has no analysis tables (schema before v3)"))
            .hint("open the store once in the app to migrate it, then analyse the trace")),
    }
}

fn window_json(a: &AnalysisInfo) -> Value {
    json!({
        "state": a.state, "frames": a.frames, "t0_ns": a.window.map(|w| ns(w.0)), "t1_ns": a.window.map(|w| ns(w.1)),
        "windows": a.windows.iter().map(|w| json!([ns(w.0), ns(w.1)])).collect::<Vec<_>>(),
    })
}

/// `TraceMeta.analysis` plus what the analysis holds, for `trace_overview`.
pub fn analysis_state(conn: &Connection, trace: TraceId) -> Value {
    let info = match analysis_info(conn, trace) {
        Ok(Some(a)) => a,
        Ok(None) => return json!({"state": "unavailable", "note": "store schema predates the analysis (v3); open it in the app to migrate"}),
        Err(e) => return json!({"state": "unknown", "note": e.to_string()}),
    };
    let mut v = window_json(&info);
    let count = |sql: &str| row(conn, sql, params![trace], |r| r.get::<_, i64>(0)).ok().flatten().unwrap_or(0);
    v["stall_analysed_actions"] = json!(count("SELECT count(*) FROM analysed_actions WHERE trace_id = ?"));
    v["breakdown_metrics"] = json!(count("SELECT count(*) FROM breakdown_metrics WHERE trace_id = ?"));
    if has_table(conn, "hotspot_shaders") {
        v["hotspot_shaders"] = json!(count("SELECT count(*) FROM hotspot_shaders WHERE trace_id = ?"));
    }
    if has_table(conn, "insights") {
        v["insights"] = json!(count("SELECT count(*) FROM insights WHERE trace_id = ?"));
    }
    v["note"] = json!(match info.state {
        "none" => "not analysed: pass_breakdown / action_stalls / occupancy_limiter / shader_hotspots are unavailable",
        "partial" => "analysis partial (running or cancelled): breakdown data may be incomplete",
        _ => "pass_breakdown, action_stalls, occupancy_limiter, shaders and shader_hotspots cover the analysis window frames",
    });
    v
}

/// Stall types of the trace: index → (name, short name).
pub fn stall_types(conn: &Connection, trace: TraceId) -> ToolResult<HashMap<u32, (String, String)>> {
    Ok(rows(conn, "SELECT idx, name, short_name FROM stall_types WHERE trace_id = ?", params![trace], |r| {
        Ok((r.get::<_, u32>(0)?, (r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
    })?
    .into_iter()
    .collect())
}

/// P3 taxonomy group of a stall type (triage guide): by short name, else by name.
pub fn stall_group(short: &str, name: &str) -> &'static str {
    let n = name.to_ascii_lowercase();
    match short {
        "LGSB" | "LGTHR" | "TEXTHR" => "memory_latency",
        "SHRTSB" | "MIOT" => "shared_memory_mio",
        "MATHTH" | "WAIT" | "DISPCH" => "alu_execution",
        "THDBAR" | "MEMBAR" => "warp_sync",
        "NOINST" | "BRANCH" | "DRAIN" => "front_end",
        "NOTSEL" | "SELECT" | "SLEEP" => "idle_not_limiting",
        "MISC" => "other",
        _ if n.contains("long scoreboard") || n.contains("lg throttle") || n.contains("tex") => "memory_latency",
        _ if n.contains("short scoreboard") || n.contains("mio") => "shared_memory_mio",
        _ if n.contains("math") || n.contains("wait") || n.contains("dispatch") => "alu_execution",
        _ if n.contains("barrier") => "warp_sync",
        _ if n.contains("instruction") || n.contains("branch") || n.contains("drain") => "front_end",
        _ if n.contains("selected") || n.contains("sleep") => "idle_not_limiting",
        _ => "other",
    }
}

/// Shader catalog: index → (display name, stage, file). The display name is the entry point (v8
/// `shaders.display_name`, the same name the app shows); the file stays as secondary text.
pub(crate) fn shader_catalog(conn: &Connection, trace: TraceId) -> ToolResult<HashMap<u32, (String, String, String)>> {
    let sql = format!("SELECT s.idx, {}, s.stage, s.file FROM shaders s WHERE s.trace_id = ?", shader_name_sql(conn, "s"));
    Ok(rows(conn, &sql, params![trace], |r| {
        Ok((r.get::<_, u32>(0)?, (r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))
    })?
    .into_iter()
    .collect())
}

/// Shader-profiler samples summed over some actions.
#[derive(Debug, Clone, Default)]
pub struct ScopeStalls {
    /// (shader index, samples, reasons (type, samples) largest first), most samples first.
    pub shaders: Vec<(u32, u64, Vec<(u32, u64)>)>,
    pub analysed_actions: u32,
    pub mixed: bool,
}

impl ScopeStalls {
    pub fn samples(&self) -> u64 {
        self.shaders.iter().map(|s| s.1).sum()
    }

    /// Samples per stall type summed over shaders.
    pub fn by_type(&self) -> HashMap<u32, u64> {
        let mut m = HashMap::new();
        for (_, _, rs) in &self.shaders {
            for &(t, n) in rs {
                *m.entry(t).or_insert(0) += n;
            }
        }
        m
    }
}

/// Stall samples of the given actions (ids inlined: integers only).
pub fn scope_stalls(conn: &Connection, trace: TraceId, actions: &[u32]) -> ToolResult<ScopeStalls> {
    if actions.is_empty() {
        return Ok(ScopeStalls::default());
    }
    let ids = int_list(actions);
    let (n, mixed) = row(
        conn,
        &format!("SELECT count(*), coalesce(bool_or(mixed), false) FROM analysed_actions WHERE trace_id = ? AND action_id IN ({ids})"),
        params![trace],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
    )?
    .unwrap_or((0, false));
    let totals = rows(
        conn,
        &format!(
            "SELECT shader_index, sum(samples)::BIGINT FROM action_shader_samples WHERE trace_id = ? AND action_id IN ({ids})
             GROUP BY shader_index"
        ),
        params![trace],
        |r| Ok((r.get::<_, u32>(0)?, r.get::<_, i64>(1)?.max(0) as u64)),
    )?;
    let reasons = rows(
        conn,
        &format!(
            "SELECT shader_index, type_index, sum(samples)::BIGINT FROM action_stalls WHERE trace_id = ? AND action_id IN ({ids})
             GROUP BY shader_index, type_index"
        ),
        params![trace],
        |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?, r.get::<_, i64>(2)?.max(0) as u64)),
    )?;
    let mut shaders: Vec<(u32, u64, Vec<(u32, u64)>)> = totals
        .into_iter()
        .filter(|t| t.1 > 0)
        .map(|(si, n)| {
            let mut rs: Vec<(u32, u64)> = reasons.iter().filter(|r| r.0 == si && r.2 > 0).map(|r| (r.1, r.2)).collect();
            rs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            (si, n, rs)
        })
        .collect();
    shaders.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    Ok(ScopeStalls { shaders, analysed_actions: n.clamp(0, i64::from(u32::MAX)) as u32, mixed })
}

/// Actions of a pass in a frame range: (id, frame, start, end).
pub fn pass_actions(conn: &Connection, trace: TraceId, pass_key: u32, f0: u32, f1: u32) -> ToolResult<Vec<(u32, u32, f64, f64)>> {
    rows(
        conn,
        "SELECT id, frame, start_ns, end_ns FROM actions WHERE trace_id = ? AND pass_key = ? AND frame BETWEEN ? AND ? ORDER BY start_ns, id",
        params![trace, pass_key, f0, f1],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
}

/// One resolved breakdown metric.
#[derive(Debug, Clone)]
pub struct BdMetric {
    pub name: String,
    pub group: String,
    pub unit: String,
    pub key: MetricKey,
}

pub fn breakdown_metrics(conn: &Connection, trace: TraceId) -> ToolResult<Vec<BdMetric>> {
    if !has_table(conn, "breakdown_metrics") {
        return Ok(Vec::new());
    }
    rows(
        conn,
        "SELECT name, grp, unit, metric_index, sub_index FROM breakdown_metrics WHERE trace_id = ? ORDER BY pos",
        params![trace],
        |r| {
            Ok(BdMetric {
                name: r.get(0)?,
                group: r.get(1)?,
                unit: r.get(2)?,
                key: MetricKey { metric_index: r.get(3)?, sub_index: r.get(4)? },
            })
        },
    )
}

/// Per metric key: the pass's per-frame duration-weighted values over a frame range (as pass_stats).
pub fn pass_metric_frames(
    conn: &Connection,
    trace: TraceId,
    pass_key: u32,
    f0: u32,
    f1: u32,
    keys: &[MetricKey],
) -> ToolResult<HashMap<MetricKey, Vec<f64>>> {
    let mut out: HashMap<MetricKey, Vec<f64>> = HashMap::new();
    if keys.is_empty() {
        return Ok(out);
    }
    let mis = int_list(keys.iter().map(|k| k.metric_index));
    // Nsight's value over the pass's instance per frame (docs/ALL_METRICS.md "Nsight-exact values"); frames with
    // several actions of the pass are left out (one per frame by construction)
    let shown = crate::exact::shown_filter(conn, trace)?;
    let sql = format!(
        "WITH a AS (SELECT id, frame FROM actions
                    WHERE trace_id = ?1 AND pass_key = ?2 AND frame BETWEEN ?3 AND ?4),
              one AS (SELECT frame FROM a GROUP BY frame HAVING count(*) = 1)
         SELECT v.metric_index, v.sub_index, a.frame, v.value
         FROM a JOIN one ON one.frame = a.frame JOIN action_values v ON v.trace_id = ?1 AND v.action_id = a.id AND v.value IS NOT NULL
         WHERE v.metric_index IN ({mis}) AND {shown}
         ORDER BY a.frame"
    );
    let mut st = conn.prepare(&sql)?;
    let it = st.query_map(params![trace, pass_key, f0, f1], |r| {
        Ok((MetricKey { metric_index: r.get(0)?, sub_index: r.get(1)? }, r.get::<_, f64>(3)?))
    })?;
    for x in it {
        let (k, v) = x?;
        if keys.contains(&k) {
            out.entry(k).or_default().push(v);
        }
    }
    Ok(out)
}

/// Median GPU time of the pass per frame (ns) and the PM sample interval, for reliability flags.
fn pass_time_median(conn: &Connection, trace: TraceId, pass_key: u32, f0: u32, f1: u32) -> ToolResult<Option<Dist>> {
    let v = rows(
        conn,
        "SELECT sum(end_ns - start_ns) FROM actions WHERE trace_id = ? AND pass_key = ? AND frame BETWEEN ? AND ? GROUP BY frame",
        params![trace, pass_key, f0, f1],
        |r| r.get::<_, f64>(0),
    )?;
    Ok(Dist::of(&v))
}

fn sample_interval(conn: &Connection, trace: TraceId) -> Option<f64> {
    row(conn, "SELECT sample_interval_ns FROM traces WHERE trace_id = ?", params![trace], |r| r.get::<_, Option<f64>>(0)).ok().flatten().flatten()
}

fn dist_json(d: &Dist) -> Value {
    json!({"median": sig(d.median), "p10": sig(d.p10), "p90": sig(d.p90), "n": d.n, "cv_pct": pct(d.cv * 100.0)})
}

/// Per-shader stall JSON with names, taxonomy groups, confidence flags and, per reason, the estimated
/// cycles (`model::est_stall_cycles`: the reason's exact PM cycles over the same actions × this shader's
/// share of that reason's profiler samples; `by_type` empty = no clock). Every reason with samples.
fn stalls_json(sc: &ScopeStalls, types: &HashMap<u32, (String, String)>, shaders: &HashMap<u32, (String, String, String)>, by_type: &HashMap<u32, f64>) -> Vec<Value> {
    let type_samples = sc.by_type();
    sc.shaders
        .iter()
        .map(|(si, n, rs)| {
            let (name, stage, file) = shaders.get(si).cloned().unwrap_or_else(|| (format!("shader {si}"), String::new(), String::new()));
            let mut groups: HashMap<&'static str, u64> = HashMap::new();
            let mut reasons: Vec<Value> = Vec::new();
            // the zero rule: a reason whose estimate shows as 0 cycles (its PM counter read 0 over these actions)
            // is listed apart with its samples instead of as "0 cycles"
            let mut zero_cycles: Vec<Value> = Vec::new();
            for &(t, c) in rs {
                let (tn, short) = types.get(&t).cloned().unwrap_or_else(|| (format!("type {t}"), String::new()));
                let g = stall_group(&short, &tn);
                *groups.entry(g).or_insert(0) += c;
                let est = model::est_stall_cycles(by_type.get(&t).copied(), c, type_samples.get(&t).copied().unwrap_or(0));
                let share = pct(100.0 * c as f64 / *n as f64);
                if est.is_some_and(|e| model::shows_as_zero(e, false)) {
                    zero_cycles.push(json!({"type": tn, "type_index": t, "samples": c, "pct_of_samples": share}));
                    continue;
                }
                reasons.push(json!({"type": tn, "short": short, "type_index": t, "group": g, "samples": c,
                                    "pct_of_samples": share, "est_cycles": est.map(sig)}));
            }
            let mut by_group: Vec<(&str, u64)> = groups.into_iter().collect();
            by_group.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            let mut v = json!({
                "shader_index": si, "shader": name, "stage": stage, "file": file, "samples": n,
                "low_confidence": *n < LOW_CONFIDENCE_SAMPLES,
                "reasons": reasons,
                "by_group_pct": by_group.iter().map(|(g, c)| json!({"group": g, "pct": pct(100.0 * *c as f64 / *n as f64)})).collect::<Vec<_>>(),
            });
            if !zero_cycles.is_empty() {
                v["reasons_zero_pm_cycles"] = json!(zero_cycles);
            }
            v
        })
        .collect()
}

/// JSON of one pipe row (`model::PipeCycles`).
fn pipe_json(p: &model::PipeCycles) -> Value {
    json!({
        "label": p.label, "metric": p.metric, "kind": p.kind, "ops": p.ops,
        "busy_cycles": sig(p.busy_cycles), "pct_of_elapsed": p.pct_of_elapsed.map(pct),
        "active_cycles": p.active_cycles.map(sig), "lanes_of_32": p.lanes.map(sig),
        "instructions": p.instructions.iter().map(|i| json!({"label": i.label, "count": sig(i.count)})).collect::<Vec<_>>(),
    })
}

/// How the cycles are derived, for the tool outputs.
pub const CYCLES_HOW: &str = "stall cycles of reason R = PM 'Stalled on R' (average warps per SM in that state per cycle) x SM-cycles elapsed (duration x SM clock 'GPC Frequency', MHz = cycles/us) x SM count; each stalled warp counts once per cycle (warp-cycles). The 19 states sum to resident warps x elapsed SM-cycles. 'Stalled on Selected' = issuing (not a stall); 'Not Selected' = eligible but another warp issued (not a latency stall). Pipe busy cycles = % of peak / 100 x elapsed SM-cycles ('issued' = instructions issued at the pipe's peak rate; 'active' = counted busy cycles). Pipes overlap: never add them; Issue is the shared limit. SM Throughput is the busiest SM unit's % of peak, not a pipe sum. Unit 'cycles per SM' = unknown GPU (no SM count).";

/// "CS Warp Can't Launch - Register Limited" (% of cycles) from which registers count as the occupancy limiter.
const REG_WAIT_PCT: f64 = 10.0;

/// Throughput-style metrics ("% of peak") among the breakdown + default metrics, by name.
const THROUGHPUT_UNITS: &[&str] = &[
    "SM Throughput",
    "SM Issue Stage Throughput",
    "SM ALU Pipe Throughput",
    "SM FMA Pipe Throughput",
    "SM FMAHeavy Pipe Throughput",
    "SM XU Pipe Throughput",
    "SM ALU 64-bit Pipe Throughput",
    "SM Tensor Pipe Active",
    "SM Uniform Pipe Active",
    "L1TEX Throughput",
    "L1TEX LSU Data-Stage Throughput",
    "L1TEX Texture Data-Stage Throughput",
    "VidL2 Throughput",
    "VRAM Total Bandwidth",
    // Thor GB10B: its L2, and the memory controller's DRAM throughput from the GPU
    "L2 Throughput",
    "GPU Reads",
    "GPU Writes",
];

/// The highest "% of peak" unit of a pass: (name, median %). Used for the verdict and the headroom cap.
pub fn top_throughput(conn: &Connection, trace: TraceId, pass_key: u32, f0: u32, f1: u32) -> ToolResult<Option<(String, f64)>> {
    let ms = breakdown_metrics(conn, trace)?;
    let units: Vec<&BdMetric> = ms.iter().filter(|m| THROUGHPUT_UNITS.contains(&m.name.as_str())).collect();
    let keys: Vec<MetricKey> = units.iter().map(|m| m.key).collect();
    let vals = pass_metric_frames(conn, trace, pass_key, f0, f1, &keys)?;
    Ok(units
        .iter()
        .filter_map(|m| vals.get(&m.key).and_then(|v| Dist::of(v)).map(|d| (m.name.clone(), d.median)))
        .max_by(|a, b| a.1.total_cmp(&b.1)))
}


// ------------------------------------------------------------------------------------------------
// stall / pipe cycles (same model functions as the app's store: identical numbers)
// ------------------------------------------------------------------------------------------------

/// Resolved breakdown metrics with their counter ids (clock group included).
pub fn resolved_metrics(conn: &Connection, trace: TraceId) -> ToolResult<Vec<ResolvedMetric>> {
    if !has_table(conn, "breakdown_metrics") {
        return Ok(Vec::new());
    }
    rows(
        conn,
        "SELECT name, grp, unit, metric_index, sub_index, full_id FROM breakdown_metrics WHERE trace_id = ? ORDER BY pos",
        params![trace],
        |r| {
            Ok(ResolvedMetric {
                name: r.get(0)?,
                group: r.get(1)?,
                unit: r.get(2)?,
                key: MetricKey { metric_index: r.get(3)?, sub_index: r.get(4)? },
                full_id: r.get(5)?,
            })
        },
    )
}

fn gpu_name(conn: &Connection, trace: TraceId) -> ToolResult<Option<String>> {
    Ok(row(conn, "SELECT gpu_name FROM traces WHERE trace_id = ?", params![trace], |r| r.get::<_, Option<String>>(0))?.flatten())
}

/// Median of the trace's per-action clock values (MHz).
fn trace_median_clock(conn: &Connection, trace: TraceId, k: MetricKey) -> ToolResult<Option<f64>> {
    Ok(row(
        conn,
        "SELECT median(value) FROM action_values WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND value > 0",
        params![trace, k.metric_index, k.sub_index],
        |r| r.get::<_, Option<f64>>(0),
    )?
    .flatten())
}

/// The trace's stall scale (trace median clock), as the app's `get_stall_scale`.
pub fn trace_scale(conn: &Connection, trace: TraceId) -> ToolResult<StallScale> {
    let clock = match resolved_metrics(conn, trace)?.iter().find(|m| m.group == model::CLOCK_GROUP) {
        Some(m) => trace_median_clock(conn, trace, m.key)?,
        None => None,
    };
    Ok(StallScale::for_gpu(gpu_name(conn, trace)?.as_deref(), clock))
}

/// Stall and pipe cycles of a pass over a frame range (`model::aggregate_pass_frames`, as the app).
#[derive(Debug, Clone, Default)]
pub struct PassCycles {
    pub scale: StallScale,
    /// Per stall metric name: cycles per frame (frame order). Empty without a clock.
    pub stalls: Vec<(String, Vec<f64>)>,
    /// SM-cycles elapsed per frame over the actions holding stall values.
    pub elapsed: Vec<f64>,
    /// Issue stage and math pipes (`model::pipe_rows`: medians across frames).
    pub issue: Option<model::PipeCycles>,
    pub pipes: Vec<model::PipeCycles>,
    /// PM cycles per shader-profiler stall type over the pass's stall-analysed actions in range (totals,
    /// for the per-shader estimate).
    pub pm_by_type: HashMap<u32, f64>,
    /// PM cycles per stall metric name over the same stall-analysed actions (totals).
    pub pm_totals: HashMap<String, f64>,
}

pub fn pass_cycles(conn: &Connection, trace: TraceId, pass_key: u32, f0: u32, f1: u32) -> ToolResult<PassCycles> {
    let ms = resolved_metrics(conn, trace)?;
    let gpu = gpu_name(conn, trace)?;
    let clock_key = ms.iter().find(|m| m.group == model::CLOCK_GROUP).map(|m| m.key);
    let mut out = PassCycles { scale: StallScale::for_gpu(gpu.as_deref(), None), ..PassCycles::default() };
    let Some(ck) = clock_key else { return Ok(out) };
    let stall_keys: HashSet<MetricKey> = ms.iter().filter(|m| m.group == "stalls").map(|m| m.key).collect();
    let pipe_keys: HashSet<MetricKey> = ms.iter().filter(|m| model::is_pipe_cycle_metric(&m.name)).map(|m| m.key).collect();
    let count_keys: HashSet<MetricKey> = ms.iter().filter(|m| model::is_count_metric(&m.name)).map(|m| m.key).collect();
    let keys: Vec<MetricKey> = ms.iter().filter(|m| m.group == "stalls" || m.group == "pipes" || m.key == ck).map(|m| m.key).collect();
    let mis = int_list(keys.iter().map(|k| k.metric_index));
    let sis = int_list(keys.iter().map(|k| k.sub_index));
    let shown = crate::exact::shown_filter(conn, trace)?;
    let rows_: Vec<model::PassValueRow> = rows(
        conn,
        &format!(
            "WITH a AS (SELECT id, frame, end_ns - start_ns AS dur FROM actions
                        WHERE trace_id = ?1 AND pass_key = ?2 AND frame BETWEEN ?3 AND ?4)
             SELECT a.frame, a.dur, v.action_id, v.metric_index, v.sub_index, v.value
             FROM action_values v JOIN a ON v.action_id = a.id
             WHERE v.trace_id = ?1 AND v.value IS NOT NULL AND {shown} AND v.metric_index IN ({mis}) AND v.sub_index IN ({sis})"
        ),
        params![trace, pass_key, f0, f1],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, MetricKey { metric_index: r.get(3)?, sub_index: r.get(4)? }, r.get(5)?)),
    )?;
    let clock = match model::pass_clock(&rows_, ck) {
        Some(c) => Some(c),
        None => trace_median_clock(conn, trace, ck)?,
    };
    out.scale = StallScale::for_gpu(gpu.as_deref(), clock);
    let Some(clock) = out.scale.clock_mhz else { return Ok(out) };
    let sms = out.scale.sms();
    let agg = model::aggregate_pass_frames(&rows_, &keys, &stall_keys, &pipe_keys, &count_keys, Some((ck, clock)), sms);
    for m in ms.iter().filter(|m| stall_keys.contains(&m.key)) {
        if let Some(v) = agg.per_key.get(&m.key) {
            out.stalls.push((m.name.clone(), v.clone()));
        }
    }
    out.elapsed = agg.elapsed.clone().unwrap_or_default();
    let elapsed_median = model::stats_of(out.elapsed.clone()).map(|s| s.median);
    let busy = |k: MetricKey| agg.pipe_cycles.get(&k).cloned().and_then(model::stats_of).map(|st| (st.median, Some(st)));
    let value = |k: MetricKey| agg.per_key.get(&k).cloned().and_then(model::stats_of).map(|st| st.median);
    (out.issue, out.pipes) = model::pipe_rows(&ms, elapsed_median, &busy, &value);
    let analysed: HashSet<u32> = rows(
        conn,
        "SELECT x.action_id FROM analysed_actions x JOIN actions a ON a.trace_id = x.trace_id AND a.id = x.action_id
         WHERE x.trace_id = ?1 AND a.pass_key = ?2 AND a.frame BETWEEN ?3 AND ?4",
        params![trace, pass_key, f0, f1],
        |r| r.get::<_, u32>(0),
    )?
    .into_iter()
    .collect();
    let pm = model::pm_stall_cycles(&rows_, &stall_keys, (ck, clock), sms, |a| analysed.contains(&a));
    out.pm_totals = ms.iter().filter_map(|m| pm.get(&m.key).map(|&c| (m.name.clone(), c))).collect();
    out.pm_by_type = pm_by_type(conn, trace, &out.pm_totals)?;
    Ok(out)
}

/// `model::pm_cycles_by_type` with the trace's shader-profiler stall types.
fn pm_by_type(conn: &Connection, trace: TraceId, totals: &HashMap<String, f64>) -> ToolResult<HashMap<u32, f64>> {
    let types: Vec<model::StallType> = rows(conn, "SELECT idx, name, short_name FROM stall_types WHERE trace_id = ?", params![trace], |r| {
        Ok(model::StallType { index: r.get(0)?, name: r.get(1)?, short_name: r.get(2)?, color: [0.0; 4] })
    })?;
    Ok(model::pm_cycles_by_type(&types, totals.iter().map(|(n, c)| (n.as_str(), *c))))
}

/// PM stall cycles of one action per stall metric (its own clock, else the trace median), as the app's
/// `action_stall_cycles`; plus the per-type totals for the per-shader estimate.
pub fn action_cycles(conn: &Connection, trace: TraceId, action: u32) -> ToolResult<(StallScale, HashMap<String, f64>, HashMap<u32, f64>)> {
    let shown = crate::exact::shown_filter(conn, trace)?;
    let rs: Vec<(String, String, f64, f64)> = rows(
        conn,
        &format!(
            "SELECT b.name, b.grp, v.value, a.end_ns - a.start_ns FROM action_values v
             JOIN breakdown_metrics b ON b.trace_id = v.trace_id AND b.metric_index = v.metric_index AND b.sub_index = v.sub_index
             JOIN actions a ON a.trace_id = v.trace_id AND a.id = v.action_id
             WHERE v.trace_id = ?1 AND v.action_id = ?2 AND v.value IS NOT NULL AND {shown} AND b.grp IN ('stalls', ?3)"
        ),
        params![trace, action, model::CLOCK_GROUP],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let own = rs.iter().find(|r| r.1 == model::CLOCK_GROUP && r.2 > 0.0).map(|r| r.2);
    let scale = match own {
        Some(c) => StallScale::for_gpu(gpu_name(conn, trace)?.as_deref(), Some(c)),
        None => trace_scale(conn, trace)?,
    };
    let Some(clock) = scale.clock_mhz else { return Ok((scale, HashMap::new(), HashMap::new())) };
    let pm: HashMap<String, f64> =
        rs.iter().filter(|r| r.1 == "stalls").map(|r| (r.0.clone(), model::stall_cycles(r.2, r.3, clock, scale.sms()))).collect();
    let by_type = pm_by_type(conn, trace, &pm)?;
    Ok((scale, pm, by_type))
}

/// SM cycles of all work in `[t0, t1)` from Nsight's value of each metric over the range, as the app's
/// `get_range_stall_cycles` (docs/ALL_METRICS.md "Nsight-exact values"; `pending` > 0 = values still to fetch).
pub fn range_cycles(conn: &Connection, trace: TraceId, t0: f64, t1: f64) -> ToolResult<model::RangeCycles> {
    let st = store::Store::from_connection(conn.try_clone()?).map_err(crate::allmetrics::store_err)?;
    st.range_stall_cycles(trace, t0, t1).map_err(crate::allmetrics::store_err)
}


// ------------------------------------------------------------------------------------------------
// tools
// ------------------------------------------------------------------------------------------------

/// Per pass across frames: breakdown metrics by group, PC-sampling stalls per shader with taxonomy
/// groups, sample counts, confidence / mixed flags, frames analysed and a verdict line.
pub fn pass_breakdown(conn: &Connection, trace: TraceId, pass_key: u32, frames: (u32, u32)) -> ToolResult<Value> {
    let info = require_analysis(conn, trace, "pass_breakdown")?;
    let (f0, f1) = frames;
    let acts = pass_actions(conn, trace, pass_key, f0, f1)?;
    if acts.is_empty() {
        return Err(ToolError::new("no_instances", format!("pass {pass_key} has no actions in frames {f0}..={f1}")));
    }
    let frames_analysed = {
        let mut fs: Vec<u32> = acts.iter().filter(|a| info.windows.iter().any(|&(w0, w1)| a.2 >= w0 && a.2 < w1)).map(|a| a.1).collect();
        fs.sort_unstable();
        fs.dedup();
        fs.len()
    };
    let si = sample_interval(conn, trace);
    let pt = pass_time_median(conn, trace, pass_key, f0, f1)?;
    let pass_median = pt.map_or(0.0, |d| d.median);

    let ms: Vec<BdMetric> = breakdown_metrics(conn, trace)?.into_iter().filter(|m| m.group != model::CLOCK_GROUP).collect();
    let keys: Vec<MetricKey> = ms.iter().map(|m| m.key).collect();
    let mut vals = pass_metric_frames(conn, trace, pass_key, f0, f1, &keys)?;
    // stall metrics in cycles (same computation as the app's Breakdown tab)
    let pc = pass_cycles(conn, trace, pass_key, f0, f1)?;
    let cycles = !pc.stalls.is_empty();
    if cycles {
        for m in ms.iter().filter(|m| m.group == "stalls") {
            match pc.stalls.iter().find(|x| x.0 == m.name) {
                Some((_, v)) => vals.insert(m.key, v.clone()),
                None => vals.remove(&m.key),
            };
        }
    }
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    let stall_sum: f64 = ms
        .iter()
        .filter(|m| m.group == "stalls" && m.name != model::ISSUING_METRIC)
        .filter_map(|m| vals.get(&m.key).and_then(|v| Dist::of(v)).map(|d| d.median.max(0.0)))
        .sum();
    for m in &ms {
        let Some(d) = vals.get(&m.key).and_then(|v| Dist::of(v)) else { continue };
        let unit = if cycles && m.group == "stalls" { pc.scale.cycle_unit.clone() } else { m.unit.clone() };
        let mut v = json!({"name": m.name, "key": format!("{}:{}", m.key.metric_index, m.key.sub_index), "unit": unit,
                           "stats": dist_json(&d), "reliability": metric_reliability(d.cv, pass_median, si)});
        if m.group == "stalls" && m.name != model::ISSUING_METRIC && stall_sum > 0.0 {
            v[if cycles { "pct_of_stall_cycles" } else { "pct_of_stalled_warps" }] = json!(pct(100.0 * d.median.max(0.0) / stall_sum));
        }
        match groups.iter_mut().find(|g| g.0 == m.group) {
            Some(g) => g.1.push(v),
            None => groups.push((m.group.clone(), vec![v])),
        }
    }
    // stall metrics (the zero rule, `model::stall_visibility`): largest first; a median that shows as 0 but a
    // non-zero frame goes to "stalls_nonzero_in_some_frames" with its p90 / max; 0 everywhere is left out
    let warps = !cycles;
    let mut some_frames: Vec<Value> = Vec::new();
    for m in ms.iter().filter(|m| m.group == "stalls") {
        let Some(d) = vals.get(&m.key).and_then(|v| Dist::of(v)) else { continue };
        if model::stall_visibility(d.median, d.max, warps) == model::StallVisibility::SomeFrames {
            let nz = vals.get(&m.key).map_or(0, |v| v.iter().filter(|x| !model::shows_as_zero(**x, warps)).count());
            some_frames.push(json!({"name": m.name, "median": 0, "p90": sig(d.p90), "max": sig(d.max), "frames_nonzero": nz, "frames": d.n}));
        }
    }
    for g in groups.iter_mut().filter(|g| g.0 == "stalls") {
        g.1.retain(|v| v["stats"]["median"].as_f64().is_some_and(|x| !model::shows_as_zero(x, warps)));
        g.1.sort_by(|a, b| b["stats"]["median"].as_f64().unwrap_or(0.0).total_cmp(&a["stats"]["median"].as_f64().unwrap_or(0.0)));
    }
    if !some_frames.is_empty() {
        groups.push(("stalls_nonzero_in_some_frames".into(), some_frames));
    }
    let metrics: serde_json::Map<String, Value> = groups.into_iter().map(|(g, v)| (g, Value::Array(v))).collect();

    let ids: Vec<u32> = acts.iter().map(|a| a.0).collect();
    let sc = scope_stalls(conn, trace, &ids)?;
    let types = stall_types(conn, trace)?;
    let shaders = shader_catalog(conn, trace)?;
    let samples = sc.samples();
    let cycles_json = if cycles {
        let elapsed = Dist::of(&pc.elapsed);
        let issuing = pc.stalls.iter().find(|x| x.0 == model::ISSUING_METRIC).and_then(|x| Dist::of(&x.1));
        let all: Vec<(String, Dist, usize)> = pc
            .stalls
            .iter()
            .filter(|x| x.0 != model::ISSUING_METRIC)
            .filter_map(|x| Dist::of(&x.1).map(|d| (x.0.clone(), d, x.1.iter().filter(|v| !model::shows_as_zero(**v, false)).count())))
            .collect();
        let vis = |d: &Dist| model::stall_visibility(d.median, d.max, false);
        let mut reasons: Vec<(String, Dist)> = all.iter().filter(|x| vis(&x.1) == model::StallVisibility::Shown).map(|x| (x.0.clone(), x.1)).collect();
        reasons.sort_by(|a, b| b.1.median.total_cmp(&a.1.median));
        // the zero rule: a reason whose median per frame is 0 but which is non-zero in some frames is not lost
        let mut sometimes: Vec<&(String, Dist, usize)> = all.iter().filter(|x| vis(&x.1) == model::StallVisibility::SomeFrames).collect();
        sometimes.sort_by(|a, b| b.1.max.total_cmp(&a.1.max));
        let em = elapsed.map(|d| d.median).filter(|e| *e > 0.0);
        json!({
            "unit": pc.scale.cycle_unit, "sm_count": pc.scale.sm_count, "clock_mhz": pc.scale.clock_mhz.map(sig),
            "elapsed_sm_cycles": elapsed.map(|d| dist_json(&d)),
            "issuing_cycles": issuing.map(|d| dist_json(&d)),
            "stall_reasons": reasons.iter().map(|(n, d)| json!({"metric": n, "label": model::metric_label(n), "cycles": dist_json(d),
                "pct_of_elapsed": em.map(|e| pct(100.0 * d.median / e))})).collect::<Vec<_>>(),
            "stall_reasons_nonzero_in_some_frames": sometimes.iter().map(|(n, d, nz)| json!({"metric": n, "label": model::metric_label(n),
                "median": 0, "p90": sig(d.p90), "max": sig(d.max), "frames_nonzero": nz, "frames": d.n})).collect::<Vec<_>>(),
            "issue": pc.issue.as_ref().map(pipe_json),
            "math_pipes": pc.pipes.iter().map(pipe_json).collect::<Vec<_>>(),
            "pipes_note": model::PIPES_NOTE,
            "how": CYCLES_HOW,
        })
    } else {
        let in_catalog = row(conn, "SELECT count(*) > 0 FROM metrics WHERE trace_id = ? AND name = ?", params![trace, model::CLOCK_METRIC], |r| {
            r.get::<_, bool>(0)
        })?
        .unwrap_or(false);
        let note = if in_catalog {
            "no SM clock in this trace's analysis (analysed before 'GPC Frequency' was read): stall metrics are average warps per SM; re-run the analysis for cycle counts"
        } else {
            "no SM clock counter in this GPU's metric set ('GPC Frequency' is not in the catalog, e.g. Jetson Thor): stall metrics stay average warps per SM; compare reasons by pct_of_stalled_warps"
        };
        json!({"available": false, "unit": pc.scale.cycle_unit, "note": note})
    };

    // verdict: the top PM stall reason in cycles (Selected = issuing and Not Selected = eligible are not latency
    // stalls; the share is of every state but Selected)
    let top_stall_cycles = if cycles {
        let meds: Vec<(&String, f64)> = pc.stalls.iter().filter(|x| x.0 != model::ISSUING_METRIC).filter_map(|x| Dist::of(&x.1).map(|d| (&x.0, d.median))).collect();
        let total: f64 = meds.iter().map(|x| x.1.max(0.0)).sum();
        meds.iter()
            .filter(|x| x.0 != model::NOT_SELECTED_METRIC && x.1 > 0.0)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(n, c)| json!({"metric": n, "label": model::metric_label(n), "cycles": sig(*c), "unit": pc.scale.cycle_unit,
                                 "pct_of_stall_cycles": (total > 0.0).then(|| pct(100.0 * c / total))}))
    } else {
        None
    };
    let top_unit = top_throughput(conn, trace, pass_key, f0, f1)?;
    let by_type = sc.by_type();
    let top_stall = by_type.iter().max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0))).map(|(t, n)| {
        let (tn, short) = types.get(t).cloned().unwrap_or_else(|| (format!("type {t}"), String::new()));
        (tn, stall_group(&short, "").to_string(), 100.0 * *n as f64 / samples.max(1) as f64)
    });
    let bound = match &top_unit {
        Some((_, u)) if *u >= 80.0 => "throughput bound (a unit is above 80% of peak)",
        Some((_, u)) if *u < 60.0 => "latency bound (every unit below 60% of peak): look at stalls and occupancy",
        Some(_) => "mixed (top unit 60-80% of peak)",
        None => "unknown (no throughput metrics in the analysis window)",
    };
    let mut notes: Vec<String> = Vec::new();
    if samples < LOW_CONFIDENCE_SAMPLES {
        notes.push(format!("only {samples} shader-profiler samples: stall shares are low confidence"));
    }
    if sc.mixed {
        notes.push("mixed: the pass's pipeline was unknown for some actions, so every shader active in their time window was kept (overlapping work may leak in)".into());
    }
    if frames_analysed == 0 {
        notes.push("the pass did not run inside the analysis window in this frame range: metrics/stalls are empty".into());
    }
    Ok(json!({
        "trace": trace,
        "pass_key": pass_key,
        "frames": {"start": f0, "end": f1, "analysed": frames_analysed},
        "analysis_window": window_json(&info),
        "gpu_time_us": pt.map(|d| json!({"median": us(d.median), "p10": us(d.p10), "p90": us(d.p90)})),
        "verdict": {
            "top_unit": top_unit.as_ref().map(|(n, v)| json!({"name": n, "pct_of_peak": sig(*v)})),
            "top_stall": top_stall.as_ref().map(|(n, g, p)| json!({"type": n, "group": g, "pct_of_samples": pct(*p)})),
            "top_stall_cycles": top_stall_cycles,
            "bound": bound,
        },
        "stall_samples": {
            "samples": samples,
            "actions_analysed": sc.analysed_actions,
            "mixed": sc.mixed,
            "low_confidence": samples < LOW_CONFIDENCE_SAMPLES,
            "shaders": stalls_json(&sc, &types, &shaders, &pc.pm_by_type),
            "est_cycles_note": "est_cycles per reason = the reason's exact PM stall cycles over the pass's stall-analysed actions in range x this shader's share of that reason's profiler samples (unit as cycles.unit); null = no PM counterpart or no clock: use pct_of_samples, a share of profiler samples",
        },
        "cycles": cycles_json,
        "metrics": metrics,
        "notes": notes,
        "units": "pipes/memory: % of peak; stalls: cycles (see cycles.unit and cycles.how; per frame, median across frames; pct_of_stall_cycles excludes Selected), or avg warps per SM when cycles.available is false; divergence: threads per warp of 32; occupancy: see occupancy_limiter. pct_of_samples = % of the shader's profiler samples.",
        "next": "occupancy_limiter(pass_key) for why more warps are not resident; shader_hotspots(pass_key) for the hot source lines; report_insight to record a finding",
    }))
}

/// SM cycles of all work in a time range from Nsight's values over it: elapsed SM-cycles, cycles per stall reason,
/// issuing, the Issue stage and math pipes as busy cycles (`model::integrate_range`, as the app). Missing values are
/// fetched through the app (`ctx.exact`) when it runs.
pub fn range_stall_cycles(ctx: &crate::tools::Ctx<'_>, trace: TraceId, t0: f64, t1: f64) -> ToolResult<Value> {
    let conn = ctx.conn;
    require_analysis(conn, trace, "range_stall_cycles")?;
    let mut r = range_cycles(conn, trace, t0, t1)?;
    let fetch = if r.pending > 0 {
        let req = model::ExactRequest {
            frame_start: None,
            frame_end: None,
            window_start_ns: None,
            window_end_ns: None,
            groups: vec![model::ExactGroup { passes: Vec::new(), lanes: r.pending_lanes.clone(), ranges: vec![(t0, t1)], tier: 0 }],
        };
        let f = crate::exact::ensure(ctx, trace, req, u64::from(r.pending));
        if f.as_ref().is_some_and(|v| v["fetched"] == true) {
            r = range_cycles(conn, trace, t0, t1)?;
        }
        f
    } else {
        None
    };
    let mut v = serde_json::to_value(&r).map_err(|e| ToolError::new("internal", e.to_string()))?;
    if let Some(f) = fetch {
        v["nsight_fetch"] = f;
    }
    if let Some(a) = v["stalls"].as_array_mut() {
        let warps = r.elapsed_sm_cycles.is_none();
        a.retain(|x| x["cycles"].as_f64().is_some_and(|c| !model::shows_as_zero(c, warps)));
    }
    let span = t1 - t0;
    v["note"] = json!(if r.pending > 0 {
        format!("{} metrics' Nsight values over the range are still to fetch: no cycles until they are in (never estimated)", r.pending)
    } else if r.elapsed_sm_cycles.is_none() && r.covered_ns > 0.0 {
        "no SM clock in this trace's analysis: re-run the analysis for cycle counts".to_string()
    } else if r.covered_ns + 1.0 < span {
        format!("cycles cover only {:.1}% of the range ({} of {} ns): Nsight has metric data for part of it only", 100.0 * r.covered_ns / span, ns(r.covered_ns), ns(span))
    } else {
        "whole range covered".to_string()
    });
    v["pipes_note"] = json!(model::PIPES_NOTE);
    v["how"] = json!(CYCLES_HOW);
    Ok(v)
}

/// One action's PC-sampling stall reasons per shader, with the action's time range to cite.
pub fn action_stalls(conn: &Connection, trace: TraceId, action_id: u32) -> ToolResult<Value> {
    let info = require_analysis(conn, trace, "action_stalls")?;
    let act = row(
        conn,
        "SELECT a.label, a.frame, a.pass_key, p.label, a.start_ns, a.end_ns, a.base_name FROM actions a
         LEFT JOIN passes p ON p.trace_id = a.trace_id AND p.key = a.pass_key WHERE a.trace_id = ? AND a.id = ?",
        params![trace, action_id],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<u32>>(1)?,
                r.get::<_, u32>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, f64>(4)?,
                r.get::<_, f64>(5)?,
                r.get::<_, String>(6)?,
            ))
        },
    )?
    .ok_or_else(|| ToolError::bad_args(format!("no action {action_id} in trace {trace}")).hint("query_range lists action ids"))?;
    let analysed = row(conn, "SELECT count(*) FROM analysed_actions WHERE trace_id = ? AND action_id = ?", params![trace, action_id], |r| {
        r.get::<_, i64>(0)
    })?
    .unwrap_or(0)
        > 0;
    let mut out = json!({
        "trace": trace,
        "action": {"action_id": action_id, "label": act.0, "frame": act.1, "pass_key": act.2, "pass": act.3,
                   "t0_ns": ns(act.4), "t1_ns": ns(act.5), "duration_us": us(act.5 - act.4)},
        "analysed": analysed,
    });
    if !analysed {
        let inside = info.windows.iter().any(|&(w0, w1)| act.4 >= w0 && act.4 < w1);
        out["note"] = json!(if !inside {
            "outside the analysis window: no stall samples"
        } else if !["draw", "dispatch", "traceray", "launch", "executeindirect", "meshtask"].iter().any(|k| act.6.to_ascii_lowercase().contains(k)) {
            "not shader work (copy / clear / barrier…): no stall samples"
        } else {
            "not analysed (analysis partial or the shader profiler had no data)"
        });
        return Ok(out);
    }
    let sc = scope_stalls(conn, trace, &[action_id])?;
    let types = stall_types(conn, trace)?;
    let shaders = shader_catalog(conn, trace)?;
    let samples = sc.samples();
    out["samples"] = json!(samples);
    out["mixed"] = json!(sc.mixed);
    out["low_confidence"] = json!(samples < LOW_CONFIDENCE_SAMPLES);
    let (scale, pm, by_type) = action_cycles(conn, trace, action_id)?;
    out["shaders"] = json!(stalls_json(&sc, &types, &shaders, &by_type));
    if scale.has_cycles() {
        let mut reasons: Vec<(&String, &f64)> = pm.iter().filter(|x| !model::shows_as_zero(*x.1, false) && x.0 != model::ISSUING_METRIC).collect();
        reasons.sort_by(|a, b| b.1.total_cmp(a.1));
        out["stall_cycles"] = json!({
            "unit": scale.cycle_unit, "clock_mhz": scale.clock_mhz.map(sig), "sm_count": scale.sm_count,
            "issuing_cycles": pm.get(model::ISSUING_METRIC).map(|c| sig(*c)),
            "reasons": reasons.iter().map(|(n, c)| json!({"metric": n, "label": model::metric_label(n), "cycles": sig(**c)})).collect::<Vec<_>>(),
            "how": CYCLES_HOW,
        });
    }
    out["note"] = json!("stall samples are attributed by time window: with mixed=false only the action's pipeline shaders are kept; est_cycles per reason = this action's exact PM stall cycles of the reason x the shader's share of that reason's samples (null = no PM counterpart / no clock)");
    Ok(out)
}

/// A resource that can cap resident warps, with the warp count it implies.
struct Resource {
    id: &'static str,
    label: &'static str,
    value: f64,
    unit: String,
    utilisation: f64,
    /// Warps (in the metrics' per-TPC/SM unit) at which this resource would be full, given the
    /// current allocation per warp: active / utilisation.
    implied_warps: Option<f64>,
    note: Option<&'static str>,
}

/// Which resource limits resident warps for a pass, analytically from the occupancy metrics.
pub fn occupancy_limiter(conn: &Connection, trace: TraceId, pass_key: u32, frames: (u32, u32)) -> ToolResult<Value> {
    let info = require_analysis(conn, trace, "occupancy_limiter")?;
    let (f0, f1) = frames;
    let ms = breakdown_metrics(conn, trace)?;
    let occ: Vec<&BdMetric> = ms.iter().filter(|m| m.group == "occupancy").collect();
    if occ.is_empty() {
        return Err(ToolError::new("analysis_not_available", "no occupancy metrics resolved for this trace")
            .hint("pass_stats with the occupancy metric names, if imported"));
    }
    let keys: Vec<MetricKey> = occ.iter().map(|m| m.key).collect();
    let vals = pass_metric_frames(conn, trace, pass_key, f0, f1, &keys)?;
    let med = |name: &str| -> Option<(f64, Dist, String)> {
        let m = occ.iter().find(|m| m.name == name)?;
        let d = Dist::of(vals.get(&m.key)?)?;
        Some((d.median.max(0.0), d, m.unit.clone()))
    };
    let metric_rows: Vec<Value> = occ
        .iter()
        .filter_map(|m| {
            let d = Dist::of(vals.get(&m.key)?)?;
            Some(json!({"name": m.name, "key": format!("{}:{}", m.key.metric_index, m.key.sub_index), "unit": m.unit, "stats": dist_json(&d)}))
        })
        .collect();
    if metric_rows.is_empty() {
        return Err(ToolError::new("no_values", format!("pass {pass_key} has no occupancy values in frames {f0}..={f1} (outside the analysis window?)"))
            .hint(format!("the analysis window is {}", window_json(&info))));
    }
    let vtg = med("Vertex/Tess/Geometry Warps").map_or(0.0, |x| x.0);
    let ps = med("Pixel Warps").map_or(0.0, |x| x.0);
    // Thor GB10B has no per-queue warp counts: its "CS SM Warp Occupancy" counts the compute warps of both queues.
    let cs = med("Sync CS SM Warps").or_else(|| med("CS SM Warp Occupancy")).map_or(0.0, |x| x.0);
    let unalloc = med("Unallocated Warps in Active SMs").map(|x| x.0);
    let active = vtg + ps + cs;
    let stage = if cs >= vtg.max(ps) { "compute" } else if ps >= vtg { "pixel" } else { "vertex/tess/geometry" };

    let mut res: Vec<Resource> = Vec::new();
    let capacity = unalloc.map(|u| active + u);
    if let Some(cap) = capacity.filter(|c| *c > 0.0) {
        res.push(Resource {
            id: "warps_per_sm",
            label: "warp slots",
            value: active,
            unit: "avg warps".into(),
            utilisation: active / cap,
            implied_warps: Some(cap),
            note: Some("capacity = active + unallocated warps of active SMs"),
        });
    }
    let regs: f64 = ["Pixel Register Allocation", "VTG Register Allocation", "CS Register Allocation (Sync)"]
        .iter()
        .filter_map(|n| med(n).map(|x| x.0))
        .sum();
    if regs > 0.0 {
        let u = (regs / 100.0).min(1.0);
        res.push(Resource {
            id: "registers",
            label: "register file",
            value: regs,
            unit: "% of register file (all stages)".into(),
            utilisation: u,
            implied_warps: (active > 0.0).then(|| active / u),
            note: None,
        });
    }
    if let Some((v, _, unit)) = med("Shared Mem CLQ0 Allocated").filter(|x| x.0 > 0.0) {
        // Blackwell / Ada: up to 100 KB of shared memory per SM (the lane's scale); an estimate on other GPUs.
        let u = (v / 102_400.0).min(1.0);
        res.push(Resource {
            id: "shared_memory",
            label: "shared memory",
            value: v,
            unit,
            utilisation: u,
            implied_warps: (cs > 0.0).then(|| cs / u),
            note: Some("capacity assumed 100 KB per SM (Blackwell/Ada); compute work from the direct queue only"),
        });
    }
    if let Some((v, _, unit)) = med("Active Thread Groups in SM (sync)").filter(|x| x.0 > 0.0) {
        let u = (v / 100.0).min(1.0);
        res.push(Resource {
            id: "cta_slots",
            label: "thread-group (CTA) slots",
            value: v,
            unit,
            utilisation: u,
            implied_warps: (cs > 0.0).then(|| cs / u),
            note: Some("compute work from the direct queue only"),
        });
    }

    // Thor GB10B has no register / shared memory allocation metrics, only the share of cycles a compute warp launch
    // waited for registers: a launch that waits that often means registers cap the resident warps.
    let reg_wait = (regs <= 0.0).then(|| med("CS Warp Can't Launch - Register Limited").map(|x| x.0)).flatten().filter(|p| *p >= REG_WAIT_PCT);

    // Verdict: the resource implying the fewest warps is the theoretical limiter; achieved warps far
    // below it mean work supply, not a resource, caps occupancy.
    let cap = capacity.unwrap_or(0.0);
    let mut cands: Vec<&Resource> = res.iter().filter(|r| r.id != "warps_per_sm" && r.implied_warps.is_some()).collect();
    cands.sort_by(|a, b| a.implied_warps.unwrap_or(f64::MAX).total_cmp(&b.implied_warps.unwrap_or(f64::MAX)));
    let achieved = if cap > 0.0 { active / cap } else { 0.0 };
    let (limiter, confidence, reason): (String, &str, String) = if cap <= 0.0 || active <= 0.0 {
        ("inconclusive".into(), "low", "no active warps / unallocated-warp data for this pass in the analysis window".into())
    } else if achieved >= 0.95 {
        ("warps_per_sm".into(), "high", format!("resident warps fill {:.0}% of the warp slots: occupancy is at the hardware maximum", achieved * 100.0))
    } else {
        let first = cands.first().and_then(|r| r.implied_warps.map(|w| (r, w)));
        match first {
            Some((r, w)) if w < cap * 0.95 => {
                let close = cands.get(1).and_then(|r2| r2.implied_warps.map(|w2| (r2, w2))).filter(|(_, w2)| *w2 <= w * 1.1);
                if let Some((r2, _)) = close {
                    (
                        "inconclusive".into(),
                        "low",
                        format!(
                            "{} and {} would both cap resident warps near {:.1} of {:.1} slots; the averages cannot tell which binds first",
                            r.label, r2.label, w, cap
                        ),
                    )
                } else if active < w * 0.8 {
                    (
                        "inconclusive".into(),
                        "medium",
                        format!(
                            "{} would cap resident warps at ~{:.1} of {:.1} slots, but only {:.1} are resident: work supply (launch rate, small draws, \
                             raster/primitive throughput, dependencies) caps occupancy before any resource",
                            r.label, w, cap, active
                        ),
                    )
                } else {
                    (r.id.to_string(), "medium", format!("{} caps resident warps at ~{:.1} of {:.1} slots ({:.1} resident)", r.label, w, cap, active))
                }
            }
            _ if reg_wait.is_some() => (
                "registers".into(),
                "medium",
                format!(
                    "compute warp launches waited for free registers in {:.0}% of cycles with {:.1} of {:.1} warp slots used: the \
                     register file caps resident warps (this GPU reports no register allocation, so the cap is not computed)",
                    reg_wait.unwrap_or(0.0),
                    active,
                    cap
                ),
            ),
            _ => (
                "inconclusive".into(),
                "medium",
                format!(
                    "no resource is near its limit ({:.1} of {:.1} warp slots used; registers / shared memory / CTA slots would allow more): \
                     occupancy is limited by work supply, which these metrics cannot break down",
                    active, cap
                ),
            ),
        }
    };
    let resources: Vec<Value> = res
        .iter()
        .map(|r| {
            let mut v = json!({"resource": r.id, "label": r.label, "value": sig(r.value), "unit": r.unit,
                               "utilisation_pct": pct(r.utilisation * 100.0)});
            if let Some(w) = r.implied_warps {
                v["implied_max_warps"] = json!(sig(w));
            }
            if let Some(n) = r.note {
                v["note"] = json!(n);
            }
            v
        })
        .collect();
    Ok(json!({
        "trace": trace,
        "pass_key": pass_key,
        "frames": {"start": f0, "end": f1},
        "analysis_window": window_json(&info),
        "dominant_stage": stage,
        "warps": {"vtg": sig(vtg), "pixel": sig(ps), "compute": sig(cs), "unallocated": unalloc.map(sig), "capacity": capacity.map(sig),
                  "achieved_occupancy_pct": if cap > 0.0 { json!(pct(achieved * 100.0)) } else { Value::Null }},
        "resources": resources,
        "limiter": limiter,
        "confidence": confidence,
        "reason": reason,
        "metrics": metric_rows,
        "caveats": [
            "values are averages over the pass and over SMs (tpc__* metrics are per TPC): a resource can be full for part of the pass",
            "implied_max_warps = resident warps / utilisation assumes every warp allocates the same amount",
        ],
        "would_decide": "per-shader register count and shared memory per CTA (Nsight shader view / SASS), or a capture with fewer concurrent stages",
    }))
}

/// Shaders of the trace (or of one pass): name, stage, main file, pipelines, samples in the analysis window.
pub fn shaders(conn: &Connection, trace: TraceId, pass: Option<(u32, u32, u32)>) -> ToolResult<Value> {
    let info = require_analysis(conn, trace, "shaders")?;
    let sql = format!("SELECT s.idx, {}, s.stage, s.file, s.pipelines, s.name FROM shaders s WHERE s.trace_id = ? ORDER BY s.idx", shader_name_sql(conn, "s"));
    let cat = rows(conn, &sql, params![trace], |r| {
        Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?))
    })?;
    if cat.is_empty() {
        return Err(ToolError::new("not_found", "no shader catalog stored for this trace (no shader work, or the shader profiler was unavailable)"));
    }
    let scope_ids: Option<Vec<u32>> = match pass {
        Some((pk, f0, f1)) => Some(pass_actions(conn, trace, pk, f0, f1)?.into_iter().map(|a| a.0).collect()),
        None => None,
    };
    let filter = match &scope_ids {
        Some(ids) if ids.is_empty() => return Err(ToolError::new("no_instances", "the pass has no actions in this frame range")),
        Some(ids) => format!("AND s.action_id IN ({})", int_list(ids)),
        None => String::new(),
    };
    // samples per shader and the pipelines (debug names) of the non-mixed actions it ran in
    let per: HashMap<u32, (u64, i64, Vec<String>)> = rows(
        conn,
        &format!(
            "SELECT s.shader_index, sum(s.samples)::BIGINT, count(DISTINCT s.action_id),
                    string_agg(DISTINCT coalesce(r.debug_name, r.name), '\u{1f}') FILTER (WHERE r.id IS NOT NULL AND NOT x.mixed)
             FROM action_shader_samples s
             JOIN analysed_actions x ON x.trace_id = s.trace_id AND x.action_id = s.action_id
             JOIN actions a ON a.trace_id = s.trace_id AND a.id = s.action_id
             LEFT JOIN queue_ranges r ON r.trace_id = a.trace_id AND r.id = a.pipeline
             WHERE s.trace_id = ? {filter} GROUP BY s.shader_index"
        ),
        params![trace],
        |r| Ok((r.get::<_, u32>(0)?, (r.get::<_, i64>(1)?.max(0) as u64, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?))),
    )?
    .into_iter()
    .map(|(k, (n, a, l))| (k, (n, a, l.map(|s| s.split('\u{1f}').map(str::to_string).collect()).unwrap_or_default())))
    .collect();
    let hot: HashMap<u32, i64> = if has_table(conn, "hotspot_shaders") {
        rows(conn, "SELECT shader_index, count(*) FROM shader_hotspots WHERE trace_id = ? GROUP BY shader_index", params![trace], |r| {
            Ok((r.get::<_, u32>(0)?, r.get::<_, i64>(1)?))
        })?
        .into_iter()
        .collect()
    } else {
        HashMap::new()
    };
    let mut list: Vec<(u64, Value)> = cat
        .into_iter()
        .filter(|c| scope_ids.is_none() || per.contains_key(&c.0))
        .map(|(idx, name, stage, file, pipes, entry)| {
            let (n, actions, names) = per.get(&idx).cloned().unwrap_or((0, 0, Vec::new()));
            let catalog_pipes: Vec<u32> = serde_json::from_str(&pipes).unwrap_or_default();
            (
                n,
                json!({"shader_index": idx, "name": name, "catalog_entry_point": entry, "stage": stage, "file": file, "pipelines": names,
                       "catalog_pipeline_indices": catalog_pipes, "samples": n, "actions_with_samples": actions,
                       "low_confidence": n > 0 && n < LOW_CONFIDENCE_SAMPLES, "hotspot_lines": hot.get(&idx).copied().unwrap_or(0)}),
            )
        })
        .collect();
    list.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(json!({
        "trace": trace,
        "pass": pass.map(|(pk, f0, f1)| json!({"pass_key": pk, "frames": {"start": f0, "end": f1}})),
        "analysis_window": window_json(&info),
        "shaders": list.into_iter().map(|x| x.1).collect::<Vec<_>>(),
        "notes": "name = the entry point the app shows (from the per-shader occupancy metric names; \"main (<hash>)\" when generic); file = Nsight main_filename (the GLSL/HLSL file or an SPV module name); samples = shader-profiler samples in the analysed actions (of the pass when given). Map file names to the engine repo with Grep/Glob.",
    }))
}

/// Hot source lines of the shaders of a pass / action (or one shader) over the analysis window.
/// A module file Nsight names when it has no source: "comp.10000.spv (faa5e3917b3fc3e4)", "*.dxil".
pub(crate) fn is_intermediate_file(f: &str) -> bool {
    let f = f.split(" (").next().unwrap_or(f).trim().to_ascii_lowercase();
    f.ends_with(".spv") || f.ends_with(".dxil") || f.ends_with(".dxbc")
}

pub fn shader_hotspots(
    conn: &Connection,
    trace: TraceId,
    pass: Option<(u32, u32, u32)>,
    action: Option<u32>,
    shader: Option<u32>,
    limit: u32,
) -> ToolResult<Value> {
    let info = require_analysis(conn, trace, "shader_hotspots")?;
    if !has_table(conn, "shader_hotspots") {
        return Err(ToolError::new("analysis_not_available", "this store predates shader hotspots (schema v4)")
            .hint("open the store in the app (migration) and re-run the analysis"));
    }
    let n_hot = row(conn, "SELECT count(*) FROM hotspot_shaders WHERE trace_id = ?", params![trace], |r| r.get::<_, i64>(0))?.unwrap_or(0);
    if n_hot == 0 {
        return Err(ToolError::new("analysis_not_available", "no shader hotspots stored for this trace")
            .hint("re-run the analysis in the app (phase \"hotspots\" was added later or failed); use shaders + Grep on the file names meanwhile"));
    }
    // which shaders: explicit, else those with samples in the pass / action
    let mut scope_samples: HashMap<u32, u64> = HashMap::new();
    let wanted: Vec<u32> = match (shader, action, pass) {
        (Some(s), _, _) => vec![s],
        (None, Some(a), _) => {
            let sc = scope_stalls(conn, trace, &[a])?;
            sc.shaders.iter().map(|s| {
                scope_samples.insert(s.0, s.1);
                s.0
            })
            .collect()
        }
        (None, None, Some((pk, f0, f1))) => {
            let ids: Vec<u32> = pass_actions(conn, trace, pk, f0, f1)?.into_iter().map(|a| a.0).collect();
            let sc = scope_stalls(conn, trace, &ids)?;
            sc.shaders.iter().map(|s| {
                scope_samples.insert(s.0, s.1);
                s.0
            })
            .collect()
        }
        (None, None, None) => return Err(ToolError::bad_args("give pass_key, action_id or shader_index")),
    };
    if wanted.is_empty() {
        return Err(ToolError::new("not_found", "no shader-profiler samples for this scope (not shader work, or outside the analysis window)"));
    }
    let types = stall_types(conn, trace)?;
    let cat = shader_catalog(conn, trace)?;
    let mut out = Vec::new();
    for si in wanted.iter().take(4) {
        let head = row(
            conn,
            "SELECT samples, total_lines, window_start_ns, window_end_ns FROM hotspot_shaders WHERE trace_id = ? AND shader_index = ?",
            params![trace, si],
            |r| Ok((r.get::<_, i64>(0)?.max(0) as u64, r.get::<_, u32>(1)?, r.get::<_, f64>(2)?, r.get::<_, f64>(3)?)),
        )?;
        let (name, stage, file) = cat.get(si).cloned().unwrap_or_default();
        let Some((samples, total, w0, w1)) = head else {
            out.push(json!({"shader_index": si, "shader": name, "stage": stage, "file": file, "note": "no hotspots stored for this shader"}));
            continue;
        };
        // v12: SASS counters per line, the full per-line table
        let v12 = has_table(conn, "shader_lines");
        let lines = rows(
            conn,
            &format!(
                "SELECT file, line, line_text, samples, pct_of_total, stalls, {} FROM shader_hotspots
                 WHERE trace_id = ? AND shader_index = ? ORDER BY samples DESC, rank LIMIT ?",
                if v12 { "sass" } else { "NULL::VARCHAR" }
            ),
            params![trace, si, limit],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<u32>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?.max(0) as u64,
                    r.get::<_, f64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            },
        )?;
        let (shader_sass, lines_stored) = if v12 {
            (
                row(conn, "SELECT sass FROM hotspot_shaders WHERE trace_id = ? AND shader_index = ?", params![trace, si], |r| {
                    r.get::<_, Option<String>>(0)
                })?
                .flatten(),
                row(conn, "SELECT count(*) FROM shader_lines WHERE trace_id = ? AND shader_index = ?", params![trace, si], |r| {
                    r.get::<_, i64>(0)
                })?
                .unwrap_or(0),
            )
        } else {
            (None, 0)
        };
        let lines: Vec<Value> = lines
            .into_iter()
            .map(|(f, line, text, n, pot, stalls, sass)| {
                let mut st: Vec<(u32, u64)> = serde_json::from_str(&stalls).unwrap_or_default();
                st.sort_by(|a, b| b.1.cmp(&a.1));
                let top: Vec<Value> = st
                    .iter()
                    .take(3)
                    .map(|&(t, c)| {
                        let (tn, short) = types.get(&t).cloned().unwrap_or_else(|| (format!("type {t}"), String::new()));
                        json!({"type": tn, "group": stall_group(&short, &tn), "pct_of_line": pct(100.0 * c as f64 / n.max(1) as f64)})
                    })
                    .collect();
                let mut l = json!({"file": f, "line": line, "text": text.map(|t| t.trim().chars().take(160).collect::<String>()), "samples": n,
                       "pct_of_shader": pct(100.0 * n as f64 / samples.max(1) as f64), "pct_of_all_samples": pct(pot), "top_stalls": top});
                if sass.is_some() {
                    l["sass"] = crate::shaderprof::sass_col(sass.as_deref());
                }
                l
            })
            .collect();
        let spirv = !lines.is_empty() && lines.iter().all(|l| l["file"].as_str().is_some_and(is_intermediate_file));
        let mut v = json!({"shader_index": si, "shader": name, "stage": stage, "file": file, "samples_in_window": samples,
                           "lines_reported": total, "window": {"t0_ns": ns(w0), "t1_ns": ns(w1)}, "lines": lines,
                           "source_kind": if spirv { "intermediate" } else { "source" }});
        if shader_sass.is_some() {
            v["shader_sass"] = crate::shaderprof::sass_col(shader_sass.as_deref());
        }
        if lines_stored > 0 {
            v["lines_with_data"] = json!(lines_stored);
            v["more_lines"] = json!("shader_lines(shader_index) lists every line with data, sortable by samples / inst_executed / divergence");
        }
        if spirv {
            v["note"] = json!(format!(
                "no source in the trace (shader compiled without debug info): lines are SPIR-V disassembly lines of the module, \
                 not source lines. Find the source by the entry point name \"{}\" (Grep) and cite it as such.",
                name.split(" (").next().unwrap_or(&name)
            ));
        }
        if let Some(n) = scope_samples.get(si) {
            v["samples_in_scope"] = json!(n);
        }
        out.push(v);
    }
    Ok(json!({
        "trace": trace,
        "analysis_window": window_json(&info),
        "shaders": out,
        "notes": "hotspots cover the whole analysis window (every draw/dispatch using the shader), not only this pass; pct_of_shader = line samples / shader samples in the window. Line numbers are in Nsight's source file (file); find it in the engine repo with Glob/Grep before citing.",
    }))
}

#[cfg(test)]
mod tests {
    use super::is_intermediate_file;

    #[test]
    fn intermediate_files() {
        assert!(is_intermediate_file("comp.10000.spv (faa5e3917b3fc3e4)"));
        assert!(is_intermediate_file("frag.10000.SPV"));
        assert!(is_intermediate_file("ps.dxil (12)"));
        assert!(!is_intermediate_file("oitSpinlock.frag.glsl"));
        assert!(!is_intermediate_file("gather.compute"));
        assert!(!is_intermediate_file(""));
    }
}

// ------------------------------------------------------------------------------------------------
// shaders in flight
// ------------------------------------------------------------------------------------------------

/// How `shaders_in_flight` numbers are defined.
pub const IN_FLIGHT_HOW: &str = "Nsight \"Per Shader Warp Occupancy\" (PM, one metric per shader): % of the GPU's warp slots held by \
    that shader's resident warps (average warps per SM / warp slots per SM, 48 on Blackwell). Means are over the analysed part of the \
    range (covered_ns), 0 where the shader was not resident; shaders stack (their % add up to the slots in use, the rest is unused). \
    There is no per-SM data in GPU Trace: this says which shaders share the GPU at a time, not on which SMs.";

/// Who held the GPU's warp slots over `[t0, t1)`: per resident shader, mean / max % of warp slots, warps per SM
/// and time present, from the per-shader occupancy series of the analysis window (`model::shaders_in_flight`).
pub fn shaders_in_flight(conn: &Connection, trace: TraceId, t0: f64, t1: f64, limit: usize) -> ToolResult<Value> {
    let info = require_analysis(conn, trace, "shaders_in_flight")?;
    if !has_table(conn, "shader_occupancy") {
        return Err(ToolError::new("analysis_not_available", "shaders_in_flight: this store predates the occupancy tables (schema v7)")
            .hint("open the store once in the app to migrate it, then re-run the analysis"));
    }
    let end: Option<f64> =
        row(conn, "SELECT max(checked_end_ns) FROM shader_occupancy WHERE trace_id = ?", params![trace], |r| r.get::<_, Option<f64>>(0))?.flatten();
    let Some(end) = end.filter(|e| *e > 0.0) else {
        return Ok(json!({
            "trace": trace, "t0_ns": ns(t0), "t1_ns": ns(t1), "covered_ns": 0, "shaders": [],
            "note": "no per-shader occupancy in this trace's analysis: re-run the analysis (it reads the series of the analysis window)",
            "analysis_window": window_json(&info),
        }));
    };
    let shaders: Vec<model::OccupancyShader> = rows(
        conn,
        &format!(
            "SELECT o.shader_index, o.name, coalesce(s.stage, ''), coalesce(s.file, ''), o.max_warps, o.peak_pct, {}
             FROM shader_occupancy o LEFT JOIN shaders s ON s.trace_id = o.trace_id AND s.idx = o.shader_index
             WHERE o.trace_id = ? AND o.nonzero > 0 ORDER BY o.shader_index",
            shader_name_sql(conn, "s")
        ),
        params![trace],
        |r| {
            let metric_name: String = r.get(1)?;
            let display: Option<String> = r.get(6)?;
            Ok(model::OccupancyShader {
                shader_index: r.get(0)?,
                // the shader catalog's display name (as the app), else the metric's entry point
                name: display.filter(|d| !d.is_empty()).unwrap_or_else(|| model::shader_entry_name(&metric_name).to_string()),
                metric_name,
                stage: r.get(2)?,
                file: r.get(3)?,
                max_warps: r.get(4)?,
                peak_pct: r.get(5)?,
            })
        },
    )?;
    let samples: Vec<model::OccupancySample> = rows(
        conn,
        "SELECT shader_index, start_ns, end_ns, pct FROM shader_occupancy_samples WHERE trace_id = ? AND end_ns > ? AND start_ns < ?",
        params![trace, t0, t1],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let f = model::shaders_in_flight(&samples, (0.0, end), t0, t1, &shaders);
    let span = t1 - t0;
    let n = f.shaders.len();
    let list: Vec<Value> = f
        .shaders
        .iter()
        .take(limit)
        .map(|s| {
            json!({
                "shader_index": s.shader_index, "name": s.name, "metric_name": s.metric_name, "stage": s.stage,
                "mean_pct_of_warp_slots": sig(s.mean_pct), "max_pct_of_warp_slots": sig(s.max_pct),
                "mean_warps_per_sm": sig(s.mean_warps), "max_warps_per_sm": sig(s.max_warps_per_sm), "warp_slots_per_sm": s.max_warps,
                "present_us": us(s.present_ns), "present_pct_of_covered": if f.covered_ns > 0.0 { pct(s.present_ns / f.covered_ns) } else { 0.0 },
                "mean_pct_while_present": sig(s.mean_pct_while_present),
            })
        })
        .collect();
    let mut out = json!({
        "trace": trace, "t0_ns": ns(t0), "t1_ns": ns(t1), "covered_ns": ns(f.covered_ns),
        "warp_slots_in_use_pct": sig(f.total_pct),
        "resident_shaders": n,
        "shaders": list,
        "how": IN_FLIGHT_HOW,
    });
    if n > limit {
        out["truncated"] = json!(format!("{} more shaders with smaller shares; raise limit", n - limit));
    }
    out["note"] = json!(if f.covered_ns <= 0.0 {
        "the range lies outside the analysed occupancy series (analysis window)".to_string()
    } else if f.covered_ns + 1.0 < span {
        format!("only {:.1}% of the range is analysed ({} of {} ns)", 100.0 * f.covered_ns / span, ns(f.covered_ns), ns(span))
    } else {
        "whole range covered".to_string()
    });
    Ok(out)
}
