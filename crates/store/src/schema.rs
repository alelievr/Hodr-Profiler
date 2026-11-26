//! Schema creation (idempotent) and versioning.

use duckdb::{Connection, OptionalExt};

use crate::{Error, Result};

/// v1 → v2 (feature 2): `traces.complete`, `actions.pipeline` + `actions.label`, tables `queue_ranges`
/// and `api_events`. v2 → v3 (feature 3): `traces.analysis_*`, tables `breakdown_metrics`,
/// `stall_types`, `shaders`, `analysed_actions`, `action_shader_samples`, `action_stalls`. v3 → v4 (agent
/// phase 2): tables `hotspot_shaders`, `shader_hotspots`, `insights` (+ sequence `insight_id_seq`).
/// v4 → v5 (data only): per-action 0 values of ratio breakdown metrics (`model::BreakdownMetric::ratio`,
/// Nsight's 0/0) become "no value", as the analysis now stores them. v5 → v6: table `agent_runs` (the in-app
/// agent's run journal; created by the DDL). v6 → v7: tables `shader_occupancy` and `shader_occupancy_samples`
/// ("Shaders in flight", created by the DDL). v7 → v8: `shaders.display_name` (entry point resolved through the
/// per-shader occupancy metrics), `passes.api_label` / `label_source` / `label_shaders` (pass labels naming
/// their shaders), table `shader_pipelines` (catalog pipeline names); a backfill (`Store::backfill_v8`) fills
/// the names and labels of existing traces and cleans their warnings before the version is set.
/// v8 → v9 (roadmap item 4, all GPU metrics): tables `metric_timings`, `metric_values`, `metric_series`, `metric_subs`,
/// `metric_loads` (created by the DDL). v9 → v10 (bucket aggregates of the metric lanes): tables `metric_bucket_grid`,
/// `metric_buckets`, `metric_bucket_series`, `metric_range_values` (created by the DDL). v10 → v11 (Nsight-exact
/// values): table `exact_checks` (created by the DDL). v11 → v12 (shader profiling capture): tables `trace_capture`,
/// `shader_line_shaders` and `shader_lines` (created by the DDL), columns `hotspot_shaders.sass` and
/// `shader_hotspots.sass` (`MIGRATE_V11_COLUMNS`, run for every older version). v12 → v13 (trace screenshots): tables
/// `trace_screenshots` and `trace_screenshot_state` (created by the DDL; older traces read theirs lazily from the file).
/// Columns added by a migration are appended last in the fresh DDL too, so the appender's positional
/// rows fit both.
pub const SCHEMA_VERSION: i32 = 13;

/// No primary keys / ART indexes: they slow the appender down and DuckDB's zone maps (rows are
/// appended trace by trace, in time order) already prune scans by `trace_id` and time.
const DDL: &str = "
CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);
CREATE SEQUENCE IF NOT EXISTS trace_id_seq START 1;
CREATE TABLE IF NOT EXISTS traces (
    trace_id BIGINT NOT NULL,
    path VARCHAR NOT NULL,
    name VARCHAR NOT NULL,
    imported_at_ms BIGINT NOT NULL,
    app_name VARCHAR,
    gpu_name VARCHAR,
    gpu_clocks VARCHAR,
    metric_set VARCHAR,
    sample_interval_ns DOUBLE,
    warp_sampling_interval UINTEGER,
    pm_bandwidth_mb UINTEGER,
    duration_ns DOUBLE NOT NULL,
    frame_count UINTEGER NOT NULL,
    action_count UINTEGER NOT NULL,
    metric_coverage_end_ns DOUBLE,
    frame_source VARCHAR NOT NULL,
    warnings VARCHAR NOT NULL, -- JSON array of strings
    complete BOOLEAN NOT NULL DEFAULT false, -- set at the very end of an import
    analysis_state VARCHAR DEFAULT 'none', -- model::AnalysisStatus
    analysis_frames UINTEGER DEFAULT 0,
    analysis_start_ns DOUBLE,
    analysis_end_ns DOUBLE
);
CREATE TABLE IF NOT EXISTS frames (
    trace_id BIGINT NOT NULL,
    idx UINTEGER NOT NULL,
    start_ns DOUBLE NOT NULL,
    end_ns DOUBLE NOT NULL
);
CREATE TABLE IF NOT EXISTS queues (
    trace_id BIGINT NOT NULL,
    device_index UINTEGER NOT NULL,
    queue_index UINTEGER NOT NULL,
    row UINTEGER NOT NULL,
    kind VARCHAR NOT NULL,
    name VARCHAR NOT NULL
);
CREATE TABLE IF NOT EXISTS markers (
    trace_id BIGINT NOT NULL,
    id UINTEGER NOT NULL,
    queue_row UINTEGER NOT NULL,
    parent UINTEGER,
    depth UINTEGER NOT NULL,
    name VARCHAR NOT NULL,
    start_ns DOUBLE NOT NULL,
    end_ns DOUBLE NOT NULL,
    frame UINTEGER
);
CREATE TABLE IF NOT EXISTS actions (
    trace_id BIGINT NOT NULL,
    id UINTEGER NOT NULL,
    queue_row UINTEGER NOT NULL,
    queue_range_index UINTEGER NOT NULL,
    frame UINTEGER,
    name VARCHAR NOT NULL,
    base_name VARCHAR NOT NULL,
    start_ns DOUBLE NOT NULL,
    end_ns DOUBLE NOT NULL,
    pass_key UINTEGER NOT NULL,
    marker UINTEGER,
    pipeline UINTEGER,
    label VARCHAR NOT NULL
);
CREATE TABLE IF NOT EXISTS passes (
    trace_id BIGINT NOT NULL,
    key UINTEGER NOT NULL,
    label VARCHAR NOT NULL, -- shown label (names the pass's shaders when derived, v8)
    queue_row UINTEGER NOT NULL,
    order_ns DOUBLE NOT NULL,
    api_label VARCHAR, -- v8: the API-call label when `label` was derived from shaders, else NULL
    label_source VARCHAR, -- v8: model::LABEL_SOURCE_* of a derived label
    label_shaders VARCHAR -- v8: JSON array of the shader display names a derived label names
);
CREATE TABLE IF NOT EXISTS contexts (
    trace_id BIGINT NOT NULL,
    process_name VARCHAR NOT NULL,
    pid UINTEGER,
    is_target BOOLEAN NOT NULL,
    start_ns DOUBLE NOT NULL,
    end_ns DOUBLE NOT NULL
);
CREATE TABLE IF NOT EXISTS metrics (
    trace_id BIGINT NOT NULL,
    metric_index UINTEGER NOT NULL,
    sub_index UINTEGER NOT NULL,
    name VARCHAR NOT NULL,
    full_id VARCHAR NOT NULL,
    category VARCHAR NOT NULL,
    description VARCHAR NOT NULL,
    value_type VARCHAR,
    max_value DOUBLE,
    has_series BOOLEAN NOT NULL,
    has_values BOOLEAN NOT NULL
);
CREATE TABLE IF NOT EXISTS samples (
    trace_id BIGINT NOT NULL,
    metric_index UINTEGER NOT NULL,
    sub_index UINTEGER NOT NULL,
    start_ns DOUBLE NOT NULL,
    end_ns DOUBLE NOT NULL,
    value DOUBLE NOT NULL
);
CREATE TABLE IF NOT EXISTS action_values (
    trace_id BIGINT NOT NULL,
    action_id UINTEGER NOT NULL,
    metric_index UINTEGER NOT NULL,
    sub_index UINTEGER NOT NULL,
    value DOUBLE,
    exact BOOLEAN NOT NULL
);
CREATE TABLE IF NOT EXISTS queue_ranges (
    trace_id BIGINT NOT NULL,
    id UINTEGER NOT NULL,
    kind UTINYINT NOT NULL, -- model::RangeKind::code
    queue_row UINTEGER NOT NULL,
    idx UINTEGER NOT NULL,
    name VARCHAR NOT NULL,
    debug_name VARCHAR,
    start_ns DOUBLE NOT NULL,
    end_ns DOUBLE NOT NULL,
    frame UINTEGER
);
CREATE TABLE IF NOT EXISTS api_events (
    trace_id BIGINT NOT NULL,
    pos UINTEGER NOT NULL, -- 0-based position in call order (paging offset)
    idx UINTEGER NOT NULL, -- Nsight event_index
    queue_row UINTEGER,
    frame UINTEGER,
    function_name VARCHAR NOT NULL,
    call_type VARCHAR NOT NULL,
    marker UINTEGER,
    action UINTEGER,
    range_id UINTEGER,
    start_ns DOUBLE,
    end_ns DOUBLE
);
-- feature 3: written by the analyze job
CREATE TABLE IF NOT EXISTS breakdown_metrics (
    trace_id BIGINT NOT NULL,
    pos UINTEGER NOT NULL, -- order of model::BREAKDOWN_METRICS
    name VARCHAR NOT NULL,
    grp VARCHAR NOT NULL,
    unit VARCHAR NOT NULL,
    metric_index UINTEGER NOT NULL,
    sub_index UINTEGER NOT NULL,
    full_id VARCHAR NOT NULL
);
CREATE TABLE IF NOT EXISTS stall_types (
    trace_id BIGINT NOT NULL,
    idx UINTEGER NOT NULL,
    name VARCHAR NOT NULL,
    short_name VARCHAR NOT NULL,
    r FLOAT NOT NULL,
    g FLOAT NOT NULL,
    b FLOAT NOT NULL,
    a FLOAT NOT NULL
);
CREATE TABLE IF NOT EXISTS shaders (
    trace_id BIGINT NOT NULL,
    idx UINTEGER NOT NULL,
    name VARCHAR NOT NULL,
    stage VARCHAR NOT NULL,
    file VARCHAR NOT NULL,
    pipelines VARCHAR NOT NULL, -- JSON array of catalog pipeline indices
    display_name VARCHAR -- v8: model::resolve_shader_display_names (entry point)
);
CREATE TABLE IF NOT EXISTS shader_pipelines ( -- v8: shader catalog pipelines (name = debug name or handle)
    trace_id BIGINT NOT NULL,
    pipeline_index UINTEGER NOT NULL,
    name VARCHAR NOT NULL
);
CREATE TABLE IF NOT EXISTS analysed_actions ( -- one row per action whose stalls were read
    trace_id BIGINT NOT NULL,
    action_id UINTEGER NOT NULL,
    samples UINTEGER NOT NULL, -- sum over the kept shaders
    mixed BOOLEAN NOT NULL,
    top_type UTINYINT, -- stall type with the most samples (ties: lower index); NULL = no samples
    type_counts BLOB NOT NULL -- u32 LE samples per stall type index, summed over the kept shaders
);
CREATE TABLE IF NOT EXISTS action_shader_samples (
    trace_id BIGINT NOT NULL,
    action_id UINTEGER NOT NULL,
    shader_index UINTEGER NOT NULL,
    samples UINTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS action_stalls (
    trace_id BIGINT NOT NULL,
    action_id UINTEGER NOT NULL,
    shader_index UINTEGER NOT NULL,
    type_index UINTEGER NOT NULL,
    samples UINTEGER NOT NULL
);
-- v4: analysis phase hotspots (shader source lines over the analysis window)
CREATE TABLE IF NOT EXISTS hotspot_shaders ( -- one row per shader whose hotspots were read
    trace_id BIGINT NOT NULL,
    shader_index UINTEGER NOT NULL,
    samples UBIGINT NOT NULL, -- shader samples in the window
    total_lines UINTEGER NOT NULL, -- lines Nsight reported (only the hottest are kept)
    window_start_ns DOUBLE NOT NULL,
    window_end_ns DOUBLE NOT NULL,
    sass VARCHAR -- v12: JSON model::SassCounters of the shader over the window, NULL = not available
);
CREATE TABLE IF NOT EXISTS shader_hotspots (
    trace_id BIGINT NOT NULL,
    shader_index UINTEGER NOT NULL,
    rank UINTEGER NOT NULL,
    file VARCHAR NOT NULL,
    line UINTEGER,
    line_text VARCHAR,
    samples UBIGINT NOT NULL,
    pct_of_total DOUBLE NOT NULL,
    stalls VARCHAR NOT NULL, -- JSON [[type_index, samples], ...]
    sass VARCHAR -- v12: JSON model::SassCounters of the line, NULL = not available
);
-- v4: evidence-checked agent insights
CREATE SEQUENCE IF NOT EXISTS insight_id_seq START 1;
CREATE TABLE IF NOT EXISTS insights (
    id BIGINT NOT NULL,
    trace_id BIGINT NOT NULL,
    run_id VARCHAR,
    created_at_ms BIGINT NOT NULL,
    category VARCHAR NOT NULL,
    severity VARCHAR NOT NULL,
    title VARCHAR NOT NULL,
    body VARCHAR NOT NULL -- the whole model::Insight as JSON
);
-- v6: the in-app agent's runs (raw transcripts stay on disk next to the app data)
CREATE TABLE IF NOT EXISTS agent_runs (
    run_id VARCHAR NOT NULL,
    trace_id BIGINT NOT NULL,
    started_at_ms BIGINT NOT NULL,
    status VARCHAR NOT NULL,
    body VARCHAR NOT NULL -- the whole model::AgentRunRecord as JSON
);
-- v7: Shaders in flight: per-shader warp occupancy series of the analysis window
CREATE TABLE IF NOT EXISTS shader_occupancy ( -- one row per per-shader occupancy metric the analysis checked
    trace_id BIGINT NOT NULL,
    shader_index UINTEGER NOT NULL, -- shader catalog index on device_index
    device_index UINTEGER NOT NULL,
    metric_index UINTEGER NOT NULL,
    sub_index UINTEGER NOT NULL, -- the Occupancy % sub-metric
    name VARCHAR NOT NULL, -- catalog name: entry point + hash
    full_id VARCHAR NOT NULL,
    max_warps DOUBLE NOT NULL, -- warp slots per SM
    next_offset UBIGINT NOT NULL, -- samples of the series read so far (resume offset)
    checked_end_ns DOUBLE NOT NULL, -- the series is read up to here
    nonzero UBIGINT NOT NULL, -- non-zero samples stored
    peak_pct DOUBLE NOT NULL
);
CREATE TABLE IF NOT EXISTS shader_occupancy_samples ( -- non-zero samples only (zeros = not resident)
    trace_id BIGINT NOT NULL,
    shader_index UINTEGER NOT NULL,
    start_ns DOUBLE NOT NULL,
    end_ns DOUBLE NOT NULL,
    pct DOUBLE NOT NULL -- % of the SM's warp slots
);
-- v9: all GPU metrics (roadmap item 4): the base sub-metric (0) of every catalog metric over the whole trace
CREATE TABLE IF NOT EXISTS metric_timings ( -- the PM sample grid (get_metric_data query=sample_timings)
    trace_id BIGINT NOT NULL,
    sample_index UINTEGER NOT NULL,
    start_ns DOUBLE NOT NULL,
    end_ns DOUBLE NOT NULL
);
CREATE TABLE IF NOT EXISTS metric_values ( -- sub-metric 0 per grid sample; NULL = no data (a ratio's 0/0)
    trace_id BIGINT NOT NULL,
    metric_index USMALLINT NOT NULL,
    sample_index UINTEGER NOT NULL,
    value FLOAT
);
CREATE TABLE IF NOT EXISTS metric_series ( -- load state of each base series
    trace_id BIGINT NOT NULL,
    metric_index UINTEGER NOT NULL,
    state VARCHAR NOT NULL, -- model::SeriesState
    coverage VARCHAR NOT NULL, -- JSON [[i0, i1), ...] sample indices stored
    max_value DOUBLE,
    errors UINTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS metric_subs ( -- every sub-metric and how it derives from sub-metric 0
    trace_id BIGINT NOT NULL,
    metric_index UINTEGER NOT NULL,
    sub_index UINTEGER NOT NULL,
    metric_name VARCHAR NOT NULL,
    description VARCHAR NOT NULL,
    name VARCHAR NOT NULL, -- catalog sub-metric name (the unit)
    full_id VARCHAR NOT NULL,
    multiplier DOUBLE,
    max_value DOUBLE,
    derivable BOOLEAN NOT NULL,
    factor DOUBLE, -- value = base * factor * cycles^cycles_exp * dur_ns^dur_exp
    cycles_exp TINYINT NOT NULL,
    dur_exp TINYINT NOT NULL,
    domain VARCHAR, -- model::ClockDomain of the cycles
    check_error DOUBLE -- median relative error against fetched samples
);
CREATE TABLE IF NOT EXISTS metric_loads ( -- one row per trace whose load ran
    trace_id BIGINT NOT NULL,
    state VARCHAR NOT NULL, -- running | partial | done
    requested BOOLEAN NOT NULL, -- resume at app start
    workers UINTEGER NOT NULL,
    updated_ms BIGINT NOT NULL,
    message VARCHAR NOT NULL
);
-- v10: per-bucket aggregates of the metric lanes (docs/ALL_METRICS.md, Bucket aggregates): Nsight's `value` of a
-- lane's sub-metric over each bucket of level L (2^L equal buckets over [0, end_ns))
CREATE TABLE IF NOT EXISTS metric_bucket_grid ( -- one row per trace: the bucket levels' extent
    trace_id BIGINT NOT NULL,
    end_ns DOUBLE NOT NULL,
    samples UINTEGER NOT NULL -- PM samples over [0, end_ns) (counts → per-sample values)
);
CREATE TABLE IF NOT EXISTS metric_buckets (
    trace_id BIGINT NOT NULL,
    metric_index USMALLINT NOT NULL,
    sub_index UTINYINT NOT NULL,
    level UTINYINT NOT NULL,
    bucket UINTEGER NOT NULL,
    value FLOAT -- NULL = no value (beyond the metric coverage)
);
CREATE TABLE IF NOT EXISTS metric_bucket_series ( -- buckets fetched per (metric, sub-metric, level)
    trace_id BIGINT NOT NULL,
    metric_index UINTEGER NOT NULL,
    sub_index UINTEGER NOT NULL,
    level UTINYINT NOT NULL,
    coverage VARCHAR NOT NULL -- JSON [[b0, b1), ...] bucket indices stored
);
-- Nsight's exact `value` of a sub-metric over an arbitrary time range [start_ns, end_ns) (a selection, a frame, a
-- pass instance): the general cache next to the bucket grid (whose (level, bucket) key is the range
-- [bucket·w, (bucket+1)·w) with w = end_ns / 2^level) and the per-action `action_values` (exact)
CREATE TABLE IF NOT EXISTS metric_range_values (
    trace_id BIGINT NOT NULL,
    metric_index USMALLINT NOT NULL,
    sub_index UTINYINT NOT NULL,
    start_ns DOUBLE NOT NULL,
    end_ns DOUBLE NOT NULL,
    value DOUBLE -- NULL = no value (e.g. a ratio's 0/0, beyond the metric coverage)
);
-- v11: per-trace spot checks of the metrics computed from samples (docs/ALL_METRICS.md \"Nsight-exact values\"): a PM
-- stall metric's time-weighted sample mean against Nsight's value over a few actions; ok = computed locally
CREATE TABLE IF NOT EXISTS exact_checks (
    trace_id BIGINT NOT NULL,
    metric_index UINTEGER NOT NULL,
    pairs UINTEGER NOT NULL,
    max_rel_err DOUBLE NOT NULL,
    ok BOOLEAN NOT NULL,
    checked_ms BIGINT NOT NULL
);
-- v12: how the app collected a trace (one row, absent for imported files)
CREATE TABLE IF NOT EXISTS trace_capture (
    trace_id BIGINT NOT NULL,
    preset VARCHAR NOT NULL, -- model::CollectPreset serde name
    effective_config VARCHAR NOT NULL -- JSON: Nsight's effective trace_configuration (null when not reported)
);
-- v12: shaders whose full per-line data was read (analysis phase hotspots, get_shader_profile line_performance)
CREATE TABLE IF NOT EXISTS shader_line_shaders (
    trace_id BIGINT NOT NULL,
    shader_index UINTEGER NOT NULL,
    source_type VARCHAR NOT NULL, -- source | intermediate
    samples UBIGINT NOT NULL,
    sass VARCHAR, -- JSON model::SassCounters, NULL = not available
    code_lines UINTEGER NOT NULL,
    window_start_ns DOUBLE NOT NULL,
    window_end_ns DOUBLE NOT NULL
);
-- v12: every line with samples or executed instructions
CREATE TABLE IF NOT EXISTS shader_lines (
    trace_id BIGINT NOT NULL,
    shader_index UINTEGER NOT NULL,
    file_index UINTEGER NOT NULL,
    file VARCHAR NOT NULL,
    line UINTEGER NOT NULL,
    text VARCHAR,
    samples UBIGINT NOT NULL,
    stalls VARCHAR NOT NULL, -- JSON [[type_index, samples], ...]
    inst_executed UBIGINT, -- Nsight sass_counters, NULL = not available
    thread_inst_pred_on UBIGINT,
    active_threads DOUBLE
);
-- v13: the screenshots Nsight stored in the trace (get_trace_info query=screenshots; no frame or time attached)
CREATE TABLE IF NOT EXISTS trace_screenshots (
    trace_id BIGINT NOT NULL,
    idx UINTEGER NOT NULL,
    width UINTEGER NOT NULL,
    height UINTEGER NOT NULL,
    byte_count UBIGINT NOT NULL,
    png BLOB NOT NULL,
    thumb_png BLOB -- ≈ 320 px wide, NULL when the PNG could not be decoded
);
-- v13: one row per trace whose screenshots were read (absent = not read yet: older imports read them on open)
CREATE TABLE IF NOT EXISTS trace_screenshot_state (
    trace_id BIGINT NOT NULL,
    screenshot_count UINTEGER NOT NULL,
    collect_screenshot VARCHAR, -- Session Settings 'Collect Screenshot'
    read_ms BIGINT NOT NULL
);
-- one row per analysis run's window (no version bump: created by the DDL; `ANALYSIS_WINDOWS_BACKFILL` adds the
-- window of traces analysed before it, from traces.analysis_*)
CREATE TABLE IF NOT EXISTS analysis_windows (
    trace_id BIGINT NOT NULL,
    start_ns DOUBLE NOT NULL,
    end_ns DOUBLE NOT NULL,
    frames UINTEGER NOT NULL, -- frames overlapping the window
    done BOOLEAN NOT NULL -- the run analysing it finished (false: running, cancelled or failed: partial data)
);
";

/// Idempotent, run on every open once the schema is current: the window of a trace analysed before
/// `analysis_windows` existed (its `traces.analysis_*` columns) becomes its first row.
pub const ANALYSIS_WINDOWS_BACKFILL: &str = "
INSERT INTO analysis_windows
SELECT t.trace_id, t.analysis_start_ns, t.analysis_end_ns, coalesce(t.analysis_frames, 0), t.analysis_state = 'done'
FROM traces t
WHERE t.analysis_start_ns IS NOT NULL AND t.analysis_end_ns > t.analysis_start_ns AND coalesce(t.analysis_state, 'none') <> 'none'
  AND NOT EXISTS (SELECT 1 FROM analysis_windows w WHERE w.trace_id = t.trace_id);
";

/// v1 → v2. Traces imported before the `complete` flag existed are kept as complete; their actions get
/// the base name as label and no pipeline.
const MIGRATE_V1: &str = "
ALTER TABLE traces ADD COLUMN complete BOOLEAN DEFAULT true;
ALTER TABLE actions ADD COLUMN pipeline UINTEGER;
ALTER TABLE actions ADD COLUMN label VARCHAR;
UPDATE actions SET label = base_name;
UPDATE schema_version SET version = 2;
";

/// v2 → v3. Existing traces start unanalysed (the feature-3 tables are created by the DDL).
const MIGRATE_V2: &str = "
ALTER TABLE traces ADD COLUMN analysis_state VARCHAR DEFAULT 'none';
ALTER TABLE traces ADD COLUMN analysis_frames UINTEGER DEFAULT 0;
ALTER TABLE traces ADD COLUMN analysis_start_ns DOUBLE;
ALTER TABLE traces ADD COLUMN analysis_end_ns DOUBLE;
UPDATE schema_version SET version = 3;
";

/// v3 → v4. The new tables are created by the DDL.
const MIGRATE_V3: &str = "
UPDATE schema_version SET version = 4;
";

/// v5 → v6. The new table is created by the DDL.
const MIGRATE_V5: &str = "
UPDATE schema_version SET version = 6;
";

/// v6 → v7. The new tables are created by the DDL.
const MIGRATE_V6: &str = "
UPDATE schema_version SET version = 7;
";

/// v7 → v8 columns (idempotent: a backfill that failed leaves the version at 7 and runs again on the next
/// open). `shader_pipelines` is created by the DDL.
const MIGRATE_V7_COLUMNS: &str = "
ALTER TABLE shaders ADD COLUMN IF NOT EXISTS display_name VARCHAR;
ALTER TABLE passes ADD COLUMN IF NOT EXISTS api_label VARCHAR;
ALTER TABLE passes ADD COLUMN IF NOT EXISTS label_source VARCHAR;
ALTER TABLE passes ADD COLUMN IF NOT EXISTS label_shaders VARCHAR;
";

/// v11 → v12 columns (idempotent; run for every version below 12).
const MIGRATE_V11_COLUMNS: &str = "
ALTER TABLE hotspot_shaders ADD COLUMN IF NOT EXISTS sass VARCHAR;
ALTER TABLE shader_hotspots ADD COLUMN IF NOT EXISTS sass VARCHAR;
";

/// v4 → v5: per-action zeros of ratio breakdown metrics → NULL ("no value").
fn migrate_v4() -> String {
    let names: Vec<String> =
        model::BREAKDOWN_METRICS.iter().filter(|m| m.ratio).map(|m| format!("'{}'", m.name.replace('\'', "''"))).collect();
    format!(
        "UPDATE action_values SET value = NULL
         WHERE value = 0 AND EXISTS (
             SELECT 1 FROM breakdown_metrics b
             WHERE b.trace_id = action_values.trace_id AND b.metric_index = action_values.metric_index
               AND b.sub_index = action_values.sub_index AND b.name IN ({}));
         UPDATE schema_version SET version = 5;",
        names.join(", ")
    )
}

/// Create or migrate the schema. Returns true when the v7 → v8 backfill must run (`Store::backfill_v8`,
/// which then sets the version to 8).
pub fn create(conn: &Connection) -> Result<bool> {
    conn.execute_batch(DDL)?;
    let found: Option<i32> = conn.query_row("SELECT max(version) FROM schema_version", [], |r| r.get(0)).optional()?.flatten();
    match found {
        None => {
            conn.execute("INSERT INTO schema_version VALUES (?)", [SCHEMA_VERSION])?;
            return Ok(false);
        }
        Some(v) if v == SCHEMA_VERSION => return Ok(false),
        Some(8..=12) => {
            // v8 → … → v13: the new tables come from the DDL, v12's columns from MIGRATE_V11_COLUMNS (idempotent)
            migrate(conn, &format!("{MIGRATE_V11_COLUMNS} UPDATE schema_version SET version = {SCHEMA_VERSION};"))?;
            return Ok(false);
        }
        Some(1) => migrate(conn, &format!("{MIGRATE_V1} {MIGRATE_V2} {MIGRATE_V3} {} {MIGRATE_V5} {MIGRATE_V6}", migrate_v4()))?,
        Some(2) => migrate(conn, &format!("{MIGRATE_V2} {MIGRATE_V3} {} {MIGRATE_V5} {MIGRATE_V6}", migrate_v4()))?,
        Some(3) => migrate(conn, &format!("{MIGRATE_V3} {} {MIGRATE_V5} {MIGRATE_V6}", migrate_v4()))?,
        Some(4) => migrate(conn, &format!("{} {MIGRATE_V5} {MIGRATE_V6}", migrate_v4()))?,
        Some(5) => migrate(conn, &format!("{MIGRATE_V5} {MIGRATE_V6}"))?,
        Some(6) => migrate(conn, MIGRATE_V6)?,
        Some(7) => {}
        Some(v) => return Err(Error::SchemaVersion { found: v, expected: SCHEMA_VERSION }),
    }
    migrate(conn, MIGRATE_V7_COLUMNS)?;
    migrate(conn, MIGRATE_V11_COLUMNS)?;
    Ok(true)
}

/// The last step of the v7 → v8 migration, after the backfill.
pub fn finish_v8(conn: &Connection) -> Result<()> {
    conn.execute("UPDATE schema_version SET version = ?", [SCHEMA_VERSION])?;
    Ok(())
}

fn migrate(conn: &Connection, sql: &str) -> Result<()> {
    if let Err(e) = conn.execute_batch(&format!("BEGIN TRANSACTION; {sql} COMMIT;")) {
        let _ = conn.execute_batch("ROLLBACK");
        return Err(e.into());
    }
    Ok(())
}
