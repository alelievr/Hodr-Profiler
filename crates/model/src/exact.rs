//! Nsight-exact values (docs/ALL_METRICS.md "Nsight-exact values", user rule 2026-11-20: every metric value the app
//! shows equals what Nsight displays; no sample-derived estimate of an Nsight value).
//!
//! - Every per-pass, per-frame or per-range metric value comes from Nsight's `get_metric_data query=value` over the
//!   action (`range_selector` `queue_range`) or the time range, fetched on demand by the metric load's workers and
//!   cached in the store (`action_values` with `exact`, `metric_range_values`). Until it is stored a value is
//!   *pending* ("…" in the UI), never replaced by a sample estimate.
//! - The only exception: the PM stall metrics `tpc__warps_issue_stalled_*.avg.per_cycle_elapsed` (sub-metric 0). Their
//!   time-weighted sample mean over an action equals Nsight's value (trace 4: all 3,400 actions × 17 metrics, relative
//!   difference ≤ 1e-8), so they are computed from stored samples, after a per-trace spot check against Nsight
//!   ([`ExactCheck`]); a failed check sends that metric back to Nsight values for the trace.
//! - The documented `get_metric_data` schema takes one `range_selector` (one action or one time range) and one metric
//!   per call: a pass in 100 frames costs 100 calls per metric (≈ 1.0–1.3 ms each, one request at a time per
//!   ngfx-mcp process), so the UI asks for what is on screen first ([`ExactRequest`]).

use serde::{Deserialize, Serialize};

use crate::LaneSpec;

/// Relative difference under which a locally computed stall value equals Nsight's (the samples are stored as f32:
/// ≈ 6e-8 per value; the measured worst case is 1e-8 on f64 inputs).
pub const LOCAL_EXACT_REL_TOLERANCE: f64 = 1e-5;
/// Absolute difference accepted near zero (warps per cycle).
pub const LOCAL_EXACT_ABS_TOLERANCE: f64 = 1e-7;
/// Actions checked per stall metric in the per-trace spot check.
pub const EXACT_CHECK_ACTIONS: usize = 2;

/// A metric whose time-weighted sample mean over a range equals Nsight's value for that range: the PM warp-state
/// (stall) metrics, sub-metric 0 (`tpc__warps_issue_stalled_*.avg.per_cycle_elapsed`). Measured on trace 4: every one
/// of the 17 non-zero stall metrics on every action. "% of peak", ratios, hit rates and frequencies are not.
pub fn is_local_exact_counter(full_id: &str) -> bool {
    let f = full_id.trim();
    f.contains("tpc__warps_issue_stalled_") && f.ends_with(".avg.per_cycle_elapsed")
}

/// Whether a local value equals Nsight's within the tolerances above.
pub fn local_matches(local: f64, nsight: f64) -> bool {
    let d = (local - nsight).abs();
    d <= LOCAL_EXACT_ABS_TOLERANCE || d <= LOCAL_EXACT_REL_TOLERANCE * nsight.abs().max(local.abs())
}

/// Per-trace spot check of a locally computed metric against Nsight (table `exact_checks`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExactCheck {
    pub metric_index: u32,
    /// Action × metric pairs compared.
    pub pairs: u32,
    /// Largest relative difference seen (0 when every pair matched exactly).
    pub max_rel_err: f64,
    /// Every pair within tolerance: the metric is computed from samples on this trace; else from Nsight values.
    pub ok: bool,
    pub checked_ms: i64,
}

/// One block of an exact-value request: these lanes (metric, sub-metric, scale) over the instances of these passes in
/// the request's frame range, and over these time ranges. Blocks come in priority order.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExactGroup {
    #[serde(default)]
    pub passes: Vec<u32>,
    pub lanes: Vec<LaneSpec>,
    /// Time ranges `[t0, t1)` in ns (a selection, a frame range's span).
    #[serde(default)]
    pub ranges: Vec<(f64, f64)>,
    /// [`ExactTier`] of the block: 0 = what the selection shows, 1 = what else is on screen, 2 = the rest.
    #[serde(default)]
    pub tier: u8,
}

/// What the UI shows and lacks Nsight values for (`request_exact_values`). The newest request replaces the queued
/// work of the previous one (a selection change deprioritises the old selection's values).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExactRequest {
    pub frame_start: Option<u32>,
    pub frame_end: Option<u32>,
    /// Precise time selection `[windowStartNs, windowEndNs)`: the groups' passes are planned over their instances in
    /// the frame range that overlap it (the UI's drag / marker selection). Both unset = no time filter.
    #[serde(default)]
    pub window_start_ns: Option<f64>,
    #[serde(default)]
    pub window_end_ns: Option<f64>,
    pub groups: Vec<ExactGroup>,
}

impl ExactRequest {
    pub fn frames(&self) -> Option<(u32, u32)> {
        match (self.frame_start, self.frame_end) {
            (None, None) => None,
            (a, b) => Some((a.unwrap_or(0), b.unwrap_or(u32::MAX))),
        }
    }

    /// The time window when both ends are set, finite and `end > start`.
    pub fn window(&self) -> Option<(f64, f64)> {
        match (self.window_start_ns, self.window_end_ns) {
            (Some(a), Some(b)) if a.is_finite() && b.is_finite() && b > a => Some((a, b)),
            _ => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.groups.iter().all(|g| g.lanes.is_empty() || (g.passes.is_empty() && g.ranges.is_empty()))
    }
}

/// Where a shown value comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ValueSource {
    /// Nsight's `value` over the action or range (stored).
    Nsight,
    /// A PM stall metric's time-weighted sample mean (equal to Nsight's, spot-checked per trace).
    LocalStall,
}

/// A lane's value over one action from its exact source: Nsight's value (`None` = Nsight has none there) turned into
/// the lane's unit. Stall / pipe lanes add up cycles: `value × rate × duration` (stall: warps per SM per cycle ×
/// clock × SMs; pipe: % of peak / 100 × clock × SMs), duration in ns, rate per µs.
pub fn lane_action_value(lane: &LaneSpec, value: f64, duration_ns: f64, rate: f64) -> f64 {
    match lane.scale {
        crate::LaneScale::None => value,
        crate::LaneScale::Stall => value * rate * duration_ns / 1000.0,
        crate::LaneScale::Pipe => value / 100.0 * rate * duration_ns / 1000.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_exact_counters_are_the_stall_states() {
        assert!(is_local_exact_counter("GPUTrace.PCSampler.tpc__warps_issue_stalled_long_scoreboard_pipe_l1tex.avg.per_cycle_elapsed"));
        assert!(is_local_exact_counter("tpc__warps_issue_stalled_barrier.avg.per_cycle_elapsed"));
        // its "Occupancy %" sub-metric, % of peak, hit rates, clocks: Nsight values
        assert!(!is_local_exact_counter("GPUTrace.PCSampler.tpc__warps_issue_stalled_long_scoreboard_pipe_l1tex.avg.pct_of_peak_sustained_elapsed"));
        assert!(!is_local_exact_counter("GPUTrace.sm__throughput.avg.pct_of_peak_sustained_elapsed"));
        assert!(!is_local_exact_counter("Top_Level_Triage.l1tex__t_sector_hit_rate.pct"));
        assert!(!is_local_exact_counter("gpc__cycles_elapsed.avg.per_second"));
    }

    #[test]
    fn match_tolerances() {
        assert!(local_matches(1.0, 1.0 + 1e-7));
        assert!(local_matches(0.0, 5e-8));
        assert!(!local_matches(36.16, 35.90));
        assert!(!local_matches(1.0, 1.001));
    }

    #[test]
    fn lane_units() {
        let l = |scale| LaneSpec { metric_index: 1, sub_index: 0, scale };
        assert_eq!(lane_action_value(&l(crate::LaneScale::None), 3.5, 1000.0, 2.0), 3.5);
        // 2 warps per SM-cycle over 1 µs at 2,000 cycles/µs × 170 SMs → 680,000 stall cycles
        assert!((lane_action_value(&l(crate::LaneScale::Stall), 2.0, 1000.0, 340_000.0) - 680_000.0).abs() < 1e-6);
        assert!((lane_action_value(&l(crate::LaneScale::Pipe), 50.0, 2000.0, 340_000.0) - 340_000.0).abs() < 1e-6);
        let r = ExactRequest { frame_start: Some(3), frame_end: None, groups: vec![], ..Default::default() };
        assert_eq!(r.frames(), Some((3, u32::MAX)));
        assert!(r.is_empty());
        assert_eq!(r.window(), None);
    }

    #[test]
    fn request_window() {
        let w = |a, b| ExactRequest { window_start_ns: a, window_end_ns: b, ..Default::default() };
        assert_eq!(w(Some(10.0), Some(25.5)).window(), Some((10.0, 25.5)));
        assert_eq!(w(Some(10.0), None).window(), None);
        assert_eq!(w(Some(10.0), Some(10.0)).window(), None);
        assert_eq!(w(Some(f64::NAN), Some(10.0)).window(), None);
        // older clients send no window fields
        let r: ExactRequest = serde_json::from_str(r#"{"frameStart":1,"frameEnd":2,"groups":[]}"#).unwrap();
        assert_eq!((r.frames(), r.window()), (Some((1, 2)), None));
        let r: ExactRequest = serde_json::from_str(r#"{"frameStart":null,"frameEnd":null,"windowStartNs":5,"windowEndNs":9,"groups":[]}"#).unwrap();
        assert_eq!(r.window(), Some((5.0, 9.0)));
    }
}
