//! The MCP tools: definitions (name, description, strict input schema) and their implementations
//! over the store's tables. Every tool is read-only, returns compact JSON with units in field names
//! (see `fmt`), pages its lists and is capped at `fmt::MAX_RESULT_BYTES`.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use duckdb::{Connection, params};
use model::{MetricInfo, MetricKey, TraceId};
use rmcp::model::{JsonObject, Tool, ToolAnnotations};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::analysis;
use crate::db::{ToolError, ToolResult, int_list, row, rows};
use crate::fmt::{Dist, cap_size, duration_reliability, metric_reliability, ns, pct, sig, us};
use crate::guide;
use crate::insight::{self, InsightSink};
use crate::selection::SelectionHandle;

/// What a tool call runs against.
pub struct Ctx<'a> {
    pub conn: &'a Connection,
    pub selection: &'a SelectionHandle,
    /// Where `report_insight` stores accepted insights (`None` = validate only: stdio / read-only).
    pub insights: Option<&'a InsightSink>,
    /// Agent run that made the call (HTTP header `X-Agent-Run`), if any.
    pub run_id: Option<&'a str>,
    /// The source repo (Settings `sourceRepo`), when configured.
    pub source_repo: Option<&'a std::path::Path>,
    /// Shader include folders of the source repo (Settings `shaderIncludeDirs`).
    pub include_dirs: &'a [String],
    /// Fetch of Nsight's exact values through the app (`None`: stdio binary, read the store only).
    pub exact: Option<&'a crate::exact::ExactFetch>,
    /// The running app's captures, imports, analyses and jobs (`None`: stdio binary).
    pub control: Option<&'a dyn crate::control::AppControl>,
}

type Handler = Box<dyn Fn(&Ctx<'_>, Value) -> ToolResult<Value> + Send + Sync>;

pub struct ToolDef {
    pub tool: Tool,
    handler: Handler,
}

/// Input schema of `P`: draft 2020-12, subschemas inlined, no wrapper title/description.
fn schema_of<P: JsonSchema>() -> Arc<JsonObject> {
    let settings = schemars::generate::SchemaSettings::draft2020_12().with(|s| s.inline_subschemas = true);
    let schema = settings.into_generator().into_root_schema_for::<P>();
    let mut obj = match serde_json::to_value(schema) {
        Ok(Value::Object(o)) => o,
        _ => JsonObject::new(),
    };
    obj.remove("title");
    obj.remove("description");
    obj.remove("$schema");
    obj.entry("type").or_insert_with(|| json!("object"));
    obj.entry("properties").or_insert_with(|| json!({}));
    obj.insert("additionalProperties".into(), json!(false));
    Arc::new(obj)
}

fn def<P: DeserializeOwned + JsonSchema + 'static>(
    name: &'static str,
    description: &'static str,
    f: fn(&Ctx<'_>, P) -> ToolResult<Value>,
) -> ToolDef {
    def_with(name, description, f, true)
}

/// A tool that writes (only `report_insight`): not read-only, not idempotent.
fn def_write<P: DeserializeOwned + JsonSchema + 'static>(
    name: &'static str,
    description: &'static str,
    f: fn(&Ctx<'_>, P) -> ToolResult<Value>,
) -> ToolDef {
    def_with(name, description, f, false)
}

fn def_with<P: DeserializeOwned + JsonSchema + 'static>(
    name: &'static str,
    description: &'static str,
    f: fn(&Ctx<'_>, P) -> ToolResult<Value>,
    read_only: bool,
) -> ToolDef {
    def_annotated(name, description, f, ToolAnnotations::new().read_only(read_only).destructive(false).idempotent(read_only).open_world(false))
}

/// A tool that starts or stops work in the app (capture, import, analysis, metric load, cancel).
fn def_action<P: DeserializeOwned + JsonSchema + 'static>(
    name: &'static str,
    description: &'static str,
    f: fn(&Ctx<'_>, P) -> ToolResult<Value>,
    open_world: bool,
) -> ToolDef {
    def_annotated(name, description, f, ToolAnnotations::new().read_only(false).destructive(false).idempotent(false).open_world(open_world))
}

fn def_annotated<P: DeserializeOwned + JsonSchema + 'static>(
    name: &'static str,
    description: &'static str,
    f: fn(&Ctx<'_>, P) -> ToolResult<Value>,
    annotations: ToolAnnotations,
) -> ToolDef {
    let tool = Tool::new(name, description, schema_of::<P>()).with_annotations(annotations);
    let handler: Handler = Box::new(move |ctx, args| {
        let args = if args.is_null() { json!({}) } else { args };
        let p: P = serde_json::from_value(args)
            .map_err(|e| ToolError::bad_args(e.to_string()).hint(format!("check {name}'s input schema")))?;
        f(ctx, p)
    });
    ToolDef { tool, handler }
}

static TOOLS: LazyLock<Vec<ToolDef>> = LazyLock::new(|| {
    vec![
        def("triage_guide", "The triage playbook: P3 order of work, warp-stall taxonomy groups, headroom rule, evidence rule. Read once before a triage.", triage_guide),
        def("list_traces", "Imported GPU traces (id, app, GPU, frames, actions, duration, clocks). Start here to get a trace id.", list_traces),
        def("trace_overview", "One trace: frames and frame time, queues, GPU clocks (locked?), PM sample interval/bandwidth, metric coverage end, warnings, foreign GPU contexts, metrics with per-action values / series, analysis state. Step 1 of a triage.", trace_overview),
        def("frame_summary", "Frame or frame range: frame time stats, GPU busy % per queue, largest idle gaps, and the passes taking most GPU time (median per frame, % of frame, marker path, a typical instance's action id and time range). Step 2: pick passes to drill into.", frame_summary),
        def("top_passes", "Passes ranked by median GPU time per frame, or by the median of a metric (sort_by=metric, metric=name). Paged. Use to find the heaviest or most limited passes.", top_passes),
        def("pass_stats", "One pass across a frame range: duration and metric distributions (median, p10, p90, min, max, CV, n) with reliability flags (duration < 5 us = noise, CV > 25% = noise, pass shorter than 2 PM samples = metric noise) and example instances (frame, action id, time range) to cite. Step 3-4: top limiter = highest % of peak.", pass_stats),
        def("pass_frames", "One pass in every frame of a range: per frame the GPU time, the pass's action id and time range to cite, and Nsight's value of each requested metric (1-8, as pass_stats; \"pending\" = not fetched yet, never estimated), plus the median / p90 and outlier flags (> p90 or > 1.5x median). Sort by frame, duration or metric (largest first), outliers_only, paged (default 100, max 500 rows). Use it to find which frames spike, then query_range / pass_breakdown on them.", crate::pass_frames::pass_frames),
        def("query_range", "What ran in a time window [t0_ns, t1_ns): actions (label, pipeline debug name, pass, frame), markers, queue ranges (pipelines, submits, barriers, command buffers), API calls. Paged per kind.", query_range),
        def("metric_in_range", "One metric over a time window: overlap-weighted mean, min, max and peak sample of the PM series, optional time buckets, plus per-action values of the actions in the window. Evidence for a claim about a span.", metric_in_range),
        def("metric_catalog", "Every GPU metric the capture recorded (all 363 of the Top-Level Triage set on Blackwell), searchable: index, name, counter id, description, the app view / group it shows in (overview, compute, stalls, occupancy, memory, caches, atomics, raytracing, graphics, system; atomics, raytracing and overview are curated: their metrics also stay in their home view), sub-metrics with units ('% of peak', 'GB/s', 'warps/SM', ...) and whether each derives from the stored base, and how much of the trace is loaded. Use it to find metrics beyond the default set, then metric_stats.", crate::allmetrics::metric_catalog),
        def("metric_stats", "Any stored metric (from metric_catalog, 1-16 at once, any derivable sub-metric/unit) over a time range [t0_ns, t1_ns) or the whole trace: time-weighted mean, min, max, total for counts and the part of the range stored; or per_pass=true: per-pass median / p5-p95 / n across a frame range, passes sorted by the first metric. Not-yet-loaded ranges are reported as no data, never zero.", crate::allmetrics::metric_stats),
        def("memory_analysis", "Memory analysis of a pass (key or label, optional frame range) or a time range [t0_ns, t1_ns): per memory unit (L1TEX global/local LSU path, texture/surface path, groupshared, L1<->L2 crossbar, L2, L2<->VRAM, VRAM) the bytes moved, share of time active and throughput while active vs the GPU's calibrated achievable peak with a verdict (does it reach full speed when accessed?); latency per global and texture read measured vs expected (calibrated L1/L2/VRAM latencies weighted by hit rates) with the excess attributed to queueing in L1TEX / L2 / VRAM, links, heavier filtering, bank conflicts (estimates flagged); access patterns (bank conflicts per request, register spills, hit rates, texture sectors per quad, formats, mips, filtering; global coalescing is reported as not measurable) and memory stall cycles. Says so when no calibration matches the GPU or its clocks.", crate::allmetrics::memory_analysis),
        def("gpu_idle", "GPU idle time and GPU activity outside the app over a time range [t0_ns, t1_ns), a frame range or the whole trace: idle between submits and inside submits (totals, gap counts, longest gap, outlier gaps > 3x the trace's median inter-submit gap with their frame and the submits around them); engine activity where none of the app's actions run (3D front end, compute, copy, 2D engine counters masked by the action spans), bursts classified as at a submit boundary / inside a submit between actions / elsewhere and periodic or not, with the engines; preemption evidence (idle samples inside the app's draws / dispatches). GPU Trace has no CPU-side data: a gap shows the CPU did not feed the GPU, not why.", crate::idle_atomics::gpu_idle),
        def("atomics_analysis", "Atomics of a pass (key or label, optional frame range) or a time range [t0_ns, t1_ns); with neither, the passes that use atomics (bytes per frame). Global vs surface vs shared-memory atomic traffic, the L2 atomic unit's busy share of the L2 cycles and its level while active, the L2 hit rate of atomics, shared-memory bank conflicts per request and the data-stage overhead share, LG / MIO throttle, long scoreboard and membar stall cycles, and a one-line verdict (none / light / l2_saturated / l2_bursts / shared_conflicts / moderate).", crate::idle_atomics::atomics_analysis),
        def("api_calls", "API calls in call order (function, call type, frame, queue, marker, linked action/range, GPU time). Page with offset/limit, anchor on an action_id or range_id, or filter by function / call_type / frame.", api_calls),
        def("compare_traces", "Per-pass median GPU time of two traces matched by pass label: deltas in us and %, a noise estimate (p10-p90 spread) and a significance flag, plus frame time and settings differences (clocks, PM bandwidth). Optional metrics (1-8 from metric_catalog, any derivable sub-metric/unit): per matched pass, each metric's median per frame in A and B (Nsight's values), delta, delta % and significance by the same p10-p90 noise rule. Use it for before/after an optimisation, or the same scene captured two ways.", compare_traces),
        def("raytracing_analysis", "Ray tracing of a pass (key or label, optional frame range) or a time range [t0_ns, t1_ns); with neither, the passes that cast rays ranked by rays per frame. API rays (TraceRay / RayQuery) and HW rays incl. recasts (count, per frame, per second), recast ratio HW/API, RT core busy % of peak, RT core stall cycles (Long Scoreboard / MIO Throttle (RTCore)) and their share of all stall cycles, RT shader-stage warps (inline RayQuery from compute / pixel shaders shows in rays and RT core but not there), L1TEX hit rate / throughput and SM throughput as context, and a one-line verdict (none / light / rt_core_bound / rt_latency_bound / rt_queue_bound / recast_heavy / moderate; provisional thresholds). Values are Nsight's; derived ones are labelled.", crate::raytracing::raytracing_analysis),
        def("pass_breakdown", "Per-pass SM breakdown across frames (analysis window): verdict (top unit, top stall, latency/throughput bound), PC-sampling stall reasons per shader with P3 taxonomy groups, sample counts with low-confidence (< 200) and mixed flags, and pipe / stall / memory / divergence / occupancy metric stats (median, p10-p90). Step 5.", pass_breakdown),
        def("range_stall_cycles", "SM cycles of ALL work in a time range [t0_ns, t1_ns) (e.g. a frame range the user selected), from the PM series: elapsed SM-cycles, cycles per stall reason (19 PM warp states; Selected reported as issuing), the Issue stage and each math pipe as busy SM-cycles (with lane efficiency and tensor instruction counts), SM Throughput %, clock and SM count used, and the part of the range covered by the analysis window. Use for 'where did the cycles of this span go'.", range_stall_cycles),
        def("shaders_in_flight", "Which shaders were resident on the GPU over a time range [t0_ns, t1_ns) and how much of it each held: per shader (entry point, stage) the mean and max % of the GPU's warp slots, warps per SM and time present, from Nsight's per-shader warp occupancy series (analysis window only). Use it on a stall spike or a slow span to see which shaders ran together (e.g. a long dispatch overlapping a draw), then pass_breakdown / action_stalls / shader_hotspots for each. No per-SM data exists in GPU Trace.", shaders_in_flight),
        def("action_stalls", "PC-sampling warp stall reasons per shader for one action (draw/dispatch), with taxonomy groups, sample count, confidence and mixed flags, and the action's time range to cite.", action_stalls),
        def("occupancy_limiter", "Analytic occupancy limiter of a pass: warps by stage, warp-slot use, register file / shared memory / CTA-slot utilisation and the resident warps each would allow; names the limiter or says inconclusive (and why). Step 6.", occupancy_limiter),
        def("shaders", "Shaders of the trace or of one pass: index, name, stage, source file (Nsight main_filename), pipelines (debug names), shader-profiler samples, hotspot lines stored. Use to map a pass to its shader files in the engine repo.", shaders),
        def("shader_hotspots", "Hottest source lines of the shaders of a pass / action (or one shader) over the analysis window: file, line, line text, % of the shader's samples, top stall reasons per line, and in shader-profiling captures Nsight's SASS counters per line (executed instructions, active threads per warp = divergence). Cite them with the engine file:line after locating the file.", shader_hotspots),
        def("shader_lines", "Every line with data of one shader over the analysis window (not only the hottest 40): samples, % of the shader, top stall reasons and, in shader-profiling captures, Nsight's SASS counters (inst_executed, thread_inst_executed_pred_on, active_threads_per_warp) per line. Sort by samples, inst_executed, divergence (fewest active threads per warp first) or line. Lines are SPIR-V / DXIL lines when the shader has no debug info.", crate::shaderprof::shader_lines),
        def("find_shader_source", "Candidate locations in the source repository of a trace shader (shader_index) or an entry point name: ranked file:line of the entry point with a confidence and the evidence (entry point definition, stage from the file and its attributes, resource and type names from the shader's SPIR-V hot lines found in the source or its includes, with the lines using them); for shaders built with debug info, their source files mapped onto the repo (debug_info_files). Use it for shaders whose hotspots are SPIR-V lines (source_kind intermediate); cite the candidate file:line in sourceRefs (origin repo). The mapping is by entry point, not line-exact.", find_shader_source),
        def("get_selection", "What the user has selected in the Hodr Profiler app (trace, selected time range and the frames containing it, visible window, action, pass, queue range, metric), resolved to labels and time ranges. time_range is the selection: precise=true for a timeline drag or a double-clicked marker / action / frame (use t0_ns/t1_ns with the time-range tools; frame-range tools cover the containing frames), precise=false for whole frames. Use for 'explain this selection'.", get_selection),
        def("insights", "Insights already recorded for a trace by report_insight (earlier runs included), newest first: id, run id / mode, created time, title, finding, category, severity, confidence, scope (pass, action, frames, time range), evidence (claimed value, unit, recomputed actual, the pass / action / frames / time range it is about), headroom, fix candidates, sourceRefs. Filter by pass_key / pass_label or run_id; paged. Call it before a triage / investigate: do not repeat a recorded finding; build on it or contradict it with new evidence.", crate::insights_read::insights),
        def("trace_screenshot", "The screenshot Nsight stored in a trace (taken at the end of the capture), as an image: see what was captured (scene, view, resolution). Thumbnail (~320 px) by default, full=true for the full PNG. Works without the app when the trace's screenshots were read at import.", crate::control::trace_screenshot),
        def_action("collect_trace", "Capture a NEW GPU trace: the app launches the given executable under Nsight Graphics GPU Trace on this machine, captures limit_frames frames (default 3) from trigger_value (default frame 100) with a preset (timing / metrics (default) / shader_profiling), imports the trace and queues its SM breakdown analysis. Returns a job id at once, or waits up to wait_s (max 300 s; a capture takes ~40-60 s plus the import). Follow with job_status. Needs the running app; Nsight >= 2026.4 installed.", crate::control::collect_trace, true),
        def_action("import_trace", "Import an existing Nsight Graphics GPU Trace file (.ngfx-gputrace, absolute path) into the store; the app then queues its SM breakdown analysis. Returns a job id at once, or waits up to wait_s (max 300 s). Says when the same file was imported before (a re-import makes a new trace). Needs the running app.", crate::control::import_trace, false),
        def_action("analyze_trace", "Run (or extend) the SM breakdown analysis of a trace: the default window (first `frames` frames with metrics, default 100) or an explicit window (t0_ns..t1_ns and/or frame_start..frame_end). Feeds pass_breakdown, action_stalls, range_stall_cycles, shaders_in_flight, shader_hotspots, shader_lines. A queued or running analysis covering the request is returned instead of a new job. Long: call estimate_analysis first for a window, then job_status. Needs the running app.", crate::control::analyze_trace, false),
        def("estimate_analysis", "What analysing a window [t0_ns, t1_ns) of a trace would cost before running analyze_trace: estimated Nsight time, frames, actions, value calls, stall actions and samples still to read; with budget_ms the window's end moves earlier until it fits (capped). Default window: the whole trace. Needs the running app.", crate::control::estimate_analysis),
        def_action("load_metrics", "Load metric samples into the store through Nsight: the whole series of the given metric_catalog indices, or (no metrics) every metric of the capture over the whole trace (minutes, several ngfx-mcp processes). Then metric_stats / metric_in_range read them. Returns the load job and the trace's load status. Needs the running app.", crate::control::load_metrics, false),
        def("job_status", "The app's background jobs (collect, import, analyze, metric loads): with job_id one job's state (queued / running / done / error / cancelled), phase, progress, trace, error and the follow-up analysis job of an import; wait_s (max 300) waits for it to finish. Without job_id: every queued / running job, then the recent finished ones. Needs the running app.", crate::control::job_status),
        def_action("cancel_job", "Cancel a queued or running job of the app (a capture, import, analysis or metric load); a cancelled import or capture leaves no partial trace. Needs the running app.", crate::control::cancel_job, false),
        def_write("report_insight", "Record one finding with checked evidence (the only writing tool). Every evidence value is recomputed from the store: off by more than max(2%, the p10-p90 spread across frames) or naming unknown ids rejects the insight with the actual values; headroom.optimisticPct must stay under the cited stall fraction and 100 - the busiest unit's % of peak. Call once per finding; fix and retry on rejection.", insight::report_insight),
    ]
});

pub fn tools() -> &'static [ToolDef] {
    &TOOLS
}

pub fn find(name: &str) -> Option<&'static ToolDef> {
    TOOLS.iter().find(|t| t.tool.name == name)
}

/// Run a tool by name with JSON arguments; the result is size-capped.
pub fn call(ctx: &Ctx<'_>, name: &str, args: Value) -> ToolResult<Value> {
    let t = find(name).ok_or_else(|| ToolError::new("unknown_tool", format!("no tool named {name}")))?;
    if ctx.run_id.is_some() && crate::control::APP_ACTION_TOOLS.contains(&name) {
        return Err(ToolError::new("not_allowed", format!("{name} starts or stops work in the app: not available to the app's agent runs"))
            .hint("agent runs are read-only triage; ask the user to start it from the app"));
    }
    (t.handler)(ctx, args).map(|mut v| {
        crate::shaderprof::annotate(ctx.conn, &mut v);
        // an image travels as its own content block, outside the size cap
        let image = v.as_object_mut().and_then(|m| m.remove(crate::control::IMAGE_KEY));
        let mut v = cap_size(v);
        if let (Some(img), Value::Object(m)) = (image, &mut v) {
            m.insert(crate::control::IMAGE_KEY.into(), img);
        }
        v
    })
}

// ------------------------------------------------------------------------------------------------
// shared lookups
// ------------------------------------------------------------------------------------------------

const META_COLS: &str = "trace_id, path, name, imported_at_ms, app_name, gpu_name, gpu_clocks, metric_set, \
    sample_interval_ns, warp_sampling_interval, pm_bandwidth_mb, duration_ns, frame_count, action_count, \
    metric_coverage_end_ns, frame_source, warnings";

/// The trace header fields the tools use (read here rather than through `model::TraceMeta`, which
/// grows with features; only the columns below are relied on).
pub(crate) struct TraceMeta {
    pub(crate) id: TraceId,
    path: String,
    name: String,
    imported_at_ms: i64,
    app_name: Option<String>,
    gpu_name: Option<String>,
    gpu_clocks: Option<String>,
    metric_set: Option<String>,
    sample_interval_ns: Option<f64>,
    warp_sampling_interval: Option<u32>,
    pm_bandwidth_mb: Option<u32>,
    pub(crate) duration_ns: f64,
    frame_count: u32,
    action_count: u32,
    metric_coverage_end_ns: Option<f64>,
    frame_source: String,
    warnings: Vec<String>,
}

fn meta_from_row(r: &duckdb::Row<'_>) -> duckdb::Result<TraceMeta> {
    let w: String = r.get(16)?;
    Ok(TraceMeta {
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
        warnings: serde_json::from_str(&w).unwrap_or_else(|_| vec![w]),
    })
}

fn all_traces(conn: &Connection) -> ToolResult<Vec<TraceMeta>> {
    rows(conn, &format!("SELECT {META_COLS} FROM traces WHERE complete ORDER BY trace_id"), [], meta_from_row)
}

/// The trace named by `trace`, else the app's selected trace, else the most recently imported one.
pub(crate) fn resolve_trace(ctx: &Ctx<'_>, trace: Option<TraceId>) -> ToolResult<TraceMeta> {
    let id = match trace.or_else(|| ctx.selection.get().and_then(|(s, _)| s.trace_id)) {
        Some(id) => id,
        None => row(ctx.conn, "SELECT max(trace_id) FROM traces WHERE complete", [], |r| r.get::<_, Option<i64>>(0))?
            .flatten()
            .ok_or_else(|| ToolError::new("no_traces", "the store has no imported traces").hint("import a trace in the app first"))?,
    };
    row(ctx.conn, &format!("SELECT {META_COLS} FROM traces WHERE complete AND trace_id = ?"), params![id], meta_from_row)?
        .ok_or_else(|| ToolError::new("unknown_trace", format!("no trace with id {id}")).hint("call list_traces for valid ids"))
}

fn clocks_locked(m: &TraceMeta) -> Option<bool> {
    m.gpu_clocks.as_deref().map(|c| c.to_ascii_lowercase().contains("locked"))
}

struct FrameWin {
    f0: u32,
    f1: u32,
    t0: f64,
    t1: f64,
    /// (index, start, end) of the frames in the window.
    frames: Vec<(u32, f64, f64)>,
    total: u32,
}

fn all_frames(conn: &Connection, trace: TraceId) -> ToolResult<Vec<(u32, f64, f64)>> {
    rows(conn, "SELECT idx, start_ns, end_ns FROM frames WHERE trace_id = ? ORDER BY idx", params![trace], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
}

/// Inclusive frame window from `frame` or `frame_start`/`frame_end` (default: every frame).
fn frame_window(conn: &Connection, trace: TraceId, frame: Option<u32>, start: Option<u32>, end: Option<u32>) -> ToolResult<FrameWin> {
    let all = all_frames(conn, trace)?;
    let Some(last) = all.last().map(|f| f.0) else {
        return Err(ToolError::new("no_frames", format!("trace {trace} has no frames"))
            .hint("use query_range with a time window instead"));
    };
    let (f0, f1) = match (frame, start, end) {
        (Some(f), _, _) => (f, f),
        (None, s, e) => (s.unwrap_or(0), e.unwrap_or(last).min(last)),
    };
    if f0 > f1 || f0 > last {
        return Err(ToolError::bad_args(format!("frame range {f0}..={f1} is outside 0..={last}")));
    }
    let frames: Vec<_> = all.into_iter().filter(|f| f.0 >= f0 && f.0 <= f1).collect();
    let t0 = frames.first().map_or(0.0, |f| f.1);
    let t1 = frames.iter().map(|f| f.2).fold(t0, f64::max);
    Ok(FrameWin { f0, f1, t0, t1, frames, total: last + 1 })
}

fn frames_json(w: &FrameWin) -> Value {
    json!({"start": w.f0, "end": w.f1, "n": w.frames.len(), "of": w.total, "t0_ns": ns(w.t0), "t1_ns": ns(w.t1)})
}

fn metric_from_row(r: &duckdb::Row<'_>) -> duckdb::Result<MetricInfo> {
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
}

/// Metric catalog with data flags. Ingest sets `has_series` / `has_values` as it stores data; when no
/// flag is set at all (data inserted before the catalog), fall back to the store's rule: flag or data
/// present (a scan of samples and values).
pub(crate) fn metrics(conn: &Connection, trace: TraceId) -> ToolResult<Vec<MetricInfo>> {
    let flagged = rows(
        conn,
        "SELECT metric_index, sub_index, name, full_id, category, description, value_type, max_value, has_series, has_values
         FROM metrics WHERE trace_id = ? ORDER BY metric_index, sub_index",
        params![trace],
        metric_from_row,
    )?;
    if flagged.iter().any(|m| m.has_series || m.has_values) {
        return Ok(flagged);
    }
    rows(
        conn,
        "WITH sk AS (SELECT DISTINCT metric_index, sub_index FROM samples WHERE trace_id = ?1),
              vk AS (SELECT DISTINCT metric_index, sub_index FROM action_values WHERE trace_id = ?1 AND value IS NOT NULL)
         SELECT m.metric_index, m.sub_index, m.name, m.full_id, m.category, m.description, m.value_type, m.max_value,
                m.has_series OR EXISTS (SELECT 1 FROM sk WHERE sk.metric_index = m.metric_index AND sk.sub_index = m.sub_index),
                m.has_values OR EXISTS (SELECT 1 FROM vk WHERE vk.metric_index = m.metric_index AND vk.sub_index = m.sub_index)
         FROM metrics m WHERE m.trace_id = ?1 ORDER BY m.metric_index, m.sub_index",
        params![trace],
        metric_from_row,
    )
}

fn key_str(k: MetricKey) -> String {
    format!("{}:{}", k.metric_index, k.sub_index)
}

fn metric_json(c: &Connection, id: TraceId, m: &MetricInfo) -> Value {
    json!({"name": m.name, "key": key_str(m.key), "unit": crate::fmt::sub_unit(c, id, m)})
}

/// A metric by key ("10:0"), exact name, full counter id, or unique case-insensitive substring
/// (metrics with imported data win ties).
pub(crate) fn resolve_metric<'a>(all: &'a [MetricInfo], q: &str) -> ToolResult<&'a MetricInfo> {
    let q = q.trim();
    if let Some((a, b)) = q.split_once(':') {
        if let (Ok(mi), Ok(si)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
            return all
                .iter()
                .find(|m| m.key == MetricKey { metric_index: mi, sub_index: si })
                .ok_or_else(|| ToolError::bad_args(format!("no metric with key {q}")).hint("trace_overview lists metrics"));
        }
    }
    let lq = q.to_lowercase();
    if let Some(m) = all.iter().find(|m| m.name.to_lowercase() == lq || m.full_id == q) {
        return Ok(m);
    }
    let cands: Vec<&MetricInfo> = all.iter().filter(|m| m.name.to_lowercase().contains(&lq)).collect();
    let with_data: Vec<&MetricInfo> = cands.iter().copied().filter(|m| m.has_values || m.has_series).collect();
    match (cands.len(), with_data.len()) {
        (1, _) => Ok(cands[0]),
        (_, 1) => Ok(with_data[0]),
        (0, _) => Err(ToolError::bad_args(format!("no metric matching \"{q}\"")).hint("trace_overview lists the metrics with data")),
        _ => Err(ToolError::bad_args(format!(
            "\"{q}\" matches {} metrics: {}",
            cands.len(),
            cands.iter().take(8).map(|m| format!("{} ({})", m.name, key_str(m.key))).collect::<Vec<_>>().join(", ")
        ))
        .hint("pass the exact name or the key \"metric:sub\"")),
    }
}

/// "Outer > Inner" marker path for each marker id.
fn marker_paths(conn: &Connection, trace: TraceId, ids: &[u32]) -> ToolResult<HashMap<u32, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let sql = format!(
        "WITH RECURSIVE p(start_id, id, parent, name, depth) AS (
             SELECT id, id, parent, name, depth FROM markers WHERE trace_id = ?1 AND id IN ({})
             UNION ALL
             SELECT p.start_id, m.id, m.parent, m.name, m.depth FROM p JOIN markers m ON m.trace_id = ?1 AND m.id = p.parent)
         SELECT start_id, string_agg(name, ' > ' ORDER BY depth) FROM p GROUP BY start_id",
        int_list(&ids)
    );
    let mut st = conn.prepare(&sql)?;
    let out = st.query_map(params![trace], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?)))?;
    Ok(out.collect::<duckdb::Result<HashMap<_, _>>>()?)
}

fn queue_names(conn: &Connection, trace: TraceId) -> ToolResult<HashMap<u32, String>> {
    let v = rows(conn, "SELECT row, name, kind FROM queues WHERE trace_id = ?", params![trace], |r| {
        Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    })?;
    Ok(v.into_iter()
        .map(|(row, name, kind)| (row, if name.is_empty() { format!("{kind} queue {row}") } else { name }))
        .collect())
}

/// Per pass over a frame window: GPU time per frame (actions of the pass summed). The typical instance
/// (the frame whose time is closest to the median) is filled by [`fill_typical`] for the rows shown.
struct PassRow {
    key: u32,
    label: String,
    queue_row: u32,
    /// Median start offset in the frame (store `passes.order_ns`).
    order_ns: f64,
    dist: Dist,
    actions_per_frame: i64,
    ex_frame: u32,
    ex_action: u32,
    ex_t0: f64,
    ex_t1: f64,
    /// Label derived from the pass's shaders (v8): the API-call label and where the names come from.
    label_note: Option<(String, String)>,
}

fn pass_rows(conn: &Connection, trace: TraceId, f0: u32, f1: u32) -> ToolResult<Vec<PassRow>> {
    let notes = crate::db::pass_label_notes(conn, trace);
    let mut v = rows(
        conn,
        "WITH pf AS (
             SELECT pass_key, sum(end_ns - start_ns) AS d, count(*) AS c
             FROM actions WHERE trace_id = ?1 AND frame BETWEEN ?2 AND ?3 GROUP BY pass_key, frame),
         st AS (
             SELECT pass_key, count(*) AS n, avg(d) AS mean, quantile_cont(d, [0.5, 0.1, 0.9]) AS q, min(d) AS mn,
                    max(d) AS mx, coalesce(stddev_pop(d), 0) AS sd, max(c) AS maxc
             FROM pf GROUP BY pass_key)
         SELECT st.pass_key, coalesce(p.label, '#' || st.pass_key::VARCHAR), coalesce(p.queue_row, 0), st.n, st.mean,
                st.q[1], st.q[2], st.q[3], st.mn, st.mx, st.sd, st.maxc, coalesce(p.order_ns, 0)
         FROM st LEFT JOIN passes p ON p.trace_id = ?1 AND p.key = st.pass_key",
        params![trace, f0, f1],
        |r| {
            let mean: f64 = r.get(4)?;
            let sd: f64 = r.get(10)?;
            Ok(PassRow {
                key: r.get(0)?,
                label: r.get(1)?,
                queue_row: r.get(2)?,
                order_ns: r.get(12)?,
                dist: Dist {
                    n: r.get::<_, i64>(3)?.max(0) as usize,
                    mean,
                    median: r.get(5)?,
                    p10: r.get(6)?,
                    p90: r.get(7)?,
                    min: r.get(8)?,
                    max: r.get(9)?,
                    cv: if mean == 0.0 { 0.0 } else { sd / mean },
                },
                actions_per_frame: r.get(11)?,
                ex_frame: 0,
                ex_action: 0,
                ex_t0: 0.0,
                ex_t1: 0.0,
                label_note: None,
            })
        },
    )?;
    for p in &mut v {
        p.label_note = notes.get(&p.key).cloned();
    }
    Ok(v)
}

/// Fill the typical instance of each row: the frame whose summed GPU time is closest to the median
/// (ties → earliest frame), its first action and the span of the pass's actions in that frame.
fn fill_typical(conn: &Connection, trace: TraceId, f0: u32, f1: u32, rows_: &mut [&mut PassRow]) -> ToolResult<()> {
    if rows_.is_empty() {
        return Ok(());
    }
    let meds = rows_.iter().map(|p| format!("({}, {:?})", p.key, p.dist.median)).collect::<Vec<_>>().join(", ");
    let keys = int_list(rows_.iter().map(|p| p.key));
    let sql = format!(
        "WITH m(pass_key, med) AS (VALUES {meds}),
         pf AS (SELECT pass_key, frame, sum(end_ns - start_ns) AS d, min(id) AS a0, min(start_ns) AS s0, max(end_ns) AS e1
                FROM actions WHERE trace_id = ?1 AND frame BETWEEN ?2 AND ?3 AND pass_key IN ({keys}) GROUP BY pass_key, frame),
         k AS (SELECT pf.*, abs(pf.d - m.med) + pf.frame * 1e-7 AS dist FROM pf JOIN m ON m.pass_key = pf.pass_key)
         SELECT pass_key, arg_min(frame, dist), arg_min(a0, dist), arg_min(s0, dist), arg_min(e1, dist) FROM k GROUP BY pass_key"
    );
    let mut st = conn.prepare(&sql)?;
    let found = st.query_map(params![trace, f0, f1], |r| {
        Ok((r.get::<_, u32>(0)?, (r.get::<_, u32>(1)?, r.get::<_, u32>(2)?, r.get::<_, f64>(3)?, r.get::<_, f64>(4)?)))
    })?;
    let found: HashMap<u32, (u32, u32, f64, f64)> = found.collect::<duckdb::Result<_>>()?;
    for p in rows_.iter_mut() {
        if let Some(&(f, a, s, e)) = found.get(&p.key) {
            (p.ex_frame, p.ex_action, p.ex_t0, p.ex_t1) = (f, a, s, e);
        }
    }
    Ok(())
}

struct QueueBusy {
    row: u32,
    actions: u64,
    busy: f64,
    gaps: u64,
    gap_time: f64,
}

struct Gap {
    row: u32,
    frame: Option<u32>,
    t0: f64,
    t1: f64,
    after: Option<u32>,
    before: u32,
}

struct BusyScan {
    queues: Vec<QueueBusy>,
    /// Largest gaps, longest first.
    top: Vec<Gap>,
}

/// One ordered scan of the window's actions (Arrow batches, no per-row conversion): per queue the busy
/// time (union of action intervals) and the gaps ≥ `min_gap` between the running max end and the next start.
fn busy_and_gaps(c: &Connection, trace: TraceId, f0: u32, f1: u32, min_gap: f64, keep: usize) -> ToolResult<BusyScan> {
    use duckdb::arrow::array::{Array, Float64Array, UInt32Array};
    let mut st = c.prepare_cached(
        "SELECT queue_row, start_ns, end_ns, id, frame FROM actions
         WHERE trace_id = ? AND frame BETWEEN ? AND ? ORDER BY queue_row, start_ns, id",
    )?;
    let mut out = BusyScan { queues: Vec::new(), top: Vec::new() };
    let mut prev: Option<(u32, f64, u32)> = None; // (row, running max end, last action id)
    let col_err = || ToolError::new("store_error", "unexpected column type in actions scan");
    for b in st.query_arrow(params![trace, f0, f1])? {
        let rows_ = b.column(0).as_any().downcast_ref::<UInt32Array>().ok_or_else(col_err)?;
        let s = b.column(1).as_any().downcast_ref::<Float64Array>().ok_or_else(col_err)?;
        let e = b.column(2).as_any().downcast_ref::<Float64Array>().ok_or_else(col_err)?;
        let ids = b.column(3).as_any().downcast_ref::<UInt32Array>().ok_or_else(col_err)?;
        let fr = b.column(4).as_any().downcast_ref::<UInt32Array>().ok_or_else(col_err)?;
        for i in 0..b.num_rows() {
            let (row, start, end, aid) = (rows_.value(i), s.value(i), e.value(i), ids.value(i));
            if out.queues.last().is_none_or(|q| q.row != row) {
                out.queues.push(QueueBusy { row, actions: 0, busy: 0.0, gaps: 0, gap_time: 0.0 });
                prev = None;
            }
            let Some(q) = out.queues.last_mut() else { continue };
            q.actions += 1;
            match prev {
                None => {
                    q.busy += (end - start).max(0.0);
                    prev = Some((row, end, aid));
                }
                Some((_, pe, pid)) => {
                    q.busy += (end - start.max(pe)).max(0.0);
                    let gap = start - pe;
                    if gap >= min_gap {
                        q.gaps += 1;
                        q.gap_time += gap;
                        let frame = if fr.is_null(i) { None } else { Some(fr.value(i)) };
                        let g = Gap { row, frame, t0: pe, t1: start, after: Some(pid), before: aid };
                        let pos = out.top.iter().position(|x| x.t1 - x.t0 < gap).unwrap_or(out.top.len());
                        if pos < keep {
                            out.top.insert(pos, g);
                            out.top.truncate(keep);
                        }
                    }
                    prev = Some((row, pe.max(end), aid));
                }
            }
        }
    }
    Ok(out)
}

/// Per pass: distribution of the per-frame (duration-weighted) value of one metric.
/// Per pass: stats across frames of Nsight's value over the pass's instance (docs/ALL_METRICS.md "Nsight-exact
/// values"; a frame with several actions of the pass is left out, a pass has one per frame by construction).
fn pass_metric_dists(conn: &Connection, trace: TraceId, f0: u32, f1: u32, key: MetricKey) -> ToolResult<HashMap<u32, Dist>> {
    let shown = crate::exact::shown_filter(conn, trace)?;
    let v = rows(
        conn,
        &format!(
        "WITH a AS (SELECT id, pass_key, frame FROM actions
                    WHERE trace_id = ?1 AND frame BETWEEN ?2 AND ?3),
              one AS (SELECT pass_key, frame FROM a GROUP BY pass_key, frame HAVING count(*) = 1),
              v AS (SELECT action_id, value FROM action_values v
                    WHERE trace_id = ?1 AND metric_index = ?4 AND sub_index = ?5 AND value IS NOT NULL AND {shown}),
              pv AS (SELECT a.pass_key, a.frame, v.value AS x
                     FROM a JOIN v ON v.action_id = a.id JOIN one ON one.pass_key = a.pass_key AND one.frame = a.frame),
              st AS (SELECT pass_key, count(*) AS n, avg(x) AS mean, quantile_cont(x, [0.5, 0.1, 0.9]) AS q, min(x) AS mn,
                            max(x) AS mx, coalesce(stddev_pop(x), 0) AS sd FROM pv GROUP BY pass_key)
         SELECT pass_key, n, mean, q[1], q[2], q[3], mn, mx, sd FROM st"
        ),
        params![trace, f0, f1, key.metric_index, key.sub_index],
        |r| {
            let mean: f64 = r.get(2)?;
            let sd: f64 = r.get(8)?;
            Ok((
                r.get::<_, u32>(0)?,
                Dist {
                    n: r.get::<_, i64>(1)?.max(0) as usize,
                    mean,
                    median: r.get(3)?,
                    p10: r.get(4)?,
                    p90: r.get(5)?,
                    min: r.get(6)?,
                    max: r.get(7)?,
                    cv: if mean == 0.0 { 0.0 } else { sd / mean.abs() },
                },
            ))
        },
    )?;
    Ok(v.into_iter().collect())
}

fn instance_json(frame: u32, action: u32, t0: f64, t1: f64, dur: f64) -> Value {
    json!({"frame": frame, "action_id": action, "t0_ns": ns(t0), "t1_ns": ns(t1), "gpu_time_us": us(dur)})
}

fn pass_row_json(p: &PassRow, frame_median: f64, paths: &HashMap<u32, String>, queues: &HashMap<u32, String>) -> Value {
    let mut v = json!({
        "pass_key": p.key,
        "label": p.label,
        "queue": queues.get(&p.queue_row).cloned().unwrap_or_else(|| p.queue_row.to_string()),
        "gpu_time_us": {"median": us(p.dist.median), "p10": us(p.dist.p10), "p90": us(p.dist.p90)},
        "pct_of_frame": if frame_median > 0.0 { pct(p.dist.median / frame_median * 100.0) } else { 0.0 },
        "frames": p.dist.n,
        "timing": duration_reliability(p.dist.median),
        "typical": instance_json(p.ex_frame, p.ex_action, p.ex_t0, p.ex_t1, p.dist.median),
    });
    if let Some((api, source)) = &p.label_note {
        v["api_label"] = json!(api);
        v["label_from"] = json!(model::label_source_text(source));
    }
    if p.actions_per_frame > 1 {
        v["actions_per_frame"] = json!(p.actions_per_frame);
    }
    if let Some(path) = paths.get(&p.ex_action) {
        v["marker_path"] = json!(path);
    }
    v
}

/// Innermost marker of each action id → marker path, keyed by action id.
fn action_marker_paths(conn: &Connection, trace: TraceId, actions: &[u32]) -> ToolResult<HashMap<u32, String>> {
    if actions.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = format!(
        "SELECT id, marker FROM actions WHERE trace_id = ? AND marker IS NOT NULL AND id IN ({})",
        int_list(actions)
    );
    let mut st = conn.prepare(&sql)?;
    let am: Vec<(u32, u32)> = st.query_map(params![trace], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<duckdb::Result<_>>()?;
    let mids: Vec<u32> = am.iter().map(|x| x.1).collect();
    let paths = marker_paths(conn, trace, &mids)?;
    Ok(am.into_iter().filter_map(|(a, m)| paths.get(&m).map(|p| (a, p.clone()))).collect())
}

// ------------------------------------------------------------------------------------------------
// argument types
// ------------------------------------------------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoArgs {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListTracesArgs {
    /// Max traces to return (default 50).
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TraceArgs {
    /// Trace id from list_traces. Default: the trace selected in the app, else the latest import.
    #[serde(default)]
    pub trace: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrameSummaryArgs {
    /// Trace id (default: selected / latest).
    #[serde(default)]
    pub trace: Option<i64>,
    /// A single frame index. Overrides frame_start/frame_end.
    #[serde(default)]
    pub frame: Option<u32>,
    /// First frame (inclusive, default 0).
    #[serde(default)]
    pub frame_start: Option<u32>,
    /// Last frame (inclusive, default last).
    #[serde(default)]
    pub frame_end: Option<u32>,
    /// Passes to list (default 12, max 50).
    #[serde(default)]
    pub limit: Option<u32>,
    /// Smallest idle gap to report, us (default max(1 us, 0.5% of the median frame)).
    #[serde(default)]
    pub min_gap_us: Option<f64>,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SortBy {
    Time,
    Metric,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TopPassesArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    #[serde(default)]
    pub frame_start: Option<u32>,
    #[serde(default)]
    pub frame_end: Option<u32>,
    /// "time" (median GPU time per frame, default) or "metric" (median of `metric`).
    #[serde(default)]
    pub sort_by: Option<SortBy>,
    /// Metric name, counter id or key "metric:sub". Required for sort_by=metric; otherwise added as a column.
    #[serde(default)]
    pub metric: Option<String>,
    /// Default 20, max 100.
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PassStatsArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    /// Pass key from frame_summary / top_passes.
    #[serde(default)]
    pub pass_key: Option<u32>,
    /// Alternative to pass_key: exact pass label, or a unique substring of one.
    #[serde(default)]
    pub pass_label: Option<String>,
    #[serde(default)]
    pub frame_start: Option<u32>,
    #[serde(default)]
    pub frame_end: Option<u32>,
    /// Metric names / keys. Default: every metric with per-action values.
    #[serde(default)]
    pub metrics: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Include {
    Actions,
    Markers,
    Ranges,
    ApiEvents,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueryRangeArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    /// Window start, ns from trace start.
    pub t0_ns: f64,
    /// Window end, ns (exclusive).
    pub t1_ns: f64,
    /// Kinds to list (default ["actions", "markers"]).
    #[serde(default)]
    pub include: Option<Vec<Include>>,
    /// Items per kind (default 40, max 200).
    #[serde(default)]
    pub limit: Option<u32>,
    /// Skip this many items per kind (paging).
    #[serde(default)]
    pub offset: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MetricInRangeArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    /// Metric name, counter id or key "metric:sub".
    pub metric: String,
    pub t0_ns: f64,
    pub t1_ns: f64,
    /// Equal time buckets with min/mean/max each (0-64, default 0 = none).
    #[serde(default)]
    pub buckets: Option<u32>,
    /// Per-action values to list (default 20, max 100).
    #[serde(default)]
    pub actions_limit: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApiCallsArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    /// Position in call order to start at (default 0).
    #[serde(default)]
    pub offset: Option<u32>,
    /// Default 40, max 200.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Anchor on the first call linked to this action (starts `context` calls before it).
    #[serde(default)]
    pub action_id: Option<u32>,
    /// Anchor on the first call linked to this queue range (pipeline bind, barrier, submit…).
    #[serde(default)]
    pub range_id: Option<u32>,
    /// Calls shown before the anchor (default 5).
    #[serde(default)]
    pub context: Option<u32>,
    /// Case-insensitive substring of the function name, e.g. "Barrier".
    #[serde(default)]
    pub function: Option<String>,
    /// Exact call type: action, barrier, bind_pipeline, begin_marker, end_marker, submit, generic_rangeless.
    #[serde(default)]
    pub call_type: Option<String>,
    #[serde(default)]
    pub frame: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareArgs {
    /// Baseline trace id.
    pub trace_a: i64,
    /// Trace id to compare against the baseline.
    pub trace_b: i64,
    #[serde(default)]
    pub frame_start_a: Option<u32>,
    #[serde(default)]
    pub frame_end_a: Option<u32>,
    #[serde(default)]
    pub frame_start_b: Option<u32>,
    #[serde(default)]
    pub frame_end_b: Option<u32>,
    /// Pass rows (default 25, or 10 with metrics; max 100), largest |delta| first.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Hide passes whose |delta| is below this, us (default 0).
    #[serde(default)]
    pub min_delta_us: Option<f64>,
    /// Metric names or indices from metric_catalog (1-8; resolved in trace_a, matched by name in trace_b): per matched
    /// pass, the median per frame of Nsight's value in A and B, delta, delta % and significance.
    #[serde(default)]
    pub metrics: Vec<String>,
    /// Sub-metric per metric (index or name/unit, derivable only; default the base): one value for all, or one per metric.
    #[serde(default)]
    pub subs: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PassRangeArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    pub pass_key: u32,
    #[serde(default)]
    pub frame_start: Option<u32>,
    #[serde(default)]
    pub frame_end: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RangeArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    pub t0_ns: f64,
    pub t1_ns: f64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActionArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    pub action_id: u32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HotspotArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    /// Shaders with samples in this pass (over frame_start..frame_end).
    #[serde(default)]
    pub pass_key: Option<u32>,
    /// Shaders with samples in this action.
    #[serde(default)]
    pub action_id: Option<u32>,
    /// One shader (from `shaders`).
    #[serde(default)]
    pub shader_index: Option<u32>,
    #[serde(default)]
    pub frame_start: Option<u32>,
    #[serde(default)]
    pub frame_end: Option<u32>,
    /// Lines per shader (default 10, max 40).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindShaderSourceArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    /// A shader of the trace (from `shaders` / `shader_hotspots`): its entry point, stage and SPIR-V names are used.
    #[serde(default)]
    pub shader_index: Option<u32>,
    /// Entry point name (e.g. "gather_far"), when there is no shader index (or to override its name).
    #[serde(default)]
    pub entry_point: Option<String>,
    /// Stage filter: compute, vertex, fragment, ray_tracing.
    #[serde(default)]
    pub stage: Option<String>,
    /// Candidates returned (default 5, max 10).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShadersArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    /// Only the shaders with samples in this pass.
    #[serde(default)]
    pub pass_key: Option<u32>,
    #[serde(default)]
    pub frame_start: Option<u32>,
    #[serde(default)]
    pub frame_end: Option<u32>,
}

// ------------------------------------------------------------------------------------------------
// tools
// ------------------------------------------------------------------------------------------------

fn triage_guide(_ctx: &Ctx<'_>, _a: NoArgs) -> ToolResult<Value> {
    Ok(json!({"guide": guide::TRIAGE_GUIDE}))
}

fn list_traces(ctx: &Ctx<'_>, a: ListTracesArgs) -> ToolResult<Value> {
    let all = all_traces(ctx.conn)?;
    let total = all.len();
    let offset = a.offset.unwrap_or(0) as usize;
    let limit = a.limit.unwrap_or(50).clamp(1, 200) as usize;
    let traces: Vec<Value> = all
        .iter()
        .rev() // newest first
        .skip(offset)
        .take(limit)
        .map(|m| {
            json!({
                "trace": m.id, "name": m.name, "app": m.app_name, "gpu": m.gpu_name, "gpu_clocks": m.gpu_clocks,
                "frames": m.frame_count, "actions": m.action_count, "duration_us": us(m.duration_ns),
                "frame_source": m.frame_source, "imported_at_ms": m.imported_at_ms,
            })
        })
        .collect();
    Ok(json!({"total": total, "offset": offset, "traces": traces,
              "next": "trace_overview(trace) for one trace; frame_summary(trace) for the frame breakdown"}))
}

fn trace_overview(ctx: &Ctx<'_>, a: TraceArgs) -> ToolResult<Value> {
    let c = ctx.conn;
    let m = resolve_trace(ctx, a.trace)?;
    let id = m.id;
    let frames = all_frames(c, id)?;
    let durs: Vec<f64> = frames.iter().map(|f| f.2 - f.1).collect();
    let frame_stats = Dist::of(&durs).map(|d| {
        let slow = frames.iter().max_by(|x, y| (x.2 - x.1).total_cmp(&(y.2 - y.1)));
        let mut v = d.json_us();
        if let Some(s) = slow {
            v["slowest"] = json!({"frame": s.0, "t0_ns": ns(s.1), "t1_ns": ns(s.2), "duration_us": us(s.2 - s.1)});
        }
        v
    });
    let covered_frames = match m.metric_coverage_end_ns {
        Some(end) => frames.iter().filter(|f| f.2 <= end).count(),
        None => frames.len(),
    };

    let qcount: HashMap<u32, (i64, f64)> = rows(
        c,
        "SELECT queue_row, count(*), sum(end_ns - start_ns) FROM actions WHERE trace_id = ? GROUP BY queue_row",
        params![id],
        |r| Ok((r.get::<_, u32>(0)?, (r.get::<_, i64>(1)?, r.get::<_, f64>(2)?))),
    )?
    .into_iter()
    .collect();
    let queues: Vec<Value> = rows(
        c,
        "SELECT row, device_index, queue_index, kind, name FROM queues WHERE trace_id = ? ORDER BY row",
        params![id],
        |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?, r.get::<_, u32>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?)),
    )?
    .into_iter()
    .map(|(row, dev, q, kind, name)| {
        let (n, busy) = qcount.get(&row).copied().unwrap_or((0, 0.0));
        json!({"row": row, "device": dev, "queue": q, "kind": kind, "name": name, "actions": n, "action_time_us": us(busy)})
    })
    .collect();

    let contexts = rows(
        c,
        "SELECT process_name, pid, start_ns, end_ns FROM contexts WHERE trace_id = ? AND NOT is_target ORDER BY end_ns - start_ns DESC",
        params![id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<u32>>(1)?, r.get::<_, f64>(2)?, r.get::<_, f64>(3)?)),
    )?;
    let foreign_total: f64 = contexts.iter().map(|x| x.3 - x.2).sum();
    let foreign: Vec<Value> = contexts
        .iter()
        .take(5)
        .map(|(p, pid, s, e)| json!({"process": p, "pid": pid, "t0_ns": ns(*s), "t1_ns": ns(*e), "duration_us": us(e - s)}))
        .collect();

    let ms = metrics(c, id)?;
    let with_data: Vec<Value> = ms
        .iter()
        .filter(|m| m.has_values || m.has_series)
        .map(|m| {
            let mut v = metric_json(c, id, m);
            v["per_action_values"] = json!(m.has_values);
            v["series"] = json!(m.has_series);
            v
        })
        .collect();
    let values_frames = row(
        c,
        "SELECT min(a.frame), max(a.frame), bool_and(v.exact) FROM action_values v JOIN actions a ON a.trace_id = v.trace_id AND a.id = v.action_id
         WHERE v.trace_id = ? AND v.value IS NOT NULL",
        params![id],
        |r| Ok((r.get::<_, Option<u32>>(0)?, r.get::<_, Option<u32>>(1)?, r.get::<_, Option<bool>>(2)?)),
    )?;
    let counts = row(
        c,
        "SELECT (SELECT count(*) FROM markers WHERE trace_id = ?1), (SELECT count(*) FROM passes WHERE trace_id = ?1),
                (SELECT count(*) FROM api_events WHERE trace_id = ?1),
                (SELECT count(*) FROM queue_ranges WHERE trace_id = ?1 AND kind = 2),
                (SELECT count(*) FROM queue_ranges WHERE trace_id = ?1 AND kind = 2 AND debug_name IS NOT NULL)",
        params![id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)),
    )?
    .unwrap_or_default();

    let mut notes: Vec<String> = Vec::new();
    match clocks_locked(&m) {
        Some(true) => {}
        Some(false) => notes.push("GPU clocks not locked: timings vary with boost; compare runs with care".into()),
        None => notes.push("GPU clock setting unknown".into()),
    }
    if let Some(end) = m.metric_coverage_end_ns {
        notes.push(format!(
            "metrics stop at {} ns (counter buffer ran out): only {covered_frames} of {} frames have metric data",
            end.round() as i64,
            frames.len()
        ));
    }
    if counts.4 == 0 && counts.0 == 0 {
        notes.push("no debug markers and no pipeline debug names: passes are identified by position in the frame".into());
    }
    let capture = crate::shaderprof::capture_json(c, id);
    if capture["timings_perturbed"] == json!(true) {
        notes.insert(0, crate::shaderprof::TIMING_CAVEAT.to_string());
    }

    Ok(json!({
        "trace": id,
        "name": m.name,
        "path": m.path,
        "app": m.app_name,
        "gpu": m.gpu_name,
        "gpu_clocks": m.gpu_clocks,
        "clocks_locked": clocks_locked(&m),
        "metric_set": m.metric_set,
        "pm_bandwidth_mb": m.pm_bandwidth_mb,
        "pm_sample_interval_ns": m.sample_interval_ns,
        "warp_sampling_interval_cycles": m.warp_sampling_interval,
        "duration_us": us(m.duration_ns),
        "frames": {"count": frames.len(), "source": m.frame_source, "frame_time": frame_stats,
                   "with_metrics": covered_frames},
        "metric_coverage_end_ns": m.metric_coverage_end_ns.map(ns),
        "per_action_values_frames": values_frames.and_then(|(a, b, exact)| a.zip(b).map(|(a, b)| json!({"start": a, "end": b, "exact": exact}))),
        "actions": m.action_count,
        "queues": queues,
        "markers": counts.0,
        "passes": counts.1,
        "api_calls": counts.2,
        "pipelines": {"bindings": counts.3, "with_debug_name": counts.4},
        "foreign_gpu_contexts": {"count": contexts.len(), "total_us": us(foreign_total), "largest": foreign},
        "metrics": {"catalog_sub_metrics": ms.len(), "with_data": with_data},
        "analysis": analysis::analysis_state(c, id),
        "capture": capture,
        "warnings": m.warnings,
        "notes": notes,
        "next": "frame_summary(trace) for top passes and idle gaps",
    }))
}

fn frame_summary(ctx: &Ctx<'_>, a: FrameSummaryArgs) -> ToolResult<Value> {
    let c = ctx.conn;
    let m = resolve_trace(ctx, a.trace)?;
    let id = m.id;
    let w = frame_window(c, id, a.frame, a.frame_start, a.frame_end)?;
    let durs: Vec<f64> = w.frames.iter().map(|f| f.2 - f.1).collect();
    let fd = Dist::of(&durs).ok_or_else(|| ToolError::new("no_frames", "empty frame window"))?;
    let limit = a.limit.unwrap_or(12).clamp(1, 50) as usize;

    let mut passes = pass_rows(c, id, w.f0, w.f1)?;
    passes.sort_by(|x, y| y.dist.median.total_cmp(&x.dist.median).then(x.key.cmp(&y.key)));
    fill_typical(c, id, w.f0, w.f1, &mut passes.iter_mut().take(limit).collect::<Vec<_>>())?;
    let shown: Vec<&PassRow> = passes.iter().take(limit).collect();
    let ex: Vec<u32> = shown.iter().map(|p| p.ex_action).collect();
    let paths = action_marker_paths(c, id, &ex)?;
    let queues = queue_names(c, id)?;
    let sum_median: f64 = passes.iter().map(|p| p.dist.median).sum();
    let pass_json: Vec<Value> = shown.iter().map(|p| pass_row_json(p, fd.median, &paths, &queues)).collect();

    // GPU busy time and idle gaps per queue: walk actions in start order, tracking the running max end.
    let min_gap = a.min_gap_us.map(|u| u * 1e3).unwrap_or_else(|| (fd.median * 0.005).max(1000.0));
    let scan = busy_and_gaps(c, id, w.f0, w.f1, min_gap, 8)?;
    let span = (w.t1 - w.t0).max(1.0);
    let nf = w.frames.len().max(1) as f64;
    let queue_json: Vec<Value> = scan
        .queues
        .iter()
        .map(|q| {
            json!({"queue": queues.get(&q.row).cloned().unwrap_or_else(|| q.row.to_string()), "row": q.row, "actions": q.actions,
                   "busy_pct": pct(q.busy / span * 100.0), "busy_us_per_frame": us(q.busy / nf),
                   "idle_gaps": q.gaps, "idle_in_gaps_us_per_frame": us(q.gap_time / nf)})
        })
        .collect();
    let ids: Vec<u32> = scan.top.iter().flat_map(|g| [g.after, Some(g.before)]).flatten().collect();
    let labels: HashMap<u32, String> = if ids.is_empty() {
        HashMap::new()
    } else {
        let mut st = c.prepare(&format!("SELECT id, label FROM actions WHERE trace_id = ? AND id IN ({})", int_list(&ids)))?;
        let it = st.query_map(params![id], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?)))?;
        it.collect::<duckdb::Result<_>>()?
    };
    let gaps: Vec<Value> = scan
        .top
        .iter()
        .map(|g| {
            json!({
                "queue_row": g.row, "frame": g.frame, "t0_ns": ns(g.t0), "t1_ns": ns(g.t1), "duration_us": us(g.t1 - g.t0),
                "after": {"action_id": g.after, "label": g.after.and_then(|x| labels.get(&x))},
                "before": {"action_id": g.before, "label": labels.get(&g.before)},
            })
        })
        .collect();

    let slow = w.frames.iter().max_by(|x, y| (x.2 - x.1).total_cmp(&(y.2 - y.1)));
    let mut frame_json = frames_json(&w);
    frame_json["frame_time"] = fd.json_us();
    if let Some(s) = slow {
        frame_json["slowest"] = json!({"frame": s.0, "t0_ns": ns(s.1), "t1_ns": ns(s.2), "duration_us": us(s.2 - s.1)});
    }
    let covered = match m.metric_coverage_end_ns {
        Some(end) if w.t1 > end => json!(format!("metrics end at {} ns: frames after it have no metric values", end.round() as i64)),
        _ => json!(true),
    };
    Ok(json!({
        "trace": id,
        "gpu_clocks": m.gpu_clocks,
        "frames": frame_json,
        "queues": queue_json,
        "idle_gap_min_us": us(min_gap),
        "largest_idle_gaps": gaps,
        "passes_total": passes.len(),
        "passes_sum_median_us": us(sum_median),
        "passes": pass_json,
        "metrics_cover_window": covered,
        "next": "pass_stats(pass_key) on the top passes; top_passes(sort_by=metric) to rank by a limiter metric",
    }))
}

fn top_passes(ctx: &Ctx<'_>, a: TopPassesArgs) -> ToolResult<Value> {
    let c = ctx.conn;
    let m = resolve_trace(ctx, a.trace)?;
    let id = m.id;
    let w = frame_window(c, id, None, a.frame_start, a.frame_end)?;
    let sort = a.sort_by.unwrap_or(SortBy::Time);
    let all_m = if a.metric.is_some() { metrics(c, id)? } else { Vec::new() };
    let metric = match &a.metric {
        Some(q) => Some(resolve_metric(&all_m, q)?),
        None if sort == SortBy::Metric => return Err(ToolError::bad_args("sort_by=metric needs `metric`")),
        None => None,
    };
    if let Some(mi) = metric {
        if !mi.has_values {
            return Err(ToolError::new("no_values", format!("{} has no per-action values in trace {id}", mi.name))
                .hint("trace_overview lists metrics with per_action_values=true; metric_in_range works on series"));
        }
    }
    let durs: Vec<f64> = w.frames.iter().map(|f| f.2 - f.1).collect();
    let frame_median = Dist::of(&durs).map_or(0.0, |d| d.median);
    let mut passes = pass_rows(c, id, w.f0, w.f1)?;
    // Nsight's values of the metric per pass instance: fetch the missing ones through the app
    let mut fetch = None;
    let mut pending: u64 = 0;
    if let Some(mi) = metric {
        let st = crate::allmetrics::store_of(ctx)?;
        let lane = model::LaneSpec { metric_index: mi.key.metric_index, sub_index: mi.key.sub_index, scale: model::LaneScale::None };
        let count = |st: &store::Store| -> ToolResult<u64> {
            Ok(st
                .metric_pass_stats(id, Some((w.f0, w.f1)), &[lane], &[false])
                .map_err(crate::allmetrics::store_err)?
                .iter()
                .flat_map(|r| r.pending.iter())
                .map(|&n| u64::from(n))
                .sum())
        };
        pending = count(&st)?;
        if pending > 0 {
            let req = model::ExactRequest {
                frame_start: Some(w.f0),
                frame_end: Some(w.f1),
                window_start_ns: None,
                window_end_ns: None,
                groups: vec![model::ExactGroup { passes: passes.iter().map(|p| p.key).collect(), lanes: vec![lane], ranges: Vec::new(), tier: 0 }],
            };
            fetch = crate::exact::ensure(ctx, id, req, pending);
            pending = count(&st)?;
        }
    }
    let mvals = match metric {
        Some(mi) => pass_metric_dists(c, id, w.f0, w.f1, mi.key)?,
        None => HashMap::new(),
    };
    match sort {
        SortBy::Time => passes.sort_by(|x, y| y.dist.median.total_cmp(&x.dist.median).then(x.key.cmp(&y.key))),
        SortBy::Metric => passes.sort_by(|x, y| {
            let vx = mvals.get(&x.key).map_or(f64::NEG_INFINITY, |d| d.median);
            let vy = mvals.get(&y.key).map_or(f64::NEG_INFINITY, |d| d.median);
            vy.total_cmp(&vx).then(x.key.cmp(&y.key))
        }),
    }
    let offset = a.offset.unwrap_or(0) as usize;
    let limit = a.limit.unwrap_or(20).clamp(1, 100) as usize;
    fill_typical(c, id, w.f0, w.f1, &mut passes.iter_mut().skip(offset).take(limit).collect::<Vec<_>>())?;
    let page: Vec<&PassRow> = passes.iter().skip(offset).take(limit).collect();
    let ex: Vec<u32> = page.iter().map(|p| p.ex_action).collect();
    let paths = action_marker_paths(c, id, &ex)?;
    let queues = queue_names(c, id)?;
    let out: Vec<Value> = page
        .iter()
        .map(|p| {
            let mut v = pass_row_json(p, frame_median, &paths, &queues);
            if metric.is_some() {
                v["metric"] = match mvals.get(&p.key) {
                    Some(d) => json!({"median": sig(d.median), "p10": sig(d.p10), "p90": sig(d.p90), "n": d.n,
                                      "cv_pct": pct(d.cv * 100.0),
                                      "reliability": metric_reliability(d.cv, p.dist.median, m.sample_interval_ns)}),
                    None => json!(null),
                };
            }
            v
        })
        .collect();
    Ok(json!({
        "trace": id,
        "frames": frames_json(&w),
        "frame_time_median_us": us(frame_median),
        "sort_by": if sort == SortBy::Time { "time" } else { "metric" },
        "metric": metric.map(|m| metric_json(ctx.conn, id, m)),
        "metric_values": metric.map(|_| json!({"source": "Nsight's value over each pass instance", "pending_instances": pending, "nsight_fetch": fetch})),
        "total": passes.len(),
        "offset": offset,
        "passes": out,
    }))
}

/// Find a pass by key or label.
pub(crate) fn resolve_pass(c: &Connection, trace: TraceId, key: Option<u32>, label: Option<&str>) -> ToolResult<(u32, String, u32)> {
    let all = rows(c, "SELECT key, label, queue_row FROM passes WHERE trace_id = ? ORDER BY order_ns, key", params![trace], |r| {
        Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get::<_, u32>(2)?))
    })?;
    if let Some(k) = key {
        return all
            .into_iter()
            .find(|p| p.0 == k)
            .ok_or_else(|| ToolError::bad_args(format!("no pass with key {k} in trace {trace}")).hint("frame_summary / top_passes list pass keys"));
    }
    let Some(q) = label else { return Err(ToolError::bad_args("give pass_key or pass_label")) };
    // a label naming shaders ("#26 gather_far · vkCmdDispatch") also answers to its API-call label
    let notes = crate::db::pass_label_notes(c, trace);
    let api = |p: &(u32, String, u32)| notes.get(&p.0).map(|n| n.0.as_str());
    if let Some(p) = all.iter().find(|p| p.1 == q || api(p) == Some(q)) {
        return Ok(p.clone());
    }
    let lq = q.to_lowercase();
    let cands: Vec<_> = all.iter().filter(|p| p.1.to_lowercase().contains(&lq) || api(p).is_some_and(|a| a.to_lowercase().contains(&lq))).collect();
    match cands.len() {
        1 => Ok((*cands[0]).clone()),
        0 => Err(ToolError::bad_args(format!("no pass label contains \"{q}\""))),
        n => Err(ToolError::bad_args(format!(
            "\"{q}\" matches {n} passes: {}",
            cands.iter().take(8).map(|p| format!("{} (key {})", p.1, p.0)).collect::<Vec<_>>().join("; ")
        ))
        .hint("use pass_key")),
    }
}

fn pass_stats(ctx: &Ctx<'_>, a: PassStatsArgs) -> ToolResult<Value> {
    let c = ctx.conn;
    let m = resolve_trace(ctx, a.trace)?;
    let id = m.id;
    let (key, label, qrow) = resolve_pass(c, id, a.pass_key, a.pass_label.as_deref())?;
    let w = frame_window(c, id, None, a.frame_start, a.frame_end)?;
    // per frame: summed GPU time, first action, span
    let per_frame = rows(
        c,
        "SELECT frame, sum(end_ns - start_ns), min(id), min(start_ns), max(end_ns), count(*) FROM actions
         WHERE trace_id = ?1 AND pass_key = ?2 AND frame BETWEEN ?3 AND ?4 GROUP BY frame ORDER BY frame",
        params![id, key, w.f0, w.f1],
        |r| Ok((r.get::<_, u32>(0)?, r.get::<_, f64>(1)?, r.get::<_, u32>(2)?, r.get::<_, f64>(3)?, r.get::<_, f64>(4)?, r.get::<_, i64>(5)?)),
    )?;
    if per_frame.is_empty() {
        return Err(ToolError::new("no_instances", format!("pass {key} has no actions in frames {}..={}", w.f0, w.f1)));
    }
    let durs: Vec<f64> = per_frame.iter().map(|x| x.1).collect();
    let dd = Dist::of(&durs).ok_or_else(|| ToolError::new("no_instances", "no durations"))?;

    let all_m = metrics(c, id)?;
    let wanted: Vec<&MetricInfo> = match &a.metrics {
        Some(names) => names.iter().map(|q| resolve_metric(&all_m, q)).collect::<ToolResult<_>>()?,
        None => all_m.iter().filter(|m| m.has_values).collect(),
    };
    // per frame: Nsight's value over the pass's instance (docs/ALL_METRICS.md "Nsight-exact values"); missing ones
    // are fetched through the app, still missing ones reported as pending (never estimated)
    let st = crate::allmetrics::store_of(ctx)?;
    let frames_of = |st: &store::Store, k: MetricKey| st.pass_frame_values(id, key, Some(k), Some((w.f0, w.f1))).map_err(crate::allmetrics::store_err);
    let mut pending: u64 = 0;
    for mi in &wanted {
        pending += frames_of(&st, mi.key)?.iter().filter(|f| f.pending).count() as u64;
    }
    let fetch = if pending > 0 {
        let lanes: Vec<model::LaneSpec> =
            wanted.iter().map(|m| model::LaneSpec { metric_index: m.key.metric_index, sub_index: m.key.sub_index, scale: model::LaneScale::None }).collect();
        let req = model::ExactRequest {
            frame_start: Some(w.f0),
            frame_end: Some(w.f1),
            window_start_ns: None,
            window_end_ns: None,
            groups: vec![model::ExactGroup { passes: vec![key], lanes, ranges: Vec::new(), tier: 0 }],
        };
        crate::exact::ensure(ctx, id, req, pending)
    } else {
        None
    };
    let local = st.local_exact_metrics(id).unwrap_or_default();
    let mut metric_json_rows = Vec::new();
    for mi in &wanted {
        let fv = frames_of(&st, mi.key)?;
        let xs: Vec<f64> = fv.iter().filter_map(|f| f.value).collect();
        let waiting = fv.iter().filter(|f| f.pending).count();
        let mut v = metric_json(ctx.conn, id, mi);
        v["source"] = json!(if local.contains(&mi.key.metric_index) { "pm_samples_checked" } else { "nsight" });
        match Dist::of(&xs) {
            Some(d) if waiting == 0 => {
                v["stats"] = d.json_values();
                v["reliability"] = json!(metric_reliability(d.cv, dd.median, m.sample_interval_ns));
            }
            _ if waiting > 0 => {
                v["stats"] = json!(null);
                v["pending_frames"] = json!(waiting);
                v["note"] = json!("Nsight values still to fetch for these frames: no stats until all are in (never estimated)");
            }
            _ => {
                v["stats"] = json!(null);
                v["note"] = json!("Nsight has no value for this pass in this frame range (beyond metric coverage, or 0/0)");
            }
        }
        metric_json_rows.push(v);
    }

    // instances to cite: typical (closest to median), fastest, slowest, and the first few
    let pick = |f: &dyn Fn(&(u32, f64, u32, f64, f64, i64)) -> f64| {
        per_frame.iter().min_by(|x, y| f(x).total_cmp(&f(y))).map(|x| instance_json(x.0, x.2, x.3, x.4, x.1))
    };
    let typical = pick(&|x| (x.1 - dd.median).abs());
    let fastest = pick(&|x| x.1);
    let slowest = pick(&|x| -x.1);
    let ex_action = per_frame[0].2;
    let path = action_marker_paths(c, id, &[ex_action])?.remove(&ex_action);
    let pipeline = row(
        c,
        "SELECT coalesce(r.debug_name, r.name) FROM actions a JOIN queue_ranges r ON r.trace_id = a.trace_id AND r.id = a.pipeline
         WHERE a.trace_id = ? AND a.id = ?",
        params![id, ex_action],
        |r| r.get::<_, String>(0),
    )?;
    let max_apf = per_frame.iter().map(|x| x.5).max().unwrap_or(1);
    let mut dur = dd.json_us();
    dur["reliability"] = json!(duration_reliability(dd.median));
    Ok(json!({
        "trace": id,
        "pass": {"pass_key": key, "label": label, "queue_row": qrow, "marker_path": path, "pipeline": pipeline,
                 "actions_per_frame": max_apf},
        "frames": frames_json(&w),
        "gpu_time": dur,
        "pm_sample_interval_ns": m.sample_interval_ns,
        "metrics": metric_json_rows,
        "instances": {"typical": typical, "fastest": fastest, "slowest": slowest,
                      "first": per_frame.iter().take(3).map(|x| instance_json(x.0, x.2, x.3, x.4, x.1)).collect::<Vec<_>>()},
        "nsight_fetch": fetch,
        "notes": "gpu_time = summed duration of the pass's actions per frame; metric stats are across frames of Nsight's value over the pass's instance in each frame (source nsight; pm_samples_checked = a PM stall metric computed from the samples after a per-trace spot check against Nsight). Reliability: timing reliable >= 10 us, noise < 5 us; metric CV < 10% ok, 10-25% rough, > 25% noise.",
    }))
}

fn check_window(t0: f64, t1: f64) -> ToolResult<()> {
    if !(t0.is_finite() && t1.is_finite() && t1 > t0) {
        return Err(ToolError::bad_args(format!("need t0_ns < t1_ns, got [{t0}, {t1})")));
    }
    Ok(())
}

fn query_range(ctx: &Ctx<'_>, a: QueryRangeArgs) -> ToolResult<Value> {
    let c = ctx.conn;
    let m = resolve_trace(ctx, a.trace)?;
    let id = m.id;
    check_window(a.t0_ns, a.t1_ns)?;
    let (t0, t1) = (a.t0_ns, a.t1_ns);
    let limit = a.limit.unwrap_or(40).clamp(1, 200);
    let offset = a.offset.unwrap_or(0);
    let include = a.include.clone().unwrap_or_else(|| vec![Include::Actions, Include::Markers]);
    let mut out = json!({"trace": id, "t0_ns": ns(t0), "t1_ns": ns(t1), "duration_us": us(t1 - t0)});
    // overlap: [start, end) intersects [t0, t1), zero-length items count when inside
    const OVERLAP: &str = "((end_ns > ?2 AND start_ns < ?3) OR (start_ns = end_ns AND start_ns >= ?2 AND start_ns < ?3))";
    let total = |table: &str, extra: &str| -> ToolResult<i64> {
        Ok(row(c, &format!("SELECT count(*) FROM {table} WHERE trace_id = ?1 AND {OVERLAP} {extra}"), params![id, t0, t1], |r| r.get(0))?
            .unwrap_or(0))
    };
    if include.contains(&Include::Actions) {
        let n = total("actions", "")?;
        let items = rows(
            c,
            &format!(
                "SELECT a.id, a.queue_row, a.frame, a.label, a.name, a.pass_key, p.label, a.start_ns, a.end_ns,
                        coalesce(r.debug_name, r.name), a.marker
                 FROM (SELECT * FROM actions WHERE trace_id = ?1 AND {OVERLAP} ORDER BY start_ns, id LIMIT ?4 OFFSET ?5) a
                 LEFT JOIN passes p ON p.trace_id = ?1 AND p.key = a.pass_key
                 LEFT JOIN queue_ranges r ON r.trace_id = ?1 AND r.id = a.pipeline
                 ORDER BY a.start_ns, a.id"
            ),
            params![id, t0, t1, limit, offset],
            |r| {
                Ok((
                    json!({
                        "action_id": r.get::<_, u32>(0)?, "queue_row": r.get::<_, u32>(1)?, "frame": r.get::<_, Option<u32>>(2)?,
                        "label": r.get::<_, String>(3)?, "call": r.get::<_, String>(4)?, "pass_key": r.get::<_, u32>(5)?,
                        "pass": r.get::<_, Option<String>>(6)?, "t0_ns": ns(r.get(7)?), "t1_ns": ns(r.get(8)?),
                        "duration_us": us(r.get::<_, f64>(8)? - r.get::<_, f64>(7)?), "pipeline": r.get::<_, Option<String>>(9)?,
                    }),
                    r.get::<_, Option<u32>>(10)?,
                ))
            },
        )?;
        let mids: Vec<u32> = items.iter().filter_map(|x| x.1).collect();
        let paths = marker_paths(c, id, &mids)?;
        let list: Vec<Value> = items
            .into_iter()
            .map(|(mut v, mk)| {
                if let Some(p) = mk.and_then(|mk| paths.get(&mk)) {
                    v["marker_path"] = json!(p);
                }
                v
            })
            .collect();
        out["actions"] = json!({"total": n, "offset": offset, "items": list});
    }
    if include.contains(&Include::Markers) {
        let n = total("markers", "")?;
        let list = rows(
            c,
            &format!(
                "SELECT id, queue_row, parent, depth, name, start_ns, end_ns, frame FROM markers
                 WHERE trace_id = ?1 AND {OVERLAP} ORDER BY start_ns, depth, id LIMIT ?4 OFFSET ?5"
            ),
            params![id, t0, t1, limit, offset],
            |r| {
                Ok(json!({"marker_id": r.get::<_, u32>(0)?, "queue_row": r.get::<_, u32>(1)?, "parent": r.get::<_, Option<u32>>(2)?,
                          "depth": r.get::<_, u32>(3)?, "name": r.get::<_, String>(4)?, "t0_ns": ns(r.get(5)?), "t1_ns": ns(r.get(6)?),
                          "duration_us": us(r.get::<_, f64>(6)? - r.get::<_, f64>(5)?), "frame": r.get::<_, Option<u32>>(7)?}))
            },
        )?;
        out["markers"] = json!({"total": n, "offset": offset, "items": list});
    }
    if include.contains(&Include::Ranges) {
        let n = total("queue_ranges", "")?;
        let list = rows(
            c,
            &format!(
                "SELECT id, kind, queue_row, idx, name, debug_name, start_ns, end_ns, frame FROM queue_ranges
                 WHERE trace_id = ?1 AND {OVERLAP} ORDER BY start_ns, kind, id LIMIT ?4 OFFSET ?5"
            ),
            params![id, t0, t1, limit, offset],
            |r| {
                let kind = match r.get::<_, u32>(1)? {
                    0 => "submit",
                    1 => "command_buffer",
                    2 => "pipeline",
                    3 => "barrier",
                    4 => "sync",
                    _ => "other",
                };
                Ok(json!({"range_id": r.get::<_, u32>(0)?, "kind": kind, "queue_row": r.get::<_, u32>(2)?, "index": r.get::<_, u32>(3)?,
                          "name": r.get::<_, String>(4)?, "debug_name": r.get::<_, Option<String>>(5)?,
                          "t0_ns": ns(r.get(6)?), "t1_ns": ns(r.get(7)?), "duration_us": us(r.get::<_, f64>(7)? - r.get::<_, f64>(6)?),
                          "frame": r.get::<_, Option<u32>>(8)?}))
            },
        )?;
        out["ranges"] = json!({"total": n, "offset": offset, "items": list});
    }
    if include.contains(&Include::ApiEvents) {
        let n = total("api_events", "AND start_ns IS NOT NULL")?;
        let list = rows(
            c,
            &format!(
                "SELECT pos, function_name, call_type, frame, queue_row, action, range_id, start_ns, end_ns FROM api_events
                 WHERE trace_id = ?1 AND start_ns IS NOT NULL AND {OVERLAP} ORDER BY start_ns, pos LIMIT ?4 OFFSET ?5"
            ),
            params![id, t0, t1, limit, offset],
            |r| {
                Ok(json!({"pos": r.get::<_, u32>(0)?, "function": r.get::<_, String>(1)?, "call_type": r.get::<_, String>(2)?,
                          "frame": r.get::<_, Option<u32>>(3)?, "queue_row": r.get::<_, Option<u32>>(4)?,
                          "action_id": r.get::<_, Option<u32>>(5)?, "range_id": r.get::<_, Option<u32>>(6)?,
                          "t0_ns": ns(r.get(7)?), "t1_ns": ns(r.get(8)?)}))
            },
        )?;
        out["api_calls"] = json!({"total": n, "offset": offset, "items": list, "note": "timed calls only; api_calls lists all calls in call order"});
    }
    Ok(out)
}

/// The store's series envelope (min / max / overlap-weighted mean per bucket). `skip_zero`: a ratio metric
/// (`model::is_ratio_metric`), whose 0 samples mean "nothing to measure" and are left out.
fn buckets_json(c: &Connection, id: TraceId, key: MetricKey, t0: f64, t1: f64, n: u32, skip_zero: bool) -> ToolResult<Vec<Value>> {
    let w = (t1 - t0) / n as f64;
    rows(
        c,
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
         SELECT b, min(value), max(value), CASE WHEN sum(ov) > 0 THEN sum(value * ov) / sum(ov) ELSE avg(value) END
         FROM y WHERE ov > 0 OR point GROUP BY b ORDER BY b",
        params![id, key.metric_index, key.sub_index, t0, t1, w, n as i64, skip_zero],
        |r| {
            let b: i64 = r.get(0)?;
            Ok(json!({"t0_ns": ns(t0 + b as f64 * w), "t1_ns": ns(t0 + (b + 1) as f64 * w),
                      "min": sig(r.get(1)?), "mean": sig(r.get(3)?), "max": sig(r.get(2)?)}))
        },
    )
}

fn metric_in_range(ctx: &Ctx<'_>, a: MetricInRangeArgs) -> ToolResult<Value> {
    let c = ctx.conn;
    let m = resolve_trace(ctx, a.trace)?;
    let id = m.id;
    check_window(a.t0_ns, a.t1_ns)?;
    let (t0, t1) = (a.t0_ns, a.t1_ns);
    let all_m = metrics(c, id)?;
    let mi = resolve_metric(&all_m, &a.metric)?;
    let key = mi.key;
    let mut out = json!({"trace": id, "metric": metric_json(c, id, mi), "t0_ns": ns(t0), "t1_ns": ns(t1), "duration_us": us(t1 - t0),
                         "pm_sample_interval_ns": m.sample_interval_ns});
    if let Some(end) = m.metric_coverage_end_ns {
        if t1 > end {
            out["coverage"] = json!(format!("metrics end at {} ns; the window extends past it", end.round() as i64));
        }
    }
    // Nsight's value over the window (docs/ALL_METRICS.md "Nsight-exact values"), fetched through the app when missing
    {
        let st = crate::allmetrics::store_of(ctx)?;
        let read = |st: &store::Store| st.exact_range_value(id, key.metric_index, key.sub_index, t0, t1).map_err(crate::allmetrics::store_err);
        let mut v = read(&st)?;
        let mut fetch = None;
        if v.is_none() {
            let lane = model::LaneSpec { metric_index: key.metric_index, sub_index: key.sub_index, scale: model::LaneScale::None };
            let req = model::ExactRequest {
                frame_start: None,
                frame_end: None,
                window_start_ns: None,
                window_end_ns: None,
                groups: vec![model::ExactGroup { passes: Vec::new(), lanes: vec![lane], ranges: vec![(t0, t1)], tier: 0 }],
            };
            fetch = crate::exact::ensure(ctx, id, req, 1);
            v = read(&st)?;
        }
        out["value"] = match v {
            Some(x) => json!({"nsight": x.map(sig), "pending": false}),
            None => json!({"nsight": null, "pending": true, "nsight_fetch": fetch}),
        };
    }
    // a ratio's 0 samples are 0/0 (no warps / requests in that sample): not averaged in
    let skip_zero = model::is_ratio_metric(mi.name.trim());
    if mi.has_series {
        let s = row(
            c,
            "WITH s AS (SELECT start_ns, end_ns, value, least(end_ns, ?5) - greatest(start_ns, ?4) AS ov FROM samples
                        WHERE trace_id = ?1 AND metric_index = ?2 AND sub_index = ?3 AND end_ns > ?4 AND start_ns < ?5
                          AND NOT (?6 AND value = 0))
             SELECT count(*), min(value), max(value), CASE WHEN sum(ov) > 0 THEN sum(value * ov) / sum(ov) ELSE avg(value) END,
                    arg_max(start_ns, value), arg_max(end_ns, value), arg_min(start_ns, value), arg_min(end_ns, value) FROM s",
            params![id, key.metric_index, key.sub_index, t0, t1, skip_zero],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<f64>>(1)?,
                    r.get::<_, Option<f64>>(2)?,
                    r.get::<_, Option<f64>>(3)?,
                    (r.get::<_, Option<f64>>(4)?, r.get::<_, Option<f64>>(5)?),
                    (r.get::<_, Option<f64>>(6)?, r.get::<_, Option<f64>>(7)?),
                ))
            },
        )?;
        out["series"] = match s {
            Some((n, Some(mn), Some(mx), mean, peak, low)) if n > 0 => {
                let mut v = json!({"sample_defined": true, "samples": n, "mean": mean.map(sig), "min": sig(mn), "max": sig(mx),
                                   "peak_sample": {"t0_ns": peak.0.map(ns), "t1_ns": peak.1.map(ns), "value": sig(mx)},
                                   "low_sample": {"t0_ns": low.0.map(ns), "t1_ns": low.1.map(ns), "value": sig(mn)}});
                if let Some(si) = m.sample_interval_ns {
                    if t1 - t0 < 2.0 * si {
                        v["note"] = json!("window shorter than 2 PM samples: values are averaged over a longer span");
                    }
                }
                v
            }
            _ => json!({"samples": 0, "note": "no samples in the window"}),
        };
        let nb = a.buckets.unwrap_or(0).min(64);
        if nb > 0 {
            out["buckets"] = json!(buckets_json(c, id, key, t0, t1, nb, skip_zero)?);
        }
    } else {
        out["series"] = json!({"available": false, "note": "series not imported for this metric; per-action values only"});
    }
    if mi.has_values {
        let shown = crate::exact::shown_filter(c, id)?;
        let lim = a.actions_limit.unwrap_or(20).clamp(1, 100);
        let agg = row(
            c,
            &format!(
            "WITH a AS (SELECT id, start_ns, end_ns FROM actions WHERE trace_id = ?1 AND end_ns > ?4 AND start_ns < ?5)
             SELECT count(*), CASE WHEN sum(a.end_ns - a.start_ns) > 0 THEN sum(v.value * (a.end_ns - a.start_ns)) / sum(a.end_ns - a.start_ns)
                               ELSE avg(v.value) END, min(v.value), max(v.value)
             FROM a JOIN action_values v ON v.trace_id = ?1 AND v.action_id = a.id AND v.metric_index = ?2 AND v.sub_index = ?3
             WHERE v.value IS NOT NULL AND {shown}"
            ),
            params![id, key.metric_index, key.sub_index, t0, t1],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<f64>>(1)?, r.get::<_, Option<f64>>(2)?, r.get::<_, Option<f64>>(3)?)),
        )?;
        let list = rows(
            c,
            &format!(
            "WITH a AS (SELECT id, label, frame, pass_key, start_ns, end_ns FROM actions WHERE trace_id = ?1 AND end_ns > ?4 AND start_ns < ?5)
             SELECT a.id, a.label, a.frame, a.pass_key, a.start_ns, a.end_ns, v.value, v.exact
             FROM a JOIN action_values v ON v.trace_id = ?1 AND v.action_id = a.id AND v.metric_index = ?2 AND v.sub_index = ?3
             WHERE v.value IS NOT NULL AND {shown} ORDER BY a.start_ns, a.id LIMIT ?6"
            ),
            params![id, key.metric_index, key.sub_index, t0, t1, lim],
            |r| {
                Ok(json!({"action_id": r.get::<_, u32>(0)?, "label": r.get::<_, String>(1)?, "frame": r.get::<_, Option<u32>>(2)?,
                          "pass_key": r.get::<_, u32>(3)?, "t0_ns": ns(r.get(4)?), "t1_ns": ns(r.get(5)?),
                          "duration_us": us(r.get::<_, f64>(5)? - r.get::<_, f64>(4)?), "value": sig(r.get(6)?), "exact": r.get::<_, bool>(7)?}))
            },
        )?;
        let (n, wmean, mn, mx) = agg.unwrap_or((0, None, None, None));
        out["per_action"] = json!({"actions_with_value": n, "duration_weighted_mean": wmean.map(sig), "min": mn.map(sig),
                                   "max": mx.map(sig), "items": list,
                                   "note": "Nsight's value per action (stored ones only; duration_weighted_mean is a summary of them, use value.nsight for the window)"});
    }
    if out.get("series").is_some() {
        out["series_note"] = json!("series / buckets = the PM samples (sample-defined: the shape inside the window, not Nsight values); value.nsight = Nsight's value over the window");
    }
    Ok(out)
}

fn api_calls(ctx: &Ctx<'_>, a: ApiCallsArgs) -> ToolResult<Value> {
    let c = ctx.conn;
    let m = resolve_trace(ctx, a.trace)?;
    let id = m.id;
    let limit = a.limit.unwrap_or(40).clamp(1, 200);
    // anchor → position (same rule as the store's find_api_event)
    let anchor: Option<u32> = if let Some(act) = a.action_id {
        let p = row(c, "SELECT min(pos) FROM api_events WHERE trace_id = ? AND action = ?", params![id, act], |r| r.get::<_, Option<u32>>(0))?
            .flatten();
        Some(p.ok_or_else(|| ToolError::new("not_found", format!("no API call linked to action {act}")))?)
    } else if let Some(rg) = a.range_id {
        let direct = row(c, "SELECT min(pos) FROM api_events WHERE trace_id = ? AND range_id = ?", params![id, rg], |r| r.get::<_, Option<u32>>(0))?
            .flatten();
        let p = match direct {
            Some(p) => Some(p),
            None => row(
                c,
                "SELECT min(e.pos) FROM api_events e JOIN queue_ranges r ON r.trace_id = e.trace_id AND r.id = ?2
                 WHERE e.trace_id = ?1 AND e.queue_row = r.queue_row AND e.start_ns >= r.start_ns AND e.start_ns <= r.end_ns",
                params![id, rg],
                |r| r.get::<_, Option<u32>>(0),
            )?
            .flatten(),
        };
        Some(p.ok_or_else(|| ToolError::new("not_found", format!("no API call linked to range {rg}")))?)
    } else {
        None
    };
    let start = match anchor {
        Some(p) => p.saturating_sub(a.context.unwrap_or(5)),
        None => a.offset.unwrap_or(0),
    };
    let func = a.function.as_ref().map(|f| format!("%{}%", f.trim()));
    // optional filters as nullable parameters ?b (function), ?b+1 (call type), ?b+2 (frame)
    let filt = |b: usize| {
        format!(
            " AND (?{b} IS NULL OR function_name ILIKE ?{b}) AND (?{c} IS NULL OR call_type = ?{c}) AND (?{d} IS NULL OR frame = ?{d})",
            c = b + 1,
            d = b + 2
        )
    };
    let total = row(
        c,
        &format!("SELECT count(*) FROM api_events WHERE trace_id = ?1 {}", filt(2)),
        params![id, func, a.call_type, a.frame],
        |r| r.get::<_, i64>(0),
    )?
    .unwrap_or(0);
    let list = rows(
        c,
        &format!(
            "SELECT e.pos, e.idx, e.function_name, e.call_type, e.frame, e.queue_row, mk.name, e.action, ac.label,
                    e.range_id, coalesce(r.debug_name, r.name), e.start_ns, e.end_ns
             FROM (SELECT * FROM api_events WHERE trace_id = ?1 AND pos >= ?2 {} ORDER BY pos LIMIT ?3) e
             LEFT JOIN markers mk ON mk.trace_id = ?1 AND mk.id = e.marker
             LEFT JOIN actions ac ON ac.trace_id = ?1 AND ac.id = e.action
             LEFT JOIN queue_ranges r ON r.trace_id = ?1 AND r.id = e.range_id
             ORDER BY e.pos",
            filt(4)
        ),
        params![id, start, limit, func, a.call_type, a.frame],
        |r| {
            let mut v = json!({"pos": r.get::<_, u32>(0)?, "function": r.get::<_, String>(2)?, "call_type": r.get::<_, String>(3)?,
                               "frame": r.get::<_, Option<u32>>(4)?, "queue_row": r.get::<_, Option<u32>>(5)?});
            if let Some(mk) = r.get::<_, Option<String>>(6)? {
                v["marker"] = json!(mk);
            }
            if let Some(act) = r.get::<_, Option<u32>>(7)? {
                v["action"] = json!({"action_id": act, "label": r.get::<_, Option<String>>(8)?});
            }
            if let Some(rg) = r.get::<_, Option<u32>>(9)? {
                v["range"] = json!({"range_id": rg, "name": r.get::<_, Option<String>>(10)?});
            }
            if let (Some(s), Some(e)) = (r.get::<_, Option<f64>>(11)?, r.get::<_, Option<f64>>(12)?) {
                v["t0_ns"] = ns(s);
                v["t1_ns"] = ns(e);
            }
            Ok(v)
        },
    )?;
    let next = list.last().and_then(|v| v["pos"].as_u64()).map(|p| p + 1);
    Ok(json!({"trace": id, "total_matching": total, "start_pos": start, "anchor_pos": anchor, "calls": list,
              "next_offset": next, "note": "times are GPU execution of the linked work; GPU Trace has no CPU call times"}))
}

fn compare_traces(ctx: &Ctx<'_>, a: CompareArgs) -> ToolResult<Value> {
    let c = ctx.conn;
    let ma = resolve_trace(ctx, Some(a.trace_a))?;
    let mb = resolve_trace(ctx, Some(a.trace_b))?;
    let wa = frame_window(c, ma.id, None, a.frame_start_a, a.frame_end_a)?;
    let wb = frame_window(c, mb.id, None, a.frame_start_b, a.frame_end_b)?;
    let fa = Dist::of(&wa.frames.iter().map(|f| f.2 - f.1).collect::<Vec<_>>());
    let fb = Dist::of(&wb.frames.iter().map(|f| f.2 - f.1).collect::<Vec<_>>());
    let mut pa = pass_rows(c, ma.id, wa.f0, wa.f1)?;
    let mut pb = pass_rows(c, mb.id, wb.f0, wb.f1)?;
    // match by API-call label (a label naming shaders exists only where a trace was analysed); repeated labels
    // pair up in order of their median start within the frame
    fn keyed(v: &[PassRow]) -> HashMap<(String, usize), usize> {
        let mut idx: Vec<usize> = (0..v.len()).collect();
        idx.sort_by(|&x, &y| v[x].order_ns.total_cmp(&v[y].order_ns).then(v[x].key.cmp(&v[y].key)));
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut out = HashMap::new();
        for i in idx {
            let label = v[i].label_note.as_ref().map_or(&v[i].label, |n| &n.0).clone();
            let n = seen.entry(label.clone()).or_insert(0);
            out.insert((label, *n), i);
            *n += 1;
        }
        out
    }
    let ka = keyed(&pa);
    let kb = keyed(&pb);
    let min_delta = a.min_delta_us.unwrap_or(0.0) * 1e3;
    let limit = a.limit.unwrap_or(if a.metrics.is_empty() { 25 } else { 10 }).clamp(1, 100) as usize;
    let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
    let mut only_a_idx: Vec<usize> = Vec::new();
    for (k, &ia) in &ka {
        match kb.get(k) {
            Some(&ib) => {
                let delta = pb[ib].dist.median - pa[ia].dist.median;
                if delta.abs() >= min_delta {
                    pairs.push((delta.abs(), ia, ib));
                }
            }
            None => only_a_idx.push(ia),
        }
    }
    // Same workload, different labels (one capture has debug markers, the other not): when both traces have the same
    // passes, pair the passes left over by pass key if they make the same API call ("vkCmdDispatch", "cuLaunchKernel").
    let mut by_key: Vec<(usize, usize)> = Vec::new();
    if pa.len() == pb.len() && !only_a_idx.is_empty() {
        let label_matched_b: std::collections::HashSet<usize> = ka.keys().filter_map(|k| kb.get(k).copied()).collect();
        let api_call = |r: &PassRow| -> Option<String> {
            r.label
                .split(|ch: char| ch == ' ' || ch == '/' || ch == '\u{b7}')
                .find(|t| t.starts_with("vk") || t.starts_with("cu"))
                .map(str::to_string)
        };
        only_a_idx.retain(|&ia| {
            let hit = pb.iter().position(|y| y.key == pa[ia].key).filter(|ib| !label_matched_b.contains(ib));
            match hit {
                Some(ib) if api_call(&pa[ia]).is_some() && api_call(&pa[ia]) == api_call(&pb[ib]) => {
                    let delta = pb[ib].dist.median - pa[ia].dist.median;
                    if delta.abs() >= min_delta {
                        pairs.push((delta.abs(), ia, ib));
                    }
                    by_key.push((ia, ib));
                    false
                }
                _ => true,
            }
        });
    }
    pairs.sort_by(|x, y| y.0.total_cmp(&x.0).then(x.1.cmp(&y.1)));
    let n_matched = pairs.len();
    pairs.truncate(limit);
    {
        let (sa, sb): (Vec<usize>, Vec<usize>) = pairs.iter().map(|p| (p.1, p.2)).unzip();
        let mut ra: Vec<&mut PassRow> = pa.iter_mut().enumerate().filter(|(i, _)| sa.contains(i)).map(|x| x.1).collect();
        fill_typical(c, ma.id, wa.f0, wa.f1, &mut ra)?;
        let mut rb: Vec<&mut PassRow> = pb.iter_mut().enumerate().filter(|(i, _)| sb.contains(i)).map(|x| x.1).collect();
        fill_typical(c, mb.id, wb.f0, wb.f1, &mut rb)?;
    }
    let mut matched: Vec<Value> = pairs
        .iter()
        .map(|&(_, ia, ib)| {
            let (x, y) = (&pa[ia], &pb[ib]);
            let delta = y.dist.median - x.dist.median;
            let noise = 0.5 * (x.dist.p90 - x.dist.p10).max(y.dist.p90 - y.dist.p10);
            let testable = x.dist.n >= 3 && y.dist.n >= 3;
            let significant = testable && delta.abs() > noise.max(500.0);
            let mut v = json!({
                "label": x.label, "pass_key_a": x.key, "pass_key_b": y.key,
                "a_us": {"median": us(x.dist.median), "p10": us(x.dist.p10), "p90": us(x.dist.p90), "n": x.dist.n},
                "b_us": {"median": us(y.dist.median), "p10": us(y.dist.p10), "p90": us(y.dist.p90), "n": y.dist.n},
                "delta_us": us(delta),
                "delta_pct": if x.dist.median > 0.0 { pct(delta / x.dist.median * 100.0) } else { 0.0 },
                "noise_us": us(noise),
                "significant": if testable { json!(significant) } else { json!("n<3 frames: not testable") },
                "typical_a": instance_json(x.ex_frame, x.ex_action, x.ex_t0, x.ex_t1, x.dist.median),
                "typical_b": instance_json(y.ex_frame, y.ex_action, y.ex_t0, y.ex_t1, y.dist.median),
            });
            if by_key.contains(&(ia, ib)) {
                v["label_b"] = json!(y.label);
                v["matched_by"] = json!("pass_key (labels differ, same passes and API call)");
            }
            v
        })
        .collect();
    let only_a: Vec<&PassRow> = only_a_idx.iter().map(|&i| &pa[i]).collect();
    let only_b: Vec<&PassRow> =
        kb.iter().filter(|(k, i)| !ka.contains_key(*k) && !by_key.iter().any(|p| p.1 == **i)).map(|(_, &i)| &pb[i]).collect();
    let unmatched = |v: Vec<&PassRow>| -> Vec<Value> {
        let mut v = v;
        v.sort_by(|x, y| y.dist.median.total_cmp(&x.dist.median));
        v.iter().take(10).map(|p| json!({"label": p.label, "pass_key": p.key, "median_us": us(p.dist.median)})).collect()
    };
    let n_only_a = only_a.len();
    let n_only_b = only_b.len();
    let mut settings = Vec::new();
    if ma.gpu_clocks != mb.gpu_clocks {
        settings.push(format!("GPU clocks differ: {:?} vs {:?}", ma.gpu_clocks, mb.gpu_clocks));
    }
    if clocks_locked(&ma) != Some(true) || clocks_locked(&mb) != Some(true) {
        settings.push("at least one trace does not have locked clocks: deltas include boost variation".into());
    }
    if ma.pm_bandwidth_mb != mb.pm_bandwidth_mb || ma.sample_interval_ns != mb.sample_interval_ns {
        settings.push(format!(
            "PM settings differ (bandwidth {:?} vs {:?} MB/s, sample {:?} vs {:?} ns): profiling overhead differs",
            ma.pm_bandwidth_mb, mb.pm_bandwidth_mb, ma.sample_interval_ns, mb.sample_interval_ns
        ));
    }
    if ma.gpu_name != mb.gpu_name {
        settings.push(format!("different GPUs: {:?} vs {:?}", ma.gpu_name, mb.gpu_name));
    }
    for (side, t) in [("a", ma.id), ("b", mb.id)] {
        if crate::shaderprof::capture(c, t).is_some_and(|x| x.timings_perturbed) {
            settings.push(format!(
                "trace {side} ({t}) is a shader profiling capture: its timings are perturbed, so the deltas are not a timing comparison"
            ));
        }
    }
    // optional metrics per matched pass (crate::compare_metrics); without them the answer is unchanged
    let metric_fields = if a.metrics.is_empty() {
        None
    } else {
        let keys: Vec<(u32, u32)> = pairs.iter().map(|&(_, ia, ib)| (pa[ia].key, pb[ib].key)).collect();
        Some(crate::compare_metrics::add(ctx, ma.id, (wa.f0, wa.f1), mb.id, (wb.f0, wb.f1), &keys, &a.metrics, &a.subs, &mut matched)?)
    };
    let mut out = json!({
        "trace_a": ma.id, "trace_b": mb.id,
        "frames_a": frames_json(&wa), "frames_b": frames_json(&wb),
        "frame_time_us": {
            "a": fa.map(|d| d.json_us()), "b": fb.map(|d| d.json_us()),
            "delta_median_us": match (fa, fb) { (Some(x), Some(y)) => json!(us(y.median - x.median)), _ => Value::Null },
        },
        "settings_warnings": settings,
        "matched_passes": n_matched,
        "passes": matched,
        "only_in_a": {"count": n_only_a, "largest": unmatched(only_a)},
        "only_in_b": {"count": n_only_b, "largest": unmatched(only_b)},
        "notes": "delta = b - a (positive = slower in b). noise_us = half the wider p10-p90 spread; significant when |delta| > max(noise, 0.5 us) with >= 3 frames each.",
    });
    if !by_key.is_empty() {
        out["matched_by_pass_key"] = json!(by_key.len());
    }
    if let (Some(extra), Value::Object(o)) = (metric_fields, &mut out) {
        o.extend(extra);
    }
    Ok(out)
}

fn pass_window(ctx: &Ctx<'_>, trace: Option<i64>, pass_key: u32, s: Option<u32>, e: Option<u32>) -> ToolResult<(TraceId, (u32, u32))> {
    let m = resolve_trace(ctx, trace)?;
    resolve_pass(ctx.conn, m.id, Some(pass_key), None)?;
    let w = frame_window(ctx.conn, m.id, None, s, e)?;
    Ok((m.id, (w.f0, w.f1)))
}

fn pass_breakdown(ctx: &Ctx<'_>, a: PassRangeArgs) -> ToolResult<Value> {
    let (id, frames) = pass_window(ctx, a.trace, a.pass_key, a.frame_start, a.frame_end)?;
    analysis::pass_breakdown(ctx.conn, id, a.pass_key, frames)
}

fn range_stall_cycles(ctx: &Ctx<'_>, a: RangeArgs) -> ToolResult<Value> {
    let m = resolve_trace(ctx, a.trace)?;
    check_window(a.t0_ns, a.t1_ns)?;
    analysis::range_stall_cycles(ctx, m.id, a.t0_ns, a.t1_ns)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InFlightArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    pub t0_ns: f64,
    pub t1_ns: f64,
    /// Shaders returned, largest share first (default 12, max 64).
    #[serde(default)]
    pub limit: Option<u32>,
}

fn shaders_in_flight(ctx: &Ctx<'_>, a: InFlightArgs) -> ToolResult<Value> {
    let m = resolve_trace(ctx, a.trace)?;
    check_window(a.t0_ns, a.t1_ns)?;
    analysis::shaders_in_flight(ctx.conn, m.id, a.t0_ns, a.t1_ns, a.limit.unwrap_or(12).clamp(1, 64) as usize)
}

fn action_stalls(ctx: &Ctx<'_>, a: ActionArgs) -> ToolResult<Value> {
    let m = resolve_trace(ctx, a.trace)?;
    analysis::action_stalls(ctx.conn, m.id, a.action_id)
}

fn occupancy_limiter(ctx: &Ctx<'_>, a: PassRangeArgs) -> ToolResult<Value> {
    let (id, frames) = pass_window(ctx, a.trace, a.pass_key, a.frame_start, a.frame_end)?;
    analysis::occupancy_limiter(ctx.conn, id, a.pass_key, frames)
}

fn shader_hotspots(ctx: &Ctx<'_>, a: HotspotArgs) -> ToolResult<Value> {
    if a.pass_key.is_none() && a.action_id.is_none() && a.shader_index.is_none() {
        return Err(ToolError::bad_args("give pass_key, action_id or shader_index"));
    }
    let (id, pass) = match a.pass_key {
        Some(pk) => {
            let (id, (f0, f1)) = pass_window(ctx, a.trace, pk, a.frame_start, a.frame_end)?;
            (id, Some((pk, f0, f1)))
        }
        None => (resolve_trace(ctx, a.trace)?.id, None),
    };
    analysis::shader_hotspots(ctx.conn, id, pass, a.action_id, a.shader_index, a.limit.unwrap_or(10).clamp(1, 40))
}

fn find_shader_source(ctx: &Ctx<'_>, a: FindShaderSourceArgs) -> ToolResult<Value> {
    // the trace is optional for an entry point search (no traces in the store is fine then)
    let trace = match (a.trace, a.shader_index) {
        (t, Some(_)) => Some(resolve_trace(ctx, t)?.id),
        (Some(t), None) => Some(resolve_trace(ctx, Some(t))?.id),
        (None, None) => resolve_trace(ctx, None).ok().map(|m| m.id),
    };
    crate::source::find_shader_source(
        ctx.conn,
        trace,
        ctx.source_repo,
        ctx.include_dirs,
        a.shader_index,
        a.entry_point.as_deref().filter(|s| !s.trim().is_empty()),
        a.stage.as_deref(),
        a.limit.unwrap_or(5) as usize,
    )
}

fn shaders(ctx: &Ctx<'_>, a: ShadersArgs) -> ToolResult<Value> {
    match a.pass_key {
        Some(pk) => {
            let (id, (f0, f1)) = pass_window(ctx, a.trace, pk, a.frame_start, a.frame_end)?;
            analysis::shaders(ctx.conn, id, Some((pk, f0, f1)))
        }
        None => analysis::shaders(ctx.conn, resolve_trace(ctx, a.trace)?.id, None),
    }
}

fn get_selection(ctx: &Ctx<'_>, _a: NoArgs) -> ToolResult<Value> {
    let c = ctx.conn;
    let Some((s, at)) = ctx.selection.get() else {
        return Ok(json!({"available": false,
                         "note": "no selection: the app is not connected (stdio mode) or nothing is selected; ask the user which trace / pass / time range"}));
    };
    let mut out = json!({"available": true, "updated_at_ms": at, "view": s.view});
    let Some(id) = s.trace_id else {
        out["note"] = json!("no trace open in the app");
        return Ok(out);
    };
    let meta = resolve_trace(ctx, Some(id))?;
    out["trace"] = json!({"trace": id, "name": meta.name, "gpu_clocks": meta.gpu_clocks});
    if s.frame_start.is_some() || s.frame_end.is_some() {
        if let Ok(w) = frame_window(c, id, None, s.frame_start, s.frame_end) {
            out["frames"] = frames_json(&w);
        }
    }
    if let (Some(t0), Some(t1)) = (s.t0_ns, s.t1_ns) {
        let precise = s.range_precise.unwrap_or(false);
        out["time_range"] = json!({"t0_ns": ns(t0), "t1_ns": ns(t1), "duration_us": us(t1 - t0), "precise": precise,
                                   "note": if precise {
                                       "the user's exact selection (drag or double-clicked span); frames = the frames containing it"
                                   } else {
                                       "the span of the selected frames"
                                   }});
    }
    if let (Some(t0), Some(t1)) = (s.view_t0_ns, s.view_t1_ns) {
        out["visible_window"] = json!({"t0_ns": ns(t0), "t1_ns": ns(t1), "duration_us": us(t1 - t0)});
    }
    if let Some(aid) = s.action_id {
        out["action"] = row(
            c,
            "SELECT a.id, a.label, a.name, a.frame, a.pass_key, p.label, a.start_ns, a.end_ns, a.queue_row FROM actions a
             LEFT JOIN passes p ON p.trace_id = a.trace_id AND p.key = a.pass_key WHERE a.trace_id = ? AND a.id = ?",
            params![id, aid],
            |r| {
                Ok(json!({"action_id": r.get::<_, u32>(0)?, "label": r.get::<_, String>(1)?, "call": r.get::<_, String>(2)?,
                          "frame": r.get::<_, Option<u32>>(3)?, "pass_key": r.get::<_, u32>(4)?, "pass": r.get::<_, Option<String>>(5)?,
                          "t0_ns": ns(r.get(6)?), "t1_ns": ns(r.get(7)?), "duration_us": us(r.get::<_, f64>(7)? - r.get::<_, f64>(6)?),
                          "queue_row": r.get::<_, u32>(8)?}))
            },
        )?
        .unwrap_or_else(|| json!({"action_id": aid, "note": "not found"}));
    }
    if let Some(pk) = s.pass_key {
        out["pass"] = row(c, "SELECT key, label, queue_row FROM passes WHERE trace_id = ? AND key = ?", params![id, pk], |r| {
            Ok(json!({"pass_key": r.get::<_, u32>(0)?, "label": r.get::<_, String>(1)?, "queue_row": r.get::<_, u32>(2)?}))
        })?
        .unwrap_or_else(|| json!({"pass_key": pk, "note": "not found"}));
    }
    if let Some(rg) = s.range_id {
        out["range"] = row(
            c,
            "SELECT id, kind, name, debug_name, start_ns, end_ns, frame FROM queue_ranges WHERE trace_id = ? AND id = ?",
            params![id, rg],
            |r| {
                Ok(json!({"range_id": r.get::<_, u32>(0)?, "kind_code": r.get::<_, u32>(1)?, "name": r.get::<_, String>(2)?,
                          "debug_name": r.get::<_, Option<String>>(3)?, "t0_ns": ns(r.get(4)?), "t1_ns": ns(r.get(5)?),
                          "frame": r.get::<_, Option<u32>>(6)?}))
            },
        )?
        .unwrap_or_else(|| json!({"range_id": rg, "note": "not found"}));
    }
    if let Some(mk) = s.marker_id {
        let path = marker_paths(c, id, &[mk])?.remove(&mk);
        out["marker"] = row(c, "SELECT id, name, start_ns, end_ns, frame FROM markers WHERE trace_id = ? AND id = ?", params![id, mk], |r| {
            Ok(json!({"marker_id": r.get::<_, u32>(0)?, "name": r.get::<_, String>(1)?, "path": path,
                      "t0_ns": ns(r.get(2)?), "t1_ns": ns(r.get(3)?), "frame": r.get::<_, Option<u32>>(4)?}))
        })?
        .unwrap_or_else(|| json!({"marker_id": mk, "note": "not found"}));
    }
    if let Some(p) = s.api_event {
        out["api_call_pos"] = json!(p);
    }
    if let Some(k) = s.metric {
        let all_m = metrics(c, id)?;
        out["metric"] = all_m.iter().find(|m| m.key == k).map(|m| metric_json(c, id, m)).unwrap_or_else(|| json!({"key": key_str(k)}));
    }
    out["next"] = json!("pass_stats for a selected pass, query_range / metric_in_range for a selected time range");
    Ok(out)
}
