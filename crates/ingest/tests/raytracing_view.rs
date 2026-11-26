//! The Ray tracing view on the real Blackwell catalog (rt_scene fixture): every RT core metric and every ray tracing
//! shader-stage warp metric of the catalog is a lane, and every lane's % says what it is of.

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
fn raytracing_view_lanes_and_units() {
    let (_rows, cat) = rt_scene_catalog();
    let views = build_views(&cat, &StallScale::default(), &|_, _| None);
    let ids: Vec<&str> = views.iter().map(|v| v.id.as_str()).collect();
    assert_eq!(ids, ["overview", "compute", "stalls", "occupancy", "memory", "caches", "atomics", "raytracing", "graphics", "system"]);
    let v = views.iter().find(|v| v.id == "raytracing").expect("a Ray tracing view");
    let groups: Vec<&str> = v.groups.iter().map(|g| g.id.as_str()).collect();
    assert_eq!(groups, ["rt_core", "rt_rays", "rt_warps", "rt_stalls", "rt_context"]);
    let lanes: Vec<&ViewLane> = v.groups.iter().flat_map(|g| &g.lanes).collect();
    let shown: std::collections::HashSet<&str> = lanes.iter().map(|l| l.metric_name.as_str()).collect();
    // every catalog metric about RT cores, rays or ray tracing shader stages is in the view
    let rt: Vec<&CatalogMetric> = cat
        .iter()
        .filter(|m| {
            let n = m.name.as_str();
            n.contains("RTCORE") || n.contains("RTCore") || n.contains("Rays") || n.contains("Ray ") || n.contains("Hit Shader") || n.contains("Miss Shader")
                || n.contains("Intersection Shader") || n.contains("Callable Shader")
        })
        .collect();
    assert!(rt.len() >= 12, "{:?}", rt.iter().map(|m| &m.name).collect::<Vec<_>>());
    let missing: Vec<&str> = rt.iter().filter(|m| !shown.contains(m.name.as_str())).map(|m| m.name.as_str()).collect();
    assert!(missing.is_empty(), "ray tracing metrics not in the Ray tracing view: {missing:?}");
    for l in &lanes {
        assert!(in_raytracing_view(&l.metric_name), "{} counted by metric_catalog view=raytracing", l.metric_name);
        assert!(l.unit != "%" && !l.unit.is_empty(), "{}: unit {:?}", l.metric_name, l.unit);
    }
    let core = v.groups.iter().find(|g| g.id == "rt_core").unwrap();
    assert_eq!(core.lanes[0].unit, "% of RT core peak");
    assert!(v.groups.iter().find(|g| g.id == "rt_warps").unwrap().stacked);
    assert_eq!(v.groups.iter().find(|g| g.id == "rt_stalls").unwrap().lanes.len(), 2);
    eprintln!("raytracing view: {}", v.groups.iter().map(|g| format!("{} [{}]", g.id, g.lanes.iter().map(|l| format!("{} ({})", l.label, l.unit)).collect::<Vec<_>>().join(", "))).collect::<Vec<_>>().join("; "));
}
