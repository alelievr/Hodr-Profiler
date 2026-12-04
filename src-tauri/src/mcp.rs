//! The agent's MCP server (crates/profile-mcp, docs/AGENT.md): trace-analysis tools over the app's store, plus
//! captures, imports, analyses, metric loads and job control through this app's job runner ([`AppJobs`]), served
//! on 127.0.0.1 (random port, bearer token) while the app runs. DuckDB lets one
//! process hold the database, so while the app runs Claude reaches the store through here.
//!
//! Started at setup when `Settings::mcp_server` is on (a change applies at the next start), stopped on
//! exit. The endpoint and token are written to `<app data>/mcp-endpoint.json`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use std::time::Duration;

use model::{CollectRequest, ImportOptions, TraceId};
use profile_mcp::{AppControl, HttpOptions, HttpServer, InsightSink, JobInfo, ProfileServer, Selection, SelectionHandle, Source};
use serde_json::Value;
use tauri::State;

use crate::backend::Backend;
use crate::db::lock;
use crate::jobs::JobSpec;

pub struct McpState {
    server: Mutex<Option<HttpServer>>,
    selection: SelectionHandle,
}

/// Start the server if the setting allows it. Never fails the app: errors are logged. `sink` stores the
/// insights `report_insight` accepts (`None` = validate only).
pub fn start(backend: &Arc<Backend>, app_data_dir: &Path, sink: Option<InsightSink>) -> McpState {
    let state = McpState { server: Mutex::new(None), selection: SelectionHandle::default() };
    if !backend.settings().mcp_server {
        log::info!("mcp: server disabled in settings");
        return state;
    }
    // Each tool call clones a connection of the current database (follows a store switch).
    let b = Arc::clone(backend);
    let source = Source::from_fn("app store", move || {
        let store = b.db.get()?.connection()?;
        store.connection().try_clone().map_err(|e| format!("store connection: {e}"))
    });
    let opts = HttpOptions { endpoint_file: Some(profile_mcp::endpoint_file_in(app_data_dir)), ..Default::default() };
    let server = match sink {
        Some(s) => ProfileServer::with_insight_sink(source, state.selection.clone(), s),
        None => ProfileServer::new(source, state.selection.clone()),
    };
    // missing Nsight values: the tools ask this app's metric load and wait (docs/ALL_METRICS.md "Nsight-exact values")
    let b = Arc::clone(backend);
    let server = server.with_exact_fetch(Arc::new(move |trace, req, timeout| b.fetch_exact_values(trace, req, timeout)));
    // the source repo (and its shader include folders) for source-ref checks and find_shader_source: the
    // current settings on every call; none until the user sets one
    let b = Arc::clone(backend);
    let server = server.with_source_repo(move || b.settings().source_repo_path().filter(|p| p.is_dir()));
    let b = Arc::clone(backend);
    let server = server.with_include_dirs(move || b.settings().shader_include_dirs);
    // captures, imports, analyses, metric loads and jobs (docs/AGENT.md "Capture and job tools")
    let server = server.with_app_control(Arc::new(AppJobs(Arc::clone(backend))));
    match HttpServer::start(server, opts) {
        Ok(s) => {
            log::info!("mcp: serving {} (endpoint + token in {})", s.url(), profile_mcp::endpoint_file_in(app_data_dir).display());
            *lock(&state.server) = Some(s);
        }
        Err(e) => log::error!("mcp: server not started: {e}"),
    }
    state
}

/// The capture and job tools' view of the app: the same job runner and metric loads as the UI's commands, so a job
/// started here shows in the UI's job list (and the UI opens the trace an import creates).
pub struct AppJobs(pub Arc<Backend>);

impl AppControl for AppJobs {
    fn collect(&self, req: CollectRequest, options: ImportOptions) -> Result<u64, String> {
        if req.executable.trim().is_empty() {
            return Err("No executable given.".into());
        }
        Ok(self.0.enqueue(JobSpec::Collect { request: req, options }))
    }

    fn import(&self, path: String, options: ImportOptions) -> Result<u64, String> {
        Ok(self.0.enqueue(JobSpec::Import { path, options }))
    }

    fn analyze(&self, trace: TraceId, frames: Option<u32>, span: Option<(f64, f64)>, frame_range: Option<(u32, u32)>) -> Result<u64, String> {
        self.0.analyze_trace_in(trace, frames, span, frame_range)
    }

    fn estimate_analysis(&self, trace: TraceId, t0: f64, t1: f64, budget_ms: Option<f64>) -> Result<model::AnalysisEstimate, String> {
        self.0.estimate_analysis(trace, t0, t1, budget_ms)
    }

    fn load_metrics(&self, trace: TraceId, metrics: Vec<u32>) -> Result<u64, String> {
        if metrics.is_empty() { self.0.load_all_metrics(trace) } else { self.0.load_metric_samples(trace, metrics) }
    }

    fn metric_load_status(&self, trace: TraceId) -> Result<model::MetricLoadStatus, String> {
        self.0.metric_load_status(trace)
    }

    fn job(&self, id: u64) -> Option<JobInfo> {
        self.0.job_info(id)
    }

    fn jobs(&self) -> Vec<JobInfo> {
        self.0.job_list()
    }

    fn wait_job(&self, id: u64, timeout: Duration) -> Option<JobInfo> {
        self.0.wait_job(id, timeout)
    }

    fn cancel_job(&self, id: u64) -> bool {
        if !self.0.job_info(id).is_some_and(|j| !j.finished()) {
            return false;
        }
        self.0.cancel_job(id);
        true
    }

    fn ensure_screenshots(&self, trace: TraceId) -> Result<(), String> {
        let s = self.0.ensure_trace_screenshots(trace)?;
        match (s.screenshots.is_empty(), s.file_missing, s.error) {
            (true, true, _) => Err("the trace file is no longer where it was imported from".into()),
            (true, _, Some(e)) => Err(e),
            _ => Ok(()),
        }
    }
}

impl McpState {
    /// `claude --mcp-config` JSON of the running server.
    pub fn config(&self) -> Option<Value> {
        lock(&self.server).as_ref().map(HttpServer::mcp_config)
    }

    /// The selection the UI pushed (what `get_selection` returns).
    pub fn selection(&self) -> &SelectionHandle {
        &self.selection
    }

    pub fn stop(&self) {
        if let Some(s) = lock(&self.server).take() {
            s.stop();
            log::info!("mcp: server stopped");
        }
    }
}

/// `claude --mcp-config` JSON for the running server.
#[tauri::command]
pub async fn get_mcp_config(m: State<'_, McpState>) -> Result<Value, String> {
    lock(&m.server)
        .as_ref()
        .map(HttpServer::mcp_config)
        .ok_or_else(|| "The MCP server is not running (enable it in Settings and restart).".to_string())
}

/// The UI pushes its current selection here; the agent reads it with the `get_selection` tool.
#[tauri::command]
pub async fn set_mcp_selection(m: State<'_, McpState>, selection: Option<Selection>) -> Result<(), String> {
    m.selection.set(selection);
    Ok(())
}
