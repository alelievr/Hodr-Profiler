//! Real-store check of the GPU idle / outside-app activity and the atomics analysis, with timings.
//! `cargo run -p store --release --example idle_atomics -- <db> <trace> [activity | atomics [f0 f1] | pass <key> [f0 f1] | range <t0> <t1>]`
use std::time::Instant;

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let st = store::Store::open(std::path::Path::new(&a[0])).expect("open");
    let id: i64 = a[1].parse().expect("trace");
    let what = a.get(2).map_or("activity", String::as_str);
    let num = |i: usize| a.get(i).and_then(|x| x.parse::<f64>().ok());
    match what {
        "activity" => {
            let mut times = Vec::new();
            let mut act = None;
            for _ in 0..5 {
                let t = Instant::now();
                act = Some(st.gpu_activity(id).expect("activity"));
                times.push(ms(t));
            }
            let t = Instant::now();
            let sig = st.gpu_activity_signature(id).expect("sig");
            println!("signature {:.2} ms ({} chars)", ms(t), sig.len());
            let act = act.unwrap();
            let t = Instant::now();
            let cols = model::GpuActivityCols::from(&act);
            let json = serde_json::to_string(&cols).unwrap();
            println!("gpu_activity: {times:.1?} ms; wire {} KB, to cols + json {:.1} ms", json.len() / 1024, ms(t));
            println!("{:#?}", act.stats);
            for n in &act.notes {
                println!("note: {n}");
            }
            let between: Vec<&model::IdleGap> = act.gaps.iter().filter(|g| g.kind != model::GapKind::InsideSubmit).collect();
            let inside: Vec<&model::IdleGap> = act.gaps.iter().filter(|g| g.kind == model::GapKind::InsideSubmit).collect();
            let tot = |v: &[&model::IdleGap]| v.iter().map(|g| g.dur()).sum::<f64>() / 1e6;
            let mx = |v: &[&model::IdleGap]| v.iter().map(|g| g.dur()).fold(0.0, f64::max) / 1e3;
            println!("between: {} gaps, {:.2} ms, max {:.1} µs", between.len(), tot(&between), mx(&between));
            println!("inside: {} gaps, {:.2} ms, max {:.1} µs", inside.len(), tot(&inside), mx(&inside));
            let mut ins: Vec<f64> = inside.iter().map(|g| g.dur()).collect();
            ins.sort_by(f64::total_cmp);
            println!("inside median {:?} p90 {:?}", model::quantile(&ins, 0.5), model::quantile(&ins, 0.9));
            for g in act.gaps.iter().filter(|g| g.outlier) {
                println!("outlier {:?} {:.3}–{:.3} ms = {:.1} µs (×{:.2} median) prev {:?} next {:?} active {:.1} µs", g.kind, g.start_ns / 1e6, g.end_ns / 1e6, g.dur() / 1e3, g.dur() / act.stats.median_gap_ns.unwrap_or(1.0), g.prev, g.next, g.active_ns / 1e3);
            }
            // burst durations and edge distances
            let mut hist = std::collections::BTreeMap::new();
            for b in &act.bursts {
                *hist.entry(((b.end_ns - b.start_ns) / 1e3).round() as i64).or_insert(0) += 1;
            }
            println!("burst durations µs: {hist:?}");
            let mut eh = std::collections::BTreeMap::new();
            for b in act.bursts.iter().filter(|b| b.place != model::BurstPlace::InSubmit) {
                *eh.entry(b.edge_dist_ns.map_or(-1, |d| (d / 10e3).floor() as i64 * 10)).or_insert(0) += 1;
            }
            println!("edge distance (10 µs bins) of bursts outside submits: {eh:?}");
            let mut en = std::collections::BTreeMap::new();
            for b in &act.bursts {
                *en.entry(model::engine_names(b.engines).join("+")).or_insert(0) += 1;
            }
            println!("burst engines: {en:?}");
            for b in act.bursts.iter().filter(|b| b.place == model::BurstPlace::Elsewhere).take(10) {
                println!("elsewhere {:.3} ms {:.1} µs {:?} dist {:?} peak {:.1}", b.start_ns / 1e6, (b.end_ns - b.start_ns) / 1e3, model::engine_names(b.engines), b.edge_dist_ns, b.peak_pct);
            }
            for p in act.preempt.iter().take(10) {
                println!("preempt {:.3} ms {} samples action {}", p.start_ns / 1e6, p.samples, p.action);
            }
            let s = model::idle_summary(&act, 0.0, f64::MAX, 5);
            println!("whole trace summary: between {:.2} ms / {} · inside {:.2} ms / {} · outliers {} · bursts {} ({:.1} µs)", s.between_ns / 1e6, s.between_count, s.inside_ns / 1e6, s.inside_count, s.outlier_count, s.bursts, s.burst_ns / 1e3);
        }
        "atomics" => {
            let frames = match (num(3), num(4)) {
                (Some(a), Some(b)) => Some((a as u32, b as u32)),
                _ => None,
            };
            let t = Instant::now();
            let p = st.atomic_passes(id, frames).expect("passes");
            println!("atomic_passes {:.1} ms", ms(t));
            let d = st.trace_detail(id).expect("detail");
            for (k, v) in p {
                let label = d.passes.iter().find(|x| x.key == k).map(|x| x.label.clone()).unwrap_or_default();
                let f = |s: &Option<model::Stats>| s.map_or("–".to_string(), |s| format!("med {:.0} max {:.0} n {}", s.median, s.max, s.n));
                println!("pass {k} {label}: global {} · surface {} · shared {}", f(&v[0]), f(&v[1]), f(&v[2]));
            }
        }
        "pass" | "range" => {
            let scope = if what == "pass" {
                let frames = match (num(4), num(5)) {
                    (Some(a), Some(b)) => Some((a as u32, b as u32)),
                    _ => None,
                };
                store::MemoryScope::Pass { pass_key: num(3).expect("key") as u32, frames, window: None }
            } else {
                store::MemoryScope::Range { t0: num(3).expect("t0"), t1: num(4).expect("t1") }
            };
            let mut times = Vec::new();
            let mut r = None;
            for _ in 0..5 {
                let t = Instant::now();
                r = Some(st.atomics_analysis(id, scope).expect("atomics"));
                times.push(ms(t));
            }
            println!("atomics_analysis {times:.1?} ms");
            println!("{}", serde_json::to_string_pretty(&r.unwrap()).unwrap());
        }
        _ => eprintln!("unknown mode {what}"),
    }
}
