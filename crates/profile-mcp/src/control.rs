//! Capture and job tools (docs/AGENT.md "Capture and job tools"): collect a new trace from a running application,
//! import a trace file, run the SM breakdown analysis, load metrics, follow and cancel the app's background jobs, and
//! read the screenshot Nsight stored in a trace.
//!
//! Everything but `trace_screenshot` needs the running app: it owns the store and the job runner and spawns
//! `ngfx-mcp`, so the tools reach it through [`AppControl`]. The stdio binary has none and answers `app_not_running`.
//! Tools that start or stop work ([`APP_ACTION_TOOLS`]) are refused to the app's own agent runs (calls carrying
//! `X-Agent-Run`), which are read-only triage.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use duckdb::params;
use model::{AnalysisEstimate, CollectPreset, CollectRequest, ImportOptions, MetricLoadStatus, TraceId};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::db::{ToolError, ToolResult, has_table, row, rows};
use crate::fmt::ns;
use crate::tools::{Ctx, resolve_trace};

/// Tools that start or stop work in the app. The app's own agent runs may not call them (server check, and the
/// runner's `--disallowedTools`).
pub const APP_ACTION_TOOLS: &[&str] = &["collect_trace", "import_trace", "analyze_trace", "load_metrics", "cancel_job"];

/// Longest a tool call waits for a job (`wait_s`); past it the call returns the job's progress and the caller polls
/// with `job_status`.
pub const MAX_WAIT_S: u32 = 300;

/// Key of a tool result carrying an image (`{data: base64, mime_type}`): the server sends it as an image content
/// block next to the JSON text, outside the size cap.
pub(crate) const IMAGE_KEY: &str = "_image";

/// One background job of the app, as the job tools report it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct JobInfo {
    pub job_id: u64,
    /// "import" | "collect" | "analyze" | "metrics"
    pub kind: String,
    /// The trace file, the executable collected or the analysed trace's name.
    pub label: String,
    /// "queued" | "running" | "done" | "error" | "cancelled"
    pub state: String,
    /// Current phase ("collect", "open", "timeline", "metrics", "stalls", "series", ...).
    pub phase: String,
    pub done: u64,
    pub total: u64,
    pub message: String,
    /// The analysed / loaded trace, or the trace an import or collect created once done.
    pub trace_id: Option<TraceId>,
    pub error: Option<String>,
    /// An analyze job's explicit window.
    pub window_start_ns: Option<f64>,
    pub window_end_ns: Option<f64>,
    pub queued_at_ms: Option<i64>,
    pub started_at_ms: Option<i64>,
    pub ended_at_ms: Option<i64>,
    /// A finished import / collect: the analysis job the app queued for the new trace.
    pub follow_up_job: Option<u64>,
}

impl JobInfo {
    pub fn finished(&self) -> bool {
        matches!(self.state.as_str(), "done" | "error" | "cancelled")
    }
}

/// What the tools ask the running app. Methods may block (store reads); they run on the tool's blocking thread.
pub trait AppControl: Send + Sync {
    /// Queue a collection (launch `req.executable` under Nsight GPU Trace, capture, import, then analyse).
    fn collect(&self, req: CollectRequest, options: ImportOptions) -> Result<u64, String>;
    /// Queue the import of a `.ngfx-gputrace` file (then its analysis).
    fn import(&self, path: String, options: ImportOptions) -> Result<u64, String>;
    /// Queue the SM breakdown analysis: the default window (`frames`), or `span` `[t0, t1)` ns and / or the inclusive
    /// `frame_range`. A queued or running job that covers the request is returned instead.
    fn analyze(&self, trace: TraceId, frames: Option<u32>, span: Option<(f64, f64)>, frame_range: Option<(u32, u32)>) -> Result<u64, String>;
    /// What analysing `[t0, t1)` would cost (store reads only).
    fn estimate_analysis(&self, trace: TraceId, t0: f64, t1: f64, budget_ms: Option<f64>) -> Result<AnalysisEstimate, String>;
    /// Load metric samples: every metric over the whole trace (`metrics` empty), else the whole series of these
    /// catalog indices. Returns the load job (0 = nothing to load).
    fn load_metrics(&self, trace: TraceId, metrics: Vec<u32>) -> Result<u64, String>;
    fn metric_load_status(&self, trace: TraceId) -> Result<MetricLoadStatus, String>;
    /// A job by id (`None`: unknown, or forgotten).
    fn job(&self, id: u64) -> Option<JobInfo>;
    /// Jobs the app knows: queued and running first, then the most recently finished.
    fn jobs(&self) -> Vec<JobInfo>;
    /// Wait until the job finishes or `timeout` passes; the job's state then (`None`: unknown id).
    fn wait_job(&self, id: u64, timeout: Duration) -> Option<JobInfo>;
    /// Cancel a queued or running job. False when no such unfinished job exists.
    fn cancel_job(&self, id: u64) -> bool;
    /// Read a trace's screenshots from its file when the import predates them.
    fn ensure_screenshots(&self, trace: TraceId) -> Result<(), String>;
}

pub type AppControlHandle = Arc<dyn AppControl>;

fn control<'a>(ctx: &Ctx<'a>) -> ToolResult<&'a dyn AppControl> {
    ctx.control.ok_or_else(|| {
        ToolError::new("app_not_running", "this needs the Hodr Profiler app: it runs the captures, imports and analyses")
            .hint("start the app and connect to its MCP endpoint (`hodr-profiler-mcp --print-config` prints the config)")
    })
}

fn app_err(e: String) -> ToolError {
    ToolError::new("app_error", e)
}

fn wait_of(w: Option<u32>) -> Duration {
    Duration::from_secs(u64::from(w.unwrap_or(0).min(MAX_WAIT_S)))
}

/// A job as the tools return it: the record plus progress %, elapsed time and what to call next.
fn job_json(j: &JobInfo) -> Value {
    let mut v = serde_json::to_value(j).unwrap_or_else(|_| json!({}));
    if let Value::Object(m) = &mut v {
        m.retain(|_, x| !x.is_null());
        if j.total > 0 {
            m.insert("progress_pct".into(), json!(((j.done as f64 / j.total as f64) * 1000.0).round() / 10.0));
        }
        if let (Some(a), b) = (j.started_at_ms.or(j.queued_at_ms), j.ended_at_ms) {
            let end = b.unwrap_or_else(now_ms);
            m.insert("elapsed_s".into(), json!(((end - a).max(0) as f64 / 100.0).round() / 10.0));
        }
        m.insert("next".into(), json!(next_of(j)));
    }
    v
}

fn next_of(j: &JobInfo) -> String {
    match (j.state.as_str(), j.kind.as_str()) {
        ("done", "import" | "collect") => match (j.trace_id, j.follow_up_job) {
            (Some(t), Some(a)) => format!(
                "trace {t} is imported: trace_overview(trace={t}) and frame_summary now; its SM breakdown analysis runs as job {a} \
                 (job_status(job_id={a}, wait_s=...)) before pass_breakdown / action_stalls / shader_hotspots"
            ),
            (Some(t), None) => format!("trace {t} is imported: trace_overview(trace={t}); analyze_trace(trace={t}) for the SM breakdown"),
            _ => "done".into(),
        },
        ("done", "analyze") => match j.trace_id {
            Some(t) => format!("analysed: pass_breakdown / action_stalls / shaders_in_flight / shader_hotspots on trace {t}"),
            None => "analysed".into(),
        },
        ("done", "metrics") => "loaded: metric_stats / metric_in_range read the stored samples".into(),
        ("done", _) => "done".into(),
        ("error", _) => "failed: read `error`; fix the cause and start it again".into(),
        ("cancelled", _) => "cancelled".into(),
        _ => format!("job_status(job_id={}, wait_s=...) to follow it; cancel_job(job_id={}) to stop it", j.job_id, j.job_id),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Queue result: the job, waited for when `wait_s` > 0.
fn started(c: &dyn AppControl, id: u64, wait: Duration) -> Value {
    let j = if wait.is_zero() { c.job(id) } else { c.wait_job(id, wait) };
    match j {
        Some(j) => {
            let waited = !wait.is_zero();
            let mut v = json!({"job": job_json(&j)});
            if waited && !j.finished() {
                v["note"] = json!(format!("still {} after {} s: call job_status(job_id={id}, wait_s=...) again", j.state, wait.as_secs()));
            }
            v
        }
        None => json!({"job": {"job_id": id, "state": "queued", "next": format!("job_status(job_id={id}, wait_s=...)")}}),
    }
}

fn import_options(metrics: Option<Vec<String>>) -> ImportOptions {
    let mut o = ImportOptions::default();
    if let Some(m) = metrics {
        o.metrics = m.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    }
    o
}

// ------------------------------------------------------------------------------------------------
// collect_trace
// ------------------------------------------------------------------------------------------------

#[derive(Deserialize, JsonSchema, Clone, Copy, Default)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// Start at a frame index (presenting apps).
    #[default]
    Frame,
    /// Start at a queue submit count (headless / compute apps).
    Submit,
    /// Start after a delay in ms.
    Timer,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, Default)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    /// 4000 MB/s PM bandwidth, 24 us samples: timings within noise of an unprofiled run.
    Timing,
    /// 16000 MB/s, 6 us samples: best stable metric resolution, < 1% frame overhead (the app's default).
    #[default]
    Metrics,
    /// Metrics bandwidth plus the most PC samples and per-line SASS counters (replay only): for line-level shader
    /// profiling. Timings are perturbed: never compare its durations.
    ShaderProfiling,
}

impl From<Preset> for CollectPreset {
    fn from(p: Preset) -> Self {
        match p {
            Preset::Timing => CollectPreset::Timing,
            Preset::Metrics => CollectPreset::Metrics,
            Preset::ShaderProfiling => CollectPreset::ShaderProfiling,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CollectArgs {
    /// Absolute path of the application to launch and capture (it is started by Nsight on this machine).
    pub executable: String,
    /// Command-line arguments, one per item.
    #[serde(default)]
    pub arguments: Vec<String>,
    /// Working directory of the application (default: the executable's folder, as Nsight does).
    #[serde(default)]
    pub working_dir: Option<String>,
    /// When the capture starts (default frame).
    #[serde(default)]
    pub trigger: Option<Trigger>,
    /// Frame index, submit count or delay in ms, by `trigger` (default 100).
    #[serde(default)]
    pub trigger_value: Option<u32>,
    /// Frames to capture (presenting apps; default 3). The PM buffer holds ~0.3 s of GPU time at the metrics preset
    /// (less when the driver refuses the 4 GiB buffer: the app retries with 2 then 1 GiB and notes it on the trace):
    /// an overflowing capture is retaken with fewer frames.
    #[serde(default)]
    pub limit_frames: Option<u32>,
    /// Submits to capture instead of frames (headless apps that never present).
    #[serde(default)]
    pub limit_submits: Option<u32>,
    /// Capture preset (default metrics).
    #[serde(default)]
    pub preset: Option<Preset>,
    /// Metric names to import as series and per-action values (default: the app's default set).
    #[serde(default)]
    pub metrics: Option<Vec<String>>,
    /// Seconds to wait for the capture + import to finish (0-300, default 0 = return the job at once).
    #[serde(default)]
    pub wait_s: Option<u32>,
}

pub(crate) fn collect_trace(ctx: &Ctx<'_>, a: CollectArgs) -> ToolResult<Value> {
    let c = control(ctx)?;
    let exe = a.executable.trim().trim_matches('"').to_string();
    let p = std::path::Path::new(&exe);
    if exe.is_empty() || !p.is_absolute() {
        return Err(ToolError::bad_args("executable must be an absolute path").hint("e.g. C:/games/app/bin/app.exe"));
    }
    if !p.is_file() {
        return Err(ToolError::new("not_found", format!("no file at {exe}")));
    }
    if let Some(d) = a.working_dir.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        if !std::path::Path::new(d).is_dir() {
            return Err(ToolError::new("not_found", format!("working_dir {d} is not a folder")));
        }
    }
    if a.limit_frames.is_some() && a.limit_submits.is_some() {
        return Err(ToolError::bad_args("give limit_frames or limit_submits, not both"));
    }
    let trigger = a.trigger.unwrap_or_default();
    let (limit_frames, limit_submits) = match (a.limit_frames, a.limit_submits, trigger) {
        (None, None, Trigger::Submit) => (None, Some(1)),
        (None, None, _) => (Some(3), None),
        (f, s, _) => (f, s),
    };
    if limit_frames == Some(0) || limit_submits == Some(0) {
        return Err(ToolError::bad_args("the frame / submit limit must be at least 1"));
    }
    let preset = a.preset.unwrap_or_default();
    let req = CollectRequest {
        executable: exe,
        arguments: a.arguments,
        working_dir: a.working_dir.map(|d| d.trim().to_string()).filter(|d| !d.is_empty()),
        trigger_type: match trigger {
            Trigger::Frame => "frame",
            Trigger::Submit => "submit",
            Trigger::Timer => "timer",
        }
        .into(),
        trigger_value: a.trigger_value.unwrap_or(100),
        limit_frames,
        limit_submits,
        preset: preset.into(),
    };
    let request = json!({
        "executable": req.executable, "arguments": req.arguments, "working_dir": req.working_dir,
        "trigger": req.trigger_type, "trigger_value": req.trigger_value, "limit_frames": req.limit_frames,
        "limit_submits": req.limit_submits, "preset": req.preset.as_str(), "pm_bandwidth_mb": req.preset.pm_bandwidth_mb(),
    });
    let id = c.collect(req, import_options(a.metrics)).map_err(app_err)?;
    let mut v = started(c, id, wait_of(a.wait_s));
    v["request"] = request;
    v["note"] = v.get("note").cloned().unwrap_or_else(|| {
        json!("the app launches the program under Nsight GPU Trace (about 40-60 s with its start-up), imports the trace, then queues its analysis")
    });
    Ok(v)
}

// ------------------------------------------------------------------------------------------------
// import_trace
// ------------------------------------------------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportArgs {
    /// Absolute path of an Nsight Graphics GPU Trace file (.ngfx-gputrace).
    pub path: String,
    /// Metric names to import as series and per-action values (default: the app's default set).
    #[serde(default)]
    pub metrics: Option<Vec<String>>,
    /// Seconds to wait for the import to finish (0-300, default 0 = return the job at once).
    #[serde(default)]
    pub wait_s: Option<u32>,
}

pub(crate) fn import_trace(ctx: &Ctx<'_>, a: ImportArgs) -> ToolResult<Value> {
    let c = control(ctx)?;
    let path = a.path.trim().trim_matches('"').to_string();
    let p = std::path::Path::new(&path);
    if !p.is_absolute() {
        return Err(ToolError::bad_args("path must be an absolute path"));
    }
    if !path.to_ascii_lowercase().ends_with(".ngfx-gputrace") {
        return Err(ToolError::bad_args("not a GPU Trace file").hint("pass a .ngfx-gputrace file (Nsight Graphics GPU Trace)"));
    }
    if !p.is_file() {
        return Err(ToolError::new("not_found", format!("no file at {path}")));
    }
    // the same file imported before: say so (importing again makes a new trace)
    let norm = |s: &str| s.replace('\\', "/").to_ascii_lowercase();
    let already: Vec<i64> = rows(ctx.conn, "SELECT trace_id, path FROM traces WHERE complete ORDER BY trace_id", [], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?
    .into_iter()
    .filter(|(_, x)| norm(x) == norm(&path))
    .map(|(id, _)| id)
    .collect();
    let id = c.import(path, import_options(a.metrics)).map_err(app_err)?;
    let mut v = started(c, id, wait_of(a.wait_s));
    if !already.is_empty() {
        v["already_imported_as"] = json!(already);
    }
    Ok(v)
}

// ------------------------------------------------------------------------------------------------
// analyze_trace / estimate_analysis
// ------------------------------------------------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnalyzeArgs {
    /// Trace id from list_traces. Default: the trace selected in the app, else the latest import.
    #[serde(default)]
    pub trace: Option<i64>,
    /// Default window: the first N frames with metrics (default 100). Ignored with an explicit window.
    #[serde(default)]
    pub frames: Option<u32>,
    /// Explicit window start, ns from trace start (with t1_ns).
    #[serde(default)]
    pub t0_ns: Option<f64>,
    #[serde(default)]
    pub t1_ns: Option<f64>,
    /// Explicit window as an inclusive frame range (intersected with t0_ns..t1_ns when both are given).
    #[serde(default)]
    pub frame_start: Option<u32>,
    #[serde(default)]
    pub frame_end: Option<u32>,
    /// Seconds to wait for the analysis to finish (0-300, default 0). Analyses take from seconds (a few frames) to
    /// many minutes (100 frames): estimate_analysis first for a window.
    #[serde(default)]
    pub wait_s: Option<u32>,
}

pub(crate) fn analyze_trace(ctx: &Ctx<'_>, a: AnalyzeArgs) -> ToolResult<Value> {
    let c = control(ctx)?;
    let m = resolve_trace(ctx, a.trace)?;
    let span = match (a.t0_ns, a.t1_ns) {
        (Some(t0), Some(t1)) if t0.is_finite() && t1.is_finite() && t1 > t0 => Some((t0.max(0.0), t1)),
        (None, None) => None,
        _ => return Err(ToolError::bad_args("give both t0_ns and t1_ns, with t1_ns > t0_ns")),
    };
    let frame_range = match (a.frame_start, a.frame_end) {
        (None, None) => None,
        (s, e) => Some((s.unwrap_or(0), e.unwrap_or(u32::MAX))),
    };
    let estimate = span.and_then(|(t0, t1)| c.estimate_analysis(m.id, t0, t1, None).ok());
    let id = c.analyze(m.id, a.frames, span, frame_range).map_err(app_err)?;
    let mut v = started(c, id, wait_of(a.wait_s));
    v["trace"] = json!(m.id);
    if let Some(e) = estimate {
        v["estimate"] = estimate_json(&e);
    }
    Ok(v)
}

fn estimate_json(e: &AnalysisEstimate) -> Value {
    json!({
        "t0_ns": ns(e.t0_ns), "t1_ns": ns(e.t1_ns), "requested_t1_ns": ns(e.requested_t1_ns), "capped": e.capped,
        "frames": e.frames, "actions": e.actions, "value_calls": e.value_calls, "stall_actions": e.stall_actions,
        "series_samples": e.series_samples, "occupancy_samples": e.occupancy_samples, "occupancy_skipped": e.occupancy_skipped,
        "estimated_s": (e.estimated_ms / 100.0).round() / 10.0, "requested_s": (e.requested_ms / 100.0).round() / 10.0,
    })
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EstimateArgs {
    /// Trace id from list_traces. Default: the trace selected in the app, else the latest import.
    #[serde(default)]
    pub trace: Option<i64>,
    /// Window start, ns from trace start (default 0).
    #[serde(default)]
    pub t0_ns: Option<f64>,
    /// Window end, ns (default: the trace's end).
    #[serde(default)]
    pub t1_ns: Option<f64>,
    /// Time budget in ms: the window's end moves earlier until the estimate fits (capped = true).
    #[serde(default)]
    pub budget_ms: Option<f64>,
}

pub(crate) fn estimate_analysis(ctx: &Ctx<'_>, a: EstimateArgs) -> ToolResult<Value> {
    let c = control(ctx)?;
    let m = resolve_trace(ctx, a.trace)?;
    let (t0, t1) = (a.t0_ns.unwrap_or(0.0).max(0.0), a.t1_ns.unwrap_or(m.duration_ns));
    if !(t0.is_finite() && t1.is_finite() && t1 > t0) {
        return Err(ToolError::bad_args("the window is empty (t1_ns must be > t0_ns)"));
    }
    let e = c.estimate_analysis(m.id, t0, t1, a.budget_ms.filter(|b| *b > 0.0)).map_err(app_err)?;
    Ok(json!({"trace": m.id, "estimate": estimate_json(&e),
              "next": "analyze_trace(trace, t0_ns, t1_ns) with the estimated (or capped) window"}))
}

// ------------------------------------------------------------------------------------------------
// load_metrics
// ------------------------------------------------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadMetricsArgs {
    /// Trace id from list_traces. Default: the trace selected in the app, else the latest import.
    #[serde(default)]
    pub trace: Option<i64>,
    /// Metric indices from metric_catalog (1-64): load their whole sample series. Omitted: load every metric of the
    /// capture (minutes: several ngfx-mcp processes, ~4 GB RAM each).
    #[serde(default)]
    pub metrics: Option<Vec<u32>>,
    /// Seconds to wait for the load (0-300, default 0).
    #[serde(default)]
    pub wait_s: Option<u32>,
}

pub(crate) fn load_metrics(ctx: &Ctx<'_>, a: LoadMetricsArgs) -> ToolResult<Value> {
    let c = control(ctx)?;
    let m = resolve_trace(ctx, a.trace)?;
    let metrics = a.metrics.unwrap_or_default();
    if metrics.len() > 64 {
        return Err(ToolError::bad_args("at most 64 metrics per call"));
    }
    let id = c.load_metrics(m.id, metrics.clone()).map_err(app_err)?;
    let mut v = if id == 0 { json!({"job": null, "note": "nothing to load: already stored"}) } else { started(c, id, wait_of(a.wait_s)) };
    v["trace"] = json!(m.id);
    v["scope"] = if metrics.is_empty() { json!("all metrics") } else { json!(metrics) };
    if let Ok(s) = c.metric_load_status(m.id) {
        v["load_status"] = json!({"state": s.state, "series_done": s.series_done, "series_total": s.series_total,
                                  "samples_stored": s.samples_stored, "workers": s.workers, "message": s.message});
    }
    Ok(v)
}

// ------------------------------------------------------------------------------------------------
// job_status / cancel_job
// ------------------------------------------------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobStatusArgs {
    /// A job id (from collect_trace, import_trace, analyze_trace, load_metrics). Omitted: list the app's jobs.
    #[serde(default)]
    pub job_id: Option<u64>,
    /// With job_id: seconds to wait for it to finish (0-300, default 0).
    #[serde(default)]
    pub wait_s: Option<u32>,
    /// Without job_id: max jobs listed (default 20).
    #[serde(default)]
    pub limit: Option<u32>,
}

pub(crate) fn job_status(ctx: &Ctx<'_>, a: JobStatusArgs) -> ToolResult<Value> {
    let c = control(ctx)?;
    match a.job_id {
        Some(id) => {
            let wait = wait_of(a.wait_s);
            let j = if wait.is_zero() { c.job(id) } else { c.wait_job(id, wait) };
            let j = j.ok_or_else(|| ToolError::new("not_found", format!("no job {id}")).hint("job_status without job_id lists the jobs"))?;
            let mut v = json!({"job": job_json(&j)});
            if !wait.is_zero() && !j.finished() {
                v["note"] = json!(format!("still {} after {} s", j.state, wait.as_secs()));
            }
            Ok(v)
        }
        None => {
            let all = c.jobs();
            let limit = a.limit.unwrap_or(20).clamp(1, 100) as usize;
            let active = all.iter().filter(|j| !j.finished()).count();
            let list: Vec<Value> = all.iter().take(limit).map(job_json).collect();
            Ok(json!({"total": all.len(), "active": active, "jobs": list}))
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelArgs {
    /// The job to cancel (queued: dropped; running: stopped, its partial trace removed).
    pub job_id: u64,
}

pub(crate) fn cancel_job(ctx: &Ctx<'_>, a: CancelArgs) -> ToolResult<Value> {
    let c = control(ctx)?;
    if !c.cancel_job(a.job_id) {
        return Err(ToolError::new("not_found", format!("no queued or running job {}", a.job_id)).hint("job_status lists the jobs"));
    }
    let j = c.wait_job(a.job_id, Duration::from_secs(5));
    Ok(json!({"cancel_requested": true, "job": j.as_ref().map(job_json)}))
}

// ------------------------------------------------------------------------------------------------
// trace_screenshot
// ------------------------------------------------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotArgs {
    /// Trace id from list_traces. Default: the trace selected in the app, else the latest import.
    #[serde(default)]
    pub trace: Option<i64>,
    /// Screenshot index (default 0; Nsight usually stores one, taken at the end of the capture).
    #[serde(default)]
    pub index: Option<u32>,
    /// The full-size PNG instead of the ~320 px thumbnail (larger: use it to read details).
    #[serde(default)]
    pub full: Option<bool>,
}

pub(crate) fn trace_screenshot(ctx: &Ctx<'_>, a: ScreenshotArgs) -> ToolResult<Value> {
    let m = resolve_trace(ctx, a.trace)?;
    if !has_table(ctx.conn, "trace_screenshots") {
        return Err(ToolError::new("not_available", "this store predates trace screenshots").hint("open it once in the app to migrate"));
    }
    let count = |conn: &duckdb::Connection| -> ToolResult<Option<u32>> {
        Ok(row(conn, "SELECT max(screenshot_count) FROM trace_screenshot_state WHERE trace_id = ?", params![m.id], |r| r.get::<_, Option<u32>>(0))?
            .flatten())
    };
    let mut n = count(ctx.conn)?;
    let mut read_note = None;
    if n.is_none() {
        // imported before screenshots were stored: the app reads them from the trace file
        match ctx.control {
            Some(c) => match c.ensure_screenshots(m.id) {
                Ok(()) => n = count(ctx.conn)?,
                Err(e) => read_note = Some(e),
            },
            None => read_note = Some("not read from the trace file yet: open the trace once in the app".to_string()),
        }
    }
    let shots: Vec<(u32, u32, u32)> =
        rows(ctx.conn, "SELECT idx, width, height FROM trace_screenshots WHERE trace_id = ? ORDER BY idx", params![m.id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    if shots.is_empty() {
        let msg = match (n, read_note) {
            (_, Some(note)) => format!("no screenshot of trace {}: {note}", m.id),
            (Some(0), None) => format!("trace {} has no screenshot: the app did not present a frame during the capture", m.id),
            _ => format!("no screenshot stored for trace {}", m.id),
        };
        return Err(ToolError::new("not_found", msg));
    }
    let index = a.index.unwrap_or(shots[0].0);
    let Some(&(_, w, h)) = shots.iter().find(|s| s.0 == index) else {
        return Err(ToolError::bad_args(format!("no screenshot {index}; trace {} has {:?}", m.id, shots.iter().map(|s| s.0).collect::<Vec<_>>())));
    };
    let full = a.full.unwrap_or(false);
    let png: Vec<u8> = row(
        ctx.conn,
        "SELECT CASE WHEN ?3 THEN png ELSE coalesce(thumb_png, png) END FROM trace_screenshots WHERE trace_id = ?1 AND idx = ?2 LIMIT 1",
        params![m.id, index, full],
        |r| r.get(0),
    )?
    .ok_or_else(|| ToolError::new("not_found", format!("screenshot {index} of trace {} has no image", m.id)))?;
    Ok(json!({
        "trace": m.id, "index": index, "width": w, "height": h, "screenshots": shots.len(), "image_bytes": png.len(),
        "size": if full { "full" } else { "thumbnail" },
        "note": "taken by Nsight at the end of the capture (the frame it shows is not reported)",
        IMAGE_KEY: {"data": base64::engine::general_purpose::STANDARD.encode(&png), "mime_type": "image/png"},
    }))
}
