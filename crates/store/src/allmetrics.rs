//! All GPU metrics (roadmap item 4, schema v9): the base sub-metric of every catalog metric over the whole
//! trace, written by the metric load job (`ingest::metrics_load`), and the reads of the layout views, the
//! "All metrics" browser, the per-pass stats of the views and the MCP tools. See docs/ALL_METRICS.md.
//!
//! Layout (chosen from the prototype numbers in the doc): one row per stored sample,
//! `metric_values(trace_id, metric_index USMALLINT, sample_index UINTEGER, value FLOAT)`, with the PM sample grid
//! stored once per trace (`metric_timings`), the per-series load state and coverage in `metric_series` and the
//! sub-metric derivations in `metric_subs`. NULL values are "no data" (a ratio's 0/0).

use std::collections::HashMap;

use duckdb::params;
use model::{
    CatalogMetric, ClockDomain, Coverage, Derivation, LaneScale, LaneSpec, MetricLoadStatus, MetricSub, MetricView, SeriesState, StallScale, Stats, TraceId,
};

use duckdb::arrow::array::Array;

use crate::arrow_cols::{Cols, stream_batches};
use crate::breakdown::Buckets;
use crate::{Error, Result, Store};

/// One sub-metric of the trace's catalog as the load job resolved it.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricSubRow {
    pub metric_index: u32,
    pub sub_index: u32,
    pub metric_name: String,
    pub description: String,
    /// Catalog sub-metric name ("Throughput %", "Bytes", …).
    pub name: String,
    pub full_id: String,
    pub multiplier: Option<f64>,
    pub max_value: Option<f64>,
    /// `None` = not derivable from sub-metric 0 (identity for sub-metric 0 itself).
    pub derivation: Option<Derivation>,
    pub check_error: Option<f64>,
}

/// Stored state of one base series.
#[derive(Debug, Clone, PartialEq)]
pub struct SeriesRecord {
    pub metric_index: u32,
    pub state: SeriesState,
    pub coverage: Coverage,
    pub max_value: Option<f64>,
    pub errors: u32,
}

impl SeriesRecord {
    pub fn new(metric_index: u32) -> Self {
        Self { metric_index, state: SeriesState::Pending, coverage: Coverage::default(), max_value: None, errors: 0 }
    }
}

/// Serialises the writes to `metric_values` in the process (the metric load and the analysis job on two
/// connections): a writer reads the stored coverage and writes only what is missing, in one step.
fn page_writes() -> std::sync::MutexGuard<'static, ()> {
    static PAGE_WRITES: std::sync::Mutex<()> = std::sync::Mutex::new(());
    PAGE_WRITES.lock().unwrap_or_else(|e| e.into_inner())
}

/// The stored record of one base series (on the store's connection or inside a transaction).
fn series_record(conn: &duckdb::Connection, id: TraceId, metric_index: u32) -> duckdb::Result<Option<SeriesRecord>> {
    use duckdb::OptionalExt;
    conn.prepare_cached("SELECT state, coverage, max_value, errors FROM metric_series WHERE trace_id = ? AND metric_index = ?")?
        .query_row(params![id, metric_index], |r| {
            Ok(SeriesRecord {
                metric_index,
                state: SeriesState::parse(&r.get::<_, String>(0)?),
                coverage: Coverage::from_json(&r.get::<_, String>(1)?),
                max_value: r.get(2)?,
                errors: r.get(3)?,
            })
        })
        .optional()
}

/// Per-pass values of the requested lanes over a frame range (`get_metric_pass_stats`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetricPassStats {
    pub pass_key: u32,
    /// Per requested lane: stats across the frames of the range of Nsight's exact value of each instance
    /// (docs/ALL_METRICS.md "Nsight-exact values"); `None` while an instance is pending, or when none has a value.
    pub values: Vec<Option<Stats>>,
    /// Per requested lane: instances still without an exact value (fetched on demand; 0 = complete).
    #[serde(default)]
    pub pending: Vec<u32>,
    /// Per requested lane: instances in range (inside the metric coverage).
    #[serde(default)]
    pub instances: Vec<u32>,
}

/// One lane over a time range (`metric_range_stats`, MCP).
#[derive(Debug, Clone, PartialEq)]
pub struct LaneRangeStats {
    /// Time-weighted mean over the stored part (`None` = nothing stored or no data).
    pub mean: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// Σ value × overlap / sample duration: the total of a count, or cycles for stall / pipe lanes.
    pub total: Option<f64>,
    /// Part of the range with stored samples, ns.
    pub covered_ns: f64,
}

impl Store {
    // --------------------------------------------------------------------------------------------
    // Writes (the metric load job)
    // --------------------------------------------------------------------------------------------

    /// Replace the trace's resolved sub-metrics.
    pub fn set_metric_subs(&mut self, id: TraceId, rows: &[MetricSubRow]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM metric_subs WHERE trace_id = ?", params![id])?;
        {
            let mut app = tx.appender("metric_subs")?;
            for r in rows {
                let d = r.derivation;
                app.append_row(params![
                    id,
                    r.metric_index,
                    r.sub_index,
                    r.metric_name,
                    r.description,
                    r.name,
                    r.full_id,
                    r.multiplier,
                    r.max_value,
                    d.is_some(),
                    d.map(|d| d.factor),
                    d.map_or(0, |d| d.cycles_exp),
                    d.map_or(0, |d| d.dur_exp),
                    d.and_then(|d| d.domain).map(|x| x.as_str()),
                    r.check_error,
                ])?;
            }
            app.flush()?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn metric_subs(&self, id: TraceId) -> Result<Vec<MetricSubRow>> {
        let mut st = self.conn.prepare_cached(
            "SELECT metric_index, sub_index, metric_name, description, name, full_id, multiplier, max_value, derivable, factor,
                    cycles_exp, dur_exp, domain, check_error
             FROM metric_subs WHERE trace_id = ? ORDER BY metric_index, sub_index",
        )?;
        let rows = st.query_map(params![id], |r| {
            let derivable: bool = r.get(8)?;
            let factor: Option<f64> = r.get(9)?;
            let domain: Option<String> = r.get(12)?;
            Ok(MetricSubRow {
                metric_index: r.get(0)?,
                sub_index: r.get(1)?,
                metric_name: r.get(2)?,
                description: r.get(3)?,
                name: r.get(4)?,
                full_id: r.get(5)?,
                multiplier: r.get(6)?,
                max_value: r.get(7)?,
                derivation: derivable.then(|| Derivation {
                    factor: factor.unwrap_or(0.0),
                    cycles_exp: r.get::<_, i8>(10).unwrap_or(0),
                    dur_exp: r.get::<_, i8>(11).unwrap_or(0),
                    domain: domain.as_deref().and_then(ClockDomain::parse),
                }),
                check_error: r.get(13)?,
            })
        })?;
        Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
    }

    /// Replace the trace's PM sample grid (`sample_timings`, sample index = position).
    pub fn set_metric_timings(&mut self, id: TraceId, timings: &[(f64, f64)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM metric_timings WHERE trace_id = ?", params![id])?;
        {
            let mut app = tx.appender("metric_timings")?;
            for (i, &(s, e)) in timings.iter().enumerate() {
                app.append_row(params![id, i as u32, s, e])?;
            }
            app.flush()?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The PM sample grid, indexed by sample index (empty before the load job read it).
    pub fn metric_timings(&self, id: TraceId) -> Result<Vec<(f64, f64)>> {
        let mut st = self.conn.prepare_cached("SELECT start_ns, end_ns FROM metric_timings WHERE trace_id = ? ORDER BY sample_index")?;
        let mut out = Vec::new();
        for b in stream_batches(&mut st, params![id])? {
            let b = b?;
            let c = Cols::new(&b);
            let (s, e) = (c.f64(0)?, c.f64(1)?);
            out.extend(s.values().iter().zip(e.values()).map(|(&a, &b)| (a, b)));
        }
        Ok(out)
    }

    /// The grid samples overlapping `[t0, t1)`: first sample index and their (start, end).
    fn timings_in(&self, id: TraceId, t0: f64, t1: f64) -> Result<(u32, Vec<(f64, f64)>)> {
        let mut st = self.conn.prepare_cached(
            "SELECT sample_index, start_ns, end_ns FROM metric_timings WHERE trace_id = ? AND end_ns > ? AND start_ns < ? ORDER BY sample_index",
        )?;
        let mut first = None;
        let mut out = Vec::new();
        for b in stream_batches(&mut st, params![id, t0, t1])? {
            let b = b?;
            let c = Cols::new(&b);
            let (i, s, e) = (c.u32(0)?, c.f64(1)?, c.f64(2)?);
            if first.is_none() && !i.is_empty() {
                first = Some(i.value(0));
            }
            out.extend(s.values().iter().zip(e.values()).map(|(&a, &b)| (a, b)));
        }
        Ok((first.unwrap_or(0), out))
    }

    /// Samples in the grid (0 before the load job read it).
    pub fn metric_grid_len(&self, id: TraceId) -> Result<u32> {
        let n: i64 = self.conn.prepare_cached("SELECT count(*) FROM metric_timings WHERE trace_id = ?")?.query_row(params![id], |r| r.get(0))?;
        Ok(n as u32)
    }

    pub fn metric_series(&self, id: TraceId) -> Result<Vec<SeriesRecord>> {
        let mut st = self.conn.prepare_cached(
            "SELECT metric_index, state, coverage, max_value, errors FROM metric_series WHERE trace_id = ? ORDER BY metric_index",
        )?;
        let rows = st.query_map(params![id], |r| {
            Ok(SeriesRecord {
                metric_index: r.get(0)?,
                state: SeriesState::parse(&r.get::<_, String>(1)?),
                coverage: Coverage::from_json(&r.get::<_, String>(2)?),
                max_value: r.get(3)?,
                errors: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
    }

    /// Stored state of one base series (`None` = nothing stored for it yet).
    pub fn metric_series_record(&self, id: TraceId, metric_index: u32) -> Result<Option<SeriesRecord>> {
        Ok(series_record(&self.conn, id, metric_index)?)
    }

    /// Record a series' state without samples (known zero, failed, …). Merged with the stored state as
    /// [`Store::store_metric_page`] does.
    pub fn set_metric_series(&mut self, id: TraceId, rec: &SeriesRecord) -> Result<SeriesRecord> {
        self.store_metric_page(id, rec, &[])
    }

    /// Append one fetched page of a base series and its new state, in one transaction (a cancelled load
    /// resumes per page). `rows` = `(sample index, value)`.
    ///
    /// `metric_values` is the one store of the base series, written by the all-metrics load and by the analysis
    /// job (which may run at the same time on another connection of the same database): the page is merged with
    /// what is stored now. Rows already covered are skipped (never two rows for one sample), the coverage is the
    /// union, the max the larger; the state is `rec`'s when it is zero or failed, else done once the merged
    /// coverage spans the grid, else partial. Returns the stored record. Page writes are serialised in the process
    /// (DuckDB holds a database file in one process), so two writers never both miss each other's page.
    pub fn store_metric_page(&mut self, id: TraceId, rec: &SeriesRecord, rows: &[(u32, Option<f32>)]) -> Result<SeriesRecord> {
        let _one_writer = page_writes();
        self.try_store_metric_page(id, rec, rows)
    }

    fn try_store_metric_page(&mut self, id: TraceId, rec: &SeriesRecord, rows: &[(u32, Option<f32>)]) -> Result<SeriesRecord> {
        let tx = self.conn.transaction()?;
        let stored = series_record(&tx, id, rec.metric_index)?;
        let grid: i64 = tx.prepare_cached("SELECT count(*) FROM metric_timings WHERE trace_id = ?")?.query_row(params![id], |r| r.get(0))?;
        let mut merged = rec.clone();
        if let Some(s) = &stored {
            merged.coverage.merge(&s.coverage);
            merged.max_value = match (rec.max_value, s.max_value) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            merged.errors = rec.errors.max(s.errors);
        }
        if !matches!(rec.state, SeriesState::Zero | SeriesState::Failed) && !merged.coverage.is_empty() {
            merged.state = if grid > 0 && merged.coverage.covers(0, grid as u32) { SeriesState::Done } else { SeriesState::Partial };
        }
        if !rows.is_empty() {
            let mut app = tx.appender("metric_values")?;
            let m = rec.metric_index as u16;
            let mut seen = Coverage::default();
            for &(i, v) in rows {
                // already stored (by this writer's earlier pages or by the other one), or twice in this page
                if stored.as_ref().is_some_and(|s| s.coverage.contains(i)) || seen.contains(i) {
                    continue;
                }
                seen.insert(i, i + 1);
                app.append_row(params![id, m, i, v])?;
            }
            app.flush()?;
        }
        tx.execute("DELETE FROM metric_series WHERE trace_id = ? AND metric_index = ?", params![id, rec.metric_index])?;
        tx.execute(
            "INSERT INTO metric_series VALUES (?, ?, ?, ?, ?, ?)",
            params![id, merged.metric_index, merged.state.as_str(), merged.coverage.to_json(), merged.max_value, merged.errors],
        )?;
        tx.commit()?;
        Ok(merged)
    }

    /// Reuse a series the import / analysis already stored in `samples` (same metric, sub-metric 0): copy the
    /// samples that sit on the grid and are not covered yet. Returns the sample-index coverage copied and the
    /// largest value. `zero_no_data`: a ratio's zeros become NULL.
    pub fn copy_samples_to_metric_values(
        &mut self,
        id: TraceId,
        metric_index: u32,
        covered: &Coverage,
        zero_no_data: bool,
    ) -> Result<(Coverage, Option<f64>)> {
        let mut st = self.conn.prepare_cached(
            "SELECT t.sample_index, s.value FROM samples s JOIN metric_timings t ON t.trace_id = s.trace_id AND t.start_ns = s.start_ns
             WHERE s.trace_id = ? AND s.metric_index = ? AND s.sub_index = 0 ORDER BY t.sample_index",
        )?;
        let mut rows: Vec<(u32, Option<f32>)> = Vec::new();
        let mut cov = Coverage::default();
        let mut max: Option<f64> = None;
        for b in stream_batches(&mut st, params![id, metric_index])? {
            let b = b?;
            let c = Cols::new(&b);
            let (i, v) = (c.u32(0)?, c.f64(1)?);
            for k in 0..i.len() {
                let (ix, val) = (i.value(k), v.value(k));
                if covered.contains(ix) {
                    continue;
                }
                cov.insert(ix, ix + 1);
                let val = if zero_no_data && val == 0.0 { None } else { Some(val as f32) };
                if let Some(x) = val {
                    max = Some(max.map_or(f64::from(x), |m| m.max(f64::from(x))));
                }
                rows.push((ix, val));
            }
        }
        drop(st);
        if !rows.is_empty() {
            // what another writer (the analysis job) stored meanwhile stays as it is
            let _one_writer = page_writes();
            let tx = self.conn.transaction()?;
            if let Some(stored) = series_record(&tx, id, metric_index)? {
                rows.retain(|r| !stored.coverage.contains(r.0));
            }
            {
                let mut app = tx.appender("metric_values")?;
                for &(ix, v) in &rows {
                    app.append_row(params![id, metric_index as u16, ix, v])?;
                }
                app.flush()?;
            }
            tx.commit()?;
        }
        Ok((cov, max))
    }

    /// For the analysis job: append grid samples `[i0, i1)` of a stored base series to `samples` under `key`
    /// (the breakdown readers' table), in time order, and flag the metric `has_series`. `zero` = the series is
    /// known to be 0 (catalog max 0): zeros on the grid, for any sub-metric. Otherwise `key` must be the base
    /// (sub-metric 0) and the copied rows are the stored ones: a ratio's NULL (0/0) goes back to the 0 Nsight
    /// reported, as `samples` holds it; grid samples not stored (a series that ends before the grid) are left
    /// out. The caller makes sure `[i0, i1)` is covered and not in `samples` yet. Returns the rows appended.
    pub fn copy_metric_values_to_samples(&mut self, id: TraceId, key: model::MetricKey, i0: u32, i1: u32, zero: bool) -> Result<u64> {
        if i1 <= i0 {
            return Ok(0);
        }
        if !zero && key.sub_index != 0 {
            return Err(Error::Invalid(format!("metric {} sub-metric {}: only the base series is stored", key.metric_index, key.sub_index)));
        }
        let tx = self.conn.transaction()?;
        let n = if zero {
            tx.execute(
                "INSERT INTO samples SELECT ?1, ?2, ?3, start_ns, end_ns, 0.0::DOUBLE FROM metric_timings
                 WHERE trace_id = ?1 AND sample_index >= ?4 AND sample_index < ?5 ORDER BY sample_index",
                params![id, key.metric_index, key.sub_index, i0, i1],
            )?
        } else {
            tx.execute(
                "INSERT INTO samples SELECT ?1, ?2, 0, t.start_ns, t.end_ns, coalesce(v.value, 0)::DOUBLE
                 FROM metric_values v JOIN metric_timings t ON t.trace_id = v.trace_id AND t.sample_index = v.sample_index
                 WHERE v.trace_id = ?1 AND v.metric_index = ?2 AND v.sample_index >= ?3 AND v.sample_index < ?4 ORDER BY v.sample_index",
                params![id, key.metric_index, i0, i1],
            )?
        };
        if n > 0 {
            tx.execute(
                "UPDATE metrics SET has_series = true WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND NOT has_series",
                params![id, key.metric_index, key.sub_index],
            )?;
        }
        tx.commit()?;
        Ok(n as u64)
    }

    /// Grid samples `[i0, i1)` with no row of `key` in the breakdown series table (`samples`, matched on start time).
    pub fn samples_missing(&self, id: TraceId, key: model::MetricKey, i0: u32, i1: u32) -> Result<u64> {
        if i1 <= i0 {
            return Ok(0);
        }
        let n: i64 = self
            .conn
            .prepare_cached(
                "SELECT count(*) FROM metric_timings t
                 WHERE t.trace_id = ?1 AND t.sample_index >= ?4 AND t.sample_index < ?5
                   AND NOT EXISTS (SELECT 1 FROM samples s
                                   WHERE s.trace_id = ?1 AND s.metric_index = ?2 AND s.sub_index = ?3 AND s.start_ns = t.start_ns)",
            )?
            .query_row(params![id, key.metric_index, key.sub_index, i0, i1], |r| r.get(0))?;
        Ok(n.max(0) as u64)
    }

    /// [`Self::copy_metric_values_to_samples`] for the grid samples of `[i0, i1)` that `samples` lacks (an analysis
    /// window anywhere in the trace: the rows of earlier windows stay, nothing is copied twice).
    pub fn copy_missing_metric_values_to_samples(&mut self, id: TraceId, key: model::MetricKey, i0: u32, i1: u32, zero: bool) -> Result<u64> {
        if i1 <= i0 {
            return Ok(0);
        }
        if !zero && key.sub_index != 0 {
            return Err(Error::Invalid(format!("metric {} sub-metric {}: only the base series is stored", key.metric_index, key.sub_index)));
        }
        let missing = "NOT EXISTS (SELECT 1 FROM samples s
                                   WHERE s.trace_id = ?1 AND s.metric_index = ?2 AND s.sub_index = ?3 AND s.start_ns = t.start_ns)";
        let tx = self.conn.transaction()?;
        let n = if zero {
            tx.execute(
                &format!(
                    "INSERT INTO samples SELECT ?1, ?2, ?3, t.start_ns, t.end_ns, 0.0::DOUBLE FROM metric_timings t
                     WHERE t.trace_id = ?1 AND t.sample_index >= ?4 AND t.sample_index < ?5 AND {missing} ORDER BY t.sample_index"
                ),
                params![id, key.metric_index, key.sub_index, i0, i1],
            )?
        } else {
            tx.execute(
                &format!(
                    "INSERT INTO samples SELECT ?1, ?2, 0, t.start_ns, t.end_ns, coalesce(v.value, 0)::DOUBLE
                     FROM metric_values v JOIN metric_timings t ON t.trace_id = v.trace_id AND t.sample_index = v.sample_index
                     WHERE v.trace_id = ?1 AND v.metric_index = ?2 AND v.sample_index >= ?4 AND v.sample_index < ?5 AND ?3 = 0
                       AND {missing} ORDER BY v.sample_index"
                ),
                params![id, key.metric_index, key.sub_index, i0, i1],
            )?
        };
        if n > 0 {
            tx.execute(
                "UPDATE metrics SET has_series = true WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND NOT has_series",
                params![id, key.metric_index, key.sub_index],
            )?;
        }
        tx.commit()?;
        Ok(n as u64)
    }

    /// Stored base values of one series at grid samples `[i0, i1)`: `(start_ns, end_ns, value)` per stored
    /// sample (NULL = no data). For the analysis job's per-shader occupancy.
    pub fn metric_base_rows(&self, id: TraceId, metric_index: u32, i0: u32, i1: u32) -> Result<Vec<(f64, f64, Option<f64>)>> {
        let mut st = self.conn.prepare_cached(
            "SELECT t.start_ns, t.end_ns, v.value::DOUBLE FROM metric_values v
             JOIN metric_timings t ON t.trace_id = v.trace_id AND t.sample_index = v.sample_index
             WHERE v.trace_id = ? AND v.metric_index = ? AND v.sample_index >= ? AND v.sample_index < ? ORDER BY v.sample_index",
        )?;
        let rows = st.query_map(params![id, metric_index as u16, i0, i1], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
    }

    /// Record the load state of a trace ("running", "partial", "done"; `requested` = resume it at startup).
    pub fn set_metric_load(&mut self, id: TraceId, state: &str, requested: bool, workers: u32, message: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM metric_loads WHERE trace_id = ?", params![id])?;
        tx.execute(
            "INSERT INTO metric_loads VALUES (?, ?, ?, ?, ?, ?)",
            params![id, state, requested, workers, crate::insights::now_ms(), message],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// `(state, requested, workers, message)` of the trace's load, if one ever ran.
    pub fn metric_load(&self, id: TraceId) -> Result<Option<(String, bool, u32, String)>> {
        use duckdb::OptionalExt;
        Ok(self
            .conn
            .prepare_cached("SELECT state, requested, workers, message FROM metric_loads WHERE trace_id = ?")?
            .query_row(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()?)
    }

    /// Traces whose load was requested and not finished (resumed at app start).
    pub fn metric_loads_to_resume(&self) -> Result<Vec<TraceId>> {
        let mut st = self.conn.prepare_cached(
            "SELECT l.trace_id FROM metric_loads l JOIN traces t USING (trace_id)
             WHERE l.requested AND l.state <> 'done' AND coalesce(t.complete, true) ORDER BY l.trace_id",
        )?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
    }

    // --------------------------------------------------------------------------------------------
    // Reads
    // --------------------------------------------------------------------------------------------

    /// The catalog with each metric's home group, sub-metric derivations and load state. Before the load job
    /// resolved the catalog, it is built from the import's `metrics` table (base sub-metrics only).
    pub fn metric_catalog(&self, id: TraceId) -> Result<Vec<CatalogMetric>> {
        let subs = self.catalog_subs(id)?;
        let series: HashMap<u32, SeriesRecord> = self.metric_series(id)?.into_iter().map(|r| (r.metric_index, r)).collect();
        let grid = self.metric_grid_len(id)?;
        let mut cat = catalog_from_rows(&subs, &series, grid);
        let with_buckets = self.metrics_with_buckets(id)?;
        for m in &mut cat {
            m.has_buckets = with_buckets.contains(&m.metric_index);
            m.data_state = model::MetricDataState::of(m.loaded, matches!(m.state, SeriesState::Done | SeriesState::Zero), m.has_buckets);
        }
        Ok(cat)
    }

    /// The load's sub-metric rows, or the import's catalog before the load ran.
    fn catalog_subs(&self, id: TraceId) -> Result<Vec<MetricSubRow>> {
        let subs = self.metric_subs(id)?;
        if subs.is_empty() { self.subs_from_import_catalog(id) } else { Ok(subs) }
    }

    /// Stall scale of the all-metrics lanes: the analysis' ([`Store::stall_scale`]) when it has a clock, else the
    /// median of the stored all-metrics clock series ([`model::CLOCK_METRIC`], > 0), so a trace that was never
    /// analysed still shows stalls and pipes in cycles once its clock is loaded; else warps.
    pub fn metric_stall_scale(&self, id: TraceId) -> Result<StallScale> {
        let s = self.stall_scale(id)?;
        if s.has_cycles() {
            return Ok(s);
        }
        let (gpu, median): (Option<String>, Option<f64>) = self
            .conn
            .prepare_cached(
                "SELECT (SELECT gpu_name FROM traces WHERE trace_id = ?1),
                        (SELECT median(value)::DOUBLE FROM metric_values
                         WHERE trace_id = ?1 AND value > 0 AND metric_index =
                             (SELECT metric_index FROM metric_subs WHERE trace_id = ?1 AND sub_index = 0 AND metric_name = ?2 LIMIT 1))",
            )?
            .query_row(params![id, model::CLOCK_METRIC], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(if median.is_some() { StallScale::for_gpu(gpu.as_deref(), median) } else { s })
    }

    /// The metric views of a trace (`model::build_views`): stall / pipe lanes in the trace's stall scale, axis
    /// maxima from the catalog's observed per-sample maxima (or the stored series' maximum for the base).
    pub fn metric_views(&self, id: TraceId) -> Result<Vec<MetricView>> {
        let subs = self.catalog_subs(id)?;
        let series: HashMap<u32, SeriesRecord> = self.metric_series(id)?.into_iter().map(|r| (r.metric_index, r)).collect();
        let catalog = catalog_from_rows(&subs, &series, self.metric_grid_len(id)?);
        let stall = self.metric_stall_scale(id)?;
        let cat_max: HashMap<(u32, u32), f64> =
            subs.iter().filter_map(|r| r.max_value.filter(|v| v.is_finite() && *v > 0.0).map(|v| ((r.metric_index, r.sub_index), v))).collect();
        let typical = |m: &CatalogMetric, s: &MetricSub| -> Option<f64> {
            let stored = if s.sub_index == 0 { m.max_value.filter(|v| *v > 0.0) } else { None };
            stored.or_else(|| cat_max.get(&(m.metric_index, s.sub_index)).copied())
        };
        let mut views = model::build_views(&catalog, &stall, &typical);
        // issue / math pipe lanes: the measured peak (instructions per cycle) of this GPU, whatever its clocks
        if let Some(cal) = model::match_pipe_calibration(&model::calibrations(), self.trace_gpu_name(id)?.as_deref()) {
            model::apply_pipe_peaks(&mut views, cal, &stall);
        }
        // the memory analysis' computed lanes lead the Memory view when a calibration applies
        if let Ok(cal) = self.memory_calibration(id)? {
            if let Some(v) = views.iter_mut().find(|v| v.id == "memory") {
                crate::memory::add_memory_view_groups(v, &catalog, &cal);
            }
        }
        Ok(views)
    }

    /// Sub-metric rows from the import-time `metrics` table (names "VRAM Total Bandwidth (Bytes)" → sub name
    /// "Bytes"; sub-metric 0's name from its counter suffix). Only the base is derivable (identity).
    pub(crate) fn subs_from_import_catalog(&self, id: TraceId) -> Result<Vec<MetricSubRow>> {
        let mut st = self.conn.prepare_cached(
            "SELECT metric_index, sub_index, name, full_id, description, max_value FROM metrics WHERE trace_id = ? ORDER BY metric_index, sub_index",
        )?;
        let rows: Vec<(u32, u32, String, String, String, Option<f64>)> = st
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<duckdb::Result<_>>()?;
        let mut base_name: HashMap<u32, String> = HashMap::new();
        for r in &rows {
            if r.1 == 0 {
                base_name.insert(r.0, r.2.clone());
            }
        }
        Ok(rows
            .into_iter()
            .map(|(m, s, name, full_id, description, max_value)| {
                let metric_name = base_name.get(&m).cloned().unwrap_or_else(|| name.clone());
                let sub_name = if s == 0 {
                    guess_sub_name(&full_id).to_string()
                } else {
                    name.strip_prefix(&metric_name).map(|x| x.trim().trim_start_matches('(').trim_end_matches(')').to_string()).unwrap_or(name.clone())
                };
                MetricSubRow {
                    metric_index: m,
                    sub_index: s,
                    metric_name,
                    description,
                    name: sub_name,
                    full_id,
                    multiplier: None,
                    max_value,
                    derivation: (s == 0).then_some(Derivation::IDENTITY),
                    check_error: None,
                }
            })
            .collect())
    }

    /// Raw stored base values of `metrics` at grid samples `[i0, i1)` (NaN = not stored or no data; a known-zero
    /// series reads 0). For the load job's derivation checks, which compare per sample.
    pub fn metric_base_values(&self, id: TraceId, metrics: &[u32], i0: u32, i1: u32) -> Result<HashMap<u32, Vec<f64>>> {
        let series: HashMap<u32, SeriesRecord> = self.metric_series(id)?.into_iter().map(|r| (r.metric_index, r)).collect();
        self.base_values(id, metrics, i0, i1, &series, &[])
    }

    /// Load summary of a trace (`job_id` is filled in by the app).
    pub fn metric_load_status(&self, id: TraceId) -> Result<MetricLoadStatus> {
        let series = self.metric_series(id)?;
        let total = {
            let n: i64 = self
                .conn
                .prepare_cached("SELECT count(DISTINCT metric_index) FROM metrics WHERE trace_id = ?")?
                .query_row(params![id], |r| r.get(0))?;
            (n as u32).max(series.len() as u32)
        };
        let done = series.iter().filter(|r| matches!(r.state, SeriesState::Done | SeriesState::Zero)).count() as u32;
        let samples: u64 = series.iter().filter(|r| r.state != SeriesState::Zero).map(|r| r.coverage.len()).sum();
        let load = self.metric_load(id)?;
        let state = match &load {
            None => "none".to_string(),
            Some((s, ..)) => s.clone(),
        };
        Ok(MetricLoadStatus {
            state,
            series_total: total,
            series_done: done,
            samples_stored: samples,
            grid_samples: self.metric_grid_len(id)?,
            job_id: None,
            workers: load.as_ref().map_or(0, |l| l.2),
            message: load.map(|l| l.3).unwrap_or_default(),
        })
    }

    /// Dense base values of `metrics` over grid samples `[i0, i1)` (NaN = not stored or no data), and each
    /// series' record. Known-zero series read 0.
    fn base_values(
        &self,
        id: TraceId,
        metrics: &[u32],
        i0: u32,
        i1: u32,
        series: &HashMap<u32, SeriesRecord>,
        zero_no_data: &[u32],
    ) -> Result<HashMap<u32, Vec<f64>>> {
        let n = (i1.saturating_sub(i0)) as usize;
        let mut slots: Vec<(u32, Vec<f64>)> = Vec::new();
        let mut fetch = Vec::new();
        for &m in metrics {
            if slots.iter().any(|x| x.0 == m) {
                continue;
            }
            match series.get(&m) {
                Some(r) if r.state == SeriesState::Zero => slots.push((m, vec![if zero_no_data.contains(&m) { f64::NAN } else { 0.0 }; n])),
                Some(r) if !r.coverage.is_empty() => {
                    slots.push((m, vec![f64::NAN; n]));
                    fetch.push(m);
                }
                _ => slots.push((m, vec![f64::NAN; n])),
            }
        }
        if !fetch.is_empty() && n > 0 {
            let list = fetch.iter().map(|m| m.to_string()).collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT metric_index, sample_index, value FROM metric_values
                 WHERE trace_id = ? AND metric_index IN ({list}) AND sample_index >= ? AND sample_index < ?"
            );
            let mut st = self.conn.prepare_cached(&sql)?;
            for b in stream_batches(&mut st, params![id, i0, i1])? {
                let b = b?;
                let c = Cols::new(&b);
                let (mi, si, v) = (c.u32(0)?, c.u32(1)?, c.f64(2)?);
                let (mv, sv, vv) = (mi.values(), si.values(), v.values());
                let mut slot = usize::MAX;
                let mut slot_m = u32::MAX;
                for k in 0..mv.len() {
                    // rows come in runs of one metric: cache the slot lookup
                    if mv[k] != slot_m {
                        slot_m = mv[k];
                        slot = slots.iter().position(|x| x.0 == slot_m).unwrap_or(usize::MAX);
                    }
                    if slot == usize::MAX {
                        continue;
                    }
                    let at = (sv[k].wrapping_sub(i0)) as usize;
                    if let Some(x) = slots[slot].1.get_mut(at) {
                        *x = if v.is_null(k) { f64::NAN } else { vv[k] };
                    }
                }
            }
        }
        Ok(slots.into_iter().collect())
    }

    /// Everything a lane computation needs over `[t0, t1)`.
    pub(crate) fn lane_inputs(&self, id: TraceId, lanes: &[LaneSpec], t0: f64, t1: f64) -> Result<LaneInputs> {
        let (i0, timings) = self.timings_in(id, t0, t1)?;
        let i1 = i0 + timings.len() as u32;
        let subs = self.metric_subs(id)?;
        let subs = if subs.is_empty() { self.subs_from_import_catalog(id)? } else { subs };
        let series: HashMap<u32, SeriesRecord> = self.metric_series(id)?.into_iter().map(|r| (r.metric_index, r)).collect();
        let clock_of: HashMap<ClockDomain, u32> = ClockDomain::ALL
            .iter()
            .filter_map(|d| subs.iter().find(|r| r.sub_index == 0 && r.metric_name == d.metric_name()).map(|r| (*d, r.metric_index)))
            .collect();
        // per lane: derivation from the base; a computed memory lane reads the series of its inputs
        let mut derivs = Vec::with_capacity(lanes.len());
        let mut virt: Vec<Option<Vec<(usize, LaneSpec, Option<Derivation>)>>> = Vec::with_capacity(lanes.len());
        let mut need: Vec<u32> = Vec::new();
        let push_need = |need: &mut Vec<u32>, m: u32, d: Option<Derivation>| {
            need.push(m);
            if let Some(dom) = d.and_then(|d| if d.needs_cycles() { d.domain } else { None }) {
                if let Some(&c) = clock_of.get(&dom) {
                    need.push(c);
                }
            }
        };
        for l in lanes {
            if model::is_mem_lane(l.metric_index) {
                let inner: Vec<(usize, LaneSpec, Option<Derivation>)> = model::mem_lane_slots(l.metric_index)
                    .into_iter()
                    .filter_map(|slot| crate::memory::resolve_slot(&subs, slot).map(|(spec, d)| (slot, spec, d)))
                    .collect();
                for (_, spec, d) in &inner {
                    push_need(&mut need, spec.metric_index, *d);
                }
                derivs.push(None);
                virt.push(Some(inner));
                continue;
            }
            let d = subs.iter().find(|r| r.metric_index == l.metric_index && r.sub_index == l.sub_index).and_then(|r| r.derivation);
            let d = if l.sub_index == 0 { Some(d.unwrap_or(Derivation::IDENTITY)) } else { d };
            push_need(&mut need, l.metric_index, d);
            derivs.push(d);
            virt.push(None);
        }
        // the clock base (MHz) → cycles per sample: MHz × dur / 1000
        // a known-zero ratio series has no data anywhere (0/0), not zeros
        let no_data: Vec<u32> = subs
            .iter()
            .filter(|r| r.sub_index == 0 && need.contains(&r.metric_index) && model::zero_is_no_data(&r.metric_name, &r.full_id))
            .map(|r| r.metric_index)
            .collect();
        let values = self.base_values(id, &need, i0, i1, &series, &no_data)?;
        let rate = if lanes.iter().any(|l| l.scale != LaneScale::None) { self.metric_stall_scale(id)?.rate_factor } else { 1.0 };
        let cal = if virt.iter().any(Option::is_some) { self.memory_calibration(id)?.ok() } else { None };
        Ok(LaneInputs { i0, timings, series, derivs, values, clock_of, rate, virt, cal, subs })
    }

    /// `get_metric_lanes`: envelopes of the requested lanes over `[t0, t1)` in `buckets` buckets
    /// (`model::pack_metric_lanes`: the category envelope plus the time spans where every lane is stored).
    pub fn metric_lanes(&self, id: TraceId, lanes: &[LaneSpec], t0: f64, t1: f64, buckets: u32) -> Result<Vec<u8>> {
        let valid = buckets > 0 && t0.is_finite() && t1.is_finite() && t1 > t0;
        let nb = if valid { buckets } else { 0 };
        let w = if valid { (t1 - t0) / f64::from(buckets) } else { 0.0 };
        if nb == 0 || lanes.is_empty() {
            let src = model::LaneSources { samples_in_range: f64::NAN, approx: Vec::new(), lane_flags: vec![0; lanes.len()] };
            return Ok(model::pack_metric_lanes_ext(lanes.len() as u32, nb, t0, w, &vec![f32::NAN; nb as usize * lanes.len() * 3], &[], &src));
        }
        let inp = self.lane_inputs(id, lanes, t0, t1)?;
        let mut acc = Buckets::new(nb as usize, lanes.len(), t0, t1, w);
        let mut v = Vec::new();
        for (li, l) in lanes.iter().enumerate() {
            inp.lane_values(li, l, &mut v);
            for (k, &(s, e)) in inp.timings.iter().enumerate() {
                let x = v[k];
                if x.is_finite() {
                    acc.add(s, e, li, x);
                }
            }
        }
        let mut vals = acc.finish();
        // where the samples are not stored, the bucket aggregates (docs/ALL_METRICS.md "Bucket aggregates")
        let (merged, src) = self.merge_lane_buckets(id, &inp, lanes, t0, w, nb as usize, &mut vals)?;
        let loaded = match merged {
            Some(l) => l,
            None => inp.loaded_spans(lanes, t0, t1),
        };
        Ok(model::pack_metric_lanes_ext(lanes.len() as u32, nb, t0, w, &vals, &loaded, &src))
    }

    /// Mean / min / max / total of each lane over `[t0, t1)` (MCP `metric_stats`).
    pub fn metric_range_stats(&self, id: TraceId, lanes: &[LaneSpec], t0: f64, t1: f64) -> Result<Vec<LaneRangeStats>> {
        if !(t0.is_finite() && t1.is_finite() && t1 > t0) {
            return Err(Error::Invalid("empty time range".into()));
        }
        let inp = self.lane_inputs(id, lanes, t0, t1)?;
        let mut out = Vec::with_capacity(lanes.len());
        let mut v = Vec::new();
        for (li, l) in lanes.iter().enumerate() {
            inp.lane_values(li, l, &mut v);
            let (mut sw, mut ws, mut tot, mut cov) = (0.0, 0.0, 0.0, 0.0);
            let (mut mn, mut mx) = (f64::INFINITY, f64::NEG_INFINITY);
            let stored = inp.lane_coverage(li, l);
            for (k, &(s, e)) in inp.timings.iter().enumerate() {
                let ov = e.min(t1) - s.max(t0);
                if ov <= 0.0 {
                    continue;
                }
                if stored.as_ref().is_none_or(|c| c.contains(inp.i0 + k as u32)) {
                    cov += ov;
                }
                let x = v[k];
                if !x.is_finite() {
                    continue;
                }
                sw += x * ov;
                ws += ov;
                tot += x * ov / (e - s).max(1e-9);
                mn = mn.min(x);
                mx = mx.max(x);
            }
            out.push(LaneRangeStats {
                mean: (ws > 0.0).then(|| sw / ws),
                min: mn.is_finite().then_some(mn),
                max: mx.is_finite().then_some(mx),
                total: (ws > 0.0).then_some(tot),
                covered_ns: cov,
            });
        }
        Ok(out)
    }

    /// `get_metric_pass_stats`: each pass's value per frame (Nsight's exact value of its action, in the lane's unit:
    /// stall / pipe lanes as cycles over the action), then stats across the frames in range once every instance has
    /// its exact value (`pending` counts the others; docs/ALL_METRICS.md "Nsight-exact values"). A pass has one action
    /// per frame by construction; `_sums` is kept for the command's shape (one action: its value is its total).
    pub fn metric_pass_stats(&self, id: TraceId, frames: Option<(u32, u32)>, lanes: &[LaneSpec], sums: &[bool]) -> Result<Vec<MetricPassStats>> {
        self.metric_pass_stats_in(id, frames, None, lanes, sums)
    }

    /// [`Self::metric_pass_stats`] over the instances overlapping `window` (`[t0, t1)` ns; `None` = no time filter).
    pub fn metric_pass_stats_in(
        &self,
        id: TraceId,
        frames: Option<(u32, u32)>,
        window: Option<(f64, f64)>,
        lanes: &[LaneSpec],
        _sums: &[bool],
    ) -> Result<Vec<MetricPassStats>> {
        let passes: Vec<u32> = {
            let mut st = self.conn.prepare_cached("SELECT key FROM passes WHERE trace_id = ? ORDER BY order_ns, key")?;
            st.query_map(params![id], |r| r.get(0))?.collect::<duckdb::Result<_>>()?
        };
        let keys: Vec<model::MetricKey> = lanes.iter().map(|l| l.key()).collect();
        let (exact, acts) = self.exact_action_rows(id, frames, window, None, &keys)?;
        let empty = |pass_key| MetricPassStats { pass_key, values: vec![None; lanes.len()], pending: vec![0; lanes.len()], instances: vec![0; lanes.len()] };
        if acts.is_empty() || lanes.is_empty() {
            return Ok(passes.into_iter().map(empty).collect());
        }
        let (cells, _local) = self.exact_lane_cells(id, lanes, &acts, &exact)?;
        // (pass, frame) instances with one action
        let mut per_frame: HashMap<(u32, u32), u32> = HashMap::new();
        for a in &acts {
            *per_frame.entry((a.pass_key, a.frame)).or_default() += 1;
        }
        // pass → per lane (values, pending, instances)
        let mut per_pass: HashMap<u32, Vec<(Vec<f64>, u32, u32)>> = HashMap::new();
        for (ai, a) in acts.iter().enumerate() {
            if per_frame.get(&(a.pass_key, a.frame)).copied().unwrap_or(0) != 1 {
                continue;
            }
            let e = per_pass.entry(a.pass_key).or_insert_with(|| vec![(Vec::new(), 0, 0); lanes.len()]);
            for li in 0..lanes.len() {
                if a.in_coverage {
                    e[li].2 += 1;
                }
                match cells[li][ai] {
                    crate::ExactCell::Value(Some(v)) if v.is_finite() => e[li].0.push(v),
                    crate::ExactCell::Value(_) => {}
                    crate::ExactCell::Pending => e[li].1 += 1,
                }
            }
        }
        Ok(passes
            .into_iter()
            .map(|pass_key| match per_pass.remove(&pass_key) {
                Some(v) => MetricPassStats {
                    pass_key,
                    pending: v.iter().map(|x| x.1).collect(),
                    instances: v.iter().map(|x| x.2).collect(),
                    values: v.into_iter().map(|(vals, pending, _)| if pending > 0 { None } else { model::stats_of(vals) }).collect(),
                },
                None => empty(pass_key),
            })
            .collect())
    }
}

impl Store {
    /// `get_metric_pass_frames`: one pass's value of a view lane in each frame of the range (Nsight's exact value of
    /// the frame's action in the lane's unit, cycles for stall / pipe lanes), i.e. the per-frame values behind one
    /// `metric_pass_stats` cell. `pending` where it is not stored yet; `value` None there and where Nsight has none.
    pub fn metric_pass_frames(&self, id: TraceId, pass_key: u32, frames: Option<(u32, u32)>, lane: LaneSpec, sum: bool) -> Result<Vec<model::PassFrameValue>> {
        self.metric_pass_frames_in(id, pass_key, frames, None, lane, sum)
    }

    /// [`Self::metric_pass_frames`] over the instances overlapping `window` (`[t0, t1)` ns; `None` = no time filter).
    pub fn metric_pass_frames_in(
        &self,
        id: TraceId,
        pass_key: u32,
        frames: Option<(u32, u32)>,
        window: Option<(f64, f64)>,
        lane: LaneSpec,
        _sum: bool,
    ) -> Result<Vec<model::PassFrameValue>> {
        let (exact, acts) = self.exact_action_rows(id, frames, window, Some(pass_key), &[lane.key()])?;
        if acts.is_empty() {
            return Ok(Vec::new());
        }
        let (cells, _) = self.exact_lane_cells(id, &[lane], &acts, &exact)?;
        // frame → (first action id, Σ duration, actions, cell of the single action)
        let mut per_frame: std::collections::BTreeMap<u32, (u32, f64, u32, crate::ExactCell)> = std::collections::BTreeMap::new();
        for (ai, a) in acts.iter().enumerate() {
            let row = per_frame.entry(a.frame).or_insert((a.id, 0.0, 0, cells[0][ai]));
            row.0 = row.0.min(a.id);
            row.1 += (a.end_ns - a.start_ns).max(0.0);
            row.2 += 1;
        }
        Ok(per_frame
            .into_iter()
            .map(|(frame, (action_id, duration_ns, n, c))| {
                let (value, pending) = match (n, c) {
                    (1, crate::ExactCell::Value(v)) => (v.filter(|x| x.is_finite()), false),
                    (1, crate::ExactCell::Pending) => (None, true),
                    _ => (None, false),
                };
                model::PassFrameValue { frame, action_id, duration_ns, value, pending }
            })
            .collect())
    }
}

/// One lane over a set of actions (a pass in a frame): Σ value·overlap, Σ overlap, Σ value·overlap / sample length
/// (the lane's total), and whether every overlapped sample is stored.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LaneCell {
    sw: f64,
    ws: f64,
    tot: f64,
    complete: bool,
}

impl Default for LaneCell {
    fn default() -> Self {
        Self { sw: 0.0, ws: 0.0, tot: 0.0, complete: true }
    }
}

impl LaneCell {
    /// Time-weighted mean over the action when every overlapped sample is stored.
    pub(crate) fn mean(&self) -> Option<f64> {
        (self.complete && self.ws > 0.0).then(|| self.sw / self.ws)
    }
}

/// Computation context of `metric_lanes` / `metric_pass_stats` / `metric_range_stats` and the memory analysis.
pub(crate) struct LaneInputs {
    pub(crate) i0: u32,
    pub(crate) timings: Vec<(f64, f64)>,
    series: HashMap<u32, SeriesRecord>,
    derivs: Vec<Option<Derivation>>,
    values: HashMap<u32, Vec<f64>>,
    clock_of: HashMap<ClockDomain, u32>,
    /// `StallScale::rate_factor` (median clock × SMs), when a lane is scaled.
    pub(crate) rate: f64,
    /// Computed memory lanes (`model::MEM_LANES`): the slots they read, resolved to catalog sub-metrics.
    virt: Vec<Option<Vec<(usize, LaneSpec, Option<Derivation>)>>>,
    /// The trace's memory calibration, when a computed lane needs it.
    cal: Option<model::MemCalibration>,
    /// The trace's sub-metrics (kinds and no-data rule of the bucket aggregates).
    pub(crate) subs: Vec<MetricSubRow>,
}

impl LaneInputs {
    /// Adds the action [s, e) to a lane cell: the samples overlapping it (`starts`: sample starts, `v`: the lane's
    /// value per sample, `stored`: its stored samples when not all are).
    pub(crate) fn add_action(&self, starts: &[f64], v: &[f64], stored: Option<&Coverage>, s: f64, e: f64, c: &mut LaneCell) {
        if e <= s {
            return;
        }
        let mut k = starts.partition_point(|&x| x <= s).saturating_sub(1);
        let mut seen = 0.0;
        while k < self.timings.len() && self.timings[k].0 < e {
            let (ss, se) = self.timings[k];
            let ov = se.min(e) - ss.max(s);
            if ov > 0.0 {
                let ix = self.i0 + k as u32;
                if stored.is_some_and(|cv| !cv.contains(ix)) {
                    c.complete = false;
                }
                seen += ov;
                let x = v[k];
                if x.is_finite() {
                    c.sw += x * ov;
                    c.ws += ov;
                    c.tot += x * ov / (se - ss).max(1e-9);
                }
            }
            k += 1;
        }
        if seen + 1.0 < e - s {
            c.complete = false; // part of the action is outside the grid (metric coverage end)
        }
    }

    /// Lane `li`'s value per grid sample (NaN = not stored / no data / not derivable).
    pub(crate) fn lane_values(&self, li: usize, l: &LaneSpec, out: &mut Vec<f64>) {
        if let Some(Some(inner)) = self.virt.get(li) {
            out.clear();
            out.resize(self.timings.len(), f64::NAN);
            let Some(cal) = self.cal.as_ref() else { return };
            let mut inp = model::MemInput {
                samples: self.timings.iter().map(|&(s, e)| (s, e, e - s)).collect(),
                cols: vec![Vec::new(); model::slot::COUNT],
                stored_ns: 0.0,
            };
            let mut v = Vec::new();
            for (slot, spec, d) in inner {
                self.spec_values(spec, *d, &mut v);
                inp.cols[*slot] = v.clone();
            }
            for (k, x) in out.iter_mut().enumerate() {
                *x = model::mem_lane_value(l.metric_index, &inp, k, cal);
            }
            return;
        }
        self.spec_values(l, self.derivs.get(li).copied().flatten(), out);
    }

    /// Values of a catalog sub-metric (`d` = its derivation from the base) per grid sample.
    pub(crate) fn spec_values(&self, l: &LaneSpec, d: Option<Derivation>, out: &mut Vec<f64>) {
        out.clear();
        out.resize(self.timings.len(), f64::NAN);
        let Some(d) = d else { return };
        if self.series.get(&l.metric_index).is_some_and(|r| r.state == SeriesState::Zero) && d.needs_cycles() {
            // a known-zero series: its cycle-derived sub-metrics are 0 too, whatever the clock's coverage
            out.fill(0.0);
            return;
        }
        let Some(base) = self.values.get(&l.metric_index) else { return };
        let clock = d.domain.filter(|_| d.needs_cycles()).and_then(|dom| self.clock_of.get(&dom)).and_then(|c| self.values.get(c));
        if d.needs_cycles() && clock.is_none() {
            return;
        }
        let k = match l.scale {
            LaneScale::None => 1.0,
            LaneScale::Stall => self.rate,
            LaneScale::Pipe => self.rate / 100.0,
        };
        for (i, &(s, e)) in self.timings.iter().enumerate() {
            let b = base[i];
            if !b.is_finite() {
                continue;
            }
            let dur = e - s;
            let cycles = clock.map_or(0.0, |c| c[i] * dur / 1000.0);
            out[i] = d.apply(b, cycles, dur) * k;
        }
    }

    /// Stored coverage of a series (`None` = known zero everywhere).
    fn series_coverage(&self, m: u32) -> Option<Coverage> {
        match self.series.get(&m) {
            Some(r) if r.state == SeriesState::Zero => None,
            Some(r) => Some(r.coverage.clone()),
            None => Some(Coverage::default()),
        }
    }

    /// Stored coverage of lane `li`: its base series and the clock series its derivation needs (`None` = known
    /// zero everywhere). A computed memory lane: the intersection of its inputs.
    pub(crate) fn lane_coverage(&self, li: usize, l: &LaneSpec) -> Option<Coverage> {
        if let Some(Some(inner)) = self.virt.get(li) {
            let mut all: Option<Coverage> = None;
            for (_, spec, d) in inner {
                if let Some(c) = self.spec_coverage(spec, *d) {
                    all = Some(match all {
                        None => c,
                        Some(a) => a.intersect(&c),
                    });
                }
            }
            return Some(all.unwrap_or_default());
        }
        self.spec_coverage(l, self.derivs.get(li).copied().flatten())
    }

    /// Stored coverage of a catalog sub-metric (`None` = known zero everywhere).
    pub(crate) fn spec_coverage(&self, l: &LaneSpec, d: Option<Derivation>) -> Option<Coverage> {
        let c = self.series_coverage(l.metric_index);
        let dom = d.and_then(|d| if d.needs_cycles() { d.domain } else { None });
        let Some(cm) = dom.and_then(|d| self.clock_of.get(&d)) else { return c };
        match (c, self.series_coverage(*cm)) {
            // a known-zero series stays zero whatever its clock (its derived sub-metrics are 0 too)
            (None, _) => None,
            (x, None) => x,
            (Some(a), Some(b)) => Some(a.intersect(&b)),
        }
    }

    /// Time spans in `[t0, t1)` where every lane is stored.
    fn loaded_spans(&self, lanes: &[LaneSpec], t0: f64, t1: f64) -> Vec<(f64, f64)> {
        let n = self.timings.len() as u32;
        if n == 0 {
            return Vec::new();
        }
        let mut all = Coverage::full(n);
        for (li, l) in lanes.iter().enumerate() {
            if let Some(c) = self.lane_coverage(li, l) {
                // to local indices
                let local = Coverage(
                    c.0.iter()
                        .filter_map(|&(a, b)| {
                            let a = a.max(self.i0) - self.i0;
                            let b = b.min(self.i0 + n).saturating_sub(self.i0);
                            (b > a).then_some((a, b))
                        })
                        .collect(),
                );
                all = all.intersect(&local);
            }
        }
        all.0
            .iter()
            .map(|&(a, b)| (self.timings[a as usize].0.max(t0), self.timings[(b - 1) as usize].1.min(t1)))
            .filter(|(a, b)| b > a)
            .collect()
    }
}

/// Sub-metric name from a counter suffix, for catalogs stored before the load job ran.
fn guess_sub_name(full_id: &str) -> &'static str {
    let f = full_id.trim();
    if f.ends_with(".pct_of_peak_sustained_elapsed") {
        "Throughput %"
    } else if f.ends_with(".per_cycle_elapsed") {
        "per cycle"
    } else if f.ends_with(".per_second") {
        "per second"
    } else if f.ends_with(".pct") {
        "Ratio %"
    } else if f.ends_with(".ratio") {
        "ratio"
    } else {
        "count"
    }
}

/// Catalog metrics from sub-metric rows + series states.
pub fn catalog_from_rows(subs: &[MetricSubRow], series: &HashMap<u32, SeriesRecord>, grid: u32) -> Vec<CatalogMetric> {
    let mut out: Vec<CatalogMetric> = Vec::new();
    for r in subs {
        if out.last().is_none_or(|m| m.metric_index != r.metric_index) {
            let base = subs.iter().find(|x| x.metric_index == r.metric_index && x.sub_index == 0).unwrap_or(r);
            let group = model::home_group(&base.metric_name, &base.full_id);
            let view = model::group_def(group).map_or("system", |g| g.view);
            let rec = series.get(&r.metric_index);
            let state = rec.map_or(SeriesState::Pending, |x| x.state);
            let loaded = match state {
                SeriesState::Zero => 1.0,
                _ if grid > 0 => rec.map_or(0.0, |x| x.coverage.len() as f64 / f64::from(grid)).min(1.0),
                _ => 0.0,
            };
            out.push(CatalogMetric {
                metric_index: r.metric_index,
                name: base.metric_name.clone(),
                description: base.description.clone(),
                full_id: base.full_id.clone(),
                view: view.into(),
                group: group.into(),
                subs: Vec::new(),
                state,
                loaded,
                zero_is_no_data: model::zero_is_no_data(&base.metric_name, &base.full_id),
                max_value: match state {
                    SeriesState::Zero => Some(0.0),
                    _ => rec.and_then(|x| x.max_value),
                },
                has_buckets: false,
                data_state: model::MetricDataState::of(loaded, matches!(state, SeriesState::Done | SeriesState::Zero), false),
            });
        }
        let m = out.last_mut().expect("pushed above");
        let kind = model::sub_kind(&r.full_id);
        m.subs.push(MetricSub {
            sub_index: r.sub_index,
            name: r.name.clone(),
            full_id: r.full_id.clone(),
            kind,
            unit: model::display_unit(&r.name, &m.name),
            derivation: r.derivation,
            check_error: r.check_error,
        });
    }
    out
}
