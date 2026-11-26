//! Agent runner against a fake `claude`: this test binary re-runs itself as the CLI when `FAKE_CLAUDE`
//! is set (harness = false, so libtest does not parse the CLI's arguments). Scenarios: "ok" (canned
//! stream-json), "slow" (init, then hangs: cancel), "auth" (not-logged-in result), "crash" (stderr + exit
//! without a result), "logged_out" (auth status).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hodr_profiler_lib::agent::{self, AgentEvent, AgentRunner, RunSpec};
use serde_json::{Value, json};

const OK_STREAM: &[&str] = &[
    r#"{"type":"system","subtype":"init","cwd":"x","session_id":"sess-1","tools":["Glob","Grep","Read","mcp__hodr-profiler__pass_stats"],"mcp_servers":[{"name":"hodr-profiler","status":"connected"}],"model":"fake-model","permissionMode":"dontAsk"}"#,
    r#"{"type":"system","subtype":"commands_changed","commands":[]}"#,
    r#"{"type":"assistant","session_id":"sess-1","message":{"content":[{"type":"thinking","thinking":"Plan: pass_stats first."},{"type":"text","text":"Checking the pass."},{"type":"tool_use","id":"tu1","name":"mcp__hodr-profiler__pass_stats","input":{"pass_key":2}}]}}"#,
    r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#,
    r#"{"type":"user","session_id":"sess-1","message":{"content":[{"type":"tool_result","tool_use_id":"tu1","content":[{"type":"text","text":"{\"gpu_time\":{\"median_us\":423.7}}"}],"is_error":false}]}}"#,
    r#"{"type":"something_new","payload":1}"#,
    r#"{"type":"assistant","session_id":"sess-1","message":{"content":[{"type":"text","text":"LockColor is latency bound."}]}}"#,
    r#"{"type":"result","subtype":"success","is_error":false,"result":"LockColor is latency bound.","total_cost_usd":0.123,"duration_ms":4567,"num_turns":3,"session_id":"sess-1"}"#,
];

// ------------------------------------------------------------------------------------------------
// the fake CLI
// ------------------------------------------------------------------------------------------------

fn fake(scenario: &str) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version") {
        println!("9.9.9 (Claude Code)");
        return 0;
    }
    if args.first().map(String::as_str) == Some("auth") && args.get(1).map(String::as_str) == Some("status") {
        let logged = scenario != "logged_out";
        println!("{}", json!({"loggedIn": logged, "authMethod": if logged { json!("claude.ai") } else { json!("none") }, "email": if logged { json!("dev@example.com") } else { Value::Null }}));
        return 0;
    }
    let mut prompt = String::new();
    let _ = std::io::stdin().read_to_string(&mut prompt);
    // what the runner passed, for the test to check
    if let Ok(echo) = std::env::var("FAKE_CLAUDE_ECHO") {
        let cfg = args
            .iter()
            .position(|a| a == "--mcp-config")
            .and_then(|i| args.get(i + 1))
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str::<Value>(&t).ok());
        let cwd = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default();
        let _ = std::fs::write(&echo, json!({"args": args, "prompt": prompt, "mcp_config": cfg, "cwd": cwd}).to_string());
    }
    let out = std::io::stdout();
    let mut out = out.lock();
    match scenario {
        "ok" => {
            for l in OK_STREAM {
                let _ = writeln!(out, "{l}");
                let _ = out.flush();
                std::thread::sleep(Duration::from_millis(5));
            }
            0
        }
        "slow" => {
            let _ = writeln!(out, "{}", OK_STREAM[0]);
            let _ = out.flush();
            std::thread::sleep(Duration::from_secs(60));
            0
        }
        "auth" => {
            let _ = writeln!(
                out,
                r#"{{"type":"result","subtype":"success","is_error":true,"result":"Not logged in · Please run /login","total_cost_usd":0,"duration_ms":10,"session_id":"s"}}"#
            );
            1
        }
        "crash" => {
            eprintln!("boom: something broke");
            3
        }
        _ => 2,
    }
}

// ------------------------------------------------------------------------------------------------
// tests
// ------------------------------------------------------------------------------------------------

struct Rig {
    runner: AgentRunner,
    rx: mpsc::Receiver<AgentEvent>,
    dir: PathBuf,
}

fn rig(name: &str) -> Rig {
    let dir = std::env::temp_dir().join(format!("hodr-profiler-agent-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let runner = AgentRunner::new(Arc::new(move |e| {
        let _ = tx.lock().unwrap().send(e);
    }), dir.join("work"));
    Rig { runner, rx, dir }
}

fn spec(dir: &Path, trace: i64) -> RunSpec {
    RunSpec {
        trace_id: trace,
        exe: Some(std::env::current_exe().unwrap()),
        cwd: dir.to_path_buf(),
        mcp_config: profile_mcp::mcp_config_http("http://127.0.0.1:9/mcp", "tok"),
        prompt: "Why is pass 2 slow?".into(),
        model: Some("fake-model".into()),
        max_budget_usd: Some(0.5),
        resume: None,
        meta: Default::default(),
    }
}

fn set_scenario(s: &str, echo: Option<&Path>) {
    // SAFETY: this harness runs its tests on one thread, before spawning the children that read it.
    unsafe {
        std::env::set_var("FAKE_CLAUDE", s);
        match echo {
            Some(p) => std::env::set_var("FAKE_CLAUDE_ECHO", p),
            None => std::env::remove_var("FAKE_CLAUDE_ECHO"),
        }
    }
}

/// Events of one run until its terminal event.
fn collect(rx: &mpsc::Receiver<AgentEvent>, timeout: Duration) -> Vec<AgentEvent> {
    let deadline = Instant::now() + timeout;
    let mut v = Vec::new();
    while let Ok(e) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        let end = e.kind == "done" || e.kind == "error";
        v.push(e);
        if end {
            break;
        }
    }
    v
}

fn wait_idle(r: &AgentRunner) {
    let t = Instant::now();
    while !r.active_runs().is_empty() && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(r.active_runs().is_empty(), "run still active");
}

fn event_mapping() {
    let r = rig("ok");
    let echo = r.dir.join("echo.json");
    set_scenario("ok", Some(&echo));
    // the journal sees the run at the start and once more at the end
    let journal: Arc<Mutex<Vec<model::AgentRunRecord>>> = Arc::default();
    let j2 = Arc::clone(&journal);
    r.runner.set_journal(Some(Arc::new(move |rec: &model::AgentRunRecord| j2.lock().unwrap().push(rec.clone()))));
    let mut sp = spec(&r.dir, 1);
    sp.meta = agent::RunMeta { mode: Some(agent::AgentMode::WhySlow), pass_key: Some(2), pass_label: Some("LockColor".into()), prompt: None, frames: Some((0, 2)) };
    let id = r.runner.start(sp).unwrap();
    let ev = collect(&r.rx, Duration::from_secs(20));
    // every event names its trace, mode and pass
    assert!(ev.iter().all(|e| e.trace_id == Some(1) && e.mode.as_deref() == Some("why_slow") && e.pass_key == Some(2)), "{ev:#?}");
    let kinds: Vec<&str> = ev.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["init", "thinking", "text", "tool_use", "tool_result", "text", "done"], "{ev:#?}");
    assert!(ev.iter().all(|e| e.run_id == id));
    assert!(ev.iter().enumerate().all(|(i, e)| e.seq == i as u64));
    assert_eq!(ev[0].session_id.as_deref(), Some("sess-1"));
    assert_eq!(ev[0].detail.as_ref().unwrap()["mcpServers"][0]["status"], "connected");
    assert_eq!((ev[3].tool_name.as_deref(), ev[3].tool_use_id.as_deref()), (Some("pass_stats"), Some("tu1")));
    assert_eq!(ev[4].tool_use_id.as_deref(), Some("tu1"));
    assert!(ev[4].result_preview.as_deref().unwrap().contains("423.7"));
    let done = &ev[6];
    assert_eq!((done.cost_usd, done.duration_ms, done.num_turns), (Some(0.123), Some(4567), Some(3)));
    assert_eq!(done.text.as_deref(), Some("LockColor is latency bound."));
    wait_idle(&r.runner);

    // what the CLI received: read-only flags, the prompt on stdin, the run header, the cwd
    let e: Value = serde_json::from_str(&std::fs::read_to_string(&echo).unwrap()).unwrap();
    let args: Vec<String> = serde_json::from_value(e["args"].clone()).unwrap();
    let joined = args.join(" ");
    for want in ["-p", "--output-format stream-json", "--verbose", "--restricted", "--permission-mode dontAsk", "--strict-mcp-config", "--model fake-model", "--max-budget-usd 0.50"] {
        assert!(joined.contains(want), "{want} missing: {joined}");
    }
    assert!(!joined.contains("dangerously"));
    assert_eq!(e["prompt"], "Why is pass 2 slow?");
    assert_eq!(e["mcp_config"]["mcpServers"]["hodr-profiler"]["headers"]["X-Agent-Run"], id);
    assert_eq!(e["mcp_config"]["mcpServers"]["hodr-profiler"]["headers"]["Authorization"], "Bearer tok");
    assert_eq!(PathBuf::from(e["cwd"].as_str().unwrap()).canonicalize().unwrap(), r.dir.canonicalize().unwrap());
    // the per-run MCP config (bearer token) is deleted; the raw transcript is kept
    let runs = r.dir.join("work").join("runs");
    assert!(!runs.join(format!("{id}.mcp.json")).exists());
    let transcript = std::fs::read_to_string(runs.join(format!("{id}.stream.jsonl"))).unwrap();
    assert_eq!(transcript.lines().count(), OK_STREAM.len());
    let recs = journal.lock().unwrap().clone();
    assert_eq!(recs.len(), 2, "{recs:#?}");
    assert_eq!((recs[0].status.as_str(), recs[0].run_id.as_str(), recs[0].mode.as_str()), ("running", id.as_str(), "why_slow"));
    let end = &recs[1];
    assert_eq!((end.status.as_str(), end.session_id.as_deref(), end.cost_usd, end.duration_ms), ("done", Some("sess-1"), Some(0.123), Some(4567)));
    assert_eq!((end.pass_label.as_deref(), end.frame_start, end.frame_end), (Some("LockColor"), Some(0), Some(2)));
    // the transcript re-parses into the same events
    let again = agent::transcript_events(&transcript, end);
    let strip = |v: &[AgentEvent]| v.iter().map(|e| (e.kind.clone(), e.text.clone(), e.tool_use_id.clone(), e.seq)).collect::<Vec<_>>();
    assert_eq!(strip(&again), strip(&ev));
    assert!(again.iter().all(|e| e.run_id == id && e.trace_id == Some(1)));

    // resume passes the session id
    let mut s = spec(&r.dir, 1);
    s.resume = Some("sess-1".into());
    r.runner.start(s).unwrap();
    collect(&r.rx, Duration::from_secs(20));
    wait_idle(&r.runner);
    let e: Value = serde_json::from_str(&std::fs::read_to_string(&echo).unwrap()).unwrap();
    assert!(e["args"].as_array().unwrap().windows(2).any(|w| w[0] == "--resume" && w[1] == "sess-1"));
}

fn cancel_kills_the_run() {
    let r = rig("cancel");
    set_scenario("slow", None);
    let id = r.runner.start(spec(&r.dir, 2)).unwrap();
    let first = r.rx.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(first.kind, "init");
    // one run per trace
    assert!(r.runner.start(spec(&r.dir, 2)).unwrap_err().contains("already active"));
    // insights reported during the run come out as events
    let ins: model::Insight = serde_json::from_value(json!({
        "title": "t", "finding": "f", "category": "frame", "severity": "low", "confidence": "low",
        "scope": {"traceId": 2}, "evidence": []
    }))
    .unwrap();
    r.runner.notify_insight(Some(&id), &ins);
    r.runner.notify_insight(Some("run-unknown"), &ins);
    let t = Instant::now();
    assert!(r.runner.cancel(&id));
    let ev = collect(&r.rx, Duration::from_secs(10));
    assert!(t.elapsed() < Duration::from_secs(5), "cancel took {:?}", t.elapsed());
    let kinds: Vec<&str> = ev.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["insight", "error"], "{ev:#?}");
    assert_eq!(ev[0].insight.as_ref().unwrap().title, "t");
    assert_eq!(ev[1].error_kind.as_deref(), Some("cancelled"));
    assert_eq!(ev[1].seq, 2);
    wait_idle(&r.runner);
    assert!(!r.runner.cancel(&id), "already gone");
}

fn errors() {
    let r = rig("errors");
    set_scenario("auth", None);
    r.runner.start(spec(&r.dir, 3)).unwrap();
    let ev = collect(&r.rx, Duration::from_secs(20));
    let last = ev.last().unwrap();
    assert_eq!((last.kind.as_str(), last.error_kind.as_deref()), ("error", Some("auth")), "{ev:#?}");
    wait_idle(&r.runner);

    set_scenario("crash", None);
    r.runner.start(spec(&r.dir, 3)).unwrap();
    let ev = collect(&r.rx, Duration::from_secs(20));
    let last = ev.last().unwrap();
    assert_eq!((last.kind.as_str(), last.error_kind.as_deref()), ("error", Some("cli")));
    assert!(last.text.as_deref().unwrap().contains("boom"), "{last:?}");
    wait_idle(&r.runner);

    let mut s = spec(&r.dir, 3);
    s.exe = None;
    r.runner.start(s).unwrap();
    let ev = collect(&r.rx, Duration::from_secs(5));
    assert_eq!(ev.last().unwrap().error_kind.as_deref(), Some("cli_not_found"));
    wait_idle(&r.runner);
    let mut s = spec(&r.dir, 3);
    s.exe = Some(r.dir.join("no-such-claude.exe"));
    r.runner.start(s).unwrap();
    let ev = collect(&r.rx, Duration::from_secs(5));
    assert_eq!(ev.last().unwrap().error_kind.as_deref(), Some("cli_not_found"));
    wait_idle(&r.runner);
    let mut s = spec(&r.dir, 3);
    s.cwd = r.dir.join("missing-repo");
    r.runner.start(s).unwrap();
    let ev = collect(&r.rx, Duration::from_secs(5));
    assert!(ev.last().unwrap().text.as_deref().unwrap().contains("not found"));
    wait_idle(&r.runner);
}

fn status() {
    let exe = std::env::current_exe().unwrap();
    set_scenario("ok", None);
    let s = agent::check_status(Some(exe.clone()));
    assert!(s.cli_found && s.logged_in, "{s:?}");
    assert_eq!(s.version.as_deref(), Some("9.9.9 (Claude Code)"));
    assert_eq!((s.email.as_deref(), s.auth_method.as_deref()), (Some("dev@example.com"), Some("claude.ai")));
    set_scenario("logged_out", None);
    let s = agent::check_status(Some(exe));
    assert!(s.cli_found && !s.logged_in && s.email.is_none(), "{s:?}");
    let s = agent::check_status(None);
    assert!(!s.cli_found && s.error.is_some());
}

fn main() {
    // a child started by the runner under test: act as the CLI
    if let Ok(s) = std::env::var("FAKE_CLAUDE") {
        std::process::exit(fake(&s));
    }
    let tests: &[(&str, fn())] =
        &[("event_mapping", event_mapping), ("cancel_kills_the_run", cancel_kills_the_run), ("errors", errors), ("status", status)];
    let filter: Option<String> = std::env::args().skip(1).find(|a| !a.starts_with('-'));
    let mut failed = 0;
    for (name, f) in tests {
        if filter.as_deref().is_some_and(|q| !name.contains(q)) {
            continue;
        }
        let r = std::panic::catch_unwind(f);
        println!("test {name} ... {}", if r.is_ok() { "ok" } else { "FAILED" });
        failed += usize::from(r.is_err());
    }
    // SAFETY: no other thread reads the environment any more.
    unsafe { std::env::remove_var("FAKE_CLAUDE") };
    println!("test result: {}. {failed} failed", if failed == 0 { "ok" } else { "FAILED" });
    std::process::exit(i32::from(failed > 0));
}
