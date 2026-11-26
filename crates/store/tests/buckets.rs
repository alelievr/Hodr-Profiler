//! Bucket aggregates of the metric lanes (schema v10, docs/ALL_METRICS.md "Bucket aggregates"): storage and merge,
//! lanes drawn from bucket means where the samples are not stored (and replaced by the samples once stored), the
//! source trailer that labels them, count units, pass stats from exact per-action values, and the v9 → v10 migration.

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
        queue_range_index: id + 100,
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

fn sub(m: u32, s: u32, metric: &str, name: &str, full_id: &str) -> MetricSubRow {
    MetricSubRow {
        metric_index: m,
        sub_index: s,
        metric_name: metric.into(),
        description: String::new(),
        name: name.into(),
        full_id: full_id.into(),
        multiplier: None,
        max_value: None,
        derivation: (s == 0).then_some(Derivation::IDENTITY),
        check_error: None,
    }
}

const SM: u32 = 10;
const DRAWS: u32 = 11;

/// 100 samples of 10 ns over [0, 1000); 2 frames; pass 5 = actions 0 ([100, 200), frame 0) and 2 ([600, 700),
/// frame 1); pass 6 = actions 1 and 3. Bucket grid: [0, 1000), 100 samples.
fn setup() -> (Store, TraceId) {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta()).unwrap();
    st.insert_frames(id, &[Frame { index: 0, start_ns: 0.0, end_ns: 500.0 }, Frame { index: 1, start_ns: 500.0, end_ns: 1000.0 }]).unwrap();
    st.insert_queues(id, &[Queue { device_index: 0, queue_index: 2, row: 0, kind: "graphics".into(), name: "q".into() }]).unwrap();
    st.insert_actions(id, &[action(0, 100.0, 200.0, 0, 5), action(1, 300.0, 320.0, 0, 6), action(2, 600.0, 700.0, 1, 5), action(3, 800.0, 820.0, 1, 6)]).unwrap();
    st.insert_passes(
        id,
        &[
            PassKey { key: 5, label: "#0 vkCmdDispatch".into(), queue_row: 0, order_ns: 100.0 },
            PassKey { key: 6, label: "#1 vkCmdDispatch".into(), queue_row: 0, order_ns: 300.0 },
        ],
    )
    .unwrap();
    st.mark_trace_complete(id).unwrap();
    st.set_metric_subs(
        id,
        &[
            sub(SM, 0, "SM Throughput", "Throughput %", "sm__throughput.avg.pct_of_peak_sustained_elapsed"),
            sub(DRAWS, 0, "Draw Started", "count", "fe__draw_count.sum"),
        ],
    )
    .unwrap();
    (st, id)
}

fn spec(m: u32) -> LaneSpec {
    LaneSpec { metric_index: m, sub_index: 0, scale: LaneScale::None }
}

/// The parts of a get_metric_lanes buffer: means per (bucket, lane), stored spans, then the source trailer.
struct Decoded {
    means: Vec<f32>,
    loaded: Vec<(f64, f64)>,
    samples_in_range: f64,
    approx: Vec<(f64, f64, f64)>,
    flags: Vec<u8>,
}

fn decode(b: &[u8]) -> Decoded {
    let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    let f64_at = |o: usize| f64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    let (l, n) = (u32_at(0) as usize, u32_at(4) as usize);
    let h = CATEGORY_ENVELOPE_HEADER_BYTES;
    let means = (0..l * n).map(|i| f32::from_le_bytes(b[h + (i * 3 + 1) * 4..h + (i * 3 + 2) * 4].try_into().unwrap())).collect();
    let mut o = h + l * n * 12;
    let k = u32_at(o) as usize;
    let loaded = (0..k).map(|i| (f64_at(o + 4 + i * 16), f64_at(o + 12 + i * 16))).collect();
    o += 4 + k * 16;
    let samples_in_range = f64_at(o);
    let m = u32_at(o + 8) as usize;
    o += 12;
    let approx = (0..m).map(|i| (f64_at(o + i * 24), f64_at(o + i * 24 + 8), f64_at(o + i * 24 + 16))).collect();
    o += m * METRIC_LANES_APPROX_BYTES;
    let flags = b[o..o + l].to_vec();
    assert_eq!(o + l, b.len(), "trailer fully read");
    Decoded { means, loaded, samples_in_range, approx, flags }
}

fn store_samples(st: &mut Store, id: TraceId, m: u32, a: u32, b: u32, v: f32) {
    let mut rec = st.metric_series_record(id, m).unwrap().unwrap_or_else(|| SeriesRecord::new(m));
    rec.coverage.insert(a, b);
    rec.state = SeriesState::Partial;
    let rows: Vec<(u32, Option<f32>)> = (a..b).map(|i| (i, Some(v))).collect();
    st.store_metric_page(id, &rec, &rows).unwrap();
}

#[test]
fn buckets_merge_once_and_grid_is_set_once() {
    let (mut st, id) = setup();
    assert_eq!(st.metric_bucket_grid(id).unwrap(), None);
    // before the PM grid is stored: from the trace (duration / sample interval)
    let g = st.bucket_grid_from_store(id, None).unwrap().unwrap();
    assert_eq!((g.end_ns, g.samples), (1000.0, 100));
    // the open trace's range wins over the duration
    assert_eq!(st.bucket_grid_from_store(id, Some(900.0)).unwrap().unwrap().samples, 90);
    assert_eq!(st.set_metric_bucket_grid(id, g).unwrap(), g);
    assert_eq!(st.set_metric_bucket_grid(id, BucketGrid::new(5.0, 1)).unwrap(), g, "a stored grid is kept");
    let c = st.store_metric_buckets(id, SM, 0, 4, (0, 8), &(0..8).map(|b| (b, Some(f64::from(b)))).collect::<Vec<_>>()).unwrap();
    assert_eq!(c, Coverage(vec![(0, 8)]));
    // an overlapping run: stored buckets are not written twice; NaN / None are "no value"
    let c = st.store_metric_buckets(id, SM, 0, 4, (4, 16), &(4..16).map(|b| (b, if b == 12 { None } else { Some(100.0) })).collect::<Vec<_>>()).unwrap();
    assert_eq!(c, Coverage::full(16));
    let v = st.metric_bucket_values(id, SM, 0, 4, 0, 16).unwrap();
    assert_eq!(v[5], 5.0, "the first write wins");
    assert_eq!(v[13], 100.0);
    assert!(v[12].is_nan());
    assert_eq!(st.metric_bucket_rows(id).unwrap(), 16);
    let cat = st.metric_catalog(id).unwrap();
    let sm = cat.iter().find(|m| m.metric_index == SM).unwrap();
    assert!(sm.has_buckets);
    assert_eq!(sm.data_state, MetricDataState::Buckets);
    // delete cleans up
    st.delete_trace(id).unwrap();
    assert_eq!(st.metric_bucket_rows(id).unwrap(), 0);
    assert!(st.metric_bucket_series(id).unwrap().is_empty());
}

/// A lane is drawn from bucket means where its samples are not stored, labelled so in the trailer (mixed lane:
/// samples and buckets), and from the samples once they are (bucket → sample replacement).
#[test]
fn bucket_means_then_samples_replace_them() {
    let (mut st, id) = setup();
    let timings: Vec<(f64, f64)> = (0..100).map(|i| (i as f64 * 10.0, (i + 1) as f64 * 10.0)).collect();
    st.set_metric_timings(id, &timings).unwrap();
    st.set_metric_bucket_grid(id, BucketGrid::new(1000.0, 100)).unwrap();
    // nothing stored: no source, everything greyed
    let d = decode(&st.metric_lanes(id, &[spec(SM)], 0.0, 1000.0, 20).unwrap());
    assert!(d.loaded.is_empty() && d.approx.is_empty() && d.flags == vec![0]);
    assert!(d.means.iter().all(|x| x.is_nan()));
    assert_eq!(d.samples_in_range, 100.0);
    // level 4 (16 buckets of 62.5 ns) everywhere: 20 %; the samples of [0, 50): 5 %
    st.store_metric_buckets(id, SM, 0, 4, (0, 16), &(0..16).map(|b| (b, Some(20.0))).collect::<Vec<_>>()).unwrap();
    store_samples(&mut st, id, SM, 0, 5, 5.0);
    let d = decode(&st.metric_lanes(id, &[spec(SM)], 0.0, 1000.0, 20).unwrap());
    assert_eq!(d.means[0], 5.0, "[0, 50) from the samples");
    assert!(d.means[1..].iter().all(|x| *x == 20.0), "the rest from the bucket means: {:?}", d.means);
    assert_eq!(d.flags, vec![LANE_FROM_SAMPLES | LANE_FROM_BUCKETS], "a mixed lane says so");
    assert_eq!(d.approx, vec![(50.0, 1000.0, 62.5)], "where the bucket means are, and their length");
    assert_eq!(d.loaded, vec![(0.0, 1000.0)], "everything has a source");
    // a bucket mean has no envelope: min = max = mean
    let b = st.metric_lanes(id, &[spec(SM)], 0.0, 1000.0, 20).unwrap();
    let h = CATEGORY_ENVELOPE_HEADER_BYTES;
    let at = |k: usize| f32::from_le_bytes(b[h + k * 4..h + k * 4 + 4].try_into().unwrap());
    assert_eq!((at(3), at(4), at(5)), (20.0, 20.0, 20.0));
    // the samples arrive: they replace the bucket means
    store_samples(&mut st, id, SM, 5, 100, 7.0);
    let d = decode(&st.metric_lanes(id, &[spec(SM)], 0.0, 1000.0, 20).unwrap());
    assert!(d.means[1..].iter().all(|x| *x == 7.0));
    assert_eq!(d.flags, vec![LANE_FROM_SAMPLES]);
    assert!(d.approx.is_empty());
    // a coarser stored level serves a zoom finer than it (blocky until the samples come); a finer one is preferred
    let (mut st, id) = setup();
    st.set_metric_bucket_grid(id, BucketGrid::new(1000.0, 100)).unwrap();
    st.store_metric_buckets(id, SM, 0, 4, (0, 16), &(0..16).map(|b| (b, Some(f64::from(b)))).collect::<Vec<_>>()).unwrap();
    st.store_metric_buckets(id, SM, 0, 5, (0, 4), &(0..4).map(|b| (b, Some(50.0 + f64::from(b)))).collect::<Vec<_>>()).unwrap();
    let d = decode(&st.metric_lanes(id, &[spec(SM)], 0.0, 250.0, 10).unwrap());
    // [0, 125) has level 5 (31.25 ns): 50..53; [125, 250) only level 4 (62.5 ns): buckets 2, 3
    assert_eq!(d.means[0], 50.0);
    assert_eq!(d.means[9], 3.0);
    assert_eq!(d.approx, vec![(0.0, 125.0, 31.25), (125.0, 250.0, 62.5)]);
    assert_eq!(d.samples_in_range, 25.0, "no PM grid stored: estimated from the bucket grid");
}

/// A count's bucket is a sum: shown per sample, as the samples are.
#[test]
fn count_buckets_in_per_sample_units() {
    let (mut st, id) = setup();
    st.set_metric_bucket_grid(id, BucketGrid::new(1000.0, 100)).unwrap();
    // 16 buckets of 62.5 ns = 6.25 samples each: 62.5 draws per bucket = 10 per sample
    st.store_metric_buckets(id, DRAWS, 0, 4, (0, 16), &(0..16).map(|b| (b, Some(62.5))).collect::<Vec<_>>()).unwrap();
    let d = decode(&st.metric_lanes(id, &[spec(DRAWS), spec(SM)], 0.0, 1000.0, 16).unwrap());
    // lane-minor: bucket k = means[k * 2]
    assert!((0..16).all(|k| (d.means[k * 2] - 10.0).abs() < 1e-5), "{:?}", d.means);
    assert_eq!(d.flags, vec![LANE_FROM_BUCKETS, 0]);
    assert!(d.loaded.is_empty(), "the second lane has nothing: not every lane has a source");
}

/// Exact per-action values are a cache next to the buckets (fetched by the load's ACTIONS tasks): the actions
/// still to fetch shrink as they are stored, and the pass stats read them only (docs/ALL_METRICS.md "Nsight-exact
/// values"): stored samples are never a stand-in.
#[test]
fn exact_action_values_are_cached_and_pass_stats_read_them() {
    let (mut st, id) = setup();
    let timings: Vec<(f64, f64)> = (0..100).map(|i| (i as f64 * 10.0, (i + 1) as f64 * 10.0)).collect();
    st.set_metric_timings(id, &timings).unwrap();
    let lanes = [spec(SM), spec(DRAWS)];
    let need = st.actions_without_exact_value(id, SM, 0, None).unwrap();
    assert_eq!(need.iter().map(|a| a.id).collect::<Vec<_>>(), vec![0, 1, 2, 3]);
    assert_eq!((need[0].device_index, need[0].queue_index, need[0].queue_range_index), (0, 2, 100));
    assert_eq!(st.actions_without_exact_value(id, SM, 0, Some((1, 1))).unwrap().len(), 2);
    // a precise time selection: the actions overlapping [150, 650), touching ends excluded
    let win = |w| st.actions_without_exact_value_in(id, SM, 0, None, Some(w)).unwrap().iter().map(|a| a.id).collect::<Vec<_>>();
    assert_eq!(win((150.0, 650.0)), vec![0, 1, 2]);
    assert_eq!(win((200.0, 300.0)), Vec::<u32>::new());
    assert_eq!(st.exact_missing_actions_in(id, spec(SM), None, Some((150.0, 650.0)), &[6]).unwrap().iter().map(|a| a.1.id).collect::<Vec<_>>(), vec![1]);
    let key = |m: u32| MetricKey { metric_index: m, sub_index: 0 };
    st.insert_action_values(id, key(SM), &[(0, Some(10.0)), (1, Some(20.0)), (2, Some(30.0)), (3, Some(40.0))], true).unwrap();
    assert!(st.actions_without_exact_value(id, SM, 0, None).unwrap().is_empty());
    // the exact values are the pass values, with or without samples; DRAWS has none yet: pending
    let p = st.metric_pass_stats(id, None, &lanes, &[false, true]).unwrap();
    let s0 = p[0].values[0].unwrap();
    assert!(p.iter().all(|x| x.values[1].is_none() && x.pending[1] > 0 && x.pending[0] == 0), "{p:?}");
    store_samples(&mut st, id, SM, 0, 100, 7.0);
    let p = st.metric_pass_stats(id, None, &lanes, &[false, true]).unwrap();
    let s = p[0].values[0].unwrap();
    assert_eq!((s.min, s.max), (s0.min, s0.max), "samples change nothing");
    assert!(s.min >= 10.0 && s.max <= 40.0);
}

/// Exact values over arbitrary time ranges: one copy per (metric, sub-metric, start, end), read by span.
#[test]
fn range_values_cache_one_copy_per_range() {
    let (mut st, id) = setup();
    st.store_metric_range_values(id, SM, 0, &[(0.0, 100.0, Some(12.5)), (100.0, 250.0, None)]).unwrap();
    st.store_metric_range_values(id, SM, 0, &[(0.0, 100.0, Some(13.0))]).unwrap();
    st.store_metric_range_values(id, SM, 1, &[(0.0, 100.0, Some(99.0))]).unwrap();
    assert_eq!(st.metric_range_values(id, SM, 0, 0.0, 1000.0).unwrap(), vec![(0.0, 100.0, Some(13.0)), (100.0, 250.0, None)]);
    assert_eq!(st.metric_range_values(id, SM, 0, 50.0, 1000.0).unwrap(), vec![(100.0, 250.0, None)]);
    assert_eq!(st.metric_range_values(id, SM, 1, 0.0, 100.0).unwrap(), vec![(0.0, 100.0, Some(99.0))]);
}

/// v9 → current: the bucket tables (and later ones) are created, the traces kept.
#[test]
fn migrates_v9_database() {
    let dir = std::env::temp_dir().join(format!("hodr-profiler-migrate-v9-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.duckdb");
    let id = {
        let mut st = Store::open(&path).unwrap();
        let id = st.create_trace(&meta()).unwrap();
        st.mark_trace_complete(id).unwrap();
        st.connection()
            .execute_batch("DROP TABLE metric_bucket_grid; DROP TABLE metric_buckets; DROP TABLE metric_bucket_series; DROP TABLE metric_range_values; UPDATE schema_version SET version = 9;")
            .unwrap();
        id
    };
    {
        let st = Store::open(&path).unwrap();
        let v: i32 = st.connection().query_row("SELECT max(version) FROM schema_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, store::SCHEMA_VERSION);
        assert!(st.metric_bucket_series(id).unwrap().is_empty());
        assert_eq!(st.metric_bucket_grid(id).unwrap(), None);
        assert!(st.metric_range_values(id, SM, 0, 0.0, 1e12).unwrap().is_empty());
        assert_eq!(st.list_traces().unwrap().len(), 1);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
