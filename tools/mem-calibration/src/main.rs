//! memcal: GPU memory latency / bandwidth calibration for Hodr Profiler.
//!
//! Subcommands:
//!   memcal run --group <g> [--rounds R] [--pre-submits P] [--target-ms T] [--out file.json] [--tail-s S]
//!       The Vulkan workload (what GPU Trace launches). Without --pre-submits it runs standalone.
//!   memcal calibrate [--captures C] [--rounds R] [--groups g1,g2] [--out-dir results] [--runs-dir runs]
//!       One-command procedure: preflight checks, C GPU Trace captures per group, extraction of the
//!       Nsight counters per measured action, analysis, results/<gpu>_<date>.json + .md.
//!   memcal analyze [--runs-dir runs] [--out-dir results] [--include-session dir --include-groups g1,g2] [--previous old.json]
//!       Re-runs the analysis on the extracted captures in runs/ (no GPU needed). --include-session adds
//!       another session's accepted captures of the listed groups (a bandwidth-only rerun keeps the latency
//!       captures of the previous calibration); --previous compares the bandwidth references with an older
//!       result. `calibrate` takes the same three options.
//!   memcal reference --trace <file.ngfx-gputrace>
//!       Reads the GPC / VRAM clocks of a real capture (the clocks the calibration must match).
//!   memcal debug-timing [--group bw] [--filter substr]
//!       Times single dispatches with several timestamp placements (shows the driver timestamp quirk).
mod analyze;
mod cuda;
mod driver;
mod mcp;
mod vk;
mod workload;

use anyhow::{Result, bail};
use std::path::PathBuf;

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn analyze_extra(args: &[String]) -> analyze::AnalyzeExtra {
    analyze::AnalyzeExtra {
        include_session: arg(args, "--include-session").map(PathBuf::from),
        include_groups: arg(args, "--include-groups").map(|s| s.split(',').map(String::from).collect()).unwrap_or_default(),
        previous_result: arg(args, "--previous").map(PathBuf::from),
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("help");
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    match cmd {
        "run" => {
            let group = arg(&args, "--group").unwrap_or_else(|| "lat_global".into());
            let opts = workload::RunOptions {
                rounds: arg(&args, "--rounds").map(|s| s.parse()).transpose()?.unwrap_or(3),
                pre_submits: arg(&args, "--pre-submits").map(|s| s.parse()).transpose()?,
                target_ms: arg(&args, "--target-ms").map(|s| s.parse()).transpose()?.unwrap_or(1.0),
                out: arg(&args, "--out").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(format!("memcal_{group}.json"))),
                tail_s: arg(&args, "--tail-s").map(|s| s.parse()).transpose()?.unwrap_or(120),
                cuda_context: args.iter().any(|a| a == "--cuda-context"),
                group,
            };
            workload::run(&opts)
        }
        "calibrate" => {
            let opts = driver::CalibrateOptions {
                captures: arg(&args, "--captures").map(|s| s.parse()).transpose()?.unwrap_or(3),
                rounds: arg(&args, "--rounds").map(|s| s.parse()).transpose()?.unwrap_or(3),
                groups: arg(&args, "--groups")
                    .map(|s| s.split(',').map(String::from).collect())
                    .unwrap_or_else(|| workload::GROUPS.iter().map(|s| s.to_string()).collect()),
                runs_dir: arg(&args, "--runs-dir").map(PathBuf::from).unwrap_or_else(|| root.join("runs")),
                out_dir: arg(&args, "--out-dir").map(PathBuf::from).unwrap_or_else(|| root.join("results")),
                reference: arg(&args, "--reference").map(PathBuf::from),
                target_ms: arg(&args, "--target-ms").map(|s| s.parse()).transpose()?.unwrap_or(1.0),
                max_retries: arg(&args, "--max-retries").map(|s| s.parse()).transpose()?.unwrap_or(2),
                cuda_context: if args.iter().any(|a| a == "--cuda-context") {
                    Some(true)
                } else if args.iter().any(|a| a == "--no-cuda-context") {
                    Some(false)
                } else {
                    None
                },
                extra: analyze_extra(&args),
            };
            driver::calibrate(&opts)
        }
        "debug-timing" => workload::debug_timing(&arg(&args, "--group").unwrap_or_else(|| "bw".into()), &arg(&args, "--filter").unwrap_or_default()),
        "analyze" => {
            let runs = arg(&args, "--runs-dir").map(PathBuf::from).unwrap_or_else(|| root.join("runs"));
            let out = arg(&args, "--out-dir").map(PathBuf::from).unwrap_or_else(|| root.join("results"));
            analyze::analyze(&runs, &out, &analyze_extra(&args))
        }
        "reference" => {
            let Some(trace) = arg(&args, "--trace") else { bail!("--trace <file.ngfx-gputrace> required") };
            let mut client = mcp::Client::spawn()?;
            let r = driver::reference_clocks(&mut client, &trace)?;
            println!("{}", serde_json::to_string_pretty(&r)?);
            Ok(())
        }
        _ => {
            eprintln!("usage: memcal run|calibrate|analyze|reference [options]  (see src/main.rs and README.md)");
            Ok(())
        }
    }
}
