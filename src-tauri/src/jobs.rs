//! Background jobs (import, collect + import, analyze). One dedicated worker thread runs them FIFO; each
//! job gets its own store connection and its own `ngfx-mcp.exe` process, which is killed (dropped) when
//! the job ends, fails or is cancelled. Every successful import or collect queues an analyze job for
//! the new trace.
//!
//! The app runs one ngfx-mcp process at a time (`model::MAX_NGFX_PROCESSES`; Nsight processes in parallel
//! destabilise the driver): a job takes ngfx-mcp exclusively (`Backend::acquire_nsight`), which stops the running
//! metric load until the job is done (`metric_loader`).

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use model::{CollectRequest, ImportOptions, JobDone, JobProgress, TraceId};
use ngfx_client::{McpCall, StdioClient};

use crate::backend::Backend;
use crate::db::lock;

/// Per-call MCP timeout for imports.
pub const IMPORT_TIMEOUT_MS: u64 = 120_000;
/// Per-call MCP timeout for `gpu_trace.launch_session` (collection takes 40–60 s, more on slow apps).
pub const COLLECT_TIMEOUT_MS: u64 = 600_000;
/// Minimum interval between two progress events of one phase (≤ 20 events/s).
pub const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub enum JobSpec {
    Import { path: String, options: ImportOptions },
    Collect { request: CollectRequest, options: ImportOptions },
    /// SM breakdown analysis of a stored trace (feature 3). `label` = the trace's display name. `window`: an
    /// explicit window `[t0, t1)` ns (`frames` is then ignored); None = the default window (the first `frames`
    /// covered frames, default `ingest::analyze::DEFAULT_MAX_FRAMES`).
    Analyze { trace_id: TraceId, frames: Option<u32>, window: Option<(f64, f64)>, label: String },
}

impl JobSpec {
    pub fn kind(&self) -> &'static str {
        match self {
            JobSpec::Import { .. } => "import",
            JobSpec::Collect { .. } => "collect",
            JobSpec::Analyze { .. } => "analyze",
        }
    }

    /// File name of the trace, or of the executable being collected, or the analysed trace's name.
    pub fn label(&self) -> String {
        let p = match self {
            JobSpec::Import { path, .. } => path,
            JobSpec::Collect { request, .. } => &request.executable,
            JobSpec::Analyze { label, .. } => return label.clone(),
        };
        file_name(p)
    }

    /// The trace an analyze job works on.
    pub fn analyzed_trace(&self) -> Option<TraceId> {
        match self {
            JobSpec::Analyze { trace_id, .. } => Some(*trace_id),
            _ => None,
        }
    }

    /// The explicit window of an analyze job.
    pub fn analyzed_window(&self) -> Option<(f64, f64)> {
        match self {
            JobSpec::Analyze { window, .. } => *window,
            _ => None,
        }
    }

    /// True when this analyze job already does what `other` (an analyze request) asks: same trace, and the same
    /// default window (same frame count, or `other` asks for the default count), or an explicit window containing
    /// `other`'s. `analyze_trace` then returns this job instead of queueing a duplicate.
    pub fn covers_analysis(&self, other: &JobSpec) -> bool {
        match (self, other) {
            (
                JobSpec::Analyze { trace_id: a, frames: fa, window: wa, .. },
                JobSpec::Analyze { trace_id: b, frames: fb, window: wb, .. },
            ) if a == b => match (wa, wb) {
                (None, None) => fb.is_none() || fa == fb,
                (Some(x), Some(y)) => x.0 <= y.0 && x.1 >= y.1,
                _ => false,
            },
            _ => false,
        }
    }
}

fn file_name(p: &str) -> String {
    p.rsplit(['/', '\\']).find(|s| !s.is_empty()).unwrap_or(p).to_string()
}

/// Events the runner reports (`job-progress` / `job-done` in the app).
#[derive(Debug, Clone, PartialEq)]
pub enum JobEvent {
    Progress(JobProgress),
    Done(JobDone),
}

pub type Emitter = Arc<dyn Fn(JobEvent) + Send + Sync>;

/// What a job needs from its MCP connection beyond `McpCall`.
pub trait JobMcp: McpCall + Send {
    fn set_timeout_ms(&mut self, ms: u64);
}

impl JobMcp for StdioClient {
    fn set_timeout_ms(&mut self, ms: u64) {
        self.set_timeout(ms);
    }
}

impl JobMcp for ngfx_client::Replayer {
    fn set_timeout_ms(&mut self, _ms: u64) {}
}

/// Creates the MCP connection of a job: `(configured exe or None = auto-locate, the job's cancel flag)`.
pub type McpFactory = Arc<dyn Fn(Option<&Path>, Arc<AtomicBool>) -> ngfx_client::Result<Box<dyn JobMcp>> + Send + Sync>;

/// The live factory: spawn `ngfx-mcp.exe` and wire the cancel flag.
pub fn stdio_factory() -> McpFactory {
    Arc::new(|exe, cancel| {
        let t = Instant::now();
        let mut c = StdioClient::spawn(exe)?;
        c.set_cancel(cancel);
        log::info!("ngfx-mcp: spawned {} in {} ms", c.exe().display(), t.elapsed().as_millis());
        Ok(Box::new(c) as Box<dyn JobMcp>)
    })
}

pub(crate) struct Job {
    pub id: u64,
    pub spec: JobSpec,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Default)]
pub(crate) struct QueueState {
    pub next_id: u64,
    pub queue: VecDeque<Job>,
    pub running: Option<(u64, Arc<AtomicBool>)>,
    /// Trace of the running analyze job, if that is what runs.
    pub running_trace: Option<TraceId>,
    /// Spec of the running job (duplicate analyze requests return it).
    pub running_spec: Option<JobSpec>,
    pub shutdown: bool,
    pub worker_alive: bool,
}

#[derive(Default)]
pub(crate) struct JobQueue {
    pub state: Mutex<QueueState>,
    pub cv: Condvar,
}

/// Throttles progress for one job: every phase change goes out at once, otherwise at most one event
/// per [`PROGRESS_INTERVAL`]. Also logs how long each phase took.
pub struct ProgressReporter {
    emit: Emitter,
    base: JobProgress,
    last_emit: Option<Instant>,
    phase_started: Instant,
    pub phase_times: Vec<(String, Duration)>,
}

impl ProgressReporter {
    pub fn new(emit: Emitter, job_id: u64, kind: &str, label: &str) -> Self {
        Self {
            emit,
            base: JobProgress {
                job_id,
                kind: kind.to_string(),
                label: label.to_string(),
                phase: String::new(),
                done: 0,
                total: 0,
                message: String::new(),
                trace_id: None,
                window_start_ns: None,
                window_end_ns: None,
            },
            last_emit: None,
            phase_started: Instant::now(),
            phase_times: Vec::new(),
        }
    }

    /// Analyze jobs: the trace and explicit window every event carries.
    pub fn set_target(&mut self, trace: Option<TraceId>, window: Option<(f64, f64)>) {
        self.base.trace_id = trace;
        self.base.window_start_ns = window.map(|w| w.0);
        self.base.window_end_ns = window.map(|w| w.1);
    }

    pub fn report(&mut self, phase: &str, done: u64, total: u64, message: &str) {
        let now = Instant::now();
        let phase_changed = phase != self.base.phase;
        if phase_changed {
            self.close_phase(now);
            self.base.phase = phase.to_string();
            self.phase_started = now;
        } else if self.last_emit.is_some_and(|t| now.duration_since(t) < PROGRESS_INTERVAL) {
            return;
        }
        self.base.done = done;
        self.base.total = total;
        self.base.message.clear();
        self.base.message.push_str(message);
        self.last_emit = Some(now);
        (self.emit)(JobEvent::Progress(self.base.clone()));
    }

    fn close_phase(&mut self, now: Instant) {
        if !self.base.phase.is_empty() {
            let d = now.duration_since(self.phase_started);
            log::info!("job {}: phase {} took {} ms", self.base.job_id, self.base.phase, d.as_millis());
            self.phase_times.push((self.base.phase.clone(), d));
        }
    }

    pub fn finish(&mut self) {
        self.close_phase(Instant::now());
        self.base.phase.clear();
    }
}

/// A readable message for an MCP failure.
pub fn describe_mcp_error(e: &ngfx_client::Error) -> String {
    use ngfx_client::Error as E;
    match e {
        E::NotFound(m) => format!("Nsight Graphics ngfx-mcp.exe not found ({m}). Install Nsight Graphics 2026.4 or later, or set its path in Settings."),
        E::Timeout(ms) => format!("ngfx-mcp did not answer within {} s.", ms / 1000),
        E::Cancelled => "Cancelled.".into(),
        E::Tool { code, message, .. } => {
            if message.is_empty() { format!("Nsight error {code}.") } else { format!("Nsight error {code}: {message}") }
        }
        E::Rpc { code, message, .. } => format!("ngfx-mcp rejected a request ({code}): {message}"),
        E::Io(err) => format!("ngfx-mcp I/O error: {err}"),
        E::Protocol(m) => format!("ngfx-mcp: {m}"),
    }
}

pub fn describe_ingest_error(e: &ingest::Error) -> String {
    match e {
        ingest::Error::Mcp(m) => describe_mcp_error(m),
        ingest::Error::Store(s) => format!("Profile store error: {s}"),
        other => {
            let s = other.to_string();
            let mut c = s.chars();
            match c.next() {
                Some(f) => f.to_uppercase().chain(c).collect(),
                None => s,
            }
        }
    }
}

impl Backend {
    /// Queue a job; returns its id at once.
    pub fn enqueue(&self, spec: JobSpec) -> u64 {
        self.enqueue_dedup(spec, false)
    }

    /// Queue an analyze job unless a queued or running one already covers it (`JobSpec::covers_analysis`):
    /// then that job's id is returned and nothing is queued.
    pub fn enqueue_analysis(&self, spec: JobSpec) -> u64 {
        self.enqueue_dedup(spec, true)
    }

    fn enqueue_dedup(&self, spec: JobSpec, dedup: bool) -> u64 {
        let (target, window) = (spec.analyzed_trace(), spec.analyzed_window());
        let (id, waiting) = {
            let mut st = lock(&self.jobs.state);
            if dedup {
                let running = st.running.as_ref().map(|r| r.0).zip(st.running_spec.as_ref()).filter(|(_, s)| s.covers_analysis(&spec));
                if let Some((rid, _)) = running {
                    log::info!("job {rid}: already analyses what {} {} asks", spec.kind(), spec.label());
                    return rid;
                }
                if let Some(j) = st.queue.iter().find(|j| j.spec.covers_analysis(&spec)) {
                    log::info!("job {}: already queued for what {} {} asks", j.id, spec.kind(), spec.label());
                    return j.id;
                }
            }
            st.next_id += 1;
            let id = st.next_id;
            log::info!("job {id}: queued {} {}", spec.kind(), spec.label());
            let kind = spec.kind();
            let label = spec.label();
            self.job_log.queued(id, kind, &label, target, window);
            st.queue.push_back(Job { id, spec, cancel: Arc::new(AtomicBool::new(false)) });
            let waiting = st.running.is_some() || st.queue.len() > 1;
            (id, waiting.then_some((kind, label)))
        };
        if let Some((kind, label)) = waiting {
            (self.emit)(JobEvent::Progress(JobProgress {
                job_id: id,
                kind: kind.into(),
                label,
                phase: "queued".into(),
                done: 0,
                total: 0,
                message: "Waiting for the running job".into(),
                trace_id: target,
                window_start_ns: window.map(|w| w.0),
                window_end_ns: window.map(|w| w.1),
            }));
        }
        self.jobs.cv.notify_all();
        id
    }

    /// Cancel a queued job (removed, `job-done` cancelled at once) or the running one (its flag is set;
    /// the MCP call in flight returns within ~25 ms and the job ends with `job-done` cancelled).
    /// Unknown ids are ignored.
    pub fn cancel_job(&self, id: u64) {
        if self.cancel_metric_load(id) {
            return;
        }
        let removed = {
            let mut st = lock(&self.jobs.state);
            if let Some(i) = st.queue.iter().position(|j| j.id == id) {
                st.queue.remove(i)
            } else {
                if let Some((rid, flag)) = &st.running {
                    if *rid == id {
                        log::info!("job {id}: cancel requested");
                        flag.store(true, Ordering::SeqCst);
                    }
                }
                None
            }
        };
        if let Some(job) = removed {
            log::info!("job {}: cancelled while queued", job.id);
            (self.emit)(JobEvent::Done(JobDone { job_id: job.id, trace_id: None, error: None, cancelled: true }));
        }
    }

    /// Start the worker thread (once).
    pub fn start_worker(self: &Arc<Self>) -> std::io::Result<()> {
        {
            let mut st = lock(&self.jobs.state);
            if st.worker_alive {
                return Ok(());
            }
            st.worker_alive = true;
        }
        let me = Arc::clone(self);
        let r = std::thread::Builder::new().name("job-runner".into()).spawn(move || me.worker_loop());
        if r.is_err() {
            lock(&self.jobs.state).worker_alive = false;
        }
        r.map(|_| ())
    }

    /// Stop taking jobs, drop the queue, cancel the running job and wait up to `timeout` for it to end
    /// (its ngfx-mcp process is killed when the job drops its client). Called on app exit.
    pub fn shutdown(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        self.shutdown_metric_loads(timeout);
        let mut st = lock(&self.jobs.state);
        st.shutdown = true;
        st.queue.clear();
        if let Some((id, flag)) = &st.running {
            log::info!("shutdown: cancelling job {id}");
            flag.store(true, Ordering::SeqCst);
        }
        self.jobs.cv.notify_all();
        while st.worker_alive {
            let now = Instant::now();
            if now >= deadline {
                log::warn!("shutdown: job runner still busy after {} ms", timeout.as_millis());
                break;
            }
            st = self.jobs.cv.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn worker_loop(self: Arc<Self>) {
        loop {
            let job = {
                let mut st = lock(&self.jobs.state);
                loop {
                    if st.shutdown {
                        break None;
                    }
                    if let Some(j) = st.queue.pop_front() {
                        st.running = Some((j.id, Arc::clone(&j.cancel)));
                        st.running_trace = j.spec.analyzed_trace();
                        st.running_spec = Some(j.spec.clone());
                        break Some(j);
                    }
                    st = self.jobs.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            };
            let Some(job) = job else { break };
            let id = job.id;
            let t = Instant::now();
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run_job(&job))).unwrap_or_else(|p| {
                let msg = p
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic".into());
                log::error!("job {id}: panicked: {msg}");
                JobDone { job_id: id, trace_id: None, error: Some(format!("Internal error: {msg}")), cancelled: false }
            });
            log::info!(
                "job {id}: finished in {} ms: trace {:?}, error {:?}, cancelled {}",
                t.elapsed().as_millis(),
                done.trace_id,
                done.error,
                done.cancelled
            );
            {
                let mut st = lock(&self.jobs.state);
                st.running = None;
                st.running_trace = None;
                st.running_spec = None;
            }
            self.jobs.cv.notify_all();
            let analyzed = match (&job.spec, done.trace_id, &done.error, done.cancelled) {
                (JobSpec::Analyze { .. }, Some(t), None, false) => Some(t),
                _ => None,
            };
            let analyze_next = match (&job.spec, done.trace_id) {
                (JobSpec::Import { path, .. }, Some(t)) => Some((t, file_name(path))),
                (JobSpec::Collect { .. }, Some(t)) => Some((t, job.spec.label())),
                _ => None,
            };
            (self.emit)(JobEvent::Done(done));
            if let Some(t) = analyzed {
                self.analyzed(t);
            }
            // no automatic full metric load (docs/ALL_METRICS.md "Bucket aggregates"): the views fetch what they show
            // Every new trace gets its SM breakdown analysed in the background.
            if let Some((trace_id, label)) = analyze_next {
                if !lock(&self.jobs.state).shutdown {
                    self.enqueue_analysis(JobSpec::Analyze { trace_id, frames: None, window: None, label });
                }
            }
        }
        let mut st = lock(&self.jobs.state);
        st.worker_alive = false;
        self.jobs.cv.notify_all();
        log::info!("job runner stopped");
    }

    fn run_job(self: &Arc<Self>, job: &Job) -> JobDone {
        let mut progress = ProgressReporter::new(Arc::clone(&self.emit), job.id, job.spec.kind(), &job.spec.label());
        progress.set_target(job.spec.analyzed_trace(), job.spec.analyzed_window());
        let mut new_traces = HashSet::new();
        let r = self.run_job_inner(job, &mut progress, &mut new_traces);
        progress.finish();
        let cancelled = job.cancel.load(Ordering::SeqCst);
        match r {
            Ok(trace_id) => JobDone { job_id: job.id, trace_id: Some(trace_id), error: None, cancelled: false },
            Err(e) => {
                self.discard_partial(job.id, &new_traces);
                if cancelled {
                    JobDone { job_id: job.id, trace_id: None, error: None, cancelled: true }
                } else {
                    log::error!("job {}: {e}", job.id);
                    JobDone { job_id: job.id, trace_id: None, error: Some(e), cancelled: false }
                }
            }
        }
    }

    fn run_job_inner(self: &Arc<Self>, job: &Job, progress: &mut ProgressReporter, new_traces: &mut HashSet<TraceId>) -> Result<TraceId, String> {
        let cancel = &job.cancel;
        let check_cancel = || if cancel.load(Ordering::SeqCst) { Err("Cancelled.".to_string()) } else { Ok(()) };

        progress.report("start", 0, 0, "Starting ngfx-mcp");
        let db = self.db.get()?;
        let mut store = db.connection()?;
        // All traces, complete or not: a failed import's trace is incomplete and hidden from list_traces.
        let before: HashSet<TraceId> = store.trace_ids().map_err(|e| e.to_string())?.into_iter().collect();
        let settings = self.settings();
        check_cancel()?;

        // one ngfx-mcp at a time: the running metric load stops for the job and resumes after it
        if let Some(busy) = self.nsight_busy() {
            progress.report("start", 0, 0, &format!("Waiting for ngfx-mcp: {busy}"));
        }
        let nsight = self.acquire_nsight(cancel, &format!("job {}", job.id))?;
        let exe = settings.ngfx_exe_path();
        let mut mcp: Box<dyn JobMcp> = Box::new(self.open_mcp(exe.as_deref(), Arc::clone(cancel)).map_err(|e| describe_mcp_error(&e))?);
        let mut report = |p: &str, d: u64, t: u64, m: &str| progress.report(p, d, t, m);

        // Any trace created by this job from here on is ours (one job at a time).
        let result = (|| match &job.spec {
            JobSpec::Analyze { trace_id, frames, window, .. } => {
                mcp.set_timeout_ms(IMPORT_TIMEOUT_MS);
                // the stall phase runs on this one ngfx-mcp process: extra workers are capped by
                // model::analysis_stall_workers / model::MAX_NGFX_PROCESSES (1), and a refused one would be
                // reported gone (the phase goes on without it)
                let factory = |c: Arc<AtomicBool>| -> ngfx_client::Result<Box<dyn McpCall + Send>> {
                    let mut m = self.open_mcp(exe.as_deref(), c)?;
                    m.set_timeout_ms(IMPORT_TIMEOUT_MS);
                    Ok(Box::new(m))
                };
                let workers = ingest::analyze::AnalysisWorkers {
                    factory: &factory,
                    count: model::DEFAULT_LOAD_WORKERS,
                    ram: Some(ingest::metrics_load::RamProbe(Arc::new(crate::metric_loader::free_ram_bytes))),
                };
                let opts = ingest::AnalyzeOptions { frames: *frames, window: *window, ..ingest::AnalyzeOptions::default() };
                let r = ingest::analyze::analyze_trace_workers(&mut *mcp, &mut store, *trace_id, &opts, Some(&workers), &mut report, cancel)
                    .map_err(|e| format!("Analysis failed: {}", describe_ingest_error(&e)))?;
                log::info!(
                    "job {}: analysed trace {trace_id}: {} frames, {} actions, {} value calls ({} failed), {} series \
                     samples fetched ({} series reused, {} samples copied), {} actions with stall samples ({} mixed) on {} \
                     ngfx-mcp processes, {} stall rows, estimate {:.1} s",
                    job.id,
                    r.window.frames,
                    r.window_actions,
                    r.value_calls,
                    r.value_errors,
                    r.series_samples,
                    r.series_reused,
                    r.series_copied,
                    r.stall_actions,
                    r.mixed_actions,
                    r.stall_workers,
                    r.stall_rows,
                    r.estimated_ms / 1e3
                );
                Ok(*trace_id)
            }
            JobSpec::Import { path, options } => {
                mcp.set_timeout_ms(IMPORT_TIMEOUT_MS);
                ingest::import_trace(&mut *mcp, &mut store, path, options, &mut report, cancel)
                    .map_err(|e| describe_ingest_error(&e))
            }
            JobSpec::Collect { request, options } => {
                let out_dir = PathBuf::from(&settings.trace_output_dir);
                std::fs::create_dir_all(&out_dir)
                    .map_err(|e| format!("Cannot create the trace output folder {}: {e}", out_dir.display()))?;
                mcp.set_timeout_ms(COLLECT_TIMEOUT_MS);
                let outcome = ingest::collect_verified(&mut *mcp, request, &out_dir, &mut report, cancel)
                    .map_err(|e| format!("Collection failed: {}", describe_ingest_error(&e)))?;
                log::info!("job {}: collected {} (warnings: {:?}, notes: {:?})", job.id, outcome.path, outcome.warnings, outcome.notes);
                check_cancel()?;
                mcp.set_timeout_ms(IMPORT_TIMEOUT_MS);
                let id = ingest::import_trace(&mut *mcp, &mut store, &outcome.path, options, &mut report, cancel)
                    .map_err(|e| format!("Collected {} but the import failed: {}", outcome.path, describe_ingest_error(&e)))?;
                annotate_collected(&mut store, id, request, &outcome);
                Ok(id)
            }
        })();
        // Kill ngfx-mcp before reporting the job as done, then let the metric loads go on.
        drop(mcp);
        drop(nsight);
        if result.is_err() {
            if let Ok(after) = store.trace_ids() {
                new_traces.extend(after.into_iter().filter(|id| !before.contains(id)));
            }
        }
        result
    }

    /// The queued or running analyze job of `trace`, if any.
    pub(crate) fn analysis_job_of(&self, trace: TraceId) -> Option<u64> {
        let st = lock(&self.jobs.state);
        if st.running_trace == Some(trace) {
            return st.running.as_ref().map(|r| r.0);
        }
        st.queue.iter().find(|j| j.spec.analyzed_trace() == Some(trace)).map(|j| j.id)
    }

    /// A job of the queue (queued or running) that has no event yet.
    fn queued_job_info(&self, id: u64) -> Option<profile_mcp::JobInfo> {
        let st = lock(&self.jobs.state);
        let (spec, state) = if st.running.as_ref().is_some_and(|r| r.0 == id) {
            (st.running_spec.clone()?, "running")
        } else {
            (st.queue.iter().find(|j| j.id == id)?.spec.clone(), "queued")
        };
        let w = spec.analyzed_window();
        Some(profile_mcp::JobInfo {
            job_id: id,
            kind: spec.kind().into(),
            label: spec.label(),
            state: state.into(),
            trace_id: spec.analyzed_trace(),
            window_start_ns: w.map(|w| w.0),
            window_end_ns: w.map(|w| w.1),
            ..Default::default()
        })
    }

    /// A job's state for the MCP job tools: its log record, else the queue or the metric loads; an import / collect
    /// that finished gets its follow-up analysis job.
    pub fn job_info(&self, id: u64) -> Option<profile_mcp::JobInfo> {
        let j = self.job_log.get(id).or_else(|| self.queued_job_info(id)).or_else(|| self.metric_job_info(id))?;
        if j.state == "done" && j.follow_up_job.is_none() && matches!(j.kind.as_str(), "import" | "collect") {
            if let Some(a) = j.trace_id.and_then(|t| self.analysis_job_of(t)) {
                self.job_log.set_follow_up(id, a);
                return self.job_log.get(id);
            }
        }
        Some(j)
    }

    /// Every job the app knows (unfinished first, then the most recently finished).
    pub fn job_list(&self) -> Vec<profile_mcp::JobInfo> {
        self.job_log.all().into_iter().map(|j| if j.finished() { self.job_info(j.job_id).unwrap_or(j) } else { j }).collect()
    }

    /// Wait for a job to finish, up to `timeout`; its state then (`None`: unknown id). A finished import / collect
    /// also waits briefly for its follow-up analysis to be queued, so the answer can name it.
    pub fn wait_job(&self, id: u64, timeout: Duration) -> Option<profile_mcp::JobInfo> {
        self.job_info(id)?;
        self.job_log.wait_until(timeout, || self.job_info(id).is_none_or(|j| j.finished()));
        let j = self.job_info(id)?;
        if j.state == "done" && j.follow_up_job.is_none() && matches!(j.kind.as_str(), "import" | "collect") {
            self.job_log.wait_until(Duration::from_millis(500), || self.job_info(id).is_some_and(|j| j.follow_up_job.is_some()));
            return self.job_info(id);
        }
        Some(j)
    }

    /// Cancel analyze jobs of `trace` (queued ones are dropped, a running one is cancelled and awaited
    /// for up to `wait`), so nothing writes rows for a trace being deleted.
    pub fn cancel_analysis_of(&self, trace: TraceId, wait: Duration) {
        let removed: Vec<Job> = {
            let mut st = lock(&self.jobs.state);
            let (gone, keep): (VecDeque<Job>, VecDeque<Job>) =
                std::mem::take(&mut st.queue).into_iter().partition(|j| j.spec.analyzed_trace() == Some(trace));
            st.queue = keep;
            gone.into_iter().collect()
        };
        for job in removed {
            log::info!("job {}: analysis of trace {trace} dropped", job.id);
            (self.emit)(JobEvent::Done(JobDone { job_id: job.id, trace_id: None, error: None, cancelled: true }));
        }
        let deadline = Instant::now() + wait;
        let mut st = lock(&self.jobs.state);
        if st.running_trace != Some(trace) {
            return;
        }
        let Some(running) = st.running.as_ref().map(|r| r.0) else { return };
        if let Some((_, flag)) = &st.running {
            log::info!("job {running}: cancelling the analysis of trace {trace}");
            flag.store(true, Ordering::SeqCst);
        }
        while st.running.as_ref().is_some_and(|r| r.0 == running) {
            let now = Instant::now();
            if now >= deadline {
                log::warn!("job {running}: analysis still running after {} ms", wait.as_millis());
                break;
            }
            st = self.jobs.cv.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Remove traces a failed or cancelled job left behind.
    fn discard_partial(&self, job_id: u64, ids: &HashSet<TraceId>) {
        if ids.is_empty() {
            return;
        }
        let Ok(db) = self.db.get() else { return };
        for &id in ids {
            match db.write(|s| s.delete_trace(id)) {
                Ok(()) => log::info!("job {job_id}: removed partial trace {id}"),
                Err(e) => log::warn!("job {job_id}: could not remove partial trace {id}: {e}"),
            }
        }
    }
}

/// PM bandwidth (MB/s) the collection actually used: the effective `trace_configuration`'s
/// `pm_bandwidth_limit` (top level or first architecture), else the preset's.
pub fn collected_pm_bandwidth(req: &CollectRequest, effective_config: &serde_json::Value) -> u32 {
    let from = |v: &serde_json::Value| v.get("pm_bandwidth_limit").and_then(serde_json::Value::as_u64);
    from(effective_config)
        .or_else(|| effective_config.get("architectures").and_then(|a| a.get(0)).and_then(from))
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or_else(|| req.preset.pm_bandwidth_mb())
}

/// Record what only the collector knows (the trace file does not): PM bandwidth, launch warnings, and the preset with
/// Nsight's effective configuration (`trace_capture`: a shader-profiling capture's timings are marked perturbed).
fn annotate_collected(store: &mut store::Store, id: TraceId, req: &CollectRequest, outcome: &ingest::CollectOutcome) {
    let r = (|| -> store::Result<()> {
        store.set_trace_capture(id, req.preset, &outcome.effective_config)?;
        let mut meta = store.trace_meta(id)?;
        let bw = collected_pm_bandwidth(req, &outcome.effective_config);
        let mut changed = meta.pm_bandwidth_mb != Some(bw);
        meta.pm_bandwidth_mb = Some(bw);
        for w in outcome.warnings.iter().chain(&outcome.notes) {
            let w = w.trim();
            if !w.is_empty() && !meta.warnings.iter().any(|x| x == w) {
                meta.warnings.push(w.to_string());
                changed = true;
            }
        }
        if changed {
            store.update_trace_meta(&meta)?;
        }
        Ok(())
    })();
    if let Err(e) = r {
        log::warn!("trace {id}: could not record collect settings: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(file_name(r"C:\a\b\x.ngfx-gputrace"), "x.ngfx-gputrace");
        assert_eq!(file_name("C:/a/app.exe"), "app.exe");
        assert_eq!(file_name("app.exe"), "app.exe");
    }

    #[test]
    fn progress_is_throttled_but_phase_changes_pass() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let ev = Arc::clone(&events);
        let emit: Emitter = Arc::new(move |e| lock(&ev).push(e));
        let mut p = ProgressReporter::new(emit, 7, "import", "x.ngfx-gputrace");
        p.report("open", 0, 1, "a");
        for i in 0..1000 {
            p.report("timeline", i, 1000, "b");
        }
        p.report("metrics", 0, 3, "c");
        p.finish();
        let ev = lock(&events);
        let phases: Vec<&str> = ev
            .iter()
            .map(|e| match e {
                JobEvent::Progress(p) => p.phase.as_str(),
                JobEvent::Done(_) => "done",
            })
            .collect();
        assert_eq!(phases.first(), Some(&"open"));
        assert_eq!(phases.last(), Some(&"metrics"));
        assert!(phases.len() < 10, "{phases:?}");
        match &ev[0] {
            JobEvent::Progress(p) => {
                assert_eq!((p.job_id, p.kind.as_str(), p.label.as_str()), (7, "import", "x.ngfx-gputrace"));
            }
            JobEvent::Done(_) => unreachable!(),
        }
        assert_eq!(p.phase_times.len(), 3);
    }

    #[test]
    fn pm_bandwidth_from_effective_config_or_preset() {
        use serde_json::json;
        let req = CollectRequest {
            executable: "a.exe".into(),
            arguments: vec![],
            working_dir: None,
            trigger_type: "frame".into(),
            trigger_value: 120,
            limit_frames: Some(3),
            limit_submits: None,
            preset: model::CollectPreset::Metrics,
        };
        assert_eq!(collected_pm_bandwidth(&req, &json!({"pm_bandwidth_limit": 8000})), 8000);
        assert_eq!(collected_pm_bandwidth(&req, &json!({"architectures": [{"pm_bandwidth_limit": 4000}]})), 4000);
        assert_eq!(collected_pm_bandwidth(&req, &serde_json::Value::Null), 16000);
    }

    #[test]
    fn readable_errors() {
        let e = ingest::Error::Mcp(ngfx_client::Error::Timeout(120_000));
        assert_eq!(describe_ingest_error(&e), "ngfx-mcp did not answer within 120 s.");
        let e = ingest::Error::Data("bad trace".into());
        let m = describe_ingest_error(&e);
        assert!(m.contains("bad trace") && m.starts_with(char::is_uppercase), "{m}");
    }
}
