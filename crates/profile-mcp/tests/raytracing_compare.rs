//! `compare_traces` with `metrics` and `raytracing_analysis`, on the recorded OIT trace with synthetic Nsight values
//! (`action_values` exact rows per pass instance, `metric_range_values` per range) for the ray tracing metrics.

mod common;

use std::collections::BTreeMap;

use common::{call, oit_store, server};
use model::{CatalogMetric, MetricKey};
use serde_json::{Value, json};
use store::Store;

fn err(s: &profile_mcp::ProfileServer, name: &str, args: Value) -> profile_mcp::ToolError {
    s.call_blocking(name, args).expect_err("expected a tool error")
}

/// Catalog key of a metric by name; `sub` = the sub-metric's name (default the base).
fn key(cat: &[CatalogMetric], name: &str, sub: Option<&str>) -> MetricKey {
    let m = cat.iter().find(|m| m.name.trim() == name).unwrap_or_else(|| panic!("{name} not in the catalog"));
    let s = match sub {
        None => 0,
        Some(n) => m.subs.iter().find(|s| s.name == n).unwrap_or_else(|| panic!("{name} has no sub {n}")).sub_index,
    };
    MetricKey { metric_index: m.metric_index, sub_index: s }
}

/// Passes with exactly one action in each of the trace's frames: pass → frame → (action id, duration ns).
fn single_action_passes(st: &Store, id: i64) -> BTreeMap<u32, BTreeMap<u32, (u32, f64)>> {
    let mut per: BTreeMap<u32, BTreeMap<u32, Vec<(u32, f64)>>> = BTreeMap::new();
    for a in st.actions(id).unwrap() {
        if let Some(f) = a.frame {
            per.entry(a.pass_key).or_default().entry(f).or_default().push((a.id, a.end_ns - a.start_ns));
        }
    }
    let frames = st.trace_meta(id).unwrap().frame_count as usize;
    per.into_iter()
        .filter(|(_, fs)| fs.len() == frames && fs.values().all(|v| v.len() == 1 && v[0].1 > 0.0))
        .map(|(k, fs)| (k, fs.into_iter().map(|(f, v)| (f, v[0])).collect()))
        .collect()
}

/// Store Nsight's value of `k` for the pass's action in each frame (`vals` in frame order).
fn put(st: &mut Store, id: i64, k: MetricKey, acts: &BTreeMap<u32, (u32, f64)>, vals: &[f64]) {
    let rows: Vec<(u32, Option<f64>)> = acts.values().zip(vals).map(|(a, v)| (a.0, Some(*v))).collect();
    st.insert_action_values(id, k, &rows, true).unwrap();
}

/// The 18 PM stall states but Selected that the trace's catalog has.
fn stall_names(cat: &[CatalogMetric]) -> Vec<&'static str> {
    model::BREAKDOWN_METRICS
        .iter()
        .filter(|m| m.group == "stalls" && m.name != model::ISSUING_METRIC && cat.iter().any(|c| c.name.trim() == m.name))
        .map(|m| m.name)
        .collect()
}

const WARPS: [&str; 7] = [
    "Ray Generation Shader Warps",
    "Closest Hit Shader Warps",
    "Any Hit Shader Warps",
    "Miss Shader Warps",
    "Intersection Shader Warps",
    "Callable Shader Warps",
    "Ray Tracing Internal Warps",
];
const LSB_RT: &str = "Stalled on Long Scoreboard (RTCore)";
const MIO_RT: &str = "Stalled on MIO Throttle (RTCore)";

/// Every input of the analysis for one pass: `per_frame(name) -> values per frame`.
fn put_all(st: &mut Store, id: i64, acts: &BTreeMap<u32, (u32, f64)>, v: &dyn Fn(&str) -> Vec<f64>) {
    let cat = st.metric_catalog(id).unwrap();
    let mut keys: Vec<(&str, MetricKey)> = vec![
        ("RTCORE Throughput", key(&cat, "RTCORE Throughput", None)),
        ("API Rays Cast", key(&cat, "API Rays Cast", Some("Rays"))),
        ("HW Rays Cast", key(&cat, "HW Rays Cast", Some("Rays"))),
        ("SM Throughput", key(&cat, "SM Throughput", None)),
        ("L1TEX Throughput", key(&cat, "L1TEX Throughput", None)),
        ("L1TEX Hit-Rate", key(&cat, "L1TEX Hit-Rate", None)),
        ("GPC Frequency", key(&cat, "GPC Frequency", None)),
    ];
    for w in WARPS {
        keys.push((w, key(&cat, w, None)));
    }
    for s in stall_names(&cat) {
        keys.push((s, key(&cat, s, None)));
    }
    for (n, k) in keys {
        put(st, id, k, acts, &v(n));
    }
}

fn close(a: &Value, b: f64) -> bool {
    a.as_f64().is_some_and(|x| (x - b).abs() <= 1e-3 * b.abs().max(1.0))
}

#[test]
fn compare_traces_metrics() {
    let (mut st, ids) = oit_store(2);
    let (ta, tb) = (ids[0], ids[1]);
    let s = server(&st);
    // without metrics: the answer has exactly the fields it always had; metrics: [] is the same answer
    let c0 = call(&s, "compare_traces", json!({"trace_a": ta, "trace_b": tb}));
    let top: Vec<&str> = c0.as_object().unwrap().keys().map(String::as_str).collect();
    let mut want = vec!["trace_a", "trace_b", "frames_a", "frames_b", "frame_time_us", "settings_warnings", "matched_passes", "passes", "only_in_a", "only_in_b", "notes"];
    want.sort_unstable();
    let mut got = top.clone();
    got.sort_unstable();
    assert_eq!(got, want, "{c0}");
    let row_keys: Vec<&str> = {
        let mut k: Vec<&str> = c0["passes"][0].as_object().unwrap().keys().map(String::as_str).collect();
        k.sort_unstable();
        k
    };
    let mut want_row = vec!["label", "pass_key_a", "pass_key_b", "a_us", "b_us", "delta_us", "delta_pct", "noise_us", "significant", "typical_a", "typical_b"];
    want_row.sort_unstable();
    assert_eq!(row_keys, want_row);
    assert_eq!(c0["passes"].as_array().unwrap().len(), c0["matched_passes"].as_u64().unwrap().min(25) as usize);
    let c0b = call(&s, "compare_traces", json!({"trace_a": ta, "trace_b": tb, "metrics": []}));
    assert_eq!(c0.to_string(), c0b.to_string());

    // with metrics: default 10 rows; the settings warnings stay
    let c1 = call(&s, "compare_traces", json!({"trace_a": ta, "trace_b": tb, "metrics": ["SM Throughput", "RTCORE Throughput"]}));
    assert_eq!(c1["settings_warnings"], c0["settings_warnings"]);
    assert_eq!(c1["frame_time_us"], c0["frame_time_us"]);
    assert!(c1["passes"].as_array().unwrap().len() <= 10);
    assert_eq!(c1["metrics"][0]["name"], "SM Throughput");
    assert_eq!(c1["metrics"][1]["unit"], "% of peak");
    assert!(c1["metrics_note"].as_str().unwrap().contains("p10-p90"));

    // synthetic Nsight values for one shown pass: A 10/11/12, B 20/21/22 -> +10, noise 0.8, significant
    let row = c1["passes"][0].clone();
    let (ka, kb) = (row["pass_key_a"].as_u64().unwrap() as u32, row["pass_key_b"].as_u64().unwrap() as u32);
    let pa = single_action_passes(&st, ta);
    let pb = single_action_passes(&st, tb);
    let (Some(acts_a), Some(acts_b)) = (pa.get(&ka), pb.get(&kb)) else { panic!("pass {ka} / {kb} has several actions in a frame") };
    let sm = key(&st.metric_catalog(ta).unwrap(), "SM Throughput", None);
    put(&mut st, ta, sm, acts_a, &[10.0, 11.0, 12.0]);
    put(&mut st, tb, sm, acts_b, &[20.0, 21.0, 22.0]);
    let c2 = call(&s, "compare_traces", json!({"trace_a": ta, "trace_b": tb, "metrics": ["SM Throughput", "RTCORE Throughput"]}));
    let r = c2["passes"].as_array().unwrap().iter().find(|p| p["pass_key_a"] == ka).expect("the pass is still shown").clone();
    // the duration part of the row is unchanged
    for k in ["a_us", "b_us", "delta_us", "significant", "typical_a"] {
        assert_eq!(r[k], row[k], "{k}");
    }
    let m = &r["metrics"][0];
    assert_eq!(m["metric"], "SM Throughput");
    assert_eq!((m["a"]["median"].as_f64(), m["b"]["median"].as_f64(), m["a"]["n"].as_u64()), (Some(11.0), Some(21.0), Some(3)), "{m}");
    assert_eq!(m["delta"], 10.0);
    assert!(close(&m["delta_pct"], 90.9), "{m}");
    assert!(close(&m["noise"], 0.8), "{m}");
    assert_eq!(m["significant"], true);
    // RTCORE Throughput was never fetched: pending on both sides (no app here), never a number
    let rt = &r["metrics"][1];
    assert!(rt["a"].is_null() && rt["b"].is_null() && rt["delta"].is_null(), "{rt}");
    assert!(rt["significant"].as_str().is_some_and(|x| x.starts_with("pending")), "{rt}");
    assert_eq!(rt["pending_frames_a"], 3);
    assert_eq!(c2["nsight_fetch"]["a"]["fetched"], false);
    assert!(c2["metrics_pending_values"].as_u64().unwrap() > 0);
    // the same values on both sides: delta 0, not significant
    put(&mut st, tb, sm, acts_b, &[10.0, 11.0, 12.0]);
    let c3 = call(&s, "compare_traces", json!({"trace_a": ta, "trace_b": tb, "metrics": ["SM Throughput"], "limit": 100}));
    let r3 = c3["passes"].as_array().unwrap().iter().find(|p| p["pass_key_a"] == ka).unwrap().clone();
    assert_eq!((r3["metrics"][0]["delta"].as_f64(), r3["metrics"][0]["significant"].as_bool()), (Some(0.0), Some(false)), "{r3}");

    // argument errors
    let nine: Vec<&str> = vec!["SM Throughput"; 9];
    assert_eq!(err(&s, "compare_traces", json!({"trace_a": ta, "trace_b": tb, "metrics": nine})).code, "invalid_arguments");
    assert_eq!(err(&s, "compare_traces", json!({"trace_a": ta, "trace_b": tb, "metrics": ["no such metric xyz"]})).code, "invalid_arguments");
}

#[test]
fn raytracing_pass_list_and_none() {
    let (mut st, ids) = oit_store(1);
    let id = ids[0];
    let s = server(&st);
    assert!(profile_mcp::tool_names().iter().any(|n| n == "raytracing_analysis"));
    // the two longest passes with one action per frame
    let mut passes: Vec<(u32, BTreeMap<u32, (u32, f64)>)> = single_action_passes(&st, id).into_iter().collect();
    passes.sort_by(|x, y| y.1.values().map(|a| a.1).sum::<f64>().total_cmp(&x.1.values().map(|a| a.1).sum::<f64>()));
    assert!(passes.len() >= 2, "two passes with one action per frame");
    let (k, acts) = passes[0].clone();
    let (k0, acts0) = passes[1].clone();
    let cat = st.metric_catalog(id).unwrap();
    let stalls = stall_names(&cat);
    assert_eq!(stalls.len(), 18, "{stalls:?}");

    // nothing stored yet: every input pending (no app to fetch), no verdict, no numbers
    let p = call(&s, "raytracing_analysis", json!({"trace": id, "pass_key": k}));
    assert_eq!(p["scope"]["kind"], "pass");
    assert!(p["scope"]["pending"].as_u64().unwrap() > 0, "{p}");
    assert_eq!(p["verdict_kind"], "pending");
    assert_eq!(p["nsight_fetch"]["fetched"], false);
    assert!(p["rt_core"]["per_frame"].is_null() && p["rt_core"]["pending_frames"] == 3, "{}", p["rt_core"]);
    assert!(p["rays"]["api"]["per_frame"].is_null());

    // inline ray queries in a compute pass: rays and RT core, no stage warps; Long Scoreboard (RTCore) dominant
    put_all(&mut st, id, &acts, &|n| match n {
        "RTCORE Throughput" => vec![30.0, 40.0, 50.0],
        "API Rays Cast" => vec![1000.0, 2000.0, 3000.0],
        "HW Rays Cast" => vec![1500.0, 3000.0, 4500.0],
        "SM Throughput" => vec![55.0; 3],
        "L1TEX Throughput" => vec![45.0; 3],
        "L1TEX Hit-Rate" => vec![80.0; 3],
        "GPC Frequency" => vec![2000.0; 3],
        LSB_RT => vec![1.0; 3],
        MIO_RT => vec![0.2; 3],
        n if WARPS.contains(&n) => vec![0.0; 3],
        _ => vec![0.1; 3], // the other stall states
    });
    let p = call(&s, "raytracing_analysis", json!({"trace": id, "pass_key": k}));
    assert_eq!(p["scope"]["pending"], 0, "{p}");
    assert_eq!(p["scope"]["instances"], 3);
    assert!(close(&p["scope"]["gpu_time_us"], acts.values().map(|a| a.1).sum::<f64>() / 1e3), "{}", p["scope"]);
    assert_eq!(p["rt_core_stalls"]["long_scoreboard_rtcore"]["unit"], "avg warps per SM (Nsight's per-cycle value)");
    assert!(p.get("nsight_fetch").is_none());
    let api = &p["rays"]["api"];
    assert_eq!((api["per_frame"]["median"].as_f64(), api["per_frame"]["n"].as_u64()), (Some(2000.0), Some(3)), "{api}");
    assert_eq!(api["total"]["value"], 6000.0);
    assert!(api["total"]["derived"].is_string() && api["per_second"]["derived"].is_string());
    let gpu_s: f64 = acts.values().map(|a| a.1).sum::<f64>() * 1e-9;
    assert!(close(&api["per_second"]["value"], 6000.0 / gpu_s), "{api}");
    assert_eq!(p["rays"]["hw"]["per_frame"]["median"], 3000.0);
    assert_eq!(p["rays"]["recast_ratio"]["value"], 1.5);
    assert!(p["rays"]["recast_ratio"]["derived"].is_string());
    assert_eq!(p["rt_core"]["per_frame"]["median"], 40.0);
    assert_eq!(p["rt_core"]["unit"], "% of RT core peak");
    assert_eq!(p["context"]["l1tex_hit_rate"]["per_frame"]["median"], 80.0);
    assert_eq!(p["context"]["sm_throughput"]["per_frame"]["median"], 55.0);
    // stall cycles: warps x dur x clock x SMs (RTX 5090: 170), share of the 18 states but Selected
    let rs = &p["rt_core_stalls"];
    assert_eq!((rs["unit"].as_str(), rs["sm_count"].as_u64()), (Some("cycles"), Some(170)), "{rs}");
    let lsb = &rs["long_scoreboard_rtcore"];
    assert_eq!(lsb["per_frame"]["median"], 1.0, "Nsight's warps per SM per cycle: {lsb}");
    let want_cycles: f64 = acts.values().map(|a| model::stall_cycles(1.0, a.1, 2000.0, 170.0)).sum();
    assert!(close(&lsb["cycles"]["total"], want_cycles), "{lsb} vs {want_cycles}");
    assert!(lsb["cycles"]["derived"].is_string());
    let denom = 0.1 * 16.0 + 1.0 + 0.2;
    assert!(close(&lsb["pct_of_stall_cycles"]["value"], 100.0 / denom), "{lsb}");
    assert!(close(&rs["mio_throttle_rtcore"]["pct_of_stall_cycles"]["value"], 20.0 / denom), "{rs}");
    assert_eq!(rs["top_stall_reason"]["metric"], LSB_RT);
    assert_eq!(p["verdict_kind"], "rt_latency_bound", "{}", p["verdict"]);
    assert!(p["verdict"].as_str().unwrap().contains("Long Scoreboard (RTCore)"));
    assert!(p["rt_shader_warps"]["inline_ray_queries"].is_string(), "{}", p["rt_shader_warps"]);
    assert!(p["rt_shader_warps"]["note"].as_str().unwrap().contains("inline ray query in a compute shader"));
    assert_eq!(p["rt_shader_warps"]["stages"].as_array().unwrap().len(), 7);
    assert_eq!(p["thresholds"]["provisional"], "not yet checked against a real ray tracing capture");
    // by label, and a frame range: frames 1-2 only
    let label = p["scope"]["pass_label"].as_str().unwrap().to_string();
    let f = call(&s, "raytracing_analysis", json!({"trace": id, "pass_label": label, "frame_start": 1, "frame_end": 2}));
    assert_eq!((f["scope"]["pass_key"].as_u64(), f["scope"]["instances"].as_u64()), (Some(u64::from(k)), Some(2)), "{}", f["scope"]);
    assert_eq!(f["rt_core"]["per_frame"]["median"], 45.0);
    assert_eq!(f["rays"]["api"]["total"]["value"], 5000.0);

    // a pass with no ray tracing: rays 0 and RT cores idle -> none
    put_all(&mut st, id, &acts0, &|n| match n {
        "GPC Frequency" => vec![2000.0; 3],
        "SM Throughput" => vec![70.0; 3],
        LSB_RT | MIO_RT => vec![0.0; 3],
        n if n.starts_with("Stalled on") => vec![0.2; 3],
        _ => vec![0.0; 3],
    });
    let n = call(&s, "raytracing_analysis", json!({"trace": id, "pass_key": k0}));
    assert_eq!(n["verdict_kind"], "none", "{}", n["verdict"]);
    assert!(n["rays"]["recast_ratio"]["value"].is_null() && n["rays"]["recast_ratio"]["reason"].as_str().unwrap().contains("no API rays"));
    assert!(n["rt_shader_warps"].get("inline_ray_queries").is_none());

    // list mode: the ray-casting pass; the zero pass is not listed; the rest is still pending (not ranked)
    let l = call(&s, "raytracing_analysis", json!({"trace": id}));
    assert_eq!(l["passes_with_rays"], 1, "{l}");
    assert_eq!(l["passes"][0]["pass_key"], k);
    assert_eq!(l["passes"][0]["hw_rays_per_frame"]["median"], 3000.0);
    assert_eq!(l["passes"][0]["api_rays_per_frame"]["max"], 3000.0);
    assert_eq!(l["passes"][0]["rt_core_busy_pct"]["median"], 40.0);
    assert!(l["passes_pending"].as_u64().unwrap() > 0, "{l}");
    assert_eq!(l["nsight_fetch"]["fetched"], false);

    assert_eq!(err(&s, "raytracing_analysis", json!({"trace": id, "t0_ns": 1.0})).code, "invalid_arguments");
    assert_eq!(err(&s, "raytracing_analysis", json!({"trace": id, "pass_key": 99999})).code, "invalid_arguments");
}

#[test]
fn raytracing_time_range() {
    let (mut st, ids) = oit_store(1);
    let id = ids[0];
    let s = server(&st);
    let dur = st.trace_meta(id).unwrap().duration_ns;
    let (t0, t1) = (dur * 0.25, dur * 0.5);
    // pending first
    let r = call(&s, "raytracing_analysis", json!({"trace": id, "t0_ns": t0, "t1_ns": t1}));
    assert_eq!(r["scope"]["kind"], "range");
    assert!(r["scope"]["pending"].as_u64().unwrap() > 0);
    assert!(r["rt_core"]["value"].is_null() && r["rt_core"]["pending"] == true, "{}", r["rt_core"]);
    assert_eq!(r["verdict_kind"], "pending");
    // Nsight's values over exactly the range: RT cores at 90% -> rt_core_bound
    let cat = st.metric_catalog(id).unwrap();
    let mut vals: Vec<(MetricKey, f64)> = vec![
        (key(&cat, "RTCORE Throughput", None), 90.0),
        (key(&cat, "API Rays Cast", Some("Rays")), 1.0e6),
        (key(&cat, "HW Rays Cast", Some("Rays")), 1.1e6),
        (key(&cat, "SM Throughput", None), 60.0),
        (key(&cat, "L1TEX Throughput", None), 50.0),
        (key(&cat, "L1TEX Hit-Rate", None), 70.0),
        (key(&cat, "GPC Frequency", None), 2000.0),
    ];
    for (i, w) in WARPS.iter().enumerate() {
        vals.push((key(&cat, w, None), if i == 0 { 2.0 } else { 0.5 }));
    }
    for n in stall_names(&cat) {
        vals.push((key(&cat, n, None), if n == LSB_RT { 0.5 } else { 0.1 }));
    }
    for (k, v) in &vals {
        st.store_metric_range_values(id, k.metric_index, k.sub_index, &[(t0, t1, Some(*v))]).unwrap();
    }
    let r = call(&s, "raytracing_analysis", json!({"trace": id, "t0_ns": t0, "t1_ns": t1}));
    assert_eq!(r["scope"]["pending"], 0, "{r}");
    assert_eq!((r["rt_core"]["value"].as_f64(), r["rt_core"]["pending"].as_bool()), (Some(90.0), Some(false)));
    let api = &r["rays"]["api"];
    assert_eq!(api["value"], 1.0e6, "the range's count is Nsight's value: {api}");
    assert!(api.get("total").is_none() && api.get("per_frame").is_none());
    assert!(close(&api["per_second"]["value"], 1.0e6 / ((t1 - t0) * 1e-9)), "{api}");
    assert!(close(&r["rays"]["recast_ratio"]["value"], 1.1));
    assert_eq!(r["verdict_kind"], "rt_core_bound", "{}", r["verdict"]);
    assert_eq!(r["rt_shader_warps"]["stages"][0]["value"], 2.0);
    assert!(close(&r["rt_shader_warps"]["total"]["value"], 5.0));
    assert!(r["rt_shader_warps"]["total"]["derived"].is_string());
    assert!(r["rt_shader_warps"].get("inline_ray_queries").is_none());
    let lsb = &r["rt_core_stalls"]["long_scoreboard_rtcore"];
    assert_eq!(lsb["value"], 0.5);
    assert!(close(&lsb["cycles"]["total"], model::stall_cycles(0.5, t1 - t0, 2000.0, 170.0)), "{lsb}");
    assert!(close(&lsb["pct_of_stall_cycles"]["value"], 50.0 / (0.1 * 17.0 + 0.5)), "{lsb}");
    assert_eq!(r["context"]["l1tex_hit_rate"]["value"], 70.0);
}

/// The same workload captured with and without debug markers: every label differs, the passes are the same. The
/// passes pair up by pass key when they make the same API call; a different call stays unmatched.
#[test]
fn compare_traces_pairs_relabelled_passes_by_key() {
    let (st, ids) = oit_store(2);
    let (ta, tb) = (ids[0], ids[1]);
    let n_passes: i64 = st.connection().query_row("SELECT count(*) FROM passes WHERE trace_id = ?", [tb], |r| r.get(0)).unwrap();
    assert!(n_passes > 2);
    st.connection().execute("UPDATE passes SET label = 'Render/Marker ' || key::VARCHAR || '/' || label WHERE trace_id = ?", [tb]).unwrap();
    let s = server(&st);
    let same = call(&s, "compare_traces", json!({"trace_a": ta, "trace_b": tb, "limit": 100}));
    let matched = same["matched_passes"].as_u64().unwrap();
    assert!(matched > 0 && same["matched_by_pass_key"].as_u64().unwrap() == matched, "{same}");
    let row = &same["passes"][0];
    assert_eq!(row["pass_key_a"], row["pass_key_b"]);
    assert!(row["matched_by"].as_str().unwrap().starts_with("pass_key") && row["label_b"].as_str().unwrap().starts_with("Render/Marker"), "{row}");
    assert_eq!(row["delta_us"].as_f64().unwrap(), 0.0, "same workload, same durations");
    assert_eq!(same["only_in_b"]["count"].as_u64().unwrap() + matched, n_passes as u64, "{same}");
    // without the relabelling nothing goes through the fallback
    let plain = call(&s, "compare_traces", json!({"trace_a": ta, "trace_b": ta}));
    assert!(plain.get("matched_by_pass_key").is_none(), "{plain}");
}
