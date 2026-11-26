//! Feature 3 analysis on the recorded sessions: `<name>.jsonl.gz` (import) + `<name>_analyze.jsonl.gz`
//! (recorded by `cargo run -p ingest --example record_analysis`).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use ingest::model::{AnalysisStatus, EnvelopeSource, ImportOptions, MetricKey};
use ngfx_client::{McpCall, Replayer};
use serde_json::{Value, json};
use store::Store;
use store::duckdb::params;

fn fixture(name: &str) -> Replayer {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp").join(name);
    Replayer::open(&p).expect("open fixture")
}

const OIT_PATH: &str = "C:/traces/vk_order_independent_transparency.ngfx-gputrace";
const RT_SCENE_PATH: &str = "C:/traces/long16000.ngfx-gputrace";
/// Shader-profiler stall type "Long Scoreboard".
const LGSB: u32 = 13;

fn import_oit(st: &mut Store) -> i64 {
    let cancel = AtomicBool::new(false);
    ingest::import_trace(&mut fixture("oit.jsonl.gz"), st, OIT_PATH, &ImportOptions::default(), &mut |_, _, _, _| {}, &cancel)
        .expect("import")
}

fn analyze(mcp: &mut dyn McpCall, st: &mut Store, id: i64, frames: Option<u32>) -> (ingest::AnalysisReport, Vec<(String, u64, u64)>) {
    let cancel = AtomicBool::new(false);
    let mut phases = Vec::new();
    let r = ingest::analyze_trace(mcp, st, id, frames, &mut |p, d, t, _| phases.push((p.to_string(), d, t)), &cancel)
        .expect("analyze");
    (r, phases)
}

fn count(st: &Store, sql: &str, id: i64) -> i64 {
    st.connection().query_row(sql, [id], |r| r.get(0)).unwrap()
}

/// The pass whose actions are labelled "InterlockColor · vkCmdDrawIndexed".
fn interlock_color_pass(st: &Store, id: i64) -> (u32, Vec<u32>) {
    let actions = st.actions(id).unwrap();
    let color: Vec<_> = actions.iter().filter(|a| a.label == "InterlockColor · vkCmdDrawIndexed").collect();
    assert_eq!(color.len(), 3);
    (color[0].pass_key, color.iter().map(|a| a.id).collect())
}

/// Hides the pipeline catalog: every action's pipeline is unknown ("mixed").
struct HidePipelines<T: McpCall>(T);

impl<T: McpCall> McpCall for HidePipelines<T> {
    fn call(&mut self, tool: &str, args: Value) -> ngfx_client::Result<Value> {
        if tool == "gpu_trace.get_shader_catalog" && args["query"] == "pipelines" {
            return Err(ngfx_client::Error::Tool { code: "hidden".into(), message: "pipelines hidden".into(), payload: json!({}) });
        }
        self.0.call(tool, args)
    }
}

/// Counts calls per tool and remembers the shader-profile ranges asked for.
struct Counting<T: McpCall> {
    inner: T,
    values: u64,
    profiles: Vec<u64>,
    samples: u64,
    /// Fail every n-th `value` call with a tool error (0 = never).
    fail_values_every: u64,
}

impl<T: McpCall> Counting<T> {
    fn new(inner: T) -> Self {
        Self { inner, values: 0, profiles: Vec::new(), samples: 0, fail_values_every: 0 }
    }
}

impl<T: McpCall> McpCall for Counting<T> {
    fn call(&mut self, tool: &str, args: Value) -> ngfx_client::Result<Value> {
        match args["query"].as_str() {
            Some("value") => {
                self.values += 1;
                if self.fail_values_every > 0 && self.values % self.fail_values_every == 0 {
                    return Err(ngfx_client::Error::Tool {
                        code: "gpu_trace_gtapi_failed".into(),
                        message: "flaky".into(),
                        payload: json!({"gt_result": 1}),
                    });
                }
            }
            // per-action stall samples (the hotspot phase asks over a time range)
            Some("performance") => {
                if let Some(q) = args["range_selector"]["queue_range_index"].as_u64() {
                    self.profiles.push(q);
                }
            }
            Some("samples") => self.samples += 1,
            _ => {}
        }
        self.inner.call(tool, args)
    }
}

/// Answers the per-shader occupancy `samples` calls (not in the recorded sessions) with a synthetic series:
/// samples of `interval` ns, shader 0 at 40 % in samples 0-3 of every 10, shader 2 at 25 % in samples 3-5, every
/// other shader 0 %. The per-shader metrics are learnt from the catalog passing through.
struct SynthOccupancy<T: McpCall> {
    inner: T,
    occ: HashMap<u32, u32>,
    interval: f64,
    total: u64,
    calls: u64,
}

impl<T: McpCall> SynthOccupancy<T> {
    fn new(inner: T, interval: f64, total: u64) -> Self {
        Self { inner, occ: HashMap::new(), interval, total, calls: 0 }
    }

    fn value(shader: u32, i: u64) -> f64 {
        match (shader, i % 10) {
            (0, 0..=3) => 40.0,
            (2, 3..=5) => 25.0,
            _ => 0.0,
        }
    }
}

impl<T: McpCall> McpCall for SynthOccupancy<T> {
    fn call(&mut self, tool: &str, args: Value) -> ngfx_client::Result<Value> {
        if args["query"] == "samples" {
            if let Some(&shader) = args["metric_index"].as_u64().and_then(|m| self.occ.get(&(m as u32))) {
                self.calls += 1;
                let offset = args["offset"].as_u64().unwrap_or(0);
                let limit = args["limit"].as_u64().unwrap_or(500);
                // sub-metric 0 is "Avg Warps" (of 48 warp slots), 1 "Occupancy %"
                let scale = if args["sub_metric_index"].as_u64() == Some(0) { 48.0 / 100.0 } else { 1.0 };
                let records: Vec<Value> = (offset..(offset + limit).min(self.total))
                    .map(|i| {
                        let (s0, e0) = (i as f64 * self.interval, (i + 1) as f64 * self.interval);
                        json!({"sample_index": i, "time_range": {"start_ns": s0, "end_ns": e0, "duration_ns": self.interval}, "value": Self::value(shader, i) * scale, "value_type": "rate_percent"})
                    })
                    .collect();
                return Ok(json!({"records": records, "total": self.total, "offset": offset}));
            }
        }
        let v = self.inner.call(tool, args)?;
        if tool == "gpu_trace.get_metric_catalog" {
            for r in v["records"].as_array().into_iter().flatten() {
                for sm in r["sub_metrics"].as_array().into_iter().flatten() {
                    if let Some((_, shader)) = sm["full_id"].as_str().and_then(model::parse_shader_occupancy_id) {
                        self.occ.insert(r["metric_index"].as_u64().unwrap() as u32, shader);
                    }
                }
            }
        }
        Ok(v)
    }
}

#[test]
fn oit_analysis() {
    let mut st = Store::open_in_memory().unwrap();
    let id = import_oit(&mut st);
    assert_eq!(st.trace_meta(id).unwrap().analysis.state, AnalysisStatus::None);
    let t = std::time::Instant::now();
    let mut synth = SynthOccupancy::new(fixture("oit_analyze.jsonl.gz"), 24_347.0, 112);
    let (r, phases) = analyze(&mut synth, &mut st, id, None);
    eprintln!("oit analysis (replay) {:?}: {r:#?}", t.elapsed());
    for p in ["open", "metrics", "stalls", "series", "occupancy", "hotspots"] {
        assert!(phases.iter().any(|x| x.0 == p), "phase {p} missing");
    }

    // hotspots: every shader with samples in the window, over the window as a time range
    assert_eq!((r.hotspot_shaders, r.hotspot_errors), (5, 0));
    let hs = st.shader_hotspots(id, None).unwrap();
    assert_eq!(hs.len(), 5);
    let frag = hs.iter().find(|h| h.shader_index == 0).unwrap();
    assert!(frag.samples > 10_000, "{}", frag.samples);
    assert!(frag.total_lines >= frag.lines.len() as u32 && !frag.lines.is_empty());
    let top = &frag.lines[0];
    assert_eq!((top.rank, top.file.as_str()), (0, "oitSpinlock.frag.glsl"));
    assert!(top.line.is_some() && top.line_text.is_some());
    assert!(top.pct_of_shader > 0.0 && top.pct_of_shader <= 100.0);
    assert_eq!(top.stalls[0].type_index, LGSB);
    assert!(frag.lines.windows(2).all(|w| w[0].samples >= w[1].samples));
    let pct_sum: f64 = frag.lines.iter().map(|l| l.pct_of_shader).sum();
    assert!(pct_sum <= 100.5, "{pct_sum}");
    assert_eq!(st.shader_hotspots(id, Some(0)).unwrap().len(), 1);

    // window: all 3 frames fit the budget; state recorded on the trace
    let meta = st.trace_meta(id).unwrap();
    assert_eq!(meta.analysis.state, AnalysisStatus::Done);
    assert_eq!(meta.analysis.frames, 3);
    let w = &r.window;
    assert_eq!((w.state, w.frames, w.window_start_ns, w.window_end_ns), (meta.analysis.state, 3, meta.analysis.window_start_ns, meta.analysis.window_end_ns));
    let frames = st.trace_detail(id).unwrap().frames;
    // the default window is the one analysed window, finished
    assert_eq!(meta.analysis.windows, vec![ingest::model::AnalysedSpan { start_ns: frames[0].start_ns, end_ns: frames[2].end_ns }]);
    assert!(meta.analysis.partial.is_empty());
    assert_eq!(meta.analysis.window_start_ns, Some(frames[0].start_ns));
    assert_eq!(meta.analysis.window_end_ns, Some(frames[2].end_ns));
    assert_eq!(r.window_actions, 19);

    // metrics: all 63 + the clock resolve; the repeated "Unallocated Warps in Active SMs" uses the triage variant
    let resolved = st.breakdown_metrics(id).unwrap();
    assert_eq!(resolved.len(), 64);
    let clock = resolved.iter().find(|m| m.group == model::CLOCK_GROUP).unwrap();
    assert_eq!((clock.name.as_str(), clock.full_id.as_str()), (model::CLOCK_METRIC, "gpc__cycles_elapsed.avg.per_second"));
    // the SM clock is read per action, in cycles per µs (MHz)
    let sc = st.stall_scale(id).unwrap();
    assert_eq!(sc.sm_count, Some(170));
    assert!(sc.clock_mhz.is_some_and(|c| (1500.0..3500.0).contains(&c)), "{sc:?}");
    assert!(r.metrics_missing.is_empty());
    let un = resolved.iter().find(|m| m.name == "Unallocated Warps in Active SMs").unwrap();
    assert_eq!(un.key.metric_index, 184);
    assert!(un.full_id.starts_with("Top_Level_Triage."));
    // values: 57 new metrics (47 + the clock + 9 pipe metrics) × 19 actions (the 7 default metrics were imported with exact values)
    assert_eq!(r.value_calls, 57 * 19);
    assert_eq!(r.value_errors, 0);
    let keys: Vec<MetricKey> = resolved.iter().map(|m| m.key).collect();
    for k in &keys {
        assert_eq!(st.exact_value_actions(id, *k).unwrap().len(), 19, "{k:?}");
    }
    // series of the 57 new metrics over the window (oit: 112 samples each)
    assert_eq!(r.series_metrics, 57);
    assert_eq!(r.series_samples, 57 * 112);
    assert_eq!(count(&st, "SELECT count(DISTINCT (metric_index, sub_index)) FROM samples WHERE trace_id = ?", id), 64);

    // stall types and shaders
    let types = st.stall_types(id).unwrap();
    assert_eq!(types.len(), 17);
    assert_eq!((types[LGSB as usize].name.as_str(), types[LGSB as usize].short_name.as_str()), ("Long Scoreboard", "LGSB"));
    assert!(types.iter().enumerate().all(|(i, t)| t.index == i as u32 && t.color[3] == 1.0));
    let shaders = st.shaders(id).unwrap();
    assert_eq!(shaders.len(), 6);
    assert_eq!((shaders[0].stage.as_str(), shaders[0].file.as_str()), ("fragment", "oitSpinlock.frag.glsl"));
    assert_eq!(shaders[0].pipelines.len(), 1);

    // stall samples: every draw of the Vulkan queue, known pipelines only
    let actions = st.actions(id).unwrap();
    let draws: Vec<u32> = actions.iter().filter(|a| a.queue_row == 0 && ingest::analyze::has_shader_work(&a.base_name)).map(|a| a.id).collect();
    assert_eq!(draws.len(), 9);
    assert_eq!(st.stall_analysed_actions(id).unwrap(), draws);
    assert_eq!(r.stall_actions, 9);
    assert_eq!(r.mixed_actions, 0);
    assert_eq!(r.stall_calls, 9 * 2, "two shaders per pipeline");
    assert!(r.stall_rows > 0);

    // InterlockColor: fragment shader dominated by long scoreboard (~87%)
    let (pass, color_actions) = interlock_color_pass(&st, id);
    let pb = st.pass_breakdown(id, pass, None).unwrap();
    eprintln!("{:#?}", pb.stalls);
    assert_eq!((pb.frames_analysed, pb.actions_analysed, pb.mixed), (3, 3, false));
    assert_eq!(pb.stall_types.len(), 17);
    let frag = &pb.stalls[0];
    assert_eq!((frag.shader_index, frag.stage.as_str()), (0, "fragment"));
    assert!(frag.samples > 30_000, "{}", frag.samples);
    assert_eq!(frag.reasons[0].type_index, LGSB);
    assert!((84.0..90.0).contains(&frag.reasons[0].pct), "{}", frag.reasons[0].pct);
    assert!(pb.stalls.iter().all(|s| s.shader_index <= 1), "only InterlockColor's shaders: {:?}", pb.stalls);
    assert_eq!(pb.samples, pb.stalls.iter().map(|s| s.samples).sum::<u64>());
    // metrics: every resolved metric, stats over the 3 frames
    assert_eq!(pb.metrics.len(), 63, "every resolved metric but the clock");
    assert_eq!(pb.metrics[0].name, "SM Issue Stage Throughput");
    assert_eq!(pb.metrics[0].group, "pipes");
    assert_eq!(pb.metrics[0].unit, "Throughput %");
    // (a ratio of a pipe the pass does not use, e.g. fp64 lanes, is 0/0: no value)
    assert!(pb.metrics.iter().filter(|m| !model::is_ratio_metric(&m.name)).all(|m| m.stats.is_some_and(|s| s.n == 3)), "{:?}", pb.metrics);
    // stalls in cycles (RTX 5090, 170 SMs, the clock of each action)
    assert!(pb.stall_scale.has_cycles() && pb.stall_scale.sm_count == Some(170));
    let elapsed = pb.elapsed_cycles.unwrap();
    let stalls: Vec<&model::BreakdownMetricStats> = pb.metrics.iter().filter(|m| m.group == "stalls").collect();
    assert!(stalls.iter().all(|m| m.unit == "cycles"));
    // the 19 states sum to resident warps × elapsed SM-cycles (≤ 48 warps per SM)
    let sum: f64 = stalls.iter().filter_map(|m| m.stats.map(|s| s.median)).sum();
    assert!(sum > elapsed.median && sum < 48.0 * elapsed.median, "{sum} vs {}", elapsed.median);
    let issue = pb.issue_cycles.as_ref().unwrap();
    assert!(issue.busy_cycles > 0.0 && issue.busy_cycles < elapsed.max);
    assert!(pb.pipe_cycles.windows(2).all(|w| w[0].busy_cycles >= w[1].busy_cycles));
    // per-shader estimates of LGSB add up to the PM Long Scoreboard cycles of the 3 analysed draws
    let est: f64 = pb.stalls.iter().flat_map(|s| &s.reasons).filter(|r| r.type_index == LGSB).filter_map(|r| r.est_cycles).sum();
    let lgsb_pm = stalls.iter().find(|m| m.name == "Stalled on Long Scoreboard").unwrap().stats.unwrap();
    assert!(est > 2.5 * lgsb_pm.min && est < 3.5 * lgsb_pm.max, "{est} vs 3 × {}", lgsb_pm.median);
    let lgsb = pb.metrics.iter().find(|m| m.name == "Stalled on Long Scoreboard").unwrap();
    assert!(lgsb.stats.unwrap().median > 1.0, "{lgsb:?}");
    // divergence: Nsight's own per-draw values (verified live: launched = (CS+VTG threads 949,678 + pixel
    // threads 231,250) / (VTG warps 33,121 + pixel warps 354,557) = 3.05 on frame 0's draw). "Launched"
    // is per launched warp over every stage and its pixel-thread counters miss most of this pass's
    // fragment threads, so it sits far below the per-instruction active count: not an aggregation bug.
    let median = |name: &str| pb.metrics.iter().find(|m| m.name == name).and_then(|m| m.stats).map(|s| s.median).unwrap();
    assert!((median("Active Threads Per Warp") - 21.43).abs() < 0.01);
    assert!((median("Predicated-On Active Threads Per Warp") - 20.26).abs() < 0.01);
    assert!((median("Threads Launched Per Warp") - 2.94).abs() < 0.01);
    // ratio metrics: Nsight's 0 for "nothing launched / executed / requested" is stored as no value
    let ratio_keys: Vec<MetricKey> = resolved.iter().filter(|m| m.is_ratio()).map(|m| m.key).collect();
    assert_eq!(ratio_keys.len(), 12);
    for k in &ratio_keys {
        let zeros = st
            .connection()
            .query_row(
                "SELECT count(*) FROM action_values WHERE trace_id = ? AND metric_index = ? AND sub_index = ? AND value = 0",
                params![id, k.metric_index, k.sub_index],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(zeros, 0, "{k:?}");
    }
    let clear0 = actions.iter().find(|a| a.base_name == "vkCmdClearColorImage").unwrap();
    let active = resolved.iter().find(|m| m.name == "Active Threads Per Warp").unwrap().key;
    let v: Option<f64> = st
        .connection()
        .query_row(
            "SELECT value FROM action_values WHERE trace_id = ? AND action_id = ? AND metric_index = ? AND sub_index = ?",
            params![id, clear0.id, active.metric_index, active.sub_index],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(v, None, "a clear launches no warps");
    // one frame
    assert_eq!(st.pass_breakdown(id, pass, Some((1, 1))).unwrap().frames_analysed, 1);

    // action stalls
    let a = st.action_stalls(id, color_actions[0]).unwrap();
    assert!(a.analysed && !a.mixed);
    assert_eq!(a.stalls[0].reasons[0].type_index, LGSB);
    assert_eq!(a.samples, a.stalls.iter().map(|s| s.samples).sum::<u64>());
    let clear = actions.iter().find(|a| a.base_name == "vkCmdClearColorImage").unwrap();
    assert!(!st.action_stalls(id, clear.id).unwrap().analysed);

    // packed bars and colours
    let bars = st.action_stall_bars_packed(id).unwrap();
    let rec = ingest::model::stall_bar_record_bytes(17);
    assert_eq!(u32::from_le_bytes(bars[0..4].try_into().unwrap()), 17);
    assert_eq!(u32::from_le_bytes(bars[4..8].try_into().unwrap()), 9);
    assert_eq!(bars.len(), 8 + 9 * rec);
    for r in bars[8..].chunks(rec) {
        let aid = u32::from_le_bytes(r[0..4].try_into().unwrap());
        let n = u32::from_le_bytes(r[4..8].try_into().unwrap());
        let shares: u32 = r[10..].chunks(2).map(|c| u32::from(u16::from_le_bytes([c[0], c[1]]))).sum();
        assert!(draws.contains(&aid));
        assert_eq!(r[8], 0, "not mixed");
        if n > 0 {
            assert!((990..=1010).contains(&shares), "{shares}");
        }
        if color_actions.contains(&aid) {
            let lgsb = u16::from_le_bytes([r[10 + 2 * LGSB as usize], r[11 + 2 * LGSB as usize]]);
            assert!((800..920).contains(&lgsb), "{lgsb}");
        }
    }
    let colors = st.stall_colors_packed(id).unwrap();
    assert_eq!(colors.len(), 19);
    assert!(color_actions.iter().all(|&a| colors[a as usize] == LGSB as u8));
    assert_eq!(colors[clear.id as usize], ingest::model::NO_STALL);

    // category lanes over the whole trace
    let dur = meta.duration_ns;
    for (cat, lanes) in [("pipes", 8), ("stalls", 19), ("memory", 12), ("divergence", 3), ("occupancy", 9), ("stallSamples", 17)] {
        for source in [EnvelopeSource::Action, EnvelopeSource::Samples] {
            let b = st.category_envelope(id, cat, 0.0, dur, 200, source).unwrap();
            assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()), lanes, "{cat}");
            assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 200);
            assert_eq!(b.len(), 24 + 200 * lanes as usize * 12);
            let v: Vec<f32> = b[24..].chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
            let present = v.iter().filter(|x| !x.is_nan()).count();
            assert!(present > 0, "{cat} {source:?}: no data");
            for t in v.chunks(3).filter(|t| !t[0].is_nan()) {
                assert!(t[0] <= t[1] + 1e-3 && t[1] <= t[2] + 1e-3, "{cat} {source:?}: {t:?}");
            }
        }
    }
    assert!(st.category_envelope(id, "nope", 0.0, dur, 10, EnvelopeSource::Action).is_err());

    // shaders in flight: 6 per-shader metrics, the never-resident one (catalog max 0) not fetched, every other
    // one read once over the window; only shaders with a non-zero sample are listed
    assert_eq!((r.occupancy_metrics, r.occupancy_skipped_idle), (6, 1));
    assert_eq!((r.occupancy_series, r.occupancy_errors), (5, 0));
    assert_eq!(synth.calls, 5, "one page per shader");
    assert_eq!(r.occupancy_samples, 5 * 112);
    assert_eq!(r.occupancy_empty, 3);
    assert_eq!(r.occupancy_nonzero, 46 + 33, "non-zero samples only (shader 0: 4 of 10, shader 2: 3 of 10)");
    let state = st.shader_occupancy_state(id).unwrap();
    assert_eq!(state.len(), 5);
    assert!(state.iter().all(|s| s.next_offset == 112 && s.checked_end_ns >= meta.analysis.window_end_ns.unwrap()));
    let occ = st.occupancy_shaders(id).unwrap();
    assert_eq!(occ.iter().map(|o| o.shader_index).collect::<Vec<_>>(), vec![0, 2]);
    assert_eq!((occ[0].stage.as_str(), occ[0].max_warps, occ[0].peak_pct), ("fragment", 48.0, 40.0));
    // a generic entry point ("main") shows its file (v8 display names)
    assert!(occ[0].metric_name.starts_with("main_0x") && occ[0].name == "oitSpinlock.frag.glsl", "{occ:?}");
    let fl = st.shaders_in_flight(id, 0.0, 10.0 * 24_347.0).unwrap();
    assert_eq!(fl.covered_ns, 10.0 * 24_347.0);
    assert_eq!(fl.shaders.iter().map(|s| (s.shader_index, s.mean_pct)).collect::<Vec<_>>(), vec![(0, 16.0), (2, 7.5)]);
    assert!((fl.shaders[0].mean_warps - 0.16 * 48.0).abs() < 1e-9 && (fl.total_pct - 23.5).abs() < 1e-9);
    // envelope: lanes = resident shaders, their ids after the values
    let b = st.category_envelope(id, "shaders", 0.0, 20.0 * 24_347.0, 20, EnvelopeSource::Action).unwrap();
    assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()), 2);
    assert_eq!(b.len(), 24 + 20 * 2 * 12 + 2 * 4);
    assert_eq!(&b[b.len() - 8..], &[0, 0, 0, 0, 2, 0, 0, 0]);
    let v: Vec<f32> = b[24..24 + 20 * 2 * 12].chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
    assert_eq!((v[1], v[4]), (40.0, 0.0), "bucket 0: shader 0 at 40 %, shader 2 not resident");
    assert_eq!((v[3 * 6 + 1], v[3 * 6 + 4]), (40.0, 25.0), "bucket 3: both");
    // the selected shader's breakdown: its stalls over the draws where it ran, occupancy over the window
    let sb = st.shader_breakdown(id, 0, None).unwrap();
    assert_eq!((sb.name.as_str(), sb.stage.as_str(), sb.actions_analysed), ("oitSpinlock.frag.glsl", "fragment", 3));
    let stalls = sb.stalls.as_ref().unwrap();
    assert_eq!(stalls.reasons[0].type_index, LGSB);
    assert!(stalls.reasons[0].est_cycles.is_some_and(|c| c > 0.0));
    assert_eq!(sb.passes, vec![pass]);
    assert!(sb.occupancy.as_ref().is_some_and(|o| (o.max_pct - 40.0).abs() < 1e-9));
    assert!(sb.hotspots.is_some());
    let none = st.shader_breakdown(id, 5, None).unwrap();
    assert!(none.occupancy.is_none() && none.actions_analysed <= 3);
    let empty = st.category_envelope(id, "pipes", 5.0, 5.0, 10, EnvelopeSource::Action).unwrap();
    assert_eq!(empty.len(), 24);

    // re-running is a no-op: everything is stored already
    let mut again = Counting::new(SynthOccupancy::new(fixture("oit_analyze.jsonl.gz"), 24_347.0, 112));
    let (r2, _) = analyze(&mut again, &mut st, id, None);
    assert_eq!((again.values, again.profiles.len(), again.samples), (0, 0, 0), "{r2:?}");
    assert_eq!(st.trace_meta(id).unwrap().analysis.state, AnalysisStatus::Done);
}

#[test]
fn oit_unknown_pipelines_are_mixed() {
    let mut st = Store::open_in_memory().unwrap();
    let id = import_oit(&mut st);
    let (r, _) = analyze(&mut HidePipelines(fixture("oit_analyze.jsonl.gz")), &mut st, id, None);
    assert_eq!(r.mixed_actions, 9);
    assert_eq!(r.stall_actions, 9);
    let (pass, color_actions) = interlock_color_pass(&st, id);
    let pb = st.pass_breakdown(id, pass, None).unwrap();
    assert!(pb.mixed);
    // the fragment shader still dominates, but other pipelines' shaders leak in
    assert_eq!(pb.stalls[0].shader_index, 0);
    assert_eq!(pb.stalls[0].reasons[0].type_index, LGSB);
    assert!(pb.stalls.iter().any(|s| s.shader_index > 1), "{:?}", pb.stalls);
    let a = st.action_stalls(id, color_actions[0]).unwrap();
    assert!(a.mixed);
    // only shaders with samples are kept
    assert!(a.stalls.iter().all(|s| s.samples > 0));
    let bars = st.action_stall_bars_packed(id).unwrap();
    let rec = ingest::model::stall_bar_record_bytes(17);
    assert!(bars[8..].chunks(rec).all(|r| r[8] == 1));
}

#[test]
fn oit_window_of_one_frame() {
    let mut st = Store::open_in_memory().unwrap();
    let id = import_oit(&mut st);
    let (r, _) = analyze(&mut fixture("oit_analyze.jsonl.gz"), &mut st, id, Some(1));
    let d = st.trace_detail(id).unwrap();
    assert_eq!(d.meta.analysis.state, AnalysisStatus::Done);
    assert_eq!(d.meta.analysis.frames, 1);
    assert_eq!(d.meta.analysis.window_end_ns, Some(d.frames[0].end_ns));
    let actions = st.actions(id).unwrap();
    let frame0: Vec<u32> = actions.iter().filter(|a| a.frame == Some(0)).map(|a| a.id).collect();
    assert_eq!(r.window_actions, frame0.len());
    assert_eq!(r.value_calls, 57 * frame0.len() as u64);
    let analysed = st.stall_analysed_actions(id).unwrap();
    assert_eq!(analysed.len(), 3);
    assert!(analysed.iter().all(|a| frame0.contains(a)));
    // values only inside the window
    let alu = st.breakdown_metrics(id).unwrap().into_iter().find(|m| m.name == "SM ALU Pipe Throughput").unwrap();
    assert_eq!(st.exact_value_actions(id, alu.key).unwrap().len(), frame0.len());
    let (pass, _) = interlock_color_pass(&st, id);
    let pb = st.pass_breakdown(id, pass, None).unwrap();
    assert_eq!(pb.frames_analysed, 1);
    let alu_stats = pb.metrics.iter().find(|m| m.name == "SM ALU Pipe Throughput").unwrap().stats.unwrap();
    assert_eq!(alu_stats.n, 1);

    // widening the window later fetches only the new frames
    let mut more = Counting::new(fixture("oit_analyze.jsonl.gz"));
    let (r2, _) = analyze(&mut more, &mut st, id, Some(3));
    assert_eq!(r2.window.frames, 3);
    assert_eq!(more.values, 57 * (19 - frame0.len() as u64));
    assert_eq!(more.profiles.len(), 6 * 2);
    assert_eq!(st.stall_analysed_actions(id).unwrap().len(), 9);
    // and a default run never shrinks it again
    let (r3, _) = analyze(&mut fixture("oit_analyze.jsonl.gz"), &mut st, id, None);
    assert_eq!(r3.window.frames, 3);
}

#[test]
fn oit_cancel_then_resume_skips_done_actions() {
    let mut st = Store::open_in_memory().unwrap();
    let id = import_oit(&mut st);
    let cancel = AtomicBool::new(false);
    let mut rp = fixture("oit_analyze.jsonl.gz");
    let r = ingest::analyze_trace(
        &mut rp,
        &mut st,
        id,
        None,
        &mut |phase, done, _, _| {
            if phase == "stalls" && done >= 5 {
                cancel.store(true, Ordering::Relaxed);
            }
        },
        &cancel,
    );
    assert!(matches!(r, Err(ingest::Error::Cancelled)), "{r:?}");
    let meta = st.trace_meta(id).unwrap();
    assert_eq!(meta.analysis.state, AnalysisStatus::Partial);
    assert_eq!(meta.analysis.frames, 3);
    // the trace stays listed and keeps what was finished
    assert_eq!(st.list_traces().unwrap().len(), 1);
    let first: HashSet<u32> = st.stall_analysed_actions(id).unwrap().into_iter().collect();
    assert_eq!(first.len(), 5);
    let alu = st.breakdown_metrics(id).unwrap().into_iter().find(|m| m.name == "SM ALU Pipe Throughput").unwrap();
    assert_eq!(st.exact_value_actions(id, alu.key).unwrap().len(), 19);

    let mut again = Counting::new(fixture("oit_analyze.jsonl.gz"));
    let (r2, _) = analyze(&mut again, &mut st, id, None);
    assert_eq!(again.values, 0, "values were complete");
    assert_eq!(again.profiles.len(), 4 * 2, "only the 4 remaining draws");
    let actions = st.actions(id).unwrap();
    let qri_done: HashSet<u64> = first.iter().map(|&a| u64::from(actions[a as usize].queue_range_index)).collect();
    assert!(again.profiles.iter().all(|q| !qri_done.contains(q)));
    assert_eq!(r2.stall_actions, 4);
    assert_eq!(st.stall_analysed_actions(id).unwrap().len(), 9);
    assert_eq!(count(&st, "SELECT count(*) - count(DISTINCT action_id) FROM analysed_actions WHERE trace_id = ?", id), 0);
    assert_eq!(st.trace_meta(id).unwrap().analysis.state, AnalysisStatus::Done);
}

#[test]
fn failing_calls_are_skipped() {
    let mut st = Store::open_in_memory().unwrap();
    let id = import_oit(&mut st);
    let mut flaky = Counting::new(fixture("oit_analyze.jsonl.gz"));
    flaky.fail_values_every = 7;
    let (r, _) = analyze(&mut flaky, &mut st, id, None);
    assert_eq!(r.value_errors, 57 * 19 / 7);
    assert_eq!(st.trace_meta(id).unwrap().analysis.state, AnalysisStatus::Done);
    assert_eq!(r.stall_actions, 9);
    // a re-run retries exactly the failed values
    let mut again = Counting::new(fixture("oit_analyze.jsonl.gz"));
    analyze(&mut again, &mut st, id, None);
    assert_eq!(again.values, 57 * 19 / 7);

    // no shader catalog at all: values and series still done, stalls skipped with a warning
    struct NoShaders(Replayer);
    impl McpCall for NoShaders {
        fn call(&mut self, tool: &str, args: Value) -> ngfx_client::Result<Value> {
            if tool == "gpu_trace.get_shader_catalog" {
                return Err(ngfx_client::Error::Rpc { code: -32602, message: "schema".into(), data: Value::Null });
            }
            self.0.call(tool, args)
        }
    }
    let id2 = import_oit(&mut st);
    let (r, _) = analyze(&mut NoShaders(fixture("oit_analyze.jsonl.gz")), &mut st, id2, None);
    assert_eq!((r.stall_actions, r.value_errors), (0, 0));
    let meta = st.trace_meta(id2).unwrap();
    assert_eq!(meta.analysis.state, AnalysisStatus::Done);
    assert!(meta.warnings.iter().any(|w| w.contains("stall samples")), "{:?}", meta.warnings);
}

#[test]
fn rt_scene_two_frame_window() {
    let mut st = Store::open_in_memory().unwrap();
    let cancel = AtomicBool::new(false);
    let opts = ImportOptions { metrics: vec!["SM Throughput".into()], exact_values: false, max_value_frames: 200 };
    let id = ingest::import_trace(&mut fixture("rt_scene.jsonl.gz"), &mut st, RT_SCENE_PATH, &opts, &mut |_, _, _, _| {}, &cancel)
        .expect("import");
    let t = std::time::Instant::now();
    let (r, _) = analyze(&mut fixture("rt_scene_analyze.jsonl.gz"), &mut st, id, Some(2));
    eprintln!("rt_scene analysis (replay) {:?}: {r:#?}", t.elapsed());
    let meta = st.trace_meta(id).unwrap();
    assert_eq!((meta.analysis.state, meta.analysis.frames), (AnalysisStatus::Done, 2));
    assert_eq!(r.window_actions, 68);
    assert_eq!(r.value_errors, 0);
    assert_eq!(r.value_calls, 68 * r.metrics_resolved as u64, "derived SM values are not exact: fetched too");
    assert!(r.series_samples > 0);
    assert!(r.stall_actions > 0 && r.stall_rows > 0);
    // series only inside the window
    let alu = st.breakdown_metrics(id).unwrap().into_iter().find(|m| m.name == "SM ALU Pipe Throughput").unwrap();
    let (n, end) = st.series_extent(id, alu.key).unwrap();
    let wend = meta.analysis.window_end_ns.unwrap();
    assert!(end.unwrap() >= wend && end.unwrap() < wend + 200_000.0, "{end:?} vs {wend}");
    assert!(n < 2_000, "{n}");
    // pass breakdowns: the longest passes
    let mut stats = st.pass_stats(id, Some((0, 1)), &[]).unwrap();
    stats.sort_by(|a, b| b.duration_ns.median.total_cmp(&a.duration_ns.median));
    for p in stats.iter().take(3) {
        let pb = st.pass_breakdown(id, p.pass.key, None).unwrap();
        let top_pipe = pb.metrics.iter().filter(|m| m.group == "pipes").max_by(|a, b| {
            a.stats.map_or(0.0, |s| s.median).total_cmp(&b.stats.map_or(0.0, |s| s.median))
        });
        eprintln!(
            "{:<28} {:>9.0} ns  frames {} samples {} mixed {}  top pipe {:?}  top stall {:?}",
            p.pass.label,
            p.duration_ns.median,
            pb.frames_analysed,
            pb.samples,
            pb.mixed,
            top_pipe.map(|m| (m.name.as_str(), m.stats.map(|s| s.median))),
            pb.stalls.first().and_then(|s| s.reasons.first()).map(|r| (r.type_index, r.pct)),
        );
        assert_eq!(pb.frames_analysed, 2);
    }
    let colors = st.stall_colors_packed(id).unwrap();
    assert_eq!(colors.len(), 17_000);
    assert!(colors.iter().filter(|&&c| c != ingest::model::NO_STALL).count() > 0);
    assert!(colors[100..].iter().all(|&c| c == ingest::model::NO_STALL), "outside the window");

    // stall cost control: rt_scene's prior range switch (1.25 s trace → 126 ms) is expensive, so shader
    // work under 1 µs is not sampled (10 of the window's 56 dispatches / draws); the rest fits the plan
    assert_eq!((r.stall_skipped_short, r.stall_skipped_budget), (10, 0));
    assert_eq!(r.stall_actions, 46);
    assert!(r.stall_estimate_ms > 5_000.0 && r.estimated_ms > r.stall_estimate_ms, "{r:?}");
    let actions = st.actions(id).unwrap();
    let analysed: HashSet<u32> = st.stall_analysed_actions(id).unwrap().into_iter().collect();
    assert!(actions.iter().filter(|a| analysed.contains(&a.id)).all(|a| a.end_ns - a.start_ns >= 1_000.0));

    // hotspots: rt_scene's shaders have no source in the trace (compiled without debug info), so the lines
    // are SPIR-V lines of the module ("comp.10000.spv (hash)"), found by the entry point name
    assert_eq!((r.hotspot_shaders, r.hotspot_errors), (22, 0));
    assert!(r.hotspot_lines > 500, "{}", r.hotspot_lines);
    let shaders = st.shaders(id).unwrap();
    let gather = shaders.iter().find(|s| s.name == "gather_far").unwrap();
    assert_eq!(gather.file, "comp.10000.spv (faa5e3917b3fc3e4)");
    let hs = st.shader_hotspots(id, Some(gather.index)).unwrap();
    let top = &hs[0].lines[0];
    assert_eq!((top.file.as_str(), top.line), ("comp.10000.spv (faa5e3917b3fc3e4)", Some(425)));
    assert!(top.line_text.as_deref().is_some_and(|t| t.contains("OpFDiv")), "{top:?}");

    // v8: pass labels name their shaders (rt_scene has no debug names): the catalog's pipeline → shaders binding
    // labels every shader-running pass in the window, the sub-µs ones never stall-sampled included
    let d = st.trace_detail(id).unwrap();
    let label = |k: u32| d.passes.iter().find(|p| p.key == k).map(|p| p.label.clone()).unwrap_or_default();
    for n in &d.pass_label_notes {
        eprintln!("{:>3} {:<44} <- {} [{}]", n.pass_key, label(n.pass_key), n.api_label, n.source);
    }
    let gather_pass = d.passes.iter().find(|p| p.label.contains("gather_far")).expect("a pass named gather_far");
    let note = d.pass_label_notes.iter().find(|n| n.pass_key == gather_pass.key).unwrap();
    assert_eq!((gather_pass.label.as_str(), note.api_label.as_str()), ("#26 gather_far · vkCmdDispatch", "#26 vkCmdDispatch"));
    assert_eq!(note.source, ingest::model::LABEL_SOURCE_PIPELINE);
    assert!(d.pass_label_notes.iter().all(|n| n.source == ingest::model::LABEL_SOURCE_PIPELINE), "every label from the binding");
    assert!(d.action_names.iter().any(|n| n == "gather_far · vkCmdDispatch"));
    assert!(d.passes.iter().filter(|p| p.label.contains("vkCmdCopyBuffer")).all(|p| !p.label.contains(" · ")), "copies keep the API label");
    // the shader display name is the entry point; the module name stays as the file
    assert_eq!(gather.display_name, "gather_far");
    // the analysis warnings are this run's, once each (the replay has no occupancy pages: one warning)
    let meta = st.trace_meta(id).unwrap();
    let kinds: Vec<&str> = meta.warnings.iter().filter_map(|w| ingest::model::analysis_warning_kind(w)).collect();
    assert_eq!(kinds, vec!["occupancy"], "{:?}", meta.warnings);
}

// ------------------------------------------------------------------------------------------------
// Series from the all-metrics store, stall sampling over several ngfx-mcp processes
// ------------------------------------------------------------------------------------------------

/// The OIT replay with a PM sample grid: `sample_timings` comes from a recorded `samples` page (the recording has
/// no grid call), and `samples` of any offset / limit is cut out of the recorded whole series (recorded at offset 0
/// only), so the analysis can fetch just the missing part of a series. Every series call is logged as
/// (metric, sub-metric, offset, limit).
struct WithGrid<T: McpCall> {
    inner: T,
    calls: std::sync::Arc<std::sync::Mutex<Vec<(u64, u64, u64, u64)>>>,
}

impl<T: McpCall> WithGrid<T> {
    fn new(inner: T) -> Self {
        Self { inner, calls: Default::default() }
    }
}

impl<T: McpCall> McpCall for WithGrid<T> {
    fn call(&mut self, tool: &str, args: Value) -> ngfx_client::Result<Value> {
        match args["query"].as_str() {
            Some("sample_timings") => {
                let p = self.inner.call(tool, json!({"trace_id": args["trace_id"], "query": "samples", "metric_index": 33, "sub_metric_index": 0}))?;
                let recs: Vec<Value> = p["records"].as_array().unwrap().iter().map(|r| json!({"sample_index": r["sample_index"], "time_range": r["time_range"]})).collect();
                Ok(json!({"records": recs, "total": p["total"]}))
            }
            Some("samples") => {
                let (m, sub) = (args["metric_index"].as_u64().unwrap(), args["sub_metric_index"].as_u64().unwrap_or(0));
                let offset = args["offset"].as_u64().unwrap_or(0);
                let limit = args["limit"].as_u64().unwrap_or(10_000);
                self.calls.lock().unwrap().push((m, sub, offset, limit));
                let mut p = self.inner.call(tool, json!({"trace_id": args["trace_id"], "query": "samples", "metric_index": m, "sub_metric_index": sub}))?;
                let recs: Vec<Value> = p["records"].as_array().unwrap().iter().skip(offset as usize).take(limit as usize).cloned().collect();
                p["records"] = Value::Array(recs);
                p["offset"] = offset.into();
                Ok(p)
            }
            _ => self.inner.call(tool, args),
        }
    }
}

/// Every stored series sample of a trace: (metric, sub, start) → value.
fn samples_of(st: &Store, id: i64) -> std::collections::BTreeMap<(u32, u32, i64), f64> {
    st.connection()
        .prepare("SELECT metric_index, sub_index, start_ns, value FROM samples WHERE trace_id = ?")
        .unwrap()
        .query_map([id], |r| Ok(((r.get(0)?, r.get(1)?, r.get::<_, f64>(2)? as i64), r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Every stored stall row of a trace: action → (samples, mixed, [(shader, type, samples)]).
type StallRows = std::collections::BTreeMap<u32, (u32, bool, Vec<(u32, u32, u32)>)>;

fn stall_rows(st: &Store, id: i64) -> StallRows {
    let mut out = StallRows::new();
    let c = st.connection();
    let mut q = c.prepare("SELECT action_id, samples, mixed FROM analysed_actions WHERE trace_id = ?").unwrap();
    for r in q.query_map([id], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?, r.get::<_, bool>(2)?))).unwrap() {
        let (a, n, mixed) = r.unwrap();
        assert!(out.insert(a, (n, mixed, Vec::new())).is_none(), "action {a} analysed twice");
    }
    let mut q = c.prepare("SELECT action_id, shader_index, type_index, samples FROM action_stalls WHERE trace_id = ? ORDER BY 1, 2, 3").unwrap();
    for r in q.query_map([id], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?, r.get::<_, u32>(2)?, r.get::<_, u32>(3)?))).unwrap() {
        let (a, s, t, n) = r.unwrap();
        out.get_mut(&a).unwrap().2.push((s, t, n));
    }
    out
}

fn oit_store() -> (Store, i64) {
    let mut st = Store::open_in_memory().unwrap();
    let id = import_oit(&mut st);
    (st, id)
}

/// The breakdown medians of the InterlockColor pass, by metric name.
fn interlock_medians(st: &Store, id: i64) -> Vec<(String, Option<f64>)> {
    let (pass, _) = interlock_color_pass(st, id);
    let pb = st.pass_breakdown(id, pass, None).unwrap();
    pb.metrics.iter().map(|m| (m.name.clone(), m.stats.map(|s| s.median))).collect()
}

/// `analyze` with the per-shader occupancy read from the all-metrics store (`AnalyzeOptions::occupancy_from_store`).
fn analyze_occ_store(mcp: &mut dyn McpCall, st: &mut Store, id: i64, frames: Option<u32>) -> (ingest::AnalysisReport, ()) {
    let opts = ingest::AnalyzeOptions { frames, occupancy_from_store: true, ..ingest::AnalyzeOptions::default() };
    (ingest::analyze_trace_with(mcp, st, id, &opts, &mut |_, _, _, _| {}, &AtomicBool::new(false)).expect("analyze"), ())
}

/// With the PM grid, the analysis keeps one copy of each base series in the all-metrics store (`metric_values`)
/// and copies the window into `samples`: the same rows as paging the series straight into `samples` (within f32
/// rounding, the store's precision), the same per-pass breakdown, the same "Shaders in flight". A trace whose
/// metric store already holds some series whole and one half fetches only the missing half.
#[test]
fn oit_series_come_from_the_metric_store() {
    // legacy: no grid, series paged into `samples`
    let (mut legacy, lid) = oit_store();
    analyze(&mut SynthOccupancy::new(fixture("oit_analyze.jsonl.gz"), 24_347.0, 112), &mut legacy, lid, None);

    // grid: every series fetched once, into metric_values, then copied
    let (mut st, id) = oit_store();
    let mut mcp = SynthOccupancy::new(WithGrid::new(fixture("oit_analyze.jsonl.gz")), 24_347.0, 112);
    let (r, _) = analyze_occ_store(&mut mcp, &mut st, id, None);
    assert_eq!(st.metric_grid_len(id).unwrap(), 112, "the analysis stored the grid");
    assert_eq!(r.series_metrics, 57);
    // known-zero metrics (catalog max 0) are written without a fetch; the rest is fetched once, whole
    let calls: Vec<(u64, u64, u64, u64)> = mcp.inner.calls.lock().unwrap().clone();
    let fetched: HashSet<u64> = calls.iter().filter(|c| !mcp.occ.contains_key(&(c.0 as u32))).map(|c| c.0).collect();
    assert!(calls.iter().filter(|c| !mcp.occ.contains_key(&(c.0 as u32))).all(|c| c.1 == 0 && c.2 == 0), "whole base series: {calls:?}");
    assert_eq!(fetched.len() + r.series_reused, 57);
    assert_eq!(r.series_samples, fetched.len() as u64 * 112);
    assert_eq!(r.series_copied, 57 * 112);
    // the same samples as the legacy run, within f32 rounding
    let (a, b) = (samples_of(&legacy, lid), samples_of(&st, id));
    assert_eq!(a.len(), 64 * 112);
    assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
    for (k, x) in &a {
        assert_eq!(*x as f32, b[k] as f32, "{k:?}");
    }
    // the same breakdown and stall rows
    let (m1, m2) = (interlock_medians(&legacy, lid), interlock_medians(&st, id));
    assert_eq!(m1.len(), m2.len());
    for ((n1, x), (n2, y)) in m1.iter().zip(&m2) {
        assert_eq!(n1, n2);
        match (x, y) {
            (Some(x), Some(y)) => assert!((x - y).abs() <= 1e-6 * x.abs().max(1e-9), "{n1}: {x} vs {y}"),
            (x, y) => assert_eq!(x, y, "{n1}"),
        }
    }
    assert_eq!(stall_rows(&legacy, lid), stall_rows(&st, id));
    // shaders in flight: Occupancy % = Avg Warps × 100 / 48, the same non-zero samples
    assert_eq!((r.occupancy_series, r.occupancy_nonzero, r.occupancy_empty, r.occupancy_fetched), (5, 46 + 33, 3, 5 * 112));
    // (the synthetic series has its own sample times; the grid path takes the grid's: compare per sample index)
    let (o1, o2) = (legacy.shader_occupancy_state(lid).unwrap(), st.shader_occupancy_state(id).unwrap());
    assert_eq!(o1.len(), 5);
    assert_eq!(o1.len(), o2.len());
    for (x, y) in o1.iter().zip(&o2) {
        assert_eq!((x.shader_index, x.next_offset, x.nonzero), (y.shader_index, y.next_offset, y.nonzero));
        assert!((x.peak_pct - y.peak_pct).abs() <= 1e-6 * x.peak_pct.max(1.0), "{x:?} vs {y:?}");
    }
    let w = st.trace_meta(id).unwrap().analysis;
    let fl = st.shaders_in_flight(id, w.window_start_ns.unwrap(), w.window_end_ns.unwrap()).unwrap();
    assert_eq!(fl.shaders.iter().map(|s| s.shader_index).collect::<Vec<_>>(), vec![0, 2]);
    assert!((fl.shaders[0].mean_pct_while_present - 40.0).abs() < 1e-5 && (fl.shaders[1].mean_pct_while_present - 25.0).abs() < 1e-5, "{fl:?}");
    // by default (occupancy_from_store off) "Occupancy %" is paged in the analysis's own session even with a grid
    let (mut dflt, did) = oit_store();
    let mut m4 = SynthOccupancy::new(WithGrid::new(fixture("oit_analyze.jsonl.gz")), 24_347.0, 112);
    let (r4, _) = analyze(&mut m4, &mut dflt, did, None);
    assert_eq!((r4.occupancy_series, r4.occupancy_reused, r4.occupancy_fetched, r4.series_copied), (5, 0, 5 * 112, 57 * 112));
    assert!(m4.inner.calls.lock().unwrap().iter().filter(|c| m4.occ.contains_key(&(c.0 as u32))).all(|c| c.1 == 1), "the Occupancy % sub-metric");
    assert_eq!(dflt.shader_occupancy_state(did).unwrap(), legacy.shader_occupancy_state(lid).unwrap());
    // re-running fetches nothing
    let mut again = SynthOccupancy::new(WithGrid::new(fixture("oit_analyze.jsonl.gz")), 24_347.0, 112);
    let (r2, _) = analyze_occ_store(&mut again, &mut st, id, None);
    assert_eq!((r2.series_metrics, again.inner.calls.lock().unwrap().len(), again.calls), (0, 0, 0));

    // a trace whose metric store already holds 10 series whole and one series' first half (as the metric load would
    // have stored them): those are not fetched again, the half only from sample 56
    let (mut st3, id3) = oit_store();
    st3.set_metric_timings(id3, &st.metric_timings(id).unwrap()).unwrap();
    let mut pre: Vec<u32> = fetched.iter().map(|&m| m as u32).collect();
    pre.sort_unstable();
    pre.truncate(11);
    for (k, &m) in pre.iter().enumerate() {
        let vals = st.metric_base_values(id, &[m], 0, 112).unwrap().remove(&m).unwrap();
        let n = if k == 10 { 56 } else { 112 };
        let mut rec = store::SeriesRecord::new(m);
        rec.coverage.insert(0, n);
        let rows: Vec<(u32, Option<f32>)> = (0..n).map(|i| (i, Some(vals[i as usize] as f32).filter(|x| x.is_finite()))).collect();
        st3.store_metric_page(id3, &rec, &rows).unwrap();
    }
    let mut mcp3 = SynthOccupancy::new(WithGrid::new(fixture("oit_analyze.jsonl.gz")), 24_347.0, 112);
    let (r3, _) = analyze_occ_store(&mut mcp3, &mut st3, id3, None);
    let calls3 = mcp3.inner.calls.lock().unwrap().clone();
    for &m in &pre[..10] {
        assert!(calls3.iter().all(|c| c.0 != u64::from(m)), "metric {m} was stored: not fetched");
    }
    let half: Vec<&(u64, u64, u64, u64)> = calls3.iter().filter(|c| c.0 == u64::from(pre[10])).collect();
    assert_eq!(half, vec![&(u64::from(pre[10]), 0, 56, 56)], "only the missing half");
    assert_eq!(r3.series_reused, r.series_reused + 10);
    assert_eq!(r3.series_samples, r.series_samples - 10 * 112 - 56);
    assert_eq!(samples_of(&st3, id3), samples_of(&st, id));
    // one row per stored sample in the metric store
    let (n, d): (i64, i64) = st3
        .connection()
        .query_row("SELECT count(*), count(DISTINCT (metric_index, sample_index)) FROM metric_values WHERE trace_id = ?", [id3], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!(n, d);
}

/// Stall worker processes for the tests: each a fresh OIT replay whose shader-profile calls take `delay_ms` and
/// are logged as (worker, action range index); with `fail_first` each worker's first shader-profile call times out
/// (its connection is then unusable).
struct Workers {
    log: std::sync::Arc<std::sync::Mutex<Vec<(usize, u64)>>>,
    next: std::sync::atomic::AtomicUsize,
    delay_ms: u64,
    fail_first: bool,
    /// How the worker processes' sessions differ from the analysis's (the shader catalog order is per session).
    session: Session,
}

#[derive(Clone, Copy, PartialEq)]
enum Session {
    /// The same catalog as the analysis's session.
    Same,
    /// Shaders 0 and 1 swap catalog indices (as `vert_2` / `frag_1` of rt_scene trace 4 do between sessions).
    Swapped,
    /// Shader 0 has another name (its identity is not found in the worker's session).
    Renamed,
}

struct WorkerMcp {
    inner: Replayer,
    id: usize,
    log: std::sync::Arc<std::sync::Mutex<Vec<(usize, u64)>>>,
    delay_ms: u64,
    fail: bool,
    session: Session,
}

impl WorkerMcp {
    /// A shader index of this session ↔ the recorded (analysis) session's.
    fn swap(&self, i: u64) -> u64 {
        match (self.session, i) {
            (Session::Swapped, 0) => 1,
            (Session::Swapped, 1) => 0,
            _ => i,
        }
    }
}

impl McpCall for WorkerMcp {
    fn call(&mut self, tool: &str, mut args: Value) -> ngfx_client::Result<Value> {
        if tool == "gpu_trace.get_shader_catalog" && self.session != Session::Same {
            let mut v = self.inner.call(tool, args)?;
            if let Some(recs) = v.get_mut("records").and_then(Value::as_array_mut) {
                for r in recs {
                    if let Some(i) = r.get("shader_index").and_then(Value::as_u64) {
                        r["shader_index"] = json!(self.swap(i));
                        if i == 0 && self.session == Session::Renamed {
                            r["name"] = json!("renamed");
                        }
                    }
                }
            }
            return Ok(v);
        }
        if tool == "gpu_trace.get_shader_profile" {
            if let Some(i) = args["shader_index"].as_u64() {
                args["shader_index"] = json!(self.swap(i));
            }
            if self.fail {
                self.fail = false;
                return Err(ngfx_client::Error::Timeout(1));
            }
            std::thread::sleep(std::time::Duration::from_millis(self.delay_ms));
            if let Some(q) = args["range_selector"]["queue_range_index"].as_u64() {
                self.log.lock().unwrap().push((self.id, q));
            }
        }
        self.inner.call(tool, args)
    }
}

impl Workers {
    fn new(delay_ms: u64, fail_first: bool) -> Self {
        Self { log: Default::default(), next: std::sync::atomic::AtomicUsize::new(1), delay_ms, fail_first, session: Session::Same }
    }

    fn with_session(mut self, session: Session) -> Self {
        self.session = session;
        self
    }

    /// The analysis's own connection (worker 0, never failing).
    fn main(&self) -> WorkerMcp {
        WorkerMcp { inner: fixture("oit_analyze.jsonl.gz"), id: 0, log: self.log.clone(), delay_ms: self.delay_ms, fail: false, session: Session::Same }
    }

    fn open(&self) -> ngfx_client::Result<Box<dyn McpCall + Send>> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(WorkerMcp {
            inner: fixture("oit_analyze.jsonl.gz"),
            id,
            log: self.log.clone(),
            delay_ms: self.delay_ms,
            fail: self.fail_first,
            session: self.session,
        }))
    }
}

fn analyze_on(
    st: &mut Store,
    id: i64,
    workers: &Workers,
    count: usize,
    cancel: &AtomicBool,
    on_stall: &mut dyn FnMut(u64),
) -> ingest::Result<ingest::AnalysisReport> {
    let factory = |_: std::sync::Arc<AtomicBool>| workers.open();
    let pool = ingest::AnalysisWorkers { factory: &factory, count, ram: None };
    let mut main = workers.main();
    ingest::analyze_trace_workers(
        &mut main,
        st,
        id,
        &ingest::AnalyzeOptions::default(),
        Some(&pool),
        &mut |p, d, _, _| {
            if p == "stalls" {
                on_stall(d);
            }
        },
        cancel,
    )
}

/// The stall actions are split over the analysis's own connection and its worker processes: each action is
/// sampled once, all its shaders by one process, and the stored rows are those of a single-process run.
#[test]
fn stall_actions_are_split_across_workers() {
    let (mut single, sid) = oit_store();
    analyze(&mut fixture("oit_analyze.jsonl.gz"), &mut single, sid, None);

    let (mut st, id) = oit_store();
    let workers = Workers::new(20, false);
    let r = analyze_on(&mut st, id, &workers, 3, &AtomicBool::new(false), &mut |_| {}).expect("analyze");
    assert_eq!((r.stall_workers, r.stall_actions, r.stall_errors), (3, 9, 0));
    assert!(r.stall_ms_per_action >= 2.0 * 20.0 && r.stall_wall_ms_per_action < r.stall_ms_per_action, "{r:?}");
    let log = workers.log.lock().unwrap().clone();
    let mut by_action: HashMap<u64, Vec<usize>> = HashMap::new();
    for (w, q) in &log {
        by_action.entry(*q).or_default().push(*w);
    }
    assert_eq!(by_action.len(), 9);
    assert!(by_action.values().all(|w| w.len() == 2 && w[0] == w[1]), "two shaders per action, on one connection: {by_action:?}");
    assert_eq!(log.iter().map(|x| x.0).collect::<HashSet<_>>().len(), 3, "every process sampled: {log:?}");
    assert_eq!(stall_rows(&single, sid), stall_rows(&st, id));
    assert_eq!(st.trace_meta(id).unwrap().analysis.state, AnalysisStatus::Done);
}

/// Cancelled during the stall phase with workers: what was sampled is kept (no action twice) and the workers stop;
/// the resumed run samples only the rest, and the result is a single-process run's.
#[test]
fn stall_workers_cancel_then_resume() {
    let (mut single, sid) = oit_store();
    analyze(&mut fixture("oit_analyze.jsonl.gz"), &mut single, sid, None);
    let reference = stall_rows(&single, sid);

    let (mut st, id) = oit_store();
    let workers = Workers::new(30, false);
    let cancel = AtomicBool::new(false);
    let r = analyze_on(&mut st, id, &workers, 3, &cancel, &mut |done| {
        if done >= 3 {
            cancel.store(true, Ordering::SeqCst);
        }
    });
    assert!(matches!(r, Err(ingest::Error::Cancelled)), "{r:?}");
    assert_eq!(st.trace_meta(id).unwrap().analysis.state, AnalysisStatus::Partial);
    let first = stall_rows(&st, id);
    assert!((3..9).contains(&first.len()), "{}", first.len());
    for (a, rows) in &first {
        assert_eq!(rows, &reference[a], "action {a}");
    }

    let actions = st.actions(id).unwrap();
    let done_qri: HashSet<u64> = first.keys().map(|&a| u64::from(actions[a as usize].queue_range_index)).collect();
    let resumed = Workers::new(5, false);
    let r2 = analyze_on(&mut st, id, &resumed, 3, &AtomicBool::new(false), &mut |_| {}).expect("resume");
    assert_eq!(r2.stall_actions as usize, 9 - first.len());
    let log = resumed.log.lock().unwrap().clone();
    assert!(log.iter().all(|(_, q)| !done_qri.contains(q)), "only the actions not sampled yet");
    assert_eq!(log.iter().map(|x| x.1).collect::<HashSet<_>>().len(), 9 - first.len());
    assert_eq!(stall_rows(&st, id), reference);
    assert_eq!(st.trace_meta(id).unwrap().analysis.state, AnalysisStatus::Done);
}

/// A worker whose connection fails (timeout) stops; its action goes back to the queue and another process samples
/// it, so nothing is missing.
#[test]
fn a_failing_stall_worker_hands_its_action_back() {
    let (mut single, sid) = oit_store();
    analyze(&mut fixture("oit_analyze.jsonl.gz"), &mut single, sid, None);
    let (mut st, id) = oit_store();
    let workers = Workers::new(10, true);
    let r = analyze_on(&mut st, id, &workers, 3, &AtomicBool::new(false), &mut |_| {}).expect("analyze");
    assert_eq!(r.stall_actions, 9);
    assert!(workers.log.lock().unwrap().iter().all(|x| x.0 == 0), "the failed workers stopped");
    assert_eq!(stall_rows(&single, sid), stall_rows(&st, id));
}

/// The shader catalog order differs between ngfx-mcp sessions: a worker whose session has shaders 0 and 1 swapped
/// asks for the shaders by its own indices and stores them under the analysis session's, so the rows are those of
/// a single-process run.
#[test]
fn stall_workers_map_shaders_by_identity() {
    let (mut single, sid) = oit_store();
    analyze(&mut fixture("oit_analyze.jsonl.gz"), &mut single, sid, None);
    let reference = stall_rows(&single, sid);
    assert!(reference.values().any(|r| r.2.iter().any(|x| x.0 <= 1)), "the test needs stall rows of shaders 0 / 1");

    let (mut st, id) = oit_store();
    let workers = Workers::new(20, false).with_session(Session::Swapped);
    let r = analyze_on(&mut st, id, &workers, 3, &AtomicBool::new(false), &mut |_| {}).expect("analyze");
    assert_eq!((r.stall_workers, r.stall_actions, r.stall_errors), (3, 9, 0));
    assert!(workers.log.lock().unwrap().iter().any(|x| x.0 != 0), "the workers sampled");
    assert_eq!(stall_rows(&st, id), reference);
}

/// An action with a shader a worker's session does not identify is sampled by the analysis's own connection.
#[test]
fn unidentified_shaders_stay_on_the_analysis_connection() {
    let (mut single, sid) = oit_store();
    analyze(&mut fixture("oit_analyze.jsonl.gz"), &mut single, sid, None);
    let reference = stall_rows(&single, sid);

    let (mut st, id) = oit_store();
    let workers = Workers::new(10, false).with_session(Session::Renamed);
    let r = analyze_on(&mut st, id, &workers, 3, &AtomicBool::new(false), &mut |_| {}).expect("analyze");
    assert_eq!(r.stall_actions, 9);
    assert_eq!(stall_rows(&st, id), reference);
    // every action whose shaders include shader 0 was sampled on connection 0
    let actions = st.actions(id).unwrap();
    let with0: HashSet<u64> = st
        .connection()
        .prepare("SELECT DISTINCT action_id FROM action_shader_samples WHERE trace_id = ? AND shader_index = 0")
        .unwrap()
        .query_map([id], |r| r.get::<_, u32>(0))
        .unwrap()
        .map(|a| u64::from(actions[a.unwrap() as usize].queue_range_index))
        .collect();
    assert!(!with0.is_empty());
    let log = workers.log.lock().unwrap().clone();
    assert!(log.iter().any(|x| x.0 != 0), "the workers sampled the other actions: {log:?}");
    assert!(log.iter().filter(|x| with0.contains(&x.1)).all(|x| x.0 == 0), "{log:?}");
}

/// Answers the per-line calls the OIT recording lacks (`code_files`, `line_performance`, `source`) and turns the
/// recorded `sass_counters` on, as a shader-profiling capture (`per_line_active_threads_per_warp`) reports them.
struct SynthLines<T: McpCall> {
    inner: T,
    /// Shaders with source files (the others get one intermediate module).
    with_source: HashSet<u32>,
    line_perf_calls: u64,
}

fn sass_on(v: &mut Value, inst: u64) {
    match v {
        Value::Object(m) => {
            if let Some(sc) = m.get_mut("sass_counters") {
                *sc = json!({"available": true, "inst_executed": inst, "thread_inst_executed_pred_on": inst * 16, "active_threads_per_warp": 16.5});
            }
            for (_, x) in m.iter_mut() {
                sass_on(x, inst);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| sass_on(x, inst)),
        _ => {}
    }
}

impl<T: McpCall> McpCall for SynthLines<T> {
    fn call(&mut self, tool: &str, args: Value) -> ngfx_client::Result<Value> {
        let si = args["shader_index"].as_u64().unwrap_or(0) as u32;
        let ft = args["file_type"].as_str().or(args["source_type"].as_str()).unwrap_or("source").to_string();
        let has = ft == "intermediate" || self.with_source.contains(&si);
        match (tool, args["query"].as_str()) {
            ("gpu_trace.get_shader_code", Some("code_files")) => {
                let recs = if has { vec![json!({"file_index": 0, "name": format!("{ft}{si}.x"), "line_count": 30})] } else { vec![] };
                Ok(json!({"records": recs, "total": recs.len()}))
            }
            ("gpu_trace.get_shader_profile", Some("line_performance")) => {
                self.line_perf_calls += 1;
                assert_eq!(args["range_selector"]["type"], "time_range");
                let recs: Vec<Value> = (1..=30u64)
                    .map(|l| {
                        let (n, inst) = if l % 10 == 0 { (100 * l, 7 * l) } else if l == 3 { (0, 50) } else { (0, 0) };
                        json!({"line_number": l, "performance": {"self": {"sample_count": n, "percent_of_total": 0.0,
                            "sass_counters": {"available": true, "inst_executed": inst, "thread_inst_executed_pred_on": inst * 20,
                                              "active_threads_per_warp": if inst > 0 { 20.0 + l as f64 / 10.0 } else { 0.0 }},
                            "stall_reasons": [{"type_index": LGSB, "sample_count": n}]}, "total": null}})
                    })
                    .collect();
                Ok(json!({"records": recs, "total": 30, "records_truncated": false}))
            }
            ("gpu_trace.get_shader_code", Some("source")) => {
                let first = args["line_number"].as_u64().unwrap_or(1);
                let recs: Vec<Value> = (first..=30).map(|l| json!({"line_number": l, "text": format!("line {l} of {si}")})).collect();
                Ok(json!({"records": recs, "total": 30}))
            }
            ("gpu_trace.get_shader_profile", Some("performance" | "hotspots_shader")) => {
                let mut v = self.inner.call(tool, args)?;
                sass_on(&mut v, 1000);
                Ok(v)
            }
            _ => self.inner.call(tool, args),
        }
    }
}

#[test]
fn shader_lines_and_sass_counters_are_stored() {
    let mut st = Store::open_in_memory().unwrap();
    let id = import_oit(&mut st);
    assert_eq!(st.capture_info(id).unwrap(), None, "an imported file without SASS counters says nothing");
    let mut m = SynthLines { inner: fixture("oit_analyze.jsonl.gz"), with_source: [0].into_iter().collect(), line_perf_calls: 0 };
    let (r, phases) = analyze(&mut m, &mut st, id, None);
    assert!(phases.iter().any(|x| x.0 == "lines"), "phase lines missing");
    assert_eq!((r.line_shaders, r.line_errors), (5, 0));
    assert_eq!(r.sass_shaders, 5);
    assert_eq!(r.line_rows, 5 * 4, "3 sampled lines + 1 line with executed instructions only, per shader");
    // shader 0 has source files: its lines come from them; the others from the intermediate module
    let l0 = st.shader_lines(id, 0, store::LineSort::Samples, 0, 100).unwrap().unwrap();
    assert_eq!(l0.source_type, "source");
    assert_eq!((l0.code_lines, l0.total, l0.lines.len()), (30, 4, 4));
    assert_eq!(l0.lines[0].line, 30);
    assert_eq!(l0.lines[0].text.as_deref(), Some("line 30 of 0"));
    assert!((l0.lines[0].pct_of_shader - 100.0 * 3000.0 / l0.samples as f64).abs() < 1e-9);
    assert_eq!(l0.lines[0].stalls[0].type_index, LGSB);
    assert_eq!(l0.lines[0].stalls[0].pct, 100.0);
    let s = l0.lines[0].sass.unwrap();
    assert_eq!((s.inst_executed, s.thread_inst_executed_pred_on, s.active_threads_per_warp), (210, 4200, 23.0));
    assert_eq!(l0.sass.unwrap().inst_executed, 1000);
    let l1 = st.shader_lines(id, 1, store::LineSort::Samples, 0, 100).unwrap().unwrap();
    assert_eq!(l1.source_type, "intermediate");
    // the sorts
    let by_inst = st.shader_lines(id, 0, store::LineSort::InstExecuted, 0, 100).unwrap().unwrap();
    assert_eq!(by_inst.lines.iter().map(|l| l.line).collect::<Vec<_>>(), vec![30, 20, 10, 3]);
    let div = st.shader_lines(id, 0, store::LineSort::Divergence, 0, 2).unwrap().unwrap();
    assert_eq!(div.lines.iter().map(|l| l.line).collect::<Vec<_>>(), vec![3, 10]);
    assert_eq!(div.total, 4);
    let by_line = st.shader_lines(id, 0, store::LineSort::Line, 1, 2).unwrap().unwrap();
    assert_eq!(by_line.lines.iter().map(|l| l.line).collect::<Vec<_>>(), vec![10, 20]);
    // hot lines carry the line counters too, and say how many lines are stored
    let hs = st.shader_hotspots(id, Some(0)).unwrap();
    assert!(hs[0].lines.iter().all(|l| l.sass.is_some()));
    assert_eq!((hs[0].sass.unwrap().inst_executed, hs[0].lines_stored), (1000, 4));
    // the trace now says its timings are perturbed, from the data alone
    let c = st.capture_info(id).unwrap().unwrap();
    assert!(c.sass_counters_found && c.timings_perturbed && c.preset.is_none());
    assert!(st.trace_detail(id).unwrap().capture.is_some());
    // a re-run skips the shaders already read for the same window
    let calls = m.line_perf_calls;
    analyze(&mut m, &mut st, id, None);
    assert_eq!(m.line_perf_calls, calls);
    // deleting the trace removes the rows
    st.delete_trace(id).unwrap();
    assert_eq!(count(&st, "SELECT count(*) FROM shader_lines WHERE trace_id = ?", id), 0);
}

#[test]
fn collect_record_marks_the_capture() {
    let mut st = Store::open_in_memory().unwrap();
    let id = import_oit(&mut st);
    let eff = json!({"per_line_active_threads_per_warp": true, "pc_samples_per_pm_interval_per_sm": 2000, "pc_sampling_interval_cycles": 2048});
    st.set_trace_capture(id, ingest::model::CollectPreset::ShaderProfiling, &eff).unwrap();
    st.set_trace_capture(id, ingest::model::CollectPreset::ShaderProfiling, &eff).unwrap();
    assert_eq!(count(&st, "SELECT count(*) FROM trace_capture WHERE trace_id = ?", id), 1);
    let c = st.trace_detail(id).unwrap().capture.unwrap();
    assert_eq!(c.preset, Some(ingest::model::CollectPreset::ShaderProfiling));
    assert!(c.timings_perturbed && c.per_line_sass_counters && !c.sass_counters_found);
    assert_eq!((c.pc_samples_per_pm_interval_per_sm, c.pc_sampling_interval_cycles), (Some(2000), Some(2048)));
    st.set_trace_capture(id, ingest::model::CollectPreset::Metrics, &json!(null)).unwrap();
    let c = st.capture_info(id).unwrap().unwrap();
    assert!(!c.timings_perturbed && c.note.is_none());
}

/// An explicit window (a click on a "not analysed" gap): only its actions, recorded as one more analysed window; the
/// default window and the estimate see it.
#[test]
fn oit_explicit_window() {
    let mut st = Store::open_in_memory().unwrap();
    let id = import_oit(&mut st);
    let d = st.trace_detail(id).unwrap();
    let f2 = (d.frames[2].start_ns, d.frames[2].end_ns);
    // before any analysis: every breakdown metric counts, nothing is capped without a budget
    let est = ingest::analyze::estimate_analysis(&st, id, f2.0, f2.1, None).unwrap();
    let actions = st.actions(id).unwrap();
    let frame2: Vec<u32> = actions.iter().filter(|a| a.frame == Some(2)).map(|a| a.id).collect();
    assert_eq!(est.actions as usize, frame2.len());
    assert_eq!(est.frames, 1);
    assert!(!est.capped && est.estimated_ms > 0.0 && est.estimated_ms == est.requested_ms, "{est:?}");
    // a tiny budget moves the end earlier
    let capped = ingest::analyze::estimate_analysis(&st, id, f2.0, f2.1, Some(1.0)).unwrap();
    assert!(capped.capped && capped.t1_ns < f2.1 && capped.actions >= 1 && capped.estimated_ms < est.estimated_ms, "{capped:?}");

    let cancel = AtomicBool::new(false);
    let opts = ingest::AnalyzeOptions { window: Some(f2), hotspots: false, ..ingest::AnalyzeOptions::default() };
    let r = ingest::analyze_trace_with(&mut fixture("oit_analyze.jsonl.gz"), &mut st, id, &opts, &mut |_, _, _, _| {}, &cancel)
        .expect("analyze");
    assert_eq!(r.window_actions, frame2.len());
    let a = st.trace_meta(id).unwrap().analysis;
    assert_eq!(a.state, AnalysisStatus::Done);
    // the default window is untouched (never analysed)
    assert_eq!((a.frames, a.window_start_ns, a.window_end_ns), (0, None, None));
    assert_eq!(a.windows, vec![ingest::model::AnalysedSpan { start_ns: f2.0, end_ns: f2.1 }]);
    assert!(a.partial.is_empty());
    let alu = st.breakdown_metrics(id).unwrap().into_iter().find(|m| m.name == "SM ALU Pipe Throughput").unwrap();
    let with_values = st.exact_value_actions(id, alu.key).unwrap();
    assert_eq!(with_values.len(), frame2.len());
    assert!(with_values.iter().all(|a| frame2.contains(a)));
    assert!(st.stall_analysed_actions(id).unwrap().iter().all(|a| frame2.contains(a)));
    // the window's values are done: estimating it again finds no value call or stall action left
    let again = ingest::analyze::estimate_analysis(&st, id, f2.0, f2.1, None).unwrap();
    assert_eq!((again.value_calls, again.stall_actions), (0, 0), "{again:?}");

    // then the default window (frame 0): both are listed
    let _ = analyze(&mut fixture("oit_analyze.jsonl.gz"), &mut st, id, Some(1));
    let a = st.trace_meta(id).unwrap().analysis;
    assert_eq!(a.frames, 1);
    assert_eq!(
        a.windows,
        vec![
            ingest::model::AnalysedSpan { start_ns: d.frames[0].start_ns, end_ns: d.frames[0].end_ns },
            ingest::model::AnalysedSpan { start_ns: f2.0, end_ns: f2.1 }
        ]
    );
    // frames analysed of the interlock pass: frames 0 and 2
    let (pass, _) = interlock_color_pass(&st, id);
    assert_eq!(st.pass_breakdown(id, pass, None).unwrap().frames_analysed, 2);
}
