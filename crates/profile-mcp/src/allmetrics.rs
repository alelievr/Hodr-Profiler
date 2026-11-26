//! All GPU metrics (roadmap item 4, schema v9): `metric_catalog` (the trace's 363 metrics with view, group,
//! sub-metrics / units and load state) and `metric_stats` (any stored metric over a time range or per pass), read
//! through the store's own functions so the numbers match the app's views exactly.

use model::{CatalogMetric, LaneScale, LaneSpec, SeriesState, TraceId};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::db::{ToolError, ToolResult};
use crate::fmt::{ns, sig};
use crate::tools::{Ctx, resolve_trace};

pub(crate) fn store_of(ctx: &Ctx<'_>) -> ToolResult<store::Store> {
    let conn = ctx.conn.try_clone()?;
    store::Store::from_connection(conn).map_err(store_err)
}

pub(crate) fn store_err(e: store::Error) -> ToolError {
    let s = e.to_string();
    if s.contains("metric_") && (s.contains("does not exist") || s.contains("not found")) {
        ToolError::new("not_available", "this store predates the all-metrics tables (schema v9)").hint("open the store once in the app to migrate it")
    } else {
        ToolError::new("store_error", format!("store query failed: {s}"))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MetricCatalogArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    /// Case-insensitive words that must all appear in the name, counter id, description, view or group.
    #[serde(default)]
    pub search: Option<String>,
    /// Only this view: overview | compute | stalls | occupancy | memory | caches | atomics | raytracing | graphics | system.
    #[serde(default)]
    pub view: Option<String>,
    #[serde(default)]
    pub offset: Option<u32>,
    /// Default 50, max 400.
    #[serde(default)]
    pub limit: Option<u32>,
}

fn state_str(m: &CatalogMetric) -> &'static str {
    m.state.as_str()
}

/// Per-trace data state of the metrics' Nsight values (docs/ALL_METRICS.md "Nsight-exact values").
struct ExactState {
    local: std::collections::HashSet<u32>,
    candidates: Vec<u32>,
    failed: Vec<u32>,
    /// metric -> (Nsight values stored per action, per time range)
    stored: std::collections::HashMap<u32, (i64, i64)>,
}

fn exact_state(ctx: &Ctx<'_>, st: &store::Store, id: TraceId) -> ExactState {
    let checks = st.exact_checks(id).unwrap_or_default();
    let mut stored: std::collections::HashMap<u32, (i64, i64)> = std::collections::HashMap::new();
    let q = |sql: &str| -> Vec<(u32, i64)> {
        ctx.conn
            .prepare(sql)
            .and_then(|mut x| x.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<duckdb::Result<Vec<_>>>())
            .unwrap_or_default()
    };
    for (m, n) in q("SELECT metric_index, count(*) FROM action_values WHERE trace_id = ? AND exact GROUP BY metric_index") {
        stored.entry(m).or_default().0 = n;
    }
    for (m, n) in q("SELECT metric_index, count(*) FROM metric_range_values WHERE trace_id = ? GROUP BY metric_index") {
        stored.entry(m).or_default().1 = n;
    }
    ExactState {
        local: st.local_exact_metrics(id).unwrap_or_default(),
        candidates: st.local_exact_candidates(id).unwrap_or_default(),
        failed: checks.iter().filter(|c| !c.ok).map(|c| c.metric_index).collect(),
        stored,
    }
}

fn data_state(m: &CatalogMetric, ex: &ExactState) -> Value {
    let (pa, pr) = ex.stored.get(&m.metric_index).copied().unwrap_or((0, 0));
    json!({
        "series": state_str(m),
        "series_loaded_pct": sig(m.loaded * 100.0),
        "values_source": crate::exact::value_source(&ex.local, &ex.candidates, m.metric_index, &ex.failed),
        "nsight_values_stored": {"per_action": pa, "per_range": pr},
    })
}

fn metric_entry(m: &CatalogMetric) -> Value {
    let subs: Vec<Value> = m
        .subs
        .iter()
        .map(|s| {
            json!({"sub": s.sub_index, "name": s.name, "unit": s.unit, "counter": s.full_id,
                   "derivable": s.derivation.is_some(),
                   "clock": s.derivation.and_then(|d| d.domain.filter(|_| d.needs_cycles())).map(|d| d.as_str())})
        })
        .collect();
    let mut v = json!({"metric": m.metric_index, "name": m.name, "view": m.view, "group": m.group,
                       "counter": m.full_id, "loaded_pct": sig(m.loaded * 100.0), "state": state_str(m), "subs": subs});
    if !m.description.is_empty() {
        v["description"] = json!(m.description);
    }
    if let Some(x) = m.max_value {
        v["max_stored"] = json!(sig(x));
    }
    if m.zero_is_no_data {
        v["zero_is_no_data"] = json!(true);
    }
    v
}

pub fn metric_catalog(ctx: &Ctx<'_>, a: MetricCatalogArgs) -> ToolResult<Value> {
    let meta = resolve_trace(ctx, a.trace)?;
    let st = store_of(ctx)?;
    let cat = st.metric_catalog(meta.id).map_err(store_err)?;
    let words: Vec<String> = a.search.as_deref().unwrap_or("").split_whitespace().map(str::to_lowercase).collect();
    let view = a.view.as_deref().map(str::to_lowercase);
    let hits: Vec<&CatalogMetric> = cat
        .iter()
        .filter(|m| view.as_deref().is_none_or(|v| m.view == v || (v == "overview" && in_overview(&m.name)) || (v == "atomics" && model::in_atomics_view(&m.name)) || (v == "raytracing" && model::in_raytracing_view(&m.name))))
        .filter(|m| {
            let hay = format!("{} {} {} {} {}", m.name, m.full_id, m.description, m.view, m.group).to_lowercase();
            words.iter().all(|w| hay.contains(w.as_str()))
        })
        .collect();
    let offset = a.offset.unwrap_or(0) as usize;
    let limit = a.limit.unwrap_or(50).clamp(1, 400) as usize;
    let status = st.metric_load_status(meta.id).map_err(store_err)?;
    let loaded = cat.iter().filter(|m| matches!(m.state, SeriesState::Done | SeriesState::Zero)).count();
    let ex = exact_state(ctx, &st, meta.id);
    let checks: Vec<Value> = st
        .exact_checks(meta.id)
        .unwrap_or_default()
        .iter()
        .map(|c| json!({"metric": c.metric_index, "pairs": c.pairs, "max_rel_err": c.max_rel_err, "ok": c.ok}))
        .collect();
    Ok(json!({
        "trace": meta.id,
        "metrics_total": cat.len(),
        "metrics_loaded": loaded,
        "load": {"state": status.state, "samples_stored": status.samples_stored, "grid_samples": status.grid_samples},
        "total": hits.len(), "offset": offset,
        "items": hits
            .iter()
            .skip(offset)
            .take(limit)
            .map(|m| {
                let mut v = metric_entry(m);
                v["data"] = data_state(m, &ex);
                v
            })
            .collect::<Vec<_>>(),
        "local_checks": checks,
        "note": "data: series = the PM sample series (sample-defined: timeline charts and zoomed-in sample values; sub 0 stored \
                 per sample, other subs derive from it). values_source = where per-pass / per-frame / per-range values come \
                 from: nsight = Nsight's own value over the pass instance or range (fetched on demand and cached, \
                 nsight_values_stored counts them); pm_samples_checked = one of the 17 PM stall metrics computed from the \
                 samples after a per-trace spot check against Nsight passed (local_checks). Every value metric_stats returns \
                 equals what Nsight shows; a value not fetched yet is reported as pending, never estimated. \
                 Units: '% of peak' = % of the unit's peak sustained rate."
    }))
}

fn in_overview(name: &str) -> bool {
    model::OVERVIEW.iter().any(|g| g.5.contains(&name))
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MetricStatsArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    /// Metric names or indices from metric_catalog (1-16).
    pub metrics: Vec<String>,
    /// Sub-metric per metric: its index or name/unit (e.g. "GB/s", "Bytes"); default the base (0). One value for
    /// all, or one per metric.
    #[serde(default)]
    pub subs: Vec<String>,
    /// Time range [t0_ns, t1_ns): Nsight's value over it (plus the PM samples' min / max).
    #[serde(default)]
    pub t0_ns: Option<f64>,
    #[serde(default)]
    pub t1_ns: Option<f64>,
    /// Per pass across frames (median, p5-p95, n) instead of a time range.
    #[serde(default)]
    pub per_pass: Option<bool>,
    #[serde(default)]
    pub frame_start: Option<u32>,
    #[serde(default)]
    pub frame_end: Option<u32>,
    /// Passes listed (default 20, max 200), sorted by the first metric's median.
    #[serde(default)]
    pub limit: Option<u32>,
}

pub(crate) fn resolve<'a>(cat: &'a [CatalogMetric], q: &str) -> ToolResult<&'a CatalogMetric> {
    let q = q.trim();
    if let Ok(i) = q.parse::<u32>() {
        if let Some(m) = cat.iter().find(|m| m.metric_index == i) {
            return Ok(m);
        }
    }
    let lq = q.to_lowercase();
    if let Some(m) = cat.iter().find(|m| m.name.to_lowercase() == lq || m.full_id == q) {
        return Ok(m);
    }
    let cands: Vec<&CatalogMetric> = cat.iter().filter(|m| m.name.to_lowercase().contains(&lq)).collect();
    match cands.as_slice() {
        [one] => Ok(one),
        [] => Err(ToolError::bad_args(format!("no metric named {q:?}")).hint("metric_catalog with search lists the names")),
        many => Err(ToolError::bad_args(format!("{q:?} is ambiguous"))
            .details(json!(many.iter().take(12).map(|m| &m.name).collect::<Vec<_>>()))
            .hint("use the exact name or the metric index")),
    }
}

pub(crate) fn resolve_sub(m: &CatalogMetric, q: Option<&str>) -> ToolResult<u32> {
    let Some(q) = q.map(str::trim).filter(|q| !q.is_empty()) else { return Ok(0) };
    if let Ok(i) = q.parse::<u32>() {
        if m.subs.iter().any(|s| s.sub_index == i) {
            return Ok(i);
        }
    }
    let lq = q.to_lowercase();
    m.subs
        .iter()
        .find(|s| s.name.to_lowercase() == lq || s.unit.to_lowercase() == lq)
        .map(|s| s.sub_index)
        .ok_or_else(|| ToolError::bad_args(format!("{} has no sub-metric {q:?}", m.name)).details(json!(m.subs.iter().map(|s| &s.name).collect::<Vec<_>>())))
}

fn stats_json(s: &model::Stats) -> Value {
    json!({"median": sig(s.median), "p5": sig(s.p5), "p95": sig(s.p95), "mean": sig(s.mean), "min": sig(s.min), "max": sig(s.max), "cv": sig(s.cv), "n": s.n})
}

pub fn metric_stats(ctx: &Ctx<'_>, a: MetricStatsArgs) -> ToolResult<Value> {
    let meta = resolve_trace(ctx, a.trace)?;
    let id: TraceId = meta.id;
    if a.metrics.is_empty() || a.metrics.len() > 16 {
        return Err(ToolError::bad_args("give 1-16 metrics"));
    }
    if a.subs.len() > 1 && a.subs.len() != a.metrics.len() {
        return Err(ToolError::bad_args("subs: one value for all metrics, or one per metric"));
    }
    let st = store_of(ctx)?;
    let cat = st.metric_catalog(id).map_err(store_err)?;
    let mut lanes = Vec::new();
    let mut desc = Vec::new();
    let mut sums = Vec::new();
    for (k, q) in a.metrics.iter().enumerate() {
        let m = resolve(&cat, q)?;
        let sq = a.subs.get(k).or(a.subs.first()).map(String::as_str);
        let si = resolve_sub(m, sq)?;
        let sub = m.subs.iter().find(|s| s.sub_index == si).expect("resolved");
        if si != 0 && sub.derivation.is_none() {
            return Err(ToolError::new("not_derivable", format!("{} ({}) is not derivable from the stored base", m.name, sub.name))
                .hint("use the base sub-metric (0) or another derivable one"));
        }
        lanes.push(LaneSpec { metric_index: m.metric_index, sub_index: si, scale: LaneScale::None });
        sums.push(model::sums_over_time(sub.kind));
        desc.push(json!({"metric": m.metric_index, "name": m.name, "sub": si, "sub_name": sub.name, "unit": sub.unit,
                         "loaded_pct": sig(m.loaded * 100.0), "state": state_str(m)}));
    }
    let per_pass = a.per_pass.unwrap_or(false);
    if per_pass {
        let frames = match (a.frame_start, a.frame_end) {
            (None, None) => None,
            (s, e) => Some((s.unwrap_or(0), e.unwrap_or(u32::MAX))),
        };
        let mut rows = st.metric_pass_stats(id, frames, &lanes, &sums).map_err(store_err)?;
        // Nsight's values per pass instance: fetch what is missing (through the app), then read again
        let pending: u64 = rows.iter().flat_map(|r| r.pending.iter()).map(|&n| u64::from(n)).sum();
        let fetch = if pending > 0 {
            let passes: Vec<u32> = rows.iter().filter(|r| r.pending.iter().any(|&n| n > 0)).map(|r| r.pass_key).collect();
            let req = model::ExactRequest {
                frame_start: frames.map(|f| f.0),
                frame_end: frames.map(|f| f.1),
                window_start_ns: None,
                window_end_ns: None,
                groups: vec![model::ExactGroup { passes, lanes: lanes.clone(), ranges: Vec::new(), tier: 0 }],
            };
            let r = crate::exact::ensure(ctx, id, req, pending);
            if r.as_ref().is_some_and(|v| v["fetched"] == true) {
                rows = st.metric_pass_stats(id, frames, &lanes, &sums).map_err(store_err)?;
            }
            r
        } else {
            None
        };
        let still: u64 = rows.iter().flat_map(|r| r.pending.iter()).map(|&n| u64::from(n)).sum();
        rows.retain(|r| r.values.iter().any(Option::is_some) || r.pending.iter().any(|&n| n > 0));
        rows.sort_by(|x, y| {
            let v = |r: &store::MetricPassStats| r.values.first().and_then(|v| v.as_ref()).map_or(f64::NEG_INFINITY, |s| s.median);
            v(y).total_cmp(&v(x))
        });
        let labels: std::collections::HashMap<u32, String> =
            st.trace_detail(id).map_err(store_err)?.passes.into_iter().map(|p| (p.key, p.label)).collect();
        let limit = a.limit.unwrap_or(20).clamp(1, 200) as usize;
        let total = rows.len();
        let items: Vec<Value> = rows
            .iter()
            .take(limit)
            .map(|r| {
                let mut v = json!({"pass_key": r.pass_key, "label": labels.get(&r.pass_key),
                                   "values": r.values.iter().map(|v| v.as_ref().map(stats_json)).collect::<Vec<_>>()});
                if r.pending.iter().any(|&n| n > 0) {
                    v["pending_instances"] = json!(r.pending);
                }
                v
            })
            .collect();
        let mut out = json!({"trace": id, "metrics": desc, "per_pass": true, "frames": frames.map(|f| json!([f.0, f.1])),
                             "total": total, "passes": items, "pending_values": still,
                             "note": "per pass: Nsight's value of the metric over each instance (one per frame), stats across \
                                      the frames (docs/ALL_METRICS.md \"Nsight-exact values\"); a pass with pending_instances \
                                      has no stats until every instance's value is stored (null, never an estimate)"});
        if let Some(f) = fetch {
            out["nsight_fetch"] = f;
        }
        return Ok(out);
    }
    let (t0, t1) = match (a.t0_ns, a.t1_ns) {
        (Some(x), Some(y)) if x.is_finite() && y.is_finite() && y > x => (x, y),
        (None, None) => (0.0, meta.duration_ns),
        _ => return Err(ToolError::bad_args("t0_ns < t1_ns, both or neither (neither = the whole trace); or per_pass=true")),
    };
    // Nsight's value of each metric over [t0, t1): fetch what is missing (through the app), then read
    let read = |st: &store::Store| -> ToolResult<Vec<Option<Option<f64>>>> {
        lanes.iter().map(|l| st.exact_range_value(id, l.metric_index, l.sub_index, t0, t1).map_err(store_err)).collect()
    };
    let mut exact = read(&st)?;
    let missing: Vec<LaneSpec> = lanes.iter().zip(&exact).filter(|(_, v)| v.is_none()).map(|(l, _)| *l).collect();
    let fetch = if missing.is_empty() {
        None
    } else {
        let n = missing.len() as u64;
        let req = model::ExactRequest {
            frame_start: None,
            frame_end: None,
            window_start_ns: None,
            window_end_ns: None,
            groups: vec![model::ExactGroup { passes: Vec::new(), lanes: missing, ranges: vec![(t0, t1)], tier: 0 }],
        };
        let r = crate::exact::ensure(ctx, id, req, n);
        if r.as_ref().is_some_and(|v| v["fetched"] == true) {
            exact = read(&st)?;
        }
        r
    };
    // the stored PM samples: their extremes only (sample-defined), never the value
    let series = st.metric_range_stats(id, &lanes, t0, t1).map_err(store_err)?;
    let vals: Vec<Value> = exact
        .iter()
        .zip(&series)
        .map(|(e, s)| {
            let mut v = match e {
                Some(x) => json!({"value": x.map(sig), "pending": false}),
                None => json!({"value": null, "pending": true}),
            };
            if s.covered_ns > 0.0 {
                v["pm_samples"] = json!({"min": s.min.map(sig), "max": s.max.map(sig), "stored_pct": sig(100.0 * s.covered_ns / (t1 - t0))});
            }
            v
        })
        .collect();
    let mut out = json!({"trace": id, "t0_ns": ns(t0), "t1_ns": ns(t1), "metrics": desc, "values": vals,
                         "note": "value = Nsight's value of the metric over the whole range (a count / bytes sub-metric: its \
                                  total; a rate or %: over the range), as Nsight shows it; null with pending=false = Nsight \
                                  has no value (a ratio's 0/0). pm_samples min/max = extremes of the PM samples in the range \
                                  (sample-defined, not Nsight values)"});
    if let Some(f) = fetch {
        out["nsight_fetch"] = f;
    }
    Ok(out)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryAnalysisArgs {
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
    /// Or a time range [t0_ns, t1_ns) (e.g. the user's selection).
    #[serde(default)]
    pub t0_ns: Option<f64>,
    #[serde(default)]
    pub t1_ns: Option<f64>,
}

/// Floats to 4 significant digits, recursively (keeps the answer short).
pub(crate) fn round_floats(v: &mut Value) {
    match v {
        Value::Number(n) if n.is_f64() => {
            if let Some(x) = n.as_f64() {
                *v = json!(sig(x));
            }
        }
        Value::Array(a) => a.iter_mut().for_each(round_floats),
        Value::Object(o) => o.values_mut().for_each(round_floats),
        _ => {}
    }
}

pub fn memory_analysis(ctx: &Ctx<'_>, a: MemoryAnalysisArgs) -> ToolResult<Value> {
    let meta = resolve_trace(ctx, a.trace)?;
    let (scope, pass) = if a.pass_key.is_some() || a.pass_label.is_some() {
        let (key, label, _) = crate::tools::resolve_pass(ctx.conn, meta.id, a.pass_key, a.pass_label.as_deref())?;
        let frames = match (a.frame_start, a.frame_end) {
            (None, None) => None,
            (s, e) => Some((s.unwrap_or(0), e.unwrap_or(u32::MAX))),
        };
        (store::MemoryScope::Pass { pass_key: key, frames, window: None }, Some(label))
    } else {
        match (a.t0_ns, a.t1_ns) {
            (Some(t0), Some(t1)) if t1 > t0 => (store::MemoryScope::Range { t0, t1 }, None),
            _ => {
                return Err(ToolError::bad_args("give pass_key / pass_label (with an optional frame range), or t0_ns < t1_ns")
                    .hint("frame_summary / top_passes list pass keys; get_selection gives the user's time range"));
            }
        }
    };
    let st = store_of(ctx)?;
    let mut r = st.memory_analysis(meta.id, scope).map_err(store_err)?;
    let fetch = if r.scope.pending > 0 {
        let f = crate::exact::ensure(ctx, meta.id, scope_request(scope, &r.scope.pending_lanes), u64::from(r.scope.pending));
        if f.as_ref().is_some_and(|v| v["fetched"] == true) {
            r = st.memory_analysis(meta.id, scope).map_err(store_err)?;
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
        "units: bytes moved, activePct = share of the scope's time the unit is active (its limiting counter >= activeThresholdPct of \
         Nsight's peak), pctOfAchievable = throughput while active vs the calibrated full-speed peak (verdict full_speed >= 85%). \
         latency: measured cycles per read vs expected (calibrated level latencies weighted by where the reads were served); \
         causes are attributed estimates (estimate=true), unexplained is the rest. patterns: access-pattern evidence; \
         not_measurable entries say why. Inputs: Nsight's value of each counter over each pass instance (pass scope) or \
         over the range (docs/ALL_METRICS.md \"Nsight-exact values\"); scope.pending > 0 = values still to fetch, the \
         analysis is empty until then (never estimated from samples); null = no data."
    );
    Ok(v)
}

/// The exact request for a memory / atomics scope's pending inputs.
pub(crate) fn scope_request(scope: store::MemoryScope, lanes: &[LaneSpec]) -> model::ExactRequest {
    match scope {
        store::MemoryScope::Pass { pass_key, frames, window } => model::ExactRequest {
            frame_start: frames.map(|f| f.0),
            frame_end: frames.map(|f| f.1),
            window_start_ns: window.map(|w| w.0),
            window_end_ns: window.map(|w| w.1),
            groups: vec![model::ExactGroup { passes: vec![pass_key], lanes: lanes.to_vec(), ranges: Vec::new(), tier: 0 }],
        },
        store::MemoryScope::Range { t0, t1 } => model::ExactRequest {
            frame_start: None,
            frame_end: None,
            window_start_ns: None,
            window_end_ns: None,
            groups: vec![model::ExactGroup { passes: Vec::new(), lanes: lanes.to_vec(), ranges: vec![(t0, t1)], tier: 0 }],
        },
    }
}
