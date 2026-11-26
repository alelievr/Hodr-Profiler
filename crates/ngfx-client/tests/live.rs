//! Live tests against the real `ngfx-mcp.exe`. Run with `cargo test -p ngfx-client -- --ignored`.

use ngfx_client::{Error, McpCall, StdioClient, call_paged};
use serde_json::json;

/// The OIT sample trace (`HODR_TRACE_DIR`, default `C:/traces`).
fn oit() -> String {
    format!("{}/vk_order_independent_transparency.ngfx-gputrace", std::env::var("HODR_TRACE_DIR").unwrap_or_else(|_| "C:/traces".into()))
}

#[test]
#[ignore = "needs Nsight Graphics >= 2026.4 and the oit trace"]
fn live_open_oit_trace() {
    let mut c = StdioClient::spawn(None).expect("spawn ngfx-mcp");
    c.set_timeout(120_000);
    let open = c.call("gpu_trace.open_trace", json!({"path": oit()})).expect("open_trace");
    let tid = open["trace_id"].as_str().expect("trace_id").to_string();
    assert_eq!(open["trace_info"]["frame_count"], 3);

    let frames = call_paged(&mut c, "gpu_trace.get_timeline_structure", json!({"trace_id": tid, "query": "frames"}), 2).unwrap();
    assert_eq!(frames.len(), 3);

    let actions = call_paged(
        &mut c,
        "gpu_trace.get_timeline_events",
        json!({"trace_id": tid, "query": "queue_ranges", "kind": "actions", "device_index": 0, "queue_index": 0}),
        5,
    )
    .unwrap();
    assert_eq!(actions.len(), 18);

    // Tool error: no such info table.
    let e = c.call("gpu_trace.get_trace_info", json!({"trace_id": tid, "query": "info_table_entries", "table_index": 99})).unwrap_err();
    assert_eq!(e.tool_code(), Some("gpu_trace_gtapi_failed"), "{e}");

    // RPC error: schema violation (missing queue_index).
    let e = c.call("gpu_trace.get_timeline_events", json!({"trace_id": tid, "query": "markers", "device_index": 0})).unwrap_err();
    assert!(matches!(e, Error::Rpc { .. }), "{e}");

    // Client still usable after errors.
    let s = c.call("gpu_trace.get_trace_info", json!({"trace_id": tid, "query": "summary"})).unwrap();
    assert_eq!(s["trace_id"], tid.as_str());
}
