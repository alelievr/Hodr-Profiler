//! Query latency of the all-metrics reads on a real store (docs/ALL_METRICS.md): every view's group lanes over the
//! whole trace and over a 10 ms window, the views' pass stats, the catalog and the views.
//!
//! ```text
//! cargo run -p store --release --example metric_latency -- <profiles.duckdb> <trace id>
//! ```
//! Opens the store read-only (the app must not be running).

use std::time::Instant;

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cfg = duckdb::Config::default().access_mode(duckdb::AccessMode::ReadOnly).expect("config");
    let conn = duckdb::Connection::open_with_flags(&args[1], cfg).expect("open read-only");
    let st = store::Store::from_connection(conn).expect("store");
    let id: i64 = args[2].parse().expect("trace id");
    let meta = st.trace_meta(id).expect("meta");
    let dur = meta.duration_ns;
    // warm up (first query pays the file read)
    let t = Instant::now();
    let views = st.metric_views(id).expect("views");
    println!("metric_views (cold): {:.1} ms", ms(t));
    let t = Instant::now();
    let views2 = st.metric_views(id).expect("views");
    println!("metric_views: {:.1} ms ({} views)", ms(t), views2.len());
    let t = Instant::now();
    let cat = st.metric_catalog(id).expect("catalog");
    println!("metric_catalog: {:.1} ms ({} metrics)", ms(t), cat.len());
    let mid = dur * 0.5;
    let mut worst_full = 0f64;
    let mut worst_win = 0f64;
    let mut all_full = Vec::new();
    for v in &views {
        let mut line = format!("{:10}", v.id);
        let mut view_full = 0.0;
        let mut view_win = 0.0;
        for g in &v.groups {
            let lanes: Vec<model::LaneSpec> = g.lanes.iter().map(|l| l.lane).collect();
            // as the UI asks: ≈ 1 bucket per device px for strips / stacks, 2 for lines (3200 px plot)
            let t = Instant::now();
            let b = st.metric_lanes(id, &lanes, 0.0, dur, 3200).expect("lanes");
            let f = ms(t);
            let t = Instant::now();
            let _ = st.metric_lanes(id, &lanes, mid, mid + 10e6, 3200).expect("lanes");
            let w = ms(t);
            view_full += f;
            view_win += w;
            worst_full = worst_full.max(f);
            worst_win = worst_win.max(w);
            all_full.push(f);
            line += &format!(" {}:{}l {:.0}/{:.0}ms {}KiB", g.id, lanes.len(), f, w, b.len() / 1024);
        }
        println!("{line}  | view total {view_full:.0} ms full, {view_win:.0} ms 10ms-window");
    }
    all_full.sort_by(|a, b| a.total_cmp(b));
    println!(
        "group lanes, whole trace: median {:.1} ms, worst {:.1} ms; 10 ms window worst {:.1} ms",
        all_full[all_full.len() / 2],
        worst_full,
        worst_win
    );
    // pass stats of each view's columns (all frames)
    for v in &views {
        let lanes: Vec<model::LaneSpec> = v.groups.iter().flat_map(|g| g.stats.iter().filter_map(|&i| g.lanes.get(i as usize)).map(|l| l.lane)).collect();
        let sums: Vec<bool> = v.groups.iter().flat_map(|g| g.stats.iter().filter_map(|&i| g.lanes.get(i as usize)).map(|l| l.sums)).collect();
        let t = Instant::now();
        let r = st.metric_pass_stats(id, None, &lanes, &sums).expect("pass stats");
        println!("pass stats {:10} {} cols × {} passes: {:.1} ms", v.id, lanes.len(), r.len(), ms(t));
    }
}
