//! Storage-layout prototype for the all-metrics store (roadmap item 4): size and lane-query time of
//! (A) a columnar `(metric, sub, sample_index, value FLOAT)` table and (B) f32 chunks in BLOBs, on series built
//! from a real trace's stored samples (the analysis-window series tiled over the whole trace).
//! Usage: cargo run -p store --release --example proto_layout -- <source store> <trace id> <out dir> [series]
use std::time::Instant;

use duckdb::{AccessMode, Config, Connection, params};

const CHUNK: usize = 4096;

fn main() {
    let mut a = std::env::args().skip(1);
    let src = a.next().expect("source store");
    let trace: i64 = a.next().expect("trace").parse().unwrap();
    let out = std::path::PathBuf::from(a.next().expect("out dir"));
    let want: usize = a.next().map(|s| s.parse().unwrap()).unwrap_or(290);
    std::fs::create_dir_all(&out).unwrap();
    let c = Connection::open_with_flags(&src, Config::default().access_mode(AccessMode::ReadOnly).unwrap()).unwrap();
    // the full-trace grid = the longest stored series
    let (gm, gs): (u32, u32) = c
        .query_row(
            "SELECT metric_index, sub_index FROM samples WHERE trace_id = ? GROUP BY 1, 2 ORDER BY count(*) DESC LIMIT 1",
            [trace],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let mut st = c.prepare("SELECT start_ns, end_ns FROM samples WHERE trace_id = ? AND metric_index = ? AND sub_index = ? ORDER BY start_ns").unwrap();
    let grid: Vec<(f64, f64)> = st.query_map(params![trace, gm, gs], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect();
    let n = grid.len();
    let mut keys: Vec<(u32, u32)> = Vec::new();
    let mut st = c.prepare("SELECT DISTINCT metric_index, sub_index FROM samples WHERE trace_id = ? ORDER BY 1, 2").unwrap();
    for r in st.query_map([trace], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?))).unwrap() {
        keys.push(r.unwrap());
    }
    let mut series: Vec<Vec<f32>> = Vec::new();
    let mut st = c.prepare("SELECT value FROM samples WHERE trace_id = ? AND metric_index = ? AND sub_index = ? ORDER BY start_ns").unwrap();
    for &(m, s) in &keys {
        let v: Vec<f32> = st.query_map(params![trace, m, s], |r| r.get::<_, f64>(0)).unwrap().map(|r| r.unwrap() as f32).collect();
        if v.len() < n {
            continue; // only real full-length series: tiling a window repeats it and flatters compression
        }
        series.push((0..n).map(|i| v[i % v.len()]).collect());
    }
    let zero_frac = series.iter().map(|s| s.iter().filter(|&&x| x == 0.0).count()).sum::<usize>() as f64 / (series.len() * n) as f64;
    println!("grid {n} samples, {} real series (zeros {:.1}%), building {want}", series.len(), zero_frac * 100.0);
    let total = want * n;

    // ---- A: columnar ----
    let pa = out.join("a.duckdb");
    let _ = std::fs::remove_file(&pa);
    let _ = std::fs::remove_file(out.join("a.duckdb.wal"));
    let ca = Connection::open(&pa).unwrap();
    ca.execute_batch(
        "CREATE TABLE metric_timings (trace_id BIGINT, sample_index UINTEGER, start_ns DOUBLE, end_ns DOUBLE);
         CREATE TABLE metric_values (trace_id BIGINT, metric_index USMALLINT, sub_index UTINYINT, sample_index UINTEGER, value FLOAT);",
    )
    .unwrap();
    let t = Instant::now();
    {
        let mut ap = ca.appender("metric_timings").unwrap();
        for (i, (s, e)) in grid.iter().enumerate() {
            ap.append_row(params![trace, i as u32, s, e]).unwrap();
        }
    }
    // 4 workers interleave 10k-sample pages
    let pages: Vec<(usize, usize)> = (0..want).flat_map(|k| (0..n).step_by(10_000).map(move |o| (k, o))).collect();
    let mut order: Vec<usize> = (0..pages.len()).collect();
    order.sort_by_key(|&i| (pages[i].1, pages[i].0 % 4, pages[i].0)); // offset-major: interleaved series
    {
        let mut ap = ca.appender("metric_values").unwrap();
        for &pi in &order {
            let (k, o) = pages[pi];
            let s = &series[k % series.len()];
            let f = 1.0 + k as f32 * 1e-3;
            for i in o..(o + 10_000).min(n) {
                ap.append_row(params![trace, k as u16, 0u8, i as u32, s[i] * f]).unwrap();
            }
        }
    }
    ca.execute_batch("CHECKPOINT").unwrap();
    println!("A insert {:.1} s", t.elapsed().as_secs_f64());
    drop(ca);
    let size_a = std::fs::metadata(&pa).unwrap().len();
    println!("A size {:.1} MB = {:.2} B/sample", size_a as f64 / 1e6, size_a as f64 / total as f64);

    // ---- A2: the same, compacted metric-major ----
    let ca = Connection::open(&pa).unwrap();
    let t = Instant::now();
    ca.execute_batch("CREATE TABLE mv2 AS SELECT * FROM metric_values ORDER BY trace_id, metric_index, sub_index, sample_index; DROP TABLE metric_values; ALTER TABLE mv2 RENAME TO metric_values; CHECKPOINT;").unwrap();
    println!("A2 compaction {:.1} s", t.elapsed().as_secs_f64());
    drop(ca);
    let size_a2 = std::fs::metadata(&pa).unwrap().len();
    println!("A2 size {:.1} MB = {:.2} B/sample", size_a2 as f64 / 1e6, size_a2 as f64 / total as f64);

    // ---- B: chunks ----
    let pb = out.join("b.duckdb");
    let _ = std::fs::remove_file(&pb);
    let _ = std::fs::remove_file(out.join("b.duckdb.wal"));
    let cb = Connection::open(&pb).unwrap();
    cb.execute_batch(
        &format!("CREATE TABLE metric_chunks (trace_id BIGINT, metric_index USMALLINT, sub_index UTINYINT, chunk UINTEGER, vals BLOB {});", std::env::var("BCOMP").unwrap_or_default()),
    )
    .unwrap();
    let t = Instant::now();
    {
        let mut ap = cb.appender("metric_chunks").unwrap();
        for k in 0..want {
            let f = 1.0 + k as f32 * 1e-3;
            let s: Vec<f32> = series[k % series.len()].iter().map(|x| x * f).collect();
            for (ci, ch) in s.chunks(CHUNK).enumerate() {
                let blob: Vec<u8> = if ch.iter().all(|&x| x == ch[0]) {
                    ch[0].to_le_bytes().to_vec()
                } else {
                    ch.iter().flat_map(|x| x.to_le_bytes()).collect()
                };
                ap.append_row(params![trace, k as u16, 0u8, ci as u32, blob]).unwrap();
            }
        }
    }
    cb.execute_batch("CHECKPOINT").unwrap();
    println!("B insert {:.1} s", t.elapsed().as_secs_f64());
    drop(cb);
    let size_b = std::fs::metadata(&pb).unwrap().len();
    println!("B size {:.1} MB = {:.2} B/sample", size_b as f64 / 1e6, size_b as f64 / total as f64);

    // ---- queries: 8 lanes, whole trace and a 2.5 ms window ----
    let ca = Connection::open(&pa).unwrap();
    let cb = Connection::open(&pb).unwrap();
    let lanes: Vec<u16> = (0..8).map(|i| (i * 31 % want) as u16).collect();
    let inlist = lanes.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",");
    for (label, i0, i1) in [("whole", 0usize, n), ("window 400", n / 2, n / 2 + 400)] {
        let mut best_a = f64::MAX;
        let mut best_b = f64::MAX;
        for _ in 0..8 {
            let t = Instant::now();
            let mut st = ca
                .prepare_cached(&format!(
                    "SELECT metric_index, sample_index, value FROM metric_values WHERE trace_id = ? AND metric_index IN ({inlist}) AND sub_index = 0 AND sample_index >= ? AND sample_index < ?"
                ))
                .unwrap();
            let mut cnt = 0usize;
            let mut acc = 0f64;
            for b in st.stream_arrow(params![trace, i0 as u32, i1 as u32]).unwrap() {
                use duckdb::arrow::array::{Array, Float32Array};
                let b = b.unwrap(); let v = b.column(2).as_any().downcast_ref::<Float32Array>().unwrap();
                for x in v.values().iter() { acc += *x as f64; }
                cnt += v.len();
            }
            best_a = best_a.min(t.elapsed().as_secs_f64() * 1e3);
            assert_eq!(cnt, 8 * (i1 - i0), "{acc}");
            let t = Instant::now();
            let mut st = cb
                .prepare_cached(&format!(
                    "SELECT metric_index, chunk, vals FROM metric_chunks WHERE trace_id = ? AND metric_index IN ({inlist}) AND sub_index = 0 AND chunk >= ? AND chunk <= ?"
                ))
                .unwrap();
            let mut rows = st.query(params![trace, (i0 / CHUNK) as u32, ((i1 - 1) / CHUNK) as u32]).unwrap();
            let mut cnt = 0usize;
            while let Some(r) = rows.next().unwrap() {
                let b: Vec<u8> = r.get(2).unwrap();
                cnt += b.len() / 4;
            }
            best_b = best_b.min(t.elapsed().as_secs_f64() * 1e3);
            assert!(cnt > 0);
        }
        println!("query {label}: A {best_a:.2} ms, B {best_b:.2} ms");
    }
}
