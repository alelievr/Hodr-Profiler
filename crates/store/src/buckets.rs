//! Per-bucket aggregates of the all-metrics lanes (schema v10, docs/ALL_METRICS.md "Bucket aggregates"): Nsight's
//! exact `value` of a lane's sub-metric over each bucket of a power-of-two level (`model::BucketGrid`), written by
//! the metric load, read by `get_metric_lanes` where the samples are not stored.
//!
//! One copy per bucket, as for the samples: [`Store::store_metric_buckets`] merges a fetched run of buckets with
//! the stored coverage under a process-wide lock, so two writers never store a bucket twice.
//!
//! Exact values of other keys follow the same pattern: per action in `action_values` (`exact`, fetched by the
//! load's `Task::ACTIONS` tasks) and per arbitrary time range in `metric_range_values`
//! ([`Store::store_metric_range_values`], [`Store::metric_range_values`]), one row per (metric, sub-metric,
//! start, end).

use std::collections::HashMap;

use duckdb::arrow::array::Array;
use duckdb::{OptionalExt, params};
use model::{BucketGrid, Coverage, TraceId};

use crate::arrow_cols::{Cols, stream_batches};
use crate::{Result, Store};

/// Serialises the bucket writes in the process (the metric load's coordinator and any other writer).
fn bucket_writes() -> std::sync::MutexGuard<'static, ()> {
    static WRITES: std::sync::Mutex<()> = std::sync::Mutex::new(());
    WRITES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Stored buckets of one lane key at one level.
#[derive(Debug, Clone, PartialEq)]
pub struct BucketSeries {
    pub metric_index: u32,
    pub sub_index: u32,
    pub level: u8,
    /// Bucket indices stored (fetched; a stored NULL is "no value there").
    pub coverage: Coverage,
}

fn bucket_series_row(conn: &duckdb::Connection, id: TraceId, m: u32, sub: u32, level: u8) -> duckdb::Result<Option<Coverage>> {
    conn.prepare_cached("SELECT coverage FROM metric_bucket_series WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND level = ?")?
        .query_row(params![id, m, sub, level], |r| Ok(Coverage::from_json(&r.get::<_, String>(0)?)))
        .optional()
}

impl Store {
    /// The trace's bucket levels (`None` until the metric load set them).
    pub fn metric_bucket_grid(&self, id: TraceId) -> Result<Option<BucketGrid>> {
        Ok(self
            .conn
            .prepare_cached("SELECT end_ns, samples FROM metric_bucket_grid WHERE trace_id = ? LIMIT 1")?
            .query_row(params![id], |r| Ok(BucketGrid::new(r.get(0)?, r.get(1)?)))
            .optional()?)
    }

    /// Set the bucket levels of a trace once: a stored grid is kept (its buckets refer to it) and returned.
    pub fn set_metric_bucket_grid(&mut self, id: TraceId, grid: BucketGrid) -> Result<BucketGrid> {
        let _w = bucket_writes();
        if let Some(g) = self.metric_bucket_grid(id)? {
            return Ok(g);
        }
        self.conn.execute("INSERT INTO metric_bucket_grid VALUES (?, ?, ?)", params![id, grid.end_ns, grid.samples])?;
        Ok(grid)
    }

    /// The bucket grid a trace would get from what is stored: the PM sample grid when stored (its end, its
    /// length), else `trace_end_ns` (the open trace's time range, else the trace's duration) cut at the metric
    /// coverage end, over the sample interval. `None` without a sample interval.
    pub fn bucket_grid_from_store(&self, id: TraceId, trace_end_ns: Option<f64>) -> Result<Option<BucketGrid>> {
        let (n, end): (i64, Option<f64>) = self
            .conn
            .prepare_cached("SELECT count(*), max(end_ns) FROM metric_timings WHERE trace_id = ?")?
            .query_row(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if let (true, Some(e)) = (n > 0, end) {
            return Ok(Some(BucketGrid::new(e, n as u32)));
        }
        let meta = self.trace_meta(id)?;
        let mut end = trace_end_ns.filter(|x| x.is_finite() && *x > 0.0).unwrap_or(meta.duration_ns);
        if let Some(c) = meta.metric_coverage_end_ns.filter(|c| *c > 0.0) {
            end = end.min(c);
        }
        Ok(meta.sample_interval_ns.filter(|s| *s > 0.0 && end > 0.0).map(|s| BucketGrid::new(end, (end / s).round().max(1.0) as u32)))
    }

    /// Every stored (metric, sub-metric, level) of a trace with its bucket coverage.
    pub fn metric_bucket_series(&self, id: TraceId) -> Result<Vec<BucketSeries>> {
        let mut st = self.conn.prepare_cached(
            "SELECT metric_index, sub_index, level, coverage FROM metric_bucket_series WHERE trace_id = ? ORDER BY metric_index, sub_index, level",
        )?;
        let rows = st.query_map(params![id], |r| {
            Ok(BucketSeries { metric_index: r.get(0)?, sub_index: r.get(1)?, level: r.get(2)?, coverage: Coverage::from_json(&r.get::<_, String>(3)?) })
        })?;
        Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
    }

    /// Store fetched buckets of `(metric, sub)` at `level`: `rows` = `(bucket, value)` (None = no value there),
    /// `fetched` = the bucket range the fetch covered. Merged with what is stored in one transaction (buckets already
    /// stored are skipped). Returns the stored coverage.
    pub fn store_metric_buckets(&mut self, id: TraceId, metric: u32, sub: u32, level: u8, fetched: (u32, u32), rows: &[(u32, Option<f64>)]) -> Result<Coverage> {
        let _w = bucket_writes();
        let tx = self.conn.transaction()?;
        let stored = bucket_series_row(&tx, id, metric, sub, level)?;
        let mut cov = stored.clone().unwrap_or_default();
        {
            let mut app = tx.appender("metric_buckets")?;
            let mut seen = Coverage::default();
            for &(b, v) in rows {
                if cov.contains(b) || seen.contains(b) || b < fetched.0 || b >= fetched.1 {
                    continue;
                }
                seen.insert(b, b + 1);
                app.append_row(params![id, metric as u16, sub as u8, level, b, v.filter(|x| x.is_finite()).map(|x| x as f32)])?;
            }
            app.flush()?;
        }
        cov.insert(fetched.0, fetched.1);
        if stored.is_some() {
            tx.execute(
                "DELETE FROM metric_bucket_series WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND level = ?",
                params![id, metric, sub, level],
            )?;
        }
        tx.execute("INSERT INTO metric_bucket_series VALUES (?, ?, ?, ?, ?)", params![id, metric, sub, level, cov.to_json()])?;
        tx.commit()?;
        Ok(cov)
    }

    /// Stored bucket values of `(metric, sub)` at `level` over buckets `[b0, b1)` (NaN = not stored or no value).
    pub fn metric_bucket_values(&self, id: TraceId, metric: u32, sub: u32, level: u8, b0: u32, b1: u32) -> Result<Vec<f64>> {
        let mut out = vec![f64::NAN; b1.saturating_sub(b0) as usize];
        let mut st = self.conn.prepare_cached(
            "SELECT bucket, value::DOUBLE FROM metric_buckets
             WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND level = ? AND bucket >= ? AND bucket < ?",
        )?;
        for b in stream_batches(&mut st, params![id, metric as u16, sub as u8, level, b0, b1])? {
            let b = b?;
            let c = Cols::new(&b);
            let (k, v) = (c.u32(0)?, c.f64(1)?);
            for i in 0..k.len() {
                if let Some(x) = out.get_mut((k.value(i) - b0) as usize) {
                    *x = if v.is_null(i) { f64::NAN } else { v.value(i) };
                }
            }
        }
        Ok(out)
    }

    /// Bucket values of several `(metric, sub, level, b0, b1)` runs in one scan: the raw values (NaN = no value or
    /// not stored), keyed by the run.
    pub(crate) fn bucket_runs(&self, id: TraceId, runs: &[(u32, u32, u8, u32, u32)]) -> Result<HashMap<(u32, u32, u8), Vec<f64>>> {
        let mut out: HashMap<(u32, u32, u8), Vec<f64>> = HashMap::new();
        if runs.is_empty() {
            return Ok(out);
        }
        let mut metrics: Vec<u32> = runs.iter().map(|r| r.0).collect();
        metrics.sort_unstable();
        metrics.dedup();
        let list = metrics.iter().map(|m| m.to_string()).collect::<Vec<_>>().join(",");
        let mut levels: Vec<u8> = runs.iter().map(|r| r.2).collect();
        levels.sort_unstable();
        levels.dedup();
        let lv = levels.iter().map(|m| m.to_string()).collect::<Vec<_>>().join(",");
        let index: HashMap<(u32, u32, u8), (u32, u32)> = runs.iter().map(|r| ((r.0, r.1, r.2), (r.3, r.4))).collect();
        for r in runs {
            out.insert((r.0, r.1, r.2), vec![f64::NAN; r.4.saturating_sub(r.3) as usize]);
        }
        let sql = format!(
            "SELECT metric_index::UINTEGER, sub_index::UINTEGER, level::UINTEGER, bucket, value::DOUBLE FROM metric_buckets
             WHERE trace_id = ? AND metric_index IN ({list}) AND level IN ({lv})"
        );
        let mut st = self.conn.prepare_cached(&sql)?;
        for b in stream_batches(&mut st, params![id])? {
            let b = b?;
            let c = Cols::new(&b);
            let (m, s, l, k, v) = (c.u32(0)?, c.u32(1)?, c.u32(2)?, c.u32(3)?, c.f64(4)?);
            for i in 0..m.len() {
                let key = (m.value(i), s.value(i), l.value(i) as u8);
                let Some(&(b0, b1)) = index.get(&key) else { continue };
                let bk = k.value(i);
                if bk < b0 || bk >= b1 || v.is_null(i) {
                    continue;
                }
                if let Some(x) = out.get_mut(&key).and_then(|o| o.get_mut((bk - b0) as usize)) {
                    *x = v.value(i);
                }
            }
        }
        Ok(out)
    }

    /// Store Nsight's exact values of one sub-metric over arbitrary time ranges `(start_ns, end_ns, value)`
    /// (`None` = no value there). One copy per key: a stored range is replaced.
    pub fn store_metric_range_values(&mut self, id: TraceId, metric: u32, sub: u32, rows: &[(f64, f64, Option<f64>)]) -> Result<()> {
        let _w = bucket_writes();
        let tx = self.conn.transaction()?;
        {
            let mut del = tx.prepare_cached("DELETE FROM metric_range_values WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND start_ns = ? AND end_ns = ?")?;
            let mut ins = tx.prepare_cached("INSERT INTO metric_range_values VALUES (?, ?, ?, ?, ?, ?)")?;
            for &(s, e, v) in rows {
                del.execute(params![id, metric, sub, s, e])?;
                ins.execute(params![id, metric, sub, s, e, v])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The stored exact values of one sub-metric over ranges inside `[t0, t1)`, by start: `(start_ns, end_ns,
    /// value)`. A range not listed is not fetched; a listed `None` is "no value there".
    pub fn metric_range_values(&self, id: TraceId, metric: u32, sub: u32, t0: f64, t1: f64) -> Result<Vec<(f64, f64, Option<f64>)>> {
        let mut st = self.conn.prepare_cached(
            "SELECT start_ns, end_ns, value FROM metric_range_values WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND start_ns >= ? AND end_ns <= ? ORDER BY start_ns, end_ns",
        )?;
        Ok(st.query_map(params![id, metric, sub, t0, t1], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<duckdb::Result<_>>()?)
    }

    /// Metrics with stored bucket aggregates (any sub-metric, any level).
    pub fn metrics_with_buckets(&self, id: TraceId) -> Result<std::collections::HashSet<u32>> {
        let mut st = self.conn.prepare_cached("SELECT DISTINCT metric_index FROM metric_bucket_series WHERE trace_id = ?")?;
        let rows = st.query_map(params![id], |r| r.get::<_, u32>(0))?;
        Ok(rows.collect::<duckdb::Result<_>>()?)
    }

    /// Bytes stored by bucket aggregates of a trace (rows × ≈ 4–5 B compressed is not observable here: the row
    /// count).
    pub fn metric_bucket_rows(&self, id: TraceId) -> Result<u64> {
        let n: i64 = self.conn.prepare_cached("SELECT count(*) FROM metric_buckets WHERE trace_id = ?")?.query_row(params![id], |r| r.get(0))?;
        Ok(n as u64)
    }
}

/// One stored level of a lane over the requested range: raw values of buckets `[b0, b1)` and its coverage.
struct LevelRun {
    level: u8,
    width: f64,
    b0: u32,
    coverage: Coverage,
}

impl Store {
    /// `get_metric_lanes` with bucket aggregates: `vals` (the sample envelope, `nb` buckets of `w` from `t0`, lane
    /// minor, min / mean / max) gets, in each output bucket of a lane whose samples there are not all stored, the
    /// mean of the finest stored bucket level that covers it (min = max = mean: a bucket mean has no envelope).
    /// Returns the time spans where every lane has a value source (samples or buckets) and the source trailer;
    /// `None` when no bucket was used (the caller keeps its sample-exact spans).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn merge_lane_buckets(
        &self,
        id: TraceId,
        inp: &crate::allmetrics::LaneInputs,
        lanes: &[model::LaneSpec],
        t0: f64,
        w: f64,
        nb: usize,
        vals: &mut [f32],
    ) -> Result<(Option<Vec<(f64, f64)>>, model::LaneSources)> {
        let t1 = t0 + w * nb as f64;
        let grid = self.metric_bucket_grid(id)?;
        let mut src = model::LaneSources { samples_in_range: f64::NAN, approx: Vec::new(), lane_flags: vec![0; lanes.len()] };
        src.samples_in_range = match grid {
            Some(g) => g.samples_in(t0, t1),
            None if !inp.timings.is_empty() => inp.timings.len() as f64,
            None => self.trace_meta(id)?.sample_interval_ns.filter(|s| *s > 0.0).map_or(f64::NAN, |s| (t1 - t0) / s),
        };
        // sample index range of each output bucket
        let tm = &inp.timings;
        let kb: Vec<(usize, usize)> = (0..nb)
            .map(|j| {
                let (a, b) = (t0 + j as f64 * w, t0 + (j + 1) as f64 * w);
                (tm.partition_point(|x| x.1 <= a), tm.partition_point(|x| x.0 < b))
            })
            .collect();
        let covs: Vec<Option<Coverage>> = lanes.iter().enumerate().map(|(li, l)| inp.lane_coverage(li, l)).collect();
        let sample_ok = |li: usize, j: usize| -> bool {
            let (k0, k1) = kb[j];
            k1 > k0 && covs[li].as_ref().is_none_or(|c| c.covers(inp.i0 + k0 as u32, inp.i0 + k1 as u32))
        };
        for (li, _) in lanes.iter().enumerate() {
            if (0..nb).any(|j| sample_ok(li, j) && kb[j].1 > kb[j].0) {
                src.lane_flags[li] |= model::LANE_FROM_SAMPLES;
            }
        }
        let Some(grid) = grid.filter(|g| g.is_valid()) else { return Ok((None, src)) };
        // stored levels per lane key, fine → coarse; levels much finer than the output bucket are left out unless
        // nothing coarser is stored
        let series = self.metric_bucket_series(id)?;
        let mut per_lane: Vec<Vec<LevelRun>> = Vec::with_capacity(lanes.len());
        let mut runs: Vec<(u32, u32, u8, u32, u32)> = Vec::new();
        for l in lanes {
            let mut lv: Vec<&BucketSeries> = series.iter().filter(|s| s.metric_index == l.metric_index && s.sub_index == l.sub_index).collect();
            lv.sort_by(|a, b| b.level.cmp(&a.level));
            let coarse_enough: Vec<&BucketSeries> = lv.iter().copied().filter(|s| grid.width(s.level) >= w / 2.0).collect();
            let keep = if coarse_enough.is_empty() { lv.last().map(|x| vec![*x]).unwrap_or_default() } else { coarse_enough };
            let mut v = Vec::new();
            for s in keep {
                let (b0, b1) = grid.range(s.level, t0, t1);
                if b1 <= b0 {
                    continue;
                }
                runs.push((s.metric_index, s.sub_index, s.level, b0, b1));
                v.push(LevelRun { level: s.level, width: grid.width(s.level), b0, coverage: s.coverage.clone() });
            }
            per_lane.push(v);
        }
        if runs.is_empty() {
            return Ok((None, src));
        }
        let raw = self.bucket_runs(id, &runs)?;
        let sample_ns = grid.sample_ns();
        let lane_meta: Vec<(model::SubKind, bool)> = lanes
            .iter()
            .map(|l| {
                let r = inp.subs.iter().find(|r| r.metric_index == l.metric_index && r.sub_index == l.sub_index);
                r.map_or((model::SubKind::PerCycle, false), |r| (model::sub_kind(&r.full_id), model::zero_is_no_data(&r.metric_name, &r.full_id)))
            })
            .collect();
        let nl = lanes.len();
        let mut ok_all = vec![true; nb];
        let mut approx: Vec<(f64, f64, f64)> = Vec::new();
        let mut any_bucket = false;
        for (li, l) in lanes.iter().enumerate() {
            let (kind, zn) = lane_meta[li];
            for j in 0..nb {
                if sample_ok(li, j) {
                    continue;
                }
                let (a, b) = (t0 + j as f64 * w, t0 + (j + 1) as f64 * w);
                if covs[li].is_none() {
                    // known zero over the trace (catalog max 0): never fetched, 0 everywhere (no data for a ratio)
                    let at = (j * nl + li) * 3;
                    let z = if zn { f32::NAN } else { 0.0 };
                    vals[at..at + 3].fill(z);
                    continue;
                }
                let mut used = None;
                for run in &per_lane[li] {
                    let (g0, g1) = grid.range(run.level, a, b);
                    if g1 <= g0 || !run.coverage.covers(g0, g1) {
                        continue;
                    }
                    let Some(rv) = raw.get(&(l.metric_index, l.sub_index, run.level)) else { continue };
                    let (mut sw, mut ws) = (0.0, 0.0);
                    for g in g0..g1 {
                        let x = rv.get((g - run.b0) as usize).copied().unwrap_or(f64::NAN);
                        let v = model::bucket_lane_value(x.is_finite().then_some(x), kind, zn, run.width, sample_ns, l.scale, inp.rate);
                        let (s0, e0) = grid.span(run.level, g);
                        let ov = e0.min(b) - s0.max(a);
                        if v.is_finite() && ov > 0.0 {
                            sw += v * ov;
                            ws += ov;
                        }
                    }
                    let mean = if ws > 0.0 { (sw / ws) as f32 } else { f32::NAN };
                    let at = (j * nl + li) * 3;
                    vals[at] = mean;
                    vals[at + 1] = mean;
                    vals[at + 2] = mean;
                    used = Some(run.width);
                    break;
                }
                match used {
                    Some(width) => {
                        approx.push((a, b, width));
                        src.lane_flags[li] |= model::LANE_FROM_BUCKETS;
                        any_bucket = true;
                    }
                    None => ok_all[j] = false,
                }
            }
        }
        if !any_bucket {
            return Ok((None, src));
        }
        src.approx = model::merge_approx_spans(approx);
        // spans where every lane has a source, at output-bucket precision, within the grid / the samples
        let end = grid.end_ns.max(tm.last().map_or(0.0, |x| x.1));
        let mut loaded: Vec<(f64, f64)> = Vec::new();
        for (j, ok) in ok_all.iter().enumerate() {
            if !ok {
                continue;
            }
            let (a, b) = (t0 + j as f64 * w, (t0 + (j + 1) as f64 * w).min(end));
            if b <= a {
                continue;
            }
            match loaded.last_mut() {
                Some(last) if (last.1 - a).abs() < 1e-6 => last.1 = b,
                _ => loaded.push((a, b)),
            }
        }
        Ok((Some(loaded), src))
    }
}

/// An action as `get_metric_data query=value` addresses it (`range_selector` `queue_range`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionRef {
    pub id: u32,
    pub device_index: u32,
    pub queue_index: u32,
    pub queue_range_index: u32,
}

impl Store {
    /// Actions of frames `[f0, f1]` (all with `None`) inside the metric coverage that have no exact value of
    /// `(metric, sub)` yet, in time order (the pass stats' fallback where the samples are not stored).
    pub fn actions_without_exact_value(&self, id: TraceId, metric: u32, sub: u32, frames: Option<(u32, u32)>) -> Result<Vec<ActionRef>> {
        self.actions_without_exact_value_in(id, metric, sub, frames, None)
    }

    /// [`Self::actions_without_exact_value`] limited to the actions overlapping `window` (`[t0, t1)` ns).
    pub fn actions_without_exact_value_in(
        &self,
        id: TraceId,
        metric: u32,
        sub: u32,
        frames: Option<(u32, u32)>,
        window: Option<(f64, f64)>,
    ) -> Result<Vec<ActionRef>> {
        let (f0, f1) = frames.unwrap_or((0, u32::MAX));
        let (w0, w1) = crate::window_bounds(window);
        let mut st = self.conn.prepare_cached(
            "SELECT a.id, q.device_index, q.queue_index, a.queue_range_index FROM actions a
             JOIN queues q ON q.trace_id = a.trace_id AND q.row = a.queue_row
             WHERE a.trace_id = ?1 AND a.frame IS NOT NULL AND a.frame >= ?2 AND a.frame <= ?3
               AND a.end_ns > ?6 AND a.start_ns < ?7
               AND a.end_ns <= coalesce((SELECT metric_coverage_end_ns FROM traces WHERE trace_id = ?1), 'infinity'::DOUBLE)
               AND a.id NOT IN (SELECT action_id FROM action_values WHERE trace_id = ?1 AND metric_index = ?4 AND sub_index = ?5 AND exact)
             ORDER BY a.start_ns",
        )?;
        let rows = st.query_map(params![id, f0, f1, metric, sub, w0, w1], |r| {
            Ok(ActionRef { id: r.get(0)?, device_index: r.get(1)?, queue_index: r.get(2)?, queue_range_index: r.get(3)? })
        })?;
        Ok(rows.collect::<duckdb::Result<Vec<_>>>()?)
    }
}
