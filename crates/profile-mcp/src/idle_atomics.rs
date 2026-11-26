//! MCP `gpu_idle` and `atomics_analysis` (docs/GPU_IDLE_AND_ATOMICS.md), read through the store's own functions
//! so the numbers match the app. The MCP process opens the store read-only: `gpu_idle` computes the whole-trace
//! scan per call (≈ 20 ms on a 43k-sample ray-tracing trace), nothing is cached in the store.

use duckdb::params;
use model::{BurstPlace, GapKind, IdleGap};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::allmetrics::{round_floats, store_err, store_of};
use crate::db::{ToolError, ToolResult};
use crate::fmt::{ns, sig};
use crate::tools::{Ctx, resolve_trace};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GpuIdleArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    /// A time range [t0_ns, t1_ns) (e.g. the user's selection)...
    #[serde(default)]
    pub t0_ns: Option<f64>,
    #[serde(default)]
    pub t1_ns: Option<f64>,
    /// ...or a frame range (inclusive); default the whole trace.
    #[serde(default)]
    pub frame_start: Option<u32>,
    #[serde(default)]
    pub frame_end: Option<u32>,
    /// Outlier gaps / bursts away from submits listed (default 10, max 100).
    #[serde(default)]
    pub limit: Option<u32>,
}

fn frame_of(frames: &[(u32, f64, f64)], t: f64) -> Option<u32> {
    let i = frames.partition_point(|f| f.1 <= t);
    let k = i.checked_sub(1)?;
    (t < frames[k].2).then_some(frames[k].0)
}

pub fn gpu_idle(ctx: &Ctx<'_>, a: GpuIdleArgs) -> ToolResult<Value> {
    let meta = resolve_trace(ctx, a.trace)?;
    let id = meta.id;
    let frames: Vec<(u32, f64, f64)> = {
        let mut st = ctx.conn.prepare("SELECT idx, start_ns, end_ns FROM frames WHERE trace_id = ? ORDER BY idx").map_err(|e| ToolError::new("store_error", e.to_string()))?;
        st.query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .and_then(|it| it.collect::<duckdb::Result<Vec<_>>>())
            .map_err(|e| ToolError::new("store_error", e.to_string()))?
    };
    let st = store_of(ctx)?;
    let act = st.gpu_activity(id).map_err(store_err)?;
    let (t0, t1) = match (a.t0_ns, a.t1_ns, a.frame_start, a.frame_end) {
        (Some(t0), Some(t1), _, _) if t1 > t0 => (t0, t1),
        (Some(_), Some(_), _, _) => return Err(ToolError::bad_args("t0_ns must be < t1_ns")),
        (None, None, None, None) => {
            let t0 = frames.first().map(|f| f.1).unwrap_or(0.0);
            let t1 = frames.last().map(|f| f.2).unwrap_or(f64::MAX);
            (t0.min(act.gaps.first().map_or(t0, |g| g.start_ns)), t1.max(act.gaps.last().map_or(t1, |g| g.end_ns)))
        }
        (None, None, s, e) => {
            let last = frames.last().map(|f| f.0).ok_or_else(|| ToolError::new("no_frames", format!("trace {id} has no frames")).hint("give t0_ns / t1_ns instead"))?;
            let (f0, f1) = (s.unwrap_or(0), e.unwrap_or(last).min(last));
            let w: Vec<_> = frames.iter().filter(|f| f.0 >= f0 && f.0 <= f1).collect();
            match (w.first(), w.last()) {
                (Some(a), Some(b)) => (a.1, b.2),
                _ => return Err(ToolError::bad_args(format!("frame range {f0}..={f1} is outside 0..={last}"))),
            }
        }
        _ => return Err(ToolError::bad_args("give both t0_ns and t1_ns, or a frame range")),
    };
    let limit = a.limit.unwrap_or(10).clamp(1, 100) as usize;
    let s = model::idle_summary(&act, t0, t1, limit);
    // submit names for the gaps between submits
    let names: std::collections::HashMap<u32, String> = {
        let ids: Vec<u32> = s.outliers.iter().chain(s.longest.iter()).filter(|g| g.kind == GapKind::BetweenSubmits).flat_map(|g| [g.prev, g.next]).flatten().collect();
        let mut m = std::collections::HashMap::new();
        if let Ok(mut q) = ctx.conn.prepare("SELECT name FROM queue_ranges WHERE trace_id = ? AND id = ?") {
            for i in ids {
                if let Ok(n) = q.query_row(params![id, i], |r| r.get::<_, String>(0)) {
                    m.insert(i, n);
                }
            }
        }
        m
    };
    let med = act.stats.median_gap_ns;
    let gap = |g: &IdleGap| {
        let (what, prev, next) = match g.kind {
            GapKind::BetweenSubmits => ("between_submits", g.prev.map(|i| json!({"range_id": i, "name": names.get(&i)})), g.next.map(|i| json!({"range_id": i, "name": names.get(&i)}))),
            GapKind::InsideSubmit => ("inside_submit", g.prev.map(|i| json!({"action_id": i})), g.next.map(|i| json!({"action_id": i}))),
            GapKind::BetweenActions => ("between_actions", g.prev.map(|i| json!({"action_id": i})), g.next.map(|i| json!({"action_id": i}))),
        };
        json!({"kind": what, "t0_ns": ns(g.start_ns), "t1_ns": ns(g.end_ns), "duration_us": sig(g.dur() / 1e3),
               "x_median": med.map(|m| sig(g.dur() / m)), "frame": frame_of(&frames, g.start_ns), "after": prev, "before": next,
               "outside_app_activity_us": sig(g.active_ns / 1e3)})
    };
    let elsewhere: Vec<Value> = act
        .bursts
        .iter()
        .filter(|b| b.place == BurstPlace::Elsewhere && b.end_ns > t0 && b.start_ns < t1)
        .take(limit)
        .map(|b| {
            json!({"t0_ns": ns(b.start_ns), "duration_us": sig((b.end_ns - b.start_ns) / 1e3), "engines": model::engine_names(b.engines),
                   "nearest_submit_edge_us": b.edge_dist_ns.map(|d| sig(d / 1e3)), "periodic": b.periodic, "peak_pct": sig(b.peak_pct),
                   "frame": frame_of(&frames, b.start_ns)})
        })
        .collect();
    let preempt: Vec<Value> = act
        .preempt
        .iter()
        .filter(|p| p.end_ns > t0 && p.start_ns < t1)
        .take(limit)
        .map(|p| json!({"t0_ns": ns(p.start_ns), "t1_ns": ns(p.end_ns), "samples": p.samples, "action_id": p.action}))
        .collect();
    let mut engines: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for b in act.bursts.iter().filter(|b| b.end_ns > t0 && b.start_ns < t1) {
        *engines.entry(model::engine_names(b.engines).join("+")).or_insert(0) += 1;
    }
    let st_ = &act.stats;
    let span = t1 - t0;
    let mut v = json!({
        "trace": id,
        "t0_ns": ns(t0), "t1_ns": ns(t1), "span_us": sig(span / 1e3),
        "idle": {
            "between_submits_us": sig(s.between_ns / 1e3), "between_submits_pct": sig(s.between_ns / span * 100.0), "between_gaps": s.between_count,
            "inside_submits_us": sig(s.inside_ns / 1e3), "inside_gaps": s.inside_count,
            "longest": s.longest.as_ref().map(gap),
            "median_gap_us": med.map(|m| sig(m / 1e3)), "p90_gap_us": st_.p90_gap_ns.map(|m| sig(m / 1e3)),
            "outlier_rule": format!("gap > {}x the trace's median inter-submit gap", model::OUTLIER_FACTOR),
            "outlier_threshold_us": st_.outlier_threshold_ns.map(|m| sig(m / 1e3)),
            "outlier_count": s.outlier_count,
            "outliers": s.outliers.iter().map(gap).collect::<Vec<_>>(),
            "has_submits": st_.has_submits,
        },
        "outside_app": {
            "engines_read": st_.engines, "engine_series_stored_pct": sig(st_.engine_stored_pct),
            "bursts": s.bursts, "at_submit_boundary": s.bursts_boundary, "inside_submits_between_actions": s.bursts_in_submit,
            "elsewhere": s.bursts_elsewhere, "periodic": s.bursts_periodic, "period_us": st_.period_ns.map(|p| sig(p / 1e3)),
            "burst_time_us": sig(s.burst_ns / 1e3), "longest_burst_us": sig(s.longest_burst_ns / 1e3),
            "by_engines": engines,
            "elsewhere_list": elsewhere,
            "boundary_rule": format!("a burst within {} us of a submit start / end is at a submit boundary", model::BOUNDARY_NS / 1e3),
        },
        "preemption": {
            "idle_samples_inside_draws_dispatches": s.preempt_samples,
            "trace_samples_inside_draws_dispatches": st_.samples_inside,
            "spans": preempt,
            "rule": "a PM sample fully inside the app's draws / dispatches with every engine idle: the GPU was taken away (preemption / another context). 0 = no evidence.",
        },
        "notes": act.notes,
    });
    round_floats(&mut v);
    Ok(v)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AtomicsAnalysisArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    /// A pass (its instances in frame_start..=frame_end, default all frames)...
    #[serde(default)]
    pub pass_key: Option<u32>,
    /// ...or its exact label / a unique substring of one.
    #[serde(default)]
    pub pass_label: Option<String>,
    #[serde(default)]
    pub frame_start: Option<u32>,
    #[serde(default)]
    pub frame_end: Option<u32>,
    /// Or a time range [t0_ns, t1_ns). Without a pass or a range: the passes that use atomics.
    #[serde(default)]
    pub t0_ns: Option<f64>,
    #[serde(default)]
    pub t1_ns: Option<f64>,
}

pub fn atomics_analysis(ctx: &Ctx<'_>, a: AtomicsAnalysisArgs) -> ToolResult<Value> {
    let meta = resolve_trace(ctx, a.trace)?;
    let frames = match (a.frame_start, a.frame_end) {
        (None, None) => None,
        (s, e) => Some((s.unwrap_or(0), e.unwrap_or(u32::MAX))),
    };
    let st = store_of(ctx)?;
    let (scope, pass) = if a.pass_key.is_some() || a.pass_label.is_some() {
        let (key, label, _) = crate::tools::resolve_pass(ctx.conn, meta.id, a.pass_key, a.pass_label.as_deref())?;
        (store::MemoryScope::Pass { pass_key: key, frames, window: None }, Some(label))
    } else {
        match (a.t0_ns, a.t1_ns) {
            (Some(t0), Some(t1)) if t1 > t0 => (store::MemoryScope::Range { t0, t1 }, None),
            (None, None) => {
                // which passes use atomics: Nsight's bytes per pass instance (fetched through the app when missing)
                let lanes: Vec<model::LaneSpec> = st.atomic_byte_specs(meta.id).map_err(store_err)?.into_iter().flatten().collect();
                let fetch = if lanes.is_empty() {
                    None
                } else {
                    let pending: u64 = st
                        .metric_pass_stats(meta.id, frames, &lanes, &vec![true; lanes.len()])
                        .map_err(store_err)?
                        .iter()
                        .flat_map(|r| r.pending.iter())
                        .map(|&n| u64::from(n))
                        .sum();
                    let passes: Vec<u32> = st.trace_detail(meta.id).map_err(store_err)?.passes.iter().map(|p| p.key).collect();
                    let req = model::ExactRequest {
                        frame_start: frames.map(|f| f.0),
                        frame_end: frames.map(|f| f.1),
                        window_start_ns: None,
                        window_end_ns: None,
                        groups: vec![model::ExactGroup { passes, lanes: lanes.clone(), ranges: Vec::new(), tier: 0 }],
                    };
                    if pending > 0 { crate::exact::ensure(ctx, meta.id, req, pending) } else { None }
                };
                let rows = st.atomic_passes(meta.id, frames).map_err(store_err)?;
                let labels: std::collections::HashMap<u32, String> = {
                    let mut m = std::collections::HashMap::new();
                    if let Ok(mut q) = ctx.conn.prepare("SELECT key, label FROM passes WHERE trace_id = ?") {
                        if let Ok(it) = q.query_map(params![meta.id], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?))) {
                            m.extend(it.flatten());
                        }
                    }
                    m
                };
                let mut items: Vec<(f64, Value)> = rows
                    .iter()
                    .map(|(k, v)| {
                        let f = |s: &Option<model::Stats>| s.as_ref().map(|s| json!({"median": sig(s.median), "max": sig(s.max), "frames": s.n}));
                        let med: f64 = v.iter().flatten().map(|s| s.median).sum();
                        (med, json!({"pass_key": k, "label": labels.get(k), "global_bytes_per_frame": f(&v[0]), "surface_bytes_per_frame": f(&v[1]), "shared_requested_bytes_per_frame": f(&v[2])}))
                    })
                    .collect();
                items.sort_by(|x, y| y.0.total_cmp(&x.0));
                return Ok(json!({
                    "trace": meta.id,
                    "nsight_fetch": fetch,
                    "passes_with_atomics": items.len(),
                    "passes": items.into_iter().map(|x| x.1).collect::<Vec<_>>(),
                    "rule": format!("a pass is listed when some frame has >= {} bytes of global, surface or shared atomic traffic in it (PM samples straddling a pass edge leak a few hundred bytes into neighbours)", store::ATOMIC_PASS_MIN_BYTES),
                    "next": "atomics_analysis with pass_key (and a frame range) for the L2 atomic unit, shared bank conflicts and stalls",
                }));
            }
            _ => return Err(ToolError::bad_args("give pass_key / pass_label (with an optional frame range), t0_ns < t1_ns, or nothing to list the passes using atomics")),
        }
    };
    let mut r = st.atomics_analysis(meta.id, scope).map_err(store_err)?;
    let fetch = if r.scope.pending > 0 {
        let f = crate::exact::ensure(ctx, meta.id, crate::allmetrics::scope_request(scope, &r.scope.pending_lanes), u64::from(r.scope.pending));
        if f.as_ref().is_some_and(|v| v["fetched"] == true) {
            r = st.atomics_analysis(meta.id, scope).map_err(store_err)?;
        }
        f
    } else {
        None
    };
    let mut v = serde_json::to_value(&r).map_err(|e| ToolError::new("internal", e.to_string()))?;
    round_floats(&mut v);
    v["trace"] = json!(meta.id);
    if let Some(l) = pass {
        v["pass_label"] = json!(l);
    }
    if let Some(f) = fetch {
        v["nsight_fetch"] = f;
    }
    v["how_to_read"] = json!(
        "traffic: atomic bytes by kind (global / surface leave L1TEX for L2 and are resolved in the L2 atomic unit; shared = bytes ATOMS requested). \
         l2: the L2 atomic stage's busy share of the L2 cycles (busyPct, time-weighted) and its level while active (samples >= 5%), p90; \
         verdict saturated >= 85% while active. shared: data-stage bytes (128-byte wavefronts) vs requested, overheadPct = the extra share, \
         conflictsPerRequest (>= 0.25 costs throughput, >= 1 heavy). vidl2HitPct = L2 hit rate of the atomics' sector lookups. \
         stalls: SM cycles stalled on LG / MIO throttle, long scoreboard, membar in the scope (all causes, atomics among them). \
         Inputs: Nsight's value of each counter over each pass instance or over the range (busy / while-active shares are per instance);          scope.pending > 0 = values still to fetch, nothing computed until then. Values that show as zero are left out. null = no data."
    );
    Ok(v)
}
