//! Live smoke test of the app's import path without a window: the job runner with the real
//! `ngfx-mcp.exe` (StdioClient) imports a trace into a temporary store, then the read commands run.
//!
//! cargo run -p hodr-profiler --example smoke_import -- <trace.ngfx-gputrace> [--cancel-after-ms N]
//! cargo run -p hodr-profiler --example smoke_import -- <app.exe> [--cancel-after-ms N]   (collect: frame 120, 3 frames, metrics preset)
//!
//! Prints per-phase timings (from the `job-progress` events) and read timings. With
//! `--cancel-after-ms`, cancels the job after N ms and reports how fast it stopped.
//! The analyze job queued after the import (feature 3) is awaited too: its phase timings, window,
//! stall rows, breakdown read timings and the breakdown of the 3 longest passes are printed.
//! `--no-analysis` skips that.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hodr_profiler_lib::backend::Backend;
use hodr_profiler_lib::db::{Db, DbSlot};
use hodr_profiler_lib::jobs::{Emitter, JobEvent, JobSpec, stdio_factory};
use hodr_profiler_lib::settings::Settings;
use model::{ImportOptions, MetricKey};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(trace) = args.first().cloned() else {
        eprintln!("usage: smoke_import <trace.ngfx-gputrace> [--cancel-after-ms N]");
        std::process::exit(2);
    };
    let cancel_after = args.iter().position(|a| a == "--cancel-after-ms").and_then(|i| args.get(i + 1)).and_then(|v| v.parse::<u64>().ok());

    let dir = std::env::temp_dir().join(format!("hodr-profiler-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db_path = dir.join("profiles.duckdb");
    let db = Db::open(&db_path).expect("open store");
    let raw = db.connection().expect("store connection");
    let no_analysis = args.iter().any(|a| a == "--no-analysis");

    let (tx, rx) = mpsc::channel::<(Instant, JobEvent)>();
    let tx = Mutex::new(tx);
    let emit: Emitter = Arc::new(move |e| {
        let _ = tx.lock().map(|t| t.send((Instant::now(), e)));
    });
    let b = Backend::new(DbSlot::ready(db), Settings::defaults(&dir), None, stdio_factory(), emit);
    b.start_worker().expect("worker");

    let t0 = Instant::now();
    let spec = if trace.to_ascii_lowercase().ends_with(".exe") {
        let request = model::CollectRequest {
            executable: trace.clone(),
            arguments: vec![],
            working_dir: std::path::Path::new(&trace).parent().map(|p| p.to_string_lossy().into_owned()),
            trigger_type: "frame".into(),
            trigger_value: 120,
            limit_frames: Some(3),
            limit_submits: None,
            preset: model::CollectPreset::Metrics,
        };
        JobSpec::Collect { request, options: ImportOptions::default() }
    } else {
        JobSpec::Import { path: trace.clone(), options: ImportOptions::default() }
    };
    let job = b.enqueue(spec);
    let mut phases: Vec<(String, Instant, u64, u64, String)> = Vec::new();
    let mut n_events = 0u32;
    let mut cancel_at = None;
    let done = loop {
        if let (Some(ms), None) = (cancel_after, cancel_at) {
            if t0.elapsed() >= Duration::from_millis(ms) {
                b.cancel_job(job);
                cancel_at = Some(Instant::now());
                println!("cancel requested at {} ms", t0.elapsed().as_millis());
            }
        }
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok((at, JobEvent::Progress(p))) => {
                n_events += 1;
                match phases.last_mut() {
                    Some(last) if last.0 == p.phase => {
                        last.2 = p.done;
                        last.3 = p.total;
                        last.4 = p.message;
                    }
                    _ => phases.push((p.phase, at, p.done, p.total, p.message)),
                }
            }
            Ok((at, JobEvent::Done(d))) => break (at, d),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if t0.elapsed() > Duration::from_secs(900) {
                    panic!("no job-done after 15 min");
                }
            }
            Err(e) => panic!("{e}"),
        }
    };
    let (end, done) = done;
    println!("job-done after {:.2} s: {done:?} ({n_events} progress events)", end.duration_since(t0).as_secs_f64());
    print_phases(&phases, end);
    if let Some(c) = cancel_at {
        println!("stopped {:.0} ms after cancel", end.duration_since(c).as_secs_f64() * 1e3);
        print_ngfx_processes();
        b.shutdown(Duration::from_secs(3));
        return;
    }
    let Some(id) = done.trace_id else {
        b.shutdown(Duration::from_secs(3));
        std::process::exit(1);
    };
    print_ngfx_processes();

    if !no_analysis {
        analysis(&b, &rx, job + 1, id, &raw);
    }

    let time = |name: &str, f: &mut dyn FnMut() -> String| {
        let t = Instant::now();
        let what = f();
        println!("  {name:<20} {:>8.2} ms  {what}", t.elapsed().as_secs_f64() * 1e3);
    };
    println!("reads:");
    let detail = b.trace_detail(id).expect("detail");
    time("list_traces", &mut || format!("{} traces", b.list_traces().unwrap().len()));
    time("get_trace_detail", &mut || {
        let d = b.trace_detail(id).unwrap();
        format!("{} frames, {} queues, {} markers, {} passes, {} metrics", d.frames.len(), d.queues.len(), d.markers.len(), d.passes.len(), d.metrics.len())
    });
    time("get_actions_packed", &mut || format!("{} bytes", b.actions_packed(id).unwrap().len()));
    time("get_ranges_packed", &mut || {
        let n = b.ranges_packed(id).unwrap().len() / model::RANGE_RECORD_BYTES;
        format!("{n} ranges, {} unique range names, {} unique action labels", detail.range_names.len(), detail.action_names.len())
    });
    let mid = detail.api_event_count / 2;
    time("get_api_events", &mut || {
        let p = b.api_events(id, mid, 500).unwrap();
        format!("{} of {} API events from {mid}", p.events.len(), p.total)
    });
    let linked = b.api_events(id, mid, 500).unwrap().events.into_iter().find_map(|e| e.action);
    time("find_api_event", &mut || format!("action {linked:?} -> {:?}", b.find_api_event(id, linked, None).unwrap()));
    let series: Vec<MetricKey> = detail.metrics.iter().filter(|m| m.has_series).map(|m| m.key).collect();
    let values: Vec<MetricKey> = detail.metrics.iter().filter(|m| m.has_values).map(|m| m.key).collect();
    if let Some(&k) = series.first() {
        time("get_series", &mut || format!("{} buckets", b.series(id, k, 0.0, detail.meta.duration_ns, 2000).unwrap().t.len()));
    }
    time("get_pass_stats", &mut || format!("{} passes × {} metrics", b.pass_stats(id, None, None, None, &values).unwrap().len(), values.len()));
    if let Some(p) = detail.passes.first() {
        time("get_pass_frames", &mut || format!("{} frames", b.pass_frames(id, p.key, values.first().copied(), None, None, None).unwrap().len()));
    }
    println!("meta: {:?}", detail.meta);
    b.shutdown(Duration::from_secs(3));
}

type Phases = Vec<(String, Instant, u64, u64, String)>;

fn print_phases(phases: &Phases, end: Instant) {
    for (i, (name, at, d, t, msg)) in phases.iter().enumerate() {
        let next = phases.get(i + 1).map(|p| p.1).unwrap_or(end);
        println!("  {name:<10} {:>8.3} s  ({d}/{t}) {msg}", next.duration_since(*at).as_secs_f64());
    }
}

/// Wait for the auto-queued analyze job, then print what it produced and how fast the reads are.
fn analysis(b: &Backend, rx: &mpsc::Receiver<(Instant, JobEvent)>, job: u64, id: i64, raw: &store::Store) {
    let t0 = Instant::now();
    let mut phases: Phases = Vec::new();
    let (end, done) = loop {
        match rx.recv_timeout(Duration::from_secs(900)) {
            Ok((at, JobEvent::Progress(p))) if p.job_id == job => match phases.last_mut() {
                Some(last) if last.0 == p.phase => {
                    last.2 = p.done;
                    last.3 = p.total;
                    last.4 = p.message;
                }
                _ => phases.push((p.phase, at, p.done, p.total, p.message)),
            },
            Ok((at, JobEvent::Done(d))) if d.job_id == job => break (at, d),
            Ok(_) => {}
            Err(e) => panic!("no analyze job-done: {e}"),
        }
    };
    println!("analyze job-done after {:.2} s: {done:?}", end.duration_since(t0).as_secs_f64());
    print_phases(&phases, end);
    let detail = b.trace_detail(id).expect("detail");
    println!("analysis: {:?}", detail.meta.analysis);
    let q = |sql: &str| -> i64 { raw.connection().query_row(sql, [id], |r| r.get(0)).unwrap_or(-1) };
    println!(
        "  stored: {} resolved metrics, {} stall types, {} shaders, {} analysed actions ({} mixed), {} stall rows, {} shader rows, {} exact values, {} samples",
        q("SELECT count(*) FROM breakdown_metrics WHERE trace_id = ?"),
        q("SELECT count(*) FROM stall_types WHERE trace_id = ?"),
        q("SELECT count(*) FROM shaders WHERE trace_id = ?"),
        q("SELECT count(*) FROM analysed_actions WHERE trace_id = ?"),
        q("SELECT count(*) FROM analysed_actions WHERE trace_id = ? AND mixed"),
        q("SELECT count(*) FROM action_stalls WHERE trace_id = ?"),
        q("SELECT count(*) FROM action_shader_samples WHERE trace_id = ?"),
        q("SELECT count(*) FROM action_values WHERE trace_id = ? AND exact"),
        q("SELECT count(*) FROM samples WHERE trace_id = ?"),
    );
    let warnings: Vec<&String> = detail.meta.warnings.iter().filter(|w| w.contains("breakdown") || w.contains("stall") || w.contains("hader")).collect();
    if !warnings.is_empty() {
        println!("  warnings: {warnings:?}");
    }
    let (Some(w0), Some(w1)) = (detail.meta.analysis.window_start_ns, detail.meta.analysis.window_end_ns) else { return };
    let frames = detail.meta.analysis.frames;
    let types = b.stall_types(id).unwrap_or_default();
    let tname = |i: u32| types.iter().find(|t| t.index == i).map_or("?".to_string(), |t| t.short_name.clone());

    let time = |name: &str, f: &mut dyn FnMut() -> String| {
        let t = Instant::now();
        let what = f();
        println!("  {name:<26} {:>8.2} ms  {what}", t.elapsed().as_secs_f64() * 1e3);
    };
    println!("breakdown reads:");
    let mut stats = b.pass_stats(id, Some(0), Some(frames.saturating_sub(1)), None, &[]).unwrap_or_default();
    stats.sort_by(|a, b| b.duration_ns.median.total_cmp(&a.duration_ns.median));
    if let Some(p) = stats.first() {
        time("get_pass_breakdown", &mut || {
            let pb = b.pass_breakdown(id, p.pass.key, None, None, None, None).unwrap();
            format!("{} metrics, {} shaders", pb.metrics.len(), pb.stalls.len())
        });
    }
    time("get_action_stall_bars", &mut || format!("{} bytes", b.action_stall_bars(id).unwrap().len()));
    time("get_stall_colors", &mut || format!("{} bytes", b.stall_colors(id).unwrap().len()));
    for cat in ["pipes", "stalls", "memory", "stallSamples"] {
        for (src, source) in [("action", model::EnvelopeSource::Action), ("samples", model::EnvelopeSource::Samples)] {
            time(&format!("get_category_lanes {cat}/{src}"), &mut || {
                let v = b.category_lanes(id, cat, w0, w1, 2000, source).unwrap();
                let n = v[24..].chunks(4).filter(|c| !f32::from_le_bytes([c[0], c[1], c[2], c[3]]).is_nan()).count();
                format!("{} bytes, {} non-NaN floats", v.len(), n)
            });
        }
    }
    println!("top 3 passes by median duration (analysed frames):");
    for p in stats.iter().take(3) {
        let Ok(pb) = b.pass_breakdown(id, p.pass.key, None, None, None, None) else { continue };
        let top_pipe = pb
            .metrics
            .iter()
            .filter(|m| m.group == "pipes" && m.name != "SM Throughput")
            .filter_map(|m| m.stats.map(|s| (m.name.as_str(), s.median)))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        let pm_stall = pb
            .metrics
            .iter()
            .filter(|m| m.group == "stalls")
            .filter_map(|m| m.stats.map(|s| (m.name.as_str(), s.median)))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        let get = |n: &str| pb.metrics.iter().find(|m| m.name == n).and_then(|m| m.stats).map_or(f64::NAN, |s| s.median);
        println!(
            "  {:<34} {:>10.1} µs  frames {}  samples {}{}",
            p.pass.label,
            p.duration_ns.median / 1e3,
            pb.frames_analysed,
            pb.samples,
            if pb.mixed { " (mixed)" } else { "" }
        );
        println!(
            "      top pipe {top_pipe:?}  SM {:.1}%  L1TEX {:.1}%  L2 {:.1}%  VRAM {:.1}%  active threads {:.1}/32",
            get("SM Throughput"),
            get("L1TEX Throughput"),
            get("VidL2 Throughput"),
            get("VRAM Total Bandwidth"),
            get("Active Threads Per Warp")
        );
        println!("      top PM stall {pm_stall:?}");
        for s in pb.stalls.iter().take(3) {
            let rs: Vec<String> = s.reasons.iter().take(3).map(|r| format!("{} {:.1}%", tname(r.type_index), r.pct)).collect();
            println!("      shader {} {} {} ({}): {} samples: {}", s.shader_index, s.stage, s.shader_name, s.file, s.samples, rs.join(", "));
        }
    }
}

/// ngfx-mcp.exe processes still alive (should be none once a job ended).
fn print_ngfx_processes() {
    #[cfg(windows)]
    {
        std::thread::sleep(Duration::from_millis(200));
        let out = std::process::Command::new("tasklist").args(["/FI", "IMAGENAME eq ngfx-mcp.exe", "/NH"]).output();
        if let Ok(o) = out {
            let s = String::from_utf8_lossy(&o.stdout);
            let n = s.lines().filter(|l| l.to_ascii_lowercase().contains("ngfx-mcp.exe")).count();
            println!("ngfx-mcp.exe processes alive after the job: {n}");
        }
    }
}
