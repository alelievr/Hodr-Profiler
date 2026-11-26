//! Memory analysis on a real store (docs/MEMORY_ANALYSIS.md), with timings:
//! `cargo run -p store --release --example memory_analysis -- <db> <trace> pass <pass_key> [frame0 frame1]`
//! `cargo run -p store --release --example memory_analysis -- <db> <trace> range <t0_ns> <t1_ns>`
//! `cargo run -p store --release --example memory_analysis -- <db> <trace> lanes <t0_ns> <t1_ns>` (Memory view lanes)
//! Opens the database as given (use a copy of the app's store).

use std::time::Instant;

use store::{MemoryScope, Store};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 5 {
        eprintln!("usage: memory_analysis <db> <trace> pass <key> [f0 f1] | range <t0> <t1> | lanes <t0> <t1>");
        std::process::exit(2);
    }
    let st = Store::open(std::path::Path::new(&a[1])).expect("open store");
    let trace: i64 = a[2].parse().expect("trace id");
    let num = |i: usize| a.get(i).map(|x| x.parse::<f64>().expect("number"));
    if a[3] == "lanes" {
        let views = st.metric_views(trace).expect("views");
        let mem = views.iter().find(|v| v.id == "memory").expect("memory view");
        for g in mem.groups.iter().take(2) {
            println!("group {} ({} lanes): {:?}", g.id, g.lanes.len(), g.lanes.iter().map(|l| &l.label).collect::<Vec<_>>());
        }
        let lanes: Vec<model::LaneSpec> = mem.groups.iter().take(2).flat_map(|g| g.lanes.iter().map(|l| l.lane)).collect();
        let (t0, t1) = (num(4).unwrap(), num(5).unwrap());
        let mut times = Vec::new();
        for _ in 0..10 {
            let t = Instant::now();
            let s = st.metric_range_stats(trace, &lanes, t0, t1).expect("stats");
            times.push(t.elapsed().as_secs_f64() * 1e3);
            if times.len() == 1 {
                for (l, x) in mem.groups.iter().take(2).flat_map(|g| g.lanes.iter()).zip(&s) {
                    println!("  {:32} mean {:?} max {:?} stored {:.0} ns", l.label, x.mean, x.max, x.covered_ns);
                }
            }
            let t = Instant::now();
            let _ = st.metric_lanes(trace, &lanes, t0, t1, 3200).expect("lanes");
            times.push(t.elapsed().as_secs_f64() * 1e3);
        }
        println!("range stats / metric_lanes (3200 buckets) ms: {:?}", times.iter().map(|x| (x * 10.0).round() / 10.0).collect::<Vec<_>>());
        return;
    }
    let scope = match a[3].as_str() {
        "pass" => MemoryScope::Pass {
            pass_key: a[4].parse().expect("pass key"),
            frames: match (a.get(5), a.get(6)) {
                (Some(x), Some(y)) => Some((x.parse().expect("f0"), y.parse().expect("f1"))),
                _ => None,
            },
            window: None,
        },
        _ => MemoryScope::Range { t0: num(4).unwrap(), t1: num(5).unwrap() },
    };
    let mut times = Vec::new();
    let mut out = None;
    for _ in 0..10 {
        let t = Instant::now();
        out = Some(st.memory_analysis(trace, scope).expect("memory analysis"));
        times.push(t.elapsed().as_secs_f64() * 1e3);
    }
    let mut sorted = times.clone();
    sorted.sort_by(f64::total_cmp);
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
    eprintln!("memory_analysis ms: first {:.1}, median {:.1}, best {:.1}", times[0], sorted[5], sorted[0]);
}
