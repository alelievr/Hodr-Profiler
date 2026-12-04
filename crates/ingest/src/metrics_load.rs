//! All-metrics load job (roadmap item 4): the base sub-metric (0) of every catalog metric over the whole trace,
//! fetched by N parallel ngfx-mcp workers into the store, in priority order — on-demand windows the UI asked for,
//! the analysis window, the view in focus, the rest — resumable per page. See docs/ALL_METRICS.md.
//!
//! Threads: the caller's thread coordinates (setup calls, the store writes, progress, requests from the app);
//! each worker owns an MCP connection with the trace open and fetches tasks from a shared priority queue.
//!
//! Besides sample pages the workers fetch bucket aggregates of the views' lanes and Nsight's exact values of what the
//! UI shows per pass, frame or range (`model::ExactRequest`, docs/ALL_METRICS.md "Nsight-exact values"), with a
//! per-trace spot check of the stall metrics computed from samples. A load that is not full (the
//! default since 2026-11-20: no automatic full load) serves only what the UI asks for: a view's buckets (the
//! newest view wins), the samples of a zoomed-in window, pass values and pinned series; when that is done it
//! fetches the other views' buckets, then ends after `idle_exit`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use model::{BucketGrid, ClockDomain, Coverage, Derivation, SeriesState, SubKind, TraceId};
use ngfx_client::McpCall;
use serde_json::{Value, json};
use store::{ActionRef, MetricSubRow, SeriesRecord};

use crate::buckets::{BucketPass, BucketPlan, BucketRequest, ExactTarget};
use model::{ExactCheck, ExactRequest};

use crate::{Error, Result, T_CATALOG, T_DATA, T_OPEN, f, need, s, skippable, u};

/// Bucket aggregates the load fetched (on the report and the progress line).
fn bucket_units(t: &Task) -> u64 {
    u64::from(t.i1.saturating_sub(t.i0))
}

/// Samples per `samples` call (the server maximum).
pub const PAGE_SAMPLES: u32 = 10_000;
/// Samples fetched to check a cycles derivation against the real sub-metric.
pub const CHECK_SAMPLES: u32 = 256;
/// A derivation is kept when its median relative error against fetched samples is below this.
pub const CHECK_TOLERANCE: f64 = 2e-3;
/// Attempts per task before its series is marked failed.
const MAX_ATTEMPTS: u32 = 3;
/// A load limited to on-demand windows stays alive this long after its last queued work or result (a worker re-open
/// costs 8–14 s). Requests that queue nothing (already stored, queued, or given up) do not extend it.
pub const WINDOW_IDLE_EXIT: Duration = Duration::from_secs(90);
/// Frames of the default first window when the trace has no analysis window.
const DEFAULT_WINDOW_FRAMES: usize = 4;

/// Task priority, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    /// The samples of a zoomed-in window the UI is showing and does not have (under `model::SAMPLE_ZOOM_SAMPLES`).
    Urgent = 0,
    /// The per-trace spot check of the stall metrics computed from samples (a few dozen `value` calls).
    ExactCheck = 1,
    /// Exact values the selection shows (the selected pass's per-frame values, the selected range).
    ExactSelected = 2,
    /// The coarse pass of the view on screen (every lane, 8× fewer buckets than its level), visible lanes first.
    BucketsCoarse = 3,
    /// Exact values of the visible table rows × columns.
    ExactVisible = 4,
    /// The view on screen at its level.
    BucketsFine = 5,
    /// The analysis window (first frames) of a full load.
    Window = 6,
    /// Checks of the cycles derivations (need the window's base and clock samples).
    Check = 7,
    /// Exact values of the rest of what the UI asked for.
    ExactRest = 8,
    /// The rest of the series of the view in focus (full load), or a pinned metric's series.
    Focus = 9,
    /// Everything else (full load).
    Rest = 10,
    /// When nothing else is left: the other views' buckets, coarse pass then their level.
    IdleCoarse = 11,
    IdleFine = 12,
    /// A failed task retried after everything else.
    Retry = 13,
}

impl Priority {
    /// The tiers of an exact request (replaced by the next request).
    fn is_exact_request(self) -> bool {
        matches!(self, Priority::ExactSelected | Priority::ExactVisible | Priority::ExactRest)
    }

    /// The task priority of an exact request block's tier (`model::ExactGroup::tier`).
    pub fn of_exact_tier(tier: u8) -> Self {
        match tier {
            0 => Priority::ExactSelected,
            1 => Priority::ExactVisible,
            _ => Priority::ExactRest,
        }
    }
}

/// One unit of work: samples `[i0, i1)` of a metric's sub-metric (0 = the base; a check fetches another one)
/// when `level` is [`Task::SAMPLES`]; buckets `[i0, i1)` of that bucket level otherwise; or, for
/// [`Task::ACTIONS`], Nsight's exact values over the targets `[i0, i1)` (actions or time ranges) of the load's
/// target list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Task {
    pub priority: Priority,
    pub metric: u32,
    pub sub: u32,
    pub i0: u32,
    pub i1: u32,
    pub attempt: u32,
    pub level: u8,
}

impl Task {
    /// `level` of a sample page.
    pub const SAMPLES: u8 = u8::MAX;
    /// `level` of an exact-values task (actions or time ranges).
    pub const ACTIONS: u8 = u8::MAX - 1;

    fn is_samples(&self) -> bool {
        self.level == Self::SAMPLES
    }

    fn is_buckets(&self) -> bool {
        self.level < Self::ACTIONS
    }
}

/// Split the missing parts of each series into tasks: `[w0, w1)` (the analysis window) at `Window`, the rest at
/// `Focus` for metrics in `focus`, else `Rest`; pages of at most `PAGE_SAMPLES`. `series`: (metric, coverage) of
/// the series to fetch, `grid` samples each.
pub fn plan_tasks(series: &[(u32, Coverage)], grid: u32, window: (u32, u32), focus: &HashSet<u32>) -> Vec<Task> {
    let mut out = Vec::new();
    let (w0, w1) = (window.0.min(grid), window.1.min(grid));
    for (m, cov) in series {
        for (a, b) in cov.gaps(0, grid) {
            // the window part first
            let (x0, x1) = (a.max(w0), b.min(w1));
            if x1 > x0 {
                push_pages(&mut out, Priority::Window, *m, x0, x1);
            }
            let rest = if focus.contains(m) { Priority::Focus } else { Priority::Rest };
            if a < x0.min(b) && x1 > x0 {
                push_pages(&mut out, rest, *m, a, x0);
            }
            if x1 > x0 {
                if x1 < b {
                    push_pages(&mut out, rest, *m, x1, b);
                }
            } else {
                push_pages(&mut out, rest, *m, a, b);
            }
        }
    }
    out
}

fn push_pages(out: &mut Vec<Task>, priority: Priority, metric: u32, a: u32, b: u32) {
    let mut s = a;
    while s < b {
        let e = (s + PAGE_SAMPLES).min(b);
        out.push(Task { priority, metric, sub: 0, i0: s, i1: e, attempt: 0, level: Task::SAMPLES });
        s = e;
    }
}

/// Shared between the app and a running load: requests, focus, cancel.
#[derive(Default)]
pub struct LoadControl {
    pub cancel: Arc<AtomicBool>,
    /// Workers take no new task while set (e.g. while a capture runs: keep the CPU for the profiled app).
    pub paused: Arc<AtomicBool>,
    inner: Mutex<ControlInner>,
    cv: Condvar,
}

#[derive(Default, Clone)]
struct ControlInner {
    /// On-demand windows: (metrics, t0, t1).
    requests: Vec<(Vec<u32>, f64, f64)>,
    focus: Option<Vec<u32>>,
    /// Load everything (else only the requested windows).
    full: bool,
    changed: bool,
    /// The newest view's bucket request (replaces the previous one).
    buckets: Option<BucketRequest>,
    /// The newest exact-value request (replaces the queued work of the previous one).
    exact: Option<ExactRequest>,
    /// Metrics whose whole sample series is wanted (pinned in the browser).
    series: Vec<u32>,
}

/// What the app asked a running load for since the last look.
struct ControlUpdate {
    requests: Vec<(Vec<u32>, f64, f64)>,
    focus: Option<Vec<u32>>,
    full: bool,
    exact: Option<ExactRequest>,
    series: Vec<u32>,
}

impl LoadControl {
    pub fn new(full: bool) -> Self {
        let c = Self::default();
        c.inner.lock().unwrap_or_else(|e| e.into_inner()).full = full;
        c
    }

    /// Fetch `[t0, t1)` of these metrics before anything else.
    pub fn request_window(&self, metrics: Vec<u32>, t0: f64, t1: f64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.requests.push((metrics, t0, t1));
        g.changed = true;
        self.cv.notify_all();
    }

    /// Bucket aggregates of a view's lanes over its visible span (the newest view wins: the queued buckets of an
    /// earlier request are dropped).
    pub fn request_buckets(&self, req: BucketRequest) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.buckets = Some(req);
        self.cv.notify_all();
    }

    /// Nsight's exact values of what the UI shows (`model::ExactRequest`): the newest request replaces the queued
    /// exact work of the previous one (a selection change deprioritises the old selection's values).
    pub fn request_exact(&self, req: ExactRequest) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.exact = Some(req);
        g.changed = true;
        self.cv.notify_all();
    }

    /// The whole sample series of these metrics (a metric pinned in the browser).
    pub fn request_series(&self, metrics: Vec<u32>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.series.extend(metrics);
        g.changed = true;
        self.cv.notify_all();
    }

    fn take_buckets(&self) -> Option<BucketRequest> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).buckets.take()
    }

    /// The exact request handed to the load before it started (taken once the setup is done).
    fn take_exact_now(&self) -> Option<ExactRequest> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).exact.take()
    }

    /// Metrics of the view in focus: their series come before the others'.
    pub fn set_focus(&self, metrics: Vec<u32>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.focus = Some(metrics);
        g.changed = true;
        self.cv.notify_all();
    }

    /// Turn a window-only load into a full one.
    pub fn set_full(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.full {
            g.full = true;
            g.changed = true;
            self.cv.notify_all();
        }
    }

    pub fn is_full(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).full
    }

    /// A fresh control (not cancelled, not paused) carrying this one's unanswered requests, focus and full flag: for
    /// a load stopped before it took them and started again later (the app stops a load for a job).
    pub fn renewed(&self) -> Self {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let c = Self::default();
        *c.inner.lock().unwrap_or_else(|e| e.into_inner()) = ControlInner { changed: true, ..g.clone() };
        c
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.cv.notify_all();
    }

    fn take(&self) -> Option<ControlUpdate> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.changed {
            return None;
        }
        g.changed = false;
        Some(ControlUpdate {
            requests: std::mem::take(&mut g.requests),
            focus: g.focus.take(),
            full: g.full,
            exact: g.exact.take(),
            series: std::mem::take(&mut g.series),
        })
    }
}

/// Available physical RAM, bytes (`None` = unknown), polled while a load runs to keep the RAM floor
/// (`model::adjust_workers`).
#[derive(Clone)]
pub struct RamProbe(pub Arc<dyn Fn() -> Option<u64> + Send + Sync>);

impl std::fmt::Debug for RamProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RamProbe")
    }
}

/// How often a running load polls the available RAM.
pub const RAM_POLL: Duration = Duration::from_secs(2);

/// Options of a load.
#[derive(Debug, Clone)]
pub struct LoadOptions {
    pub workers: usize,
    /// Polled every [`RAM_POLL`]: a worker retires when the available RAM falls under the floor and comes back when
    /// the room is there again (`None` = keep `workers`).
    pub ram: Option<RamProbe>,
    /// RAM probe period, minimum time between two worker-count changes, and how long the room must be back before
    /// a retired worker returns (defaults: [`RAM_POLL`], `model::WORKER_CHANGE_INTERVAL_MS`,
    /// `model::WORKER_READD_AFTER_MS`).
    pub ram_poll: Duration,
    pub ram_change_interval: Duration,
    pub ram_readd_after: Duration,
    /// Fit the sub-metric factors and check the cycle derivations again even when an earlier run stored them.
    pub recheck: bool,
    /// How long a window-only load waits for more requests before it ends.
    pub idle_exit: Duration,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            workers: model::DEFAULT_LOAD_WORKERS,
            ram: None,
            ram_poll: RAM_POLL,
            ram_change_interval: Duration::from_millis(model::WORKER_CHANGE_INTERVAL_MS),
            ram_readd_after: Duration::from_millis(model::WORKER_READD_AFTER_MS),
            recheck: false,
            idle_exit: WINDOW_IDLE_EXIT,
        }
    }
}

/// What a load did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoadReport {
    pub workers: usize,
    /// Workers retired because the available RAM fell under the floor, and added back later.
    pub workers_retired: usize,
    pub workers_readded: usize,
    /// Lowest available RAM seen by the probe, bytes.
    pub min_free_ram: Option<u64>,
    pub metrics: usize,
    pub grid_samples: u32,
    /// Series known to be 0 over the trace (catalog max 0): not fetched.
    pub series_zero: usize,
    /// Series copied from the import / analysis `samples`.
    pub series_reused: usize,
    pub series_done: usize,
    pub series_failed: usize,
    pub pages: u64,
    pub samples_fetched: u64,
    pub fetch_errors: u64,
    pub derived_subs: usize,
    pub underived_subs: usize,
    pub checks: usize,
    pub checks_failed: usize,
    /// Wall time until the analysis window of every series was stored, ms.
    pub window_ms: Option<f64>,
    /// Bucket aggregates fetched (`value` calls over a bucket) and the time of the first stored one, ms.
    pub buckets_fetched: u64,
    pub first_bucket_ms: Option<f64>,
    /// Nsight `value` calls of exact-value tasks (actions and time ranges), spot checks included.
    pub action_values_fetched: u64,
    /// Stall metrics spot-checked against Nsight on this load, and how many failed (back to Nsight values).
    pub exact_checks: usize,
    pub exact_checks_failed: usize,
    /// Per-shader metrics this session indexes differently from the store (mapped by name).
    pub shaders_remapped: usize,
    pub total_ms: f64,
    /// True when everything was loaded (a full load that was not cancelled).
    pub complete: bool,
}

/// Opens one worker's MCP connection (`cancel` interrupts its calls).
pub type WorkerFactory<'a> = dyn Fn(Arc<AtomicBool>) -> ngfx_client::Result<Box<dyn McpCall + Send>> + Sync + 'a;

/// A fetched page (or a failure) from a worker.
enum Msg {
    Page { task: Task, rows: Vec<(u32, f64)>, total: Option<u64> },
    /// Bucket aggregates or per-action values: `(bucket or action id, value)`.
    Values { task: Task, rows: Vec<(u32, Option<f64>)> },
    Failed { task: Task, error: String, fatal: bool },
    Ready,
    Gone { worker: usize, error: String },
    /// A worker stopped because the load runs fewer workers now (RAM floor).
    Retired { worker: usize },
}

/// Queue key: (priority, rank, i0, sub, metric, i1, attempt, level).
type QKey = (Priority, usize, u32, u32, u32, u32, u32, u8);

struct Queue {
    tasks: BTreeSet<QKey>,
    /// Sample pages: metric order (clocks, focus, catalog).
    rank: HashMap<u32, usize>,
    /// Buckets and per-action values: the lane's position in its request, by (metric, sub).
    brank: HashMap<(u32, u32), usize>,
    closed: bool,
}

impl Queue {
    fn new() -> Self {
        Self { tasks: BTreeSet::new(), rank: HashMap::new(), brank: HashMap::new(), closed: false }
    }

    fn key(&self, t: &Task) -> QKey {
        // exact-value tasks keep their planning order (`i0` grows with it): rank 0
        let rank = if t.level == Task::ACTIONS { Some(&0) } else if t.is_samples() { self.rank.get(&t.metric) } else { self.brank.get(&(t.metric, t.sub)) };
        (t.priority, rank.copied().unwrap_or(usize::MAX), t.i0, t.sub, t.metric, t.i1, t.attempt, t.level)
    }

    fn push(&mut self, t: Task) {
        let k = self.key(&t);
        self.tasks.insert(k);
    }

    fn pop(&mut self) -> Option<Task> {
        let k = self.tasks.pop_first()?;
        Some(task_of(&k))
    }

    fn rerank(&mut self, rank: HashMap<u32, usize>) {
        let all: Vec<Task> = std::iter::from_fn(|| self.pop()).collect();
        self.rank = rank;
        for t in all {
            self.push(t);
        }
    }
}

fn task_of(k: &QKey) -> Task {
    Task { priority: k.0, metric: k.4, sub: k.3, i0: k.2, i1: k.5, attempt: k.6, level: k.7 }
}

struct Shared {
    paused: Arc<AtomicBool>,
    /// The bucket levels (set before the first bucket task).
    grid: std::sync::OnceLock<BucketGrid>,
    /// Targets of the exact-value tasks (`[i0, i1)` of this list). Appended while exact tasks are queued or in
    /// flight; emptied by the coordinator once none is (`exact_in_flight` 0 and no `Task::ACTIONS` task queued), so
    /// repeated requests do not grow it for the life of the load.
    targets: Mutex<Vec<ExactTarget>>,
    /// Exact-value tasks popped by a worker whose result the coordinator has not received yet (they hold indices
    /// into `targets`).
    exact_in_flight: AtomicUsize,
    /// The store's per-shader metrics (reference index → name), set once the catalog is read; each worker maps them
    /// to its own session's indices.
    reference: Mutex<Option<Arc<HashMap<u32, String>>>>,
    q: Mutex<Queue>,
    cv: Condvar,
    /// Tasks popped by a worker whose result the coordinator has not processed yet (decremented there, so an
    /// empty queue with nothing in flight really means everything is stored).
    in_flight: AtomicUsize,
    /// Workers with an id at or above this stop before their next task (RAM floor).
    allowed: AtomicUsize,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One metric of the catalog as the load uses it.
#[derive(Debug, Clone)]
struct Metric {
    index: u32,
    name: String,
    zero_no_data: bool,
    /// All zero over the trace (from the catalog maxima).
    zero: bool,
    subs: Vec<MetricSubRow>,
}

/// Parse the catalog into sub-metric rows with derivation shapes (factors filled in later).
fn parse_catalog(catalog: &[Value]) -> Vec<Metric> {
    let mut out = Vec::new();
    for rec in catalog {
        let (Some(index), Some(name)) = (u(rec, "metric_index").and_then(|x| u32::try_from(x).ok()), s(rec, "name")) else { continue };
        let description = s(rec, "description").unwrap_or("").to_string();
        let subs_json = rec.get("sub_metrics").and_then(Value::as_array).cloned().unwrap_or_default();
        let base_id = subs_json.first().and_then(|x| s(x, "full_id")).unwrap_or("").to_string();
        let base_kind = model::sub_kind(&base_id);
        let mut subs = Vec::new();
        let mut zero = false;
        for sj in &subs_json {
            let si = u(sj, "sub_metric_index").and_then(|x| u32::try_from(x).ok()).unwrap_or(subs.len() as u32);
            let full_id = s(sj, "full_id").unwrap_or("").to_string();
            let sub_name = s(sj, "name").unwrap_or("").to_string();
            let max_value = f(sj, "max_value");
            let kind = model::sub_kind(&full_id);
            // catalog maxima are observed for counts, rates and the warp "Occupancy %" (a 100 % cap elsewhere)
            let observed = matches!(kind, SubKind::Count | SubKind::PerTime) || sub_name == model::OCCUPANCY_PCT_SUB || kind == SubKind::Ratio;
            if observed && max_value == Some(0.0) {
                zero = true;
            }
            let derivation = if si == 0 {
                Some(Derivation::IDENTITY)
            } else {
                model::derivation_shape(base_kind, kind).map(|(q, p)| Derivation {
                    factor: f64::NAN,
                    cycles_exp: q,
                    dur_exp: p,
                    domain: (q != 0).then(|| model::clock_domain(&base_id)),
                })
            };
            subs.push(MetricSubRow {
                metric_index: index,
                sub_index: si,
                metric_name: name.to_string(),
                description: description.clone(),
                name: sub_name,
                full_id,
                multiplier: f(sj, "multiplier"),
                max_value,
                derivation,
                check_error: None,
            });
        }
        if subs.is_empty() {
            continue;
        }
        out.push(Metric { index, name: name.to_string(), zero_no_data: model::zero_is_no_data(name, &base_id), zero, subs });
    }
    out
}

/// A worker: open the trace, map the store's per-shader metrics to its session, then fetch tasks until the queue
/// closes. `first` = worker 0's connection, trace id and shader map (the coordinator's own session).
#[allow(clippy::too_many_arguments)]
fn worker(
    id: usize,
    factory: &WorkerFactory<'_>,
    path: &str,
    cancel: &Arc<AtomicBool>,
    shared: &Shared,
    tx: &mpsc::Sender<Msg>,
    first: Option<(Box<dyn McpCall + Send>, String, HashMap<u32, u32>)>,
) {
    let (mut mcp, tid, remap) = match first {
        Some(x) => x,
        None => {
            let mut mcp = match factory(Arc::clone(cancel)) {
                Ok(m) => m,
                Err(e) => {
                    let _ = tx.send(Msg::Gone { worker: id, error: e.to_string() });
                    return;
                }
            };
            let tid = match mcp.call(T_OPEN, json!({ "path": path })).map_err(Error::from).and_then(|o| need(s(&o, "trace_id").map(str::to_string), "open_trace.trace_id")) {
                Ok(t) => t,
                Err(e) => {
                    let _ = tx.send(Msg::Gone { worker: id, error: e.to_string() });
                    return;
                }
            };
            // the store's per-shader metrics → this session's indices (the shader catalog order varies per session)
            let reference = loop {
                if cancel.load(Ordering::SeqCst) || lock(&shared.q).closed {
                    return;
                }
                if let Some(r) = lock(&shared.reference).as_ref() {
                    break Arc::clone(r);
                }
                std::thread::sleep(Duration::from_millis(50));
            };
            let remap = if reference.is_empty() {
                HashMap::new()
            } else {
                let mut quiet = |_: &str, _: u64, _: u64, _: &str| {};
                let mut ctx = crate::Ctx { mcp: &mut *mcp, progress: &mut quiet, cancel, tid: tid.clone() };
                match ctx.list(T_CATALOG, json!({ "query": "metrics" }), crate::CATALOG_PAGE) {
                    Ok(cat) => {
                        let m = crate::buckets::session_shader_map(&reference, &crate::buckets::per_shader_names(&cat));
                        let moved = m.iter().filter(|(a, b)| a != b).count();
                        if moved > 0 {
                            log::info!("metrics load: worker {id}: {moved} per-shader metrics have other indices in its session; mapped by name");
                        }
                        m
                    }
                    Err(e) => {
                        let _ = tx.send(Msg::Gone { worker: id, error: format!("metric catalog: {e}") });
                        return;
                    }
                }
            };
            (mcp, tid, remap)
        }
    };
    let reference = lock(&shared.reference).clone().unwrap_or_default();
    let _ = tx.send(Msg::Ready);
    let stop = || cancel.load(Ordering::SeqCst);
    loop {
        let task = {
            let mut q = lock(&shared.q);
            loop {
                if cancel.load(Ordering::SeqCst) || q.closed {
                    return;
                }
                if id >= shared.allowed.load(Ordering::SeqCst) {
                    drop(q);
                    let _ = tx.send(Msg::Retired { worker: id });
                    return;
                }
                if shared.paused.load(Ordering::SeqCst) {
                    q = shared.cv.wait_timeout(q, Duration::from_millis(200)).map(|r| r.0).unwrap_or_else(|e| e.into_inner().0);
                    continue;
                }
                if let Some(t) = q.pop() {
                    shared.in_flight.fetch_add(1, Ordering::SeqCst);
                    if t.level == Task::ACTIONS {
                        // under the queue lock: the coordinator empties `targets` only with this at 0
                        shared.exact_in_flight.fetch_add(1, Ordering::SeqCst);
                    }
                    break t;
                }
                q = shared.cv.wait_timeout(q, Duration::from_millis(200)).map(|r| r.0).unwrap_or_else(|e| e.into_inner().0);
            }
        };
        // this session's index of the metric (per-shader metrics move between sessions)
        let metric = match remap.get(&task.metric) {
            Some(&m) => m,
            None if reference.contains_key(&task.metric) => {
                let msg = Msg::Failed { task, error: "per-shader metric not identified in this ngfx-mcp session".into(), fatal: false };
                if tx.send(msg).is_err() {
                    return;
                }
                continue;
            }
            None => task.metric,
        };
        let msg = if task.is_samples() {
            let args = json!({
                "trace_id": tid,
                "query": "samples",
                "metric_index": metric,
                "sub_metric_index": task.sub,
                "offset": task.i0,
                "limit": task.i1 - task.i0,
            });
            match mcp.call(T_DATA, args) {
                Ok(p) => match p.get("records").and_then(Value::as_array) {
                    Some(recs) => {
                        let rows = recs
                            .iter()
                            .filter_map(|r| Some((u32::try_from(u(r, "sample_index")?).ok()?, f(r, "value")?)))
                            .filter(|(i, _)| *i >= task.i0 && *i < task.i1)
                            .collect();
                        Msg::Page { task, rows, total: u(&p, "total") }
                    }
                    None => Msg::Failed { task, error: "page without records".into(), fatal: false },
                },
                Err(e) => {
                    let e = Error::from(e);
                    Msg::Failed { task, fatal: !skippable(&e), error: e.to_string() }
                }
            }
        } else {
            let r = if task.is_buckets() {
                match shared.grid.get() {
                    Some(g) => crate::buckets::fetch_buckets(&mut *mcp, &tid, g, metric, task.sub, task.level, task.i0, task.i1, &stop),
                    None => Err(Error::Data("bucket task before the bucket grid".into())),
                }
            } else {
                let tg: Vec<(u32, ExactTarget)> = lock(&shared.targets)
                    .get(task.i0 as usize..task.i1 as usize)
                    .map(|v| v.iter().enumerate().map(|(k, t)| (task.i0 + k as u32, *t)).collect())
                    .unwrap_or_default();
                crate::buckets::fetch_exact(&mut *mcp, &tid, metric, task.sub, &tg, &stop)
            };
            match r {
                Ok(rows) => Msg::Values { task, rows },
                Err(Error::Cancelled) => return,
                Err(e) => Msg::Failed { task, fatal: !skippable(&e), error: e.to_string() },
            }
        };
        let fatal = matches!(msg, Msg::Failed { fatal: true, .. });
        if tx.send(msg).is_err() || fatal {
            return;
        }
    }
}

/// Load the base series of every metric of `trace` (see the module doc). Progress phases: "open", "catalog",
/// "window", "checks", "series". Returns when everything is stored (full load), when a window-only load has been
/// idle for `opts.idle_exit`, on cancel (`Err(Cancelled)`, everything fetched so far stays stored), or on a fatal
/// error.
pub fn load_metrics(
    factory: &WorkerFactory<'_>,
    store: &mut store::Store,
    trace: TraceId,
    opts: &LoadOptions,
    control: &LoadControl,
    progress: &mut dyn FnMut(&str, u64, u64, &str),
) -> Result<LoadReport> {
    let t_start = Instant::now();
    let cancel = Arc::clone(&control.cancel);
    let check = || if cancel.load(Ordering::SeqCst) { Err(Error::Cancelled) } else { Ok(()) };
    let meta = store.trace_meta(trace)?;
    let n_workers = opts.workers.max(1);
    let mut report = LoadReport { workers: n_workers, ..LoadReport::default() };

    let shared = Shared {
        paused: Arc::clone(&control.paused),
        grid: std::sync::OnceLock::new(),
        targets: Mutex::new(Vec::new()),
        exact_in_flight: AtomicUsize::new(0),
        reference: Mutex::new(None),
        q: Mutex::new(Queue::new()),
        cv: Condvar::new(),
        in_flight: AtomicUsize::new(0),
        allowed: AtomicUsize::new(n_workers),
    };
    let (tx, rx) = mpsc::channel::<Msg>();

    std::thread::scope(|scope| -> Result<LoadReport> {
        let close = |shared: &Shared| {
            lock(&shared.q).closed = true;
            shared.cv.notify_all();
        };
        let r = (|| -> Result<LoadReport> {
            progress("open", 0, 1, &format!("Opening {} in {n_workers} ngfx-mcp workers", crate::file_name(&meta.path)));
            // worker 0's connection first (the factory's first call: the app always grants it, and may refuse the
            // others past its process limit), then workers 1.. open the trace while the coordinator sets up on it
            let mut mcp = factory(Arc::clone(&cancel))?;
            for w in 1..n_workers {
                let (tx, shared, cancel, path) = (tx.clone(), &shared, &cancel, meta.path.as_str());
                scope.spawn(move || worker(w, factory, path, cancel, shared, &tx, None));
            }
            let opened = mcp.call(T_OPEN, json!({ "path": meta.path }))?;
            let tid = need(s(&opened, "trace_id"), "open_trace.trace_id")?.to_string();
            check()?;

            // ---- catalog, grid, factors ------------------------------------------------------------
            progress("catalog", 0, 1, "Reading the metric catalog and the PM sample grid");
            let mut quiet = |_: &str, _: u64, _: u64, _: &str| {};
            let mut ctx = crate::Ctx { mcp: &mut *mcp, progress: &mut quiet, cancel: &cancel, tid: tid.clone() };
            let catalog = ctx.list(T_CATALOG, json!({ "query": "metrics" }), crate::CATALOG_PAGE)?;
            let mut metrics = parse_catalog(&catalog);
            report.metrics = metrics.len();
            // per-shader metrics: the store's index of each shader (by name) is the reference, this session's index
            // is mapped to it (the shader catalog order varies between ngfx-mcp sessions)
            let stored_subs = store.metric_subs(trace)?;
            let reference = shader_reference(&stored_subs, &metrics);
            let remap0 = crate::buckets::session_shader_map(&reference, &crate::buckets::per_shader_names(&catalog));
            report.shaders_remapped = remap0.iter().filter(|(a, b)| a != b).count();
            if report.shaders_remapped > 0 {
                log::info!("metrics load: trace {trace}: {} per-shader metrics have other indices in this session; mapped by name", report.shaders_remapped);
            }
            *lock(&shared.reference) = Some(Arc::new(reference.clone()));
            // the bucket levels, then the view's buckets at once: the other workers fetch them while this connection
            // reads the sample grid and the factors
            let bgrid = match store.metric_bucket_grid(trace)? {
                Some(g) => Some(g),
                None => {
                    let end = opened.get("trace_info").and_then(|i| crate::time_range(i, "trace_time_range")).map(|r| r.1);
                    match store.bucket_grid_from_store(trace, end)? {
                        Some(g) if g.is_valid() => Some(store.set_metric_bucket_grid(trace, g)?),
                        _ => None,
                    }
                }
            };
            if let Some(g) = bgrid {
                let _ = shared.grid.set(g);
            }
            let mut bqueued: HashSet<(u32, u32, u8, u32)> = HashSet::new();
            // bucket runs given up after MAX_ATTEMPTS: not planned again by this load (a repeated view request would
            // otherwise retry them forever and keep the load from going idle)
            let mut bfailed: HashSet<(u32, u32, u8, u32)> = HashSet::new();
            if let (Some(g), Some(req)) = (bgrid, control.take_buckets()) {
                let series_now: HashMap<u32, SeriesRecord> = store.metric_series(trace)?.into_iter().map(|r| (r.metric_index, r)).collect();
                let timings_now = store.metric_timings(trace)?;
                let n = queue_view_buckets(store, trace, &shared, &g, &req, &series_now, &timings_now, &mut bqueued, &bfailed, false)?;
                log::info!("metrics load: trace {trace}: {n} bucket tasks for the view before the setup");
            }
            let timings = ensure_grid(&mut ctx, store, trace)?;
            let grid = timings.len() as u32;
            report.grid_samples = grid;
            if grid == 0 {
                return Err(Error::Data("the trace has no PM samples".into()));
            }
            let end_ns = timings[timings.len() - 1].1;
            // factors from Nsight's aggregates over the whole grid (kept from an earlier run when present)
            let have_factors = !opts.recheck
                && !stored_subs.is_empty()
                && stored_subs.iter().any(|r| r.sub_index > 0 && r.derivation.is_some_and(|d| d.factor.is_finite()));
            if have_factors {
                let by_key: HashMap<(u32, u32), &MetricSubRow> = stored_subs.iter().map(|r| ((r.metric_index, r.sub_index), r)).collect();
                for m in &mut metrics {
                    for sr in &mut m.subs {
                        if let Some(old) = by_key.get(&(sr.metric_index, sr.sub_index)) {
                            sr.derivation = old.derivation;
                            sr.check_error = old.check_error;
                        }
                    }
                }
            } else {
                fit_factors(&mut ctx, &mut metrics, end_ns)?;
            }
            // this session's per-shader metrics under their reference index
            to_reference(&mut metrics, &reference, &remap0);
            let all_rows: Vec<MetricSubRow> = metrics.iter().flat_map(|m| m.subs.clone()).collect();
            store.set_metric_subs(trace, &all_rows)?;
            check()?;

            // ---- series plan ------------------------------------------------------------------------
            let mut series: HashMap<u32, SeriesRecord> = store.metric_series(trace)?.into_iter().map(|r| (r.metric_index, r)).collect();
            for m in &metrics {
                let rec = series.entry(m.index).or_insert_with(|| SeriesRecord::new(m.index));
                if m.zero && rec.state != SeriesState::Zero && rec.coverage.is_empty() {
                    rec.state = SeriesState::Zero;
                    *rec = store.set_metric_series(trace, rec)?;
                }
                if rec.state == SeriesState::Zero {
                    report.series_zero += 1;
                    continue;
                }
                if rec.coverage.is_empty() {
                    let (cov, max) = store.copy_samples_to_metric_values(trace, m.index, &rec.coverage, m.zero_no_data)?;
                    if !cov.is_empty() {
                        rec.coverage.merge(&cov);
                        rec.max_value = max_opt(rec.max_value, max);
                        rec.state = if rec.coverage.covers(0, grid) { SeriesState::Done } else { SeriesState::Partial };
                        *rec = store.set_metric_series(trace, rec)?;
                        report.series_reused += 1;
                    }
                }
            }
            let window = analysis_window(&meta, store, trace, &timings)?;
            let clocks: Vec<(ClockDomain, u32)> =
                ClockDomain::ALL.iter().filter_map(|d| metrics.iter().find(|m| m.name == d.metric_name()).map(|m| (*d, m.index))).collect();
            let clock_metrics: Vec<u32> = clocks.iter().map(|c| c.1).collect();
            let mut rank: HashMap<u32, usize> = HashMap::new();
            let metric_ids: Vec<u32> = metrics.iter().map(|m| m.index).collect();
            let rerank = |rank: &mut HashMap<u32, usize>, focus: &[u32]| {
                rank.clear();
                for (k, m) in clock_metrics.iter().chain(focus.iter()).enumerate() {
                    rank.entry(*m).or_insert(k);
                }
                for (k, m) in metric_ids.iter().enumerate() {
                    rank.entry(*m).or_insert(clock_metrics.len() + focus.len() + k);
                }
            };
            let mut focus: Vec<u32> = Vec::new();
            rerank(&mut rank, &focus);
            let to_fetch = |series: &HashMap<u32, SeriesRecord>| -> Vec<(u32, Coverage)> {
                metric_ids
                    .iter()
                    .filter_map(|m| series.get(m).filter(|r| r.state != SeriesState::Zero && r.state != SeriesState::Failed).map(|r| (*m, r.coverage.clone())))
                    .collect()
            };
            let mut full = control.is_full();
            {
                let mut q = lock(&shared.q);
                q.rank = rank.clone();
                if full {
                    for t in plan_tasks(&to_fetch(&series), grid, window, &HashSet::new()) {
                        q.push(t);
                    }
                }
            }
            shared.cv.notify_all();
            // worker 0 = this connection
            {
                let (tx, shared, cancel, path) = (tx.clone(), &shared, &cancel, meta.path.as_str());
                scope.spawn(move || worker(0, factory, path, cancel, shared, &tx, Some((mcp, tid, remap0))));
            }
            let zero_no_data: HashMap<u32, bool> = metrics.iter().map(|m| (m.index, m.zero_no_data)).collect();
            let name_of: HashMap<u32, String> = metrics.iter().map(|m| (m.index, m.name.clone())).collect();
            let mut queued: HashSet<(u32, u32, u32)> = HashSet::new(); // (metric, i0, i1) of urgent tasks in the queue
            let mut checks_planned = false;
            let mut pending_checks: Vec<(u32, u32, u32, u32)> = Vec::new(); // (metric, sub, i0, i1)
            let mut ready = 0usize;
            // RAM floor: workers alive (spawned, not gone or retired), retired ids and the last change
            let mut alive = n_workers;
            let mut retired_ids: Vec<usize> = Vec::new();
            let mut last_change = Instant::now();
            let mut last_poll = Instant::now();
            let mut retired_at: Option<Instant> = None;
            let mut idle_since = Instant::now();
            let mut last_report = Instant::now() - Duration::from_secs(1);
            let mut last_sent: Option<(&str, u64, u64, String)> = None;
            let total_planned = |series: &HashMap<u32, SeriesRecord>| -> u64 {
                series.values().filter(|r| r.state != SeriesState::Zero).map(|_| u64::from(grid)).sum()
            };
            let mut fails: HashMap<u32, u32> = HashMap::new();
            let mut window_done_at: Option<f64> = None;
            let mut idle_planned = false;
            // exact-value targets queued or in flight: (metric, sub, target key)
            let mut ex_queued: HashSet<(u32, u32, (u8, u64, u64))> = HashSet::new();
            // exact-value targets given up after MAX_ATTEMPTS: not planned again by this load (the UI asks again every
            // few seconds while a value is pending; retrying them would keep the load from ever going idle)
            let mut ex_failed: HashSet<(u32, u32, (u8, u64, u64))> = HashSet::new();
            // the newest exact request (planned again when a spot check ends) and the spot check in flight
            let mut last_exact: Option<ExactRequest> = None;
            let mut checks = SpotChecks::default();
            if let Some(req) = control.take_exact_now() {
                last_exact = Some(req);
            }
            if last_exact.is_some() || checks.wanted(store, trace)? {
                checks.plan(store, trace, &shared)?;
                if let Some(req) = &last_exact {
                    let n = queue_exact(store, trace, &shared, req, &mut ex_queued, &ex_failed, &checks.deferred)?;
                    log::info!("metrics load: trace {trace}: {n} exact values queued before the first request");
                }
            }
            let mut series_requested: HashSet<u32> = HashSet::new();
            loop {
                if cancel.load(Ordering::SeqCst) {
                    return Err(Error::Cancelled);
                }
                // wait for a result first, then take the app's requests before storing it: a new view drops the
                // queued work of the old one as early as possible
                let msg = match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(m) => Some(m),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Error::Data("every metric worker stopped".into())),
                };
                if let Some(Msg::Page { task, .. } | Msg::Failed { task, .. } | Msg::Values { task, .. }) = &msg {
                    shared.in_flight.fetch_sub(1, Ordering::SeqCst);
                    if task.level == Task::ACTIONS {
                        shared.exact_in_flight.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                // The idle exit counts from the last request that queued work (or the last result), not from the
                // last request: the UI repeats its requests (each pan or zoom, every few seconds while a value is
                // pending, on each progress event), and a request with nothing to fetch must not keep the load and
                // its ngfx-mcp workers (≈ 4-5 GiB each) alive.
                // the newest view's buckets
                if let (Some(g), Some(req)) = (shared.grid.get(), control.take_buckets()) {
                    if queue_view_buckets(store, trace, &shared, g, &req, &series, &timings, &mut bqueued, &bfailed, false)? > 0 {
                        idle_since = Instant::now();
                    }
                }
                // requests, focus, full, pass columns, pinned series
                if let Some(ControlUpdate { requests: reqs, focus: new_focus, full: now_full, exact, series: want_series }) = control.take() {
                    let mut queued_work = false;
                    if let Some(req) = exact {
                        if !checks.planned {
                            checks.plan(store, trace, &shared)?;
                        }
                        let t = Instant::now();
                        let n = queue_exact(store, trace, &shared, &req, &mut ex_queued, &ex_failed, &checks.deferred)?;
                        log::debug!("metrics load: trace {trace}: exact request planned in {:.1} ms: {n} values to fetch", t.elapsed().as_secs_f64() * 1e3);
                        queued_work |= n > 0;
                        last_exact = Some(req);
                    }
                    let mut q = lock(&shared.q);
                    for m in want_series {
                        if full || !series_requested.insert(m) {
                            continue;
                        }
                        if let Some(rec) = series.get(&m).filter(|r| !matches!(r.state, SeriesState::Zero | SeriesState::Done | SeriesState::Failed)) {
                            let one: HashSet<u32> = [m].into_iter().collect();
                            for t in plan_tasks(&[(m, rec.coverage.clone())], grid, (0, 0), &one) {
                                q.push(t);
                                queued_work = true;
                            }
                        }
                    }
                    if let Some(fcs) = new_focus {
                        focus = fcs;
                        rerank(&mut rank, &focus);
                        q.rerank(rank.clone());
                        // focus metrics' rest moves up
                        let all: Vec<Task> = std::iter::from_fn(|| q.pop()).collect();
                        let fset: HashSet<u32> = focus.iter().copied().collect();
                        for mut t in all {
                            if t.priority == Priority::Rest && fset.contains(&t.metric) {
                                t.priority = Priority::Focus;
                            } else if t.priority == Priority::Focus && !fset.contains(&t.metric) {
                                t.priority = Priority::Rest;
                            }
                            q.push(t);
                        }
                    }
                    if now_full && !full {
                        full = true;
                        let fset: HashSet<u32> = focus.iter().copied().collect();
                        for t in plan_tasks(&to_fetch(&series), grid, window, &fset) {
                            q.push(t);
                        }
                    }
                    // the newest view wins: on-demand pages still queued for spans the view has left (e.g. the
                    // whole trace before a zoom-in) are dropped. The UI asks again for what is still missing on
                    // screen, and a full load keeps its own planned pages of them.
                    let span = |t0: f64, t1: f64| (timings.partition_point(|&(_, e)| e <= t0) as u32, timings.partition_point(|&(s0, _)| s0 < t1) as u32);
                    if let Some((lo, hi)) = reqs.iter().map(|(_, t0, t1)| span(*t0, *t1)).reduce(|x, y| (x.0.min(y.0), x.1.max(y.1))) {
                        let stale: Vec<_> = q.tasks.iter().filter(|k| k.0 == Priority::Urgent && (k.5 <= lo || k.2 >= hi)).copied().collect();
                        for k in stale {
                            q.tasks.remove(&k);
                            queued.remove(&(k.4, k.2, k.5));
                        }
                    }
                    for (ms, t0, t1) in reqs {
                        let (a, b) = span(t0, t1);
                        // with the clocks' samples of the span: sub-metrics derived with cycles need them
                        let mut ms = ms;
                        let extra: Vec<u32> = clock_metrics.iter().copied().filter(|c| !ms.contains(c)).collect();
                        ms.extend(extra);
                        for m in ms {
                            let Some(rec) = series.get(&m) else { continue };
                            if rec.state == SeriesState::Zero {
                                continue;
                            }
                            for (x0, x1) in rec.coverage.gaps(a, b) {
                                let mut s0 = x0;
                                while s0 < x1 {
                                    let e0 = (s0 + PAGE_SAMPLES).min(x1);
                                    if queued.insert((m, s0, e0)) {
                                        q.push(Task { priority: Priority::Urgent, metric: m, sub: 0, i0: s0, i1: e0, attempt: 0, level: Task::SAMPLES });
                                        queued_work = true;
                                    }
                                    s0 = e0;
                                }
                            }
                        }
                    }
                    drop(q);
                    shared.cv.notify_all();
                    if queued_work {
                        idle_since = Instant::now();
                    }
                }
                match msg {
                    Some(Msg::Values { task, rows }) => {
                        idle_since = Instant::now();
                        if store.trace_complete(trace)?.is_none() {
                            return Err(Error::Data(format!("trace {trace} was deleted during the metric load")));
                        }
                        let zn = zero_no_data.get(&task.metric).copied().unwrap_or(false);
                        if task.is_buckets() {
                            bqueued.remove(&(task.metric, task.sub, task.level, task.i0));
                            store.store_metric_buckets(trace, task.metric, task.sub, task.level, (task.i0, task.i1), &rows)?;
                            report.buckets_fetched += bucket_units(&task);
                            if report.first_bucket_ms.is_none() {
                                report.first_bucket_ms = Some(t_start.elapsed().as_secs_f64() * 1e3);
                            }
                        } else {
                            // a ratio's 0 is Nsight's 0/0: no value, as the analysis stores it
                            let targets: Vec<ExactTarget> = {
                                let t = lock(&shared.targets);
                                rows.iter().filter_map(|(i, _)| t.get(*i as usize).copied()).collect()
                            };
                            let mut acts: Vec<(u32, Option<f64>)> = Vec::new();
                            let mut ranges: Vec<(f64, f64, Option<f64>)> = Vec::new();
                            for ((_, v), t) in rows.iter().zip(&targets) {
                                ex_queued.remove(&(task.metric, task.sub, t.key()));
                                let v = v.filter(|x| !(zn && *x == 0.0));
                                match t {
                                    ExactTarget::Action(a) => acts.push((a.id, v)),
                                    ExactTarget::Range(a, b) => ranges.push((*a, *b, v)),
                                }
                            }
                            if !acts.is_empty() {
                                store.insert_action_values(trace, model::MetricKey { metric_index: task.metric, sub_index: task.sub }, &acts, true)?;
                            }
                            if !ranges.is_empty() {
                                store.store_metric_range_values(trace, task.metric, task.sub, &ranges)?;
                            }
                            report.action_values_fetched += rows.len() as u64;
                            if task.priority == Priority::ExactCheck && checks.receive(store, trace, task.metric, &acts)? {
                                // every pair compared: the stall metrics that passed are computed from samples now
                                report.exact_checks = checks.done;
                                report.exact_checks_failed = checks.failed;
                                if let Some(req) = &last_exact {
                                    queue_exact(store, trace, &shared, req, &mut ex_queued, &ex_failed, &checks.deferred)?;
                                }
                            }
                        }
                    }
                    Some(Msg::Ready) => ready += 1,
                    Some(Msg::Gone { worker, error }) => {
                        alive = alive.saturating_sub(1);
                        log::warn!("metrics load: trace {trace}: worker {worker} could not start: {error}");
                        if alive == 0 {
                            return Err(Error::Data(format!("no metric worker could open the trace: {error}")));
                        }
                    }
                    Some(Msg::Retired { worker }) => {
                        alive = alive.saturating_sub(1);
                        ready = ready.saturating_sub(1);
                        retired_ids.push(worker);
                        log::info!("metrics load: trace {trace}: worker {worker} retired (available RAM under the floor), {alive} left");
                    }
                    Some(Msg::Page { task, rows, total }) => {
                        idle_since = Instant::now();
                        queued.remove(&(task.metric, task.i0, task.i1));
                        report.pages += 1;
                        report.samples_fetched += rows.len() as u64;
                        if task.sub != 0 {
                            // a derivation check
                            if let Some(idx) = pending_checks.iter().position(|c| c.0 == task.metric && c.1 == task.sub && c.2 == task.i0) {
                                pending_checks.swap_remove(idx);
                            }
                            report.checks += 1;
                            if !evaluate_check(store, trace, &mut metrics, &timings, task, &rows, &clocks)? {
                                report.checks_failed += 1;
                            }
                            if pending_checks.is_empty() {
                                let all_rows: Vec<MetricSubRow> = metrics.iter().flat_map(|m| m.subs.clone()).collect();
                                store.set_metric_subs(trace, &all_rows)?;
                            }
                        } else if let Some(rec) = series.get_mut(&task.metric) {
                            let zn = zero_no_data.get(&task.metric).copied().unwrap_or(false);
                            let mut out: Vec<(u32, Option<f32>)> = Vec::with_capacity(rows.len());
                            let mut max = rec.max_value;
                            for &(i, v) in &rows {
                                if rec.coverage.contains(i) {
                                    continue;
                                }
                                let v = stored_value(v, zn);
                                if let Some(x) = v {
                                    max = Some(max.map_or(f64::from(x), |m: f64| m.max(f64::from(x))));
                                }
                                out.push((i, v));
                            }
                            rec.max_value = max;
                            rec.coverage.insert(task.i0, task.i1);
                            // a series shorter than the grid ends early: nothing beyond its end
                            if let Some(t) = total.and_then(|t| u32::try_from(t).ok()).filter(|&t| t < grid) {
                                rec.coverage.insert(t, grid);
                            }
                            rec.state = if rec.coverage.covers(0, grid) { SeriesState::Done } else { SeriesState::Partial };
                            if store.trace_complete(trace)?.is_none() {
                                return Err(Error::Data(format!("trace {trace} was deleted during the metric load")));
                            }
                            // merged with what the store holds (the analysis job may have stored part of it meanwhile)
                            *rec = store.store_metric_page(trace, rec, &out)?;
                        }
                    }
                    Some(Msg::Failed { task, error, fatal }) if !task.is_samples() => {
                        report.fetch_errors += 1;
                        let what = if task.is_buckets() { "buckets" } else { "actions" };
                        log::warn!("metrics load: trace {trace}: {} sub {} {what} [{}, {}): {error}", name_of.get(&task.metric).map_or("?", |s| s), task.sub, task.i0, task.i1);
                        if fatal {
                            return Err(Error::Data(error));
                        }
                        if task.attempt + 1 < MAX_ATTEMPTS {
                            lock(&shared.q).push(Task { priority: Priority::Retry, attempt: task.attempt + 1, ..task });
                            shared.cv.notify_all();
                        } else if task.is_buckets() {
                            bqueued.remove(&(task.metric, task.sub, task.level, task.i0));
                            bfailed.insert((task.metric, task.sub, task.level, task.i0));
                        } else {
                            let t = lock(&shared.targets);
                            for x in t.get(task.i0 as usize..task.i1 as usize).unwrap_or(&[]) {
                                ex_queued.remove(&(task.metric, task.sub, x.key()));
                                ex_failed.insert((task.metric, task.sub, x.key()));
                            }
                            if task.priority == Priority::ExactCheck || checks.pending_metric(task.metric) {
                                drop(t);
                                checks.give_up(task.metric);
                            }
                        }
                    }
                    Some(Msg::Failed { task, error, fatal }) => {
                        report.fetch_errors += 1;
                        queued.remove(&(task.metric, task.i0, task.i1));
                        log::warn!("metrics load: trace {trace}: {} [{}, {}) sub {}: {error}", name_of.get(&task.metric).map_or("?", |s| s), task.i0, task.i1, task.sub);
                        if fatal {
                            return Err(Error::Data(error));
                        }
                        if task.sub != 0 {
                            pending_checks.retain(|c| !(c.0 == task.metric && c.1 == task.sub && c.2 == task.i0));
                            report.checks_failed += 1;
                        } else if task.attempt + 1 < MAX_ATTEMPTS {
                            lock(&shared.q).push(Task { priority: Priority::Retry, attempt: task.attempt + 1, ..task });
                            shared.cv.notify_all();
                        } else {
                            let n = fails.entry(task.metric).or_default();
                            *n += 1;
                            if let Some(rec) = series.get_mut(&task.metric) {
                                rec.errors += 1;
                                rec.state = SeriesState::Failed;
                                *rec = store.set_metric_series(trace, rec)?;
                            }
                        }
                    }
                    None => {}
                }
                // RAM floor: retire a worker when the available RAM is low, add one back when the room returns
                if let Some(probe) = opts.ram.as_ref().filter(|_| last_poll.elapsed() >= opts.ram_poll) {
                    last_poll = Instant::now();
                    let free = (probe.0)();
                    if let Some(f) = free {
                        report.min_free_ram = Some(report.min_free_ram.map_or(f, |m| m.min(f)));
                    }
                    let allowed = shared.allowed.load(Ordering::SeqCst);
                    let since = last_change.elapsed();
                    match model::adjust_workers(allowed.min(alive.max(1)), n_workers, free) {
                        -1 if since >= opts.ram_change_interval && allowed > 1 => {
                            shared.allowed.store(allowed - 1, Ordering::SeqCst);
                            shared.cv.notify_all();
                            last_change = Instant::now();
                            retired_at = Some(Instant::now());
                            report.workers_retired += 1;
                            log::warn!(
                                "metrics load: trace {trace}: available RAM {:.1} GiB under the {} GiB floor: retiring a worker ({} -> {})",
                                free.unwrap_or(0) as f64 / (1u64 << 30) as f64,
                                model::WORKER_RAM_FLOOR_BYTES >> 30,
                                allowed,
                                allowed - 1
                            );
                        }
                        1 if retired_at.is_some_and(|t| t.elapsed() >= opts.ram_readd_after)
                            && since >= opts.ram_change_interval
                            && !retired_ids.is_empty() =>
                        {
                            // bring back the lowest retired id
                            retired_ids.sort_unstable();
                            let id = retired_ids.remove(0);
                            shared.allowed.store((allowed + 1).max(id + 1), Ordering::SeqCst);
                            last_change = Instant::now();
                            alive += 1;
                            report.workers_readded += 1;
                            log::info!("metrics load: trace {trace}: RAM available again, worker {id} back ({alive} workers)");
                            let (tx, shared, cancel, path) = (tx.clone(), &shared, &cancel, meta.path.as_str());
                            scope.spawn(move || worker(id, factory, path, cancel, shared, &tx, None));
                        }
                        _ => {}
                    }
                }
                // the window is stored once no window task is left: plan the derivation checks
                let (empty, has_window, only_idle_left) = {
                    let q = lock(&shared.q);
                    // no exact task queued or in flight: nothing addresses the target list, free it (under the queue
                    // lock, which workers hold when they pop a task and count it in `exact_in_flight`)
                    let mut targets = lock(&shared.targets);
                    if !targets.is_empty() && shared.exact_in_flight.load(Ordering::SeqCst) == 0 && !q.tasks.iter().any(|t| t.7 == Task::ACTIONS) {
                        *targets = Vec::new();
                    }
                    drop(targets);
                    (q.tasks.is_empty(), q.tasks.iter().any(|t| matches!(t.0, Priority::Urgent | Priority::Window)), q.tasks.iter().all(|t| t.0 >= Priority::IdleCoarse))
                };
                let busy = shared.in_flight.load(Ordering::SeqCst) > 0;
                // nothing asked for is left: the other views' buckets (a load that is not full)
                if !full && !idle_planned && only_idle_left && !busy {
                    idle_planned = true;
                    if let Some(g) = shared.grid.get() {
                        let lanes: Vec<model::LaneSpec> = store.metric_views(trace)?.iter().flat_map(|v| v.groups.iter().flat_map(|gr| gr.lanes.iter().map(|l| l.lane))).collect();
                        let req = BucketRequest { lanes, t0: 0.0, t1: g.end_ns, want: model::TARGET_VIEW_BUCKETS };
                        let n = queue_view_buckets(store, trace, &shared, g, &req, &series, &timings, &mut bqueued, &bfailed, true)?;
                        log::info!("metrics load: trace {trace}: idle: {n} bucket tasks for the other views");
                    }
                }
                if full && !checks_planned && !has_window {
                    let window_complete = metrics.iter().all(|m| series.get(&m.index).is_none_or(|r| r.state == SeriesState::Zero || r.state == SeriesState::Failed || r.coverage.covers(window.0, window.1)));
                    if window_complete {
                        checks_planned = true;
                        window_done_at = Some(t_start.elapsed().as_secs_f64() * 1e3);
                        let plan = plan_checks(store, trace, &metrics, &series, window)?;
                        let mut q = lock(&shared.q);
                        for (m, sub, a, b) in plan {
                            pending_checks.push((m, sub, a, b));
                            q.push(Task { priority: Priority::Check, metric: m, sub, i0: a, i1: b, attempt: 0, level: Task::SAMPLES });
                        }
                        drop(q);
                        shared.cv.notify_all();
                    }
                }
                // progress
                if last_report.elapsed() >= Duration::from_millis(250) {
                    last_report = Instant::now();
                    let stored: u64 = series.values().filter(|r| r.state != SeriesState::Zero).map(|r| r.coverage.len()).sum();
                    let total = total_planned(&series);
                    let done_series = series.values().filter(|r| matches!(r.state, SeriesState::Done | SeriesState::Zero)).count();
                    let phase = if has_window || !checks_planned && full {
                        "window"
                    } else if !pending_checks.is_empty() {
                        "checks"
                    } else {
                        "series"
                    };
                    let phase = if !full { "window" } else { phase };
                    let workers_txt = format!("{} of {n_workers} workers", ready.max(1).min(alive.max(1)));
                    let now = if full {
                        (phase, stored.min(total), total, format!("{done_series}/{} metrics · {workers_txt}", series.len()))
                    } else {
                        // on demand: the requested work (buckets, windows, pass values) done out of done + queued
                        let queued_units: u64 = lock(&shared.q).tasks.iter().map(|k| u64::from(k.5.saturating_sub(k.2))).sum();
                        let done_units = report.buckets_fetched + report.samples_fetched + report.action_values_fetched;
                        (
                            phase,
                            done_units,
                            done_units + queued_units,
                            format!("{} buckets · {} samples · {} Nsight values · {workers_txt}", report.buckets_fetched, report.samples_fetched, report.action_values_fetched),
                        )
                    };
                    // only what changed: the UI refreshes its views and asks again for what is pending on each event,
                    // so an idle load repeating the same progress would keep it busy (and, before the idle rule
                    // counted queued work only, alive). 250 ms is above the job reporter's throttle, so the last
                    // state sent is the last one shown.
                    if last_sent.as_ref() != Some(&now) {
                        progress(now.0, now.1, now.2, &now.3);
                        last_sent = Some(now);
                    }
                }
                // done?
                if empty && !busy {
                    if full && checks_planned && pending_checks.is_empty() {
                        break;
                    }
                    if full && metrics.is_empty() {
                        break;
                    }
                    if !full && idle_since.elapsed() >= opts.idle_exit {
                        break;
                    }
                }
            }
            report.window_ms = window_done_at;
            report.series_done = series.values().filter(|r| matches!(r.state, SeriesState::Done | SeriesState::Zero)).count();
            report.series_failed = series.values().filter(|r| r.state == SeriesState::Failed).count();
            report.derived_subs = metrics.iter().flat_map(|m| &m.subs).filter(|s| s.sub_index > 0 && s.derivation.is_some()).count();
            report.underived_subs = metrics.iter().flat_map(|m| &m.subs).filter(|s| s.sub_index > 0 && s.derivation.is_none()).count();
            report.complete = full && report.series_done + report.series_failed == series.len();
            Ok(report.clone())
        })();
        close(&shared);
        drop(tx);
        r
    })
    .map(|mut r| {
        r.total_ms = t_start.elapsed().as_secs_f64() * 1e3;
        r
    })
}

/// The store's per-shader metrics, reference index → name: the stored catalog's when it has them (the indices the
/// stored series use), else this session's (unique names only).
fn shader_reference(stored: &[MetricSubRow], session: &[Metric]) -> HashMap<u32, String> {
    let from_store: HashMap<u32, String> =
        stored.iter().filter(|r| r.sub_index == 0 && crate::buckets::is_per_shader(&r.full_id)).map(|r| (r.metric_index, r.metric_name.clone())).collect();
    if !from_store.is_empty() {
        return from_store;
    }
    let mut count: HashMap<&str, usize> = HashMap::new();
    let per_shader: Vec<&Metric> = session.iter().filter(|m| m.subs.first().is_some_and(|x| crate::buckets::is_per_shader(&x.full_id))).collect();
    for m in &per_shader {
        *count.entry(m.name.as_str()).or_default() += 1;
    }
    per_shader.iter().filter(|m| count.get(m.name.as_str()) == Some(&1)).map(|m| (m.index, m.name.clone())).collect()
}

/// Put this session's per-shader metrics under their reference index (`remap`: reference → session index); a
/// per-shader metric the reference does not know is left out of this load.
fn to_reference(metrics: &mut Vec<Metric>, reference: &HashMap<u32, String>, remap: &HashMap<u32, u32>) {
    if reference.is_empty() {
        return;
    }
    let back: HashMap<u32, u32> = remap.iter().map(|(r, s)| (*s, *r)).collect();
    metrics.retain_mut(|m| {
        if !m.subs.first().is_some_and(|x| crate::buckets::is_per_shader(&x.full_id)) {
            return true;
        }
        match back.get(&m.index) {
            Some(&r) => {
                m.index = r;
                if let Some(n) = reference.get(&r) {
                    m.name = n.clone();
                }
                for sr in &mut m.subs {
                    sr.metric_index = r;
                    sr.metric_name = m.name.clone();
                }
                true
            }
            None => {
                log::warn!("metrics load: per-shader metric {} ({}) has no stored counterpart; not loaded", m.index, m.name);
                false
            }
        }
    });
    metrics.sort_by_key(|m| m.index);
}

/// The bucket runs a view still needs given what is stored: lanes whose samples cover the span, or known zero, are
/// skipped (the samples serve them), and stored buckets are not fetched again.
fn view_bucket_plan(
    store: &store::Store,
    trace: TraceId,
    grid: &BucketGrid,
    req: &BucketRequest,
    series: &HashMap<u32, SeriesRecord>,
    timings: &[(f64, f64)],
) -> Result<Vec<BucketPlan>> {
    let stored: HashMap<(u32, u32, u8), Coverage> =
        store.metric_bucket_series(trace)?.into_iter().map(|b| ((b.metric_index, b.sub_index, b.level), b.coverage)).collect();
    let have = |m: u32, sub: u32, l: u8| stored.get(&(m, sub, l)).cloned().unwrap_or_default();
    let span = if timings.is_empty() {
        None
    } else {
        Some((timings.partition_point(|&(_, e)| e <= req.t0) as u32, timings.partition_point(|&(s0, _)| s0 < req.t1) as u32))
    };
    // a sub-metric other than 0 is served by the samples only when it derives from them without another series (a
    // clock's cycles may not be stored): else it gets its own buckets
    let subs = store.metric_subs(trace)?;
    let from_samples = |l: &model::LaneSpec| {
        l.sub_index == 0
            || subs.iter().any(|r| r.metric_index == l.metric_index && r.sub_index == l.sub_index && r.derivation.is_some_and(|d| !d.needs_cycles()))
    };
    let skip = |l: &model::LaneSpec| match series.get(&l.metric_index) {
        Some(r) if r.state == SeriesState::Zero => true,
        Some(r) if r.state == SeriesState::Done => from_samples(l),
        Some(r) => from_samples(l) && span.is_some_and(|(a, b)| b > a && r.coverage.covers(a, b)),
        None => false,
    };
    Ok(crate::buckets::plan_view_buckets(grid, req, &have, &skip))
}

/// Whether a window request has anything to fetch (no load running): a requested series, or a clock series (the
/// cycle-derived sub-metrics need it), not stored over the span. False when the stored samples already serve it, so
/// the app starts no ngfx-mcp worker for it.
pub fn window_pending(store: &store::Store, trace: TraceId, metrics: &[u32], t0: f64, t1: f64) -> Result<bool> {
    let timings = store.metric_timings(trace)?;
    if timings.is_empty() {
        return Ok(true);
    }
    let (a, b) = (timings.partition_point(|&(_, e)| e <= t0) as u32, timings.partition_point(|&(s0, _)| s0 < t1) as u32);
    let series: HashMap<u32, SeriesRecord> = store.metric_series(trace)?.into_iter().map(|r| (r.metric_index, r)).collect();
    let subs = store.metric_subs(trace)?;
    let clocks = ClockDomain::ALL.iter().filter_map(|d| subs.iter().find(|r| r.sub_index == 0 && r.metric_name == d.metric_name()).map(|r| r.metric_index));
    Ok(metrics.iter().copied().chain(clocks).any(|m| match series.get(&m) {
        Some(r) => r.state != SeriesState::Zero && !r.coverage.gaps(a, b).is_empty(),
        None => subs.iter().any(|r| r.metric_index == m),
    }))
}

/// Whether an exact request has anything to fetch: an action of its passes or one of its ranges without an exact
/// value (stored, or computable from samples for a checked stall metric). False when the store already serves it, so
/// the app starts no ngfx-mcp worker for it.
pub fn exact_pending(store: &store::Store, trace: TraceId, req: &ExactRequest) -> Result<bool> {
    let frames = req.frames();
    let window = req.window();
    for g in &req.groups {
        for l in g.lanes.iter().filter(|l| !model::is_mem_lane(l.metric_index)) {
            if !g.passes.is_empty() && !store.exact_missing_actions_in(trace, *l, frames, window, &g.passes)?.is_empty() {
                return Ok(true);
            }
            if !g.ranges.is_empty() && !store.exact_missing_ranges(trace, l.metric_index, l.sub_index, &g.ranges)?.is_empty() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Whether a bucket request has anything to fetch (no load runs for the trace): false when the stored buckets and
/// samples already serve every lane of the view, so the app starts no ngfx-mcp worker for it. True until the
/// trace's bucket grid is set (the first load sets it).
pub fn view_buckets_pending(store: &store::Store, trace: TraceId, req: &BucketRequest) -> Result<bool> {
    let Some(grid) = store.metric_bucket_grid(trace)? else { return Ok(true) };
    let series: HashMap<u32, SeriesRecord> = store.metric_series(trace)?.into_iter().map(|r| (r.metric_index, r)).collect();
    let timings = store.metric_timings(trace)?;
    Ok(!view_bucket_plan(store, trace, &grid, req, &series, &timings)?.is_empty())
}

/// Queue a view's bucket runs (`crate::buckets::plan_view_buckets`): lanes whose samples cover the span, or known
/// zero, are skipped (the samples serve them). A view request (`idle` false) first drops the queued buckets of the
/// previous view (the newest view wins); the idle plan (the other views) goes at the idle priorities. Runs in
/// `failed` (given up by this load) are not queued again. Returns the tasks queued.
#[allow(clippy::too_many_arguments)]
fn queue_view_buckets(
    store: &store::Store,
    trace: TraceId,
    shared: &Shared,
    grid: &BucketGrid,
    req: &BucketRequest,
    series: &HashMap<u32, SeriesRecord>,
    timings: &[(f64, f64)],
    bqueued: &mut HashSet<(u32, u32, u8, u32)>,
    failed: &HashSet<(u32, u32, u8, u32)>,
    idle: bool,
) -> Result<usize> {
    let plan = view_bucket_plan(store, trace, grid, req, series, timings)?;
    let mut q = lock(&shared.q);
    if !idle {
        let stale: Vec<QKey> = q.tasks.iter().filter(|k| matches!(k.0, Priority::BucketsCoarse | Priority::BucketsFine)).copied().collect();
        for k in stale {
            q.tasks.remove(&k);
            bqueued.remove(&(k.4, k.3, k.7, k.2));
        }
    }
    let mut n = 0;
    for p in plan {
        let key = (p.metric, p.sub, p.level, p.b0);
        if failed.contains(&key) || !bqueued.insert(key) {
            continue;
        }
        q.brank.insert((p.metric, p.sub), p.rank);
        let priority = match (p.pass, idle) {
            (BucketPass::Coarse, false) => Priority::BucketsCoarse,
            (BucketPass::Fine, false) => Priority::BucketsFine,
            (BucketPass::Coarse, true) => Priority::IdleCoarse,
            (BucketPass::Fine, true) => Priority::IdleFine,
        };
        q.push(Task { priority, metric: p.metric, sub: p.sub, i0: p.b0, i1: p.b1, attempt: 0, level: p.level });
        n += 1;
    }
    drop(q);
    shared.cv.notify_all();
    Ok(n)
}

/// Plan an exact request (`model::ExactRequest`): drop the queued exact work of the previous request (the newest
/// request wins: a selection change deprioritises the old selection), then queue what is still pending, in request
/// order: per block, the passes in order with every lane of a pass before the next pass (a table row fills at once),
/// then the block's time ranges. Lanes whose stall metric awaits its spot check (`deferred`) are planned again once
/// it ends; targets in `failed` (given up by this load) are not planned again. Returns the targets queued.
fn queue_exact(
    store: &store::Store,
    trace: TraceId,
    shared: &Shared,
    req: &ExactRequest,
    queued: &mut HashSet<(u32, u32, (u8, u64, u64))>,
    failed: &HashSet<(u32, u32, (u8, u64, u64))>,
    deferred: &HashSet<u32>,
) -> Result<usize> {
    {
        let mut q = lock(&shared.q);
        let stale: Vec<QKey> = q.tasks.iter().filter(|k| k.7 == Task::ACTIONS && k.0.is_exact_request()).copied().collect();
        let t = lock(&shared.targets);
        for k in stale {
            q.tasks.remove(&k);
            for x in t.get(k.2 as usize..k.5 as usize).unwrap_or(&[]) {
                queued.remove(&(k.4, k.3, x.key()));
            }
        }
    }
    let frames = req.frames();
    let window = req.window();
    let mut n = 0;
    let mut planned: Vec<(Priority, u32, u32, Vec<ExactTarget>)> = Vec::new();
    for g in &req.groups {
        let priority = Priority::of_exact_tier(g.tier);
        let mut seen: HashSet<(u32, u32)> = HashSet::new();
        let lanes: Vec<model::LaneSpec> = g
            .lanes
            .iter()
            .filter(|l| !model::is_mem_lane(l.metric_index) && !(l.sub_index == 0 && deferred.contains(&l.metric_index)) && seen.insert((l.metric_index, l.sub_index)))
            .copied()
            .collect();
        if lanes.is_empty() {
            continue;
        }
        if !g.passes.is_empty() {
            // per lane, the missing actions of the block's passes; then row-major (pass, lane)
            let mut per: HashMap<(u32, u32, u32), Vec<ActionRef>> = HashMap::new();
            for l in &lanes {
                for (pass, a) in store.exact_missing_actions_in(trace, *l, frames, window, &g.passes)? {
                    per.entry((pass, l.metric_index, l.sub_index)).or_default().push(a);
                }
            }
            for pass in &g.passes {
                for l in &lanes {
                    let Some(acts) = per.remove(&(*pass, l.metric_index, l.sub_index)) else { continue };
                    let t: Vec<ExactTarget> = acts
                        .into_iter()
                        .map(ExactTarget::Action)
                        .filter(|t| {
                            let k = (l.metric_index, l.sub_index, t.key());
                            !failed.contains(&k) && queued.insert(k)
                        })
                        .collect();
                    if !t.is_empty() {
                        planned.push((priority, l.metric_index, l.sub_index, t));
                    }
                }
            }
        }
        if !g.ranges.is_empty() {
            for l in &lanes {
                let t: Vec<ExactTarget> = store
                    .exact_missing_ranges(trace, l.metric_index, l.sub_index, &g.ranges)?
                    .into_iter()
                    .map(|(a, b)| ExactTarget::Range(a, b))
                    .filter(|t| {
                        let k = (l.metric_index, l.sub_index, t.key());
                        !failed.contains(&k) && queued.insert(k)
                    })
                    .collect();
                if !t.is_empty() {
                    planned.push((priority, l.metric_index, l.sub_index, t));
                }
            }
        }
    }
    let mut q = lock(&shared.q);
    let mut list = lock(&shared.targets);
    for (priority, metric, sub, t) in planned {
        let i0 = list.len() as u32;
        n += t.len();
        list.extend(t);
        let i1 = list.len() as u32;
        let mut a = i0;
        while a < i1 {
            let e = (a + crate::buckets::ACTION_TASK_ACTIONS).min(i1);
            q.push(Task { priority, metric, sub, i0: a, i1: e, attempt: 0, level: Task::ACTIONS });
            a = e;
        }
    }
    drop(list);
    drop(q);
    shared.cv.notify_all();
    Ok(n)
}

/// The per-trace spot check of the stall metrics computed from samples (docs/ALL_METRICS.md "Nsight-exact values"):
/// for each candidate (`Store::local_exact_candidates`) with stored samples and no check yet, Nsight's value over
/// `model::EXACT_CHECK_ACTIONS` actions whose samples are stored, compared with the time-weighted sample mean. A
/// metric that matches is computed from samples on this trace; one that does not stays on Nsight values, with a
/// trace warning.
#[derive(Default)]
struct SpotChecks {
    planned: bool,
    /// Metrics being checked (their lanes are planned once the check ends): metric → (action → span).
    pending: HashMap<u32, HashMap<u32, (f64, f64)>>,
    /// Results so far per metric: (pairs, max relative error, all matched).
    results: HashMap<u32, (u32, f64, bool)>,
    deferred: HashSet<u32>,
    done: usize,
    failed: usize,
}

impl SpotChecks {
    /// A candidate with stored samples has no check yet.
    fn wanted(&self, store: &store::Store, trace: TraceId) -> Result<bool> {
        let have: HashSet<u32> = store.exact_checks(trace)?.into_iter().map(|c| c.metric_index).collect();
        let series: HashMap<u32, SeriesRecord> = store.metric_series(trace)?.into_iter().map(|r| (r.metric_index, r)).collect();
        Ok(store.local_exact_candidates(trace)?.iter().any(|m| !have.contains(m) && series.get(m).is_some_and(|r| r.state != SeriesState::Zero && !r.coverage.is_empty())))
    }

    /// Queue the checks of the candidates that need one (at `Priority::ExactCheck`).
    fn plan(&mut self, store: &store::Store, trace: TraceId, shared: &Shared) -> Result<()> {
        self.planned = true;
        let have: HashSet<u32> = store.exact_checks(trace)?.into_iter().map(|c| c.metric_index).collect();
        let series: HashMap<u32, SeriesRecord> = store.metric_series(trace)?.into_iter().map(|r| (r.metric_index, r)).collect();
        let todo: Vec<u32> = store
            .local_exact_candidates(trace)?
            .into_iter()
            .filter(|m| !have.contains(m) && series.get(m).is_some_and(|r| r.state != SeriesState::Zero && !r.coverage.is_empty()))
            .collect();
        if todo.is_empty() {
            return Ok(());
        }
        let picks = store.exact_check_actions(trace, &todo, model::EXACT_CHECK_ACTIONS)?;
        let mut q = lock(&shared.q);
        let mut list = lock(&shared.targets);
        for m in todo {
            let acts: Vec<&(u32, ActionRef, f64, f64)> = picks.iter().filter(|p| p.0 == m).collect();
            if acts.is_empty() {
                continue; // no action with all its samples stored yet: checked by a later load
            }
            self.deferred.insert(m);
            self.pending.insert(m, acts.iter().map(|p| (p.1.id, (p.2, p.3))).collect());
            let i0 = list.len() as u32;
            list.extend(acts.iter().map(|p| ExactTarget::Action(p.1)));
            q.push(Task { priority: Priority::ExactCheck, metric: m, sub: 0, i0, i1: list.len() as u32, attempt: 0, level: Task::ACTIONS });
        }
        drop(list);
        drop(q);
        shared.cv.notify_all();
        Ok(())
    }

    fn pending_metric(&self, m: u32) -> bool {
        self.pending.contains_key(&m)
    }

    /// A check task could not run: the metric stays on Nsight values for this load (no check stored).
    fn give_up(&mut self, m: u32) {
        self.pending.remove(&m);
        self.deferred.remove(&m);
    }

    /// Nsight's values of a check task arrived: compare them with the sample means and store the check of every
    /// metric whose pairs are all in. True when the last pending check ended.
    fn receive(&mut self, store: &mut store::Store, trace: TraceId, metric: u32, rows: &[(u32, Option<f64>)]) -> Result<bool> {
        let Some(spans) = self.pending.get(&metric) else { return Ok(false) };
        let pairs: Vec<(u32, f64, f64)> = rows.iter().filter_map(|(a, _)| spans.get(a).map(|s| (*a, s.0, s.1))).collect();
        let means = store.exact_sample_means(trace, metric, &pairs)?;
        let e = self.results.entry(metric).or_insert((0, 0.0, true));
        for (a, v) in rows {
            let Some(nsight) = v else { continue };
            let Some(local) = means.get(a) else { continue };
            e.0 += 1;
            let rel = (local - nsight).abs() / nsight.abs().max(local.abs()).max(1e-30);
            e.1 = e.1.max(if (local - nsight).abs() <= model::LOCAL_EXACT_ABS_TOLERANCE { 0.0 } else { rel });
            e.2 &= model::local_matches(*local, *nsight);
        }
        let (pairs, max_rel, ok) = *e;
        self.pending.remove(&metric);
        self.deferred.remove(&metric);
        self.done += 1;
        let ok = ok && pairs > 0;
        if !ok {
            self.failed += 1;
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        store.set_exact_check(trace, &ExactCheck { metric_index: metric, pairs, max_rel_err: max_rel, ok, checked_ms: now })?;
        if !ok && pairs > 0 {
            let name = store.metric_subs(trace)?.into_iter().find(|r| r.metric_index == metric && r.sub_index == 0).map_or(format!("metric {metric}"), |r| r.metric_name);
            log::warn!("metrics load: trace {trace}: {name}: sample mean differs from Nsight's value (max rel. error {max_rel:.3e} over {pairs} actions): Nsight values used");
            let mut meta = store.trace_meta(trace)?;
            let w = format!("{name}: its sample mean differs from Nsight's value on this trace (max relative error {max_rel:.1e}); Nsight's values are shown instead.");
            if !meta.warnings.contains(&w) {
                meta.warnings.push(w);
                store.update_trace_meta(&meta)?;
            }
        } else {
            log::info!("metrics load: trace {trace}: {} computed from samples (spot check: {pairs} actions, max rel. error {max_rel:.1e})", metric);
        }
        Ok(self.pending.is_empty())
    }
}

/// The trace's PM sample grid: the stored one, else `get_metric_data query=sample_timings`, stored (the metric load
/// and the analysis job share it).
pub(crate) fn ensure_grid(ctx: &mut crate::Ctx<'_>, store: &mut store::Store, trace: TraceId) -> Result<Vec<(f64, f64)>> {
    let timings = store.metric_timings(trace)?;
    if !timings.is_empty() {
        return Ok(timings);
    }
    let recs = ctx.list(T_DATA, json!({ "query": "sample_timings" }), PAGE_SAMPLES)?;
    let mut t: Vec<(u32, f64, f64)> =
        recs.iter().filter_map(|r| Some((u32::try_from(u(r, "sample_index")?).ok()?, crate::time_range(r, "time_range")?))).map(|(i, (a, b))| (i, a, b)).collect();
    t.sort_by_key(|x| x.0);
    let timings: Vec<(f64, f64)> = t.into_iter().map(|x| (x.1, x.2)).collect();
    store.set_metric_timings(trace, &timings)?;
    Ok(timings)
}

/// A fetched base sample as `metric_values` stores it: f32; a ratio's 0 (Nsight's 0/0) and non-finite values as no
/// data.
pub(crate) fn stored_value(v: f64, zero_no_data: bool) -> Option<f32> {
    if (zero_no_data && v == 0.0) || !v.is_finite() { None } else { Some(v as f32) }
}

/// Metrics of a catalog whose series are 0 over the whole trace (a count, rate or ratio sub-metric with catalog max
/// 0): the load never fetches them, and neither does the analysis.
pub(crate) fn zero_metrics(catalog: &[Value]) -> HashSet<u32> {
    parse_catalog(catalog).into_iter().filter(|m| m.zero).map(|m| m.index).collect()
}

fn max_opt(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

/// The first window: the analysis window when the trace has one, else its first frames, as grid samples.
fn analysis_window(meta: &model::TraceMeta, store: &store::Store, trace: TraceId, timings: &[(f64, f64)]) -> Result<(u32, u32)> {
    let (t0, t1) = match (meta.analysis.window_start_ns, meta.analysis.window_end_ns) {
        (Some(a), Some(b)) if b > a => (a, b),
        _ => {
            let frames = store.trace_detail(trace).map(|d| d.frames).unwrap_or_default();
            match (frames.first(), frames.get(DEFAULT_WINDOW_FRAMES.min(frames.len()).saturating_sub(1))) {
                (Some(a), Some(b)) if frames.len() > 1 => (a.start_ns, b.end_ns),
                _ => (0.0, 10_000_000.0),
            }
        }
    };
    let a = timings.partition_point(|&(_, e)| e <= t0) as u32;
    let b = timings.partition_point(|&(s0, _)| s0 < t1) as u32;
    Ok((a, b.max(a)))
}

/// Fit each derivable sub-metric's factor from `value` aggregates over `[0, end_ns)`.
fn fit_factors(ctx: &mut crate::Ctx<'_>, metrics: &mut [Metric], end_ns: f64) -> Result<()> {
    let range = json!({"type": "time_range", "start_ns": 0, "end_ns": end_ns.ceil() as u64});
    let value = |ctx: &mut crate::Ctx<'_>, m: u32, sub: u32| -> Result<Option<f64>> {
        match ctx.call(T_DATA, json!({"query": "value", "metric_index": m, "sub_metric_index": sub, "range_selector": range})) {
            Ok(p) => Ok(f(&p, "value")),
            Err(e) => {
                let e = Error::from(e);
                if skippable(&e) { Ok(None) } else { Err(e) }
            }
        }
    };
    // elapsed cycles per clock domain over the range (the clock metrics' sub-metric 1)
    let mut cycles: HashMap<ClockDomain, f64> = HashMap::new();
    for d in ClockDomain::ALL {
        if let Some(m) = metrics.iter().find(|m| m.name == d.metric_name()) {
            if let Some(v) = value(ctx, m.index, 1)? {
                cycles.insert(d, v);
            }
        }
    }
    let n = metrics.len();
    for (k, m) in metrics.iter_mut().enumerate() {
        ctx.check()?;
        if m.subs.len() < 2 {
            continue;
        }
        if k % 32 == 0 {
            ctx.report("catalog", k as u64, n as u64, "Fitting sub-metric factors");
        }
        let base = value(ctx, m.index, 0)?;
        for sr in m.subs.iter_mut().skip(1) {
            let Some(d) = sr.derivation.as_mut() else { continue };
            let target = value(ctx, sr.metric_index, sr.sub_index)?;
            let cyc = d.domain.and_then(|x| cycles.get(&x).copied()).unwrap_or(f64::NAN);
            let factor = match (base, target) {
                (Some(b), Some(t)) if b == 0.0 => Some(if t == 0.0 { 0.0 } else { f64::NAN }),
                (Some(b), Some(t)) => model::fit_factor(t, b, cyc, end_ns, (d.cycles_exp, d.dur_exp)),
                _ => None,
            };
            match factor {
                Some(x) if x.is_finite() => d.factor = x,
                _ => sr.derivation = None,
            }
        }
    }
    Ok(())
}

/// Checks of the cycles derivations: one page of the derived sub-metric where the window's base is non-zero.
fn plan_checks(store: &store::Store, trace: TraceId, metrics: &[Metric], series: &HashMap<u32, SeriesRecord>, window: (u32, u32)) -> Result<Vec<(u32, u32, u32, u32)>> {
    let timings = store.metric_timings(trace)?;
    let (w0, w1) = window;
    if w1 <= w0 || timings.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for m in metrics {
        let Some(rec) = series.get(&m.index) else { continue };
        if rec.state == SeriesState::Zero || !rec.coverage.covers(w0, w1) {
            continue;
        }
        // cycle derivations not checked yet (a stored check is kept unless the load rechecks)
        let subs: Vec<&MetricSubRow> = m.subs.iter().filter(|s| s.check_error.is_none() && s.derivation.is_some_and(|d| d.needs_cycles())).collect();
        if subs.is_empty() {
            continue;
        }
        // where the base is non-zero in the window
        let base = store.metric_base_values(trace, &[m.index], w0, w1)?;
        let first = base.get(&m.index).and_then(|v| v.iter().position(|x| x.is_finite() && *x != 0.0));
        let start = first.map_or(w0, |k| w0 + k as u32);
        let a = start.min(w1.saturating_sub(CHECK_SAMPLES)).max(w0);
        let e = (a + CHECK_SAMPLES).min(w1);
        for s in subs {
            out.push((m.index, s.sub_index, a, e));
        }
    }
    Ok(out)
}

/// Compare a fetched derived sub-metric with its derivation from the stored base, for each clock domain: the
/// factor is the median of target / (base × cycles^q × dur^p) over the fetched samples (constant when the
/// derivation is exact) and the error the median relative error with that factor. The prefix domain is kept
/// unless another one is clearly better; the sub-metric stays derivable when the error is under `CHECK_TOLERANCE`.
/// Returns false when it was rejected.
fn evaluate_check(
    store: &store::Store,
    trace: TraceId,
    metrics: &mut [Metric],
    timings: &[(f64, f64)],
    task: Task,
    rows: &[(u32, f64)],
    clocks: &[(ClockDomain, u32)],
) -> Result<bool> {
    let Some(m) = metrics.iter_mut().find(|m| m.index == task.metric) else { return Ok(true) };
    let Some(sr) = m.subs.iter_mut().find(|s| s.sub_index == task.sub) else { return Ok(true) };
    let Some(d) = sr.derivation else { return Ok(true) };
    if task.i1 <= task.i0 || task.i1 as usize > timings.len() {
        return Ok(true);
    }
    // the stored base and every clock (MHz) per grid sample of the task (raw samples: grid samples vary in length)
    let mut ids = vec![task.metric];
    ids.extend(clocks.iter().map(|c| c.1));
    let raw = store.metric_base_values(trace, &ids, task.i0, task.i1)?;
    let nan = Vec::new();
    let series = |m: u32| raw.get(&m).unwrap_or(&nan);
    let mean = |k: usize, lane: usize| -> f64 { series(ids[lane]).get(k).copied().unwrap_or(f64::NAN) };
    let median = |v: &mut Vec<f64>| -> f64 {
        v.sort_by(|a, b| a.total_cmp(b));
        v[v.len() / 2]
    };
    let mut results: Vec<(ClockDomain, f64, f64)> = Vec::new(); // (domain, factor, error)
    for (k, &(dom, _)) in clocks.iter().enumerate() {
        let mut pts = Vec::new(); // (target, base × cycles^q × dur^p)
        for &(i, target) in rows {
            let b = (i - task.i0) as usize;
            let (s0, e0) = timings[i as usize];
            let dur = e0 - s0;
            let (base, mhz) = (mean(b, 0), mean(b, 1 + k));
            if !base.is_finite() || !mhz.is_finite() || base == 0.0 || target == 0.0 || mhz <= 0.0 {
                continue;
            }
            let x = Derivation { factor: 1.0, domain: Some(dom), ..d }.apply(base, mhz * dur / 1000.0, dur);
            if x.is_finite() && x != 0.0 {
                pts.push((target, x));
            }
        }
        if pts.len() < 8 {
            continue;
        }
        let factor = median(&mut pts.iter().map(|p| p.0 / p.1).collect());
        let err = median(&mut pts.iter().map(|p| ((p.1 * factor - p.0) / p.0).abs()).collect());
        results.push((dom, factor, err));
    }
    let Some(best) = results.iter().copied().min_by(|a, b| a.2.total_cmp(&b.2)) else {
        return Ok(true); // nothing to compare (base or target zero in the checked samples)
    };
    let prefix = results.iter().copied().find(|r| Some(r.0) == d.domain);
    let (dom, factor, err) = match prefix {
        Some(p) if p.2 <= best.2 * 2.0 + 1e-9 => p,
        _ => best,
    };
    let ok = err < CHECK_TOLERANCE;
    sr.derivation = ok.then_some(Derivation { domain: Some(dom), factor, ..d });
    sr.check_error = Some(err);
    Ok(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_orders_window_focus_rest() {
        let cov = |v: Vec<(u32, u32)>| Coverage(v);
        let series = vec![(1, cov(vec![])), (2, cov(vec![(0, 25_000)])), (3, cov(vec![(100, 200)]))];
        let focus: HashSet<u32> = [3].into_iter().collect();
        let t = plan_tasks(&series, 43_016, (100, 1_800), &focus);
        // metric 1: window [100, 1800), then the rest in pages
        let m1: Vec<&Task> = t.iter().filter(|x| x.metric == 1).collect();
        assert_eq!(m1[0].priority, Priority::Window);
        assert_eq!((m1[0].i0, m1[0].i1), (100, 1_800));
        assert!(m1[1..].iter().all(|x| x.priority == Priority::Rest && x.i1 - x.i0 <= PAGE_SAMPLES));
        let covered: u64 = m1.iter().map(|x| u64::from(x.i1 - x.i0)).sum();
        assert_eq!(covered, 43_016);
        // metric 2: window stored → only the rest after 25,000
        let m2: Vec<&Task> = t.iter().filter(|x| x.metric == 2).collect();
        assert!(m2.iter().all(|x| x.priority == Priority::Rest && x.i0 >= 25_000));
        // metric 3 (focus): window gaps [200, 1800) and [100..) stored; rest at Focus
        let m3: Vec<&Task> = t.iter().filter(|x| x.metric == 3).collect();
        assert_eq!((m3.iter().find(|x| x.priority == Priority::Window).unwrap().i0), 200);
        assert!(m3.iter().filter(|x| x.priority != Priority::Window).all(|x| x.priority == Priority::Focus));
        assert_eq!(m3.iter().map(|x| u64::from(x.i1 - x.i0)).sum::<u64>(), 43_016 - 100);
        // queue order: every window task before any focus task before any rest task
        let mut q = Queue::new();
        for x in &t {
            q.push(*x);
        }
        let order: Vec<Priority> = std::iter::from_fn(|| q.pop()).map(|x| x.priority).collect();
        assert!(order.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(order.len(), t.len());
    }

    /// Load ordering across task kinds: a zoomed-in window's samples, the selection's exact values, then the view's coarse buckets (lanes in
    /// request order, the visible first), its fine buckets, the analysis window, checks, the rest of the exact values, focus, the rest,
    /// and the other views' buckets only when nothing else is left.
    #[test]
    fn queue_orders_task_kinds() {
        let mut q = Queue::new();
        q.rank = [(1, 0), (2, 1)].into_iter().collect();
        q.brank = [((9, 0), 0), ((8, 1), 1)].into_iter().collect();
        let t = |priority, metric, sub, i0, level| Task { priority, metric, sub, i0, i1: i0 + 1, attempt: 0, level };
        let tasks = [
            t(Priority::IdleCoarse, 9, 0, 0, 7),
            t(Priority::Rest, 2, 0, 0, Task::SAMPLES),
            t(Priority::BucketsFine, 9, 0, 0, 10),
            t(Priority::BucketsCoarse, 8, 1, 0, 7),
            t(Priority::ExactRest, 9, 0, 3, Task::ACTIONS),
            t(Priority::ExactVisible, 9, 0, 2, Task::ACTIONS),
            t(Priority::ExactSelected, 9, 0, 1, Task::ACTIONS),
            t(Priority::ExactSelected, 1, 0, 0, Task::ACTIONS),
            t(Priority::BucketsCoarse, 9, 0, 64, 7),
            t(Priority::Window, 1, 0, 0, Task::SAMPLES),
            t(Priority::Urgent, 2, 0, 0, Task::SAMPLES),
            t(Priority::BucketsCoarse, 9, 0, 0, 7),
        ];
        for x in tasks {
            q.push(x);
        }
        let order: Vec<(Priority, u32, u32)> = std::iter::from_fn(|| q.pop()).map(|x| (x.priority, x.metric, x.i0)).collect();
        assert_eq!(
            order,
            vec![
                (Priority::Urgent, 2, 0),
                // exact values of the selection in planning order (i0), whatever the metric
                (Priority::ExactSelected, 1, 0),
                (Priority::ExactSelected, 9, 1),
                (Priority::BucketsCoarse, 9, 0),
                (Priority::BucketsCoarse, 9, 64),
                (Priority::BucketsCoarse, 8, 0),
                (Priority::ExactVisible, 9, 2),
                (Priority::BucketsFine, 9, 0),
                (Priority::Window, 1, 0),
                (Priority::ExactRest, 9, 3),
                (Priority::Rest, 2, 0),
                (Priority::IdleCoarse, 9, 0),
            ]
        );
        // a task keeps its kind through the queue
        let mut q = Queue::new();
        q.push(t(Priority::BucketsFine, 3, 2, 5, 11));
        let back = q.pop().unwrap();
        assert!(back.is_buckets() && back.level == 11 && back.sub == 2 && back.i0 == 5);
    }

    #[test]
    fn catalog_parse_shapes_and_zero_series() {
        let cat = vec![
            json!({"metric_index": 7, "name": "VRAM Total Bandwidth", "sub_metrics": [
                {"sub_metric_index": 0, "name": "Throughput %", "full_id": "dram__sectors.avg.pct_of_peak_sustained_elapsed", "max_value": 100.0},
                {"sub_metric_index": 1, "name": "Bytes", "full_id": "dram__sectors.sum", "max_value": 5966592.0, "multiplier": 32.0},
                {"sub_metric_index": 2, "name": "GB/s", "full_id": "dram__sectors.sum.per_second", "max_value": 981.3}]}),
            json!({"metric_index": 1, "name": "2D Engine Activity", "sub_metrics": [
                {"sub_metric_index": 0, "name": "Throughput %", "full_id": "fe__cycles_active_queue_sync_subchannel_2d.avg.pct_of_peak_sustained_elapsed", "max_value": 100.0},
                {"sub_metric_index": 1, "name": "Cycles", "full_id": "fe__cycles_active_queue_sync_subchannel_2d.sum", "max_value": 0.0}]}),
            json!({"metric_index": 91, "name": "VidL2 Sector Hit-Rate", "sub_metrics": [
                {"sub_metric_index": 0, "name": "Ratio %", "full_id": "lts__average_t_sector_hit_rate_realtime.pct", "max_value": 100.0}]}),
            json!({"metric_index": 125, "name": "SM Tensor Instructions with FP16 Output", "sub_metrics": [
                {"sub_metric_index": 0, "name": "Throughput %", "full_id": "sm__inst_executed_pipe_tensor_subpipe_hmma_realtime.avg.pct_of_peak_sustained_elapsed", "max_value": 100.0},
                {"sub_metric_index": 3, "name": "Peak IPC", "full_id": "sm__inst_executed_pipe_tensor_subpipe_hmma_realtime.avg.peak_sustained", "max_value": 0.25}]}),
        ];
        let m = parse_catalog(&cat);
        assert_eq!(m.len(), 4);
        let v = &m[0];
        assert!(!v.zero && !v.zero_no_data);
        let d1 = v.subs[1].derivation.unwrap();
        assert_eq!((d1.cycles_exp, d1.dur_exp, d1.domain), (1, 0, Some(ClockDomain::Dram)));
        let d2 = v.subs[2].derivation.unwrap();
        assert_eq!((d2.cycles_exp, d2.dur_exp), (1, -1));
        assert!(m[1].zero, "a count sub-metric with catalog max 0 → all zero");
        assert!(m[2].zero_no_data && !m[2].zero);
        assert!(m[3].subs[1].derivation.is_none(), "a constant is not derived");
    }
}
