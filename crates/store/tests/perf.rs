//! Performance budgets from docs/CONTRACT.md. Run with
//! `cargo test -p store --release -- --ignored --nocapture`.

use std::time::{Duration, Instant};

use model::*;
use store::Store;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn meta(name: &str, frames: u32, actions: u32, dur: f64) -> TraceMeta {
    TraceMeta {
        id: 0,
        path: format!("C:/t/{name}.ngfx-gputrace"),
        name: name.into(),
        imported_at_ms: 0,
        app_name: None,
        gpu_name: None,
        gpu_clocks: Some("Locked to Base".into()),
        metric_set: None,
        sample_interval_ns: Some(6086.0),
        warp_sampling_interval: None,
        pm_bandwidth_mb: Some(16000),
        duration_ns: dur,
        frame_count: frames,
        action_count: actions,
        metric_coverage_end_ns: None,
        frame_source: "period".into(),
        warnings: vec![],
        analysis: AnalysisState::default(),
        screenshot_count: None,
        collect_screenshot: None,
    }
}

/// Run `f` once cold, then `n` times; return (cold, median of warm runs).
fn time<T>(n: usize, mut f: impl FnMut() -> T) -> (Duration, Duration, T) {
    let t = Instant::now();
    let mut out = f();
    let cold = t.elapsed();
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        let t = Instant::now();
        out = f();
        v.push(t.elapsed());
    }
    v.sort();
    (cold, v[n / 2], out)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

#[test]
#[ignore]
fn contract_budgets() {
    let mut st = Store::open_in_memory().unwrap();
    let mut rng = Lcg(42);

    // --- 500 frames × 34 passes, 7 metrics with exact values, 100k samples ----------------------
    const FRAMES: u32 = 500;
    const PASSES: u32 = 34;
    let frame_ns = 16_600_000.0;
    let id = st.create_trace(&meta("frames", FRAMES, FRAMES * PASSES, FRAMES as f64 * frame_ns)).unwrap();
    let passes: Vec<PassKey> = (0..PASSES)
        .map(|p| PassKey { key: p, label: format!("#{p} vkCmdDispatch"), queue_row: 0, order_ns: p as f64 * 400_000.0 })
        .collect();
    let frames: Vec<Frame> = (0..FRAMES)
        .map(|f| Frame { index: f, start_ns: f as f64 * frame_ns, end_ns: (f + 1) as f64 * frame_ns })
        .collect();
    let mut actions = Vec::new();
    for f in 0..FRAMES {
        for p in 0..PASSES {
            let s = f as f64 * frame_ns + p as f64 * 400_000.0 + rng.next() * 1000.0;
            let i = actions.len() as u32;
            actions.push(Action {
                id: i,
                queue_row: 0,
                queue_range_index: i,
                frame: Some(f),
                name: format!("vkCmdDispatch ({i})"),
                base_name: "vkCmdDispatch".into(),
                start_ns: s,
                end_ns: s + 300_000.0 + rng.next() * 20_000.0,
                pass_key: p,
                marker: None,
                pipeline: None,
                label: "vkCmdDispatch".into(),
            });
        }
    }
    let keys: Vec<MetricKey> = (0..7).map(|m| MetricKey { metric_index: m, sub_index: 0 }).collect();
    let t = Instant::now();
    st.insert_frames(id, &frames).unwrap();
    st.insert_passes(id, &passes).unwrap();
    st.insert_actions(id, &actions).unwrap();
    let t_actions = t.elapsed();
    let t = Instant::now();
    for k in &keys {
        let vals: Vec<(u32, Option<f64>)> = actions.iter().map(|a| (a.id, Some(rng.next() * 100.0))).collect();
        st.insert_action_values(id, *k, &vals, true).unwrap();
    }
    let t_values = t.elapsed();
    let total = FRAMES as f64 * frame_ns;
    let n_samples = 100_000;
    let sw = total / n_samples as f64;
    let samples: Vec<(f64, f64, f64)> =
        (0..n_samples).map(|i| (i as f64 * sw, (i + 1) as f64 * sw, rng.next() * 100.0)).collect();
    let skey = MetricKey { metric_index: 100, sub_index: 0 };
    let t = Instant::now();
    st.insert_samples(id, skey, &samples).unwrap();
    let t_samples = t.elapsed();
    let t = Instant::now();
    st.derive_action_values(id, skey).unwrap();
    let t_derive = t.elapsed();

    // same shape, but pairs of actions share a pass key in every frame (17 passes × 2 actions)
    let id_pairs = st.create_trace(&meta("pairs", FRAMES, FRAMES * PASSES, total)).unwrap();
    let pair_passes: Vec<PassKey> = passes.iter().filter(|p| p.key % 2 == 0).map(|p| PassKey { key: p.key / 2, ..p.clone() }).collect();
    let pair_actions: Vec<Action> = actions.iter().map(|a| Action { pass_key: a.pass_key / 2, ..a.clone() }).collect();
    st.insert_passes(id_pairs, &pair_passes).unwrap();
    st.insert_actions(id_pairs, &pair_actions).unwrap();
    for k in &keys {
        let vals: Vec<(u32, Option<f64>)> = actions.iter().map(|a| (a.id, Some(rng.next() * 100.0))).collect();
        st.insert_action_values(id_pairs, *k, &vals, true).unwrap();
    }

    // --- 100k-action trace ------------------------------------------------------------------------
    const BIG: u32 = 100_000;
    let id_big = st.create_trace(&meta("big", 0, BIG, BIG as f64 * 1000.0)).unwrap();
    let markers: Vec<Marker> = (0..1000)
        .map(|m| Marker {
            id: m,
            queue_row: 0,
            parent: None,
            depth: m % 3,
            name: format!("marker {m}"),
            start_ns: m as f64 * 100_000.0,
            end_ns: (m + 1) as f64 * 100_000.0,
            frame: None,
        })
        .collect();
    let big: Vec<Action> = (0..BIG)
        .map(|i| Action {
            id: i,
            queue_row: i % 2,
            queue_range_index: i / 2,
            frame: if i % 7 == 0 { None } else { Some(i / 200) },
            name: format!("vkCmdDispatch ({i})"),
            base_name: "vkCmdDispatch".into(),
            start_ns: i as f64 * 1000.0,
            end_ns: i as f64 * 1000.0 + 800.0,
            pass_key: i % 200,
            marker: if i % 3 == 0 { None } else { Some(i / 100) },
            pipeline: Some(i / 4),
            // worst case for the name dictionary: every label unique
            label: format!("Pipeline {} · vkCmdDispatch ({i})", i / 4),
        })
        .collect();
    let t = Instant::now();
    st.insert_markers(id_big, &markers).unwrap();
    st.insert_actions(id_big, &big).unwrap();
    let t_big_insert = t.elapsed();

    // --- 100k queue ranges, 300k API events (on the big trace) ----------------------------------------
    const RANGES: u32 = 100_000;
    const EVENTS: u32 = 300_000;
    let kinds = [RangeKind::Submit, RangeKind::CommandBuffer, RangeKind::Pipeline, RangeKind::Barrier, RangeKind::Sync];
    let ranges: Vec<QueueRange> = (0..RANGES)
        .map(|i| {
            // ids in (kind, row, index) order: 5 kinds × 20k
            let kind = kinds[(i / (RANGES / 5)) as usize];
            let k = i % (RANGES / 5);
            let (name, debug_name) = match kind {
                RangeKind::Pipeline if k % 3 == 0 => (format!("0x{k:016x} | VkPipeline"), None),
                RangeKind::Pipeline => (format!("Pass{} | VkPipeline", k % 40), Some(format!("Pass{}", k % 40))),
                RangeKind::Submit => (format!("vkQueueSubmit ({k})"), None),
                RangeKind::CommandBuffer => (format!("VkCommandBuffer ({k})"), None),
                RangeKind::Barrier => (format!("vkCmdPipelineBarrier2 ({k})"), None),
                RangeKind::Sync => (format!("Signal: VkSemaphore=1 Value={k}"), None),
            };
            let s = k as f64 * 5000.0;
            QueueRange { id: i, kind, queue_row: k % 2, index: k / 2, name, debug_name, start_ns: s, end_ns: s + 4000.0, frame: Some(k / 200) }
        })
        .collect();
    let events: Vec<ApiEvent> = (0..EVENTS)
        .map(|i| {
            let (call_type, action, range) = match i % 6 {
                0 | 1 => ("action", Some(i / 3), None),
                2 => ("bind_pipeline", None, Some(2 * (RANGES / 5) + (i / 6) % (RANGES / 5))),
                3 => ("barrier", None, Some(3 * (RANGES / 5) + (i / 6) % (RANGES / 5))),
                4 => ("generic_rangeless", None, None),
                _ => ("submit", None, Some((i / 6) % (RANGES / 5))),
            };
            let timed = call_type != "generic_rangeless";
            ApiEvent {
                index: i,
                queue_row: Some(i % 2),
                frame: Some(i / 600),
                function_name: format!("vkCmd{call_type}"),
                call_type: call_type.into(),
                marker: if i % 4 == 0 { None } else { Some(i / 300) },
                action,
                range,
                start_ns: timed.then_some(i as f64 * 330.0),
                end_ns: timed.then_some(i as f64 * 330.0 + 200.0),
            }
        })
        .collect();
    let t = Instant::now();
    st.insert_ranges(id_big, &ranges).unwrap();
    let t_ranges_insert = t.elapsed();
    let t = Instant::now();
    for chunk in events.chunks(10_000) {
        st.insert_api_events(id_big, chunk).unwrap(); // paged, like ingest
    }
    let t_events_insert = t.elapsed();

    // --- budgets ------------------------------------------------------------------------------------
    let (c_pack, w_pack, packed) = time(9, || st.actions_packed(id_big).unwrap());
    assert_eq!(packed.len(), BIG as usize * ACTION_RECORD_BYTES);
    let (c_env, w_env, env) = time(9, || st.series_envelope(id, skey, 0.0, total, 2000).unwrap());
    assert_eq!(env.t.len(), 2000);
    let (c_env_z, w_env_z, _) = time(9, || st.series_envelope(id, skey, total * 0.5, total * 0.5 + 2.0e6, 2000).unwrap());
    let (c_stats, w_stats, stats) = time(9, || st.pass_stats(id, None, &keys).unwrap());
    assert_eq!(stats.len(), PASSES as usize);
    assert!(stats.iter().all(|p| p.duration_ns.n == FRAMES && p.metrics.iter().all(|(_, s)| s.map(|s| s.n) == Some(FRAMES))));
    let (c_stats_r, w_stats_r, _) = time(9, || st.pass_stats(id, Some((100, 299)), &keys).unwrap());
    let (c_stats_p, w_stats_p, stats_p) = time(9, || st.pass_stats(id_pairs, None, &keys).unwrap());
    assert_eq!(stats_p.len(), PASSES as usize / 2);
    let (c_pfv, w_pfv, _) = time(9, || st.pass_frame_values(id, 5, Some(keys[0]), None).unwrap());
    let (c_detail, w_detail, _) = time(5, || st.trace_detail(id_big).unwrap());
    let (c_actions, w_actions, _) = time(5, || st.actions(id_big).unwrap());
    let (c_rpack, w_rpack, rpacked) = time(9, || st.ranges_packed(id_big).unwrap());
    assert_eq!(rpacked.len(), RANGES as usize * RANGE_RECORD_BYTES);
    let (c_ev0, w_ev0, page) = time(9, || st.api_events(id_big, 0, 500).unwrap());
    assert_eq!((page.total, page.events.len()), (EVENTS, 500));
    assert_eq!(page.events[..10], events[..10]);
    let (c_evm, w_evm, page) = time(9, || st.api_events(id_big, EVENTS / 2, 500).unwrap());
    assert_eq!(page.events[0].index, EVENTS / 2);
    let (c_eve, w_eve, page) = time(9, || st.api_events(id_big, EVENTS - 500, 500).unwrap());
    assert_eq!(page.events.len(), 500);
    let (c_fa, w_fa, found) = time(9, || st.find_api_event(id_big, Some(66_668), None).unwrap());
    assert_eq!(found, Some(200_004));
    let (c_fr, w_fr, found) = time(9, || st.find_api_event(id_big, None, Some(3 * (RANGES / 5) + 1234)).unwrap());
    assert_eq!(found, Some(1234 * 6 + 3));
    // command buffers have no direct link: first timed event inside on the same queue
    let (c_fc, w_fc, found) = time(9, || st.find_api_event(id_big, None, Some(RANGES / 5 + 1001)).unwrap());
    assert!(found.is_some());

    println!("inserts: 17k actions {:.1} ms, 7×17k exact values {:.1} ms, 100k samples {:.1} ms, 100k actions+1k markers {:.1} ms",
        ms(t_actions), ms(t_values), ms(t_samples), ms(t_big_insert));
    println!("derive_action_values 17k actions × 100k samples: {:.1} ms", ms(t_derive));
    println!("inserts: 100k queue ranges {:.1} ms, 300k api events (30 pages) {:.1} ms", ms(t_ranges_insert), ms(t_events_insert));
    println!("operation                                   cold ms   warm median ms   budget");
    let rows = [
        ("actions_packed 100k", c_pack, w_pack, Some(30.0)),
        ("series_envelope 100k → 2000 (full)", c_env, w_env, Some(20.0)),
        ("series_envelope zoomed (2 ms → 2000)", c_env_z, w_env_z, Some(20.0)),
        ("pass_stats 500×34×7 (all frames)", c_stats, w_stats, Some(50.0)),
        ("pass_stats 200 frames × 34 × 7", c_stats_r, w_stats_r, Some(50.0)),
        ("pass_stats 500×17 pass pairs × 7", c_stats_p, w_stats_p, Some(50.0)),
        ("pass_frame_values 500 frames", c_pfv, w_pfv, None),
        ("trace_detail (100k act + ~60k range names)", c_detail, w_detail, None),
        ("actions() 100k", c_actions, w_actions, None),
        ("ranges_packed 100k", c_rpack, w_rpack, Some(30.0)),
        ("api_events 500 @ 0 (of 300k)", c_ev0, w_ev0, Some(10.0)),
        ("api_events 500 @ 150k", c_evm, w_evm, Some(10.0)),
        ("api_events 500 @ end", c_eve, w_eve, Some(10.0)),
        ("find_api_event by action", c_fa, w_fa, Some(5.0)),
        ("find_api_event by range", c_fr, w_fr, Some(5.0)),
        ("find_api_event by range (time fallback)", c_fc, w_fc, Some(5.0)),
    ];
    for (name, c, w, b) in rows {
        println!("{name:<44} {:>8.2} {:>16.2}   {}", ms(c), ms(w), b.map_or("-".to_string(), |b| format!("< {b} ms")));
    }
    for (name, _c, w, b) in rows {
        if let Some(b) = b {
            assert!(ms(w) < b, "{name}: {:.2} ms over budget {b} ms", ms(w));
        }
    }
}

fn stall_record(action_id: u32, shaders: u32, types: u32, rng: &mut Lcg) -> store::ActionStallRecord {
    store::ActionStallRecord {
        action_id,
        mixed: action_id % 5 == 0,
        shaders: (0..shaders)
            .map(|s| {
                let reasons: Vec<(u32, u32)> = (0..types).map(|t| ((t * 3 + action_id) % 17, 1 + (rng.next() * 500.0) as u32)).collect();
                store::ShaderSamples { shader_index: s, samples: reasons.iter().map(|r| r.1).sum(), reasons }
            })
            .collect(),
    }
}

fn resolved(n: u32) -> Vec<ResolvedMetric> {
    BREAKDOWN_METRICS
        .iter()
        .take(n as usize)
        .enumerate()
        .map(|(i, m)| ResolvedMetric {
            name: m.name.into(),
            group: m.group.into(),
            unit: "Throughput %".into(),
            key: MetricKey { metric_index: 1000 + i as u32, sub_index: 0 },
            full_id: format!("x{i}"),
        })
        .collect()
}

/// Feature 3 budgets (docs/FEATURE3_PASS_BREAKDOWN.md): `pass_breakdown` < 20 ms, `category_envelope`
/// < 15 ms at 2000 buckets × 19 lanes, stall bars / colours < 30 ms (100k actions, 1M stall rows).
#[test]
#[ignore]
fn feature3_budgets() {
    let mut st = Store::open_in_memory().unwrap();
    let mut rng = Lcg(7);
    let types: Vec<StallType> = (0..17)
        .map(|i| StallType { index: i, name: format!("type {i}"), short_name: format!("T{i}"), color: [0.5, 0.5, 0.5, 1.0] })
        .collect();
    let shaders: Vec<ShaderInfo> = (0..50)
        .map(|i| ShaderInfo { index: i, name: "main".into(), stage: "compute".into(), file: format!("s{i}.comp"), pipelines: vec![i], display_name: String::new() })
        .collect();

    // --- 500 frames × 34 passes, all 63 breakdown metrics + the clock per action, 2 shaders × 10 stall types
    const FRAMES: u32 = 500;
    const PASSES: u32 = 34;
    let frame_ns = 2_500_000.0;
    let id = st.create_trace(&meta("frames", FRAMES, FRAMES * PASSES, FRAMES as f64 * frame_ns)).unwrap();
    let passes: Vec<PassKey> = (0..PASSES).map(|p| PassKey { key: p, label: format!("#{p}"), queue_row: 0, order_ns: p as f64 }).collect();
    st.insert_passes(id, &passes).unwrap();
    let frames: Vec<Frame> =
        (0..FRAMES).map(|f| Frame { index: f, start_ns: f as f64 * frame_ns, end_ns: (f + 1) as f64 * frame_ns }).collect();
    st.insert_frames(id, &frames).unwrap();
    let actions: Vec<Action> = (0..FRAMES * PASSES)
        .map(|i| {
            let s = (i / PASSES) as f64 * frame_ns + (i % PASSES) as f64 * 70_000.0;
            Action {
                id: i,
                queue_row: 0,
                queue_range_index: i,
                frame: Some(i / PASSES),
                name: format!("vkCmdDispatch ({i})"),
                base_name: "vkCmdDispatch".into(),
                start_ns: s,
                end_ns: s + 50_000.0,
                pass_key: i % PASSES,
                marker: None,
                pipeline: None,
                label: "vkCmdDispatch".into(),
            }
        })
        .collect();
    st.insert_actions(id, &actions).unwrap();
    let res = resolved(BREAKDOWN_METRICS.len() as u32); // 63 + the clock
    st.set_breakdown_metrics(id, &res).unwrap();
    st.set_stall_types(id, &types).unwrap();
    st.set_shaders(id, &shaders).unwrap();
    let whole = AnalysisState { state: AnalysisStatus::Done, frames: FRAMES, window_start_ns: Some(0.0), window_end_ns: Some(FRAMES as f64 * frame_ns), ..Default::default() };
    st.set_analysis_state(id, &whole).unwrap();
    let t = Instant::now();
    for m in &res {
        let k = if m.group == CLOCK_GROUP { 2000.0 } else { 100.0 }; // clock in MHz
        let vals: Vec<(u32, Option<f64>)> = actions.iter().map(|a| (a.id, Some(rng.next() * k))).collect();
        st.insert_action_values(id, m.key, &vals, true).unwrap();
    }
    let t_vals = t.elapsed();
    let t = Instant::now();
    let recs: Vec<_> = actions.iter().map(|a| stall_record(a.id, 2, 10, &mut rng)).collect();
    for c in recs.chunks(64) {
        st.insert_action_stalls(id, c).unwrap(); // the analyze job's batch size
    }
    let t_stalls_small = t.elapsed();

    // --- 100k actions, 1M stall rows (50k analysed actions × 2 shaders × 10 types) --------------------
    const BIG: u32 = 100_000;
    let big_dur = BIG as f64 * 1000.0;
    let id_big = st.create_trace(&meta("big", 0, BIG, big_dur)).unwrap();
    let big: Vec<Action> = (0..BIG)
        .map(|i| Action {
            id: i,
            queue_row: 0,
            queue_range_index: i,
            frame: None,
            name: format!("vkCmdDispatch ({i})"),
            base_name: "vkCmdDispatch".into(),
            start_ns: i as f64 * 1000.0,
            end_ns: i as f64 * 1000.0 + 800.0,
            pass_key: i % 200,
            marker: None,
            pipeline: None,
            label: "vkCmdDispatch".into(),
        })
        .collect();
    st.insert_actions(id_big, &big).unwrap();
    st.set_breakdown_metrics(id_big, &res).unwrap();
    st.set_stall_types(id_big, &types).unwrap();
    st.set_shaders(id_big, &shaders).unwrap();
    let t = Instant::now();
    let recs: Vec<_> = (0..BIG).step_by(2).map(|a| stall_record(a, 2, 10, &mut rng)).collect();
    for c in recs.chunks(10_000) {
        st.insert_action_stalls(id_big, c).unwrap();
    }
    let t_stalls = t.elapsed();
    let rows: i64 = st.connection().query_row("SELECT count(*) FROM action_stalls WHERE trace_id = ?", [id_big], |r| r.get(0)).unwrap();
    assert_eq!(rows, 1_000_000);
    // "stalls" category (19 lanes): values on a 10k-action analysis window, series of 20k samples per lane
    let stall_lanes: Vec<&ResolvedMetric> = res.iter().filter(|m| m.group == "stalls").collect();
    assert_eq!(stall_lanes.len(), 19);
    let window = 10_000u32;
    let t = Instant::now();
    for m in &stall_lanes {
        let vals: Vec<(u32, Option<f64>)> = (0..window).map(|a| (a, Some(rng.next() * 10.0))).collect();
        st.insert_action_values(id_big, m.key, &vals, true).unwrap();
        let sw = window as f64 * 1000.0 / 20_000.0;
        let samples: Vec<(f64, f64, f64)> = (0..20_000).map(|i| (i as f64 * sw, (i + 1) as f64 * sw, rng.next() * 10.0)).collect();
        st.insert_samples(id_big, m.key, &samples).unwrap();
    }
    let clock = res.iter().find(|m| m.group == CLOCK_GROUP).unwrap();
    let vals: Vec<(u32, Option<f64>)> = (0..window).map(|a| (a, Some(2000.0 + rng.next() * 100.0))).collect();
    st.insert_action_values(id_big, clock.key, &vals, true).unwrap();
    let t_lanes = t.elapsed();
    // worst case: per-action values of 19 lanes on all 100k actions (a whole-trace analysis), own trace
    let id_all = st.create_trace(&meta("all", 0, BIG, big_dur)).unwrap();
    st.insert_actions(id_all, &big).unwrap();
    st.set_breakdown_metrics(id_all, &res).unwrap();
    for m in stall_lanes.iter().copied().chain([clock]) {
        let vals: Vec<(u32, Option<f64>)> = big.iter().map(|a| (a.id, Some(rng.next() * 10.0))).collect();
        st.insert_action_values(id_all, m.key, &vals, true).unwrap();
    }

    // --- budgets ---------------------------------------------------------------------------------------
    let wend = window as f64 * 1000.0;
    let (c_pb, w_pb, pb) = time(9, || st.pass_breakdown(id, 5, None).unwrap());
    assert_eq!(pb.metrics.len(), model::BREAKDOWN_METRICS.len() - 1, "every metric but the clock");
    assert!(pb.stall_scale.has_cycles() && pb.elapsed_cycles.is_some_and(|s| s.n == FRAMES), "stall cycles path");
    assert!(pb.metrics.iter().all(|m| m.stats.is_some_and(|s| s.n == FRAMES)));
    assert_eq!((pb.frames_analysed, pb.stalls.len()), (FRAMES, 2));
    let (c_pbr, w_pbr, _) = time(9, || st.pass_breakdown(id, 5, Some((100, 199))).unwrap());
    let (c_ss, w_ss, _) = time(9, || st.stall_scale(id).unwrap());
    let (c_as, w_as, a) = time(9, || st.action_stalls(id_big, 5000).unwrap());
    assert!(a.analysed);
    let (c_bars, w_bars, bars) = time(9, || st.action_stall_bars_packed(id_big).unwrap());
    assert_eq!(bars.len(), STALL_BARS_HEADER_BYTES + 50_000 * stall_bar_record_bytes(17));
    let (c_col, w_col, colors) = time(9, || st.stall_colors_packed(id_big).unwrap());
    assert_eq!(colors.len(), BIG as usize);
    let (c_ea, w_ea, env) = time(9, || st.category_envelope(id_big, "stalls", 0.0, wend, 2000, EnvelopeSource::Action).unwrap());
    assert_eq!(env.len(), CATEGORY_ENVELOPE_HEADER_BYTES + 2000 * 19 * 12);
    let (c_eaf, w_eaf, _) = time(9, || st.category_envelope(id_big, "stalls", 0.0, big_dur, 2000, EnvelopeSource::Action).unwrap());
    let (c_es, w_es, _) = time(9, || st.category_envelope(id_big, "stalls", 0.0, wend, 2000, EnvelopeSource::Samples).unwrap());
    let (c_ess, w_ess, _) = time(9, || st.category_envelope(id_big, "stallSamples", 0.0, big_dur, 2000, EnvelopeSource::Action).unwrap());
    let (c_ew, w_ew, _) = time(5, || st.category_envelope(id_all, "stalls", 0.0, big_dur, 2000, EnvelopeSource::Action).unwrap());

    println!(
        "feature 3 inserts: 64 × 17k values {:.0} ms, 17k analysed actions in 64-action batches (340k stall rows) {:.0} ms, \
         50k analysed actions (1M stall rows) {:.0} ms, 19 lanes × (10k values + 20k samples) {:.0} ms",
        ms(t_vals),
        ms(t_stalls_small),
        ms(t_stalls),
        ms(t_lanes)
    );
    println!("operation                                          cold ms   warm median ms   budget");
    let rows = [
        ("pass_breakdown 500 frames × 63 metrics + stalls", c_pb, w_pb, Some(20.0)),
        ("pass_breakdown 100 frames", c_pbr, w_pbr, Some(20.0)),
        ("stall_scale (in category stalls)", c_ss, w_ss, None),
        ("action_stalls (1M rows)", c_as, w_as, None),
        ("action_stall_bars 50k analysed / 1M rows", c_bars, w_bars, Some(30.0)),
        ("stall_colors 100k actions / 1M rows", c_col, w_col, Some(30.0)),
        ("category stalls, action, window 10k → 2000", c_ea, w_ea, Some(15.0)),
        ("category stalls, action, whole trace → 2000", c_eaf, w_eaf, Some(15.0)),
        ("category stalls, samples 19×20k → 2000", c_es, w_es, Some(15.0)),
        ("category stallSamples, 50k actions → 2000", c_ess, w_ess, None),
        ("category stalls, action, 19 × 100k values", c_ew, w_ew, None),
    ];
    for (name, c, w, b) in rows {
        println!("{name:<50} {:>8.2} {:>16.2}   {}", ms(c), ms(w), b.map_or("-".to_string(), |b| format!("< {b} ms")));
    }
    for (name, _c, w, b) in rows {
        if let Some(b) = b {
            assert!(ms(w) < b, "{name}: {:.2} ms over budget {b} ms", ms(w));
        }
    }
}

/// "Shaders in flight" envelope (`get_category_lanes("shaders")`, < 15 ms like the other categories): 34
/// shaders over 100 frames of 2.5 ms at 6086 ns samples, each resident in one 250 µs slice per frame (the
/// analysis stores non-zero samples only: ≈ 41 per shader per frame, 140k rows), at 2000 buckets.
#[test]
#[ignore]
fn shader_occupancy_budget() {
    let mut st = Store::open_in_memory().unwrap();
    const FRAMES: u32 = 100;
    const SHADERS: u32 = 34;
    let frame_ns = 2_500_000.0;
    let dur = FRAMES as f64 * frame_ns;
    let id = st.create_trace(&meta("occ", FRAMES, 0, dur)).unwrap();
    let sample = 6086.0;
    let n = (dur / sample) as u64;
    let t = Instant::now();
    let mut rows_total = 0usize;
    for s in 0..SHADERS {
        // resident in [s × 70 µs, s × 70 µs + 250 µs) of every frame, 10–90 %
        let rows: Vec<(f64, f64, f64)> = (0..n)
            .filter_map(|i| {
                let t0 = i as f64 * sample;
                let x = t0 % frame_ns - s as f64 * 70_000.0;
                (0.0..250_000.0).contains(&x).then(|| (t0, t0 + sample, 10.0 + (i % 9) as f64 * 10.0))
            })
            .collect();
        rows_total += rows.len();
        let rec = store::ShaderOccupancyRecord {
            shader_index: s,
            device_index: 0,
            key: MetricKey { metric_index: 300 + s, sub_index: 1 },
            name: format!("shader{s}_0xabc"),
            full_id: String::new(),
            max_warps: 48.0,
            next_offset: n,
            checked_end_ns: dur,
            nonzero: rows.len() as u64,
            peak_pct: 90.0,
        };
        st.set_shader_occupancy(id, &rec, &rows).unwrap();
    }
    let t_ins = t.elapsed();
    let (c_all, w_all, env) = time(9, || st.category_envelope(id, SHADERS_CATEGORY, 0.0, dur, 2000, EnvelopeSource::Samples).unwrap());
    assert_eq!(u32::from_le_bytes(env[0..4].try_into().unwrap()), SHADERS);
    let w4 = 4.0 * frame_ns;
    let (c_4, w_4, _) = time(9, || st.category_envelope(id, SHADERS_CATEGORY, 0.0, w4, 2000, EnvelopeSource::Samples).unwrap());
    let (c_1, w_1, env1) = time(9, || st.category_envelope(id, SHADERS_CATEGORY, 1_000_000.0, 1_300_000.0, 2000, EnvelopeSource::Samples).unwrap());
    let lanes1 = u32::from_le_bytes(env1[0..4].try_into().unwrap());
    let (c_f, w_f, fl) = time(9, || st.shaders_in_flight(id, 0.0, w4).unwrap());
    assert_eq!(fl.shaders.len(), SHADERS as usize);
    println!("shader occupancy: {rows_total} non-zero samples of {SHADERS} shaders inserted in {:.0} ms", ms(t_ins));
    println!("operation                                          cold ms   warm median ms   budget");
    let rows = [
        ("category shaders, 100 frames → 2000", c_all, w_all, Some(15.0)),
        ("category shaders, 4 frames → 2000", c_4, w_4, Some(15.0)),
        ("category shaders, 300 µs → 2000", c_1, w_1, Some(15.0)),
        ("shaders_in_flight 4 frames", c_f, w_f, Some(20.0)),
    ];
    for (name, c, w, b) in rows {
        println!("{name:<50} {:>8.2} {:>16.2}   {}", ms(c), ms(w), b.map_or("-".to_string(), |b| format!("< {b} ms")));
    }
    println!("(300 µs window: {lanes1} lanes sent)");
    for (name, _c, w, b) in rows {
        if let Some(b) = b {
            assert!(ms(w) < b, "{name}: {:.2} ms over budget {b} ms", ms(w));
        }
    }
}
