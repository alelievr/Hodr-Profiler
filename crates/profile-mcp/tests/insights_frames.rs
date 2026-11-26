//! `insights` (recorded findings) and `pass_frames` (one pass per frame) against the recorded OIT session.

mod common;

use std::sync::{Arc, Mutex};

use common::{call, oit_store, server};
use duckdb::params;
use model::{AgentRunRecord, Evidence, FrameRange, Headroom, Insight, InsightScope, MetricKey, SourceRef};
use profile_mcp::{ExactFetch, InsightSink, ProfileServer, SelectionHandle, Source};
use serde_json::{Value, json};
use store::Store;

const SM: MetricKey = MetricKey { metric_index: 10, sub_index: 0 };

fn err(s: &ProfileServer, name: &str, args: Value) -> profile_mcp::ToolError {
    s.call_blocking(name, args).expect_err("expected a tool error")
}

/// Pass keys of the trace, heaviest first (frame_summary order).
fn pass_keys(s: &ProfileServer, id: i64) -> Vec<u32> {
    let fs = call(s, "frame_summary", json!({"trace": id}));
    fs["passes"].as_array().unwrap().iter().map(|p| p["pass_key"].as_u64().unwrap() as u32).collect()
}

/// The pass's actions in frame order: (frame, action id, start, end).
fn pass_actions(st: &Store, id: i64, key: u32) -> Vec<(u32, u32, f64, f64)> {
    let mut v: Vec<_> = st
        .actions(id)
        .unwrap()
        .into_iter()
        .filter(|a| a.pass_key == key && a.frame.is_some())
        .map(|a| (a.frame.unwrap(), a.id, a.start_ns, a.end_ns))
        .collect();
    v.sort_by_key(|x| (x.0, x.1));
    v
}

fn insight(id: i64, run: Option<&str>, scope_pass: Option<u32>, evidence: Vec<Evidence>, title: &str) -> Insight {
    Insight {
        id: 0,
        run_id: run.map(str::to_string),
        created_at_ms: 0,
        title: title.into(),
        finding: format!("{title}: finding text"),
        category: "memory_latency".into(),
        severity: "medium".into(),
        scope: InsightScope { trace_id: id, pass_key: scope_pass, frame_range: Some(FrameRange { start: 0, end: 2 }), ..Default::default() },
        evidence,
        headroom: Some(Headroom { conservative_pct: 5.0, optimistic_pct: 20.0, rationale: "r".into(), bound_pct: Some(30.0) }),
        confidence: "medium".into(),
        fix_candidates: vec!["fix it".into()],
        source_refs: vec![SourceRef { file: "shaders/a.frag".into(), line: Some(12), note: "loop".into(), origin: "repo".into(), line_text: None, shader: None }],
        doc_citation: None,
    }
}

#[test]
fn insights_list_filter_and_empty() {
    let (mut st, ids) = oit_store(1);
    let id = ids[0];
    let s = server(&st);

    // empty case
    let e = call(&s, "insights", json!({"trace": id}));
    assert_eq!((e["total"].as_u64(), e["insights"].as_array().map(Vec::len)), (Some(0), Some(0)), "{e}");
    assert!(e["notes"].as_str().unwrap().contains("no insights"));

    let keys = pass_keys(&s, id);
    let (pk1, pk2) = (keys[0], keys[1]);
    let a1 = pass_actions(&st, id, pk1)[0].1;
    st.save_agent_run(&AgentRunRecord { run_id: "run-1".into(), trace_id: id, mode: "triage_frame".into(), started_at_ms: 1, status: "done".into(), ..Default::default() })
        .unwrap();
    let ev = |pass: Option<u32>, action: Option<u32>| Evidence { kind: "pass_time".into(), pass_key: pass, action_id: action, value: 12.5, unit: "us".into(), actual: Some(12.4), ..Default::default() };
    let i_a = st.insert_insight(&insight(id, Some("run-1"), Some(pk1), vec![ev(None, None)], "A on pass 1")).unwrap();
    let i_b = st.insert_insight(&insight(id, None, Some(pk2), vec![ev(None, None)], "B on pass 2")).unwrap();
    // no scope pass: about pass 1 through an evidence action
    let i_c = st.insert_insight(&insight(id, Some("run-2"), None, vec![ev(None, Some(a1))], "C via action")).unwrap();

    // an insight stored through report_insight (the app's sink writes it to the store)
    let t_us = call(&s, "pass_stats", json!({"trace": id, "pass_key": pk1}))["gpu_time"]["median_us"].as_f64().unwrap();
    let conn = Mutex::new(st.connection().try_clone().unwrap());
    let sink: InsightSink = Arc::new(move |i| {
        let c = conn.lock().unwrap().try_clone().map_err(|e| e.to_string())?;
        let mut w = Store::from_connection(c).map_err(|e| e.to_string())?;
        w.insert_insight(i).map_err(|e| e.to_string())
    });
    let s2 = ProfileServer::with_insight_sink(Source::from_connection("t", st.connection().try_clone().unwrap()), SelectionHandle::default(), sink);
    let report = json!({
        "title": "D reported", "finding": "pass 1 takes time", "category": "frame", "severity": "low",
        "scope": {"traceId": id, "passKey": pk1},
        "evidence": [{"kind": "pass_time", "value": t_us, "unit": "us"}],
        "confidence": "low", "fixCandidates": [], "sourceRefs": [],
    });
    let r = s2.call_as("report_insight", report, Some("run-1")).unwrap();
    assert_eq!(r["stored"], true, "{r}");
    let i_d = r["id"].as_i64().unwrap();

    // all four, newest first, with what report_insight stored
    let all = call(&s, "insights", json!({"trace": id}));
    assert_eq!(all["total"], 4);
    let got: Vec<i64> = all["insights"].as_array().unwrap().iter().map(|i| i["id"].as_i64().unwrap()).collect();
    assert_eq!(got, vec![i_d, i_c, i_b, i_a]);
    let d = &all["insights"][0];
    assert_eq!((d["run_id"].as_str(), d["mode"].as_str(), d["title"].as_str()), (Some("run-1"), Some("triage_frame"), Some("D reported")));
    assert!(d["created_at_ms"].as_i64().unwrap() > 0);
    assert_eq!(d["scope"]["pass_key"], pk1);
    assert!(d["scope"]["pass_label"].is_string());
    assert!((d["evidence"][0]["actual"].as_f64().unwrap() - t_us).abs() < 0.05, "{d}");
    let a = &all["insights"][3];
    assert_eq!((a["severity"].as_str(), a["category"].as_str()), (Some("medium"), Some("memory_latency")));
    assert_eq!(a["scope"]["frames"], json!([0, 2]));
    assert_eq!(a["headroom"], json!({"conservative_pct": 5.0, "optimistic_pct": 20.0, "rationale": "r", "bound_pct": 30.0}));
    assert_eq!(a["source_refs"][0], json!({"file": "shaders/a.frag", "line": 12, "note": "loop", "origin": "repo"}));
    assert_eq!((a["evidence"][0]["value"].as_f64(), a["evidence"][0]["actual"].as_f64()), (Some(12.5), Some(12.4)));
    assert!(all["insights"][1].get("mode").is_none(), "run-2 has no run record");

    // by pass: scope pass or an evidence action of the pass
    let p1 = call(&s, "insights", json!({"trace": id, "pass_key": pk1}));
    let got: Vec<i64> = p1["insights"].as_array().unwrap().iter().map(|i| i["id"].as_i64().unwrap()).collect();
    assert_eq!(got, vec![i_d, i_c, i_a]);
    assert_eq!((p1["total"].as_u64(), p1["recorded_for_trace"].as_u64()), (Some(3), Some(4)));
    let label = p1["pass"]["label"].as_str().unwrap().to_string();
    assert_eq!(call(&s, "insights", json!({"trace": id, "pass_label": label}))["total"], 3);
    let p2 = call(&s, "insights", json!({"trace": id, "pass_key": pk2}));
    assert_eq!(p2["insights"][0]["id"], i_b);
    assert_eq!(p2["total"], 1);
    // by run, paging
    let r1 = call(&s, "insights", json!({"trace": id, "run_id": "run-1", "limit": 1}));
    assert_eq!((r1["total"].as_u64(), r1["insights"][0]["id"].as_i64(), r1["next_offset"].as_u64()), (Some(2), Some(i_d), Some(1)));
    let r1b = call(&s, "insights", json!({"trace": id, "run_id": "run-1", "offset": 1}));
    assert_eq!(r1b["insights"][0]["id"], i_a);
    assert!(r1b.get("next_offset").is_none());
    assert_eq!(call(&s, "insights", json!({"trace": id, "run_id": "nope"}))["total"], 0);
    // a pass without insights; bad pass
    let none = keys.iter().copied().find(|k| *k != pk1 && *k != pk2).unwrap();
    assert_eq!(call(&s, "insights", json!({"trace": id, "pass_key": none}))["total"], 0);
    assert_eq!(err(&s, "insights", json!({"trace": id, "pass_key": 9999})).code, "invalid_arguments");
}

/// The pass's first action whose SM Throughput value is Nsight's (exact), per frame.
fn exact_sm(st: &Store, id: i64, action: u32) -> Option<f64> {
    st.connection()
        .query_row(
            "SELECT value FROM action_values WHERE trace_id = ? AND action_id = ? AND metric_index = ? AND sub_index = ? AND exact",
            params![id, action, SM.metric_index, SM.sub_index],
            |r| r.get::<_, Option<f64>>(0),
        )
        .ok()
        .flatten()
}

/// The heaviest pass with one action in each of the 3 frames, each with Nsight's SM Throughput value stored.
fn single_action_pass(st: &Store, s: &ProfileServer, id: i64) -> u32 {
    pass_keys(s, id)
        .into_iter()
        .find(|&k| {
            let a = pass_actions(st, id, k);
            a.len() == 3 && a.iter().all(|x| exact_sm(st, id, x.1).is_some())
        })
        .expect("a pass with one action per frame")
}

#[test]
fn pass_frames_match_the_store() {
    let (st, ids) = oit_store(1);
    let id = ids[0];
    let s = server(&st);
    let key = single_action_pass(&st, &s, id);
    let pf = call(&s, "pass_frames", json!({"trace": id, "pass_key": key, "metrics": ["SM Throughput"]}));
    let cols: Vec<&str> = pf["columns"].as_array().unwrap().iter().map(|c| c.as_str().unwrap()).collect();
    assert_eq!(cols, vec!["frame", "action_id", "t0_ns", "t1_ns", "gpu_time_ns", "SM Throughput", "outlier"]);
    assert_eq!(pf["metrics"][0]["key"], "10:0");
    assert_eq!(pf["metrics"][0]["source"], "nsight");
    let rows = pf["rows"].as_array().unwrap();

    // the same frames, first actions and durations as get_pass_frames; the same values as get_metric_pass_frames
    let store_frames = st.pass_frame_values(id, key, None, None).unwrap();
    let lane = model::LaneSpec { metric_index: SM.metric_index, sub_index: SM.sub_index, scale: model::LaneScale::None };
    let store_sm = st.metric_pass_frames(id, key, None, lane, false).unwrap();
    assert_eq!(rows.len(), store_frames.len());
    assert_eq!(pf["total"].as_u64(), Some(store_frames.len() as u64));
    let acts = pass_actions(&st, id, key);
    for ((r, f), m) in rows.iter().zip(&store_frames).zip(&store_sm) {
        assert_eq!(r[0].as_u64(), Some(u64::from(f.frame)));
        assert_eq!(r[1].as_u64(), Some(u64::from(f.action_id)));
        assert_eq!(r[4].as_i64(), Some(f.duration_ns.round() as i64), "{r}");
        let span: Vec<_> = acts.iter().filter(|a| a.0 == f.frame).collect();
        assert_eq!(r[2].as_i64(), Some(span.iter().map(|a| a.2).fold(f64::MAX, f64::min).round() as i64));
        assert_eq!(r[3].as_i64(), Some(span.iter().map(|a| a.3).fold(f64::MIN, f64::max).round() as i64));
        // Nsight's value, unrounded: equal to the stored exact value of the frame's action
        assert!(!m.pending);
        assert_eq!(r[5].as_f64(), m.value, "{r}");
        assert_eq!(r[5].as_f64(), exact_sm(&st, id, f.action_id), "{r}");
    }
    // median over the frames
    let mut d: Vec<f64> = store_frames.iter().map(|f| f.duration_ns).collect();
    d.sort_by(f64::total_cmp);
    assert_eq!(pf["gpu_time"]["median_ns"].as_i64(), Some(d[d.len() / 2].round() as i64));
    assert!(pf.get("nsight_fetch").is_none_or(Value::is_null), "{pf}");

    // sorted by duration, longest first; by metric, largest first; paging
    let by_d = call(&s, "pass_frames", json!({"trace": id, "pass_key": key, "sort": "duration"}));
    let ds: Vec<i64> = by_d["rows"].as_array().unwrap().iter().map(|r| r[4].as_i64().unwrap()).collect();
    assert!(ds.windows(2).all(|w| w[0] >= w[1]), "{ds:?}");
    assert_eq!(by_d["columns"].as_array().unwrap().len(), 6, "no metric columns by default");
    let by_m = call(&s, "pass_frames", json!({"trace": id, "pass_key": key, "metrics": ["10:0"], "sort": "metric"}));
    let ms: Vec<f64> = by_m["rows"].as_array().unwrap().iter().map(|r| r[5].as_f64().unwrap()).collect();
    assert!(ms.windows(2).all(|w| w[0] >= w[1]), "{ms:?}");
    let page = call(&s, "pass_frames", json!({"trace": id, "pass_key": key, "limit": 1, "offset": 1, "frame_start": 1}));
    assert_eq!((page["rows"].as_array().unwrap().len(), page["total"].as_u64(), page["next_offset"].as_u64()), (1, Some(2), None));
    assert_eq!(page["rows"][0][0], 2);
    // by label
    let label = pf["pass"]["label"].as_str().unwrap().to_string();
    assert_eq!(call(&s, "pass_frames", json!({"trace": id, "pass_label": label}))["pass"]["pass_key"], key);
    // errors
    assert_eq!(err(&s, "pass_frames", json!({"trace": id, "pass_key": key, "sort": "metric"})).code, "invalid_arguments");
    assert_eq!(err(&s, "pass_frames", json!({"trace": id})).code, "invalid_arguments");
    assert_eq!(err(&s, "pass_frames", json!({"trace": id, "pass_key": key, "frame_start": 7})).code, "invalid_arguments");
}

#[test]
fn pass_frames_outliers_and_pending_values() {
    let (st, ids) = oit_store(1);
    let id = ids[0];
    let s = server(&st);
    let key = single_action_pass(&st, &s, id);
    let acts = pass_actions(&st, id, key);

    // frame 1 made 10x longer: flagged > 1.5x median (and > p90)
    let (f, a, s0, e0) = acts[1];
    st.connection().execute("UPDATE actions SET end_ns = ? WHERE trace_id = ? AND id = ?", params![s0 + (e0 - s0) * 10.0, id, a]).unwrap();
    let pf = call(&s, "pass_frames", json!({"trace": id, "pass_key": key}));
    assert_eq!(pf["gpu_time"]["outlier_frames"], json!([f]), "{pf}");
    let r1 = pf["rows"].as_array().unwrap().iter().find(|r| r[0] == f).unwrap().clone();
    let fl: Vec<&str> = r1[5].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
    assert!(fl.contains(&"gpu_time>1.5x_median") && fl.contains(&"gpu_time>p90"), "{r1}");
    assert!(pf["rows"].as_array().unwrap().iter().filter(|r| r[0] != f).all(|r| r[5].is_null()), "{pf}");
    let only = call(&s, "pass_frames", json!({"trace": id, "pass_key": key, "outliers_only": true}));
    assert_eq!(only["rows"].as_array().unwrap().len(), 1);
    assert_eq!(only["rows"][0][0], f);

    // frame 2's SM value not fetched yet (no Nsight value stored): pending, no median, never estimated
    let (f2, a2, _, _) = acts[2];
    let unset = |exact: bool| {
        st.connection()
            .execute(
                "UPDATE action_values SET exact = ? WHERE trace_id = ? AND action_id = ? AND metric_index = ? AND sub_index = ?",
                params![exact, id, a2, SM.metric_index, SM.sub_index],
            )
            .unwrap()
    };
    let v2 = exact_sm(&st, id, a2).unwrap();
    assert_eq!(unset(false), 1);
    let pf = call(&s, "pass_frames", json!({"trace": id, "pass_key": key, "metrics": ["SM Throughput"]}));
    let row2 = pf["rows"].as_array().unwrap().iter().find(|r| r[0] == f2).unwrap().clone();
    assert_eq!(row2[5], "pending", "{row2}");
    assert_eq!(pf["metrics"][0]["pending_frames"], 1);
    assert!(pf["metrics"][0].get("median").is_none(), "{pf}");
    assert_eq!(pf["nsight_fetch"]["fetched"], false, "stdio: no app to fetch it");
    let row0 = &pf["rows"][0];
    assert_eq!(row0[5].as_f64(), exact_sm(&st, id, acts[0].1), "stored values still shown");

    // inside the app: the tool asks for the pass × metric over the range, then reads Nsight's value
    let seen: Arc<Mutex<Vec<model::ExactRequest>>> = Arc::default();
    let seen2 = Arc::clone(&seen);
    let conn = Mutex::new(st.connection().try_clone().unwrap());
    let fetch: ExactFetch = Arc::new(move |t, req, _| {
        assert_eq!(t, id);
        seen2.lock().unwrap().push(req);
        let c = conn.lock().unwrap();
        c.execute("UPDATE action_values SET exact = true WHERE trace_id = ? AND action_id = ? AND metric_index = ?", params![id, a2, 10u32])
            .map_err(|e| e.to_string())?;
        Ok(true)
    });
    let app = server(&st).with_exact_fetch(fetch);
    let pf = call(&app, "pass_frames", json!({"trace": id, "pass_key": key, "metrics": ["SM Throughput"]}));
    let req = seen.lock().unwrap().pop().expect("a fetch request");
    assert_eq!((req.frame_start, req.frame_end), (Some(0), Some(2)));
    assert_eq!(req.groups[0].passes, vec![key]);
    assert_eq!((req.groups[0].lanes[0].metric_index, req.groups[0].lanes[0].sub_index), (10, 0));
    assert_eq!(pf["nsight_fetch"]["fetched"], true, "{pf}");
    let row2 = pf["rows"].as_array().unwrap().iter().find(|r| r[0] == f2).unwrap().clone();
    assert_eq!(row2[5].as_f64(), Some(v2), "{row2}");
    assert!(pf["metrics"][0]["median"].is_number() && pf["metrics"][0].get("pending_frames").is_none(), "{pf}");
}
