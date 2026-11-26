//! "Shaders in flight" (roadmap item 3): per-shader warp occupancy series of the analysis window (written by
//! the analysis job, non-zero samples only), and the reads behind `get_occupancy_shaders`,
//! `get_category_lanes("shaders")`, `get_shader_breakdown` and the MCP's `shaders_in_flight`.

use std::collections::{HashMap, HashSet};

use duckdb::{OptionalExt, params};
use model::{MetricKey, OccupancySample, OccupancyShader, ShaderBreakdown, ShadersInFlight, StallScale, TraceId};

use crate::arrow_cols::{Cols, stream_batches};
use crate::{Error, Result, Store, frame_bounds, int_list};

/// What the analysis job knows about one per-shader occupancy series (one row per shader, replaced on
/// every write; resume state of the series).
#[derive(Debug, Clone, PartialEq)]
pub struct ShaderOccupancyRecord {
    pub shader_index: u32,
    pub device_index: u32,
    /// The "Occupancy %" sub-metric.
    pub key: MetricKey,
    /// Catalog name (entry point + hash).
    pub name: String,
    pub full_id: String,
    /// Warp slots per SM.
    pub max_warps: f64,
    /// Samples of the series read so far: the `offset` of the next page.
    pub next_offset: u64,
    /// The series is read (and its non-zero samples stored) up to here, ns.
    pub checked_end_ns: f64,
    /// Non-zero samples stored.
    pub nonzero: u64,
    /// Highest sample stored, % of warp slots (0 when none).
    pub peak_pct: f64,
}

impl Store {
    /// Record one shader's occupancy progress and append the new non-zero samples `(start, end, % of warp
    /// slots)` read since the previous record, in one transaction (a series is resumed from
    /// `rec.next_offset`, so a crash between pages never doubles samples). Samples ≤ 0 are dropped.
    pub fn set_shader_occupancy(&mut self, id: TraceId, rec: &ShaderOccupancyRecord, samples: &[(f64, f64, f64)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM shader_occupancy WHERE trace_id = ? AND shader_index = ?", params![id, rec.shader_index])?;
        tx.execute(
            "INSERT INTO shader_occupancy VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                id,
                rec.shader_index,
                rec.device_index,
                rec.key.metric_index,
                rec.key.sub_index,
                rec.name,
                rec.full_id,
                rec.max_warps,
                rec.next_offset,
                rec.checked_end_ns,
                rec.nonzero,
                rec.peak_pct
            ],
        )?;
        {
            let mut app = tx.appender("shader_occupancy_samples")?;
            for &(s, e, v) in samples {
                if v > 0.0 && v.is_finite() {
                    app.append_row(params![id, rec.shader_index, s, e, v])?;
                }
            }
            app.flush()?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Occupancy series progress per shader (the analysis job's resume state), by shader index.
    pub fn shader_occupancy_state(&self, id: TraceId) -> Result<Vec<ShaderOccupancyRecord>> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT shader_index, device_index, metric_index, sub_index, name, full_id, max_warps, next_offset,
                        checked_end_ns, nonzero, peak_pct
                 FROM shader_occupancy WHERE trace_id = ? ORDER BY shader_index",
            )?
            .query_map(params![id], |r| {
                Ok(ShaderOccupancyRecord {
                    shader_index: r.get(0)?,
                    device_index: r.get(1)?,
                    key: MetricKey { metric_index: r.get(2)?, sub_index: r.get(3)? },
                    name: r.get(4)?,
                    full_id: r.get(5)?,
                    max_warps: r.get(6)?,
                    next_offset: r.get(7)?,
                    checked_end_ns: r.get(8)?,
                    nonzero: r.get(9)?,
                    peak_pct: r.get(10)?,
                })
            })?
            .collect::<duckdb::Result<_>>()?)
    }

    /// `get_occupancy_shaders`: the shaders with occupancy samples stored, by shader index (names from the
    /// occupancy metric, stage and file from the shader catalog).
    pub fn occupancy_shaders(&self, id: TraceId) -> Result<Vec<OccupancyShader>> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT o.shader_index, o.name, coalesce(s.stage, ''), coalesce(s.file, ''), o.max_warps, o.peak_pct, s.display_name
                 FROM shader_occupancy o
                 LEFT JOIN shaders s ON s.trace_id = o.trace_id AND s.idx = o.shader_index
                 WHERE o.trace_id = ? AND o.nonzero > 0 ORDER BY o.shader_index",
            )?
            .query_map(params![id], |r| {
                let metric_name: String = r.get(1)?;
                let display: Option<String> = r.get(6)?;
                Ok(OccupancyShader {
                    shader_index: r.get(0)?,
                    // the shader catalog's display name (all consumers agree), else the metric's entry point
                    name: display.filter(|d| !d.is_empty()).unwrap_or_else(|| model::shader_entry_name(&metric_name).to_string()),
                    metric_name,
                    stage: r.get(2)?,
                    file: r.get(3)?,
                    max_warps: r.get(4)?,
                    peak_pct: r.get(5)?,
                })
            })?
            .collect::<duckdb::Result<_>>()?)
    }

    /// The part of the trace the stored occupancy series cover: `[0, latest checked end)` (the series are
    /// read from their first sample); `None` before the analysis read any.
    pub fn occupancy_coverage(&self, id: TraceId) -> Result<Option<(f64, f64)>> {
        let end: Option<f64> = self
            .conn
            .prepare_cached("SELECT max(checked_end_ns) FROM shader_occupancy WHERE trace_id = ?")?
            .query_row(params![id], |r| r.get(0))?;
        Ok(end.filter(|e| *e > 0.0).map(|e| (0.0, e)))
    }

    /// Stored (non-zero) occupancy samples overlapping `[t0, t1)`.
    pub fn occupancy_samples(&self, id: TraceId, t0: f64, t1: f64) -> Result<Vec<OccupancySample>> {
        let mut st = self.conn.prepare_cached(
            "SELECT shader_index, start_ns, end_ns, pct FROM shader_occupancy_samples
             WHERE trace_id = ?1 AND end_ns > ?2 AND start_ns < ?3",
        )?;
        let mut rows: Vec<OccupancySample> = Vec::new();
        for b in stream_batches(&mut st, params![id, t0, t1])? {
            let b = b?;
            let c = Cols::new(&b);
            let (sh, s, e, v) = (c.u32(0)?, c.f64(1)?, c.f64(2)?, c.f64(3)?);
            let (sh, s, e, v) = (sh.values(), s.values(), e.values(), v.values());
            rows.reserve(sh.len());
            for i in 0..sh.len() {
                rows.push((sh[i], s[i], e[i], v[i]));
            }
        }
        Ok(rows)
    }

    /// `get_category_lanes("shaders")`: `model::pack_shader_envelope` over `[t0, t1)`, one lane per shader
    /// resident in the range (`model::shader_envelope`); no lanes before the analysis read the series.
    pub fn shader_envelope_packed(&self, id: TraceId, t0: f64, t1: f64, buckets: u32) -> Result<Vec<u8>> {
        let valid = buckets > 0 && t0.is_finite() && t1.is_finite() && t1 > t0;
        let (nb, w) = if valid { (buckets, (t1 - t0) / f64::from(buckets)) } else { (0, 0.0) };
        let Some(cov) = self.occupancy_coverage(id)?.filter(|_| valid) else {
            return Ok(model::pack_shader_envelope(&[], nb, t0, w, &[]));
        };
        let rows = if cov.1 > t0 && cov.0 < t1 { self.occupancy_samples(id, t0.max(cov.0), t1.min(cov.1))? } else { Vec::new() };
        let (ids, values) = model::shader_envelope(&rows, cov, t0, t1, buckets);
        Ok(model::pack_shader_envelope(&ids, nb, t0, w, &values))
    }

    /// Who held the GPU's warp slots over `[t0, t1)` (`model::shaders_in_flight`).
    pub fn shaders_in_flight(&self, id: TraceId, t0: f64, t1: f64) -> Result<ShadersInFlight> {
        if !(t0.is_finite() && t1.is_finite() && t1 > t0) {
            return Err(Error::Invalid(format!("empty or invalid range [{t0}, {t1})")));
        }
        let Some(cov) = self.occupancy_coverage(id)? else {
            return Ok(ShadersInFlight { t0_ns: t0, t1_ns: t1, ..ShadersInFlight::default() });
        };
        let rows = self.occupancy_samples(id, t0, t1)?;
        Ok(model::shaders_in_flight(&rows, cov, t0, t1, &self.occupancy_shaders(id)?))
    }

    /// `get_shader_breakdown`: one shader over a frame range (inclusive; `None` = all). Its shader-profiler
    /// stalls are summed over the stall-analysed actions in range where it has samples, with estimated
    /// cycles from the PM stall cycles of those same actions (`model::apply_est_cycles` over every shader of
    /// those actions); occupancy over the range's time span (the analysis window without a range); its
    /// stored hot lines.
    pub fn shader_breakdown(&self, id: TraceId, shader: u32, frames: Option<(u32, u32)>) -> Result<ShaderBreakdown> {
        self.shader_breakdown_in(id, shader, frames, None)
    }

    /// [`Self::shader_breakdown`] over the actions in the frame range that overlap `window` (`[t0, t1)` ns; `None` =
    /// no time filter); occupancy over the window itself.
    pub fn shader_breakdown_in(&self, id: TraceId, shader: u32, frames: Option<(u32, u32)>, window: Option<(f64, f64)>) -> Result<ShaderBreakdown> {
        let (f0, f1) = frame_bounds(frames);
        let (w0, w1) = crate::window_bounds(window);
        let window = crate::window_of(window.map(|w| w.0), window.map(|w| w.1));
        let meta = self.trace_meta(id)?;
        let info = self.shaders(id)?.into_iter().find(|s| s.index == shader);
        let occ_shaders = self.occupancy_shaders(id)?;
        let occ = occ_shaders.iter().find(|s| s.shader_index == shader);
        // stall-analysed actions in range with samples of this shader: (action, samples, mixed, pass)
        let acts: Vec<(u32, u64, bool, u32)> = self
            .conn
            .prepare_cached(
                "SELECT s.action_id, s.samples, x.mixed, a.pass_key FROM action_shader_samples s
                 JOIN analysed_actions x ON x.trace_id = s.trace_id AND x.action_id = s.action_id
                 JOIN actions a ON a.trace_id = s.trace_id AND a.id = s.action_id
                 WHERE s.trace_id = ?1 AND s.shader_index = ?2 AND s.samples > 0 AND a.frame BETWEEN ?3 AND ?4
                   AND a.end_ns > ?5 AND a.start_ns < ?6
                 ORDER BY s.action_id",
            )?
            .query_map(params![id, shader, f0, f1, w0, w1], |r| Ok((r.get(0)?, u64::from(r.get::<_, u32>(1)?), r.get(2)?, r.get(3)?)))?
            .collect::<duckdb::Result<_>>()?;
        let mut pass_samples: HashMap<u32, u64> = HashMap::new();
        for a in &acts {
            *pass_samples.entry(a.3).or_insert(0) += a.1;
        }
        let mut passes: Vec<(u32, u64)> = pass_samples.into_iter().collect();
        passes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

        let mut stall_scale = self.stall_scale(id)?;
        let mut stalls = None;
        if !acts.is_empty() {
            let list = int_list(&acts.iter().map(|a| a.0).collect::<Vec<_>>());
            let totals: Vec<(u32, u64)> = self
                .conn
                .prepare(&format!(
                    "SELECT shader_index, sum(samples)::BIGINT FROM action_shader_samples
                     WHERE trace_id = ? AND action_id IN ({list}) GROUP BY shader_index"
                ))?
                .query_map(params![id], |r| Ok((r.get(0)?, r.get::<_, i64>(1)?.max(0) as u64)))?
                .collect::<duckdb::Result<_>>()?;
            let reasons: Vec<(u32, u32, u64)> = self
                .conn
                .prepare(&format!(
                    "SELECT shader_index, type_index, sum(samples)::BIGINT FROM action_stalls
                     WHERE trace_id = ? AND action_id IN ({list}) GROUP BY shader_index, type_index"
                ))?
                .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)?.max(0) as u64)))?
                .collect::<duckdb::Result<_>>()?;
            let shaders = self.shaders(id)?;
            let mut all = crate::breakdown::shader_stalls(&shaders, &totals, &reasons);
            // PM stall cycles over the same actions (each action's own clock, else their median, else the trace's)
            let resolved = self.breakdown_metrics(id)?;
            let clock_key = resolved.iter().find(|m| m.group == model::CLOCK_GROUP).map(|m| m.key);
            let stall_keys: HashSet<MetricKey> = resolved.iter().filter(|m| m.group == "stalls").map(|m| m.key).collect();
            let mut keys: Vec<MetricKey> = stall_keys.iter().copied().collect();
            keys.extend(clock_key);
            if !stall_keys.is_empty() {
                let (mis, sis) = crate::breakdown::key_lists(&keys);
                let shown = self.shown_value_filter(id)?;
                let rows: Vec<model::PassValueRow> = self
                    .conn
                    .prepare(&format!(
                        "SELECT coalesce(a.frame, 0), a.end_ns - a.start_ns, v.action_id, v.metric_index, v.sub_index, v.value
                         FROM action_values v JOIN actions a ON a.trace_id = v.trace_id AND a.id = v.action_id
                         WHERE v.trace_id = ? AND v.action_id IN ({list}) AND v.value IS NOT NULL AND {shown}
                           AND v.metric_index IN ({mis}) AND v.sub_index IN ({sis})"
                    ))?
                    .query_map(params![id], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, MetricKey { metric_index: r.get(3)?, sub_index: r.get(4)? }, r.get(5)?))
                    })?
                    .collect::<duckdb::Result<_>>()?;
                let clock = clock_key.and_then(|ck| model::pass_clock(&rows, ck)).or(stall_scale.clock_mhz);
                stall_scale = StallScale::for_gpu(meta.gpu_name.as_deref(), clock);
                if let (Some(ck), Some(c)) = (clock_key, stall_scale.clock_mhz) {
                    let pm = model::pm_stall_cycles(&rows, &stall_keys, (ck, c), stall_scale.sms(), |_| true);
                    let named: Vec<(&str, f64)> = resolved.iter().filter_map(|m| pm.get(&m.key).map(|&v| (m.name.as_str(), v))).collect();
                    model::apply_est_cycles(&mut all, &model::pm_cycles_by_type(&self.stall_types(id)?, named));
                }
            }
            stalls = all.into_iter().find(|s| s.shader_index == shader);
        }

        // occupancy over the window, else the frame range's span, else the analysis window
        let span: Option<(f64, f64)> = match frames {
            _ if window.is_some() => window,
            Some(_) => self
                .conn
                .prepare_cached("SELECT min(start_ns), max(end_ns) FROM frames WHERE trace_id = ? AND idx BETWEEN ? AND ?")?
                .query_row(params![id, f0, f1], |r| Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, Option<f64>>(1)?)))
                .optional()?
                .and_then(|(a, b)| a.zip(b)),
            None => meta.analysis.window_start_ns.zip(meta.analysis.window_end_ns),
        };
        let occupancy = match (span, occ) {
            (Some((t0, t1)), Some(_)) if t1 > t0 => self.shaders_in_flight(id, t0, t1)?.shaders.into_iter().find(|s| s.shader_index == shader),
            _ => None,
        };
        let hotspots = self.shader_hotspots(id, Some(shader))?.into_iter().next();
        let metric_name = occ.map_or_else(String::new, |o| o.metric_name.clone());
        let name = match (occ, &info) {
            (Some(o), _) => o.name.clone(),
            (None, Some(i)) => i.shown_name().to_string(),
            _ => format!("shader {shader}"),
        };
        Ok(ShaderBreakdown {
            shader_index: shader,
            name,
            metric_name,
            stage: info.as_ref().map_or_else(String::new, |i| i.stage.clone()),
            file: info.as_ref().map_or_else(String::new, |i| i.file.clone()),
            stalls,
            actions_analysed: acts.len() as u32,
            mixed: acts.iter().any(|a| a.2),
            stall_scale,
            passes: passes.into_iter().map(|p| p.0).collect(),
            occupancy,
            span_ns: span,
            hotspots,
        })
    }
}
