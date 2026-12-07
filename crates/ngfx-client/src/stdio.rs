//! Live client: spawns `ngfx-mcp.exe --profile native --transport stdio` and speaks newline-delimited
//! JSON-RPC 2.0 with it. A reader thread parses stdout, answers server→client requests itself (so the
//! server can never block on us) and forwards responses to the caller through a channel, which is what
//! makes per-call timeouts and cancellation possible. stderr is drained on its own thread.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::{Error, McpCall, Result, extract_payload, rpc_error};

/// Oldest Nsight Graphics version whose `ngfx-mcp.exe` speaks the Native profile we rely on.
pub const MIN_VERSION: (u32, u32) = (2026, 4);
/// Default per-call timeout. Collection (`gpu_trace.launch_session`) needs ≥ 300 s: raise it with
/// [`StdioClient::set_timeout`].
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;

const PROTOCOL_VERSION: &str = "2026-07-28";
const MAX_INPUT_ROUNDS: usize = 8;
const STDERR_TAIL_LINES: usize = 40;
const POLL: Duration = Duration::from_millis(25);

/// `_meta` every request must carry (requests without it are rejected).
fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION,
        "io.modelcontextprotocol/clientCapabilities": {"elicitation": {"form": {}}},
        "io.modelcontextprotocol/clientInfo": {"name": "hodr-profiler", "version": env!("CARGO_PKG_VERSION")},
    })
}

type SharedStdin = Arc<Mutex<Option<ChildStdin>>>;

/// Live `ngfx-mcp.exe` client. Kills the server process on drop.
pub struct StdioClient {
    child: Child,
    stdin: SharedStdin,
    rx: Receiver<Value>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    next_id: u64,
    timeout_ms: u64,
    cancel: Option<Arc<AtomicBool>>,
    exe: PathBuf,
}

impl StdioClient {
    /// Find `ngfx-mcp.exe`: `NGFX_MCP_EXE` if set, else the newest
    /// `<Program Files>\NVIDIA Corporation\Nsight Graphics <ver>\host\windows-desktop-nomad-x64\ngfx-mcp.exe`
    /// with version ≥ [`MIN_VERSION`].
    pub fn locate_exe() -> Result<PathBuf> {
        if let Some(p) = std::env::var_os("NGFX_MCP_EXE").filter(|p| !p.is_empty()) {
            let p = PathBuf::from(p);
            return if p.is_file() {
                Ok(p)
            } else {
                Err(Error::NotFound(format!("NGFX_MCP_EXE={} does not exist", p.display())))
            };
        }
        let mut roots: Vec<PathBuf> = Vec::new();
        for var in ["ProgramW6432", "ProgramFiles"] {
            if let Some(v) = std::env::var_os(var) {
                roots.push(PathBuf::from(v));
            }
        }
        roots.push(PathBuf::from(r"C:\Program Files"));
        roots.dedup();
        let mut found: Vec<(Vec<u32>, PathBuf)> = Vec::new();
        for root in &roots {
            let nv = root.join("NVIDIA Corporation");
            let Ok(entries) = std::fs::read_dir(&nv) else { continue };
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let Some(ver) = parse_nsight_version(&name) else { continue };
                if (ver.first().copied().unwrap_or(0), ver.get(1).copied().unwrap_or(0)) < MIN_VERSION {
                    continue;
                }
                let exe = e.path().join("host").join("windows-desktop-nomad-x64").join("ngfx-mcp.exe");
                if exe.is_file() {
                    found.push((ver, exe));
                }
            }
        }
        found.sort();
        found.pop().map(|(_, p)| p).ok_or_else(|| {
            Error::NotFound(format!(
                "no Nsight Graphics >= {}.{} with host\\windows-desktop-nomad-x64\\ngfx-mcp.exe under {}; set NGFX_MCP_EXE",
                MIN_VERSION.0,
                MIN_VERSION.1,
                roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", ")
            ))
        })
    }

    /// Spawn the server (`exe`, or [`Self::locate_exe`] when `None`).
    pub fn spawn(exe: Option<&Path>) -> Result<Self> {
        let exe = match exe {
            Some(p) => p.to_path_buf(),
            None => Self::locate_exe()?,
        };
        let mut cmd = Command::new(&exe);
        cmd.args(["--profile", "native", "--transport", "stdio", "--tool-discovery", "flat-detailed", "--log-level", "warning"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = exe.parent() {
            cmd.current_dir(dir);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::Io(std::io::Error::new(e.kind(), format!("spawning {}: {e}", exe.display()))))?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Protocol("child stdio pipes unavailable".into()));
        };
        let stdin: SharedStdin = Arc::new(Mutex::new(Some(stdin)));

        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        {
            let tail = Arc::clone(&stderr_tail);
            thread::Builder::new().name("ngfx-mcp-stderr".into()).spawn(move || {
                for line in BufReader::new(stderr).lines() {
                    let Ok(line) = line else { break };
                    log::debug!("ngfx-mcp stderr: {line}");
                    if let Ok(mut t) = tail.lock() {
                        if t.len() >= STDERR_TAIL_LINES {
                            t.pop_front();
                        }
                        t.push_back(line);
                    }
                }
            })?;
        }

        let (tx, rx) = mpsc::channel::<Value>();
        {
            let stdin = Arc::clone(&stdin);
            thread::Builder::new().name("ngfx-mcp-reader".into()).spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    match reader.read_until(b'\n', &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let line = String::from_utf8_lossy(&buf);
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let msg: Value = match serde_json::from_str(line) {
                        Ok(v) => v,
                        Err(e) => {
                            log::warn!("ngfx-mcp: unparsable line ({e}): {}", truncate(line, 300));
                            continue;
                        }
                    };
                    if let Some(method) = msg.get("method").and_then(Value::as_str) {
                        match msg.get("id") {
                            Some(id) if !id.is_null() => {
                                let reply = answer_server_request(method, id, msg.get("params"));
                                if write_line(&stdin, &reply).is_err() {
                                    break;
                                }
                            }
                            _ => log::debug!("ngfx-mcp notification {method}: {}", truncate(line, 300)),
                        }
                        continue;
                    }
                    if tx.send(msg).is_err() {
                        break;
                    }
                }
            })?;
        }

        Ok(Self { child, stdin, rx, stderr_tail, next_id: 0, timeout_ms: DEFAULT_TIMEOUT_MS, cancel: None, exe })
    }

    /// Per-call timeout in milliseconds (applies to each round trip, input_required rounds included).
    pub fn set_timeout(&mut self, ms: u64) {
        self.timeout_ms = ms.max(1);
    }

    pub fn timeout(&self) -> u64 {
        self.timeout_ms
    }

    /// Flag checked while waiting for a response; when set the call returns [`Error::Cancelled`].
    pub fn set_cancel(&mut self, flag: Arc<AtomicBool>) {
        self.cancel = Some(flag);
    }

    /// Path of the spawned executable.
    pub fn exe(&self) -> &Path {
        &self.exe
    }

    /// Send a raw JSON-RPC request (`_meta` is added to `params`) and return its `result`.
    pub fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let mut params = match params {
            Value::Object(m) => m,
            Value::Null => Map::new(),
            _ => return Err(Error::Protocol(format!("{method}: params must be an object"))),
        };
        params.insert("_meta".into(), meta());
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": Value::Object(params)});
        write_line(&self.stdin, &req).map_err(|e| self.dead_error(&format!("writing request: {e}")))?;

        let deadline = Instant::now() + Duration::from_millis(self.timeout_ms);
        loop {
            if self.cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                self.send_cancelled(id, "cancelled by client");
                return Err(Error::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                self.send_cancelled(id, "client timeout");
                return Err(Error::Timeout(self.timeout_ms));
            }
            match self.rx.recv_timeout(POLL.min(deadline - now)) {
                Ok(msg) => {
                    if msg.get("id").and_then(Value::as_u64) != Some(id) {
                        // Late response to a request that timed out or was cancelled.
                        log::debug!("ngfx-mcp: dropping stale response {}", truncate(&msg.to_string(), 200));
                        continue;
                    }
                    if let Some(err) = msg.get("error") {
                        return Err(rpc_error(err));
                    }
                    return msg
                        .get("result")
                        .cloned()
                        .ok_or_else(|| Error::Protocol(format!("response without result: {}", truncate(&msg.to_string(), 300))));
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(self.dead_error("server closed stdout")),
            }
        }
    }

    /// `tools/call` returning the raw JSON-RPC `result`, with `input_required` rounds answered
    /// automatically (accept, every boolean property true, same `requestState`).
    pub fn call_raw(&mut self, tool: &str, args: Value) -> Result<Value> {
        let mut extra = Map::new();
        for _ in 0..MAX_INPUT_ROUNDS {
            let mut params = Map::new();
            params.insert("name".into(), tool.into());
            params.insert("arguments".into(), args.clone());
            for (k, v) in &extra {
                params.insert(k.clone(), v.clone());
            }
            let result = self.request("tools/call", Value::Object(params))?;
            if result.get("resultType").and_then(Value::as_str) != Some("input_required") {
                return Ok(result);
            }
            log::info!("{tool}: input_required, auto-accepting");
            extra = input_responses(&result);
        }
        Err(Error::Protocol(format!("{tool}: still input_required after {MAX_INPUT_ROUNDS} rounds")))
    }

    fn send_cancelled(&self, id: u64, reason: &str) {
        let n = json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                       "params": {"_meta": meta(), "requestId": id, "reason": reason}});
        let _ = write_line(&self.stdin, &n);
    }

    fn dead_error(&mut self, what: &str) -> Error {
        let status = match self.child.try_wait() {
            Ok(Some(s)) => format!("exited with {s}"),
            Ok(None) => "still running".into(),
            Err(e) => format!("status unknown: {e}"),
        };
        let tail = self.stderr_tail.lock().map(|t| t.iter().cloned().collect::<Vec<_>>().join("\n")).unwrap_or_default();
        Error::Protocol(format!("ngfx-mcp {what} ({status}){}", if tail.is_empty() { String::new() } else { format!("; stderr:\n{tail}") }))
    }
}

impl McpCall for StdioClient {
    fn call(&mut self, tool: &str, args: Value) -> Result<Value> {
        let result = self.call_raw(tool, args)?;
        extract_payload(&result)
    }

    /// Kill the server, then spawn the same executable with the same timeout and cancel flag (never two processes).
    fn restart(&mut self) -> Result<()> {
        self.stop();
        let mut fresh = Self::spawn(Some(&self.exe))?;
        fresh.timeout_ms = self.timeout_ms;
        fresh.cancel = self.cancel.take();
        *self = fresh;
        log::info!("ngfx-mcp: restarted {}", self.exe.display());
        Ok(())
    }
}

impl StdioClient {
    /// Close stdin and kill the server process.
    fn stop(&mut self) {
        if let Ok(mut s) = self.stdin.lock() {
            s.take(); // close stdin
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for StdioClient {
    fn drop(&mut self) {
        self.stop();
    }
}

fn write_line(stdin: &SharedStdin, msg: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    line.push(b'\n');
    let mut guard = stdin.lock().map_err(|_| std::io::Error::other("stdin lock poisoned"))?;
    let s = guard.as_mut().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stdin closed"))?;
    s.write_all(&line)?;
    s.flush()
}

/// Reply to a server→client request so the server never waits on us.
/// `elicitation/create` is accepted with every boolean property true (other properties take their
/// schema default when there is one); `ping` gets `{}`; `roots/list` gets no roots; anything else
/// gets "method not found".
pub(crate) fn answer_server_request(method: &str, id: &Value, params: Option<&Value>) -> Value {
    match method {
        "elicitation/create" => {
            let schema = params.and_then(|p| p.get("requestedSchema"));
            log::info!(
                "ngfx-mcp elicitation accepted: {}",
                params.and_then(|p| p.get("message")).and_then(Value::as_str).unwrap_or("")
            );
            json!({"jsonrpc": "2.0", "id": id, "result": {"action": "accept", "content": accept_content(schema, true)}})
        }
        "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        "roots/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"roots": []}}),
        _ => {
            log::warn!("ngfx-mcp: unsupported server request {method}");
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("method not found: {method}")}})
        }
    }
}

/// Content for an accepting elicitation answer: boolean properties → true; with `with_defaults`,
/// other properties that declare a `default` get it.
fn accept_content(schema: Option<&Value>, with_defaults: bool) -> Value {
    let mut content = Map::new();
    if let Some(props) = schema.and_then(|s| s.get("properties")).and_then(Value::as_object) {
        for (k, p) in props {
            if p.get("type").and_then(Value::as_str) == Some("boolean") {
                content.insert(k.clone(), Value::Bool(true));
            } else if with_defaults {
                if let Some(d) = p.get("default") {
                    content.insert(k.clone(), d.clone());
                }
            }
        }
    }
    Value::Object(content)
}

/// Extra `tools/call` params answering an `input_required` result.
pub(crate) fn input_responses(result: &Value) -> Map<String, Value> {
    let mut responses = Map::new();
    if let Some(reqs) = result.get("inputRequests").and_then(Value::as_object) {
        for (key, req) in reqs {
            let params = req.get("params");
            log::info!("input_required {key}: {}", params.and_then(|p| p.get("message")).and_then(Value::as_str).unwrap_or(""));
            let schema = params.and_then(|p| p.get("requestedSchema"));
            responses.insert(key.clone(), json!({"action": "accept", "content": accept_content(schema, false)}));
        }
    }
    let mut extra = Map::new();
    extra.insert("inputResponses".into(), Value::Object(responses));
    if let Some(state) = result.get("requestState") {
        extra.insert("requestState".into(), state.clone());
    }
    extra
}

/// "Nsight Graphics 2026.4.0" → [2026, 4, 0].
fn parse_nsight_version(dir_name: &str) -> Option<Vec<u32>> {
    let v = dir_name.strip_prefix("Nsight Graphics ")?;
    let parts: Option<Vec<u32>> = v.trim().split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| !p.is_empty())
}

fn truncate(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parsing() {
        assert_eq!(parse_nsight_version("Nsight Graphics 2026.4.0"), Some(vec![2026, 4, 0]));
        assert_eq!(parse_nsight_version("Nsight Graphics 2025.5.0"), Some(vec![2025, 5, 0]));
        assert_eq!(parse_nsight_version("Nsight Systems 2025.5.2"), None);
        assert_eq!(parse_nsight_version("Nsight Graphics beta"), None);
        assert!(vec![2026, 10, 0] > vec![2026, 4, 1]);
    }

    #[test]
    fn input_required_answer() {
        let r = json!({
            "resultType": "input_required",
            "requestState": "opaque-123",
            "inputRequests": {"confirm": {"params": {"message": "Go online?", "requestedSchema": {
                "type": "object", "properties": {"proceed": {"type": "boolean"}, "note": {"type": "string", "default": "x"}}}}}}
        });
        let extra = input_responses(&r);
        assert_eq!(extra["requestState"], "opaque-123");
        assert_eq!(extra["inputResponses"], json!({"confirm": {"action": "accept", "content": {"proceed": true}}}));
    }

    #[test]
    fn server_requests_are_answered() {
        let id = json!(7);
        let p = json!({"message": "m", "requestedSchema": {"properties": {"ok": {"type": "boolean"}, "n": {"type": "integer", "default": 3}}}});
        let r = answer_server_request("elicitation/create", &id, Some(&p));
        assert_eq!(r["id"], 7);
        assert_eq!(r["result"], json!({"action": "accept", "content": {"ok": true, "n": 3}}));
        assert_eq!(answer_server_request("ping", &id, None)["result"], json!({}));
        assert_eq!(answer_server_request("sampling/createMessage", &id, None)["error"]["code"], -32601);
    }

    #[test]
    fn meta_has_required_keys() {
        let m = meta();
        assert_eq!(m["io.modelcontextprotocol/protocolVersion"], PROTOCOL_VERSION);
        assert!(m["io.modelcontextprotocol/clientCapabilities"]["elicitation"]["form"].is_object());
        assert_eq!(m["io.modelcontextprotocol/clientInfo"]["name"], "hodr-profiler");
    }
}
