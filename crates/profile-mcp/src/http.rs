//! Streamable HTTP transport served from inside the app: 127.0.0.1, random port, bearer token, on a
//! dedicated runtime thread (independent of Tauri's). The app writes the endpoint + token to a JSON
//! file in its data dir so other tools (the stdio binary's `--print-config`, a CLI spawned by the
//! app) can find it.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::server::{ProfileServer, SERVER_NAME};

/// File name of the endpoint file in the app data dir.
pub const ENDPOINT_FILE: &str = "mcp-endpoint.json";

/// Where the running app advertises its MCP endpoint.
pub fn endpoint_file_in(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join(ENDPOINT_FILE)
}

/// Contents of the endpoint file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Endpoint {
    pub url: String,
    pub token: String,
    pub pid: u32,
    pub started_at_ms: i64,
    /// Ready-made `claude --mcp-config` JSON for this endpoint.
    pub mcp_config: Value,
}

/// Read an endpoint file (it may be stale if the app crashed).
pub fn read_endpoint(file: &Path) -> Option<Endpoint> {
    serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()
}

/// `claude --mcp-config` JSON for the HTTP endpoint.
pub fn mcp_config_http(url: &str, token: &str) -> Value {
    json!({"mcpServers": {SERVER_NAME: {"type": "http", "url": url, "headers": {"Authorization": format!("Bearer {token}")}}}})
}

/// `claude --mcp-config` JSON for the stdio binary.
pub fn mcp_config_stdio(exe: &Path, store: Option<&Path>) -> Value {
    let mut args: Vec<String> = Vec::new();
    if let Some(s) = store {
        args.push("--store".into());
        args.push(s.display().to_string());
    }
    json!({"mcpServers": {SERVER_NAME: {"type": "stdio", "command": exe.display().to_string(), "args": args}}})
}

#[derive(Debug, Clone, Default)]
pub struct HttpOptions {
    /// 0 = random free port.
    pub port: u16,
    /// Bearer token; `None` = a fresh random one.
    pub token: Option<String>,
    /// Write the endpoint here on start, delete it on stop.
    pub endpoint_file: Option<PathBuf>,
}

/// A running HTTP server. Stops (and removes its endpoint file) on `stop` or drop.
pub struct HttpServer {
    url: String,
    token: String,
    cancel: CancellationToken,
    thread: Option<JoinHandle<()>>,
    endpoint_file: Option<PathBuf>,
}

fn random_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

/// Constant-time comparison (the token guards local access from other processes / browsers).
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn require_bearer(State(token): State<Arc<String>>, req: Request, next: Next) -> Response {
    let ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
        .is_some_and(|t| same(t.trim().as_bytes(), token.as_bytes()));
    if !ok {
        return (StatusCode::UNAUTHORIZED, "missing or wrong bearer token").into_response();
    }
    next.run(req).await
}

impl HttpServer {
    /// Bind 127.0.0.1 and serve `server` at `/mcp`. Returns once listening.
    pub fn start(server: ProfileServer, opts: HttpOptions) -> Result<Self, String> {
        let token = opts.token.clone().filter(|t| !t.is_empty()).unwrap_or_else(random_token);
        let cancel = CancellationToken::new();
        let (tx, rx) = std::sync::mpsc::channel::<Result<SocketAddr, String>>();
        let (tok, ct) = (Arc::new(token.clone()), cancel.clone());
        let thread = std::thread::Builder::new()
            .name("mcp-http".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("mcp-http-rt").enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = tx.send(Err(format!("mcp runtime: {e}")));
                        return;
                    }
                };
                rt.block_on(async move {
                    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", opts.port)).await {
                        Ok(l) => l,
                        Err(e) => {
                            let _ = tx.send(Err(format!("mcp: cannot bind 127.0.0.1:{}: {e}", opts.port)));
                            return;
                        }
                    };
                    let addr = match listener.local_addr() {
                        Ok(a) => a,
                        Err(e) => {
                            let _ = tx.send(Err(format!("mcp: local_addr: {e}")));
                            return;
                        }
                    };
                    let service: StreamableHttpService<ProfileServer, LocalSessionManager> = StreamableHttpService::new(
                        move || Ok(server.clone()),
                        Default::default(),
                        StreamableHttpServerConfig::default().with_cancellation_token(ct.child_token()),
                    );
                    let router = axum::Router::new()
                        .nest_service("/mcp", service)
                        .layer(axum::middleware::from_fn_with_state(tok, require_bearer));
                    let _ = tx.send(Ok(addr));
                    let stop = ct.clone();
                    let serve = axum::serve(listener, router).with_graceful_shutdown(async move { stop.cancelled_owned().await });
                    // Open SSE streams can hold graceful shutdown; give them a moment, then drop them.
                    let grace = ct.clone();
                    tokio::select! {
                        r = serve => if let Err(e) = r { log::error!("mcp http server: {e}") },
                        _ = async move { grace.cancelled().await; tokio::time::sleep(Duration::from_millis(1500)).await } => {}
                    }
                });
                rt.shutdown_timeout(Duration::from_millis(500));
            })
            .map_err(|e| format!("mcp thread: {e}"))?;
        let addr = rx.recv().map_err(|_| "mcp server thread exited before binding".to_string())??;
        let url = format!("http://{addr}/mcp");
        let me = Self { url, token, cancel, thread: Some(thread), endpoint_file: opts.endpoint_file };
        if let Some(f) = &me.endpoint_file {
            me.write_endpoint(f)?;
        }
        Ok(me)
    }

    fn write_endpoint(&self, file: &Path) -> Result<(), String> {
        let ep = Endpoint {
            url: self.url.clone(),
            token: self.token.clone(),
            pid: std::process::id(),
            started_at_ms: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0),
            mcp_config: self.mcp_config(),
        };
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let tmp = file.with_extension("json.tmp");
        let text = serde_json::to_vec_pretty(&ep).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, file)).map_err(|e| format!("{}: {e}", file.display()))
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// `claude --mcp-config` JSON for this server.
    pub fn mcp_config(&self) -> Value {
        mcp_config_http(&self.url, &self.token)
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.cancel.cancel();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(f) = self.endpoint_file.take() {
            // Only remove the file if it is still ours (another instance may have replaced it).
            if read_endpoint(&f).is_some_and(|e| e.token == self.token) {
                let _ = std::fs::remove_file(&f);
            }
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
