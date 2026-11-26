//! Record the analyze-job MCP sessions into `fixtures/mcp/<name>_analyze.jsonl.gz` from the live server.
//!
//! ```text
//! cargo run -p ingest --release --example record_analysis [oit|rt_scene ...] [--out DIR]
//! ```
//! The import is replayed from `fixtures/mcp/<name>.jsonl.gz` into an in-memory store (no live import
//! needed); the analysis then runs against a live `ngfx-mcp.exe` wrapped in a `Recorder`, so the
//! recording holds exactly the calls `ingest::analyze_trace` makes. For oit a second run with the
//! pipeline catalog hidden is recorded too (every action "mixed": all shaders sampled), for the
//! mixed-flag tests. rt_scene is recorded with a 2-frame window to keep the fixture small.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use ingest::model::ImportOptions;
use ngfx_client::{McpCall, Recorder, Replayer, StdioClient};
use serde_json::{Value, json};

/// Folder of the source traces (`HODR_TRACE_DIR`, default `C:/traces`).
fn trace_dir() -> String {
    std::env::var("HODR_TRACE_DIR").unwrap_or_else(|_| "C:/traces".into())
}

struct Session {
    name: &'static str,
    path: String,
    import: ImportOptions,
    frames: Option<u32>,
    mixed_run: bool,
}

fn sessions() -> Vec<Session> {
    vec![
        Session {
            name: "oit",
            path: format!("{}/vk_order_independent_transparency.ngfx-gputrace", trace_dir()),
            import: ImportOptions::default(),
            frames: None,
            mixed_run: true,
        },
        Session {
            name: "rt_scene",
            path: format!("{}/long16000.ngfx-gputrace", trace_dir()),
            // the rt_scene import fixture has no `value` calls: derived values, SM Throughput only
            import: ImportOptions { metrics: vec!["SM Throughput".into()], exact_values: false, max_value_frames: 200 },
            frames: Some(2),
            mixed_run: false,
        },
    ]
}

/// Hides `get_shader_catalog query=pipelines` (as if the trace had no pipeline catalog).
pub struct HidePipelines<T: McpCall>(pub T);

impl<T: McpCall> McpCall for HidePipelines<T> {
    fn call(&mut self, tool: &str, args: Value) -> ngfx_client::Result<Value> {
        if tool == "gpu_trace.get_shader_catalog" && args["query"] == "pipelines" {
            return Err(ngfx_client::Error::Tool { code: "hidden".into(), message: "pipelines hidden".into(), payload: json!({}) });
        }
        self.0.call(tool, args)
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn import(fixtures: &Path, s: &Session) -> Result<(store::Store, i64), Box<dyn std::error::Error>> {
    let mut rp = Replayer::open(&fixtures.join(format!("{}.jsonl.gz", s.name)))?;
    let mut st = store::Store::open_in_memory()?;
    let cancel = AtomicBool::new(false);
    let id = ingest::import_trace(&mut rp, &mut st, &s.path, &s.import, &mut |_, _, _, _| {}, &cancel)?;
    Ok((st, id))
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp");
    let mut out = fixtures.clone();
    if let Some(i) = args.iter().position(|a| a == "--out") {
        if let Some(dir) = args.get(i + 1) {
            out = PathBuf::from(dir);
        }
        args.drain(i..(i + 2).min(args.len()));
    }
    std::fs::create_dir_all(&out)?;
    let exe = StdioClient::locate_exe()?;
    eprintln!("using {}", exe.display());
    for s in sessions() {
        if !args.is_empty() && !args.iter().any(|a| a == s.name) {
            continue;
        }
        let file = out.join(format!("{}_analyze.jsonl.gz", s.name));
        let t0 = Instant::now();
        let (mut st, id) = import(&fixtures, &s)?;
        eprintln!("{}: import replayed in {:.1} s", s.name, t0.elapsed().as_secs_f64());
        let mut client = StdioClient::spawn(Some(&exe))?;
        client.set_timeout(600_000);
        let mut rec = Recorder::create(client, &file)?;
        rec.write_meta(json!({
            "fixture": format!("{}_analyze", s.name),
            "description": "analyze_trace session (feature 3) on top of the import fixture of the same name",
            "trace_path": s.path,
            "ngfx_mcp_exe": exe.display().to_string(),
            "frames": s.frames,
            "mixed_run": s.mixed_run,
        }))?;
        let cancel = AtomicBool::new(false);
        let mut last = String::new();
        let mut progress = |p: &str, d: u64, t: u64, m: &str| {
            if p != last {
                eprintln!("  [{:>6.1} s] {p} {d}/{t} {m}", t0.elapsed().as_secs_f64());
                last = p.to_string();
            }
        };
        let r = ingest::analyze_trace(&mut rec, &mut st, id, s.frames, &mut progress, &cancel)?;
        eprintln!("  report: {r:?}");
        if s.mixed_run {
            let (mut st2, id2) = import(&fixtures, &s)?;
            let mut hidden = HidePipelines(&mut rec);
            let r = ingest::analyze_trace(&mut hidden, &mut st2, id2, s.frames, &mut |_, _, _, _| {}, &cancel)?;
            eprintln!("  mixed run: {r:?}");
        }
        let calls = rec.calls();
        rec.finish()?;
        let size = std::fs::metadata(&file)?.len();
        eprintln!("{}: {calls} calls, {:.2} MB, {:.1} s -> {}", s.name, size as f64 / 1e6, t0.elapsed().as_secs_f64(), file.display());
    }
    Ok(())
}
