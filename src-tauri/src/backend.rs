//! Everything behind the Tauri commands, usable without a window (tests, examples). Every method here
//! may block (DuckDB, file I/O): the command layer calls them on the blocking thread pool.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use model::{
    ActionStalls, ApiEventPage, CategoryDef, EnvelopeSource, Insight, MetricKey, OccupancyShader, PassBreakdown, PassFrameValue,
    PassStats, RangeCycles, SeriesEnvelope, ShaderBreakdown, StallScale, StallType, TraceDetail, TraceId, TraceMeta,
};

use crate::db::{Db, DbSlot, lock};
use crate::jobs::{Emitter, JobQueue, McpFactory};
use crate::settings::Settings;

/// Upper bound on series buckets per request (a 4K-wide lane needs < 4,000).
pub const MAX_BUCKETS: u32 = 20_000;
/// Upper bound on lanes per `get_metric_lanes` / `get_metric_pass_stats` request.
pub const MAX_METRIC_LANES: usize = 128;
/// Upper bound on API events per `get_api_events` page.
pub const MAX_API_EVENTS_PAGE: u32 = 5_000;
/// How long `delete_trace` waits for a running analysis of that trace to stop.
const ANALYSIS_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

pub struct Backend {
    pub(crate) db: DbSlot,
    settings: Mutex<Settings>,
    /// Serialises `set_settings` (it may reopen the store).
    settings_write: Mutex<()>,
    settings_file: Option<PathBuf>,
    pub(crate) mcp_factory: McpFactory,
    pub(crate) emit: Emitter,
    pub(crate) jobs: JobQueue,
    /// The all-metrics load lane (`metric_loader`).
    pub(crate) loader: crate::metric_loader::MetricLoader,
    /// Every job's latest state, for the MCP job tools (fed by `emit`).
    pub(crate) job_log: Arc<crate::joblog::JobLog>,
    /// Called (on the job thread) after an analyze job finished without error (agent auto-triage).
    on_analyzed: Mutex<Option<Arc<dyn Fn(TraceId) + Send + Sync>>>,
}

impl Backend {
    /// `db`: an opened slot, or [`DbSlot::opening`] to be filled later with [`Backend::open_store`].
    /// `settings_file`: where `set_settings` persists (`None` = memory only).
    pub fn new(db: DbSlot, settings: Settings, settings_file: Option<PathBuf>, mcp_factory: McpFactory, emit: Emitter) -> Arc<Self> {
        // every job event also updates the job log the MCP job tools read
        let job_log = Arc::new(crate::joblog::JobLog::default());
        let log = Arc::clone(&job_log);
        let emit: Emitter = Arc::new(move |ev| {
            log.record(&ev);
            emit(ev)
        });
        Arc::new(Self {
            db,
            settings: Mutex::new(settings),
            settings_write: Mutex::new(()),
            settings_file,
            mcp_factory,
            emit,
            jobs: JobQueue::default(),
            job_log,
            loader: Default::default(),
            on_analyzed: Mutex::new(None),
        })
    }

    /// Hook run after every successful analysis (the app starts the agent's auto-triage from it).
    pub fn set_on_analyzed(&self, f: Option<Arc<dyn Fn(TraceId) + Send + Sync>>) {
        *lock(&self.on_analyzed) = f;
    }

    pub(crate) fn analyzed(&self, id: TraceId) {
        let f = lock(&self.on_analyzed).clone();
        if let Some(f) = f {
            f(id);
        }
    }

    /// Open the store named by the settings into the slot (blocking; call off the main thread).
    pub fn open_store(&self) {
        let path = PathBuf::from(&self.settings().store_path);
        self.db.set(Db::open(&path));
    }

    pub fn settings(&self) -> Settings {
        lock(&self.settings).clone()
    }

    /// Validate, apply (reopening the store if its path changed) and persist. Returns the settings in
    /// effect. On a store that cannot be opened nothing changes.
    pub fn set_settings(&self, new: Settings) -> Result<Settings, String> {
        let _guard = lock(&self.settings_write);
        let new = new.normalized();
        new.validate()?;
        let store_path = Path::new(&new.store_path);
        if self.db.current_path().as_deref() != Some(store_path) {
            let db = Db::open(store_path)?;
            self.db.set(Ok(db));
            log::info!("settings: store switched to {}", store_path.display());
        }
        *lock(&self.settings) = new.clone();
        if let Some(file) = &self.settings_file {
            new.save(file).map_err(|e| format!("Settings applied but not saved to {}: {e}", file.display()))?;
        }
        log::info!("settings: {new:?}");
        Ok(new)
    }

    // --------------------------------------------------------------------------------------------
    // Reads (the UI's queries). Each runs on its own pooled connection.
    // --------------------------------------------------------------------------------------------

    pub fn list_traces(&self) -> Result<Vec<TraceMeta>, String> {
        self.db.get()?.read(|s| s.list_traces())
    }

    pub fn trace_detail(&self, id: TraceId) -> Result<TraceDetail, String> {
        self.db.get()?.read(|s| s.trace_detail(id))
    }

    /// `model::pack_actions` layout, `ACTION_RECORD_BYTES` per action.
    pub fn actions_packed(&self, id: TraceId) -> Result<Vec<u8>, String> {
        self.db.get()?.read(|s| s.actions_packed(id))
    }

    /// `model::pack_ranges` layout, `RANGE_RECORD_BYTES` per range, in id order.
    pub fn ranges_packed(&self, id: TraceId) -> Result<Vec<u8>, String> {
        self.db.get()?.read(|s| s.ranges_packed(id))
    }

    /// One page of API events in call order; `limit` is clamped to 1..=`MAX_API_EVENTS_PAGE`.
    pub fn api_events(&self, id: TraceId, offset: u32, limit: u32) -> Result<ApiEventPage, String> {
        let limit = limit.clamp(1, MAX_API_EVENTS_PAGE);
        self.db.get()?.read(|s| s.api_events(id, offset, limit))
    }

    /// Position (`get_api_events` offset) of the API event linked to an action or queue range.
    pub fn find_api_event(&self, id: TraceId, action: Option<u32>, range: Option<u32>) -> Result<Option<u32>, String> {
        self.db.get()?.read(|s| s.find_api_event(id, action, range))
    }

    pub fn series(&self, id: TraceId, key: MetricKey, t0: f64, t1: f64, buckets: u32) -> Result<SeriesEnvelope, String> {
        if !(t0.is_finite() && t1.is_finite() && t1 > t0) {
            return Ok(SeriesEnvelope { key, t: vec![], min: vec![], max: vec![], mean: vec![] });
        }
        let buckets = buckets.clamp(1, MAX_BUCKETS);
        self.db.get()?.read(|s| s.series_envelope(id, key, t0, t1, buckets))
    }

    /// `window`: a precise time selection `[t0, t1)` ns (only the actions overlapping it; `None` = no time filter).
    pub fn pass_stats(
        &self,
        id: TraceId,
        frame_start: Option<u32>,
        frame_end: Option<u32>,
        window: Option<(f64, f64)>,
        keys: &[MetricKey],
    ) -> Result<Vec<PassStats>, String> {
        let frames = frame_range(frame_start, frame_end);
        self.db.get()?.read(|s| s.pass_stats_in(id, frames, window, keys))
    }

    pub fn pass_frames(
        &self,
        id: TraceId,
        pass_key: u32,
        key: Option<MetricKey>,
        frame_start: Option<u32>,
        frame_end: Option<u32>,
        window: Option<(f64, f64)>,
    ) -> Result<Vec<PassFrameValue>, String> {
        let frames = frame_range(frame_start, frame_end);
        self.db.get()?.read(|s| s.pass_frame_values_in(id, pass_key, key, frames, window))
    }

    /// One pass's value of a view lane per frame of the range.
    pub fn metric_pass_frames(
        &self,
        id: TraceId,
        pass_key: u32,
        lane: model::LaneSpec,
        sum: bool,
        frame_start: Option<u32>,
        frame_end: Option<u32>,
        window: Option<(f64, f64)>,
    ) -> Result<Vec<PassFrameValue>, String> {
        let frames = frame_range(frame_start, frame_end);
        self.db.get()?.read(|s| s.metric_pass_frames_in(id, pass_key, frames, window, lane, sum))
    }

    // --------------------------------------------------------------------------------------------
    // Feature 3: SM breakdown
    // --------------------------------------------------------------------------------------------

    /// Queue the analyze job of a stored trace; returns its job id.
    pub fn analyze_trace(&self, id: TraceId, frames: Option<u32>) -> Result<u64, String> {
        self.analyze_trace_in(id, frames, None, None)
    }

    /// Queue the analysis of the default window (`frames`), or of an explicit window: `span` `[t0, t1)` ns and/or
    /// the inclusive frame range `frame_range` (their intersection when both are given). A queued or running analyze
    /// job of the trace that already covers the request is returned instead of queueing a duplicate.
    pub fn analyze_trace_in(&self, id: TraceId, frames: Option<u32>, span: Option<(f64, f64)>, frame_range: Option<(u32, u32)>) -> Result<u64, String> {
        let (meta, window) = self.db.get()?.read(|s| {
            let meta = s.trace_meta(id)?;
            let fr = match frame_range {
                Some((a, b)) => {
                    let (a, b) = (a.min(b), a.max(b));
                    let frames = s.trace_detail(id)?.frames;
                    let first = frames.iter().find(|f| f.index >= a).filter(|f| f.index <= b);
                    let last = frames.iter().rev().find(|f| f.index <= b).filter(|f| f.index >= a);
                    match first.zip(last) {
                        Some((f0, f1)) => Some(Some((f0.start_ns, f1.end_ns))),
                        None => Some(None),
                    }
                }
                None => None,
            };
            Ok((meta, (span, fr)))
        })?;
        let window = match window {
            (None, None) => None,
            (_, Some(None)) => return Err(format!("Trace {id} has no frame in {:?}.", frame_range.unwrap_or_default())),
            (s, Some(Some(f))) => Some(s.map_or(f, |s| (s.0.max(f.0), s.1.min(f.1)))),
            (Some(s), None) => Some(s),
        };
        if let Some((t0, t1)) = window {
            if !(t0.is_finite() && t1.is_finite() && t1 > t0) {
                return Err("The analysis window is empty.".into());
            }
        }
        let window = window.map(|(t0, t1)| (t0.max(0.0), t1));
        Ok(self.enqueue_analysis(crate::jobs::JobSpec::Analyze { trace_id: id, frames: frames.filter(|&f| f > 0), window, label: meta.name }))
    }

    /// What analysing `[t0, t1)` would cost (store reads only, no MCP call); `budget_ms` moves the end earlier
    /// so the estimate fits it.
    pub fn estimate_analysis(&self, id: TraceId, t0: f64, t1: f64, budget_ms: Option<f64>) -> Result<model::AnalysisEstimate, String> {
        self.db.get()?.read(|s| ingest::analyze::estimate_analysis(s, id, t0, t1, budget_ms))
    }

    /// Timeline category definitions (static).
    pub fn categories(&self) -> Vec<CategoryDef> {
        model::CATEGORIES.to_vec()
    }

    pub fn stall_types(&self, id: TraceId) -> Result<Vec<StallType>, String> {
        self.db.get()?.read(|s| s.stall_types(id))
    }

    pub fn range_stall_cycles(&self, id: TraceId, t0: f64, t1: f64) -> Result<RangeCycles, String> {
        self.db.get()?.read(|s| s.range_stall_cycles(id, t0, t1))
    }

    pub fn memory_analysis(&self, id: TraceId, scope: store::MemoryScope) -> Result<model::MemoryAnalysis, String> {
        self.db.get()?.read(|s| s.memory_analysis(id, scope))
    }

    /// Lane metric ids to load: the Memory view's computed lanes become the series they read.
    pub fn expand_metric_indices(&self, id: TraceId, metrics: Vec<u32>) -> Result<Vec<u32>, String> {
        if !metrics.iter().any(|m| model::is_mem_lane(*m)) {
            return Ok(metrics);
        }
        self.db.get()?.read(|s| s.expand_metric_indices(id, &metrics))
    }

    pub fn stall_scale(&self, id: TraceId) -> Result<StallScale, String> {
        self.db.get()?.read(|s| s.stall_scale(id))
    }

    pub fn pass_breakdown(
        &self,
        id: TraceId,
        pass_key: u32,
        frame_start: Option<u32>,
        frame_end: Option<u32>,
        window: Option<(f64, f64)>,
        slice: Option<(f64, f64)>,
    ) -> Result<PassBreakdown, String> {
        let frames = frame_range(frame_start, frame_end);
        self.db.get()?.read(|s| s.pass_breakdown_slice(id, pass_key, frames, window, slice))
    }

    pub fn action_stalls(&self, id: TraceId, action: u32) -> Result<ActionStalls, String> {
        self.db.get()?.read(|s| s.action_stalls(id, action))
    }

    /// "Shaders in flight": the shaders with occupancy data (the category's series, shader index order).
    pub fn occupancy_shaders(&self, id: TraceId) -> Result<Vec<OccupancyShader>, String> {
        self.db.get()?.read(|s| s.occupancy_shaders(id))
    }

    /// One shader over a frame range: stalls (≈ cycles), occupancy, hot lines.
    pub fn shader_breakdown(
        &self,
        id: TraceId,
        shader: u32,
        frame_start: Option<u32>,
        frame_end: Option<u32>,
        window: Option<(f64, f64)>,
    ) -> Result<ShaderBreakdown, String> {
        let frames = frame_range(frame_start, frame_end);
        self.db.get()?.read(|s| s.shader_breakdown_in(id, shader, frames, window))
    }

    /// Every stored line with data of one shader (analysis window), sorted by `sort` ("samples" | "inst_executed" |
    /// "divergence" | "line"; default samples), `offset` / `limit` (≤ 5000) applied. `None` when its lines were not read.
    pub fn shader_lines(
        &self,
        id: TraceId,
        shader: u32,
        sort: Option<&str>,
        offset: Option<u32>,
        limit: Option<u32>,
    ) -> Result<Option<model::ShaderLines>, String> {
        let sort = match sort {
            None => store::LineSort::Samples,
            Some(x) => store::LineSort::parse(x).ok_or_else(|| format!("unknown line sort \"{x}\""))?,
        };
        let (offset, limit) = (offset.unwrap_or(0), limit.unwrap_or(2000).clamp(1, 5000));
        self.db.get()?.read(|s| s.shader_lines(id, shader, sort, offset, limit))
    }

    /// `model::pack_action_stall_bars` layout.
    pub fn action_stall_bars(&self, id: TraceId) -> Result<Vec<u8>, String> {
        self.db.get()?.read(|s| s.action_stall_bars_packed(id))
    }

    /// One byte per action: top stall type index, `model::NO_STALL` = none.
    pub fn stall_colors(&self, id: TraceId) -> Result<Vec<u8>, String> {
        self.db.get()?.read(|s| s.stall_colors_packed(id))
    }

    /// `model::pack_category_envelope` layout; `buckets` clamped to 1..=`MAX_BUCKETS`.
    pub fn category_lanes(
        &self,
        id: TraceId,
        category: &str,
        t0: f64,
        t1: f64,
        buckets: u32,
        source: EnvelopeSource,
    ) -> Result<Vec<u8>, String> {
        let buckets = buckets.clamp(1, MAX_BUCKETS);
        self.db.get()?.read(|s| s.category_envelope(id, category, t0, t1, buckets, source))
    }

    // --------------------------------------------------------------------------------------------
    // All metrics (roadmap item 4): reads of the stored series (the load lane is in `metric_loader`)
    // --------------------------------------------------------------------------------------------

    /// The trace's catalog: every metric with its home view / group, sub-metrics, units and load state.
    pub fn metric_catalog(&self, id: TraceId) -> Result<Vec<model::CatalogMetric>, String> {
        self.db.get()?.read(|s| s.metric_catalog(id))
    }

    /// The layout views of a trace (Overview, Compute, …): groups of timeline lanes.
    pub fn metric_views(&self, id: TraceId) -> Result<Vec<model::MetricView>, String> {
        self.db.get()?.read(|s| s.metric_views(id))
    }

    /// `model::pack_metric_lanes` layout; at most `MAX_METRIC_LANES` lanes, `buckets` clamped to 1..=`MAX_BUCKETS`.
    pub fn metric_lanes(&self, id: TraceId, lanes: &[model::LaneSpec], t0: f64, t1: f64, buckets: u32) -> Result<Vec<u8>, String> {
        if lanes.len() > MAX_METRIC_LANES {
            return Err(format!("At most {MAX_METRIC_LANES} metric lanes per request."));
        }
        let buckets = buckets.clamp(1, MAX_BUCKETS);
        self.db.get()?.read(|s| s.metric_lanes(id, lanes, t0, t1, buckets))
    }

    /// Per-pass stats of view lanes over a frame range (`sums[i]`: lane i adds up over a pass instance).
    pub fn metric_pass_stats(
        &self,
        id: TraceId,
        frame_start: Option<u32>,
        frame_end: Option<u32>,
        window: Option<(f64, f64)>,
        lanes: &[model::LaneSpec],
        sums: &[bool],
    ) -> Result<Vec<store::MetricPassStats>, String> {
        if lanes.len() > MAX_METRIC_LANES || sums.len() != lanes.len() {
            return Err(format!("At most {MAX_METRIC_LANES} lanes, one `sums` flag each."));
        }
        let frames = frame_range(frame_start, frame_end);
        self.db.get()?.read(|s| s.metric_pass_stats_in(id, frames, window, lanes, sums))
    }

    // --------------------------------------------------------------------------------------------
    // Agent insights
    // --------------------------------------------------------------------------------------------

    /// Store an insight (validated by `report_insight`); returns its id.
    pub fn insert_insight(&self, v: &Insight) -> Result<i64, String> {
        self.db.get()?.write(|s| s.insert_insight(v))
    }

    /// Insights of a trace. Source refs stored before the origin check get one now ("repo" when the file
    /// is in the source repo, "trace" when it names a shader file of the trace, else "unresolved"), and
    /// the stored body is updated (a one-time data migration per insight).
    pub fn insights(&self, id: TraceId) -> Result<Vec<Insight>, String> {
        let db = self.db.get()?;
        let mut list = db.read(|s| s.insights(id))?;
        if !list.iter().any(|i| i.source_refs.iter().any(|r| r.origin.is_empty())) {
            return Ok(list);
        }
        let repo = self.settings().source_repo_path().filter(|p| p.is_dir());
        db.write(|s| {
            for ins in list.iter_mut() {
                let mut refs = std::mem::take(&mut ins.source_refs);
                let changed = profile_mcp::resolve_source_refs(s.connection(), id, repo.as_deref(), &mut refs);
                ins.source_refs = refs;
                if changed {
                    s.update_insight(ins)?;
                }
            }
            Ok(())
        })?;
        Ok(list)
    }

    pub fn insight(&self, id: i64) -> Result<Option<Insight>, String> {
        self.db.get()?.read(|s| s.insight(id))
    }

    /// Store (insert or replace) an agent run record.
    pub fn save_agent_run(&self, r: &model::AgentRunRecord) -> Result<(), String> {
        self.db.get()?.write(|s| s.save_agent_run(r))
    }

    /// Runs of a trace, newest first.
    pub fn agent_runs(&self, id: TraceId) -> Result<Vec<model::AgentRunRecord>, String> {
        self.db.get()?.read(|s| s.agent_runs(id))
    }

    pub fn agent_run(&self, run_id: &str) -> Result<Option<model::AgentRunRecord>, String> {
        self.db.get()?.read(|s| s.agent_run(run_id))
    }

    /// False when no insight has that id.
    pub fn delete_insight(&self, id: i64) -> Result<bool, String> {
        self.db.get()?.write(|s| s.delete_insight(id))
    }

    /// Label of a pass.
    pub fn pass_label(&self, id: TraceId, pass_key: u32) -> Result<Option<String>, String> {
        Ok(self.trace_detail(id)?.passes.into_iter().find(|p| p.key == pass_key).map(|p| p.label))
    }

    pub fn delete_trace(&self, id: TraceId) -> Result<(), String> {
        // an analysis of this trace must not write after the delete
        self.cancel_analysis_of(id, ANALYSIS_STOP_WAIT);
        self.cancel_metric_loads_of(id, ANALYSIS_STOP_WAIT);
        self.db.get()?.write(|s| s.delete_trace(id))?;
        log::info!("trace {id} deleted");
        Ok(())
    }
}

/// Inclusive frame range; a missing end is open.
fn frame_range(start: Option<u32>, end: Option<u32>) -> Option<(u32, u32)> {
    match (start, end) {
        (None, None) => None,
        (s, e) => {
            let (s, e) = (s.unwrap_or(0), e.unwrap_or(u32::MAX));
            Some((s.min(e), s.max(e)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_ranges() {
        assert_eq!(frame_range(None, None), None);
        assert_eq!(frame_range(Some(3), None), Some((3, u32::MAX)));
        assert_eq!(frame_range(None, Some(9)), Some((0, 9)));
        assert_eq!(frame_range(Some(9), Some(3)), Some((3, 9)));
    }
}
