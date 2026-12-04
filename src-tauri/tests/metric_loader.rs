//! The metric load lane (roadmap item 4) through the `Backend`: one ngfx-mcp process at a time (a job stops the
//! running load, which resumes after it; loads run one at a time, the view's trace first), a load can be cancelled
//! and resumed, joins on-demand windows, and a second full load waits for the first.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hodr_profiler_lib::backend::Backend;
use hodr_profiler_lib::db::{Db, DbSlot};
use hodr_profiler_lib::jobs::{Emitter, JobEvent, JobMcp, JobSpec, McpFactory};
use hodr_profiler_lib::settings::Settings;
use model::{AnalysisState, Frame, ImportOptions, JobDone, TraceMeta};
use ngfx_client::McpCall;
use serde_json::{Value, json};

const N: u64 = 30_000;
const DT: f64 = 100.0;

/// A tiny ngfx-mcp: two metrics (VRAM % of peak with a Bytes sub-metric, the VRAM clock) on an N-sample grid.
/// Each samples call sleeps `delay_ms`; imports are refused. Counts the instances alive (one ngfx-mcp at a time).
struct Synth {
    delay_ms: u64,
    calls: Arc<AtomicUsize>,
    samples: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
    alive: Arc<AtomicUsize>,
}

impl Drop for Synth {
    fn drop(&mut self) {
        self.alive.fetch_sub(1, Ordering::SeqCst);
    }
}

impl McpCall for Synth {
    fn call(&mut self, tool: &str, a: Value) -> ngfx_client::Result<Value> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let g = |k: &str| a.get(k).and_then(Value::as_u64).unwrap_or(0);
        match (tool, a.get("query").and_then(Value::as_str)) {
            ("gpu_trace.open_trace", _) if a["path"].as_str().is_some_and(|p| p.contains("synth")) => Ok(json!({"trace_id": "t"})),
            ("gpu_trace.open_trace", _) => Err(ngfx_client::Error::Tool { code: "no".into(), message: "not a trace".into(), payload: Value::Null }),
            ("gpu_trace.get_metric_catalog", _) => Ok(json!({"total": 2, "records": [
                {"metric_index": 7, "name": "VRAM Total Bandwidth", "sub_metrics": [
                    {"sub_metric_index": 0, "name": "Throughput %", "full_id": "dram__sectors.avg.pct_of_peak_sustained_elapsed", "max_value": 100.0},
                    {"sub_metric_index": 1, "name": "Bytes", "full_id": "dram__sectors.sum", "max_value": 1e6}]},
                {"metric_index": 322, "name": "VRAM Frequency", "sub_metrics": [
                    {"sub_metric_index": 0, "name": "MHz", "full_id": "dram__cycles_elapsed.avg.per_second", "max_value": 14000.0},
                    {"sub_metric_index": 1, "name": "Cycles", "full_id": "dram__cycles_elapsed.avg", "max_value": 1400.0}]}]})),
            ("gpu_trace.get_metric_data", Some("sample_timings")) => {
                let (o, l) = (g("offset"), g("limit"));
                let recs: Vec<Value> = (o..(o + l).min(N))
                    .map(|i| json!({"sample_index": i, "time_range": {"start_ns": i as f64 * DT, "end_ns": (i + 1) as f64 * DT}}))
                    .collect();
                Ok(json!({"total": N, "records": recs}))
            }
            ("gpu_trace.get_metric_data", Some("value")) => {
                let d = N as f64 * DT;
                let cyc = 14_000.0 * d / 1000.0;
                let v = match (g("metric_index"), g("sub_metric_index")) {
                    (7, 0) => 10.0,
                    (7, 1) => 0.1 * 32.0 * cyc,
                    (322, 0) => 14_000.0,
                    (322, 1) => cyc,
                    _ => 0.0,
                };
                Ok(json!({"value": v}))
            }
            ("gpu_trace.get_metric_data", Some("samples")) => {
                let deadline = Instant::now() + Duration::from_millis(self.delay_ms);
                while Instant::now() < deadline {
                    if self.cancel.load(Ordering::SeqCst) {
                        return Err(ngfx_client::Error::Cancelled);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                let (m, sub, o, l) = (g("metric_index"), g("sub_metric_index"), g("offset"), g("limit"));
                let v = |i: u64| -> f64 {
                    match (m, sub) {
                        (7, 0) => 10.0,
                        (7, 1) => 0.1 * 32.0 * 14_000.0 * DT / 1000.0,
                        (322, 0) => 14_000.0,
                        _ => i as f64,
                    }
                };
                let recs: Vec<Value> = (o..(o + l).min(N)).map(|i| json!({"sample_index": i, "value": v(i)})).collect();
                self.samples.fetch_add(recs.len(), Ordering::SeqCst);
                Ok(json!({"total": N, "records": recs}))
            }
            (t, q) => Err(ngfx_client::Error::Protocol(format!("unexpected {t} {q:?}"))),
        }
    }
}

impl JobMcp for Synth {
    fn set_timeout_ms(&mut self, _ms: u64) {}
}

struct Counters {
    calls: Arc<AtomicUsize>,
    samples: Arc<AtomicUsize>,
    delay_ms: Arc<AtomicUsize>,
    /// Synth instances alive now, and the most ever alive at once (must stay 1: one ngfx-mcp at a time).
    alive: Arc<AtomicUsize>,
    max_alive: Arc<AtomicUsize>,
}

fn synth_factory() -> (McpFactory, Counters) {
    let c = Counters { calls: Arc::default(), samples: Arc::default(), delay_ms: Arc::new(AtomicUsize::new(0)), alive: Arc::default(), max_alive: Arc::default() };
    let (calls, samples, delay) = (Arc::clone(&c.calls), Arc::clone(&c.samples), Arc::clone(&c.delay_ms));
    let (alive, max_alive) = (Arc::clone(&c.alive), Arc::clone(&c.max_alive));
    let f: McpFactory = Arc::new(move |_exe, cancel| {
        let n = alive.fetch_add(1, Ordering::SeqCst) + 1;
        max_alive.fetch_max(n, Ordering::SeqCst);
        Ok(Box::new(Synth {
            delay_ms: delay.load(Ordering::SeqCst) as u64,
            calls: Arc::clone(&calls),
            samples: Arc::clone(&samples),
            cancel,
            alive: Arc::clone(&alive),
        }) as Box<dyn JobMcp>)
    });
    (f, c)
}

/// Poll the trace's load state until it is `want` (within `timeout`).
fn wait_state(b: &Backend, id: i64, want: &str, timeout: Duration) {
    let t = Instant::now();
    loop {
        let st = b.metric_load_status(id).unwrap();
        if st.state == want {
            return;
        }
        assert!(t.elapsed() < timeout, "trace {id}: load state {} after {timeout:?}, wanted {want}", st.state);
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn meta(name: &str) -> TraceMeta {
    TraceMeta {
        id: -1,
        path: format!("C:/traces/{name}.ngfx-gputrace"),
        name: name.into(),
        imported_at_ms: 1,
        app_name: None,
        gpu_name: None,
        gpu_clocks: None,
        metric_set: Some("Top-Level Triage".into()),
        sample_interval_ns: Some(DT),
        warp_sampling_interval: None,
        pm_bandwidth_mb: None,
        duration_ns: N as f64 * DT,
        frame_count: 10,
        action_count: 0,
        metric_coverage_end_ns: None,
        frame_source: "api".into(),
        warnings: vec![],
        analysis: AnalysisState::default(),
        screenshot_count: None,
        collect_screenshot: None,
    }
}

fn backend(factory: McpFactory, traces: &[&str]) -> (Arc<Backend>, Receiver<JobEvent>, Vec<i64>) {
    let mut st = store::Store::open_in_memory().unwrap();
    let mut ids = Vec::new();
    for t in traces {
        let id = st.create_trace(&meta(t)).unwrap();
        let fl = N as f64 * DT / 10.0;
        let frames: Vec<Frame> = (0..10).map(|k| Frame { index: k, start_ns: k as f64 * fl, end_ns: (k + 1) as f64 * fl }).collect();
        st.insert_frames(id, &frames).unwrap();
        st.mark_trace_complete(id).unwrap();
        ids.push(id);
    }
    let (b, rx) = backend_on(factory, st);
    (b, rx, ids)
}

/// A backend on a given store connection (a second connection of the same database stays usable by the test).
fn backend_on(factory: McpFactory, st: store::Store) -> (Arc<Backend>, Receiver<JobEvent>) {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let emit: Emitter = Arc::new(move |e| {
        let _ = tx.lock().unwrap().send(e);
    });
    let settings = Settings::defaults(&std::env::temp_dir().join("hodr-profiler-test"));
    let b = Backend::new(DbSlot::ready(Db::from_store(st)), settings, None, factory, emit);
    b.start_worker().unwrap();
    (b, rx)
}

/// The source flags and the means of one lane over `[t0, t1)` in `n` buckets (`model::pack_metric_lanes_ext`).
fn lane_read(b: &Backend, id: i64, lane: model::LaneSpec, t0: f64, t1: f64, n: u32) -> (u8, Vec<f32>) {
    let buf = b.metric_lanes(id, &[lane], t0, t1, n).unwrap();
    let h = model::CATEGORY_ENVELOPE_HEADER_BYTES;
    let means = (0..n as usize).map(|k| f32::from_le_bytes(buf[h + (k * 3 + 1) * 4..h + (k * 3 + 2) * 4].try_into().unwrap())).collect();
    (*buf.last().unwrap(), means)
}

fn wait_done(rx: &Receiver<JobEvent>, job: u64, timeout: Duration) -> (JobDone, Vec<model::JobProgress>) {
    let deadline = Instant::now() + timeout;
    let mut progress = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(JobEvent::Done(d)) if d.job_id == job => return (d, progress),
            Ok(JobEvent::Progress(p)) if p.job_id == job => progress.push(p),
            Ok(_) => {}
            Err(e) => panic!("job {job}: no job-done within {timeout:?} ({e})"),
        }
    }
}

#[test]
fn load_stops_for_a_job_then_resumes_cancels_and_resumes() {
    let (factory, c) = synth_factory();
    c.delay_ms.store(150, Ordering::SeqCst);
    let (b, rx, ids) = backend(factory, &["synth_a"]);
    let id = ids[0];
    let job = b.load_all_metrics(id).unwrap();
    assert_eq!(b.load_all_metrics(id).unwrap(), job, "a second request joins the running load");
    wait_state(&b, id, "running", Duration::from_secs(5));
    // the FIFO runner does not wait for the load (an import that fails at once): the load stops for it (one
    // ngfx-mcp at a time) and resumes under the same job id
    let imp = b.enqueue(JobSpec::Import { path: "C:/t/other.ngfx-gputrace".into(), options: ImportOptions::default() });
    let t = Instant::now();
    let (di, _) = wait_done(&rx, imp, Duration::from_secs(10));
    assert!(di.error.is_some() && t.elapsed() < Duration::from_secs(3), "{di:?}");
    wait_state(&b, id, "running", Duration::from_secs(5));
    // a window request goes to the running load
    assert_eq!(b.request_metric_window(id, vec![7], 0.0, 1e5).unwrap(), job);
    let st = b.metric_load_status(id).unwrap();
    assert_eq!((st.state.as_str(), st.job_id), ("running", Some(job)));
    // wait for some pages, then cancel
    let t = Instant::now();
    while c.samples.load(Ordering::SeqCst) < 10_000 {
        assert!(t.elapsed() < Duration::from_secs(20), "no page fetched");
        std::thread::sleep(Duration::from_millis(10));
    }
    b.cancel_job(job);
    let (d, progress) = wait_done(&rx, job, Duration::from_secs(10));
    assert!(d.cancelled && d.trace_id == Some(id), "{d:?}");
    assert!(progress.iter().all(|p| p.kind == "metrics" && p.label == "synth_a"));
    let st = b.metric_load_status(id).unwrap();
    assert_eq!(st.state, "partial");
    assert!(st.samples_stored > 0 && st.samples_stored < 2 * N, "{st:?}");
    let stored_before = st.samples_stored;

    // resume: only the rest is fetched
    c.delay_ms.store(0, Ordering::SeqCst);
    let before = c.samples.load(Ordering::SeqCst);
    let job2 = b.load_all_metrics(id).unwrap();
    assert_ne!(job2, job);
    let (d2, _) = wait_done(&rx, job2, Duration::from_secs(30));
    assert_eq!((d2.error.as_deref(), d2.cancelled), (None, false));
    let st = b.metric_load_status(id).unwrap();
    assert_eq!((st.state.as_str(), st.series_done, st.samples_stored), ("done", 2, 2 * N));
    let fetched = (c.samples.load(Ordering::SeqCst) - before) as u64;
    // base pages only (the check page of the Bytes sub-metric is 256 samples)
    assert!(fetched <= 2 * N - stored_before + 256, "fetched {fetched}, stored before {stored_before}");

    // the views and lanes read the stored series
    let views = b.metric_views(id).unwrap();
    let mem = views.iter().find(|v| v.id == "memory").unwrap();
    let lane = mem.groups.iter().flat_map(|g| &g.lanes).find(|l| l.metric_name == "VRAM Total Bandwidth").expect("VRAM lane");
    let buf = b.metric_lanes(id, &[lane.lane], 0.0, N as f64 * DT, 100).unwrap();
    let h = model::CATEGORY_ENVELOPE_HEADER_BYTES;
    let mean = f32::from_le_bytes(buf[h + 4..h + 8].try_into().unwrap());
    assert!(mean.is_finite() && mean > 0.0, "{mean}");
    b.shutdown(Duration::from_secs(5));
    assert_eq!(c.max_alive.load(Ordering::SeqCst), 1, "one ngfx-mcp at a time");
}

#[test]
fn second_full_load_waits_and_a_window_load_comes_first() {
    let (factory, c) = synth_factory();
    c.delay_ms.store(20, Ordering::SeqCst);
    let (b, rx, ids) = backend(factory, &["synth_a", "synth_b", "synth_c"]);
    let ja = b.load_all_metrics(ids[0]).unwrap();
    let jb = b.load_all_metrics(ids[1]).unwrap();
    // b says it is queued
    let mut saw_queued = false;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(5) && !saw_queued {
        if let Ok(JobEvent::Progress(p)) = rx.recv_timeout(Duration::from_millis(100)) {
            saw_queued |= p.job_id == jb && p.phase == "queued";
        }
    }
    assert!(saw_queued);
    assert_eq!(b.metric_load_status(ids[1]).unwrap().state, "queued");
    wait_state(&b, ids[0], "running", Duration::from_secs(5));
    // a window load of a third trace (the view the user looks at) stops the full load, which waits
    let jc = b.request_metric_window(ids[2], vec![7], 0.0, 5_000.0).unwrap();
    assert_eq!(b.metric_load_status(ids[2]).unwrap().state, "window", "an on-demand load, waiting or running");
    wait_state(&b, ids[0], "queued", Duration::from_secs(5)); // the full load stopped for the view
    assert_eq!(b.metric_load_status(ids[0]).unwrap().job_id, Some(ja), "the same job");
    // the window load stored only its window, of VRAM and of the clock its cycle-derived sub-metrics need (the
    // synthetic trace's two series), and ends after its idle time; cancel it rather than wait 90 s
    let t = Instant::now();
    while b.metric_load_status(ids[2]).unwrap().samples_stored < 100 {
        assert!(t.elapsed() < Duration::from_secs(20), "window never stored");
        std::thread::sleep(Duration::from_millis(20));
    }
    let st = b.metric_load_status(ids[2]).unwrap();
    assert_eq!((st.series_total, st.samples_stored), (2, 100), "samples [0, 50) of VRAM and the clock only: {st:?}");
    b.cancel_job(jc);
    let (dc, _) = wait_done(&rx, jc, Duration::from_secs(10));
    assert!(dc.cancelled);
    assert_eq!(b.metric_load_status(ids[2]).unwrap().state, "none", "a window load leaves no load to resume");
    // the full loads go on, a then b
    let (da, _) = wait_done(&rx, ja, Duration::from_secs(60));
    assert_eq!(da.error, None);
    assert_eq!(b.metric_load_status(ids[0]).unwrap().state, "done");
    let (db, _) = wait_done(&rx, jb, Duration::from_secs(60));
    assert_eq!(db.error, None);
    assert_eq!(b.metric_load_status(ids[1]).unwrap().state, "done");
    b.shutdown(Duration::from_secs(5));
    assert_eq!(c.max_alive.load(Ordering::SeqCst), 1, "one ngfx-mcp at a time");
}

/// One ngfx-mcp process at a time: a job takes it (the running load stops, says it waits for the job, and resumes
/// under the same job id once the job is done), a view's request stops a full load, and never are two alive.
#[test]
fn one_ngfx_mcp_at_a_time() {
    let (factory, c) = synth_factory();
    c.delay_ms.store(20, Ordering::SeqCst);
    let (b, rx, ids) = backend(factory, &["synth_a", "synth_b"]);
    let ja = b.load_all_metrics(ids[0]).unwrap();
    wait_state(&b, ids[0], "running", Duration::from_secs(5));
    let t = Instant::now();
    while c.alive.load(Ordering::SeqCst) == 0 {
        assert!(t.elapsed() < Duration::from_secs(5), "the load opened no connection");
        std::thread::sleep(Duration::from_millis(5));
    }
    // an import (refused by the synthetic ngfx-mcp once it has the process)
    let imp = b.enqueue(JobSpec::Import { path: "C:/t/other.ngfx-gputrace".into(), options: ImportOptions::default() });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut load_waited = false;
    let mut import_done = None;
    while import_done.is_none() {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(JobEvent::Progress(p)) if p.job_id == ja && p.phase == "queued" => {
                assert_eq!(p.message, "Waiting for the running job");
                load_waited = true;
            }
            Ok(JobEvent::Done(d)) if d.job_id == imp => import_done = Some(d),
            Ok(_) => {}
            Err(e) => panic!("import never finished: {e}"),
        }
    }
    assert!(import_done.unwrap().error.is_some(), "the synthetic ngfx-mcp refuses imports");
    assert!(load_waited, "the load said it waited for the job");
    // the load resumed under the same id
    wait_state(&b, ids[0], "running", Duration::from_secs(5));
    assert_eq!(b.metric_load_status(ids[0]).unwrap().job_id, Some(ja));
    // a view of b stops the full load of a
    let jb = b.request_metric_buckets(ids[1], vec![model::LaneSpec { metric_index: 7, sub_index: 0, scale: model::LaneScale::None }], 0.0, N as f64 * DT, 100).unwrap();
    assert_ne!(jb, 0);
    assert_eq!(b.metric_load_status(ids[1]).unwrap().state, "window");
    wait_state(&b, ids[0], "queued", Duration::from_secs(5)); // the full load stopped for the view
    b.cancel_job(jb);
    let (db, _) = wait_done(&rx, jb, Duration::from_secs(10));
    assert!(db.cancelled);
    let (da, _) = wait_done(&rx, ja, Duration::from_secs(60));
    assert_eq!((da.error, da.cancelled), (None, false));
    b.shutdown(Duration::from_secs(5));
    assert_eq!(c.alive.load(Ordering::SeqCst), 0);
    assert_eq!(c.max_alive.load(Ordering::SeqCst), 1, "two ngfx-mcp processes were alive at once");
}

/// A view on a trace never loaded: its buckets come first (no sample fetched), the lanes are drawn from bucket means
/// and say so; a zoom-in under 2,000 samples fetches the samples, which replace the bucket means there; once idle the
/// load fetches the other views' buckets. No full load starts on its own.
#[test]
fn view_buckets_first_then_zoomed_samples_replace_them() {
    let (factory, c) = synth_factory();
    let (b, rx, ids) = backend(factory, &["synth_a"]);
    let id = ids[0];
    let vram = model::LaneSpec { metric_index: 7, sub_index: 0, scale: model::LaneScale::None };
    let bytes = model::LaneSpec { metric_index: 7, sub_index: 1, scale: model::LaneScale::None };
    let end = N as f64 * DT;
    let job = b.request_metric_buckets(id, vec![vram, bytes], 0.0, end, 1_000).unwrap();
    assert_eq!(b.metric_load_status(id).unwrap().state, "window", "an on-demand load, not a full one");
    assert_eq!(b.request_metric_buckets(id, vec![vram], 0.0, end, 1_000).unwrap(), job, "a new view goes to the running load");
    let t = Instant::now();
    loop {
        let (flags, means) = lane_read(&b, id, vram, 0.0, end, 200);
        if flags == model::LANE_FROM_BUCKETS && means.iter().all(|x| x.is_finite()) {
            assert!(means.iter().all(|x| (*x - 10.0).abs() < 1e-4), "Nsight's aggregate as returned: {means:?}");
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "no buckets: {flags} {means:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(c.samples.load(Ordering::SeqCst), 0, "the view's buckets need no sample");
    // zoom in on 1,500 samples: the samples of that span replace the bucket means
    b.request_metric_window(id, vec![7], 0.0, 1_500.0 * DT).unwrap();
    let t = Instant::now();
    loop {
        let (flags, means) = lane_read(&b, id, vram, 0.0, 1_500.0 * DT, 150);
        if flags == model::LANE_FROM_SAMPLES {
            assert!(means.iter().all(|x| (*x - 10.0).abs() < 1e-4));
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "samples never replaced the buckets: {flags}");
        std::thread::sleep(Duration::from_millis(20));
    }
    let (flags, _) = lane_read(&b, id, vram, 0.0, end, 200);
    assert_eq!(flags, model::LANE_FROM_SAMPLES | model::LANE_FROM_BUCKETS, "zoomed out again: a mixed lane");
    // idle: the other views' lanes (the VRAM clock in System) get their buckets too
    let t = Instant::now();
    while !b.metric_catalog(id).unwrap().iter().any(|m| m.metric_index == 322 && m.has_buckets) {
        assert!(t.elapsed() < Duration::from_secs(20), "the other views' buckets were not fetched when idle");
        std::thread::sleep(Duration::from_millis(20));
    }
    let cat = b.metric_catalog(id).unwrap();
    let v = cat.iter().find(|m| m.metric_index == 7).unwrap();
    assert_eq!(v.data_state, model::MetricDataState::Partial, "samples of one window + buckets: partial");
    assert!(b.metric_loads_started().iter().all(|(_, full)| !full), "no full load: {:?}", b.metric_loads_started());
    b.cancel_job(job);
    let (d, _) = wait_done(&rx, job, Duration::from_secs(10));
    assert!(d.cancelled);
    assert_eq!(b.metric_load_status(id).unwrap().state, "none", "an on-demand load leaves no load to resume");
    b.shutdown(Duration::from_secs(5));
    assert_eq!(c.max_alive.load(Ordering::SeqCst), 1, "one ngfx-mcp at a time");
}

/// "Load all samples" is explicit and resumable: cut by the app's exit, it resumes at the next start and fetches only
/// what is missing.
#[test]
fn explicit_full_load_resumes_after_a_restart() {
    let (factory, c) = synth_factory();
    c.delay_ms.store(100, Ordering::SeqCst);
    let mut st = store::Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("synth_r")).unwrap();
    st.mark_trace_complete(id).unwrap();
    let probe = st.try_clone().unwrap();
    let (b, rx) = backend_on(Arc::clone(&factory), st);
    let job = b.load_all_metrics(id).unwrap();
    let t = Instant::now();
    // some pages stored (fetched is not enough: a page in flight at the exit is fetched again)
    while probe.metric_load_status(id).unwrap().samples_stored < 10_000 {
        assert!(t.elapsed() < Duration::from_secs(20), "no page stored");
        std::thread::sleep(Duration::from_millis(10));
    }
    b.shutdown(Duration::from_secs(10));
    let _ = wait_done(&rx, job, Duration::from_secs(10));
    // the app's exit, not the user: resumed at the next start
    assert_eq!(probe.metric_loads_to_resume().unwrap(), vec![id]);
    let (state, requested, ..) = probe.metric_load(id).unwrap().unwrap();
    assert_eq!((state.as_str(), requested), ("partial", true));
    let stored_before = probe.metric_load_status(id).unwrap().samples_stored;
    assert!(stored_before > 0 && stored_before < 2 * N, "stored before the restart: {stored_before} of {}", 2 * N);
    // the next start
    c.delay_ms.store(0, Ordering::SeqCst);
    let before = c.samples.load(Ordering::SeqCst) as u64;
    let (b2, rx2) = backend_on(factory, probe.try_clone().unwrap());
    b2.resume_metric_loads();
    let job2 = b2.metric_load_status(id).unwrap().job_id.expect("resumed");
    let (d2, _) = wait_done(&rx2, job2, Duration::from_secs(30));
    assert_eq!((d2.error.as_deref(), d2.cancelled), (None, false));
    let st = b2.metric_load_status(id).unwrap();
    assert_eq!((st.state.as_str(), st.samples_stored), ("done", 2 * N));
    let fetched = c.samples.load(Ordering::SeqCst) as u64 - before;
    assert!(fetched <= 2 * N - stored_before + 256, "fetched {fetched}, stored before {stored_before}");
    assert!(probe.metric_loads_to_resume().unwrap().is_empty());
    b2.shutdown(Duration::from_secs(5));
}
