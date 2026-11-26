//! Import a `.ngfx-gputrace` into a store file with the live `ngfx-mcp.exe`, for trying the MCP
//! server without the app:
//!
//!   cargo run -p profile-mcp --example import_store -- <trace.ngfx-gputrace> <profiles.duckdb>
//!   hodr-profiler-mcp --store <profiles.duckdb>
//!
//! Default import options (DEFAULT_METRICS, exact per-action values).

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(trace), Some(db)) = (args.first(), args.get(1)) else {
        eprintln!("usage: import_store <trace.ngfx-gputrace> <profiles.duckdb>");
        std::process::exit(2);
    };
    let t = Instant::now();
    let mut mcp = ngfx_client::StdioClient::spawn(None).expect("spawn ngfx-mcp.exe");
    mcp.set_timeout(300_000);
    let mut store = store::Store::open(&PathBuf::from(db)).expect("open store");
    let cancel = AtomicBool::new(false);
    let mut last = String::new();
    let id = ingest::import_trace(
        &mut mcp,
        &mut store,
        trace,
        &model::ImportOptions::default(),
        &mut |phase, done, total, _| {
            if phase != last {
                eprintln!("  {phase} ({done}/{total}) at {:.2} s", t.elapsed().as_secs_f64());
                last = phase.to_string();
            }
        },
        &cancel,
    )
    .expect("import");
    println!("trace {id} imported into {db} in {:.2} s", t.elapsed().as_secs_f64());
}
