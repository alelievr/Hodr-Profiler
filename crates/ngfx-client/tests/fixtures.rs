//! Replays the recorded sessions in fixtures/mcp (no Nsight needed).

use std::path::PathBuf;

use ngfx_client::{Error, McpCall, Replayer, call_paged};
use serde_json::json;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp").join(name)
}

#[test]
fn oit_fixture_replays_import_calls() {
    let mut r = Replayer::open(&fixture("oit.jsonl.gz")).unwrap();
    // Any path / trace id works.
    let open = r.call("gpu_trace.open_trace", json!({"path": "X:/somewhere/oit.ngfx-gputrace"})).unwrap();
    assert_eq!(open["trace_info"]["frame_count"], 3);
    let tid = "gpu-trace-other";
    let frames = call_paged(&mut r, "gpu_trace.get_timeline_structure", json!({"trace_id": tid, "query": "frames"}), 10_000).unwrap();
    assert_eq!(frames.len(), 3);
    let actions = call_paged(
        &mut r,
        "gpu_trace.get_timeline_events",
        json!({"trace_id": tid, "query": "queue_ranges", "kind": "actions", "device_index": 0, "queue_index": 0}),
        500,
    )
    .unwrap();
    assert_eq!(actions.len(), 18);
    let markers = call_paged(
        &mut r,
        "gpu_trace.get_timeline_events",
        json!({"trace_id": tid, "query": "markers", "device_index": 0, "queue_index": 0}),
        10_000,
    )
    .unwrap();
    assert_eq!(markers.len(), 27);
    // Queue without markers: recorded tool error.
    let e = call_paged(
        &mut r,
        "gpu_trace.get_timeline_events",
        json!({"trace_id": tid, "query": "markers", "device_index": 1, "queue_index": 0}),
        10_000,
    )
    .unwrap_err();
    assert_eq!(e.tool_code(), Some("gpu_trace_gtapi_failed"));
    // Exact per-action value.
    let v = r
        .call(
            "gpu_trace.get_metric_data",
            json!({"trace_id": tid, "query": "value", "metric_index": 10, "sub_metric_index": 0,
                   "range_selector": {"type": "queue_range", "device_index": 0, "queue_index": 0,
                                      "queue_range_kind": "actions", "queue_range_index": 2}}),
        )
        .unwrap();
    assert!(v["value"].is_number());
    // Feature 2: API events and the other queue range kinds.
    let events = call_paged(&mut r, "gpu_trace.get_timeline_events", json!({"trace_id": tid, "query": "api_events"}), 10_000).unwrap();
    assert_eq!(events.len(), 169);
    assert_eq!(events.iter().filter(|e| e.get("time_range").is_some()).count(), 97);
    for (kind, n) in [("pipelines", 9), ("command_buffers", 3), ("submits", 6), ("barriers", 30), ("sync_events", 3)] {
        let recs = call_paged(
            &mut r,
            "gpu_trace.get_timeline_events",
            json!({"trace_id": tid, "query": "queue_ranges", "kind": kind, "device_index": 0, "queue_index": 0}),
            10_000,
        )
        .unwrap();
        assert_eq!(recs.len(), n, "{kind}");
    }
    // Not recorded.
    assert!(matches!(r.call("gpu_trace.get_metric_catalog", json!({"trace_id": tid, "query": "metric_groups"})), Err(Error::Protocol(_))));
}

#[test]
fn rt_scene_fixture_pages_with_any_page_size() {
    let mut r = Replayer::open(&fixture("rt_scene.jsonl.gz")).unwrap();
    let actions = call_paged(
        &mut r,
        "gpu_trace.get_timeline_events",
        json!({"trace_id": "t", "query": "queue_ranges", "kind": "actions", "device_index": 0, "queue_index": 0}),
        500,
    )
    .unwrap();
    assert_eq!(actions.len(), 17_000);
    let samples = call_paged(
        &mut r,
        "gpu_trace.get_metric_data",
        json!({"trace_id": "t", "query": "samples", "metric_index": 10, "sub_metric_index": 0}),
        10_000,
    )
    .unwrap();
    assert_eq!(samples.len(), 55_700);
    let events = call_paged(&mut r, "gpu_trace.get_timeline_events", json!({"trace_id": "t", "query": "api_events"}), 10_000).unwrap();
    assert_eq!(events.len(), 60_500);
}

/// Feature 3: shader catalog, stall reason types and shader-profiler samples (recorded by
/// `cargo run -p ingest --example record_analysis`).
#[test]
fn oit_analysis_fixture_replays_shader_profiler_calls() {
    let mut r = Replayer::open(&fixture("oit_analyze.jsonl.gz")).unwrap();
    let tid = "t";
    let cat = |r: &mut Replayer, q: &str| {
        call_paged(r, "gpu_trace.get_shader_catalog", json!({"trace_id": tid, "device_index": 0, "query": q}), 10_000).unwrap()
    };
    let types = cat(&mut r, "stall_reason_types");
    assert_eq!(types.len(), 17);
    assert_eq!(types[13]["short_name"], "LGSB");
    assert_eq!(types[13]["color_rgba"].as_array().unwrap().len(), 4);
    let shaders = cat(&mut r, "shaders");
    assert_eq!(shaders.len(), 6);
    assert_eq!(shaders[0]["type"], "fragment");
    let pipelines = cat(&mut r, "pipelines");
    let color = pipelines.iter().find(|p| p["name"] == "InterlockColor").expect("InterlockColor pipeline");
    assert_eq!(color["shader_indices"], json!([0, 1]));
    assert!(pipelines.iter().any(|p| p["name"] == "0x000001ad80729cd0"));
    // the InterlockColor draw of frame 1 (queue range index 8), fragment shader
    let v = r
        .call(
            "gpu_trace.get_shader_profile",
            json!({"trace_id": tid, "device_index": 0, "query": "performance", "kind": "shader", "shader_index": 0,
                   "range_selector": {"type": "queue_range", "queue_range_kind": "actions", "queue_index": 0,
                                      "queue_range_index": 8, "device_index": 0}}),
        )
        .unwrap();
    let perf = &v["performance"];
    assert!(perf["sample_count"].as_u64().unwrap() > 10_000);
    assert_eq!(perf["stall_reasons"][0]["type_index"], 13);
    assert!(v["sample_summary"]["total_sample_count"].as_u64().unwrap() >= perf["sample_count"].as_u64().unwrap());
}
