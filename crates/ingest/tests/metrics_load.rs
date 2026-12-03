//! All-metrics load (roadmap item 4) against a synthetic ngfx-mcp: priority order, sub-metric factors and their
//! clock-domain checks, reuse of stored samples, resumability after cancel, on-demand windows.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ingest::metrics_load::{LoadControl, LoadOptions, PAGE_SAMPLES, RamProbe, load_metrics};
use model::*;
use ngfx_client::McpCall;
use serde_json::{Value, json};
use store::Store;

/// Grid: N samples of 100 ns from 0.
const N: u32 = 25_000;
const DT: f64 = 100.0;
const FRAMES: u32 = 10;

const ENGINE3D: u32 = 0; // fe__ → SYS clock
const ENGINE2D: u32 = 1; // catalog max 0 → never fetched
const VRAM: u32 = 7; // dram__ → DRAM clock
const MISLABEL: u32 = 50; // gpu__ prefix (SYS) but really counted on the DRAM clock
const HIT: u32 = 91; // ratio: 0 = no data
const SHORT: u32 = 60; // series ends 500 samples before the grid
const GPCF: u32 = 319;
const SYSF: u32 = 320;
const L2F: u32 = 321;
const DRAMF: u32 = 322;

fn mhz(m: u32, i: u32) -> f64 {
    match m {
        GPCF => 2000.0,
        SYSF => 1000.0 + f64::from(i % 7) * 50.0,
        L2F => 1800.0 + f64::from(i % 3) * 10.0,
        DRAMF => 14000.0 + f64::from(i % 5) * 300.0,
        _ => unreachable!(),
    }
}

fn cycles(m: u32, i: u32) -> f64 {
    mhz(m, i) * DT / 1000.0
}

/// Base (sub-metric 0) value of sample i.
fn base(m: u32, i: u32) -> f64 {
    match m {
        ENGINE3D => f64::from((i * 7) % 100),
        ENGINE2D => 0.0,
        VRAM => 10.0 + f64::from(i % 50),
        MISLABEL => f64::from((i * 3) % 40),
        HIT => {
            if i % 4 == 0 {
                0.0
            } else {
                50.0 + f64::from(i % 10)
            }
        }
        SHORT => 1.0 + f64::from(i % 3),
        GPCF | SYSF | L2F | DRAMF => mhz(m, i),
        _ => unreachable!(),
    }
}

/// Sub-metric value of sample i (and the clock of its counts).
fn sub_value(m: u32, sub: u32, i: u32) -> f64 {
    if sub == 0 {
        return base(m, i);
    }
    match (m, sub) {
        (ENGINE3D, 1) => base(m, i) / 100.0 * cycles(SYSF, i),
        (VRAM, 1) => base(m, i) / 100.0 * 32.0 * cycles(DRAMF, i),
        (VRAM, 2) => base(m, i) / 100.0 * 32.0 * cycles(DRAMF, i) / DT,
        (MISLABEL, 1) => base(m, i) / 100.0 * 4.0 * cycles(DRAMF, i),
        (GPCF | SYSF | L2F | DRAMF, 1) => cycles(m, i),
        _ => 0.0,
    }
}

fn series_len(m: u32) -> u32 {
    if m == SHORT { N - 500 } else { N }
}

fn catalog() -> Vec<Value> {
    let sm = |i: u32, name: &str, id: &str, max: f64| json!({"sub_metric_index": i, "name": name, "full_id": id, "max_value": max});
    vec![
        json!({"metric_index": ENGINE3D, "name": "3D Engine Activity", "sub_metrics": [
            sm(0, "Throughput %", "fe__cycles_active_3d.avg.pct_of_peak_sustained_elapsed", 100.0), sm(1, "Cycles", "fe__cycles_active_3d.sum", 10.0)]}),
        json!({"metric_index": ENGINE2D, "name": "2D Engine Activity", "sub_metrics": [
            sm(0, "Throughput %", "fe__cycles_active_2d.avg.pct_of_peak_sustained_elapsed", 100.0), sm(1, "Cycles", "fe__cycles_active_2d.sum", 0.0)]}),
        json!({"metric_index": VRAM, "name": "VRAM Total Bandwidth", "sub_metrics": [
            sm(0, "Throughput %", "dram__sectors.avg.pct_of_peak_sustained_elapsed", 100.0), sm(1, "Bytes", "dram__sectors.sum", 1e6),
            sm(2, "GB/s", "dram__sectors.sum.per_second", 900.0)]}),
        json!({"metric_index": MISLABEL, "name": "Copy Engine Bytes", "sub_metrics": [
            sm(0, "Throughput %", "gpu__copy_bytes.avg.pct_of_peak_sustained_elapsed", 100.0), sm(1, "Bytes", "gpu__copy_bytes.sum", 1e6)]}),
        json!({"metric_index": SHORT, "name": "SM Warps Launched", "sub_metrics": [
            sm(0, "Warps", "sm__warps_launched.sum", 3.0)]}),
        json!({"metric_index": HIT, "name": "VidL2 Sector Hit-Rate", "sub_metrics": [
            sm(0, "Ratio %", "lts__average_t_sector_hit_rate_realtime.pct", 100.0)]}),
        json!({"metric_index": GPCF, "name": "GPC Frequency", "sub_metrics": [sm(0, "MHz", "gpc__cycles_elapsed.avg.per_second", 2000.0), sm(1, "Cycles", "gpc__cycles_elapsed.avg", 200.0)]}),
        json!({"metric_index": SYSF, "name": "SYS Frequency", "sub_metrics": [sm(0, "MHz", "sys__cycles_elapsed.avg.per_second", 1300.0), sm(1, "Cycles", "sys__cycles_elapsed.avg", 130.0)]}),
        json!({"metric_index": L2F, "name": "VidL2 Frequency", "sub_metrics": [sm(0, "MHz", "lts__cycles_elapsed.avg.per_second", 1820.0), sm(1, "Cycles", "lts__cycles_elapsed.avg", 182.0)]}),
        json!({"metric_index": DRAMF, "name": "VRAM Frequency", "sub_metrics": [sm(0, "MHz", "dram__cycles_elapsed.avg.per_second", 15200.0), sm(1, "Cycles", "dram__cycles_elapsed.avg", 1520.0)]}),
    ]
}

/// Range aggregate of a sub-metric over [i0, i1) the way Nsight reports it.
fn aggregate(m: u32, sub: u32, i0: u32, i1: u32) -> f64 {
    let i1 = i1.min(series_len(m));
    let d = f64::from(i1 - i0) * DT;
    let cat = catalog();
    let id = cat.iter().find(|c| c["metric_index"] == m).unwrap()["sub_metrics"][sub as usize]["full_id"].as_str().unwrap().to_string();
    match sub_kind(&id) {
        SubKind::Count => (i0..i1).map(|i| sub_value(m, sub, i)).sum(),
        SubKind::PerTime if m >= GPCF => (i0..i1).map(|i| cycles(m, i)).sum::<f64>() / d * 1000.0,
        SubKind::PerTime => (i0..i1).map(|i| sub_value(m, sub, i) * DT).sum::<f64>() / d,
        SubKind::PerCycle => {
            // cycle-weighted mean in the counter's real clock domain
            let clk = match m {
                ENGINE3D => SYSF,
                _ => DRAMF,
            };
            let w: f64 = (i0..i1).map(|i| cycles(clk, i)).sum();
            (i0..i1).map(|i| base(m, i) * cycles(clk, i)).sum::<f64>() / w
        }
        _ => f64::NAN,
    }
}

#[derive(Default)]
struct Log {
    /// (metric, sub, offset, limit) of every samples call.
    samples: Vec<(u32, u32, u32, u32)>,
    opens: usize,
    /// Cancel once this many samples calls were answered.
    cancel_after: Option<usize>,
    /// Called with the number of samples calls answered so far (e.g. to send a new request mid-load).
    on_samples: Option<Box<dyn Fn(usize) + Send>>,
}

struct Synth {
    log: Arc<Mutex<Log>>,
    cancel: Arc<AtomicBool>,
}

impl McpCall for Synth {
    fn call(&mut self, tool: &str, a: Value) -> ngfx_client::Result<Value> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(ngfx_client::Error::Cancelled);
        }
        let g = |k: &str| a.get(k).and_then(Value::as_u64).unwrap_or(0) as u32;
        match tool {
            "gpu_trace.open_trace" => {
                self.log.lock().unwrap().opens += 1;
                Ok(json!({"trace_id": "t-1"}))
            }
            "gpu_trace.get_metric_catalog" => {
                let c = catalog();
                let (o, l) = (g("offset") as usize, g("limit") as usize);
                Ok(json!({"total": c.len(), "records": c.into_iter().skip(o).take(l).collect::<Vec<_>>()}))
            }
            "gpu_trace.get_metric_data" => match a["query"].as_str().unwrap() {
                "sample_timings" => {
                    let (o, l) = (g("offset"), g("limit"));
                    let recs: Vec<Value> = (o..(o + l).min(N))
                        .map(|i| json!({"sample_index": i, "time_range": {"start_ns": f64::from(i) * DT, "end_ns": f64::from(i + 1) * DT}}))
                        .collect();
                    Ok(json!({"total": N, "records": recs}))
                }
                "value" => {
                    let (m, sub) = (g("metric_index"), g("sub_metric_index"));
                    let end = a["range_selector"]["end_ns"].as_f64().unwrap();
                    Ok(json!({"value": aggregate(m, sub, 0, ((end / DT) as u32).min(N))}))
                }
                "samples" => {
                    let (m, sub, o, l) = (g("metric_index"), g("sub_metric_index"), g("offset"), g("limit"));
                    let total = series_len(m);
                    let recs: Vec<Value> = (o..(o + l).min(total))
                        .map(|i| json!({"sample_index": i, "time_range": {"start_ns": f64::from(i) * DT, "end_ns": f64::from(i + 1) * DT}, "value": sub_value(m, sub, i)}))
                        .collect();
                    let mut log = self.log.lock().unwrap();
                    log.samples.push((m, sub, o, l));
                    if log.cancel_after.is_some_and(|n| log.samples.len() >= n) {
                        self.cancel.store(true, Ordering::SeqCst);
                    }
                    if let Some(f) = &log.on_samples {
                        f(log.samples.len());
                    }
                    Ok(json!({"total": total, "records": recs}))
                }
                q => panic!("query {q}"),
            },
            t => panic!("tool {t}"),
        }
    }
}

fn setup() -> (Store, TraceId) {
    let mut st = Store::open_in_memory().unwrap();
    let meta = TraceMeta {
        id: -1,
        path: "C:/traces/synth.ngfx-gputrace".into(),
        name: "synth".into(),
        imported_at_ms: 1,
        app_name: None,
        gpu_name: None,
        gpu_clocks: None,
        metric_set: Some("Top-Level Triage".into()),
        sample_interval_ns: Some(DT),
        warp_sampling_interval: None,
        pm_bandwidth_mb: None,
        duration_ns: f64::from(N) * DT,
        frame_count: FRAMES,
        action_count: 0,
        metric_coverage_end_ns: None,
        frame_source: "api".into(),
        warnings: vec![],
        analysis: AnalysisState::default(),
        screenshot_count: None,
        collect_screenshot: None,
    };
    let id = st.create_trace(&meta).unwrap();
    let fl = f64::from(N) * DT / f64::from(FRAMES);
    let frames: Vec<Frame> = (0..FRAMES).map(|k| Frame { index: k, start_ns: f64::from(k) * fl, end_ns: f64::from(k + 1) * fl }).collect();
    st.insert_frames(id, &frames).unwrap();
    (st, id)
}

/// Default window: the first 4 frames = samples [0, 10,000).
const WINDOW: u32 = 4 * N / FRAMES;

fn run(st: &mut Store, id: TraceId, log: &Arc<Mutex<Log>>, workers: usize, control: &LoadControl, idle: Duration) -> ingest::Result<ingest::metrics_load::LoadReport> {
    let lg = Arc::clone(log);
    let factory = move |cancel: Arc<AtomicBool>| -> ngfx_client::Result<Box<dyn McpCall + Send>> { Ok(Box::new(Synth { log: Arc::clone(&lg), cancel })) };
    let opts = LoadOptions { workers, idle_exit: idle, recheck: false, ..LoadOptions::default() };
    load_metrics(&factory, st, id, &opts, control, &mut |_, _, _, _| {})
}

fn lane(st: &Store, id: TraceId, m: u32, sub: u32, i0: u32, i1: u32) -> Vec<f32> {
    let spec = LaneSpec { metric_index: m, sub_index: sub, scale: LaneScale::None };
    let b = st.metric_lanes(id, &[spec], f64::from(i0) * DT, f64::from(i1) * DT, i1 - i0).unwrap();
    let h = CATEGORY_ENVELOPE_HEADER_BYTES;
    (0..(i1 - i0) as usize).map(|k| f32::from_le_bytes(b[h + (k * 3 + 1) * 4..h + (k * 3 + 2) * 4].try_into().unwrap())).collect()
}

/// The source flag of a single lane (`model::pack_metric_lanes_ext` trailer).
fn lane_flags(st: &Store, id: TraceId, m: u32, sub: u32, i0: u32, i1: u32) -> u8 {
    let spec = LaneSpec { metric_index: m, sub_index: sub, scale: LaneScale::None };
    let b = st.metric_lanes(id, &[spec], f64::from(i0) * DT, f64::from(i1) * DT, i1 - i0).unwrap();
    *b.last().unwrap()
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-4 * b.abs().max(1.0)
}

#[test]
fn full_load_window_first_derived_subs_and_checks() {
    let (mut st, id) = setup();
    let log = Arc::new(Mutex::new(Log::default()));
    let r = run(&mut st, id, &log, 1, &LoadControl::new(true), Duration::from_millis(100)).unwrap();
    assert!(r.complete, "{r:?}");
    assert_eq!(r.grid_samples, N);
    assert_eq!(r.series_zero, 1, "2D engine: catalog max 0");
    assert_eq!(r.series_failed, 0);
    let l = log.lock().unwrap();
    assert!(!l.samples.iter().any(|s| s.0 == ENGINE2D), "a zero series is never fetched");
    // with one worker: every window page before any other base page, clocks first
    let base: Vec<_> = l.samples.iter().filter(|s| s.1 == 0).collect();
    let last_window = base.iter().rposition(|s| s.2 < WINDOW).unwrap();
    let first_rest = base.iter().position(|s| s.2 >= WINDOW).unwrap();
    assert!(last_window < first_rest, "window pages first: {base:?}");
    assert!([GPCF, SYSF, L2F, DRAMF].contains(&base[0].0), "the clocks come first");
    // each base sample fetched exactly once
    let fetched: u64 = base.iter().map(|s| u64::from(s.3.min(series_len(s.0).saturating_sub(s.2)))).sum();
    let needed: u64 = [ENGINE3D, VRAM, MISLABEL, HIT, SHORT, GPCF, SYSF, L2F, DRAMF].iter().map(|&m| u64::from(series_len(m))).sum();
    assert_eq!(fetched, needed);
    assert!(base.iter().all(|s| s.3 <= PAGE_SAMPLES));
    // checks fetched one page of the cycle-derived sub-metrics
    let checks: HashSet<(u32, u32)> = l.samples.iter().filter(|s| s.1 > 0).map(|s| (s.0, s.1)).collect();
    assert!(checks.contains(&(VRAM, 1)) && checks.contains(&(MISLABEL, 1)) && checks.contains(&(ENGINE3D, 1)));
    drop(l);

    // derivations: exact, the mislabelled counter moved to the DRAM clock by its check
    let subs = st.metric_subs(id).unwrap();
    let d = |m: u32, s: u32| subs.iter().find(|r| r.metric_index == m && r.sub_index == s).unwrap().derivation;
    assert_eq!(d(ENGINE3D, 1).unwrap().domain, Some(ClockDomain::Sys));
    assert_eq!(d(VRAM, 1).unwrap().domain, Some(ClockDomain::Dram));
    assert_eq!(d(MISLABEL, 1).unwrap().domain, Some(ClockDomain::Dram), "check picks the clock that fits");
    let vram = lane(&st, id, VRAM, 1, 12_000, 12_400);
    for (k, v) in vram.iter().enumerate() {
        assert!(close(f64::from(*v), sub_value(VRAM, 1, 12_000 + k as u32)), "VRAM bytes at {k}: {v}");
    }
    let gbs = lane(&st, id, VRAM, 2, 100, 140);
    assert!(gbs.iter().enumerate().all(|(k, v)| close(f64::from(*v), sub_value(VRAM, 2, 100 + k as u32))));
    let mis = lane(&st, id, MISLABEL, 1, 20_000, 20_100);
    assert!(mis.iter().enumerate().all(|(k, v)| close(f64::from(*v), sub_value(MISLABEL, 1, 20_000 + k as u32))));
    // ratio zeros are no data; the short series has no sample past its end (and is done)
    let hit = lane(&st, id, HIT, 0, 0, 8);
    assert!(hit[0].is_nan() && hit[4].is_nan() && close(f64::from(hit[1]), 51.0));
    let short = lane(&st, id, SHORT, 0, N - 510, N);
    assert!(short[..10].iter().all(|v| v.is_finite()) && short[10..].iter().all(|v| v.is_nan()));
    let series = st.metric_series(id).unwrap();
    assert!(series.iter().all(|r| matches!(r.state, SeriesState::Done | SeriesState::Zero)), "{series:?}");

    // a second run has nothing to fetch
    let before = log.lock().unwrap().samples.len();
    let r2 = run(&mut st, id, &log, 2, &LoadControl::new(true), Duration::from_millis(100)).unwrap();
    assert!(r2.complete);
    let after: Vec<_> = log.lock().unwrap().samples[before..].iter().filter(|s| s.1 == 0).copied().collect();
    assert!(after.is_empty(), "{after:?}");
}

#[test]
fn cancel_then_resume_fetches_each_page_once() {
    let (mut st, id) = setup();
    let log = Arc::new(Mutex::new(Log { cancel_after: Some(9), ..Log::default() }));
    let control = LoadControl::new(true);
    let r = run(&mut st, id, &log, 3, &control, Duration::from_millis(100));
    assert!(matches!(r, Err(ingest::Error::Cancelled)), "{r:?}");
    let stored: u64 = st.metric_series(id).unwrap().iter().filter(|r| r.state != SeriesState::Zero).map(|r| r.coverage.len()).sum();
    assert!(stored > 0, "pages stored before the cancel stay");
    let first: Vec<_> = log.lock().unwrap().samples.clone();
    log.lock().unwrap().cancel_after = None;
    let r = run(&mut st, id, &log, 3, &LoadControl::new(true), Duration::from_millis(100)).unwrap();
    assert!(r.complete, "{r:?}");
    let l = log.lock().unwrap();
    let second = &l.samples[first.len()..];
    // nothing stored before the cancel is fetched again
    let fetched2: u64 = second.iter().filter(|s| s.1 == 0).map(|s| u64::from(s.3.min(series_len(s.0).saturating_sub(s.2)))).sum();
    let needed: u64 = [ENGINE3D, VRAM, MISLABEL, HIT, SHORT, GPCF, SYSF, L2F, DRAMF].iter().map(|&m| u64::from(series_len(m))).sum();
    assert_eq!(fetched2 + stored, needed, "resume fetches exactly what is missing");
    // values intact across the two runs
    let v = lane(&st, id, ENGINE3D, 0, 0, N);
    assert!(v.iter().enumerate().all(|(i, x)| close(f64::from(*x), base(ENGINE3D, i as u32))));
}

#[test]
fn window_requests_merge_and_reuse_import_samples() {
    let (mut st, id) = setup();
    // the analysis already stored VRAM over [0, 2,000 ns) = samples [0, 20) in `samples`? Reuse goes through
    // copy_samples_to_metric_values, covered by the store tests; here a window-only load fetches what is asked.
    let log = Arc::new(Mutex::new(Log::default()));
    let control = LoadControl::new(false);
    control.request_window(vec![VRAM, ENGINE2D], 1_000.0 * DT, 1_500.0 * DT);
    control.request_window(vec![VRAM], 1_400.0 * DT, 2_000.0 * DT);
    let r = run(&mut st, id, &log, 2, &control, Duration::from_millis(300)).unwrap();
    assert!(!r.complete);
    let series = st.metric_series(id).unwrap();
    let vram = series.iter().find(|r| r.metric_index == VRAM).unwrap();
    assert_eq!(vram.coverage, Coverage(vec![(1_000, 2_000)]), "two overlapping windows → one stored interval");
    assert_eq!(vram.state, SeriesState::Partial);
    assert!(!log.lock().unwrap().samples.iter().any(|s| s.0 == ENGINE2D));
    let others: Vec<_> = log.lock().unwrap().samples.iter().filter(|s| s.1 == 0 && s.0 != VRAM && ![GPCF, SYSF, L2F, DRAMF].contains(&s.0)).copied().collect();
    assert!(others.is_empty(), "only the requested metric (and the clocks of its span): {others:?}");
    let dram = st.metric_series(id).unwrap().into_iter().find(|r| r.metric_index == DRAMF).unwrap();
    assert!(dram.coverage.covers(1_000, 2_000), "the clocks of the window, for the cycle-derived sub-metrics");
    assert!(!ingest::metrics_load::window_pending(&st, id, &[VRAM], 1_000.0 * DT, 2_000.0 * DT).unwrap(), "stored: nothing pending");
    assert!(ingest::metrics_load::window_pending(&st, id, &[VRAM], 0.0, 2_000.0 * DT).unwrap(), "part missing: pending");
    // inside the window: samples; outside it: the bucket means of the idle pass (the other views' buckets once the
    // requests are served), flagged as such in the trailer, never a fake 0
    let v = lane(&st, id, VRAM, 0, 990, 1_010);
    assert!(v[10..].iter().all(|x| x.is_finite()));
    assert!(st.metric_bucket_rows(id).unwrap() > 0, "idle: the views' buckets are fetched");
    assert_eq!(lane_flags(&st, id, VRAM, 0, 990, 1_010), model::LANE_FROM_SAMPLES | model::LANE_FROM_BUCKETS);
    assert!(v[..10].iter().all(|x| x.is_finite()), "before the window: bucket means");
    // a later full load fetches only the rest of VRAM
    let before = log.lock().unwrap().samples.len();
    let r = run(&mut st, id, &log, 2, &LoadControl::new(true), Duration::from_millis(100)).unwrap();
    assert!(r.complete);
    let vram_pages: u64 =
        log.lock().unwrap().samples[before..].iter().filter(|s| s.0 == VRAM && s.1 == 0).map(|s| u64::from(s.3)).sum();
    assert_eq!(vram_pages, u64::from(N - 1_000));
}

#[test]
fn a_new_view_drops_the_queued_pages_of_the_old_one() {
    let (mut st, id) = setup();
    let control = Arc::new(LoadControl::new(false));
    // zoomed out: the whole trace of three metrics (9 pages of 10,000 samples) ...
    control.request_window(vec![VRAM, ENGINE3D, HIT], 0.0, f64::from(N) * DT);
    // ... then, after the first page, a zoom-in on [0, 500) samples
    let c2 = Arc::clone(&control);
    let log = Arc::new(Mutex::new(Log {
        on_samples: Some(Box::new(move |n| {
            if n == 1 {
                c2.request_window(vec![VRAM, ENGINE3D, HIT], 0.0, 500.0 * DT);
            }
        })),
        ..Log::default()
    }));
    run(&mut st, id, &log, 1, &control, Duration::from_millis(300)).unwrap();
    let calls = log.lock().unwrap().samples.clone();
    let beyond = calls.iter().filter(|s| s.1 == 0 && s.2 >= 10_000).count();
    assert!(beyond <= 1, "pages the view left are not fetched (at most the one a worker already took): {calls:?}");
    // the zoomed-in span of every metric is stored
    for m in [VRAM, ENGINE3D, HIT] {
        let r = st.metric_series(id).unwrap().into_iter().find(|r| r.metric_index == m).unwrap();
        assert!(r.coverage.covers(0, 500), "{m}: {:?}", r.coverage);
    }
}

/// Every metric of the real Blackwell catalog (rt_scene, 363 metrics / 718 sub-metrics of "Top-Level Triage") has a
/// home group other than the "other" fallback, and appears as a lane of some view.
#[test]
fn rt_scene_catalog_every_metric_has_a_view() {
    let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp/rt_scene.jsonl.gz");
    let mut rp = ngfx_client::Replayer::open(&p).unwrap();
    let page = rp
        .call("gpu_trace.get_metric_catalog", json!({"trace_id": "x", "query": "metrics", "offset": 0, "limit": 1000}))
        .unwrap();
    let recs = page["records"].as_array().unwrap();
    assert_eq!(recs.len(), 363);
    let mut rows = Vec::new();
    for r in recs {
        let m = r["metric_index"].as_u64().unwrap() as u32;
        let name = r["name"].as_str().unwrap();
        for s in r["sub_metrics"].as_array().unwrap() {
            let si = s["sub_metric_index"].as_u64().unwrap() as u32;
            rows.push(store::MetricSubRow {
                metric_index: m,
                sub_index: si,
                metric_name: name.into(),
                description: String::new(),
                name: s["name"].as_str().unwrap().into(),
                full_id: s["full_id"].as_str().unwrap().into(),
                multiplier: None,
                max_value: s["max_value"].as_f64(),
                derivation: (si == 0).then_some(Derivation::IDENTITY),
                check_error: None,
            });
        }
    }
    assert_eq!(rows.len(), 718);
    let cat = store::catalog_from_rows(&rows, &std::collections::HashMap::new(), 0);
    let other: Vec<&str> = cat.iter().filter(|m| m.group == "other").map(|m| m.name.as_str()).collect();
    assert!(other.is_empty(), "metrics without a home group: {other:?}");
    let views = build_views(&cat, &StallScale::default(), &|_, _| None);
    let shown: HashSet<u32> = views.iter().flat_map(|v| &v.groups).flat_map(|g| &g.lanes).map(|l| l.lane.metric_index).collect();
    let missing: Vec<&str> = cat.iter().filter(|m| !shown.contains(&m.metric_index)).map(|m| m.name.as_str()).collect();
    assert!(missing.is_empty(), "metrics in no view: {missing:?}");
    // every lane says what its % is of
    for l in views.iter().flat_map(|v| &v.groups).flat_map(|g| &g.lanes) {
        assert!(l.unit != "%" && !l.unit.is_empty(), "{}: unit {:?}", l.metric_name, l.unit);
    }
    eprintln!("views: {}", views.iter().map(|v| format!("{} {} groups {} lanes", v.id, v.groups.len(), v.groups.iter().map(|g| g.lanes.len()).sum::<usize>())).collect::<Vec<_>>().join(", "));
}

/// The RAM floor: available RAM under 6 GiB retires workers down to one (each after its page); once the room is
/// back a retired worker returns. The load still fetches every page exactly once.
#[test]
fn low_ram_retires_workers_and_brings_them_back() {
    let (mut st, id) = setup();
    // ≈ 10 ms per page so the load lasts long enough for the probe
    let log = Arc::new(Mutex::new(Log { on_samples: Some(Box::new(|_| std::thread::sleep(Duration::from_millis(10)))), ..Log::default() }));
    let lg = Arc::clone(&log);
    let factory = move |cancel: Arc<AtomicBool>| -> ngfx_client::Result<Box<dyn McpCall + Send>> { Ok(Box::new(Synth { log: Arc::clone(&lg), cancel })) };
    const G: u64 = 1 << 30;
    // 2 GiB available for the first 8 polls (another process grabbed RAM), then 40 GiB
    let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let probe = RamProbe(Arc::new(move || Some(if polls.fetch_add(1, Ordering::SeqCst) < 8 { 2 * G } else { 40 * G })));
    let opts = LoadOptions {
        workers: 3,
        ram: Some(probe),
        ram_poll: Duration::from_millis(5),
        ram_change_interval: Duration::from_millis(10),
        ram_readd_after: Duration::from_millis(80),
        idle_exit: Duration::from_millis(100),
        ..LoadOptions::default()
    };
    let r = load_metrics(&factory, &mut st, id, &opts, &LoadControl::new(true), &mut |_, _, _, _| {}).unwrap();
    assert!(r.complete, "{r:?}");
    assert_eq!(r.workers, 3);
    assert_eq!(r.workers_retired, 2, "3 -> 1 while RAM is low, never below one: {r:?}");
    assert!(r.workers_readded >= 1, "back once the room returned: {r:?}");
    assert_eq!(r.min_free_ram, Some(2 * G));
    let l = log.lock().unwrap();
    assert_eq!(l.opens, 3 + r.workers_readded, "a returning worker reopens the trace");
    let fetched: u64 = l.samples.iter().filter(|s| s.1 == 0).map(|s| u64::from(s.3.min(series_len(s.0).saturating_sub(s.2)))).sum();
    let needed: u64 = [ENGINE3D, VRAM, MISLABEL, HIT, SHORT, GPCF, SYSF, L2F, DRAMF].iter().map(|&m| u64::from(series_len(m))).sum();
    assert_eq!(fetched, needed, "no page fetched twice or lost");
}

/// A sub-metric derived with a clock's cycles is not served by its base series alone (the clock may not be stored):
/// a view asks for its buckets even when sub-metric 0 is fully stored, and a request with nothing to fetch is said so
/// before any worker starts.
#[test]
fn cycle_derived_sub_gets_buckets_when_its_base_is_stored() {
    let (mut st, id) = setup();
    let log = Arc::new(Mutex::new(Log::default()));
    // VRAM's base series stored over the whole grid, not the DRAM clock
    let control = LoadControl::new(false);
    control.request_window(vec![VRAM], 0.0, f64::from(N) * DT);
    let lanes = |sub: u32| vec![LaneSpec { metric_index: VRAM, sub_index: sub, scale: LaneScale::None }];
    let req = |sub: u32| ingest::buckets::BucketRequest { lanes: lanes(sub), t0: 0.0, t1: f64::from(N) * DT, want: 256 };
    control.request_buckets(req(1));
    run(&mut st, id, &log, 2, &control, Duration::from_millis(300)).unwrap();
    let vram = st.metric_series(id).unwrap().into_iter().find(|r| r.metric_index == VRAM).unwrap();
    assert_eq!(vram.state, SeriesState::Done);
    assert!(!ingest::metrics_load::view_buckets_pending(&st, id, &req(0)).unwrap(), "sub-metric 0: its samples serve it");
    assert!(st.metric_bucket_series(id).unwrap().iter().any(|b| b.metric_index == VRAM && b.sub_index == 1), "the cycle-derived sub-metric got buckets");
    assert!(!ingest::metrics_load::view_buckets_pending(&st, id, &req(1)).unwrap(), "fetched: nothing pending");
    assert_ne!(lane_flags(&st, id, VRAM, 1, 0, N) & model::LANE_FROM_BUCKETS | lane_flags(&st, id, VRAM, 1, 0, N) & model::LANE_FROM_SAMPLES, 0, "VRAM bytes have a source");
    // a known-zero series: its cycle-derived sub-metric is 0 everywhere (whatever its clock's coverage), not missing
    assert!(lane(&st, id, ENGINE2D, 1, 0, 200).iter().all(|v| *v == 0.0), "{:?}", &lane(&st, id, ENGINE2D, 1, 0, 200)[..4]);
}

/// Requests that queue nothing (an already stored window, a focus change), repeated as the UI does on each pan, zoom
/// or progress event, do not keep a window-only load (and its ngfx-mcp workers) alive past its idle exit.
#[test]
fn repeated_requests_with_nothing_to_fetch_do_not_keep_the_load_alive() {
    let (mut st, id) = setup();
    let log = Arc::new(Mutex::new(Log::default()));
    let control = Arc::new(LoadControl::new(false));
    control.request_window(vec![VRAM], 1_000.0 * DT, 1_500.0 * DT);
    let stop = Arc::new(AtomicBool::new(false));
    let pinger = {
        let (control, stop) = (Arc::clone(&control), Arc::clone(&stop));
        std::thread::spawn(move || {
            let t = std::time::Instant::now();
            while !stop.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(20) {
                control.request_window(vec![VRAM], 1_000.0 * DT, 1_500.0 * DT);
                control.set_focus(vec![VRAM]);
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let t = std::time::Instant::now();
    let r = run(&mut st, id, &log, 2, &control, Duration::from_millis(300));
    let took = t.elapsed();
    stop.store(true, Ordering::SeqCst);
    pinger.join().unwrap();
    r.unwrap();
    assert!(took < Duration::from_secs(10), "the load ended {took:?} after start despite nothing left to fetch");
    let vram = st.metric_series(id).unwrap().into_iter().find(|r| r.metric_index == VRAM).unwrap();
    assert!(vram.coverage.covers(1_000, 1_500), "the window itself was fetched");
}
