//! MCP server over the Hodr Profiler store (docs/AGENT.md): read-only tools that let Claude triage
//! imported GPU traces with evidence (ids, time ranges in ns, frames, metric names and units).
//!
//! Two transports:
//! - streamable HTTP on 127.0.0.1 (random port, bearer token) served from inside the app, which owns
//!   the DuckDB file (one process at a time) — [`HttpServer`];
//! - stdio from the `hodr-profiler-mcp` binary, which opens the store read-only when the app is not
//!   running — [`serve_stdio`].
//!
//! Tools work on the normalised store. Inside the app, a tool missing Nsight's exact values asks the app's metric
//! load for them ([`ExactFetch`]), and the capture and job tools (collect, import, analyse, load metrics, job status,
//! cancel) drive the app's job runner ([`AppControl`]); the tools never call Nsight themselves.

mod allmetrics;
mod analysis;
mod compare_metrics;
mod control;
mod db;
mod exact;
mod fmt;
mod guide;
mod http;
mod idle_atomics;
mod insight;
mod insights_read;
mod pass_frames;
mod raytracing;
mod selection;
mod server;
mod shaderprof;
mod source;
mod tools;

pub use control::{APP_ACTION_TOOLS, AppControl, AppControlHandle, JobInfo, MAX_WAIT_S};
pub use db::{APP_ID, LEGACY_APP_ID, MIN_SCHEMA_VERSION, Source, ToolError, app_data_dir, app_data_dir_for, check_schema, default_store_path, env_var_compat};
pub use exact::{ExactFetch, TOOL_FETCH_MAX_VALUES, TOOL_FETCH_TIMEOUT};
pub use fmt::MAX_RESULT_BYTES;
pub use guide::{INSTRUCTIONS, TRIAGE_GUIDE};
pub use http::{ENDPOINT_FILE, Endpoint, HttpOptions, HttpServer, endpoint_file_in, mcp_config_http, mcp_config_stdio, read_endpoint};
pub use selection::{Selection, SelectionHandle};
pub use insight::{HEADROOM_SLACK_PCT, InsightSink, REL_TOLERANCE};
pub use server::{ProfileServer, RUN_HEADER, SERVER_NAME};
pub use source::{DEBUG_INFO_NOTE, IncludeDirsFn, RepoFn, check_repo_file, map_debug_path, resolve_source_refs};

/// Names of every tool, in listing order.
pub fn tool_names() -> Vec<String> {
    tools::tools().iter().map(|t| t.tool.name.to_string()).collect()
}

/// Every tool definition (name, description, input schema) as MCP `Tool`s.
pub fn tool_list() -> Vec<rmcp::model::Tool> {
    tools::tools().iter().map(|t| t.tool.clone()).collect()
}

/// Serve MCP over this process's stdin/stdout until the client disconnects.
pub async fn serve_stdio(server: ProfileServer) -> Result<(), String> {
    use rmcp::ServiceExt;
    let running = server.serve(rmcp::transport::stdio()).await.map_err(|e| format!("mcp stdio: {e}"))?;
    running.waiting().await.map_err(|e| format!("mcp stdio: {e}"))?;
    Ok(())
}
