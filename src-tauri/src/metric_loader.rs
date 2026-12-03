//! The all-metrics load lane (roadmap item 4, docs/ALL_METRICS.md): a second, separate job lane next to the FIFO
//! job runner, so imports, collects and analyses never wait for a 20-minute load and a load never waits for them.
//!
//! - Full loads ("Load all samples": explicit since 2026-11-20, never automatic; resumed at app start when one was
//!   cut by the app's exit) run one at a time, FIFO among themselves; each uses N ngfx-mcp workers (N from free RAM).
//! - A view asks for what it shows (docs/ALL_METRICS.md "Bucket aggregates"): bucket aggregates of its lanes
//!   (`request_metric_buckets`), the samples of a zoomed-in window (`request_metric_window`), Nsight's exact values
//!   of what it shows per pass / frame / range (`request_exact_values`), a pinned metric's series
//!   (`load_metric_samples`).
//!   The request goes to the running load of that trace, or starts an on-demand load ("window" state, up to
//!   `model::DEFAULT_LOAD_WORKERS` workers, fewer for RAM and for the analysis's own workers) that fetches the other
//!   views' buckets once idle and ends after `ingest::metrics_load::WINDOW_IDLE_EXIT` without requests. On-demand
//!   loads run beside a full load.
//! - Each load is a job (kind "metrics") on the job UI: progress, cancel, done.
//! - While a capture runs, loads pause (workers take no task) so the profiled app keeps the CPU.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ingest::buckets::BucketRequest;
use ingest::metrics_load::{LoadControl, LoadOptions, RamProbe, load_metrics};
use model::{JobDone, JobProgress, MetricLoadStatus, TraceId};
use ngfx_client::McpCall;

use crate::backend::Backend;
use crate::db::lock;
use crate::jobs::{IMPORT_TIMEOUT_MS, JobEvent, JobMcp, ProgressReporter, describe_ingest_error};

/// ngfx-mcp processes alive in the app, every one: jobs' own connections (import, collect, analysis), screenshot
/// reads, the loads' workers and the analysis's stall workers. Each holds its open trace (≈ 4-5 GiB for a large one).
static LIVE_PROCESSES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// ngfx-mcp processes alive now (see [`LIVE_PROCESSES`]).
pub fn live_processes() -> usize {
    LIVE_PROCESSES.load(Ordering::SeqCst)
}

/// Workers of an on-demand load: the default count less the ngfx-mcp processes already alive (a job's, an analysis's
/// stall workers, other loads'), at least one, then the RAM rule (`model::choose_workers`).
pub fn on_demand_workers(alive_elsewhere: usize, free: Option<u64>) -> usize {
    model::choose_workers(model::DEFAULT_LOAD_WORKERS.saturating_sub(alive_elsewhere).max(1), free)
}

/// Workers of a full load: the default count within what [`model::MAX_NGFX_PROCESSES`] leaves beside the processes
/// already alive, at least one, then the RAM rule.
pub fn full_load_workers(alive_elsewhere: usize, free: Option<u64>) -> usize {
    model::choose_workers(model::DEFAULT_LOAD_WORKERS.min(model::MAX_NGFX_PROCESSES.saturating_sub(alive_elsewhere)).max(1), free)
}

/// One ngfx-mcp process counted in [`LIVE_PROCESSES`] until dropped.
pub(crate) struct ProcessSlot(());

impl ProcessSlot {
    /// Always granted: a process its job or load cannot do without.
    fn take() -> Self {
        LIVE_PROCESSES.fetch_add(1, Ordering::SeqCst);
        Self(())
    }

    /// Granted only while fewer than [`model::MAX_NGFX_PROCESSES`] run: an extra worker.
    fn try_take() -> Option<Self> {
        LIVE_PROCESSES.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| (n < model::MAX_NGFX_PROCESSES).then_some(n + 1)).ok().map(|_| Self(()))
    }
}

impl Drop for ProcessSlot {
    fn drop(&mut self) {
        LIVE_PROCESSES.fetch_sub(1, Ordering::SeqCst);
    }
}

/// An ngfx-mcp connection counted in [`LIVE_PROCESSES`] while it lives (the process is killed on drop).
pub(crate) struct CountedMcp {
    inner: Box<dyn JobMcp>,
    _slot: ProcessSlot,
}

impl McpCall for CountedMcp {
    fn call(&mut self, tool: &str, args: serde_json::Value) -> ngfx_client::Result<serde_json::Value> {
        self.inner.call(tool, args)
    }
}

impl JobMcp for CountedMcp {
    fn set_timeout_ms(&mut self, ms: u64) {
        self.inner.set_timeout_ms(ms);
    }
}

pub(crate) struct LoadHandle {
    pub job_id: u64,
    pub trace: TraceId,
    pub control: Arc<LoadControl>,
    /// Cancelled by the user (not resumed at the next start) rather than by the app's exit.
    user_cancel: AtomicBool,
}

#[derive(Default)]
pub(crate) struct LoaderState {
    running: Vec<Arc<LoadHandle>>,
    /// Full loads waiting for the running one: (job id, trace).
    waiting: VecDeque<(u64, TraceId)>,
    /// Last focus per trace (applied when its load starts).
    focus: HashMap<TraceId, Vec<u32>>,
    /// Loads started per trace since the app started (tests: "no automatic full load").
    pub(crate) started: Vec<(TraceId, bool)>,
    paused: bool,
    shutdown: bool,
}

#[derive(Default)]
pub(crate) struct MetricLoader {
    state: Mutex<LoaderState>,
    cv: Condvar,
}

/// Available physical memory (free + standby, `ullAvailPhys`), bytes (`None` when unknown).
pub fn free_ram_bytes() -> Option<u64> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: MEMORYSTATUSEX is plain data; dwLength must be set before the call.
        unsafe {
            let mut m: MEMORYSTATUSEX = std::mem::zeroed();
            m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut m) != 0 {
                return Some(m.ullAvailPhys);
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
    }
}

impl Backend {
    /// Open an ngfx-mcp connection a job or load cannot do without (import, collect, an analysis's own, a screenshot
    /// read, a load's first worker): always started, counted in [`LIVE_PROCESSES`].
    pub(crate) fn open_mcp(&self, exe: Option<&std::path::Path>, cancel: Arc<AtomicBool>) -> ngfx_client::Result<CountedMcp> {
        let slot = ProcessSlot::take();
        Ok(CountedMcp { inner: (self.mcp_factory)(exe, cancel)?, _slot: slot })
    }

    /// Open an extra worker's ngfx-mcp connection (a load's workers after its first, an analysis's stall workers):
    /// refused while [`model::MAX_NGFX_PROCESSES`] processes run. The caller goes on with the workers it has.
    pub(crate) fn open_extra_mcp(&self, exe: Option<&std::path::Path>, cancel: Arc<AtomicBool>) -> ngfx_client::Result<CountedMcp> {
        let Some(slot) = ProcessSlot::try_take() else {
            return Err(ngfx_client::Error::Protocol(format!(
                "not started: {} ngfx-mcp processes already running (the app's limit)",
                model::MAX_NGFX_PROCESSES
            )));
        };
        Ok(CountedMcp { inner: (self.mcp_factory)(exe, cancel)?, _slot: slot })
    }

    fn next_job_id(&self) -> u64 {
        let mut st = lock(&self.jobs.state);
        st.next_id += 1;
        st.next_id
    }

    /// Load every metric of a trace over the whole trace (job kind "metrics"); returns the job id. A running load
    /// of that trace becomes a full one; a second full load waits for the running one.
    pub fn load_all_metrics(self: &Arc<Self>, trace: TraceId) -> Result<u64, String> {
        let name = self.db.get()?.read(|s| s.trace_meta(trace))?.name;
        let mut st = lock(&self.loader.state);
        if st.shutdown {
            return Err("The app is closing.".into());
        }
        if let Some(h) = st.running.iter().find(|h| h.trace == trace) {
            h.control.set_full();
            return Ok(h.job_id);
        }
        if let Some((id, _)) = st.waiting.iter().find(|w| w.1 == trace) {
            return Ok(*id);
        }
        let id = self.next_job_id();
        if st.running.iter().any(|h| h.control.is_full()) {
            log::info!("job {id}: metric load of trace {trace} queued");
            st.waiting.push_back((id, trace));
            drop(st);
            (self.emit)(JobEvent::Progress(JobProgress {
                job_id: id,
                kind: "metrics".into(),
                label: name,
                phase: "queued".into(),
                done: 0,
                total: 0,
                message: "Waiting for the running metric load".into(),
                trace_id: None,
                window_start_ns: None,
                window_end_ns: None,
            }));
            return Ok(id);
        }
        self.spawn_load(&mut st, id, trace, true, Box::new(|_: &LoadControl| {}));
        Ok(id)
    }

    /// Fetch `[t0, t1)` of these metrics at top priority (a view shows it and it is not stored). Returns the id of
    /// the load job that will fetch it.
    pub fn request_metric_window(self: &Arc<Self>, trace: TraceId, metrics: Vec<u32>, t0: f64, t1: f64) -> Result<u64, String> {
        let metrics = self.expand_metric_indices(trace, metrics)?;
        if metrics.is_empty() || !(t0.is_finite() && t1.is_finite() && t1 > t0) {
            return Err("Empty metric window.".into());
        }
        // nothing to fetch and no load running: no job, no ngfx-mcp process (0 = no job)
        let running = lock(&self.loader.state).running.iter().any(|h| h.trace == trace);
        if !running {
            let db = self.db.get()?;
            if !db.read(|s| ingest::metrics_load::window_pending(s, trace, &metrics, t0, t1).map_err(|e| store::Error::Invalid(e.to_string())))? {
                return Ok(0);
            }
        }
        let mut st = lock(&self.loader.state);
        if st.shutdown {
            return Err("The app is closing.".into());
        }
        if let Some(h) = st.running.iter().find(|h| h.trace == trace) {
            h.control.request_window(metrics, t0, t1);
            return Ok(h.job_id);
        }
        let id = self.next_job_id();
        self.spawn_load(&mut st, id, trace, false, Box::new(move |c: &LoadControl| c.request_window(metrics, t0, t1)));
        Ok(id)
    }

    /// Bucket aggregates of a view's lanes (display order: visible first) over `[t0, t1)`, `want` buckets wide:
    /// to the trace's running load (the newest view wins), else an on-demand load. Returns its job id.
    pub fn request_metric_buckets(self: &Arc<Self>, trace: TraceId, lanes: Vec<model::LaneSpec>, t0: f64, t1: f64, want: u32) -> Result<u64, String> {
        if lanes.is_empty() || !(t0.is_finite() && t1.is_finite() && t1 > t0) {
            return Err("Empty bucket request.".into());
        }
        let req = BucketRequest { lanes, t0, t1, want };
        // nothing to fetch and no load running: no job, no ngfx-mcp process (0 = no job)
        let running = lock(&self.loader.state).running.iter().any(|h| h.trace == trace);
        if !running {
            let db = self.db.get()?;
            if !db.read(|s| ingest::metrics_load::view_buckets_pending(s, trace, &req).map_err(|e| store::Error::Invalid(e.to_string())))? {
                return Ok(0);
            }
        }
        self.to_load(trace, Box::new(move |c: &LoadControl| c.request_buckets(req)))
    }

    /// Nsight's exact values of what the UI shows (docs/ALL_METRICS.md "Nsight-exact values"): to the trace's running
    /// load (the newest request replaces the queued exact work of the previous one), else an on-demand load. Nothing
    /// pending and no load running: no job (0).
    pub fn request_exact_values(self: &Arc<Self>, trace: TraceId, req: model::ExactRequest) -> Result<u64, String> {
        if req.is_empty() {
            return Ok(0);
        }
        let running = lock(&self.loader.state).running.iter().any(|h| h.trace == trace);
        if !running {
            let db = self.db.get()?;
            if !db.read(|s| ingest::metrics_load::exact_pending(s, trace, &req).map_err(|e| store::Error::Invalid(e.to_string())))? {
                return Ok(0);
            }
        }
        self.to_load(trace, Box::new(move |c: &LoadControl| c.request_exact(req)))
    }

    /// Request exact values and wait until none of them is pending, up to `timeout` (the MCP tools: Claude reads only
    /// Nsight values). Returns whether everything arrived.
    pub fn fetch_exact_values(self: &Arc<Self>, trace: TraceId, req: model::ExactRequest, timeout: Duration) -> Result<bool, String> {
        let deadline = Instant::now() + timeout;
        let mut last_ask = Instant::now() - Duration::from_secs(60);
        loop {
            let db = self.db.get()?;
            let pending = db.read(|s| ingest::metrics_load::exact_pending(s, trace, &req).map_err(|e| store::Error::Invalid(e.to_string())))?;
            if !pending {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            // ask again now and then: an on-demand load may have ended, or a UI request replaced this one
            if last_ask.elapsed() >= Duration::from_secs(5) {
                self.request_exact_values(trace, req.clone())?;
                last_ask = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The whole sample series of these metrics (pinned in the browser).
    pub fn load_metric_samples(self: &Arc<Self>, trace: TraceId, metrics: Vec<u32>) -> Result<u64, String> {
        let metrics = self.expand_metric_indices(trace, metrics)?;
        if metrics.is_empty() {
            return Err("No metric.".into());
        }
        self.to_load(trace, Box::new(move |c: &LoadControl| c.request_series(metrics)))
    }

    /// Hand a request to the trace's running load, or start an on-demand load with it.
    fn to_load(self: &Arc<Self>, trace: TraceId, init: Box<dyn FnOnce(&LoadControl) + Send>) -> Result<u64, String> {
        let mut st = lock(&self.loader.state);
        if st.shutdown {
            return Err("The app is closing.".into());
        }
        if let Some(h) = st.running.iter().find(|h| h.trace == trace) {
            init(&h.control);
            return Ok(h.job_id);
        }
        let id = self.next_job_id();
        self.spawn_load(&mut st, id, trace, false, init);
        Ok(id)
    }

    /// Metrics of the view in focus: their series load before the others'.
    pub fn set_metric_focus(&self, trace: TraceId, metrics: Vec<u32>) {
        let metrics = self.expand_metric_indices(trace, metrics.clone()).unwrap_or(metrics);
        let mut st = lock(&self.loader.state);
        if let Some(h) = st.running.iter().find(|h| h.trace == trace) {
            h.control.set_focus(metrics.clone());
        }
        st.focus.insert(trace, metrics);
    }

    /// Load summary of a trace, with the running or queued load's job id.
    pub fn metric_load_status(&self, trace: TraceId) -> Result<MetricLoadStatus, String> {
        let mut s = self.db.get()?.read(|s| s.metric_load_status(trace))?;
        let st = lock(&self.loader.state);
        if let Some(h) = st.running.iter().find(|h| h.trace == trace) {
            s.job_id = Some(h.job_id);
            s.state = if h.control.is_full() { "running".into() } else { "window".into() };
        } else if let Some((id, _)) = st.waiting.iter().find(|w| w.1 == trace) {
            s.job_id = Some(*id);
            s.state = "queued".into();
        } else if s.state == "running" {
            s.state = "partial".into(); // left by an app that was killed
        }
        Ok(s)
    }

    /// Cancel a metric load job (a queued one is dropped). False when `id` is not a metric load.
    pub fn cancel_metric_load(&self, id: u64) -> bool {
        let mut st = lock(&self.loader.state);
        if let Some(h) = st.running.iter().find(|h| h.job_id == id) {
            log::info!("job {id}: metric load cancel requested");
            h.user_cancel.store(true, Ordering::SeqCst);
            h.control.cancel();
            return true;
        }
        if let Some(i) = st.waiting.iter().position(|w| w.0 == id) {
            let (_, trace) = st.waiting.remove(i).expect("position");
            drop(st);
            log::info!("job {id}: metric load of trace {trace} cancelled while queued");
            (self.emit)(JobEvent::Done(JobDone { job_id: id, trace_id: Some(trace), error: None, cancelled: true }));
            return true;
        }
        false
    }

    /// Stop the loads of a trace (being deleted) and wait up to `wait` for them to end.
    pub fn cancel_metric_loads_of(&self, trace: TraceId, wait: Duration) {
        let deadline = Instant::now() + wait;
        let mut st = lock(&self.loader.state);
        let dropped: Vec<u64> = st.waiting.iter().filter(|w| w.1 == trace).map(|w| w.0).collect();
        st.waiting.retain(|w| w.1 != trace);
        for h in st.running.iter().filter(|h| h.trace == trace) {
            h.user_cancel.store(true, Ordering::SeqCst);
            h.control.cancel();
        }
        st.focus.remove(&trace);
        while st.running.iter().any(|h| h.trace == trace) {
            let now = Instant::now();
            if now >= deadline {
                log::warn!("metric load of trace {trace} still running after {} ms", wait.as_millis());
                break;
            }
            st = self.loader.cv.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(st);
        for id in dropped {
            (self.emit)(JobEvent::Done(JobDone { job_id: id, trace_id: Some(trace), error: None, cancelled: true }));
        }
    }

    /// Pause or resume every load (a capture is running).
    pub(crate) fn pause_metric_loads(&self, paused: bool) {
        let mut st = lock(&self.loader.state);
        st.paused = paused;
        for h in &st.running {
            h.control.set_paused(paused);
        }
    }

    /// Resume the loads that were running when the app last closed (called once the store is open).
    pub fn resume_metric_loads(self: &Arc<Self>) {
        let ids = match self.db.get().and_then(|db| db.read(|s| s.metric_loads_to_resume())) {
            Ok(ids) => ids,
            Err(e) => {
                log::warn!("metric loads: cannot read the loads to resume: {e}");
                return;
            }
        };
        for id in ids {
            log::info!("metric loads: resuming trace {id}");
            if let Err(e) = self.load_all_metrics(id) {
                log::warn!("metric loads: trace {id} not resumed: {e}");
            }
        }
    }

    /// Loads started since the app started: `(trace, full)` (no full load ever starts on its own: tests).
    pub fn metric_loads_started(&self) -> Vec<(TraceId, bool)> {
        lock(&self.loader.state).started.clone()
    }

    /// Cancel every load and wait up to `timeout` (app exit: full loads resume at the next start).
    pub(crate) fn shutdown_metric_loads(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut st = lock(&self.loader.state);
        st.shutdown = true;
        st.waiting.clear();
        for h in &st.running {
            h.control.cancel();
        }
        while !st.running.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                log::warn!("shutdown: {} metric loads still running after {} ms", st.running.len(), timeout.as_millis());
                break;
            }
            st = self.loader.cv.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn spawn_load(self: &Arc<Self>, st: &mut LoaderState, job_id: u64, trace: TraceId, full: bool, init: Box<dyn FnOnce(&LoadControl) + Send>) {
        let control = Arc::new(LoadControl::new(full));
        control.set_paused(st.paused);
        if let Some(f) = st.focus.get(&trace) {
            control.set_focus(f.clone());
        }
        init(&control);
        st.started.push((trace, full));
        let h = Arc::new(LoadHandle { job_id, trace, control, user_cancel: AtomicBool::new(false) });
        st.running.push(Arc::clone(&h));
        let me = Arc::clone(self);
        let r = std::thread::Builder::new().name(format!("metric-load-{trace}")).spawn(move || me.run_load(h));
        if let Err(e) = r {
            log::error!("job {job_id}: cannot start the metric load thread: {e}");
            st.running.retain(|x| x.job_id != job_id);
        }
    }

    fn run_load(self: Arc<Self>, h: Arc<LoadHandle>) {
        let t = Instant::now();
        let full_at_start = h.control.is_full();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run_load_inner(&h)))
            .unwrap_or_else(|_| Err("Internal error: the metric load panicked".into()));
        let user_cancel = h.user_cancel.load(Ordering::SeqCst);
        let cancelled = h.control.cancel.load(Ordering::SeqCst);
        let full = h.control.is_full();
        // load state for the next start: a full load cut by the app's exit resumes
        let (state, requested, message) = match &r {
            Ok(rep) if rep.complete => ("done", false, String::new()),
            Ok(_) => ("partial", false, String::new()),
            Err(_) if cancelled && !user_cancel => ("partial", full, "Interrupted by the app's exit".to_string()),
            Err(_) if cancelled => ("partial", false, "Cancelled".to_string()),
            Err(e) => ("partial", false, e.clone()),
        };
        if full || full_at_start || state == "done" {
            if let Ok(db) = self.db.get() {
                let workers = r.as_ref().map_or(0, |x| x.workers as u32);
                if let Err(e) = db.write(|s| {
                    // the trace may be gone (deleted during the load)
                    if s.trace_complete(h.trace)?.is_some() { s.set_metric_load(h.trace, state, requested, workers, &message) } else { Ok(()) }
                }) {
                    log::warn!("job {}: load state not saved: {e}", h.job_id);
                }
            }
        }
        match &r {
            Ok(rep) => log::info!(
                "job {}: metric load of trace {} in {:.1} s: {} metrics, {} workers ({} retired / {} back for RAM, lowest available \
                 {:.1} GiB), {} pages, {} samples fetched, {} reused, {} zero, {} failed, {} derived / {} underived sub-metrics, \
                 {} checks ({} rejected), window {:?} ms, complete {}",
                h.job_id,
                h.trace,
                t.elapsed().as_secs_f64(),
                rep.metrics,
                rep.workers,
                rep.workers_retired,
                rep.workers_readded,
                rep.min_free_ram.map_or(f64::NAN, |b| b as f64 / (1u64 << 30) as f64),
                rep.pages,
                rep.samples_fetched,
                rep.series_reused,
                rep.series_zero,
                rep.series_failed,
                rep.derived_subs,
                rep.underived_subs,
                rep.checks,
                rep.checks_failed,
                rep.window_ms.map(|x| x.round()),
                rep.complete
            ),
            Err(e) => log::info!("job {}: metric load of trace {} ended after {:.1} s: {e}", h.job_id, h.trace, t.elapsed().as_secs_f64()),
        }
        let next = {
            let mut st = lock(&self.loader.state);
            st.running.retain(|x| x.job_id != h.job_id);
            self.loader.cv.notify_all();
            if !st.shutdown && !st.running.iter().any(|x| x.control.is_full()) { st.waiting.pop_front() } else { None }
        };
        let done = match r {
            Ok(_) => JobDone { job_id: h.job_id, trace_id: Some(h.trace), error: None, cancelled: false },
            Err(_) if cancelled => JobDone { job_id: h.job_id, trace_id: Some(h.trace), error: None, cancelled: true },
            Err(e) => JobDone { job_id: h.job_id, trace_id: Some(h.trace), error: Some(e), cancelled: false },
        };
        (self.emit)(JobEvent::Done(done));
        if let Some((id, trace)) = next {
            let mut st = lock(&self.loader.state);
            if let Some(w) = st.running.iter().find(|x| x.trace == trace) {
                // a window load of that trace started meanwhile: it takes over
                w.control.set_full();
                drop(st);
                (self.emit)(JobEvent::Done(JobDone { job_id: id, trace_id: Some(trace), error: None, cancelled: false }));
            } else {
                self.spawn_load(&mut st, id, trace, true, Box::new(|_: &LoadControl| {}));
            }
        }
    }

    fn run_load_inner(&self, h: &LoadHandle) -> Result<ingest::metrics_load::LoadReport, String> {
        let db = self.db.get()?;
        let meta = db.read(|s| s.trace_meta(h.trace))?;
        let mut progress = ProgressReporter::new(std::sync::Arc::clone(&self.emit), h.job_id, "metrics", &meta.name);
        let full = h.control.is_full();
        let free = free_ram_bytes();
        // a load leaves room for the ngfx-mcp processes already running (a job's, an analysis's stall workers, the
        // other loads' workers); its extra workers are refused past model::MAX_NGFX_PROCESSES (open_extra_mcp)
        let alive = live_processes();
        let workers = if full { full_load_workers(alive, free) } else { on_demand_workers(alive, free) };
        log::info!(
            "job {}: metric load of trace {} ({}), {} workers (free RAM {:.1} GiB)",
            h.job_id,
            h.trace,
            if full { "full" } else { "windows" },
            workers,
            free.map_or(f64::NAN, |b| b as f64 / (1u64 << 30) as f64)
        );
        progress.report("start", 0, 0, &format!("Starting {workers} ngfx-mcp workers"));
        let mut store = db.connection()?;
        if full {
            store.set_metric_load(h.trace, "running", true, workers as u32, "").map_err(|e| e.to_string())?;
        }
        let exe = self.settings().ngfx_exe_path();
        // the load's first connection always starts; the others only within the app's process limit (a refused
        // worker is reported gone and the load goes on with the ones it has)
        let first = AtomicBool::new(true);
        let factory = |cancel: Arc<AtomicBool>| -> ngfx_client::Result<Box<dyn McpCall + Send>> {
            let mut m = if first.swap(false, Ordering::SeqCst) { self.open_mcp(exe.as_deref(), cancel)? } else { self.open_extra_mcp(exe.as_deref(), cancel)? };
            m.set_timeout_ms(IMPORT_TIMEOUT_MS);
            Ok(Box::new(m))
        };
        // the RAM floor: a worker retires when the available RAM falls under 6 GiB (model::adjust_workers)
        let opts = LoadOptions { workers, ram: Some(RamProbe(Arc::new(free_ram_bytes))), ..LoadOptions::default() };
        let mut report = |p: &str, d: u64, t: u64, m: &str| progress.report(p, d, t, m);
        let r = load_metrics(&factory, &mut store, h.trace, &opts, &h.control, &mut report);
        progress.finish();
        r.map_err(|e| format!("Metric load failed: {}", describe_ingest_error(&e)))
    }
}
