//! DuckDB-backed profile store. See `docs/CONTRACT.md` §store.
//!
//! One `Store` wraps one DuckDB connection. `Store` is `Send` but not `Sync`: share it across threads
//! behind a `Mutex`, or give each thread its own connection with [`Store::try_clone`] (all clones see
//! the same database; DuckDB's MVCC lets readers run while the ingest connection writes).
//! Open the database file once per process and clone; a second `Store::open` on the same file from
//! the same process fails on DuckDB's file lock.

mod activity;
mod allmetrics;
mod arrow_cols;
mod atomics;
mod breakdown;
mod buckets;
mod exact;
mod insights;
mod labels;
mod memory;
mod occupancy;
mod schema;
mod screenshots;
mod shaderprof;

pub use allmetrics::{LaneRangeStats, MetricPassStats, MetricSubRow, SeriesRecord, catalog_from_rows};
pub use breakdown::{ActionStallRecord, ShaderSamples};
pub use buckets::{ActionRef, BucketSeries};
pub use exact::ExactCell;
pub use insights::HotspotRecord;
pub use atomics::ATOMIC_PASS_MIN_BYTES;
pub use memory::MemoryScope;
pub use occupancy::ShaderOccupancyRecord;
pub use schema::SCHEMA_VERSION;
pub use screenshots::ScreenshotRecord;
pub use shaderprof::{LineSort, ShaderLinesRecord};

use std::collections::HashMap;
use std::path::Path;

use duckdb::{Connection, OptionalExt, params};
use model::{
    Action, ApiEvent, ApiEventPage, ContextRange, Frame, Marker, MetricInfo, MetricKey, PassFrameValue, PassKey,
    PassStats, Queue, QueueRange, RangeKind, SeriesEnvelope, Stats, TraceDetail, TraceId, TraceMeta,
};

pub use duckdb;

use arrow_cols::{Cols, stream_batches};
use duckdb::arrow::array::Array;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("database error: {0}")]
    Db(#[from] duckdb::Error),
    #[error("arrow conversion error: {0}")]
    Arrow(#[from] duckdb::arrow::error::ArrowError),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("trace {0} not found")]
    TraceNotFound(TraceId),
    #[error("database schema version {found} is not supported (expected {expected})")]
    SchemaVersion { found: i32, expected: i32 },
    #[error("unexpected column type: {0}")]
    ColumnType(String),
    #[error("invalid argument: {0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, Error>;

pub struct Store {
    conn: Connection,
}

const META_COLS: &str = "trace_id, path, name, imported_at_ms, app_name, gpu_name, gpu_clocks, metric_set, \
    sample_interval_ns, warp_sampling_interval, pm_bandwidth_mb, duration_ns, frame_count, action_count, \
    metric_coverage_end_ns, frame_source, warnings";

/// `META_COLS` plus the analysis state, for reads (`meta_from_row`).
const META_READ_COLS: &str = "trace_id, path, name, imported_at_ms, app_name, gpu_name, gpu_clocks, metric_set,     sample_interval_ns, warp_sampling_interval, pm_bandwidth_mb, duration_ns, frame_count, action_count,     metric_coverage_end_ns, frame_source, warnings, coalesce(analysis_state, 'none'), coalesce(analysis_frames, 0),     analysis_start_ns, analysis_end_ns, (SELECT max(ss.screenshot_count) FROM trace_screenshot_state ss WHERE ss.trace_id = traces.trace_id) AS screenshot_count, (SELECT max(ss.collect_screenshot) FROM trace_screenshot_state ss WHERE ss.trace_id = traces.trace_id) AS collect_screenshot";

/// Room for every read statement, so none is re-prepared.
const STATEMENT_CACHE: usize = 96;

/// Tables holding per-trace rows (all keyed by `trace_id`).
const TRACE_TABLES: &[&str] = &[
    "frames", "queues", "markers", "actions", "passes", "contexts", "metrics", "samples", "action_values", "queue_ranges",
    "api_events", "breakdown_metrics", "stall_types", "shaders", "analysed_actions", "action_shader_samples",
    "action_stalls", "hotspot_shaders", "shader_hotspots", "insights", "agent_runs", "shader_occupancy",
    "shader_occupancy_samples", "metric_timings", "metric_values", "metric_series", "metric_subs", "metric_loads", "metric_bucket_grid",
    "metric_buckets", "metric_bucket_series", "metric_range_values", "exact_checks", "trace_capture", "shader_line_shaders",
    "shader_lines", "trace_screenshots", "trace_screenshot_state", "analysis_windows", "traces",
];

/// `RangeKind` from its stored `code()`.
fn range_kind(code: u32) -> Option<RangeKind> {
    Some(match code {
        0 => RangeKind::Submit,
        1 => RangeKind::CommandBuffer,
        2 => RangeKind::Pipeline,
        3 => RangeKind::Barrier,
        4 => RangeKind::Sync,
        _ => return None,
    })
}

const API_EVENT_COLS: &str =
    "idx, queue_row, frame, function_name, call_type, marker, action, range_id, start_ns, end_ns";

fn api_event_from_row(r: &duckdb::Row<'_>) -> duckdb::Result<ApiEvent> {
    Ok(ApiEvent {
        index: r.get(0)?,
        queue_row: r.get(1)?,
        frame: r.get(2)?,
        function_name: r.get(3)?,
        call_type: r.get(4)?,
        marker: r.get(5)?,
        action: r.get(6)?,
        range: r.get(7)?,
        start_ns: r.get(8)?,
        end_ns: r.get(9)?,
    })
}

fn meta_from_row(r: &duckdb::Row<'_>) -> duckdb::Result<(TraceMeta, String)> {
    Ok((
        TraceMeta {
            id: r.get(0)?,
            path: r.get(1)?,
            name: r.get(2)?,
            imported_at_ms: r.get(3)?,
            app_name: r.get(4)?,
            gpu_name: r.get(5)?,
            gpu_clocks: r.get(6)?,
            metric_set: r.get(7)?,
            sample_interval_ns: r.get(8)?,
            warp_sampling_interval: r.get(9)?,
            pm_bandwidth_mb: r.get(10)?,
            duration_ns: r.get(11)?,
            frame_count: r.get(12)?,
            action_count: r.get(13)?,
            metric_coverage_end_ns: r.get(14)?,
            frame_source: r.get(15)?,
            warnings: Vec::new(),
            analysis: model::AnalysisState {
                state: model::AnalysisStatus::parse(&r.get::<_, String>(17)?),
                frames: r.get(18)?,
                window_start_ns: r.get(19)?,
                window_end_ns: r.get(20)?,
                // `fill_analysis_windows`
                ..Default::default()
            },
            screenshot_count: r.get("screenshot_count")?,
            collect_screenshot: r.get("collect_screenshot")?,
        },
        r.get(16)?,
    ))
}

fn finish_meta((mut m, w): (TraceMeta, String)) -> Result<TraceMeta> {
    m.warnings = serde_json::from_str(&w)?;
    Ok(m)
}

/// Inclusive frame range → bounds usable in `frame BETWEEN ? AND ?`.
pub(crate) fn frame_bounds(frames: Option<(u32, u32)>) -> (u32, u32) {
    frames.unwrap_or((0, u32::MAX))
}

/// Optional action time window `[t0, t1)` in ns (a precise selection) → bounds usable in
/// `end_ns > ? AND start_ns < ?`: the actions overlapping it. `None`, or an empty / non-finite window, keeps every
/// action.
pub fn window_bounds(window: Option<(f64, f64)>) -> (f64, f64) {
    match window {
        Some((t0, t1)) if t0.is_finite() && t1.is_finite() && t1 > t0 => (t0, t1),
        _ => (f64::MIN, f64::MAX),
    }
}

/// The window when both ends are given and `end > start` (the commands' `windowStartNs` / `windowEndNs`).
pub fn window_of(start: Option<f64>, end: Option<f64>) -> Option<(f64, f64)> {
    match (start, end) {
        (Some(a), Some(b)) if a.is_finite() && b.is_finite() && b > a => Some((a, b)),
        _ => None,
    }
}

pub(crate) fn stats_from_row(r: &duckdb::Row<'_>, at: usize) -> duckdb::Result<Stats> {
    let n: i64 = r.get(at)?;
    let mean: f64 = r.get(at + 1)?;
    let sd: f64 = r.get::<_, Option<f64>>(at + 7)?.unwrap_or(0.0);
    Ok(Stats {
        n: n.clamp(0, u32::MAX as i64) as u32,
        mean,
        median: r.get(at + 2)?,
        p5: r.get(at + 3)?,
        p95: r.get(at + 4)?,
        min: r.get(at + 5)?,
        max: r.get(at + 6)?,
        cv: if mean == 0.0 { 0.0 } else { sd / mean },
    })
}

/// Aggregate columns producing what `stats_from_row` reads, for a value column `x`. One list-valued
/// `quantile_cont` sorts each group once instead of three times.
pub(crate) fn stats_sql(x: &str) -> String {
    format!(
        "count({x}) AS n_, avg({x}) AS mean_, quantile_cont({x}, [0.5, 0.05, 0.95]) AS q_, \
         min({x}) AS min_, max({x}) AS max_, stddev_pop({x}) AS sd_"
    )
}

/// Columns of `stats_sql` output, flattened into the order `stats_from_row` reads.
pub(crate) const STATS_COLS: &str = "n_, mean_, q_[1], q_[2], q_[3], min_, max_, sd_";

/// DuckDB's memory limit for a store (buffer pool and query state; beyond it DuckDB spills to `<store>.tmp` or
/// fails the query). DuckDB's default is 80 % of the RAM, which it keeps once used: next to the ngfx-mcp processes
/// (≈ 4-5 GiB each) the app process would grow to tens of GiB. The stores measured are ≈ 100-200 MB.
pub const DUCKDB_MEMORY_LIMIT: &str = "2GB";
/// DuckDB worker threads per store at most (its default is one per core, each with its own query state).
pub const DUCKDB_MAX_THREADS: usize = 8;

/// The DuckDB configuration of every store opened from a file ([`DUCKDB_MEMORY_LIMIT`], [`DUCKDB_MAX_THREADS`]).
pub fn duckdb_config() -> Result<duckdb::Config> {
    let threads = std::thread::available_parallelism().map_or(DUCKDB_MAX_THREADS, |n| n.get().min(DUCKDB_MAX_THREADS));
    Ok(duckdb::Config::default().max_memory(DUCKDB_MEMORY_LIMIT)?.threads(threads as i64)?)
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        Self::init(Connection::open_with_flags(path, duckdb_config()?)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        let backfill = schema::create(&conn)?;
        let mut s = Self::wrap(conn)?;
        if backfill {
            // v7 → v8: names, labels and warnings of the existing traces, then the version
            let _failed = s.backfill_v8()?;
            schema::finish_v8(&s.conn)?;
        }
        s.conn.execute_batch(schema::ANALYSIS_WINDOWS_BACKFILL)?;
        Ok(s)
    }

    fn wrap(conn: Connection) -> Result<Self> {
        conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
        // The action × sample range join in `derive_action_values` must run as an IEJoin; with the
        // default threshold DuckDB picks a piecewise merge join when it under-estimates one side
        // (6 s instead of 45 ms for 17k actions × 100k samples).
        conn.execute_batch("SET SESSION merge_join_threshold = 0")?;
        Ok(Self { conn })
    }

    /// Wrap a connection to a database whose schema is already created (e.g. a clone of the app's connection
    /// borrowed by the MCP tools).
    pub fn from_connection(conn: Connection) -> Result<Self> {
        Self::wrap(conn)
    }

    /// A second connection to the same database (e.g. for the ingest thread).
    pub fn try_clone(&self) -> Result<Self> {
        Self::wrap(self.conn.try_clone()?)
    }

    /// Escape hatch for callers needing raw SQL (debugging, ad-hoc queries).
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    // ------------------------------------------------------------------------------------------
    // writes
    // ------------------------------------------------------------------------------------------

    /// Insert a trace row and return its new id (`meta.id` is ignored). The trace starts incomplete:
    /// hidden from `list_traces` until [`Store::mark_trace_complete`].
    pub fn create_trace(&mut self, meta: &TraceMeta) -> Result<TraceId> {
        let id: TraceId = self.conn.query_row("SELECT nextval('trace_id_seq')", [], |r| r.get(0))?;
        let warnings = serde_json::to_string(&meta.warnings)?;
        self.conn.execute(
            &format!("INSERT INTO traces ({META_COLS}, complete) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, false)"),
            params![
                id,
                meta.path,
                meta.name,
                meta.imported_at_ms,
                meta.app_name,
                meta.gpu_name,
                meta.gpu_clocks,
                meta.metric_set,
                meta.sample_interval_ns,
                meta.warp_sampling_interval,
                meta.pm_bandwidth_mb,
                meta.duration_ns,
                meta.frame_count,
                meta.action_count,
                meta.metric_coverage_end_ns,
                meta.frame_source,
                warnings,
            ],
        )?;
        Ok(id)
    }

    /// Overwrite every field of trace `meta.id` except `analysis` (see `set_analysis_state`).
    pub fn update_trace_meta(&mut self, meta: &TraceMeta) -> Result<()> {
        let warnings = serde_json::to_string(&meta.warnings)?;
        let n = self.conn.execute(
            "UPDATE traces SET path = ?, name = ?, imported_at_ms = ?, app_name = ?, gpu_name = ?, gpu_clocks = ?, \
             metric_set = ?, sample_interval_ns = ?, warp_sampling_interval = ?, pm_bandwidth_mb = ?, duration_ns = ?, \
             frame_count = ?, action_count = ?, metric_coverage_end_ns = ?, frame_source = ?, warnings = ? \
             WHERE trace_id = ?",
            params![
                meta.path,
                meta.name,
                meta.imported_at_ms,
                meta.app_name,
                meta.gpu_name,
                meta.gpu_clocks,
                meta.metric_set,
                meta.sample_interval_ns,
                meta.warp_sampling_interval,
                meta.pm_bandwidth_mb,
                meta.duration_ns,
                meta.frame_count,
                meta.action_count,
                meta.metric_coverage_end_ns,
                meta.frame_source,
                warnings,
                meta.id,
            ],
        )?;
        if n == 0 {
            return Err(Error::TraceNotFound(meta.id));
        }
        Ok(())
    }

    /// Flag a trace as fully imported (ingest calls this last), making it visible in `list_traces`.
    pub fn mark_trace_complete(&mut self, id: TraceId) -> Result<()> {
        let n = self.conn.execute("UPDATE traces SET complete = true WHERE trace_id = ?", params![id])?;
        if n == 0 {
            return Err(Error::TraceNotFound(id));
        }
        Ok(())
    }

    /// Delete every trace not flagged complete (an import killed or crashed part-way). Returns their ids.
    pub fn delete_incomplete_traces(&mut self) -> Result<Vec<TraceId>> {
        let ids: Vec<TraceId> = self
            .conn
            .prepare_cached("SELECT trace_id FROM traces WHERE NOT coalesce(complete, false) ORDER BY trace_id")?
            .query_map([], |r| r.get(0))?
            .collect::<duckdb::Result<_>>()?;
        for &id in &ids {
            self.delete_trace(id)?;
        }
        Ok(ids)
    }

    pub fn insert_frames(&mut self, id: TraceId, v: &[Frame]) -> Result<()> {
        let mut app = self.conn.appender("frames")?;
        for f in v {
            app.append_row(params![id, f.index, f.start_ns, f.end_ns])?;
        }
        app.flush()?;
        Ok(())
    }

    pub fn insert_queues(&mut self, id: TraceId, v: &[Queue]) -> Result<()> {
        let mut app = self.conn.appender("queues")?;
        for q in v {
            app.append_row(params![id, q.device_index, q.queue_index, q.row, q.kind, q.name])?;
        }
        app.flush()?;
        Ok(())
    }

    pub fn insert_markers(&mut self, id: TraceId, v: &[Marker]) -> Result<()> {
        let mut app = self.conn.appender("markers")?;
        for m in v {
            app.append_row(params![id, m.id, m.queue_row, m.parent, m.depth, m.name, m.start_ns, m.end_ns, m.frame])?;
        }
        app.flush()?;
        Ok(())
    }

    /// Append actions (may be called once per page / queue). Ids must be unique within the trace.
    pub fn insert_actions(&mut self, id: TraceId, v: &[Action]) -> Result<()> {
        let mut app = self.conn.appender("actions")?;
        for a in v {
            app.append_row(params![
                id,
                a.id,
                a.queue_row,
                a.queue_range_index,
                a.frame,
                a.name,
                a.base_name,
                a.start_ns,
                a.end_ns,
                a.pass_key,
                a.marker,
                a.pipeline,
                a.label
            ])?;
        }
        app.flush()?;
        Ok(())
    }

    /// Append queue ranges (submits, command buffers, pipelines, barriers, sync events). Ids must be
    /// unique within the trace; `ranges_packed` returns them in id order.
    pub fn insert_ranges(&mut self, id: TraceId, v: &[QueueRange]) -> Result<()> {
        let mut app = self.conn.appender("queue_ranges")?;
        for r in v {
            app.append_row(params![
                id,
                r.id,
                r.kind.code(),
                r.queue_row,
                r.index,
                r.name,
                r.debug_name,
                r.start_ns,
                r.end_ns,
                r.frame
            ])?;
        }
        app.flush()?;
        Ok(())
    }

    /// Append API events in call order (`index` ascending; may be called once per page). Each gets the
    /// next position, which is what `api_events` pages by and `find_api_event` returns.
    pub fn insert_api_events(&mut self, id: TraceId, v: &[ApiEvent]) -> Result<()> {
        let tx = self.conn.transaction()?;
        let base: i64 = tx.query_row("SELECT count(*) FROM api_events WHERE trace_id = ?", params![id], |r| r.get(0))?;
        {
            let mut app = tx.appender("api_events")?;
            for (i, e) in v.iter().enumerate() {
                let pos = u32::try_from(base + i as i64)
                    .map_err(|_| Error::ColumnType("api event position overflows u32".into()))?;
                app.append_row(params![
                    id,
                    pos,
                    e.index,
                    e.queue_row,
                    e.frame,
                    e.function_name,
                    e.call_type,
                    e.marker,
                    e.action,
                    e.range,
                    e.start_ns,
                    e.end_ns
                ])?;
            }
            app.flush()?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn insert_passes(&mut self, id: TraceId, v: &[PassKey]) -> Result<()> {
        let mut app = self.conn.appender("passes")?;
        for p in v {
            app.append_row(params![id, p.key, p.label, p.queue_row, p.order_ns, None::<String>, None::<String>, None::<String>])?;
        }
        app.flush()?;
        Ok(())
    }

    pub fn insert_contexts(&mut self, id: TraceId, v: &[ContextRange]) -> Result<()> {
        let mut app = self.conn.appender("contexts")?;
        for c in v {
            app.append_row(params![id, c.process_name, c.pid, c.is_target, c.start_ns, c.end_ns])?;
        }
        app.flush()?;
        Ok(())
    }

    pub fn insert_metrics(&mut self, id: TraceId, v: &[MetricInfo]) -> Result<()> {
        let mut app = self.conn.appender("metrics")?;
        for m in v {
            app.append_row(params![
                id,
                m.key.metric_index,
                m.key.sub_index,
                m.name,
                m.full_id,
                m.category,
                m.description,
                m.value_type,
                m.max_value,
                m.has_series,
                m.has_values
            ])?;
        }
        app.flush()?;
        Ok(())
    }

    /// Append samples `(start_ns, end_ns, value)` of one metric. Insert in time order (pages in order)
    /// so DuckDB's zone maps can prune range scans. Marks the metric `has_series`.
    pub fn insert_samples(&mut self, id: TraceId, key: MetricKey, v: &[(f64, f64, f64)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut app = tx.appender("samples")?;
            for &(s, e, x) in v {
                app.append_row(params![id, key.metric_index, key.sub_index, s, e, x])?;
            }
            app.flush()?;
        }
        if !v.is_empty() {
            tx.execute(
                "UPDATE metrics SET has_series = true WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND NOT has_series",
                params![id, key.metric_index, key.sub_index],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Insert per-action values `(action_id, value)` of one metric. `None` records "no value" (e.g. Nsight
    /// returned null beyond metric coverage). Exact rows replace any existing row for the same action
    /// and metric; derived rows (`exact = false`) replace derived rows but never exact ones.
    pub fn insert_action_values(&mut self, id: TraceId, key: MetricKey, v: &[(u32, Option<f64>)], exact: bool) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS av_stage (action_id UINTEGER NOT NULL, value DOUBLE); DELETE FROM av_stage;",
        )?;
        {
            let mut app = tx.appender_to_catalog_and_db("av_stage", "temp", "main")?;
            for &(a, x) in v {
                app.append_row(params![a, x])?;
            }
            app.flush()?;
        }
        let (mi, si) = (key.metric_index, key.sub_index);
        if exact {
            tx.execute(
                "DELETE FROM action_values WHERE trace_id = ? AND metric_index = ? AND sub_index = ? \
                 AND action_id IN (SELECT action_id FROM av_stage)",
                params![id, mi, si],
            )?;
            tx.execute(
                "INSERT INTO action_values SELECT ?, action_id, ?, ?, value, true FROM av_stage",
                params![id, mi, si],
            )?;
        } else {
            tx.execute(
                "DELETE FROM action_values WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND NOT exact \
                 AND action_id IN (SELECT action_id FROM av_stage)",
                params![id, mi, si],
            )?;
            tx.execute(
                "INSERT INTO action_values SELECT ?1, action_id, ?2, ?3, value, false FROM av_stage \
                 WHERE action_id NOT IN (SELECT action_id FROM action_values \
                     WHERE trace_id = ?1 AND metric_index = ?2 AND sub_index = ?3 AND exact)",
                params![id, mi, si],
            )?;
        }
        tx.execute("DELETE FROM av_stage", [])?;
        if v.iter().any(|(_, x)| x.is_some()) {
            tx.execute(
                "UPDATE metrics SET has_values = true WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND NOT has_values",
                params![id, mi, si],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Derive per-action values from the series: for each action ending at or before the trace's metric
    /// coverage end (all actions when there is none), the overlap-weighted mean of the samples
    /// overlapping it. Replaces earlier derived rows; never touches exact rows.
    pub fn derive_action_values(&mut self, id: TraceId, key: MetricKey) -> Result<()> {
        let (mi, si) = (key.metric_index, key.sub_index);
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM action_values WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND NOT exact",
            params![id, mi, si],
        )?;
        // Filtering both sides before the join leaves only the two range predicates, so DuckDB plans an
        // IEJoin. Keep each CTE referenced once: a materialised CTE makes it fall back to a piecewise
        // merge join that is ~20× slower.
        let n = tx.execute(
            "INSERT INTO action_values
             WITH a AS (
                 SELECT id, start_ns, end_ns FROM actions
                 WHERE trace_id = ?1
                   AND end_ns <= coalesce((SELECT metric_coverage_end_ns FROM traces WHERE trace_id = ?1), 'infinity'::DOUBLE)
                   AND id NOT IN (SELECT action_id FROM action_values
                                  WHERE trace_id = ?1 AND metric_index = ?2 AND sub_index = ?3 AND exact)),
             s AS (SELECT start_ns, end_ns, value FROM samples WHERE trace_id = ?1 AND metric_index = ?2 AND sub_index = ?3),
             -- `<=` on the left so zero-length actions match the sample containing their instant;
             -- for other actions a sample starting exactly at the action end gets weight 0.
             o AS (
                 SELECT a.id, a.start_ns = a.end_ns AS point, s.value,
                        least(a.end_ns, s.end_ns) - greatest(a.start_ns, s.start_ns) AS w
                 FROM a JOIN s ON s.start_ns <= a.end_ns AND s.end_ns > a.start_ns),
             g AS (
                 SELECT id, CASE WHEN sum(w) > 0 THEN sum(value * w) / sum(w) WHEN bool_or(point) THEN avg(value) END AS v
                 FROM o GROUP BY id)
             SELECT ?1, id, ?2, ?3, v, false FROM g WHERE v IS NOT NULL",
            params![id, mi, si],
        )?;
        if n > 0 {
            tx.execute(
                "UPDATE metrics SET has_values = true WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND NOT has_values",
                params![id, mi, si],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Remove a trace and every row belonging to it.
    pub fn delete_trace(&mut self, id: TraceId) -> Result<()> {
        let tx = self.conn.transaction()?;
        for t in TRACE_TABLES {
            tx.execute(&format!("DELETE FROM {t} WHERE trace_id = ?"), params![id])?;
        }
        tx.commit()?;
        Ok(())
    }

    // ------------------------------------------------------------------------------------------
    // reads
    // ------------------------------------------------------------------------------------------

    pub fn list_traces(&self) -> Result<Vec<TraceMeta>> {
        let mut st =
            self.conn.prepare_cached(&format!("SELECT {META_READ_COLS} FROM traces WHERE complete ORDER BY trace_id"))?;
        let rows = st.query_map([], meta_from_row)?.collect::<duckdb::Result<Vec<_>>>()?;
        let mut metas: Vec<TraceMeta> = rows.into_iter().map(finish_meta).collect::<Result<_>>()?;
        self.fill_analysis_windows(&mut metas)?;
        Ok(metas)
    }

    /// Ids of every trace, complete or not (to spot traces a failed job left behind).
    pub fn trace_ids(&self) -> Result<Vec<TraceId>> {
        Ok(self
            .conn
            .prepare_cached("SELECT trace_id FROM traces ORDER BY trace_id")?
            .query_map([], |r| r.get(0))?
            .collect::<duckdb::Result<_>>()?)
    }

    /// Whether the trace finished importing (`None` = no such trace).
    pub fn trace_complete(&self, id: TraceId) -> Result<Option<bool>> {
        Ok(self
            .conn
            .prepare_cached("SELECT coalesce(complete, false) FROM traces WHERE trace_id = ?")?
            .query_row(params![id], |r| r.get(0))
            .optional()?)
    }

    pub fn trace_meta(&self, id: TraceId) -> Result<TraceMeta> {
        let mut st = self.conn.prepare_cached(&format!("SELECT {META_READ_COLS} FROM traces WHERE trace_id = ?"))?;
        let row = st.query_row(params![id], meta_from_row).optional()?;
        let mut meta = finish_meta(row.ok_or(Error::TraceNotFound(id))?)?;
        self.fill_analysis_windows(std::slice::from_mut(&mut meta))?;
        Ok(meta)
    }

    pub fn trace_detail(&self, id: TraceId) -> Result<TraceDetail> {
        let meta = self.trace_meta(id)?;
        let c = &self.conn;

        let frames = c
            .prepare_cached("SELECT idx, start_ns, end_ns FROM frames WHERE trace_id = ? ORDER BY idx")?
            .query_map(params![id], |r| Ok(Frame { index: r.get(0)?, start_ns: r.get(1)?, end_ns: r.get(2)? }))?
            .collect::<duckdb::Result<Vec<_>>>()?;

        let queues = c
            .prepare_cached(
                "SELECT device_index, queue_index, row, kind, name FROM queues WHERE trace_id = ? \
                 ORDER BY row, device_index, queue_index",
            )?
            .query_map(params![id], |r| {
                Ok(Queue {
                    device_index: r.get(0)?,
                    queue_index: r.get(1)?,
                    row: r.get(2)?,
                    kind: r.get(3)?,
                    name: r.get(4)?,
                })
            })?
            .collect::<duckdb::Result<Vec<_>>>()?;

        let markers = c
            .prepare_cached(
                "SELECT id, queue_row, parent, depth, name, start_ns, end_ns, frame FROM markers \
                 WHERE trace_id = ? ORDER BY id",
            )?
            .query_map(params![id], |r| {
                Ok(Marker {
                    id: r.get(0)?,
                    queue_row: r.get(1)?,
                    parent: r.get(2)?,
                    depth: r.get(3)?,
                    name: r.get(4)?,
                    start_ns: r.get(5)?,
                    end_ns: r.get(6)?,
                    frame: r.get(7)?,
                })
            })?
            .collect::<duckdb::Result<Vec<_>>>()?;

        let passes = self.passes(id)?;

        let contexts = c
            .prepare_cached(
                "SELECT process_name, pid, is_target, start_ns, end_ns FROM contexts WHERE trace_id = ? \
                 ORDER BY start_ns, end_ns, process_name",
            )?
            .query_map(params![id], |r| {
                Ok(ContextRange {
                    process_name: r.get(0)?,
                    pid: r.get(1)?,
                    is_target: r.get(2)?,
                    start_ns: r.get(3)?,
                    end_ns: r.get(4)?,
                })
            })?
            .collect::<duckdb::Result<Vec<_>>>()?;

        // has_series / has_values: stored flag, or data present (covers catalog inserted after data).
        let metrics = c
            .prepare_cached(
                "WITH sk AS (SELECT DISTINCT metric_index, sub_index FROM samples WHERE trace_id = ?1),
                      vk AS (SELECT DISTINCT metric_index, sub_index FROM action_values
                             WHERE trace_id = ?1 AND value IS NOT NULL)
                 SELECT m.metric_index, m.sub_index, m.name, m.full_id, m.category, m.description, m.value_type,
                        m.max_value,
                        m.has_series OR EXISTS (SELECT 1 FROM sk WHERE sk.metric_index = m.metric_index AND sk.sub_index = m.sub_index),
                        m.has_values OR EXISTS (SELECT 1 FROM vk WHERE vk.metric_index = m.metric_index AND vk.sub_index = m.sub_index)
                 FROM metrics m WHERE m.trace_id = ?1 ORDER BY m.metric_index, m.sub_index",
            )?
            .query_map(params![id], |r| {
                Ok(MetricInfo {
                    key: MetricKey { metric_index: r.get(0)?, sub_index: r.get(1)? },
                    name: r.get(2)?,
                    full_id: r.get(3)?,
                    category: r.get(4)?,
                    description: r.get(5)?,
                    value_type: r.get(6)?,
                    max_value: r.get(7)?,
                    has_series: r.get(8)?,
                    has_values: r.get(9)?,
                })
            })?
            .collect::<duckdb::Result<Vec<_>>>()?;

        let action_names = self.action_names(id)?;
        let range_names = self.range_names(id)?;
        let api_event_count = self.api_event_count(id)?;

        Ok(TraceDetail {
            meta,
            frames,
            queues,
            markers,
            passes,
            contexts,
            metrics,
            action_names,
            range_names,
            api_event_count,
            pass_label_notes: self.pass_label_notes(id)?,
            capture: self.capture_info(id)?,
        })
    }

    fn passes(&self, id: TraceId) -> Result<Vec<PassKey>> {
        Ok(self
            .conn
            .prepare_cached("SELECT key, label, queue_row, order_ns FROM passes WHERE trace_id = ? ORDER BY order_ns, key")?
            .query_map(params![id], |r| {
                Ok(PassKey { key: r.get(0)?, label: r.get(1)?, queue_row: r.get(2)?, order_ns: r.get(3)? })
            })?
            .collect::<duckdb::Result<Vec<_>>>()?)
    }

    /// All actions of a trace in id order.
    pub fn actions(&self, id: TraceId) -> Result<Vec<Action>> {
        let mut st = self.conn.prepare_cached(
            "SELECT id, queue_row, queue_range_index, frame, name, base_name, start_ns, end_ns, pass_key, marker, \
             pipeline, coalesce(label, base_name) FROM actions WHERE trace_id = ? ORDER BY id",
        )?;
        let mut out = Vec::new();
        for b in stream_batches(&mut st, params![id])? {
            let b = b?;
            let c = Cols::new(&b);
            let (ids, row, qri, frame, name, base) = (c.u32(0)?, c.u32(1)?, c.u32(2)?, c.u32(3)?, c.str(4)?, c.str(5)?);
            let (s, e, pk, mk) = (c.f64(6)?, c.f64(7)?, c.u32(8)?, c.u32(9)?);
            let (pl, label) = (c.u32(10)?, c.str(11)?);
            out.reserve(ids.len());
            for i in 0..ids.len() {
                out.push(Action {
                    id: ids.value(i),
                    queue_row: row.value(i),
                    queue_range_index: qri.value(i),
                    frame: arrow_cols::opt(&frame, i),
                    name: name.value(i).to_owned(),
                    base_name: base.value(i).to_owned(),
                    start_ns: s.value(i),
                    end_ns: e.value(i),
                    pass_key: pk.value(i),
                    marker: arrow_cols::opt(&mk, i),
                    pipeline: arrow_cols::opt(&pl, i),
                    label: label.value(i).to_owned(),
                });
            }
        }
        Ok(out)
    }

    /// Actions in the `model::pack_actions` layout, in id order. Name indices refer to
    /// `TraceDetail::action_names`; depth = innermost marker depth + 1, 0 without a marker.
    pub fn actions_packed(&self, id: TraceId) -> Result<Vec<u8>> {
        // Plain scans, no SQL join/sort/group-by: with ~100k unique names (Nsight appends the call
        // index) a DuckDB GROUP BY + string join costs ~50 ms; a Rust hash pass costs a few.
        let depths: rustc_hash::FxHashMap<u32, u32> = self
            .conn
            .prepare_cached("SELECT id, depth FROM markers WHERE trace_id = ?")?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<duckdb::Result<_>>()?;
        let mut st = self.conn.prepare_cached(
            "SELECT id, coalesce(label, base_name), start_ns, end_ns, pass_key, frame, queue_row, marker FROM actions \
             WHERE trace_id = ?",
        )?;
        let b = arrow_cols::concat(stream_batches(&mut st, params![id])?)?;
        let Some(b) = b else { return Ok(Vec::new()) };
        let c = Cols::new(&b);
        let (ids, names, s, e, pk, fr, row, mk) =
            (c.u32(0)?, c.str(1)?, c.f64(2)?, c.f64(3)?, c.u32(4)?, c.u32(5)?, c.u32(6)?, c.u32(7)?);
        let order = arrow_cols::id_order(&ids);
        let (_, name_idx) = arrow_cols::name_dict(&order, &names);
        // `pack_actions` only reads timing, pass, frame and row from `Action`; the name index and depth
        // ride along in `queue_range_index` and `marker`, which it ignores, so no strings are built.
        // Packed in cache-sized chunks reusing one buffer instead of materialising 100k `Action`s.
        let mut out = Vec::with_capacity(order.len() * model::ACTION_RECORD_BYTES);
        let mut acts: Vec<Action> = Vec::with_capacity(4096);
        for chunk in order.chunks(4096) {
            acts.clear();
            acts.extend(chunk.iter().map(|&i| {
                let depth = arrow_cols::opt(&mk, i).map_or(0, |m| depths.get(&m).map_or(1, |d| d.saturating_add(1)));
                Action {
                    id: 0,
                    queue_row: row.value(i),
                    queue_range_index: name_idx[i],
                    frame: arrow_cols::opt(&fr, i),
                    name: String::new(),
                    base_name: String::new(),
                    start_ns: s.value(i),
                    end_ns: e.value(i),
                    pass_key: pk.value(i),
                    marker: Some(depth.min(u16::MAX as u32)),
                    pipeline: None,
                    label: String::new(),
                }
            }));
            out.extend_from_slice(&model::pack_actions(&acts, |a| a.queue_range_index, |a| a.marker.unwrap_or(0) as u16));
        }
        Ok(out)
    }

    /// Unique action labels in first-appearance (id) order; same numbering as `actions_packed`.
    fn action_names(&self, id: TraceId) -> Result<Vec<String>> {
        let mut st = self.conn.prepare_cached("SELECT id, coalesce(label, base_name) FROM actions WHERE trace_id = ?")?;
        let Some(b) = arrow_cols::concat(stream_batches(&mut st, params![id])?)? else { return Ok(Vec::new()) };
        let c = Cols::new(&b);
        let (ids, names) = (c.u32(0)?, c.str(1)?);
        let order = arrow_cols::id_order(&ids);
        Ok(arrow_cols::name_dict(&order, &names).0.into_iter().map(str::to_owned).collect())
    }

    /// All queue ranges of a trace in id order.
    pub fn ranges(&self, id: TraceId) -> Result<Vec<QueueRange>> {
        let mut st = self.conn.prepare_cached(
            "SELECT id, kind, queue_row, idx, name, debug_name, start_ns, end_ns, frame FROM queue_ranges \
             WHERE trace_id = ? ORDER BY id",
        )?;
        let mut out = Vec::new();
        for b in stream_batches(&mut st, params![id])? {
            let b = b?;
            let c = Cols::new(&b);
            let (ids, kind, row, idx, name, dbg) = (c.u32(0)?, c.u32(1)?, c.u32(2)?, c.u32(3)?, c.str(4)?, c.str(5)?);
            let (s, e, fr) = (c.f64(6)?, c.f64(7)?, c.u32(8)?);
            out.reserve(ids.len());
            for i in 0..ids.len() {
                let k = range_kind(kind.value(i)).ok_or_else(|| Error::ColumnType(format!("range kind {}", kind.value(i))))?;
                out.push(QueueRange {
                    id: ids.value(i),
                    kind: k,
                    queue_row: row.value(i),
                    index: idx.value(i),
                    name: name.value(i).to_owned(),
                    debug_name: arrow_cols::opt_str(&dbg, i).map(str::to_owned),
                    start_ns: s.value(i),
                    end_ns: e.value(i),
                    frame: arrow_cols::opt(&fr, i),
                });
            }
        }
        Ok(out)
    }

    /// Queue ranges in the `model::pack_ranges` layout, in id order. Name indices refer to
    /// `TraceDetail::range_names` (debug name when set, else Nsight's name).
    pub fn ranges_packed(&self, id: TraceId) -> Result<Vec<u8>> {
        let mut st = self.conn.prepare_cached(
            "SELECT id, coalesce(debug_name, name), start_ns, end_ns, frame, queue_row, kind, \
             CASE WHEN debug_name IS NULL THEN 0 ELSE 1 END, idx FROM queue_ranges WHERE trace_id = ?",
        )?;
        let Some(b) = arrow_cols::concat(stream_batches(&mut st, params![id])?)? else { return Ok(Vec::new()) };
        let c = Cols::new(&b);
        let (ids, names, s, e, fr, row, kind) = (c.u32(0)?, c.str(1)?, c.f64(2)?, c.f64(3)?, c.u32(4)?, c.u32(5)?, c.u32(6)?);
        let (has_dbg, idx) = (c.u32(7)?, c.u32(8)?);
        let order = arrow_cols::id_order(&ids);
        let (_, name_idx) = arrow_cols::name_dict(&order, &names);
        // Same bytes as `model::pack_ranges` (checked by a test), written directly so no `QueueRange`
        // strings are built.
        let mut out = Vec::with_capacity(order.len() * model::RANGE_RECORD_BYTES);
        for &i in &order {
            out.extend_from_slice(&s.value(i).to_le_bytes());
            out.extend_from_slice(&e.value(i).to_le_bytes());
            out.extend_from_slice(&name_idx[i].to_le_bytes());
            out.extend_from_slice(&arrow_cols::opt(&fr, i).unwrap_or(u32::MAX).to_le_bytes());
            out.extend_from_slice(&(row.value(i) as u16).to_le_bytes());
            out.push(kind.value(i) as u8);
            out.push(has_dbg.value(i) as u8);
            out.extend_from_slice(&idx.value(i).to_le_bytes());
        }
        Ok(out)
    }

    /// Unique range display names in first-appearance (id) order; same numbering as `ranges_packed`.
    fn range_names(&self, id: TraceId) -> Result<Vec<String>> {
        let mut st =
            self.conn.prepare_cached("SELECT id, coalesce(debug_name, name) FROM queue_ranges WHERE trace_id = ?")?;
        let Some(b) = arrow_cols::concat(stream_batches(&mut st, params![id])?)? else { return Ok(Vec::new()) };
        let c = Cols::new(&b);
        let (ids, names) = (c.u32(0)?, c.str(1)?);
        let order = arrow_cols::id_order(&ids);
        Ok(arrow_cols::name_dict(&order, &names).0.into_iter().map(str::to_owned).collect())
    }

    fn api_event_count(&self, id: TraceId) -> Result<u32> {
        let n: i64 = self
            .conn
            .prepare_cached("SELECT count(*) FROM api_events WHERE trace_id = ?")?
            .query_row(params![id], |r| r.get(0))?;
        Ok(n.clamp(0, u32::MAX as i64) as u32)
    }

    /// API events at positions `[offset, offset + limit)` in call order, plus the total count.
    pub fn api_events(&self, id: TraceId, offset: u32, limit: u32) -> Result<ApiEventPage> {
        let total = self.api_event_count(id)?;
        let end = offset.saturating_add(limit);
        let events = if limit == 0 || offset >= total {
            Vec::new()
        } else {
            self.conn
                .prepare_cached(&format!(
                    "SELECT {API_EVENT_COLS} FROM api_events WHERE trace_id = ? AND pos >= ? AND pos < ? ORDER BY pos"
                ))?
                .query_map(params![id, offset, end], api_event_from_row)?
                .collect::<duckdb::Result<Vec<_>>>()?
        };
        Ok(ApiEventPage { total, offset, events })
    }

    /// Position (the `api_events` offset) of the first API event linked to `action`, else to `range`.
    /// A range no event links to directly (command buffers, sync events) maps to the first timed event
    /// on its queue starting inside it. `None` when nothing matches or neither id is given.
    pub fn find_api_event(&self, id: TraceId, action: Option<u32>, range: Option<u32>) -> Result<Option<u32>> {
        if let Some(a) = action {
            let p: Option<u32> = self
                .conn
                .prepare_cached("SELECT min(pos) FROM api_events WHERE trace_id = ? AND action = ?")?
                .query_row(params![id, a], |r| r.get(0))?;
            if p.is_some() {
                return Ok(p);
            }
        }
        let Some(rg) = range else { return Ok(None) };
        let direct: Option<u32> = self
            .conn
            .prepare_cached("SELECT min(pos) FROM api_events WHERE trace_id = ? AND range_id = ?")?
            .query_row(params![id, rg], |r| r.get(0))?;
        if direct.is_some() {
            return Ok(direct);
        }
        let span: Option<(u32, f64, f64)> = self
            .conn
            .prepare_cached("SELECT queue_row, start_ns, end_ns FROM queue_ranges WHERE trace_id = ? AND id = ?")?
            .query_row(params![id, rg], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((row, s, e)) = span else { return Ok(None) };
        Ok(self
            .conn
            .prepare_cached(
                "SELECT min(pos) FROM api_events WHERE trace_id = ? AND queue_row = ? AND start_ns >= ? AND start_ns <= ?",
            )?
            .query_row(params![id, row, s, e], |r| r.get(0))?)
    }

    /// Min/max/mean of one metric per bucket over `[t0, t1)`, `buckets` equal buckets. A sample counts in
    /// every bucket it overlaps; the mean is weighted by overlap time. Empty buckets are omitted.
    /// Zero samples of a ratio breakdown metric (`model::BreakdownMetric::ratio`: nothing to measure in
    /// that sample) are skipped.
    pub fn series_envelope(&self, id: TraceId, key: MetricKey, t0: f64, t1: f64, buckets: u32) -> Result<SeriesEnvelope> {
        let mut env = SeriesEnvelope { key, t: Vec::new(), min: Vec::new(), max: Vec::new(), mean: Vec::new() };
        if buckets == 0 || !(t1 > t0) || !t0.is_finite() || !t1.is_finite() {
            return Ok(env);
        }
        let skip_zero = self.is_ratio_key(id, key)?;
        let w = (t1 - t0) / buckets as f64;
        // Single-bucket samples (the common case when zoomed out) skip the range/unnest expansion.
        let mut st = self.conn.prepare_cached(
            "WITH s AS (
                 SELECT start_ns, end_ns, value,
                        greatest(floor((start_ns - ?4) / ?6), 0)::BIGINT AS b0,
                        least(ceil((end_ns - ?4) / ?6) - 1, ?7 - 1)::BIGINT AS b1
                 FROM samples
                 WHERE trace_id = ?1 AND metric_index = ?2 AND sub_index = ?3 AND end_ns > ?4 AND start_ns < ?5
                   AND NOT (?8 AND value = 0)),
             x AS (
                 SELECT b0 AS b, start_ns, end_ns, value FROM s WHERE b1 <= b0
                 UNION ALL
                 SELECT unnest(range(b0, b1 + 1)) AS b, start_ns, end_ns, value FROM s WHERE b1 > b0),
             y AS (
                 SELECT b, value, start_ns = end_ns AS point,
                        least(end_ns, ?4 + (b + 1) * ?6) - greatest(start_ns, ?4 + b * ?6) AS ov
                 FROM x)
             SELECT b, min(value), max(value),
                    CASE WHEN sum(ov) > 0 THEN sum(value * ov) / sum(ov) ELSE avg(value) END
             FROM y WHERE ov > 0 OR point
             GROUP BY b ORDER BY b",
        )?;
        for b in stream_batches(&mut st, params![id, key.metric_index, key.sub_index, t0, t1, w, buckets as i64, skip_zero])? {
            let b = b?;
            let c = Cols::new(&b);
            let (bi, mn, mx, me) = (c.i64(0)?, c.f64(1)?, c.f64(2)?, c.f64(3)?);
            for i in 0..bi.len() {
                env.t.push(t0 + bi.value(i) as f64 * w);
                env.min.push(mn.value(i) as f32);
                env.max.push(mx.value(i) as f32);
                env.mean.push(me.value(i) as f32);
            }
        }
        Ok(env)
    }

    /// Per pass (in `order_ns` order), duration stats across the frames in range (inclusive; `None` =
    /// all frames) and, per requested metric, stats of the per-frame action values. Several actions
    /// sharing a pass key in one frame count as one: durations summed, values duration-weighted.
    /// Passes with no action in the frame range are omitted.
    pub fn pass_stats(&self, id: TraceId, frames: Option<(u32, u32)>, keys: &[MetricKey]) -> Result<Vec<PassStats>> {
        self.pass_stats_in(id, frames, None, keys)
    }

    /// [`Self::pass_stats`] over the actions of the frame range that overlap `window` (`[t0, t1)` ns; `None` = no
    /// time filter): a precise time selection counts the pass instances it touches, each with its whole duration and
    /// Nsight's value over the whole action.
    pub fn pass_stats_in(&self, id: TraceId, frames: Option<(u32, u32)>, window: Option<(f64, f64)>, keys: &[MetricKey]) -> Result<Vec<PassStats>> {
        let (f0, f1) = frame_bounds(frames);
        let (w0, w1) = window_bounds(window);
        let mut st = self.conn.prepare_cached(&format!(
            "WITH pf AS (
                 SELECT pass_key, frame, sum(end_ns - start_ns) AS d, count(*) AS c FROM actions
                 WHERE trace_id = ?1 AND frame BETWEEN ?2 AND ?3 AND end_ns > ?4 AND start_ns < ?5 GROUP BY pass_key, frame),
             ds AS (SELECT pass_key, {}, max(c) AS maxc FROM pf GROUP BY pass_key)
             SELECT p.key, p.label, p.queue_row, p.order_ns, {STATS_COLS}, maxc
             FROM ds JOIN passes p ON p.trace_id = ?1 AND p.key = ds.pass_key
             ORDER BY p.order_ns, p.key",
            stats_sql("d")
        ))?;
        let mut out = Vec::new();
        for row in st.query_map(params![id, f0, f1, w0, w1], |r| {
            Ok((
                PassStats {
                    pass: PassKey { key: r.get(0)?, label: r.get(1)?, queue_row: r.get(2)?, order_ns: r.get(3)? },
                    duration_ns: stats_from_row(r, 4)?,
                    metrics: Vec::new(),
                    pending: Vec::new(),
                },
                r.get::<_, i64>(12)?,
            ))
        })? {
            let (p, _maxc) = row?;
            out.push(p);
        }
        if keys.is_empty() || out.is_empty() {
            return Ok(out);
        }

        // Nsight's exact per-action values only (docs/ALL_METRICS.md "Nsight-exact values"): an instance without an
        // exact row is pending (fetched on demand), never replaced by a value derived from the samples. A pass has at
        // most one action per frame by construction (`model::PassKey`); a frame with several is left out.
        let (exact, acts) = self.exact_action_rows(id, frames, window, None, keys)?;
        let mut per: HashMap<(u32, MetricKey), (Vec<f64>, u32)> = HashMap::new();
        let mut per_frame: HashMap<(u32, u32), u32> = HashMap::new();
        for a in &acts {
            *per_frame.entry((a.pass_key, a.frame)).or_default() += 1;
        }
        for a in &acts {
            if per_frame.get(&(a.pass_key, a.frame)).copied().unwrap_or(0) != 1 {
                continue;
            }
            for k in keys {
                let e = per.entry((a.pass_key, *k)).or_default();
                match exact.get(&(a.id, *k)) {
                    Some(Some(v)) => e.0.push(*v),
                    Some(None) => {}
                    None if a.in_coverage => e.1 += 1,
                    None => {}
                }
            }
        }
        for p in &mut out {
            let mut pending = Vec::with_capacity(keys.len());
            p.metrics = keys
                .iter()
                .map(|k| match per.remove(&(p.pass.key, *k)) {
                    Some((v, 0)) => {
                        pending.push(0);
                        (*k, model::stats_of(v))
                    }
                    Some((_, n)) => {
                        pending.push(n);
                        (*k, None)
                    }
                    None => {
                        pending.push(0);
                        (*k, None)
                    }
                })
                .collect();
            p.pending = pending;
        }
        Ok(out)
    }

    /// Actions of frames `[f0, f1]` overlapping `window` (one pass with `pass`) and their exact values of `keys`:
    /// `(action, key) → value` (`None` = Nsight has no value there; a missing entry = not fetched yet).
    #[allow(clippy::type_complexity)]
    pub(crate) fn exact_action_rows(
        &self,
        id: TraceId,
        frames: Option<(u32, u32)>,
        window: Option<(f64, f64)>,
        pass: Option<u32>,
        keys: &[MetricKey],
    ) -> Result<(HashMap<(u32, MetricKey), Option<f64>>, Vec<ExactAction>)> {
        let (f0, f1) = frame_bounds(frames);
        let (w0, w1) = window_bounds(window);
        let (p0, p1) = pass.map_or((0, u32::MAX), |p| (p, p));
        let mut st = self.conn.prepare_cached(
            "SELECT a.id, a.pass_key, a.frame, a.start_ns, a.end_ns,
                    a.end_ns <= coalesce((SELECT metric_coverage_end_ns FROM traces WHERE trace_id = ?1), 'infinity'::DOUBLE)
             FROM actions a WHERE a.trace_id = ?1 AND a.frame BETWEEN ?2 AND ?3 AND a.pass_key BETWEEN ?4 AND ?5
               AND a.end_ns > ?6 AND a.start_ns < ?7 ORDER BY a.start_ns",
        )?;
        let acts: Vec<ExactAction> = st
            .query_map(params![id, f0, f1, p0, p1, w0, w1], |r| {
                Ok(ExactAction { id: r.get(0)?, pass_key: r.get(1)?, frame: r.get(2)?, start_ns: r.get(3)?, end_ns: r.get(4)?, in_coverage: r.get(5)? })
            })?
            .collect::<duckdb::Result<_>>()?;
        let mut exact: HashMap<(u32, MetricKey), Option<f64>> = HashMap::new();
        if keys.is_empty() || acts.is_empty() {
            return Ok((exact, acts));
        }
        let mut mis: Vec<u32> = keys.iter().map(|k| k.metric_index).collect();
        let mut sis: Vec<u32> = keys.iter().map(|k| k.sub_index).collect();
        for v in [&mut mis, &mut sis] {
            v.sort_unstable();
            v.dedup();
        }
        let (mis, sis) = (int_list(&mis), int_list(&sis));
        let ids: std::collections::HashSet<u32> = acts.iter().map(|a| a.id).collect();
        let (lo, hi) = (acts.iter().map(|a| a.id).min().unwrap_or(0), acts.iter().map(|a| a.id).max().unwrap_or(0));
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT action_id, metric_index, sub_index, value FROM action_values
             WHERE trace_id = ?1 AND exact AND action_id BETWEEN ?2 AND ?3 AND metric_index IN ({mis}) AND sub_index IN ({sis})"
        ))?;
        let want: std::collections::HashSet<MetricKey> = keys.iter().copied().collect();
        for b in stream_batches(&mut st, params![id, lo, hi])? {
            let b = b?;
            let c = Cols::new(&b);
            let (ai, mi, si, v) = (c.u32(0)?, c.u32(1)?, c.u32(2)?, c.f64(3)?);
            for i in 0..ai.len() {
                let key = MetricKey { metric_index: mi.value(i), sub_index: si.value(i) };
                if !want.contains(&key) || !ids.contains(&ai.value(i)) {
                    continue;
                }
                exact.insert((ai.value(i), key), if v.is_null(i) { None } else { Some(v.value(i)) });
            }
        }
        Ok((exact, acts))
    }

    /// One pass's duration (summed over its actions) and Nsight's exact value of `key` in each frame in range.
    /// `action_id` is the pass's first action in that frame. `value` is `None` without `key`, where Nsight has no
    /// value, or while the exact value is not fetched yet (`pending`; a frame with several actions has none).
    pub fn pass_frame_values(
        &self,
        id: TraceId,
        pass_key: u32,
        key: Option<MetricKey>,
        frames: Option<(u32, u32)>,
    ) -> Result<Vec<PassFrameValue>> {
        self.pass_frame_values_in(id, pass_key, key, frames, None)
    }

    /// [`Self::pass_frame_values`] over the instances overlapping `window` (`[t0, t1)` ns; `None` = no time filter).
    pub fn pass_frame_values_in(
        &self,
        id: TraceId,
        pass_key: u32,
        key: Option<MetricKey>,
        frames: Option<(u32, u32)>,
        window: Option<(f64, f64)>,
    ) -> Result<Vec<PassFrameValue>> {
        let keys: Vec<MetricKey> = key.into_iter().collect();
        let (exact, acts) = self.exact_action_rows(id, frames, window, Some(pass_key), &keys)?;
        let mut per_frame: std::collections::BTreeMap<u32, Vec<&ExactAction>> = std::collections::BTreeMap::new();
        for a in &acts {
            per_frame.entry(a.frame).or_default().push(a);
        }
        Ok(per_frame
            .into_iter()
            .map(|(frame, v)| {
                let first = v.iter().map(|a| a.id).min().unwrap_or(0);
                let dur: f64 = v.iter().map(|a| a.end_ns - a.start_ns).sum();
                let (value, pending) = match (key, v.as_slice()) {
                    (Some(k), [a]) => match exact.get(&(a.id, k)) {
                        Some(x) => (*x, false),
                        None => (None, a.in_coverage),
                    },
                    _ => (None, false),
                };
                PassFrameValue { frame, action_id: first, duration_ns: dur, value, pending }
            })
            .collect())
    }
}

/// An action as the exact-value readers see it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExactAction {
    pub id: u32,
    pub pass_key: u32,
    pub frame: u32,
    pub start_ns: f64,
    pub end_ns: f64,
    /// Inside the metric coverage (Nsight has values there).
    pub in_coverage: bool,
}

/// `1, 2, 3` (u32 values only, so inlining into SQL is safe).
pub(crate) fn int_list(v: &[u32]) -> String {
    v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", ")
}
