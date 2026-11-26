//! Map every sampled shader of the recorded rt_scene trace to its source with `find_shader_source`,
//! against a source repository checkout:
//!
//!   cargo run -p profile-mcp --release --example find_source -- <source repo> [shader_index] [--include-dir <dir>]...
//!
//! Replays `fixtures/mcp/rt_scene.jsonl.gz` + `rt_scene_analyze.jsonl.gz` (2-frame analysis window, SPIR-V
//! hotspots) into an in-memory store, then prints the ranked candidates per shader.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use model::ImportOptions;
use ngfx_client::Replayer;
use profile_mcp::{ProfileServer, SelectionHandle, Source};
use serde_json::json;
use store::Store;

fn fixture(name: &str) -> Replayer {
    Replayer::open(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp").join(name)).expect("open fixture")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = Vec::new();
    let mut include_dirs: Vec<String> = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if a == "--include-dir" {
            include_dirs.push(it.next().ok_or("--include-dir needs a folder")?);
        } else {
            args.push(a);
        }
    }
    let repo = PathBuf::from(args.first().ok_or("usage: find_source <source repo> [shader_index] [--include-dir <dir>]...")?);
    let only: Option<u32> = args.get(1).and_then(|s| s.parse().ok());
    let t = Instant::now();
    let mut st = Store::open_in_memory()?;
    let cancel = AtomicBool::new(false);
    let opts = ImportOptions { metrics: vec!["SM Throughput".into()], exact_values: false, max_value_frames: 200 };
    let id = ingest::import_trace(&mut fixture("rt_scene.jsonl.gz"), &mut st, "C:/traces/long16000.ngfx-gputrace", &opts, &mut |_, _, _, _| {}, &cancel)?;
    ingest::analyze_trace(&mut fixture("rt_scene_analyze.jsonl.gz"), &mut st, id, Some(2), &mut |_, _, _, _| {}, &cancel)?;
    eprintln!("rt_scene replayed in {:.1} s", t.elapsed().as_secs_f64());
    let r2 = repo.clone();
    let s = ProfileServer::new(Source::from_connection("rt_scene", st.connection().try_clone()?), SelectionHandle::default())
        .with_source_repo(move || Some(r2.clone()))
        .with_include_dirs(move || include_dirs.clone());
    let shaders = s.call_blocking("shaders", json!({"trace": id})).map_err(|e| e.to_string())?;
    for sh in shaders["shaders"].as_array().into_iter().flatten() {
        let si = sh["shader_index"].as_u64().unwrap_or(0) as u32;
        if only.is_some_and(|o| o != si) || sh["hotspot_lines"].as_i64().unwrap_or(0) == 0 {
            continue;
        }
        let t = Instant::now();
        match s.call_blocking("find_shader_source", json!({"trace": id, "shader_index": si, "limit": 3})) {
            Ok(v) => {
                println!("shader {si} {} ({}) names {} — {:.1} ms", sh["name"], sh["stage"], v["spirv_names"], t.elapsed().as_secs_f64() * 1e3);
                for c in v["candidates"].as_array().into_iter().flatten() {
                    println!("    {}:{} {} score {} {}", c["file"].as_str().unwrap_or(""), c["line"], c["confidence"], c["score"], c["evidence"]);
                }
                if only.is_some() {
                    println!("{}", serde_json::to_string_pretty(&v)?);
                }
            }
            Err(e) => println!("shader {si} {}: {e}", sh["name"]),
        }
    }
    Ok(())
}
