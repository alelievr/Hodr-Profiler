//! Ray tracing: the "Ray tracing" layout view, curated from the Top-Level Triage counters (Blackwell) about RT cores:
//! - RT core throughput (`rtcore__cycles_executed`, cycles where an intersect or traversal op executed);
//! - rays: API rays (`rtcore__rays_cast_api_realtime`, TraceRay / RayQuery calls, no recasts) and HW rays
//!   (`rtcore__rays`, initial + recast rays). HW rays well above API rays mean the traversal recasts a lot;
//! - warps of the ray tracing shader stages (PC sampler): ray generation, closest hit, any hit, miss, intersection,
//!   callable, and the driver's internal ray tracing warps. Inline ray queries run in their caller's stage (compute,
//!   pixel …), so they show in the rays and RT core lanes but not here;
//! - the two RT core warp stalls: Long Scoreboard (waiting for an RT core result) and MIO Throttle (RT core queue full);
//! - context: SM and L1TEX throughput and the L1TEX hit rate (the RT cores fetch BVH nodes through L1TEX).
//!
//! Metrics stay in their home group of another view too. Every value is Nsight's (no derived lanes).

use crate::atomics::{curated_view_groups, AtomGroup};
use crate::{CatalogMetric, LaneScale, MetricSub, StallScale, ViewGroup};

const N: LaneScale = LaneScale::None;

/// The curated groups of the Ray tracing view (same shape as the Atomics view's).
pub const RAYTRACING_VIEW: &[AtomGroup] = &[
    ("rt_core", "RT cores (% of peak cycles with an intersect or traversal op)", N, &[], &["RTCORE Throughput"], 1, Some("% of RT core peak")),
    ("rt_rays", "Rays cast: API (TraceRay / RayQuery) and HW (incl. recasts)", N, &[], &["API Rays Cast", "HW Rays Cast"], 2, None),
    (
        "rt_warps",
        "Ray tracing shader warps (PC sampler)",
        N,
        &[],
        &[
            "Ray Generation Shader Warps",
            "Closest Hit Shader Warps",
            "Any Hit Shader Warps",
            "Miss Shader Warps",
            "Intersection Shader Warps",
            "Callable Shader Warps",
            "Ray Tracing Internal Warps",
        ],
        0,
        None,
    ),
    ("rt_stalls", "RT core stalls (cycles)", LaneScale::Stall, &[], &["Stalled on Long Scoreboard (RTCore)", "Stalled on MIO Throttle (RTCore)"], 2, None),
    ("rt_context", "Context: SM and L1TEX (BVH fetches go through L1TEX)", N, &[], &["SM Throughput", "L1TEX Throughput", "L1TEX Hit-Rate"], 0, None),
];

/// Groups of the Ray tracing view drawn stacked.
const STACKED: &[&str] = &["rt_warps"];

/// Is this metric in the Ray tracing view (MCP `metric_catalog view=raytracing`)?
pub fn in_raytracing_view(name: &str) -> bool {
    RAYTRACING_VIEW.iter().any(|g| g.4.contains(&name))
}

/// The Ray tracing view's groups (curated by metric name; names missing from the catalog are skipped).
pub fn raytracing_view_groups(catalog: &[CatalogMetric], stall: &StallScale, typical: &dyn Fn(&CatalogMetric, &MetricSub) -> Option<f64>) -> Vec<ViewGroup> {
    curated_view_groups(RAYTRACING_VIEW, STACKED, catalog, stall, typical)
}
