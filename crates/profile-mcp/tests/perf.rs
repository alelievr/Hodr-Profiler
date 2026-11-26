//! Tool latency on a 100k-action store (budget: every tool < 50 ms). Run with
//! `cargo test -p profile-mcp --release --test perf -- --ignored --nocapture`.

mod common;

use std::time::{Duration, Instant};

use model::*;
use profile_mcp::Selection;
use serde_json::json;
use store::Store;

const FRAMES: u32 = 500;
const PER_FRAME: u32 = 200; // actions per frame → 100k actions
const MARKERS_PER_FRAME: u32 = 20; // each encloses 10 actions
const FRAME_NS: f64 = 16_600_000.0;
const METRICS: u32 = 7;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn build(st: &mut Store) -> i64 {
    let mut rng = Lcg(7);
    let n = FRAMES * PER_FRAME;
    let id = st
        // built from JSON so fields added to TraceMeta later (with serde defaults) need no change here
        .create_trace(&serde_json::from_value::<TraceMeta>(json!({
            "id": 0, "path": "C:/t/big.ngfx-gputrace", "name": "big", "importedAtMs": 0, "appName": "big.exe",
            "gpuName": "NVIDIA GeForce RTX 5090", "gpuClocks": "Locked to Base", "metricSet": "Top-Level Triage",
            "sampleIntervalNs": 6086.0, "warpSamplingInterval": 2048, "pmBandwidthMb": 16000,
            "durationNs": FRAMES as f64 * FRAME_NS, "frameCount": FRAMES, "actionCount": n,
            "metricCoverageEndNs": null, "frameSource": "api", "warnings": [],
        })).unwrap())
        .unwrap();
    let frames: Vec<Frame> =
        (0..FRAMES).map(|f| Frame { index: f, start_ns: f as f64 * FRAME_NS, end_ns: (f + 1) as f64 * FRAME_NS }).collect();
    st.insert_frames(id, &frames).unwrap();
    st.insert_queues(id, &[Queue { device_index: 0, queue_index: 0, row: 0, kind: "graphics".into(), name: "Graphics".into() }])
        .unwrap();
    let passes: Vec<PassKey> = (0..PER_FRAME)
        .map(|p| PassKey { key: p, label: format!("Frame > Pass {} #{}", p / 10, p % 10), queue_row: 0, order_ns: p as f64 * 60_000.0 })
        .collect();
    st.insert_passes(id, &passes).unwrap();
    let mut markers = Vec::new();
    let mut ranges = Vec::new();
    let mut actions = Vec::new();
    for f in 0..FRAMES {
        let base = f as f64 * FRAME_NS;
        for m in 0..MARKERS_PER_FRAME {
            let mid = f * MARKERS_PER_FRAME + m;
            let s = base + m as f64 * 600_000.0;
            markers.push(Marker { id: mid, queue_row: 0, parent: None, depth: 0, name: format!("Pass {m}"), start_ns: s, end_ns: s + 600_000.0, frame: Some(f) });
            ranges.push(QueueRange {
                id: mid,
                kind: RangeKind::Pipeline,
                queue_row: 0,
                index: mid,
                name: format!("Pipe{m} | VkPipeline"),
                debug_name: Some(format!("Pipe{m}")),
                start_ns: s,
                end_ns: s + 600_000.0,
                frame: Some(f),
            });
        }
        for p in 0..PER_FRAME {
            let i = f * PER_FRAME + p;
            let s = base + p as f64 * 60_000.0 + rng.next() * 500.0;
            actions.push(Action {
                id: i,
                queue_row: 0,
                queue_range_index: i,
                frame: Some(f),
                name: format!("vkCmdDispatch ({p})"),
                base_name: "vkCmdDispatch".into(),
                start_ns: s,
                end_ns: s + 20_000.0 + (p % 13) as f64 * 2_000.0 + rng.next() * 1_000.0,
                pass_key: p,
                marker: Some(f * MARKERS_PER_FRAME + p / 10),
                pipeline: Some(f * MARKERS_PER_FRAME + p / 10),
                label: format!("Pipe{} · vkCmdDispatch", p / 10),
            });
        }
    }
    st.insert_markers(id, &markers).unwrap();
    st.insert_ranges(id, &ranges).unwrap();
    st.insert_actions(id, &actions).unwrap();
    let names = ["SM Throughput", "L1TEX Throughput", "VRAM Total Bandwidth", "SM Issue Stage Throughput", "CS Register Allocation (Sync)", "Pixel Register Allocation", "Active Thread Groups in SM (sync)"];
    let infos: Vec<MetricInfo> = (0..340)
        .map(|m| MetricInfo {
            key: MetricKey { metric_index: m, sub_index: 0 },
            name: names.get(m as usize).map_or_else(|| format!("Catalog metric {m}"), |s| s.to_string()),
            full_id: format!("GPUTrace.metric_{m}"),
            category: String::new(),
            description: String::new(),
            value_type: Some("rate_percent".into()),
            max_value: Some(100.0),
            has_series: false,
            has_values: false,
        })
        .collect();
    st.insert_metrics(id, &infos).unwrap();
    for m in 0..METRICS {
        let vals: Vec<(u32, Option<f64>)> = actions.iter().map(|a| (a.id, Some(rng.next() * 100.0))).collect();
        st.insert_action_values(id, MetricKey { metric_index: m, sub_index: 0 }, &vals, true).unwrap();
    }
    let total = FRAMES as f64 * FRAME_NS;
    let ns = 100_000;
    let w = total / ns as f64;
    for m in 0..2 {
        let samples: Vec<(f64, f64, f64)> = (0..ns).map(|i| (i as f64 * w, (i + 1) as f64 * w, rng.next() * 100.0)).collect();
        st.insert_samples(id, MetricKey { metric_index: m, sub_index: 0 }, &samples).unwrap();
    }
    // 300k API events: per action an action call plus a bind and a rangeless call
    let mut events = Vec::with_capacity(3 * n as usize);
    for a in &actions {
        let i = events.len() as u32;
        events.push(ApiEvent { index: i, queue_row: Some(0), frame: a.frame, function_name: "vkCmdBindPipeline".into(), call_type: "bind_pipeline".into(), marker: a.marker, action: None, range: a.pipeline, start_ns: Some(a.start_ns), end_ns: Some(a.end_ns) });
        events.push(ApiEvent { index: i + 1, queue_row: Some(0), frame: a.frame, function_name: "vkCmdPushConstants".into(), call_type: "generic_rangeless".into(), marker: a.marker, action: None, range: None, start_ns: None, end_ns: None });
        events.push(ApiEvent { index: i + 2, queue_row: Some(0), frame: a.frame, function_name: "vkCmdDispatch".into(), call_type: "action".into(), marker: a.marker, action: Some(a.id), range: None, start_ns: Some(a.start_ns), end_ns: Some(a.end_ns) });
    }
    for chunk in events.chunks(10_000) {
        st.insert_api_events(id, chunk).unwrap();
    }
    st.mark_trace_complete(id).unwrap();
    id
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

#[test]
#[ignore]
fn tools_under_50ms_on_100k_actions() {
    let mut st = Store::open_in_memory().unwrap();
    let t = Instant::now();
    let id = build(&mut st);
    println!("built 100k-action store in {:.0} ms", ms(t.elapsed()));
    let s = common::server(&st);
    let mid = FRAMES as f64 / 2.0 * FRAME_NS;
    let cases = vec![
        ("list_traces", json!({})),
        ("trace_overview", json!({"trace": id})),
        ("frame_summary (500 frames)", json!({"trace": id})),
        ("frame_summary (1 frame)", json!({"trace": id, "frame": 250})),
        ("top_passes time", json!({"trace": id, "limit": 20})),
        ("top_passes metric", json!({"trace": id, "sort_by": "metric", "metric": "SM Throughput"})),
        ("pass_stats (7 metrics, 500 frames)", json!({"trace": id, "pass_key": 17})),
        ("query_range (1 frame, all kinds)", json!({"trace": id, "t0_ns": mid, "t1_ns": mid + FRAME_NS, "include": ["actions", "markers", "ranges", "api_events"]})),
        ("metric_in_range (full, 32 buckets)", json!({"trace": id, "metric": "SM Throughput", "t0_ns": 0, "t1_ns": FRAMES as f64 * FRAME_NS, "buckets": 32})),
        ("metric_in_range (1 frame)", json!({"trace": id, "metric": "L1TEX Throughput", "t0_ns": mid, "t1_ns": mid + FRAME_NS})),
        ("api_calls @150k", json!({"trace": id, "offset": 150_000})),
        ("api_calls anchored on action", json!({"trace": id, "action_id": 66_666})),
        ("api_calls filtered", json!({"trace": id, "function": "dispatch", "frame": 400})),
        ("compare_traces (self)", json!({"trace_a": id, "trace_b": id})),
        ("get_selection", json!({})),
        ("triage_guide", json!({})),
    ];
    s.selection().set(Some(Selection { trace_id: Some(id), action_id: Some(5000), pass_key: Some(3), frame_start: Some(10), frame_end: Some(20), ..Default::default() }));
    let mut worst = 0.0f64;
    println!("{:<40} {:>8} {:>10} {:>8}", "tool", "cold ms", "warm ms", "bytes");
    let mut over = Vec::new();
    for (name, args) in cases {
        let tool = name.split_whitespace().next().unwrap();
        let t = Instant::now();
        let out = s.call_blocking(tool, args.clone()).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let cold = t.elapsed();
        let mut v: Vec<Duration> = (0..7)
            .map(|_| {
                let t = Instant::now();
                let _ = s.call_blocking(tool, args.clone());
                t.elapsed()
            })
            .collect();
        v.sort();
        let warm = ms(v[3]);
        worst = worst.max(warm);
        println!("{name:<40} {:>8.1} {:>10.1} {:>8}", ms(cold), warm, out.to_string().len());
        if warm >= 50.0 {
            over.push(format!("{name}: {warm:.1} ms"));
        }
    }
    println!("worst warm median {worst:.1} ms");
    assert!(over.is_empty(), "over the 50 ms budget: {over:?}");
}
