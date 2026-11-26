//! Atomics (docs/GPU_IDLE_AND_ATOMICS.md): the "Atomics" layout view and the atomics analysis of a pass or a time
//! range (Breakdown tab, MCP `atomics_analysis`), from the stored all-metrics series.
//!
//! Top-Level Triage counters (Blackwell) about atomics:
//! - global / surface atomics and reductions sent from L1TEX to L2 (`l1tex__m_l1tex2xbar_write_sectors_mem_*_op_atom_or_red`);
//! - the L2 atomic unit's input busy share (`lts__d_atomic_input_cycles_active`, `syslts__…`);
//! - the L2 sector hit rate of L1TEX atomics;
//! - shared-memory atomics (ATOMS): bytes requested, data-stage wavefront bytes ("imputed"), the overhead between the
//!   two, bank conflicts per request and their wavefront bytes;
//! - related warp stalls: LG Throttle (L1 global request queue), MIO Throttle (shared atomics go through MIO), Long
//!   Scoreboard (waiting for an atomic's return value), Membar (fences around atomics).

use serde::{Deserialize, Serialize};

use crate::{CatalogMetric, LaneScale, MemScope, MemStall, MetricSub, StallScale, ViewGroup, ViewLane};

// ------------------------------------------------------------------------------------------------
// View
// ------------------------------------------------------------------------------------------------

const GBS: &[&str] = &["GB/s"];

/// A curated group of the Atomics view: `(id, label, scale, preferred sub-metric names, metric names, pass-table
/// columns, unit override)`. Metrics also stay in their home group of another view.
pub type AtomGroup = (&'static str, &'static str, LaneScale, &'static [&'static str], &'static [&'static str], usize, Option<&'static str>);

pub const ATOMICS_VIEW: &[AtomGroup] = &[
    ("at_traffic", "Global / surface atomics, L1TEX → L2", LaneScale::None, GBS, &["L1TEX Global Atomic Bytes", "L1TEX Surface Atomic Bytes"], 2, None),
    (
        "at_l2",
        "L2 atomic unit (% of L2 cycles its input is busy)",
        LaneScale::None,
        &[],
        &["VidL2 Atomic Stage Active", "SysL2 Atomic Stage Active"],
        1,
        Some("% of L2 cycles busy"),
    ),
    (
        "at_shared",
        "Shared-memory atomics (requested, data-stage, overhead)",
        LaneScale::None,
        GBS,
        &["SM Shared Atomic Bandwidth", "SM Shared Atomic Imputed Bandwidth", "SM Shared Atomic Imputed Bandwidth Overhead"],
        1,
        None,
    ),
    (
        "at_conflicts",
        "Shared atomic bank conflicts",
        LaneScale::None,
        GBS,
        &["SM Shared Bank Conflict Ratio for Atomics", "SM Shared Bank Conflict Atomic Imputed Bandwidth"],
        1,
        None,
    ),
    (
        "at_hit",
        "L2 hit rate of L1TEX atomics",
        LaneScale::None,
        &[],
        &["VidL2 Sector Hit-Rate from L1TEX Atomics", "SysL2 Sector Hit-Rate from L1TEX Atomics"],
        1,
        Some("% of atomic L2 lookups that hit"),
    ),
    (
        "at_stalls",
        "Related stalls (cycles)",
        LaneScale::Stall,
        &[],
        &["Stalled on LG Throttle", "Stalled on MIO Throttle", "Stalled on Long Scoreboard", "Stalled on Membar"],
        0,
        None,
    ),
];

/// Is this metric in the Atomics view (MCP `metric_catalog view=atomics`)?
pub fn in_atomics_view(name: &str) -> bool {
    ATOMICS_VIEW.iter().any(|g| g.4.contains(&name))
}

/// The Atomics view's groups (curated by metric name; names missing from the catalog are skipped).
pub fn atomics_view_groups(catalog: &[CatalogMetric], stall: &StallScale, typical: &dyn Fn(&CatalogMetric, &MetricSub) -> Option<f64>) -> Vec<ViewGroup> {
    curated_view_groups(ATOMICS_VIEW, &[], catalog, stall, typical)
}

/// The groups of a curated view (Atomics, Ray tracing): lanes by metric name, names missing from the catalog are
/// skipped, groups without lanes are left out. `stacked`: ids of the groups drawn stacked.
pub fn curated_view_groups(
    table: &[AtomGroup],
    stacked: &[&str],
    catalog: &[CatalogMetric],
    stall: &StallScale,
    typical: &dyn Fn(&CatalogMetric, &MetricSub) -> Option<f64>,
) -> Vec<ViewGroup> {
    let mut groups = Vec::new();
    for &(id, label, scale, prefer, names, stats, unit) in table {
        let lanes: Vec<ViewLane> = names
            .iter()
            .filter_map(|n| catalog.iter().find(|m| m.name == *n))
            .filter_map(|m| crate::allmetrics::view_lane(m, prefer, scale, stall, typical))
            .map(|mut l| {
                if let Some(u) = unit.filter(|_| l.unit.starts_with('%')) {
                    l.unit = u.into();
                    l.pass_unit = u.into();
                }
                l
            })
            .collect();
        if lanes.is_empty() {
            continue;
        }
        let stats = (0..lanes.len().min(stats) as u32).collect();
        groups.push(ViewGroup { id: id.into(), label: label.into(), stacked: stacked.contains(&id), lanes, stats });
    }
    groups
}

// ------------------------------------------------------------------------------------------------
// Analysis inputs
// ------------------------------------------------------------------------------------------------

/// One input series: a catalog metric and the sub-metric to read ("" = the base).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomInputDef {
    pub metric: &'static str,
    pub sub: &'static str,
}

const fn ai(metric: &'static str, sub: &'static str) -> AtomInputDef {
    AtomInputDef { metric, sub }
}

/// Slots of [`ATOM_INPUTS`].
pub mod aslot {
    pub const GPC_MHZ: usize = 0;
    pub const GLOBAL_BYTES: usize = 1;
    pub const SURFACE_BYTES: usize = 2;
    pub const GLOBAL_PCT: usize = 3;
    pub const SURFACE_PCT: usize = 4;
    pub const VIDL2_ACTIVE: usize = 5;
    pub const SYSL2_ACTIVE: usize = 6;
    pub const VIDL2_HIT: usize = 7;
    pub const SYSL2_HIT: usize = 8;
    pub const SHARED_BYTES: usize = 9;
    pub const SHARED_IMPUTED_BYTES: usize = 10;
    pub const SHARED_OVERHEAD_BYTES: usize = 11;
    pub const SHARED_IMPUTED_PCT: usize = 12;
    pub const SHARED_CONFLICT_BYTES: usize = 13;
    pub const SHARED_CONFLICT_RATIO: usize = 14;
    pub const ST_LG: usize = 15;
    pub const ST_MIO: usize = 16;
    pub const ST_LONGSB: usize = 17;
    pub const ST_MEMBAR: usize = 18;
    pub const COUNT: usize = 19;
}

/// The series the analysis reads, by slot.
pub const ATOM_INPUTS: [AtomInputDef; aslot::COUNT] = [
    ai("GPC Frequency", ""),
    ai("L1TEX Global Atomic Bytes", "Bytes"),
    ai("L1TEX Surface Atomic Bytes", "Bytes"),
    ai("L1TEX Global Atomic Bytes", ""),
    ai("L1TEX Surface Atomic Bytes", ""),
    ai("VidL2 Atomic Stage Active", ""),
    ai("SysL2 Atomic Stage Active", ""),
    ai("VidL2 Sector Hit-Rate from L1TEX Atomics", ""),
    ai("SysL2 Sector Hit-Rate from L1TEX Atomics", ""),
    ai("SM Shared Atomic Bandwidth", "Bytes"),
    ai("SM Shared Atomic Imputed Bandwidth", "Bytes"),
    ai("SM Shared Atomic Imputed Bandwidth Overhead", "Bytes"),
    ai("SM Shared Atomic Imputed Bandwidth", ""),
    ai("SM Shared Bank Conflict Atomic Imputed Bandwidth", "Bytes"),
    ai("SM Shared Bank Conflict Ratio for Atomics", ""),
    ai("Stalled on LG Throttle", ""),
    ai("Stalled on MIO Throttle", ""),
    ai("Stalled on Long Scoreboard", ""),
    ai("Stalled on Membar", ""),
];

/// The per-sample series of a scope: as [`crate::MemInput`] (samples with their overlap, one column per slot of
/// [`ATOM_INPUTS`], counts per sample for "Bytes" sub-metrics; NaN = not stored; empty = not in the catalog).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AtomInput {
    pub samples: Vec<(f64, f64, f64)>,
    pub cols: Vec<Vec<f64>>,
    pub stored_ns: f64,
}

impl AtomInput {
    #[inline]
    pub fn v(&self, s: usize, k: usize) -> f64 {
        self.cols.get(s).and_then(|c| c.get(k)).copied().unwrap_or(f64::NAN)
    }

    pub fn has(&self, s: usize) -> bool {
        self.cols.get(s).is_some_and(|c| !c.is_empty())
    }

    #[inline]
    fn frac(&self, k: usize) -> f64 {
        let (s, e, ov) = self.samples[k];
        if e > s { (ov / (e - s)).clamp(0.0, 1.0) } else { 0.0 }
    }
}

// ------------------------------------------------------------------------------------------------
// Results
// ------------------------------------------------------------------------------------------------

/// The L2 atomic unit counts as active in a sample at or above this % of its cycles.
pub const ATOM_ACTIVE_PCT: f64 = 5.0;
/// "Saturated while active": the busy share while active (or its p90, for bursts) at or above this %.
pub const ATOM_SATURATED_PCT: f64 = 85.0;
/// Shared atomic bank conflicts per request: "with conflicts" above the first, "conflict-heavy" above the second.
pub const ATOM_CONFLICT_WARN: f64 = 0.25;
pub const ATOM_CONFLICT_HEAVY: f64 = 1.0;
/// Global and surface atomic bytes within this fraction of each other = one traffic counted by both counters.
pub const ATOM_SAME_COUNTER_TOL: f64 = 0.05;
/// "Atomics light": the L2 atomic unit busy less than this % of the scope's L2 cycles, and the shared atomics'
/// data-stage use below it too.
pub const ATOM_LIGHT_PCT: f64 = 5.0;

/// Atomic traffic of one memory space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AtomTraffic {
    /// `global`, `surface`, `shared`.
    pub id: String,
    pub label: String,
    /// Bytes over the scope (global / surface: sent from L1TEX to L2; shared: requested by ATOMS).
    pub bytes: f64,
    /// Share of all atomic bytes of the scope, %.
    pub share_pct: f64,
    /// Average rate over the scope, GB/s.
    pub gbps: f64,
    /// Share of the scope's time with this traffic (samples with bytes > 0), %.
    pub active_pct: f64,
}

/// The L2 atomic unit (VidL2 / SysL2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AtomUnit {
    /// `vidl2`, `sysl2`.
    pub id: String,
    pub label: String,
    /// Share of the scope's L2 cycles with the unit's input busy (time-weighted mean of the counter), %.
    pub busy_pct: Option<f64>,
    /// Share of the scope's time in samples where it is ≥ [`ATOM_ACTIVE_PCT`], %.
    pub active_pct: f64,
    /// Its busy share while active (mean, p90), %: "when used, is it saturated?".
    pub while_active_pct: Option<f64>,
    pub p90_while_active_pct: Option<f64>,
    /// `saturated` (≥ 85% while active), `bursts` (p90 ≥ 85%), `busy` (40–85%), `light` (< 40%), `idle` (never
    /// active), `no_data`.
    pub verdict: String,
}

/// Shared-memory atomics (ATOMS).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AtomShared {
    /// Bytes the atomics requested.
    pub requested_bytes: f64,
    /// Data-stage wavefront bytes they used ("imputed bandwidth").
    pub data_stage_bytes: f64,
    /// Data-stage bytes beyond the requested ones (imputed − requested).
    pub overhead_bytes: f64,
    /// Overhead share of the data-stage bytes, %.
    pub overhead_pct: Option<f64>,
    /// Data-stage bytes of bank-conflict replays.
    pub conflict_bytes: f64,
    /// Bank-conflict replays' share of the data-stage bytes, %.
    pub conflict_share_pct: Option<f64>,
    /// Bank conflicts per shared atomic request (weighted by the requested bytes).
    pub conflicts_per_request: Option<f64>,
    /// The shared data stage's peak used by atomics: mean over the scope and while atomics run, %.
    pub data_stage_pct: Option<f64>,
    pub data_stage_while_active_pct: Option<f64>,
}

/// The atomics analysis of a pass or a time range (`get_atomics_analysis`, MCP `atomics_analysis`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AtomicsAnalysis {
    pub scope: MemScope,
    /// False when the scope has no atomic traffic (the Breakdown section is hidden).
    pub has_traffic: bool,
    /// Non-zero spaces only (the zero rule), largest first.
    pub traffic: Vec<AtomTraffic>,
    pub total_bytes: f64,
    /// The global counter read the surface atomics' bytes too (both within 5%): `total_bytes` counts them once.
    #[serde(default)]
    pub global_includes_surface: bool,
    /// L2 atomic units with data (a unit whose busy share reads 0 is left out).
    pub l2: Vec<AtomUnit>,
    pub shared: Option<AtomShared>,
    /// L2 sector hit rate of L1TEX atomics, % (weighted by the global + surface atomic bytes).
    pub vidl2_hit_pct: Option<f64>,
    pub sysl2_hit_pct: Option<f64>,
    /// LG Throttle, MIO Throttle, Long Scoreboard and Membar warp-cycles (stall-cycle model), non-zero only.
    pub stalls: Vec<MemStall>,
    /// `none`, `light`, `l2_saturated`, `l2_bursts`, `shared_conflicts`, `moderate`.
    pub verdict_kind: String,
    pub verdict: String,
    pub notes: Vec<String>,
}

/// Does a value display as 0 (bytes < 0.5, cycles < 0.5, a % < 0.05)? Such lines are left out (the zero rule).
pub fn atom_zero(x: f64, unit: &str) -> bool {
    !x.is_finite() || x.abs() < if unit == "%" { 0.05 } else { 0.5 }
}

fn fmt_bytes(b: f64) -> String {
    let a = b.abs();
    if a >= 1e9 {
        format!("{:.2} GB", b / 1e9)
    } else if a >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else if a >= 1e3 {
        format!("{:.1} kB", b / 1e3)
    } else {
        format!("{b:.0} B")
    }
}

fn pct1(x: f64) -> String {
    if x >= 10.0 { format!("{x:.0}%") } else { format!("{x:.1}%") }
}

/// Time-weighted quantile of `(value, weight)`.
fn wq(mut v: Vec<(f64, f64)>, q: f64) -> Option<f64> {
    v.retain(|x| x.0.is_finite() && x.1 > 0.0);
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total: f64 = v.iter().map(|x| x.1).sum();
    let mut acc = 0.0;
    for (x, w) in &v {
        acc += w;
        if acc >= q * total {
            return Some(*x);
        }
    }
    v.last().map(|x| x.0)
}

/// The L2 unit's verdict from its busy share while active.
pub fn atom_unit_verdict(_active_pct: f64, while_active: Option<f64>, p90: Option<f64>, has_data: bool) -> &'static str {
    if !has_data {
        return "no_data";
    }
    match while_active {
        None => "idle",
        Some(m) if m >= ATOM_SATURATED_PCT => "saturated",
        Some(_) if p90.is_some_and(|p| p >= ATOM_SATURATED_PCT) => "bursts",
        Some(m) if m >= 40.0 => "busy",
        Some(_) => "light",
    }
}

/// The one-line verdict: `(kind, text)`.
pub fn atomics_verdict(a: &AtomicsAnalysis) -> (String, String) {
    if !a.has_traffic {
        return ("none".into(), "No atomics".into());
    }
    let vid = a.l2.iter().find(|u| u.id == "vidl2");
    let mut parts: Vec<String> = Vec::new();
    let mut kind = String::new();
    if let Some(u) = vid {
        match u.verdict.as_str() {
            "saturated" => {
                kind = "l2_saturated".into();
                parts.push(format!(
                    "L2 atomic unit saturated while active ({} of its cycles busy while active, active {} of the time)",
                    pct1(u.while_active_pct.unwrap_or(0.0)),
                    pct1(u.active_pct)
                ));
            }
            "bursts" => {
                kind = "l2_bursts".into();
                parts.push(format!(
                    "L2 atomic unit saturated in bursts (p90 {} busy while active, mean {})",
                    pct1(u.p90_while_active_pct.unwrap_or(0.0)),
                    pct1(u.while_active_pct.unwrap_or(0.0))
                ));
            }
            _ => {}
        }
    }
    if let Some(c) = a.shared.as_ref().and_then(|s| s.conflicts_per_request) {
        if c >= ATOM_CONFLICT_HEAVY {
            if kind.is_empty() {
                kind = "shared_conflicts".into();
            }
            parts.push(format!("shared atomics conflict-heavy ({c:.2} bank conflicts per request)"));
        } else if c >= ATOM_CONFLICT_WARN {
            parts.push(format!("shared atomics with bank conflicts ({c:.2} per request)"));
        }
    }
    let busy = vid.and_then(|u| u.busy_pct).unwrap_or(0.0);
    let shared_stage = a.shared.as_ref().and_then(|s| s.data_stage_pct).unwrap_or(0.0);
    // the global counter includes the surface atomics: name them once
    let bytes = a
        .traffic
        .iter()
        .filter(|t| !(a.global_includes_surface && t.id == "global"))
        .map(|t| format!("{} {}", t.id, fmt_bytes(t.bytes)))
        .collect::<Vec<_>>()
        .join(", ");
    if kind.is_empty() {
        if busy < ATOM_LIGHT_PCT && shared_stage < ATOM_LIGHT_PCT && parts.is_empty() {
            kind = "light".into();
            let mut s = format!("Atomics light: {bytes}");
            if vid.and_then(|u| u.busy_pct).is_some() {
                s.push_str(&format!("; L2 atomic unit busy {} of the L2 cycles", pct1(busy)));
            }
            return (kind, s);
        }
        kind = "moderate".into();
        let w = vid.and_then(|u| u.while_active_pct).map_or_else(|| format!("busy {} of the time", pct1(busy)), |w| format!("{} busy while active", pct1(w)));
        parts.insert(0, format!("Atomics moderate: L2 atomic unit {w}"));
    }
    (kind, format!("{} · {bytes}", parts.join(" · ")))
}

/// The atomics analysis of a scope (see the module docs). `sm_count`: the GPU's SMs (stall cycles); `scope` is
/// returned with `stored_pct` / `samples` as given.
pub fn analyze_atomics(inp: &AtomInput, sm_count: Option<u32>, scope: MemScope) -> AtomicsAnalysis {
    use aslot::*;
    let n = inp.samples.len();
    let dur = scope.duration_ns.max(1e-9);
    let ovl = |k: usize| inp.samples[k].2;
    // bytes per space
    let sum_bytes = |slot: usize| -> (f64, f64) {
        let (mut b, mut act) = (0.0, 0.0);
        for k in 0..n {
            let x = inp.v(slot, k);
            if x.is_finite() && x > 0.0 {
                b += x * inp.frac(k);
                act += ovl(k);
            }
        }
        (b, act)
    };
    let (gb, ga) = sum_bytes(GLOBAL_BYTES);
    let (sb, sa) = sum_bytes(SURFACE_BYTES);
    let (hb, ha) = sum_bytes(SHARED_BYTES);
    let (ib, _) = sum_bytes(SHARED_IMPUTED_BYTES);
    let (ob, _) = sum_bytes(SHARED_OVERHEAD_BYTES);
    let (cb, _) = sum_bytes(SHARED_CONFLICT_BYTES);
    // The global counter reads the same bytes as the surface one when only surface atomics run (OIT spinlock: 410.8
    // vs 410.8 MB; rt_scene has global traffic without surface): it includes them. Count them once then.
    let same = sb >= 0.5 && (gb - sb).abs() <= ATOM_SAME_COUNTER_TOL * gb.max(sb);
    let total = if same { gb.max(sb) + hb } else { gb + sb + hb };
    let mut traffic = Vec::new();
    for (id, label, b, act, slot) in [
        ("global", if same { "Global atomics / reductions (L1TEX → L2; includes the surface ones)" } else { "Global atomics / reductions (L1TEX → L2)" }, gb, ga, GLOBAL_BYTES),
        ("surface", "Surface (image) atomics (L1TEX → L2)", sb, sa, SURFACE_BYTES),
        ("shared", "Shared-memory atomics (requested)", hb, ha, SHARED_BYTES),
    ] {
        if !inp.has(slot) || atom_zero(b, "B") {
            continue;
        }
        traffic.push(AtomTraffic {
            id: id.into(),
            label: label.into(),
            bytes: b,
            share_pct: if total > 0.0 { b / total * 100.0 } else { 0.0 },
            gbps: b / dur,
            active_pct: act / dur * 100.0,
        });
    }
    traffic.sort_by(|a, b| b.bytes.total_cmp(&a.bytes));

    // the L2 atomic units
    let mut l2 = Vec::new();
    for (id, label, slot) in [("vidl2", "VidL2 atomic unit", VIDL2_ACTIVE), ("sysl2", "SysL2 atomic unit", SYSL2_ACTIVE)] {
        if !inp.has(slot) {
            continue;
        }
        let (mut sw, mut w, mut act) = (0.0, 0.0, 0.0);
        let mut active: Vec<(f64, f64)> = Vec::new();
        for k in 0..n {
            let x = inp.v(slot, k);
            if !x.is_finite() {
                continue;
            }
            sw += x * ovl(k);
            w += ovl(k);
            if x >= ATOM_ACTIVE_PCT {
                act += ovl(k);
                active.push((x, ovl(k)));
            }
        }
        let busy = (w > 0.0).then(|| sw / w);
        let while_active = (act > 0.0).then(|| active.iter().map(|x| x.0 * x.1).sum::<f64>() / act);
        let p90 = wq(active, 0.9);
        let active_pct = act / dur * 100.0;
        let verdict = atom_unit_verdict(active_pct, while_active, p90, w > 0.0);
        // the zero rule: a unit whose busy share reads 0 is not listed
        if busy.is_some_and(|b| atom_zero(b, "%")) && while_active.is_none() {
            continue;
        }
        l2.push(AtomUnit { id: id.into(), label: label.into(), busy_pct: busy, active_pct, while_active_pct: while_active, p90_while_active_pct: p90, verdict: verdict.into() });
    }

    // shared atomics
    let shared = if inp.has(SHARED_BYTES) || inp.has(SHARED_IMPUTED_BYTES) {
        let (mut cr, mut crw) = (0.0, 0.0);
        let (mut dp, mut dpw, mut dpa, mut dpaw) = (0.0, 0.0, 0.0, 0.0);
        for k in 0..n {
            let req = inp.v(SHARED_BYTES, k) * inp.frac(k);
            let r = inp.v(SHARED_CONFLICT_RATIO, k);
            if req.is_finite() && req > 0.0 && r.is_finite() {
                cr += r * req;
                crw += req;
            }
            let p = inp.v(SHARED_IMPUTED_PCT, k);
            if p.is_finite() {
                dp += p * ovl(k);
                dpw += ovl(k);
                if inp.v(SHARED_IMPUTED_BYTES, k) > 0.0 {
                    dpa += p * ovl(k);
                    dpaw += ovl(k);
                }
            }
        }
        let data = if ib > 0.0 { ib } else { hb + ob };
        Some(AtomShared {
            requested_bytes: hb,
            data_stage_bytes: data,
            overhead_bytes: ob,
            overhead_pct: (data > 0.0).then(|| (ob / data * 100.0).clamp(0.0, 100.0)),
            conflict_bytes: cb,
            conflict_share_pct: (data > 0.0).then(|| (cb / data * 100.0).clamp(0.0, 100.0)),
            conflicts_per_request: (crw > 0.0).then(|| cr / crw),
            data_stage_pct: (dpw > 0.0).then(|| dp / dpw),
            data_stage_while_active_pct: (dpaw > 0.0).then(|| dpa / dpaw),
        })
        .filter(|s| !(atom_zero(s.requested_bytes, "B") && atom_zero(s.data_stage_bytes, "B")))
    } else {
        None
    };

    // hit rates, weighted by the L1TEX → L2 atomic bytes
    let hit = |slot: usize| -> Option<f64> {
        let (mut s, mut w) = (0.0, 0.0);
        for k in 0..n {
            let h = inp.v(slot, k);
            let b = inp.v(GLOBAL_BYTES, k).max(0.0) + inp.v(SURFACE_BYTES, k).max(0.0);
            let b = if b.is_finite() { b * inp.frac(k) } else { 0.0 };
            if h.is_finite() && b > 0.0 {
                s += h * b;
                w += b;
            }
        }
        (w > 0.0).then(|| s / w)
    };
    let vidl2_hit_pct = hit(VIDL2_HIT);
    let sysl2_hit_pct = hit(SYSL2_HIT);

    // stall cycles: Σ warps × overlap µs × clock × SMs
    let sms = f64::from(sm_count.unwrap_or(1));
    let clock_mean = {
        let (mut s, mut w) = (0.0, 0.0);
        for k in 0..n {
            let c = inp.v(GPC_MHZ, k);
            if c.is_finite() && c > 0.0 {
                s += c * ovl(k);
                w += ovl(k);
            }
        }
        (w > 0.0).then(|| s / w)
    };
    let mut stalls = Vec::new();
    for (slot, label, meaning) in [
        (ST_LG, "LG Throttle", "L1TEX global request queue full: warps wait before issuing loads, stores and global atomics"),
        (ST_MIO, "MIO Throttle", "MIO queue full: shared-memory instructions (shared atomics among them) wait before issuing"),
        (ST_LONGSB, "Long Scoreboard", "waiting for an L1TEX result: loads, and atomics whose return value is used"),
        (ST_MEMBAR, "Membar", "waiting on a memory barrier (fences around atomics)"),
    ] {
        if !inp.has(slot) {
            continue;
        }
        let mut cyc = 0.0;
        for k in 0..n {
            let v = inp.v(slot, k);
            let c = inp.v(GPC_MHZ, k);
            let c = if c > 0.0 { c } else { clock_mean.unwrap_or(0.0) };
            if v.is_finite() {
                cyc += v * ovl(k) / 1000.0 * c * sms;
            }
        }
        if atom_zero(cyc, "cycles") {
            continue;
        }
        stalls.push(MemStall { metric: ATOM_INPUTS[slot].metric.into(), label: label.into(), cycles: cyc, meaning: meaning.into() });
    }

    let has_traffic = !traffic.is_empty() || shared.is_some() || l2.iter().any(|u| u.while_active_pct.is_some());
    let mut notes = Vec::new();
    if scope.stored_pct < 99.5 {
        notes.push(format!("Only {:.0}% of the scope's time has the atomics series stored; the rest is still loading (no data, not zero).", scope.stored_pct));
    }
    if clock_mean.is_none() && !stalls.is_empty() {
        notes.push("No GPC clock stored for the scope: stall values are warps × µs, not cycles.".into());
    } else if sm_count.is_none() && !stalls.is_empty() {
        notes.push("Unknown SM count for this GPU: stall cycles are per SM.".into());
    }
    if same {
        notes.push(format!(
            "The global and surface atomic counters read the same bytes (within {:.0}%): the global counter includes surface atomics on this GPU, so the total counts them once.",
            ATOM_SAME_COUNTER_TOL * 100.0
        ));
    }
    notes.push(
        "Global / surface atomics are counted where they leave L1TEX for L2 (each atomic or reduction is resolved in L2's atomic unit); \
         shared atomics are the bytes ATOMS requested and the shared data-stage wavefront bytes they took."
            .into(),
    );
    let mut a = AtomicsAnalysis {
        scope,
        has_traffic,
        traffic,
        total_bytes: total,
        global_includes_surface: same,
        l2,
        shared,
        vidl2_hit_pct,
        sysl2_hit_pct,
        stalls,
        verdict_kind: String::new(),
        verdict: String::new(),
        notes,
    };
    let (k, v) = atomics_verdict(&a);
    a.verdict_kind = k;
    a.verdict = v;
    a
}

#[cfg(test)]
mod tests {
    use super::*;
    use aslot::*;

    fn scope(dur: f64) -> MemScope {
        MemScope { kind: "range".into(), pass_key: None, frame_start: None, frame_end: None, t0_ns: 0.0, t1_ns: dur, instances: 1, duration_ns: dur, stored_pct: 100.0, samples: 0, pending: 0, pending_lanes: Vec::new() }
    }

    /// `n` samples of 1 µs fully in scope, every slot present and 0 unless `set` fills it.
    fn input(n: usize, set: impl Fn(&mut Vec<Vec<f64>>)) -> AtomInput {
        let mut cols = vec![vec![0.0; n]; COUNT];
        cols[GPC_MHZ] = vec![2000.0; n];
        set(&mut cols);
        AtomInput { samples: (0..n).map(|k| (k as f64 * 1000.0, (k + 1) as f64 * 1000.0, 1000.0)).collect(), cols, stored_ns: n as f64 * 1000.0 }
    }

    #[test]
    fn no_atomics_and_the_zero_rule() {
        let a = analyze_atomics(&input(10, |c| c[ST_LONGSB] = vec![2.0; 10]), Some(170), scope(10_000.0));
        assert!(!a.has_traffic);
        assert_eq!((a.verdict_kind.as_str(), a.verdict.as_str()), ("none", "No atomics"));
        assert!(a.traffic.is_empty() && a.l2.is_empty() && a.shared.is_none(), "no zero lines: {a:?}");
        // Long Scoreboard is non-zero (2 warps × 10 µs × 2000 MHz × 170 SMs), the other stalls read 0 and are left out
        assert_eq!(a.stalls.len(), 1);
        assert!((a.stalls[0].cycles - 2.0 * 10.0 * 2000.0 * 170.0).abs() < 1e-6);
        assert!(atom_zero(0.4, "B") && !atom_zero(0.6, "B") && atom_zero(0.04, "%") && !atom_zero(0.05, "%"));
    }

    #[test]
    fn light_atomics() {
        // a little global atomic traffic, the L2 atomic unit busy 3% in a tenth of the samples (never ≥ 5%)
        let a = analyze_atomics(
            &input(100, |c| {
                c[GLOBAL_BYTES][3] = 4096.0;
                c[VIDL2_HIT][3] = 100.0;
                for k in 0..10 {
                    c[VIDL2_ACTIVE][k] = 3.0;
                }
            }),
            Some(170),
            scope(100_000.0),
        );
        assert!(a.has_traffic);
        assert_eq!(a.verdict_kind, "light", "{}", a.verdict);
        assert_eq!(a.verdict, "Atomics light: global 4.1 kB; L2 atomic unit busy 0.3% of the L2 cycles");
        assert_eq!(a.traffic.len(), 1);
        assert_eq!(a.traffic[0].share_pct, 100.0);
        assert!((a.traffic[0].active_pct - 1.0).abs() < 1e-9);
        assert_eq!(a.vidl2_hit_pct, Some(100.0));
        let u = &a.l2[0];
        assert_eq!((u.verdict.as_str(), u.while_active_pct), ("idle", None), "never ≥ 5% in a sample");
        assert!(a.l2.iter().all(|u| u.id != "sysl2"), "SysL2 reads 0: left out");
    }

    #[test]
    fn l2_unit_saturated_while_active() {
        // active 10% of the time at 95% busy: saturated while active although busy only 9.5% overall
        let a = analyze_atomics(
            &input(100, |c| {
                for k in 0..10 {
                    c[GLOBAL_BYTES][k] = 1e6;
                    c[VIDL2_ACTIVE][k] = 95.0;
                }
            }),
            Some(170),
            scope(100_000.0),
        );
        let u = &a.l2[0];
        assert!((u.busy_pct.unwrap() - 9.5).abs() < 1e-9 && (u.active_pct - 10.0).abs() < 1e-9);
        assert_eq!(u.while_active_pct, Some(95.0));
        assert_eq!(u.verdict, "saturated");
        assert_eq!(a.verdict_kind, "l2_saturated");
        assert!(a.verdict.contains("L2 atomic unit saturated while active (95% of its cycles busy while active, active 10% of the time)"), "{}", a.verdict);
        // bursts: mean while active 60%, p90 90%
        let b = analyze_atomics(
            &input(100, |c| {
                for k in 0..10 {
                    c[GLOBAL_BYTES][k] = 1e6;
                    c[VIDL2_ACTIVE][k] = if k < 7 { 47.0 } else { 90.0 };
                }
            }),
            Some(170),
            scope(100_000.0),
        );
        assert_eq!((b.l2[0].verdict.as_str(), b.verdict_kind.as_str()), ("bursts", "l2_bursts"));
        assert_eq!(atom_unit_verdict(50.0, Some(50.0), Some(60.0), true), "busy");
        assert_eq!(atom_unit_verdict(50.0, Some(20.0), Some(30.0), true), "light");
        assert_eq!(atom_unit_verdict(0.0, None, None, false), "no_data");
    }

    #[test]
    fn shared_atomics_conflict_heavy_with_overhead() {
        let a = analyze_atomics(
            &input(10, |c| {
                for k in 0..10 {
                    c[SHARED_BYTES][k] = 100.0;
                    c[SHARED_IMPUTED_BYTES][k] = 1000.0;
                    c[SHARED_OVERHEAD_BYTES][k] = 900.0;
                    c[SHARED_CONFLICT_BYTES][k] = 300.0;
                    c[SHARED_CONFLICT_RATIO][k] = if k < 5 { 2.0 } else { 1.0 };
                    c[SHARED_IMPUTED_PCT][k] = 30.0;
                    c[ST_MIO][k] = 4.0;
                }
            }),
            Some(170),
            scope(10_000.0),
        );
        let s = a.shared.as_ref().unwrap();
        assert_eq!((s.requested_bytes, s.data_stage_bytes, s.overhead_bytes), (1000.0, 10_000.0, 9000.0));
        assert_eq!((s.overhead_pct, s.conflict_share_pct), (Some(90.0), Some(30.0)));
        assert_eq!(s.conflicts_per_request, Some(1.5));
        assert_eq!((s.data_stage_pct, s.data_stage_while_active_pct), (Some(30.0), Some(30.0)));
        assert_eq!(a.verdict_kind, "shared_conflicts");
        assert!(a.verdict.contains("shared atomics conflict-heavy (1.50 bank conflicts per request)"), "{}", a.verdict);
        assert_eq!(a.stalls.iter().map(|s| s.label.as_str()).collect::<Vec<_>>(), vec!["MIO Throttle"]);
        // a few conflicts: a clause, but the verdict stays moderate (data stage 30% ≥ the light limit)
        let b = analyze_atomics(
            &input(10, |c| {
                c[SHARED_BYTES] = vec![100.0; 10];
                c[SHARED_CONFLICT_RATIO] = vec![0.3; 10];
                c[SHARED_IMPUTED_PCT] = vec![30.0; 10];
            }),
            Some(170),
            scope(10_000.0),
        );
        assert_eq!(b.verdict_kind, "moderate", "{}", b.verdict);
        assert!(b.verdict.contains("shared atomics with bank conflicts (0.30 per request)"), "{}", b.verdict);
    }

    #[test]
    fn global_counter_reading_the_surface_bytes_is_counted_once() {
        // OIT spinlock: image atomics only, both counters read ≈ the same bytes
        let a = analyze_atomics(
            &input(10, |c| {
                c[GLOBAL_BYTES] = vec![1000.0; 10];
                c[SURFACE_BYTES] = vec![990.0; 10];
            }),
            Some(170),
            scope(10_000.0),
        );
        assert_eq!(a.total_bytes, 10_000.0, "counted once");
        assert!(a.global_includes_surface && !a.verdict.contains("global"), "{}", a.verdict);
        assert!(a.notes.iter().any(|n| n.contains("includes surface atomics")), "{:?}", a.notes);
        // different traffic: both count
        let b = analyze_atomics(
            &input(10, |c| {
                c[GLOBAL_BYTES] = vec![1000.0; 10];
                c[SURFACE_BYTES] = vec![500.0; 10];
            }),
            Some(170),
            scope(10_000.0),
        );
        assert_eq!(b.total_bytes, 15_000.0);
        assert!(!b.notes.iter().any(|n| n.contains("includes surface atomics")));
    }

    #[test]
    fn pass_scope_counts_the_overlap_only() {
        // a sample half inside the pass: half its bytes
        let mut inp = input(2, |c| c[GLOBAL_BYTES] = vec![1000.0, 1000.0]);
        inp.samples[1].2 = 500.0;
        let a = analyze_atomics(&inp, Some(170), scope(1500.0));
        assert_eq!(a.total_bytes, 1500.0);
    }

    #[test]
    fn missing_metrics_are_not_zeros() {
        // an older catalog without the shared atomic metrics: no shared block, no claim
        let mut inp = input(10, |c| c[GLOBAL_BYTES] = vec![10.0; 10]);
        for s in [SHARED_BYTES, SHARED_IMPUTED_BYTES, SHARED_OVERHEAD_BYTES, SHARED_CONFLICT_BYTES, SHARED_CONFLICT_RATIO, SHARED_IMPUTED_PCT] {
            inp.cols[s].clear();
        }
        let a = analyze_atomics(&inp, Some(170), scope(10_000.0));
        assert!(a.shared.is_none() && a.has_traffic);
    }
}
