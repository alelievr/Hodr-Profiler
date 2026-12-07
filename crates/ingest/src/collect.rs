//! Live GPU Trace collection: `gpu_trace.launch_session` with `mode: "collect"`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use model::CollectRequest;
use ngfx_client::McpCall;
use serde_json::{Value, json};

use crate::{Error, Result};

/// Result of a live collection; the caller then imports `path`.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectOutcome {
    /// Path of the written `.ngfx-gputrace` (as Nsight reports it).
    pub path: String,
    /// Warnings reported by the collection (e.g. settings the target adjusted).
    pub warnings: Vec<String>,
    /// The applied `trace_configuration` reported by the target (`Value::Null` when absent).
    pub effective_config: Value,
    /// What `collect_verified` did to keep every metric sample (e.g. a recapture with fewer submits).
    pub notes: Vec<String>,
}

/// Text of Nsight's warning when the PM buffer filled up and the rest of the trace has no metrics.
pub const DROPPED_SAMPLES: &str = "sampling data was dropped";
/// Captures `collect_verified` makes at most before giving up.
const MAX_ATTEMPTS: u32 = 3;
/// A recapture keeps this fraction of what the dropped capture's buffer covered.
const RETRY_MARGIN: f64 = 0.85;
/// `launch_session` error code of a target that connected and then failed.
pub const TARGET_FAILED: &str = "gpu_trace_session_target_failed";
/// Its message when the driver refuses the PM buffer: ngfx-mcp answers `TARGET_FAILED` with "Periodic sampler: GPU
/// BeginSession failed status=NVPA_STATUS_ERROR" where the ngfx CLI prints `COUNTERS_UNAVAILABLE` (measured
/// 2026-12-06, Nsight 2026.4.1, 4295 MB at 16000 MB/s).
pub const BEGIN_SESSION_FAILED: &str = "BeginSession failed";
/// Nsight's text when the driver cannot start the GPU performance counters, also when it cannot allocate the PM
/// buffer (NV_ERR_NO_MEMORY in the PMA stream allocation): the buffer size, not only another profiler or permissions.
pub const COUNTERS_UNAVAILABLE: &str = "GPU Performance Counters unavailable";
/// Nsight's PM buffer cap, MB ("GPU PMA Buffer Size (MB) = 4294.9": 4 GiB).
const NSIGHT_MAX_PM_BUFFER_MB: f64 = 4294.9;
/// PM buffer sizes (MB) a collection tries in turn while the launch fails as a refused buffer does (`buffer_refused`):
/// Nsight's 4 GiB cap, then 2 GiB and 1 GiB.
pub const PM_BUFFER_STEPS_MB: [u32; 3] = [4295, 2147, 1074];
/// Nsight fills the PM buffer at about this fraction of `pm_bandwidth_limit` (docs/CONTRACT.md "PM buffer").
const PM_FILL_RATE: f64 = 0.8;
/// Index in `PM_BUFFER_STEPS_MB` of the largest buffer the driver accepted in this process: later collections start
/// there instead of paying the refused captures again.
static PM_BUFFER_STEP: AtomicUsize = AtomicUsize::new(0);

/// How much of a collected trace has PM samples.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coverage {
    /// End of the last PM sample, ns from the trace start.
    pub metrics_end_ns: f64,
    /// End of the trace, ns from the trace start.
    pub trace_end_ns: f64,
}

impl Coverage {
    pub fn fraction(&self) -> f64 {
        if self.trace_end_ns > 0.0 { (self.metrics_end_ns / self.trace_end_ns).clamp(0.0, 1.0) } else { 1.0 }
    }
}

fn dropped(warnings: &[String]) -> bool {
    warnings.iter().any(|w| w.contains(DROPPED_SAMPLES))
}

/// `duration_ms` that makes Nsight allocate a PM buffer of `buffer_mb` at `bandwidth_mb` MB/s (rounded up, so the
/// first step reaches Nsight's cap). `duration_ms` only sizes the buffer; the frame / submit limit stops the trace.
fn pm_duration_ms(bandwidth_mb: u32, buffer_mb: u32) -> u32 {
    let ms = (u64::from(buffer_mb) * 1000).div_ceil(u64::from(bandwidth_mb.max(1)));
    ms.clamp(u64::from(MIN_DURATION_MS), u64::from(MAX_DURATION_MS)) as u32
}

/// PM buffer Nsight allocates for `buffer_mb` at `bandwidth_mb` MB/s: min(bandwidth x duration, its cap), MB.
fn allocated_buffer_mb(bandwidth_mb: u32, buffer_mb: u32) -> f64 {
    (f64::from(bandwidth_mb) * f64::from(pm_duration_ms(bandwidth_mb, buffer_mb)) / 1000.0).min(NSIGHT_MAX_PM_BUFFER_MB)
}

/// Seconds of GPU time the PM buffer holds before Nsight drops samples.
fn buffer_seconds(bandwidth_mb: u32, buffer_mb: u32) -> f64 {
    allocated_buffer_mb(bandwidth_mb, buffer_mb) / (PM_FILL_RATE * f64::from(bandwidth_mb.max(1)))
}

/// "4295 MB", "4295 MB and 2160 MB": the buffers Nsight allocates for `sizes`.
fn mb_list(bandwidth_mb: u32, sizes: &[u32]) -> String {
    let v: Vec<String> = sizes.iter().map(|&s| format!("{:.0} MB", allocated_buffer_mb(bandwidth_mb, s))).collect();
    match v.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => v.join(""),
    }
}

/// Nsight's text of a launch failure that a refused PM buffer gives: the `TARGET_FAILED` tool error with
/// `BEGIN_SESSION_FAILED`, or any failure carrying `COUNTERS_UNAVAILABLE` (`parse_outcome`'s `failure.message`, a tool
/// error's message).
fn buffer_refused(e: &Error) -> Option<String> {
    match e {
        Error::Mcp(ngfx_client::Error::Tool { code, message, .. })
            if (code == TARGET_FAILED && message.contains(BEGIN_SESSION_FAILED)) || message.contains(COUNTERS_UNAVAILABLE) =>
        {
            Some(message.clone())
        }
        Error::Data(m) if m.contains(COUNTERS_UNAVAILABLE) => Some(m.strip_prefix("collect: ").unwrap_or(m).to_string()),
        _ => None,
    }
}

/// `collect` with the largest PM buffer the driver accepts: from the size `step` remembers down
/// `PM_BUFFER_STEPS_MB`, one launch per size while it fails as a refused buffer does (`buffer_refused`). Returns the
/// outcome and the size used (MB), records its step in `step`, and appends the refused sizes to `refused`. Fails
/// when every size is refused, naming the other causes of that failure.
fn collect_fitting(
    mcp: &mut dyn McpCall,
    req: &CollectRequest,
    output_dir: &Path,
    progress: &mut dyn FnMut(&str, u64, u64, &str),
    cancel: &AtomicBool,
    step: &AtomicUsize,
    refused: &mut Vec<u32>,
) -> Result<(CollectOutcome, u32)> {
    let bw = req.preset.pm_bandwidth_mb();
    let first = step.load(Ordering::Relaxed).min(PM_BUFFER_STEPS_MB.len() - 1);
    let mut tried: Vec<u32> = Vec::new();
    let mut nsight = String::new();
    for (i, &mb) in PM_BUFFER_STEPS_MB.iter().enumerate().skip(first) {
        let e = match collect(mcp, req, mb, output_dir, progress, cancel) {
            Ok(out) => {
                step.store(i, Ordering::Relaxed);
                return Ok((out, mb));
            }
            Err(e) => e,
        };
        let Some(text) = buffer_refused(&e) else { return Err(e) };
        let size = allocated_buffer_mb(bw, mb);
        log::warn!("collect: launch with a {size:.0} MB PM buffer failed: {text}");
        refused.push(mb);
        tried.push(mb);
        nsight = text;
        if let Some(&next) = PM_BUFFER_STEPS_MB.get(i + 1) {
            let next = allocated_buffer_mb(bw, next);
            let msg = format!("The driver refused the {size:.0} MB metric buffer: retrying with {next:.0} MB");
            progress("collect", 0, 0, &msg);
            // each retry on a fresh ngfx-mcp: it crashed on the launch after a failed one (measured 2026-12-06)
            mcp.restart()?;
        }
    }
    let smallest = allocated_buffer_mb(bw, PM_BUFFER_STEPS_MB[PM_BUFFER_STEPS_MB.len() - 1]);
    Err(Error::Data(format!(
        "Nsight could not start the GPU performance counters with a metric buffer of {} (Nsight: \"{nsight}\"). Either \
         the driver refused the metric buffer even at {smallest:.0} MB (the ngfx CLI reports it as \
         \"{COUNTERS_UNAVAILABLE}\"), another GPU profiling session holds the counters (close it, then collect again), or \
         access to the counters is restricted (NVIDIA Control Panel, Developer, Manage GPU Performance Counters: allow \
         access to all users).",
        mb_list(bw, &tried).replace(" and ", " or ")
    )))
}

/// Collect note for a capture whose PM buffer is below Nsight's cap: why, and how much GPU time it holds.
fn buffer_note(bandwidth_mb: u32, used_mb: u32, refused: &[u32]) -> String {
    let used = allocated_buffer_mb(bandwidth_mb, used_mb);
    let held = buffer_seconds(bandwidth_mb, used_mb);
    if refused.is_empty() {
        format!(
            "Captured with a {used:.0} MB metric buffer, the largest the driver accepted earlier in this session (Nsight's \
             maximum is {NSIGHT_MAX_PM_BUFFER_MB:.0} MB): it holds about {held:.2} s of GPU time at {bandwidth_mb} MB/s."
        )
    } else {
        format!(
            "Nsight could not start the GPU performance counters with a metric buffer of {} (refused by the driver, which \
             the ngfx CLI reports as \"{COUNTERS_UNAVAILABLE}\"), so the app was captured with {used:.0} MB, which holds \
             about {held:.2} s of GPU time at {bandwidth_mb} MB/s.",
            mb_list(bandwidth_mb, refused)
        )
    }
}

/// The request's stop condition (as `launch_args` resolves it) scaled by `factor`, at least 1.
fn scaled_limit(req: &CollectRequest, factor: f64) -> CollectRequest {
    let mut r = req.clone();
    let scale = |n: u32| ((f64::from(n) * factor).floor() as u32).max(1);
    match (req.limit_frames, req.limit_submits) {
        (Some(_), Some(s)) if req.trigger_type == "submit" => r.limit_submits = Some(scale(s)),
        (Some(f), _) => r.limit_frames = Some(scale(f)),
        (None, Some(s)) => r.limit_submits = Some(scale(s)),
        (None, None) => {}
    }
    r
}

fn limit_text(req: &CollectRequest) -> String {
    match (req.limit_frames, req.limit_submits) {
        (Some(_), Some(s)) if req.trigger_type == "submit" => format!("{s} submits"),
        (Some(f), _) => format!("{f} frames"),
        (None, Some(s)) => format!("{s} submits"),
        (None, None) => "no limit".into(),
    }
}

/// Open a collected trace and measure how far its PM samples reach (two sample_timings rows), then close it.
pub fn measure_coverage(mcp: &mut dyn McpCall, path: &str) -> Result<Coverage> {
    let opened = mcp.call("gpu_trace.open_trace", json!({ "path": path }))?;
    let tid = crate::need(crate::s(&opened, "trace_id"), "open_trace.trace_id")?.to_string();
    let r = (|| -> Result<Coverage> {
        let info = match opened.get("trace_info") {
            Some(i) if i.is_object() => i.clone(),
            _ => {
                let v = mcp.call("gpu_trace.get_trace_info", json!({ "trace_id": tid, "query": "summary" }))?;
                crate::need(v.get("trace_info").cloned(), "summary.trace_info")?
            }
        };
        let (t0, t1) = crate::need(crate::time_range(&info, "trace_time_range"), "trace_time_range")?;
        let q = |offset: u64| json!({ "trace_id": tid, "query": "sample_timings", "offset": offset, "limit": 1 });
        let first = mcp.call("gpu_trace.get_metric_data", q(0))?;
        let total = crate::u(&first, "total").unwrap_or(0);
        let metrics_end_ns = if total == 0 {
            0.0
        } else {
            let last = mcp.call("gpu_trace.get_metric_data", q(total - 1))?;
            let rec = last.get("records").and_then(Value::as_array).and_then(|a| a.first()).cloned().unwrap_or(Value::Null);
            crate::time_range(&rec, "time_range").map_or(0.0, |(_, e)| e)
        };
        Ok(Coverage { metrics_end_ns, trace_end_ns: (t1 - t0).max(0.0) })
    })();
    if let Err(e) = mcp.call("gpu_trace.close_trace", json!({ "trace_id": tid })) {
        log::warn!("collect: close_trace {tid}: {e}");
    }
    r
}

/// `collect`, then make sure the trace kept every PM sample. The PM buffer is the largest of `PM_BUFFER_STEPS_MB` the
/// driver accepts (`collect_fitting`: Nsight's 4 GiB cap, about 0.27-0.34 s of GPU time at 16000 MB/s, unless the
/// driver refuses it), and Nsight silently stops recording metrics when it is full. When that happens, the trace file
/// is deleted and the app is recaptured with the stop condition scaled to what the buffer covered (x 0.85), up to
/// `MAX_ATTEMPTS` captures; then the collection fails instead of returning a trace with missing metrics.
pub fn collect_verified(
    mcp: &mut dyn McpCall,
    req: &CollectRequest,
    output_dir: &Path,
    progress: &mut dyn FnMut(&str, u64, u64, &str),
    cancel: &AtomicBool,
) -> Result<CollectOutcome> {
    collect_verified_with(mcp, req, output_dir, progress, cancel, &PM_BUFFER_STEP)
}

/// `collect_verified` remembering the accepted PM buffer size in `step` (the process-wide `PM_BUFFER_STEP`, or a
/// test's own).
fn collect_verified_with(
    mcp: &mut dyn McpCall,
    req: &CollectRequest,
    output_dir: &Path,
    progress: &mut dyn FnMut(&str, u64, u64, &str),
    cancel: &AtomicBool,
    step: &AtomicUsize,
) -> Result<CollectOutcome> {
    let mut req = req.clone();
    let mut notes: Vec<String> = Vec::new();
    let mut refused: Vec<u32> = Vec::new();
    let bw = req.preset.pm_bandwidth_mb();
    for attempt in 1..=MAX_ATTEMPTS {
        let (mut out, buffer_mb) = collect_fitting(mcp, &req, output_dir, progress, cancel, step, &mut refused)?;
        let reduced = buffer_mb < PM_BUFFER_STEPS_MB[0];
        if !dropped(&out.warnings) {
            if reduced {
                notes.insert(0, buffer_note(bw, buffer_mb, &refused));
            }
            notes.extend(effective_config_notes(&req, &out.effective_config));
            out.notes = notes;
            return Ok(out);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        progress("collect", 0, 0, "Metrics were dropped: measuring how much of the trace they cover");
        let cov = measure_coverage(mcp, &out.path)?;
        let frac = cov.fraction();
        let next = scaled_limit(&req, frac * RETRY_MARGIN);
        let msg = format!(
            "Capture {attempt} with {} filled the {:.0} MB metric buffer: metrics cover {:.0}% ({:.1} of {:.1} ms)",
            limit_text(&req),
            allocated_buffer_mb(bw, buffer_mb),
            frac * 100.0,
            cov.metrics_end_ns / 1e6,
            cov.trace_end_ns / 1e6
        );
        log::warn!("collect: {msg}; deleting {}", out.path);
        if let Err(e) = std::fs::remove_file(&out.path) {
            log::warn!("collect: could not delete {}: {e}", out.path);
        }
        if attempt == MAX_ATTEMPTS || limit_text(&next) == limit_text(&req) {
            let hint = if req.preset.pc_samples_per_pm_interval_per_sm().is_some() {
                "lower the frame or submit count (PC samples share the PM buffer, so a shader-profiling capture holds \
                 fewer frames than a Metrics one)"
            } else {
                "lower the frame or submit count, or use the Timing preset (4000 MB/s holds about 4x longer)"
            };
            let why = if reduced {
                format!(" The buffer is below Nsight's {NSIGHT_MAX_PM_BUFFER_MB:.0} MB because the driver refused larger ones in this session.")
            } else {
                String::new()
            };
            return Err(Error::Data(format!("{msg}. Gave up after {attempt} captures: {hint}.{why}")));
        }
        notes.push(format!("{msg}; recaptured with {}.", limit_text(&next)));
        progress("collect", 0, 0, &format!("Recapturing with {} so every frame keeps its metrics", limit_text(&next)));
        req = next;
    }
    unreachable!("the loop returns on its last attempt")
}

/// What Nsight changed from the request, as the effective `trace_configuration` reports it: the per-line SASS
/// counters turned off ("The target may disable this setting with a warning") or a different PC sample count.
pub fn effective_config_notes(req: &CollectRequest, effective: &Value) -> Vec<String> {
    let arch = effective.get("architectures").and_then(|a| a.get(0)).unwrap_or(&Value::Null);
    let get = |k: &str| effective.get(k).or_else(|| arch.get(k));
    let mut out = Vec::new();
    if req.preset.per_line_sass_counters() && get("per_line_active_threads_per_warp").and_then(Value::as_bool) == Some(false) {
        out.push(
            "Nsight left the per-line SASS counters off (per_line_active_threads_per_warp: false): it collects them only when replaying a capture, so this live capture has no executed instructions or active threads per line and its timings are not perturbed."
                .to_string(),
        );
    }
    if let (Some(want), Some(got)) =
        (req.preset.pc_samples_per_pm_interval_per_sm(), get("pc_samples_per_pm_interval_per_sm").and_then(Value::as_u64))
    {
        if u64::from(want) != got {
            out.push(format!("Nsight applied {got} PC samples per PM interval per SM (requested {want})."));
        }
    }
    out
}

/// Architecture names `launch_session` accepts (`trace_configuration.architectures[].architecture`).
const KNOWN_ARCHITECTURES: &[&str] =
    &["Blackwell GB20x", "T25x GB20x", "Thor GB10B", "Ada", "Ampere GA10x", "Orin GA10B", "Turing"];
const DEFAULT_ARCHITECTURE: &str = "Blackwell GB20x";
/// Hardware event buffer (kB), the schema maximum.
const HES_BUFFER_KB: u32 = 10_000;
/// `duration_ms` schema range.
const MIN_DURATION_MS: u32 = 30;
const MAX_DURATION_MS: u32 = 10_000;

/// Launch `req.executable` under GPU Trace and collect one trace into `output_dir`, with a PM buffer of `pm_buffer_mb`
/// (sent as the `duration_ms` that sizes it at the preset's bandwidth). Blocks for the whole collection (40–60 s);
/// the MCP client's timeout and cancel flag must be set by the caller.
pub fn collect(
    mcp: &mut dyn McpCall,
    req: &CollectRequest,
    pm_buffer_mb: u32,
    output_dir: &Path,
    progress: &mut dyn FnMut(&str, u64, u64, &str),
    cancel: &AtomicBool,
) -> Result<CollectOutcome> {
    let check = || if cancel.load(Ordering::Relaxed) { Err(Error::Cancelled) } else { Ok(()) };
    check()?;
    progress("collect", 0, 3, "Querying GPU architectures");
    let archs = architectures(mcp);
    check()?;

    let file = output_file_name(&req.executable, std::time::SystemTime::now());
    let args = launch_args(req, pm_buffer_mb, output_dir, &archs, &file)?;
    progress("collect", 1, 3, &format!("Collecting {}", exe_stem(&req.executable)));
    let out = match mcp.call("gpu_trace.launch_session", args) {
        Ok(v) => v,
        Err(ngfx_client::Error::Cancelled) => return Err(Error::Cancelled),
        Err(e) => return Err(e.into()),
    };
    check()?;
    let outcome = parse_outcome(&out)?;
    progress("collect", 3, 3, &format!("Trace written: {}", outcome.path));
    Ok(outcome)
}

/// Architecture entries to send: every launch-schema architecture that `get_metric_sets` lists (only the
/// one matching the connected GPU is applied), or Blackwell when the query fails or lists none.
fn architectures(mcp: &mut dyn McpCall) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    match mcp.call("gpu_trace.get_metric_sets", json!({})) {
        Ok(v) => {
            for c in v.get("metric_configs").and_then(Value::as_array).into_iter().flatten() {
                if let Some(a) = c.get("architecture").and_then(Value::as_str) {
                    if KNOWN_ARCHITECTURES.contains(&a) && !out.iter().any(|x| x == a) {
                        out.push(a.to_string());
                    }
                }
            }
        }
        Err(e) => log::warn!("collect: get_metric_sets failed ({e}); defaulting to {DEFAULT_ARCHITECTURE}"),
    }
    if out.is_empty() {
        out.push(DEFAULT_ARCHITECTURE.to_string());
    }
    out
}

fn exe_stem(exe: &str) -> String {
    let n = exe.rsplit(['/', '\\']).next().unwrap_or(exe);
    match n.rfind('.') {
        Some(i) if i > 0 => n[..i].to_string(),
        _ => n.to_string(),
    }
}

/// `<exe stem>_YYYYMMDD-HHMMSS` (UTC).
fn output_file_name(exe: &str, now: std::time::SystemTime) -> String {
    let secs = now.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil-from-days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let stem = exe_stem(exe);
    let stem = if stem.is_empty() { "trace".to_string() } else { stem };
    format!("{stem}_{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn launch_args(req: &CollectRequest, pm_buffer_mb: u32, output_dir: &Path, archs: &[String], output_file: &str) -> Result<Value> {
    if req.executable.trim().is_empty() {
        return Err(Error::Data("collect: no executable".into()));
    }
    let bw = req.preset.pm_bandwidth_mb();
    let architectures: Vec<Value> = archs
        .iter()
        .map(|a| {
            let mut e = json!({
                "architecture": a,
                "real_time_shader_profiler": true,
                "pm_bandwidth_limit": bw,
                "allocated_hes_buffer_memory_kb": HES_BUFFER_KB,
            });
            // Shader profiling preset: the most PC samples and the per-line SASS counters. Multi-pass metrics and
            // metric sets stay at the architecture default (Blackwell has one set and no multi-pass).
            if let Some(n) = req.preset.pc_samples_per_pm_interval_per_sm() {
                e["pc_samples_per_pm_interval_per_sm"] = json!(n);
            }
            if req.preset.per_line_sass_counters() {
                e["per_line_active_threads_per_warp"] = json!(true);
            }
            e
        })
        .collect();
    let trigger = match req.trigger_type.as_str() {
        "frame" => json!({ "type": "frame", "frame": req.trigger_value }),
        "submit" => json!({ "type": "submit", "submit": req.trigger_value }),
        "timer" => json!({ "type": "timer", "delay_ms": req.trigger_value }),
        other => return Err(Error::Data(format!("collect: unknown trigger type \"{other}\""))),
    };
    let duration_ms = pm_duration_ms(bw, pm_buffer_mb);
    let mut cfg = json!({ "architectures": architectures, "trigger": trigger, "duration_ms": duration_ms });
    // Exactly one stop condition; with both given, the one matching the trigger kind wins.
    let limit = match (req.limit_frames, req.limit_submits) {
        (Some(_), Some(s)) if req.trigger_type == "submit" => ("limit_submits", s.max(1)),
        (Some(f), _) => ("limit_frames", f.max(1)),
        (None, Some(s)) => ("limit_submits", s.max(1)),
        (None, None) => return Err(Error::Data("collect: limit_frames or limit_submits is required".into())),
    };
    cfg[limit.0] = json!(limit.1);
    let mut args = json!({
        "mode": "collect",
        "executable": req.executable,
        "arguments": req.arguments,
        "output_dir": output_dir.to_string_lossy(),
        "output_file": output_file,
        "hide_console": true,
        "trace_configuration": cfg,
    });
    if let Some(wd) = req.working_dir.as_deref().filter(|w| !w.trim().is_empty()) {
        args["working_dir"] = json!(wd);
    }
    Ok(args)
}

fn parse_outcome(out: &Value) -> Result<CollectOutcome> {
    if let Some(fail) = out.get("failure") {
        let msg = fail.get("message").and_then(Value::as_str).unwrap_or("collection failed");
        return Err(Error::Data(format!("collect: {msg}")));
    }
    let path = out
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| Error::Data("collect: launch_session returned no trace path".into()))?
        .to_string();
    let warnings = out
        .get("warnings")
        .and_then(Value::as_array)
        .map(|w| w.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let effective_config = out.get("trace_configuration").cloned().unwrap_or(Value::Null);
    Ok(CollectOutcome { path, warnings, effective_config, notes: Vec::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::CollectPreset;
    use std::time::{Duration, UNIX_EPOCH};

    fn req() -> CollectRequest {
        CollectRequest {
            executable: "C:\\apps\\app.exe".into(),
            arguments: vec!["--scene".into(), "x.json".into()],
            working_dir: Some("C:\\apps".into()),
            trigger_type: "submit".into(),
            trigger_value: 2000,
            limit_frames: None,
            limit_submits: Some(1500),
            preset: CollectPreset::Metrics,
        }
    }

    #[test]
    fn file_name_has_stem_and_utc_timestamp() {
        // 2026-11-19 14:03:05 UTC
        let t = UNIX_EPOCH + Duration::from_secs(1_795_096_985);
        assert_eq!(output_file_name("C:/x/app.exe", t), "app_20261119-140305");
    }

    struct Fake {
        calls: Vec<(String, Value)>,
        sets: Option<Value>,
    }
    impl McpCall for Fake {
        fn call(&mut self, tool: &str, args: Value) -> ngfx_client::Result<Value> {
            self.calls.push((tool.to_string(), args));
            match tool {
                "gpu_trace.get_metric_sets" => self.sets.clone().ok_or(ngfx_client::Error::Tool {
                    code: "x".into(),
                    message: "no".into(),
                    payload: json!({}),
                }),
                _ => Ok(json!({
                    "session_id": "s", "path": "C:\\out\\app_1.ngfx-gputrace", "connection_port": 1,
                    "process_id": 2, "trace_duration_us": 3, "effective_configuration_available": true,
                    "warnings": ["w1"], "trace_configuration": {"pm_bandwidth_limit": 16000}
                })),
            }
        }
    }

    #[test]
    fn launch_session_args() {
        let mut f = Fake {
            calls: vec![],
            sets: Some(json!({"metric_configs": [{"architecture": "Ada"}, {"architecture": "Blackwell GB20x"}, {"architecture": "Weird"}]})),
        };
        let cancel = AtomicBool::new(false);
        let out = collect(&mut f, &req(), PM_BUFFER_STEPS_MB[0], Path::new("C:\\out"), &mut |_, _, _, _| {}, &cancel).unwrap();
        assert_eq!(out.path, "C:\\out\\app_1.ngfx-gputrace");
        assert_eq!(out.warnings, vec!["w1".to_string()]);
        assert_eq!(out.effective_config["pm_bandwidth_limit"], 16000);
        let (tool, a) = &f.calls[1];
        assert_eq!(tool, "gpu_trace.launch_session");
        assert_eq!(a["mode"], "collect");
        assert_eq!(a["working_dir"], "C:\\apps");
        assert_eq!(a["output_dir"], "C:\\out");
        assert!(a["output_file"].as_str().unwrap().starts_with("app_"));
        let cfg = &a["trace_configuration"];
        assert_eq!(cfg["limit_submits"], 1500);
        assert!(cfg.get("limit_frames").is_none());
        assert_eq!(cfg["trigger"], json!({"type": "submit", "submit": 2000}));
        let archs: Vec<&str> = cfg["architectures"].as_array().unwrap().iter().map(|x| x["architecture"].as_str().unwrap()).collect();
        assert_eq!(archs, vec!["Ada", "Blackwell GB20x"]);
        assert_eq!(cfg["architectures"][0]["pm_bandwidth_limit"], 16000);
        // 4295 MB / 16000 MB/s = 268.4 ms, rounded up: Nsight caps 4304 MB at 4294.9
        assert_eq!(cfg["duration_ms"], 269);
    }

    #[test]
    fn buffer_sizes_become_durations() {
        let ms = |bw, mb| pm_duration_ms(bw, mb);
        assert_eq!([ms(16000, 4295), ms(16000, 2147), ms(16000, 1074)], [269, 135, 68]);
        assert_eq!([ms(4000, 4295), ms(4000, 2147), ms(4000, 1074)], [1074, 537, 269]);
        assert_eq!(allocated_buffer_mb(16000, 4295), NSIGHT_MAX_PM_BUFFER_MB);
        assert_eq!(allocated_buffer_mb(16000, 2147), 2160.0);
        assert_eq!(mb_list(16000, &PM_BUFFER_STEPS_MB), "4295 MB, 2160 MB and 1088 MB");
        // 2160 MB filled at 0.8 x 16000 MB/s
        assert!((buffer_seconds(16000, 2147) - 0.16875).abs() < 1e-9);
    }

    /// Fake whose first `drops` captures report dropped samples; the opened trace's samples end at
    /// `cover` x 10 ms of a 10 ms trace. A launch whose PM buffer (bandwidth x `duration_ms`) exceeds
    /// `max_buffer_mb` fails as a refused buffer does (ngfx-mcp's error, payload measured 2026-12-06).
    struct Dropper {
        drops: u32,
        cover: f64,
        max_buffer_mb: f64,
        launches: Vec<Value>,
        captures: u32,
        closed: u32,
        restarts: u32,
    }
    impl Dropper {
        fn new(drops: u32, cover: f64) -> Self {
            Dropper { drops, cover, max_buffer_mb: f64::INFINITY, launches: vec![], captures: 0, closed: 0, restarts: 0 }
        }
        fn refusing_above(mut self, mb: f64) -> Self {
            self.max_buffer_mb = mb;
            self
        }
        /// PM buffer (MB) each launch asked for.
        fn buffers(&self) -> Vec<f64> {
            self.launches
                .iter()
                .map(|c| c["architectures"][0]["pm_bandwidth_limit"].as_f64().unwrap() * c["duration_ms"].as_f64().unwrap() / 1000.0)
                .collect()
        }
    }
    impl McpCall for Dropper {
        fn call(&mut self, tool: &str, args: Value) -> ngfx_client::Result<Value> {
            match tool {
                "gpu_trace.get_metric_sets" => Ok(json!({"metric_configs": []})),
                "gpu_trace.launch_session" => {
                    self.launches.push(args["trace_configuration"].clone());
                    if self.buffers().last().is_some_and(|&b| b.min(NSIGHT_MAX_PM_BUFFER_MB) > self.max_buffer_mb) {
                        let message = "Periodic sampler: GPU BeginSession failed status=NVPA_STATUS_ERROR";
                        return Err(ngfx_client::Error::Tool {
                            code: TARGET_FAILED.into(),
                            message: message.into(),
                            payload: json!({"error_code": TARGET_FAILED, "message": message}),
                        });
                    }
                    self.captures += 1;
                    let w: Vec<&str> = if self.captures <= self.drops {
                        vec!["Some periodic sampling data was dropped due to running out of resources."]
                    } else {
                        vec![]
                    };
                    Ok(json!({"path": "C:\\nonexistent\\t.ngfx-gputrace", "warnings": w}))
                }
                "gpu_trace.open_trace" => {
                    Ok(json!({"trace_id": "t1", "trace_info": {"trace_time_range": {"start_ns": 0.0, "end_ns": 1.0e7}}}))
                }
                "gpu_trace.get_metric_data" => {
                    let end = self.cover * 1.0e7;
                    Ok(json!({"total": 50, "records": [{"time_range": {"start_ns": end - 6000.0, "end_ns": end}}]}))
                }
                "gpu_trace.close_trace" => {
                    self.closed += 1;
                    Ok(json!({}))
                }
                other => panic!("unexpected {other}"),
            }
        }

        fn restart(&mut self) -> ngfx_client::Result<()> {
            self.restarts += 1;
            Ok(())
        }
    }

    /// `collect_verified` with its own remembered PM buffer size (the process-wide one is shared by parallel tests).
    fn verified(
        mcp: &mut dyn McpCall,
        req: &CollectRequest,
        output_dir: &Path,
        progress: &mut dyn FnMut(&str, u64, u64, &str),
        cancel: &AtomicBool,
    ) -> Result<CollectOutcome> {
        collect_verified_with(mcp, req, output_dir, progress, cancel, &AtomicUsize::new(0))
    }

    #[test]
    fn verified_collect_recaptures_with_fewer_submits_after_a_drop() {
        let mut f = Dropper::new(1, 0.27);
        let cancel = AtomicBool::new(false);
        let out = verified(&mut f, &req(), Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap();
        assert_eq!(f.launches.len(), 2);
        assert_eq!(f.launches[0]["limit_submits"], 1500);
        // 1500 x 0.27 x 0.85 = 344.25
        assert_eq!(f.launches[1]["limit_submits"], 344);
        assert_eq!(f.closed, 1);
        assert_eq!(out.notes.len(), 1);
        assert!(out.notes[0].contains("27%") && out.notes[0].contains("344 submits"), "{}", out.notes[0]);
    }

    #[test]
    fn verified_collect_fails_instead_of_keeping_dropped_metrics() {
        let mut f = Dropper::new(99, 0.5);
        let cancel = AtomicBool::new(false);
        let e = verified(&mut f, &req(), Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap_err();
        assert_eq!(f.launches.len(), MAX_ATTEMPTS as usize);
        assert!(e.to_string().contains("Gave up after 3 captures"), "{e}");
    }

    #[test]
    fn verified_collect_scales_frames_too() {
        let mut f = Dropper::new(1, 0.5);
        let mut r = req();
        r.trigger_type = "frame".into();
        r.limit_frames = Some(100);
        r.limit_submits = None;
        let cancel = AtomicBool::new(false);
        verified(&mut f, &r, Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap();
        assert_eq!(f.launches[1]["limit_frames"], 42);
    }

    #[test]
    fn defaults_to_blackwell_and_honours_cancel() {
        let mut f = Fake { calls: vec![], sets: None };
        let mut r = req();
        r.preset = CollectPreset::Timing;
        r.trigger_type = "frame".into();
        r.limit_frames = Some(3);
        let cancel = AtomicBool::new(false);
        collect(&mut f, &r, PM_BUFFER_STEPS_MB[0], Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap();
        let cfg = &f.calls[1].1["trace_configuration"];
        assert_eq!(cfg["architectures"][0]["architecture"], "Blackwell GB20x");
        assert_eq!(cfg["architectures"][0]["pm_bandwidth_limit"], 4000);
        assert_eq!(cfg["duration_ms"], 1074);
        assert_eq!(cfg["limit_frames"], 3);
        assert!(cfg.get("limit_submits").is_none());
        cancel.store(true, Ordering::Relaxed);
        assert!(matches!(collect(&mut f, &r, PM_BUFFER_STEPS_MB[0], Path::new("out"), &mut |_, _, _, _| {}, &cancel), Err(Error::Cancelled)));
    }

    #[test]
    fn shader_profiling_preset_turns_on_every_shader_option() {
        let mut f = Fake { calls: vec![], sets: None };
        let mut r = req();
        r.preset = CollectPreset::ShaderProfiling;
        let cancel = AtomicBool::new(false);
        collect(&mut f, &r, PM_BUFFER_STEPS_MB[0], Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap();
        let a = &f.calls[1].1["trace_configuration"]["architectures"][0];
        assert_eq!(a["real_time_shader_profiler"], true);
        assert_eq!(a["per_line_active_threads_per_warp"], true);
        assert_eq!(a["pc_samples_per_pm_interval_per_sm"], model::SHADER_PROFILING_PC_SAMPLES);
        assert_eq!(a["pm_bandwidth_limit"], CollectPreset::ShaderProfiling.pm_bandwidth_mb());
        assert!(a.get("multi_pass_metrics").is_none() && a.get("metric_set").is_none());
        // the other presets send none of them
        let mut f = Fake { calls: vec![], sets: None };
        collect(&mut f, &req(), PM_BUFFER_STEPS_MB[0], Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap();
        let a = &f.calls[1].1["trace_configuration"]["architectures"][0];
        assert!(a.get("per_line_active_threads_per_warp").is_none() && a.get("pc_samples_per_pm_interval_per_sm").is_none());
    }

    #[test]
    fn effective_config_changes_become_notes() {
        let mut r = req();
        r.preset = CollectPreset::ShaderProfiling;
        let n = model::SHADER_PROFILING_PC_SAMPLES;
        assert!(effective_config_notes(&r, &json!({"per_line_active_threads_per_warp": true, "pc_samples_per_pm_interval_per_sm": n})).is_empty());
        let notes = effective_config_notes(&r, &json!({"per_line_active_threads_per_warp": false, "pc_samples_per_pm_interval_per_sm": 7}));
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("left the per-line SASS counters off") && notes[0].contains("replaying"));
        assert!(notes[1].contains("applied 7 PC samples"));
        // nested under architectures (older outcome shape) and the Metrics preset (nothing requested)
        assert_eq!(effective_config_notes(&r, &json!({"architectures": [{"per_line_active_threads_per_warp": false}]})).len(), 1);
        assert!(effective_config_notes(&req(), &json!({"per_line_active_threads_per_warp": false})).is_empty());
    }

    #[test]
    fn shader_profiling_drop_recaptures_and_names_pc_samples() {
        let mut r = req();
        r.preset = CollectPreset::ShaderProfiling;
        let cancel = AtomicBool::new(false);
        let mut f = Dropper::new(1, 0.5);
        verified(&mut f, &r, Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap();
        assert_eq!(f.launches.len(), 2);
        assert_eq!(f.launches[1]["architectures"][0]["per_line_active_threads_per_warp"], true);
        let mut f = Dropper::new(9, 0.5);
        let e = verified(&mut f, &r, Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap_err();
        assert!(e.to_string().contains("PC samples share the PM buffer"), "{e}");
    }

    fn durations(f: &Dropper) -> Vec<u64> {
        f.launches.iter().map(|c| c["duration_ms"].as_u64().unwrap()).collect()
    }

    #[test]
    fn refused_buffer_is_retried_smaller_and_remembered() {
        let cancel = AtomicBool::new(false);
        let step = AtomicUsize::new(0);
        let mut f = Dropper::new(0, 1.0).refusing_above(3000.0);
        let mut msgs: Vec<String> = Vec::new();
        let out =
            collect_verified_with(&mut f, &req(), Path::new("out"), &mut |_, _, _, m| msgs.push(m.into()), &cancel, &step).unwrap();
        // 4295 MB refused, then 2160 MB on a fresh ngfx-mcp
        assert_eq!(durations(&f), vec![269, 135]);
        assert_eq!(f.restarts, 1);
        assert_eq!(step.load(Ordering::Relaxed), 1);
        assert_eq!(out.notes.len(), 1, "{:?}", out.notes);
        let n = &out.notes[0];
        assert!(n.contains("4295 MB") && n.contains(COUNTERS_UNAVAILABLE) && n.contains("captured with 2160 MB"), "{n}");
        // 2160 MB / (0.8 x 16000 MB/s)
        assert!(n.contains("about 0.17 s of GPU time at 16000 MB/s"), "{n}");
        assert!(msgs.iter().any(|m| m.contains("retrying with 2160 MB")), "{msgs:?}");

        // the next collection starts at the size the driver accepted
        let mut f = Dropper::new(0, 1.0).refusing_above(3000.0);
        let out = collect_verified_with(&mut f, &req(), Path::new("out"), &mut |_, _, _, _| {}, &cancel, &step).unwrap();
        assert_eq!(durations(&f), vec![135]);
        assert_eq!(f.restarts, 0);
        assert!(out.notes[0].contains("2160 MB metric buffer") && out.notes[0].contains("earlier in this session"), "{:?}", out.notes);
    }

    #[test]
    fn every_buffer_refused_names_the_possible_causes() {
        let cancel = AtomicBool::new(false);
        let step = AtomicUsize::new(0);
        let mut f = Dropper::new(0, 1.0).refusing_above(0.0);
        let e = collect_verified_with(&mut f, &req(), Path::new("out"), &mut |_, _, _, _| {}, &cancel, &step).unwrap_err().to_string();
        assert_eq!(durations(&f), vec![269, 135, 68]);
        // a restart before each retry, none after the last refusal
        assert_eq!(f.restarts, 2);
        assert!(e.contains("4295 MB, 2160 MB or 1088 MB") && e.contains("GPU BeginSession failed status=NVPA_STATUS_ERROR"), "{e}");
        assert!(e.contains("refused the metric buffer even at 1088 MB") && e.contains("another GPU profiling session"), "{e}");
        assert!(e.contains("Manage GPU Performance Counters"), "{e}");
        // nothing was accepted: the next collection tries 4 GiB again
        assert_eq!(step.load(Ordering::Relaxed), 0);
    }

    /// Fake whose launch always answers `answer`.
    struct Answer {
        answer: fn() -> ngfx_client::Result<Value>,
        launches: u32,
    }
    impl McpCall for Answer {
        fn call(&mut self, tool: &str, _: Value) -> ngfx_client::Result<Value> {
            match tool {
                "gpu_trace.get_metric_sets" => Ok(json!({"metric_configs": []})),
                "gpu_trace.launch_session" => {
                    self.launches += 1;
                    (self.answer)()
                }
                other => panic!("unexpected {other}"),
            }
        }
    }

    #[test]
    fn only_a_refused_buffer_shrinks_it() {
        let cancel = AtomicBool::new(false);
        // an app that exits before Nsight connects (measured: a crash at start-up) is not a buffer problem
        let connection = || {
            let message = "Timed out connecting to the GPU Trace target.";
            let payload = json!({"connection_port": 65234, "connection_timeout_ms": 60000, "error_code": "gpu_trace_session_connection_failed", "message": message});
            Err(ngfx_client::Error::Tool { code: "gpu_trace_session_connection_failed".into(), message: message.into(), payload })
        };
        let mut f = Answer { answer: connection, launches: 0 };
        let e = verified(&mut f, &req(), Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap_err();
        assert_eq!(f.launches, 1);
        assert!(e.to_string().contains("Timed out connecting"), "{e}");
        let other_target_error =
            || Err(ngfx_client::Error::Tool { code: TARGET_FAILED.into(), message: "target crashed".into(), payload: json!({}) });
        let mut f = Answer { answer: other_target_error, launches: 0 };
        verified(&mut f, &req(), Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap_err();
        assert_eq!(f.launches, 1);
        // the counters text in a failure payload is a refused buffer too
        let failure = || Ok(json!({"failure": {"message": "TARGET ERROR: GPU Performance Counters unavailable. Please close any existing GPU profiling sessions"}}));
        let mut f = Answer { answer: failure, launches: 0 };
        let e = verified(&mut f, &req(), Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap_err();
        assert_eq!(f.launches, 3);
        assert!(e.to_string().contains("(Nsight: \"TARGET ERROR: GPU Performance Counters unavailable."), "{e}");
    }

    #[test]
    fn smaller_buffer_composes_with_dropped_sample_recaptures() {
        let cancel = AtomicBool::new(false);
        // 4295 MB refused; the 2160 MB capture drops at 50%, so the recapture keeps 1500 x 0.5 x 0.85 = 637 submits
        let mut f = Dropper::new(1, 0.5).refusing_above(3000.0);
        let out = verified(&mut f, &req(), Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap();
        assert_eq!(durations(&f), vec![269, 135, 135]);
        assert_eq!(f.launches[2]["limit_submits"], 637);
        assert_eq!(out.notes.len(), 2, "{:?}", out.notes);
        assert!(out.notes[0].contains("captured with 2160 MB"), "{}", out.notes[0]);
        assert!(out.notes[1].contains("Capture 1 with 1500 submits filled the 2160 MB metric buffer"), "{}", out.notes[1]);
        assert!(out.notes[1].contains("recaptured with 637 submits"), "{}", out.notes[1]);

        // the refused launch does not use up the capture budget, and the give-up says why the buffer is smaller
        let mut f = Dropper::new(99, 0.5).refusing_above(3000.0);
        let e = verified(&mut f, &req(), Path::new("out"), &mut |_, _, _, _| {}, &cancel).unwrap_err().to_string();
        assert_eq!(durations(&f), vec![269, 135, 135, 135]);
        assert!(e.contains("Capture 3 with") && e.contains("Gave up after 3 captures"), "{e}");
        assert!(e.contains("driver refused larger ones"), "{e}");
    }
}
