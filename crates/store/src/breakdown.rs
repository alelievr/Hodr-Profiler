//! Feature 3 tables: breakdown metric resolution, shader catalog, stall types, per-action shader-profiler
//! stall samples, analysis state; and the reads behind `get_pass_breakdown`, `get_action_stalls`,
//! `get_action_stall_bars`, `get_stall_colors` and `get_category_lanes`.

use std::collections::{HashMap, HashSet};

use duckdb::{OptionalExt, params};
use model::{
    ActionStalls, AnalysisState, BreakdownMetricStats, EnvelopeSource, MetricKey, PassBreakdown, ResolvedMetric,
    ShaderInfo, ShaderStalls, StallBar, StallReason, StallScale, StallType, TraceId,
};

use crate::arrow_cols::{Cols, stream_batches};
use crate::{Error, Result, Store, frame_bounds, int_list};

/// Shader-profiler samples of one shader inside one action's time window.
#[derive(Debug, Clone, PartialEq)]
pub struct ShaderSamples {
    pub shader_index: u32,
    /// `performance.sample_count`.
    pub samples: u32,
    /// `(type_index, sample_count)` per stall reason with samples.
    pub reasons: Vec<(u32, u32)>,
}

/// Everything the analyze job learned about one action's stalls (written once per action).
#[derive(Debug, Clone, PartialEq)]
pub struct ActionStallRecord {
    pub action_id: u32,
    /// The action's pipeline was unknown: every shader with samples in its window was kept.
    pub mixed: bool,
    /// Kept shaders (may be empty: analysed, no samples).
    pub shaders: Vec<ShaderSamples>,
}

/// `(shader_index, samples)` totals and `(shader_index, type_index, samples)` rows → per-shader stalls,
/// largest first; reasons largest first with % of the shader's samples.
pub(crate) fn shader_stalls(shaders: &[ShaderInfo], totals: &[(u32, u64)], reasons: &[(u32, u32, u64)]) -> Vec<ShaderStalls> {
    let info: HashMap<u32, &ShaderInfo> = shaders.iter().map(|s| (s.index, s)).collect();
    let mut out: Vec<ShaderStalls> = totals
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|&(si, n)| {
            let sh = info.get(&si);
            let mut rs: Vec<StallReason> = reasons
                .iter()
                .filter(|r| r.0 == si && r.2 > 0)
                .map(|r| StallReason { type_index: r.1, samples: r.2, pct: 100.0 * r.2 as f64 / n as f64, est_cycles: None })
                .collect();
            rs.sort_by(|a, b| b.samples.cmp(&a.samples).then(a.type_index.cmp(&b.type_index)));
            ShaderStalls {
                shader_index: si,
                shader_name: sh.map_or_else(|| format!("shader {si}"), |s| s.shown_name().to_string()),
                stage: sh.map_or_else(String::new, |s| s.stage.clone()),
                file: sh.map_or_else(String::new, |s| s.file.clone()),
                samples: n,
                reasons: rs,
            }
        })
        .collect();
    out.sort_by(|a, b| b.samples.cmp(&a.samples).then(a.shader_index.cmp(&b.shader_index)));
    out
}

pub(crate) fn key_lists(keys: &[MetricKey]) -> (String, String) {
    let mut mis: Vec<u32> = keys.iter().map(|k| k.metric_index).collect();
    let mut sis: Vec<u32> = keys.iter().map(|k| k.sub_index).collect();
    for v in [&mut mis, &mut sis] {
        v.sort_unstable();
        v.dedup();
    }
    (int_list(&mis), int_list(&sis))
}

impl Store {
    // ------------------------------------------------------------------------------------------
    // writes (analyze job)
    // ------------------------------------------------------------------------------------------

    /// Record the analysis state of a trace (`TraceMeta::analysis`): its status and default window, which is also
    /// recorded as an analysed window (`record_analysis_window`, done when the state is). `windows`, `partial`,
    /// `occupancy_end_ns` and `hotspot_windows` are read from the tables, not written here.
    pub fn set_analysis_state(&mut self, id: TraceId, s: &AnalysisState) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE traces SET analysis_state = ?, analysis_frames = ?, analysis_start_ns = ?, analysis_end_ns = ? \
             WHERE trace_id = ?",
            params![s.state.as_str(), s.frames, s.window_start_ns, s.window_end_ns, id],
        )?;
        if n == 0 {
            return Err(Error::TraceNotFound(id));
        }
        if let (Some(a), Some(b)) = (s.window_start_ns, s.window_end_ns) {
            if b > a {
                self.record_analysis_window(id, a, b, s.frames, s.state == model::AnalysisStatus::Done)?;
            }
        }
        Ok(())
    }

    /// Set only the analysis status (`TraceMeta::analysis.state`): a run over an explicit window, which leaves the
    /// default window as it is.
    pub fn set_analysis_status(&mut self, id: TraceId, status: model::AnalysisStatus) -> Result<()> {
        let n = self.conn.execute("UPDATE traces SET analysis_state = ? WHERE trace_id = ?", params![status.as_str(), id])?;
        if n == 0 {
            return Err(Error::TraceNotFound(id));
        }
        Ok(())
    }

    /// Record an analysis run's window `[start_ns, end_ns)` (`done`: the run finished). One row per window: a run
    /// over the same window replaces its row (a finished run marks it done; a new unfinished run over a window
    /// done before keeps it done, as the append-only analysis only adds to it).
    pub fn record_analysis_window(&mut self, id: TraceId, start_ns: f64, end_ns: f64, frames: u32, done: bool) -> Result<()> {
        let tx = self.conn.transaction()?;
        let was_done: bool = tx
            .prepare_cached(
                "SELECT coalesce(bool_or(done), false) FROM analysis_windows
                 WHERE trace_id = ? AND abs(start_ns - ?) < 1 AND abs(end_ns - ?) < 1",
            )?
            .query_row(params![id, start_ns, end_ns], |r| r.get(0))?;
        tx.execute(
            "DELETE FROM analysis_windows WHERE trace_id = ? AND abs(start_ns - ?) < 1 AND abs(end_ns - ?) < 1",
            params![id, start_ns, end_ns],
        )?;
        tx.execute("INSERT INTO analysis_windows VALUES (?, ?, ?, ?, ?)", params![id, start_ns, end_ns, frames, done || was_done])?;
        tx.commit()?;
        Ok(())
    }

    /// Forget the trace's analysed windows (the analysed data itself stays).
    pub fn clear_analysis_windows(&mut self, id: TraceId) -> Result<()> {
        self.conn.execute("DELETE FROM analysis_windows WHERE trace_id = ?", params![id])?;
        Ok(())
    }

    /// Every analysis run's window `(start_ns, end_ns, done)`, in start order.
    pub fn analysis_window_rows(&self, id: TraceId) -> Result<Vec<(f64, f64, bool)>> {
        Ok(self
            .conn
            .prepare_cached("SELECT start_ns, end_ns, done FROM analysis_windows WHERE trace_id = ? ORDER BY start_ns, end_ns")?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<duckdb::Result<_>>()?)
    }

    /// Fill `AnalysisState::windows`, `partial`, `occupancy_end_ns` and `hotspot_windows` of these metas.
    pub(crate) fn fill_analysis_windows(&self, metas: &mut [model::TraceMeta]) -> Result<()> {
        if metas.is_empty() {
            return Ok(());
        }
        let one = (metas.len() == 1).then(|| metas[0].id);
        let wanted = |sql: &str| -> String {
            match one {
                Some(id) => format!("{sql} WHERE trace_id = {id}"),
                None => sql.to_string(),
            }
        };
        let mut windows: HashMap<TraceId, Vec<(f64, f64, bool)>> = HashMap::new();
        let mut st = self.conn.prepare(&wanted("SELECT trace_id, start_ns, end_ns, done FROM analysis_windows"))?;
        for r in st.query_map([], |r| Ok((r.get::<_, TraceId>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))? {
            let (t, w) = r?;
            windows.entry(t).or_default().push(w);
        }
        let mut occ: HashMap<TraceId, f64> = HashMap::new();
        let mut st = self.conn.prepare(&format!("{} GROUP BY trace_id", wanted("SELECT trace_id, min(checked_end_ns) FROM shader_occupancy")))?;
        for r in st.query_map([], |r| Ok((r.get::<_, TraceId>(0)?, r.get::<_, Option<f64>>(1)?)))? {
            if let (t, Some(e)) = r? {
                occ.insert(t, e);
            }
        }
        let mut hot: HashMap<TraceId, Vec<(f64, f64)>> = HashMap::new();
        let sql = match one {
            Some(id) => format!(
                "SELECT DISTINCT trace_id, window_start_ns, window_end_ns FROM hotspot_shaders WHERE trace_id = {id}
                 UNION SELECT DISTINCT trace_id, window_start_ns, window_end_ns FROM shader_line_shaders WHERE trace_id = {id}"
            ),
            None => "SELECT DISTINCT trace_id, window_start_ns, window_end_ns FROM hotspot_shaders
                     UNION SELECT DISTINCT trace_id, window_start_ns, window_end_ns FROM shader_line_shaders"
                .to_string(),
        };
        let mut st = self.conn.prepare(&sql)?;
        for r in st.query_map([], |r| Ok((r.get::<_, TraceId>(0)?, (r.get(1)?, r.get(2)?))))? {
            let (t, w) = r?;
            hot.entry(t).or_default().push(w);
        }
        for m in metas {
            let rows = windows.remove(&m.id).unwrap_or_default();
            let all = model::merge_spans(rows.iter().map(|w| (w.0, w.1)));
            let done = model::merge_spans(rows.iter().filter(|w| w.2).map(|w| (w.0, w.1)));
            m.analysis.partial = model::subtract_spans(&all, &done);
            m.analysis.windows = all;
            m.analysis.occupancy_end_ns = occ.get(&m.id).copied();
            let mut h = hot.remove(&m.id).unwrap_or_default();
            h.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
            h.dedup_by(|a, b| (a.0 - b.0).abs() < 1.0 && (a.1 - b.1).abs() < 1.0);
            m.analysis.hotspot_windows = h.into_iter().map(|(s, e)| model::AnalysedSpan { start_ns: s, end_ns: e }).collect();
        }
        Ok(())
    }

    /// Replace the trace's resolved breakdown metrics (in `BREAKDOWN_METRICS` order).
    pub fn set_breakdown_metrics(&mut self, id: TraceId, v: &[ResolvedMetric]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM breakdown_metrics WHERE trace_id = ?", params![id])?;
        {
            let mut app = tx.appender("breakdown_metrics")?;
            for (i, m) in v.iter().enumerate() {
                app.append_row(params![
                    id,
                    i as u32,
                    m.name,
                    m.group,
                    m.unit,
                    m.key.metric_index,
                    m.key.sub_index,
                    m.full_id
                ])?;
            }
            app.flush()?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Replace the trace's shader-profiler stall types.
    pub fn set_stall_types(&mut self, id: TraceId, v: &[StallType]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM stall_types WHERE trace_id = ?", params![id])?;
        {
            let mut app = tx.appender("stall_types")?;
            for t in v {
                let [r, g, b, a] = t.color;
                app.append_row(params![id, t.index, t.name, t.short_name, r, g, b, a])?;
            }
            app.flush()?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Replace the trace's shader catalog; display names are resolved from the metric catalog
    /// (`refresh_shader_names`).
    pub fn set_shaders(&mut self, id: TraceId, v: &[ShaderInfo]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM shaders WHERE trace_id = ?", params![id])?;
        {
            let mut app = tx.appender("shaders")?;
            for s in v {
                let pipelines = serde_json::to_string(&s.pipelines)?;
                let display = (!s.display_name.is_empty()).then_some(s.display_name.as_str());
                app.append_row(params![id, s.index, s.name, s.stage, s.file, pipelines, display])?;
            }
            app.flush()?;
        }
        tx.commit()?;
        self.refresh_shader_names(id)
    }

    /// Append the stall analysis of some actions (one transaction). Actions already analysed are
    /// skipped, so a resumed run never doubles rows.
    pub fn insert_action_stalls(&mut self, id: TraceId, v: &[ActionStallRecord]) -> Result<()> {
        let (Some(lo), Some(hi)) = (v.iter().map(|r| r.action_id).min(), v.iter().map(|r| r.action_id).max()) else {
            return Ok(());
        };
        let existing: HashSet<u32> = self
            .conn
            .prepare_cached("SELECT action_id FROM analysed_actions WHERE trace_id = ? AND action_id BETWEEN ? AND ?")?
            .query_map(params![id, lo, hi], |r| r.get(0))?
            .collect::<duckdb::Result<_>>()?;
        let mut seen = existing;
        let fresh: Vec<&ActionStallRecord> = v.iter().filter(|r| seen.insert(r.action_id)).collect();
        if fresh.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut app = tx.appender("analysed_actions")?;
            for r in &fresh {
                let total: u64 = r.shaders.iter().map(|s| u64::from(s.samples)).sum();
                // per stall type, summed over shaders: what the timeline buffers read
                let mut counts: Vec<u32> = Vec::new();
                for s in &r.shaders {
                    for &(t, n) in &s.reasons {
                        let t = t as usize;
                        if t >= 256 {
                            continue;
                        }
                        if counts.len() <= t {
                            counts.resize(t + 1, 0);
                        }
                        counts[t] = counts[t].saturating_add(n);
                    }
                }
                let top = counts
                    .iter()
                    .enumerate()
                    .filter(|(_, n)| **n > 0)
                    .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(&a.0)))
                    .map(|(t, _)| t as u8);
                let blob: Vec<u8> = counts.iter().flat_map(|n| n.to_le_bytes()).collect();
                app.append_row(params![id, r.action_id, total.min(u64::from(u32::MAX)) as u32, r.mixed, top, blob])?;
            }
            app.flush()?;
        }
        {
            let mut app = tx.appender("action_shader_samples")?;
            for r in &fresh {
                for s in &r.shaders {
                    app.append_row(params![id, r.action_id, s.shader_index, s.samples])?;
                }
            }
            app.flush()?;
        }
        {
            let mut app = tx.appender("action_stalls")?;
            for r in &fresh {
                for s in &r.shaders {
                    for &(t, n) in &s.reasons {
                        app.append_row(params![id, r.action_id, s.shader_index, t, n])?;
                    }
                }
            }
            app.flush()?;
        }
        tx.commit()?;
        Ok(())
    }

    // ------------------------------------------------------------------------------------------
    // reads used by the analyze job (resume)
    // ------------------------------------------------------------------------------------------

    /// Resolved breakdown metrics of the trace, in `BREAKDOWN_METRICS` order (empty before analysis).
    pub fn breakdown_metrics(&self, id: TraceId) -> Result<Vec<ResolvedMetric>> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT name, grp, unit, metric_index, sub_index, full_id FROM breakdown_metrics WHERE trace_id = ? ORDER BY pos",
            )?
            .query_map(params![id], |r| {
                Ok(ResolvedMetric {
                    name: r.get(0)?,
                    group: r.get(1)?,
                    unit: r.get(2)?,
                    key: MetricKey { metric_index: r.get(3)?, sub_index: r.get(4)? },
                    full_id: r.get(5)?,
                })
            })?
            .collect::<duckdb::Result<_>>()?)
    }

    /// Ids of the actions whose stalls were analysed, ascending.
    pub fn stall_analysed_actions(&self, id: TraceId) -> Result<Vec<u32>> {
        Ok(self
            .conn
            .prepare_cached("SELECT action_id FROM analysed_actions WHERE trace_id = ? ORDER BY action_id")?
            .query_map(params![id], |r| r.get(0))?
            .collect::<duckdb::Result<_>>()?)
    }

    /// Ids of the actions holding an exact value row (a value or a recorded "no value") for `key`.
    pub fn exact_value_actions(&self, id: TraceId, key: MetricKey) -> Result<Vec<u32>> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT action_id FROM action_values WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND exact",
            )?
            .query_map(params![id, key.metric_index, key.sub_index], |r| r.get(0))?
            .collect::<duckdb::Result<_>>()?)
    }

    /// True when `key` is a ratio breakdown metric of the trace (`model::BreakdownMetric::ratio`): its zero
    /// samples / values mean "nothing to measure" and are not averaged in.
    pub fn is_ratio_key(&self, id: TraceId, key: MetricKey) -> Result<bool> {
        let name: Option<String> = self
            .conn
            .prepare_cached("SELECT name FROM breakdown_metrics WHERE trace_id = ? AND metric_index = ? AND sub_index = ? LIMIT 1")?
            .query_row(params![id, key.metric_index, key.sub_index], |r| r.get(0))
            .optional()?;
        Ok(name.is_some_and(|n| model::is_ratio_metric(&n)))
    }

    /// `(sample count, latest sample end)` stored for one metric series.
    pub fn series_extent(&self, id: TraceId, key: MetricKey) -> Result<(u64, Option<f64>)> {
        let (n, end): (i64, Option<f64>) = self
            .conn
            .prepare_cached("SELECT count(*), max(end_ns) FROM samples WHERE trace_id = ? AND metric_index = ? AND sub_index = ?")?
            .query_row(params![id, key.metric_index, key.sub_index], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok((n.max(0) as u64, end))
    }

    // ------------------------------------------------------------------------------------------
    // reads (UI)
    // ------------------------------------------------------------------------------------------

    /// Shader-profiler stall types of the trace, by index (empty before analysis).
    pub fn stall_types(&self, id: TraceId) -> Result<Vec<StallType>> {
        Ok(self
            .conn
            .prepare_cached("SELECT idx, name, short_name, r, g, b, a FROM stall_types WHERE trace_id = ? ORDER BY idx")?
            .query_map(params![id], |r| {
                Ok(StallType {
                    index: r.get(0)?,
                    name: r.get(1)?,
                    short_name: r.get(2)?,
                    color: [r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?],
                })
            })?
            .collect::<duckdb::Result<_>>()?)
    }

    /// The analysed device's shader catalog, by index.
    pub fn shaders(&self, id: TraceId) -> Result<Vec<ShaderInfo>> {
        let rows: Vec<(u32, String, String, String, String, Option<String>)> = self
            .conn
            .prepare_cached("SELECT idx, name, stage, file, pipelines, display_name FROM shaders WHERE trace_id = ? ORDER BY idx")?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<duckdb::Result<_>>()?;
        rows.into_iter()
            .map(|(index, name, stage, file, p, d)| {
                Ok(ShaderInfo { index, name, stage, file, pipelines: serde_json::from_str(&p)?, display_name: d.unwrap_or_default() })
            })
            .collect()
    }

    /// Stall scale of a trace whose clock metric key is `clock` (from `breakdown_metrics`), in one query:
    /// the GPU name and the median clock over the actions with a clock value. Also returns the clock key
    /// when there is a clock (`None` when the analysis predates the clock or no action has a value).
    fn scale_of(&self, id: TraceId, clock: Option<MetricKey>) -> Result<(StallScale, Option<MetricKey>)> {
        let (mi, si) = clock.map_or((None, None), |k| (Some(k.metric_index), Some(k.sub_index)));
        let row: Option<(Option<String>, Option<f64>)> = self
            .conn
            .prepare_cached(
                "SELECT gpu_name, (SELECT median(value) FROM action_values
                                   WHERE trace_id = ?1 AND metric_index = ?2 AND sub_index = ?3 AND value > 0)
                 FROM traces WHERE trace_id = ?1",
            )?
            .query_row(params![id, mi, si], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let (gpu, median) = row.ok_or(Error::TraceNotFound(id))?;
        let scale = StallScale::for_gpu(gpu.as_deref(), median);
        let key = if scale.has_cycles() { clock } else { None };
        Ok((scale, key))
    }

    /// `get_stall_scale`: how the trace's PM stall metrics turn into cycles (SM count from the GPU name,
    /// median SM clock over the analysed actions from `model::CLOCK_METRIC`).
    pub fn stall_scale(&self, id: TraceId) -> Result<StallScale> {
        let key: Option<MetricKey> = self
            .conn
            .prepare_cached("SELECT metric_index, sub_index FROM breakdown_metrics WHERE trace_id = ? AND grp = ? LIMIT 1")?
            .query_row(params![id, model::CLOCK_GROUP], |r| Ok(MetricKey { metric_index: r.get(0)?, sub_index: r.get(1)? }))
            .optional()?;
        Ok(self.scale_of(id, key)?.0)
    }

    /// One pass over a frame range (inclusive; `None` = all): stats across frames of every resolved
    /// breakdown metric (per frame, the pass's actions duration-weighted, as in `pass_stats`), and the
    /// shader-profiler samples of its analysed actions summed per shader and stall type.
    ///
    /// Stall metrics, when the trace has a clock: per frame, the sum over the pass's actions of
    /// `model::stall_cycles(value, duration, clock, SMs)` with the action's own clock (else the median
    /// clock of the pass's actions in range, else the trace median); `elapsed_cycles` = per frame
    /// Σ duration × clock × SMs over the actions holding stall values; `stall_scale.clock_mhz` = that pass
    /// median. Without a clock they stay duration-weighted warps (analyses made before the clock).
    ///
    /// The pass's per-action rows (actions × metrics: 27k for 500 frames × 55 metrics) are read once and
    /// aggregated here: per-frame values and stats in SQL with the clock join measured ~6 ms slower, and
    /// the trace-wide median clock ~1.6 ms (only read when the pass has stall values but no clock).
    pub fn pass_breakdown(&self, id: TraceId, pass_key: u32, frames: Option<(u32, u32)>) -> Result<PassBreakdown> {
        self.pass_breakdown_in(id, pass_key, frames, None)
    }

    /// [`Self::pass_breakdown`] over the pass's actions in the frame range that overlap `window` (`[t0, t1)` ns;
    /// `None` = no time filter): a precise time selection.
    pub fn pass_breakdown_in(&self, id: TraceId, pass_key: u32, frames: Option<(u32, u32)>, window: Option<(f64, f64)>) -> Result<PassBreakdown> {
        self.pass_breakdown_slice(id, pass_key, frames, window, None)
    }

    /// [`Self::pass_breakdown_in`] over a slice of every instance: `slice = (a, b)`, fractions of the instance's
    /// duration (`0 ≤ a < b ≤ 1`; the whole instance or an invalid slice = `None`). Each instance counts over
    /// `[start + a·d, start + b·d)` with Nsight's value of each metric over that span (`PassBreakdown::clipped_spans`;
    /// missing values are `pending`), so a part of the pass selected in one frame gets stats over every frame. Its
    /// profiler samples (per shader) still cover the whole instances.
    pub fn pass_breakdown_slice(
        &self,
        id: TraceId,
        pass_key: u32,
        frames: Option<(u32, u32)>,
        window: Option<(f64, f64)>,
        slice: Option<(f64, f64)>,
    ) -> Result<PassBreakdown> {
        let slice = slice.and_then(model::pass_slice);
        let (f0, f1) = frame_bounds(frames);
        let (w0, w1) = crate::window_bounds(window);
        let gpu: Option<Option<String>> = self
            .conn
            .prepare_cached("SELECT gpu_name FROM traces WHERE trace_id = ?")?
            .query_row(params![id], |r| r.get(0))
            .optional()?;
        let gpu = gpu.ok_or(Error::TraceNotFound(id))?;
        let mut resolved = self.breakdown_metrics(id)?;
        let clock_key = resolved.iter().find(|m| m.group == model::CLOCK_GROUP).map(|m| m.key);
        resolved.retain(|m| m.group != model::CLOCK_GROUP);
        let stall_keys: HashSet<MetricKey> = resolved.iter().filter(|m| m.group == "stalls").map(|m| m.key).collect();
        let pipe_keys: HashSet<MetricKey> = resolved.iter().filter(|m| model::is_pipe_cycle_metric(&m.name)).map(|m| m.key).collect();
        let count_keys: HashSet<MetricKey> = resolved.iter().filter(|m| model::is_count_metric(&m.name)).map(|m| m.key).collect();
        let mut pipe_cycles: Vec<model::PipeCycles> = Vec::new();
        let mut issue_cycles: Option<model::PipeCycles> = None;
        let mut scale = StallScale::for_gpu(gpu.as_deref(), None);
        const PASS_ACTIONS: &str =
            "SELECT id, frame FROM actions WHERE trace_id = ?1 AND pass_key = ?2 AND frame BETWEEN ?3 AND ?4 AND end_ns > ?5 AND start_ns < ?6";
        // stall-analysed actions of the pass in range: (id, mixed)
        let analysed: Vec<(u32, bool)> = self
            .conn
            .prepare_cached(&format!(
                "WITH a AS ({PASS_ACTIONS})
                 SELECT x.action_id, x.mixed FROM analysed_actions x JOIN a ON x.action_id = a.id WHERE x.trace_id = ?1"
            ))?
            .query_map(params![id, pass_key, f0, f1, w0, w1], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<duckdb::Result<_>>()?;
        let mut found: HashMap<MetricKey, model::Stats> = HashMap::new();
        let mut elapsed_cycles = None;
        let mut clipped_spans: Vec<(f64, f64)> = Vec::new();
        let mut pending = 0u32;
        let mut pending_lanes: Vec<model::LaneSpec> = Vec::new();
        // PM stall cycles per stall metric over the pass's stall-analysed actions (for the per-shader split)
        let mut pm_totals: Vec<(&str, f64)> = Vec::new();
        if !resolved.is_empty() {
            let mut keys: Vec<MetricKey> = resolved.iter().map(|m| m.key).collect();
            keys.extend(clock_key);
            let (mis, sis) = key_lists(&keys);
            let shown = self.shown_value_filter(id)?;
            let mut st = self.conn.prepare_cached(&format!(
                "WITH a AS (SELECT id, frame, end_ns - start_ns AS dur FROM actions
                            WHERE trace_id = ?1 AND pass_key = ?2 AND frame BETWEEN ?3 AND ?4 AND end_ns > ?5 AND start_ns < ?6)
                 SELECT a.frame, a.dur, v.action_id, v.metric_index, v.sub_index, v.value
                 FROM action_values v JOIN a ON v.action_id = a.id
                 WHERE v.trace_id = ?1 AND v.value IS NOT NULL AND {shown} AND v.metric_index IN ({mis}) AND v.sub_index IN ({sis})"
            ))?;
            // (frame, dur, action, key, value)
            let mut rows: Vec<model::PassValueRow> = Vec::new();
            for b in stream_batches(&mut st, params![id, pass_key, f0, f1, w0, w1])? {
                let b = b?;
                let c = Cols::new(&b);
                let (fr, du, ac, mi, si, va) = (c.u32(0)?, c.f64(1)?, c.u32(2)?, c.u32(3)?, c.u32(4)?, c.f64(5)?);
                rows.reserve(fr.len());
                for i in 0..fr.len() {
                    let key = MetricKey { metric_index: mi.value(i), sub_index: si.value(i) };
                    rows.push((fr.value(i), du.value(i), ac.value(i), key, va.value(i)));
                }
            }
            // a slice of each instance: Nsight's values over the slice's span replace the whole instance's
            if let Some((s0, s1)) = slice {
                let acts: Vec<(u32, u32, f64, f64)> = self
                    .conn
                    // the instances inside the analysis windows, as the whole-instance values (bounded by its budget)
                    .prepare_cached(
                        "SELECT a.id, a.frame, a.start_ns, a.end_ns FROM actions a
                         WHERE a.trace_id = ?1 AND a.pass_key = ?2 AND a.frame BETWEEN ?3 AND ?4 AND a.end_ns > ?5 AND a.start_ns < ?6
                           AND EXISTS (SELECT 1 FROM analysis_windows w
                                       WHERE w.trace_id = a.trace_id AND a.start_ns >= w.start_ns AND a.start_ns < w.end_ns)
                         ORDER BY a.start_ns",
                    )?
                    .query_map(params![id, pass_key, f0, f1, w0, w1], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                    .collect::<duckdb::Result<_>>()?;
                let mut owners: Vec<(u32, u32)> = Vec::with_capacity(acts.len());
                for (action, frame, start, end) in acts {
                    let d = end - start;
                    if d > 0.0 {
                        clipped_spans.push((start + s0 * d, start + s1 * d));
                        owners.push((action, frame));
                    }
                }
                rows.clear();
                let local = self.local_exact_metrics(id)?;
                for k in &keys {
                    let vals = self.exact_range_values(id, k.metric_index, k.sub_index, &clipped_spans, &local)?;
                    let mut missing = 0u32;
                    for (i, v) in vals.into_iter().enumerate() {
                        match v {
                            Some(Some(v)) if v.is_finite() => rows.push((owners[i].1, clipped_spans[i].1 - clipped_spans[i].0, owners[i].0, *k, v)),
                            Some(_) => {}
                            None => missing += 1,
                        }
                    }
                    if missing > 0 {
                        pending += missing;
                        pending_lanes.push(model::LaneSpec { metric_index: k.metric_index, sub_index: k.sub_index, scale: model::LaneScale::None });
                    }
                }
            }
            // the clock: median of the pass's own actions, else the trace's (no clock value in range)
            let clock = clock_key.and_then(|ck| match model::pass_clock(&rows, ck) {
                Some(c) => Some(c),
                None => self.scale_of(id, Some(ck)).ok().and_then(|x| x.0.clock_mhz),
            });
            scale = StallScale::for_gpu(gpu.as_deref(), clock);
            let cycles = match (clock_key, scale.clock_mhz) {
                (Some(k), Some(c)) if !stall_keys.is_empty() => Some((k, c)),
                _ => None,
            };
            let mut agg = model::aggregate_pass_frames(&rows, &keys, &stall_keys, &pipe_keys, &count_keys, cycles, scale.sms());
            elapsed_cycles = agg.elapsed.take().and_then(model::stats_of);
            if cycles.is_some() {
                // math pipes: medians across frames of busy cycles, lane ratios and instruction counts
                let busy = |k: MetricKey| agg.pipe_cycles.get(&k).cloned().and_then(model::stats_of).map(|st| (st.median, Some(st)));
                let value = |k: MetricKey| agg.per_key.get(&k).cloned().and_then(model::stats_of).map(|st| st.median);
                (issue_cycles, pipe_cycles) = model::pipe_rows(&resolved, elapsed_cycles.map(|s| s.median), &busy, &value);
            }
            if let Some(c) = cycles {
                let set: HashSet<u32> = analysed.iter().map(|a| a.0).collect();
                let pm = model::pm_stall_cycles(&rows, &stall_keys, c, scale.sms(), |a| set.contains(&a));
                pm_totals = resolved.iter().filter_map(|m| pm.get(&m.key).map(|&v| (m.name.as_str(), v))).collect();
            }
            found = agg.per_key.into_iter().filter_map(|(k, v)| model::stats_of(v).map(|s| (k, s))).collect();
        }
        let cycles = scale.has_cycles() && clock_key.is_some() && !stall_keys.is_empty();
        let stall_types = self.stall_types(id)?;
        let by_type = model::pm_cycles_by_type(&stall_types, pm_totals);
        let metrics = resolved
            .into_iter()
            .map(|m| {
                let unit = if cycles && m.group == "stalls" { scale.cycle_unit.clone() } else { m.unit };
                BreakdownMetricStats { stats: found.get(&m.key).copied(), key: m.key, group: m.group, name: m.name, unit }
            })
            .collect();

        let (actions_analysed, mixed) = (analysed.len() as i64, analysed.iter().any(|a| a.1));
        // frames in range where the pass ran inside the analysis window
        let frames_analysed: i64 = self
            .conn
            .prepare_cached(
                "SELECT count(DISTINCT a.frame) FROM actions a
                 WHERE a.trace_id = ?1 AND a.pass_key = ?2 AND a.frame BETWEEN ?3 AND ?4 AND a.end_ns > ?5 AND a.start_ns < ?6
                   AND EXISTS (SELECT 1 FROM analysis_windows w
                               WHERE w.trace_id = a.trace_id AND a.start_ns >= w.start_ns AND a.start_ns < w.end_ns)",
            )?
            .query_row(params![id, pass_key, f0, f1, w0, w1], |r| r.get(0))?;
        let totals: Vec<(u32, u64)> = self
            .conn
            .prepare_cached(&format!(
                "WITH a AS ({PASS_ACTIONS})
                 SELECT shader_index, sum(samples)::BIGINT FROM action_shader_samples
                 WHERE trace_id = ?1 AND action_id IN (SELECT id FROM a) GROUP BY shader_index"
            ))?
            .query_map(params![id, pass_key, f0, f1, w0, w1], |r| Ok((r.get(0)?, r.get::<_, i64>(1)?.max(0) as u64)))?
            .collect::<duckdb::Result<_>>()?;
        let reasons: Vec<(u32, u32, u64)> = self
            .conn
            .prepare_cached(&format!(
                "WITH a AS ({PASS_ACTIONS})
                 SELECT shader_index, type_index, sum(samples)::BIGINT FROM action_stalls
                 WHERE trace_id = ?1 AND action_id IN (SELECT id FROM a) GROUP BY shader_index, type_index"
            ))?
            .query_map(params![id, pass_key, f0, f1, w0, w1], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)?.max(0) as u64)))?
            .collect::<duckdb::Result<_>>()?;
        let shaders = self.shaders(id)?;
        let mut stalls = shader_stalls(&shaders, &totals, &reasons);
        model::apply_est_cycles(&mut stalls, &by_type);
        Ok(PassBreakdown {
            pass_key,
            metrics,
            stall_scale: scale,
            elapsed_cycles,
            pipe_cycles,
            issue_cycles,
            samples: stalls.iter().map(|s| s.samples).sum(),
            stalls,
            stall_types,
            frames_analysed: frames_analysed.clamp(0, u32::MAX as i64) as u32,
            actions_analysed: actions_analysed.clamp(0, u32::MAX as i64) as u32,
            mixed,
            clipped_spans,
            pending,
            pending_lanes,
        })
    }

    /// `get_range_stall_cycles`: SM cycles of all work in `[t0, t1)` (`model::integrate_range`): elapsed SM-cycles,
    /// cycles per stall reason, issuing cycles, pipe busy cycles, from Nsight's value of each input over the whole
    /// range (docs/ALL_METRICS.md "Nsight-exact values"; a checked stall metric may come from its samples, equal to
    /// it). Until every input is stored the result is empty with `pending` > 0 and the lanes to ask for.
    pub fn range_stall_cycles(&self, id: TraceId, t0: f64, t1: f64) -> Result<model::RangeCycles> {
        if !(t0.is_finite() && t1.is_finite() && t1 > t0) {
            return Err(Error::Invalid(format!("empty or invalid range [{t0}, {t1})")));
        }
        let gpu: Option<Option<String>> = self
            .conn
            .prepare_cached("SELECT gpu_name FROM traces WHERE trace_id = ?")?
            .query_row(params![id], |r| r.get(0))
            .optional()?;
        let gpu = gpu.ok_or(Error::TraceNotFound(id))?;
        let resolved: Vec<ResolvedMetric> = self
            .breakdown_metrics(id)?
            .into_iter()
            .filter(|m| m.group == "stalls" || m.group == model::CLOCK_GROUP || m.group == "pipes")
            .collect();
        let sm_count = gpu.as_deref().and_then(model::sm_count_for_gpu);
        if resolved.is_empty() {
            return Ok(model::integrate_range(&[], &[], None, sm_count, t0, t1));
        }
        // one input row per key: Nsight's value over the whole range (no value: left out, as a ratio's 0/0)
        let mut rows: Vec<model::RangeSampleRow> = Vec::new();
        let mut pending_lanes: Vec<model::LaneSpec> = Vec::new();
        for m in &resolved {
            match self.exact_range_value(id, m.key.metric_index, m.key.sub_index, t0, t1)? {
                Some(Some(v)) if v.is_finite() => rows.push((m.key, t0, t1, v)),
                Some(_) => {}
                None => pending_lanes.push(model::LaneSpec { metric_index: m.key.metric_index, sub_index: m.key.sub_index, scale: model::LaneScale::None }),
            }
        }
        if !pending_lanes.is_empty() {
            let mut out = model::integrate_range(&[], &[], None, sm_count, t0, t1);
            out.pending = pending_lanes.len() as u32;
            out.pending_lanes = pending_lanes;
            return Ok(out);
        }
        let clock_key = resolved.iter().find(|m| m.group == model::CLOCK_GROUP).map(|m| m.key);
        // without Nsight's clock over the range (no value there): the trace median clock
        let fallback = match clock_key {
            Some(ck) if rows.iter().any(|r| r.0 == ck && r.3 > 0.0) => None,
            Some(ck) => self.scale_of(id, Some(ck))?.0.clock_mhz,
            None => None,
        };
        Ok(model::integrate_range(&rows, &resolved, fallback, sm_count, t0, t1))
    }

    /// Shader-profiler samples of one action.
    pub fn action_stalls(&self, id: TraceId, action: u32) -> Result<ActionStalls> {
        let head: Option<(u32, bool)> = self
            .conn
            .prepare_cached("SELECT samples, mixed FROM analysed_actions WHERE trace_id = ? AND action_id = ?")?
            .query_row(params![id, action], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((samples, mixed)) = head else {
            return Ok(ActionStalls {
                action_id: action,
                analysed: false,
                mixed: false,
                samples: 0,
                stalls: Vec::new(),
                stall_scale: StallScale::default(),
            });
        };
        let totals: Vec<(u32, u64)> = self
            .conn
            .prepare_cached("SELECT shader_index, samples FROM action_shader_samples WHERE trace_id = ? AND action_id = ?")?
            .query_map(params![id, action], |r| Ok((r.get(0)?, u64::from(r.get::<_, u32>(1)?))))?
            .collect::<duckdb::Result<_>>()?;
        let reasons: Vec<(u32, u32, u64)> = self
            .conn
            .prepare_cached("SELECT shader_index, type_index, samples FROM action_stalls WHERE trace_id = ? AND action_id = ?")?
            .query_map(params![id, action], |r| Ok((r.get(0)?, r.get(1)?, u64::from(r.get::<_, u32>(2)?))))?
            .collect::<duckdb::Result<_>>()?;
        let shaders = self.shaders(id)?;
        let mut stalls = shader_stalls(&shaders, &totals, &reasons);
        let (stall_scale, pm) = self.action_stall_cycles(id, action)?;
        model::apply_est_cycles(&mut stalls, &model::pm_cycles_by_type(&self.stall_types(id)?, pm.iter().map(|(n, c)| (n.as_str(), *c))));
        Ok(ActionStalls { action_id: action, analysed: true, mixed, samples: u64::from(samples), stalls, stall_scale })
    }

    /// PM stall cycles of one action per stall metric (`model::stall_cycles` with the action's own clock,
    /// else the trace median), and the scale used. Empty without a clock.
    pub fn action_stall_cycles(&self, id: TraceId, action: u32) -> Result<(StallScale, Vec<(String, f64)>)> {
        // (name, group, value, duration)
        let shown = self.shown_value_filter(id)?;
        let rows: Vec<(String, String, f64, f64)> = self
            .conn
            .prepare_cached(&format!(
                "SELECT b.name, b.grp, v.value, a.end_ns - a.start_ns FROM action_values v
                 JOIN breakdown_metrics b ON b.trace_id = v.trace_id AND b.metric_index = v.metric_index AND b.sub_index = v.sub_index
                 JOIN actions a ON a.trace_id = v.trace_id AND a.id = v.action_id
                 WHERE v.trace_id = ?1 AND v.action_id = ?2 AND v.value IS NOT NULL AND {shown} AND b.grp IN ('stalls', ?3)",
            ))?
            .query_map(params![id, action, model::CLOCK_GROUP], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<duckdb::Result<_>>()?;
        let own = rows.iter().find(|r| r.1 == model::CLOCK_GROUP && r.2 > 0.0).map(|r| r.2);
        let scale = match own {
            Some(c) => {
                let gpu: Option<String> = self
                    .conn
                    .prepare_cached("SELECT gpu_name FROM traces WHERE trace_id = ?")?
                    .query_row(params![id], |r| r.get(0))
                    .optional()?
                    .flatten();
                StallScale::for_gpu(gpu.as_deref(), Some(c))
            }
            None => self.stall_scale(id)?,
        };
        let Some(clock) = scale.clock_mhz else { return Ok((scale, Vec::new())) };
        let pm = rows
            .iter()
            .filter(|r| r.1 == "stalls")
            .map(|r| (r.0.clone(), model::stall_cycles(r.2, r.3, clock, scale.sms())))
            .collect();
        Ok((scale, pm))
    }

    /// `model::pack_action_stall_bars` layout: one record per stall-analysed action, in id order.
    /// Reads the per-action type counts stored at insert time (no aggregation over `action_stalls`).
    pub fn action_stall_bars_packed(&self, id: TraceId) -> Result<Vec<u8>> {
        let mut st = self.conn.prepare_cached(
            "SELECT action_id, samples, mixed::UINTEGER, type_counts FROM analysed_actions WHERE trace_id = ? ORDER BY action_id",
        )?;
        let mut rows: Vec<(u32, u32, bool, Vec<u32>)> = Vec::new();
        for b in stream_batches(&mut st, params![id])? {
            let b = b?;
            let c = Cols::new(&b);
            let (a, n, m, tc) = (c.u32(0)?, c.u32(1)?, c.u32(2)?, c.bin(3)?);
            rows.reserve(a.len());
            for i in 0..a.len() {
                rows.push((a.value(i), n.value(i), m.value(i) != 0, decode_counts(tc.value(i))));
            }
        }
        let declared = self.stall_types(id)?.len();
        let types = rows.iter().map(|r| r.3.len()).max().unwrap_or(0).max(declared);
        let bars: Vec<StallBar> = rows
            .into_iter()
            .map(|(action_id, samples, mixed, counts)| {
                let total: u64 = counts.iter().map(|&n| u64::from(n)).sum();
                let permille = (0..types)
                    .map(|t| {
                        let n = u64::from(counts.get(t).copied().unwrap_or(0));
                        if total == 0 { 0 } else { ((n * 1000 + total / 2) / total).min(1000) as u16 }
                    })
                    .collect();
                StallBar { action_id, samples, mixed, permille }
            })
            .collect();
        Ok(model::pack_action_stall_bars(types, &bars))
    }

    /// One `u8` per action in id order: index of the top stall type (most samples summed over shaders,
    /// ties to the lower index), `model::NO_STALL` when not analysed or without samples.
    pub fn stall_colors_packed(&self, id: TraceId) -> Result<Vec<u8>> {
        let n: Option<u32> = self
            .conn
            .prepare_cached("SELECT max(id) FROM actions WHERE trace_id = ?")?
            .query_row(params![id], |r| r.get(0))?;
        let Some(max_id) = n else { return Ok(Vec::new()) };
        let mut out = vec![model::NO_STALL; max_id as usize + 1];
        let mut st = self.conn.prepare_cached(
            "SELECT action_id, top_type::UINTEGER FROM analysed_actions WHERE trace_id = ? AND top_type IS NOT NULL",
        )?;
        for b in stream_batches(&mut st, params![id])? {
            let b = b?;
            let c = Cols::new(&b);
            let (a, t) = (c.u32(0)?, c.u32(1)?);
            for i in 0..a.len() {
                if let Some(slot) = out.get_mut(a.value(i) as usize) {
                    *slot = t.value(i).min(u32::from(model::NO_STALL)) as u8;
                }
            }
        }
        Ok(out)
    }

    /// All lanes of one timeline category over `[t0, t1)` in `buckets` equal buckets, packed with
    /// `model::pack_category_envelope` (min / mean / max per bucket per lane, NaN = no data). A value
    /// counts in every bucket its time range overlaps; the mean is weighted by overlap time; zero-length
    /// ranges count in the bucket holding their instant.
    /// `source`: `Action` = per-action exact values as steps, `Samples` = the metric series.
    /// "stallSamples" lanes are the stall types (% of each analysed action's samples) and always use
    /// actions. "shaders" lanes are the shaders resident in the range (`shader_envelope_packed`, always the
    /// occupancy series; the buffer ends with the lanes' shader indices). "stalls" lanes are scaled by
    /// `StallScale::rate_factor`: stall cycles per µs (GPU-wide, or per SM for an unknown GPU), warps when
    /// the trace has no clock.
    pub fn category_envelope(
        &self,
        id: TraceId,
        category: &str,
        t0: f64,
        t1: f64,
        buckets: u32,
        source: EnvelopeSource,
    ) -> Result<Vec<u8>> {
        let cat = model::category(category).ok_or_else(|| Error::Invalid(format!("unknown category \"{category}\"")))?;
        if cat.lanes_from_shaders {
            // "Shaders in flight": lanes = the shaders resident in the range, ids appended (always the series)
            return self.shader_envelope_packed(id, t0, t1, buckets);
        }
        let types = if cat.lanes_from_stall_types { self.stall_types(id)? } else { Vec::new() };
        // lane key → lane index
        let mut lanes: HashMap<MetricKey, usize> = HashMap::new();
        let lane_count = if cat.lanes_from_stall_types {
            types.len()
        } else {
            let resolved = self.breakdown_metrics(id)?;
            for (i, l) in cat.lanes.iter().enumerate() {
                if let Some(m) = resolved.iter().find(|m| m.name == l.metric) {
                    lanes.entry(m.key).or_insert(i);
                }
            }
            cat.lanes.len()
        };
        // ratio lanes: a 0 means "nothing to measure" (0/0), not a value to average in
        let ratio_lane: Vec<bool> = (0..lane_count).map(|i| cat.lanes.get(i).is_some_and(|l| model::is_ratio_metric(l.metric))).collect();
        let valid = buckets > 0 && t0.is_finite() && t1.is_finite() && t1 > t0;
        let nb = if valid { buckets } else { 0 };
        let w = if valid { (t1 - t0) / f64::from(buckets) } else { 0.0 };
        if nb == 0 || lane_count == 0 || (!cat.lanes_from_stall_types && lanes.is_empty()) {
            let values = vec![f32::NAN; nb as usize * lane_count * 3];
            return Ok(model::pack_category_envelope(lane_count as u32, nb, t0, w, &values));
        }
        let mut acc = Buckets::new(nb as usize, lane_count, t0, t1, w);
        if cat.lanes_from_stall_types {
            // type index → lane
            let lane_of: HashMap<u32, usize> = types.iter().enumerate().map(|(i, t)| (t.index, i)).collect();
            let mut st = self.conn.prepare_cached(
                "WITH a AS (SELECT id, start_ns, end_ns FROM actions WHERE trace_id = ?1 AND end_ns >= ?2 AND start_ns < ?3)
                 SELECT a.start_ns, a.end_ns, x.type_counts FROM analysed_actions x JOIN a ON x.action_id = a.id
                 WHERE x.trace_id = ?1 AND x.top_type IS NOT NULL",
            )?;
            let mut pct: Vec<(usize, f64)> = Vec::with_capacity(lane_count);
            for b in stream_batches(&mut st, params![id, t0, t1])? {
                let b = b?;
                let c = Cols::new(&b);
                let (s, e, tc) = (c.f64(0)?, c.f64(1)?, c.bin(2)?);
                for i in 0..s.len() {
                    let counts = decode_counts(tc.value(i));
                    let total: u64 = counts.iter().map(|&n| u64::from(n)).sum();
                    if total == 0 {
                        continue;
                    }
                    pct.clear();
                    for (&t, &lane) in &lane_of {
                        let n = counts.get(t as usize).copied().unwrap_or(0);
                        pct.push((lane, 100.0 * f64::from(n) / total as f64));
                    }
                    acc.add_values(s.value(i), e.value(i), &pct);
                }
            }
        } else {
            // "stalls": PM warps per SM → GPU-wide stall cycles per µs (× trace median clock × SMs), or per SM
            // when the GPU is unknown; warps as stored when the trace has no clock
            let k = if cat.id == "stalls" { self.stall_scale(id)?.rate_factor } else { 1.0 };
            let keys: Vec<MetricKey> = lanes.keys().copied().collect();
            let (mis, sis) = key_lists(&keys);
            let sql = match source {
                EnvelopeSource::Action => format!(
                    "WITH a AS (SELECT id, start_ns, end_ns FROM actions WHERE trace_id = ?1 AND end_ns >= ?2 AND start_ns < ?3),
                     v AS (SELECT action_id, metric_index, sub_index, value FROM action_values
                           WHERE trace_id = ?1 AND value IS NOT NULL AND metric_index IN ({mis}) AND sub_index IN ({sis}))
                     SELECT a.start_ns, a.end_ns, v.metric_index, v.sub_index, v.value FROM v JOIN a ON v.action_id = a.id"
                ),
                EnvelopeSource::Samples => format!(
                    "SELECT start_ns, end_ns, metric_index, sub_index, value FROM samples
                     WHERE trace_id = ?1 AND metric_index IN ({mis}) AND sub_index IN ({sis}) AND end_ns >= ?2 AND start_ns < ?3"
                ),
            };
            let mut st = self.conn.prepare_cached(&sql)?;
            for b in stream_batches(&mut st, params![id, t0, t1])? {
                let b = b?;
                let c = Cols::new(&b);
                let (s, e, mi, si, v) = (c.f64(0)?, c.f64(1)?, c.u32(2)?, c.u32(3)?, c.f64(4)?);
                let (s, e, mi, si, v) = (s.values(), e.values(), mi.values(), si.values(), v.values());
                let mut last: Option<(u32, u32, Option<usize>)> = None;
                for i in 0..s.len() {
                    let (m, sub) = (mi[i], si[i]);
                    // rows come in runs of one metric: cache the lane lookup
                    let lane = match last {
                        Some((lm, ls, l)) if lm == m && ls == sub => l,
                        _ => {
                            let l = lanes.get(&MetricKey { metric_index: m, sub_index: sub }).copied();
                            last = Some((m, sub, l));
                            l
                        }
                    };
                    if let Some(lane) = lane {
                        if v[i] == 0.0 && ratio_lane[lane] {
                            continue;
                        }
                        acc.add(s[i], e[i], lane, v[i] * k);
                    }
                }
            }
        }
        Ok(model::pack_category_envelope(lane_count as u32, nb, t0, w, &acc.finish()))
    }
}

/// `type_counts` BLOB → samples per stall type index.
fn decode_counts(b: &[u8]) -> Vec<u32> {
    b.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

/// Accumulator of one (bucket, lane): min, max, Σ value × overlap, Σ overlap, Σ value, count.
#[derive(Clone, Copy)]
struct Cell {
    min: f64,
    max: f64,
    sw: f64,
    ws: f64,
    s: f64,
    n: u32,
}

const EMPTY: Cell = Cell { min: f64::INFINITY, max: f64::NEG_INFINITY, sw: 0.0, ws: 0.0, s: 0.0, n: 0 };

/// Per (bucket, lane) min / max / overlap-weighted mean of time-ranged values. The mean falls back to
/// the plain mean when every value in the cell is a zero-length range.
pub(crate) struct Buckets {
    nb: usize,
    lanes: usize,
    t0: f64,
    t1: f64,
    w: f64,
    inv_w: f64,
    cells: Vec<Cell>,
}

impl Buckets {
    pub(crate) fn new(nb: usize, lanes: usize, t0: f64, t1: f64, w: f64) -> Self {
        Self { nb, lanes, t0, t1, w, inv_w: 1.0 / w, cells: vec![EMPTY; nb * lanes] }
    }

    #[inline]
    fn put(&mut self, at: usize, v: f64, ov: f64) {
        let c = &mut self.cells[at];
        c.min = c.min.min(v);
        c.max = c.max.max(v);
        c.sw += v * ov;
        c.ws += ov;
        c.s += v;
        c.n += 1;
    }

    #[inline]
    pub(crate) fn add(&mut self, start: f64, end: f64, lane: usize, v: f64) {
        // fast path: the range lies inside one bucket
        let x0 = (start - self.t0) * self.inv_w;
        if x0 >= 0.0 && end < self.t1 {
            let b = x0 as usize;
            if b < self.nb && end <= self.t0 + (b + 1) as f64 * self.w {
                self.put(b * self.lanes + lane, v, (end - start).max(0.0));
                return;
            }
        }
        self.add_values(start, end, &[(lane, v)]);
    }

    /// Add one time range carrying a value per lane (`(lane, value)`), split over the buckets it overlaps.
    fn add_values(&mut self, start: f64, end: f64, values: &[(usize, f64)]) {
        let point = start == end;
        let inside = (end > self.t0 && start < self.t1) || (point && start >= self.t0 && start < self.t1);
        if !inside {
            return;
        }
        let last = (self.nb - 1) as f64;
        let b0 = ((start - self.t0) / self.w).floor().clamp(0.0, last) as usize;
        let b1 = ((((end - self.t0) / self.w).ceil() - 1.0).clamp(0.0, last) as usize).max(b0);
        for b in b0..=b1 {
            let lo = self.t0 + b as f64 * self.w;
            let ov = end.min(lo + self.w) - start.max(lo);
            if ov > 0.0 || point {
                for &(lane, v) in values {
                    self.put(b * self.lanes + lane, v, ov.max(0.0));
                }
            }
        }
    }

    pub(crate) fn finish(self) -> Vec<f32> {
        let mut out = vec![f32::NAN; self.cells.len() * 3];
        for (i, c) in self.cells.iter().enumerate() {
            if c.n == 0 {
                continue;
            }
            let mean = if c.ws > 0.0 { c.sw / c.ws } else { c.s / f64::from(c.n) };
            out[i * 3] = c.min as f32;
            out[i * 3 + 1] = mean as f32;
            out[i * 3 + 2] = c.max as f32;
        }
        out
    }
}
