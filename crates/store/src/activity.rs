//! GPU idle gaps and GPU activity outside the captured app (docs/GPU_IDLE_AND_ATOMICS.md): reads the target's
//! actions and submits and the GPU-wide engine counters (`model::ENGINES`) from the all-metrics tables, and hands
//! them to `model::gpu_activity`. Nothing is written: the app caches the result per trace (`gpu_activity_signature`
//! says when it is stale).

use duckdb::params;
use model::{ActionSpan, ActivityInput, GpuActivity, LaneScale, LaneSpec, SubmitSpan, TraceId};

use crate::{MetricSubRow, Result, Store};

impl Store {
    fn activity_subs(&self, id: TraceId) -> Result<Vec<MetricSubRow>> {
        let subs = self.metric_subs(id)?;
        if subs.is_empty() { self.subs_from_import_catalog(id) } else { Ok(subs) }
    }

    /// Catalog metric index of each engine of `model::ENGINES` (`None` = not in the catalog).
    fn engine_metrics(&self, id: TraceId) -> Result<Vec<Option<u32>>> {
        let subs = self.activity_subs(id)?;
        Ok(model::ENGINES.iter().map(|e| subs.iter().find(|r| r.sub_index == 0 && r.metric_name == e.name).map(|r| r.metric_index)).collect())
    }

    /// What `gpu_activity` depends on that can change after import: the engine series' load state. Same string =
    /// same result.
    pub fn gpu_activity_signature(&self, id: TraceId) -> Result<String> {
        let engines = self.engine_metrics(id)?;
        let mut st = self.conn.prepare_cached("SELECT state, coverage FROM metric_series WHERE trace_id = ? AND metric_index = ?")?;
        let (n, last): (i64, f64) =
            self.conn.prepare_cached("SELECT count(*), coalesce(max(end_ns), 0) FROM actions WHERE trace_id = ?")?.query_row(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut sig = format!("{id}|{n}|{last}|{}", self.metric_grid_len(id)?);
        for m in engines.into_iter().flatten() {
            let rows: Vec<(String, String)> = st.query_map(params![id, m], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<duckdb::Result<_>>()?;
            for (s, c) in rows {
                sig.push_str(&format!("|{m}:{s}:{c}"));
            }
        }
        Ok(sig)
    }

    /// `get_gpu_activity` / MCP `gpu_idle`: idle gaps, outside-app bursts and preemption evidence of the whole trace.
    pub fn gpu_activity(&self, id: TraceId) -> Result<GpuActivity> {
        let actions: Vec<ActionSpan> = {
            let mut st = self.conn.prepare_cached("SELECT id, start_ns, end_ns, base_name FROM actions WHERE trace_id = ? AND end_ns >= start_ns ORDER BY start_ns")?;
            st.query_map(params![id], |r| {
                let name: String = r.get(3)?;
                Ok(ActionSpan { id: r.get(0)?, start: r.get(1)?, end: r.get(2)?, shader_work: model::is_shader_work(&name) })
            })?
            .collect::<duckdb::Result<_>>()?
        };
        let submits: Vec<SubmitSpan> = {
            let mut st = self.conn.prepare_cached(
                "SELECT id, start_ns, end_ns FROM queue_ranges WHERE trace_id = ? AND kind = ? AND end_ns >= start_ns ORDER BY start_ns",
            )?;
            st.query_map(params![id, model::RangeKind::Submit.code()], |r| Ok(SubmitSpan { id: r.get(0)?, start: r.get(1)?, end: r.get(2)? }))?
                .collect::<duckdb::Result<_>>()?
        };
        let engines = self.engine_metrics(id)?;
        let lanes: Vec<LaneSpec> = engines.iter().flatten().map(|&m| LaneSpec { metric_index: m, sub_index: 0, scale: LaneScale::None }).collect();
        let mut inp = ActivityInput { actions, submits, samples: Vec::new(), engines: vec![None; engines.len()] };
        if !lanes.is_empty() {
            let li = self.lane_inputs(id, &lanes, -1e300, 1e300)?;
            let mut v = Vec::new();
            let mut k = 0;
            for (e, m) in engines.iter().enumerate() {
                if m.is_some() {
                    li.lane_values(k, &lanes[k], &mut v);
                    inp.engines[e] = Some(v.clone());
                    k += 1;
                }
            }
            inp.samples = li.timings;
        }
        Ok(model::gpu_activity(&inp))
    }
}
