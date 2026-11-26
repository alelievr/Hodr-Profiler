//! GPU idle / outside-app activity and atomics analysis read from the store (docs/GPU_IDLE_AND_ATOMICS.md):
//! engine counters masked by the actions, gaps between / inside submits with the outlier, preemption, the
//! signature, atomics by pass and range with the zero rule, and the passes-using-atomics list.

use model::*;
use store::{MemoryScope, MetricSubRow, SeriesRecord, Store};

const US: f64 = 1000.0;

fn meta() -> TraceMeta {
    TraceMeta {
        id: -1,
        path: "C:/traces/t.ngfx-gputrace".into(),
        name: "t".into(),
        imported_at_ms: 1,
        app_name: None,
        gpu_name: Some("NVIDIA GeForce RTX 5090".into()),
        gpu_clocks: Some("Locked to Base".into()),
        metric_set: Some("Top-Level Triage".into()),
        sample_interval_ns: Some(10.0 * US),
        warp_sampling_interval: None,
        pm_bandwidth_mb: None,
        duration_ns: 1000.0 * US,
        frame_count: 2,
        action_count: 6,
        metric_coverage_end_ns: None,
        frame_source: "api".into(),
        warnings: vec![],
        analysis: AnalysisState::default(),
        screenshot_count: None,
        collect_screenshot: None,
    }
}

fn action(id: u32, s: f64, e: f64, frame: u32, pass_key: u32) -> Action {
    Action {
        id,
        queue_row: 0,
        queue_range_index: id,
        frame: Some(frame),
        name: "vkCmdDispatch (1)".into(),
        label: "vkCmdDispatch".into(),
        base_name: "vkCmdDispatch".into(),
        start_ns: s * US,
        end_ns: e * US,
        pass_key,
        marker: None,
        pipeline: None,
    }
}

fn submit(id: u32, s: f64, e: f64, frame: u32) -> QueueRange {
    QueueRange { id, kind: RangeKind::Submit, queue_row: 0, index: id, name: format!("vkQueueSubmit2 ({id})"), debug_name: None, start_ns: s * US, end_ns: e * US, frame: Some(frame) }
}

fn sub(m: u32, s: u32, metric: &str, name: &str, d: Option<Derivation>) -> MetricSubRow {
    MetricSubRow {
        metric_index: m,
        sub_index: s,
        metric_name: metric.into(),
        description: String::new(),
        name: name.into(),
        full_id: format!("m{m}.s{s}"),
        multiplier: None,
        max_value: None,
        derivation: d,
        check_error: None,
    }
}

const E3D: u32 = 0;
const GPC: u32 = 1;
const GLOBAL: u32 = 2;
const VIDL2: u32 = 3;
const HIT: u32 = 4;
const SHARED: u32 = 5;
const LGTHR: u32 = 6;

/// 100 samples of 10 µs over [0, 1 ms); 2 frames of 500 µs. Submits [0,200) [250,300) [350,400) [450,500)
/// [900,1000) µs: inter-submit gaps 50, 50, 50, 400 µs (the last one an outlier). Actions: pass 5 = [0,60) and
/// [900,1000) (global atomics), pass 6 = [180,200) [250,300) [350,400) [450,500) (none). Inside submit 0: idle
/// [60,180).
fn setup() -> (Store, TraceId) {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta()).unwrap();
    st.insert_frames(id, &[Frame { index: 0, start_ns: 0.0, end_ns: 500.0 * US }, Frame { index: 1, start_ns: 500.0 * US, end_ns: 1000.0 * US }]).unwrap();
    st.insert_queues(id, &[Queue { device_index: 0, queue_index: 0, row: 0, kind: "graphics".into(), name: "q".into() }]).unwrap();
    st.insert_actions(
        id,
        &[
            action(0, 0.0, 60.0, 0, 5),
            action(1, 180.0, 200.0, 0, 6),
            action(2, 250.0, 300.0, 0, 6),
            action(3, 350.0, 400.0, 0, 6),
            action(4, 450.0, 500.0, 0, 6),
            action(5, 900.0, 1000.0, 1, 5),
        ],
    )
    .unwrap();
    st.insert_ranges(id, &[submit(0, 0.0, 200.0, 0), submit(1, 250.0, 300.0, 0), submit(2, 350.0, 400.0, 0), submit(3, 450.0, 500.0, 0), submit(4, 900.0, 1000.0, 1)]).unwrap();
    st.insert_passes(
        id,
        &[
            PassKey { key: 5, label: "#0 atomics".into(), queue_row: 0, order_ns: 0.0 },
            PassKey { key: 6, label: "#1 plain".into(), queue_row: 0, order_ns: 180.0 * US },
        ],
    )
    .unwrap();
    st.mark_trace_complete(id).unwrap();
    let timings: Vec<(f64, f64)> = (0..100).map(|i| (i as f64 * 10.0 * US, (i + 1) as f64 * 10.0 * US)).collect();
    st.set_metric_timings(id, &timings).unwrap();
    let bytes = Some(Derivation { factor: 1.0, cycles_exp: 0, dur_exp: 1, domain: None });
    st.set_metric_subs(
        id,
        &[
            sub(E3D, 0, "3D Engine Activity", "Throughput %", Some(Derivation::IDENTITY)),
            sub(GPC, 0, "GPC Frequency", "MHz", Some(Derivation::IDENTITY)),
            sub(GLOBAL, 0, "L1TEX Global Atomic Bytes", "Throughput %", Some(Derivation::IDENTITY)),
            sub(GLOBAL, 1, "L1TEX Global Atomic Bytes", "Bytes", bytes),
            sub(VIDL2, 0, "VidL2 Atomic Stage Active", "Throughput %", Some(Derivation::IDENTITY)),
            sub(HIT, 0, "VidL2 Sector Hit-Rate from L1TEX Atomics", "Ratio %", Some(Derivation::IDENTITY)),
            sub(SHARED, 0, "SM Shared Atomic Bandwidth", "Throughput %", Some(Derivation::IDENTITY)),
            sub(SHARED, 1, "SM Shared Atomic Bandwidth", "Bytes", bytes),
            sub(LGTHR, 0, "Stalled on LG Throttle", "Warps", Some(Derivation::IDENTITY)),
        ],
    )
    .unwrap();
    (st, id)
}

fn series(st: &mut Store, id: TraceId, m: u32, v: impl Fn(u32) -> f32) {
    let mut rec = SeriesRecord::new(m);
    let rows: Vec<(u32, Option<f32>)> = (0..100).map(|i| (i, Some(v(i)))).collect();
    rec.coverage.insert(0, 100);
    rec.state = SeriesState::Done;
    st.store_metric_page(id, &rec, &rows).unwrap();
}

/// Sample i of a pass-5 instance ([0,60) and [900,1000) µs).
fn in_pass5(i: u32) -> bool {
    i < 6 || i >= 90
}

#[test]
fn gaps_bursts_preemption_and_signature() {
    let (mut st, id) = setup();
    // no engine series yet: gaps only
    let sig0 = st.gpu_activity_signature(id).unwrap();
    let a = st.gpu_activity(id).unwrap();
    assert_eq!(a.stats.engine_mask, 1, "3D engine in the catalog");
    assert!(a.bursts.is_empty() && a.preempt.is_empty(), "nothing stored: no bursts, no evidence");
    let between: Vec<&IdleGap> = a.gaps.iter().filter(|g| g.kind == GapKind::BetweenSubmits).collect();
    assert_eq!(between.iter().map(|g| (g.dur() / US).round() as i64).collect::<Vec<_>>(), vec![50, 50, 50, 400]);
    assert_eq!(a.stats.median_gap_ns, Some(50.0 * US));
    let out: Vec<&IdleGap> = a.gaps.iter().filter(|g| g.outlier).collect();
    assert_eq!(out.len(), 1, "the 400 µs gap is > 3× the median");
    assert_eq!((out[0].start_ns, out[0].prev, out[0].next), (500.0 * US, Some(3), Some(4)), "between submits 3 and 4");
    let inside: Vec<&IdleGap> = a.gaps.iter().filter(|g| g.kind == GapKind::InsideSubmit).collect();
    assert_eq!(inside.len(), 1);
    assert_eq!((inside[0].start_ns, inside[0].end_ns, inside[0].prev, inside[0].next), (60.0 * US, 180.0 * US, Some(0), Some(1)));

    // 3D engine: busy inside actions except sample 26 (inside action 2: preemption evidence); outside the actions a
    // burst at [650,700) µs (150 µs from a submit edge: elsewhere) and one at [880,900) (right before submit 4)
    series(&mut st, id, E3D, |i| {
        let t = i as f64 * 10.0;
        let in_action = t < 60.0 || (180.0..200.0).contains(&t) || (250.0..300.0).contains(&t) || (350.0..400.0).contains(&t) || (450.0..500.0).contains(&t) || t >= 900.0;
        if i == 26 {
            0.0
        } else if in_action {
            50.0
        } else if (65..70).contains(&i) || (88..90).contains(&i) {
            30.0
        } else {
            0.0
        }
    });
    let sig1 = st.gpu_activity_signature(id).unwrap();
    assert_ne!(sig0, sig1, "the engine series' load state changes the signature");
    assert_eq!(sig1, st.gpu_activity_signature(id).unwrap());
    let a = st.gpu_activity(id).unwrap();
    let outside: Vec<&ActivityBurst> = a.bursts.iter().filter(|b| b.place != BurstPlace::InSubmit).collect();
    assert_eq!(outside.len(), 2, "{:?}", a.bursts);
    assert_eq!((outside[0].start_ns, outside[0].end_ns, outside[0].place), (650.0 * US, 700.0 * US, BurstPlace::Elsewhere));
    assert_eq!((outside[1].start_ns, outside[1].place), (880.0 * US, BurstPlace::Boundary));
    assert_eq!(outside[0].engines, 1);
    assert!(!outside[0].periodic, "one burst is not a period");
    assert_eq!(a.preempt.len(), 1, "{:?}", a.preempt);
    assert_eq!((a.preempt[0].start_ns, a.preempt[0].action), (260.0 * US, 2));
    assert_eq!(a.stats.samples_inside_idle, 1);
    // the outlier gap carries the elsewhere burst's activity
    let g = a.gaps.iter().find(|g| g.outlier).unwrap();
    assert!(g.active_ns >= 50.0 * US, "{}", g.active_ns);
    // range summary: the second frame
    let s = idle_summary(&a, 500.0 * US, 1000.0 * US, 5);
    assert_eq!((s.between_count, s.outlier_count, s.inside_count), (1, 1, 0));
    assert_eq!(s.between_ns, 400.0 * US);
    assert_eq!(s.bursts_elsewhere, 1);
    // columns for the UI
    let c = GpuActivityCols::from(&a);
    assert_eq!(c.gap_start.len(), a.gaps.len());
    assert_eq!(c.gap_outlier.iter().filter(|&&x| x == 1).count(), 1);
    assert_eq!(c.preempt_action, vec![2]);
}

/// Stand-in for Nsight's `value` over [s, e) µs (whole samples): the mean of `v`, or for a Bytes sub-metric
/// (`base × duration`) the sum. Stored as Nsight's exact values (docs/ALL_METRICS.md "Nsight-exact values").
fn nsight(v: &dyn Fn(u32) -> f32, s: f64, e: f64, bytes: bool) -> Option<f64> {
    let (i0, i1) = ((s / 10.0) as u32, (e / 10.0) as u32);
    let mean = (i0..i1).map(|i| f64::from(v(i))).sum::<f64>() / f64::from(i1 - i0);
    Some(if bytes { mean * (e - s) * US } else { mean })
}

/// Nsight's values of `(metric, sub, series)` over each action of the trace and over `ranges` (µs).
fn store_exact(st: &mut Store, id: TraceId, inputs: &[(u32, u32, &dyn Fn(u32) -> f32)], ranges: &[(f64, f64)]) {
    let acts = [(0, 0.0, 60.0), (1, 180.0, 200.0), (2, 250.0, 300.0), (3, 350.0, 400.0), (4, 450.0, 500.0), (5, 900.0, 1000.0)];
    for &(m, sub, v) in inputs {
        let rows: Vec<(u32, Option<f64>)> = acts.iter().map(|&(a, s, e)| (a, nsight(v, s, e, sub == 1))).collect();
        st.insert_action_values(id, MetricKey { metric_index: m, sub_index: sub }, &rows, true).unwrap();
        let rr: Vec<(f64, f64, Option<f64>)> = ranges.iter().map(|&(s, e)| (s * US, e * US, nsight(v, s, e, sub == 1))).collect();
        st.store_metric_range_values(id, m, sub, &rr).unwrap();
    }
}

#[test]
fn atomics_by_pass_and_range_with_the_zero_rule() {
    let (mut st, id) = setup();
    // nothing stored: no traffic, verdict none
    let r = st.atomics_analysis(id, MemoryScope::Pass { pass_key: 5, frames: None, window: None }).unwrap();
    assert!(!r.has_traffic && r.traffic.is_empty() && r.verdict_kind == "none", "{r:?}");
    // pass 5: global atomics 2 % → 200 B per 10 µs sample; the L2 atomic unit 90 % busy in them; 75 % hits
    let gpc = |_| 2000.0;
    let global = |i| if in_pass5(i) { 0.02 } else { 0.0 };
    let vidl2 = |i| if in_pass5(i) { 90.0 } else { 0.0 };
    let hit = |i| if in_pass5(i) { 75.0 } else { 0.0 };
    let shared = |_| 0.0;
    let lgthr = |i| if in_pass5(i) { 2.0 } else { 0.0 };
    let inputs: [(u32, u32, &dyn Fn(u32) -> f32); 8] =
        [(GPC, 0, &gpc), (GLOBAL, 0, &global), (GLOBAL, 1, &global), (VIDL2, 0, &vidl2), (HIT, 0, &hit), (SHARED, 0, &shared), (SHARED, 1, &shared), (LGTHR, 0, &lgthr)];
    for &(m, sub, v) in &inputs {
        if sub == 0 {
            series(&mut st, id, m, v);
        }
    }
    // the samples are no stand-in: pending until Nsight's values per instance are stored
    let r = st.atomics_analysis(id, MemoryScope::Pass { pass_key: 5, frames: None, window: None }).unwrap();
    assert!(r.scope.pending > 0 && !r.scope.pending_lanes.is_empty() && !r.has_traffic, "{r:?}");
    store_exact(&mut st, id, &inputs, &[(0.0, 1000.0)]);
    let r = st.atomics_analysis(id, MemoryScope::Pass { pass_key: 5, frames: None, window: None }).unwrap();
    assert_eq!(r.scope.pending, 0);
    assert!(r.has_traffic);
    assert_eq!(r.scope.instances, 2);
    assert_eq!(r.traffic.len(), 1, "zero rule: surface / shared at 0 are not listed: {:?}", r.traffic);
    assert_eq!(r.traffic[0].id, "global");
    assert!((r.traffic[0].bytes - 16.0 * 200.0).abs() < 1.0, "16 samples × 200 B: {}", r.traffic[0].bytes);
    assert!(r.shared.is_none(), "no shared atomics: no shared block");
    assert_eq!(r.l2.len(), 1);
    assert!((r.l2[0].busy_pct.unwrap() - 90.0).abs() < 0.01 && r.l2[0].verdict == "saturated", "{:?}", r.l2[0]);
    assert_eq!(r.vidl2_hit_pct.map(|x| x.round()), Some(75.0));
    assert_eq!(r.stalls.iter().map(|s| s.label.as_str()).collect::<Vec<_>>(), vec!["LG Throttle"], "zero rule on stalls");
    assert_eq!(r.verdict_kind, "l2_saturated", "{}", r.verdict);
    // pass 6: nothing (zero rule, hidden section)
    let r = st.atomics_analysis(id, MemoryScope::Pass { pass_key: 6, frames: None, window: None }).unwrap();
    assert!(!r.has_traffic && r.verdict_kind == "none" && r.stalls.is_empty(), "{r:?}");
    // frame range: frame 1 only has the [900,1000) instance
    let r = st.atomics_analysis(id, MemoryScope::Pass { pass_key: 5, frames: Some((1, 1)), window: None }).unwrap();
    assert_eq!(r.scope.instances, 1);
    assert!((r.traffic[0].bytes - 10.0 * 200.0).abs() < 1.0);
    // a time range: the same traffic, the unit busy only part of the time
    let r = st.atomics_analysis(id, MemoryScope::Range { t0: 0.0, t1: 1000.0 * US }).unwrap();
    assert!((r.traffic[0].bytes - 16.0 * 200.0).abs() < 1.0);
    assert!((r.l2[0].busy_pct.unwrap() - 14.4).abs() < 0.01, "{:?}", r.l2[0]);
    assert!(st.atomics_analysis(id, MemoryScope::Range { t0: 5.0, t1: 5.0 }).is_err(), "empty range");
    // which passes use atomics
    let p = st.atomic_passes(id, None).unwrap();
    assert_eq!(p.iter().map(|x| x.0).collect::<Vec<_>>(), vec![5]);
    assert!((p[0].1[0].unwrap().max - 2000.0).abs() < 0.01, "bytes per frame (frame 1: 10 samples × 200 B)");
}
