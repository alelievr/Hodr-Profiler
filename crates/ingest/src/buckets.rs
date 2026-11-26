//! Per-bucket aggregates and per-action values for the metric views (docs/ALL_METRICS.md "Bucket aggregates"):
//! the fetch layer the metric load's workers run besides the sample pages.
//!
//! - A zoomed-out view draws Nsight's exact `value` of each lane's sub-metric over the buckets of a power-of-two
//!   level (`model::BucketGrid`): ≈ 1–1.3 ms per bucket whatever its length, so 1,024 buckets of a 43k-sample series
//!   cost ≈ 1.2 s against ≈ 9–16 s for its samples. [`plan_view_buckets`] orders a view's buckets: a coarse pass of
//!   every lane (8× fewer buckets) in lane order (the visible lanes first), then the view's level.
//! - Every per-pass / per-frame / per-range value the UI shows is Nsight's exact `value` (docs/ALL_METRICS.md
//!   "Nsight-exact values"): per action (`range_selector` `queue_range`) into `action_values`, or per time range into
//!   `metric_range_values`, fetched by [`fetch_exact`] for the targets of a `model::ExactRequest`.
//! - Per-shader counters (`…shader-<N>…`) are named by the session's shader catalog index, which varies between
//!   ngfx-mcp sessions; the store keeps one reference index per shader (by metric name, which carries the shader's
//!   entry point and module hash), and each worker maps it to its own session's index ([`session_shader_map`]).
//!
//! Everything here is the fetch layer only: the UI reads the store, so a faster source (a future bulk MCP path)
//! replaces these functions without UI changes.

use std::collections::{HashMap, HashSet};

use model::{BucketGrid, Coverage, LaneSpec};
use ngfx_client::McpCall;
use serde_json::{Value, json};
use store::ActionRef;

use crate::{Error, Result, T_DATA, f, s, skippable, u};

/// Targets (actions or time ranges) per exact-value task: ≈ 25–35 ms of `value` calls, so a selected pass's 100
/// instances spread over 4 workers and a new request waits little for the tasks in flight.
pub const ACTION_TASK_ACTIONS: u32 = 25;

/// What one exact `value` call addresses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ExactTarget {
    /// An action (`range_selector` `queue_range`, kind `actions`): stored in `action_values` (exact).
    Action(ActionRef),
    /// A time range `[t0, t1)` in ns (`range_selector` `time_range`): stored in `metric_range_values`.
    Range(f64, f64),
}

impl ExactTarget {
    /// Dedup key: action id, or the range's bounds.
    pub fn key(&self) -> (u8, u64, u64) {
        match self {
            ExactTarget::Action(a) => (0, u64::from(a.id), 0),
            ExactTarget::Range(a, b) => (1, a.to_bits(), b.to_bits()),
        }
    }
}

/// A view's request for bucket aggregates: its lanes in display order (the visible ones first), the visible span
/// and its width in output buckets. The newest request replaces the queued buckets of the previous one.
#[derive(Debug, Clone, PartialEq)]
pub struct BucketRequest {
    pub lanes: Vec<LaneSpec>,
    pub t0: f64,
    pub t1: f64,
    pub want: u32,
}

/// Which pass of a view's buckets a task belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BucketPass {
    /// Every lane at 8× fewer buckets: the whole view shows fast.
    Coarse,
    /// The view's level.
    Fine,
}

/// One planned run of buckets `[b0, b1)` of `(metric, sub)` at `level`; `rank` = the lane's position in the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BucketPlan {
    pub pass: BucketPass,
    pub rank: usize,
    pub metric: u32,
    pub sub: u32,
    pub level: u8,
    pub b0: u32,
    pub b1: u32,
}

/// The bucket runs a view needs, in fetch order: for each lane (deduplicated by sub-metric; computed memory lanes and
/// lanes `skip` says are served otherwise left out) the coarse level over the visible span, then the view's level,
/// only where `have(metric, sub, level)` lacks them, in runs of at most `model::BUCKET_TASK_BUCKETS`. Lanes keep the
/// request order within a pass, so the visible lanes (first in the request) come first.
pub fn plan_view_buckets(grid: &BucketGrid, req: &BucketRequest, have: &dyn Fn(u32, u32, u8) -> Coverage, skip: &dyn Fn(&LaneSpec) -> bool) -> Vec<BucketPlan> {
    let mut out = Vec::new();
    if !grid.is_valid() || !(req.t1 > req.t0) {
        return out;
    }
    let fine = grid.level_for(req.t0, req.t1, req.want);
    let coarse = BucketGrid::coarse_level(fine);
    let mut seen: HashSet<(u32, u32)> = HashSet::new();
    let lanes: Vec<&LaneSpec> = req.lanes.iter().filter(|l| !model::is_mem_lane(l.metric_index) && !skip(l) && seen.insert((l.metric_index, l.sub_index))).collect();
    let passes: &[(BucketPass, u8)] = if coarse < fine { &[(BucketPass::Coarse, coarse), (BucketPass::Fine, fine)] } else { &[(BucketPass::Fine, fine)] };
    for &(pass, level) in passes {
        let (b0, b1) = grid.range(level, req.t0, req.t1);
        for (rank, l) in lanes.iter().enumerate() {
            let cov = have(l.metric_index, l.sub_index, level);
            // a finer level already covering the span serves this one too
            if pass == BucketPass::Coarse && finer_covers(grid, have, l, level, req.t0, req.t1) {
                continue;
            }
            for (a, b) in cov.gaps(b0, b1) {
                let mut x = a;
                while x < b {
                    let e = (x + model::BUCKET_TASK_BUCKETS).min(b);
                    out.push(BucketPlan { pass, rank, metric: l.metric_index, sub: l.sub_index, level, b0: x, b1: e });
                    x = e;
                }
            }
        }
    }
    out
}

/// A level finer than `level` (up to the grid's finest) already covers `[t0, t1)` for this lane.
fn finer_covers(grid: &BucketGrid, have: &dyn Fn(u32, u32, u8) -> Coverage, l: &LaneSpec, level: u8, t0: f64, t1: f64) -> bool {
    (level + 1..=grid.max_level()).any(|lv| {
        let (b0, b1) = grid.range(lv, t0, t1);
        b1 > b0 && have(l.metric_index, l.sub_index, lv).covers(b0, b1)
    })
}

/// Nsight's `value` of `(metric, sub)` over `[s, e)` (`None` beyond the metric coverage, gt_result 5, or for any
/// other skippable tool error).
pub fn range_value(mcp: &mut dyn McpCall, tid: &str, metric: u32, sub: u32, s0: f64, e0: f64) -> Result<Option<f64>> {
    let range = json!({"type": "time_range", "start_ns": s0.max(0.0).floor() as u64, "end_ns": e0.max(s0 + 1.0).ceil() as u64});
    match mcp.call(T_DATA, json!({"trace_id": tid, "query": "value", "metric_index": metric, "sub_metric_index": sub, "range_selector": range})) {
        Ok(p) => Ok(f(&p, "value")),
        Err(e) => {
            let e = Error::from(e);
            if skippable(&e) { Ok(None) } else { Err(e) }
        }
    }
}

/// Fetch buckets `[b0, b1)` of `level`: one `value` call each. `metric` is the session's index (see
/// [`session_shader_map`]). `stop` is polled between calls.
#[allow(clippy::too_many_arguments)]
pub fn fetch_buckets(mcp: &mut dyn McpCall, tid: &str, grid: &BucketGrid, metric: u32, sub: u32, level: u8, b0: u32, b1: u32, stop: &dyn Fn() -> bool) -> Result<Vec<(u32, Option<f64>)>> {
    let mut out = Vec::with_capacity(b1.saturating_sub(b0) as usize);
    for b in b0..b1 {
        if stop() {
            return Err(Error::Cancelled);
        }
        let (s0, e0) = grid.span(level, b);
        out.push((b, range_value(mcp, tid, metric, sub, s0, e0)?));
    }
    Ok(out)
}

/// Nsight's exact value of `(metric, sub)` for each action (`range_selector` `queue_range`): `(action id, value)`,
/// `None` where Nsight has none (beyond the coverage, a ratio's 0/0 is kept as the 0 Nsight returns).
pub fn fetch_action_values(mcp: &mut dyn McpCall, tid: &str, metric: u32, sub: u32, actions: &[ActionRef], stop: &dyn Fn() -> bool) -> Result<Vec<(u32, Option<f64>)>> {
    let mut out = Vec::with_capacity(actions.len());
    for a in actions {
        if stop() {
            return Err(Error::Cancelled);
        }
        let sel = json!({"type": "queue_range", "device_index": a.device_index, "queue_index": a.queue_index, "queue_range_kind": "actions", "queue_range_index": a.queue_range_index});
        let v = match mcp.call(T_DATA, json!({"trace_id": tid, "query": "value", "metric_index": metric, "sub_metric_index": sub, "range_selector": sel})) {
            Ok(p) => f(&p, "value"),
            Err(e) => {
                let e = Error::from(e);
                if !skippable(&e) {
                    return Err(e);
                }
                None
            }
        };
        out.push((a.id, v));
    }
    Ok(out)
}

/// Nsight's exact value of `(metric, sub)` over each target: `(index in targets, value)`, `None` where Nsight has none
/// (beyond the coverage, gt_result 5, or another skippable tool error). `stop` is polled between calls.
pub fn fetch_exact(mcp: &mut dyn McpCall, tid: &str, metric: u32, sub: u32, targets: &[(u32, ExactTarget)], stop: &dyn Fn() -> bool) -> Result<Vec<(u32, Option<f64>)>> {
    let mut out = Vec::with_capacity(targets.len());
    for (i, t) in targets {
        if stop() {
            return Err(Error::Cancelled);
        }
        let v = match t {
            ExactTarget::Action(a) => fetch_action_values(mcp, tid, metric, sub, std::slice::from_ref(a), stop)?.pop().and_then(|x| x.1),
            ExactTarget::Range(a, b) => range_value(mcp, tid, metric, sub, *a, *b)?,
        };
        out.push((*i, v));
    }
    Ok(out)
}

/// A per-shader counter (`…warps_active_shader_node_device-<D>-shader-<N>…`): named by the session's shader index.
pub fn is_per_shader(full_id: &str) -> bool {
    full_id.contains("warps_active_shader_node_device-")
}

/// Per-shader metrics of a catalog (`get_metric_catalog query=metrics` records): name → index, for names that
/// occur once (a name carries the shader's entry point and module hash, e.g. `gather_far_0xfaa5e3917b3fc3e4`).
pub fn per_shader_names(catalog: &[Value]) -> HashMap<String, u32> {
    let mut seen: HashMap<String, Option<u32>> = HashMap::new();
    for r in catalog {
        let base = r.get("sub_metrics").and_then(Value::as_array).and_then(|a| a.first()).and_then(|x| s(x, "full_id")).unwrap_or("");
        if !is_per_shader(base) {
            continue;
        }
        let (Some(i), Some(n)) = (u(r, "metric_index").and_then(|x| u32::try_from(x).ok()), s(r, "name")) else { continue };
        seen.entry(n.to_string()).and_modify(|x| *x = None).or_insert(Some(i));
    }
    seen.into_iter().filter_map(|(k, v)| Some((k, v?))).collect()
}

/// A session's index for each reference per-shader metric (`reference`: stored index → name), for the names the
/// session knows once. Metrics missing from the map cannot be fetched by that session.
pub fn session_shader_map(reference: &HashMap<u32, String>, session: &HashMap<String, u32>) -> HashMap<u32, u32> {
    reference.iter().filter_map(|(r, n)| Some((*r, *session.get(n)?))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::LaneScale;

    fn lane(m: u32, sub: u32) -> LaneSpec {
        LaneSpec { metric_index: m, sub_index: sub, scale: LaneScale::None }
    }

    /// Load ordering: the coarse pass of every lane (visible lanes first, in request order) before any fine bucket;
    /// stored buckets, duplicate sub-metrics, computed lanes and skipped lanes are not planned.
    #[test]
    fn view_buckets_coarse_then_fine_visible_first() {
        let g = BucketGrid::new(263_812_288.0, 43_016);
        let req = BucketRequest { lanes: vec![lane(10, 0), lane(7, 2), lane(10, 0), lane(model::MEM_LANE_BASE, 0), lane(5, 0), lane(9, 0)], t0: 0.0, t1: g.end_ns, want: 3_000 };
        // lane 7.2 has its coarse level stored; lane 9 is served by samples
        let have = |m: u32, _s: u32, l: u8| if m == 7 && l == 7 { Coverage::full(128) } else { Coverage::default() };
        let skip = |l: &LaneSpec| l.metric_index == 9;
        let p = plan_view_buckets(&g, &req, &have, &skip);
        assert!(p.iter().all(|x| x.metric != 9 && x.metric != model::MEM_LANE_BASE));
        let coarse: Vec<&BucketPlan> = p.iter().filter(|x| x.pass == BucketPass::Coarse).collect();
        let fine: Vec<&BucketPlan> = p.iter().filter(|x| x.pass == BucketPass::Fine).collect();
        // coarse = level 7 (128 buckets) of 10.0 and 5.0, in 2 runs of 64 each
        assert_eq!(coarse.len(), 4);
        assert!(coarse.iter().all(|x| x.level == 7 && x.b1 - x.b0 == 64));
        assert_eq!(coarse.iter().map(|x| x.metric).collect::<Vec<_>>(), vec![10, 10, 5, 5]);
        // fine = level 10 (1,024 buckets) of the three lanes, 16 runs each, in request order
        assert_eq!(fine.len(), 48);
        assert!(fine.iter().all(|x| x.level == 10));
        assert_eq!(fine[0].metric, 10);
        assert_eq!(fine[16].metric, 7);
        assert_eq!(fine[32].metric, 5);
        // every coarse run before every fine run
        let first_fine = p.iter().position(|x| x.pass == BucketPass::Fine).unwrap();
        assert!(p[..first_fine].iter().all(|x| x.pass == BucketPass::Coarse));
        // ranks follow the request (duplicates removed): 10 → 0, 7.2 → 1, 5 → 2
        assert_eq!(fine[32].rank, 2);
        // a finer level stored over the span skips the coarse pass; the fine pass plans only the gaps
        let have2 = |m: u32, _s: u32, l: u8| if m == 10 && l == 10 { Coverage(vec![(0, 1000)]) } else { Coverage::default() };
        let p2 = plan_view_buckets(&g, &BucketRequest { lanes: vec![lane(10, 0)], ..req.clone() }, &have2, &|_| false);
        let sum = |p: &[BucketPlan], pass| p.iter().filter(|x| x.pass == pass).map(|x| x.b1 - x.b0).sum::<u32>();
        assert_eq!(sum(&p2, BucketPass::Coarse), 128, "level 10 does not cover the span yet: the coarse pass stays");
        assert_eq!(sum(&p2, BucketPass::Fine), 24, "only the gap [1000, 1024)");
        let have3 = |m: u32, _s: u32, l: u8| if m == 10 && l == 10 { Coverage::full(1024) } else { Coverage::default() };
        let p3 = plan_view_buckets(&g, &BucketRequest { lanes: vec![lane(10, 0)], ..req.clone() }, &have3, &|_| false);
        assert!(p3.is_empty(), "everything stored: nothing planned ({p3:?})");
    }

    #[test]
    fn zoomed_view_plans_only_its_span() {
        let g = BucketGrid::new(263_812_288.0, 43_016);
        let req = BucketRequest { lanes: vec![lane(10, 0)], t0: 100e6, t1: 150e6, want: 3_000 };
        let p = plan_view_buckets(&g, &req, &|_, _, _| Coverage::default(), &|_| false);
        // level 12 (64.4 µs) over 50 ms: ≈ 777 buckets; coarse level 9 (515 µs): ≈ 98
        let fine: u32 = p.iter().filter(|x| x.pass == BucketPass::Fine).map(|x| x.b1 - x.b0).sum();
        let coarse: u32 = p.iter().filter(|x| x.pass == BucketPass::Coarse).map(|x| x.b1 - x.b0).sum();
        assert!((770..=780).contains(&fine), "{fine}");
        assert!((96..=100).contains(&coarse), "{coarse}");
        assert!(p.iter().all(|x| {
            let (s0, _) = g.span(x.level, x.b0);
            let (_, e0) = g.span(x.level, x.b1 - 1);
            e0 > 100e6 && s0 < 150e6
        }));
    }

    #[test]
    fn shader_maps_by_name() {
        let cat = |pairs: &[(u32, &str)]| -> Vec<Value> {
            pairs
                .iter()
                .map(|(i, n)| json!({"metric_index": i, "name": n, "sub_metrics": [{"full_id": format!("GPUTrace.PCSampler.tpc__warps_active_shader_node_device-0-shader-{i}.avg.per_cycle_elapsed")}]}))
                .chain(std::iter::once(json!({"metric_index": 10, "name": "SM Throughput", "sub_metrics": [{"full_id": "sm__throughput.avg.pct_of_peak_sustained_elapsed"}]})))
                .collect()
        };
        // the reference session: 355 = vert_2, 356 = frag_1; another session swaps them
        let reference: HashMap<u32, String> = [(355, "vert_0xaa".to_string()), (356, "frag_0xbb".to_string())].into_iter().collect();
        let other = per_shader_names(&cat(&[(355, "frag_0xbb"), (356, "vert_0xaa"), (357, "dup"), (358, "dup")]));
        assert!(!other.contains_key("dup") && !other.contains_key("SM Throughput"));
        let m = session_shader_map(&reference, &other);
        assert_eq!((m[&355], m[&356]), (356, 355));
    }
}
