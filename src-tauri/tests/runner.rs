//! The command layer without a window: the job runner imports a recorded MCP session (Replayer) into an
//! in-memory store, then the same `Backend` methods the Tauri commands call are exercised.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hodr_profiler_lib::backend::Backend;
use hodr_profiler_lib::db::{Db, DbSlot};
use hodr_profiler_lib::jobs::{Emitter, JobEvent, JobMcp, JobSpec, McpFactory};
use hodr_profiler_lib::settings::Settings;
use model::{ACTION_RECORD_BYTES, ImportOptions, JobDone, MetricKey, RANGE_RECORD_BYTES};
use ngfx_client::Replayer;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("fixtures").join("mcp").join(name)
}

fn backend(factory: McpFactory) -> (Arc<Backend>, Receiver<JobEvent>) {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let emit: Emitter = Arc::new(move |e| {
        let _ = tx.lock().unwrap().send(e);
    });
    let db = Db::from_store(store::Store::open_in_memory().unwrap());
    let settings = Settings::defaults(&std::env::temp_dir().join("hodr-profiler-test"));
    let b = Backend::new(DbSlot::ready(db), settings, None, factory, emit);
    b.start_worker().unwrap();
    (b, rx)
}

/// Each job replays these recordings (the import session plus its analysis session).
fn replay_factory(names: &'static [&'static str]) -> McpFactory {
    Arc::new(move |_exe, _cancel| {
        let paths: Vec<PathBuf> = names.iter().map(|n| fixture(n)).collect();
        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        Ok(Box::new(Replayer::open_all(&refs)?) as Box<dyn JobMcp>)
    })
}

const OIT: &[&str] = &["oit.jsonl.gz", "oit_analyze.jsonl.gz"];

/// Wait for `job`'s `job-done`, collecting the progress events seen on the way.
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
fn import_oit_through_runner_then_read_like_the_commands() {
    let (b, rx) = backend(replay_factory(OIT));
    let path = "C:/traces/vk_order_independent_transparency.ngfx-gputrace";
    let t = Instant::now();
    let job = b.enqueue(JobSpec::Import { path: path.into(), options: ImportOptions::default() });
    let (done, progress) = wait_done(&rx, job, Duration::from_secs(120));
    // the analysis queued after the import runs before the reads below
    let (adone, _) = wait_done(&rx, job + 1, Duration::from_secs(120));
    assert_eq!((adone.error.as_deref(), adone.cancelled), (None, false));
    eprintln!("import job: {:?} in {} ms, {} progress events", done, t.elapsed().as_millis(), progress.len());
    assert_eq!(done.error, None);
    assert!(!done.cancelled);
    let id = done.trace_id.expect("trace id");
    assert!(!progress.is_empty());
    assert!(progress.iter().all(|p| p.kind == "import" && p.label == "vk_order_independent_transparency.ngfx-gputrace"));

    // list_traces
    let list = b.list_traces().unwrap();
    assert_eq!(list.len(), 1);
    let meta = &list[0];
    assert_eq!(meta.id, id);
    assert!(meta.action_count > 0 && meta.duration_ns > 0.0);

    // get_trace_detail
    let detail = b.trace_detail(id).unwrap();
    assert_eq!(detail.meta.id, id);
    assert!(!detail.queues.is_empty());
    assert!(!detail.passes.is_empty());
    assert!(!detail.action_names.is_empty());

    // get_actions_packed
    let packed = b.actions_packed(id).unwrap();
    assert_eq!(packed.len(), meta.action_count as usize * ACTION_RECORD_BYTES);
    let name_idx = u32::from_le_bytes(packed[16..20].try_into().unwrap());
    assert!((name_idx as usize) < detail.action_names.len());

    // get_series
    let with_series: Vec<MetricKey> = detail.metrics.iter().filter(|m| m.has_series).map(|m| m.key).collect();
    assert!(!with_series.is_empty(), "no metric series imported");
    let env = b.series(id, with_series[0], 0.0, meta.duration_ns, 200).unwrap();
    assert!(!env.t.is_empty());
    assert_eq!(env.t.len(), env.max.len());
    let empty = b.series(id, with_series[0], 5.0, 5.0, 200).unwrap();
    assert!(empty.t.is_empty());

    // get_pass_stats (all frames, then a single frame)
    let with_values: Vec<MetricKey> = detail.metrics.iter().filter(|m| m.has_values).map(|m| m.key).collect();
    assert!(!with_values.is_empty(), "no per-action values imported");
    let stats = b.pass_stats(id, None, None, None, &with_values).unwrap();
    assert!(!stats.is_empty());
    assert!(stats.iter().all(|s| s.metrics.len() == with_values.len()));
    assert!(stats.iter().any(|s| s.metrics.iter().any(|(_, st)| st.is_some())));
    let one = b.pass_stats(id, Some(0), Some(0), None, &with_values).unwrap();
    assert!(one.iter().all(|s| s.duration_ns.n <= 1));

    // get_pass_frames
    let pass = stats[0].pass.key;
    let frames = b.pass_frames(id, pass, Some(with_values[0]), None, None, None).unwrap();
    assert!(!frames.is_empty());
    let no_key = b.pass_frames(id, pass, None, None, None, None).unwrap();
    assert!(no_key.iter().all(|f| f.value.is_none()));

    // get_ranges_packed: 51 Vulkan (9 pipelines, 3 command buffers, 6 submits, 30 barriers, 3 sync) + 4 DXGI, names index range_names
    let ranges = b.ranges_packed(id).unwrap();
    assert_eq!(ranges.len(), 55 * RANGE_RECORD_BYTES);
    for r in ranges.chunks(RANGE_RECORD_BYTES) {
        let name = u32::from_le_bytes(r[16..20].try_into().unwrap()) as usize;
        assert!(name < detail.range_names.len());
        assert!(r[26] <= 4, "kind code");
    }
    assert!(detail.range_names.iter().any(|n| n == "InterlockColor"));
    assert!(detail.action_names.iter().any(|n| n == "InterlockColor · vkCmdDrawIndexed"), "{:?}", detail.action_names);

    // get_api_events: paging and limit clamping (0 → 1, 100000 → 5000)
    assert_eq!(detail.api_event_count, 169);
    let page = b.api_events(id, 0, 100).unwrap();
    assert_eq!((page.total, page.offset, page.events.len()), (169, 0, 100));
    let rest = b.api_events(id, 100, 100).unwrap();
    assert_eq!(rest.events.len(), 69);
    assert_eq!(rest.events[0].index, 100);
    assert_eq!(b.api_events(id, 5, 0).unwrap().events.len(), 1);
    assert_eq!(b.api_events(id, 0, 100_000).unwrap().events.len(), 169);
    assert!(b.api_events(id, 500, 10).unwrap().events.is_empty());

    // find_api_event: action → event → same action; range → bind call
    let draw = page.events.iter().find(|e| e.call_type == "action").unwrap();
    let pos = b.find_api_event(id, draw.action, None).unwrap().unwrap();
    assert_eq!(b.api_events(id, pos, 1).unwrap().events[0].action, draw.action);
    let bind = page.events.iter().find(|e| e.call_type == "bind_pipeline").unwrap();
    assert_eq!(b.find_api_event(id, None, bind.range).unwrap(), Some(bind.index));
    assert_eq!(b.find_api_event(id, None, None).unwrap(), None);
    assert_eq!(b.find_api_event(id + 100, Some(0), None).unwrap(), None);

    // errors are messages, not panics
    assert!(b.trace_detail(id + 100).unwrap_err().contains("not found"));

    // delete_trace
    b.delete_trace(id).unwrap();
    assert!(b.list_traces().unwrap().is_empty());
    b.shutdown(Duration::from_secs(5));
}

/// Feature 3: import queues an analyze job; the breakdown commands read its results.
#[test]
fn import_then_auto_analysis_then_breakdown_commands() {
    let (b, rx) = backend(replay_factory(OIT));
    let job = b.enqueue(JobSpec::Import {
        path: "C:/traces/vk_order_independent_transparency.ngfx-gputrace".into(),
        options: ImportOptions::default(),
    });
    let (done, _) = wait_done(&rx, job, Duration::from_secs(120));
    let id = done.trace_id.expect("trace id");
    let t = Instant::now();
    let (adone, progress) = wait_done(&rx, job + 1, Duration::from_secs(120));
    eprintln!("analyze job: {adone:?} in {} ms", t.elapsed().as_millis());
    assert_eq!(adone.error, None);
    assert_eq!(adone.trace_id, Some(id));
    assert!(progress.iter().all(|p| p.kind == "analyze" && p.label == "vk_order_independent_transparency.ngfx-gputrace"));
    for phase in ["metrics", "stalls", "series"] {
        assert!(progress.iter().any(|p| p.phase == phase), "phase {phase}");
    }
    let meta = &b.list_traces().unwrap()[0];
    assert_eq!(meta.analysis.state, model::AnalysisStatus::Done);
    assert_eq!(meta.analysis.frames, 3);
    // no automatic full metric load after the import and its analysis (docs/ALL_METRICS.md "Bucket aggregates"):
    // the views fetch what they show, "Load all samples" is explicit
    std::thread::sleep(Duration::from_millis(300));
    assert!(b.metric_loads_started().is_empty(), "{:?}", b.metric_loads_started());
    assert_eq!(b.metric_load_status(id).unwrap().state, "none");

    // get_categories
    let cats = b.categories();
    let ids: Vec<&str> = cats.iter().map(|c| c.id).collect();
    assert_eq!(ids, vec!["pipes", "stalls", "shaders", "stallSamples", "memory", "divergence", "occupancy"]);
    let json = serde_json::to_value(&cats).unwrap();
    assert_eq!(json[0]["lanes"][0]["maxValue"], 100.0);
    assert_eq!(json[2]["lanesFromShaders"], true);
    assert_eq!(json[3]["lanesFromStallTypes"], true);

    // get_stall_types
    let types = b.stall_types(id).unwrap();
    assert_eq!(types.len(), 17);
    assert_eq!(serde_json::to_value(&types[13]).unwrap()["shortName"], "LGSB");

    // get_stall_scale / get_range_stall_cycles: cycles on the 5090 (170 SMs, clock read per action)
    let sc = b.stall_scale(id).unwrap();
    assert!(sc.has_cycles() && sc.sm_count == Some(170) && sc.cycle_unit == "cycles", "{sc:?}");
    let dur = b.trace_detail(id).unwrap().meta.duration_ns;
    // the span's values come from Nsight over the span (docs/ALL_METRICS.md "Nsight-exact values"): the recording
    // has no such calls, so they are pending and nothing is estimated from the samples meanwhile
    let rc = b.range_stall_cycles(id, 0.0, dur).unwrap();
    assert!(rc.pending > 0 && !rc.pending_lanes.is_empty(), "{rc:?}");
    assert!(rc.elapsed_sm_cycles.is_none() && rc.stalls.is_empty() && rc.issue.is_none(), "{rc:?}");
    assert!(b.range_stall_cycles(id, 5.0, 5.0).is_err());

    // get_pass_breakdown: the InterlockColor pass
    let detail = b.trace_detail(id).unwrap();
    let pass = detail.passes.iter().find(|p| p.label.ends_with("LockColor/vkCmdDrawIndexed #0")).expect("pass").key;
    let pb = b.pass_breakdown(id, pass, None, None, None, None).unwrap();
    assert_eq!(pb.frames_analysed, 3);
    assert_eq!(pb.stalls[0].reasons[0].type_index, 13);
    assert_eq!(b.pass_breakdown(id, pass, Some(2), Some(2), None, None).unwrap().frames_analysed, 1);
    let pj = serde_json::to_value(&pb).unwrap();
    assert!(pj["stalls"][0]["reasons"][0]["pct"].as_f64().unwrap() > 80.0);
    assert!(pj["metrics"][0]["stats"]["median"].is_number());

    // get_action_stalls / get_action_stall_bars / get_stall_colors
    let packed = b.actions_packed(id).unwrap();
    let colors = b.stall_colors(id).unwrap();
    assert_eq!(colors.len(), packed.len() / ACTION_RECORD_BYTES);
    let lgsb_action = colors.iter().position(|&c| c == 13).expect("an action whose top stall is LGSB") as u32;
    let a = b.action_stalls(id, lgsb_action).unwrap();
    assert!(a.analysed && a.samples > 0);
    let bars = b.action_stall_bars(id).unwrap();
    assert_eq!(u32::from_le_bytes(bars[0..4].try_into().unwrap()), 17);
    let n = u32::from_le_bytes(bars[4..8].try_into().unwrap()) as usize;
    assert_eq!(bars.len(), model::STALL_BARS_HEADER_BYTES + n * model::stall_bar_record_bytes(17));

    // get_category_lanes (buckets clamped)
    let lanes = b.category_lanes(id, "pipes", 0.0, meta.duration_ns, 0, model::EnvelopeSource::Samples).unwrap();
    assert_eq!(u32::from_le_bytes(lanes[4..8].try_into().unwrap()), 1);
    let lanes = b.category_lanes(id, "stalls", 0.0, meta.duration_ns, 500, model::EnvelopeSource::Action).unwrap();
    assert_eq!(lanes.len(), model::CATEGORY_ENVELOPE_HEADER_BYTES + 500 * 19 * 12);
    assert!(b.category_lanes(id, "bogus", 0.0, 1.0, 10, model::EnvelopeSource::Action).unwrap_err().contains("unknown category"));
    // shaders in flight: the replayed session has no occupancy series (no lanes), the shader breakdown still works
    let lanes = b.category_lanes(id, model::SHADERS_CATEGORY, 0.0, meta.duration_ns, 100, model::EnvelopeSource::Samples).unwrap();
    assert_eq!(u32::from_le_bytes(lanes[0..4].try_into().unwrap()), 0);
    assert!(b.occupancy_shaders(id).unwrap().is_empty());
    let sb = b.shader_breakdown(id, 0, Some(0), Some(2), None).unwrap();
    assert!(sb.stalls.is_some() && sb.actions_analysed > 0 && sb.occupancy.is_none(), "{sb:?}");

    // analyze_trace again: resumes, nothing left to fetch
    let job2 = b.analyze_trace(id, Some(3)).unwrap();
    let (d2, _) = wait_done(&rx, job2, Duration::from_secs(60));
    assert_eq!((d2.error, d2.trace_id), (None, Some(id)));
    assert!(b.analyze_trace(id + 100, None).unwrap_err().contains("not found"));
    // an explicit window (frame 1): its job-progress carries the trace and the window, the state lists the windows
    let f1 = b.trace_detail(id).unwrap().frames[1].clone();
    let job3 = b.analyze_trace_in(id, None, None, Some((1, 1))).unwrap();
    let (d3, p3) = wait_done(&rx, job3, Duration::from_secs(60));
    assert_eq!((d3.error, d3.trace_id), (None, Some(id)));
    assert!(p3.iter().all(|p| p.trace_id == Some(id) && p.window_start_ns == Some(f1.start_ns) && p.window_end_ns == Some(f1.end_ns)), "{p3:?}");
    let a = b.trace_detail(id).unwrap().meta.analysis;
    assert_eq!(a.frames, 3);
    assert_eq!(a.windows.len(), 1, "{a:?}"); // frame 1 is inside the default window
    assert!(a.partial.is_empty());
    assert!(b.analyze_trace_in(id, None, None, Some((90, 99))).unwrap_err().contains("no frame"));
    assert!(b.analyze_trace_in(id, None, Some((5.0, 5.0)), None).unwrap_err().contains("empty"));
    let est = b.estimate_analysis(id, f1.start_ns, f1.end_ns, None).unwrap();
    assert_eq!((est.value_calls, est.stall_actions, est.frames), (0, 0, 1), "{est:?}");

    b.delete_trace(id).unwrap();
    assert!(b.stall_types(id).unwrap().is_empty());
    b.shutdown(Duration::from_secs(5));
}

/// An analyze request that a queued or running job already covers returns that job.
#[test]
fn duplicate_analysis_requests_return_the_covering_job() {
    let started = Arc::new(AtomicBool::new(false));
    let (b, rx) = backend(blocking_factory(Arc::clone(&started)));
    let blocker = b.enqueue(JobSpec::Import { path: "C:/t/a.ngfx-gputrace".into(), options: ImportOptions::default() });
    while !started.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(2));
    }
    let spec = |window: Option<(f64, f64)>, frames: Option<u32>| JobSpec::Analyze { trace_id: 42, frames, window, label: "x".into() };
    let a = b.enqueue_analysis(spec(Some((100.0, 200.0)), None));
    assert_eq!(b.enqueue_analysis(spec(Some((120.0, 180.0)), None)), a);
    let c = b.enqueue_analysis(spec(Some((150.0, 300.0)), None));
    assert_ne!(c, a);
    let d = b.enqueue_analysis(spec(None, None));
    assert!(d != a && d != c);
    assert_eq!(b.enqueue_analysis(spec(None, None)), d);
    assert_ne!(b.enqueue_analysis(spec(None, Some(7))), d);
    // another trace is never a duplicate
    assert_ne!(b.enqueue_analysis(JobSpec::Analyze { trace_id: 43, frames: None, window: Some((100.0, 200.0)), label: "y".into() }), a);
    b.cancel_analysis_of(42, Duration::from_secs(1));
    let (da, pa) = wait_done(&rx, a, Duration::from_secs(5));
    assert!(da.cancelled);
    // the queued event says which trace and window
    assert!(pa.iter().any(|p| p.phase == "queued" && p.trace_id == Some(42) && p.window_start_ns == Some(100.0) && p.window_end_ns == Some(200.0)), "{pa:?}");
    b.cancel_analysis_of(43, Duration::from_secs(1));
    b.cancel_job(blocker);
    let (d, _) = wait_done(&rx, blocker, Duration::from_secs(5));
    assert!(d.cancelled);
    b.shutdown(Duration::from_secs(5));
}

/// Deleting a trace cancels its queued analysis.
#[test]
fn delete_cancels_queued_analysis() {
    let started = Arc::new(AtomicBool::new(false));
    let (b, rx) = backend(blocking_factory(Arc::clone(&started)));
    let blocker = b.enqueue(JobSpec::Import { path: "C:/t/a.ngfx-gputrace".into(), options: ImportOptions::default() });
    while !started.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(2));
    }
    let analysis = b.enqueue(JobSpec::Analyze { trace_id: 42, frames: None, window: None, label: "x".into() });
    b.cancel_analysis_of(42, Duration::from_secs(1));
    let (d, _) = wait_done(&rx, analysis, Duration::from_secs(5));
    assert!(d.cancelled);
    b.cancel_job(blocker);
    let (d, _) = wait_done(&rx, blocker, Duration::from_secs(5));
    assert!(d.cancelled);
    b.shutdown(Duration::from_secs(5));
}

#[test]
fn failing_import_reports_a_readable_error() {
    let factory: McpFactory = Arc::new(|_exe, _c| Err(ngfx_client::Error::NotFound("nowhere".into())));
    let (b, rx) = backend(factory);
    let job = b.enqueue(JobSpec::Import { path: "C:/x.ngfx-gputrace".into(), options: ImportOptions::default() });
    let (done, _) = wait_done(&rx, job, Duration::from_secs(10));
    let err = done.error.expect("error");
    assert!(err.contains("ngfx-mcp.exe not found") && err.contains("Settings"), "{err}");
    assert!(!done.cancelled && done.trace_id.is_none());
    b.shutdown(Duration::from_secs(5));
}

/// A factory whose "server" blocks until the job is cancelled, like StdioClient waiting on a reply.
fn blocking_factory(started: Arc<AtomicBool>) -> McpFactory {
    Arc::new(move |_exe, cancel| {
        started.store(true, Ordering::SeqCst);
        while !cancel.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(ngfx_client::Error::Cancelled)
    })
}

#[test]
fn queue_is_fifo_and_cancel_works_for_queued_and_running_jobs() {
    let started = Arc::new(AtomicBool::new(false));
    let (b, rx) = backend(blocking_factory(Arc::clone(&started)));
    let spec = |n: &str| JobSpec::Import { path: format!("C:/t/{n}.ngfx-gputrace"), options: ImportOptions::default() };
    let a = b.enqueue(spec("a"));
    let c = b.enqueue(spec("c"));
    assert!(c > a);
    let t = Instant::now();
    while !started.load(Ordering::SeqCst) {
        assert!(t.elapsed() < Duration::from_secs(10), "job a never started");
        std::thread::sleep(Duration::from_millis(2));
    }
    // c waits behind a and says so.
    let mut saw_queued = false;
    while let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
        if let JobEvent::Progress(p) = ev {
            if p.job_id == c && p.phase == "queued" {
                saw_queued = true;
                break;
            }
        }
    }
    assert!(saw_queued, "no queued event for the second job");

    // Cancel the queued job: done at once, never started.
    b.cancel_job(c);
    let (dc, _) = wait_done(&rx, c, Duration::from_secs(5));
    assert!(dc.cancelled && dc.error.is_none() && dc.trace_id.is_none());

    // Cancel the running job: the blocked call returns and the job ends cancelled.
    let t = Instant::now();
    b.cancel_job(a);
    let (da, _) = wait_done(&rx, a, Duration::from_secs(5));
    assert!(da.cancelled && da.error.is_none(), "{da:?}");
    assert!(t.elapsed() < Duration::from_secs(1));

    // Unknown ids are ignored; the runner keeps working.
    b.cancel_job(9999);
    started.store(false, Ordering::SeqCst);
    let d = b.enqueue(spec("d"));
    while !started.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(2));
    }
    // Shutdown cancels the running job and waits for the worker.
    let t = Instant::now();
    b.shutdown(Duration::from_secs(5));
    assert!(t.elapsed() < Duration::from_secs(2));
    let (dd, _) = wait_done(&rx, d, Duration::from_secs(1));
    assert!(dd.cancelled);
}

/// A trace whose import never finished (app killed mid-import) is deleted when the store opens.
#[test]
fn incomplete_traces_are_deleted_when_the_store_opens() {
    let dir = std::env::temp_dir().join(format!("hodr-profiler-incomplete-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("profiles.duckdb");
    let (done, partial) = {
        let mut st = store::Store::open(&path).unwrap();
        let mut meta = model::TraceMeta {
            id: 0,
            path: "C:/t/x.ngfx-gputrace".into(),
            name: "x".into(),
            imported_at_ms: 0,
            app_name: None,
            gpu_name: None,
            gpu_clocks: None,
            metric_set: None,
            sample_interval_ns: None,
            warp_sampling_interval: None,
            pm_bandwidth_mb: None,
            duration_ns: 1.0,
            frame_count: 0,
            action_count: 0,
            metric_coverage_end_ns: None,
            frame_source: "none".into(),
            warnings: vec![],
            analysis: Default::default(),
            screenshot_count: None,
            collect_screenshot: None,
        };
        let done = st.create_trace(&meta).unwrap();
        st.mark_trace_complete(done).unwrap();
        meta.name = "killed".into();
        let partial = st.create_trace(&meta).unwrap();
        st.insert_frames(partial, &[model::Frame { index: 0, start_ns: 0.0, end_ns: 1.0 }]).unwrap();
        (done, partial)
    };
    let db = Db::open(&path).unwrap();
    let ids = db.read(|s| s.trace_ids()).unwrap();
    assert_eq!(ids, vec![done]);
    assert!(db.read(|s| s.trace_detail(partial)).is_err());
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
