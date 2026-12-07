//! The all-metrics load lane (roadmap item 4, docs/ALL_METRICS.md): a second job lane next to the FIFO job runner,
//! so a 20-minute load never makes an import, a collect or an analysis wait: a job stops the running load, which
//! starts again once the job is done.
//!
//! **One ngfx-mcp process at a time.** Nsight processes running in parallel destabilise the driver (captures taken
//! while an import and a load ran lost their NVIDIA markers, 2026-12-04), so the app never has two `ngfx-mcp.exe`
//! alive: `model::MAX_NGFX_PROCESSES` = 1, every connection is refused while another is alive ([`Backend::open_mcp`]),
//! and the users of ngfx-mcp take turns:
//!
//! - A job (import, collect, analyze) and a screenshot read take ngfx-mcp exclusively ([`Backend::acquire_nsight`]):
//!   the running load is stopped (it goes back to waiting and resumes after, its unanswered requests carried over)
//!   and no load starts until the job is done.
//! - Loads run one at a time, each with one worker: the trace the user looks at first (an on-demand load for a view's
//!   requests), then the full loads ("Load all samples": explicit since 2026-11-20, never automatic; resumed at app
//!   start when one was cut by the app's exit) in the order asked. A view's request for another trace stops a
//!   running full load, or an on-demand load whose view stopped asking [`VIEW_SWITCH`] ago; the stopped load waits
//!   and resumes after.
//! - A view asks for what it shows (docs/ALL_METRICS.md "Bucket aggregates"): bucket aggregates of its lanes
//!   (`request_metric_buckets`), the samples of a zoomed-in window (`request_metric_window`), Nsight's exact values
//!   of what it shows per pass / frame / range (`request_exact_values`), a pinned metric's series
//!   (`load_metric_samples`). The request goes to the trace's load, running or waiting, else registers an on-demand
//!   load ("window" state) that fetches the other views' buckets once idle and ends after
//!   `ingest::metrics_load::WINDOW_IDLE_EXIT` without requests.
//! - Each load is a job (kind "metrics") on the job UI: queued, progress, cancel, done.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ingest::buckets::BucketRequest;
use ingest::metrics_load::{LoadControl, LoadOptions, RamProbe, WINDOW_IDLE_EXIT, load_metrics};
use model::{JobDone, JobProgress, MetricLoadStatus, TraceId};
use ngfx_client::McpCall;

use crate::backend::Backend;
use crate::db::lock;
use crate::jobs::{IMPORT_TIMEOUT_MS, JobEvent, JobMcp, ProgressReporter, describe_ingest_error};

/// An on-demand load whose view asked nothing for this long is stopped for another trace's view (the user moved
/// on); within it the newer view waits (the UI asks again every few seconds).
pub const VIEW_SWITCH: Duration = Duration::from_secs(5);

/// One ngfx-mcp process counted in the app's `MetricLoader::live` until dropped.
pub(crate) struct ProcessSlot(Arc<AtomicUsize>);

impl ProcessSlot {
    /// Granted only while fewer than `model::MAX_NGFX_PROCESSES` (1) run.
    fn try_take(live: &Arc<AtomicUsize>) -> Option<Self> {
        live.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| (n < model::MAX_NGFX_PROCESSES).then_some(n + 1)).ok().map(|_| Self(Arc::clone(live)))
    }
}

impl Drop for ProcessSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// An ngfx-mcp connection counted in the app's live processes while it lives (the process is killed on drop).
pub(crate) struct CountedMcp {
    inner: Box<dyn JobMcp>,
    _slot: ProcessSlot,
}

impl McpCall for CountedMcp {
    fn call(&mut self, tool: &str, args: serde_json::Value) -> ngfx_client::Result<serde_json::Value> {
        self.inner.call(tool, args)
    }

    /// The fresh process takes the old one's slot (it is killed first).
    fn restart(&mut self) -> ngfx_client::Result<()> {
        self.inner.restart()
    }
}

impl JobMcp for CountedMcp {
    fn set_timeout_ms(&mut self, ms: u64) {
        self.inner.set_timeout_ms(ms);
    }
}

/// Exclusive use of ngfx-mcp by a job or a screenshot read ([`Backend::acquire_nsight`]); dropping it lets the
/// waiting loads go on.
pub(crate) struct NsightGuard(Arc<Backend>);

impl Drop for NsightGuard {
    fn drop(&mut self) {
        let events = {
            let mut st = lock(&self.0.loader.state);
            st.foreground = false;
            self.0.loader.cv.notify_all();
            self.0.schedule(&mut st)
        };
        for e in events {
            (self.0.emit)(e);
        }
    }
}

/// A registered load: running (`LoaderState::active`) or waiting its turn.
pub(crate) struct LoadHandle {
    pub job_id: u64,
    pub trace: TraceId,
    /// The trace's display name (job label).
    pub label: String,
    pub control: Arc<LoadControl>,
    /// Cancelled by the user (not resumed at the next start) rather than by the app's exit or a stop.
    user_cancel: AtomicBool,
    /// Stopped for a job or for another trace's view: registered again as waiting when its thread ends.
    preempted: AtomicBool,
    /// The last request of a view (or of the MCP tools) for this trace: `None` for a full load no view asked about.
    last_request: Mutex<Option<Instant>>,
    /// Registration order (full loads run FIFO).
    registered: Instant,
}

impl LoadHandle {
    fn touch(&self) {
        *lock(&self.last_request) = Some(Instant::now());
    }

    fn last_request(&self) -> Option<Instant> {
        *lock(&self.last_request)
    }

    /// Time since the last view request; `None` when no view asked (a full load).
    fn request_age(&self) -> Option<Duration> {
        self.last_request().map(|t| t.elapsed())
    }
}

#[derive(Default)]
pub(crate) struct LoaderState {
    /// Every registered load: the running one (`active`) and the ones waiting their turn.
    loads: Vec<Arc<LoadHandle>>,
    /// The running load's job id (its thread holds the one ngfx-mcp process until it ends).
    active: Option<u64>,
    /// A job or a screenshot read holds ngfx-mcp.
    foreground: bool,
    /// Jobs or screenshot reads waiting for ngfx-mcp: no load starts meanwhile.
    foreground_waiting: usize,
    /// Last focus per trace (applied when its load starts).
    focus: HashMap<TraceId, Vec<u32>>,
    /// Loads registered per trace since the app started (tests: "no automatic full load").
    pub(crate) started: Vec<(TraceId, bool)>,
    shutdown: bool,
}

impl LoaderState {
    fn active_handle(&self) -> Option<Arc<LoadHandle>> {
        let id = self.active?;
        self.loads.iter().find(|h| h.job_id == id).cloned()
    }

    fn is_active(&self, h: &LoadHandle) -> bool {
        self.active == Some(h.job_id)
    }

    /// Why a waiting load waits (its "queued" progress line).
    fn waiting_message(&self) -> &'static str {
        if self.foreground || self.foreground_waiting > 0 { "Waiting for the running job" } else { "Waiting for the running metric load" }
    }
}

#[derive(Default)]
pub(crate) struct MetricLoader {
    state: Mutex<LoaderState>,
    cv: Condvar,
    /// ngfx-mcp processes alive in the app, every one: jobs' own connections (import, collect, analysis), screenshot
    /// reads and the loads' workers. Never above `model::MAX_NGFX_PROCESSES` (1).
    live: Arc<AtomicUsize>,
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

fn queued_event(h: &LoadHandle, message: &str) -> JobEvent {
    JobEvent::Progress(JobProgress {
        job_id: h.job_id,
        kind: "metrics".into(),
        label: h.label.clone(),
        phase: "queued".into(),
        done: 0,
        total: 0,
        message: message.into(),
        trace_id: None,
        window_start_ns: None,
        window_end_ns: None,
    })
}

impl Backend {
    /// ngfx-mcp processes alive now (every one: jobs, screenshot reads, loads).
    pub fn live_processes(&self) -> usize {
        self.loader.live.load(Ordering::SeqCst)
    }

    /// Open the app's ngfx-mcp connection (a job's, a screenshot read's, a load's worker): refused while another
    /// process is alive (`model::MAX_NGFX_PROCESSES` = 1: Nsight processes in parallel destabilise the driver). Jobs
    /// and screenshot reads hold [`NsightGuard`] first and loads start one at a time, so a refusal is a bug.
    pub(crate) fn open_mcp(&self, exe: Option<&std::path::Path>, cancel: Arc<AtomicBool>) -> ngfx_client::Result<CountedMcp> {
        let Some(slot) = ProcessSlot::try_take(&self.loader.live) else {
            log::error!("ngfx-mcp: a connection was asked while {} process(es) run", self.live_processes());
            return Err(ngfx_client::Error::Protocol("not started: an ngfx-mcp process is already running (the app runs one at a time)".into()));
        };
        Ok(CountedMcp { inner: (self.mcp_factory)(exe, cancel)?, _slot: slot })
    }

    /// What holds ngfx-mcp now, for a job's "start" progress line: `None` when it is free.
    pub(crate) fn nsight_busy(&self) -> Option<String> {
        let st = lock(&self.loader.state);
        if st.foreground {
            return Some("held by another job".into());
        }
        st.active_handle().map(|h| format!("stopping the metric load of {}", h.label))
    }

    /// Take ngfx-mcp for a job or a screenshot read: the running metric load is stopped (it waits and resumes once
    /// the guard is dropped) and no load starts meanwhile. Returns once no ngfx-mcp process is alive; `Err` when
    /// `cancel` is set or the app is closing.
    pub(crate) fn acquire_nsight(self: &Arc<Self>, cancel: &AtomicBool, who: &str) -> Result<NsightGuard, String> {
        let mut st = lock(&self.loader.state);
        st.foreground_waiting += 1;
        let t = Instant::now();
        let mut waited = false;
        let r = loop {
            if st.shutdown {
                break Err("The app is closing.".to_string());
            }
            if cancel.load(Ordering::SeqCst) {
                break Err("Cancelled.".to_string());
            }
            if !st.foreground && st.active.is_none() {
                break Ok(());
            }
            if let Some(h) = st.active_handle() {
                self.preempt(&h, who);
            }
            if !waited {
                log::info!("{who}: waiting for ngfx-mcp ({})", if st.foreground { "held by another job" } else { "the metric load is stopping" });
                waited = true;
            }
            st = self.loader.cv.wait_timeout(st, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
        };
        st.foreground_waiting -= 1;
        match r {
            Ok(()) => {
                st.foreground = true;
                if waited {
                    log::info!("{who}: ngfx-mcp taken after {} ms", t.elapsed().as_millis());
                }
                Ok(NsightGuard(Arc::clone(self)))
            }
            Err(e) => {
                let events = self.schedule(&mut st);
                drop(st);
                for ev in events {
                    (self.emit)(ev);
                }
                Err(e)
            }
        }
    }

    /// Stop the running load `h` (once): it registers again as waiting when its thread ends.
    fn preempt(&self, h: &LoadHandle, who: &str) {
        if !h.preempted.swap(true, Ordering::SeqCst) {
            log::info!("job {}: metric load of trace {} stopped for {who} (resumes after)", h.job_id, h.trace);
            h.control.cancel();
        }
    }

    fn next_job_id(&self) -> u64 {
        let mut st = lock(&self.jobs.state);
        st.next_id += 1;
        st.next_id
    }

    fn trace_name(&self, trace: TraceId) -> Result<String, String> {
        Ok(self.db.get()?.read(|s| s.trace_meta(trace))?.name)
    }

    /// Load every metric of a trace over the whole trace (job kind "metrics"); returns the job id. The trace's
    /// registered load (running or waiting) becomes a full one; a new full load waits for the running load.
    pub fn load_all_metrics(self: &Arc<Self>, trace: TraceId) -> Result<u64, String> {
        let name = self.trace_name(trace)?;
        let mut st = lock(&self.loader.state);
        if st.shutdown {
            return Err("The app is closing.".into());
        }
        if let Some(h) = st.loads.iter().find(|h| h.trace == trace) {
            h.control.set_full();
            return Ok(h.job_id);
        }
        let id = self.next_job_id();
        let h = self.register(&mut st, id, trace, name, true);
        let mut events = self.schedule(&mut st);
        if !st.is_active(&h) {
            log::info!("job {id}: metric load of trace {trace} queued");
            events.push(queued_event(&h, st.waiting_message()));
        }
        drop(st);
        for e in events {
            (self.emit)(e);
        }
        Ok(id)
    }

    /// Fetch `[t0, t1)` of these metrics at top priority (a view shows it and it is not stored). Returns the id of
    /// the load job that will fetch it.
    pub fn request_metric_window(self: &Arc<Self>, trace: TraceId, metrics: Vec<u32>, t0: f64, t1: f64) -> Result<u64, String> {
        let metrics = self.expand_metric_indices(trace, metrics)?;
        if metrics.is_empty() || !(t0.is_finite() && t1.is_finite() && t1 > t0) {
            return Err("Empty metric window.".into());
        }
        // nothing to fetch and no load registered: no job, no ngfx-mcp process (0 = no job)
        if !self.load_registered(trace) {
            let db = self.db.get()?;
            if !db.read(|s| ingest::metrics_load::window_pending(s, trace, &metrics, t0, t1).map_err(|e| store::Error::Invalid(e.to_string())))? {
                return Ok(0);
            }
        }
        self.to_load(trace, Box::new(move |c: &LoadControl| c.request_window(metrics, t0, t1)))
    }

    /// Bucket aggregates of a view's lanes (display order: visible first) over `[t0, t1)`, `want` buckets wide:
    /// to the trace's load (the newest view wins), else an on-demand load. Returns its job id.
    pub fn request_metric_buckets(self: &Arc<Self>, trace: TraceId, lanes: Vec<model::LaneSpec>, t0: f64, t1: f64, want: u32) -> Result<u64, String> {
        if lanes.is_empty() || !(t0.is_finite() && t1.is_finite() && t1 > t0) {
            return Err("Empty bucket request.".into());
        }
        let req = BucketRequest { lanes, t0, t1, want };
        // nothing to fetch and no load registered: no job, no ngfx-mcp process (0 = no job)
        if !self.load_registered(trace) {
            let db = self.db.get()?;
            if !db.read(|s| ingest::metrics_load::view_buckets_pending(s, trace, &req).map_err(|e| store::Error::Invalid(e.to_string())))? {
                return Ok(0);
            }
        }
        self.to_load(trace, Box::new(move |c: &LoadControl| c.request_buckets(req)))
    }

    /// Nsight's exact values of what the UI shows (docs/ALL_METRICS.md "Nsight-exact values"): to the trace's load
    /// (the newest request replaces the queued exact work of the previous one), else an on-demand load. Nothing
    /// pending and no load registered: no job (0).
    pub fn request_exact_values(self: &Arc<Self>, trace: TraceId, req: model::ExactRequest) -> Result<u64, String> {
        if req.is_empty() {
            return Ok(0);
        }
        if !self.load_registered(trace) {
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

    /// A load of this trace is registered (running or waiting).
    fn load_registered(&self, trace: TraceId) -> bool {
        lock(&self.loader.state).loads.iter().any(|h| h.trace == trace)
    }

    /// Hand a view's request to the trace's load (running or waiting), registering an on-demand load when there is
    /// none. The trace's load then comes first: a running full load, or an on-demand load of another trace whose
    /// view stopped asking [`VIEW_SWITCH`] ago, is stopped for it (and resumes after).
    fn to_load(self: &Arc<Self>, trace: TraceId, init: Box<dyn FnOnce(&LoadControl) + Send>) -> Result<u64, String> {
        // the name is read without the lock; a load registered meanwhile takes the request
        let name = if self.load_registered(trace) { None } else { Some(self.trace_name(trace)?) };
        let mut st = lock(&self.loader.state);
        if st.shutdown {
            return Err("The app is closing.".into());
        }
        let (h, new) = match st.loads.iter().find(|h| h.trace == trace) {
            Some(h) => (Arc::clone(h), false),
            None => {
                let Some(name) = name else {
                    drop(st);
                    return self.to_load(trace, init);
                };
                let id = self.next_job_id();
                (self.register(&mut st, id, trace, name, false), true)
            }
        };
        init(&h.control);
        h.touch();
        let mut events = Vec::new();
        if !st.is_active(&h) {
            // the view's trace comes first: stop a full load, or another view's load the user left
            if let Some(a) = st.active_handle() {
                let left = a.request_age().is_none_or(|age| age >= VIEW_SWITCH);
                if a.control.is_full() || left {
                    self.preempt(&a, &format!("the view of trace {trace}"));
                }
            }
            events.extend(self.schedule(&mut st));
            if new && !st.is_active(&h) {
                events.push(queued_event(&h, st.waiting_message()));
            }
        }
        drop(st);
        for e in events {
            (self.emit)(e);
        }
        Ok(h.job_id)
    }

    /// Register a load (not started). The caller schedules.
    fn register(&self, st: &mut LoaderState, job_id: u64, trace: TraceId, label: String, full: bool) -> Arc<LoadHandle> {
        let control = Arc::new(LoadControl::new(full));
        if let Some(f) = st.focus.get(&trace) {
            control.set_focus(f.clone());
        }
        st.started.push((trace, full));
        let h = Arc::new(LoadHandle {
            job_id,
            trace,
            label,
            control,
            user_cancel: AtomicBool::new(false),
            preempted: AtomicBool::new(false),
            last_request: Mutex::new(None),
            registered: Instant::now(),
        });
        st.loads.push(Arc::clone(&h));
        h
    }

    /// Start the next waiting load when ngfx-mcp is free: the load a view asked for most recently, else the oldest
    /// full load. An on-demand load no view asked about for `WINDOW_IDLE_EXIT` is dropped instead (it would only
    /// open the trace to idle out). Returns the events to emit once the state lock is released.
    fn schedule(self: &Arc<Self>, st: &mut LoaderState) -> Vec<JobEvent> {
        let mut events = Vec::new();
        if st.shutdown || st.foreground || st.foreground_waiting > 0 || st.active.is_some() {
            return events;
        }
        let stale: Vec<Arc<LoadHandle>> =
            st.loads.iter().filter(|h| !h.control.is_full() && h.request_age().is_some_and(|a| a >= WINDOW_IDLE_EXIT)).cloned().collect();
        for h in stale {
            log::info!("job {}: on-demand metric load of trace {} dropped: no request for {} s", h.job_id, h.trace, WINDOW_IDLE_EXIT.as_secs());
            st.loads.retain(|x| x.job_id != h.job_id);
            events.push(JobEvent::Done(JobDone { job_id: h.job_id, trace_id: Some(h.trace), error: None, cancelled: false }));
        }
        let next = st
            .loads
            .iter()
            .filter(|h| h.last_request().is_some())
            .max_by_key(|h| h.last_request())
            .or_else(|| st.loads.iter().filter(|h| h.control.is_full()).min_by_key(|h| h.registered))
            .cloned();
        if let Some(h) = next {
            self.start_load(st, &h);
        }
        events
    }

    fn start_load(self: &Arc<Self>, st: &mut LoaderState, h: &Arc<LoadHandle>) {
        h.preempted.store(false, Ordering::SeqCst);
        st.active = Some(h.job_id);
        let me = Arc::clone(self);
        let hh = Arc::clone(h);
        let r = std::thread::Builder::new().name(format!("metric-load-{}", h.trace)).spawn(move || me.run_load(hh));
        if let Err(e) = r {
            log::error!("job {}: cannot start the metric load thread: {e}", h.job_id);
            st.active = None;
            st.loads.retain(|x| x.job_id != h.job_id);
        }
    }

    /// Metrics of the view in focus: their series load before the others'.
    pub fn set_metric_focus(&self, trace: TraceId, metrics: Vec<u32>) {
        let metrics = self.expand_metric_indices(trace, metrics.clone()).unwrap_or(metrics);
        let mut st = lock(&self.loader.state);
        if let Some(h) = st.loads.iter().find(|h| h.trace == trace) {
            h.control.set_focus(metrics.clone());
        }
        st.focus.insert(trace, metrics);
    }

    /// Load summary of a trace, with the running or queued load's job id: "running" / "queued" for a full load
    /// (the UI's "Load all samples" is busy), "window" for an on-demand load, running or waiting its turn.
    pub fn metric_load_status(&self, trace: TraceId) -> Result<MetricLoadStatus, String> {
        let mut s = self.db.get()?.read(|s| s.metric_load_status(trace))?;
        let st = lock(&self.loader.state);
        if let Some(h) = st.loads.iter().find(|h| h.trace == trace) {
            s.job_id = Some(h.job_id);
            s.state = match (st.is_active(h), h.control.is_full()) {
                (true, true) => "running".into(),
                (false, true) => "queued".into(),
                (_, false) => "window".into(),
            };
        } else if s.state == "running" {
            s.state = "partial".into(); // left by an app that was killed
        }
        Ok(s)
    }

    /// A metric load job that is running or waiting (for the MCP job tools before its first event).
    pub(crate) fn metric_job_info(&self, id: u64) -> Option<profile_mcp::JobInfo> {
        let st = lock(&self.loader.state);
        let h = st.loads.iter().find(|h| h.job_id == id)?;
        let state = if st.is_active(h) { "running" } else { "queued" };
        Some(profile_mcp::JobInfo { job_id: id, kind: "metrics".into(), state: state.into(), trace_id: Some(h.trace), ..Default::default() })
    }

    /// Cancel a metric load job (a waiting one is dropped). False when `id` is not a metric load.
    pub fn cancel_metric_load(&self, id: u64) -> bool {
        let mut st = lock(&self.loader.state);
        let Some(h) = st.loads.iter().find(|h| h.job_id == id).cloned() else { return false };
        if st.is_active(&h) {
            log::info!("job {id}: metric load cancel requested");
            h.user_cancel.store(true, Ordering::SeqCst);
            h.control.cancel();
            return true;
        }
        st.loads.retain(|x| x.job_id != id);
        drop(st);
        log::info!("job {id}: metric load of trace {} cancelled while queued", h.trace);
        (self.emit)(JobEvent::Done(JobDone { job_id: id, trace_id: Some(h.trace), error: None, cancelled: true }));
        true
    }

    /// Stop the loads of a trace (being deleted) and wait up to `wait` for them to end.
    pub fn cancel_metric_loads_of(&self, trace: TraceId, wait: Duration) {
        let deadline = Instant::now() + wait;
        let mut st = lock(&self.loader.state);
        let active = st.active;
        let dropped: Vec<u64> = st.loads.iter().filter(|h| h.trace == trace && active != Some(h.job_id)).map(|h| h.job_id).collect();
        st.loads.retain(|h| !dropped.contains(&h.job_id));
        for h in st.loads.iter().filter(|h| h.trace == trace) {
            h.user_cancel.store(true, Ordering::SeqCst);
            h.control.cancel();
        }
        st.focus.remove(&trace);
        while st.loads.iter().any(|h| h.trace == trace) {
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

    /// Loads registered since the app started: `(trace, full)` (no full load ever starts on its own: tests).
    pub fn metric_loads_started(&self) -> Vec<(TraceId, bool)> {
        lock(&self.loader.state).started.clone()
    }

    /// Cancel every load and wait up to `timeout` (app exit: full loads resume at the next start).
    pub(crate) fn shutdown_metric_loads(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut st = lock(&self.loader.state);
        st.shutdown = true;
        let active = st.active;
        st.loads.retain(|h| active == Some(h.job_id));
        for h in &st.loads {
            h.control.cancel();
        }
        self.loader.cv.notify_all();
        while !st.loads.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                log::warn!("shutdown: {} metric loads still running after {} ms", st.loads.len(), timeout.as_millis());
                break;
            }
            st = self.loader.cv.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn run_load(self: Arc<Self>, h: Arc<LoadHandle>) {
        let t = Instant::now();
        let full_at_start = h.control.is_full();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run_load_inner(&h)))
            .unwrap_or_else(|_| Err("Internal error: the metric load panicked".into()));
        let user_cancel = h.user_cancel.load(Ordering::SeqCst);
        let cancelled = h.control.cancel.load(Ordering::SeqCst);
        // stopped for a job or another view: registers again as waiting below (unless cancelled or the app closes)
        let preempted = h.preempted.load(Ordering::SeqCst) && cancelled && !user_cancel && r.is_err();
        let full = h.control.is_full();
        // load state for the next start: a full load cut by the app's exit resumes
        let (state, requested, message) = match &r {
            Ok(rep) if rep.complete => ("done", false, String::new()),
            Ok(_) => ("partial", false, String::new()),
            Err(_) if preempted => ("partial", full, "Stopped for a job (resumes after)".to_string()),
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
        let (done, events) = {
            let mut st = lock(&self.loader.state);
            debug_assert_eq!(st.active, Some(h.job_id));
            st.active = None;
            let mut events = Vec::new();
            let done = if preempted && !st.shutdown {
                // the same job, waiting again: a renewed control carries its unanswered requests
                let again = Arc::new(LoadHandle {
                    job_id: h.job_id,
                    trace: h.trace,
                    label: h.label.clone(),
                    control: Arc::new(h.control.renewed()),
                    user_cancel: AtomicBool::new(false),
                    preempted: AtomicBool::new(false),
                    last_request: Mutex::new(h.last_request()),
                    registered: h.registered,
                });
                if let Some(slot) = st.loads.iter_mut().find(|x| x.job_id == h.job_id) {
                    *slot = Arc::clone(&again);
                } else {
                    st.loads.push(Arc::clone(&again));
                }
                events.push(queued_event(&again, st.waiting_message()));
                None
            } else {
                st.loads.retain(|x| x.job_id != h.job_id);
                Some(match r {
                    Ok(_) => JobDone { job_id: h.job_id, trace_id: Some(h.trace), error: None, cancelled: false },
                    Err(_) if cancelled => JobDone { job_id: h.job_id, trace_id: Some(h.trace), error: None, cancelled: true },
                    Err(e) => JobDone { job_id: h.job_id, trace_id: Some(h.trace), error: Some(e), cancelled: false },
                })
            };
            self.loader.cv.notify_all();
            events.extend(self.schedule(&mut st));
            (done, events)
        };
        if let Some(done) = done {
            (self.emit)(JobEvent::Done(done));
        }
        for e in events {
            (self.emit)(e);
        }
    }

    fn run_load_inner(&self, h: &LoadHandle) -> Result<ingest::metrics_load::LoadReport, String> {
        let db = self.db.get()?;
        let meta = db.read(|s| s.trace_meta(h.trace))?;
        let mut progress = ProgressReporter::new(std::sync::Arc::clone(&self.emit), h.job_id, "metrics", &meta.name);
        let full = h.control.is_full();
        let free = free_ram_bytes();
        // one ngfx-mcp process in the app (model::MAX_NGFX_PROCESSES): the load's single worker
        let workers = model::DEFAULT_LOAD_WORKERS.min(model::MAX_NGFX_PROCESSES).max(1);
        log::info!(
            "job {}: metric load of trace {} ({}), {} worker (free RAM {:.1} GiB, {} ngfx-mcp alive)",
            h.job_id,
            h.trace,
            if full { "full" } else { "windows" },
            workers,
            free.map_or(f64::NAN, |b| b as f64 / (1u64 << 30) as f64),
            self.live_processes()
        );
        progress.report("start", 0, 0, "Starting ngfx-mcp");
        let mut store = db.connection()?;
        if full {
            store.set_metric_load(h.trace, "running", true, workers as u32, "").map_err(|e| e.to_string())?;
        }
        let exe = self.settings().ngfx_exe_path();
        let factory = |cancel: Arc<AtomicBool>| -> ngfx_client::Result<Box<dyn McpCall + Send>> {
            let mut m = self.open_mcp(exe.as_deref(), cancel)?;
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
