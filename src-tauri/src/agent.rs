//! In-app agent (docs/AGENT.md "Agent runner"): runs the installed Claude Code CLI (`claude -p`,
//! logged in through claude.ai, no API key) against the app's MCP server, read-only on the engine repo,
//! and streams its progress to the UI as `agent-event`s.
//!
//! - Read-only: only `Read`, `Grep`, `Glob` and this app's MCP tools exist (`--tools`, `--restricted`),
//!   everything else is denied without a prompt (`--permission-mode dontAsk --permission-prompts none`).
//! - Each run gets its own `--mcp-config` file (app data dir) whose `X-Agent-Run` header lets
//!   `report_insight` tag stored insights with the run id; the runner then emits an `insight` event.
//! - The child runs in a job object of its own (Windows), nested in the app's: cancel kills its whole
//!   tree, and the app's job kills it when the app exits.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use model::{AgentRunRecord, Insight, TraceId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::db::lock;

/// Prefix of this app's MCP tools in Claude Code (`mcp__<server>__<tool>`).
pub const TOOL_PREFIX: &str = "mcp__hodr-profiler__";
/// HTTP header carrying the run id on every MCP call of a run.
pub const RUN_HEADER: &str = "X-Agent-Run";
/// Built-in tools the agent may use (read-only).
pub const READ_ONLY_TOOLS: &[&str] = &["Read", "Grep", "Glob"];
/// Built-in tools explicitly denied (belt and braces: `--tools` already leaves them out).
pub const DENIED_TOOLS: &[&str] =
    &["Bash", "PowerShell", "Edit", "Write", "MultiEdit", "NotebookEdit", "WebFetch", "WebSearch", "Task", "Agent"];
/// Longest tool input / result text forwarded in an event.
const PREVIEW_CHARS: usize = 600;
/// Lines of the CLI's stderr kept for error messages.
const STDERR_TAIL: usize = 40;

// ------------------------------------------------------------------------------------------------
// contract types (mirrored in src/api/types.ts)
// ------------------------------------------------------------------------------------------------

/// `agent_status`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatus {
    pub cli_found: bool,
    pub cli_path: Option<String>,
    pub version: Option<String>,
    pub logged_in: bool,
    pub email: Option<String>,
    pub auth_method: Option<String>,
    /// A `claude auth login` started by `agent_login` is still running.
    pub login_in_progress: bool,
    /// Why the CLI could not be checked, when it could not.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMode {
    /// Explain the user's current selection (`get_selection`).
    ExplainSelection,
    /// Why is `passKey` slow over the frame range.
    WhySlow,
    /// Top passes and idle gaps of the frame range.
    TriageFrame,
    /// Free prompt, with the selection available as context.
    Chat,
}

impl AgentMode {
    pub fn id(self) -> &'static str {
        match self {
            AgentMode::ExplainSelection => "explain_selection",
            AgentMode::WhySlow => "why_slow",
            AgentMode::TriageFrame => "triage_frame",
            AgentMode::Chat => "chat",
        }
    }
}

/// `agent_run` request.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRunRequest {
    pub trace_id: TraceId,
    pub mode: AgentMode,
    /// Extra instructions (required for `chat`).
    #[serde(default)]
    pub prompt: Option<String>,
    /// Required for `why_slow`.
    #[serde(default)]
    pub pass_key: Option<u32>,
    /// Continue that conversation (`--resume`): the `sessionId` of an earlier run's events.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Frame range (default: the selection's, else every frame).
    #[serde(default)]
    pub frame_start: Option<u32>,
    #[serde(default)]
    pub frame_end: Option<u32>,
}

/// One `agent-event`. Every run ends with exactly one `done` or `error`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentEvent {
    pub run_id: String,
    /// 0, 1, 2… per run, in emission order.
    pub seq: u64,
    /// Trace of the run (every event: the UI routes events without waiting for `agent_run`'s reply).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<TraceId>,
    /// Mode of the run ("why_slow", …), every event.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Pass of the run, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pass_key: Option<u32>,
    /// "init" | "text" | "thinking" | "tool_use" | "tool_result" | "insight" | "done" | "error".
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Tool name; this app's MCP tools without the `mcp__hodr-profiler__` prefix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Pairs a `tool_use` with its `tool_result`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    /// Tool arguments (long strings truncated).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_input: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insight: Option<Insight>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_turns: Option<u64>,
    /// `error` events: "auth" | "cli_not_found" | "mcp" | "budget" | "cancelled" | "cli" | "spawn".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    /// `init`: model, MCP server status; `done`: the CLI's stop reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

// ------------------------------------------------------------------------------------------------
// stream-json parsing
// ------------------------------------------------------------------------------------------------

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n).collect();
        t.push('…');
        t
    }
}

/// Strings in a JSON value cut to `n` characters (tool inputs can carry long prompts).
fn truncate_value(v: &Value, n: usize) -> Value {
    match v {
        Value::String(s) => Value::String(truncate(s, n)),
        Value::Array(a) => Value::Array(a.iter().take(50).map(|x| truncate_value(x, n)).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), truncate_value(x, n))).collect()),
        other => other.clone(),
    }
}

fn short_tool(name: &str) -> String {
    name.strip_prefix(TOOL_PREFIX).unwrap_or(name).to_string()
}

/// Text of a `tool_result` content (a string or a list of `{type: text, text}` blocks).
fn result_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// True when a CLI message means "not logged in" / bad credentials.
pub fn is_auth_error(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    ["not logged in", "/login", "please run claude auth", "invalid api key", "authentication_error", "oauth token has expired", "401"]
        .iter()
        .any(|k| t.contains(k))
}

fn ev(kind: &str) -> AgentEvent {
    AgentEvent { kind: kind.into(), ..Default::default() }
}

/// Map one stdout line of `claude -p --output-format stream-json --verbose` to events (`run_id` and
/// `seq` are filled by the runner). Unknown event types are ignored; a non-JSON line becomes `text`.
pub fn parse_stream_line(line: &str) -> Vec<AgentEvent> {
    let line = line.trim();
    if line.is_empty() {
        return Vec::new();
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return vec![AgentEvent { text: Some(truncate(line, 2000)), ..ev("text") }];
    };
    let session = v.get("session_id").and_then(Value::as_str).map(str::to_string);
    match v.get("type").and_then(Value::as_str) {
        Some("system") if v.get("subtype").and_then(Value::as_str) == Some("init") => {
            let mcp: Vec<Value> = v
                .get("mcp_servers")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|s| json!({"name": s.get("name"), "status": s.get("status")})).collect())
                .unwrap_or_default();
            let tools: Vec<String> = v.get("tools").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(short_tool).collect()).unwrap_or_default();
            vec![AgentEvent {
                session_id: session,
                text: v.get("model").and_then(Value::as_str).map(str::to_string),
                detail: Some(json!({"model": v.get("model"), "cwd": v.get("cwd"), "permissionMode": v.get("permissionMode"),
                                    "mcpServers": mcp, "tools": tools, "version": v.get("claude_code_version")})),
                ..ev("init")
            }]
        }
        Some("assistant") => {
            let blocks = v.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default();
            blocks
                .iter()
                .filter_map(|b| match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let t = b.get("text").and_then(Value::as_str).unwrap_or("");
                        (!t.trim().is_empty()).then(|| AgentEvent { session_id: session.clone(), text: Some(t.to_string()), ..ev("text") })
                    }
                    Some("thinking") => {
                        let t = b.get("thinking").and_then(Value::as_str).unwrap_or("");
                        (!t.trim().is_empty()).then(|| AgentEvent { session_id: session.clone(), text: Some(t.to_string()), ..ev("thinking") })
                    }
                    Some("tool_use") => Some(AgentEvent {
                        session_id: session.clone(),
                        tool_name: b.get("name").and_then(Value::as_str).map(short_tool),
                        tool_use_id: b.get("id").and_then(Value::as_str).map(str::to_string),
                        tool_input: b.get("input").map(|i| truncate_value(i, PREVIEW_CHARS)),
                        ..ev("tool_use")
                    }),
                    _ => None,
                })
                .collect()
        }
        Some("user") => {
            let blocks = v.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default();
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                .map(|b| AgentEvent {
                    session_id: session.clone(),
                    tool_use_id: b.get("tool_use_id").and_then(Value::as_str).map(str::to_string),
                    result_preview: Some(truncate(&result_text(b.get("content").unwrap_or(&Value::Null)), PREVIEW_CHARS)),
                    is_error: Some(b.get("is_error").and_then(Value::as_bool).unwrap_or(false)),
                    ..ev("tool_result")
                })
                .collect()
        }
        Some("result") => {
            let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            let subtype = v.get("subtype").and_then(Value::as_str).unwrap_or("");
            let text = v.get("result").and_then(Value::as_str).map(str::to_string);
            let errors: Vec<String> =
                v.get("errors").and_then(Value::as_array).map(|a| a.iter().map(|e| e.as_str().map_or_else(|| e.to_string(), str::to_string)).collect()).unwrap_or_default();
            let mut e = AgentEvent {
                session_id: session,
                cost_usd: v.get("total_cost_usd").and_then(Value::as_f64),
                duration_ms: v.get("duration_ms").and_then(Value::as_u64),
                num_turns: v.get("num_turns").and_then(Value::as_u64),
                detail: Some(json!({"subtype": subtype, "stopReason": v.get("stop_reason"), "usage": v.get("usage")})),
                ..ev("done")
            };
            if is_error || subtype.starts_with("error") {
                let msg = text.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| if errors.is_empty() { subtype.to_string() } else { errors.join("; ") });
                e.kind = "error".into();
                e.error_kind = Some(
                    if is_auth_error(&msg) {
                        "auth"
                    } else if subtype.contains("budget") {
                        "budget"
                    } else {
                        "cli"
                    }
                    .into(),
                );
                e.text = Some(msg);
            } else {
                e.text = text;
            }
            vec![e]
        }
        // rate limits, partial messages, hooks, other system subtypes: not shown
        _ => Vec::new(),
    }
}

// ------------------------------------------------------------------------------------------------
// prompts and arguments
// ------------------------------------------------------------------------------------------------

/// Appended to Claude Code's system prompt for every run.
pub const SYSTEM_PROMPT: &str = "\
You are the performance agent inside the Hodr Profiler desktop app. You analyse NVIDIA GPU Trace data that \
is already imported into the app's store, through the hodr-profiler MCP tools (fast, read-only). You may also \
read the application's source repository (the working directory) with Read, Grep and Glob. You cannot run \
commands or change files.

Method (NVIDIA P3 triage): frame -> top passes by GPU time -> top limiter per pass (highest % of peak) -> \
stall breakdown (pass_breakdown, action_stalls) -> occupancy limiter (occupancy_limiter) -> fix candidates \
with a headroom range. Read triage_guide once if unsure. Work from the store; do not guess numbers.

Evidence rule: every claim cites tool output: trace id, frame range, pass key or action id, time range \
[t0_ns, t1_ns], metric name, value and unit. Never state a cause the data cannot distinguish: say what is \
unknown and which extra capture or data would decide it.

Headroom: only as a range [conservative, optimistic] % of the scope's GPU time. If a limiter accounts for a \
fraction f, t_new >= t*(1-f); the gain is also capped by the next limiter (a unit at u% of peak caps the \
saving at 100-u%).

Insights: record every finding with report_insight (1-4 per run, no duplicates). Copy evidence values from \
tool results. If report_insight rejects, use the actual values it returns (or drop the claim) and call it \
again.

Shader profiling captures: a tool result with timings_perturbed (trace_overview.capture) comes from a capture whose \
per-line SASS counters patch the shaders. Use it for stall reasons, executed instructions and active threads per warp \
per line (shader_hotspots, shader_lines), never for durations, frame times or timing comparisons.

Source: map pipelines, markers and shader files (from shaders / shader_hotspots) to the source repository \
(find the graphics API calls, pass names and shader files with Grep / Glob). Shaders built without debug info \
have no source in the trace: their hot lines are SPIR-V (source_kind intermediate). For those, call \
find_shader_source(shader_index) and cite its top candidate's repo-relative file:line (origin \"repo\"); say the \
mapping is by entry point, not line-exact, and never cite a SPIR-V line number as a source line. Shaders built \
with debug info name their source files: find_shader_source's debug_info_files maps them to repo files. Lines of a source embedded in the trace (e.g. a GLSL \
file of a sample) are cited as shader_hotspots names them (origin \"trace\"). report_insight checks every \
sourceRef and rejects files that are neither in the repo nor in the trace. If the shader or pass is not in \
this repository (e.g. a third-party sample), say so instead of guessing.

Answer in concise markdown (at most ~200 words): verdict first, then evidence and fix candidates. Times in \
us, metrics with units.";

/// Appended to the system prompt when no source repository is configured.
pub const NO_SOURCE_REPO_NOTE: &str = "\
No source repository is configured (the working directory is empty): work from the trace alone. Do not call \
find_shader_source and do not cite repository files; cite shader files and hot lines as the trace names them \
(origin \"trace\"), and mention once that setting the source repository in the app would allow mapping the \
findings to source.";

/// What the prompt of a run needs besides the request.
#[derive(Debug, Clone, Default)]
pub struct PromptContext {
    pub pass_label: Option<String>,
    /// Effective frame range.
    pub frames: Option<(u32, u32)>,
}

/// The user prompt of a run (sent on stdin).
pub fn build_prompt(req: &AgentRunRequest, ctx: &PromptContext) -> Result<String, String> {
    let t = req.trace_id;
    let frames = ctx.frames.map(|(a, b)| format!("frames {a}..={b}")).unwrap_or_else(|| "all frames".into());
    let extra = req.prompt.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(|p| format!("\n\nThe user adds: {p}")).unwrap_or_default();
    Ok(match req.mode {
        AgentMode::ExplainSelection => format!(
            "Explain what the user has selected in the Hodr Profiler (trace {t}). Call get_selection first, then gather \
             the evidence that explains what the selection shows and what it costs (pass_stats, pass_breakdown, \
             metric_in_range or query_range as fits). When its time_range is precise (a timeline drag or a double-clicked \
             span), analyse exactly [t0_ns, t1_ns) with the time-range tools; frame-range tools cover the frames \
             containing it. Report findings with report_insight.{extra}"
        ),
        AgentMode::WhySlow => {
            let pk = req.pass_key.ok_or("why_slow needs passKey")?;
            let label = ctx.pass_label.as_deref().map(|l| format!(" (\"{l}\")")).unwrap_or_default();
            format!(
                "Why is pass {pk}{label} slow in trace {t}, {frames}? Work through the P3 steps for this pass: \
                 pass_stats, pass_breakdown, occupancy_limiter, shaders / shader_hotspots, then the engine source. \
                 Name its limiter with evidence, give fix candidates with a headroom range, and record each finding \
                 with report_insight.{extra}"
            )
        }
        AgentMode::TriageFrame => format!(
            "Triage trace {t}, {frames}: frame_summary first, then the heaviest passes (up to 3) and any large \
             GPU-idle gap. For each, name the limiter with evidence and record it with report_insight.{extra}"
        ),
        AgentMode::Chat => {
            let p = req.prompt.as_deref().map(str::trim).filter(|p| !p.is_empty()).ok_or("chat needs a prompt")?;
            format!("{p}\n\n(Context: trace {t}, {frames}; the user's current selection is available from get_selection.)")
        }
    })
}

/// CLI options of a run.
#[derive(Debug, Clone, Default)]
pub struct CliOptions {
    pub mcp_config_file: PathBuf,
    pub system_prompt_file: PathBuf,
    pub model: Option<String>,
    pub max_budget_usd: Option<f64>,
    pub resume: Option<String>,
}

/// Arguments of `claude` for one run (the prompt goes to stdin).
pub fn claude_args(o: &CliOptions) -> Vec<String> {
    let mut allowed: Vec<String> = READ_ONLY_TOOLS.iter().map(|s| s.to_string()).collect();
    allowed.push(format!("{TOOL_PREFIX}*"));
    // read-only triage: none of the tools that start or stop work in the app (captures, imports, analyses, loads)
    let denied: Vec<String> = DENIED_TOOLS
        .iter()
        .map(|s| s.to_string())
        .chain(profile_mcp::APP_ACTION_TOOLS.iter().map(|t| format!("{TOOL_PREFIX}{t}")))
        .collect();
    let mut a: Vec<String> = vec![
        "-p".into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        // built-ins limited to the read-only set; no user/project settings, file tools confined to the cwd
        "--restricted".into(),
        "--tools".into(),
        READ_ONLY_TOOLS.join(","),
        "--allowedTools".into(),
        allowed.join(","),
        "--disallowedTools".into(),
        denied.join(","),
        // anything not pre-approved is denied, never prompted
        "--permission-mode".into(),
        "dontAsk".into(),
        "--permission-prompts".into(),
        "none".into(),
        "--strict-mcp-config".into(),
        "--mcp-config".into(),
        o.mcp_config_file.display().to_string(),
        "--append-system-prompt-file".into(),
        o.system_prompt_file.display().to_string(),
    ];
    if let Some(m) = o.model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        a.push("--model".into());
        a.push(m.to_string());
    }
    if let Some(b) = o.max_budget_usd.filter(|b| *b > 0.0) {
        a.push("--max-budget-usd".into());
        a.push(format!("{b:.2}"));
    }
    if let Some(s) = o.resume.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        a.push("--resume".into());
        a.push(s.to_string());
    }
    a
}

/// The app's `--mcp-config` JSON with the run id header added to the hodr-profiler server.
pub fn run_mcp_config(base: &Value, run_id: &str) -> Value {
    let mut v = base.clone();
    if let Some(srv) = v.pointer_mut(&format!("/mcpServers/{}", profile_mcp::SERVER_NAME)) {
        if !srv.get("headers").is_some_and(Value::is_object) {
            srv["headers"] = json!({});
        }
        srv["headers"][RUN_HEADER] = json!(run_id);
    }
    v
}

// ------------------------------------------------------------------------------------------------
// CLI discovery and status
// ------------------------------------------------------------------------------------------------

/// `claude` executable: the configured path, else `PATH`, else `~/.local/bin` (the native installer).
pub fn locate_claude(configured: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = configured.map(str::trim).filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let names: &[&str] = if cfg!(windows) { &["claude.exe", "claude.cmd"] } else { &["claude"] };
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for n in names {
                let c = dir.join(n);
                if c.is_file() {
                    return Some(c);
                }
            }
        }
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let c = PathBuf::from(home).join(".local").join("bin").join(names[0]);
    c.is_file().then_some(c)
}

fn command(exe: &Path) -> Command {
    let mut c = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// Run `exe args` to completion with a timeout; returns (exit ok, stdout, stderr).
fn run_capture(exe: &Path, args: &[&str], timeout: Duration) -> Result<(bool, String, String), String> {
    let mut child = command(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", exe.display()))?;
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let t_out = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = out.as_mut() {
            let _ = o.read_to_string(&mut s);
        }
        s
    });
    let t_err = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = err.as_mut() {
            let _ = o.read_to_string(&mut s);
        }
        s
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} {} did not finish within {} s", exe.display(), args.join(" "), timeout.as_secs()));
            }
            Err(e) => return Err(format!("waiting for {}: {e}", exe.display())),
        }
    };
    Ok((status.success(), t_out.join().unwrap_or_default(), t_err.join().unwrap_or_default()))
}

/// `claude --version` and `claude auth status` (JSON with `loggedIn`).
pub fn check_status(exe: Option<PathBuf>) -> AgentStatus {
    let Some(exe) = exe else {
        return AgentStatus { error: Some("Claude Code CLI not found: install it (claude.ai/code) or set its path in Settings.".into()), ..Default::default() };
    };
    let mut st = AgentStatus { cli_found: true, cli_path: Some(exe.display().to_string()), ..Default::default() };
    match run_capture(&exe, &["--version"], Duration::from_secs(20)) {
        Ok((_, out, _)) => st.version = out.lines().next().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()),
        Err(e) => {
            st.error = Some(e);
            return st;
        }
    }
    match run_capture(&exe, &["auth", "status"], Duration::from_secs(30)) {
        Ok((_, out, err)) => match serde_json::from_str::<Value>(out.trim()) {
            Ok(v) => {
                st.logged_in = v.get("loggedIn").and_then(Value::as_bool).unwrap_or(false);
                st.email = v.get("email").and_then(Value::as_str).map(str::to_string);
                st.auth_method = v.get("authMethod").and_then(Value::as_str).map(str::to_string);
            }
            Err(_) => st.error = Some(format!("unexpected `claude auth status` output: {}", truncate(&format!("{out}{err}"), 300))),
        },
        Err(e) => st.error = Some(e),
    }
    st
}

// ------------------------------------------------------------------------------------------------
// runner
// ------------------------------------------------------------------------------------------------

pub type AgentEmitter = Arc<dyn Fn(AgentEvent) + Send + Sync>;

/// Everything one run needs.
#[derive(Debug, Clone)]
pub struct RunSpec {
    pub trace_id: TraceId,
    /// `claude` executable (`None` = not found: the run ends with error kind "cli_not_found").
    pub exe: Option<PathBuf>,
    /// Working directory: the source repository (Settings `sourceRepo`). Empty = none configured: the
    /// run works from the trace alone, in an empty folder under the agent's work dir.
    pub cwd: PathBuf,
    /// The app's MCP config (`get_mcp_config`); the run id header is added per run.
    pub mcp_config: Value,
    pub prompt: String,
    pub model: Option<String>,
    pub max_budget_usd: Option<f64>,
    pub resume: Option<String>,
    /// What was asked (stored with the run, stamped on every event).
    pub meta: RunMeta,
}

/// What a run was asked, as the UI describes it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunMeta {
    pub mode: Option<AgentMode>,
    pub pass_key: Option<u32>,
    pub pass_label: Option<String>,
    /// The user's text (chat prompt / extra instructions).
    pub prompt: Option<String>,
    pub frames: Option<(u32, u32)>,
}

/// Persists run records (at the start, and once more at the end).
pub type RunJournal = Arc<dyn Fn(&AgentRunRecord) + Send + Sync>;

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

struct Run {
    trace_id: TraceId,
    mode: Option<String>,
    pass_key: Option<u32>,
    record: Mutex<AgentRunRecord>,
    seq: AtomicU64,
    cancelled: AtomicBool,
    child: Mutex<Option<Child>>,
    job: Mutex<Option<crate::winjob::KillJob>>,
}

struct Inner {
    emit: AgentEmitter,
    /// Per-run files (MCP config, system prompt, raw transcript).
    work_dir: PathBuf,
    runs: Mutex<HashMap<String, Arc<Run>>>,
    next: AtomicU64,
    journal: Mutex<Option<RunJournal>>,
}

/// Starts, tracks and cancels `claude` runs. Cheap to clone.
#[derive(Clone)]
pub struct AgentRunner {
    inner: Arc<Inner>,
}

impl AgentRunner {
    pub fn new(emit: AgentEmitter, work_dir: PathBuf) -> Self {
        Self { inner: Arc::new(Inner { emit, work_dir, runs: Mutex::new(HashMap::new()), next: AtomicU64::new(0), journal: Mutex::new(None) }) }
    }

    /// Where each run's record goes (the app: the store's `agent_runs`).
    pub fn set_journal(&self, j: Option<RunJournal>) {
        *lock(&self.inner.journal) = j;
    }

    /// Per-run files (`runs/<runId>.stream.jsonl` transcripts).
    pub fn work_dir(&self) -> &Path {
        &self.inner.work_dir
    }

    /// Raw transcript of a run.
    pub fn transcript_path(&self, run_id: &str) -> PathBuf {
        self.inner.work_dir.join("runs").join(format!("{run_id}.stream.jsonl"))
    }

    pub fn is_active(&self, run_id: &str) -> bool {
        lock(&self.inner.runs).contains_key(run_id)
    }

    fn journal(&self, r: &AgentRunRecord) {
        let j = lock(&self.inner.journal).clone();
        if let Some(j) = j {
            j(r);
        }
    }

    fn emit(&self, id: &str, run: &Run, mut e: AgentEvent) {
        e.run_id = id.to_string();
        e.seq = run.seq.fetch_add(1, Ordering::SeqCst);
        e.trace_id = Some(run.trace_id);
        e.mode = run.mode.clone();
        e.pass_key = run.pass_key;
        let finished = {
            let mut r = lock(&run.record);
            if let Some(s) = &e.session_id {
                r.session_id = Some(s.clone());
            }
            match e.kind.as_str() {
                "init" => r.model = e.text.clone().or(r.model.take()),
                "insight" => r.insights += 1,
                "done" | "error" => {
                    r.ended_at_ms = Some(now_ms());
                    r.cost_usd = e.cost_usd.or(r.cost_usd);
                    r.duration_ms = e.duration_ms.or(r.duration_ms);
                    r.num_turns = e.num_turns.or(r.num_turns);
                    r.status = match (e.kind.as_str(), e.error_kind.as_deref()) {
                        ("done", _) => "done",
                        (_, Some("cancelled")) => "cancelled",
                        _ => "error",
                    }
                    .into();
                    r.error_kind = e.error_kind.clone();
                    if r.duration_ms.is_none() {
                        r.duration_ms = Some((now_ms() - r.started_at_ms).max(0) as u64);
                    }
                }
                _ => {}
            }
            matches!(e.kind.as_str(), "done" | "error").then(|| r.clone())
        };
        (self.inner.emit)(e);
        if let Some(r) = finished {
            self.journal(&r);
        }
    }

    /// The run of `trace` that is still active, if any.
    pub fn active_run(&self, trace: TraceId) -> Option<String> {
        lock(&self.inner.runs).iter().find(|(_, r)| r.trace_id == trace).map(|(id, _)| id.clone())
    }

    /// Ids of the active runs.
    pub fn active_runs(&self) -> Vec<String> {
        lock(&self.inner.runs).keys().cloned().collect()
    }

    /// An insight stored by `report_insight` during run `run_id`: forwarded as an `insight` event.
    pub fn notify_insight(&self, run_id: Option<&str>, insight: &Insight) {
        let Some(id) = run_id else { return };
        let run = lock(&self.inner.runs).get(id).cloned();
        if let Some(run) = run {
            self.emit(id, &run, AgentEvent { insight: Some(insight.clone()), text: Some(insight.title.clone()), ..ev("insight") });
        }
    }

    /// Start a run; returns its id at once. One active run per trace.
    pub fn start(&self, spec: RunSpec) -> Result<String, String> {
        if let Some(r) = self.active_run(spec.trace_id) {
            return Err(format!("An agent run is already active on this trace ({r}); cancel it first."));
        }
        let n = self.inner.next.fetch_add(1, Ordering::SeqCst) + 1;
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let id = format!("run-{ms}-{n}");
        let m = &spec.meta;
        let record = AgentRunRecord {
            run_id: id.clone(),
            trace_id: spec.trace_id,
            mode: m.mode.map(|x| x.id().to_string()).unwrap_or_default(),
            prompt: m.prompt.clone().filter(|p| !p.trim().is_empty()),
            pass_key: m.pass_key,
            pass_label: m.pass_label.clone(),
            frame_start: m.frames.map(|f| f.0),
            frame_end: m.frames.map(|f| f.1),
            resumed_session: spec.resume.clone().filter(|s| !s.trim().is_empty()),
            model: spec.model.clone(),
            started_at_ms: ms as i64,
            status: "running".into(),
            ..Default::default()
        };
        self.journal(&record);
        let run = Arc::new(Run {
            trace_id: spec.trace_id,
            mode: m.mode.map(|x| x.id().to_string()),
            pass_key: m.pass_key,
            record: Mutex::new(record),
            seq: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            child: Mutex::new(None),
            job: Mutex::new(None),
        });
        lock(&self.inner.runs).insert(id.clone(), Arc::clone(&run));
        let me = self.clone();
        let rid = id.clone();
        let r = std::thread::Builder::new().name(format!("agent-{n}")).spawn(move || {
            me.drive(&rid, &run, spec);
            lock(&me.inner.runs).remove(&rid);
        });
        if let Err(e) = r {
            lock(&self.inner.runs).remove(&id);
            return Err(format!("cannot start the agent thread: {e}"));
        }
        Ok(id)
    }

    /// Cancel a run: kill its process tree; the run ends with an `error` event of kind "cancelled".
    /// Unknown ids are ignored (the run may have just ended). Returns whether a run was found.
    pub fn cancel(&self, run_id: &str) -> bool {
        let Some(run) = lock(&self.inner.runs).get(run_id).cloned() else { return false };
        run.cancelled.store(true, Ordering::SeqCst);
        if let Some(j) = lock(&run.job).as_ref() {
            j.terminate();
        }
        if let Some(c) = lock(&run.child).as_mut() {
            let _ = c.kill();
        }
        log::info!("agent: {run_id} cancel requested");
        true
    }

    /// Cancel every run (app exit).
    pub fn cancel_all(&self) {
        for id in self.active_runs() {
            self.cancel(&id);
        }
    }

    fn fail(&self, id: &str, run: &Run, kind: &str, text: String) {
        log::warn!("agent: {id} failed ({kind}): {text}");
        self.emit(id, run, AgentEvent { error_kind: Some(kind.into()), text: Some(text), is_error: Some(true), ..ev("error") });
    }

    fn drive(&self, id: &str, run: &Run, spec: RunSpec) {
        let t0 = Instant::now();
        let Some(exe) = spec.exe.clone() else {
            self.fail(id, run, "cli_not_found", "Claude Code CLI not found: install it (claude.ai/code) or set its path in Settings.".into());
            return;
        };
        let mut spec = spec;
        let has_repo = !spec.cwd.as_os_str().is_empty();
        if !has_repo {
            // no source repository: an empty working directory, so Read / Grep / Glob find nothing
            spec.cwd = self.inner.work_dir.join("no-source-repo");
            if let Err(e) = std::fs::create_dir_all(&spec.cwd) {
                self.fail(id, run, "spawn", format!("cannot create {}: {e}", spec.cwd.display()));
                return;
            }
        } else if !spec.cwd.is_dir() {
            self.fail(id, run, "spawn", format!("Source repository {} not found (Claude panel → settings → source repository).", spec.cwd.display()));
            return;
        }
        let dir = self.inner.work_dir.join("runs");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.fail(id, run, "spawn", format!("cannot create {}: {e}", dir.display()));
            return;
        }
        let mcp_file = dir.join(format!("{id}.mcp.json"));
        let sp_file = dir.join(if has_repo { "system-prompt.md" } else { "system-prompt-no-repo.md" });
        let transcript = dir.join(format!("{id}.stream.jsonl"));
        let files = (|| -> std::io::Result<()> {
            write_private(&mcp_file, serde_json::to_string_pretty(&run_mcp_config(&spec.mcp_config, id)).unwrap_or_default().as_bytes())?;
            std::fs::write(&sp_file, if has_repo { SYSTEM_PROMPT.to_string() } else { format!("{SYSTEM_PROMPT}\n\n{NO_SOURCE_REPO_NOTE}") })?;
            Ok(())
        })();
        if let Err(e) = files {
            self.fail(id, run, "spawn", format!("cannot write the run files in {}: {e}", dir.display()));
            let _ = std::fs::remove_file(&mcp_file);
            return;
        }
        let args = claude_args(&CliOptions {
            mcp_config_file: mcp_file.clone(),
            system_prompt_file: sp_file,
            model: spec.model.clone(),
            max_budget_usd: spec.max_budget_usd,
            resume: spec.resume.clone(),
        });
        log::info!("agent: {id} trace {} in {}: {} {}", spec.trace_id, spec.cwd.display(), exe.display(), args.join(" "));
        let result = self.run_child(id, run, &exe, &args, &spec, &transcript);
        let _ = std::fs::remove_file(&mcp_file);
        if let Err((kind, msg)) = result {
            self.fail(id, run, &kind, msg);
        }
        log::info!("agent: {id} ended after {:.1} s", t0.elapsed().as_secs_f64());
    }

    fn run_child(&self, id: &str, run: &Run, exe: &Path, args: &[String], spec: &RunSpec, transcript: &Path) -> Result<(), (String, String)> {
        let mut child = command(exe)
            .args(args)
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    ("cli_not_found".to_string(), format!("Claude Code CLI not found at {}", exe.display()))
                } else {
                    ("spawn".to_string(), format!("cannot start {}: {e}", exe.display()))
                }
            })?;
        let job = crate::winjob::KillJob::new();
        if let Some(j) = &job {
            j.assign(&child);
        }
        *lock(&run.job) = job;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        *lock(&run.child) = Some(child);
        if run.cancelled.load(Ordering::SeqCst) {
            if let Some(c) = lock(&run.child).as_mut() {
                let _ = c.kill();
            }
        }
        // prompt on stdin, then EOF
        if let Some(mut w) = stdin {
            let p = spec.prompt.clone();
            std::thread::spawn(move || {
                let _ = w.write_all(p.as_bytes());
            });
        }
        let tail: Arc<Mutex<Vec<String>>> = Arc::default();
        let t_err = stderr.map(|e| {
            let tail = Arc::clone(&tail);
            std::thread::spawn(move || {
                for line in BufReader::new(e).lines().map_while(Result::ok) {
                    let mut t = lock(&tail);
                    t.push(line);
                    if t.len() > STDERR_TAIL {
                        t.remove(0);
                    }
                }
            })
        });
        let mut log_file = std::fs::File::create(transcript).ok();
        let mut terminal = false;
        if let Some(out) = stdout {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                if let Some(f) = log_file.as_mut() {
                    let _ = writeln!(f, "{line}");
                }
                for e in parse_stream_line(&line) {
                    if run.cancelled.load(Ordering::SeqCst) {
                        break;
                    }
                    terminal |= e.kind == "done" || e.kind == "error";
                    self.emit(id, run, e);
                }
            }
        }
        let status = lock(&run.child).as_mut().and_then(|c| c.wait().ok());
        if let Some(t) = t_err {
            let _ = t.join();
        }
        *lock(&run.job) = None;
        if run.cancelled.load(Ordering::SeqCst) {
            if !terminal {
                return Err(("cancelled".into(), "Cancelled.".into()));
            }
            return Ok(());
        }
        if !terminal {
            let err = lock(&tail).join("\n");
            let kind = if is_auth_error(&err) { "auth" } else { "cli" };
            let code = status.and_then(|s| s.code()).map_or_else(|| "?".to_string(), |c| c.to_string());
            return Err((kind.into(), format!("claude exited (code {code}) without a result. {}", truncate(err.trim(), 1500))));
        }
        Ok(())
    }
}

/// Write a file only the current user can read where the platform allows it (the MCP config carries
/// the bearer token). On Windows the app data dir is already private to the user.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        f.write_all(bytes)
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
    }
}

/// Events of a stored run from its raw `stream-json` transcript: the same mapping as the live run, plus
/// an `insight` event after each accepted `report_insight` (from its full result) and, when the
/// transcript has no terminal event (cancelled before the CLI reported, app closed), one from the record.
pub fn transcript_events(text: &str, rec: &AgentRunRecord) -> Vec<AgentEvent> {
    let mut out: Vec<AgentEvent> = Vec::new();
    let mut report_ids: Vec<String> = Vec::new();
    for line in text.lines() {
        for e in parse_stream_line(line) {
            if e.kind == "tool_use" && e.tool_name.as_deref() == Some("report_insight") {
                if let Some(id) = &e.tool_use_id {
                    report_ids.push(id.clone());
                }
            }
            let accepted = e.kind == "tool_result" && e.is_error != Some(true) && e.tool_use_id.as_ref().is_some_and(|id| report_ids.contains(id));
            let tid = e.tool_use_id.clone();
            out.push(e);
            if accepted {
                if let Some(ins) = stored_insight(line, tid.as_deref().unwrap_or("")) {
                    out.push(AgentEvent { text: Some(ins.title.clone()), insight: Some(ins), ..ev("insight") });
                }
            }
        }
    }
    if !out.iter().any(|e| e.kind == "done" || e.kind == "error") && rec.status != "running" {
        let (kind, text) = match rec.status.as_str() {
            "cancelled" => ("cancelled", "Cancelled."),
            "interrupted" => ("cli", "The run did not finish (the app closed while it ran)."),
            "done" => ("cli", "The transcript ends without the final result."),
            _ => ("cli", "The run failed."),
        };
        out.push(AgentEvent {
            error_kind: Some(rec.error_kind.clone().unwrap_or_else(|| kind.to_string())),
            text: Some(text.into()),
            is_error: Some(true),
            cost_usd: rec.cost_usd,
            duration_ms: rec.duration_ms,
            ..ev("error")
        });
    }
    for (i, e) in out.iter_mut().enumerate() {
        e.run_id = rec.run_id.clone();
        e.seq = i as u64;
        e.trace_id = Some(rec.trace_id);
        e.mode = (!rec.mode.is_empty()).then(|| rec.mode.clone());
        e.pass_key = rec.pass_key;
    }
    out
}

/// The insight a `report_insight` result line stored (`{"accepted":true,"stored":true,"id":…,"insight":{…}}`).
fn stored_insight(line: &str, tool_use_id: &str) -> Option<Insight> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    let blocks = v.pointer("/message/content")?.as_array()?;
    let b = blocks.iter().find(|b| b.get("tool_use_id").and_then(Value::as_str) == Some(tool_use_id))?;
    let r: Value = serde_json::from_str(&result_text(b.get("content").unwrap_or(&Value::Null))).ok()?;
    if r.get("stored").and_then(Value::as_bool) == Some(false) || r.get("accepted").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let mut ins: Insight = serde_json::from_value(r.get("insight")?.clone()).ok()?;
    if let Some(id) = r.get("id").and_then(Value::as_i64) {
        ins.id = id;
    }
    Some(ins)
}

/// Spawn `claude auth login --claudeai` in a console window of its own (it opens the browser and may
/// ask for input). The UI polls `agent_status` until `loggedIn`.
pub fn spawn_login(exe: &Path) -> Result<Child, String> {
    let mut c = Command::new(exe);
    c.args(["auth", "login", "--claudeai"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        c.creation_flags(CREATE_NEW_CONSOLE);
    }
    c.spawn().map_err(|e| format!("cannot start `claude auth login`: {e}"))
}

// ------------------------------------------------------------------------------------------------
// app glue: state, run start, insight sink, auto-triage, commands
// ------------------------------------------------------------------------------------------------

/// Tauri state of the agent.
pub struct AgentState {
    pub runner: AgentRunner,
    login: Mutex<Option<Child>>,
}

impl AgentState {
    pub fn new(runner: AgentRunner) -> Self {
        Self { runner, login: Mutex::new(None) }
    }

    fn login_in_progress(&self) -> bool {
        let mut l = lock(&self.login);
        match l.as_mut().map(|c| c.try_wait()) {
            Some(Ok(None)) => true,
            Some(_) => {
                *l = None;
                false
            }
            None => false,
        }
    }
}

/// Build the run spec of a request from the app's settings, store and selection, and start it.
pub fn start_run(
    backend: &crate::backend::Backend,
    runner: &AgentRunner,
    mcp_config: Option<Value>,
    selection: Option<profile_mcp::Selection>,
    req: AgentRunRequest,
) -> Result<String, String> {
    let settings = backend.settings();
    let mcp_config = mcp_config.ok_or("The MCP server is not running (enable it in Settings and restart the app).")?;
    // the run's frame range: the request's, else the selection's (same trace), else every frame
    let sel = selection.filter(|s| s.trace_id == Some(req.trace_id));
    let detail = backend.trace_detail(req.trace_id)?;
    let last = detail.frames.last().map(|f| f.index);
    let frames = match (req.frame_start.or(sel.as_ref().and_then(|s| s.frame_start)), req.frame_end.or(sel.as_ref().and_then(|s| s.frame_end))) {
        (None, None) => last.map(|l| (0, l)),
        (a, b) => Some((a.unwrap_or(0), b.or(last).unwrap_or(0))),
    };
    let pass_label = req.pass_key.and_then(|k| detail.passes.iter().find(|p| p.key == k).map(|p| p.label.clone()));
    if req.mode == AgentMode::WhySlow && req.pass_key.is_some() && pass_label.is_none() {
        return Err(format!("No pass {} in trace {}.", req.pass_key.unwrap_or(0), req.trace_id));
    }
    let prompt = build_prompt(&req, &PromptContext { pass_label: pass_label.clone(), frames })?;
    let meta = RunMeta { mode: Some(req.mode), pass_key: req.pass_key, pass_label, prompt: req.prompt.clone(), frames };
    runner.start(RunSpec {
        trace_id: req.trace_id,
        exe: locate_claude(settings.claude_path.as_deref()),
        cwd: PathBuf::from(&settings.source_repo),
        mcp_config,
        prompt,
        model: settings.agent_model.clone(),
        max_budget_usd: Some(settings.agent_max_budget_usd),
        resume: req.session_id.clone(),
        meta,
    })
}

/// The MCP server's `report_insight` sink: store, then tell the runner (→ `insight` event) and the UI
/// (`insights-changed` {traceId}).
pub fn insight_sink(backend: &Arc<crate::backend::Backend>, runner: &AgentRunner, app: tauri::AppHandle) -> profile_mcp::InsightSink {
    use tauri::Emitter as _;
    let b = Arc::clone(backend);
    let r = runner.clone();
    Arc::new(move |ins: &Insight| {
        let mut i = ins.clone();
        if i.created_at_ms == 0 {
            i.created_at_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
        }
        let id = b.insert_insight(&i)?;
        i.id = id;
        log::info!("agent: insight {id} stored for trace {} (run {:?}): {}", i.scope.trace_id, i.run_id, i.title);
        r.notify_insight(i.run_id.as_deref(), &i);
        if let Err(e) = app.emit("insights-changed", json!({"traceId": i.scope.trace_id})) {
            log::warn!("emit insights-changed: {e}");
        }
        Ok(id)
    })
}

/// When `autoTriage` is on, run `triage_frame` after every completed analysis.
pub fn install_auto_triage(
    backend: &Arc<crate::backend::Backend>,
    runner: &AgentRunner,
    mcp_config: Option<Value>,
    selection: profile_mcp::SelectionHandle,
) {
    let weak = Arc::downgrade(backend);
    let r = runner.clone();
    backend.set_on_analyzed(Some(Arc::new(move |trace| {
        let Some(b) = weak.upgrade() else { return };
        if !b.settings().auto_triage {
            return;
        }
        let req = AgentRunRequest {
            trace_id: trace,
            mode: AgentMode::TriageFrame,
            prompt: None,
            pass_key: None,
            session_id: None,
            frame_start: None,
            frame_end: None,
        };
        match start_run(&b, &r, mcp_config.clone(), selection.get().map(|s| s.0), req) {
            Ok(id) => log::info!("agent: auto-triage of trace {trace} started ({id})"),
            Err(e) => log::warn!("agent: auto-triage of trace {trace} not started: {e}"),
        }
    })));
}

type B<'a> = tauri::State<'a, Arc<crate::backend::Backend>>;
type A<'a> = tauri::State<'a, AgentState>;

#[tauri::command]
pub async fn agent_status(b: B<'_>, a: A<'_>) -> Result<AgentStatus, String> {
    let path = b.settings().claude_path;
    let mut st = tauri::async_runtime::spawn_blocking(move || check_status(locate_claude(path.as_deref())))
        .await
        .map_err(|e| format!("agent_status: {e}"))?;
    st.login_in_progress = a.login_in_progress();
    Ok(st)
}

/// Start `claude auth login` (opens the browser); poll `agent_status` until `loggedIn`.
#[tauri::command]
pub async fn agent_login(b: B<'_>, a: A<'_>) -> Result<(), String> {
    if a.login_in_progress() {
        return Ok(());
    }
    let exe = locate_claude(b.settings().claude_path.as_deref()).ok_or("Claude Code CLI not found.")?;
    let child = spawn_login(&exe)?;
    log::info!("agent: claude auth login started (pid {})", child.id());
    *lock(&a.login) = Some(child);
    Ok(())
}

/// Start a run; returns its id. Progress arrives as `agent-event`s.
#[tauri::command]
pub async fn agent_run(b: B<'_>, a: A<'_>, m: tauri::State<'_, crate::mcp::McpState>, request: AgentRunRequest) -> Result<String, String> {
    let b = Arc::clone(&b);
    let runner = a.runner.clone();
    let cfg = m.config();
    let sel = m.selection().get().map(|s| s.0);
    tauri::async_runtime::spawn_blocking(move || start_run(&b, &runner, cfg, sel, request)).await.map_err(|e| format!("agent_run: {e}"))?
}

#[tauri::command]
pub async fn agent_cancel(a: A<'_>, run_id: String) -> Result<(), String> {
    a.runner.cancel(&run_id);
    Ok(())
}

#[tauri::command]
pub async fn list_insights(b: B<'_>, trace_id: TraceId) -> Result<Vec<Insight>, String> {
    let b = Arc::clone(&b);
    tauri::async_runtime::spawn_blocking(move || b.insights(trace_id)).await.map_err(|e| format!("list_insights: {e}"))?
}

/// Delete an insight, then `insights-changed` {traceId}.
#[tauri::command]
pub async fn delete_insight(app: tauri::AppHandle, b: B<'_>, id: i64) -> Result<(), String> {
    use tauri::Emitter as _;
    let b = Arc::clone(&b);
    let trace = tauri::async_runtime::spawn_blocking(move || -> Result<Option<TraceId>, String> {
        let trace = b.insight(id)?.map(|i| i.scope.trace_id);
        Ok(if b.delete_insight(id)? { trace } else { None })
    })
    .await
    .map_err(|e| format!("delete_insight: {e}"))??;
    let Some(trace) = trace else { return Err(format!("No insight {id}.")) };
    if let Err(e) = app.emit("insights-changed", json!({"traceId": trace})) {
        log::warn!("emit insights-changed: {e}");
    }
    Ok(())
}

/// Runs of a trace, newest first. A run still "running" in the store but not active here was cut off
/// (the app stopped): reported as "interrupted".
#[tauri::command]
pub async fn list_agent_runs(b: B<'_>, a: A<'_>, trace_id: TraceId) -> Result<Vec<AgentRunRecord>, String> {
    let b = Arc::clone(&b);
    let runner = a.runner.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut v = b.agent_runs(trace_id)?;
        for r in v.iter_mut().filter(|r| r.status == "running" && !runner.is_active(&r.run_id)) {
            r.status = "interrupted".into();
        }
        Ok(v)
    })
    .await
    .map_err(|e| format!("list_agent_runs: {e}"))?
}

/// The events of a past run, re-parsed from its raw transcript (same shape as the live `agent-event`s).
#[tauri::command]
pub async fn get_agent_run_events(b: B<'_>, a: A<'_>, run_id: String) -> Result<Vec<AgentEvent>, String> {
    let b = Arc::clone(&b);
    let runner = a.runner.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut rec = b.agent_run(&run_id)?.ok_or_else(|| format!("No agent run {run_id}."))?;
        if rec.status == "running" && !runner.is_active(&rec.run_id) {
            rec.status = "interrupted".into();
        }
        let text = std::fs::read_to_string(runner.transcript_path(&run_id)).unwrap_or_default();
        Ok(transcript_events(&text, &rec))
    })
    .await
    .map_err(|e| format!("get_agent_run_events: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_are_read_only() {
        let a = claude_args(&CliOptions {
            mcp_config_file: "m.json".into(),
            system_prompt_file: "s.md".into(),
            model: Some("sonnet".into()),
            max_budget_usd: Some(1.0),
            resume: Some("abc".into()),
        });
        let s = a.join(" ");
        assert!(!s.contains("dangerously") && !s.contains("bypassPermissions") && !s.contains("acceptEdits"));
        for want in ["--restricted", "--strict-mcp-config", "--permission-mode dontAsk", "--permission-prompts none", "--tools Read,Grep,Glob"] {
            assert!(s.contains(want), "{want}: {s}");
        }
        let i = a.iter().position(|x| x == "--allowedTools").unwrap();
        assert_eq!(a[i + 1], "Read,Grep,Glob,mcp__hodr-profiler__*");
        let d = a.iter().position(|x| x == "--disallowedTools").unwrap();
        assert!(a[d + 1].contains("Bash") && a[d + 1].contains("Edit") && a[d + 1].contains("WebFetch"));
        for t in ["collect_trace", "import_trace", "analyze_trace", "load_metrics", "cancel_job"] {
            assert!(a[d + 1].split(',').any(|x| x == format!("mcp__hodr-profiler__{t}")), "{t} must be denied: {}", a[d + 1]);
        }
        assert!(s.contains("--resume abc") && s.contains("--max-budget-usd 1.00") && s.contains("--model sonnet"));
        assert!(!claude_args(&CliOptions::default()).iter().any(|x| x == "--resume" || x == "--model"));
    }

    #[test]
    fn mcp_config_gets_the_run_header() {
        let base = profile_mcp::mcp_config_http("http://127.0.0.1:1/mcp", "tok");
        let v = run_mcp_config(&base, "run-1");
        let h = &v["mcpServers"]["hodr-profiler"]["headers"];
        assert_eq!(h["Authorization"], "Bearer tok");
        assert_eq!(h[RUN_HEADER], "run-1");
        assert!(RUN_HEADER.eq_ignore_ascii_case(profile_mcp::RUN_HEADER));
    }

    #[test]
    fn prompts() {
        let req = |mode, pass_key, prompt: Option<&str>| AgentRunRequest {
            trace_id: 3,
            mode,
            prompt: prompt.map(str::to_string),
            pass_key,
            session_id: None,
            frame_start: None,
            frame_end: None,
        };
        let ctx = PromptContext { pass_label: Some("LockColor".into()), frames: Some((0, 2)) };
        let p = build_prompt(&req(AgentMode::WhySlow, Some(2), None), &ctx).unwrap();
        assert!(p.contains("pass 2 (\"LockColor\")") && p.contains("trace 3") && p.contains("frames 0..=2") && p.contains("report_insight"));
        assert!(build_prompt(&req(AgentMode::WhySlow, None, None), &ctx).is_err());
        assert!(build_prompt(&req(AgentMode::Chat, None, None), &ctx).is_err());
        assert!(build_prompt(&req(AgentMode::Chat, None, Some("why is frame 2 slow?")), &ctx).unwrap().starts_with("why is frame 2 slow?"));
        assert!(build_prompt(&req(AgentMode::ExplainSelection, None, Some("short please")), &ctx).unwrap().contains("get_selection"));
        assert!(build_prompt(&req(AgentMode::TriageFrame, None, None), &ctx).unwrap().contains("frame_summary"));
        let r: AgentRunRequest = serde_json::from_value(json!({"traceId": 1, "mode": "why_slow", "passKey": 4, "sessionId": "s"})).unwrap();
        assert_eq!((r.mode, r.pass_key, r.session_id.as_deref()), (AgentMode::WhySlow, Some(4), Some("s")));
    }

    #[test]
    fn parses_stream_events() {
        assert!(parse_stream_line("").is_empty());
        assert!(parse_stream_line(r#"{"type":"rate_limit_event","rate_limit_info":{}}"#).is_empty());
        assert!(parse_stream_line(r#"{"type":"system","subtype":"commands_changed"}"#).is_empty());
        assert!(parse_stream_line(r#"{"type":"brand_new_event","x":1}"#).is_empty());
        let t = parse_stream_line("Error: something odd");
        assert_eq!((t[0].kind.as_str(), t[0].text.as_deref()), ("text", Some("Error: something odd")));
        let init = parse_stream_line(r#"{"type":"system","subtype":"init","session_id":"s1","model":"m","tools":["Read","mcp__hodr-profiler__pass_stats"],"mcp_servers":[{"name":"hodr-profiler","status":"connected"}]}"#);
        assert_eq!((init[0].kind.as_str(), init[0].session_id.as_deref()), ("init", Some("s1")));
        assert_eq!(init[0].detail.as_ref().unwrap()["tools"][1], "pass_stats");
        assert_eq!(init[0].detail.as_ref().unwrap()["mcpServers"][0]["status"], "connected");
        let a = parse_stream_line(
            r#"{"type":"assistant","session_id":"s1","message":{"content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"Looking."},{"type":"tool_use","id":"t1","name":"mcp__hodr-profiler__pass_breakdown","input":{"pass_key":2}}]}}"#,
        );
        let kinds: Vec<&str> = a.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, ["thinking", "text", "tool_use"]);
        assert_eq!((a[2].tool_name.as_deref(), a[2].tool_use_id.as_deref()), (Some("pass_breakdown"), Some("t1")));
        assert_eq!(a[2].tool_input.as_ref().unwrap()["pass_key"], 2);
        let r = parse_stream_line(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"{\"x\":1}"}],"is_error":false}]}}"#,
        );
        assert_eq!((r[0].kind.as_str(), r[0].result_preview.as_deref(), r[0].is_error), ("tool_result", Some("{\"x\":1}"), Some(false)));
        let d = parse_stream_line(r#"{"type":"result","subtype":"success","is_error":false,"result":"Done.","total_cost_usd":0.25,"duration_ms":30000,"num_turns":9,"session_id":"s1"}"#);
        assert_eq!((d[0].kind.as_str(), d[0].cost_usd, d[0].duration_ms, d[0].num_turns), ("done", Some(0.25), Some(30000), Some(9)));
        let e = parse_stream_line(r#"{"type":"result","subtype":"success","is_error":true,"result":"Not logged in · Please run /login","session_id":"s1"}"#);
        assert_eq!((e[0].kind.as_str(), e[0].error_kind.as_deref()), ("error", Some("auth")));
        let b = parse_stream_line(r#"{"type":"result","subtype":"error_max_budget_usd","is_error":true,"errors":["budget reached"]}"#);
        assert_eq!((b[0].error_kind.as_deref(), b[0].text.as_deref()), (Some("budget"), Some("budget reached")));
        // long tool inputs are cut
        let long = "x".repeat(5000);
        let l = parse_stream_line(&format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t","name":"Grep","input":{{"pattern":"{long}"}}}}]}}}}"#));
        assert!(l[0].tool_input.as_ref().unwrap()["pattern"].as_str().unwrap().chars().count() <= PREVIEW_CHARS + 1);
    }

    /// A real run of `claude -p --output-format stream-json --verbose` (recorded by the agent_live
    /// example): every line parses, with an init, tool uses paired with results and one terminal event.
    #[test]
    fn parses_a_recorded_run() {
        let text = include_str!("../../fixtures/agent/why_slow_oit.stream.jsonl");
        let events: Vec<AgentEvent> = text.lines().flat_map(parse_stream_line).collect();
        assert_eq!(events.first().map(|e| e.kind.as_str()), Some("init"));
        assert_eq!(events.iter().filter(|e| e.kind == "done" || e.kind == "error").count(), 1);
        assert_eq!(events.last().map(|e| e.kind.as_str()), Some("done"));
        let uses: Vec<&AgentEvent> = events.iter().filter(|e| e.kind == "tool_use").collect();
        assert!(uses.len() >= 3);
        for u in &uses {
            let id = u.tool_use_id.as_deref().unwrap();
            assert!(events.iter().any(|e| e.kind == "tool_result" && e.tool_use_id.as_deref() == Some(id)), "no result for {id}");
        }
        assert!(uses.iter().any(|u| u.tool_name.as_deref() == Some("report_insight")));
        // the recorded run had one report_insight rejected by the evidence check (then retried)
        assert!(events.iter().any(|e| e.kind == "tool_result"
            && e.is_error == Some(true)
            && e.result_preview.as_deref().is_some_and(|t| t.contains("evidence_rejected"))));
        assert!(!events.iter().any(|e| e.kind == "text" && e.text.as_deref().is_some_and(|t| t.starts_with('{'))), "raw JSON leaked as text");
        let done = events.last().unwrap();
        assert!(done.cost_usd.unwrap() > 0.0 && done.session_id.is_some());
    }

    /// A stored run's transcript re-parsed (`get_agent_run_events`): run metadata on every event, an
    /// `insight` event after each accepted report_insight, a terminal event from the record when cut.
    #[test]
    fn transcript_events_of_a_recorded_run() {
        let text = include_str!("../../fixtures/agent/why_slow_oit.stream.jsonl");
        let rec = AgentRunRecord {
            run_id: "run-9".into(),
            trace_id: 4,
            mode: "why_slow".into(),
            pass_key: Some(2),
            started_at_ms: 1,
            status: "done".into(),
            ..Default::default()
        };
        let ev = transcript_events(text, &rec);
        assert!(ev.iter().enumerate().all(|(i, e)| e.seq == i as u64 && e.run_id == "run-9" && e.trace_id == Some(4) && e.mode.as_deref() == Some("why_slow") && e.pass_key == Some(2)));
        let ins: Vec<&AgentEvent> = ev.iter().filter(|e| e.kind == "insight").collect();
        assert_eq!(ins.len(), 2, "the recorded run stored two insights");
        assert!(ins.iter().all(|e| e.insight.as_ref().is_some_and(|i| i.id > 0 && !i.title.is_empty() && i.scope.pass_key == Some(2))));
        for (k, _) in ev.iter().enumerate().filter(|(_, e)| e.kind == "insight") {
            let prev = &ev[k - 1];
            assert!(prev.kind == "tool_result" && prev.is_error == Some(false), "insight follows its accepted result");
        }
        assert_eq!(ev.last().unwrap().kind, "done");
        // a transcript cut short (cancelled before the CLI's result): the record supplies the end
        let cut: String = text.lines().take(4).map(|l| format!("{l}\n")).collect();
        let e2 = transcript_events(&cut, &AgentRunRecord { status: "cancelled".into(), error_kind: Some("cancelled".into()), ..rec.clone() });
        assert_eq!((e2.last().unwrap().kind.as_str(), e2.last().unwrap().error_kind.as_deref()), ("error", Some("cancelled")));
        assert!(transcript_events("", &AgentRunRecord { status: "running".into(), ..rec }).is_empty());
    }
}
