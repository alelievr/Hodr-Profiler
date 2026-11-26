//! Measure the Nsight-exact value path (docs/ALL_METRICS.md "Nsight-exact values") against live `ngfx-mcp.exe`
//! workers, as the app does: one on-demand load gets an exact request for a selected pass (tier 0) and every pass of a
//! view's pass-table columns (tier 1); then a selection change (another pass, another view) on the warm workers; then a
//! frame range's span (the Selection block's time range). Afterwards a separate ngfx-mcp session reads the same values
//! directly and compares them with what the store serves.
//!
//! ```text
//! cargo run -p ingest --release --example exact_values -- <profiles.duckdb> <trace id> [workers] [view] [view2]
//! ```
//! The app must not be running on that store (DuckDB allows one process per file).

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use ingest::metrics_load::{LoadControl, LoadOptions, load_metrics};
use model::{ExactGroup, ExactRequest, LaneSpec};
use ngfx_client::{McpCall, StdioClient};
use serde_json::json;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: exact_values <profiles.duckdb> <trace id> [workers] [view] [view2]");
        std::process::exit(2);
    }
    let db = std::path::PathBuf::from(&args[1]);
    let trace: i64 = args[2].parse().expect("trace id");
    let workers: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(model::DEFAULT_LOAD_WORKERS);
    let view_id = args.get(4).cloned().unwrap_or_else(|| "overview".into());
    let view2_id = args.get(5).cloned().unwrap_or_else(|| "caches".into());
    let store = store::Store::open(&db).expect("open store");
    let meta = store.trace_meta(trace).expect("meta");
    let views = store.metric_views(trace).expect("views");
    let cols = |id: &str| -> Vec<LaneSpec> {
        let v = views.iter().find(|v| v.id == id).expect("view");
        v.groups.iter().flat_map(|g| g.stats.iter().filter_map(|&i| g.lanes.get(i as usize)).map(|l| l.lane)).filter(|l| !model::is_mem_lane(l.metric_index)).collect()
    };
    let lanes1 = cols(&view_id);
    let lanes2 = cols(&view2_id);
    let passes: Vec<u32> = store.trace_detail(trace).expect("detail").passes.iter().map(|p| p.key).collect();
    let frames = store.trace_detail(trace).expect("detail").frames.len();
    println!(
        "trace {trace} ({}): {} passes × {frames} frames; view {view_id}: {} columns, view {view2_id}: {} columns; {workers} workers",
        meta.name,
        passes.len(),
        lanes1.len(),
        lanes2.len()
    );
    println!("stall candidates {:?}, checks {:?}", store.local_exact_candidates(trace).unwrap(), store.exact_checks(trace).unwrap());
    // the selected pass: the longest one
    let ps = store.pass_stats(trace, None, &[]).expect("pass stats");
    let sel = ps.iter().max_by(|a, b| a.duration_ns.median.total_cmp(&b.duration_ns.median)).map(|p| p.pass.key).unwrap();
    let sel2 = ps.iter().filter(|p| p.pass.key != sel).max_by(|a, b| a.duration_ns.median.total_cmp(&b.duration_ns.median)).map(|p| p.pass.key).unwrap();
    let req = |pass: u32, lanes: &[LaneSpec]| ExactRequest {
        frame_start: None,
        frame_end: None,
        window_start_ns: None,
        window_end_ns: None,
        groups: vec![
            ExactGroup { passes: vec![pass], lanes: lanes.to_vec(), ranges: vec![], tier: 0 },
            ExactGroup { passes: passes.clone(), lanes: lanes.to_vec(), ranges: vec![], tier: 1 },
        ],
    };
    let reader = store.try_clone().expect("reader");
    let mut lstore = store.try_clone().expect("loader");
    let factory = |cancel: Arc<AtomicBool>| -> ngfx_client::Result<Box<dyn McpCall + Send>> {
        let mut c = StdioClient::spawn(None)?;
        c.set_cancel(cancel);
        c.set_timeout(120_000);
        Ok(Box::new(c))
    };
    let complete = |pass: Option<u32>, lanes: &[LaneSpec], frames: Option<(u32, u32)>| -> (bool, u32, u32) {
        let st = reader.metric_pass_stats(trace, frames, lanes, &vec![false; lanes.len()]).expect("stats");
        let rows: Vec<&store::MetricPassStats> = st.iter().filter(|r| pass.is_none_or(|p| r.pass_key == p)).collect();
        let pending: u32 = rows.iter().flat_map(|r| r.pending.iter()).sum();
        let inst: u32 = rows.iter().flat_map(|r| r.instances.iter()).sum();
        (pending == 0, pending, inst)
    };
    let (_, p0, i0) = complete(None, &lanes1, None);
    println!("before: {p0} of {i0} cells×instances pending for {view_id}");
    let control = Arc::new(LoadControl::new(false));
    control.request_exact(req(sel, &lanes1));
    let t_start = Instant::now();
    std::thread::scope(|sc| {
        let ctl = Arc::clone(&control);
        let load = sc.spawn(move || {
            let opts = LoadOptions { workers, ..LoadOptions::default() };
            let mut last = String::new();
            let mut report = |phase: &str, _d: u64, _t: u64, msg: &str| {
                if phase != last {
                    println!("  [{:6.2} s] load phase {phase}: {msg}", t_start.elapsed().as_secs_f64());
                    last = phase.to_string();
                }
            };
            let r = load_metrics(&factory, &mut lstore, trace, &opts, &ctl, &mut report);
            match &r {
                Ok(rep) => println!(
                    "  [{:6.2} s] load ended: {} Nsight values, {} checks ({} failed)",
                    t_start.elapsed().as_secs_f64(),
                    rep.action_values_fetched,
                    rep.exact_checks,
                    rep.exact_checks_failed
                ),
                Err(e) => println!("  load ended: {e}"),
            }
            r
        });
        let wait = |what: &str, t0: Instant, pass: Option<u32>, lanes: &[LaneSpec], frames: Option<(u32, u32)>, limit: f64| -> Option<f64> {
            while t0.elapsed().as_secs_f64() < limit {
                let (ok, pending, inst) = complete(pass, lanes, frames);
                if ok {
                    let s = t0.elapsed().as_secs_f64();
                    println!("{what}: exact after {s:.2} s ({inst} instance values)");
                    return Some(s);
                }
                let _ = pending;
                std::thread::sleep(Duration::from_millis(20));
            }
            println!("{what}: not complete after {limit} s ({:?})", complete(pass, lanes, frames));
            None
        };
        // cold: the selected pass's columns, then the whole table
        wait(&format!("cold: selected pass {sel} × {} {view_id} columns", lanes1.len()), t_start, Some(sel), &lanes1, None, 120.0);
        wait(&format!("cold: every pass × {view_id} columns"), t_start, None, &lanes1, None, 600.0);
        // warm: another pass on another view
        let t1 = Instant::now();
        control.request_exact(req(sel2, &lanes2));
        wait(&format!("warm: selected pass {sel2} × {} {view2_id} columns", lanes2.len()), t1, Some(sel2), &lanes2, None, 120.0);
        // warm: a single cell of a third column set: the Selected range statistics of one lane
        let detail = lanes2.last().copied().map(|l| vec![l]).unwrap_or_default();
        let t2 = Instant::now();
        // as the UI sends it: the selection first, then the table still on screen (the newest request replaces the queue)
        let mut r3 = req(sel2, &lanes2);
        r3.groups.insert(0, ExactGroup { passes: vec![sel], lanes: detail.clone(), ranges: vec![], tier: 0 });
        control.request_exact(r3);
        wait(&format!("warm: pass {sel} × 1 lane (Selected range statistics)"), t2, Some(sel), &detail, None, 60.0);
        wait(&format!("warm: every pass × {view2_id} columns"), t1, None, &lanes2, None, 600.0);
        // a frame range's span (the Selection block) over the view's columns
        let fr = store.trace_detail(trace).unwrap().frames;
        let (a, b) = (fr[10].start_ns, fr[19].end_ns);
        let t3 = Instant::now();
        let mut r4 = req(sel2, &lanes2);
        r4.groups.insert(0, ExactGroup { passes: vec![], lanes: lanes1.clone(), ranges: vec![(a, b)], tier: 0 });
        control.request_exact(r4);
        loop {
            let pend = lanes1.iter().filter(|l| reader.exact_range_value(trace, l.metric_index, l.sub_index, a, b).unwrap().is_none()).count();
            if pend == 0 || t3.elapsed() > Duration::from_secs(60) {
                println!("warm: frames 10–19 span × {} lanes: {} pending after {:.2} s", lanes1.len(), pend, t3.elapsed().as_secs_f64());
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        control.cancel();
        let _ = load.join();
    });
    println!("checks after: {:?}", reader.exact_checks(trace).unwrap());

    // ---- direct Nsight reads vs what the store serves ----------------------------------------------------------
    let mut c = StdioClient::spawn(None).expect("ngfx-mcp");
    c.set_timeout(120_000);
    let tid = c.call("gpu_trace.open_trace", json!({"path": meta.path})).expect("open")["trace_id"].as_str().unwrap().to_string();
    let subs = reader.metric_subs(trace).unwrap();
    let name = |l: &LaneSpec| subs.iter().find(|r| r.metric_index == l.metric_index && r.sub_index == l.sub_index).map_or("?".into(), |r| format!("{} [{}]", r.metric_name, r.full_id));
    let detail = reader.trace_detail(trace).unwrap();
    let queue_of = |row: u32| detail.queues.iter().find(|q| q.row == row).map(|q| (q.device_index, q.queue_index)).unwrap();
    let acts = reader.actions(trace).unwrap();
    let mut checked = 0;
    let mut equal = 0;
    for l in lanes1.iter().chain(lanes2.iter()) {
        let frames_v = reader.metric_pass_frames(trace, sel, None, *l, false).unwrap();
        for f in frames_v.iter().filter(|f| [3u32, 57].contains(&f.frame)) {
            let a = acts.iter().find(|a| a.id == f.action_id).unwrap();
            let (d, q) = queue_of(a.queue_row);
            let sel = json!({"type": "queue_range", "device_index": d, "queue_index": q, "queue_range_kind": "actions", "queue_range_index": a.queue_range_index});
            let v = c.call("gpu_trace.get_metric_data", json!({"trace_id": tid, "query": "value", "metric_index": l.metric_index, "sub_metric_index": l.sub_index, "range_selector": sel}));
            let nsight = v.ok().and_then(|p| p["value"].as_f64());
            let rate = reader.metric_stall_scale(trace).unwrap().rate_factor;
            let want = nsight.map(|x| model::lane_action_value(l, x, a.end_ns - a.start_ns, rate));
            checked += 1;
            let local = l.sub_index == 0 && reader.local_exact_metrics(trace).unwrap().contains(&l.metric_index);
            let (same, how) = match (want, f.value) {
                (Some(x), Some(y)) if x == y => (true, "EQUAL".to_string()),
                (Some(x), Some(y)) => {
                    let rel = (x - y).abs() / x.abs().max(y.abs());
                    // a stall metric computed from the f32 samples: equal to Nsight within f32 rounding
                    let ok = rel <= 1e-12 || (local && rel <= model::LOCAL_EXACT_REL_TOLERANCE);
                    (ok, format!("{} (rel {rel:.1e}{})", if ok { "EQUAL" } else { "DIFFERENT" }, if local { ", local stall" } else { "" }))
                }
                (None, None) => (true, "EQUAL (no value)".into()),
                (Some(x), None) if x == 0.0 => (true, "EQUAL (0/0 = no value)".into()), // a ratio's 0/0 is stored as no value
                _ => (false, "DIFFERENT".into()),
            };
            equal += usize::from(same);
            println!("pass {} frame {} {}: Nsight {:?} -> lane {:?}, shown {:?} {how}", a.pass_key, f.frame, name(l), nsight, want, f.value);
        }
    }
    let fr = &detail.frames;
    let (a, b) = (fr[10].start_ns, fr[19].end_ns);
    for l in &lanes1 {
        let r = json!({"type": "time_range", "start_ns": a.floor() as u64, "end_ns": b.ceil() as u64});
        let v = c.call("gpu_trace.get_metric_data", json!({"trace_id": tid, "query": "value", "metric_index": l.metric_index, "sub_metric_index": l.sub_index, "range_selector": r}));
        let nsight = v.ok().and_then(|p| p["value"].as_f64());
        let shown = reader.exact_range_value(trace, l.metric_index, l.sub_index, a, b).unwrap();
        checked += 1;
        let same = shown.is_some_and(|s| s == nsight || (s.is_none() && nsight == Some(0.0)) || s.zip(nsight).is_some_and(|(x, y)| (x - y).abs() <= 1e-9 * x.abs().max(y.abs())));
        equal += usize::from(same);
        println!("frames 10-19 {}: Nsight {:?}, stored {:?} {}", name(l), nsight, shown, if same { "EQUAL" } else { "DIFFERENT" });
    }
    println!("direct check: {equal} of {checked} equal");
}
