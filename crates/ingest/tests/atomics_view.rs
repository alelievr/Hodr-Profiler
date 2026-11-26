//! The Atomics view on the real Blackwell catalog (rt_scene fixture): every atomics metric of the catalog is a
//! lane, the analysis inputs resolve by name, and every lane's unit says what its % is of.
//! (View coverage of the whole catalog: metrics_load.rs `rt_scene_catalog_every_metric_has_a_view`.)

use model::*;
use ngfx_client::McpCall;
use serde_json::json;

fn rt_scene_catalog() -> (Vec<store::MetricSubRow>, Vec<CatalogMetric>) {
    let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp/rt_scene.jsonl.gz");
    let mut rp = ngfx_client::Replayer::open(&p).unwrap();
    let page = rp.call("gpu_trace.get_metric_catalog", json!({"trace_id": "x", "query": "metrics", "offset": 0, "limit": 1000})).unwrap();
    let mut rows = Vec::new();
    for r in page["records"].as_array().unwrap() {
        let m = r["metric_index"].as_u64().unwrap() as u32;
        let name = r["name"].as_str().unwrap();
        for s in r["sub_metrics"].as_array().unwrap() {
            let si = s["sub_metric_index"].as_u64().unwrap() as u32;
            rows.push(store::MetricSubRow {
                metric_index: m,
                sub_index: si,
                metric_name: name.into(),
                description: String::new(),
                name: s["name"].as_str().unwrap().into(),
                full_id: s["full_id"].as_str().unwrap().into(),
                multiplier: None,
                max_value: s["max_value"].as_f64(),
                derivation: (si == 0).then_some(Derivation::IDENTITY),
                check_error: None,
            });
        }
    }
    let cat = store::catalog_from_rows(&rows, &std::collections::HashMap::new(), 0);
    (rows, cat)
}

#[test]
fn atomics_view_lanes_inputs_and_units() {
    let (rows, cat) = rt_scene_catalog();
    let views = build_views(&cat, &StallScale::default(), &|_, _| None);
    let v = views.iter().find(|v| v.id == "atomics").expect("an Atomics view");
    let ids: Vec<&str> = v.groups.iter().map(|g| g.id.as_str()).collect();
    assert_eq!(ids, ["at_traffic", "at_l2", "at_shared", "at_conflicts", "at_hit", "at_stalls"]);
    // the user's list of atomics metrics, resolved by name (indices of the Blackwell catalog: 210 215 30 25 233 236
    // 255 260 257 264 268), plus every catalog metric naming atomics
    let lanes: Vec<&ViewLane> = v.groups.iter().flat_map(|g| &g.lanes).collect();
    let shown: std::collections::HashSet<u32> = lanes.iter().map(|l| l.lane.metric_index).collect();
    let atomic_names: Vec<&CatalogMetric> = cat.iter().filter(|m| m.name.to_lowercase().contains("atomic")).collect();
    assert!(atomic_names.len() >= 11, "{}", atomic_names.len());
    let missing: Vec<&str> = atomic_names.iter().filter(|m| !shown.contains(&m.metric_index)).map(|m| m.name.as_str()).collect();
    assert!(missing.is_empty(), "atomics metrics not in the Atomics view: {missing:?}");
    let mut idx: Vec<u32> = atomic_names.iter().map(|m| m.metric_index).collect();
    idx.sort();
    for i in [25, 30, 210, 215, 233, 236, 255, 257, 260, 264, 268] {
        assert!(idx.contains(&i), "metric {i} is an atomics metric");
    }
    for l in &lanes {
        assert!(in_atomics_view(&l.metric_name), "{} counted by metric_catalog view=atomics", l.metric_name);
        assert!(l.unit != "%" && !l.unit.is_empty(), "{}: unit {:?}", l.metric_name, l.unit);
        if l.unit.starts_with('%') {
            assert!(l.unit.contains(" of "), "{}: a % says of what ({})", l.metric_name, l.unit);
        }
    }
    eprintln!("atomics view: {}", v.groups.iter().map(|g| format!("{} [{}]", g.id, g.lanes.iter().map(|l| format!("{} ({})", l.label, l.unit)).collect::<Vec<_>>().join(", "))).collect::<Vec<_>>().join("; "));
    let l2 = v.groups.iter().find(|g| g.id == "at_l2").unwrap();
    assert!(l2.lanes.iter().all(|l| l.unit == "% of L2 cycles busy"), "{:?}", l2.lanes.iter().map(|l| &l.unit).collect::<Vec<_>>());
    let traffic = v.groups.iter().find(|g| g.id == "at_traffic").unwrap();
    // GB/s when the sub-metric derives from the stored base (the import's derivation checks; none here)
    assert!(traffic.lanes.iter().all(|l| l.unit == "GB/s" || l.unit == "% of peak"), "{:?}", traffic.lanes.iter().map(|l| &l.unit).collect::<Vec<_>>());
    let stalls = v.groups.iter().find(|g| g.id == "at_stalls").unwrap();
    assert_eq!(stalls.lanes.len(), 4);
    // every analysis input resolves by name to a catalog metric (and its sub-metric)
    for (slot, def) in ATOM_INPUTS.iter().enumerate() {
        let base = rows.iter().find(|r| r.sub_index == 0 && r.metric_name == def.metric);
        assert!(base.is_some(), "slot {slot}: {} not in the catalog", def.metric);
        if !def.sub.is_empty() {
            let b = base.unwrap();
            assert!(rows.iter().any(|r| r.metric_index == b.metric_index && r.name == def.sub), "slot {slot}: {} has no {} sub-metric", def.metric, def.sub);
        }
    }
    // and the engine counters of the outside-app activity
    for e in ENGINES {
        assert!(cat.iter().any(|m| m.name == e.name), "engine {} not in the catalog", e.name);
    }
}
