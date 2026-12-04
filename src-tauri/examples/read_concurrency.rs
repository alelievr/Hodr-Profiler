//! Read concurrency through the `Backend`, the way the Tauri commands call it: every request is a
//! `spawn_blocking` task on Tauri's async runtime, each on a pooled DuckDB connection.
//!
//! ```text
//! cargo run -p hodr-profiler --release --example read_concurrency [-- --store <copy of profiles.duckdb>] [--rounds 20]
//! ```
//! Without `--store` the rt_scene import + analysis fixtures are replayed into an in-memory store.
//! With `--store` the analysed trace with the most actions is used (pass a copy: the app holds a lock
//! on its own file).
//!
//! The workload is one UI "view change": `get_category_lanes` for the six timeline categories (action
//! source, 2,000 buckets over the analysis window), `get_pass_breakdown` and `get_pass_stats` of the
//! longest pass. It prints each request's latency alone (sequential), then the same burst issued at
//! once: per-request latency from submit to result, and the burst's wall time vs the sum of the
//! sequential latencies. A burst whose wall time is close to the sum means the reads serialise.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use hodr_profiler_lib::backend::Backend;
use hodr_profiler_lib::db::{Db, DbSlot};
use hodr_profiler_lib::jobs::{Emitter, McpFactory};
use hodr_profiler_lib::settings::Settings;
use model::{EnvelopeSource, ImportOptions, TraceId};
use ngfx_client::Replayer;

#[derive(Clone)]
enum Req {
    Lanes(&'static str),
    Breakdown(u32),
    Stats,
}

impl Req {
    fn name(&self) -> String {
        match self {
            Req::Lanes(c) => format!("get_category_lanes {c}"),
            Req::Breakdown(_) => "get_pass_breakdown".into(),
            Req::Stats => "get_pass_stats".into(),
        }
    }

    fn run(&self, b: &Backend, id: TraceId, t0: f64, t1: f64) -> usize {
        let r = match self {
            Req::Lanes(c) => b.category_lanes(id, c, t0, t1, 2_000, EnvelopeSource::Action).map(|v| v.len()),
            Req::Breakdown(p) => b.pass_breakdown(id, *p, None, None, None, None).map(|v| v.metrics.len()),
            Req::Stats => b.pass_stats(id, None, None, None, &[]).map(|v| v.len()),
        };
        r.unwrap_or_else(|e| panic!("{}: {e}", self.name()))
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("fixtures").join("mcp").join(name)
}

fn fixture_store() -> store::Store {
    let mut st = store::Store::open_in_memory().expect("store");
    let cancel = AtomicBool::new(false);
    let opts = ImportOptions { metrics: vec!["SM Throughput".into()], exact_values: false, max_value_frames: 200 };
    let path = "C:/traces/long16000.ngfx-gputrace";
    let mut rp = Replayer::open(&fixture("rt_scene.jsonl.gz")).expect("rt_scene fixture");
    let id = ingest::import_trace(&mut rp, &mut st, path, &opts, &mut |_, _, _, _| {}, &cancel).expect("import");
    let mut rp = Replayer::open(&fixture("rt_scene_analyze.jsonl.gz")).expect("rt_scene analysis fixture");
    ingest::analyze_trace(&mut rp, &mut st, id, Some(2), &mut |_, _, _, _| {}, &cancel).expect("analysis");
    st
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let rounds: usize = arg("--rounds").and_then(|v| v.parse().ok()).unwrap_or(20);

    let t = Instant::now();
    let db = match arg("--store") {
        Some(p) => Db::open(Path::new(&p)).expect("open store"),
        None => Db::from_store(fixture_store()),
    };
    eprintln!("store ready in {:.1} s", t.elapsed().as_secs_f64());
    if let Some(n) = arg("--threads") {
        // DuckDB's worker threads are per database: any connection sets them for all
        db.connection().expect("connection").connection().execute_batch(&format!("SET threads = {n}")).expect("threads");
        eprintln!("DuckDB threads = {n}");
    }
    let emit: Emitter = Arc::new(|_| {});
    let factory: McpFactory = Arc::new(|_, _| Err(ngfx_client::Error::Protocol("no MCP in this benchmark".into())));
    let b = Backend::new(DbSlot::ready(db), Settings::defaults(&std::env::temp_dir()), None, factory, emit);

    // the analysed trace with the most actions
    let traces = b.list_traces().expect("list_traces");
    let meta = traces
        .iter()
        .filter(|m| m.analysis.window_end_ns.is_some())
        .max_by_key(|m| m.action_count)
        .expect("no analysed trace in the store");
    let id = meta.id;
    let (t0, t1) = (meta.analysis.window_start_ns.unwrap_or(0.0), meta.analysis.window_end_ns.unwrap_or(meta.duration_ns));
    let mut stats = b.pass_stats(id, None, None, None, &[]).expect("pass stats");
    stats.sort_by(|a, b| b.duration_ns.median.total_cmp(&a.duration_ns.median));
    let pass = stats.first().map(|p| p.pass.key).unwrap_or(0);
    eprintln!("trace {id} \"{}\": {} actions, window [{t0:.0}, {t1:.0}) ns, pass {pass}", meta.name, meta.action_count);

    let mut burst: Vec<Req> =
        ["pipes", "stalls", "stallSamples", "memory", "divergence", "occupancy"].into_iter().map(Req::Lanes).collect();
    burst.push(Req::Breakdown(pass));
    burst.push(Req::Stats);
    let b = Arc::new(b);

    // warm every connection's statement cache a little
    for r in &burst {
        r.run(&b, id, t0, t1);
    }

    // ---- sequential: each request alone ----
    let mut seq: Vec<Vec<f64>> = vec![Vec::new(); burst.len()];
    for _ in 0..rounds {
        for (i, r) in burst.iter().enumerate() {
            let (b2, r2) = (Arc::clone(&b), r.clone());
            let t = Instant::now();
            tauri::async_runtime::block_on(async move { tauri::async_runtime::spawn_blocking(move || r2.run(&b2, id, t0, t1)).await.expect("join") });
            seq[i].push(t.elapsed().as_secs_f64() * 1e3);
        }
    }
    let seq_med: Vec<f64> = seq.iter_mut().map(|v| median(v)).collect();

    // ---- burst: all requests at once ----
    let mut lat: Vec<Vec<f64>> = vec![Vec::new(); burst.len()];
    let mut walls = Vec::new();
    for _ in 0..rounds {
        let done: Arc<Mutex<Vec<(usize, f64)>>> = Arc::new(Mutex::new(Vec::new()));
        let t = Instant::now();
        tauri::async_runtime::block_on(async {
            let tasks: Vec<_> = burst
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let (b2, r2, done) = (Arc::clone(&b), r.clone(), Arc::clone(&done));
                    tauri::async_runtime::spawn(async move {
                        tauri::async_runtime::spawn_blocking(move || r2.run(&b2, id, t0, t1)).await.expect("join");
                        done.lock().expect("lock").push((i, t.elapsed().as_secs_f64() * 1e3));
                    })
                })
                .collect();
            for task in tasks {
                task.await.expect("join");
            }
        });
        walls.push(t.elapsed().as_secs_f64() * 1e3);
        for (i, ms) in done.lock().expect("lock").iter() {
            lat[*i].push(*ms);
        }
    }
    println!("{:<34} {:>12} {:>14}", "request", "alone (ms)", "in burst (ms)");
    for (i, r) in burst.iter().enumerate() {
        println!("{:<34} {:>12.1} {:>14.1}", r.name(), seq_med[i], median(&mut lat[i]));
    }
    let sum: f64 = seq_med.iter().sum();
    let wall = median(&mut walls);
    println!(
        "burst of {}: wall {wall:.1} ms (median of {rounds}), sum of the requests alone {sum:.1} ms, concurrency {:.2}x",
        burst.len(),
        sum / wall
    );
}
