//! `compare_traces` with `metrics`: per matched pass, each metric's median per frame in trace A and in trace B, the
//! delta (b - a), delta % and a significance flag with the duration comparison's noise rule (half the wider p10-p90
//! spread across frames, >= 3 frames on each side).
//!
//! Every per-frame value is Nsight's value of the pass's action in that frame (docs/ALL_METRICS.md "Nsight-exact
//! values", `Store::metric_pass_frames`); the medians and spreads are statistics of those values and the delta is the
//! difference of two medians. A pass with frames whose value is not stored yet has no median on that side (pending,
//! never estimated); inside the app the missing values are fetched first (`crate::exact::ensure`).

use model::{CatalogMetric, LaneScale, LaneSpec, TraceId};
use serde_json::{Value, json};

use crate::allmetrics::{resolve, resolve_sub, store_err, store_of};
use crate::db::{ToolError, ToolResult};
use crate::fmt::{Dist, pct, sig};
use crate::tools::Ctx;

/// Most metrics per `compare_traces` call.
pub(crate) const MAX_METRICS: usize = 8;

/// One requested metric, resolved in both traces' catalogs (their indices may differ).
struct CmpMetric {
    name: String,
    sub_name: String,
    unit: String,
    a: LaneSpec,
    b: LaneSpec,
}

fn lane(m: &CatalogMetric, sub: u32) -> LaneSpec {
    LaneSpec { metric_index: m.metric_index, sub_index: sub, scale: LaneScale::None }
}

/// Resolve `metrics` / `subs` (as `metric_stats`: name or index, sub-metric index or name / unit, derivable only) in
/// trace A, then the same metric name and sub-metric name in trace B.
fn resolve_metrics(ctx: &Ctx<'_>, ta: TraceId, tb: TraceId, metrics: &[String], subs: &[String]) -> ToolResult<Vec<CmpMetric>> {
    if metrics.len() > MAX_METRICS {
        return Err(ToolError::bad_args(format!("give 1-{MAX_METRICS} metrics")));
    }
    if subs.len() > 1 && subs.len() != metrics.len() {
        return Err(ToolError::bad_args("subs: one value for all metrics, or one per metric"));
    }
    let st = store_of(ctx)?;
    let cat_a = st.metric_catalog(ta).map_err(store_err)?;
    let cat_b = st.metric_catalog(tb).map_err(store_err)?;
    let mut out = Vec::new();
    for (k, q) in metrics.iter().enumerate() {
        let ma = resolve(&cat_a, q)?;
        let sq = subs.get(k).or(subs.first()).map(String::as_str);
        let si = resolve_sub(ma, sq)?;
        let sub = ma.subs.iter().find(|s| s.sub_index == si).ok_or_else(|| ToolError::bad_args(format!("{} has no sub-metric {si}", ma.name)))?;
        if si != 0 && sub.derivation.is_none() {
            return Err(ToolError::new("not_derivable", format!("{} ({}) is not derivable from the stored base", ma.name, sub.name))
                .hint("use the base sub-metric (0) or another derivable one"));
        }
        let mb = cat_b
            .iter()
            .find(|m| m.name.trim().eq_ignore_ascii_case(ma.name.trim()))
            .ok_or_else(|| ToolError::bad_args(format!("trace {tb} has no metric named {:?}", ma.name)).hint("metric_catalog on trace_b lists its names"))?;
        let sb = if si == 0 { 0 } else { resolve_sub(mb, Some(&sub.name))? };
        out.push(CmpMetric { name: ma.name.clone(), sub_name: sub.name.clone(), unit: sub.unit.clone(), a: lane(ma, si), b: lane(mb, sb) });
    }
    Ok(out)
}

/// Per pass (in `keys` order) and metric: the per-frame values of one trace, and the instances still pending.
type SideValues = Vec<Vec<(Vec<f64>, u32)>>;

fn read_side(st: &store::Store, t: TraceId, frames: (u32, u32), keys: &[u32], lanes: &[LaneSpec]) -> ToolResult<(SideValues, u64)> {
    let mut out = Vec::with_capacity(keys.len());
    let mut pending = 0u64;
    for &k in keys {
        let mut row = Vec::with_capacity(lanes.len());
        for l in lanes {
            let fv = st.metric_pass_frames(t, k, Some(frames), *l, false).map_err(store_err)?;
            let p = fv.iter().filter(|f| f.pending).count() as u32;
            pending += u64::from(p);
            row.push((fv.iter().filter_map(|f| f.value).filter(|v| v.is_finite()).collect(), p));
        }
        out.push(row);
    }
    Ok((out, pending))
}

/// Read one side, fetching its pending values through the app first (one request for the shown passes × metrics).
fn side(ctx: &Ctx<'_>, st: &store::Store, t: TraceId, frames: (u32, u32), keys: &[u32], lanes: &[LaneSpec]) -> ToolResult<(SideValues, Option<Value>)> {
    let (vals, pending) = read_side(st, t, frames, keys, lanes)?;
    if pending == 0 {
        return Ok((vals, None));
    }
    let passes: Vec<u32> = keys.iter().zip(&vals).filter(|(_, r)| r.iter().any(|x| x.1 > 0)).map(|(k, _)| *k).collect();
    let req = model::ExactRequest {
        frame_start: Some(frames.0),
        frame_end: Some(frames.1),
        window_start_ns: None,
        window_end_ns: None,
        groups: vec![model::ExactGroup { passes, lanes: lanes.to_vec(), ranges: Vec::new(), tier: 0 }],
    };
    let f = crate::exact::ensure(ctx, t, req, pending);
    if f.as_ref().is_some_and(|v| v["fetched"] == true) {
        return Ok((read_side(st, t, frames, keys, lanes)?.0, f));
    }
    Ok((vals, f))
}

fn dist_json(d: &Dist) -> Value {
    json!({"median": sig(d.median), "p10": sig(d.p10), "p90": sig(d.p90), "n": d.n})
}

/// One metric of one matched pass.
fn cell(name: &str, a: &(Vec<f64>, u32), b: &(Vec<f64>, u32)) -> Value {
    let da = if a.1 > 0 { None } else { Dist::of(&a.0) };
    let db = if b.1 > 0 { None } else { Dist::of(&b.0) };
    let mut v = json!({"metric": name, "a": da.as_ref().map(dist_json), "b": db.as_ref().map(dist_json)});
    if a.1 > 0 {
        v["pending_frames_a"] = json!(a.1);
    }
    if b.1 > 0 {
        v["pending_frames_b"] = json!(b.1);
    }
    match (da, db) {
        (Some(x), Some(y)) => {
            let delta = y.median - x.median;
            let noise = 0.5 * (x.p90 - x.p10).max(y.p90 - y.p10);
            let testable = x.n >= 3 && y.n >= 3;
            v["delta"] = json!(sig(delta));
            v["delta_pct"] = if x.median != 0.0 { json!(pct(delta / x.median.abs() * 100.0)) } else { Value::Null };
            v["noise"] = json!(sig(noise));
            v["significant"] = if testable { json!(delta.abs() > noise) } else { json!("n<3 frames: not testable") };
        }
        _ => {
            v["delta"] = Value::Null;
            v["significant"] = json!(if a.1 > 0 || b.1 > 0 { "pending: Nsight values still to fetch" } else { "no value in a frame range" });
        }
    }
    v
}

/// Add each requested metric to the matched pass rows (`rows[i]` is the pair `keys[i]` = (pass key in A, in B)) and
/// return the top-level fields to merge into the `compare_traces` answer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn add(
    ctx: &Ctx<'_>,
    ta: TraceId,
    fa: (u32, u32),
    tb: TraceId,
    fb: (u32, u32),
    keys: &[(u32, u32)],
    metrics: &[String],
    subs: &[String],
    rows: &mut [Value],
) -> ToolResult<serde_json::Map<String, Value>> {
    let ms = resolve_metrics(ctx, ta, tb, metrics, subs)?;
    let st = store_of(ctx)?;
    let lanes_a: Vec<LaneSpec> = ms.iter().map(|m| m.a).collect();
    let lanes_b: Vec<LaneSpec> = ms.iter().map(|m| m.b).collect();
    let keys_a: Vec<u32> = keys.iter().map(|k| k.0).collect();
    let keys_b: Vec<u32> = keys.iter().map(|k| k.1).collect();
    let (va, fetch_a) = side(ctx, &st, ta, fa, &keys_a, &lanes_a)?;
    let (vb, fetch_b) = side(ctx, &st, tb, fb, &keys_b, &lanes_b)?;
    let mut pending = 0u64;
    for (i, row) in rows.iter_mut().enumerate() {
        let (Some(ra), Some(rb)) = (va.get(i), vb.get(i)) else { continue };
        let cells: Vec<Value> = ms.iter().enumerate().map(|(k, m)| cell(&m.name, &ra[k], &rb[k])).collect();
        pending += ra.iter().chain(rb.iter()).map(|x| u64::from(x.1)).sum::<u64>();
        row["metrics"] = json!(cells);
    }
    let mut out = serde_json::Map::new();
    out.insert(
        "metrics".into(),
        json!(ms
            .iter()
            .map(|m| json!({"name": m.name, "sub_name": m.sub_name, "unit": m.unit,
                            "a": {"metric": m.a.metric_index, "sub": m.a.sub_index}, "b": {"metric": m.b.metric_index, "sub": m.b.sub_index}}))
            .collect::<Vec<_>>()),
    );
    out.insert("metrics_pending_values".into(), json!(pending));
    if fetch_a.is_some() || fetch_b.is_some() {
        out.insert("nsight_fetch".into(), json!({"a": fetch_a, "b": fetch_b}));
    }
    out.insert(
        "metrics_note".into(),
        json!("passes[].metrics: per metric, a / b = median, p10, p90 and n across the frames of Nsight's value of the pass's \
               action in each frame (docs/ALL_METRICS.md \"Nsight-exact values\"; unit in metrics[]); delta = b.median - a.median \
               and delta_pct = delta / |a.median| (derived from Nsight values); noise = half the wider p10-p90 spread; \
               significant when |delta| > noise with >= 3 frames each (the duration rule, without its 0.5 us floor). \
               A side with pending_frames has no stats until every frame's value is stored (never estimated)."),
    );
    Ok(out)
}
