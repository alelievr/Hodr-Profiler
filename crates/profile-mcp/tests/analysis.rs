//! Feature-3 tools and `report_insight` on the OIT trace analysed from the recorded session.

mod common;

use std::sync::{Arc, Mutex};

use common::{call, oit_analysed_store, server};
use profile_mcp::{InsightSink, ProfileServer, SelectionHandle, Source};
use serde_json::{Value, json};
use store::Store;

/// The LockColor pass (its actions use the `InterlockColor` pipeline) and its actions.
fn lock_color(st: &Store, id: i64) -> (u32, Vec<u32>) {
    let acts: Vec<_> = st.actions(id).unwrap().into_iter().filter(|a| a.label == "InterlockColor · vkCmdDrawIndexed").collect();
    assert_eq!(acts.len(), 3);
    (acts[0].pass_key, acts.iter().map(|a| a.id).collect())
}

fn err(s: &ProfileServer, name: &str, args: Value) -> profile_mcp::ToolError {
    s.call_blocking(name, args).expect_err("expected a tool error")
}

#[test]
fn breakdown_tools_on_lock_color() {
    let (st, id) = oit_analysed_store();
    let s = server(&st);
    let (pk, actions) = lock_color(&st, id);

    let o = call(&s, "trace_overview", json!({"trace": id}));
    assert_eq!(o["analysis"]["state"], "done");
    assert_eq!(o["analysis"]["frames"], 3);
    assert_eq!(o["analysis"]["hotspot_shaders"], 5);

    // pass_breakdown: Long Scoreboard dominates the fragment shader (memory latency)
    let pb = call(&s, "pass_breakdown", json!({"trace": id, "pass_key": pk}));
    eprintln!("{}", serde_json::to_string_pretty(&pb).unwrap());
    assert_eq!(pb["frames"]["analysed"], 3);
    assert_eq!(pb["verdict"]["top_stall"]["type"], "Long Scoreboard");
    assert_eq!(pb["verdict"]["top_stall"]["group"], "memory_latency");
    assert!(pb["verdict"]["top_stall"]["pct_of_samples"].as_f64().unwrap() > 80.0);
    // the top PM stall reason in cycles, with its unit and labelled share (OIT InterlockColor: Long Scoreboard)
    let tsc = &pb["verdict"]["top_stall_cycles"];
    assert_eq!(tsc["metric"], "Stalled on Long Scoreboard", "{tsc}");
    assert_eq!(tsc["unit"], "cycles");
    assert!(tsc["cycles"].as_f64().unwrap() > 0.0 && tsc["pct_of_stall_cycles"].as_f64().unwrap() > 50.0, "{tsc}");
    let sh = &pb["stall_samples"]["shaders"][0];
    assert_eq!((sh["stage"].as_str(), sh["file"].as_str()), (Some("fragment"), Some("oitSpinlock.frag.glsl")));
    assert_eq!(sh["reasons"][0]["short"], "LGSB");
    assert_eq!(sh["by_group_pct"][0]["group"], "memory_latency");
    assert_eq!(pb["stall_samples"]["low_confidence"], false);
    assert_eq!(pb["stall_samples"]["mixed"], false);
    assert_eq!(pb["stall_samples"]["actions_analysed"], 3);
    for g in ["pipes", "stalls", "memory", "divergence", "occupancy"] {
        assert!(pb["metrics"][g].as_array().is_some_and(|a| !a.is_empty()), "group {g}");
    }
    assert_eq!(pb["metrics"]["stalls"][0]["name"], "Stalled on Long Scoreboard");
    // VidL2 sits at ~60% of peak on this pass: between latency and throughput bound
    assert_eq!(pb["verdict"]["top_unit"]["name"], "VidL2 Throughput");
    assert!(pb["verdict"]["bound"].as_str().unwrap().starts_with("mixed"), "{}", pb["verdict"]);

    // stall and pipe cycles (RTX 5090: 170 SMs; the clock is read per action)
    let cy = &pb["cycles"];
    assert_eq!((cy["unit"].as_str(), cy["sm_count"].as_u64()), (Some("cycles"), Some(170)), "{cy}");
    let clock = cy["clock_mhz"].as_f64().unwrap();
    assert!((1500.0..3500.0).contains(&clock), "{clock}");
    let elapsed = cy["elapsed_sm_cycles"]["median"].as_f64().unwrap();
    let reasons = cy["stall_reasons"].as_array().unwrap();
    assert_eq!(reasons[0]["label"], "Long Scoreboard");
    assert!(reasons.iter().all(|r| r["cycles"]["median"].as_f64().unwrap() > 0.0));
    let c: Vec<f64> = reasons.iter().map(|r| r["cycles"]["median"].as_f64().unwrap()).collect();
    assert!(c.windows(2).all(|w| w[0] >= w[1]), "sorted: {c:?}");
    assert!(c[0] < elapsed * 48.0, "a stall cannot exceed 48 warps × elapsed");
    assert_eq!(pb["metrics"]["stalls"][0]["unit"], "cycles");
    assert!(cy["issue"]["busy_cycles"].as_f64().unwrap() > 0.0 && cy["issue"]["label"] == "Issue");
    assert!(cy["math_pipes"].as_array().unwrap().iter().all(|p| p["busy_cycles"].as_f64().unwrap() > 0.0 || p["active_cycles"].as_f64().is_some()));
    // per-shader estimate: LGSB cycles of every shader add up to the pass's PM LGSB (+ RTCore) cycles over its analysed actions
    let est: f64 = pb["stall_samples"]["shaders"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|sh| sh["reasons"].as_array().unwrap().iter())
        .filter(|r| r["short"] == "LGSB")
        .map(|r| r["est_cycles"].as_f64().unwrap())
        .sum();
    assert!(est > 0.0 && est < 3.0 * reasons[0]["cycles"]["p90"].as_f64().unwrap() * 1.5, "{est}");
    // a time range: frame 0
    let fr = call(&s, "frame_summary", json!({"trace": id, "frame": 0}));
    let (t0, t1) = (fr["frames"]["t0_ns"].as_f64().unwrap_or(0.0), fr["frames"]["t1_ns"].as_f64().unwrap_or(900_000.0));
    // Nsight's values over the span are not in this store and the stdio-like server cannot fetch them: pending,
    // nothing estimated from the samples (docs/ALL_METRICS.md "Nsight-exact values")
    let rc = call(&s, "range_stall_cycles", json!({"trace": id, "t0_ns": t0, "t1_ns": t1}));
    assert!(rc["pending"].as_u64().unwrap() > 0 && rc["elapsedSmCycles"].is_null() && rc["stalls"].as_array().unwrap().is_empty(), "{rc}");
    assert_eq!(rc["nsight_fetch"]["fetched"], false);
    assert!(rc["note"].as_str().unwrap().contains("still to fetch"), "{rc}");

    // action_stalls on one draw
    let a = call(&s, "action_stalls", json!({"trace": id, "action_id": actions[0]}));
    assert!(a["shaders"][0]["reasons"][0]["est_cycles"].as_f64().unwrap() > 0.0, "{a}");
    assert_eq!(a["stall_cycles"]["unit"], "cycles");
    assert_eq!(a["analysed"], true);
    assert_eq!(a["shaders"][0]["reasons"][0]["type"], "Long Scoreboard");
    assert!(a["action"]["t1_ns"].as_i64() > a["action"]["t0_ns"].as_i64());
    let clear = st.actions(id).unwrap().into_iter().find(|x| x.base_name == "vkCmdClearColorImage").unwrap();
    let c = call(&s, "action_stalls", json!({"trace": id, "action_id": clear.id}));
    assert_eq!(c["analysed"], false);
    assert!(c["note"].as_str().unwrap().contains("not shader work"));

    // occupancy limiter: pixel work, a verdict with a reason
    let occ = call(&s, "occupancy_limiter", json!({"trace": id, "pass_key": pk}));
    eprintln!("{}", serde_json::to_string_pretty(&occ).unwrap());
    assert_eq!(occ["dominant_stage"], "pixel");
    let lim = occ["limiter"].as_str().unwrap();
    assert!(["warps_per_sm", "registers", "shared_memory", "cta_slots", "inconclusive"].contains(&lim), "{lim}");
    assert!(occ["reason"].as_str().unwrap().len() > 20);
    assert!(occ["resources"].as_array().unwrap().iter().any(|r| r["resource"] == "registers"));

    // shaders of the pass: the spin-lock fragment shader in the InterlockColor pipeline
    let shs = call(&s, "shaders", json!({"trace": id, "pass_key": pk}));
    let frag = shs["shaders"].as_array().unwrap().iter().find(|x| x["stage"] == "fragment").unwrap().clone();
    assert_eq!(frag["file"], "oitSpinlock.frag.glsl");
    assert!(frag["pipelines"].as_array().unwrap().contains(&json!("InterlockColor")), "{frag}");
    assert!(frag["samples"].as_u64().unwrap() > 1000);
    let all = call(&s, "shaders", json!({"trace": id}));
    assert!(all["shaders"].as_array().unwrap().len() >= shs["shaders"].as_array().unwrap().len());

    // hotspots of the pass's shaders
    let hs = call(&s, "shader_hotspots", json!({"trace": id, "pass_key": pk, "limit": 5}));
    let first = &hs["shaders"][0];
    assert_eq!(first["file"], "oitSpinlock.frag.glsl");
    let lines = first["lines"].as_array().unwrap();
    assert!(!lines.is_empty() && lines.len() <= 5);
    assert_eq!(lines[0]["file"], "oitSpinlock.frag.glsl");
    assert!(lines[0]["line"].is_u64() && lines[0]["text"].is_string());
    assert_eq!(lines[0]["top_stalls"][0]["type"], "Long Scoreboard");
    let p: Vec<f64> = lines.iter().map(|l| l["pct_of_shader"].as_f64().unwrap()).collect();
    assert!(p.windows(2).all(|w| w[0] >= w[1]), "{p:?}");
    let one = call(&s, "shader_hotspots", json!({"trace": id, "shader_index": frag["shader_index"]}));
    assert_eq!(one["shaders"].as_array().unwrap().len(), 1);
    assert_eq!(err(&s, "shader_hotspots", json!({"trace": id})).code, "invalid_arguments");
}

/// What `pass_stats` / `pass_breakdown` say about LockColor: (median µs, SM Throughput median %,
/// Long Scoreboard % of samples).
fn lock_color_facts(s: &ProfileServer, id: i64, pk: u32) -> (f64, f64, f64) {
    let ps = call(s, "pass_stats", json!({"trace": id, "pass_key": pk, "metrics": ["SM Throughput"]}));
    let pb = call(s, "pass_breakdown", json!({"trace": id, "pass_key": pk}));
    (
        ps["gpu_time"]["median_us"].as_f64().unwrap(),
        ps["metrics"][0]["stats"]["median"].as_f64().unwrap(),
        pb["verdict"]["top_stall"]["pct_of_samples"].as_f64().unwrap(),
    )
}

fn insight(id: i64, pk: u32, evidence: Value, headroom: Option<Value>) -> Value {
    let mut v = json!({
        "title": "LockColor is memory-latency bound on the spin lock",
        "finding": "The InterlockColor fragment shader waits on L1TEX (Long Scoreboard) while every unit stays far from peak.",
        "category": "memory_latency",
        "severity": "high",
        "scope": {"traceId": id, "passKey": pk, "frameRange": {"start": 0, "end": 2}},
        "evidence": evidence,
        "confidence": "medium",
        "fixCandidates": ["Replace the per-pixel spin lock with fragment shader interlock"],
        "sourceRefs": [{"file": "shaders\\oitSpinlock.frag.glsl", "line": 87, "note": "spin loop"}],
        "docCitation": "NVIDIA P3 triage: Long Scoreboard",
    });
    if let Some(h) = headroom {
        v["headroom"] = h;
    }
    v
}

#[test]
fn report_insight_checks_evidence() {
    let (st, id) = oit_analysed_store();
    let s = server(&st);
    let (pk, actions) = lock_color(&st, id);
    let (t_us, sm, lgsb) = lock_color_facts(&s, id, pk);
    eprintln!("LockColor: {t_us} us, SM {sm}%, LGSB {lgsb}%");

    let good = json!([
        {"kind": "pass_time", "value": t_us, "unit": "us"},
        {"kind": "metric", "metric": "SM Throughput", "value": sm, "unit": "%"},
        {"kind": "stall", "metric": "Long Scoreboard", "value": lgsb, "unit": "%"},
        {"kind": "stall", "metric": "memory_latency", "value": lgsb, "unit": "%", "actionId": actions[1]},
    ]);
    // without a sink (stdio / read-only): validated, not stored
    let ok = call(&s, "report_insight", insight(id, pk, good.clone(), Some(json!({"conservativePct": 10, "optimisticPct": 40, "rationale": "spin-lock contention only partly removable"}))));
    assert_eq!((ok["accepted"].as_bool(), ok["stored"].as_bool()), (Some(true), Some(false)), "{ok}");
    let ins = &ok["insight"];
    assert_eq!(ins["category"], "memory_latency");
    // no repo configured: the shader file of the trace (one of its hot lines) is accepted with origin "trace"
    assert_eq!(ins["sourceRefs"][0]["file"], "oitSpinlock.frag.glsl");
    assert_eq!(ins["sourceRefs"][0]["origin"], "trace");
    assert!(ins["sourceRefs"][0]["lineText"].as_str().is_some_and(|t| t.contains("old")), "{}", ins["sourceRefs"][0]);
    assert!((ins["evidence"][0]["actual"].as_f64().unwrap() - t_us).abs() < 0.05);
    assert!(ins["headroom"]["boundPct"].as_f64().unwrap() <= lgsb + 0.1);

    // a wrong duration: rejected, with the actual value in the message and the details
    let mut bad = good.clone();
    bad[0]["value"] = json!(t_us * 1.5);
    let e = err(&s, "report_insight", insight(id, pk, bad, None));
    assert_eq!(e.code, "evidence_rejected");
    assert!(e.message.contains("evidence[0]"), "{}", e.message);
    let d = e.details.as_ref().unwrap();
    assert_eq!(d["problems"].as_array().unwrap().len(), 1);
    assert!((d["problems"][0]["actual"].as_f64().unwrap() - t_us).abs() < 0.05, "{d}");
    // a wrong metric value and a wrong stall share
    let mut bad = good.clone();
    bad[1]["value"] = json!(sm + 30.0);
    bad[2]["value"] = json!(lgsb / 2.0);
    let e = err(&s, "report_insight", insight(id, pk, bad, None));
    assert_eq!(e.details.as_ref().unwrap()["problems"].as_array().unwrap().len(), 2, "{}", e.message);
    // within 2%: accepted
    let mut close = good.clone();
    close[0]["value"] = json!(t_us * 1.01);
    call(&s, "report_insight", insight(id, pk, close, None));
    // evidence in cycles, as pass_breakdown / action_stalls / range_stall_cycles report them
    let pb = call(&s, "pass_breakdown", json!({"trace": id, "pass_key": pk}));
    let lgsb_cyc = pb["cycles"]["stall_reasons"][0]["cycles"]["median"].as_f64().unwrap();
    let alu = pb["cycles"]["math_pipes"].as_array().unwrap()[0].clone();
    let est = pb["stall_samples"]["shaders"][0]["reasons"][0]["est_cycles"].as_f64().unwrap();
    let si = pb["stall_samples"]["shaders"][0]["shader_index"].clone();
    let a1 = call(&s, "action_stalls", json!({"trace": id, "action_id": actions[1]}));
    let a1_lgsb = a1["stall_cycles"]["reasons"][0]["cycles"].as_f64().unwrap();
    let cyc = json!([
        {"kind": "stall", "metric": "Stalled on Long Scoreboard", "value": lgsb_cyc, "unit": "cycles"},
        {"kind": "metric", "metric": alu["metric"], "value": alu["busy_cycles"], "unit": "cycles"},
        {"kind": "stall", "metric": "Long Scoreboard", "value": est, "unit": "cycles", "shaderIndex": si},
        {"kind": "stall", "metric": "Stalled on Long Scoreboard", "value": a1_lgsb, "unit": "cycles", "actionId": actions[1]},
    ]);
    call(&s, "report_insight", insight(id, pk, cyc.clone(), None));
    let mut bad = cyc.clone();
    bad[0]["value"] = json!(lgsb_cyc / 48.0); // warps-like number: rejected
    let e = err(&s, "report_insight", insight(id, pk, bad, None));
    assert!(e.message.contains("evidence[0]") && e.message.contains("cycles"), "{}", e.message);
    // the same time in ms and as % of the frame
    let ms = json!([{"kind": "pass_time", "value": t_us / 1e3, "unit": "ms"}]);
    call(&s, "report_insight", insight(id, pk, ms, None));
    // unknown ids
    let e = err(&s, "report_insight", insight(id, 9999, good.clone(), None));
    assert!(e.message.contains("unknown pass key 9999"), "{}", e.message);
    let unknown_action = json!([{"kind": "pass_time", "actionId": 99999, "value": 1.0, "unit": "us"}]);
    assert!(err(&s, "report_insight", insight(id, pk, unknown_action, None)).message.contains("unknown action id"));
    assert_eq!(err(&s, "report_insight", json!({"title": "x"})).code, "invalid_arguments");
    // headroom above the stall fraction: rejected; inverted range: rejected
    let e = err(&s, "report_insight", insight(id, pk, good.clone(), Some(json!({"conservativePct": 50, "optimisticPct": 99, "rationale": "r"}))));
    assert!(e.message.contains("exceeds the bound"), "{}", e.message);
    let e = err(&s, "report_insight", insight(id, pk, good.clone(), Some(json!({"conservativePct": 30, "optimisticPct": 20, "rationale": "r"}))));
    assert!(e.message.contains("conservativePct"), "{}", e.message);
    // absolute source paths are refused
    let mut v = insight(id, pk, good.clone(), None);
    v["sourceRefs"][0]["file"] = json!("C:/src/engine/src/a.cpp");
    assert!(err(&s, "report_insight", v).message.contains("relative"));

    // gap evidence: an idle gap between two actions of queue 0
    let acts = st.actions(id).unwrap();
    let mut q0: Vec<_> = acts.iter().filter(|a| a.queue_row == 0).collect();
    q0.sort_by(|a, b| a.start_ns.total_cmp(&b.start_ns));
    let mut best = (0.0, 0.0);
    let mut end = f64::MIN;
    for a in &q0 {
        if end > f64::MIN && a.start_ns - end > best.1 - best.0 {
            best = (end, a.start_ns);
        }
        end = end.max(a.end_ns);
    }
    let gap_us = (best.1 - best.0) / 1e3;
    let gap = json!([{"kind": "gap", "t0Ns": best.0, "t1Ns": best.1, "value": gap_us, "unit": "us"}]);
    let mut gi = insight(id, pk, gap, None);
    gi["category"] = json!("idle_gap");
    call(&s, "report_insight", gi.clone());
    gi["evidence"][0]["value"] = json!(gap_us * 2.0);
    assert_eq!(err(&s, "report_insight", gi).code, "evidence_rejected");

    // with a sink (the app): stored, with the run id the call was made under
    let seen: Arc<Mutex<Vec<model::Insight>>> = Arc::default();
    let seen2 = Arc::clone(&seen);
    let sink: InsightSink = Arc::new(move |i| {
        let mut v = seen2.lock().unwrap();
        v.push(i.clone());
        Ok(v.len() as i64 + 41)
    });
    let conn = st.connection().try_clone().unwrap();
    let s2 = ProfileServer::with_insight_sink(Source::from_connection("t", conn), SelectionHandle::default(), sink);
    let r = s2.call_as("report_insight", insight(id, pk, good, None), Some("run-7")).unwrap();
    assert_eq!((r["stored"].as_bool(), r["id"].as_i64()), (Some(true), Some(42)));
    let got = seen.lock().unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].run_id.as_deref(), Some("run-7"));
    assert_eq!(got[0].evidence.len(), 4);
}

#[test]
fn store_round_trips_insights() {
    let (mut st, id) = oit_analysed_store();
    let s = server(&st);
    let (pk, _) = lock_color(&st, id);
    let (t_us, _, _) = lock_color_facts(&s, id, pk);
    let r = call(&s, "report_insight", insight(id, pk, json!([{"kind": "pass_time", "value": t_us, "unit": "us"}]), None));
    let mut ins: model::Insight = serde_json::from_value(r["insight"].clone()).unwrap();
    ins.run_id = Some("r1".into());
    let a = st.insert_insight(&ins).unwrap();
    let b = st.insert_insight(&ins).unwrap();
    assert!(b > a);
    let list = st.insights(id).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, a);
    assert!(list[0].created_at_ms > 0);
    assert_eq!(list[0].evidence, ins.evidence);
    assert_eq!(st.insight(b).unwrap().unwrap().run_id.as_deref(), Some("r1"));
    assert!(st.delete_insight(a).unwrap());
    assert!(!st.delete_insight(a).unwrap());
    assert_eq!(st.insights(id).unwrap().len(), 1);
    assert_eq!(call(&s, "trace_overview", json!({"trace": id}))["analysis"]["insights"], 1);
    // a body rewrite (source ref origins filled later)
    let mut u = st.insight(b).unwrap().unwrap();
    u.source_refs[0].origin = "trace".into();
    assert!(st.update_insight(&u).unwrap());
    assert_eq!(st.insight(b).unwrap().unwrap().source_refs[0].origin, "trace");

    // agent runs: insert, replace by run id, newest first, unknown trace refused
    let run = |rid: &str, at: i64, status: &str| model::AgentRunRecord {
        run_id: rid.into(),
        trace_id: id,
        mode: "why_slow".into(),
        pass_key: Some(2),
        started_at_ms: at,
        status: status.into(),
        ..Default::default()
    };
    st.save_agent_run(&run("run-1", 100, "running")).unwrap();
    st.save_agent_run(&run("run-2", 200, "running")).unwrap();
    let mut done = run("run-1", 100, "done");
    done.session_id = Some("s1".into());
    done.cost_usd = Some(0.42);
    done.insights = 2;
    st.save_agent_run(&done).unwrap();
    let runs = st.agent_runs(id).unwrap();
    assert_eq!(runs.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(), ["run-2", "run-1"]);
    assert_eq!(runs[1], done);
    assert_eq!(st.agent_run("run-1").unwrap().unwrap().cost_usd, Some(0.42));
    assert!(st.agent_run("nope").unwrap().is_none());
    let mut bad = done.clone();
    bad.trace_id = 999;
    assert!(st.save_agent_run(&bad).is_err());

    // unknown trace refused; deleting the trace deletes its insights and runs
    let mut other = ins.clone();
    other.scope.trace_id = 999;
    assert!(st.insert_insight(&other).is_err());
    st.delete_trace(id).unwrap();
    assert!(st.insights(id).unwrap().is_empty());
    assert!(st.agent_runs(id).unwrap().is_empty());
}

/// A miniature engine repo: one source file of 10 lines.
fn fake_repo(name: &str) -> std::path::PathBuf {
    let root = common::temp_dir(name);
    let f = root.join("src/gfx/vk/vk_oit.cpp");
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(&f, (1..=10).map(|i| format!("// line {i}\n")).collect::<String>()).unwrap();
    root
}

#[test]
fn source_refs_are_checked_against_repo_and_trace() {
    let (st, id) = oit_analysed_store();
    let (pk, _) = lock_color(&st, id);
    let root = fake_repo("refs");
    let r2 = root.clone();
    let s = server(&st).with_source_repo(move || Some(r2.clone()));
    let (t_us, _, _) = lock_color_facts(&s, id, pk);
    let with_refs = |refs: Value| {
        let mut v = insight(id, pk, json!([{"kind": "pass_time", "value": t_us, "unit": "us"}]), None);
        v["sourceRefs"] = refs;
        v
    };
    // repo file with a line inside it → repo; a hot line of the trace's own shader → trace (with its text)
    let ok = call(
        &s,
        "report_insight",
        with_refs(json!([
            {"file": r"src\gfx\vk\vk_oit.cpp", "line": 10, "note": "pipeline"},
            {"file": "oitSpinlock.frag.glsl", "line": 87, "note": "spin loop"},
            {"file": "shaders/oitSpinlock.frag.glsl", "note": "the shader"}
        ])),
    );
    let refs = &ok["insight"]["sourceRefs"];
    assert_eq!((refs[0]["file"].as_str(), refs[0]["origin"].as_str()), (Some("src/gfx/vk/vk_oit.cpp"), Some("repo")), "{refs}");
    assert!(refs[0].get("lineText").is_none());
    assert_eq!((refs[1]["origin"].as_str(), refs[2]["origin"].as_str()), (Some("trace"), Some("trace")));
    assert!(refs[1]["lineText"].as_str().is_some());
    // line past the end, a file in neither (candidates listed), a trace file line that is not a hot line
    let e = err(
        &s,
        "report_insight",
        with_refs(json!([
            {"file": "src/gfx/vk/vk_oit.cpp", "line": 11},
            {"file": "src/vk_oit.cpp", "line": 3},
            {"file": "oitSpinlock.frag.glsl", "line": 2}
        ])),
    );
    let p = e.details.as_ref().unwrap()["problems"].as_array().unwrap().clone();
    assert_eq!(p.len(), 3, "{}", e.message);
    assert!(p[0]["problem"].as_str().unwrap().contains("10 lines"), "{}", p[0]);
    assert!(p[1]["problem"].as_str().unwrap().contains("similar files: src/gfx/vk/vk_oit.cpp"), "{}", p[1]);
    assert!(p[2]["problem"].as_str().unwrap().contains("not one of its stored hot lines"), "{}", p[2]);
    // without a repo, an unknown file is kept as "unresolved"
    let s0 = server(&st);
    let ok = call(&s0, "report_insight", with_refs(json!([{"file": "src/gfx/vk/vk_oit.cpp", "line": 3}])));
    assert_eq!(ok["insight"]["sourceRefs"][0]["origin"], "unresolved");

    // migration of refs stored before the check: repo / trace / unresolved, never rejected
    let mut refs: Vec<model::SourceRef> = serde_json::from_value(json!([
        {"file": "src/gfx/vk/vk_oit.cpp", "line": 2, "note": ""},
        {"file": "shaders/oitSpinlock.frag.glsl", "line": 87, "note": ""},
        {"file": "src/renderer/frame_graph.cpp", "line": 412, "note": ""}
    ]))
    .unwrap();
    assert!(profile_mcp::resolve_source_refs(st.connection(), id, Some(&root), &mut refs));
    let origins: Vec<&str> = refs.iter().map(|r| r.origin.as_str()).collect();
    assert_eq!(origins, ["repo", "trace", "unresolved"]);
    assert!(refs[1].line_text.is_some());
    assert!(!profile_mcp::resolve_source_refs(st.connection(), id, Some(&root), &mut refs), "already resolved");

    // find_shader_source: needs a repo; OIT's GLSL entry point ("main") is not in this repo
    assert_eq!(err(&s0, "find_shader_source", json!({"trace": id, "shader_index": 0})).code, "source_repo_unavailable");
    let v = call(&s, "find_shader_source", json!({"trace": id, "shader_index": 0}));
    assert!(v["candidates"].as_array().unwrap().is_empty() && v["hint"].is_string(), "{v}");
    // its hot lines name a GLSL source of the trace (built with debug info): listed, not in this repo
    let dbg = v["debug_info_files"].as_array().expect("debug_info_files");
    assert!(dbg.iter().any(|f| f["trace_file"] == "oitSpinlock.frag.glsl") && dbg.iter().all(|f| f["repo_file"].is_null()), "{v}");
    assert_eq!(err(&s, "find_shader_source", json!({"trace": id})).code, "invalid_arguments");
    let _ = std::fs::remove_dir_all(&root);
}

/// `shaders_in_flight`: who held the warp slots over a range, from the stored per-shader occupancy series.
#[test]
fn shaders_in_flight_tool() {
    let (mut st, id) = oit_analysed_store();
    // the replayed session has no occupancy series (recorded before they existed): an explicit note
    {
        let s = server(&st);
        let v = call(&s, "shaders_in_flight", json!({"trace": id, "t0_ns": 0, "t1_ns": 1000}));
        assert_eq!(v["shaders"].as_array().unwrap().len(), 0);
        assert!(v["note"].as_str().unwrap().contains("re-run the analysis"), "{v}");
        assert_eq!(err(&s, "shaders_in_flight", json!({"trace": id, "t0_ns": 5, "t1_ns": 5})).code, "invalid_arguments");
    }
    let rec = |shader: u32, nonzero: u64| store::ShaderOccupancyRecord {
        shader_index: shader,
        device_index: 0,
        key: model::MetricKey { metric_index: 329 + shader, sub_index: 1 },
        name: format!("main_0x{shader:016x}"),
        full_id: String::new(),
        max_warps: 48.0,
        next_offset: 10,
        checked_end_ns: 1000.0,
        nonzero,
        peak_pct: 60.0,
    };
    // shader 0 (fragment) at 60 % over [0, 500), shader 1 (vertex) at 10 % over [400, 600)
    st.set_shader_occupancy(id, &rec(0, 1), &[(0.0, 500.0, 60.0)]).unwrap();
    st.set_shader_occupancy(id, &rec(1, 1), &[(400.0, 600.0, 10.0)]).unwrap();
    st.set_shader_occupancy(id, &rec(2, 0), &[]).unwrap();
    let s = server(&st);
    let v = call(&s, "shaders_in_flight", json!({"trace": id, "t0_ns": 0, "t1_ns": 1000}));
    assert_eq!((v["covered_ns"].as_f64(), v["resident_shaders"].as_u64()), (Some(1000.0), Some(2)), "{v}");
    let sh = v["shaders"].as_array().unwrap();
    assert_eq!((sh[0]["shader_index"].as_u64(), sh[0]["name"].as_str(), sh[0]["stage"].as_str()), (Some(0), Some("oitSpinlock.frag.glsl"), Some("fragment")));
    assert_eq!((sh[0]["mean_pct_of_warp_slots"].as_f64(), sh[0]["max_pct_of_warp_slots"].as_f64(), sh[0]["max_warps_per_sm"].as_f64()), (Some(30.0), Some(60.0), Some(28.8)));
    assert_eq!((sh[0]["present_us"].as_f64(), sh[1]["mean_pct_of_warp_slots"].as_f64()), (Some(0.5), Some(2.0)));
    assert_eq!(v["warp_slots_in_use_pct"].as_f64(), Some(32.0));
    assert_eq!(v["note"], "whole range covered");
    // a range half past the analysed series, and the limit
    let v = call(&s, "shaders_in_flight", json!({"trace": id, "t0_ns": 500, "t1_ns": 1500, "limit": 1}));
    assert_eq!(v["covered_ns"].as_f64(), Some(500.0));
    assert_eq!(v["shaders"].as_array().unwrap().len(), 1);
    assert!(v["truncated"].is_null(), "only shader 1 is resident in [500, 1000): {v}");
    assert!(v["note"].as_str().unwrap().contains("50.0%"), "{v}");
    let v = call(&s, "shaders_in_flight", json!({"trace": id, "t0_ns": 0, "t1_ns": 1000, "limit": 1}));
    assert!(v["truncated"].as_str().unwrap().starts_with("1 more"), "{v}");
}

/// The zero rule in `pass_breakdown`: a stall reason whose median per frame is 0 is not listed with its value but,
/// when some frames are not 0, under `stall_reasons_nonzero_in_some_frames` with its p90 / max; the shader is named
/// by its display name (OIT: generic "main" → the file).
#[test]
fn pass_breakdown_zero_rule_and_names() {
    let (st, id) = oit_analysed_store();
    let (pk, actions) = lock_color(&st, id);
    // "Stalled on Barrier": 0 in two of the pass's three frames, non-zero in one
    let key: (u32, u32) = st
        .connection()
        .query_row("SELECT metric_index, sub_index FROM breakdown_metrics WHERE trace_id = ? AND name = 'Stalled on Barrier'", [id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    let set = |a: u32, v: f64| {
        st.connection()
            .execute(
                "UPDATE action_values SET value = ? WHERE trace_id = ? AND action_id = ? AND metric_index = ? AND sub_index = ?",
                duckdb::params![v, id, a, key.0, key.1],
            )
            .unwrap();
    };
    set(actions[0], 0.0);
    set(actions[1], 0.0);
    set(actions[2], 2.0);
    let s = server(&st);
    let pb = call(&s, "pass_breakdown", json!({"trace": id, "pass_key": pk}));
    let listed = |path: &Value| path.as_array().unwrap().iter().any(|r| r["metric"] == "Stalled on Barrier" || r["name"] == "Stalled on Barrier");
    assert!(!listed(&pb["cycles"]["stall_reasons"]), "a median of 0 is not listed with its value");
    assert!(!listed(&pb["metrics"]["stalls"]));
    let some = &pb["cycles"]["stall_reasons_nonzero_in_some_frames"];
    let b = some.as_array().unwrap().iter().find(|r| r["metric"] == "Stalled on Barrier").expect("kept apart");
    assert_eq!((b["median"].as_f64(), b["frames_nonzero"].as_u64(), b["frames"].as_u64()), (Some(0.0), Some(1), Some(3)), "{b}");
    assert!(b["max"].as_f64().unwrap() > 0.0);
    assert!(listed(&pb["metrics"]["stalls_nonzero_in_some_frames"]));
    // every listed reason reads a non-zero value
    assert!(pb["cycles"]["stall_reasons"].as_array().unwrap().iter().all(|r| r["cycles"]["median"].as_f64().unwrap() >= 0.5));
    // shader names: the display name, the file apart
    let sh = &pb["stall_samples"]["shaders"][0];
    assert_eq!((sh["shader"].as_str(), sh["file"].as_str()), (Some("oitSpinlock.frag.glsl"), Some("oitSpinlock.frag.glsl")));
    let shaders = call(&s, "shaders", json!({"trace": id}));
    let first = &shaders["shaders"][0];
    assert_eq!(first["catalog_entry_point"], "main", "{first}");
}

/// A shader-profiling capture: every tool result naming the trace carries the timing caveat; hot lines carry Nsight's
/// SASS counters; `shader_lines` lists every stored line, sortable.
#[test]
fn shader_profiling_capture_tools() {
    let (mut st, id) = oit_analysed_store();
    {
        let s = server(&st);
        let o = call(&s, "trace_overview", json!({"trace": id}));
        assert!(o["capture"].is_null() && o.get("timings_perturbed").is_none(), "an imported Metrics-like trace is not marked");
        let e = s.call_blocking("shader_lines", json!({"trace": id, "shader_index": 0})).expect_err("no lines stored");
        assert_eq!(e.code, "not_found");
    }
    let eff = json!({"per_line_active_threads_per_warp": true, "pc_samples_per_pm_interval_per_sm": 2000});
    st.set_trace_capture(id, model::CollectPreset::ShaderProfiling, &eff).unwrap();
    let sass = |inst: u64, active: f64| model::SassCounters { inst_executed: inst, thread_inst_executed_pred_on: inst * 20, active_threads_per_warp: active };
    let line = |l: u32, n: u64, s: Option<model::SassCounters>| model::ShaderLine {
        file_index: 0, file: "comp.spv (ab)".into(), line: l, text: Some(format!("  %{l} = OpFAdd")), samples: n, pct_of_shader: 0.0,
        stalls: vec![model::StallReason { type_index: 13, samples: n, pct: 0.0, est_cycles: None }], sass: s,
    };
    st.set_shader_lines(id, &[store::ShaderLinesRecord {
        shader_index: 0, source_type: "intermediate".into(), samples: 1000, sass: Some(sass(5000, 25.0)), code_lines: 400,
        window_start_ns: 0.0, window_end_ns: 1e6,
        lines: vec![line(10, 600, Some(sass(100, 31.5))), line(20, 400, Some(sass(900, 9.25))), line(30, 0, Some(sass(4000, 32.0)))],
    }]).unwrap();
    st.connection()
        .execute_batch(&format!(
            "UPDATE hotspot_shaders SET sass = '{{\"instExecuted\":5000,\"threadInstExecutedPredOn\":100000,\"activeThreadsPerWarp\":25.0}}' WHERE trace_id = {id} AND shader_index = 0;
             UPDATE shader_hotspots SET sass = '{{\"instExecuted\":7,\"threadInstExecutedPredOn\":140,\"activeThreadsPerWarp\":20.0}}' WHERE trace_id = {id} AND shader_index = 0;"
        ))
        .unwrap();
    let s = server(&st);
    let o = call(&s, "trace_overview", json!({"trace": id}));
    assert_eq!(o["capture"]["preset"], "shaderProfiling");
    assert_eq!(o["capture"]["timings_perturbed"], true);
    assert_eq!(o["capture"]["sass_counters_found"], true);
    assert!(o["notes"][0].as_str().unwrap().starts_with("shader profiling capture"), "{}", o["notes"]);
    assert_eq!(o["timings_perturbed"]["traces"], json!([id]));
    let lt = call(&s, "list_traces", json!({}));
    assert_eq!(lt["traces"][0]["timings_perturbed"], true);
    let fs = call(&s, "frame_summary", json!({"trace": id}));
    assert!(fs["timings_perturbed"]["caveat"].as_str().unwrap().contains("Do not draw timing conclusions"));

    let h = call(&s, "shader_hotspots", json!({"trace": id, "shader_index": 0}));
    let sh = &h["shaders"][0];
    assert_eq!(sh["shader_sass"]["inst_executed"], 5000);
    assert_eq!(sh["lines"][0]["sass"]["active_threads_per_warp"], 20.0);
    assert_eq!(sh["lines"][0]["sass"]["derived_pred_on_threads_per_warp"], 20.0);
    assert_eq!(sh["lines_with_data"], 3);

    let l = call(&s, "shader_lines", json!({"trace": id, "shader_index": 0}));
    assert_eq!((l["lines_with_data"].as_i64(), l["code_lines"].as_i64(), l["source_kind"].as_str()), (Some(3), Some(400), Some("intermediate")));
    let order = |v: &Value| v["lines"].as_array().unwrap().iter().map(|x| x["line"].as_i64().unwrap()).collect::<Vec<_>>();
    assert_eq!(order(&l), vec![10, 20, 30]);
    assert_eq!(l["lines"][0]["pct_of_shader"], 60.0);
    assert_eq!(l["lines"][0]["top_stalls"][0]["type"], "Long Scoreboard");
    assert_eq!(l["lines"][1]["sass"]["active_threads_per_warp"], 9.25);
    assert_eq!(l["shader_sass"]["inst_executed"], 5000);
    assert_eq!(l["timings_perturbed"]["traces"], json!([id]));
    assert_eq!(order(&call(&s, "shader_lines", json!({"trace": id, "shader_index": 0, "sort": "divergence"}))), vec![20, 10, 30]);
    assert_eq!(order(&call(&s, "shader_lines", json!({"trace": id, "shader_index": 0, "sort": "inst_executed", "limit": 2}))), vec![30, 20]);
    assert_eq!(order(&call(&s, "shader_lines", json!({"trace": id, "shader_index": 0, "sort": "line", "offset": 1}))), vec![20, 30]);
    let e = s.call_blocking("shader_lines", json!({"trace": id, "shader_index": 0, "sort": "x"})).expect_err("bad sort");
    assert_eq!(e.code, "invalid_arguments");
}
