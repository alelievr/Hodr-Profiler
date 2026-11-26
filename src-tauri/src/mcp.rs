//! The agent's MCP server (crates/profile-mcp, docs/AGENT.md): read-only trace-analysis tools over the
//! app's store, served on 127.0.0.1 (random port, bearer token) while the app runs. DuckDB lets one
//! process hold the database, so while the app runs Claude reaches the store through here.
//!
//! Started at setup when `Settings::mcp_server` is on (a change applies at the next start), stopped on
//! exit. The endpoint and token are written to `<app data>/mcp-endpoint.json`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use profile_mcp::{HttpOptions, HttpServer, InsightSink, ProfileServer, Selection, SelectionHandle, Source};
use serde_json::Value;
use tauri::State;

use crate::backend::Backend;
use crate::db::lock;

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
    match HttpServer::start(server, opts) {
        Ok(s) => {
            log::info!("mcp: serving {} (endpoint + token in {})", s.url(), profile_mcp::endpoint_file_in(app_data_dir).display());
            *lock(&state.server) = Some(s);
        }
        Err(e) => log::error!("mcp: server not started: {e}"),
    }
    state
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
