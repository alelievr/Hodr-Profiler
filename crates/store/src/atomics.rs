//! Atomics analysis (docs/GPU_IDLE_AND_ATOMICS.md): reads the series of `model::ATOM_INPUTS` over a pass (its
//! instances in a frame range) or a time range from the all-metrics tables and hands them to
//! `model::analyze_atomics`. Same scope rules as the memory analysis (`MemoryScope`).

use duckdb::{OptionalExt, params};
use model::{AtomInput, AtomicsAnalysis, Derivation, LaneScale, LaneSpec, MemScope, TraceId};

use crate::{Error, MemoryScope, MetricSubRow, Result, Store};

/// The catalog sub-metric of an input slot and its derivation from the base.
fn resolve(subs: &[MetricSubRow], slot: usize) -> Option<(LaneSpec, Option<Derivation>)> {
    let def = model::ATOM_INPUTS.get(slot)?;
    let base = subs.iter().find(|r| r.sub_index == 0 && r.metric_name == def.metric)?;
    if def.sub.is_empty() {
        return Some((LaneSpec { metric_index: base.metric_index, sub_index: 0, scale: LaneScale::None }, Some(base.derivation.unwrap_or(Derivation::IDENTITY))));
    }
    let r = subs.iter().find(|r| r.metric_index == base.metric_index && r.name == def.sub && r.derivation.is_some())?;
    Some((LaneSpec { metric_index: r.metric_index, sub_index: r.sub_index, scale: LaneScale::None }, r.derivation))
}

/// A pass "uses atomics" when some frame has ≥ 1 kB of atomic traffic in it: PM samples straddling a pass edge
/// leak a few hundred bytes into neighbours (a copy pass shows ≤ 216 B on a ray-tracing trace).
pub const ATOMIC_PASS_MIN_BYTES: f64 = 1024.0;

impl Store {
    /// The global / surface / shared atomic bytes inputs of the trace (`None` = not in its catalog): what
    /// [`Store::atomic_passes`] reads per pass instance (Nsight's values, docs/ALL_METRICS.md "Nsight-exact values").
    pub fn atomic_byte_specs(&self, id: TraceId) -> Result<Vec<Option<LaneSpec>>> {
        let subs = {
            let s = self.metric_subs(id)?;
            if s.is_empty() { self.subs_from_import_catalog(id)? } else { s }
        };
        let slots = [model::aslot::GLOBAL_BYTES, model::aslot::SURFACE_BYTES, model::aslot::SHARED_BYTES];
        Ok(slots.iter().map(|&s| resolve(&subs, s).map(|x| x.0)).collect())
    }

    /// Time spans of a scope: the pass's instances in the frame range (sorted, disjoint), or the range.
    pub(crate) fn scope_spans(&self, id: TraceId, scope: MemoryScope) -> Result<(Vec<(f64, f64)>, MemScope)> {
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
        let sc = MemScope {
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
        Ok((spans, sc))
    }

    /// `get_atomics_analysis` / MCP `atomics_analysis`.
    pub fn atomics_analysis(&self, id: TraceId, scope: MemoryScope) -> Result<AtomicsAnalysis> {
        let (spans, mut sc) = self.scope_spans(id, scope)?;
        let gpu: Option<String> =
            self.conn.prepare_cached("SELECT gpu_name FROM traces WHERE trace_id = ?")?.query_row(params![id], |r| r.get(0)).optional()?.flatten();
        let sm_count = gpu.as_deref().and_then(model::sm_count_for_gpu);
        if spans.is_empty() || sc.t1_ns <= sc.t0_ns {
            return Ok(model::analyze_atomics(&AtomInput::default(), sm_count, sc));
        }
        let subs = {
            let s = self.metric_subs(id)?;
            if s.is_empty() { self.subs_from_import_catalog(id)? } else { s }
        };
        // the inputs from Nsight's exact values, one per instance (docs/ALL_METRICS.md "Nsight-exact values")
        let specs: Vec<Option<LaneSpec>> = (0..model::aslot::COUNT).map(|s| resolve(&subs, s).map(|x| x.0)).collect();
        let ex = self.exact_scope_columns(id, scope, &specs)?;
        sc.stored_pct = if ex.total > 0 { (100.0 * f64::from(ex.total - ex.pending) / f64::from(ex.total)).min(100.0) } else { 0.0 };
        sc.samples = ex.samples.len() as u32;
        sc.pending = ex.pending;
        sc.pending_lanes = ex.pending_lanes;
        if ex.pending > 0 {
            return Ok(model::analyze_atomics(&AtomInput::default(), sm_count, sc));
        }
        let input = AtomInput { samples: ex.samples, cols: ex.cols, stored_ns: sc.duration_ns };
        Ok(model::analyze_atomics(&input, sm_count, sc))
    }

    /// Per pass over a frame range: its atomic bytes per frame (global, surface, shared requested; stats across the
    /// frames), for the passes with ≥ [`ATOMIC_PASS_MIN_BYTES`] in some frame (MCP `atomics_analysis` without a scope: which passes use atomics).
    pub fn atomic_passes(&self, id: TraceId, frames: Option<(u32, u32)>) -> Result<Vec<(u32, [Option<model::Stats>; 3])>> {
        let specs = self.atomic_byte_specs(id)?;
        let lanes: Vec<LaneSpec> = specs.iter().flatten().copied().collect();
        if lanes.is_empty() {
            return Ok(Vec::new());
        }
        let sums = vec![true; lanes.len()];
        let stats = self.metric_pass_stats(id, frames, &lanes, &sums)?;
        let mut out = Vec::new();
        for p in stats {
            let mut v: [Option<model::Stats>; 3] = [None, None, None];
            let mut k = 0;
            for (i, s) in specs.iter().enumerate() {
                if s.is_some() {
                    v[i] = p.values.get(k).cloned().flatten();
                    k += 1;
                }
            }
            if v.iter().any(|x| x.as_ref().is_some_and(|b| b.max >= ATOMIC_PASS_MIN_BYTES)) {
                out.push((p.pass_key, v));
            }
        }
        Ok(out)
    }
}
