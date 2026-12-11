//! ingest: MCP → store import and live collect. See docs/CONTRACT.md §ingest.
//!
//! [`import_trace`] opens a `.ngfx-gputrace` through the MCP, reads settings, timeline, metric catalog,
//! series and per-action values, derives frames and pass keys, and writes everything into the store.
//! [`collect`] runs a live GPU Trace collection (`gpu_trace.launch_session`, mode collect).
//! [`analyze_trace`] runs the feature-3 SM breakdown analysis on an imported trace.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use model::{
    Action, ApiEvent, ContextRange, Frame, ImportOptions, Marker, MetricInfo, MetricKey, PassKey, Queue, QueueRange,
    RangeKind, TraceId, TraceMeta,
};
use ngfx_client::McpCall;
use serde_json::{Value, json};

pub mod analyze;
pub mod buckets;
mod collect;
pub mod derive;
pub mod metrics_load;
pub mod screenshots;
pub mod shader_lines;

pub use analyze::{AnalysisReport, AnalysisWorkers, AnalyzeOptions, analyze_trace, analyze_trace_with, analyze_trace_workers};
pub use collect::{CollectOutcome, Coverage, collect, collect_verified, measure_coverage};
pub use model;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("mcp: {0}")]
    Mcp(#[from] ngfx_client::Error),
    #[error("store: {0}")]
    Store(#[from] store::Error),
    #[error("data: {0}")]
    Data(String),
    #[error("cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, Error>;

/// Page size for list queries (the server maximum).
const PAGE: u32 = 10_000;
/// Page size for the metric catalog.
const CATALOG_PAGE: u32 = 1_000;
/// Max fraction of mismatching comparisons for period frame detection.
const PERIOD_MISMATCH: f64 = 0.02;
/// Progress is reported every this many `value` calls.
const VALUE_PROGRESS_EVERY: u64 = 200;

const T_OPEN: &str = "gpu_trace.open_trace";
const T_INFO: &str = "gpu_trace.get_trace_info";
const T_STRUCT: &str = "gpu_trace.get_timeline_structure";
const T_EVENTS: &str = "gpu_trace.get_timeline_events";
const T_CATALOG: &str = "gpu_trace.get_metric_catalog";
const T_DATA: &str = "gpu_trace.get_metric_data";

/// Queue range kinds imported besides actions: (kind, Nsight `kind`, record index field).
const RANGE_KINDS: [(RangeKind, &str, &str); 5] = [
    (RangeKind::Submit, "submits", "submit_index"),
    (RangeKind::CommandBuffer, "command_buffers", "command_buffer_index"),
    (RangeKind::Pipeline, "pipelines", "pipeline_binding_index"),
    (RangeKind::Barrier, "barriers", "barrier_index"),
    (RangeKind::Sync, "sync_events", "sync_event_index"),
];
/// `marker_index` value meaning "no marker".
const NO_MARKER: u64 = 4_294_967_295;

// ------------------------------------------------------------------------------------------------
// JSON helpers (no unwrap on MCP data)
// ------------------------------------------------------------------------------------------------

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn u(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

fn u32_of(v: &Value, k: &str) -> Option<u32> {
    u(v, k).and_then(|x| u32::try_from(x).ok())
}

fn f(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64)
}

/// `time_range {start_ns, end_ns}` (relative to the trace start; never `raw_time_range`).
fn time_range(v: &Value, k: &str) -> Option<(f64, f64)> {
    let r = v.get(k)?;
    let start = f(r, "start_ns")?;
    let end = f(r, "end_ns").or_else(|| f(r, "duration_ns").map(|d| start + d))?;
    Some((start, end.max(start)))
}

fn need<T>(x: Option<T>, what: &str) -> Result<T> {
    x.ok_or_else(|| Error::Data(format!("missing or malformed {what}")))
}

/// An optional query that failed in a way worth skipping rather than failing the import: a tool or
/// schema error, an unrecorded call (replay) or a malformed payload. Cancellation, timeouts and I/O
/// errors still abort.
fn skippable(e: &Error) -> bool {
    match e {
        Error::Data(_) => true,
        Error::Mcp(m) => {
            matches!(m, ngfx_client::Error::Tool { .. } | ngfx_client::Error::Rpc { .. } | ngfx_client::Error::Protocol(_))
        }
        _ => false,
    }
}

/// Tool error with this GTAPI result code.
fn is_gt_result(e: &ngfx_client::Error, code: i64) -> bool {
    match e {
        ngfx_client::Error::Tool { payload, .. } => payload.get("gt_result").and_then(Value::as_i64) == Some(code),
        _ => false,
    }
}

fn file_name(p: &str) -> &str {
    p.rsplit(['/', '\\']).next().unwrap_or(p)
}

fn file_stem(p: &str) -> String {
    let n = file_name(p);
    match n.rfind('.') {
        Some(i) if i > 0 => n[..i].to_string(),
        _ => n.to_string(),
    }
}

/// "Sample duration = 6086ns; Warp State Sampling Interval = 2048; …" → (6086, 2048).
fn parse_sample_notification(text: &str) -> (Option<f64>, Option<u32>) {
    let mut dur = None;
    let mut warp = None;
    for part in text.split(';') {
        let Some((k, v)) = part.split_once('=') else { continue };
        let k = k.trim();
        let v = v.trim();
        if k.eq_ignore_ascii_case("Sample duration") {
            dur = v.trim_end_matches("ns").trim().parse::<f64>().ok();
        } else if k.eq_ignore_ascii_case("Warp State Sampling Interval") {
            warp = v.parse::<u32>().ok();
        }
    }
    (dur, warp)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ------------------------------------------------------------------------------------------------
// MCP context
// ------------------------------------------------------------------------------------------------

struct Ctx<'a> {
    mcp: &'a mut dyn McpCall,
    progress: &'a mut dyn FnMut(&str, u64, u64, &str),
    cancel: &'a AtomicBool,
    tid: String,
}

impl Ctx<'_> {
    fn check(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) { Err(Error::Cancelled) } else { Ok(()) }
    }

    fn report(&mut self, phase: &str, done: u64, total: u64, msg: &str) {
        (self.progress)(phase, done, total, msg);
    }

    fn call(&mut self, tool: &str, mut args: Value) -> std::result::Result<Value, ngfx_client::Error> {
        if let Value::Object(m) = &mut args {
            m.insert("trace_id".into(), Value::String(self.tid.clone()));
        }
        self.mcp.call(tool, args)
    }

    /// Page through a list query, handing each page's payload and records to `on_page`.
    fn pages(
        &mut self,
        tool: &str,
        args: Value,
        page: u32,
        on_page: &mut dyn FnMut(&mut Self, &Value, &[Value]) -> Result<()>,
    ) -> Result<()> {
        let mut offset: u64 = 0;
        loop {
            self.check()?;
            let mut a = args.clone();
            if let Value::Object(m) = &mut a {
                m.insert("offset".into(), offset.into());
                m.insert("limit".into(), page.into());
            }
            let payload = self.call(tool, a)?;
            let records = payload
                .get("records")
                .and_then(Value::as_array)
                .ok_or_else(|| Error::Data(format!("{tool}: paged payload without `records`")))?;
            let n = records.len() as u64;
            on_page(self, &payload, records)?;
            offset += n;
            let more = match u(&payload, "total") {
                Some(t) => offset < t,
                None => n >= u64::from(page),
            };
            if !more || n == 0 {
                return Ok(());
            }
        }
    }

    fn list(&mut self, tool: &str, args: Value, page: u32) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        self.pages(tool, args, page, &mut |_, _, recs| {
            out.extend_from_slice(recs);
            Ok(())
        })?;
        Ok(out)
    }
}

// ------------------------------------------------------------------------------------------------
// raw timeline
// ------------------------------------------------------------------------------------------------

struct RawAction {
    queue_row: u32,
    device_index: u32,
    queue_index: u32,
    qri: u32,
    name: String,
    start: f64,
    end: f64,
}

struct RawMarker {
    /// Nsight's `marker_index` (local to the queue; API events refer to it).
    marker_index: u64,
    queue_row: u32,
    name: String,
    start: f64,
    end: f64,
    children: Vec<usize>,
}

struct RawRange {
    kind: RangeKind,
    queue_row: u32,
    index: u32,
    name: String,
    start: f64,
    end: f64,
}

struct Timeline {
    queues: Vec<Queue>,
    actions: Vec<RawAction>,
    /// Per queue row: that queue's markers in Nsight's local order.
    markers: Vec<Vec<RawMarker>>,
    ranges: Vec<RawRange>,
}

/// Settings gathered from notifications and info tables.
#[derive(Default)]
struct Settings {
    app_path: Option<String>,
    gpu_name: Option<String>,
    gpu_clocks: Option<String>,
    metric_set: Option<String>,
    sample_interval_ns: Option<f64>,
    warp_sampling_interval: Option<u32>,
    warnings: Vec<String>,
    dropped_samples: bool,
    /// Session Settings "Collect Screenshot".
    collect_screenshot: Option<String>,
}

/// Run an import. On error or cancellation, any partially written trace is deleted.
pub fn import_trace(
    mcp: &mut dyn McpCall,
    store: &mut store::Store,
    path: &str,
    opts: &ImportOptions,
    progress: &mut dyn FnMut(&str, u64, u64, &str),
    cancel: &AtomicBool,
) -> Result<TraceId> {
    let mut ctx = Ctx { mcp, progress, cancel, tid: String::new() };
    let mut created: Option<TraceId> = None;
    let r = run_import(&mut ctx, store, path, opts, &mut created);
    if r.is_err() {
        if let Some(id) = created {
            if let Err(e) = store.delete_trace(id) {
                log::error!("ingest: removing partial trace {id}: {e}");
            }
        }
    }
    r
}

fn run_import(
    ctx: &mut Ctx<'_>,
    store: &mut store::Store,
    path: &str,
    opts: &ImportOptions,
    created: &mut Option<TraceId>,
) -> Result<TraceId> {
    // ---- open -------------------------------------------------------------------------------
    ctx.check()?;
    ctx.report("open", 0, 1, &format!("Opening {}", file_name(path)));
    let opened = ctx.mcp.call(T_OPEN, json!({ "path": path }))?;
    ctx.tid = need(s(&opened, "trace_id"), "open_trace.trace_id")?.to_string();
    let info = match opened.get("trace_info") {
        Some(i) if i.is_object() => i.clone(),
        _ => {
            let summary = ctx.call(T_INFO, json!({ "query": "summary" }))?;
            need(summary.get("trace_info").cloned(), "summary.trace_info")?
        }
    };
    let target_pid = u(&info, "target_process_id");
    let trace_range = time_range(&info, "trace_time_range");

    let settings = read_settings(ctx)?;
    // the screenshots Nsight stored (trace-level, no frame attached); never fails the import
    let screenshot_count = u(&info, "screenshot_count");
    let screenshots = match screenshot_count {
        Some(n) if n > 0 => screenshots::fetch(ctx, n)?,
        _ => Vec::new(),
    };
    ctx.report("open", 1, 1, "Trace opened");

    // ---- timeline ---------------------------------------------------------------------------
    ctx.check()?;
    ctx.report("timeline", 0, 1, "Reading devices and frames");
    let devices = ctx.list(T_STRUCT, json!({ "query": "devices" }), PAGE)?;
    let api_frames = ctx.list(T_STRUCT, json!({ "query": "frames" }), PAGE)?;
    let contexts_raw = ctx.list(T_STRUCT, json!({ "query": "context_ranges" }), PAGE)?;
    let tl = read_timeline(ctx, &devices)?;

    let max_action_end = tl.actions.iter().map(|a| a.end).fold(0.0, f64::max);
    let duration_ns = match trace_range {
        Some((s0, e0)) => (e0 - s0).max(max_action_end),
        None => max_action_end,
    };

    // ---- frames, markers, passes --------------------------------------------------------------
    ctx.check()?;
    ctx.report("frames", 0, 1, "Deriving frames and passes");
    let built = build_timeline(tl, &api_frames, duration_ns)?;
    ctx.report(
        "frames",
        1,
        1,
        &format!("{} frames ({}), {} passes", built.frames.len(), built.frame_source, built.passes.len()),
    );

    let app_name = settings.app_path.as_deref().map(|p| file_name(p).to_string());
    let contexts = build_contexts(&contexts_raw, target_pid, app_name.as_deref(), &built.actions);

    let mut meta = TraceMeta {
        id: 0,
        path: path.to_string(),
        name: file_stem(path),
        imported_at_ms: now_ms(),
        app_name,
        gpu_name: settings.gpu_name.clone(),
        gpu_clocks: settings.gpu_clocks.clone(),
        metric_set: settings.metric_set.clone(),
        sample_interval_ns: settings.sample_interval_ns,
        warp_sampling_interval: settings.warp_sampling_interval,
        pm_bandwidth_mb: None,
        duration_ns,
        frame_count: built.frames.len() as u32,
        action_count: built.actions.len() as u32,
        metric_coverage_end_ns: None,
        frame_source: built.frame_source.to_string(),
        warnings: settings.warnings.clone(),
        analysis: model::AnalysisState::default(),
        screenshot_count: None,
        collect_screenshot: settings.collect_screenshot.clone(),
    };
    ctx.check()?;
    let id = store.create_trace(&meta)?;
    *created = Some(id);
    meta.id = id;
    store.insert_frames(id, &built.frames)?;
    store.insert_queues(id, &built.queues)?;
    store.insert_markers(id, &built.markers)?;
    store.insert_actions(id, &built.actions)?;
    store.insert_passes(id, &built.passes)?;
    store.insert_contexts(id, &contexts)?;
    store.insert_ranges(id, &built.ranges)?;
    // a reported count with no readable image stays unrecorded: opening the trace reads it again from the file
    if let Some(n) = screenshot_count.filter(|&n| n == 0 || !screenshots.is_empty()) {
        store.set_trace_screenshots(id, n as u32, settings.collect_screenshot.as_deref(), &screenshots)?;
        meta.screenshot_count = Some(n as u32);
    }

    // ---- API calls ----------------------------------------------------------------------------
    ctx.check()?;
    import_api_events(ctx, store, id, &built, &mut meta)?;

    // ---- metric catalog -----------------------------------------------------------------------
    ctx.check()?;
    ctx.report("metrics", 0, 1, "Reading the metric catalog");
    let catalog = ctx.list(T_CATALOG, json!({ "query": "metrics" }), CATALOG_PAGE)?;
    let (infos, selected, missing) = select_metrics(&catalog, opts);
    // the defaults cover several architectures' names: only metrics the user picked are reported missing
    let missing = if opts.metrics.is_empty() { Vec::new() } else { missing };
    for m in missing {
        meta.warnings.push(format!("Metric \"{m}\" is not in this trace's catalog; skipped"));
    }
    store.insert_metrics(id, &infos)?;
    ctx.report("metrics", 1, 1, &format!("{} metrics selected", selected.len()));

    // ---- series -------------------------------------------------------------------------------
    let mut first_series_end: Option<f64> = None;
    for (i, (key, name)) in selected.iter().enumerate() {
        ctx.check()?;
        let msg = format!("{name} ({}/{})", i + 1, selected.len());
        ctx.report("series", 0, 0, &msg);
        let mut last_end: Option<f64> = None;
        let mut done: u64 = 0;
        let args = json!({ "query": "samples", "metric_index": key.metric_index, "sub_metric_index": key.sub_index });
        ctx.pages(T_DATA, args, PAGE, &mut |c, payload, recs| {
            let mut rows = Vec::with_capacity(recs.len());
            for r in recs {
                let (Some((s0, e0)), Some(v)) = (time_range(r, "time_range"), f(r, "value")) else { continue };
                rows.push((s0, e0, v));
                last_end = Some(last_end.map_or(e0, |x: f64| x.max(e0)));
            }
            store.insert_samples(id, *key, &rows)?;
            done += recs.len() as u64;
            let total = u(payload, "total").unwrap_or(done);
            c.report("series", done, total, &msg);
            Ok(())
        })?;
        if i == 0 {
            first_series_end = last_end;
        }
    }

    // Metric coverage: series stop early when the PM buffer ran out ("sampling data was dropped").
    if let Some(end) = first_series_end {
        let tolerance = settings.sample_interval_ns.unwrap_or(0.0).max(1_000.0);
        if settings.dropped_samples || end + tolerance < duration_ns {
            meta.metric_coverage_end_ns = Some(end);
        }
    }
    store.update_trace_meta(&meta)?;

    // ---- per-action values ----------------------------------------------------------------------
    ctx.check()?;
    if opts.exact_values && !selected.is_empty() {
        fetch_exact_values(ctx, store, id, &built, &selected, &meta, opts)?;
    }
    for (i, (key, name)) in selected.iter().enumerate() {
        ctx.check()?;
        ctx.report("values", i as u64, selected.len() as u64, &format!("Deriving {name} per action"));
        store.derive_action_values(id, *key)?;
    }

    // ---- finish -------------------------------------------------------------------------------
    ctx.check()?;
    store.update_trace_meta(&meta)?;
    // Last write of the import: until here the trace is hidden from `list_traces` and an interrupted
    // import is deleted at the next app start.
    store.mark_trace_complete(id)?;
    ctx.report("finish", 1, 1, &format!("Imported {} actions, {} frames", meta.action_count, meta.frame_count));
    Ok(id)
}

fn read_settings(ctx: &mut Ctx<'_>) -> Result<Settings> {
    let mut st = Settings::default();
    let notes = ctx.list(T_INFO, json!({ "query": "notifications" }), PAGE)?;
    for n in &notes {
        let text = s(n, "text").unwrap_or("").trim();
        let sev = s(n, "severity").unwrap_or("");
        if text.contains("Sample duration") {
            let (d, w) = parse_sample_notification(text);
            st.sample_interval_ns = st.sample_interval_ns.or(d);
            st.warp_sampling_interval = st.warp_sampling_interval.or(w);
        }
        if (sev.eq_ignore_ascii_case("warning") || sev.eq_ignore_ascii_case("error")) && !text.is_empty() {
            st.warnings.push(text.to_string());
        }
        if text.contains("sampling data was dropped") {
            st.dropped_samples = true;
        }
    }
    // The `warnings` query has been empty so far; keep anything it reports.
    match ctx.list(T_INFO, json!({ "query": "warnings" }), PAGE) {
        Ok(ws) => {
            for w in &ws {
                if let Some(t) = s(w, "text").or_else(|| s(w, "message")).map(str::trim) {
                    if !t.is_empty() && !st.warnings.iter().any(|x| x == t) {
                        if t.contains("sampling data was dropped") {
                            st.dropped_samples = true;
                        }
                        st.warnings.push(t.to_string());
                    }
                }
            }
        }
        Err(Error::Mcp(e)) if e.tool_code().is_some() => log::warn!("ingest: warnings query failed: {e}"),
        Err(e) => return Err(e),
    }

    let tables = ctx.list(T_INFO, json!({ "query": "info_tables" }), PAGE)?;
    let mut entries: Vec<(String, String)> = Vec::new();
    for t in &tables {
        let Some(ti) = u(t, "table_index") else { continue };
        match ctx.list(T_INFO, json!({ "query": "info_table_entries", "table_index": ti }), PAGE) {
            Ok(recs) => {
                for e in &recs {
                    if let (Some(n), Some(v)) = (s(e, "name"), s(e, "value")) {
                        entries.push((n.trim().to_string(), v.trim().to_string()));
                    }
                }
            }
            Err(Error::Mcp(e)) if e.tool_code().is_some() => log::warn!("ingest: info table {ti}: {e}"),
            Err(e) => return Err(e),
        }
    }
    let get = |name: &str| entries.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone()).filter(|v| !v.is_empty());
    st.app_path = get("Process File Name");
    st.gpu_name = get("Device Name");
    st.gpu_clocks = get("GPU Clocks");
    st.metric_set = get("Metric Set");
    st.collect_screenshot = get("Collect Screenshot");
    if let Some(w) = get("Warp State Sampling Interval").and_then(|v| v.parse::<u32>().ok()) {
        st.warp_sampling_interval = Some(w);
    }
    Ok(st)
}

fn read_timeline(ctx: &mut Ctx<'_>, devices: &[Value]) -> Result<Timeline> {
    let mut queues = Vec::new();
    let mut device_list: Vec<(u32, String, u64)> = devices
        .iter()
        .filter_map(|d| Some((u32_of(d, "device_index")?, s(d, "api").unwrap_or("").to_string(), u(d, "queue_count").unwrap_or(1))))
        .collect();
    device_list.sort_by_key(|d| d.0);
    for (di, api, qcount) in &device_list {
        if *qcount == 0 {
            continue;
        }
        let mut qs = ctx.list(T_STRUCT, json!({ "query": "queues", "device_index": di }), PAGE)?;
        qs.sort_by_key(|q| u(q, "queue_index").unwrap_or(u64::MAX));
        for q in &qs {
            let Some(qi) = u32_of(q, "queue_index") else { continue };
            let name = s(q, "name").unwrap_or("").trim();
            let name = if name.is_empty() { format!("{api} queue {qi}") } else { name.to_string() };
            queues.push(Queue {
                device_index: *di,
                queue_index: qi,
                row: queues.len() as u32,
                kind: s(q, "type").unwrap_or("").to_string(),
                name,
            });
        }
    }

    let mut actions = Vec::new();
    let mut markers = Vec::new();
    let mut ranges = Vec::new();
    let nq = queues.len() as u64;
    for q in &queues {
        ctx.report("timeline", u64::from(q.row), nq, &format!("Queue {}: actions", q.name));
        let base = json!({ "query": "queue_ranges", "kind": "actions", "device_index": q.device_index, "queue_index": q.queue_index });
        let recs = ctx.list(T_EVENTS, base, PAGE)?;
        for r in &recs {
            let (Some(qri), Some((start, end))) = (u32_of(r, "action_index"), time_range(r, "time_range")) else {
                log::warn!("ingest: skipping malformed action record");
                continue;
            };
            actions.push(RawAction {
                queue_row: q.row,
                device_index: q.device_index,
                queue_index: q.queue_index,
                qri,
                name: s(r, "name").unwrap_or("").to_string(),
                start,
                end,
            });
        }
        ctx.check()?;
        let margs = json!({ "query": "markers", "device_index": q.device_index, "queue_index": q.queue_index });
        let mrecs = match ctx.list(T_EVENTS, margs, PAGE) {
            Ok(m) => m,
            // gt_result 4: the queue has no marker hierarchy
            Err(Error::Mcp(e)) if is_gt_result(&e, 4) => Vec::new(),
            Err(e) => return Err(e),
        };
        let mut qm: Vec<(u64, RawMarker)> = Vec::new();
        for r in &mrecs {
            let (Some(mi), Some((start, end))) = (u(r, "marker_index"), time_range(r, "time_range")) else { continue };
            let children = r
                .get("children")
                .and_then(Value::as_array)
                .map(|c| c.iter().filter_map(Value::as_u64).collect::<Vec<_>>())
                .unwrap_or_default();
            qm.push((
                mi,
                RawMarker {
                    marker_index: mi,
                    queue_row: q.row,
                    name: s(r, "name").unwrap_or("").to_string(),
                    start,
                    end,
                    children: children.into_iter().map(|c| c as usize).collect(),
                },
            ));
        }
        // children refer to `marker_index`; map them to positions in this list
        let pos: HashMap<u64, usize> = qm.iter().enumerate().map(|(i, (mi, _))| (*mi, i)).collect();
        let mut list: Vec<RawMarker> = qm.into_iter().map(|(_, m)| m).collect();
        for m in &mut list {
            m.children = m.children.iter().filter_map(|c| pos.get(&(*c as u64)).copied()).collect();
        }
        markers.push(list);
        read_queue_ranges(ctx, q, &mut ranges)?;
    }
    ctx.report("timeline", nq, nq, &format!("{} actions, {} other queue ranges", actions.len(), ranges.len()));
    Ok(Timeline { queues, actions, markers, ranges })
}

/// Submits, command buffers, pipelines, barriers and sync events of one queue. A kind that fails is
/// logged and skipped.
fn read_queue_ranges(ctx: &mut Ctx<'_>, q: &Queue, out: &mut Vec<RawRange>) -> Result<()> {
    for (kind, nsight_kind, index_key) in RANGE_KINDS {
        ctx.check()?;
        let args = json!({ "query": "queue_ranges", "kind": nsight_kind, "device_index": q.device_index, "queue_index": q.queue_index });
        let recs = match ctx.list(T_EVENTS, args, PAGE) {
            Ok(r) => r,
            Err(e) if skippable(&e) => {
                log::warn!("ingest: queue {} ({}/{}): {nsight_kind} skipped: {e}", q.name, q.device_index, q.queue_index);
                continue;
            }
            Err(e) => return Err(e),
        };
        let mut bad = 0usize;
        for (pos, r) in recs.iter().enumerate() {
            let Some((start, end)) = time_range(r, "time_range") else {
                bad += 1;
                continue;
            };
            let name = match kind {
                RangeKind::Sync => s(r, "label").filter(|x| !x.trim().is_empty()).or_else(|| s(r, "operation")).unwrap_or(""),
                _ => s(r, "name").unwrap_or(""),
            };
            out.push(RawRange {
                kind,
                queue_row: q.row,
                index: u32_of(r, index_key).unwrap_or(pos as u32),
                name: name.trim().to_string(),
                start,
                end,
            });
        }
        if bad > 0 {
            log::warn!("ingest: queue {}: {bad} {nsight_kind} records without a time range skipped", q.name);
        }
    }
    Ok(())
}

struct Built {
    frames: Vec<Frame>,
    frame_source: &'static str,
    queues: Vec<Queue>,
    markers: Vec<Marker>,
    actions: Vec<Action>,
    passes: Vec<PassKey>,
    /// (device_index, queue_index) per action id.
    action_queue: Vec<(u32, u32)>,
    ranges: Vec<QueueRange>,
    /// Links for API events: Nsight per-queue indices → store ids.
    links: Links,
}

#[derive(Default)]
struct Links {
    /// (device_index, queue_index) → queue row.
    queue_rows: HashMap<(u32, u32), u32>,
    /// (queue row, action queue_range_index) → action id.
    actions: HashMap<(u32, u32), u32>,
    /// (kind code, queue row, Nsight index) → range id.
    ranges: HashMap<(u8, u32, u32), u32>,
    /// (queue row, Nsight marker_index) → marker id.
    markers: HashMap<(u32, u64), u32>,
}

fn build_timeline(tl: Timeline, api_frames: &[Value], duration_ns: f64) -> Result<Built> {
    let Timeline { queues, mut actions, markers: raw_markers, ranges: mut raw_ranges } = tl;
    let mut links = Links::default();
    actions.sort_by(|a, b| a.start.total_cmp(&b.start).then(a.queue_row.cmp(&b.queue_row)).then(a.qri.cmp(&b.qri)));
    let base: Vec<&str> = actions.iter().map(|a| derive::base_name(&a.name)).collect();

    // ---- frames ----
    let mut fr: Vec<(f64, f64)> = api_frames.iter().filter_map(|v| time_range(v, "time_range")).collect();
    fr.sort_by(|a, b| a.0.total_cmp(&b.0));
    // A headless trace reports one frame spanning the whole trace: not a real frame boundary.
    let single_whole = fr.len() == 1 && duration_ns > 0.0 && (fr[0].1 - fr[0].0) >= 0.9 * duration_ns;
    let (frame_ranges, frame_source) = if !fr.is_empty() && !single_whole {
        (fr, "api")
    } else {
        period_frames(&actions, &base, &queues, duration_ns)
    };
    let frames: Vec<Frame> =
        frame_ranges.iter().enumerate().map(|(i, &(s0, e0))| Frame { index: i as u32, start_ns: s0, end_ns: e0 }).collect();

    // ---- markers ----
    let mut markers: Vec<Marker> = Vec::new();
    // per queue row: global id of local marker i, and its collapsed path
    let mut marker_ids: Vec<Vec<u32>> = Vec::with_capacity(raw_markers.len());
    let mut paths: HashMap<u32, String> = HashMap::new();
    let mut spans: Vec<Vec<derive::Span>> = Vec::with_capacity(raw_markers.len());
    for list in &raw_markers {
        let children: Vec<Vec<usize>> = list.iter().map(|m| m.children.clone()).collect();
        let (parent, depth) = derive::marker_tree(&children);
        let first = markers.len() as u32;
        let ids: Vec<u32> = (0..list.len() as u32).map(|i| first + i).collect();
        for (i, m) in list.iter().enumerate() {
            links.markers.insert((m.queue_row, m.marker_index), ids[i]);
            markers.push(Marker {
                id: ids[i],
                queue_row: m.queue_row,
                parent: parent[i].map(|p| ids[p]),
                depth: depth[i],
                name: m.name.clone(),
                start_ns: m.start,
                end_ns: m.end,
                frame: derive::frame_of(&frame_ranges, m.start),
            });
        }
        for i in 0..list.len() {
            let mut chain = vec![list[i].name.as_str()];
            let mut cur = parent[i];
            while let Some(p) = cur {
                chain.push(list[p].name.as_str());
                cur = parent[p];
            }
            chain.reverse();
            paths.insert(ids[i], derive::join_path(chain));
        }
        spans.push(
            list.iter().enumerate().map(|(i, m)| derive::Span { start: m.start, end: m.end, parent: parent[i] }).collect(),
        );
        marker_ids.push(ids);
    }

    // innermost marker per action, per queue
    let mut innermost: Vec<Option<u32>> = vec![None; actions.len()];
    for (row, sp) in spans.iter().enumerate() {
        if sp.is_empty() {
            continue;
        }
        let idx: Vec<usize> = (0..actions.len()).filter(|&i| actions[i].queue_row as usize == row).collect();
        let starts: Vec<f64> = idx.iter().map(|&i| actions[i].start).collect();
        let found = derive::innermost_markers(sp, &starts);
        for (k, &i) in idx.iter().enumerate() {
            innermost[i] = found[k].map(|local| marker_ids[row][local]);
        }
    }

    // ---- other queue ranges: ids in (kind, queue row, index) order ----
    raw_ranges.sort_by(|a, b| {
        (a.kind.code(), a.queue_row, a.index).cmp(&(b.kind.code(), b.queue_row, b.index)).then(a.start.total_cmp(&b.start))
    });
    let ranges: Vec<QueueRange> = raw_ranges
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            let debug_name = match r.kind {
                RangeKind::Pipeline => derive::object_debug_name(&r.name),
                RangeKind::CommandBuffer => derive::command_buffer_debug_name(&r.name),
                _ => None,
            };
            QueueRange {
                id: i as u32,
                kind: r.kind,
                queue_row: r.queue_row,
                index: r.index,
                frame: derive::frame_of(&frame_ranges, r.start),
                name: r.name,
                debug_name,
                start_ns: r.start,
                end_ns: r.end,
            }
        })
        .collect();
    // pipeline bindings per queue row, sorted by start
    let mut pipelines: Vec<Vec<(f64, f64, u32)>> = vec![Vec::new(); queues.len()];
    for r in &ranges {
        links.ranges.entry((r.kind.code(), r.queue_row, r.index)).or_insert(r.id);
        if r.kind == RangeKind::Pipeline {
            if let Some(p) = pipelines.get_mut(r.queue_row as usize) {
                p.push((r.start_ns, r.end_ns, r.id));
            }
        }
    }
    for p in &mut pipelines {
        p.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.2.cmp(&b.2)));
    }
    let action_pipeline: Vec<Option<u32>> = actions
        .iter()
        .map(|a| pipelines.get(a.queue_row as usize).and_then(|p| derive::containing_span(p, a.start)))
        .collect();
    let pipeline_name = |i: usize| -> Option<&str> {
        action_pipeline[i].and_then(|p| ranges.get(p as usize)).and_then(|r| r.debug_name.as_deref())
    };

    // ---- passes ----
    let action_frames: Vec<Option<u32>> = actions.iter().map(|a| derive::frame_of(&frame_ranges, a.start)).collect();
    let inputs: Vec<derive::PassInput<'_>> = actions
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let has = spans.get(a.queue_row as usize).is_some_and(|s| !s.is_empty());
            derive::PassInput {
                queue_row: a.queue_row,
                frame: action_frames[i],
                base_name: base[i],
                marker: innermost[i].and_then(|m| paths.get(&m).map(|p| (m, p.as_str()))),
                queue_has_markers: has,
                offset_ns: match action_frames[i] {
                    Some(fi) => a.start - frame_ranges[fi as usize].0,
                    None => a.start,
                },
                pipeline: pipeline_name(i),
            }
        })
        .collect();
    let (keys, pass_list) = derive::assign_passes(&inputs);
    let passes: Vec<PassKey> = pass_list
        .into_iter()
        .enumerate()
        .map(|(k, (label, queue_row, order_ns))| PassKey { key: k as u32, label, queue_row, order_ns })
        .collect();

    let action_queue = actions.iter().map(|a| (a.device_index, a.queue_index)).collect();
    let out_actions: Vec<Action> = actions
        .iter()
        .enumerate()
        .map(|(i, a)| Action {
            id: i as u32,
            queue_row: a.queue_row,
            queue_range_index: a.qri,
            frame: action_frames[i],
            name: a.name.clone(),
            base_name: base[i].to_string(),
            start_ns: a.start,
            end_ns: a.end,
            pass_key: keys[i],
            marker: innermost[i],
            pipeline: action_pipeline[i],
            label: derive::action_label(base[i], pipeline_name(i)),
        })
        .collect();
    for a in &out_actions {
        links.actions.entry((a.queue_row, a.queue_range_index)).or_insert(a.id);
    }
    for q in &queues {
        links.queue_rows.insert((q.device_index, q.queue_index), q.row);
    }

    Ok(Built { frames, frame_source, queues, markers, actions: out_actions, passes, action_queue, ranges, links })
}

/// Frames from the repeating action pattern of the busiest queue. Cycles start at that queue's first
/// action; the last frame runs to the end of the trace. No period → one frame over the whole trace.
fn period_frames(actions: &[RawAction], base: &[&str], queues: &[Queue], duration_ns: f64) -> (Vec<(f64, f64)>, &'static str) {
    let end_all = actions.iter().map(|a| a.end).fold(duration_ns, f64::max);
    let whole = || (vec![(0.0, end_all)], "none");
    let mut counts = vec![0usize; queues.len()];
    for a in actions {
        if let Some(c) = counts.get_mut(a.queue_row as usize) {
            *c += 1;
        }
    }
    let Some(main_row) = (0..counts.len()).max_by_key(|&r| (counts[r], std::cmp::Reverse(r))) else { return whole() };
    let idx: Vec<usize> = (0..actions.len()).filter(|&i| actions[i].queue_row as usize == main_row).collect();
    let mut intern: HashMap<&str, u32> = HashMap::new();
    let seq: Vec<u32> = idx
        .iter()
        .map(|&i| {
            let n = intern.len() as u32;
            *intern.entry(base[i]).or_insert(n)
        })
        .collect();
    let Some(p) = derive::detect_period(&seq, PERIOD_MISMATCH) else { return whole() };
    let starts: Vec<f64> = idx.iter().step_by(p).map(|&i| actions[i].start).collect();
    let frames = starts
        .iter()
        .enumerate()
        .map(|(k, &s0)| (s0, starts.get(k + 1).copied().unwrap_or(end_all)))
        .collect();
    (frames, "period")
}

/// Import `api_events` page by page (progress phase "api"). A failure is logged and recorded as a trace
/// warning; events already stored are kept.
fn import_api_events(ctx: &mut Ctx<'_>, store: &mut store::Store, id: TraceId, built: &Built, meta: &mut TraceMeta) -> Result<()> {
    ctx.report("api", 0, 0, "Reading API calls");
    let frames: Vec<(f64, f64)> = built.frames.iter().map(|f| (f.start_ns, f.end_ns)).collect();
    let api_frames = built.frame_source == "api";
    // last frame seen per queue row, for calls without GPU time
    let mut last_frame: HashMap<Option<u32>, u32> = HashMap::new();
    let mut done: u64 = 0;
    let mut unlinked: u64 = 0;
    let r = ctx.pages(T_EVENTS, json!({ "query": "api_events" }), PAGE, &mut |c, payload, recs| {
        let mut events = Vec::with_capacity(recs.len());
        for r in recs {
            let Some(e) = api_event(r, &built.links, &frames, api_frames, &mut last_frame) else {
                unlinked += 1;
                continue;
            };
            events.push(e);
        }
        store.insert_api_events(id, &events)?;
        done += recs.len() as u64;
        let total = u(payload, "total").unwrap_or(done);
        c.report("api", done, total, "Reading API calls");
        Ok(())
    });
    match r {
        Ok(()) => {}
        Err(e) if skippable(&e) => {
            log::warn!("ingest: API events stopped after {done}: {e}");
            meta.warnings.push(format!("API calls could not be read completely ({done} imported): {e}"));
        }
        Err(e) => return Err(e),
    }
    if unlinked > 0 {
        log::warn!("ingest: {unlinked} malformed API event records skipped");
    }
    ctx.report("api", done, done, &format!("{done} API calls"));
    Ok(())
}

/// One `api_events` record → `ApiEvent` with store ids. `None` for a record without an event index.
fn api_event(
    r: &Value,
    links: &Links,
    frames: &[(f64, f64)],
    api_frames: bool,
    last_frame: &mut HashMap<Option<u32>, u32>,
) -> Option<ApiEvent> {
    let index = u32_of(r, "event_index")?;
    let call_type = s(r, "call_type").unwrap_or("").to_string();
    let queue_row = match (u32_of(r, "device_index"), u32_of(r, "queue_index")) {
        (Some(d), Some(q)) => links.queue_rows.get(&(d, q)).copied(),
        _ => None,
    };
    let first_range = r.get("range_indices").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_u64);
    let times = time_range(r, "time_range");
    let marker_of = |mi: u64| queue_row.and_then(|row| links.markers.get(&(row, mi)).copied());
    // begin/end_marker link the marker they open or close; other calls their innermost marker
    let marker = match call_type.as_str() {
        "begin_marker" | "end_marker" => first_range.and_then(marker_of),
        _ => u(r, "marker_index").filter(|&m| m != NO_MARKER).and_then(marker_of),
    };
    let ranged = |kind: RangeKind| -> Option<u32> {
        let (row, i) = (queue_row?, u32::try_from(first_range?).ok()?);
        links.ranges.get(&(kind.code(), row, i)).copied()
    };
    let (action, range) = match call_type.as_str() {
        "action" => {
            let a = queue_row.zip(first_range.and_then(|i| u32::try_from(i).ok())).and_then(|k| links.actions.get(&k).copied());
            (a, None)
        }
        "bind_pipeline" => (None, ranged(RangeKind::Pipeline)),
        "barrier" => (None, ranged(RangeKind::Barrier)),
        "submit" => (None, ranged(RangeKind::Submit)),
        _ => (None, None),
    };
    let frame = match times {
        Some((t, _)) => derive::frame_of(frames, t),
        None if api_frames => u32_of(r, "frame_index").filter(|&f| (f as usize) < frames.len()),
        None => last_frame.get(&queue_row).copied(),
    };
    if let Some(f) = frame {
        last_frame.insert(queue_row, f);
    }
    Some(ApiEvent {
        index,
        queue_row,
        frame,
        function_name: s(r, "function_name").unwrap_or("").to_string(),
        call_type,
        marker,
        action,
        range,
        start_ns: times.map(|t| t.0),
        end_ns: times.map(|t| t.1),
    })
}

fn build_contexts(raw: &[Value], target_pid: Option<u64>, app_name: Option<&str>, actions: &[Action]) -> Vec<ContextRange> {
    // Fallback target: the process whose contexts overlap the most action time.
    let target = target_pid.or_else(|| {
        let mut best: Option<(u64, f64)> = None;
        let mut by_pid: HashMap<u64, f64> = HashMap::new();
        for c in raw {
            let (Some(pid), Some((s0, e0))) = (u(c, "process_id"), time_range(c, "time_range")) else { continue };
            let ov: f64 = actions.iter().map(|a| (a.end_ns.min(e0) - a.start_ns.max(s0)).max(0.0)).sum();
            *by_pid.entry(pid).or_insert(0.0) += ov;
        }
        for (pid, ov) in by_pid {
            if best.is_none_or(|b| ov > b.1) {
                best = Some((pid, ov));
            }
        }
        best.map(|b| b.0)
    });
    let mut out: Vec<ContextRange> = raw
        .iter()
        .filter_map(|c| {
            let (s0, e0) = time_range(c, "time_range")?;
            let pid = u(c, "process_id");
            let is_target = pid.is_some() && pid == target;
            let ctx_name = s(c, "name").unwrap_or("").to_string();
            let process_name = match (is_target, app_name) {
                (true, Some(app)) => app.to_string(),
                _ => ctx_name,
            };
            Some(ContextRange {
                process_name,
                pid: pid.and_then(|p| u32::try_from(p).ok()),
                is_target,
                start_ns: s0,
                end_ns: e0,
            })
        })
        .collect();
    out.sort_by(|a, b| a.start_ns.total_cmp(&b.start_ns));
    out
}

/// Catalog rows (one per sub-metric) plus the selected (key, name) list (sub-metric 0 of the first
/// catalog entry with each requested name) and the names not found.
fn select_metrics(catalog: &[Value], opts: &ImportOptions) -> (Vec<MetricInfo>, Vec<(MetricKey, String)>, Vec<String>) {
    let mut infos = Vec::new();
    for m in catalog {
        let Some(mi) = u32_of(m, "metric_index") else { continue };
        let name = s(m, "name").unwrap_or("").to_string();
        let subs = m.get("sub_metrics").and_then(Value::as_array).cloned().unwrap_or_default();
        for (k, sm) in subs.iter().enumerate() {
            let si = u32_of(sm, "sub_metric_index").unwrap_or(k as u32);
            let sub_name = s(sm, "name").unwrap_or("");
            infos.push(MetricInfo {
                key: MetricKey { metric_index: mi, sub_index: si },
                name: if si == 0 || sub_name.is_empty() { name.clone() } else { format!("{name} ({sub_name})") },
                full_id: s(sm, "full_id").unwrap_or("").to_string(),
                category: s(m, "category").unwrap_or("").to_string(),
                description: s(m, "description").unwrap_or("").to_string(),
                value_type: s(sm, "value_type").map(str::to_string),
                max_value: f(sm, "max_value"),
                has_series: false,
                has_values: false,
            });
        }
    }
    let wanted: Vec<String> = if opts.metrics.is_empty() {
        model::DEFAULT_METRICS.iter().map(|x| x.to_string()).collect()
    } else {
        opts.metrics.clone()
    };
    let mut selected: Vec<(MetricKey, String)> = Vec::new();
    let mut missing = Vec::new();
    for w in wanted {
        let wt = w.trim();
        let hit = catalog
            .iter()
            .find(|m| s(m, "name").map(str::trim) == Some(wt))
            .or_else(|| catalog.iter().find(|m| s(m, "name").is_some_and(|n| n.trim().eq_ignore_ascii_case(wt))));
        let key = hit.and_then(|m| {
            let mi = u32_of(m, "metric_index")?;
            let subs = m.get("sub_metrics").and_then(Value::as_array)?;
            let si = subs.first().map(|sm| u32_of(sm, "sub_metric_index").unwrap_or(0))?;
            Some(MetricKey { metric_index: mi, sub_index: si })
        });
        match key {
            Some(k) if !selected.iter().any(|(x, _)| *x == k) => selected.push((k, wt.to_string())),
            Some(_) => {}
            None => missing.push(wt.to_string()),
        }
    }
    (infos, selected, missing)
}

fn fetch_exact_values(
    ctx: &mut Ctx<'_>,
    store: &mut store::Store,
    id: TraceId,
    built: &Built,
    selected: &[(MetricKey, String)],
    meta: &TraceMeta,
    opts: &ImportOptions,
) -> Result<()> {
    // Actions inside metric coverage and inside the first `max_value_frames` frames, in time order.
    let cap_time = built.frames.get(opts.max_value_frames as usize).map_or(f64::INFINITY, |f| f.start_ns);
    let cover = meta.metric_coverage_end_ns.unwrap_or(f64::INFINITY);
    let eligible: Vec<&Action> = built.actions.iter().filter(|a| a.start_ns < cap_time && a.end_ns <= cover).collect();
    let total = eligible.len() as u64 * selected.len() as u64;
    let mut done: u64 = 0;
    ctx.report("values", 0, total, "Fetching exact per-action values");
    for (key, name) in selected {
        let mut rows: Vec<(u32, Option<f64>)> = Vec::with_capacity(eligible.len());
        let mut stopped_at: Option<usize> = None;
        for (k, a) in eligible.iter().enumerate() {
            ctx.check()?;
            let (di, qi) = built.action_queue[a.id as usize];
            let args = json!({
                "query": "value",
                "metric_index": key.metric_index,
                "sub_metric_index": key.sub_index,
                "range_selector": {
                    "type": "queue_range",
                    "device_index": di,
                    "queue_index": qi,
                    "queue_range_kind": "actions",
                    "queue_range_index": a.queue_range_index,
                },
            });
            done += 1;
            match ctx.call(T_DATA, args) {
                Ok(v) => rows.push((a.id, f(&v, "value"))),
                // gt_result 5: beyond metric coverage; actions are in time order, so stop here
                Err(e) if is_gt_result(&e, 5) => {
                    rows.push((a.id, None));
                    stopped_at = Some(k);
                    break;
                }
                Err(e @ ngfx_client::Error::Tool { .. }) => {
                    log::warn!("ingest: value {name} action {}: {e}", a.id);
                    rows.push((a.id, None));
                }
                Err(e) => return Err(e.into()),
            }
            if done % VALUE_PROGRESS_EVERY == 0 {
                ctx.report("values", done, total, name);
            }
        }
        if let Some(k) = stopped_at {
            // count the skipped calls as done so the bar stays honest
            done += (eligible.len() - k - 1) as u64;
        }
        store.insert_action_values(id, *key, &rows, true)?;
        ctx.report("values", done, total, name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_notification() {
        let (d, w) = parse_sample_notification(
            "Sample duration = 6086ns; Warp State Sampling Interval = 2048; GPU PMA Buffer Size (MB) = 4294.9; SOC PMA Buffer Size (MB) = 0 ",
        );
        assert_eq!(d, Some(6086.0));
        assert_eq!(w, Some(2048));
    }

    #[test]
    fn names() {
        assert_eq!(file_stem("C:\\a\\b\\long16000.ngfx-gputrace"), "long16000");
        assert_eq!(file_stem("C:/x/y.z/t"), "t");
        assert_eq!(file_name("C:\\Program Files\\x\\app.exe"), "app.exe");
    }
}
