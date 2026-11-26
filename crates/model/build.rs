//! Embeds the memory calibrations of `tools/mem-calibration/results/*.json` (one per GPU, written by `memcal
//! calibrate`) so the app knows them without a data directory. A new result file is picked up at the next build;
//! the app also reads calibrations from its data directory at run time (docs/MEMORY_ANALYSIS.md).

use std::path::{Path, PathBuf};

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into()));
    let dir = manifest.join("../../tools/mem-calibration/results");
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "json")).collect())
        .unwrap_or_default();
    files.sort();
    let mut code = String::from("/// (file name, JSON) of every calibration result found at build time.\npub const BUILTIN_CALIBRATIONS: &[(&str, &str)] = &[\n");
    for f in &files {
        println!("cargo:rerun-if-changed={}", f.display());
        let abs = std::fs::canonicalize(f).unwrap_or_else(|_| f.clone());
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("calibration.json");
        code.push_str(&format!("    ({:?}, include_str!({:?})),\n", name, path_str(&abs)));
    }
    code.push_str("];\n");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("builtin_calibrations.rs");
    std::fs::write(out, code).expect("write builtin_calibrations.rs");
}

fn path_str(p: &Path) -> String {
    // include_str! wants a plain path; strip the Windows verbatim prefix canonicalize adds
    let s = p.to_string_lossy().to_string();
    s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
}
