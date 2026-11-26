//! Measure the bucket-aggregate path (docs/ALL_METRICS.md "Bucket aggregates") against live `ngfx-mcp.exe`
//! workers, as the app does after an import: one on-demand load, each metric view requested in turn over the whole
//! trace (as when the user switches to it), then a 10 ms zoom that asks for the samples.
//!
//! ```text
//! cargo run -p ingest --release --example view_buckets -- <profiles.duckdb> <trace id | trace.ngfx-gputrace> [workers] [px] [--cold <view id>]
//! ```
//! `--cold <view>`: drop the trace's stored buckets first and measure only that view, as the first one shown.
//! With a `.ngfx-gputrace` the trace is imported first (default import options). Prints, per view: the time to the
//! first group drawn, to every lane drawn (any level), to the view's fine level stored; the get_metric_lanes time;
//! the zoom's time to samples; store size and RAM (ngfx-mcp working sets, available RAM). The app must not be
//! running on that store (DuckDB allows one process per file).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ingest::buckets::BucketRequest;
use ingest::metrics_load::{LoadControl, LoadOptions, RamProbe, load_metrics};
use model::{BucketGrid, Coverage, LaneSpec};
use ngfx_client::{McpCall, StdioClient};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: view_buckets <profiles.duckdb> <trace id | trace.ngfx-gputrace> [workers] [px]");
        std::process::exit(2);
    }
    let db = std::path::PathBuf::from(&args[1]);
    let workers: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(model::DEFAULT_LOAD_WORKERS);
    let px: u32 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(1200);
    let cold: Option<String> = args.iter().position(|a| a == "--cold").and_then(|i| args.get(i + 1)).cloned();
    let size0 = std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0);
    let mut store = store::Store::open(&db).expect("open store");
    let ram = Arc::new(Mutex::new(RamStats::default()));
    let stop_ram = Arc::new(AtomicBool::new(false));
    let ram_thread = {
        let (ram, stop) = (Arc::clone(&ram), Arc::clone(&stop_ram));
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let ws = ngfx_working_sets();
                let mut r = ram.lock().unwrap();
                r.peak_ngfx = r.peak_ngfx.max(ws.iter().sum());
                r.peak_procs = r.peak_procs.max(ws.len());
                if let Some(a) = avail_ram() {
                    r.min_avail = Some(r.min_avail.map_or(a, |m: u64| m.min(a)));
                }
                drop(r);
                std::thread::sleep(Duration::from_millis(1000));
            }
        })
    };
    let trace: i64 = match args[2].parse() {
        Ok(id) => id,
        Err(_) => {
            let t = Instant::now();
            let mut mcp = StdioClient::spawn(None).expect("spawn ngfx-mcp.exe");
            mcp.set_timeout(300_000);
            let cancel = AtomicBool::new(false);
            let id = ingest::import_trace(&mut mcp, &mut store, &args[2], &model::ImportOptions::default(), &mut |_, _, _, _| {}, &cancel).expect("import");
            drop(mcp);
            println!("imported trace {id} in {:.1} s", t.elapsed().as_secs_f64());
            id
        }
    };
    let size1 = std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0);
    let mut views = store.metric_views(trace).expect("views");
    if let Some(v) = &cold {
        views.retain(|x| &x.id == v);
        assert!(!views.is_empty(), "no view {v}");
        store
            .connection()
            .execute_batch(&format!("DELETE FROM metric_buckets WHERE trace_id = {trace}; DELETE FROM metric_bucket_series WHERE trace_id = {trace};"))
            .expect("drop buckets");
    }
    let meta = store.trace_meta(trace).expect("meta");
    println!("trace {trace} ({}): {} views, available RAM {:.1} GiB, {workers} workers, {px} px", meta.name, views.len(), avail_ram().unwrap_or(0) as f64 / GIB);

    if let Some(v) = args.iter().position(|a| a == "--inspect").and_then(|i| args.get(i + 1)) {
        // what get_metric_lanes says of a view over the whole trace (no worker)
        let v = views.iter().find(|x| &x.id == v).expect("view");
        let end = meta.metric_coverage_end_ns.unwrap_or(meta.duration_ns).min(meta.duration_ns) as f64;
        let lanes: Vec<LaneSpec> = v.groups.iter().flat_map(|g| g.lanes.iter().map(|l| l.lane)).filter(|l| !model::is_mem_lane(l.metric_index)).collect();
        let (w0, w1) = if args.iter().any(|a| a == "--zoom") { (end * 0.5, end * 0.5 + 10e6) } else { (0.0, end) };
        let buf = store.metric_lanes(trace, &lanes, w0, w1, px).expect("lanes");
        let fine = store.metric_bucket_grid(trace).ok().flatten().map(|g| g.level_for(0.0, end, px)).unwrap_or(10);
        let have: HashMap<(u32, u32, u8), Coverage> = store.metric_bucket_series(trace).unwrap().into_iter().map(|b| ((b.metric_index, b.sub_index, b.level), b.coverage)).collect();
        let subs = store.metric_subs(trace).unwrap();
        let series = store.metric_series(trace).unwrap();
        let d = decode(&buf);
        let o = 24 + lanes.len() * px as usize * 12;
        let n = u32::from_le_bytes(buf[o..o + 4].try_into().unwrap()) as usize;
        let fo = o + 4 + n * 16 + 12 + d.approx.len() * 24;
        println!("end {end}, grid {:?}, loaded {:?}, approx spans {}", store.metric_bucket_grid(trace).ok().flatten(), d.loaded, d.approx.len());
        for (k, l) in lanes.iter().enumerate() {
            let nan = (0..px as usize).filter(|j| f32::from_le_bytes(buf[24 + (j * lanes.len() + k) * 12 + 4..24 + (j * lanes.len() + k) * 12 + 8].try_into().unwrap()).is_nan()).count();
            let r = subs.iter().find(|r| r.metric_index == l.metric_index && r.sub_index == l.sub_index);
            let sr = series.iter().find(|r| r.metric_index == l.metric_index);
            println!(
                "lane {k} m{} s{} {:?}: flags {}, NaN buckets {nan}, fine {:?}, derivation {:?}, series {:?}",
                l.metric_index,
                l.sub_index,
                r.map(|r| r.metric_name.as_str()),
                buf.get(fo + k).copied().unwrap_or(255),
                have.get(&(l.metric_index, l.sub_index, fine)),
                r.map(|r| r.derivation),
                sr.map(|r| (r.state, r.coverage.len()))
            );
        }
        return;
    }
    let reader = store.try_clone().expect("reader connection");
    let mut lstore = store.try_clone().expect("loader connection");
    let factory = |cancel: Arc<AtomicBool>| -> ngfx_client::Result<Box<dyn McpCall + Send>> {
        let mut c = StdioClient::spawn(None)?;
        c.set_cancel(cancel);
        c.set_timeout(120_000);
        Ok(Box::new(c))
    };
    let control = Arc::new(LoadControl::new(false));
    let lanes_of = |v: &model::MetricView| -> Vec<LaneSpec> { v.groups.iter().flat_map(|g| g.lanes.iter().map(|l| l.lane)).filter(|l| !model::is_mem_lane(l.metric_index)).collect() };
    let first_group = |v: &model::MetricView| -> Vec<LaneSpec> {
        v.groups.iter().map(|g| g.lanes.iter().map(|l| l.lane).filter(|l| !model::is_mem_lane(l.metric_index)).collect::<Vec<_>>()).find(|x| !x.is_empty()).unwrap_or_default()
    };
    let end = meta.metric_coverage_end_ns.unwrap_or(meta.duration_ns).min(meta.duration_ns) as f64;
    let req_of = |v: &model::MetricView| BucketRequest { lanes: lanes_of(v), t0: 0.0, t1: end, want: px };
    control.request_buckets(req_of(&views[0]));

    let t_start = Instant::now();
    let t_grid = Arc::new(Mutex::new(0.0f64));
    std::thread::scope(|sc| {
        let ctl = Arc::clone(&control);
        let load = sc.spawn(move || {
            let opts = LoadOptions { workers, ram: Some(RamProbe(Arc::new(avail_ram))), ..LoadOptions::default() };
            let mut last = String::new();
            let mut report = |phase: &str, _d: u64, _t: u64, msg: &str| {
                if phase != last {
                    println!("  [{:6.1} s] load phase {phase}: {msg}", t_start.elapsed().as_secs_f64());
                    last = phase.to_string();
                }
            };
            let r = load_metrics(&factory, &mut lstore, trace, &opts, &ctl, &mut report);
            match &r {
                Ok(rep) => println!(
                    "  [{:6.1} s] load ended: {} buckets, first bucket {:?} ms, {} samples",
                    t_start.elapsed().as_secs_f64(),
                    rep.buckets_fetched,
                    rep.first_bucket_ms,
                    rep.samples_fetched
                ),
                Err(e) => println!("  load failed: {e}"),
            }
            r
        });

        let grid = loop {
            if let Ok(Some(g)) = reader.metric_bucket_grid(trace) {
                break g;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        *t_grid.lock().unwrap() = t_start.elapsed().as_secs_f64();
        println!("grid set {:.1} s after the load started (workers opening the trace)", t_start.elapsed().as_secs_f64());
        let fine = grid.level_for(0.0, end, px);
        println!("bucket grid: {} samples over {:.3} s, view level {fine} ({:.1} µs buckets), coarse {}", grid.samples, grid.end_ns / 1e9, grid.width(fine) / 1e3, BucketGrid::coarse_level(fine));
        let mut rows = Vec::new();
        for (k, v) in views.iter().enumerate() {
            let t0 = Instant::now();
            if k > 0 {
                control.request_buckets(req_of(v));
            }
            let all = lanes_of(v);
            let first = first_group(v);
            let (mut t_first, mut t_all, mut t_fine, mut lanes_ms) = (None, None, None, 0.0);
            let deadline = Duration::from_secs(180);
            while t0.elapsed() < deadline && t_fine.is_none() {
                if t_first.is_none() && covered(&reader, trace, &first, end, px).0 {
                    t_first = Some(t0.elapsed().as_secs_f64());
                }
                if t_all.is_none() {
                    let (ok, ms) = covered(&reader, trace, &all, end, px);
                    lanes_ms = ms;
                    if ok {
                        t_all = Some(t0.elapsed().as_secs_f64());
                    }
                }
                if t_all.is_some() && fine_stored(&reader, trace, &all, fine) {
                    t_fine = Some(t0.elapsed().as_secs_f64());
                }
                if load.is_finished() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let f = |x: Option<f64>| x.map_or("–".to_string(), |s| format!("{s:.1} s"));
            println!("view {:10} {:3} lanes: first group {:>7}, every lane {:>7}, fine level {:>7}, get_metric_lanes {lanes_ms:.1} ms", v.id, all.len(), f(t_first), f(t_all), f(t_fine));
            rows.push((v.id.clone(), all.len(), t_first, t_all, t_fine));
        }
        // zoom: 10 ms in the middle of the trace, the first view's lanes → samples
        let (z0, z1) = (end * 0.5, end * 0.5 + 10e6);
        let all = lanes_of(&views[0]);
        let mut metrics: Vec<u32> = all.iter().map(|l| l.metric_index).collect();
        metrics.sort_unstable();
        metrics.dedup();
        let tz = Instant::now();
        control.request_window(metrics, z0, z1);
        let mut t_zoom = None;
        while tz.elapsed() < Duration::from_secs(120) && !load.is_finished() {
            if from_samples(&reader, trace, &all, z0, z1, px) {
                t_zoom = Some(tz.elapsed().as_secs_f64());
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        println!("zoom to 10 ms → samples for {} lanes: {}", all.len(), t_zoom.map_or("–".into(), |s| format!("{s:.2} s")));
        control.cancel();
        let _ = load.join();
    });
    stop_ram.store(true, Ordering::SeqCst);
    let _ = ram_thread.join();
    drop(reader);

    drop(store);
    let rows = store_rows(&db, trace);
    let size2 = std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0);
    let r = ram.lock().unwrap();
    println!(
        "store: {:.1} MB before import, {:.1} MB after import, {:.1} MB after the buckets ({rows})",
        size0 as f64 / 1e6,
        size1 as f64 / 1e6,
        size2 as f64 / 1e6
    );
    println!("RAM: ngfx-mcp peak {:.1} GiB over {} processes; available RAM min {:.1} GiB", r.peak_ngfx as f64 / GIB, r.peak_procs, r.min_avail.unwrap_or(0) as f64 / GIB);
}

const GIB: f64 = (1u64 << 30) as f64;

#[derive(Default)]
struct RamStats {
    peak_ngfx: u64,
    peak_procs: usize,
    min_avail: Option<u64>,
}

/// get_metric_lanes over [0, end) at the plot width: every lane has a source over the whole span? (and its time)
fn covered(st: &store::Store, trace: i64, lanes: &[LaneSpec], end: f64, px: u32) -> (bool, f64) {
    if lanes.is_empty() {
        return (true, 0.0);
    }
    let t = Instant::now();
    let Ok(buf) = st.metric_lanes(trace, lanes, 0.0, end, px) else { return (false, 0.0) };
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let d = decode(&buf);
    let span: f64 = d.loaded.iter().map(|(a, b)| b - a).sum();
    (span >= end * 0.995, ms)
}

/// The view's level stored over the whole trace for every lane (or its samples all stored).
fn fine_stored(st: &store::Store, trace: i64, lanes: &[LaneSpec], level: u8) -> bool {
    let Ok(series) = st.metric_bucket_series(trace) else { return false };
    let have: HashMap<(u32, u32, u8), Coverage> = series.into_iter().map(|b| ((b.metric_index, b.sub_index, b.level), b.coverage)).collect();
    let series = st.metric_series(trace).unwrap_or_default();
    let done: HashMap<u32, bool> = series.iter().map(|r| (r.metric_index, r.state == model::SeriesState::Done)).collect();
    let zero: HashMap<u32, bool> = series.iter().map(|r| (r.metric_index, r.state == model::SeriesState::Zero)).collect();
    // served by the samples (as `view_bucket_plan` skips them): sub-metric 0, or derived without a clock's cycles
    let subs = st.metric_subs(trace).unwrap_or_default();
    let from_samples = |l: &LaneSpec| l.sub_index == 0 || subs.iter().any(|r| r.metric_index == l.metric_index && r.sub_index == l.sub_index && r.derivation.is_some_and(|d| !d.needs_cycles()));
    lanes.iter().all(|l| zero.get(&l.metric_index).copied().unwrap_or(false) || (done.get(&l.metric_index).copied().unwrap_or(false) && from_samples(l)) || have.get(&(l.metric_index, l.sub_index, level)).is_some_and(|c| c.covers(0, BucketGrid::count(level))))
}

/// Every lane drawn from samples over [z0, z1) (no bucket-mean span inside, edges aside).
fn from_samples(st: &store::Store, trace: i64, lanes: &[LaneSpec], z0: f64, z1: f64, px: u32) -> bool {
    let Ok(buf) = st.metric_lanes(trace, lanes, z0, z1, px) else { return false };
    let d = decode(&buf);
    let span: f64 = d.loaded.iter().map(|(a, b)| b.min(z1) - a.max(z0)).filter(|x| *x > 0.0).sum();
    let edge = (z1 - z0) / px as f64 * 2.0;
    span >= (z1 - z0) * 0.99 && d.approx.iter().all(|&(a, b, _)| b <= z0 + edge || a >= z1 - edge)
}

struct Decoded {
    loaded: Vec<(f64, f64)>,
    approx: Vec<(f64, f64, f64)>,
}

/// The get_metric_lanes layout (docs/CONTRACT.md): header, values, stored spans, source trailer.
fn decode(b: &[u8]) -> Decoded {
    let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    let f64_at = |o: usize| f64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    let (lanes, buckets) = (u32_at(0) as usize, u32_at(4) as usize);
    let mut o = 24 + lanes * buckets * 12;
    let n = u32_at(o) as usize;
    o += 4;
    let loaded = (0..n).map(|k| (f64_at(o + k * 16), f64_at(o + k * 16 + 8))).collect();
    o += n * 16;
    let mut approx = Vec::new();
    if o + 12 <= b.len() {
        let m = u32_at(o + 8) as usize;
        o += 12;
        approx = (0..m).map(|k| (f64_at(o + k * 24), f64_at(o + k * 24 + 8), f64_at(o + k * 24 + 16))).collect();
    }
    Decoded { loaded, approx }
}

fn store_rows(db: &std::path::Path, trace: i64) -> String {
    let Ok(st) = store::Store::open(db) else { return String::new() };
    let q = |sql: &str| -> i64 { st.connection().query_row(sql, [trace], |r| r.get(0)).unwrap_or(-1) };
    format!(
        "{} bucket rows, {} metric_values rows of trace {trace}",
        q("SELECT count(*) FROM metric_buckets WHERE trace_id = ?"),
        q("SELECT count(*) FROM metric_values WHERE trace_id = ?")
    )
}

/// Working sets of the running ngfx-mcp.exe processes (tasklist).
fn ngfx_working_sets() -> Vec<u64> {
    let Ok(out) = std::process::Command::new("tasklist").args(["/FI", "IMAGENAME eq ngfx-mcp.exe", "/FO", "CSV", "/NH"]).output() else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains("ngfx-mcp"))
        .filter_map(|l| {
            let mem = l.rsplit("\",\"").next()?.trim_matches(|c| c == '"' || c == '\r');
            let k: String = mem.chars().filter(|c| c.is_ascii_digit()).collect();
            k.parse::<u64>().ok().map(|k| k * 1024)
        })
        .collect()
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
