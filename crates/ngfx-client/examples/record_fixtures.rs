//! Record import-shaped MCP sessions into `fixtures/mcp/*.jsonl.gz` from the live server.
//!
//! ```text
//! cargo run -p ngfx-client --example record_fixtures [oit|rt_scene ...] [--out DIR]
//! ```
//! Both traces open offline (no GPU work). The recorded calls are exactly the ones an importer makes,
//! with the argument shapes documented in docs/CONTRACT.md §"Recorded response shapes".

use std::path::{Path, PathBuf};
use std::time::Instant;

use ngfx_client::{McpCall, Recorder, Result, StdioClient, call_paged};
use serde_json::{Value, json};

/// Folder of the source traces (`HODR_TRACE_DIR`, default `C:/traces`).
fn trace_dir() -> String {
    std::env::var("HODR_TRACE_DIR").unwrap_or_else(|_| "C:/traces".into())
}

struct Session {
    name: &'static str,
    path: String,
    description: &'static str,
    /// Metric names whose series (all sub-metrics) are recorded.
    series: Vec<&'static str>,
    /// Record the exact per-action `value` for every action × every `series` sub-metric.
    values: bool,
}

fn sessions() -> Vec<Session> {
    vec![
        Session {
            name: "oit",
            path: format!("{}/vk_order_independent_transparency.ngfx-gputrace", trace_dir()),
            description: "vk_order_independent_transparency: presenting Vulkan app, 3 API frames, 27 debug markers, 2 devices (Vulkan + D3D12)",
            series: model::DEFAULT_METRICS.to_vec(),
            values: true,
        },
        Session {
            name: "rt_scene",
            path: format!("{}/long16000.ngfx-gputrace", trace_dir()),
            description: "rt_scene: headless Vulkan, 17000 actions, 1500 submits, no API frames, 16000 MB/s, sampling dropped after ~340 ms",
            series: vec!["SM Throughput"],
            values: false,
        },
    ]
}

const PAGE: u32 = 10_000;
const CATALOG_PAGE: u32 = 1_000;
/// Queue range kinds recorded besides `actions` (and `markers`, a separate query).
const RANGE_KINDS: [&str; 5] = ["pipelines", "command_buffers", "submits", "barriers", "sync_events"];

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut out = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp");
    if let Some(i) = args.iter().position(|a| a == "--out") {
        if let Some(dir) = args.get(i + 1) {
            out = PathBuf::from(dir);
        }
        args.drain(i..(i + 2).min(args.len()));
    }
    std::fs::create_dir_all(&out)?;
    let exe = StdioClient::locate_exe()?;
    eprintln!("using {}", exe.display());
    for s in sessions() {
        if !args.is_empty() && !args.iter().any(|a| a == s.name) {
            continue;
        }
        let file = out.join(format!("{}.jsonl.gz", s.name));
        let t0 = Instant::now();
        let mut client = StdioClient::spawn(Some(&exe))?;
        client.set_timeout(600_000);
        let mut rec = Recorder::create(client, &file)?;
        rec.write_meta(json!({
            "fixture": s.name,
            "description": s.description,
            "trace_path": s.path,
            "ngfx_mcp_exe": exe.display().to_string(),
            "series_metrics": s.series,
            "values": s.values,
            "page": PAGE,
            "catalog_page": CATALOG_PAGE,
        }))?;
        import_session(&mut rec, &s)?;
        let calls = rec.calls();
        rec.finish()?;
        let size = std::fs::metadata(&file)?.len();
        eprintln!("{}: {calls} calls, {:.2} MB, {:.1} s -> {}", s.name, size as f64 / 1e6, t0.elapsed().as_secs_f64(), file.display());
    }
    Ok(())
}

/// Paged list call; errors are recorded by the recorder and reported here, not fatal.
fn paged(mcp: &mut dyn McpCall, tool: &str, args: Value, page: u32) -> Vec<Value> {
    let what = format!("{tool} {args}");
    match call_paged(mcp, tool, args, page) {
        Ok(v) => {
            eprintln!("  {} records  {}", v.len(), short(&what));
            v
        }
        Err(e) => {
            eprintln!("  ERR {e}  {}", short(&what));
            Vec::new()
        }
    }
}

fn short(s: &str) -> &str {
    match s.char_indices().nth(160) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

fn u(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

fn import_session(mcp: &mut dyn McpCall, s: &Session) -> Result<()> {
    const TI: &str = "gpu_trace.get_trace_info";
    const TS: &str = "gpu_trace.get_timeline_structure";
    const TE: &str = "gpu_trace.get_timeline_events";
    const MC: &str = "gpu_trace.get_metric_catalog";
    const MD: &str = "gpu_trace.get_metric_data";

    let open = mcp.call("gpu_trace.open_trace", json!({"path": s.path}))?;
    let Some(tid) = open.get("trace_id").and_then(Value::as_str).map(str::to_string) else {
        return Err(ngfx_client::Error::Protocol(format!("open_trace without trace_id: {open}")));
    };
    eprintln!("{}: opened {tid}", s.name);

    // Trace info and settings.
    mcp.call(TI, json!({"trace_id": tid, "query": "summary"}))?;
    paged(mcp, TI, json!({"trace_id": tid, "query": "notifications"}), PAGE);
    paged(mcp, TI, json!({"trace_id": tid, "query": "warnings"}), PAGE);
    let tables = paged(mcp, TI, json!({"trace_id": tid, "query": "info_tables"}), PAGE);
    for t in &tables {
        if let Some(ti) = u(t, "table_index") {
            paged(mcp, TI, json!({"trace_id": tid, "query": "info_table_entries", "table_index": ti}), PAGE);
        }
    }

    // Timeline structure.
    let devices = paged(mcp, TS, json!({"trace_id": tid, "query": "devices"}), PAGE);
    paged(mcp, TS, json!({"trace_id": tid, "query": "frames"}), PAGE);
    paged(mcp, TS, json!({"trace_id": tid, "query": "context_ranges"}), PAGE);
    let mut queues: Vec<(u64, u64)> = Vec::new();
    for d in &devices {
        let Some(di) = u(d, "device_index") else { continue };
        for q in paged(mcp, TS, json!({"trace_id": tid, "query": "queues", "device_index": di}), PAGE) {
            if let Some(qi) = u(&q, "queue_index") {
                queues.push((di, qi));
            }
        }
        paged(mcp, TS, json!({"trace_id": tid, "query": "marker_domains", "device_index": di}), PAGE);
    }

    // Events per queue.
    let mut actions: Vec<(u64, u64, u64)> = Vec::new();
    for &(di, qi) in &queues {
        let recs = paged(
            mcp,
            TE,
            json!({"trace_id": tid, "query": "queue_ranges", "kind": "actions", "device_index": di, "queue_index": qi}),
            PAGE,
        );
        actions.extend(recs.iter().filter_map(|a| u(a, "action_index")).map(|ai| (di, qi, ai)));
        paged(mcp, TE, json!({"trace_id": tid, "query": "markers", "device_index": di, "queue_index": qi}), PAGE);
    }

    // Other queue ranges and API events (feature 2).
    for &(di, qi) in &queues {
        for kind in RANGE_KINDS {
            paged(
                mcp,
                TE,
                json!({"trace_id": tid, "query": "queue_ranges", "kind": kind, "device_index": di, "queue_index": qi}),
                PAGE,
            );
        }
    }
    paged(mcp, TE, json!({"trace_id": tid, "query": "api_events"}), PAGE);

    // Metrics.
    let catalog = paged(mcp, MC, json!({"trace_id": tid, "query": "metrics"}), CATALOG_PAGE);
    paged(mcp, MD, json!({"trace_id": tid, "query": "sample_timings"}), PAGE);
    let mut keys: Vec<(u64, u64)> = Vec::new();
    for name in &s.series {
        let Some(m) = catalog.iter().find(|m| m.get("name").and_then(Value::as_str) == Some(name)) else {
            eprintln!("  metric {name:?} not in catalog");
            continue;
        };
        let Some(mi) = u(m, "metric_index") else { continue };
        for sm in m.get("sub_metrics").and_then(Value::as_array).into_iter().flatten() {
            if sm.get("has_samples").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            if let Some(si) = u(sm, "sub_metric_index") {
                keys.push((mi, si));
            }
        }
    }
    for &(mi, si) in &keys {
        paged(mcp, MD, json!({"trace_id": tid, "query": "samples", "metric_index": mi, "sub_metric_index": si}), PAGE);
    }

    if s.values {
        let t0 = Instant::now();
        let (mut ok, mut null, mut err) = (0u32, 0u32, 0u32);
        for &(di, qi, ai) in &actions {
            for &(mi, si) in &keys {
                let args = json!({
                    "trace_id": tid, "query": "value", "metric_index": mi, "sub_metric_index": si,
                    "range_selector": {"type": "queue_range", "device_index": di, "queue_index": qi,
                                       "queue_range_kind": "actions", "queue_range_index": ai},
                });
                match mcp.call(MD, args) {
                    Ok(v) if v.get("value").is_some_and(|x| !x.is_null()) => ok += 1,
                    Ok(_) => null += 1,
                    Err(_) => err += 1,
                }
            }
        }
        eprintln!(
            "  value: {} actions x {} sub-metrics: {ok} values, {null} null, {err} errors in {:.1} s",
            actions.len(),
            keys.len(),
            t0.elapsed().as_secs_f64()
        );
    }
    Ok(())
}
