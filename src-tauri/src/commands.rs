//! Tauri commands (docs/CONTRACT.md "Tauri commands"). All are async: store work goes to the blocking
//! pool, jobs to the job runner, so the main thread never waits. Errors reach the UI as strings.

use std::sync::Arc;
use std::time::Instant;

use model::{
    ActionStalls, ApiEventPage, CategoryDef, CollectRequest, EnvelopeSource, ImportOptions, MetricKey, OccupancyShader,
    PassBreakdown, PassFrameValue, PassStats, SeriesEnvelope, RangeCycles, ShaderBreakdown, StallScale, StallType, TraceDetail,
    TraceId, TraceMeta,
};
use tauri::State;
use tauri::ipc::Response;

use crate::backend::Backend;
use crate::jobs::JobSpec;
use crate::settings::Settings;

type CmdResult<T> = Result<T, String>;
type B<'a> = State<'a, Arc<Backend>>;

/// Run `f` on the blocking pool (concurrently with other reads, each on a pooled DuckDB connection); log
/// slow calls, and any wait for a blocking thread (which would mean the reads queue in the backend).
async fn blocking<T: Send + 'static>(name: &'static str, f: impl FnOnce() -> CmdResult<T> + Send + 'static) -> CmdResult<T> {
    let t = Instant::now();
    let r = tauri::async_runtime::spawn_blocking(move || {
        let queued = t.elapsed().as_secs_f64() * 1e3;
        if queued > 5.0 {
            log::info!("{name} waited {queued:.1} ms for a blocking thread");
        }
        f()
    })
    .await
    .map_err(|e| format!("{name}: internal error: {e}"))?;
    let ms = t.elapsed().as_secs_f64() * 1e3;
    match &r {
        Err(e) => log::warn!("{name} failed after {ms:.1} ms: {e}"),
        Ok(_) if ms > 100.0 => log::info!("{name} took {ms:.1} ms"),
        Ok(_) => log::debug!("{name} took {ms:.1} ms"),
    }
    r
}

#[tauri::command]
pub async fn list_traces(b: B<'_>) -> CmdResult<Vec<TraceMeta>> {
    let b = Arc::clone(&b);
    blocking("list_traces", move || b.list_traces()).await
}

#[tauri::command]
pub async fn get_trace_detail(b: B<'_>, trace_id: TraceId) -> CmdResult<TraceDetail> {
    let b = Arc::clone(&b);
    blocking("get_trace_detail", move || b.trace_detail(trace_id)).await
}

/// Raw bytes (an `ArrayBuffer` on the JS side), no JSON encoding.
#[tauri::command]
pub async fn get_actions_packed(b: B<'_>, trace_id: TraceId) -> CmdResult<Response> {
    let b = Arc::clone(&b);
    blocking("get_actions_packed", move || b.actions_packed(trace_id)).await.map(Response::new)
}

/// Raw bytes, `model::RANGE_RECORD_BYTES` per queue range in id order.
#[tauri::command]
pub async fn get_ranges_packed(b: B<'_>, trace_id: TraceId) -> CmdResult<Response> {
    let b = Arc::clone(&b);
    blocking("get_ranges_packed", move || b.ranges_packed(trace_id)).await.map(Response::new)
}

#[tauri::command]
pub async fn get_api_events(b: B<'_>, trace_id: TraceId, offset: u32, limit: u32) -> CmdResult<ApiEventPage> {
    let b = Arc::clone(&b);
    blocking("get_api_events", move || b.api_events(trace_id, offset, limit)).await
}

#[tauri::command]
pub async fn find_api_event(b: B<'_>, trace_id: TraceId, action_id: Option<u32>, range_id: Option<u32>) -> CmdResult<Option<u32>> {
    let b = Arc::clone(&b);
    blocking("find_api_event", move || b.find_api_event(trace_id, action_id, range_id)).await
}

#[tauri::command]
pub async fn get_series(b: B<'_>, trace_id: TraceId, key: MetricKey, t0: f64, t1: f64, buckets: u32) -> CmdResult<SeriesEnvelope> {
    let b = Arc::clone(&b);
    blocking("get_series", move || b.series(trace_id, key, t0, t1, buckets)).await
}

#[tauri::command]
pub async fn get_pass_stats(
    b: B<'_>,
    trace_id: TraceId,
    frame_start: Option<u32>,
    frame_end: Option<u32>,
    keys: Vec<MetricKey>,
    window_start_ns: Option<f64>,
    window_end_ns: Option<f64>,
) -> CmdResult<Vec<PassStats>> {
    let b = Arc::clone(&b);
    let window = store::window_of(window_start_ns, window_end_ns);
    blocking("get_pass_stats", move || b.pass_stats(trace_id, frame_start, frame_end, window, &keys)).await
}

#[tauri::command]
pub async fn get_pass_frames(
    b: B<'_>,
    trace_id: TraceId,
    pass_key: u32,
    key: Option<MetricKey>,
    frame_start: Option<u32>,
    frame_end: Option<u32>,
    window_start_ns: Option<f64>,
    window_end_ns: Option<f64>,
) -> CmdResult<Vec<PassFrameValue>> {
    let b = Arc::clone(&b);
    let window = store::window_of(window_start_ns, window_end_ns);
    blocking("get_pass_frames", move || b.pass_frames(trace_id, pass_key, key, frame_start, frame_end, window)).await
}

#[tauri::command]
pub async fn import_trace(b: B<'_>, path: String, options: Option<ImportOptions>) -> CmdResult<u64> {
    let path = path.trim().trim_matches('"').to_string();
    if path.is_empty() {
        return Err("No trace file given.".into());
    }
    Ok(b.enqueue(JobSpec::Import { path, options: options.unwrap_or_default() }))
}

#[tauri::command]
pub async fn collect_trace(b: B<'_>, request: CollectRequest, options: Option<ImportOptions>) -> CmdResult<u64> {
    if request.executable.trim().is_empty() {
        return Err("No executable given.".into());
    }
    Ok(b.enqueue(JobSpec::Collect { request, options: options.unwrap_or_default() }))
}

/// Queue the SM breakdown analysis of a stored trace (job kind "analyze"); returns the job id. Without a window:
/// the default window (the first `frames` covered frames). With `t0Ns`/`t1Ns` and/or `frameStart`/`frameEnd`: that
/// window (their intersection when both). A queued or running analyze job of the trace that already covers the
/// request is returned instead of a new one.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn analyze_trace(
    b: B<'_>,
    trace_id: TraceId,
    frames: Option<u32>,
    t0_ns: Option<f64>,
    t1_ns: Option<f64>,
    frame_start: Option<u32>,
    frame_end: Option<u32>,
) -> CmdResult<u64> {
    let b = Arc::clone(&b);
    let span = t0_ns.zip(t1_ns);
    let frame_range = match (frame_start, frame_end) {
        (None, None) => None,
        (a, b) => Some((a.unwrap_or(0), b.unwrap_or(u32::MAX))),
    };
    blocking("analyze_trace", move || b.analyze_trace_in(trace_id, frames, span, frame_range)).await
}

/// What analysing `[t0Ns, t1Ns)` would cost (`model::AnalysisEstimate`; store reads only). With `budgetMs` the
/// window's end moves earlier until the estimate fits (`capped`).
#[tauri::command]
pub async fn estimate_analysis(b: B<'_>, trace_id: TraceId, t0_ns: f64, t1_ns: f64, budget_ms: Option<f64>) -> CmdResult<model::AnalysisEstimate> {
    let b = Arc::clone(&b);
    blocking("estimate_analysis", move || b.estimate_analysis(trace_id, t0_ns, t1_ns, budget_ms)).await
}

#[tauri::command]
pub async fn get_categories(b: B<'_>) -> CmdResult<Vec<CategoryDef>> {
    Ok(b.categories())
}

#[tauri::command]
pub async fn get_stall_types(b: B<'_>, trace_id: TraceId) -> CmdResult<Vec<StallType>> {
    let b = Arc::clone(&b);
    blocking("get_stall_types", move || b.stall_types(trace_id)).await
}

/// How the trace's PM stall metrics become cycles (SM count, clock, units of the "stalls" lanes).
#[tauri::command]
pub async fn get_stall_scale(b: B<'_>, trace_id: TraceId) -> CmdResult<StallScale> {
    let b = Arc::clone(&b);
    blocking("get_stall_scale", move || b.stall_scale(trace_id)).await
}

/// SM cycles of all work in a time range from the PM series (stalls, issuing, pipes).
#[tauri::command]
pub async fn get_range_stall_cycles(b: B<'_>, trace_id: TraceId, t0_ns: f64, t1_ns: f64) -> CmdResult<RangeCycles> {
    let b = Arc::clone(&b);
    blocking("get_range_stall_cycles", move || b.range_stall_cycles(trace_id, t0_ns, t1_ns)).await
}

/// Memory analysis (docs/MEMORY_ANALYSIS.md) of a pass over a frame range (`passKey`), or of `[t0Ns, t1Ns)`.
#[tauri::command]
pub async fn get_memory_analysis(
    b: B<'_>,
    trace_id: TraceId,
    pass_key: Option<u32>,
    frame_start: Option<u32>,
    frame_end: Option<u32>,
    t0_ns: Option<f64>,
    t1_ns: Option<f64>,
    window_start_ns: Option<f64>,
    window_end_ns: Option<f64>,
) -> CmdResult<model::MemoryAnalysis> {
    let window = store::window_of(window_start_ns, window_end_ns);
    let scope = match (pass_key, t0_ns, t1_ns) {
        (Some(pass_key), _, _) => store::MemoryScope::Pass { pass_key, frames: frame_start.zip(frame_end), window },
        (None, Some(t0), Some(t1)) => store::MemoryScope::Range { t0, t1 },
        _ => return Err("get_memory_analysis needs passKey, or t0Ns and t1Ns.".into()),
    };
    let b = Arc::clone(&b);
    blocking("get_memory_analysis", move || b.memory_analysis(trace_id, scope)).await
}

#[tauri::command]
pub async fn get_pass_breakdown(
    b: B<'_>,
    trace_id: TraceId,
    pass_key: u32,
    frame_start: Option<u32>,
    frame_end: Option<u32>,
    window_start_ns: Option<f64>,
    window_end_ns: Option<f64>,
    slice_start: Option<f64>,
    slice_end: Option<f64>,
) -> CmdResult<PassBreakdown> {
    let b = Arc::clone(&b);
    let window = store::window_of(window_start_ns, window_end_ns);
    let slice = slice_start.zip(slice_end);
    blocking("get_pass_breakdown", move || b.pass_breakdown(trace_id, pass_key, frame_start, frame_end, window, slice)).await
}

#[tauri::command]
pub async fn get_action_stalls(b: B<'_>, trace_id: TraceId, action_id: u32) -> CmdResult<ActionStalls> {
    let b = Arc::clone(&b);
    blocking("get_action_stalls", move || b.action_stalls(trace_id, action_id)).await
}

/// "Shaders in flight": shaders with occupancy data, in shader index order (the category's series).
#[tauri::command]
pub async fn get_occupancy_shaders(b: B<'_>, trace_id: TraceId) -> CmdResult<Vec<OccupancyShader>> {
    let b = Arc::clone(&b);
    blocking("get_occupancy_shaders", move || b.occupancy_shaders(trace_id)).await
}

/// One shader (selected in "Shaders in flight") over a frame range.
#[tauri::command]
pub async fn get_shader_breakdown(
    b: B<'_>,
    trace_id: TraceId,
    shader_index: u32,
    frame_start: Option<u32>,
    frame_end: Option<u32>,
    window_start_ns: Option<f64>,
    window_end_ns: Option<f64>,
) -> CmdResult<ShaderBreakdown> {
    let b = Arc::clone(&b);
    let window = store::window_of(window_start_ns, window_end_ns);
    blocking("get_shader_breakdown", move || b.shader_breakdown(trace_id, shader_index, frame_start, frame_end, window)).await
}

/// Every stored line with data of one shader (`model::ShaderLines`, null when not read).
#[tauri::command]
pub async fn get_shader_lines(
    b: B<'_>,
    trace_id: TraceId,
    shader_index: u32,
    sort: Option<String>,
    offset: Option<u32>,
    limit: Option<u32>,
) -> CmdResult<Option<model::ShaderLines>> {
    let b = Arc::clone(&b);
    blocking("get_shader_lines", move || b.shader_lines(trace_id, shader_index, sort.as_deref(), offset, limit)).await
}

/// Raw bytes, `model::pack_action_stall_bars` layout.
#[tauri::command]
pub async fn get_action_stall_bars(b: B<'_>, trace_id: TraceId) -> CmdResult<Response> {
    let b = Arc::clone(&b);
    blocking("get_action_stall_bars", move || b.action_stall_bars(trace_id)).await.map(Response::new)
}

/// Raw bytes, one per action (top stall type, 255 = none).
#[tauri::command]
pub async fn get_stall_colors(b: B<'_>, trace_id: TraceId) -> CmdResult<Response> {
    let b = Arc::clone(&b);
    blocking("get_stall_colors", move || b.stall_colors(trace_id)).await.map(Response::new)
}

/// Raw bytes, `model::pack_category_envelope` layout ("shaders": `model::pack_shader_envelope`).
#[tauri::command]
pub async fn get_category_lanes(
    b: B<'_>,
    trace_id: TraceId,
    category: String,
    t0: f64,
    t1: f64,
    buckets: u32,
    source: EnvelopeSource,
) -> CmdResult<Response> {
    let b = Arc::clone(&b);
    blocking("get_category_lanes", move || b.category_lanes(trace_id, &category, t0, t1, buckets, source)).await.map(Response::new)
}

// ------------------------------------------------------------------------------------------------
// All metrics (roadmap item 4, docs/ALL_METRICS.md)
// ------------------------------------------------------------------------------------------------

/// Start (or join) the load of every metric of a trace (job kind "metrics"); returns the job id.
#[tauri::command]
pub async fn load_all_metrics(b: B<'_>, trace_id: TraceId) -> CmdResult<u64> {
    let b = Arc::clone(&b);
    blocking("load_all_metrics", move || b.load_all_metrics(trace_id)).await
}

#[tauri::command]
pub async fn get_metric_catalog(b: B<'_>, trace_id: TraceId) -> CmdResult<Vec<model::CatalogMetric>> {
    let b = Arc::clone(&b);
    blocking("get_metric_catalog", move || b.metric_catalog(trace_id)).await
}

#[tauri::command]
pub async fn get_metric_views(b: B<'_>, trace_id: TraceId) -> CmdResult<Vec<model::MetricView>> {
    let b = Arc::clone(&b);
    blocking("get_metric_views", move || b.metric_views(trace_id)).await
}

/// Raw bytes, `model::pack_metric_lanes` layout (category envelope + stored time spans).
#[tauri::command]
pub async fn get_metric_lanes(b: B<'_>, trace_id: TraceId, lanes: Vec<model::LaneSpec>, t0: f64, t1: f64, buckets: u32) -> CmdResult<Response> {
    let b = Arc::clone(&b);
    blocking("get_metric_lanes", move || b.metric_lanes(trace_id, &lanes, t0, t1, buckets)).await.map(Response::new)
}

#[tauri::command]
pub async fn get_metric_pass_stats(
    b: B<'_>,
    trace_id: TraceId,
    frame_start: Option<u32>,
    frame_end: Option<u32>,
    lanes: Vec<model::LaneSpec>,
    sums: Vec<bool>,
    window_start_ns: Option<f64>,
    window_end_ns: Option<f64>,
) -> CmdResult<Vec<store::MetricPassStats>> {
    let b = Arc::clone(&b);
    let window = store::window_of(window_start_ns, window_end_ns);
    blocking("get_metric_pass_stats", move || b.metric_pass_stats(trace_id, frame_start, frame_end, window, &lanes, &sums)).await
}

/// One pass's value of a view lane per frame (the stats panel's sparkline for a metric lane clicked in the timeline).
#[tauri::command]
pub async fn get_metric_pass_frames(
    b: B<'_>,
    trace_id: TraceId,
    pass_key: u32,
    lane: model::LaneSpec,
    sum: bool,
    frame_start: Option<u32>,
    frame_end: Option<u32>,
    window_start_ns: Option<f64>,
    window_end_ns: Option<f64>,
) -> CmdResult<Vec<PassFrameValue>> {
    let b = Arc::clone(&b);
    let window = store::window_of(window_start_ns, window_end_ns);
    blocking("get_metric_pass_frames", move || b.metric_pass_frames(trace_id, pass_key, lane, sum, frame_start, frame_end, window)).await
}

/// A view shows `[t0, t1)` of these metrics and it is not stored: fetch it at top priority. Returns the job id.
#[tauri::command]
pub async fn request_metric_window(b: B<'_>, trace_id: TraceId, metrics: Vec<u32>, t0: f64, t1: f64) -> CmdResult<u64> {
    let b = Arc::clone(&b);
    blocking("request_metric_window", move || b.request_metric_window(trace_id, metrics, t0, t1)).await
}

/// Bucket aggregates of a view's lanes (display order, visible first) over `[t0, t1)`, `buckets` wide: the zoomed-out
/// views draw them until the samples are stored (docs/ALL_METRICS.md "Bucket aggregates"). Returns the job id.
#[tauri::command]
pub async fn request_metric_buckets(b: B<'_>, trace_id: TraceId, lanes: Vec<model::LaneSpec>, t0: f64, t1: f64, buckets: u32) -> CmdResult<u64> {
    let b = Arc::clone(&b);
    blocking("request_metric_buckets", move || b.request_metric_buckets(trace_id, lanes, t0, t1, buckets)).await
}

/// Nsight's exact values of what the UI shows and lacks (docs/ALL_METRICS.md "Nsight-exact values"): blocks of lanes
/// over pass instances / time ranges, in priority order; the newest request replaces the queued exact work of the
/// previous one. Returns the job id (0 = nothing to fetch).
#[tauri::command]
pub async fn request_exact_values(b: B<'_>, trace_id: TraceId, request: model::ExactRequest) -> CmdResult<u64> {
    let b = Arc::clone(&b);
    blocking("request_exact_values", move || b.request_exact_values(trace_id, request)).await
}

/// The whole sample series of these metrics (a metric pinned in the browser). Returns the job id.
#[tauri::command]
pub async fn load_metric_samples(b: B<'_>, trace_id: TraceId, metrics: Vec<u32>) -> CmdResult<u64> {
    let b = Arc::clone(&b);
    blocking("load_metric_samples", move || b.load_metric_samples(trace_id, metrics)).await
}

/// The metrics of the view in focus load first.
#[tauri::command]
pub async fn set_metric_focus(b: B<'_>, trace_id: TraceId, metrics: Vec<u32>) -> CmdResult<()> {
    b.set_metric_focus(trace_id, metrics);
    Ok(())
}

#[tauri::command]
pub async fn get_metric_load_status(b: B<'_>, trace_id: TraceId) -> CmdResult<model::MetricLoadStatus> {
    let b = Arc::clone(&b);
    blocking("get_metric_load_status", move || b.metric_load_status(trace_id)).await
}

#[tauri::command]
pub async fn cancel_job(b: B<'_>, job_id: u64) -> CmdResult<()> {
    b.cancel_job(job_id);
    Ok(())
}

#[tauri::command]
pub async fn delete_trace(b: B<'_>, trace_id: TraceId) -> CmdResult<()> {
    let b = Arc::clone(&b);
    blocking("delete_trace", move || b.delete_trace(trace_id)).await
}

#[tauri::command]
pub async fn get_settings(b: B<'_>) -> CmdResult<Settings> {
    Ok(b.settings())
}

#[tauri::command]
pub async fn set_settings(b: B<'_>, settings: Settings) -> CmdResult<Settings> {
    let b = Arc::clone(&b);
    blocking("set_settings", move || b.set_settings(settings)).await
}

/// Open a source file at a line in VS Code (shader hot lines with debug info, insight source refs): only an
/// existing absolute file, handed to the OS as a `vscode://file/<path>:<line>` URL (the registered handler).
#[tauri::command]
pub async fn open_source_location(path: String, line: Option<u32>) -> CmdResult<()> {
    let url = source_location_url(&path, line)?;
    #[cfg(windows)]
    let spawned = std::process::Command::new("explorer.exe").arg(&url).spawn();
    #[cfg(target_os = "macos")]
    let spawned = std::process::Command::new("open").arg(&url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawned = std::process::Command::new("xdg-open").arg(&url).spawn();
    spawned.map(|_| ()).map_err(|e| format!("Could not open {url}: {e}"))
}

/// The `vscode://file/...` URL of an existing absolute file (separators normalised, unsafe characters
/// percent-encoded); an error for anything else.
pub fn source_location_url(path: &str, line: Option<u32>) -> CmdResult<String> {
    let norm = path.trim().replace('\\', "/");
    let p = std::path::Path::new(&norm);
    if !p.is_absolute() || !p.is_file() {
        return Err(format!("Not an existing source file: {path}"));
    }
    let mut enc = String::with_capacity(norm.len());
    let mut prev_slash = false;
    for ch in norm.chars() {
        if ch == '/' && prev_slash {
            continue; // collapse "a//b" (DXC include paths)
        }
        prev_slash = ch == '/';
        match ch {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '/' | ':' | '.' | '_' | '-' | '~' => enc.push(ch),
            other => {
                let mut buf = [0u8; 4];
                for b in other.encode_utf8(&mut buf).bytes() {
                    enc.push_str(&format!("%{b:02X}"));
                }
            }
        }
    }
    Ok(format!("vscode://file/{}{}", enc, line.filter(|l| *l > 0).map(|l| format!(":{l}")).unwrap_or_default()))
}

#[cfg(test)]
mod source_location_tests {
    use super::source_location_url;

    #[test]
    fn url_of_existing_file_normalises_and_encodes() {
        let dir = std::env::temp_dir().join("gp src loc");
        std::fs::create_dir_all(dir.join("shader_lib")).unwrap();
        let f = dir.join("shader_lib").join("ray tracing#1.hlsl");
        std::fs::write(&f, "x").unwrap();
        // DXC style: backslashes, then a doubled separator
        let mixed = format!("{}\\shader_lib//ray tracing#1.hlsl", dir.display());
        let url = source_location_url(&mixed, Some(139)).unwrap();
        assert!(url.starts_with("vscode://file/"), "{url}");
        assert!(url.ends_with("/shader_lib/ray%20tracing%231.hlsl:139"), "{url}");
        assert!(!url.contains('\\') &&!url["vscode://".len()..].contains("//shader_lib"), "{url}");
        assert!(source_location_url(&mixed, None).unwrap().ends_with(".hlsl"));
        assert!(source_location_url("shader_lib/x.hlsl", Some(1)).is_err(), "relative paths are refused");
        assert!(source_location_url(&format!("{}/missing.hlsl", dir.display()), Some(1)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
