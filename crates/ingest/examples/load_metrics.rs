//! Run the all-metrics load (roadmap item 4) of one stored trace against live `ngfx-mcp.exe` workers, as the app's
//! "metrics" job does, and print the report (docs/ALL_METRICS.md measurements).
//!
//! ```text
//! cargo run -p ingest --release --example load_metrics -- <profiles.duckdb> <trace id> [workers] [--stop-after-window] [--recheck]
//! ```
//! The app must not be running (DuckDB allows one process per file).

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use ingest::metrics_load::{LoadControl, LoadOptions, RamProbe, load_metrics};
use ngfx_client::{McpCall, StdioClient};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: load_metrics <profiles.duckdb> <trace id> [workers] [--stop-after-window] [--recheck]");
        std::process::exit(2);
    }
    let db = std::path::PathBuf::from(&args[1]);
    let trace: i64 = args[2].parse().expect("trace id");
    let workers: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(model::DEFAULT_LOAD_WORKERS);
    let stop_after_window = args.iter().any(|a| a == "--stop-after-window");
    let recheck = args.iter().any(|a| a == "--recheck");
    let mut store = store::Store::open(&db).expect("open store");
    let factory = |cancel: Arc<AtomicBool>| -> ngfx_client::Result<Box<dyn McpCall + Send>> {
        let mut c = StdioClient::spawn(None)?;
        c.set_cancel(cancel);
        c.set_timeout(120_000);
        Ok(Box::new(c))
    };
    let control = LoadControl::new(true);
    // the app's RAM floor: available physical RAM (free + standby), polled while the load runs
    let opts = LoadOptions { workers, recheck, ram: Some(RamProbe(Arc::new(avail_ram))), ..LoadOptions::default() };
    println!("available RAM at start: {:.1} GiB", avail_ram().unwrap_or(0) as f64 / (1u64 << 30) as f64);
    let t = Instant::now();
    let mut last = Instant::now() - std::time::Duration::from_secs(10);
    let mut last_phase = String::new();
    let cancel = Arc::clone(&control.cancel);
    let mut progress = |phase: &str, done: u64, total: u64, msg: &str| {
        if phase != last_phase || last.elapsed().as_secs_f64() >= 10.0 {
            println!("[{:7.1} s] {phase:8} {done}/{total} {msg}", t.elapsed().as_secs_f64());
            if stop_after_window && last_phase == "window" && phase != "window" {
                cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            last_phase = phase.to_string();
            last = Instant::now();
        }
    };
    let r = load_metrics(&factory, &mut store, trace, &opts, &control, &mut progress);
    println!("[{:7.1} s] finished: {r:#?}", t.elapsed().as_secs_f64());
    store.set_metric_load(trace, if r.as_ref().is_ok_and(|x| x.complete) { "done" } else { "partial" }, false, workers as u32, "").ok();
    let st = store.metric_load_status(trace).expect("status");
    println!("status: {st:?}");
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
