//! "Shaders in flight" of a trace in a store file: the shaders resident over [t0, t1) (% of the GPU's warp slots,
//! `Store::shaders_in_flight`, the numbers of the `shaders_in_flight` MCP tool) and the timing of the timeline's
//! `get_category_lanes("shaders")` over that range (median / max of 15 calls, after one warm-up call).
//!
//!   cargo run -p profile-mcp --release --example in_flight -- <profiles.duckdb> <trace id> <t0 ns> <t1 ns> [buckets [shader f0 f1]]
//!
//! With `shader f0 f1` it also prints `get_shader_breakdown` of that shader over frames f0..=f1.

use std::path::PathBuf;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let num = |i: usize| args.get(i).and_then(|v| v.parse::<f64>().ok());
    let (Some(db), Some(trace), Some(t0), Some(t1)) = (args.first(), args.get(1).and_then(|t| t.parse::<i64>().ok()), num(2), num(3)) else {
        eprintln!("usage: in_flight <profiles.duckdb> <trace id> <t0 ns> <t1 ns> [buckets [shader f0 f1]]");
        std::process::exit(2);
    };
    let buckets = num(4).map(|b| b as u32).unwrap_or(2000);
    let store = store::Store::open(&PathBuf::from(db)).expect("open store");
    let f = store.shaders_in_flight(trace, t0, t1).expect("shaders_in_flight");
    println!(
        "trace {trace} [{t0}, {t1}) ns: covered {:.0} ns, warp slots in use {:.2}%, {} resident shaders",
        f.covered_ns,
        f.total_pct,
        f.shaders.len()
    );
    println!("{:<44} {:>6} {:>9} {:>8} {:>10} {:>10} {:>9}", "shader", "stage", "mean %", "max %", "mean w/SM", "max w/SM", "present");
    for s in &f.shaders {
        println!(
            "{:<44} {:>6} {:>9.2} {:>8.2} {:>10.2} {:>10.2} {:>7.0}µs",
            format!("{} ({})", s.name, s.shader_index),
            s.stage,
            s.mean_pct,
            s.max_pct,
            s.mean_warps,
            s.max_warps_per_sm,
            s.present_ns / 1000.0
        );
    }
    let call = || store.category_envelope(trace, model::SHADERS_CATEGORY, t0, t1, buckets, model::EnvelopeSource::Samples).expect("category_envelope");
    let buf = call();
    let mut ms: Vec<f64> = (0..15)
        .map(|_| {
            let t = Instant::now();
            let b = call();
            std::hint::black_box(b.len());
            t.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    ms.sort_by(f64::total_cmp);
    let lanes = u32::from_le_bytes(buf[0..4].try_into().unwrap());
    println!(
        "get_category_lanes(\"shaders\", {buckets} buckets): {lanes} lanes, {} bytes, median {:.2} ms, max {:.2} ms",
        buf.len(),
        ms[ms.len() / 2],
        ms[ms.len() - 1]
    );
    // optional: the Breakdown tab's shader block (get_shader_breakdown) of one shader over frames [f0, f1]
    if let (Some(shader), Some(f0), Some(f1)) = (num(5), num(6), num(7)) {
        let t = Instant::now();
        let b = store.shader_breakdown(trace, shader as u32, Some((f0 as u32, f1 as u32))).expect("shader_breakdown");
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        let mut v = serde_json::to_value(&b).unwrap();
        if let Some(h) = v.get_mut("hotspots").and_then(|h| h.get_mut("lines")).and_then(|l| l.as_array_mut()) {
            h.truncate(3);
        }
        println!("get_shader_breakdown({shader}, frames {f0}..={f1}) in {ms:.2} ms:\n{}", serde_json::to_string_pretty(&v).unwrap());
    }
}
