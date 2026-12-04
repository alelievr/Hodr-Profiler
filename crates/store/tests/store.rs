use model::*;
use store::Store;

fn meta(name: &str) -> TraceMeta {
    TraceMeta {
        id: -1,
        path: format!("C:/traces/{name}.ngfx-gputrace"),
        name: name.into(),
        imported_at_ms: 1_763_500_000_000,
        app_name: Some("rt_scene.exe".into()),
        gpu_name: Some("NVIDIA GeForce RTX 5090".into()),
        gpu_clocks: Some("Locked to Base".into()),
        metric_set: Some("Top-Level Triage".into()),
        sample_interval_ns: Some(6086.0),
        warp_sampling_interval: Some(13),
        pm_bandwidth_mb: Some(16000),
        duration_ns: 1.0e9,
        frame_count: 3,
        action_count: 4,
        metric_coverage_end_ns: None,
        frame_source: "api".into(),
        warnings: vec!["Some periodic sampling data was dropped".into(), "samples merged".into()],
        analysis: AnalysisState::default(),
        screenshot_count: None,
        collect_screenshot: None,
    }
}

fn act(id: u32, name: &str, s: f64, e: f64, frame: Option<u32>, pass_key: u32, marker: Option<u32>) -> Action {
    let base: String = name.split(" (").next().unwrap_or(name).into();
    Action {
        id,
        queue_row: id % 2,
        queue_range_index: id * 10,
        frame,
        name: name.into(),
        label: base.clone(),
        base_name: base,
        start_ns: s,
        end_ns: e,
        pass_key,
        marker,
        pipeline: None,
    }
}

const K: MetricKey = MetricKey { metric_index: 3, sub_index: 1 };
const K2: MetricKey = MetricKey { metric_index: 4, sub_index: 0 };

fn count(st: &Store, table: &str, id: TraceId) -> i64 {
    st.connection()
        .query_row(&format!("SELECT count(*) FROM {table} WHERE trace_id = ?"), [id], |r| r.get(0))
        .unwrap()
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * (1.0 + a.abs().max(b.abs()))
}

#[test]
fn round_trip_every_table() {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("a")).unwrap();
    let id2 = st.create_trace(&meta("b")).unwrap();
    assert_ne!(id, id2);
    // hidden until complete
    assert!(st.list_traces().unwrap().is_empty());
    assert_eq!(st.trace_ids().unwrap(), vec![id, id2]);
    st.mark_trace_complete(id).unwrap();
    st.mark_trace_complete(id2).unwrap();
    assert_eq!(st.trace_complete(id).unwrap(), Some(true));

    let frames = vec![
        Frame { index: 0, start_ns: 0.0, end_ns: 100.0 },
        Frame { index: 1, start_ns: 100.0, end_ns: 200.0 },
        Frame { index: 2, start_ns: 200.0, end_ns: 300.0 },
    ];
    let queues = vec![
        Queue { device_index: 0, queue_index: 0, row: 0, kind: "graphics".into(), name: "Direct".into() },
        Queue { device_index: 0, queue_index: 2, row: 1, kind: "compute".into(), name: "Async".into() },
    ];
    let markers = vec![
        Marker { id: 0, queue_row: 0, parent: None, depth: 0, name: "Frame".into(), start_ns: 0.0, end_ns: 90.0, frame: Some(0) },
        Marker { id: 1, queue_row: 0, parent: Some(0), depth: 1, name: "Shadows".into(), start_ns: 5.0, end_ns: 50.0, frame: None },
    ];
    let mut actions = vec![
        act(0, "vkCmdDraw (1)", 10.0, 20.0, Some(0), 7, Some(1)),
        act(1, "vkCmdDispatch (2)", 21.0, 30.0, Some(0), 8, None),
        act(2, "vkCmdDraw (3)", 110.0, 120.0, Some(1), 7, Some(0)),
        act(3, "vkCmdCopy (4)", 400.0, 410.0, None, 9, None),
    ];
    actions[2].pipeline = Some(1);
    actions[2].label = "Shade · vkCmdDraw".into();
    let passes = vec![
        PassKey { key: 8, label: "#1 vkCmdDispatch".into(), queue_row: 1, order_ns: 21.0 },
        PassKey { key: 7, label: "Frame/Shadows #0".into(), queue_row: 0, order_ns: 10.0 },
    ];
    let contexts = vec![
        ContextRange { process_name: "rt_scene.exe".into(), pid: Some(1234), is_target: true, start_ns: 0.0, end_ns: 300.0 },
        ContextRange { process_name: "dwm.exe".into(), pid: None, is_target: false, start_ns: 150.0, end_ns: 160.0 },
    ];
    let metrics = vec![
        MetricInfo {
            key: K,
            name: "SM Throughput".into(),
            full_id: "GPUTrace.sm__throughput.avg.pct_of_peak_sustained_elapsed".into(),
            category: "Throughput".into(),
            description: "SM".into(),
            value_type: Some("rate_percent".into()),
            max_value: Some(100.0),
            has_series: false,
            has_values: false,
        },
        MetricInfo {
            key: K2,
            name: "VRAM".into(),
            full_id: "x".into(),
            category: "Memory".into(),
            description: "".into(),
            value_type: None,
            max_value: None,
            has_series: false,
            has_values: false,
        },
    ];
    st.insert_frames(id, &frames).unwrap();
    st.insert_queues(id, &queues).unwrap();
    st.insert_markers(id, &markers).unwrap();
    st.insert_actions(id, &actions[..2]).unwrap(); // paged inserts
    st.insert_actions(id, &actions[2..]).unwrap();
    st.insert_passes(id, &passes).unwrap();
    st.insert_contexts(id, &contexts).unwrap();
    st.insert_metrics(id, &metrics).unwrap();
    st.insert_samples(id, K, &[(0.0, 10.0, 1.5), (10.0, 20.0, 2.5)]).unwrap();
    st.insert_action_values(id, K, &[(0, Some(4.0)), (1, None)], true).unwrap();
    // other trace gets a row too, must not leak
    st.insert_frames(id2, &frames[..1]).unwrap();

    let mut m = meta("a");
    m.id = id;
    let d = st.trace_detail(id).unwrap();
    assert_eq!(d.meta, m);
    assert_eq!(d.frames, frames);
    assert_eq!(d.queues, queues);
    assert_eq!(d.markers, markers);
    assert_eq!(d.passes, vec![passes[1].clone(), passes[0].clone()]); // order_ns order
    assert_eq!(d.contexts, contexts);
    let mut want_metrics = metrics.clone();
    want_metrics[0].has_series = true;
    want_metrics[0].has_values = true;
    assert_eq!(d.metrics, want_metrics);
    assert_eq!(d.action_names, vec!["vkCmdDraw", "vkCmdDispatch", "Shade · vkCmdDraw", "vkCmdCopy"]);
    assert!(d.range_names.is_empty());
    assert_eq!(d.api_event_count, 0);
    assert_eq!(st.actions(id).unwrap(), actions);

    let samples: Vec<(u32, u32, f64, f64, f64)> = st
        .connection()
        .prepare("SELECT metric_index, sub_index, start_ns, end_ns, value FROM samples WHERE trace_id = ? ORDER BY start_ns")
        .unwrap()
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(samples, vec![(3, 1, 0.0, 10.0, 1.5), (3, 1, 10.0, 20.0, 2.5)]);
    let values: Vec<(u32, u32, u32, Option<f64>, bool)> = st
        .connection()
        .prepare("SELECT action_id, metric_index, sub_index, value, exact FROM action_values WHERE trace_id = ? ORDER BY action_id")
        .unwrap()
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(values, vec![(0, 3, 1, Some(4.0), true), (1, 3, 1, None, true)]);

    // update meta
    m.name = "renamed".into();
    m.metric_coverage_end_ns = Some(250.0);
    m.warnings.clear();
    m.app_name = None;
    st.update_trace_meta(&m).unwrap();
    assert_eq!(st.trace_detail(id).unwrap().meta, m);
    let list = st.list_traces().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0], m);
    assert_eq!(list[1].id, id2);

    assert!(matches!(st.trace_detail(9999), Err(store::Error::TraceNotFound(9999))));
    let mut ghost = m.clone();
    ghost.id = 9999;
    assert!(matches!(st.update_trace_meta(&ghost), Err(store::Error::TraceNotFound(9999))));
}

#[test]
fn file_store_reopens_and_clone_sees_writes() {
    let dir = std::env::temp_dir().join(format!("hodr-profiler-store-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("sub").join("p.duckdb");
    let id;
    {
        let mut st = Store::open(&path).unwrap();
        let mut ingest = st.try_clone().unwrap();
        id = ingest.create_trace(&meta("x")).unwrap();
        ingest.mark_trace_complete(id).unwrap();
        ingest.insert_frames(id, &[Frame { index: 0, start_ns: 0.0, end_ns: 1.0 }]).unwrap();
        assert_eq!(st.trace_detail(id).unwrap().frames.len(), 1);
        let t = std::thread::spawn(move || {
            ingest.insert_frames(id, &[Frame { index: 1, start_ns: 1.0, end_ns: 2.0 }]).unwrap();
        });
        t.join().unwrap();
        assert_eq!(st.trace_detail(id).unwrap().frames.len(), 2);
        let y = st.create_trace(&meta("y")).unwrap();
        st.mark_trace_complete(y).unwrap();
    }
    {
        // schema creation is idempotent; data and the id sequence persist
        let mut st = Store::open(&path).unwrap();
        assert_eq!(st.list_traces().unwrap().len(), 2);
        assert_eq!(st.trace_detail(id).unwrap().frames.len(), 2);
        let id3 = st.create_trace(&meta("z")).unwrap();
        assert!(id3 > id + 1);
        let v: i32 = st.connection().query_row("SELECT max(version) FROM schema_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, store::SCHEMA_VERSION);
        let n: i64 = st.connection().query_row("SELECT count(*) FROM schema_version", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn actions_packed_layout() {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("p")).unwrap();
    st.insert_markers(
        id,
        &[
            Marker { id: 10, queue_row: 0, parent: None, depth: 0, name: "A".into(), start_ns: 0.0, end_ns: 9.0, frame: None },
            Marker { id: 11, queue_row: 0, parent: Some(10), depth: 1, name: "B".into(), start_ns: 0.0, end_ns: 9.0, frame: None },
            Marker { id: 12, queue_row: 0, parent: Some(11), depth: 2, name: "C".into(), start_ns: 0.0, end_ns: 9.0, frame: None },
        ],
    )
    .unwrap();
    // inserted out of id order; names repeat
    let acts = vec![
        act(2, "Draw", 3.0, 4.0, Some(1), 5, Some(12)),
        act(0, "Clear", 0.5, 1.0, None, 3, None),
        act(1, "Draw", 1.0, 2.5, Some(0), 4, Some(10)),
        act(3, "Copy", 5.0, 6.0, Some(1), 6, Some(11)),
        act(4, "Clear", 7.0, 8.0, Some(2), 3, None),
    ];
    st.insert_actions(id, &acts).unwrap();
    let names = st.trace_detail(id).unwrap().action_names;
    assert_eq!(names, vec!["Clear", "Draw", "Copy"]);
    let b = st.actions_packed(id).unwrap();
    assert_eq!(b.len(), 5 * ACTION_RECORD_BYTES);

    let f64_at = |o: usize| f64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    let u16_at = |o: usize| u16::from_le_bytes(b[o..o + 2].try_into().unwrap());
    // (start, end, name_index, pass, frame, row, depth) in id order
    let want: [(f64, f64, u32, u32, u32, u16, u16); 5] = [
        (0.5, 1.0, 0, 3, u32::MAX, 0, 0),
        (1.0, 2.5, 1, 4, 0, 1, 1),
        (3.0, 4.0, 1, 5, 1, 0, 3),
        (5.0, 6.0, 2, 6, 1, 1, 2),
        (7.0, 8.0, 0, 3, 2, 0, 0),
    ];
    for (i, w) in want.iter().enumerate() {
        let o = i * ACTION_RECORD_BYTES;
        let got = (f64_at(o), f64_at(o + 8), u32_at(o + 16), u32_at(o + 20), u32_at(o + 24), u16_at(o + 28), u16_at(o + 30));
        assert_eq!(&got, w, "record {i}");
        assert_eq!(names[got.2 as usize], st.actions(id).unwrap()[i].label);
    }
    // empty trace
    let id2 = st.create_trace(&meta("empty")).unwrap();
    assert!(st.actions_packed(id2).unwrap().is_empty());
}

#[test]
fn series_envelope_hand_made() {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("s")).unwrap();
    st.insert_samples(id, K, &[(0.0, 10.0, 1.0), (10.0, 20.0, 3.0), (20.0, 30.0, 5.0), (30.0, 40.0, 2.0), (50.0, 60.0, 7.0)])
        .unwrap();
    // a different metric and trace must not leak in
    st.insert_samples(id, K2, &[(0.0, 60.0, 100.0)]).unwrap();
    let other = st.create_trace(&meta("o")).unwrap();
    st.insert_samples(other, K, &[(0.0, 60.0, -100.0)]).unwrap();

    let e = st.series_envelope(id, K, 0.0, 60.0, 3).unwrap();
    assert_eq!(e.key, K);
    assert_eq!(e.t, vec![0.0, 20.0, 40.0]);
    assert_eq!(e.min, vec![1.0, 2.0, 7.0]);
    assert_eq!(e.max, vec![3.0, 5.0, 7.0]);
    assert_eq!(e.mean, vec![2.0, 3.5, 7.0]);

    // zoomed in: a sample spans several buckets
    let e = st.series_envelope(id, K, 5.0, 25.0, 4).unwrap();
    assert_eq!(e.t, vec![5.0, 10.0, 15.0, 20.0]);
    assert_eq!(e.min, vec![1.0, 3.0, 3.0, 5.0]);
    assert_eq!(e.max, vec![1.0, 3.0, 3.0, 5.0]);
    assert_eq!(e.mean, vec![1.0, 3.0, 3.0, 5.0]);

    // empty bucket omitted
    let e = st.series_envelope(id, K, 40.0, 60.0, 2).unwrap();
    assert_eq!(e.t, vec![50.0]);
    assert_eq!(e.mean, vec![7.0]);

    // partial overlap, overlap-weighted mean: 5 ns of 1.0 and 10 ns of 3.0
    let e = st.series_envelope(id, K, 5.0, 20.0, 1).unwrap();
    assert_eq!(e.t, vec![5.0]);
    assert_eq!((e.min[0], e.max[0]), (1.0, 3.0));
    assert!((e.mean[0] - 35.0 / 15.0).abs() < 1e-6);

    // nothing in range / degenerate requests
    assert!(st.series_envelope(id, K, 100.0, 200.0, 10).unwrap().t.is_empty());
    assert!(st.series_envelope(id, K, 0.0, 60.0, 0).unwrap().t.is_empty());
    assert!(st.series_envelope(id, K, 60.0, 0.0, 10).unwrap().t.is_empty());
}

#[test]
fn derive_action_values_overlap_weighted() {
    let mut st = Store::open_in_memory().unwrap();
    let mut m = meta("d");
    m.metric_coverage_end_ns = Some(30.0);
    let id = st.create_trace(&m).unwrap();
    st.insert_metrics(
        id,
        &[MetricInfo {
            key: K,
            name: "SM".into(),
            full_id: "sm".into(),
            category: "c".into(),
            description: "d".into(),
            value_type: None,
            max_value: None,
            has_series: false,
            has_values: false,
        }],
    )
    .unwrap();
    st.insert_samples(id, K, &[(0.0, 10.0, 1.0), (10.0, 20.0, 4.0), (20.0, 30.0, 10.0)]).unwrap();
    st.insert_samples(id, K2, &[(0.0, 30.0, 1000.0)]).unwrap();
    st.insert_actions(
        id,
        &[
            act(0, "A", 5.0, 15.0, None, 0, None),  // (1*5 + 4*5) / 10 = 2.5
            act(1, "B", 8.0, 28.0, None, 0, None),  // (1*2 + 4*10 + 10*8) / 20 = 6.1
            act(2, "C", 25.0, 40.0, None, 0, None), // ends after coverage end: skipped
            act(3, "D", 12.0, 14.0, None, 0, None), // has an exact value: kept
            act(4, "E", 15.0, 15.0, None, 0, None), // zero length inside sample 2: 4
            act(5, "F", 28.0, 30.0, None, 0, None), // ends exactly at coverage end: 10
        ],
    )
    .unwrap();
    st.insert_action_values(id, K, &[(3, Some(99.0))], true).unwrap();

    let read = |st: &Store| -> Vec<(u32, Option<f64>, bool)> {
        st.connection()
            .prepare(
                "SELECT action_id, value, exact FROM action_values WHERE trace_id = ? AND metric_index = 3 AND sub_index = 1 \
                 ORDER BY action_id",
            )
            .unwrap()
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let check = |got: Vec<(u32, Option<f64>, bool)>| {
        let want = [(0, 2.5, false), (1, 6.1, false), (3, 99.0, true), (4, 4.0, false), (5, 10.0, false)];
        assert_eq!(got.len(), want.len(), "{got:?}");
        for (g, w) in got.iter().zip(want.iter()) {
            assert_eq!(g.0, w.0);
            assert!(close(g.1.unwrap(), w.1), "{g:?} vs {w:?}");
            assert_eq!(g.2, w.2);
        }
    };
    st.derive_action_values(id, K).unwrap();
    check(read(&st));
    // idempotent
    st.derive_action_values(id, K).unwrap();
    check(read(&st));
    assert!(st.trace_detail(id).unwrap().metrics[0].has_values);

    // derived insert never overwrites exact; exact insert replaces derived
    st.insert_action_values(id, K, &[(3, Some(1.0)), (0, Some(2.0))], false).unwrap();
    let got = read(&st);
    assert_eq!(got[0], (0, Some(2.0), false));
    assert_eq!(got[2], (3, Some(99.0), true));
    st.insert_action_values(id, K, &[(0, Some(3.0))], true).unwrap();
    let got = read(&st);
    assert_eq!(got.len(), 5);
    assert_eq!(got[0], (0, Some(3.0), true));
    st.derive_action_values(id, K).unwrap();
    assert_eq!(read(&st)[0], (0, Some(3.0), true));

    // no coverage end: every action is derived
    m.id = id;
    m.metric_coverage_end_ns = None;
    st.update_trace_meta(&m).unwrap();
    st.derive_action_values(id, K).unwrap();
    let got = read(&st);
    assert_eq!(got.len(), 6);
    // C [25, 40): only sample 3 overlaps (5 ns)
    assert_eq!(got[2].0, 2);
    assert!(close(got[2].1.unwrap(), 10.0));
}

/// Reference stats (linear-interpolation quantiles, population stddev).
fn ref_stats(mut xs: Vec<f64>) -> Stats {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = xs.len();
    let q = |p: f64| {
        let r = p * (n - 1) as f64;
        let (lo, hi) = (r.floor() as usize, r.ceil() as usize);
        xs[lo] + (xs[hi] - xs[lo]) * (r - lo as f64)
    };
    let mean = xs.iter().sum::<f64>() / n as f64;
    let sd = (xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n as f64).sqrt();
    Stats {
        n: n as u32,
        mean,
        median: q(0.5),
        p5: q(0.05),
        p95: q(0.95),
        min: xs[0],
        max: xs[n - 1],
        cv: if mean == 0.0 { 0.0 } else { sd / mean },
    }
}

fn assert_stats(got: &Stats, want: &Stats) {
    assert_eq!(got.n, want.n, "{got:?} vs {want:?}");
    for (g, w) in [
        (got.mean, want.mean),
        (got.median, want.median),
        (got.p5, want.p5),
        (got.p95, want.p95),
        (got.min, want.min),
        (got.max, want.max),
        (got.cv, want.cv),
    ] {
        assert!(close(g, w), "{got:?} vs {want:?}");
    }
}

/// 5 frames; pass 1 = one action per frame, pass 2 = two actions per frame, pass 3 only in frame 4,
/// pass 4 has no actions. Metric K has values everywhere except pass 1 in frame 0; K2 only on pass 2.
fn pass_fixture() -> (Store, TraceId) {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("ps")).unwrap();
    st.insert_passes(
        id,
        &[
            PassKey { key: 2, label: "two".into(), queue_row: 0, order_ns: 20.0 },
            PassKey { key: 1, label: "one".into(), queue_row: 0, order_ns: 0.0 },
            PassKey { key: 3, label: "three".into(), queue_row: 1, order_ns: 50.0 },
            PassKey { key: 4, label: "four".into(), queue_row: 1, order_ns: 60.0 },
        ],
    )
    .unwrap();
    let mut acts = Vec::new();
    let mut vals = Vec::new();
    let mut vals2 = Vec::new();
    let mut id_n = 0u32;
    for f in 0..5u32 {
        let base = f as f64 * 1000.0;
        // pass 1: duration 10*(f+1), value f+1
        acts.push(act(id_n, "one", base, base + 10.0 * (f + 1) as f64, Some(f), 1, None));
        // frame 0: Nsight has no value there (stored as such, not pending)
        vals.push((id_n, if f != 0 { Some((f + 1) as f64) } else { None }));
        id_n += 1;
        // pass 2: durations 10 and 30+f, values 1 and 5+f
        acts.push(act(id_n, "two", base + 100.0, base + 110.0, Some(f), 2, None));
        vals.push((id_n, Some(1.0)));
        vals2.push((id_n, Some(2.0 * f as f64)));
        id_n += 1;
        acts.push(act(id_n, "two", base + 200.0, base + 230.0 + f as f64, Some(f), 2, None));
        vals.push((id_n, Some(5.0 + f as f64)));
        id_n += 1;
    }
    acts.push(act(id_n, "three", 4500.0, 4507.0, Some(4), 3, None));
    vals.push((id_n, Some(0.0)));
    id_n += 1;
    acts.push(act(id_n, "x", 9000.0, 9001.0, None, 1, None)); // outside any frame: ignored
    vals.push((id_n, Some(1000.0)));
    st.insert_actions(id, &acts).unwrap();
    st.insert_action_values(id, K, &vals, true).unwrap();
    st.insert_action_values(id, K2, &vals2, false).unwrap();
    (st, id)
}

fn pass2_frame(f: u32) -> (f64, f64) {
    let (d1, d2) = (10.0, 30.0 + f as f64);
    let (v1, v2) = (1.0, 5.0 + f as f64);
    (d1 + d2, (d1 * v1 + d2 * v2) / (d1 + d2))
}

#[test]
fn pass_stats_hand_computed() {
    let (st, id) = pass_fixture();
    let k_none = MetricKey { metric_index: 77, sub_index: 0 };
    let keys = [K, K2, k_none];

    let all = st.pass_stats(id, None, &keys).unwrap();
    let labels: Vec<_> = all.iter().map(|p| p.pass.label.as_str()).collect();
    assert_eq!(labels, vec!["one", "two", "three"]); // order_ns order, pass without actions omitted
    assert_eq!(all[0].pass, PassKey { key: 1, label: "one".into(), queue_row: 0, order_ns: 0.0 });

    // pass 1
    assert_stats(&all[0].duration_ns, &ref_stats(vec![10.0, 20.0, 30.0, 40.0, 50.0]));
    assert_eq!(all[0].metrics.len(), 3);
    assert_eq!(all[0].metrics[0].0, K);
    assert_stats(all[0].metrics[0].1.as_ref().unwrap(), &ref_stats(vec![2.0, 3.0, 4.0, 5.0]));
    // K2's rows are sample-derived (not Nsight's): never shown, the five instances are pending; same for k_none
    assert_eq!(all[0].metrics[1], (K2, None));
    assert_eq!(all[0].metrics[2], (k_none, None));
    assert_eq!(all[0].pending, vec![0, 5, 5]);
    // literal check of one hand computation: durations 10..50
    let d = &all[0].duration_ns;
    assert!(close(d.mean, 30.0) && close(d.median, 30.0) && close(d.p5, 12.0) && close(d.p95, 48.0));
    assert!(close(d.cv, 200f64.sqrt() / 30.0));

    // pass 2: two actions per frame → summed durations; no metric value (Nsight's value over two actions is not a
    // mean of theirs, and a pass has one action per frame by construction)
    let (durs, _vs): (Vec<f64>, Vec<f64>) = (0..5).map(pass2_frame).unzip();
    assert_stats(&all[1].duration_ns, &ref_stats(durs.clone()));
    assert_eq!(all[1].metrics[0], (K, None));
    assert_eq!(all[1].metrics[1], (K2, None));
    assert_eq!(all[1].pending, vec![0, 0, 0]);

    // pass 3: single frame, value 0 → cv 0
    let p3 = &all[2];
    assert_stats(&p3.duration_ns, &ref_stats(vec![7.0]));
    let m3 = p3.metrics[0].1.unwrap();
    assert_eq!((m3.n, m3.mean, m3.cv), (1, 0.0, 0.0));

    // frame range 1..=3 (inclusive)
    let r = st.pass_stats(id, Some((1, 3)), &keys).unwrap();
    assert_eq!(r.len(), 2);
    assert_stats(&r[0].duration_ns, &ref_stats(vec![20.0, 30.0, 40.0]));
    assert_stats(r[0].metrics[0].1.as_ref().unwrap(), &ref_stats(vec![2.0, 3.0, 4.0]));
    assert_stats(&r[1].duration_ns, &ref_stats(durs[1..4].to_vec()));
    assert_eq!(r[1].metrics[0], (K, None));

    // frame 0 only: pass 1 has no K value there
    let r = st.pass_stats(id, Some((0, 0)), &[K]).unwrap();
    assert_eq!(r[0].duration_ns.n, 1);
    assert_eq!(r[0].metrics, vec![(K, None)]);

    // no keys
    let r = st.pass_stats(id, None, &[]).unwrap();
    assert_eq!(r.len(), 3);
    assert!(r[0].metrics.is_empty());
    // empty range
    assert!(st.pass_stats(id, Some((10, 20)), &keys).unwrap().is_empty());
}

#[test]
fn pass_frame_values_per_frame() {
    let (st, id) = pass_fixture();
    // pass 2 has two actions per frame: durations summed, no value (and nothing pending)
    let v = st.pass_frame_values(id, 2, Some(K), None).unwrap();
    assert_eq!(v.len(), 5);
    for (f, pv) in v.iter().enumerate() {
        let (d, _) = pass2_frame(f as u32);
        assert_eq!(pv.frame, f as u32);
        assert_eq!(pv.action_id, 3 * f as u32 + 1);
        assert!(close(pv.duration_ns, d));
        assert!(pv.value.is_none() && !pv.pending);
    }
    // K2's rows are sample-derived: pending until Nsight's values are stored
    let v = st.pass_frame_values(id, 1, Some(K2), Some((0, 0))).unwrap();
    assert!(v[0].value.is_none() && v[0].pending);
    let v = st.pass_frame_values(id, 1, Some(K), Some((0, 1))).unwrap();
    assert_eq!(
        v,
        vec![
            PassFrameValue { frame: 0, action_id: 0, duration_ns: 10.0, value: None, pending: false },
            PassFrameValue { frame: 1, action_id: 3, duration_ns: 20.0, value: Some(2.0), pending: false },
        ]
    );
    let v = st.pass_frame_values(id, 1, None, Some((2, 2))).unwrap();
    assert_eq!(v, vec![PassFrameValue { frame: 2, action_id: 6, duration_ns: 30.0, value: None, pending: false }]);
    assert!(st.pass_frame_values(id, 4, Some(K), None).unwrap().is_empty());
}

/// A precise time selection (`window`, `[t0, t1)` ns) keeps the actions overlapping it, whole.
#[test]
fn pass_stats_time_window() {
    let (st, id) = pass_fixture();
    // [1005, 1105): frame 1's pass 1 [1000, 1020) and pass 2's first action [1100, 1110)
    let r = st.pass_stats_in(id, None, Some((1005.0, 1105.0)), &[K]).unwrap();
    let labels: Vec<_> = r.iter().map(|p| p.pass.label.as_str()).collect();
    assert_eq!(labels, vec!["one", "two"]);
    assert_stats(&r[0].duration_ns, &ref_stats(vec![20.0]));
    assert_stats(r[0].metrics[0].1.as_ref().unwrap(), &ref_stats(vec![2.0]));
    // one action of pass 2 in that frame overlaps: its whole duration and Nsight's value over it
    assert_stats(&r[1].duration_ns, &ref_stats(vec![10.0]));
    assert_stats(r[1].metrics[0].1.as_ref().unwrap(), &ref_stats(vec![1.0]));
    // touching ends do not overlap
    assert!(st.pass_stats_in(id, None, Some((1020.0, 1100.0)), &[K]).unwrap().is_empty());
    // the frame filter still applies
    assert!(st.pass_stats_in(id, Some((2, 4)), Some((1005.0, 1105.0)), &[K]).unwrap().is_empty());
    // no / empty window = the frame filter alone
    assert_eq!(st.pass_stats_in(id, Some((1, 3)), None, &[K]).unwrap(), st.pass_stats(id, Some((1, 3)), &[K]).unwrap());
    assert_eq!(st.pass_stats_in(id, None, Some((5.0, 5.0)), &[K]).unwrap(), st.pass_stats(id, None, &[K]).unwrap());
    // per frame: pass 1 in frames 2 [2000, 2030) and 3 [3000, 3040)
    let v = st.pass_frame_values_in(id, 1, Some(K), None, Some((1500.0, 3005.0))).unwrap();
    assert_eq!(v.iter().map(|x| (x.frame, x.value)).collect::<Vec<_>>(), vec![(2, Some(3.0)), (3, Some(4.0))]);
}

#[test]
fn delete_trace_removes_all_rows() {
    let tables = [
        "traces", "frames", "queues", "markers", "actions", "passes", "contexts", "metrics", "samples", "action_values",
        "queue_ranges", "api_events",
    ];
    let mut st = Store::open_in_memory().unwrap();
    let mut ids = Vec::new();
    for name in ["keep", "drop"] {
        let id = st.create_trace(&meta(name)).unwrap();
        st.insert_frames(id, &[Frame { index: 0, start_ns: 0.0, end_ns: 1.0 }]).unwrap();
        st.insert_queues(id, &[Queue { device_index: 0, queue_index: 0, row: 0, kind: "g".into(), name: "q".into() }]).unwrap();
        st.insert_markers(
            id,
            &[Marker { id: 0, queue_row: 0, parent: None, depth: 0, name: "m".into(), start_ns: 0.0, end_ns: 1.0, frame: None }],
        )
        .unwrap();
        st.insert_actions(id, &[act(0, "a", 0.0, 1.0, Some(0), 0, Some(0))]).unwrap();
        st.insert_passes(id, &[PassKey { key: 0, label: "p".into(), queue_row: 0, order_ns: 0.0 }]).unwrap();
        st.insert_contexts(
            id,
            &[ContextRange { process_name: "p".into(), pid: None, is_target: true, start_ns: 0.0, end_ns: 1.0 }],
        )
        .unwrap();
        st.insert_metrics(
            id,
            &[MetricInfo {
                key: K,
                name: "n".into(),
                full_id: "f".into(),
                category: "c".into(),
                description: "d".into(),
                value_type: None,
                max_value: None,
                has_series: false,
                has_values: false,
            }],
        )
        .unwrap();
        st.insert_samples(id, K, &[(0.0, 1.0, 1.0)]).unwrap();
        st.derive_action_values(id, K).unwrap();
        st.insert_ranges(id, &[range(0, RangeKind::Submit, 0, "vkQueueSubmit (0)", None, 0.0, 1.0)]).unwrap();
        st.insert_api_events(id, &[ev(0, "action", Some(0), None, Some(0.0))]).unwrap();
        st.mark_trace_complete(id).unwrap();
        ids.push(id);
    }
    for t in tables {
        assert_eq!(count(&st, t, ids[1]), 1, "{t}");
    }
    st.delete_trace(ids[1]).unwrap();
    for t in tables {
        assert_eq!(count(&st, t, ids[1]), 0, "{t}");
        assert_eq!(count(&st, t, ids[0]), 1, "{t}");
    }
    assert_eq!(st.list_traces().unwrap().len(), 1);
    assert!(st.trace_detail(ids[1]).is_err());
}

#[test]
fn pass_stats_single_action_per_frame() {
    // Every pass has at most one action per frame: exercises the ungrouped fast path.
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("fast")).unwrap();
    st.insert_passes(id, &[PassKey { key: 1, label: "one".into(), queue_row: 0, order_ns: 0.0 }]).unwrap();
    let acts: Vec<Action> = (0..5u32).map(|f| act(f, "one", f as f64 * 100.0, f as f64 * 100.0 + 10.0 + f as f64, Some(f), 1, None)).collect();
    st.insert_actions(id, &acts).unwrap();
    st.insert_action_values(id, K, &[(0, None), (1, Some(2.0)), (2, Some(3.0)), (3, Some(7.0)), (4, Some(5.0))], true).unwrap();
    st.insert_action_values(id, K2, &[(0, Some(1.0)), (1, None), (2, None), (3, None), (4, None)], true).unwrap();
    // K2-with-K's-sub-index style cross combinations must not leak: (3, 0) and (4, 1) are not requested.
    st.insert_action_values(id, MetricKey { metric_index: 4, sub_index: 1 }, &[(0, Some(9.0))], true).unwrap();
    let r = st.pass_stats(id, None, &[K, K2]).unwrap();
    assert_eq!(r.len(), 1);
    assert_stats(&r[0].duration_ns, &ref_stats(vec![10.0, 11.0, 12.0, 13.0, 14.0]));
    assert_stats(r[0].metrics[0].1.as_ref().unwrap(), &ref_stats(vec![2.0, 3.0, 7.0, 5.0]));
    assert_stats(r[0].metrics[1].1.as_ref().unwrap(), &ref_stats(vec![1.0]));
    let r = st.pass_stats(id, Some((2, 4)), &[K]).unwrap();
    assert_stats(r[0].metrics[0].1.as_ref().unwrap(), &ref_stats(vec![3.0, 7.0, 5.0]));
}

fn range(id: u32, kind: RangeKind, row: u32, name: &str, debug: Option<&str>, s: f64, e: f64) -> QueueRange {
    QueueRange {
        id,
        kind,
        queue_row: row,
        index: id + 100,
        name: name.into(),
        debug_name: debug.map(str::to_string),
        start_ns: s,
        end_ns: e,
        frame: if s < 50.0 { Some(0) } else { None },
    }
}

fn ev(index: u32, call_type: &str, action: Option<u32>, range: Option<u32>, start: Option<f64>) -> ApiEvent {
    ApiEvent {
        index,
        queue_row: Some(0),
        frame: Some(0),
        function_name: format!("fn{index}"),
        call_type: call_type.into(),
        marker: if index % 2 == 0 { Some(3) } else { None },
        action,
        range,
        start_ns: start,
        end_ns: start.map(|s| s + 1.0),
    }
}

#[test]
fn queue_ranges_round_trip_and_pack() {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("r")).unwrap();
    let other = st.create_trace(&meta("o")).unwrap();
    let ranges = vec![
        range(0, RangeKind::Submit, 0, "vkQueueSubmit2 (0)", None, 0.0, 100.0),
        range(1, RangeKind::CommandBuffer, 0, "VkCommandBuffer (0)", None, 5.0, 95.0),
        range(2, RangeKind::Pipeline, 0, "InterlockColor | VkPipeline", Some("InterlockColor"), 10.0, 40.0),
        range(3, RangeKind::Pipeline, 1, "0x000001ad80729cd0 | VkPipeline", None, 40.0, 60.0),
        range(4, RangeKind::Pipeline, 0, "InterlockColor | VkPipeline", Some("InterlockColor"), 60.0, 70.0),
        range(5, RangeKind::Barrier, 0, "vkCmdPipelineBarrier2 (1)", None, 70.0, 70.0),
        range(6, RangeKind::Sync, 0, "Signal: VkSemaphore=1 Value=122", None, 99.0, 100.0),
    ];
    // inserted in two batches, out of id order
    st.insert_ranges(id, &[ranges[4].clone(), ranges[0].clone(), ranges[6].clone()]).unwrap();
    st.insert_ranges(id, &[ranges[1].clone(), ranges[3].clone(), ranges[2].clone(), ranges[5].clone()]).unwrap();
    st.insert_ranges(other, &ranges[..1]).unwrap();
    assert_eq!(st.ranges(id).unwrap(), ranges);
    assert_eq!(st.ranges(other).unwrap().len(), 1);

    let d = st.trace_detail(id).unwrap();
    let want_names = [
        "vkQueueSubmit2 (0)",
        "VkCommandBuffer (0)",
        "InterlockColor",
        "0x000001ad80729cd0 | VkPipeline",
        "vkCmdPipelineBarrier2 (1)",
        "Signal: VkSemaphore=1 Value=122",
    ];
    assert_eq!(d.range_names, want_names);
    let display = |r: &QueueRange| r.debug_name.clone().unwrap_or_else(|| r.name.clone());
    let packed = st.ranges_packed(id).unwrap();
    let want = pack_ranges(&ranges, |r| d.range_names.iter().position(|n| *n == display(r)).unwrap() as u32);
    assert_eq!(packed, want);
    assert_eq!(packed.len(), ranges.len() * RANGE_RECORD_BYTES);
    // record 4 shares record 2's name index
    let name_at = |i: usize| u32::from_le_bytes(packed[i * 32 + 16..i * 32 + 20].try_into().unwrap());
    assert_eq!(name_at(4), name_at(2));
    let empty = st.create_trace(&meta("e")).unwrap();
    assert!(st.ranges_packed(empty).unwrap().is_empty());
    assert!(st.ranges(empty).unwrap().is_empty());
}

#[test]
fn api_events_pages_and_links() {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("api")).unwrap();
    st.insert_ranges(
        id,
        &[
            range(0, RangeKind::CommandBuffer, 0, "VkCommandBuffer (0)", None, 5.0, 50.0),
            range(1, RangeKind::Pipeline, 0, "P | VkPipeline", Some("P"), 10.0, 40.0),
            range(2, RangeKind::Sync, 1, "signal", None, 60.0, 61.0),
        ],
    )
    .unwrap();
    let events = vec![
        ev(0, "submit", None, None, Some(1.0)),
        ev(1, "generic_rangeless", None, None, None),
        ev(2, "bind_pipeline", None, Some(1), Some(10.0)),
        ev(3, "action", Some(7), None, Some(10.0)),
        ev(4, "action", Some(7), None, Some(10.0)), // batched: same action
        ev(5, "action", Some(8), None, Some(20.0)),
    ];
    st.insert_api_events(id, &events[..4]).unwrap();
    st.insert_api_events(id, &events[4..]).unwrap();
    let other = st.create_trace(&meta("o")).unwrap();
    st.insert_api_events(other, &events[..2]).unwrap();

    assert_eq!(st.trace_detail(id).unwrap().api_event_count, 6);
    let p = st.api_events(id, 0, 500).unwrap();
    assert_eq!((p.total, p.offset), (6, 0));
    assert_eq!(p.events, events);
    let p = st.api_events(id, 2, 3).unwrap();
    assert_eq!(p.events, events[2..5].to_vec());
    assert_eq!(st.api_events(id, 4, 100).unwrap().events, events[4..].to_vec());
    assert!(st.api_events(id, 6, 10).unwrap().events.is_empty());
    assert!(st.api_events(id, 0, 0).unwrap().events.is_empty());
    assert_eq!(st.api_events(other, 0, 10).unwrap().total, 2);

    // action → first linked event; event → action round-trips
    assert_eq!(st.find_api_event(id, Some(7), None).unwrap(), Some(3));
    assert_eq!(st.find_api_event(id, Some(8), Some(1)).unwrap(), Some(5));
    for e in &p.events {
        if let Some(a) = e.action {
            let pos = st.find_api_event(id, Some(a), None).unwrap().unwrap();
            assert_eq!(st.api_events(id, pos, 1).unwrap().events[0].action, Some(a));
        }
    }
    // range: direct link, then fallback to the first timed event inside it on its queue
    assert_eq!(st.find_api_event(id, None, Some(1)).unwrap(), Some(2));
    assert_eq!(st.find_api_event(id, Some(99), Some(1)).unwrap(), Some(2));
    assert_eq!(st.find_api_event(id, None, Some(0)).unwrap(), Some(2));
    assert_eq!(st.find_api_event(id, None, Some(2)).unwrap(), None); // other queue, no event inside
    assert_eq!(st.find_api_event(id, None, Some(42)).unwrap(), None);
    assert_eq!(st.find_api_event(id, Some(99), None).unwrap(), None);
    assert_eq!(st.find_api_event(id, None, None).unwrap(), None);
}

#[test]
fn incomplete_traces_are_hidden_and_deleted() {
    let mut st = Store::open_in_memory().unwrap();
    let done = st.create_trace(&meta("done")).unwrap();
    st.mark_trace_complete(done).unwrap();
    let partial = st.create_trace(&meta("partial")).unwrap();
    st.insert_actions(partial, &[act(0, "a", 0.0, 1.0, None, 0, None)]).unwrap();
    st.insert_api_events(partial, &[ev(0, "action", Some(0), None, Some(0.0))]).unwrap();
    assert_eq!(st.list_traces().unwrap().iter().map(|m| m.id).collect::<Vec<_>>(), vec![done]);
    assert_eq!(st.trace_complete(partial).unwrap(), Some(false));
    assert_eq!(st.trace_complete(9999).unwrap(), None);
    assert!(st.trace_detail(partial).is_ok());
    assert_eq!(st.delete_incomplete_traces().unwrap(), vec![partial]);
    assert_eq!(st.trace_ids().unwrap(), vec![done]);
    assert_eq!(count(&st, "actions", partial), 0);
    assert_eq!(count(&st, "api_events", partial), 0);
    assert!(st.delete_incomplete_traces().unwrap().is_empty());
    assert!(matches!(st.mark_trace_complete(9999), Err(store::Error::TraceNotFound(9999))));
}

/// A database written by schema v1 (before feature 2) opens, keeps its traces as complete and gets the
/// new columns and tables.
#[test]
fn migrates_v1_database() {
    let dir = std::env::temp_dir().join(format!("hodr-profiler-migrate-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("v1.duckdb");
    {
        let c = store::duckdb::Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL);
             INSERT INTO schema_version VALUES (1);
             CREATE SEQUENCE trace_id_seq START 1;
             CREATE TABLE traces (trace_id BIGINT NOT NULL, path VARCHAR NOT NULL, name VARCHAR NOT NULL,
                 imported_at_ms BIGINT NOT NULL, app_name VARCHAR, gpu_name VARCHAR, gpu_clocks VARCHAR,
                 metric_set VARCHAR, sample_interval_ns DOUBLE, warp_sampling_interval UINTEGER,
                 pm_bandwidth_mb UINTEGER, duration_ns DOUBLE NOT NULL, frame_count UINTEGER NOT NULL,
                 action_count UINTEGER NOT NULL, metric_coverage_end_ns DOUBLE, frame_source VARCHAR NOT NULL,
                 warnings VARCHAR NOT NULL);
             CREATE TABLE actions (trace_id BIGINT NOT NULL, id UINTEGER NOT NULL, queue_row UINTEGER NOT NULL,
                 queue_range_index UINTEGER NOT NULL, frame UINTEGER, name VARCHAR NOT NULL, base_name VARCHAR NOT NULL,
                 start_ns DOUBLE NOT NULL, end_ns DOUBLE NOT NULL, pass_key UINTEGER NOT NULL, marker UINTEGER);
             INSERT INTO traces VALUES (nextval('trace_id_seq'), 'C:/t/old.ngfx-gputrace', 'old', 0, NULL, NULL, NULL,
                 NULL, NULL, NULL, NULL, 10.0, 0, 1, NULL, 'api', '[]');
             INSERT INTO actions VALUES (1, 0, 0, 0, NULL, 'vkCmdDraw (3)', 'vkCmdDraw', 0.0, 1.0, 0, NULL);",
        )
        .unwrap();
    }
    {
        let mut st = Store::open(&path).unwrap();
        let v: i32 = st.connection().query_row("SELECT max(version) FROM schema_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, store::SCHEMA_VERSION);
        let list = st.list_traces().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].analysis, AnalysisState::default());
        let a = &st.actions(list[0].id).unwrap()[0];
        assert_eq!((a.label.as_str(), a.pipeline), ("vkCmdDraw", None));
        let d = st.trace_detail(list[0].id).unwrap();
        assert_eq!(d.action_names, vec!["vkCmdDraw"]);
        assert_eq!(d.api_event_count, 0);
        // new imports work on the migrated tables
        let id = st.create_trace(&meta("new")).unwrap();
        let mut b = act(0, "vkCmdDispatch (1)", 0.0, 1.0, None, 0, None);
        b.pipeline = Some(4);
        b.label = "P · vkCmdDispatch".into();
        st.insert_actions(id, &[b.clone()]).unwrap();
        st.insert_ranges(id, &[range(0, RangeKind::Pipeline, 0, "P | VkPipeline", Some("P"), 0.0, 1.0)]).unwrap();
        assert_eq!(st.actions(id).unwrap(), vec![b]);
        assert_eq!(st.list_traces().unwrap().len(), 1);
        st.mark_trace_complete(id).unwrap();
        assert_eq!(st.list_traces().unwrap().len(), 2);
    }
    // reopening a migrated database is a no-op
    let st = Store::open(&path).unwrap();
    assert_eq!(st.list_traces().unwrap().len(), 2);
    drop(st);
    let _ = std::fs::remove_dir_all(&dir);
}

fn rm(name: &str, group: &str, mi: u32) -> ResolvedMetric {
    ResolvedMetric { name: name.into(), group: group.into(), unit: "Throughput %".into(), key: MetricKey { metric_index: mi, sub_index: 0 }, full_id: format!("id{mi}") }
}

fn ss(shader: u32, reasons: &[(u32, u32)]) -> store::ShaderSamples {
    store::ShaderSamples { shader_index: shader, samples: reasons.iter().map(|r| r.1).sum(), reasons: reasons.to_vec() }
}

/// Feature 3 tables and reads on a small hand-made trace.
#[test]
fn breakdown_tables_and_reads() {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("bd")).unwrap();
    st.mark_trace_complete(id).unwrap();
    st.insert_frames(id, &[Frame { index: 0, start_ns: 0.0, end_ns: 100.0 }, Frame { index: 1, start_ns: 100.0, end_ns: 200.0 }]).unwrap();
    let actions = vec![
        act(0, "vkCmdDraw (0)", 10.0, 30.0, Some(0), 1, None),
        act(1, "vkCmdClear (1)", 40.0, 50.0, Some(0), 2, None),
        act(2, "vkCmdDraw (2)", 110.0, 150.0, Some(1), 1, None),
        act(3, "vkCmdDraw (3)", 160.0, 170.0, Some(1), 3, None),
    ];
    st.insert_actions(id, &actions).unwrap();
    st.insert_passes(id, &[PassKey { key: 1, label: "draw".into(), queue_row: 0, order_ns: 10.0 }]).unwrap();

    // empty before analysis
    assert!(st.breakdown_metrics(id).unwrap().is_empty());
    let pb = st.pass_breakdown(id, 1, None).unwrap();
    assert!(pb.metrics.is_empty() && pb.stalls.is_empty() && !pb.mixed && pb.frames_analysed == 0);
    assert_eq!(st.stall_colors_packed(id).unwrap(), vec![NO_STALL; 4]);
    assert_eq!(st.action_stall_bars_packed(id).unwrap().len(), STALL_BARS_HEADER_BYTES);
    assert_eq!(st.trace_meta(id).unwrap().analysis, AnalysisState::default());

    // analysis state round trip, untouched by update_trace_meta
    let state = AnalysisState { state: AnalysisStatus::Partial, frames: 2, window_start_ns: Some(0.0), window_end_ns: Some(200.0), ..Default::default() };
    st.set_analysis_state(id, &state).unwrap();
    let span = |a: f64, b: f64| model::AnalysedSpan { start_ns: a, end_ns: b };
    // the default window is also an analysed window, partial until the state is done
    let expect = AnalysisState { windows: vec![span(0.0, 200.0)], partial: vec![span(0.0, 200.0)], ..state.clone() };
    let mut m = st.trace_meta(id).unwrap();
    assert_eq!(m.analysis, expect);
    m.name = "renamed".into();
    st.update_trace_meta(&m).unwrap();
    assert_eq!(st.list_traces().unwrap()[0].analysis, expect);
    assert!(st.set_analysis_state(9999, &state).is_err());
    // explicit windows: listed merged, partial until their run finishes; the default window stays as it is
    st.record_analysis_window(id, 500.0, 700.0, 1, false).unwrap();
    st.record_analysis_window(id, 650.0, 900.0, 1, true).unwrap();
    st.set_analysis_status(id, AnalysisStatus::Done).unwrap();
    let a = st.trace_meta(id).unwrap().analysis;
    assert_eq!((a.state, a.frames, a.window_start_ns, a.window_end_ns), (AnalysisStatus::Done, 2, Some(0.0), Some(200.0)));
    assert_eq!(a.windows, vec![span(0.0, 200.0), span(500.0, 900.0)]);
    assert_eq!(a.partial, vec![span(0.0, 200.0), span(500.0, 650.0)]);
    // a finished run over the same window marks it done; an unfinished one later keeps it done
    st.record_analysis_window(id, 500.0, 700.0, 1, true).unwrap();
    st.record_analysis_window(id, 500.0, 700.0, 1, false).unwrap();
    st.set_analysis_state(id, &AnalysisState { state: AnalysisStatus::Done, ..state.clone() }).unwrap();
    let a = st.trace_meta(id).unwrap().analysis;
    assert!(a.partial.is_empty(), "{a:?}");
    assert_eq!(st.analysis_window_rows(id).unwrap().len(), 3);
    // back to the single default window for what follows
    st.clear_analysis_windows(id).unwrap();
    st.set_analysis_state(id, &state).unwrap();

    // resolved metrics (replace), stall types, shaders
    st.set_breakdown_metrics(id, &[rm("x", "pipes", 9)]).unwrap();
    let res = vec![rm("SM ALU Pipe Throughput", "pipes", 33), rm("Stalled on Wait", "stalls", 166), rm("Pixel Warps", "occupancy", 181)];
    st.set_breakdown_metrics(id, &res).unwrap();
    assert_eq!(st.breakdown_metrics(id).unwrap(), res);
    let types: Vec<StallType> = (0..3).map(|i| StallType { index: i, name: format!("t{i}"), short_name: format!("T{i}"), color: [0.1, 0.2, 0.3, 1.0] }).collect();
    st.set_stall_types(id, &types).unwrap();
    assert_eq!(st.stall_types(id).unwrap(), types);
    let shaders = vec![
        ShaderInfo { index: 0, name: "main".into(), stage: "fragment".into(), file: "a.frag".into(), pipelines: vec![2], display_name: String::new() },
        ShaderInfo { index: 1, name: "main".into(), stage: "vertex".into(), file: "".into(), pipelines: vec![], display_name: String::new() },
    ];
    st.set_shaders(id, &shaders).unwrap();
    // display names resolved on write: a generic entry point ("main") shows the file, else stays "main"
    let shown: Vec<ShaderInfo> =
        shaders.iter().zip(["a.frag", "main"]).map(|(s, d)| ShaderInfo { display_name: d.into(), ..s.clone() }).collect();
    assert_eq!(st.shaders(id).unwrap(), shown);

    // values for ALU and Wait
    st.insert_action_values(id, res[0].key, &[(0, Some(10.0)), (2, Some(30.0)), (3, Some(50.0))], true).unwrap();
    st.insert_action_values(id, res[1].key, &[(0, Some(1.0)), (2, None)], true).unwrap();
    assert_eq!(st.exact_value_actions(id, res[1].key).unwrap().len(), 2);
    st.insert_samples(id, res[0].key, &[(0.0, 100.0, 5.0), (100.0, 200.0, 7.0)]).unwrap();
    assert_eq!(st.series_extent(id, res[0].key).unwrap(), (2, Some(200.0)));
    assert_eq!(st.series_extent(id, res[1].key).unwrap(), (0, None));

    // stalls: action 0 (shader 0: 60×t2 + 40×t0; shader 1: 10×t1), action 2 mixed (shader 0: 100×t2), action 3 no samples
    let recs = vec![
        store::ActionStallRecord { action_id: 0, mixed: false, shaders: vec![ss(0, &[(2, 60), (0, 40)]), ss(1, &[(1, 10)])] },
        store::ActionStallRecord { action_id: 2, mixed: true, shaders: vec![ss(0, &[(2, 100)])] },
        store::ActionStallRecord { action_id: 3, mixed: false, shaders: vec![] },
    ];
    st.insert_action_stalls(id, &recs).unwrap();
    st.insert_action_stalls(id, &recs[..1]).unwrap(); // already analysed: ignored
    assert_eq!(st.stall_analysed_actions(id).unwrap(), vec![0, 2, 3]);
    assert_eq!(count(&st, "action_stalls", id), 4);

    let pb = st.pass_breakdown(id, 1, None).unwrap();
    assert_eq!((pb.frames_analysed, pb.actions_analysed, pb.mixed, pb.samples), (2, 2, true, 210));
    assert_eq!(pb.metrics.len(), 3);
    let alu = pb.metrics[0].stats.unwrap();
    assert_eq!((alu.n, alu.min, alu.max), (2, 10.0, 30.0));
    assert_eq!(pb.metrics[1].stats.map(|s| s.n), Some(1));
    assert!(pb.metrics[2].stats.is_none());
    assert_eq!(pb.metrics[1].group, "stalls");
    assert_eq!(pb.stalls.len(), 2);
    assert_eq!((pb.stalls[0].shader_index, pb.stalls[0].samples, pb.stalls[0].stage.as_str()), (0, 200, "fragment"));
    assert_eq!(pb.stalls[0].reasons[0].type_index, 2);
    assert!(close(pb.stalls[0].reasons[0].pct, 80.0));
    assert_eq!(pb.stall_types.len(), 3);
    let one = st.pass_breakdown(id, 1, Some((0, 0))).unwrap();
    assert_eq!((one.frames_analysed, one.samples, one.mixed), (1, 110, false));

    let a = st.action_stalls(id, 0).unwrap();
    assert!(a.analysed && !a.mixed);
    assert_eq!(a.samples, 110);
    assert_eq!(a.stalls[1].file, "");
    assert!(close(a.stalls[0].reasons[1].pct, 40.0));
    assert!(!st.action_stalls(id, 1).unwrap().analysed);
    let a3 = st.action_stalls(id, 3).unwrap();
    assert!(a3.analysed && a3.stalls.is_empty());

    // colours: top type per action
    assert_eq!(st.stall_colors_packed(id).unwrap(), vec![2, NO_STALL, 2, NO_STALL]);
    // bars: 3 analysed actions
    let b = st.action_stall_bars_packed(id).unwrap();
    let rec = stall_bar_record_bytes(3);
    assert_eq!(b.len(), STALL_BARS_HEADER_BYTES + 3 * rec);
    let r0 = &b[8..8 + rec];
    assert_eq!(u32::from_le_bytes(r0[4..8].try_into().unwrap()), 110);
    let shares: Vec<u16> = r0[10..].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    assert_eq!(shares, vec![364, 91, 545]);
    assert_eq!(b[8 + rec + 8], 1, "action 2 mixed");

    // category envelopes
    let floats = |b: &[u8]| -> Vec<f32> { b[24..].chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect() };
    // pipes, per action, 2 buckets of 100 ns: lane 1 (ALU) bucket 0 = action 0 (10), bucket 1 = 30 over 40 ns + 50 over 10 ns
    let b = st.category_envelope(id, "pipes", 0.0, 200.0, 2, EnvelopeSource::Action).unwrap();
    assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()), 8);
    let v = floats(&b);
    let at = |bucket: usize, lane: usize| &v[(bucket * 8 + lane) * 3..(bucket * 8 + lane) * 3 + 3];
    assert_eq!(at(0, 1), &[10.0, 10.0, 10.0]);
    assert_eq!(at(1, 1)[0], 30.0);
    assert_eq!(at(1, 1)[2], 50.0);
    assert!((at(1, 1)[1] - 34.0).abs() < 1e-4, "{:?}", at(1, 1));
    assert!(at(0, 0).iter().all(|x| x.is_nan()), "unresolved lane");
    // samples source
    let v = floats(&st.category_envelope(id, "pipes", 0.0, 200.0, 4, EnvelopeSource::Samples).unwrap());
    assert_eq!(v[(8 + 1) * 3 + 1], 5.0);
    assert_eq!(v[(3 * 8 + 1) * 3 + 1], 7.0);
    // stall samples: lanes = stall types, % of each analysed action's samples
    let b = st.category_envelope(id, "stallSamples", 0.0, 200.0, 2, EnvelopeSource::Action).unwrap();
    assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()), 3);
    let v = floats(&b);
    assert!((v[2 * 3 + 1] - 600.0 / 11.0).abs() < 1e-3, "type 2 in bucket 0: {:?}", &v[..9]);
    assert_eq!(&v[9 + 2 * 3..9 + 2 * 3 + 3], &[100.0, 100.0, 100.0]);
    assert_eq!(&v[9..12], &[0.0, 0.0, 0.0]);
    assert!(matches!(st.category_envelope(id, "nope", 0.0, 1.0, 1, EnvelopeSource::Action), Err(store::Error::Invalid(_))));

    // delete removes every feature-3 row
    st.delete_trace(id).unwrap();
    for t in ["breakdown_metrics", "stall_types", "shaders", "analysed_actions", "action_shader_samples", "action_stalls"] {
        assert_eq!(count(&st, t, id), 0, "{t}");
    }
}

/// PM stall metrics (average warps per SM) become stall cycles: value × duration × clock × SMs, summed over the
/// pass's actions per frame; the clock is the action's own "GPC Frequency" value, else the trace median.
#[test]
fn stall_cycles_from_clock() {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("cyc")).unwrap();
    st.mark_trace_complete(id).unwrap();
    st.insert_frames(id, &[Frame { index: 0, start_ns: 0.0, end_ns: 10_000.0 }, Frame { index: 1, start_ns: 10_000.0, end_ns: 20_000.0 }]).unwrap();
    st.insert_actions(
        id,
        &[
            act(0, "vkCmdDispatch (0)", 0.0, 1_000.0, Some(0), 1, None),
            act(1, "vkCmdDispatch (1)", 2_000.0, 5_000.0, Some(0), 1, None),
            act(2, "vkCmdDispatch (2)", 10_000.0, 12_000.0, Some(1), 1, None),
            act(3, "vkCmdCopy (3)", 13_000.0, 14_000.0, Some(1), 2, None),
        ],
    )
    .unwrap();
    st.insert_passes(id, &[PassKey { key: 1, label: "dispatch".into(), queue_row: 0, order_ns: 0.0 }]).unwrap();
    st.set_analysis_state(id, &AnalysisState { state: AnalysisStatus::Done, frames: 2, window_start_ns: Some(0.0), window_end_ns: Some(20_000.0), ..Default::default() }).unwrap();
    let alu = rm("SM ALU Pipe Throughput", "pipes", 33);
    let wait = rm("Stalled on Wait", "stalls", 166);
    let sel = rm("Stalled on Selected", "stalls", 170);
    let clock = ResolvedMetric { name: CLOCK_METRIC.into(), group: CLOCK_GROUP.into(), unit: "Frequency".into(), key: MetricKey { metric_index: 319, sub_index: 0 }, full_id: "gpc__cycles_elapsed.avg.per_second".into() };
    let mut wait_avg = wait.clone();
    wait_avg.unit = "Avg Warps".into();
    st.set_breakdown_metrics(id, &[alu.clone(), wait_avg.clone(), sel.clone()]).unwrap();
    st.insert_action_values(id, alu.key, &[(0, Some(10.0))], true).unwrap();
    st.insert_action_values(id, wait.key, &[(0, Some(2.0)), (1, Some(1.0)), (2, Some(4.0))], true).unwrap();
    st.insert_action_values(id, sel.key, &[(0, Some(1.0))], true).unwrap();

    // analysed before the clock existed: warps, duration-weighted, as before; no elapsed cycles
    let s = st.stall_scale(id).unwrap();
    assert_eq!((s.sm_count, s.clock_mhz, s.cycle_unit.as_str(), s.rate_factor), (Some(170), None, UNIT_WARPS, 1.0));
    let pb = st.pass_breakdown(id, 1, None).unwrap();
    assert!(pb.elapsed_cycles.is_none() && !pb.stall_scale.has_cycles());
    assert_eq!(pb.metrics[1].unit, "Avg Warps");
    let w = pb.metrics[1].stats.unwrap();
    assert!(close(w.min, 1.25) && close(w.max, 4.0), "{w:?}"); // frame 0: (2×1000 + 1×3000) / 4000

    // clock imported for actions 0 (2000 MHz) and 2 (1000 MHz); action 1 falls back to the median (1500)
    st.set_breakdown_metrics(id, &[alu.clone(), wait_avg, sel.clone(), clock.clone()]).unwrap();
    st.insert_action_values(id, clock.key, &[(0, Some(2000.0)), (1, None), (2, Some(1000.0))], true).unwrap();
    let s = st.stall_scale(id).unwrap();
    assert_eq!((s.sm_count, s.clock_mhz, s.cycle_unit.as_str(), s.rate_unit.as_str()), (Some(170), Some(1500.0), UNIT_CYCLES, UNIT_CYCLES_PER_US));
    let pb = st.pass_breakdown(id, 1, None).unwrap();
    assert_eq!(pb.metrics.len(), 3, "the clock is not a breakdown section");
    assert_eq!(pb.stall_scale, s);
    let names: Vec<(&str, &str)> = pb.metrics.iter().map(|m| (m.name.as_str(), m.unit.as_str())).collect();
    assert_eq!(names, [("SM ALU Pipe Throughput", "Throughput %"), ("Stalled on Wait", "cycles"), ("Stalled on Selected", "cycles")]);
    // frame 0: 2.0 × 1 µs × 2000 + 1.0 × 3 µs × 1500 = 8500 per SM; frame 1: 4.0 × 2 µs × 1000 = 8000 per SM
    let w = pb.metrics[1].stats.unwrap();
    assert_eq!(w.n, 2);
    assert!(close(w.max, 8500.0 * 170.0) && close(w.min, 8000.0 * 170.0), "{w:?}");
    assert_eq!(model::stall_cycles(2.0, 1000.0, 2000.0, 170.0) + model::stall_cycles(1.0, 3000.0, 1500.0, 170.0), 8500.0 * 170.0);
    let i = pb.metrics[2].stats.unwrap();
    assert!(i.n == 1 && close(i.median, 2000.0 * 170.0), "{i:?}");
    assert!(close(pb.metrics[0].stats.unwrap().median, 10.0), "other metrics unchanged");
    // elapsed SM-cycles of the actions holding stall values: frame 0 (1 × 2000 + 3 × 1500), frame 1 (2 × 1000)
    let e = pb.elapsed_cycles.unwrap();
    assert!(e.n == 2 && close(e.max, 6500.0 * 170.0) && close(e.min, 2000.0 * 170.0), "{e:?}");
    let one = st.pass_breakdown(id, 1, Some((1, 1))).unwrap();
    assert!(close(one.metrics[1].stats.unwrap().median, 8000.0 * 170.0));

    // per-shader estimate: PM cycles of a reason over the stall-analysed actions (0 and 2; action 1 has no
    // profiler samples) × the shader's share of that reason's samples; LGSB has no PM metric in this trace
    let types: Vec<StallType> = ["WAIT", "SELECT", "LGSB"]
        .iter()
        .enumerate()
        .map(|(i, s)| StallType { index: i as u32, name: s.to_string(), short_name: s.to_string(), color: [0.5; 4] })
        .collect();
    st.set_stall_types(id, &types).unwrap();
    st.insert_action_stalls(
        id,
        &[
            store::ActionStallRecord { action_id: 0, mixed: false, shaders: vec![ss(0, &[(0, 30), (1, 5), (2, 7)]), ss(1, &[(0, 10)])] },
            store::ActionStallRecord { action_id: 2, mixed: false, shaders: vec![ss(0, &[(0, 20)])] },
        ],
    )
    .unwrap();
    let pb = st.pass_breakdown(id, 1, None).unwrap();
    let est = |pb: &[ShaderStalls], shader: u32, t: u32| {
        pb.iter().find(|s| s.shader_index == shader).unwrap().reasons.iter().find(|r| r.type_index == t).unwrap().est_cycles
    };
    // Wait over actions 0 + 2: (2.0 × 1 µs × 2000 + 4.0 × 2 µs × 1000) × 170 = 12000 × 170; shader 0 has 50 of 60 samples
    assert!(close(est(&pb.stalls, 0, 0).unwrap(), 10_000.0 * 170.0), "{:?}", pb.stalls);
    assert!(close(est(&pb.stalls, 1, 0).unwrap(), 2_000.0 * 170.0));
    assert!(close(est(&pb.stalls, 0, 1).unwrap(), 2_000.0 * 170.0), "Selected: all its samples in shader 0");
    assert_eq!(est(&pb.stalls, 0, 2), None, "no PM counterpart in this trace: sample share only");
    // one action: its own clock (2000 MHz), Wait 2.0 × 1 µs × 2000 × 170 split 30 / 10
    let a = st.action_stalls(id, 0).unwrap();
    assert_eq!((a.stall_scale.clock_mhz, a.stall_scale.cycle_unit.as_str()), (Some(2000.0), UNIT_CYCLES));
    assert!(close(est(&a.stalls, 0, 0).unwrap(), 3_000.0 * 170.0) && close(est(&a.stalls, 1, 0).unwrap(), 1_000.0 * 170.0));
    assert!(!st.action_stalls(id, 3).unwrap().analysed);

    // pipes as busy SM-cycles: ALU 10% on action 0 (1 µs at 2000 MHz) → 0.1 × 2000 × 170
    assert_eq!(pb.pipe_cycles.len(), 1);
    let p = &pb.pipe_cycles[0];
    assert_eq!((p.label.as_str(), p.kind.as_str()), ("ALU", "issued"));
    assert!(close(p.busy_cycles, 200.0 * 170.0), "{p:?}");

    // a time range: Nsight's value of each metric over the whole range (docs/ALL_METRICS.md "Nsight-exact values");
    // pending until stored, never integrated from the series meanwhile
    st.insert_samples(id, clock.key, &[(0.0, 1000.0, 2000.0), (1000.0, 2000.0, 1000.0)]).unwrap();
    st.insert_samples(id, wait.key, &[(0.0, 1000.0, 2.0), (1000.0, 2000.0, 2.0)]).unwrap();
    let r = st.range_stall_cycles(id, 0.0, 2000.0).unwrap();
    assert_eq!(r.pending, 4, "{r:?}");
    assert!(r.elapsed_sm_cycles.is_none() && r.stalls.is_empty());
    // [0, 2 µs): GPC Frequency 1500 MHz, Wait 2 warps, Selected 0.5, ALU 50 %
    for (k, v) in [(clock.key, 1500.0), (wait.key, 2.0), (sel.key, 0.5), (alu.key, 50.0)] {
        st.store_metric_range_values(id, k.metric_index, k.sub_index, &[(0.0, 2000.0, Some(v))]).unwrap();
    }
    let r = st.range_stall_cycles(id, 0.0, 2000.0).unwrap();
    assert_eq!(r.pending, 0);
    assert_eq!((r.covered_ns, r.sm_count, r.cycle_unit.as_str()), (2000.0, Some(170), UNIT_CYCLES));
    assert!(close(r.elapsed_sm_cycles.unwrap(), 3000.0 * 170.0), "{r:?}");
    assert_eq!(r.stalls.len(), 1);
    assert!(close(r.stalls[0].cycles, 2.0 * 3000.0 * 170.0) && r.stalls[0].label == "Wait");
    assert!(close(r.issuing_cycles.unwrap(), 0.5 * 3000.0 * 170.0));
    assert!(close(r.pipes[0].busy_cycles, 0.5 * 3000.0 * 170.0) && close(r.pipes[0].pct_of_elapsed.unwrap(), 50.0));
    // another range is its own Nsight value (not a share of a stored one)
    assert!(st.range_stall_cycles(id, 500.0, 1000.0).unwrap().pending > 0);
    for (k, v) in [(clock.key, 2000.0), (wait.key, 2.0), (sel.key, 1.0), (alu.key, 50.0)] {
        st.store_metric_range_values(id, k.metric_index, k.sub_index, &[(500.0, 1000.0, Some(v))]).unwrap();
    }
    let half = st.range_stall_cycles(id, 500.0, 1000.0).unwrap();
    assert!(close(half.elapsed_sm_cycles.unwrap(), 0.5 * 2000.0 * 170.0) && half.covered_ns == 500.0, "{half:?}");
    assert!(st.range_stall_cycles(id, 5.0, 5.0).is_err());
    // Nsight has no value outside the data: no cycles
    for k in [clock.key, wait.key, sel.key, alu.key] {
        st.store_metric_range_values(id, k.metric_index, k.sub_index, &[(50_000.0, 60_000.0, None)]).unwrap();
    }
    let out = st.range_stall_cycles(id, 50_000.0, 60_000.0).unwrap();
    assert!(out.pending == 0 && out.elapsed_sm_cycles.is_none(), "outside the data: {out:?}");

    // a slice of every instance: each counts over its slice's span with Nsight's values there
    let whole = st.pass_breakdown_slice(id, 1, None, None, Some((0.0, 1.0))).unwrap();
    assert!(whole.clipped_spans.is_empty() && whole.pending == 0, "the whole instance is no slice");
    assert_eq!(whole, st.pass_breakdown(id, 1, None).unwrap());
    let all = st.pass_breakdown_slice(id, 1, None, None, Some((0.25, 0.5))).unwrap();
    assert_eq!(all.clipped_spans, [(250.0, 500.0), (2_750.0, 3_500.0), (10_500.0, 11_000.0)], "one span per instance, every frame");
    assert_eq!((all.pending, all.pending_lanes.len()), (12, 4), "4 inputs × 3 spans pending");
    // action 1 alone (the window keeps only it): [2, 5 µs) → [2.75, 3.5 µs)
    for (k, v) in [(clock.key, 1000.0), (wait.key, 3.0), (sel.key, 0.5), (alu.key, 20.0)] {
        st.store_metric_range_values(id, k.metric_index, k.sub_index, &[(2_750.0, 3_500.0, Some(v))]).unwrap();
    }
    assert_eq!(st.pass_breakdown_slice(id, 1, None, None, Some((0.25, 0.5))).unwrap().pending, 8, "the other two spans");
    let cut = st.pass_breakdown_slice(id, 1, None, Some((2_000.0, 5_000.0)), Some((0.25, 0.5))).unwrap();
    assert_eq!((cut.clipped_spans.as_slice(), cut.pending), ([(2_750.0, 3_500.0)].as_slice(), 0));
    assert_eq!(cut.stall_scale.clock_mhz, Some(1000.0), "the slice's own clock");
    // Wait 3.0 × 0.75 µs × 1000 MHz × 170 (not the whole instance's 1.0 × 3 µs)
    let w = cut.metrics[1].stats.unwrap();
    assert!(w.n == 1 && close(w.median, 2250.0 * 170.0), "{w:?}");
    assert!(close(cut.elapsed_cycles.unwrap().median, 750.0 * 170.0));
    assert!(close(cut.metrics[0].stats.unwrap().median, 20.0));
    assert!(close(cut.pipe_cycles[0].busy_cycles, 0.2 * 750.0 * 170.0), "{:?}", cut.pipe_cycles);
    assert_eq!(cut.frames_analysed, 1);
    assert_eq!(st.exact_missing_ranges(id, wait.key.metric_index, 0, &all.clipped_spans).unwrap(), [(250.0, 500.0), (10_500.0, 11_000.0)]);
    assert_eq!(model::pass_slice((-1.0, 2.0)), None);
    assert_eq!(model::pass_slice((0.5, 0.5)), None);
    assert_eq!(model::pass_slice((0.2, 1.5)), Some((0.2, 1.0)));

    // timeline: the stalls lanes become cycles per µs at the median clock × SMs
    let lane = category("stalls").unwrap().lanes.iter().position(|l| l.metric == "Stalled on Wait").unwrap();
    let b = st.category_envelope(id, "stalls", 10_000.0, 12_000.0, 1, EnvelopeSource::Action).unwrap();
    let v: Vec<f32> = b[24..].chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
    assert!(((v[lane * 3 + 1] as f64) - 4.0 * 1500.0 * 170.0).abs() < 1.0, "{}", v[lane * 3 + 1]);
    let p = st.category_envelope(id, "pipes", 0.0, 1_000.0, 1, EnvelopeSource::Action).unwrap();
    let pv: Vec<f32> = p[24..].chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
    assert_eq!(pv[3 + 1], 10.0, "other categories unscaled");

    // unknown GPU: cycles per SM
    let mut m = st.trace_meta(id).unwrap();
    m.gpu_name = Some("Some Future GPU".into());
    st.update_trace_meta(&m).unwrap();
    let pb = st.pass_breakdown(id, 1, None).unwrap();
    assert_eq!((pb.stall_scale.sm_count, pb.metrics[1].unit.as_str()), (None, UNIT_CYCLES_PER_SM));
    assert!(close(pb.metrics[1].stats.unwrap().max, 8500.0));
    assert_eq!(st.stall_scale(id).unwrap().rate_unit, UNIT_CYCLES_PER_US_PER_SM);
    assert!(st.stall_scale(9999).is_err());
}

/// Ratio breakdown metrics (threads per warp, hit rates, latencies): Nsight's 0 for "no warps / requests
/// in this range" is not averaged into envelopes, and a v4 store's stored zeros become "no value".
#[test]
fn ratio_metric_zeros_are_no_data() {
    let dir = std::env::temp_dir().join(format!("hodr-profiler-ratio-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("v4.duckdb");
    let active = rm("Active Threads Per Warp", "divergence", 119);
    let alu = rm("SM ALU Pipe Throughput", "pipes", 33);
    let id;
    {
        let mut st = Store::open(&path).unwrap();
        id = st.create_trace(&meta("ratio")).unwrap();
        st.mark_trace_complete(id).unwrap();
        st.insert_frames(id, &[Frame { index: 0, start_ns: 0.0, end_ns: 100.0 }]).unwrap();
        st.insert_actions(id, &[act(0, "vkCmdClear (0)", 0.0, 50.0, Some(0), 1, None), act(1, "vkCmdDraw (1)", 50.0, 100.0, Some(0), 1, None)])
            .unwrap();
        st.set_breakdown_metrics(id, &[alu.clone(), active.clone()]).unwrap();
        // zeros as an older analysis stored them
        st.insert_action_values(id, active.key, &[(0, Some(0.0)), (1, Some(21.0))], true).unwrap();
        st.insert_action_values(id, alu.key, &[(0, Some(0.0)), (1, Some(40.0))], true).unwrap();
        st.insert_samples(id, active.key, &[(0.0, 50.0, 0.0), (50.0, 75.0, 20.0), (75.0, 100.0, 0.0)]).unwrap();
        st.insert_samples(id, alu.key, &[(0.0, 50.0, 0.0), (50.0, 100.0, 40.0)]).unwrap();
        assert!(st.is_ratio_key(id, active.key).unwrap() && !st.is_ratio_key(id, alu.key).unwrap());

        // envelopes skip the ratio's zeros (samples and actions), not the throughput's
        let floats = |b: &[u8]| -> Vec<f32> { b[24..].chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect() };
        let v = floats(&st.category_envelope(id, "divergence", 0.0, 100.0, 1, EnvelopeSource::Samples).unwrap());
        assert_eq!(&v[0..3], &[20.0, 20.0, 20.0], "active threads lane");
        let v = floats(&st.category_envelope(id, "divergence", 0.0, 100.0, 1, EnvelopeSource::Action).unwrap());
        assert_eq!(&v[0..3], &[21.0, 21.0, 21.0]);
        let v = floats(&st.category_envelope(id, "pipes", 0.0, 100.0, 1, EnvelopeSource::Action).unwrap());
        assert_eq!(&v[3..6], &[0.0, 20.0, 40.0], "ALU lane keeps its zero");
        let e = st.series_envelope(id, active.key, 0.0, 100.0, 2).unwrap();
        assert_eq!((e.t.len(), e.t[0], e.mean[0]), (1, 50.0, 20.0), "only the second bucket has data: {e:?}");
        let e = st.series_envelope(id, alu.key, 0.0, 100.0, 1).unwrap();
        assert_eq!(e.mean, vec![20.0]);
        st.connection().execute_batch("UPDATE schema_version SET version = 4").unwrap();
    }
    // v4 → v5: the ratio's stored zero becomes "no value"; the pass value is then the draw's alone
    let st = Store::open(&path).unwrap();
    let v: i32 = st.connection().query_row("SELECT max(version) FROM schema_version", [], |r| r.get(0)).unwrap();
    assert_eq!(v, store::SCHEMA_VERSION);
    let nulls = |k: MetricKey| -> i64 {
        st.connection()
            .query_row("SELECT count(*) FROM action_values WHERE metric_index = ? AND value IS NULL", [k.metric_index], |r| r.get(0))
            .unwrap()
    };
    assert_eq!((nulls(active.key), nulls(alu.key)), (1, 0));
    let pb = st.pass_breakdown(id, 1, None).unwrap();
    let a = pb.metrics.iter().find(|m| m.name == active.name).and_then(|m| m.stats).unwrap();
    assert_eq!((a.n, a.median), (1, 21.0));
    let t = pb.metrics.iter().find(|m| m.name == alu.name).and_then(|m| m.stats).unwrap();
    assert_eq!(t.median, 20.0, "duration-weighted with the clear's 0");
    drop(st);
    let _ = std::fs::remove_dir_all(&dir);
}

fn occ_rec(shader: u32, next: u64, end: f64, nonzero: u64, peak: f64) -> store::ShaderOccupancyRecord {
    store::ShaderOccupancyRecord {
        shader_index: shader,
        device_index: 0,
        key: MetricKey { metric_index: 300 + shader, sub_index: 1 },
        name: format!("s{shader}_0x00ff"),
        full_id: format!("GPUTrace.PCSampler.tpc__warps_active_shader_node_device-0-shader-{shader}.avg.pct_of_peak_sustained_elapsed"),
        max_warps: 48.0,
        next_offset: next,
        checked_end_ns: end,
        nonzero,
        peak_pct: peak,
    }
}

/// "Shaders in flight": resumable per-shader progress rows, non-zero samples only, the shader list, the
/// envelope with lane ids and the per-range summary; deleted with the trace.
#[test]
fn shader_occupancy_tables_and_reads() {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("occ")).unwrap();
    st.set_shaders(
        id,
        &[
            ShaderInfo { index: 4, name: "gather_far".into(), stage: "compute".into(), file: "dof.slang".into(), pipelines: vec![], display_name: String::new() },
            ShaderInfo { index: 9, name: "frag".into(), stage: "fragment".into(), file: String::new(), pipelines: vec![], display_name: String::new() },
        ],
    )
    .unwrap();
    assert_eq!(st.occupancy_coverage(id).unwrap(), None);
    let empty = st.category_envelope(id, SHADERS_CATEGORY, 0.0, 100.0, 10, EnvelopeSource::Samples).unwrap();
    assert_eq!((u32::from_le_bytes(empty[0..4].try_into().unwrap()), empty.len()), (0, CATEGORY_ENVELOPE_HEADER_BYTES), "no lanes before analysis");
    // shader 4: first page [0, 50) then a resumed page [50, 100); zeros are dropped
    st.set_shader_occupancy(id, &occ_rec(4, 5, 50.0, 2, 80.0), &[(0.0, 10.0, 0.0), (10.0, 20.0, 80.0), (20.0, 30.0, 40.0)]).unwrap();
    st.set_shader_occupancy(id, &occ_rec(4, 10, 100.0, 3, 80.0), &[(60.0, 70.0, 20.0)]).unwrap();
    // shader 9 resident at the end, shader 2 read but never resident (recorded as empty)
    st.set_shader_occupancy(id, &occ_rec(9, 10, 100.0, 1, 50.0), &[(90.0, 100.0, 50.0)]).unwrap();
    st.set_shader_occupancy(id, &occ_rec(2, 10, 100.0, 0, 0.0), &[(0.0, 100.0, 0.0)]).unwrap();
    let state = st.shader_occupancy_state(id).unwrap();
    assert_eq!(state.iter().map(|s| (s.shader_index, s.next_offset, s.nonzero)).collect::<Vec<_>>(), vec![(2, 10, 0), (4, 10, 3), (9, 10, 1)]);
    assert_eq!(state[1], occ_rec(4, 10, 100.0, 3, 80.0), "one row per shader, replaced");
    assert_eq!(count(&st, "shader_occupancy_samples", id), 4);
    assert_eq!(st.occupancy_coverage(id).unwrap(), Some((0.0, 100.0)));
    let shaders = st.occupancy_shaders(id).unwrap();
    assert_eq!(shaders.len(), 2, "only resident shaders");
    assert_eq!(
        (shaders[0].shader_index, shaders[0].name.as_str(), shaders[0].metric_name.as_str(), shaders[0].stage.as_str(), shaders[0].file.as_str(), shaders[0].peak_pct),
        (4, "gather_far", "s4_0x00ff", "compute", "dof.slang", 80.0),
        "the shader catalog's display name, the metric name with its hash apart"
    );
    // envelope over [0, 100) in 10 buckets: lanes 4 and 9 (ids appended)
    let b = st.category_envelope(id, SHADERS_CATEGORY, 0.0, 100.0, 10, EnvelopeSource::Action).unwrap();
    assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()), 2);
    assert_eq!(b.len(), CATEGORY_ENVELOPE_HEADER_BYTES + 10 * 2 * 12 + 2 * SHADER_LANE_ID_BYTES);
    let ids: Vec<u32> = b[b.len() - 8..].chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    assert_eq!(ids, vec![4, 9]);
    let v: Vec<f32> = b[24..24 + 240].chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
    let mean = |bk: usize, l: usize| v[(bk * 2 + l) * 3 + 1];
    assert_eq!((mean(0, 0), mean(1, 0), mean(2, 0), mean(6, 0), mean(9, 1), mean(9, 0)), (0.0, 80.0, 40.0, 20.0, 50.0, 0.0));
    // a range past the coverage: NaN there, and a range with nobody resident has no lanes
    let b = st.category_envelope(id, SHADERS_CATEGORY, 50.0, 150.0, 2, EnvelopeSource::Samples).unwrap();
    let v: Vec<f32> = b[24..24 + 2 * 2 * 12].chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
    assert!(!v[1].is_nan() && v[6..].iter().all(|x| x.is_nan()));
    let b = st.category_envelope(id, SHADERS_CATEGORY, 30.0, 60.0, 3, EnvelopeSource::Samples).unwrap();
    assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()), 0);
    // summary over [0, 100): shader 4 mean (80 + 40 + 20) × 10 / 100 = 14 %, present 30 ns; shader 9 5 %
    let f = st.shaders_in_flight(id, 0.0, 100.0).unwrap();
    assert_eq!(f.covered_ns, 100.0);
    assert_eq!(f.shaders.iter().map(|s| (s.shader_index, s.mean_pct, s.max_pct, s.present_ns)).collect::<Vec<_>>(), vec![(4, 14.0, 80.0, 30.0), (9, 5.0, 50.0, 10.0)]);
    assert!(close(f.shaders[0].max_warps_per_sm, 38.4) && close(f.total_pct, 19.0));
    assert!(st.shaders_in_flight(id, 5.0, 5.0).is_err());
    // deleted with the trace
    st.delete_trace(id).unwrap();
    assert_eq!((count(&st, "shader_occupancy", id), count(&st, "shader_occupancy_samples", id)), (0, 0));
}

// ------------------------------------------------------------------------------------------------
// v8: display names, pass labels from shaders, analysis warnings
// ------------------------------------------------------------------------------------------------

fn occ_metric(mi: u32, shader: u32, name: &str) -> MetricInfo {
    MetricInfo {
        key: MetricKey { metric_index: mi, sub_index: 0 },
        name: name.into(),
        full_id: format!("GPUTrace.PCSampler.tpc__warps_active_shader_node_device-0-shader-{shader}.avg.per_cycle_elapsed"),
        category: SHADER_OCCUPANCY_CATEGORY.into(),
        description: String::new(),
        value_type: None,
        max_value: Some(48.0),
        has_series: false,
        has_values: false,
    }
}

fn shader(index: u32, name: &str, stage: &str, file: &str, pipelines: Vec<u32>) -> ShaderInfo {
    ShaderInfo { index, name: name.into(), stage: stage.into(), file: file.into(), pipelines, display_name: String::new() }
}

/// Shader display names: the occupancy metric of the same catalog index names the shader; a metric whose hash
/// belongs to another shader's file is not used (indices shuffled between sessions), the hash finds the right one.
#[test]
fn shader_display_names_by_index_then_hash() {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("names")).unwrap();
    st.insert_metrics(
        id,
        &[
            occ_metric(342, 20, "gather_far_0xfaa5e3917b3fc3e4"),
            occ_metric(350, 31, "frag_1_0x9663951b8c246e94"),
            occ_metric(351, 32, "vert_2_0x59b2d2e1e9716d93"),
            occ_metric(352, 9, "main_0xb0dbe0a99c207009"),
        ],
    )
    .unwrap();
    st.set_shaders(
        id,
        &[
            shader(20, "main", "compute", "comp.10000.spv (faa5e3917b3fc3e4)", vec![]),
            shader(31, "main", "vertex", "vert.10000.spv (59b2d2e1e9716d93)", vec![]), // index 31's metric is frag_1: the hash wins
            shader(32, "frag_1", "fragment", "", vec![]),                              // index 32's metric is 31's: not used
            shader(9, "main", "compute", "comp.10000.spv (b0dbe0a99c207009)", vec![]),
        ],
    )
    .unwrap();
    let names: Vec<(u32, String)> = st.shaders(id).unwrap().into_iter().map(|s| (s.index, s.display_name)).collect();
    assert_eq!(names, vec![(9, "main (b0dbe0a9)".into()), (20, "gather_far".into()), (31, "vert_2".into()), (32, "frag_1".into())]);
}

/// Pass labels from shaders: pipeline binding, then stall samples (own or same pipeline), then occupancy;
/// marker passes and traces with pipeline debug names keep their labels; re-deriving is idempotent.
#[test]
fn pass_labels_name_their_shaders() {
    let mut st = Store::open_in_memory().unwrap();
    let id = st.create_trace(&meta("labels")).unwrap();
    st.insert_frames(id, &[Frame { index: 0, start_ns: 0.0, end_ns: 1e6 }]).unwrap();
    // pass 0: dispatch with stall samples (gather_far); pass 1: draw with vertex + fragment samples;
    // pass 2: dispatch bound to the same pipeline as pass 0, not analysed; pass 3: copy; pass 4: dispatch with
    // occupancy only; pass 5: a marker pass; pass 6: tiny dispatch with nothing known; pass 7: catalog binding
    let mut acts = vec![
        act(0, "vkCmdDispatch (0)", 0.0, 100_000.0, Some(0), 0, None),
        act(1, "vkCmdDrawIndirect (1)", 100_000.0, 150_000.0, Some(0), 1, None),
        act(2, "vkCmdDispatch (2)", 150_000.0, 160_000.0, Some(0), 2, None),
        act(3, "vkCmdCopyBuffer (3)", 160_000.0, 170_000.0, Some(0), 3, None),
        act(4, "vkCmdDispatch (4)", 200_000.0, 210_000.0, Some(0), 4, None),
        act(5, "vkCmdDispatch (5)", 300_000.0, 310_000.0, Some(0), 5, Some(0)),
        act(6, "vkCmdDispatch (6)", 400_000.0, 400_300.0, Some(0), 6, None),
        act(7, "vkCmdDispatch (7)", 500_000.0, 500_400.0, Some(0), 7, None),
    ];
    for (a, p) in acts.iter_mut().zip([Some(0), Some(1), Some(0), None, Some(2), None, Some(3), Some(4)]) {
        a.queue_row = 0;
        a.pipeline = p;
    }
    st.insert_actions(id, &acts).unwrap();
    st.insert_ranges(
        id,
        &[
            range(0, RangeKind::Pipeline, 0, "0x00a | VkPipeline", None, 0.0, 100_000.0),
            range(1, RangeKind::Pipeline, 0, "0x00b | VkPipeline", None, 100_000.0, 150_000.0),
            range(2, RangeKind::Pipeline, 0, "0x00c | VkPipeline", None, 200_000.0, 210_000.0),
            range(3, RangeKind::Pipeline, 0, "0x00d | VkPipeline", None, 400_000.0, 400_300.0),
            range(4, RangeKind::Pipeline, 0, "0x00e | VkPipeline", None, 500_000.0, 500_400.0),
        ],
    )
    .unwrap();
    let labels = [
        "#0 vkCmdDispatch",
        "#1 vkCmdDrawIndirect",
        "#2 vkCmdDispatch",
        "#3 vkCmdCopyBuffer",
        "#4 vkCmdDispatch",
        "Frame/vkCmdDispatch #0",
        "#6 vkCmdDispatch",
        "#7 vkCmdDispatch",
    ];
    let passes: Vec<PassKey> =
        labels.iter().enumerate().map(|(k, l)| PassKey { key: k as u32, label: (*l).into(), queue_row: 0, order_ns: k as f64 }).collect();
    st.insert_passes(id, &passes).unwrap();
    st.set_shaders(
        id,
        &[
            shader(20, "gather_far", "compute", "", vec![]),
            shader(21, "gather_near", "compute", "", vec![]),
            shader(32, "vert_2", "vertex", "", vec![]),
            shader(5, "frag", "fragment", "", vec![]),
            shader(22, "uber_post", "compute", "", vec![7]),
        ],
    )
    .unwrap();
    st.set_shader_pipelines(id, &[(7, "0x00e".into())]).unwrap();
    st.insert_action_stalls(
        id,
        &[
            store::ActionStallRecord { action_id: 0, mixed: false, shaders: vec![ss(20, &[(6, 900)]), ss(21, &[(6, 10)])] },
            store::ActionStallRecord { action_id: 1, mixed: false, shaders: vec![ss(5, &[(6, 400)]), ss(32, &[(6, 100)])] },
            store::ActionStallRecord { action_id: 5, mixed: false, shaders: vec![ss(21, &[(6, 400)])] },
        ],
    )
    .unwrap();
    // occupancy: gather_near resident during pass 4 (and a sliver of gather_far)
    let rec = |s: u32| store::ShaderOccupancyRecord {
        shader_index: s,
        device_index: 0,
        key: MetricKey { metric_index: 300 + s, sub_index: 1 },
        name: format!("x{s}_0x1"),
        full_id: String::new(),
        max_warps: 48.0,
        next_offset: 1,
        checked_end_ns: 1e6,
        nonzero: 1,
        peak_pct: 50.0,
    };
    st.set_shader_occupancy(id, &rec(21), &[(198_000.0, 212_000.0, 40.0)]).unwrap();
    st.set_shader_occupancy(id, &rec(20), &[(209_000.0, 215_000.0, 5.0)]).unwrap();

    assert_eq!(st.derive_pass_labels(id).unwrap(), 5);
    let shown = |st: &Store| st.trace_detail(id).unwrap().passes.iter().map(|p| p.label.clone()).collect::<Vec<_>>();
    let want = vec![
        "#0 gather_far · vkCmdDispatch",
        "#1 vert_2 / frag · vkCmdDrawIndirect",
        "#2 gather_far · vkCmdDispatch", // same pipeline as pass 0
        "#3 vkCmdCopyBuffer",
        "#4 gather_near · vkCmdDispatch", // occupancy
        "Frame/vkCmdDispatch #0",
        "#6 vkCmdDispatch",
        "#7 uber_post · vkCmdDispatch", // catalog pipeline binding
    ];
    assert_eq!(shown(&st), want);
    let d = st.trace_detail(id).unwrap();
    let notes: Vec<(u32, &str, &str)> = d.pass_label_notes.iter().map(|n| (n.pass_key, n.api_label.as_str(), n.source.as_str())).collect();
    assert_eq!(
        notes,
        vec![
            (0, "#0 vkCmdDispatch", LABEL_SOURCE_STALLS),
            (1, "#1 vkCmdDrawIndirect", LABEL_SOURCE_STALLS),
            (2, "#2 vkCmdDispatch", LABEL_SOURCE_STALLS),
            (4, "#4 vkCmdDispatch", LABEL_SOURCE_OCCUPANCY),
            (7, "#7 vkCmdDispatch", LABEL_SOURCE_PIPELINE),
        ]
    );
    assert_eq!(d.pass_label_notes[1].shaders, vec!["vert_2", "frag"]);
    // action labels follow (timeline, MCP), the marker pass's action keeps its label
    let al: Vec<String> = st.actions(id).unwrap().into_iter().map(|a| a.label).collect();
    assert_eq!(&al[..3], &["gather_far · vkCmdDispatch", "vert_2 / frag · vkCmdDrawIndirect", "gather_far · vkCmdDispatch"]);
    assert_eq!((al[3].as_str(), al[5].as_str(), al[6].as_str()), ("vkCmdCopyBuffer", "vkCmdDispatch", "vkCmdDispatch"));
    assert!(d.action_names.contains(&"gather_far · vkCmdDispatch".to_string()));
    // idempotent
    assert_eq!(st.derive_pass_labels(id).unwrap(), 5);
    assert_eq!(shown(&st), want);
    // a pipeline debug name anywhere: the trace's own names win, derived labels are undone
    st.insert_ranges(id, &[range(9, RangeKind::Pipeline, 0, "Blur | VkPipeline", Some("Blur"), 900_000.0, 900_100.0)]).unwrap();
    assert_eq!(st.derive_pass_labels(id).unwrap(), 0);
    assert_eq!(shown(&st), labels.to_vec());
    assert!(st.trace_detail(id).unwrap().pass_label_notes.is_empty());
}

/// An analysis run's warnings replace the previous run's (import warnings stay); stored duplicates are cleaned
/// and the stall coverage warning restated from the stored samples.
#[test]
fn analysis_warnings_replace_earlier_runs() {
    let mut st = Store::open_in_memory().unwrap();
    let mut m = meta("warn");
    let old2 = "Stall samples cover 2 of the analysed frames: shader-profiler range switches cost about 72 ms per action on this trace. Re-run the analysis to sample the rest.";
    let old1 = "Stall samples cover 1 of the analysed frames: shader-profiler range switches cost about 106 ms per action on this trace. Re-run the analysis to sample the rest.";
    let dropped = "Some periodic sampling data was dropped".to_string();
    m.warnings = vec![dropped.clone(), old2.into(), old1.into(), dropped.clone()];
    let id = st.create_trace(&m).unwrap();
    st.insert_frames(id, &[Frame { index: 0, start_ns: 0.0, end_ns: 100.0 }, Frame { index: 1, start_ns: 100.0, end_ns: 200.0 }]).unwrap();
    st.insert_actions(id, &[act(0, "vkCmdDispatch (0)", 10.0, 20.0, Some(0), 0, None), act(1, "vkCmdDispatch (1)", 110.0, 120.0, Some(1), 0, None)])
        .unwrap();
    st.set_analysis_state(id, &AnalysisState { state: AnalysisStatus::Done, frames: 2, window_start_ns: Some(0.0), window_end_ns: Some(200.0), ..Default::default() })
        .unwrap();
    st.insert_action_stalls(id, &[store::ActionStallRecord { action_id: 0, mixed: false, shaders: vec![] }]).unwrap();
    assert_eq!(st.stall_frame_coverage(id).unwrap(), (1, 2));
    // cleanup of what earlier runs accumulated: one import warning, the latest coverage warning restated
    assert!(st.normalize_trace_warnings(id).unwrap());
    let restated = stall_coverage_warning(1, 2, 106.0);
    assert_eq!(st.trace_meta(id).unwrap().warnings, vec![dropped.clone(), restated.clone()]);
    assert!(!st.normalize_trace_warnings(id).unwrap(), "stable");
    // a completed run without warnings drops the analysis warning; an import warning stays
    st.replace_analysis_warnings(id, &[], true).unwrap();
    assert_eq!(st.trace_meta(id).unwrap().warnings, vec![dropped.clone()]);
    // a cancelled run adds its own, a later completed run replaces it
    st.replace_analysis_warnings(id, &["Shader source hotspots could not be read.".into()], false).unwrap();
    assert_eq!(st.trace_meta(id).unwrap().warnings.len(), 2);
    st.replace_analysis_warnings(id, &[restated.clone()], true).unwrap();
    assert_eq!(st.trace_meta(id).unwrap().warnings, vec![dropped.clone(), restated]);
    // every frame sampled: the coverage warning goes away on cleanup
    st.insert_action_stalls(id, &[store::ActionStallRecord { action_id: 1, mixed: false, shaders: vec![] }]).unwrap();
    assert!(st.normalize_trace_warnings(id).unwrap());
    assert_eq!(st.trace_meta(id).unwrap().warnings, vec![dropped]);
}

/// v7 → v8: the new columns are added and the backfill fills names / labels and cleans warnings of the existing
/// traces before the version is set.
#[test]
fn migrates_v7_database_with_backfill() {
    let dir = std::env::temp_dir().join(format!("hodr-profiler-migrate-v7-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("v7.duckdb");
    let id;
    {
        let mut st = Store::open(&path).unwrap();
        let mut m = meta("v7");
        m.warnings = vec!["x".into(), "x".into()];
        id = st.create_trace(&m).unwrap();
        st.insert_actions(id, &[act(0, "vkCmdDispatch (0)", 0.0, 10.0, Some(0), 0, None)]).unwrap();
        st.insert_passes(id, &[PassKey { key: 0, label: "#0 vkCmdDispatch".into(), queue_row: 0, order_ns: 0.0 }]).unwrap();
        st.insert_metrics(id, &[occ_metric(342, 20, "gather_far_0xfaa5")]).unwrap();
        st.set_shaders(id, &[shader(20, "main", "compute", "comp.spv (faa5)", vec![])]).unwrap();
        st.insert_action_stalls(id, &[store::ActionStallRecord { action_id: 0, mixed: false, shaders: vec![ss(20, &[(6, 10)])] }]).unwrap();
        // back to a v7 schema with v7 data: no v8 columns, no names
        st.connection()
            .execute_batch(
                "ALTER TABLE shaders DROP COLUMN display_name; ALTER TABLE passes DROP COLUMN api_label;
                 ALTER TABLE passes DROP COLUMN label_source; ALTER TABLE passes DROP COLUMN label_shaders;
                 UPDATE schema_version SET version = 7;",
            )
            .unwrap();
    }
    {
        let st = Store::open(&path).unwrap();
        let v: i32 = st.connection().query_row("SELECT max(version) FROM schema_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, store::SCHEMA_VERSION);
        assert_eq!(st.shaders(id).unwrap()[0].display_name, "gather_far");
        let d = st.trace_detail(id).unwrap();
        assert_eq!(d.passes[0].label, "#0 gather_far · vkCmdDispatch");
        assert_eq!(d.meta.warnings, vec!["x".to_string()]);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_store_limits_duckdb_memory_and_threads() {
    let dir = std::env::temp_dir().join(format!("hodr-profiler-limits-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("p.duckdb");
    {
        let st = Store::open(&path).unwrap();
        let clone = st.try_clone().unwrap();
        for s in [&st, &clone] {
            let (mem, threads): (String, i64) = s
                .connection()
                .query_row("SELECT current_setting('memory_limit'), current_setting('threads')", [], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            // DuckDB reports the limit in its own units ("1.8 GiB" for "2GB")
            assert!(mem.contains("GiB") && mem.trim_end_matches(" GiB").parse::<f64>().unwrap() <= 2.0, "memory_limit {mem}");
            assert!(threads >= 1 && threads as usize <= store::DUCKDB_MAX_THREADS, "threads {threads}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
