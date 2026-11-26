//! Minimal ngfx-mcp (Nsight Graphics MCP, Native profile) stdio client. See docs/CONTRACT.md
//! "Nsight facts" for the protocol quirks this follows.
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

pub struct Client {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<String>,
    id: u64,
    pub timeout: Duration,
    pub exe: PathBuf,
}

pub fn locate_exe() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("NGFX_MCP_EXE") {
        return Ok(PathBuf::from(p));
    }
    let base = PathBuf::from(r"C:\Program Files\NVIDIA Corporation");
    let mut best: Option<(Vec<u32>, PathBuf)> = None;
    for e in std::fs::read_dir(&base).context("reading Program Files\\NVIDIA Corporation")?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(ver) = name.strip_prefix("Nsight Graphics ") else { continue };
        let exe = e.path().join(r"host\windows-desktop-nomad-x64\ngfx-mcp.exe");
        if !exe.exists() {
            continue;
        }
        let v: Vec<u32> = ver.split('.').filter_map(|x| x.parse().ok()).collect();
        if best.as_ref().is_none_or(|(bv, _)| v > *bv) {
            best = Some((v, exe));
        }
    }
    best.map(|(_, p)| p).ok_or_else(|| anyhow!("ngfx-mcp.exe not found (Nsight Graphics >= 2026.4 required)"))
}

impl Client {
    /// Process id of our ngfx-mcp (the preflight does not count it as foreign GPU work).
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn spawn() -> Result<Client> {
        let exe = locate_exe()?;
        let mut child = Command::new(&exe)
            .args(["--profile", "native", "--transport", "stdio", "--tool-discovery", "flat-detailed", "--log-level", "warning"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("spawning {}", exe.display()))?;
        let stdin = child.stdin.take().context("stdin")?;
        let stdout = child.stdout.take().context("stdout")?;
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Client { child, stdin, rx, id: 0, timeout: Duration::from_secs(120), exe })
    }

    fn meta() -> Value {
        json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28",
               "io.modelcontextprotocol/clientCapabilities": {"elicitation": {"form": {}}},
               "io.modelcontextprotocol/clientInfo": {"name": "memcal", "version": "0.1"}})
    }

    fn send(&mut self, v: &Value) -> Result<()> {
        writeln!(self.stdin, "{v}")?;
        self.stdin.flush()?;
        Ok(())
    }

    /// Calls a tool; returns the payload (structuredContent or parsed text). Tool errors -> Err.
    pub fn call(&mut self, tool: &str, args: Value) -> Result<Value> {
        let v = self.call_raw(tool, args, None)?;
        if v.get("error_code").is_some() {
            bail!("{tool}: {}", v);
        }
        Ok(v)
    }

    pub fn call_raw(&mut self, tool: &str, args: Value, extra: Option<Value>) -> Result<Value> {
        self.id += 1;
        let id = self.id;
        let mut params = json!({"_meta": Self::meta(), "name": tool, "arguments": args});
        if let Some(Value::Object(e)) = extra.clone() {
            for (k, v) in e {
                params[k] = v;
            }
        }
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params}))?;
        loop {
            let line = match self.rx.recv_timeout(self.timeout) {
                Ok(l) => l,
                Err(RecvTimeoutError::Timeout) => bail!("{tool}: timed out after {:?}", self.timeout),
                Err(RecvTimeoutError::Disconnected) => bail!("ngfx-mcp exited"),
            };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
            // Server -> client requests (elicitation): decline, never hang.
            if msg.get("method").is_some() && msg.get("id").is_some() {
                let rid = msg["id"].clone();
                self.send(&json!({"jsonrpc": "2.0", "id": rid, "result": {"action": "decline"}}))?;
                continue;
            }
            if msg.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err) = msg.get("error") {
                bail!("{tool}: RPC error {err}");
            }
            let res = msg.get("result").cloned().unwrap_or(Value::Null);
            if res.get("resultType").and_then(Value::as_str) == Some("input_required") {
                // Accept boolean confirmations (e.g. go_online); not expected for GPU Trace calls.
                let mut responses = serde_json::Map::new();
                if let Some(Value::Object(reqs)) = res.get("inputRequests") {
                    for (k, req) in reqs {
                        let mut content = serde_json::Map::new();
                        if let Some(Value::Object(props)) = req.pointer("/params/requestedSchema/properties") {
                            for (pk, pv) in props {
                                if pv.get("type").and_then(Value::as_str) == Some("boolean") {
                                    content.insert(pk.clone(), Value::Bool(true));
                                }
                            }
                        }
                        responses.insert(k.clone(), json!({"action": "accept", "content": content}));
                    }
                }
                let extra = json!({"inputResponses": responses, "requestState": res.get("requestState").cloned().unwrap_or(Value::Null)});
                return self.call_raw(tool, msg["params"].clone().get("arguments").cloned().unwrap_or(json!({})), Some(extra));
            }
            if let Some(sc) = res.get("structuredContent") {
                if res.get("isError").and_then(Value::as_bool) == Some(true) && sc.get("error_code").is_none() {
                    return Ok(json!({"error_code": "isError", "payload": sc}));
                }
                return Ok(sc.clone());
            }
            let text: String = res
                .get("content")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|c| c.get("text").and_then(Value::as_str)).collect())
                .unwrap_or_default();
            let v = serde_json::from_str::<Value>(&text).unwrap_or(json!({"text": text}));
            if res.get("isError").and_then(Value::as_bool) == Some(true) && v.get("error_code").is_none() {
                return Ok(json!({"error_code": "isError", "message": v}));
            }
            return Ok(v);
        }
    }

    /// Pages a list query until `total` records are read.
    pub fn call_paged(&mut self, tool: &str, args: Value) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        loop {
            let mut a = args.clone();
            a["offset"] = json!(out.len());
            a["limit"] = json!(10000);
            let v = self.call(tool, a)?;
            let recs = v.get("records").and_then(Value::as_array).cloned().unwrap_or_default();
            let total = v.get("total").and_then(Value::as_u64).unwrap_or(recs.len() as u64) as usize;
            let got = recs.len();
            out.extend(recs);
            if got == 0 || out.len() >= total {
                return Ok(out);
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
