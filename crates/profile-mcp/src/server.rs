//! The rmcp `ServerHandler`: lists the tools and runs each call on the blocking pool with a store
//! connection of its own.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::Value;

use crate::db::{Source, ToolError, ToolResult};
use crate::control::AppControlHandle;
use crate::exact::ExactFetch;
use crate::guide;
use crate::insight::InsightSink;
use crate::selection::SelectionHandle;
use crate::source::{IncludeDirsFn, RepoFn};
use crate::tools::{self, Ctx};

/// Name clients register the server under (tools appear as `mcp__hodr-profiler__<tool>`).
pub const SERVER_NAME: &str = "hodr-profiler";

/// HTTP header naming the agent run that makes a call (set in the per-run `--mcp-config`).
pub const RUN_HEADER: &str = "x-agent-run";

struct Shared {
    source: Source,
    selection: SelectionHandle,
    insights: Option<InsightSink>,
    /// The source repo (`report_insight` source checks, `find_shader_source`).
    repo: Option<RepoFn>,
    /// Shader include folders of the source repo (`find_shader_source`).
    include_dirs: Option<IncludeDirsFn>,
    /// Nsight's exact values fetched through the app (docs/ALL_METRICS.md "Nsight-exact values").
    exact: Option<ExactFetch>,
    /// Captures, imports, analyses and jobs of the running app (docs/AGENT.md "Capture and job tools").
    control: Option<AppControlHandle>,
}

/// One MCP server over a store. Cheap to clone (the HTTP transport makes one per session).
#[derive(Clone)]
pub struct ProfileServer {
    shared: Arc<Shared>,
}

impl ProfileServer {
    /// A read-only server: `report_insight` validates but does not store.
    pub fn new(source: Source, selection: SelectionHandle) -> Self {
        Self { shared: Arc::new(Shared { source, selection, insights: None, repo: None, include_dirs: None, exact: None, control: None }) }
    }

    /// A server whose `report_insight` stores accepted insights through `sink` (the app).
    pub fn with_insight_sink(source: Source, selection: SelectionHandle, sink: InsightSink) -> Self {
        Self { shared: Arc::new(Shared { source, selection, insights: Some(sink), repo: None, include_dirs: None, exact: None, control: None }) }
    }

    /// The source repo, asked on every call (the app passes its `sourceRepo` setting; the stdio
    /// binary `--source-repo` or the settings file). Without it, source refs that are not shader files
    /// of the trace are stored as "unresolved" and `find_shader_source` is unavailable.
    pub fn with_source_repo(self, repo: impl Fn() -> Option<PathBuf> + Send + Sync + 'static) -> Self {
        let s = &self.shared;
        Self {
            shared: Arc::new(Shared {
                source: s.source.clone(),
                selection: s.selection.clone(),
                insights: s.insights.clone(),
                repo: Some(Arc::new(repo)),
                include_dirs: s.include_dirs.clone(),
                exact: s.exact.clone(),
                control: s.control.clone(),
            }),
        }
    }

    /// Let the tools fetch missing Nsight values through the app's metric load (`fetch` waits for them).
    pub fn with_exact_fetch(self, fetch: ExactFetch) -> Self {
        let s = &self.shared;
        Self {
            shared: Arc::new(Shared {
                source: s.source.clone(),
                selection: s.selection.clone(),
                insights: s.insights.clone(),
                repo: s.repo.clone(),
                include_dirs: s.include_dirs.clone(),
                exact: Some(fetch),
                control: s.control.clone(),
            }),
        }
    }

    /// Let the capture and job tools drive the running app (collect, import, analyse, load metrics, jobs).
    pub fn with_app_control(self, control: AppControlHandle) -> Self {
        let s = &self.shared;
        Self {
            shared: Arc::new(Shared {
                source: s.source.clone(),
                selection: s.selection.clone(),
                insights: s.insights.clone(),
                repo: s.repo.clone(),
                include_dirs: s.include_dirs.clone(),
                exact: s.exact.clone(),
                control: Some(control),
            }),
        }
    }

    /// The shader include folders of the source repo (Settings `shaderIncludeDirs`; the stdio binary
    /// `--include-dir` or the settings file), asked on every call.
    pub fn with_include_dirs(self, dirs: impl Fn() -> Vec<String> + Send + Sync + 'static) -> Self {
        let s = &self.shared;
        Self {
            shared: Arc::new(Shared {
                source: s.source.clone(),
                selection: s.selection.clone(),
                insights: s.insights.clone(),
                repo: s.repo.clone(),
                include_dirs: Some(Arc::new(dirs)),
                exact: s.exact.clone(),
                control: s.control.clone(),
            }),
        }
    }

    /// The configured include folders (empty when none).
    pub fn include_dirs(&self) -> Vec<String> {
        self.shared.include_dirs.as_ref().map(|f| f()).unwrap_or_default()
    }

    /// The configured source repo, if any.
    pub fn source_repo(&self) -> Option<PathBuf> {
        self.shared.repo.as_ref().and_then(|f| f()).filter(|p| !p.as_os_str().is_empty())
    }

    pub fn selection(&self) -> &SelectionHandle {
        &self.shared.selection
    }

    /// Run a tool synchronously (blocking: DuckDB). Used by the async handler and by tests.
    pub fn call_blocking(&self, name: &str, args: Value) -> ToolResult<Value> {
        self.call_as(name, args, None)
    }

    /// Run a tool on behalf of an agent run (`run_id` is recorded on stored insights).
    pub fn call_as(&self, name: &str, args: Value, run_id: Option<&str>) -> ToolResult<Value> {
        let conn = self.shared.source.connect()?;
        let repo = self.source_repo();
        let include_dirs = self.include_dirs();
        let ctx = Ctx {
            conn: &conn,
            selection: &self.shared.selection,
            insights: self.shared.insights.as_ref(),
            run_id,
            source_repo: repo.as_deref(),
            include_dirs: &include_dirs,
            exact: self.shared.exact.as_ref(),
            control: self.shared.control.as_deref(),
        };
        tools::call(&ctx, name, args)
    }
}

fn result_of(r: ToolResult<Value>) -> CallToolResult {
    match r {
        Ok(mut v) => {
            let image = v.as_object_mut().and_then(|m| m.remove(crate::control::IMAGE_KEY));
            let mut blocks = vec![ContentBlock::text(v.to_string())];
            if let Some(img) = image {
                if let (Some(data), Some(mime)) = (img["data"].as_str(), img["mime_type"].as_str()) {
                    blocks.push(ContentBlock::image(data, mime));
                }
            }
            CallToolResult::success(blocks)
        }
        Err(e) => CallToolResult::error(vec![ContentBlock::text(e.to_json().to_string())]),
    }
}

impl ServerHandler for ProfileServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new(SERVER_NAME, env!("CARGO_PKG_VERSION"))
                    .with_title("Hodr Profiler")
                    .with_description("Analysis tools over imported NVIDIA GPU traces, plus captures, imports and analyses through the app"),
            )
            .with_instructions(guide::INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools::tools().iter().map(|t| t.tool.clone()).collect()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools::find(name).map(|t| t.tool.clone())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.to_string();
        let args = request.arguments.map(Value::Object).unwrap_or(Value::Null);
        // streamable HTTP puts the request's head into the extensions
        let run_id = context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|p| p.headers.get(RUN_HEADER))
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().chars().take(64).collect::<String>())
            .filter(|s| !s.is_empty());
        let this = self.clone();
        let t = Instant::now();
        let n = name.clone();
        let r = tokio::task::spawn_blocking(move || this.call_as(&n, args, run_id.as_deref()))
            .await
            .unwrap_or_else(|e| Err(ToolError::new("internal_error", format!("tool task failed: {e}"))));
        let ms = t.elapsed().as_secs_f64() * 1e3;
        match &r {
            Ok(_) => log::debug!("mcp: {name} ok in {ms:.1} ms"),
            Err(e) => log::info!("mcp: {name} -> {e} ({ms:.1} ms)"),
        }
        Ok(result_of(r).into())
    }
}
