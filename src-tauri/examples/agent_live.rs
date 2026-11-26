//! Live end-to-end run of the in-app agent (real `claude`, costs money): the OIT trace is replayed from
//! the fixtures (import + analysis) into a store file, served over the app's MCP HTTP server with an
//! insight sink, and the agent runner runs one mode on it.
//!
//! ```text
//! cargo run -p hodr-profiler --example agent_live -- [--out DIR] [--mode why_slow|triage_frame|explain_selection]
//!     [--pass LockColor] [--model sonnet] [--budget 1.0] [--repo <source repo>]
//! ```
//! Writes `events.jsonl` (every agent-event), `insights.json` (stored insights), `summary.json` and the
//! raw CLI transcript (`agent/runs/<run>.stream.jsonl`) to DIR.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use hodr_profiler_lib::agent::{self, AgentEvent, AgentMode, AgentRunRequest, AgentRunner, PromptContext, RunSpec};
use ngfx_client::Replayer;
use profile_mcp::{HttpOptions, HttpServer, InsightSink, ProfileServer, SelectionHandle, Source};
use serde_json::json;

/// Folder of the source traces (`HODR_TRACE_DIR`, default `C:/traces`).
fn trace_dir() -> String {
    std::env::var("HODR_TRACE_DIR").unwrap_or_else(|_| "C:/traces".into())
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out = PathBuf::from(arg(&args, "--out").unwrap_or_else(|| std::env::temp_dir().join("hodr-agent-live").to_string_lossy().into_owned()));
    let mode = arg(&args, "--mode").unwrap_or_else(|| "why_slow".into());
    let pass = arg(&args, "--pass").unwrap_or_else(|| "LockColor".into());
    let model = arg(&args, "--model");
    let budget: f64 = arg(&args, "--budget").and_then(|b| b.parse().ok()).unwrap_or(1.0);
    // no --repo: the agent works from the trace alone
    let repo = PathBuf::from(arg(&args, "--repo").unwrap_or_default());
    std::fs::create_dir_all(&out)?;

    // store: OIT import + analysis replayed from the fixtures
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fixtures/mcp");
    let db = out.join("profiles.duckdb");
    let _ = std::fs::remove_file(&db);
    let _ = std::fs::remove_file(db.with_extension("duckdb.wal"));
    let mut st = store::Store::open(&db)?;
    let cancel = AtomicBool::new(false);
    let trace_path = format!("{}/vk_order_independent_transparency.ngfx-gputrace", trace_dir());
    let mut rp = Replayer::open_all(&[&fixtures.join("oit.jsonl.gz"), &fixtures.join("oit_analyze.jsonl.gz")])?;
    let id = ingest::import_trace(&mut rp, &mut st, &trace_path, &ingest::model::ImportOptions::default(), &mut |_, _, _, _| {}, &cancel)?;
    let rep = ingest::analyze_trace(&mut rp, &mut st, id, None, &mut |_, _, _, _| {}, &cancel)?;
    eprintln!("store {}: trace {id}, analysis {:?}, {} hotspot shaders", db.display(), rep.window.state, rep.hotspot_shaders);
    let detail = st.trace_detail(id)?;
    let pk = detail
        .passes
        .iter()
        .find(|p| p.label == pass)
        .or_else(|| detail.passes.iter().find(|p| p.label.contains(&pass)))
        .map(|p| p.key)
        .ok_or_else(|| format!("no pass {pass}; passes: {:?}", detail.passes.iter().map(|p| &p.label).collect::<Vec<_>>()))?;
    let plabel = detail.passes.iter().find(|p| p.key == pk).map(|p| p.label.clone());
    let last = detail.frames.last().map_or(0, |f| f.index);

    // runner: events to events.jsonl + stderr, terminal event to the channel
    let events_file = Arc::new(Mutex::new(std::fs::File::create(out.join("events.jsonl"))?));
    let (tx, rx) = mpsc::channel::<AgentEvent>();
    let tx = Mutex::new(tx);
    let ef = Arc::clone(&events_file);
    let t0 = Instant::now();
    let runner = AgentRunner::new(
        Arc::new(move |e: AgentEvent| {
            if let Ok(mut f) = ef.lock() {
                let _ = writeln!(f, "{}", serde_json::to_string(&e).unwrap_or_default());
            }
            let what = match e.kind.as_str() {
                "tool_use" => format!("{} {}", e.tool_name.clone().unwrap_or_default(), e.tool_input.as_ref().map(|v| v.to_string()).unwrap_or_default()),
                "tool_result" => format!("{}{}", if e.is_error == Some(true) { "ERROR " } else { "" }, e.result_preview.clone().unwrap_or_default().chars().take(160).collect::<String>()),
                _ => e.text.clone().unwrap_or_default().chars().take(300).collect(),
            };
            eprintln!("[{:>6.1}s] #{:<3} {:<11} {}", t0.elapsed().as_secs_f64(), e.seq, e.kind, what.replace('\n', " "));
            if e.kind == "done" || e.kind == "error" {
                if let Ok(t) = tx.lock() {
                    let _ = t.send(e);
                }
            }
        }),
        out.join("agent"),
    );

    // MCP server with an insight sink writing to the store
    let sink_store = Mutex::new(st.try_clone()?);
    let r2 = runner.clone();
    let sink: InsightSink = Arc::new(move |ins| {
        let mut i = ins.clone();
        let id = sink_store.lock().map_err(|e| e.to_string())?.insert_insight(&i).map_err(|e| e.to_string())?;
        i.id = id;
        r2.notify_insight(i.run_id.as_deref(), &i);
        Ok(id)
    });
    let conn = st.connection().try_clone()?;
    let server = ProfileServer::with_insight_sink(Source::from_connection("agent_live", conn), SelectionHandle::default(), sink);
    let srv = HttpServer::start(server, HttpOptions::default())?;
    eprintln!("mcp: {}", srv.url());

    let req = AgentRunRequest {
        trace_id: id,
        mode: match mode.as_str() {
            "triage_frame" => AgentMode::TriageFrame,
            "explain_selection" => AgentMode::ExplainSelection,
            _ => AgentMode::WhySlow,
        },
        prompt: arg(&args, "--prompt"),
        pass_key: Some(pk),
        session_id: arg(&args, "--resume"),
        frame_start: None,
        frame_end: None,
    };
    let prompt = agent::build_prompt(&req, &PromptContext { pass_label: plabel, frames: Some((0, last)) })?;
    let exe = agent::locate_claude(None);
    eprintln!("claude: {exe:?}\nprompt: {prompt}");
    let run_id = runner.start(RunSpec {
        trace_id: id,
        exe,
        cwd: repo,
        mcp_config: srv.mcp_config(),
        prompt,
        model,
        max_budget_usd: Some(budget),
        resume: req.session_id.clone(),
        meta: agent::RunMeta { mode: Some(req.mode), pass_key: req.pass_key, ..Default::default() },
    })?;
    let end = rx.recv_timeout(Duration::from_secs(20 * 60)).map_err(|_| "no terminal event within 20 min")?;
    std::thread::sleep(Duration::from_millis(300));
    srv.stop();

    let insights = st.insights(id)?;
    std::fs::write(out.join("insights.json"), serde_json::to_string_pretty(&insights)?)?;
    let events: Vec<serde_json::Value> = std::fs::read_to_string(out.join("events.jsonl"))?
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let report_calls: Vec<&serde_json::Value> = events.iter().filter(|e| e["kind"] == "tool_use" && e["toolName"] == "report_insight").collect();
    let rejected = events
        .iter()
        .filter(|e| e["kind"] == "tool_result" && e["resultPreview"].as_str().is_some_and(|t| t.contains("evidence_rejected")))
        .count();
    let summary = json!({
        "runId": run_id, "trace": id, "passKey": pk, "mode": mode, "endKind": end.kind, "errorKind": end.error_kind,
        "costUsd": end.cost_usd, "durationMs": end.duration_ms, "numTurns": end.num_turns, "sessionId": end.session_id,
        "toolCalls": events.iter().filter(|e| e["kind"] == "tool_use").count(),
        "reportInsightCalls": report_calls.len(), "rejected": rejected, "insightsStored": insights.len(),
        "insightTitles": insights.iter().map(|i| i.title.clone()).collect::<Vec<_>>(),
        "answer": end.text,
    });
    std::fs::write(out.join("summary.json"), serde_json::to_string_pretty(&summary)?)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}
