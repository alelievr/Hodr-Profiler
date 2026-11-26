//! Test helpers: a store populated from the recorded OIT session (same replay path as the ingest tests).
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use model::ImportOptions;
use ngfx_client::Replayer;
use profile_mcp::{ProfileServer, SelectionHandle, Source};
use serde_json::Value;
use store::Store;

pub const OIT_PATH: &str = "C:/traces/vk_order_independent_transparency.ngfx-gputrace";

pub fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp").join(name)
}

/// Import the OIT fixture into `store`; returns the trace id.
pub fn import_oit(store: &mut Store) -> i64 {
    let mut rp = Replayer::open(&fixture("oit.jsonl.gz")).expect("open fixture");
    let cancel = AtomicBool::new(false);
    ingest::import_trace(&mut rp, store, OIT_PATH, &ImportOptions::default(), &mut |_, _, _, _| {}, &cancel).expect("import oit")
}

/// In-memory store with the OIT trace imported `n` times.
pub fn oit_store(n: usize) -> (Store, Vec<i64>) {
    let mut st = Store::open_in_memory().expect("store");
    let ids = (0..n).map(|_| import_oit(&mut st)).collect();
    (st, ids)
}

pub fn server(store: &Store) -> ProfileServer {
    let conn = store.connection().try_clone().expect("clone");
    ProfileServer::new(Source::from_connection("test", conn), SelectionHandle::default())
}

pub fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("profile-mcp-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("temp dir");
    d
}

/// A store file with the OIT trace imported, closed again (so another process can open it).
pub fn oit_store_file(dir: &Path) -> (PathBuf, i64) {
    let path = dir.join("profiles.duckdb");
    let mut st = Store::open(&path).expect("open file store");
    let id = import_oit(&mut st);
    drop(st);
    (path, id)
}

pub fn call(s: &ProfileServer, name: &str, args: Value) -> Value {
    match s.call_blocking(name, args.clone()) {
        Ok(v) => {
            let size = v.to_string().len();
            assert!(size <= profile_mcp::MAX_RESULT_BYTES, "{name} result is {size} bytes");
            v
        }
        Err(e) => panic!("{name}({args}) failed: {e:?}"),
    }
}

/// In-memory store with the OIT trace imported and analysed (replayed `oit_analyze` session:
/// breakdown metrics, stall samples, series, hotspots).
pub fn oit_analysed_store() -> (Store, i64) {
    let mut st = Store::open_in_memory().expect("store");
    let id = import_oit(&mut st);
    let mut rp = Replayer::open(&fixture("oit_analyze.jsonl.gz")).expect("open analysis fixture");
    let cancel = AtomicBool::new(false);
    ingest::analyze_trace(&mut rp, &mut st, id, None, &mut |_, _, _, _| {}, &cancel).expect("analyze oit");
    (st, id)
}
