//! Run the SM breakdown analysis (`ingest::analyze_trace_workers`) of a trace already in a store file, with the
//! live `ngfx-mcp.exe` (the app's "analyze" job, without the app). Resumable: a re-run only fetches what
//! is missing for the window (e.g. metrics added to `BREAKDOWN_METRICS` since the last analysis).
//!
//!   cargo run -p profile-mcp --release --example analyze_store -- <profiles.duckdb> <trace id> [frames] [--workers N]
//!
//! Without `frames` the default window is used (never smaller than an earlier analysis). The stall phase runs on
//! up to `N` ngfx-mcp processes (default 4, the analysis's own included), fewer when the available RAM cannot hold
//! them, as in the app (`model::analysis_stall_workers`); `--force-workers` skips that RAM rule (measurements).
//! Prints each phase's wall time at the end.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use ngfx_client::McpCall;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(db), Some(trace)) = (args.first(), args.get(1).and_then(|t| t.parse::<i64>().ok())) else {
        eprintln!("usage: analyze_store <profiles.duckdb> <trace id> [frames] [--workers N]");
        std::process::exit(2);
    };
    let frames = args.get(2).and_then(|f| f.parse::<u32>().ok());
    let workers = args.iter().position(|a| a == "--workers").and_then(|i| args.get(i + 1)).and_then(|n| n.parse::<usize>().ok()).unwrap_or(model::DEFAULT_LOAD_WORKERS);
    let t = Instant::now();
    let mut mcp = ngfx_client::StdioClient::spawn(None).expect("spawn ngfx-mcp.exe");
    mcp.set_timeout(600_000);
    let mut store = store::Store::open(&PathBuf::from(db)).expect("open store");
    let cancel = AtomicBool::new(false);
    let factory = |c: Arc<AtomicBool>| -> ngfx_client::Result<Box<dyn McpCall + Send>> {
        let mut m = ngfx_client::StdioClient::spawn(None)?;
        m.set_cancel(c);
        m.set_timeout(600_000);
        Ok(Box::new(m))
    };
    let ram = (!args.iter().any(|a| a == "--force-workers")).then(|| ingest::metrics_load::RamProbe(Arc::new(avail_ram)));
    let pool = ingest::AnalysisWorkers { factory: &factory, count: workers, ram };
    eprintln!("available RAM at start: {:.1} GiB, at most {workers} stall processes", avail_ram().unwrap_or(0) as f64 / (1u64 << 30) as f64);
    let mut last = String::new();
    let mut phases: Vec<(String, f64)> = Vec::new();
    let opts = ingest::AnalyzeOptions { frames, ..ingest::AnalyzeOptions::default() };
    let r = ingest::analyze_trace_workers(
        &mut mcp,
        &mut store,
        trace,
        &opts,
        Some(&pool),
        &mut |phase, done, total, msg| {
            if phase != last {
                eprintln!("  {phase} ({done}/{total}) {msg} at {:.2} s", t.elapsed().as_secs_f64());
                phases.push((phase.to_string(), t.elapsed().as_secs_f64()));
                last = phase.to_string();
            }
        },
        &cancel,
    )
    .expect("analyze");
    let end = t.elapsed().as_secs_f64();
    println!("trace {trace} analysed in {end:.2} s: {r:#?}");
    println!("phase times:");
    for (k, (p, s)) in phases.iter().enumerate() {
        let e = phases.get(k + 1).map_or(end, |x| x.1);
        println!("  {p:10} {:8.1} s", e - s);
    }
}

/// `GlobalMemoryStatusEx().ullAvailPhys`, as `src-tauri/src/metric_loader.rs::free_ram_bytes`.
fn avail_ram() -> Option<u64> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: MEMORYSTATUSEX is plain data; dwLength must be set before the call.
        unsafe {
            let mut m: MEMORYSTATUSEX = std::mem::zeroed();
            m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut m) != 0 {
                return Some(m.ullAvailPhys);
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
    }
}
