//! All-metrics store (schema v9, roadmap item 4): series pages and coverage, derived sub-metrics, lane
//! envelopes with the "stored" trailer, per-pass stats, reuse of the old `samples` and resumable load state.

use model::*;
use store::{MetricSubRow, SeriesRecord, Store};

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
        sample_interval_ns: Some(10.0),
        warp_sampling_interval: None,
        pm_bandwidth_mb: None,
        duration_ns: 1000.0,
        frame_count: 2,
        action_count: 4,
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
        start_ns: s,
        end_ns: e,
        pass_key,
        marker: None,
        pipeline: None,
    }
}

fn sub(m: u32, s: u32, metric: &str, name: &str, full_id: &str, d: Option<Derivation>) -> MetricSubRow {
    MetricSubRow {
        metric_index: m,
        sub_index: s,
        metric_name: metric.into(),
        description: String::new(),
        name: name.into(),
        full_id: full_id.into(),
        multiplier: None,
        max_value: None,
        derivation: d,
        check_error: None,
    }
}

const VRAM: u32 = 7;
const VCLK: u32 = 322;
const HIT: u32 = 91;
const IDLE: u32 = 1;

/// 100 samples of 10 ns over [0, 1000); 2 frames of 500 ns; pass 5 = [100, 200) in frame 0 and [600, 700) in frame 1.
fn setup() -> (Store, TraceId) {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta()).unwrap();
    st.insert_frames(id, &[Frame { index: 0, start_ns: 0.0, end_ns: 500.0 }, Frame { index: 1, start_ns: 500.0, end_ns: 1000.0 }])
        .unwrap();
    st.insert_queues(id, &[Queue { device_index: 0, queue_index: 0, row: 0, kind: "graphics".into(), name: "q".into() }]).unwrap();
    st.insert_actions(
        id,
        &[action(0, 100.0, 200.0, 0, 5), action(1, 300.0, 320.0, 0, 6), action(2, 600.0, 700.0, 1, 5), action(3, 800.0, 820.0, 1, 6)],
    )
    .unwrap();
    st.insert_passes(
        id,
        &[
            PassKey { key: 5, label: "#0 vkCmdDispatch".into(), queue_row: 0, order_ns: 100.0 },
            PassKey { key: 6, label: "#1 vkCmdDispatch".into(), queue_row: 0, order_ns: 300.0 },
        ],
    )
    .unwrap();
    st.mark_trace_complete(id).unwrap();
    let timings: Vec<(f64, f64)> = (0..100).map(|i| (i as f64 * 10.0, (i + 1) as f64 * 10.0)).collect();
    st.set_metric_timings(id, &timings).unwrap();
    let cyc = |q: i8, p: i8, f: f64| Some(Derivation { factor: f, cycles_exp: q, dur_exp: p, domain: Some(ClockDomain::Dram) });
    let dur = |p: i8, f: f64| Some(Derivation { factor: f, cycles_exp: 0, dur_exp: p, domain: None });
    st.set_metric_subs(
        id,
        &[
            sub(IDLE, 0, "2D Engine Activity", "Throughput %", "fe__cycles_active_queue_sync_subchannel_2d.avg.pct_of_peak_sustained_elapsed", Some(Derivation::IDENTITY)),
            sub(VRAM, 0, "VRAM Total Bandwidth", "Throughput %", "dram__sectors.avg.pct_of_peak_sustained_elapsed", Some(Derivation::IDENTITY)),
            sub(VRAM, 1, "VRAM Total Bandwidth", "Bytes", "dram__sectors.sum", cyc(1, 0, 2.0)),
            sub(VRAM, 2, "VRAM Total Bandwidth", "GB/s", "dram__sectors.sum.per_second", cyc(1, -1, 2.0)),
            sub(HIT, 0, "VidL2 Sector Hit-Rate", "Ratio %", "lts__average_t_sector_hit_rate_realtime.pct", Some(Derivation::IDENTITY)),
            sub(VCLK, 0, "VRAM Frequency", "MHz", "dram__cycles_elapsed.avg.per_second", Some(Derivation::IDENTITY)),
            sub(VCLK, 1, "VRAM Frequency", "Cycles", "dram__cycles_elapsed.avg", dur(1, 1e-3)),
        ],
    )
    .unwrap();
    (st, id)
}

/// The envelope part of a get_metric_lanes buffer: (lanes, buckets, t0, w, floats) and the stored spans.
fn decode(b: &[u8]) -> (u32, u32, f64, f64, Vec<f32>, Vec<(f64, f64)>) {
    let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    let f64_at = |o: usize| f64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    let (l, n) = (u32_at(0), u32_at(4));
    let h = CATEGORY_ENVELOPE_HEADER_BYTES;
    let vals: Vec<f32> = (0..(l * n * 3) as usize).map(|i| f32::from_le_bytes(b[h + i * 4..h + i * 4 + 4].try_into().unwrap())).collect();
    let o = h + vals.len() * 4;
    let k = u32_at(o) as usize;
    let spans = (0..k).map(|i| (f64_at(o + 4 + i * 16), f64_at(o + 12 + i * 16))).collect();
    (l, n, f64_at(8), f64_at(16), vals, spans)
}

fn page(st: &mut Store, id: TraceId, rec: &mut SeriesRecord, a: u32, b: u32, v: impl Fn(u32) -> Option<f32>) {
    let rows: Vec<(u32, Option<f32>)> = (a..b).filter(|i| !rec.coverage.contains(*i)).map(|i| (i, v(i))).collect();
    rec.coverage.insert(a, b);
    rec.state = if rec.coverage.covers(0, 100) { SeriesState::Done } else { SeriesState::Partial };
    st.store_metric_page(id, rec, &rows).unwrap();
}

#[test]
fn lanes_derive_sub_metrics_and_report_what_is_stored() {
    let (mut st, id) = setup();
    // VRAM clock: 1000 MHz everywhere → 10 cycles per 10 ns sample
    let mut clk = SeriesRecord::new(VCLK);
    page(&mut st, id, &mut clk, 0, 100, |_| Some(1000.0));
    // VRAM %: 10 % in [0, 50) first, then the window [70, 80) on demand, overlapping a re-sent sample
    let mut vram = SeriesRecord::new(VRAM);
    page(&mut st, id, &mut vram, 0, 50, |_| Some(10.0));
    page(&mut st, id, &mut vram, 45, 80, |i| if i >= 70 { Some(10.0) } else { None });
    assert_eq!(vram.coverage.0, vec![(0, 80)]);
    let stored = st.metric_series(id).unwrap();
    let v = stored.iter().find(|r| r.metric_index == VRAM).unwrap();
    assert_eq!((v.state, v.coverage.0.clone()), (SeriesState::Partial, vec![(0, 80)]));
    // no duplicate rows: 80 samples, the 25 re-sent ones skipped
    let n: i64 = st.connection().query_row("SELECT count(*) FROM metric_values WHERE metric_index = 7", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 80);
    // known-zero series
    let mut idle = SeriesRecord::new(IDLE);
    idle.state = SeriesState::Zero;
    st.set_metric_series(id, &idle).unwrap();

    let lanes = [
        LaneSpec { metric_index: VRAM, sub_index: 0, scale: LaneScale::None },
        LaneSpec { metric_index: VRAM, sub_index: 1, scale: LaneScale::None },
        LaneSpec { metric_index: VRAM, sub_index: 2, scale: LaneScale::None },
        LaneSpec { metric_index: IDLE, sub_index: 0, scale: LaneScale::None },
    ];
    let b = st.metric_lanes(id, &lanes, 0.0, 1000.0, 10).unwrap();
    let (l, n, t0, w, vals, spans) = decode(&b);
    assert_eq!((l, n, t0, w), (4, 10, 0.0, 100.0));
    let mean = |bucket: usize, lane: usize| vals[(bucket * 4 + lane) * 3 + 1];
    assert_eq!(mean(0, 0), 10.0);
    assert_eq!(mean(0, 1), 200.0, "bytes = 10 % × 2 × 10 cycles");
    assert_eq!(mean(0, 2), 20.0, "GB/s = bytes / 10 ns");
    assert_eq!(mean(0, 3), 0.0, "known zero");
    assert!(mean(9, 0).is_nan(), "not stored is NaN, never 0");
    assert_eq!(spans, vec![(0.0, 800.0)], "every lane stored in [0, 800)");
    // catalog: units, groups and loaded fraction
    let cat = st.metric_catalog(id).unwrap();
    let vm = cat.iter().find(|m| m.metric_index == VRAM).unwrap();
    assert_eq!((vm.group.as_str(), vm.view.as_str(), vm.state), ("mem_vram", "memory", SeriesState::Partial));
    assert!((vm.loaded - 0.8).abs() < 1e-9);
    assert_eq!(vm.subs.iter().map(|s| s.unit.as_str()).collect::<Vec<_>>(), vec!["% of peak", "bytes", "GB/s"]);
    assert_eq!(cat.iter().find(|m| m.metric_index == IDLE).unwrap().loaded, 1.0);
    assert!(cat.iter().find(|m| m.metric_index == HIT).unwrap().zero_is_no_data);
    let status = st.metric_load_status(id).unwrap();
    assert_eq!((status.series_done, status.grid_samples, status.state.as_str()), (2, 100, "none"));
    // range stats: total bytes over [0, 100) = 10 samples × 200
    let r = st.metric_range_stats(id, &lanes[1..2], 0.0, 100.0).unwrap();
    assert_eq!(r[0].total, Some(2000.0));
    assert_eq!(r[0].covered_ns, 100.0);
    let r = st.metric_range_stats(id, &lanes[..1], 750.0, 850.0).unwrap();
    assert_eq!(r[0].covered_ns, 50.0, "half of the range is stored");
}

#[test]
fn pass_stats_are_nsight_values() {
    let (mut st, id) = setup();
    let mut clk = SeriesRecord::new(VCLK);
    page(&mut st, id, &mut clk, 0, 100, |_| Some(1000.0));
    let mut vram = SeriesRecord::new(VRAM);
    page(&mut st, id, &mut vram, 0, 80, |i| Some(if i < 50 { 10.0 } else { 30.0 }));
    let lanes = [
        LaneSpec { metric_index: VRAM, sub_index: 0, scale: LaneScale::None },
        LaneSpec { metric_index: VRAM, sub_index: 1, scale: LaneScale::None },
    ];
    // stored samples are no stand-in (docs/ALL_METRICS.md "Nsight-exact values"): every instance is pending
    let p = st.metric_pass_stats(id, None, &lanes, &[false, true]).unwrap();
    assert_eq!(p.iter().map(|x| x.pass_key).collect::<Vec<_>>(), vec![5, 6]);
    assert!(p.iter().all(|x| x.values.iter().all(Option::is_none)));
    assert_eq!((p[0].pending.clone(), p[0].instances.clone()), (vec![2, 2], vec![2, 2]));
    let f = st.metric_pass_frames(id, 5, None, lanes[0], false).unwrap();
    assert!(f.iter().all(|x| x.value.is_none() && x.pending));
    // Nsight's values per action (each sub-metric its own counter); action 3 has none
    let k0 = MetricKey { metric_index: VRAM, sub_index: 0 };
    let k1 = MetricKey { metric_index: VRAM, sub_index: 1 };
    st.insert_action_values(id, k0, &[(0, Some(10.0)), (1, Some(12.0)), (2, Some(30.0)), (3, None)], true).unwrap();
    st.insert_action_values(id, k1, &[(0, Some(2000.0)), (1, Some(400.0)), (2, Some(6000.0)), (3, None)], true).unwrap();
    let p = st.metric_pass_stats(id, None, &lanes, &[false, true]).unwrap();
    assert_eq!(p[0].pending, vec![0, 0]);
    let s = p[0].values[0].unwrap();
    assert_eq!((s.n, s.min, s.max), (2, 10.0, 30.0));
    let s = p[0].values[1].unwrap();
    assert_eq!((s.min, s.max), (2000.0, 6000.0));
    assert_eq!(p[1].values[0].unwrap().n, 1, "Nsight has no value on action 3");
    // frame range
    let p = st.metric_pass_stats(id, Some((1, 1)), &lanes, &[false, true]).unwrap();
    assert_eq!(p[0].values[0].unwrap().median, 30.0);
    assert!(p[1].values[0].is_none() && p[1].pending[0] == 0);
    // per frame (the panel's sparkline): the same values, one per frame
    let f = st.metric_pass_frames(id, 5, None, lanes[0], false).unwrap();
    assert_eq!(f.iter().map(|x| (x.frame, x.value)).collect::<Vec<_>>(), vec![(0, Some(10.0)), (1, Some(30.0))]);
    assert!(f.iter().all(|x| x.duration_ns > 0.0 && !x.pending));
    let f = st.metric_pass_frames(id, 5, Some((1, 1)), lanes[1], true).unwrap();
    assert_eq!(f.iter().map(|x| (x.frame, x.value)).collect::<Vec<_>>(), vec![(1, Some(6000.0))]);
    let f = st.metric_pass_frames(id, 6, None, lanes[0], false).unwrap();
    assert_eq!(f.iter().filter(|x| x.value.is_none()).count(), 1, "Nsight's no-value stays no value");
}

#[test]
fn stall_scale_from_the_loaded_clock_without_analysis() {
    let (mut st, id) = setup();
    assert_eq!(st.metric_stall_scale(id).unwrap().rate_unit, "warps", "not analysed, no clock stored");
    const GPC: u32 = 319;
    const LGSB: u32 = 168;
    let mut subs: Vec<MetricSubRow> = st.metric_subs(id).unwrap();
    subs.push(sub(GPC, 0, "GPC Frequency", "MHz", "gpc__cycles_elapsed.avg.per_second", Some(Derivation::IDENTITY)));
    subs.push(sub(LGSB, 0, "Stalled on Long Scoreboard", "Avg Warps", "GPUTrace.PCSampler.tpc__warps_issue_stalled_long_scoreboard_pipe_l1tex.avg.per_cycle_elapsed", Some(Derivation::IDENTITY)));
    st.set_metric_subs(id, &subs).unwrap();
    let spec = [LaneSpec { metric_index: LGSB, sub_index: 0, scale: LaneScale::Stall }];
    let mut lgsb = SeriesRecord::new(LGSB);
    page(&mut st, id, &mut lgsb, 0, 100, |_| Some(2.0));
    let (_, _, _, _, warps, _) = decode(&st.metric_lanes(id, &spec, 0.0, 1000.0, 1).unwrap());
    assert_eq!(warps[1], 2.0, "no clock: stall lanes stay in warps");
    // the clock loads (a zero sample is ignored): the median clock × the GPU's 170 SMs
    let mut gpc = SeriesRecord::new(GPC);
    page(&mut st, id, &mut gpc, 0, 100, |i| Some(if i == 0 { 0.0 } else { 2000.0 }));
    let scale = st.metric_stall_scale(id).unwrap();
    assert_eq!((scale.clock_mhz, scale.sm_count, scale.rate_unit.as_str()), (Some(2000.0), Some(170), "cycles/µs"));
    let (_, _, _, _, cyc, _) = decode(&st.metric_lanes(id, &spec, 0.0, 1000.0, 1).unwrap());
    assert!((cyc[1] - 2.0 * 2000.0 * 170.0).abs() < 1.0, "{}", cyc[1]);
    let views = st.metric_views(id).unwrap();
    let lane = views.iter().flat_map(|v| v.groups.iter().flat_map(|g| g.lanes.iter())).find(|l| l.lane.metric_index == LGSB && l.lane.scale == LaneScale::Stall).unwrap();
    assert_eq!(lane.unit, "cycles/µs");
}

#[test]
fn ratio_zero_is_no_data_and_reuse_of_old_samples() {
    let (mut st, id) = setup();
    // the analysis stored the hit rate over [0, 200) in `samples` (sub 0), zeros included
    let rows: Vec<(f64, f64, f64)> = (0..20).map(|i| (i as f64 * 10.0, (i + 1) as f64 * 10.0, if i % 2 == 0 { 0.0 } else { 80.0 })).collect();
    st.insert_samples(id, MetricKey { metric_index: HIT, sub_index: 0 }, &rows).unwrap();
    let (cov, max) = st.copy_samples_to_metric_values(id, HIT, &Coverage::default(), true).unwrap();
    assert_eq!(cov.0, vec![(0, 20)]);
    assert_eq!(max, Some(80.0));
    let mut rec = SeriesRecord::new(HIT);
    rec.coverage = cov;
    rec.state = SeriesState::Partial;
    st.set_metric_series(id, &rec).unwrap();
    let nulls: i64 = st.connection().query_row("SELECT count(*) FROM metric_values WHERE metric_index = 91 AND value IS NULL", [], |r| r.get(0)).unwrap();
    assert_eq!(nulls, 10, "0/0 stored as no data");
    let b = st.metric_lanes(id, &[LaneSpec { metric_index: HIT, sub_index: 0, scale: LaneScale::None }], 0.0, 200.0, 1).unwrap();
    let (_, _, _, _, vals, _) = decode(&b);
    assert_eq!(vals[1], 80.0, "the mean skips the zeros");
    // a second copy adds nothing
    let (cov2, _) = st.copy_samples_to_metric_values(id, HIT, &rec.coverage, true).unwrap();
    assert!(cov2.is_empty());

    // the other direction (the analysis reads the stored series): grid samples [0, 30) of VRAM into `samples`,
    // then [30, 40) continuing it; a ratio's NULL goes back to the 0 Nsight reported
    let mut vram = SeriesRecord::new(VRAM);
    page(&mut st, id, &mut vram, 0, 100, |i| if i == 3 { None } else { Some(5.0 + i as f32) });
    let key = MetricKey { metric_index: VRAM, sub_index: 0 };
    assert_eq!(st.copy_metric_values_to_samples(id, key, 0, 30, false).unwrap(), 30);
    assert_eq!(st.copy_metric_values_to_samples(id, key, 30, 40, false).unwrap(), 10);
    let (n, end) = st.series_extent(id, key).unwrap();
    assert_eq!((n, end), (40, Some(400.0)));
    let rows: Vec<(f64, f64, f64)> = st
        .connection()
        .prepare("SELECT start_ns, end_ns, value FROM samples WHERE metric_index = 7 ORDER BY start_ns")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows[2], (20.0, 30.0, 7.0));
    assert_eq!(rows[3], (30.0, 40.0, 0.0), "no data → 0");
    assert_eq!(rows[39], (390.0, 400.0, 44.0));
    // a known-zero series: zeros on the grid, under any sub-metric
    let zkey = MetricKey { metric_index: IDLE, sub_index: 1 };
    assert_eq!(st.copy_metric_values_to_samples(id, zkey, 0, 5, true).unwrap(), 5);
    assert_eq!(st.series_extent(id, zkey).unwrap(), (5, Some(50.0)));
    // only the base is stored: a non-zero sub-metric cannot be copied
    assert!(st.copy_metric_values_to_samples(id, MetricKey { metric_index: VRAM, sub_index: 1 }, 0, 5, false).is_err());
    // the stored rows as the occupancy reads them
    let b = st.metric_base_rows(id, VRAM, 2, 5).unwrap();
    assert_eq!(b, vec![(20.0, 30.0, Some(7.0)), (30.0, 40.0, None), (40.0, 50.0, Some(9.0))]);
}

/// `metric_values` holds one copy of each base series whatever writes it (the metric load, the analysis job, both
/// at once on two connections): a page is merged with what is stored, rows already there are skipped, the
/// coverage is the union and the state follows it.
#[test]
fn metric_pages_merge_with_the_stored_series() {
    let (mut st, id) = setup();
    // writer A (the load) stores [0, 40); writer B (the analysis) knew nothing and stores [30, 60)
    let mut a = SeriesRecord::new(VRAM);
    page(&mut st, id, &mut a, 0, 40, |_| Some(1.0));
    let mut b = SeriesRecord::new(VRAM);
    b.coverage.insert(30, 60);
    b.state = SeriesState::Partial;
    b.max_value = Some(2.0);
    let rows: Vec<(u32, Option<f32>)> = (30..60).map(|i| (i, Some(2.0))).collect();
    let merged = st.store_metric_page(id, &b, &rows).unwrap();
    assert_eq!((merged.coverage.0.clone(), merged.state, merged.max_value), (vec![(0, 60)], SeriesState::Partial, Some(2.0)));
    let count = |st: &Store| -> (i64, i64) {
        st.connection()
            .query_row("SELECT count(*), count(DISTINCT sample_index) FROM metric_values WHERE metric_index = 7", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
    };
    assert_eq!(count(&st), (60, 60), "the 10 samples A stored are not written twice");
    // the first writer's value is kept for the overlap
    assert_eq!(st.metric_base_rows(id, VRAM, 35, 36).unwrap(), vec![(350.0, 360.0, Some(1.0))]);
    // A, unaware of B, finishes the series: its stale record is merged too, the series is done
    a.coverage.insert(40, 100);
    let rows: Vec<(u32, Option<f32>)> = (40..100).map(|i| (i, Some(1.0))).collect();
    let done = st.store_metric_page(id, &a, &rows).unwrap();
    assert_eq!((done.coverage.0.clone(), done.state), (vec![(0, 100)], SeriesState::Done));
    assert_eq!(count(&st), (100, 100));
    assert_eq!(st.metric_series_record(id, VRAM).unwrap(), Some(done));
    // a page repeating a sample twice stores it once
    let mut c = SeriesRecord::new(HIT);
    c.coverage.insert(0, 2);
    st.store_metric_page(id, &c, &[(0, Some(1.0)), (1, Some(1.0)), (1, Some(1.0))]).unwrap();
    let n: i64 = st.connection().query_row("SELECT count(*) FROM metric_values WHERE metric_index = 91", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 2);
    // a zero / failed state is kept as given
    let mut z = SeriesRecord::new(IDLE);
    z.state = SeriesState::Zero;
    assert_eq!(st.set_metric_series(id, &z).unwrap().state, SeriesState::Zero);
    assert_eq!(st.metric_series_record(id, 12345).unwrap(), None);
    // two connections writing the same series at once (the load and the analysis): no duplicate rows. Each
    // writer covers every page, in opposite orders, with its own record (it never reads the other's).
    const LAT: u32 = 113;
    std::thread::scope(|scope| {
        for w in 0..2u32 {
            let mut s = st.try_clone().unwrap();
            scope.spawn(move || {
                let mut rec = SeriesRecord::new(LAT);
                for k in 0..10u32 {
                    let p = if w == 0 { k } else { 9 - k };
                    rec.coverage.insert(p * 10, p * 10 + 10);
                    let rows: Vec<(u32, Option<f32>)> = (p * 10..p * 10 + 10).map(|i| (i, Some(w as f32))).collect();
                    s.store_metric_page(id, &rec, &rows).unwrap();
                }
            });
        }
    });
    let (n, d): (i64, i64) = st
        .connection()
        .query_row("SELECT count(*), count(DISTINCT sample_index) FROM metric_values WHERE metric_index = 113", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!((n, d), (100, 100));
    assert_eq!(st.metric_series_record(id, LAT).unwrap().unwrap().state, SeriesState::Done);
}

#[test]
fn load_state_resumes_and_delete_cleans_up() {
    let (mut st, id) = setup();
    assert!(st.metric_loads_to_resume().unwrap().is_empty());
    st.set_metric_load(id, "running", true, 4, "").unwrap();
    assert_eq!(st.metric_loads_to_resume().unwrap(), vec![id]);
    assert_eq!(st.metric_load(id).unwrap().unwrap().0, "running");
    st.set_metric_load(id, "partial", false, 4, "cancelled").unwrap();
    assert!(st.metric_loads_to_resume().unwrap().is_empty(), "a cancelled load is not resumed by itself");
    st.set_metric_load(id, "done", true, 4, "").unwrap();
    assert!(st.metric_loads_to_resume().unwrap().is_empty());
    let mut rec = SeriesRecord::new(VRAM);
    page(&mut st, id, &mut rec, 0, 10, |_| Some(1.0));
    st.delete_trace(id).unwrap();
    for t in ["metric_timings", "metric_values", "metric_series", "metric_subs", "metric_loads"] {
        let n: i64 = st.connection().query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "{t}");
    }
}

#[test]
fn catalog_before_the_load_comes_from_the_import() {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta()).unwrap();
    let mi = |m: u32, s: u32, name: &str, full_id: &str| MetricInfo {
        key: MetricKey { metric_index: m, sub_index: s },
        name: name.into(),
        full_id: full_id.into(),
        category: String::new(),
        description: String::new(),
        value_type: None,
        max_value: None,
        has_series: false,
        has_values: false,
    };
    st.insert_metrics(
        id,
        &[
            mi(7, 0, "VRAM Total Bandwidth", "dram__sectors.avg.pct_of_peak_sustained_elapsed"),
            mi(7, 1, "VRAM Total Bandwidth (Bytes)", "dram__sectors.sum"),
        ],
    )
    .unwrap();
    let cat = st.metric_catalog(id).unwrap();
    assert_eq!(cat.len(), 1);
    assert_eq!(cat[0].subs[1].name, "Bytes");
    assert_eq!(cat[0].subs[0].unit, "% of peak");
    assert!(cat[0].subs[0].derivation.is_some() && cat[0].subs[1].derivation.is_none());
    assert_eq!(cat[0].state, SeriesState::Pending);
}

/// v8 → v9: opening a v8 file adds the all-metrics tables (empty) and keeps the traces.
#[test]
fn migrates_v8_database() {
    let dir = std::env::temp_dir().join(format!("hodr-profiler-migrate-v8-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.duckdb");
    let id = {
        let mut st = Store::open(&path).unwrap();
        let id = st.create_trace(&meta()).unwrap();
        st.mark_trace_complete(id).unwrap();
        st.connection()
            .execute_batch(
                "DROP TABLE metric_timings; DROP TABLE metric_values; DROP TABLE metric_series; DROP TABLE metric_subs;
                 DROP TABLE metric_loads; UPDATE schema_version SET version = 8;",
            )
            .unwrap();
        id
    };
    {
        let st = Store::open(&path).unwrap();
        let v: i32 = st.connection().query_row("SELECT max(version) FROM schema_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, store::SCHEMA_VERSION);
        assert_eq!(st.metric_series(id).unwrap(), vec![]);
        assert_eq!(st.metric_load_status(id).unwrap().state, "none");
        assert_eq!(st.list_traces().unwrap().len(), 1);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
