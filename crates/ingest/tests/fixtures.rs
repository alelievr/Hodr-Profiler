//! Import the recorded MCP sessions in `fixtures/mcp` through `ngfx_client::Replayer`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use ingest::model::{ImportOptions, MetricKey, RangeKind};
use ngfx_client::Replayer;
use store::Store;

fn fixture(name: &str) -> Replayer {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp").join(name);
    Replayer::open(&p).expect("open fixture")
}

/// Trace path as recorded (any path matches; the replayer normalises `path`).
const OIT_PATH: &str = "C:/traces/vk_order_independent_transparency.ngfx-gputrace";
const RT_SCENE_PATH: &str = "C:/traces/long16000.ngfx-gputrace";

const SM: MetricKey = MetricKey { metric_index: 10, sub_index: 0 };

fn import(
    replayer: &mut Replayer,
    store: &mut Store,
    path: &str,
    opts: &ImportOptions,
) -> (i64, Vec<(String, u64, u64)>) {
    let cancel = AtomicBool::new(false);
    let mut phases: Vec<(String, u64, u64)> = Vec::new();
    let id = ingest::import_trace(replayer, store, path, opts, &mut |p, d, t, _| phases.push((p.to_string(), d, t)), &cancel)
        .expect("import");
    (id, phases)
}

fn count(store: &Store, sql: &str, id: i64) -> i64 {
    store.connection().query_row(sql, [id], |r| r.get(0)).unwrap()
}

#[test]
fn oit_exact_values() {
    let mut rp = fixture("oit.jsonl.gz");
    let mut st = Store::open_in_memory().unwrap();
    let (id, phases) = import(&mut rp, &mut st, OIT_PATH, &ImportOptions::default());

    for p in ["open", "timeline", "frames", "api", "metrics", "series", "values", "finish"] {
        assert!(phases.iter().any(|x| x.0 == p), "phase {p} missing");
    }

    let d = st.trace_detail(id).unwrap();
    let m = &d.meta;
    assert_eq!(m.frame_source, "api");
    assert_eq!(m.frame_count, 3);
    assert_eq!(d.frames.len(), 3);
    assert_eq!(m.action_count, 19);
    assert_eq!(m.gpu_clocks.as_deref(), Some("Locked to Base"));
    assert_eq!(m.metric_set.as_deref(), Some("Top-Level Triage"));
    assert_eq!(m.gpu_name.as_deref(), Some("NVIDIA GeForce RTX 5090"));
    assert_eq!(m.app_name.as_deref(), Some("vk_order_independent_transparency.exe"));
    assert_eq!(m.sample_interval_ns, Some(24347.0));
    assert_eq!(m.warp_sampling_interval, Some(8192));
    assert_eq!(m.metric_coverage_end_ns, None);
    assert!(m.warnings.is_empty(), "{:?}", m.warnings);
    assert_eq!(m.name, "vk_order_independent_transparency");

    // queues: Vulkan queue row 0, DXGI layer row 1
    assert_eq!(d.queues.len(), 2);
    assert_eq!((d.queues[0].device_index, d.queues[0].row), (0, 0));
    assert_eq!((d.queues[1].device_index, d.queues[1].row, d.queues[1].name.as_str()), (1, 1, "DXGI Layer"));

    // markers: 27, 6 top-level, max depth 3 (onRender › onRender › Main Render Pass › LockColor)
    assert_eq!(d.markers.len(), 27);
    assert_eq!(d.markers.iter().filter(|m| m.parent.is_none()).count(), 6);
    assert_eq!(d.markers.iter().map(|m| m.depth).max(), Some(3));
    let lock_color = d.markers.iter().find(|m| m.name == "LockColor").unwrap();
    let mrp = d.markers.iter().find(|m| Some(m.id) == lock_color.parent).unwrap();
    assert_eq!(mrp.name, "Main Render Pass");
    assert_eq!(d.markers.iter().filter(|m| m.frame == Some(2)).count(), 9);

    // actions: frames 6 + 6 + 7 (the DXGI copy lands in frame 2), every Vulkan action inside a marker
    let actions = st.actions(id).unwrap();
    for f in 0..3 {
        let n = actions.iter().filter(|a| a.frame == Some(f)).count();
        assert_eq!(n, if f == 2 { 7 } else { 6 }, "frame {f}");
    }
    assert!(actions.iter().filter(|a| a.queue_row == 0).all(|a| a.marker.is_some()));
    let dxgi = actions.iter().find(|a| a.queue_row == 1).unwrap();
    assert_eq!((dxgi.base_name.as_str(), dxgi.frame, dxgi.marker), ("CopyResource", Some(2), None));
    assert!(actions.windows(2).all(|w| w[0].start_ns <= w[1].start_ns));

    // passes: 6 per frame on the Vulkan queue + the DXGI copy
    assert_eq!(d.passes.len(), 7, "{:#?}", d.passes);
    let labels: Vec<&str> = d.passes.iter().map(|p| p.label.as_str()).collect();
    assert!(labels.contains(&"Sample::onRender/Main Render Pass/LockColor/vkCmdDrawIndexed #0"), "{labels:?}");
    assert!(labels.contains(&"ImGui/vkCmdDrawIndexed #0"), "{labels:?}");
    assert!(labels.contains(&"#0 CopyResource"), "{labels:?}");

    // contexts: all three belong to the target
    assert_eq!(d.contexts.len(), 3);
    assert!(d.contexts.iter().all(|c| c.is_target));

    // metrics: whole catalog, 7 selected with series and exact values
    let selected: Vec<_> = d.metrics.iter().filter(|m| m.has_series).collect();
    assert_eq!(selected.len(), 7);
    assert!(selected.iter().all(|m| m.key.sub_index == 0 && m.has_values));
    let vram: Vec<_> = d.metrics.iter().filter(|m| m.key.metric_index == 7).collect();
    assert_eq!(vram.len(), 3);
    assert_eq!(count(&st, "SELECT count(*) FROM samples WHERE trace_id = ?", id), 7 * 112);
    assert_eq!(count(&st, "SELECT count(*) FROM action_values WHERE trace_id = ? AND exact AND value IS NOT NULL", id), 7 * 19);
    assert_eq!(count(&st, "SELECT count(*) FROM action_values WHERE trace_id = ? AND NOT exact", id), 0);

    let stats = st.pass_stats(id, None, &[SM]).unwrap();
    assert_eq!(stats.len(), 7);
    let big = stats.iter().find(|p| p.pass.label.ends_with("LockColor/vkCmdDrawIndexed #0")).unwrap();
    assert_eq!(big.duration_ns.n, 3);
    assert!(big.duration_ns.median > 400_000.0 && big.duration_ns.median < 430_000.0);
    assert!(big.metrics[0].1.is_some());

    // complete: listed
    assert_eq!(st.list_traces().unwrap().iter().map(|m| m.id).collect::<Vec<_>>(), vec![id]);
    assert_eq!(st.trace_complete(id).unwrap(), Some(true));
}

#[test]
fn oit_api_calls_and_debug_names() {
    let mut rp = fixture("oit.jsonl.gz");
    let mut st = Store::open_in_memory().unwrap();
    let (id, phases) = import(&mut rp, &mut st, OIT_PATH, &ImportOptions::default());
    let api: Vec<_> = phases.iter().filter(|p| p.0 == "api").collect();
    assert_eq!(api.last().map(|p| (p.1, p.2)), Some((169, 169)), "{api:?}");

    // queue ranges on the Vulkan queue (row 0)
    let ranges = st.ranges(id).unwrap();
    let on0 = |k: RangeKind| ranges.iter().filter(|r| r.kind == k && r.queue_row == 0).collect::<Vec<_>>();
    let pipelines = on0(RangeKind::Pipeline);
    assert_eq!(pipelines.len(), 9);
    let mut named: Vec<&str> = pipelines.iter().filter_map(|r| r.debug_name.as_deref()).collect();
    named.sort();
    named.dedup();
    assert_eq!(named, vec!["InterlockColor", "InterlockComposite"]);
    let mut handles: Vec<&str> = pipelines.iter().filter(|r| r.debug_name.is_none()).map(|r| r.name.as_str()).collect();
    assert_eq!(handles.len(), 3);
    handles.dedup();
    assert_eq!(handles.len(), 1, "{handles:?}");
    assert!(handles[0].starts_with("0x") && handles[0].ends_with(" | VkPipeline"));
    let cbs = on0(RangeKind::CommandBuffer);
    assert_eq!(cbs.len(), 3);
    assert!(cbs.iter().all(|r| r.debug_name.is_none() && r.name == "VkCommandBuffer (0)"));
    assert_eq!(on0(RangeKind::Submit).len(), 6);
    assert_eq!(on0(RangeKind::Barrier).len(), 30);
    let sync = on0(RangeKind::Sync);
    assert_eq!(sync.len(), 3);
    assert!(sync[0].name.starts_with("Signal: VkSemaphore"));
    // DXGI queue: 1 command list, 1 submit, 2 barriers
    assert_eq!(ranges.iter().filter(|r| r.queue_row == 1).count(), 4);
    // ids in (kind, row, index) order, frames assigned
    assert!(ranges.iter().enumerate().all(|(i, r)| r.id == i as u32));
    let order = |r: &ingest::model::QueueRange| (r.kind.code(), r.queue_row, r.index);
    assert!(ranges.windows(2).all(|w| order(&w[0]) <= order(&w[1])));
    assert_eq!(pipelines.iter().filter(|r| r.frame == Some(1)).count(), 3);

    // detail: range names use debug names; packed buffer agrees
    let d = st.trace_detail(id).unwrap();
    assert!(d.range_names.contains(&"InterlockColor".to_string()));
    assert!(!d.range_names.iter().any(|n| n == "InterlockColor | VkPipeline"));
    assert_eq!(st.ranges_packed(id).unwrap().len(), ranges.len() * ingest::model::RANGE_RECORD_BYTES);

    // actions: pipeline by containment, labels
    let actions = st.actions(id).unwrap();
    let color: Vec<_> = actions.iter().filter(|a| a.label == "InterlockColor · vkCmdDrawIndexed").collect();
    assert_eq!(color.len(), 3);
    assert!(color.iter().all(|a| ranges[a.pipeline.unwrap() as usize].debug_name.as_deref() == Some("InterlockColor")));
    assert_eq!(actions.iter().filter(|a| a.label == "InterlockComposite · vkCmdDraw").count(), 3);
    // the batched draws run under the unnamed pipeline: pipeline set, plain label
    let batched: Vec<_> = actions.iter().filter(|a| a.name == "vkCmdDrawIndexed (2-11)").collect();
    assert_eq!(batched.len(), 3);
    assert!(batched.iter().all(|a| a.pipeline.is_some() && a.label == "vkCmdDrawIndexed"));
    // clears run before the first bind: no pipeline
    assert!(actions.iter().filter(|a| a.base_name == "vkCmdClearColorImage").all(|a| a.pipeline.is_none()));
    let dxgi = actions.iter().find(|a| a.queue_row == 1).unwrap();
    assert_eq!((dxgi.pipeline, dxgi.label.as_str()), (None, "CopyResource"));
    let mut labels: Vec<&str> = actions.iter().map(|a| a.label.as_str()).collect();
    labels.sort();
    labels.dedup();
    let mut names = d.action_names.clone();
    names.sort();
    assert_eq!(names, labels);

    // API events
    assert_eq!(d.api_event_count, 169);
    let page = st.api_events(id, 0, 5000).unwrap();
    assert_eq!(page.total, 169);
    let ev = &page.events;
    assert_eq!(ev.len(), 169);
    assert!(ev.iter().enumerate().all(|(i, e)| e.index == i as u32));
    assert_eq!(ev.iter().filter(|e| e.start_ns.is_some()).count(), 97);
    assert_eq!(ev.iter().filter(|e| e.call_type == "action").count(), 49);
    assert!(ev.iter().filter(|e| e.call_type == "action").all(|e| e.action.is_some()));
    for (ct, kind) in [("bind_pipeline", RangeKind::Pipeline), ("barrier", RangeKind::Barrier), ("submit", RangeKind::Submit)] {
        let of: Vec<_> = ev.iter().filter(|e| e.call_type == ct).collect();
        assert!(!of.is_empty());
        assert!(of.iter().all(|e| e.range.is_some_and(|r| ranges[r as usize].kind == kind)), "{ct}");
    }
    // a linked range runs exactly when the event says
    for e in ev.iter().filter(|e| e.range.is_some()) {
        let r = &ranges[e.range.unwrap() as usize];
        assert_eq!((Some(r.start_ns), Some(r.queue_row)), (e.start_ns, e.queue_row), "{e:?}");
    }
    let first_bind = ev.iter().find(|e| e.call_type == "bind_pipeline").unwrap();
    assert_eq!(ranges[first_bind.range.unwrap() as usize].debug_name.as_deref(), Some("InterlockColor"));
    // markers: begin/end link the marker they open/close; others the innermost one
    let begin = ev.iter().find(|e| e.call_type == "begin_marker").unwrap();
    assert_eq!(d.markers[begin.marker.unwrap() as usize].name, "Sample::onRender");
    assert!(ev.iter().filter(|e| e.call_type == "action" && e.queue_row == Some(0)).all(|e| e.marker.is_some()));
    // frames: 3 API frames, every event has one
    assert!(ev.iter().all(|e| e.frame.is_some()));
    assert_eq!(ev.last().unwrap().frame, Some(2));
    assert!(ev.iter().filter(|e| e.function_name == "vkCmdBindDescriptorSets").all(|e| e.start_ns.is_none()));

    // api event -> action -> find_api_event -> the first event linked to the same action
    for e in ev.iter().filter(|e| e.action.is_some()) {
        let a = e.action.unwrap();
        let pos = st.find_api_event(id, Some(a), None).unwrap().expect("linked");
        assert!(pos <= e.index);
        assert_eq!(ev[pos as usize].action, Some(a));
        assert_eq!(Some(actions[a as usize].start_ns), e.start_ns);
    }
    // every action has an event; the batched draw maps to the first of its 10 calls
    for a in actions.iter() {
        assert!(st.find_api_event(id, Some(a.id), None).unwrap().is_some(), "{}", a.name);
    }
    let b0 = st.find_api_event(id, Some(batched[0].id), None).unwrap().unwrap();
    assert_eq!(ev.iter().filter(|e| e.action == Some(batched[0].id)).count(), 10);
    assert_eq!(ev[b0 as usize].function_name, "vkCmdDrawIndexed");
    // ranges: pipeline -> its bind call; command buffer -> first timed call inside it
    let p0 = st.find_api_event(id, None, Some(pipelines[0].id)).unwrap().unwrap();
    assert_eq!(ev[p0 as usize].call_type, "bind_pipeline");
    let c0 = st.find_api_event(id, None, Some(cbs[0].id)).unwrap().unwrap();
    assert!(ev[c0 as usize].start_ns.unwrap() >= cbs[0].start_ns);
}

/// Some optional queries fail: the import still completes without them.
struct Flaky {
    inner: Replayer,
}

impl ngfx_client::McpCall for Flaky {
    fn call(&mut self, tool: &str, args: serde_json::Value) -> ngfx_client::Result<serde_json::Value> {
        if args["kind"] == "barriers" || (args["kind"] == "pipelines" && args["device_index"] == 1) {
            return Err(ngfx_client::Error::Tool {
                code: "gpu_trace_gtapi_failed".into(),
                message: "GTAPI result 4".into(),
                payload: serde_json::json!({"error_code": "gpu_trace_gtapi_failed", "gt_result": 4}),
            });
        }
        self.inner.call(tool, args)
    }
}

struct NoApi(Replayer);

impl ngfx_client::McpCall for NoApi {
    fn call(&mut self, tool: &str, args: serde_json::Value) -> ngfx_client::Result<serde_json::Value> {
        if args["query"] == "api_events" {
            return Err(ngfx_client::Error::Rpc { code: -32602, message: "schema".into(), data: serde_json::Value::Null });
        }
        self.0.call(tool, args)
    }
}

#[test]
fn failing_range_kinds_and_api_events_are_skipped() {
    let mut st = Store::open_in_memory().unwrap();
    let cancel = AtomicBool::new(false);
    let mut flaky = Flaky { inner: fixture("oit.jsonl.gz") };
    let id = ingest::import_trace(&mut flaky, &mut st, OIT_PATH, &ImportOptions::default(), &mut |_, _, _, _| {}, &cancel)
        .expect("import despite failing kinds");
    let ranges = st.ranges(id).unwrap();
    assert!(ranges.iter().all(|r| r.kind != RangeKind::Barrier));
    assert_eq!(ranges.iter().filter(|r| r.kind == RangeKind::Pipeline).count(), 9);
    assert_eq!(st.trace_detail(id).unwrap().api_event_count, 169);
    // barrier calls stay listed but unlinked
    let page = st.api_events(id, 0, 500).unwrap();
    assert!(page.events.iter().filter(|e| e.call_type == "barrier").all(|e| e.range.is_none()));
    assert_eq!(st.list_traces().unwrap().len(), 1);

    // api_events failing outright: no events, a warning, still complete
    let mut no_api = NoApi(fixture("oit.jsonl.gz"));
    let id = ingest::import_trace(&mut no_api, &mut st, OIT_PATH, &ImportOptions::default(), &mut |_, _, _, _| {}, &cancel)
        .expect("import without api events");
    let d = st.trace_detail(id).unwrap();
    assert_eq!(d.api_event_count, 0);
    assert!(d.meta.warnings.iter().any(|w| w.contains("API calls")), "{:?}", d.meta.warnings);
    assert_eq!(st.actions(id).unwrap().iter().filter(|a| a.label == "InterlockColor · vkCmdDrawIndexed").count(), 3);
    assert_eq!(st.list_traces().unwrap().len(), 2);
}


#[test]
fn rt_scene_derived_values() {
    let mut rp = fixture("rt_scene.jsonl.gz");
    let mut st = Store::open_in_memory().unwrap();
    let opts = ImportOptions { metrics: vec!["SM Throughput".into()], exact_values: false, max_value_frames: 200 };
    let t0 = std::time::Instant::now();
    let (id, _) = import(&mut rp, &mut st, RT_SCENE_PATH, &opts);
    eprintln!("rt_scene import took {:?}", t0.elapsed());

    let d = st.trace_detail(id).unwrap();
    let m = &d.meta;
    assert_eq!(m.frame_source, "period");
    assert_eq!(m.frame_count, 500);
    assert_eq!(m.action_count, 17_000);
    assert_eq!(m.gpu_clocks.as_deref(), Some("Locked to Base"));
    assert_eq!(m.sample_interval_ns, Some(6086.0));
    assert_eq!(m.warp_sampling_interval, Some(2048));
    assert_eq!(m.app_name.as_deref(), Some("rt_scene.exe"));
    assert_eq!(m.duration_ns, 1_250_163_584.0);
    assert!(m.warnings.iter().any(|w| w.contains("sampling data was dropped")), "{:?}", m.warnings);
    let cov = m.metric_coverage_end_ns.expect("coverage end");
    assert!((cov - 339_353_440.0).abs() < 1.0, "coverage {cov}");

    // one queue (the CUDA device has none), named after its API
    assert_eq!(d.queues.len(), 1);
    assert!(d.markers.is_empty());

    // API calls and queue ranges: pipelines are raw handles, command buffers default names
    assert_eq!(d.api_event_count, 60_500);
    let ranges = st.ranges(id).unwrap();
    let n = |k: RangeKind| ranges.iter().filter(|r| r.kind == k).count();
    assert_eq!(
        (n(RangeKind::Pipeline), n(RangeKind::CommandBuffer), n(RangeKind::Submit), n(RangeKind::Barrier), n(RangeKind::Sync)),
        (14_000, 1_500, 1_500, 14_000, 0)
    );
    assert!(ranges.iter().all(|r| r.debug_name.is_none()));
    let tail = st.api_events(id, 60_000, 5000).unwrap();
    assert_eq!(tail.events.len(), 500);
    assert!(tail.events.iter().all(|e| e.frame.is_some()));

    // frames: 34 actions each
    let actions = st.actions(id).unwrap();
    assert!(actions.iter().all(|a| a.label == a.base_name));
    eprintln!("rt_scene actions with a pipeline: {}", actions.iter().filter(|a| a.pipeline.is_some()).count());
    let mut per_frame = vec![0u32; 500];
    for a in &actions {
        per_frame[a.frame.expect("every action in a frame") as usize] += 1;
    }
    assert!(per_frame.iter().all(|&n| n == 34));
    assert_eq!(d.passes.len(), 34);

    // contexts: devenv.exe interference
    let foreign: Vec<_> = d.contexts.iter().filter(|c| !c.is_target).collect();
    assert_eq!(foreign.len(), 1);
    assert_eq!(foreign[0].process_name, "devenv.exe");
    assert!((foreign[0].end_ns - foreign[0].start_ns - 272_736.0).abs() < 1.0);
    assert!(d.contexts.iter().filter(|c| c.is_target).all(|c| c.process_name == "rt_scene.exe"));

    // series and derived values
    assert_eq!(count(&st, "SELECT count(*) FROM samples WHERE trace_id = ?", id), 55_700);
    let covered = actions.iter().filter(|a| a.end_ns <= cov).count() as i64;
    let with_value = count(&st, "SELECT count(*) FROM action_values WHERE trace_id = ? AND value IS NOT NULL", id);
    assert_eq!(with_value, covered);
    let beyond = count(
        &st,
        "SELECT count(*) FROM action_values v JOIN actions a ON a.trace_id = v.trace_id AND a.id = v.action_id \
         WHERE v.trace_id = ?1 AND a.end_ns > (SELECT metric_coverage_end_ns FROM traces WHERE trace_id = ?1)",
        id,
    );
    assert_eq!(beyond, 0);
    eprintln!("covered actions: {covered}");

    let stats = st.pass_stats(id, None, &[SM]).unwrap();
    assert_eq!(stats.len(), 34);
    for p in &stats {
        eprintln!(
            "{:<32} dur med {:>10.0} cv {:.3} | SM {:?}",
            p.pass.label,
            p.duration_ns.median,
            p.duration_ns.cv,
            p.metrics[0].1.map(|s| (s.n, (s.median * 100.0).round() / 100.0, (s.cv * 1000.0).round() / 1000.0))
        );
    }
    assert!(stats.iter().all(|p| p.duration_ns.n == 500));
    assert!(stats.windows(2).all(|w| w[0].pass.order_ns <= w[1].pass.order_ns));
    // the import's values are derived from the samples (not Nsight's): no pass value is shown from them, the
    // 134 frames with metric data are pending Nsight's values (docs/ALL_METRICS.md "Nsight-exact values")
    assert!(stats.iter().all(|p| p.metrics[0].1.is_none() && (134..=135).contains(&p.pending[0])), "{:?}", stats[0].pending);
    assert!(
        stats.iter().any(|p| p.duration_ns.median > 0.8e6 && p.duration_ns.median < 1.2e6),
        "no ~1 ms pass"
    );
}

#[test]
fn cancel_removes_partial_trace() {
    let mut rp = fixture("oit.jsonl.gz");
    let mut st = Store::open_in_memory().unwrap();
    let cancel = AtomicBool::new(false);
    let r = ingest::import_trace(
        &mut rp,
        &mut st,
        OIT_PATH,
        &ImportOptions::default(),
        &mut |phase, _, _, _| {
            if phase == "values" {
                cancel.store(true, Ordering::Relaxed);
            }
        },
        &cancel,
    );
    assert!(matches!(r, Err(ingest::Error::Cancelled)), "{r:?}");
    assert!(st.list_traces().unwrap().is_empty());
    assert_eq!(st.connection().query_row("SELECT count(*) FROM actions", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    assert_eq!(st.connection().query_row("SELECT count(*) FROM samples", [], |r| r.get::<_, i64>(0)).unwrap(), 0);

    // cancelled before anything: no MCP call needed
    let pre = AtomicBool::new(true);
    let r = ingest::import_trace(&mut rp, &mut st, OIT_PATH, &ImportOptions::default(), &mut |_, _, _, _| {}, &pre);
    assert!(matches!(r, Err(ingest::Error::Cancelled)));
}

/// rt_scene has no recorded `value` calls: serve them from a stub to exercise the exact-values path
/// (frame cap, gt_result 5 stop, derived fill-in for actions not fetched).
struct ValueStub {
    inner: Replayer,
    /// `queue_range_index` from which `value` fails with gt_result 5.
    fail_from: u64,
    calls: u64,
}

impl ngfx_client::McpCall for ValueStub {
    fn call(&mut self, tool: &str, args: serde_json::Value) -> ngfx_client::Result<serde_json::Value> {
        if args["query"] == "value" {
            self.calls += 1;
            let qri = args["range_selector"]["queue_range_index"].as_u64().unwrap();
            if qri >= self.fail_from {
                return Err(ngfx_client::Error::Tool {
                    code: "gpu_trace_gtapi_failed".into(),
                    message: "GT_SubMetric_GetValueInRange failed with GTAPI result 5".into(),
                    payload: serde_json::json!({"error_code": "gpu_trace_gtapi_failed", "gt_result": 5}),
                });
            }
            return Ok(serde_json::json!({"value": 1000.0 + qri as f64, "value_type": "rate_percent"}));
        }
        self.inner.call(tool, args)
    }
}

#[test]
fn rt_scene_exact_values_capped_and_stopped() {
    let mut st = Store::open_in_memory().unwrap();
    let opts = ImportOptions { metrics: vec!["SM Throughput".into()], exact_values: true, max_value_frames: 10 };

    // cap: 10 frames × 34 actions fetched exactly, the rest of the covered actions derived
    let mut stub = ValueStub { inner: fixture("rt_scene.jsonl.gz"), fail_from: u64::MAX, calls: 0 };
    let (id, phases) = import_any(&mut stub, &mut st, &opts);
    assert_eq!(stub.calls, 340);
    assert!(phases.iter().any(|p| p.0 == "values" && p.1 == 200));
    let exact = count(&st, "SELECT count(*) FROM action_values WHERE trace_id = ? AND exact AND value >= 1000", id);
    assert_eq!(exact, 340);
    let derived = count(&st, "SELECT count(*) FROM action_values WHERE trace_id = ? AND NOT exact", id);
    assert_eq!(exact + derived, 4565);

    // gt_result 5 stops the metric: one failing call, later actions only derived
    let mut stub = ValueStub { inner: fixture("rt_scene.jsonl.gz"), fail_from: 100, calls: 0 };
    let (id, _) = import_any(&mut stub, &mut st, &opts);
    assert_eq!(stub.calls, 101);
    assert_eq!(count(&st, "SELECT count(*) FROM action_values WHERE trace_id = ? AND exact AND value IS NOT NULL", id), 100);
    assert_eq!(count(&st, "SELECT count(*) FROM action_values WHERE trace_id = ? AND exact AND value IS NULL", id), 1);
    assert_eq!(st.list_traces().unwrap().len(), 2);
}

fn import_any(mcp: &mut dyn ngfx_client::McpCall, store: &mut Store, opts: &ImportOptions) -> (i64, Vec<(String, u64, u64)>) {
    let cancel = AtomicBool::new(false);
    let mut phases: Vec<(String, u64, u64)> = Vec::new();
    let id = ingest::import_trace(mcp, store, RT_SCENE_PATH, opts, &mut |p, d, t, _| phases.push((p.to_string(), d, t)), &cancel)
        .expect("import");
    (id, phases)
}
