//! `memcal calibrate`: the one-command procedure. For every capture round and group: preflight checks
//! (nothing else busy on the GPU), a GPU Trace collect of `memcal run` with the same settings as real
//! captures, then extraction of everything the analysis needs from the trace (settings, warnings,
//! contexts, coverage, and per measured action the Nsight counters) into `<group>_c<k>.extract.json`.
use crate::mcp::Client;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub struct CalibrateOptions {
    pub captures: u32,
    pub rounds: u32,
    pub groups: Vec<String>,
    pub runs_dir: PathBuf,
    pub out_dir: PathBuf,
    pub reference: Option<PathBuf>,
    pub target_ms: f64,
    pub max_retries: u32,
    /// None = decide from the reference (CUDA context when the reference app used CUDA).
    pub cuda_context: Option<bool>,
    /// Other session / previous result for the analysis (bandwidth-only reruns).
    pub extra: crate::analyze::AnalyzeExtra,
}

/// GPU Trace settings of the user's real captures (docs/CONTRACT.md, metrics preset).
pub const PM_BANDWIDTH: u32 = 16000;
pub const HES_KB: u32 = 10000;
pub const ARCH: &str = "Blackwell GB20x";
pub const PRE_SUBMITS: u32 = 64;
/// PM buffer sizes (MB) tried in turn while the driver refuses the buffer (Nsight's 4 GiB cap, then 2 and 1 GiB), as
/// `ingest::collect` does: a refused buffer ends the launch with `REFUSED_BUFFER_ERRORS` (docs/CONTRACT.md "Refused PM
/// buffer"). The accepted size is kept for the rest of the session.
pub const PM_BUFFER_STEPS_MB: [u32; 3] = [4295, 2147, 1074];
const REFUSED_BUFFER_ERRORS: [&str; 2] = ["GPU BeginSession failed", "GPU Performance Counters unavailable"];

/// `duration_ms` that sizes the PM buffer to `buffer_mb` at `PM_BANDWIDTH` (it does not stop the trace; schema 30-10000).
fn pm_duration_ms(buffer_mb: u32) -> u32 {
    (buffer_mb * 1000).div_ceil(PM_BANDWIDTH).clamp(30, 10_000)
}

/// PM buffer Nsight allocates for `buffer_mb` (MB): bandwidth x duration, at most its 4295 MB cap.
fn allocated_buffer_mb(buffer_mb: u32) -> u32 {
    (PM_BANDWIDTH * pm_duration_ms(buffer_mb) / 1000).min(4295)
}

/// Metrics read for every measured action (all sub-metrics). Names as in the Top-Level Triage catalog.
pub const METRICS: &[&str] = &[
    "SM Inst. Latency per Local/Global Read",
    "SM Inst. Latency per Shared Memory Read",
    "SM Inst. Latency per Texture/Surface Read",
    "L1TEX Hit-Rate",
    "L1TEX Global Load Hit-Rate",
    "L1TEX Texture Fetch Hit-Rate",
    "L1TEX Texture Load Hit-Rate",
    "TSL1 Hit-Rate",
    "VidL2 Sector Hit-Rate",
    "VidL2 Sector Hit-Rate from L1TEX Reads",
    "IDC Hit-Rate",
    "DCC Hit-Rate",
    "GCC Constant Hit-Rate",
    "L1TEX Throughput",
    "L1TEX LSU Data-Stage Throughput",
    "L1TEX Texture Data-Stage Throughput",
    "L1TEX Texture Filter-Stage Throughput",
    "L1TEX Shared Memory Bandwidth",
    "L1TEX Tag-Stage Bandwidth",
    "L1TEX Tag-Stage Bandwidth (hit)",
    "L1TEX Tag-Stage Bandwidth (miss)",
    "L1TEX Global Load Hit Bytes",
    "L1TEX Global Load Miss Bytes",
    "L1TEX Texture Fetch Hit Bytes",
    "L1TEX Texture Fetch Miss Bytes",
    "L1TEX Texture Load Hit Bytes",
    "L1TEX Texture Load Miss Bytes",
    "SM Bandwidth to Texture Memory",
    "SM Shared Read Bandwidth",
    "SM Shared Read Imputed Bandwidth",
    "SM Shared Bank Conflict Read Imputed Bandwidth",
    "SM Shared Bank Conflict Ratio for Reads",
    "XBAR-to-L1TEX Sectors",
    "L1TEX-to-XBAR Cycles Active",
    "VidL2 Throughput",
    "VidL2 Sectors",
    "VidL2 Request Active",
    "VidL2 Total from L1TEX",
    "VidL2 Misses from L1TEX",
    "VidL2 Miss Bandwidth",
    "VRAM Total Bandwidth",
    "VRAM Read Bandwidth",
    "VRAM Write Bandwidth",
    "IDC Bandwidth",
    "IDC Miss Bandwidth",
    "GCC Constant Bandwidth",
    "SM Throughput",
    // Bandwidth diagnosis (issue-bound vs load-bound, occupancy, L1/L2 sub-units)
    "SM Issue Stage Throughput",
    "SM ALU Pipe Throughput",
    "SM FMA Pipe Throughput",
    "SM Uniform Pipe Active",
    "L1TEX Local+Global Data-Stage Throughput",
    "L1TEX LSU Writeback-Stage Throughput",
    "L1TEX Data SRAM 0 Reads",
    "L1TEX Data SRAM 1 Reads",
    "SM Bandwidth to Global Memory",
    "SM Bandwidth to Local Memory",
    "L1TEX Local Load Hit Bytes",
    "L1TEX Local Load Miss Bytes",
    "L1TEX Local Store Hit Bytes",
    "L1TEX Local Store Miss Bytes",
    "SM Shared Write Imputed Bandwidth",
    "VidL2-to-XBAR Active",
    "XBAR-to-VidL2 Active",
    "Sync CS SM Warps",
    "CS Register Allocation (Sync)",
    "Stalled on Long Scoreboard",
    "Stalled on LG Throttle",
    "Stalled on MIO Throttle",
    "Stalled on Short Scoreboard",
    "Stalled on Wait",
    "Stalled on Selected",
    "Stalled on Not Selected",
    "Stalled on Branch Resolving",
    "Stalled on No Instructions",
    "Stalled on Dispatch Stall",
    "Stalled on Math Pipe Throttle",
    "Stalled on Drain",
    "Stalled on Misc",
    "GPC Frequency",
    "VRAM Frequency",
    "VidL2 Frequency",
    "SYS Frequency",
];

/// Metrics of the math-pipe group ("pipes"): every issue / pipe counter of the Top-Level Triage set, the warps and
/// stalls that explain a pipe below its peak, and the clocks the acceptance rules check.
pub const PIPE_METRICS: &[&str] = &[
    "SM Issue Stage Throughput",
    "SM ALU Pipe Throughput",
    "SM ALU 64-bit Pipe Throughput",
    "SM FMA Pipe Throughput",
    "SM FMA Pipe Active",
    "SM FMAHeavy Pipe Throughput",
    "SM FMAHeavy Pipe Active",
    "SM XU Pipe Throughput",
    "SM Uniform Pipe Active",
    "SM Tensor Pipe Active",
    "SM Throughput",
    "Sync CS SM Warps",
    "CS Register Allocation (Sync)",
    "Stalled on Math Pipe Throttle",
    "Stalled on Selected",
    "Stalled on Not Selected",
    "Stalled on Wait",
    "Stalled on Short Scoreboard",
    "Stalled on Dispatch Stall",
    "Stalled on Branch Resolving",
    "Stalled on No Instructions",
    "Stalled on Misc",
    "GPC Frequency",
    "VRAM Frequency",
    "VidL2 Frequency",
    "SYS Frequency",
];

fn run_cmd(exe: &str, args: &[&str]) -> String {
    match Command::new(exe).args(args).output() {
        Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
        Err(e) => format!("<{exe} failed: {e}>"),
    }
}

/// Desktop-shell processes that always hold a GPU context on Windows (recorded, not a reason to abort).
const SHELL: &[&str] = &[
    "dwm.exe", "explorer.exe", "SearchHost.exe", "ShellExperienceHost.exe", "StartMenuExperienceHost.exe", "TextInputHost.exe",
    "LockApp.exe", "ShellHost.exe", "Widgets.exe", "ApplicationFrameHost.exe", "SystemSettings.exe", "PhoneExperienceHost.exe",
];

/// Processes that use the GPU for profiling on this machine (the profiler app, any ngfx-mcp / Nsight
/// Graphics process). Any of them running, other than our own ngfx-mcp, makes the GPU busy.
const FOREIGN: &[&str] = &["hodr-profiler.exe", "ngfx"];

/// `tasklist` entries matching [`FOREIGN`], excluding `own_pids`.
fn foreign_processes(own_pids: &[u32]) -> Vec<Value> {
    let out = run_cmd("tasklist", &["/FO", "CSV", "/NH"]);
    out.lines()
        .filter_map(|l| {
            let cols: Vec<&str> = l.split("\",\"").map(|c| c.trim_matches('"')).collect();
            let (name, pid) = (cols.first()?.to_string(), cols.get(1)?.parse::<u32>().ok()?);
            let lname = name.to_lowercase();
            (FOREIGN.iter().any(|f| lname.contains(f)) && !own_pids.contains(&pid)).then(|| json!({"pid": pid, "name": name}))
        })
        .collect()
}

/// nvidia-smi snapshot + 1 s utilization sampling + foreign profiler processes. `busy` = the GPU was doing
/// work (utilization > 5 % in 2+ of 5 samples) or a foreign profiler / benchmark process runs - then the
/// run must wait/retry.
pub fn preflight(own_pids: &[u32]) -> Value {
    let foreign = foreign_processes(own_pids);
    let apps = run_cmd("nvidia-smi", &["--query-compute-apps=pid,process_name,used_memory", "--format=csv,noheader"]);
    let full = run_cmd("nvidia-smi", &[]);
    let mut samples = Vec::new();
    for i in 0..5 {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(200));
        }
        let q = run_cmd(
            "nvidia-smi",
            &["--query-gpu=utilization.gpu,utilization.memory,clocks.sm,clocks.mem,pstate,temperature.gpu,power.draw", "--format=csv,noheader,nounits"],
        );
        samples.push(q.trim().to_string());
    }
    let util: Vec<f64> = samples.iter().filter_map(|s| s.split(',').next().and_then(|u| u.trim().parse().ok())).collect();
    let busy = util.iter().filter(|&&u| u > 5.0).count() >= 2 || !foreign.is_empty();
    // Processes from the nvidia-smi table (C+G graphics clients included).
    let mut procs = Vec::new();
    for line in full.lines() {
        let l = line.trim().trim_matches('|').trim();
        let parts: Vec<&str> = l.split_whitespace().collect();
        if parts.len() >= 6 && (parts[4] == "C" || parts[4] == "G" || parts[4] == "C+G") {
            // name may contain spaces; the last column is the GPU memory usage
            procs.push(json!({"pid": parts[3], "type": parts[4], "name": parts[5..parts.len() - 1].join(" ")}));
        }
    }
    let non_shell: Vec<Value> = procs
        .iter()
        .filter(|p| {
            let n = p["name"].as_str().unwrap_or("");
            !SHELL.iter().any(|s| n.ends_with(s))
        })
        .cloned()
        .collect();
    json!({
        "time_unix": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "compute_apps_csv": apps.lines().map(str::trim).collect::<Vec<_>>(),
        "processes": procs,
        "non_shell_processes": non_shell,
        "utilization_samples": samples,
        "foreign_profiler_processes": foreign,
        "busy": busy,
        "note": "C+G entries are desktop/GUI clients holding a GPU context (DWM/compositor always present). They are recorded; \
                 runs abort only when the GPU is actually busy (utilization) and measurements overlapping a foreign GPU context \
                 in the trace are rejected.",
    })
}

fn info_tables(c: &mut Client, tid: &str) -> Result<Value> {
    let tables = c.call("gpu_trace.get_trace_info", json!({"trace_id": tid, "query": "info_tables"}))?;
    let mut out = serde_json::Map::new();
    for t in tables["records"].as_array().cloned().unwrap_or_default() {
        let idx = t["table_index"].as_u64().unwrap_or(0);
        let name = t["table_name"].as_str().unwrap_or("").to_string();
        let e = c.call("gpu_trace.get_trace_info", json!({"trace_id": tid, "query": "info_table_entries", "table_index": idx}))?;
        let mut m = serde_json::Map::new();
        for r in e["records"].as_array().cloned().unwrap_or_default() {
            m.insert(r["name"].as_str().unwrap_or("").trim().to_string(), r["value"].clone());
        }
        out.insert(name, Value::Object(m));
    }
    Ok(Value::Object(out))
}

fn vulkan_device(c: &mut Client, tid: &str) -> Result<(u64, Value)> {
    let devs = c.call_paged("gpu_trace.get_timeline_structure", json!({"trace_id": tid, "query": "devices"}))?;
    let d = devs.iter().find(|d| d["api"] == "vulkan").ok_or_else(|| anyhow!("no Vulkan device in trace"))?;
    Ok((d["device_index"].as_u64().unwrap_or(0), Value::Array(devs.clone())))
}

fn catalog(c: &mut Client, tid: &str) -> Result<Vec<Value>> {
    let v = c.call("gpu_trace.get_metric_catalog", json!({"trace_id": tid, "query": "metrics", "limit": 1000}))?;
    Ok(v["records"].as_array().cloned().unwrap_or_default())
}

fn find_metric<'a>(cat: &'a [Value], name: &str) -> Option<&'a Value> {
    cat.iter().find(|m| m["name"] == name)
}

fn action_value(c: &mut Client, tid: &str, dev: u64, queue: u64, action: u64, mi: u64, si: u64) -> Option<f64> {
    let v = c
        .call_raw(
            "gpu_trace.get_metric_data",
            json!({"trace_id": tid, "query": "value", "metric_index": mi, "sub_metric_index": si,
                   "range_selector": {"type": "queue_range", "device_index": dev, "queue_index": queue,
                                      "queue_range_kind": "actions", "queue_range_index": action}}),
            None,
        )
        .ok()?;
    v.get("value").and_then(Value::as_f64)
}

/// Clocks of a real capture: per-action GPC / VRAM frequency over its 300 longest actions.
pub fn reference_clocks(c: &mut Client, trace: &str) -> Result<Value> {
    c.timeout = Duration::from_secs(300);
    let open = c.call("gpu_trace.open_trace", json!({"path": trace}))?;
    let tid = open["trace_id"].as_str().context("trace_id")?.to_string();
    let tables = info_tables(c, &tid)?;
    let (dev, _) = vulkan_device(c, &tid)?;
    let cat = catalog(c, &tid)?;
    let gpc = find_metric(&cat, "GPC Frequency").and_then(|m| m["metric_index"].as_u64()).context("GPC Frequency")?;
    let vram = find_metric(&cat, "VRAM Frequency").and_then(|m| m["metric_index"].as_u64()).context("VRAM Frequency")?;
    let queues = c.call_paged("gpu_trace.get_timeline_structure", json!({"trace_id": tid, "query": "queues", "device_index": dev}))?;
    let mut acts = Vec::new();
    for q in &queues {
        let qi = q["queue_index"].as_u64().unwrap_or(0);
        for a in c.call_paged("gpu_trace.get_timeline_events", json!({"trace_id": tid, "query": "queue_ranges", "kind": "actions", "device_index": dev, "queue_index": qi}))? {
            acts.push((qi, a["action_index"].as_u64().unwrap_or(0), a["time_range"]["duration_ns"].as_f64().unwrap_or(0.0)));
        }
    }
    acts.sort_by(|a, b| b.2.total_cmp(&a.2));
    let (mut g, mut v) = (Vec::new(), Vec::new());
    for &(qi, ai, _) in acts.iter().take(300) {
        if let Some(x) = action_value(c, &tid, dev, qi, ai, gpc, 0) {
            g.push(x);
        }
        if let Some(x) = action_value(c, &tid, dev, qi, ai, vram, 0) {
            v.push(x);
        }
    }
    let st = |mut x: Vec<f64>| crate::analyze::stats(&mut x);
    Ok(json!({
        "trace": trace,
        "gpu_clocks_setting": tables.pointer("/Session Settings/GPU Clocks"),
        "apis": tables.pointer("/Session/APIs"),
        "process": tables.pointer("/Session/Process File Name"),
        "device": tables.pointer("/GPU/Device Name"),
        "driver": tables.pointer("/GPU/Driver Version"),
        "actions_sampled": g.len(),
        "gpc_mhz": st(g),
        "vram_mhz": st(v),
    }))
}

/// Everything the analysis needs from one capture.
fn extract(c: &mut Client, trace: &Path, run_json: &Path) -> Result<Value> {
    c.timeout = Duration::from_secs(300);
    let open = c.call("gpu_trace.open_trace", json!({"path": trace.to_string_lossy()}))?;
    let tid = open["trace_id"].as_str().context("trace_id")?.to_string();
    let info = &open["trace_info"];
    let target_pid = info["target_process_id"].as_u64().unwrap_or(0);
    let trace_end = info["trace_time_range"]["end_ns"].as_f64().unwrap_or(0.0);
    let tables = info_tables(c, &tid)?;
    let notes = c.call_paged("gpu_trace.get_trace_info", json!({"trace_id": tid, "query": "notifications"}))?;
    let (dev, devices) = vulkan_device(c, &tid)?;
    let ctx = c.call_paged("gpu_trace.get_timeline_structure", json!({"trace_id": tid, "query": "context_ranges"}))?;
    let foreign: Vec<Value> = ctx.iter().filter(|r| r["process_id"].as_u64() != Some(target_pid)).cloned().collect();
    // PM coverage end = end of the last sample.
    let st = c.call("gpu_trace.get_metric_data", json!({"trace_id": tid, "query": "sample_timings", "limit": 1}))?;
    let total = st["total"].as_u64().unwrap_or(0);
    let last = if total > 0 {
        c.call("gpu_trace.get_metric_data", json!({"trace_id": tid, "query": "sample_timings", "limit": 1, "offset": total - 1}))?
    } else {
        json!({})
    };
    let coverage_end = last.pointer("/records/0/time_range/end_ns").and_then(Value::as_f64).unwrap_or(0.0);
    let sample_ns = last.pointer("/records/0/time_range/duration_ns").and_then(Value::as_f64).unwrap_or(6086.0);
    let queues = c.call_paged("gpu_trace.get_timeline_structure", json!({"trace_id": tid, "query": "queues", "device_index": dev}))?;
    let cat = catalog(c, &tid)?;
    let run: Value = serde_json::from_slice(&std::fs::read(run_json).with_context(|| format!("reading {}", run_json.display()))?)?;
    let wanted = if run["group"] == "pipes" { PIPE_METRICS } else { METRICS };
    let metrics: Vec<(String, u64, Vec<String>)> = wanted
        .iter()
        .filter_map(|n| {
            find_metric(&cat, n).map(|m| {
                let subs = m["sub_metrics"].as_array().map(|a| a.iter().map(|s| s["name"].as_str().unwrap_or("").to_string()).collect()).unwrap_or_default();
                (n.to_string(), m["metric_index"].as_u64().unwrap_or(0), subs)
            })
        })
        .collect();
    let missing: Vec<&str> = wanted.iter().copied().filter(|n| find_metric(&cat, n).is_none()).collect();
    let mut measured = Vec::new();
    let mut labels_seen = Vec::new();
    for q in &queues {
        let qi = q["queue_index"].as_u64().unwrap_or(0);
        let actions = c.call_paged("gpu_trace.get_timeline_events", json!({"trace_id": tid, "query": "queue_ranges", "kind": "actions", "device_index": dev, "queue_index": qi}))?;
        let markers = match c.call_paged("gpu_trace.get_timeline_events", json!({"trace_id": tid, "query": "markers", "device_index": dev, "queue_index": qi})) {
            Ok(m) => m,
            Err(_) => continue, // queue without markers (gt_result 4)
        };
        for m in &markers {
            let name = m["name"].as_str().unwrap_or("");
            labels_seen.push(name.to_string());
            if !name.starts_with("M|") {
                continue;
            }
            let (ms, me) = (m["time_range"]["start_ns"].as_f64().unwrap_or(0.0), m["time_range"]["end_ns"].as_f64().unwrap_or(0.0));
            let inside: Vec<&Value> = actions
                .iter()
                .filter(|a| a["time_range"]["start_ns"].as_f64().unwrap_or(-1.0) >= ms && a["time_range"]["end_ns"].as_f64().unwrap_or(f64::MAX) <= me)
                .collect();
            let parts: Vec<&str> = name.split('|').collect();
            let mut rec = json!({
                "label": name,
                "case": parts.get(1).copied().unwrap_or(""),
                "round": parts.get(2).and_then(|r| r.trim_start_matches('r').parse::<u32>().ok()),
                "queue_index": qi,
                "actions_in_marker": inside.len(),
            });
            if inside.len() == 1 {
                let a = inside[0];
                let ai = a["action_index"].as_u64().unwrap_or(0);
                let (s, e) = (a["time_range"]["start_ns"].as_f64().unwrap_or(0.0), a["time_range"]["end_ns"].as_f64().unwrap_or(0.0));
                // Foreign GPU contexts overlapping the action (+/- one PM sample).
                let overlaps: Vec<Value> = foreign
                    .iter()
                    .filter(|f| {
                        let fs = f["time_range"]["start_ns"].as_f64().unwrap_or(0.0);
                        let fe = f["time_range"]["end_ns"].as_f64().unwrap_or(0.0);
                        fs < e + sample_ns && fe > s - sample_ns
                    })
                    .map(|f| json!({"name": f["name"], "pid": f["process_id"], "time_range": f["time_range"]}))
                    .collect();
                let mut vals = serde_json::Map::new();
                for (mname, mi, subs) in &metrics {
                    let v: Vec<Value> = (0..subs.len() as u64).map(|si| action_value(c, &tid, dev, qi, ai, *mi, si).map_or(Value::Null, |x| json!(x))).collect();
                    vals.insert(mname.clone(), Value::Array(v));
                }
                rec["action_index"] = json!(ai);
                rec["action_name"] = a["name"].clone();
                rec["start_ns"] = json!(s);
                rec["end_ns"] = json!(e);
                rec["duration_ns"] = json!(e - s);
                rec["foreign_overlaps"] = Value::Array(overlaps);
                rec["inside_coverage"] = json!(e <= coverage_end);
                rec["metrics"] = Value::Object(vals);
            }
            measured.push(rec);
        }
    }
    // Pipe kernels: Nsight's static SASS instruction mix of every pipeline (categories with numeric family /
    // operation / pipe ids). The analysis takes the difference of the unroll-16 and unroll-32 builds.
    let mut instruction_mix = serde_json::Map::new();
    if run["group"] == "pipes" {
        match c.call_paged("gpu_trace.get_shader_catalog", json!({"trace_id": tid, "device_index": dev, "query": "pipelines"})) {
            Ok(pipes) => {
                for p in pipes {
                    let name = p["name"].as_str().unwrap_or("");
                    let Some(at) = name.find("memcal_pipe_") else { continue };
                    let key = name[at..].split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_')).next().unwrap_or("").to_string();
                    let Some(si) = p["shader_indices"].get(0).and_then(Value::as_u64) else { continue };
                    let mix = c.call(
                        "gpu_trace.get_shader_analysis",
                        json!({"trace_id": tid, "device_index": dev, "query": "instruction_mix", "kind": "shader", "shader_index": si, "limit": 10000}),
                    );
                    let v = match mix {
                        Ok(m) => json!({"pipeline": name, "shader_index": si, "summary": m["instruction_mix"], "records": m["records"]}),
                        Err(e) => json!({"pipeline": name, "shader_index": si, "error": e.to_string()}),
                    };
                    instruction_mix.insert(key, v);
                }
            }
            Err(e) => {
                instruction_mix.insert("error".into(), json!(e.to_string()));
            }
        }
    }
    let sub_names: Value = metrics.iter().map(|(n, mi, s)| (n.clone(), json!({"metric_index": mi, "sub_metrics": s}))).collect::<serde_json::Map<_, _>>().into();
    let _ = c.call("gpu_trace.close_trace", json!({"trace_id": tid}));
    Ok(json!({
        "trace": trace.to_string_lossy(),
        "trace_info": info,
        "info_tables": tables,
        "notifications": notes,
        "dropped_samples": notes.iter().any(|n| n["text"].as_str().is_some_and(|t| t.contains("dropped"))),
        "devices": devices,
        "vulkan_device_index": dev,
        "context_ranges": ctx,
        "foreign_contexts": foreign,
        "sample_count": total,
        "sample_duration_ns": sample_ns,
        "coverage_end_ns": coverage_end,
        "trace_end_ns": trace_end,
        "metric_catalog_subset": sub_names,
        "metrics_missing": missing,
        "labels_seen": labels_seen.len(),
        "measured": measured,
        "instruction_mix": instruction_mix,
        "run": run,
    }))
}

fn today() -> (String, String) {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    // civil-from-days (H. Hinnant)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (format!("{y:04}-{m:02}-{d:02}"), format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", tod / 3600, tod % 3600 / 60, tod % 60))
}

pub fn date_strings() -> (String, String) {
    today()
}

pub fn calibrate(o: &CalibrateOptions) -> Result<()> {
    let (_, stamp) = today();
    let session = o.runs_dir.join(&stamp);
    std::fs::create_dir_all(&session)?;
    let exe = std::env::current_exe()?;
    eprintln!("memcal calibrate: session {}", session.display());
    let mut client = Client::spawn()?;
    let mut session_info = json!({
        "started": stamp,
        "ngfx_mcp": client.exe.to_string_lossy(),
        "settings": {"architecture": ARCH, "pm_bandwidth_limit": PM_BANDWIDTH, "allocated_hes_buffer_memory_kb": HES_KB,
                      "real_time_shader_profiler": true, "trigger": {"type": "submit", "submit": PRE_SUBMITS},
                      "limit_submits": o.rounds + 1, "pm_buffer_mb": allocated_buffer_mb(PM_BUFFER_STEPS_MB[0]), "duration_ms": pm_duration_ms(PM_BUFFER_STEPS_MB[0]),
                      "rounds_per_capture": o.rounds, "captures_per_group": o.captures,
                      "target_ms_per_dispatch": o.target_ms},
        "groups": o.groups,
        "rejected_runs": [],
    });
    // Reference clocks (real capture) and CUDA-context decision.
    let mut cuda = o.cuda_context.unwrap_or(false);
    if let Some(r) = &o.reference {
        eprintln!("memcal calibrate: reading reference clocks from {}", r.display());
        let refc = reference_clocks(&mut client, &r.to_string_lossy())?;
        if o.cuda_context.is_none() {
            cuda = refc["apis"].as_str().is_some_and(|a| a.contains("CUDA"));
        }
        eprintln!("  reference GPC {} MHz, VRAM {} MHz, APIs {}", refc["gpc_mhz"]["median"], refc["vram_mhz"]["median"], refc["apis"]);
        session_info["reference"] = refc;
    }
    session_info["cuda_context"] = json!(cuda);
    std::fs::write(session.join("session.json"), serde_json::to_vec_pretty(&session_info)?)?;

    let mut buffer_step = 0;
    for cap in 0..o.captures {
        for g in &o.groups {
            let mut attempt = 0;
            loop {
                if attempt > o.max_retries {
                    bail!("group {g} capture {cap}: giving up after {attempt} attempts (see session.json rejected_runs)");
                }
                let name = format!("{g}_c{cap}_a{attempt}");
                attempt += 1;
                // Wait (never kill) while another profiler / benchmark process runs; this does not count as
                // an attempt. Then the regular preflight.
                let mut waited = 0;
                loop {
                    let f = foreign_processes(&[client.pid()]);
                    if f.is_empty() {
                        break;
                    }
                    if waited % 4 == 0 {
                        eprintln!("  {name}: waiting, foreign GPU process(es) running: {}", Value::Array(f));
                    }
                    waited += 1;
                    std::thread::sleep(Duration::from_secs(30));
                }
                let pre = preflight(&[client.pid()]);
                if pre["busy"] == true {
                    reject(&session, &mut session_info, &name, "GPU busy before the run (nvidia-smi utilization / foreign process)", &pre)?;
                    std::thread::sleep(Duration::from_secs(10));
                    continue;
                }
                let run_json = session.join(format!("{name}.run.json"));
                let mut args = vec![
                    "run".to_string(), "--group".into(), g.clone(), "--rounds".into(), o.rounds.to_string(), "--pre-submits".into(),
                    PRE_SUBMITS.to_string(), "--target-ms".into(), o.target_ms.to_string(), "--out".into(), run_json.to_string_lossy().into_owned(),
                    "--tail-s".into(), "90".into(),
                ];
                if cuda {
                    args.push("--cuda-context".into());
                }
                let t0 = Instant::now();
                client.timeout = Duration::from_secs(400);
                let collect = client.call(
                    "gpu_trace.launch_session",
                    json!({
                        "executable": exe.to_string_lossy(), "working_dir": session.to_string_lossy(), "hide_console": true,
                        "arguments": args, "mode": "collect", "output_dir": format!("{}/", session.to_string_lossy()), "output_file": name,
                        "timeout_ms": 300000,
                        "trace_configuration": {
                            "architectures": [{"architecture": ARCH, "real_time_shader_profiler": true, "pm_bandwidth_limit": PM_BANDWIDTH,
                                               "allocated_hes_buffer_memory_kb": HES_KB}],
                            "trigger": {"type": "submit", "submit": PRE_SUBMITS}, "limit_submits": o.rounds + 1,
                            "duration_ms": pm_duration_ms(PM_BUFFER_STEPS_MB[buffer_step])
                        }
                    }),
                );
                let collect = match collect {
                    Ok(c) => c,
                    Err(e) => {
                        let text = e.to_string();
                        if REFUSED_BUFFER_ERRORS.iter().any(|r| text.contains(r)) && buffer_step + 1 < PM_BUFFER_STEPS_MB.len() {
                            // A refused PM buffer is retried smaller without counting as an attempt.
                            let (mb, next) = (allocated_buffer_mb(PM_BUFFER_STEPS_MB[buffer_step]), PM_BUFFER_STEPS_MB[buffer_step + 1]);
                            buffer_step += 1;
                            session_info["settings"]["pm_buffer_mb"] = json!(allocated_buffer_mb(next));
                            session_info["settings"]["duration_ms"] = json!(pm_duration_ms(next));
                            let next = allocated_buffer_mb(next);
                            reject(&session, &mut session_info, &name, &format!("PM buffer of {mb} MB refused, retrying with {next} MB: {e}"), &pre)?;
                            attempt -= 1;
                            client = Client::spawn()?;
                            continue;
                        }
                        reject(&session, &mut session_info, &name, &format!("collect failed: {e}"), &pre)?;
                        client = Client::spawn()?;
                        continue;
                    }
                };
                let Some(path) = collect["path"].as_str() else {
                    reject(&session, &mut session_info, &name, &format!("collect returned no path: {collect}"), &pre)?;
                    continue;
                };
                eprintln!("  {name}: captured in {:.0} s, extracting", t0.elapsed().as_secs_f64());
                let mut ex = match extract(&mut client, Path::new(path), &run_json) {
                    Ok(x) => x,
                    Err(e) => {
                        reject(&session, &mut session_info, &name, &format!("extraction failed: {e}"), &pre)?;
                        client = Client::spawn()?;
                        continue;
                    }
                };
                ex["group"] = json!(g);
                ex["capture"] = json!(cap);
                ex["attempt"] = json!(attempt - 1);
                ex["preflight"] = pre.clone();
                ex["collect"] = collect.clone();
                // Capture-level acceptance checks.
                let mut reasons = Vec::new();
                if ex["dropped_samples"] == true {
                    reasons.push("PM sampling data dropped (buffer overflow)".to_string());
                }
                let clocks = ex.pointer("/info_tables/Session Settings/GPU Clocks").and_then(Value::as_str).unwrap_or("");
                if clocks != "Locked to Base" {
                    reasons.push(format!("GPU Clocks setting is '{clocks}', not 'Locked to Base'"));
                }
                let mset = ex.pointer("/info_tables/Session Settings/Metric Set").and_then(Value::as_str).unwrap_or("");
                if mset != "Top-Level Triage" {
                    reasons.push(format!("metric set '{mset}'"));
                }
                let expected = ex["run"]["cases"].as_array().map_or(0, |a| a.len()) * o.rounds as usize;
                let got = ex["measured"].as_array().map_or(0, |a| a.iter().filter(|m| m["actions_in_marker"] == 1).count());
                if got != expected {
                    reasons.push(format!("{got} of {expected} measured dispatches matched to exactly one action"));
                }
                if ex["run"]["complete"] != true {
                    reasons.push("workload did not complete all rounds".into());
                }
                let fname = session.join(format!("{name}.extract.json"));
                std::fs::write(&fname, serde_json::to_vec_pretty(&ex)?)?;
                if !reasons.is_empty() {
                    reject(&session, &mut session_info, &name, &reasons.join("; "), &pre)?;
                    let _ = std::fs::rename(&fname, session.join(format!("{name}.extract.rejected.json")));
                    continue;
                }
                eprintln!(
                    "  {name}: ok ({} measured, {} foreign contexts, coverage {:.1}/{:.1} ms, {:.0} s total)",
                    got,
                    ex["foreign_contexts"].as_array().map_or(0, |a| a.len()),
                    ex["coverage_end_ns"].as_f64().unwrap_or(0.0) / 1e6,
                    ex["trace_end_ns"].as_f64().unwrap_or(0.0) / 1e6,
                    t0.elapsed().as_secs_f64()
                );
                break;
            }
        }
    }
    session_info["finished"] = json!(today().1);
    std::fs::write(session.join("session.json"), serde_json::to_vec_pretty(&session_info)?)?;
    drop(client);
    crate::analyze::analyze(&session, &o.out_dir, &o.extra)
}

fn reject(session: &Path, info: &mut Value, name: &str, reason: &str, pre: &Value) -> Result<()> {
    eprintln!("  {name}: REJECTED: {reason}");
    if let Some(a) = info["rejected_runs"].as_array_mut() {
        a.push(json!({"run": name, "reason": reason, "preflight_busy": pre["busy"], "utilization_samples": pre["utilization_samples"]}));
    }
    std::fs::write(session.join("session.json"), serde_json::to_vec_pretty(info)?)?;
    Ok(())
}
