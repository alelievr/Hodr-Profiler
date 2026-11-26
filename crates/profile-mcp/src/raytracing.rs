//! MCP `raytracing_analysis`: the ray tracing of a pass (its instances in a frame range) or of a time range, from the
//! metrics of the Ray tracing view (`model::RAYTRACING_VIEW`, docs/ALL_METRICS.md "Views"); without a scope, the passes
//! that cast rays. Same scope rules as `memory_analysis` / `atomics_analysis`.
//!
//! Values (docs/ALL_METRICS.md "Nsight-exact values"): every metric value is Nsight's value over a pass instance
//! (one action per frame) or over the range, read from the store; the PM stall metrics may be their spot-checked
//! time-weighted sample means (equal to Nsight's). Per-frame statistics (median, p10, p90) are statistics of those
//! values. What is computed from Nsight values (totals over the frames, rays per second, the recast ratio, stall
//! cycles, shares of the stall cycles, the sum of the stage warps) is labelled `derived` in the answer. A value not
//! stored yet is pending: inside the app it is fetched first (`crate::exact::ensure`), never estimated from samples.
//!
//! Inline ray queries (RayQuery from a compute or pixel shader, e.g. an inline ray query in a compute
//! shader of a path tracer) run in their caller's stage: they count in the rays and RT core metrics but not in the ray
//! tracing shader-stage warps (ray generation, hit, miss, intersection, callable, internal).

use std::collections::BTreeMap;

use model::{CatalogMetric, LaneScale, LaneSpec, TraceId};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::allmetrics::{round_floats, scope_request, store_err, store_of};
use crate::db::{ToolError, ToolResult};
use crate::fmt::{Dist, ns, sig, us};
use crate::tools::{Ctx, resolve_trace};

// ------------------------------------------------------------------------------------------------
// Verdict thresholds. PROVISIONAL: chosen from the general rules the other analyses use, not yet checked against a
// real ray tracing capture (none exists yet). Revisit them on the first capture with TraceRay / RayQuery work.
// ------------------------------------------------------------------------------------------------

/// RT cores busy at or above this % of their peak (median per frame / the range's value): `rt_core_bound`. Same level
/// as `pass_breakdown`'s "throughput bound" (a unit at >= 80% of peak).
pub const RT_CORE_BOUND_PCT: f64 = 80.0;
/// RT cores below this % of peak count as "not busy" for `rt_latency_bound` (`pass_breakdown`'s latency-bound level:
/// every unit under 60% of peak).
pub const RT_CORE_NOT_BUSY_PCT: f64 = 60.0;
/// Long Scoreboard (RTCore) at or above this share of all stall cycles (Selected excluded) with the RT cores not busy:
/// `rt_latency_bound` (warps wait for traversal results).
pub const RT_LATENCY_SHARE_PCT: f64 = 25.0;
/// MIO Throttle (RTCore) at or above this share of all stall cycles: `rt_queue_bound` (the RT core queue is full).
/// Lower than the latency level: a throttle stall share of 10% already means issue is regularly blocked.
pub const RT_QUEUE_SHARE_PCT: f64 = 10.0;
/// HW rays per API ray at or above this: `recast_heavy` (1.0 = no recasts).
pub const RT_RECAST_HEAVY_RATIO: f64 = 1.5;
/// RT cores under this % of peak and both RT core stalls together under [`RT_LIGHT_STALL_SHARE_PCT`] of the stall
/// cycles: `light` (the atomics analysis' "light" level, 5%).
pub const RT_LIGHT_CORE_PCT: f64 = 5.0;
pub const RT_LIGHT_STALL_SHARE_PCT: f64 = 5.0;
/// Without a scope, a pass "casts rays" when some frame has at least this many API or HW rays in it.
pub const RT_PASS_MIN_RAYS: f64 = 1.0;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RaytracingArgs {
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
    /// Or a time range [t0_ns, t1_ns). Without a pass or a range: the passes that cast rays, by rays per frame.
    #[serde(default)]
    pub t0_ns: Option<f64>,
    #[serde(default)]
    pub t1_ns: Option<f64>,
    /// Passes listed without a scope (default 20, max 100).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A % (of peak, hits): reported as Nsight's value per frame / over the range.
    Pct,
    /// A count (rays): also summed over the frames (derived) and per second (derived).
    Count,
    /// Average warps per SM per cycle (stage warps).
    Warps,
    /// A PM stall state, average warps per SM per cycle: turned into cycles (derived).
    Stall,
    /// GPC Frequency, cycles per µs: the clock of the stall cycles.
    Clock,
}

/// One input series of the analysis.
struct Input {
    metric: String,
    /// `None`: not in the trace's catalog.
    lane: Option<LaneSpec>,
    sub_name: String,
    unit: String,
}

fn view_names(group: &str) -> &'static [&'static str] {
    model::RAYTRACING_VIEW.iter().find(|g| g.0 == group).map_or(&[], |g| g.4)
}

fn find<'a>(cat: &'a [CatalogMetric], name: &str) -> Option<&'a CatalogMetric> {
    cat.iter().find(|m| m.name.trim().eq_ignore_ascii_case(name))
}

fn input(cat: &[CatalogMetric], name: &str, kind: Kind) -> Input {
    let Some(m) = find(cat, name) else {
        return Input { metric: name.to_string(), lane: None, sub_name: String::new(), unit: String::new() };
    };
    // counts: the "Rays" sub-metric (Nsight's `.sum` over the instance), not the base rate per kcycle
    let sub = if kind == Kind::Count {
        m.subs.iter().find(|s| s.name.trim().eq_ignore_ascii_case("rays")).or_else(|| m.subs.iter().find(|s| s.full_id.ends_with(".sum")))
    } else {
        m.subs.iter().find(|s| s.sub_index == 0)
    };
    match sub {
        Some(s) => Input {
            metric: m.name.trim().to_string(),
            lane: Some(LaneSpec { metric_index: m.metric_index, sub_index: s.sub_index, scale: LaneScale::None }),
            sub_name: s.name.clone(),
            unit: match kind {
                Kind::Count => "rays".into(),
                Kind::Warps | Kind::Stall => "avg warps per SM (Nsight's per-cycle value)".into(),
                _ => s.unit.clone(),
            },
        },
        None => Input { metric: m.name.trim().to_string(), lane: None, sub_name: String::new(), unit: String::new() },
    }
}

/// The inputs, by position: see the `I_*` constants; the stall states follow from [`I_STALLS`] on (the two RTCore ones
/// among them), the clock is last.
struct Inputs {
    v: Vec<Input>,
    stalls: std::ops::Range<usize>,
    clock: usize,
}

const I_CORE: usize = 0;
const I_API: usize = 1;
const I_HW: usize = 2;
const I_WARPS: usize = 3;
const N_WARPS: usize = 7;
const I_CONTEXT: usize = I_WARPS + N_WARPS;
const N_CONTEXT: usize = 3;
const I_STALLS: usize = I_CONTEXT + N_CONTEXT;

fn inputs(cat: &[CatalogMetric]) -> Inputs {
    let mut v = Vec::new();
    let core = view_names("rt_core");
    let rays = view_names("rt_rays");
    v.push(input(cat, core.first().copied().unwrap_or("RTCORE Throughput"), Kind::Pct));
    v.push(input(cat, rays.first().copied().unwrap_or("API Rays Cast"), Kind::Count));
    v.push(input(cat, rays.get(1).copied().unwrap_or("HW Rays Cast"), Kind::Count));
    let warps = view_names("rt_warps");
    for k in 0..N_WARPS {
        v.push(input(cat, warps.get(k).copied().unwrap_or(""), Kind::Warps));
    }
    let ctx = view_names("rt_context");
    for k in 0..N_CONTEXT {
        v.push(input(cat, ctx.get(k).copied().unwrap_or(""), Kind::Pct));
    }
    // every PM stall state but Selected (= issuing): the denominator of the RT core stall shares
    let s0 = v.len();
    debug_assert_eq!(s0, I_STALLS);
    for m in model::BREAKDOWN_METRICS.iter().filter(|m| m.group == "stalls" && m.name != model::ISSUING_METRIC) {
        v.push(input(cat, m.name, Kind::Stall));
    }
    let s1 = v.len();
    v.push(input(cat, model::CLOCK_METRIC, Kind::Clock));
    let clock = v.len() - 1;
    Inputs { v, stalls: s0..s1, clock }
}

/// The two RT core stall states.
fn rt_stall_names() -> (&'static str, &'static str) {
    let s = view_names("rt_stalls");
    (s.first().copied().unwrap_or("Stalled on Long Scoreboard (RTCore)"), s.get(1).copied().unwrap_or("Stalled on MIO Throttle (RTCore)"))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Cell {
    V(f64),
    /// Nsight has no value there (a ratio's 0/0, a frame with several actions, outside the metric coverage).
    NoValue,
    Pending,
}

/// The per-instance values of every input over the scope.
struct Read {
    /// (frame, GPU time ns) per instance; range scope: one instance (no frame, the range's length).
    inst: Vec<(Option<u32>, f64)>,
    /// Per input, per instance (empty for an input missing from the catalog).
    cells: Vec<Vec<Cell>>,
    pending: u32,
    pending_lanes: Vec<LaneSpec>,
    pending_metrics: Vec<String>,
}

fn read(st: &store::Store, id: TraceId, scope: store::MemoryScope, ins: &Inputs) -> ToolResult<Read> {
    let (inst, cells): (Vec<(Option<u32>, f64)>, Vec<Vec<Cell>>) = match scope {
        store::MemoryScope::Pass { pass_key, frames, window } => {
            let fr = st.pass_frame_values_in(id, pass_key, None, frames, window).map_err(store_err)?;
            let inst: Vec<(Option<u32>, f64)> = fr.iter().map(|f| (Some(f.frame), f.duration_ns)).collect();
            let mut cells = Vec::with_capacity(ins.v.len());
            for i in &ins.v {
                let Some(l) = i.lane else {
                    cells.push(Vec::new());
                    continue;
                };
                let by_frame: BTreeMap<u32, Cell> = st
                    .metric_pass_frames_in(id, pass_key, frames, window, l, false)
                    .map_err(store_err)?
                    .into_iter()
                    .map(|f| {
                        let c = match (f.pending, f.value) {
                            (true, _) => Cell::Pending,
                            (false, Some(v)) if v.is_finite() => Cell::V(v),
                            _ => Cell::NoValue,
                        };
                        (f.frame, c)
                    })
                    .collect();
                cells.push(inst.iter().map(|(f, _)| f.and_then(|f| by_frame.get(&f).copied()).unwrap_or(Cell::NoValue)).collect());
            }
            (inst, cells)
        }
        store::MemoryScope::Range { t0, t1 } => {
            let mut cells = Vec::with_capacity(ins.v.len());
            for i in &ins.v {
                let Some(l) = i.lane else {
                    cells.push(Vec::new());
                    continue;
                };
                let c = match st.exact_range_value(id, l.metric_index, l.sub_index, t0, t1).map_err(store_err)? {
                    Some(Some(v)) if v.is_finite() => Cell::V(v),
                    Some(_) => Cell::NoValue,
                    None => Cell::Pending,
                };
                cells.push(vec![c]);
            }
            (vec![(None, t1 - t0)], cells)
        }
    };
    let mut r = Read { inst, cells, pending: 0, pending_lanes: Vec::new(), pending_metrics: Vec::new() };
    for (i, c) in ins.v.iter().zip(&r.cells) {
        let p = c.iter().filter(|x| **x == Cell::Pending).count() as u32;
        if p > 0 {
            r.pending += p;
            if let Some(l) = i.lane {
                r.pending_lanes.push(l);
            }
            r.pending_metrics.push(i.metric.clone());
        }
    }
    Ok(r)
}

fn values(c: &[Cell]) -> Vec<f64> {
    c.iter().filter_map(|x| if let Cell::V(v) = x { Some(*v) } else { None }).collect()
}

fn pending_of(c: &[Cell]) -> u32 {
    c.iter().filter(|x| **x == Cell::Pending).count() as u32
}

fn dist_json(d: &Dist) -> Value {
    json!({"median": d.median, "p10": d.p10, "p90": d.p90, "min": d.min, "max": d.max, "n": d.n})
}

/// The scope's level of an input: the median per frame of Nsight's values (pass) or Nsight's value over the range;
/// `None` while pending or without a value.
fn level(c: &[Cell], pass: bool) -> Option<f64> {
    if c.is_empty() || pending_of(c) > 0 {
        return None;
    }
    let v = values(c);
    if pass { Dist::of(&v).map(|d| d.median) } else { v.first().copied() }
}

/// Nsight's values of one input in the answer: per frame (pass) or over the range.
fn nsight_json(i: &Input, c: &[Cell], pass: bool) -> Value {
    let mut v = json!({"metric": i.metric});
    if i.lane.is_none() {
        v["available"] = json!(false);
        v["reason"] = json!("not in this trace's metric catalog");
        return v;
    }
    v["sub"] = json!(i.sub_name);
    v["unit"] = json!(i.unit);
    let p = pending_of(c);
    let vals = values(c);
    if pass {
        v["per_frame"] = if p > 0 { Value::Null } else { Dist::of(&vals).as_ref().map_or(Value::Null, dist_json) };
        if p > 0 {
            v["pending_frames"] = json!(p);
        }
        let none = c.iter().filter(|x| **x == Cell::NoValue).count();
        if none > 0 {
            v["frames_without_value"] = json!(none);
        }
    } else {
        v["value"] = if p > 0 { Value::Null } else { vals.first().map_or(Value::Null, |x| json!(x)) };
        v["pending"] = json!(p > 0);
    }
    v
}

/// A count input: Nsight's values plus the total over the scope and the rate per second (derived for a pass).
fn count_json(i: &Input, c: &[Cell], inst: &[(Option<u32>, f64)], pass: bool) -> (Value, Option<f64>) {
    let mut v = nsight_json(i, c, pass);
    if i.lane.is_none() || pending_of(c) > 0 {
        return (v, None);
    }
    let total: f64 = values(c).iter().sum();
    let dur: f64 = c.iter().zip(inst).filter(|(x, _)| matches!(x, Cell::V(_))).map(|(_, d)| d.1).sum();
    if pass {
        v["total"] = json!({"value": total, "derived": "sum of Nsight's per-frame values"});
    }
    if dur > 0.0 {
        let how = if pass { "total / the pass's GPU time in the frames with a value" } else { "Nsight's value / the range's length" };
        v["per_second"] = json!({"value": total / (dur * 1e-9), "derived": how});
    }
    (v, Some(total))
}

/// Stall cycles of each instance: Nsight's warps per SM per cycle × clock (Nsight's GPC Frequency over the instance,
/// else the trace's median clock) × SMs × duration. `Err` = an input pending; `Ok(None)` per instance = no value or
/// no clock.
fn stall_cycles(c: &[Cell], clock: &[Result<Option<f64>, ()>], inst: &[(Option<u32>, f64)], sms: f64) -> Result<Vec<Option<f64>>, ()> {
    c.iter()
        .zip(clock)
        .zip(inst)
        .map(|((x, k), (_, dur))| match (x, k) {
            (Cell::Pending, _) | (Cell::V(_), Err(())) => Err(()),
            (Cell::V(w), Ok(Some(mhz))) => Ok(Some(model::stall_cycles(*w, *dur, *mhz, sms))),
            _ => Ok(None),
        })
        .collect()
}

struct VerdictIn {
    any_rt_metric: bool,
    pending: bool,
    core: Option<f64>,
    api: Option<f64>,
    hw: Option<f64>,
    lsb_share: Option<f64>,
    mio_share: Option<f64>,
    recast: Option<f64>,
    pass: bool,
}

fn pct1(x: f64) -> String {
    if x >= 10.0 { format!("{x:.0}%") } else { format!("{x:.1}%") }
}

fn count_str(x: f64) -> String {
    let a = x.abs();
    if a >= 1e9 {
        format!("{:.2} G", x / 1e9)
    } else if a >= 1e6 {
        format!("{:.2} M", x / 1e6)
    } else if a >= 1e3 {
        format!("{:.1} k", x / 1e3)
    } else {
        format!("{x:.0}")
    }
}

/// The one-line verdict: `(kind, text)`; thresholds above (provisional).
fn verdict(v: &VerdictIn) -> (&'static str, String) {
    if !v.any_rt_metric {
        return ("no_data", "No ray tracing metrics in this trace's catalog".into());
    }
    if v.pending {
        return ("pending", "Nsight values still to fetch: no verdict until they are stored".into());
    }
    let rays = v.api.unwrap_or(0.0).max(v.hw.unwrap_or(0.0));
    let core = v.core.unwrap_or(0.0);
    let core_txt = if v.pass { format!("RT cores busy {} of peak (median per frame)", pct1(core)) } else { format!("RT cores busy {} of peak", pct1(core)) };
    if rays < 0.5 && core < 0.05 {
        return ("none", "No ray tracing: no rays cast and the RT cores idle".into());
    }
    let rays_txt = {
        let w = if v.pass { " over the frames" } else { "" };
        match (v.api, v.hw) {
            (Some(a), Some(h)) => format!("{} API / {} HW rays{w}", count_str(a), count_str(h)),
            (Some(a), None) => format!("{} API rays{w}", count_str(a)),
            (None, Some(h)) => format!("{} HW rays{w}", count_str(h)),
            (None, None) => String::new(),
        }
    };
    let lsb = v.lsb_share.unwrap_or(0.0);
    let mio = v.mio_share.unwrap_or(0.0);
    let (kind, head) = if core >= RT_CORE_BOUND_PCT {
        ("rt_core_bound", format!("RT core bound: {core_txt}"))
    } else if mio >= RT_QUEUE_SHARE_PCT {
        ("rt_queue_bound", format!("RT queue bound: MIO Throttle (RTCore) {} of the stall cycles (warps wait for room in the RT core queue); {core_txt}", pct1(mio)))
    } else if lsb >= RT_LATENCY_SHARE_PCT && core < RT_CORE_NOT_BUSY_PCT {
        ("rt_latency_bound", format!("RT latency bound: Long Scoreboard (RTCore) {} of the stall cycles while the {core_txt} (warps wait for traversal results)", pct1(lsb)))
    } else if core < RT_LIGHT_CORE_PCT && lsb + mio < RT_LIGHT_STALL_SHARE_PCT {
        ("light", format!("Ray tracing light: {core_txt}, RT core stalls {} of the stall cycles", pct1(lsb + mio)))
    } else if v.recast.is_some_and(|r| r >= RT_RECAST_HEAVY_RATIO) {
        ("recast_heavy", format!("Recast heavy: {:.2} HW rays per API ray; {core_txt}", v.recast.unwrap_or(0.0)))
    } else {
        ("moderate", format!("Ray tracing moderate: {core_txt}, RT core stalls {} of the stall cycles", pct1(lsb + mio)))
    };
    (kind, if rays_txt.is_empty() { head } else { format!("{head} · {rays_txt}") })
}

pub fn raytracing_analysis(ctx: &Ctx<'_>, a: RaytracingArgs) -> ToolResult<Value> {
    let meta = resolve_trace(ctx, a.trace)?;
    let id = meta.id;
    let frames = match (a.frame_start, a.frame_end) {
        (None, None) => None,
        (s, e) => Some((s.unwrap_or(0), e.unwrap_or(u32::MAX))),
    };
    let st = store_of(ctx)?;
    let cat = st.metric_catalog(id).map_err(store_err)?;
    let ins = inputs(&cat);
    let (scope, pass) = if a.pass_key.is_some() || a.pass_label.is_some() {
        let (key, label, _) = crate::tools::resolve_pass(ctx.conn, id, a.pass_key, a.pass_label.as_deref())?;
        (store::MemoryScope::Pass { pass_key: key, frames, window: None }, Some((key, label)))
    } else {
        match (a.t0_ns, a.t1_ns) {
            (Some(t0), Some(t1)) if t0.is_finite() && t1.is_finite() && t1 > t0 => (store::MemoryScope::Range { t0, t1 }, None),
            (None, None) => return list_passes(ctx, &st, id, frames, &ins, a.limit),
            _ => {
                return Err(ToolError::bad_args("give pass_key / pass_label (with an optional frame range), t0_ns < t1_ns, or nothing to list the passes casting rays")
                    .hint("frame_summary / top_passes list pass keys; get_selection gives the user's time range"));
            }
        }
    };
    let mut r = read(&st, id, scope, &ins)?;
    let fetch = if r.pending > 0 {
        let f = crate::exact::ensure(ctx, id, scope_request(scope, &r.pending_lanes), u64::from(r.pending));
        if f.as_ref().is_some_and(|v| v["fetched"] == true) {
            r = read(&st, id, scope, &ins)?;
        }
        f
    } else {
        None
    };
    let is_pass = pass.is_some();
    let v = &ins.v;
    let cells = &r.cells;

    // rays
    let (api_json, api_total) = count_json(&v[I_API], &cells[I_API], &r.inst, is_pass);
    let (hw_json, hw_total) = count_json(&v[I_HW], &cells[I_HW], &r.inst, is_pass);
    let recast = match (api_total, hw_total) {
        (Some(api), Some(hw)) if api > 0.0 => Some(hw / api),
        _ => None,
    };
    let recast_json = match (api_total, hw_total, recast) {
        (_, _, Some(x)) => json!({"value": x, "derived": if is_pass { "HW rays / API rays, totals over the frames (two Nsight values per frame)" } else { "HW rays / API rays over the range (two Nsight values)" }}),
        (Some(_), Some(_), None) => json!({"value": null, "reason": "no API rays in the scope (the ratio needs API rays > 0)"}),
        _ => json!({"value": null, "reason": "rays pending or not in the catalog"}),
    };

    // stall cycles (derived from Nsight's values, as atomics_analysis / range_stall_cycles)
    let scale = st.metric_stall_scale(id).map_err(store_err)?;
    let sms = scale.sms();
    let clock: Vec<Result<Option<f64>, ()>> = (0..r.inst.len())
        .map(|k| match cells[ins.clock].get(k) {
            Some(Cell::Pending) => Err(()),
            Some(Cell::V(c)) if *c > 0.0 => Ok(Some(*c)),
            _ => Ok(scale.clock_mhz),
        })
        .collect();
    let has_clock = clock.iter().any(|c| matches!(c, Ok(Some(_))));
    let mut stall_pending = false;
    // per stall input present in the catalog: (index, per-instance cycles)
    let mut stall_cyc: Vec<(usize, Vec<Option<f64>>)> = Vec::new();
    for k in ins.stalls.clone() {
        if v[k].lane.is_none() {
            continue;
        }
        match stall_cycles(&cells[k], &clock, &r.inst, sms) {
            Ok(c) => stall_cyc.push((k, c)),
            Err(()) => stall_pending = true,
        }
    }
    let total_of = |c: &[Option<f64>]| -> f64 { c.iter().flatten().sum() };
    let all_stalls: Option<f64> = (!stall_pending && has_clock && !stall_cyc.is_empty()).then(|| stall_cyc.iter().map(|(_, c)| total_of(c)).sum());
    let (lsb_name, mio_name) = rt_stall_names();
    let unit = if !has_clock {
        model::UNIT_WARPS
    } else if scale.sm_count.is_some() {
        model::UNIT_CYCLES
    } else {
        model::UNIT_CYCLES_PER_SM
    };
    let mut shares: [Option<f64>; 2] = [None, None];
    let mut rt_stall_json = serde_json::Map::new();
    for (slot, (key, name)) in [("long_scoreboard_rtcore", lsb_name), ("mio_throttle_rtcore", mio_name)].into_iter().enumerate() {
        let Some(k) = ins.stalls.clone().find(|&k| v[k].metric.eq_ignore_ascii_case(name) || v[k].metric.eq_ignore_ascii_case(name.trim())) else { continue };
        let mut j = nsight_json(&v[k], &cells[k], is_pass);
        if let Some((_, c)) = stall_cyc.iter().find(|x| x.0 == k).filter(|_| has_clock) {
            let total = total_of(c);
            let mut cy = json!({"total": total, "unit": unit, "derived": "Nsight's warps per SM per cycle x GPC clock x SMs x duration, summed over the frames"});
            if is_pass {
                let per: Vec<f64> = c.iter().flatten().copied().collect();
                cy["per_frame"] = Dist::of(&per).as_ref().map_or(Value::Null, dist_json);
            } else {
                cy["derived"] = json!("Nsight's warps per SM per cycle over the range x Nsight's GPC clock over it x SMs x duration");
            }
            j["cycles"] = cy;
            if let Some(all) = all_stalls.filter(|t| *t > 0.0) {
                shares[slot] = Some(100.0 * total / all);
                j["pct_of_stall_cycles"] = json!({"value": 100.0 * total / all, "derived": "these cycles / the cycles of all 18 stall states but Selected"});
            } else if all_stalls.is_some() {
                shares[slot] = Some(0.0);
            }
        }
        rt_stall_json.insert(key.into(), j);
    }
    let top = stall_cyc
        .iter()
        .filter(|(k, _)| v[*k].metric != model::NOT_SELECTED_METRIC)
        .map(|(k, c)| (*k, total_of(c)))
        .max_by(|x, y| x.1.total_cmp(&y.1))
        .filter(|x| x.1 > 0.0 && all_stalls.is_some());
    let mut stalls_out = json!({
        "unit": unit,
        "sm_count": scale.sm_count,
        "clock": if is_pass { "Nsight's GPC Frequency over each instance (else the trace's median clock)" } else { "Nsight's GPC Frequency over the range (else the trace's median clock)" },
        "all_stall_cycles": all_stalls.map(|t| json!({"total": t, "derived": "sum of the cycles of the 18 PM stall states but Selected (issuing), as range_stall_cycles"})),
        "top_stall_reason": top.map(|(k, c)| json!({"metric": v[k].metric, "label": model::metric_label(&v[k].metric), "cycles": c,
                                                    "pct_of_stall_cycles": all_stalls.filter(|t| *t > 0.0).map(|t| 100.0 * c / t)})),
    });
    if let Value::Object(o) = &mut stalls_out {
        o.extend(rt_stall_json);
    }
    if stall_pending {
        stalls_out["pending"] = json!(true);
    }
    if !has_clock {
        stalls_out["note"] = json!("no GPC clock for the scope: no stall cycles (the Nsight values per cycle are still shown)");
    }

    // RT core, stage warps, context
    let core_json = {
        let mut j = nsight_json(&v[I_CORE], &cells[I_CORE], is_pass);
        if v[I_CORE].lane.is_some() {
            j["unit"] = json!("% of RT core peak");
        }
        j
    };
    let stages: Vec<Value> = (I_WARPS..I_WARPS + N_WARPS).filter(|&k| !v[k].metric.is_empty()).map(|k| nsight_json(&v[k], &cells[k], is_pass)).collect();
    let stage_ok = (I_WARPS..I_WARPS + N_WARPS).filter(|&k| v[k].lane.is_some()).collect::<Vec<_>>();
    let stage_total: Option<Vec<f64>> = (!stage_ok.is_empty() && stage_ok.iter().all(|&k| pending_of(&cells[k]) == 0)).then(|| {
        (0..r.inst.len())
            .filter_map(|n| {
                let xs: Vec<f64> = stage_ok.iter().filter_map(|&k| if let Some(Cell::V(x)) = cells[k].get(n) { Some(*x) } else { None }).collect();
                (!xs.is_empty()).then(|| xs.iter().sum())
            })
            .collect()
    });
    let stage_total_json = stage_total.as_ref().map(|t| {
        if is_pass {
            json!({"per_frame": Dist::of(t).as_ref().map_or(Value::Null, dist_json), "unit": "avg warps per SM", "derived": "sum of the stages' Nsight values per frame"})
        } else {
            json!({"value": t.first(), "unit": "avg warps per SM", "derived": "sum of the stages' Nsight values over the range"})
        }
    });
    let stage_level = stage_total.as_ref().and_then(|t| if is_pass { Dist::of(t).map(|d| d.median) } else { t.first().copied() });
    let mut warps_out = json!({
        "stages": stages,
        "total": stage_total_json,
        "note": "PC-sampler warps of the ray tracing shader stages. Inline RayQuery from a compute or pixel shader (e.g. an inline ray query in a compute shader) runs in its caller's stage: it shows in the rays and RT core numbers but NOT in these lanes.",
    });
    if api_total.is_some_and(|x| x >= 0.5) && stage_level.is_some_and(|w| model::shows_as_zero(w, true)) {
        warps_out["inline_ray_queries"] = json!("rays are cast but no ray tracing stage warps run: the rays come from inline RayQuery in compute / pixel shaders (interpretation of the two Nsight values)");
    }
    let ctx_names = ["sm_throughput", "l1tex_throughput", "l1tex_hit_rate"];
    let mut context = serde_json::Map::new();
    for (n, k) in ctx_names.iter().zip(I_CONTEXT..I_CONTEXT + N_CONTEXT) {
        context.insert((*n).into(), nsight_json(&v[k], &cells[k], is_pass));
    }
    context.insert(
        "note".into(),
        json!("RT cores fetch BVH nodes and triangles through L1TEX: a low L1TEX hit rate with ray work points at BVH fetch traffic. These are the whole SM's numbers over the scope (all work, not only ray tracing)."),
    );

    // verdict
    let any_rt = [I_CORE, I_API, I_HW].iter().any(|&k| v[k].lane.is_some());
    let vin = VerdictIn {
        any_rt_metric: any_rt,
        pending: [I_CORE, I_API, I_HW].iter().any(|&k| pending_of(&cells[k]) > 0) || stall_pending,
        core: level(&cells[I_CORE], is_pass),
        api: api_total,
        hw: hw_total,
        lsb_share: shares[0],
        mio_share: shares[1],
        recast,
        pass: is_pass,
    };
    let (kind, text) = verdict(&vin);
    let gpu_ns: f64 = r.inst.iter().map(|x| x.1).sum();
    let mut scope_json = match (scope, &pass) {
        (store::MemoryScope::Pass { frames, .. }, Some((key, label))) => json!({
            "kind": "pass", "pass_key": key, "pass_label": label,
            "frame_start": frames.map(|f| f.0), "frame_end": frames.map(|f| f.1),
            "instances": r.inst.len(), "frames": r.inst.iter().filter_map(|x| x.0).collect::<Vec<_>>().len(),
            "gpu_time_us": us(gpu_ns),
        }),
        (store::MemoryScope::Range { t0, t1 }, _) => json!({"kind": "range", "t0_ns": ns(t0), "t1_ns": ns(t1), "span_us": us(t1 - t0)}),
        _ => json!({}),
    };
    scope_json["pending"] = json!(r.pending);
    if !r.pending_metrics.is_empty() {
        scope_json["pending_metrics"] = json!(r.pending_metrics);
    }
    if is_pass && r.inst.is_empty() {
        scope_json["note"] = json!("the pass has no instance in this frame range");
    }
    let missing: Vec<&str> = v.iter().filter(|i| i.lane.is_none() && !i.metric.is_empty()).map(|i| i.metric.as_str()).collect();
    let mut out = json!({
        "trace": id,
        "scope": scope_json,
        "verdict_kind": kind,
        "verdict": text,
        "rays": {"api": api_json, "hw": hw_json, "recast_ratio": recast_json},
        "rt_core": core_json,
        "rt_core_stalls": stalls_out,
        "rt_shader_warps": warps_out,
        "context": context,
        "thresholds": {
            "provisional": "not yet checked against a real ray tracing capture",
            "rt_core_bound_pct": RT_CORE_BOUND_PCT, "rt_core_not_busy_pct": RT_CORE_NOT_BUSY_PCT,
            "rt_latency_share_pct": RT_LATENCY_SHARE_PCT, "rt_queue_share_pct": RT_QUEUE_SHARE_PCT,
            "recast_heavy_ratio": RT_RECAST_HEAVY_RATIO, "light_core_pct": RT_LIGHT_CORE_PCT, "light_stall_share_pct": RT_LIGHT_STALL_SHARE_PCT,
        },
        "how_to_read": "Every value under a metric name is Nsight's: per_frame = median / p10 / p90 / min / max / n across the frames of \
            Nsight's value of the pass's action in each frame (pass scope), value = Nsight's value over the range (range scope). Objects \
            with a `derived` field are computed from Nsight values (the field says how). API rays = TraceRay / RayQuery calls (no \
            recasts), HW rays = initial + recast rays; recast_ratio 1.0 = no recasts. RT core busy = % of RT core peak cycles with an \
            intersect or traversal op. Stall cycles as atomics_analysis / range_stall_cycles; pct_of_stall_cycles = share of the 18 \
            stall states but Selected. verdict: none / light / rt_core_bound / rt_queue_bound / rt_latency_bound / recast_heavy / \
            moderate (checked in that order; thresholds above, provisional), pending while inputs are being fetched. \
            scope.pending > 0 = Nsight values still to fetch (null until stored, never estimated).",
    });
    if !missing.is_empty() {
        out["missing_metrics"] = json!(missing);
    }
    if let Some(f) = fetch {
        out["nsight_fetch"] = f;
    }
    round_floats(&mut out);
    Ok(out)
}

/// Without a scope: the passes casting rays (Nsight's API / HW rays per frame), most rays per frame first.
fn list_passes(ctx: &Ctx<'_>, st: &store::Store, id: TraceId, frames: Option<(u32, u32)>, ins: &Inputs, limit: Option<u32>) -> ToolResult<Value> {
    let slots: Vec<usize> = [I_API, I_HW, I_CORE].into_iter().filter(|&k| ins.v[k].lane.is_some()).collect();
    let lanes: Vec<LaneSpec> = slots.iter().filter_map(|&k| ins.v[k].lane).collect();
    if !slots.iter().any(|&k| k == I_API || k == I_HW) {
        return Ok(json!({"trace": id, "passes_with_rays": 0, "passes": [], "verdict_kind": "no_data",
                         "note": "no API / HW Rays Cast metric in this trace's catalog"}));
    }
    let sums = vec![true; lanes.len()];
    let pending_of_rows = |rows: &[store::MetricPassStats]| -> u64 { rows.iter().flat_map(|r| r.pending.iter()).map(|&n| u64::from(n)).sum() };
    let mut rows = st.metric_pass_stats(id, frames, &lanes, &sums).map_err(store_err)?;
    let pending = pending_of_rows(&rows);
    let fetch = if pending > 0 {
        let passes: Vec<u32> = rows.iter().filter(|r| r.pending.iter().any(|&n| n > 0)).map(|r| r.pass_key).collect();
        let req = model::ExactRequest {
            frame_start: frames.map(|f| f.0),
            frame_end: frames.map(|f| f.1),
            window_start_ns: None,
            window_end_ns: None,
            groups: vec![model::ExactGroup { passes, lanes: lanes.clone(), ranges: Vec::new(), tier: 0 }],
        };
        let f = crate::exact::ensure(ctx, id, req, pending);
        if f.as_ref().is_some_and(|v| v["fetched"] == true) {
            rows = st.metric_pass_stats(id, frames, &lanes, &sums).map_err(store_err)?;
        }
        f
    } else {
        None
    };
    let labels: std::collections::HashMap<u32, String> = st.trace_detail(id).map_err(store_err)?.passes.into_iter().map(|p| (p.key, p.label)).collect();
    let col = |k: usize| slots.iter().position(|&s| s == k);
    let stat = |r: &store::MetricPassStats, k: usize| col(k).and_then(|c| r.values.get(c).cloned().flatten());
    let still_pending = rows.iter().filter(|r| r.pending.iter().any(|&n| n > 0)).count();
    let mut items: Vec<(f64, Value)> = rows
        .iter()
        .filter_map(|r| {
            let (api, hw, core) = (stat(r, I_API), stat(r, I_HW), stat(r, I_CORE));
            let max = api.as_ref().map_or(0.0, |s| s.max).max(hw.as_ref().map_or(0.0, |s| s.max));
            if max < RT_PASS_MIN_RAYS {
                return None;
            }
            let rays = |s: &Option<model::Stats>| s.as_ref().map(|s| json!({"median": sig(s.median), "max": sig(s.max), "frames": s.n}));
            let key = hw.as_ref().or(api.as_ref()).map_or(0.0, |s| s.median);
            Some((
                key,
                json!({"pass_key": r.pass_key, "label": labels.get(&r.pass_key),
                       "hw_rays_per_frame": rays(&hw), "api_rays_per_frame": rays(&api),
                       "rt_core_busy_pct": core.as_ref().map(|s| json!({"median": sig(s.median), "max": sig(s.max)}))}),
            ))
        })
        .collect();
    items.sort_by(|x, y| y.0.total_cmp(&x.0));
    let total = items.len();
    let limit = limit.unwrap_or(20).clamp(1, 100) as usize;
    let mut out = json!({
        "trace": id,
        "frames": frames.map(|f| json!([f.0, f.1])),
        "passes_with_rays": total,
        "passes": items.into_iter().take(limit).map(|x| x.1).collect::<Vec<_>>(),
        "passes_pending": still_pending,
        "rule": format!("a pass is listed when some frame has >= {RT_PASS_MIN_RAYS} API or HW rays (Nsight's value of its action in that frame); \
                         ranked by the median HW rays per frame (API rays when HW rays are missing). Values: median / max / frames of Nsight's per-frame values. \
                         passes_pending = passes whose values are still to fetch (not ranked)"),
        "next": "raytracing_analysis with pass_key (and a frame range) for the RT core, its stalls, the stage warps and a verdict",
    });
    if let Some(f) = fetch {
        out["nsight_fetch"] = f;
    }
    Ok(out)
}
