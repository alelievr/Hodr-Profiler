//! Tool-level tests against a store populated from the recorded OIT session.

mod common;

use common::{call, oit_store, server};
use model::MetricKey;
use profile_mcp::Selection;
use serde_json::{Value, json};

const SM: MetricKey = MetricKey { metric_index: 10, sub_index: 0 };

fn err(s: &profile_mcp::ProfileServer, name: &str, args: Value) -> profile_mcp::ToolError {
    s.call_blocking(name, args).expect_err("expected a tool error")
}

#[test]
fn schemas_are_strict_objects() {
    let tools = profile_mcp::tool_list();
    assert_eq!(tools.len(), 37);
    for t in &tools {
        let s = &t.input_schema;
        assert_eq!(s.get("type"), Some(&json!("object")), "{}", t.name);
        assert_eq!(s.get("additionalProperties"), Some(&json!(false)), "{}", t.name);
        assert!(!s.contains_key("$defs") && !s.to_owned().iter().any(|(k, _)| k == "$ref"), "{} not inlined", t.name);
        assert!(t.description.as_ref().is_some_and(|d| d.len() > 40), "{}", t.name);
        assert!(t.name.chars().all(|c| c.is_ascii_lowercase() || c == '_'));
    }
    let qr = tools.iter().find(|t| t.name == "query_range").unwrap();
    let req = qr.input_schema["required"].as_array().unwrap();
    assert!(req.contains(&json!("t0_ns")) && req.contains(&json!("t1_ns")));
    let inc = &qr.input_schema["properties"]["include"].to_string();
    assert!(inc.contains("api_events") && inc.contains("markers"), "{inc}");
}

#[test]
fn overview_and_frames() {
    let (st, ids) = oit_store(1);
    let id = ids[0];
    let s = server(&st);

    let lt = call(&s, "list_traces", json!({}));
    assert_eq!(lt["total"], 1);
    assert_eq!(lt["traces"][0]["trace"], id);
    assert_eq!(lt["traces"][0]["frames"], 3);

    let o = call(&s, "trace_overview", json!({"trace": id}));
    assert_eq!(o["clocks_locked"], true);
    assert_eq!(o["pm_sample_interval_ns"], 24347.0);
    assert_eq!(o["frames"]["count"], 3);
    assert_eq!(o["frames"]["with_metrics"], 3);
    assert_eq!(o["queues"].as_array().unwrap().len(), 2);
    assert_eq!(o["markers"], 27);
    assert_eq!(o["api_calls"], 169);
    let sm = o["metrics"]["with_data"].as_array().unwrap().iter().find(|m| m["name"] == "SM Throughput").unwrap().clone();
    assert_eq!((sm["key"].as_str(), sm["unit"].as_str(), sm["per_action_values"].as_bool()), (Some("10:0"), Some("%"), Some(true)));
    assert_eq!(o["analysis"]["state"], "none");
    // default trace = latest
    assert_eq!(call(&s, "trace_overview", json!({}))["trace"], id);

    // frame_summary over all frames: passes sorted by median GPU time, each citable
    let fs = call(&s, "frame_summary", json!({"trace": id}));
    assert_eq!(fs["frames"]["n"], 3);
    let passes = fs["passes"].as_array().unwrap();
    assert!(!passes.is_empty());
    let med: Vec<f64> = passes.iter().map(|p| p["gpu_time_us"]["median"].as_f64().unwrap()).collect();
    assert!(med.windows(2).all(|w| w[0] >= w[1]), "{med:?}");
    for p in passes {
        let t = &p["typical"];
        assert!(t["action_id"].is_u64() && t["t0_ns"].is_i64() && t["t1_ns"].as_i64() >= t["t0_ns"].as_i64());
        assert!(p["pct_of_frame"].as_f64().unwrap() <= 100.0);
    }
    assert!(passes.iter().any(|p| p["marker_path"].as_str().is_some_and(|m| m.contains("Main Render Pass"))), "{passes:?}");
    assert!(fs["queues"][0]["busy_pct"].as_f64().unwrap() > 0.0);

    // the store's pass stats agree on the medians
    let ps = st.pass_stats(id, None, &[]).unwrap();
    for p in passes {
        let k = p["pass_key"].as_u64().unwrap() as u32;
        let sp = ps.iter().find(|x| x.pass.key == k).unwrap();
        assert!((p["gpu_time_us"]["median"].as_f64().unwrap() - sp.duration_ns.median / 1e3).abs() < 0.01);
        assert_eq!(p["label"], sp.pass.label);
    }

    // a single frame
    let f1 = call(&s, "frame_summary", json!({"trace": id, "frame": 1, "limit": 3}));
    assert_eq!((f1["frames"]["start"].as_u64(), f1["frames"]["end"].as_u64()), (Some(1), Some(1)));
    assert!(f1["passes"].as_array().unwrap().len() <= 3);
    assert!(f1["passes"].as_array().unwrap().iter().all(|p| p["typical"]["frame"] == 1));
    // busy time = union of the queue's action intervals in that frame
    let mut iv: Vec<(f64, f64)> =
        st.actions(id).unwrap().iter().filter(|a| a.frame == Some(1) && a.queue_row == 0).map(|a| (a.start_ns, a.end_ns)).collect();
    iv.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (mut busy, mut end) = (0.0, f64::MIN);
    for (s0, e0) in iv {
        busy += (e0 - s0.max(end)).max(0.0);
        end = end.max(e0);
    }
    let q0 = f1["queues"].as_array().unwrap().iter().find(|q| q["row"] == 0).unwrap();
    assert!((q0["busy_us_per_frame"].as_f64().unwrap() - busy / 1e3).abs() < 0.01, "{q0} vs {busy}");
    let e = err(&s, "frame_summary", json!({"trace": id, "frame": 9}));
    assert_eq!(e.code, "invalid_arguments");
}

#[test]
fn passes_and_stats() {
    let (st, ids) = oit_store(1);
    let id = ids[0];
    let s = server(&st);

    let tp = call(&s, "top_passes", json!({"trace": id, "sort_by": "metric", "metric": "SM Throughput", "limit": 50}));
    assert_eq!(tp["metric"]["key"], "10:0");
    let vals: Vec<f64> = tp["passes"].as_array().unwrap().iter().filter_map(|p| p["metric"]["median"].as_f64()).collect();
    assert!(!vals.is_empty());
    assert!(vals.windows(2).all(|w| w[0] >= w[1]), "{vals:?}");
    let by_key = call(&s, "top_passes", json!({"trace": id, "metric": "10:0", "limit": 2, "offset": 1}));
    assert_eq!(by_key["sort_by"], "time");
    assert_eq!(by_key["offset"], 1);
    assert!(by_key["passes"].as_array().unwrap().len() <= 2);
    assert_eq!(err(&s, "top_passes", json!({"trace": id, "sort_by": "metric"})).code, "invalid_arguments");
    assert_eq!(err(&s, "top_passes", json!({"trace": id, "metric": "Throughput"})).code, "invalid_arguments"); // ambiguous

    // slowest pass: duration + every metric with values, cross-checked against the store
    let fs = call(&s, "frame_summary", json!({"trace": id}));
    let top = &fs["passes"][0];
    let key = top["pass_key"].as_u64().unwrap() as u32;
    let p = call(&s, "pass_stats", json!({"trace": id, "pass_key": key}));
    assert_eq!(p["pass"]["pass_key"], key);
    assert_eq!(p["gpu_time"]["n"], 3);
    assert!(["reliable", "marginal", "noise"].contains(&p["gpu_time"]["reliability"].as_str().unwrap()));
    let metrics = p["metrics"].as_array().unwrap();
    assert!(metrics.len() >= 7, "{metrics:?}");
    let smj = metrics.iter().find(|m| m["key"] == "10:0").unwrap();
    let store_sm = st.pass_stats(id, None, &[SM]).unwrap().into_iter().find(|x| x.pass.key == key).unwrap().metrics[0].1.unwrap();
    assert!((smj["stats"]["median"].as_f64().unwrap() - store_sm.median).abs() <= store_sm.median.abs() * 1e-3 + 1e-9);
    assert_eq!(smj["source"], "nsight");
    assert!(smj["reliability"].is_string());
    let typical = &p["instances"]["typical"];
    assert!(typical["action_id"].is_u64() && typical["t0_ns"].is_i64());
    // by label, and restricted metrics
    let label = p["pass"]["label"].as_str().unwrap().to_string();
    let p2 = call(&s, "pass_stats", json!({"trace": id, "pass_label": label, "metrics": ["SM Throughput", "7:2"], "frame_start": 1}));
    assert_eq!(p2["pass"]["pass_key"], key);
    assert_eq!(p2["gpu_time"]["n"], 2);
    assert_eq!(p2["metrics"].as_array().unwrap().len(), 2);
    assert_eq!(p2["metrics"][1]["unit"], "GB/s");
    assert_eq!(err(&s, "pass_stats", json!({"trace": id})).code, "invalid_arguments");
    assert_eq!(err(&s, "pass_stats", json!({"trace": id, "pass_key": 9999})).code, "invalid_arguments");
}

#[test]
fn ranges_metrics_and_api_calls() {
    let (st, ids) = oit_store(1);
    let id = ids[0];
    let s = server(&st);
    let detail = st.trace_detail(id).unwrap();
    let f0 = &detail.frames[0];
    let actions = st.actions(id).unwrap();

    let q = call(&s, "query_range", json!({"trace": id, "t0_ns": f0.start_ns, "t1_ns": f0.end_ns,
                                            "include": ["actions", "markers", "ranges", "api_events"], "limit": 200}));
    let in_f0 = actions.iter().filter(|a| a.end_ns > f0.start_ns && a.start_ns < f0.end_ns).count();
    assert_eq!(q["actions"]["total"].as_u64(), Some(in_f0 as u64));
    assert_eq!(q["actions"]["items"].as_array().unwrap().len(), in_f0);
    assert!(q["actions"]["items"].as_array().unwrap().iter().any(|a| a["pipeline"] == "InterlockColor"));
    assert!(q["markers"]["total"].as_u64().unwrap() >= 9);
    assert!(q["ranges"]["total"].as_u64().unwrap() > 0);
    assert!(q["api_calls"]["total"].as_u64().unwrap() > 0);
    let page = call(&s, "query_range", json!({"trace": id, "t0_ns": f0.start_ns, "t1_ns": f0.end_ns, "limit": 2, "offset": 2}));
    assert_eq!(page["actions"]["items"].as_array().unwrap().len(), 2.min(in_f0.saturating_sub(2)));
    assert_eq!(err(&s, "query_range", json!({"trace": id, "t0_ns": 5.0, "t1_ns": 1.0})).code, "invalid_arguments");
    assert_eq!(err(&s, "query_range", json!({"trace": id, "t0_ns": 0, "t1_ns": 1, "include": ["bogus"]})).code, "invalid_arguments");

    let mr = call(&s, "metric_in_range", json!({"trace": id, "metric": "SM Throughput", "t0_ns": 0, "t1_ns": detail.meta.duration_ns, "buckets": 8}));
    assert_eq!(mr["series"]["samples"], 112);
    assert!(mr["series"]["max"].as_f64().unwrap() >= mr["series"]["mean"].as_f64().unwrap());
    assert!(mr["series"]["peak_sample"]["t0_ns"].is_i64());
    assert_eq!(mr["buckets"].as_array().unwrap().len(), 8);
    assert!(mr["per_action"]["actions_with_value"].as_u64().unwrap() >= 18);
    let env = st.series_envelope(id, SM, 0.0, detail.meta.duration_ns, 8).unwrap();
    assert!((mr["buckets"][3]["mean"].as_f64().unwrap() - env.mean[3] as f64).abs() < 0.01 * env.mean[3].abs() as f64 + 1e-3);

    let ac = call(&s, "api_calls", json!({"trace": id, "limit": 10}));
    assert_eq!(ac["total_matching"], 169);
    assert_eq!(ac["calls"].as_array().unwrap().len(), 10);
    assert_eq!(ac["next_offset"], 10);
    let act = actions.iter().find(|a| a.label.contains("InterlockColor")).unwrap();
    let pos = st.find_api_event(id, Some(act.id), None).unwrap().unwrap();
    let anchored = call(&s, "api_calls", json!({"trace": id, "action_id": act.id, "context": 2, "limit": 5}));
    assert_eq!(anchored["anchor_pos"], pos);
    assert_eq!(anchored["start_pos"], pos.saturating_sub(2));
    assert!(anchored["calls"].as_array().unwrap().iter().any(|c| c["action"]["action_id"] == act.id));
    let draws = call(&s, "api_calls", json!({"trace": id, "function": "draw", "call_type": "action", "frame": 0}));
    assert!(draws["calls"].as_array().unwrap().iter().all(|c| c["call_type"] == "action" && c["frame"] == 0
        && c["function"].as_str().unwrap().to_lowercase().contains("draw")));
    assert!(draws["total_matching"].as_u64().unwrap() > 0);
}

#[test]
fn compare_stubs_selection_errors() {
    let (st, ids) = oit_store(2);
    let s = server(&st);

    let c = call(&s, "compare_traces", json!({"trace_a": ids[0], "trace_b": ids[1]}));
    let n_pass = st.trace_detail(ids[0]).unwrap().passes.len();
    assert_eq!(c["matched_passes"].as_u64(), Some(n_pass as u64));
    assert!(c["passes"].as_array().unwrap().iter().all(|p| p["delta_us"] == 0.0 && p["significant"] != true));
    assert_eq!(c["only_in_a"]["count"], 0);
    assert_eq!(c["frame_time_us"]["delta_median_us"], 0.0);

    for (tool, args) in [
        ("pass_breakdown", json!({"trace": ids[0], "pass_key": 0})),
        ("action_stalls", json!({"trace": ids[0], "action_id": 0})),
        ("occupancy_limiter", json!({"trace": ids[0], "pass_key": 0})),
        ("shader_hotspots", json!({"trace": ids[0], "action_id": 0})),
    ] {
        let e = err(&s, tool, args);
        assert_eq!(e.code, "analysis_not_available", "{tool}");
        assert!(e.hint.is_some(), "{tool}");
    }

    // selection: none, then pushed by the app
    assert_eq!(call(&s, "get_selection", json!({}))["available"], false);
    let act = st.actions(ids[1]).unwrap().into_iter().find(|a| a.label.contains("InterlockColor")).unwrap();
    s.selection().set(Some(Selection {
        trace_id: Some(ids[1]),
        frame_start: Some(1),
        frame_end: Some(2),
        t0_ns: Some(act.start_ns),
        t1_ns: Some(act.end_ns),
        range_precise: Some(true),
        view_t0_ns: Some(0.0),
        view_t1_ns: Some(act.end_ns * 2.0),
        action_id: Some(act.id),
        pass_key: Some(act.pass_key),
        metric: Some(SM),
        view: Some("Pass stats".into()),
        ..Default::default()
    }));
    let sel = call(&s, "get_selection", json!({}));
    assert_eq!(sel["available"], true);
    assert_eq!(sel["action"]["label"], act.label);
    assert_eq!(sel["frames"]["n"], 2);
    assert_eq!(sel["time_range"]["precise"], true);
    assert!(sel["visible_window"]["t1_ns"].is_number());
    assert_eq!(sel["metric"]["name"], "SM Throughput");
    assert!(sel["pass"]["label"].is_string());
    // tools default to the selected trace
    assert_eq!(call(&s, "trace_overview", json!({}))["trace"], ids[1]);

    assert_eq!(err(&s, "trace_overview", json!({"trace": 999})).code, "unknown_trace");
    assert_eq!(err(&s, "trace_overview", json!({"trace": ids[0], "bogus": 1})).code, "invalid_arguments");
    assert_eq!(err(&s, "nope", json!({})).code, "unknown_tool");
    assert!(call(&s, "triage_guide", json!({}))["guide"].as_str().unwrap().contains("Long Scoreboard"));
}

/// All-metrics tools (roadmap item 4): the catalog before any load comes from the import; a stored base series
/// answers range and per-pass stats with the store's numbers; an unloaded range is no data.
#[test]
fn metric_catalog_and_stats() {
    let (mut st, ids) = oit_store(1);
    let id = ids[0];
    let s = server(&st);
    let c = call(&s, "metric_catalog", json!({"trace": id, "search": "vram bandwidth"}));
    let items = c["items"].as_array().unwrap();
    assert!(items.iter().any(|m| m["name"] == "VRAM Total Bandwidth" && m["view"] == "memory"), "{c}");
    assert_eq!(c["metrics_total"].as_u64().unwrap(), 335);
    let all = call(&s, "metric_catalog", json!({"trace": id, "limit": 400}));
    assert!(all["items"].as_array().unwrap().iter().all(|m| m["view"].is_string() && m["group"].is_string()));

    // store SM Throughput (metric 10) as a base series over the first half of the trace
    let meta = st.trace_meta(id).unwrap();
    let n = 200u32;
    let dt = meta.duration_ns / f64::from(n);
    let timings: Vec<(f64, f64)> = (0..n).map(|i| (f64::from(i) * dt, f64::from(i + 1) * dt)).collect();
    st.set_metric_timings(id, &timings).unwrap();
    let mut rec = store::SeriesRecord::new(SM.metric_index);
    rec.coverage.insert(0, n / 2);
    rec.state = model::SeriesState::Partial;
    rec.max_value = Some(40.0);
    let rows: Vec<(u32, Option<f32>)> = (0..n / 2).map(|i| (i, Some(if i % 2 == 0 { 20.0 } else { 40.0 }))).collect();
    st.store_metric_page(id, &rec, &rows).unwrap();

    // a range: Nsight's value over it, pending until stored (no app here to fetch it), never the samples' mean
    let r = call(&s, "metric_stats", json!({"trace": id, "metrics": ["SM Throughput"], "t0_ns": 0.0, "t1_ns": dt * 10.0}));
    assert_eq!(r["metrics"][0]["unit"], "% of peak");
    assert!(r["values"][0]["value"].is_null() && r["values"][0]["pending"] == true, "{r}");
    assert_eq!(r["nsight_fetch"]["fetched"], false);
    assert_eq!(r["values"][0]["pm_samples"]["max"], 40.0);
    assert_eq!(r["values"][0]["pm_samples"]["stored_pct"], 100.0);
    st.store_metric_range_values(id, SM.metric_index, SM.sub_index, &[(0.0, dt * 10.0, Some(31.25))]).unwrap();
    let r = call(&s, "metric_stats", json!({"trace": id, "metrics": ["SM Throughput"], "t0_ns": 0.0, "t1_ns": dt * 10.0}));
    assert!(r["values"][0]["value"] == 31.25 && r["values"][0]["pending"] == false && r.get("nsight_fetch").is_none(), "{r}");
    let late = call(&s, "metric_stats", json!({"trace": id, "metrics": ["10"], "t0_ns": dt * 150.0, "t1_ns": dt * 160.0}));
    assert!(late["values"][0]["value"].is_null() && late["values"][0]["pm_samples"].is_null(), "{late}");
    // the catalog's data state
    let c = call(&s, "metric_catalog", json!({"trace": id, "search": "SM Throughput"}));
    let sm = c["items"].as_array().unwrap().iter().find(|m| m["metric"] == 10).unwrap().clone();
    assert_eq!(sm["data"]["values_source"], "nsight");
    assert_eq!(sm["data"]["nsight_values_stored"]["per_range"], 1);
    assert!(sm["data"]["nsight_values_stored"]["per_action"].as_i64().unwrap() > 0, "{sm}");
    let pp = call(&s, "metric_stats", json!({"trace": id, "metrics": ["SM Throughput"], "per_pass": true}));
    assert!(pp["passes"].as_array().is_some(), "{pp}");
    let e = err(&s, "metric_stats", json!({"trace": id, "metrics": ["no such metric xyz"]}));
    assert_eq!(e.code, "invalid_arguments");
}

#[test]
fn memory_analysis_scopes_without_series() {
    let (st, ids) = oit_store(1);
    let id = ids[0];
    let s = server(&st);
    let meta = st.trace_meta(id).unwrap();
    // the OIT capture is an RTX 5090 trace with no metric series stored: the calibration matches by GPU name (its
    // clocks are not stored yet), and every unit / path says "no data" instead of a number
    let r = call(&s, "memory_analysis", json!({"trace": id, "t0_ns": 0.0, "t1_ns": meta.duration_ns}));
    assert_eq!(r["scope"]["kind"], "range", "{r}");
    assert_eq!(r["calibration"]["gpu"], "NVIDIA GeForce RTX 5090", "{r}");
    assert!(r["units"].as_array().unwrap().iter().all(|u| u["pctOfAchievable"].is_null()), "no data, no throughput: {r}");
    assert!(r["latency"].as_array().unwrap().iter().all(|l| l["measured"].is_null()), "no data, no latency: {r}");
    assert!(r["patterns"].as_array().unwrap().iter().any(|p| p["id"] == "global_coalescing" && p["status"] == "not_measurable"), "{r}");
    // a pass by key
    let pass = call(&s, "top_passes", json!({"trace": id}));
    let key = pass["passes"][0]["pass_key"].as_u64().or_else(|| pass["items"][0]["pass_key"].as_u64()).expect("a pass key");
    let p = call(&s, "memory_analysis", json!({"trace": id, "pass_key": key}));
    assert_eq!(p["scope"]["kind"], "pass", "{p}");
    assert!(p["scope"]["instances"].as_u64().unwrap() >= 1, "{p}");
    // neither a pass nor a range
    let e = err(&s, "memory_analysis", json!({"trace": id}));
    assert_eq!(e.code, "invalid_arguments");
}

#[test]
fn gpu_idle_and_atomics_analysis() {
    let (st, ids) = oit_store(1);
    let id = ids[0];
    let s = server(&st);
    // OIT: 3 frames, submits per frame; gaps between submits with the CPU-side note
    let g = call(&s, "gpu_idle", json!({"trace": id}));
    let idle = &g["idle"];
    assert!(idle["between_gaps"].as_u64().unwrap() > 0, "{g}");
    assert!(idle["between_submits_us"].as_f64().unwrap() > 0.0);
    assert!(idle["longest"]["duration_us"].as_f64().unwrap() > 0.0);
    assert!(idle["outlier_rule"].as_str().unwrap().contains("3x"));
    assert!(g["notes"].to_string().contains("no CPU-side data"), "{}", g["notes"]);
    assert_eq!(g["preemption"]["idle_samples_inside_draws_dispatches"], 0);
    // a frame range is a sub-span
    let f1 = call(&s, "gpu_idle", json!({"trace": id, "frame_start": 1, "frame_end": 1}));
    assert!(f1["span_us"].as_f64().unwrap() < g["span_us"].as_f64().unwrap());
    assert!(f1["idle"]["between_submits_us"].as_f64().unwrap() <= idle["between_submits_us"].as_f64().unwrap());
    assert_eq!(err(&s, "gpu_idle", json!({"trace": id, "t0_ns": 5.0, "t1_ns": 1.0})).code, "invalid_arguments");
    // no metric series in this store: no pass uses atomics; a pass scope has no traffic
    let l = call(&s, "atomics_analysis", json!({"trace": id}));
    assert_eq!(l["passes_with_atomics"], 0, "{l}");
    let p = call(&s, "atomics_analysis", json!({"trace": id, "pass_key": 0}));
    assert_eq!((p["hasTraffic"].as_bool(), p["verdictKind"].as_str()), (Some(false), Some("none")), "{p}");
    assert_eq!(err(&s, "atomics_analysis", json!({"trace": id, "t0_ns": 1.0})).code, "invalid_arguments");
    // the catalog's atomics view filter
    let c = call(&s, "metric_catalog", json!({"trace": id, "view": "atomics", "limit": 400}));
    assert!(c["items"].as_array().unwrap().iter().all(|m| m["name"].as_str().unwrap().contains("Atomic") || m["name"].as_str().unwrap().starts_with("Stalled on")), "{c}");
}
