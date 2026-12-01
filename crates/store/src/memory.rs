//! Memory analysis (roadmap item 5, docs/MEMORY_ANALYSIS.md): reads the per-sample series of `model::MEM_INPUTS` from
//! the all-metrics tables over a pass (its instances in a frame range) or a time range, matches the GPU's memory
//! calibration, and hands both to `model::analyze_memory`. Also the Memory view's computed lanes (% of achievable per
//! unit, expected latency per read) and the metrics they need loaded.

use duckdb::{OptionalExt, params};
use model::{
    CatalogMetric, Derivation, LaneScale, LaneSpec, MemCalibration, MemInput, MemScope, MemoryAnalysis, MetricView, TraceClocks, TraceId, ViewGroup,
    ViewLane,
};

use crate::{Error, MetricSubRow, Result, Store};

/// The catalog sub-metric of an input slot (`model::MEM_INPUTS`) and its derivation from the base, if the trace's
/// catalog has it (and, for a derived sub-metric, it is derivable).
pub(crate) fn resolve_slot(subs: &[MetricSubRow], slot: usize) -> Option<(LaneSpec, Option<Derivation>)> {
    let def = model::MEM_INPUTS.get(slot)?;
    let base = subs.iter().find(|r| r.sub_index == 0 && r.metric_name == def.metric)?;
    if def.sub.is_empty() {
        return Some((LaneSpec { metric_index: base.metric_index, sub_index: 0, scale: LaneScale::None }, Some(base.derivation.unwrap_or(Derivation::IDENTITY))));
    }
    let r = subs.iter().find(|r| r.metric_index == base.metric_index && r.name == def.sub && r.derivation.is_some())?;
    Some((LaneSpec { metric_index: r.metric_index, sub_index: r.sub_index, scale: LaneScale::None }, r.derivation))
}

/// A pass over a frame range (its instances overlapping `window` `[t0, t1)` ns when set: a precise time selection),
/// or a time range.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MemoryScope {
    Pass { pass_key: u32, frames: Option<(u32, u32)>, window: Option<(f64, f64)> },
    Range { t0: f64, t1: f64 },
}

impl Store {
    fn mem_subs(&self, id: TraceId) -> Result<Vec<MetricSubRow>> {
        let subs = self.metric_subs(id)?;
        if subs.is_empty() { self.subs_from_import_catalog(id) } else { Ok(subs) }
    }

    /// The trace's clocks as the calibration rule compares them: p90 of the stored GPC Frequency samples (the lock;
    /// heavy passes dip below it) and the median VRAM Frequency. `None` where the series is not stored yet.
    pub fn trace_clocks(&self, id: TraceId) -> Result<TraceClocks> {
        let q = |name: &str, p: f64| -> Result<Option<f64>> {
            Ok(self
                .conn
                .prepare_cached(
                    "SELECT quantile_cont(value, ?3)::DOUBLE FROM metric_values WHERE trace_id = ?1 AND value > 0 AND metric_index =
                         (SELECT metric_index FROM metric_subs WHERE trace_id = ?1 AND sub_index = 0 AND metric_name = ?2 LIMIT 1)",
                )?
                .query_row(params![id, name, p], |r| r.get::<_, Option<f64>>(0))
                .optional()?
                .flatten())
        };
        Ok(TraceClocks { gpc_lock_mhz: q("GPC Frequency", 0.9)?, vram_mhz: q("VRAM Frequency", 0.5)? })
    }

    /// The GPU name the trace recorded.
    pub fn trace_gpu_name(&self, id: TraceId) -> Result<Option<String>> {
        Ok(self.conn.prepare_cached("SELECT gpu_name FROM traces WHERE trace_id = ?")?.query_row(params![id], |r| r.get(0)).optional()?.flatten())
    }

    /// The memory calibration that applies to the trace (`model::calibrations()` by GPU name, clocks within the
    /// calibration's tolerances), or why none does.
    pub fn memory_calibration(&self, id: TraceId) -> Result<std::result::Result<MemCalibration, String>> {
        let gpu = self.trace_gpu_name(id)?;
        let clocks = self.trace_clocks(id)?;
        let cals = model::calibrations();
        Ok(model::match_calibration(&cals, gpu.as_deref(), clocks).cloned())
    }

    /// Catalog metric indices to load for these lane metrics: computed memory lanes become the series they read.
    pub fn expand_metric_indices(&self, id: TraceId, metrics: &[u32]) -> Result<Vec<u32>> {
        if !metrics.iter().any(|m| model::is_mem_lane(*m)) {
            return Ok(metrics.to_vec());
        }
        let subs = self.mem_subs(id)?;
        let clock = |dom: model::ClockDomain| subs.iter().find(|r| r.sub_index == 0 && r.metric_name == dom.metric_name()).map(|r| r.metric_index);
        let mut out: Vec<u32> = Vec::new();
        for &m in metrics {
            if !model::is_mem_lane(m) {
                out.push(m);
                continue;
            }
            for slot in model::mem_lane_slots(m) {
                if let Some((spec, d)) = resolve_slot(&subs, slot) {
                    out.push(spec.metric_index);
                    if let Some(c) = d.and_then(|d| if d.needs_cycles() { d.domain } else { None }).and_then(clock) {
                        out.push(c);
                    }
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// `get_memory_analysis` / MCP `memory_analysis`.
    pub fn memory_analysis(&self, id: TraceId, scope: MemoryScope) -> Result<MemoryAnalysis> {
        // the scope's time spans: the pass instances in the frame range, or the range
        let (spans, kind, pass_key, frames) = match scope {
            MemoryScope::Pass { pass_key, frames, window } => {
                let (f0, f1) = frames.unwrap_or((0, u32::MAX));
                let (w0, w1) = crate::window_bounds(window);
                let mut st = self.conn.prepare_cached(
                    "SELECT start_ns, end_ns FROM actions WHERE trace_id = ? AND pass_key = ? AND frame IS NOT NULL AND frame >= ? AND frame <= ? AND end_ns > start_ns
                       AND end_ns > ? AND start_ns < ? ORDER BY start_ns",
                )?;
                let spans: Vec<(f64, f64)> =
                    st.query_map(params![id, pass_key, f0, f1, w0, w1], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<duckdb::Result<_>>()?;
                (spans, "pass", Some(pass_key), frames)
            }
            MemoryScope::Range { t0, t1 } => {
                if !(t0.is_finite() && t1.is_finite() && t1 > t0) {
                    return Err(Error::Invalid("empty time range".into()));
                }
                (vec![(t0, t1)], "range", None, None)
            }
        };
        let duration: f64 = spans.iter().map(|s| s.1 - s.0).sum();
        let (t0, t1) = (spans.first().map_or(0.0, |s| s.0), spans.iter().map(|s| s.1).fold(0.0, f64::max));
        let cal = self.memory_calibration(id)?;
        let gpu: Option<String> =
            self.conn.prepare_cached("SELECT gpu_name FROM traces WHERE trace_id = ?")?.query_row(params![id], |r| r.get(0)).optional()?.flatten();
        let sm_count = gpu.as_deref().and_then(model::sm_count_for_gpu);
        let mut scope_out = MemScope {
            kind: kind.into(),
            pass_key,
            frame_start: frames.map(|f| f.0),
            frame_end: frames.map(|f| f.1),
            t0_ns: t0,
            t1_ns: t1,
            instances: spans.len() as u32,
            duration_ns: duration,
            stored_pct: 0.0,
            samples: 0,
            pending: 0,
            pending_lanes: Vec::new(),
        };
        if spans.is_empty() || t1 <= t0 {
            return Ok(model::analyze_memory(&MemInput::default(), cal.as_ref().map_err(Clone::clone), sm_count, scope_out));
        }
        // the inputs from Nsight's exact values: one per instance (docs/ALL_METRICS.md "Nsight-exact values"), each slot's
        // own sub-metric fetched over it, never derived from the PM samples
        let subs = self.mem_subs(id)?;
        let specs: Vec<Option<LaneSpec>> = (0..model::slot::COUNT).map(|s| resolve_slot(&subs, s).map(|x| x.0)).collect();
        let ex = self.exact_scope_columns(id, scope, &specs)?;
        let input = MemInput { samples: ex.samples, cols: ex.cols, stored_ns: duration };
        scope_out.stored_pct = if ex.total > 0 { (100.0 * f64::from(ex.total - ex.pending) / f64::from(ex.total)).min(100.0) } else { 0.0 };
        scope_out.pending = ex.pending;
        scope_out.pending_lanes = ex.pending_lanes;
        if ex.pending > 0 {
            // nothing computed over a partial input: the UI shows the analysis once every value is in
            scope_out.samples = input.samples.len() as u32;
            return Ok(model::analyze_memory(&MemInput::default(), cal.as_ref().map_err(Clone::clone), sm_count, scope_out));
        }
        scope_out.samples = input.samples.len() as u32;
        Ok(model::analyze_memory(&input, cal.as_ref().map_err(Clone::clone), sm_count, scope_out))
    }
}

/// The Memory view's calibrated groups, first in the view: per unit % of achievable, and latency per read next to
/// the expected latency.
pub(crate) fn add_memory_view_groups(view: &mut MetricView, catalog: &[CatalogMetric], cal: &MemCalibration) {
    let lane = |index: u32, label: &str, unit: &str, max: f64| ViewLane {
        lane: LaneSpec { metric_index: index, sub_index: 0, scale: LaneScale::None },
        metric_name: format!("{label} ({unit}, calibrated)"),
        label: label.to_string(),
        unit: unit.to_string(),
        max_value: max,
        color: None,
        sums: false,
        pass_unit: unit.to_string(),
        peak_ipc: None,
        ipc_per_value: None,
    };
    let has = |name: &str| catalog.iter().any(|m| m.name == name);
    let mut achieved = Vec::new();
    for l in model::MEM_LANES.iter().filter(|l| l.what.starts_with("unit:")) {
        let need = model::mem_lane_slots(l.index);
        if need.iter().any(|s| has(model::MEM_INPUTS[*s].metric)) {
            achieved.push(lane(l.index, l.label, l.unit, 100.0));
        }
    }
    let max_lat = cal.latency("tex_fetch", "L2").map_or(800.0, |x| (x * 2.0).round());
    let mut lat = Vec::new();
    for (real, exp) in [("SM Inst. Latency per Local/Global Read", model::MEM_LANE_BASE + 5), ("SM Inst. Latency per Texture/Surface Read", model::MEM_LANE_BASE + 6)] {
        if let Some(m) = catalog.iter().find(|m| m.name == real) {
            let short = if real.contains("Texture") { "Texture read · measured" } else { "Global read · measured" };
            lat.push(ViewLane {
                lane: LaneSpec { metric_index: m.metric_index, sub_index: 0, scale: LaneScale::None },
                metric_name: m.name.clone(),
                label: short.into(),
                unit: "cycles".into(),
                max_value: max_lat,
                color: None,
                sums: false,
                pass_unit: "cycles".into(),
                peak_ipc: None,
                ipc_per_value: None,
            });
            if let Some(l) = model::mem_lane(exp) {
                lat.push(lane(l.index, l.label, l.unit, max_lat));
            }
        }
    }
    let mut groups = Vec::new();
    if !achieved.is_empty() {
        groups.push(ViewGroup { id: "mem_achieved".into(), label: "Achievable bandwidth used (calibrated)".into(), stacked: false, lanes: achieved, stats: vec![] });
    }
    if !lat.is_empty() {
        groups.push(ViewGroup { id: "mem_latency_expected".into(), label: "Latency per read vs expected (calibrated)".into(), stacked: false, lanes: lat, stats: vec![] });
    }
    view.groups.splice(0..0, groups);
}
