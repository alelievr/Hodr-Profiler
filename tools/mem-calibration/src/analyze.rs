//! Analysis of a calibration session: joins the in-shader results (`run`) with the Nsight counters per
//! measured action, rejects bad measurements, aggregates per case across captures, finds the latency
//! plateaus from the counters and writes results/<gpu>_<date>.json + .md.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const LAT_LG: &str = "SM Inst. Latency per Local/Global Read";
const LAT_SH: &str = "SM Inst. Latency per Shared Memory Read";
const LAT_TEX: &str = "SM Inst. Latency per Texture/Surface Read";
/// Clock tolerances. GPU Trace locks the GPC clock to base; under light load every action runs at the
/// lock, under full-GPU load the GPC clock dips below it (power), in the reference capture as well
/// (the rt_scene reference trace: per-action p90 2017.6 = lock, p10 1852 MHz). So: latency cases must run at the lock
/// (within GPC_REF_PCT of the reference lock = p90 of its per-action GPC), bandwidth cases may dip
/// (recorded as `gpc_dip_pct`, rejected beyond GPC_DIP_MAX_PCT); VRAM must match within VRAM_REF_PCT;
/// within a capture the latency cases' GPC must be stable within CLOCK_STABLE_PCT.
const CLOCK_STABLE_PCT: f64 = 0.5;
const GPC_REF_PCT: f64 = 1.0;
const GPC_DIP_MAX_PCT: f64 = 10.0;
const VRAM_REF_PCT: f64 = 0.5;
/// Spread (p10-p90 over median) above which a case is flagged.
const SPREAD_FLAG_PCT: f64 = 3.0;

pub fn stats(x: &mut Vec<f64>) -> Value {
    x.retain(|v| v.is_finite());
    if x.is_empty() {
        return json!({"n": 0});
    }
    x.sort_by(f64::total_cmp);
    let q = |p: f64| {
        let pos = p * (x.len() - 1) as f64;
        let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
        x[lo] + (x[hi] - x[lo]) * (pos - lo as f64)
    };
    let med = q(0.5);
    let (p10, p90) = (q(0.1), q(0.9));
    json!({
        "n": x.len(), "median": med, "p10": p10, "p90": p90, "min": x[0], "max": x[x.len() - 1],
        "mean": x.iter().sum::<f64>() / x.len() as f64,
        "spread_pct": if med != 0.0 { (p90 - p10) / med.abs() * 100.0 } else { 0.0 },
    })
}

fn med(v: &Value) -> Option<f64> {
    v.get("median").and_then(Value::as_f64)
}

/// One measured dispatch (in-shader + Nsight).
#[derive(Clone)]
struct Meas {
    case: String,
    capture: String,
    round: u32,
    iters: f64,
    shader_cpi: f64,
    ok: bool,
    duration_ns: f64,
    metrics: serde_json::Map<String, Value>,
    reject: Vec<String>,
}

impl Meas {
    fn m(&self, name: &str, sub: usize) -> Option<f64> {
        self.metrics.get(name).and_then(|a| a.get(sub)).and_then(Value::as_f64)
    }
    fn gpc(&self) -> Option<f64> {
        self.m("GPC Frequency", 0)
    }
}

fn lat_metric(access: &str) -> Option<&'static str> {
    match access {
        a if a.starts_with("global_ld") => Some(LAT_LG),
        a if a.starts_with("tex_") => Some(LAT_TEX),
        "shared_ld" => Some(LAT_SH),
        _ => None,
    }
}

fn latest_session(runs: &Path) -> Result<PathBuf> {
    if runs.join("session.json").exists() {
        return Ok(runs.to_path_buf());
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(runs)
        .with_context(|| format!("reading {}", runs.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("session.json").exists())
        .collect();
    dirs.sort();
    dirs.pop().context("no calibration session found")
}

/// Extra input of an analysis: another session's accepted captures of some groups (e.g. a bandwidth-only
/// rerun reuses the latency captures of the previous full calibration) and the previous result to
/// compare the bandwidth references with.
#[derive(Default)]
pub struct AnalyzeExtra {
    pub include_session: Option<PathBuf>,
    pub include_groups: Vec<String>,
    pub previous_result: Option<PathBuf>,
}

fn read_extracts(session: &Path, groups: Option<&[String]>) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(session).with_context(|| format!("reading {}", session.display()))?.flatten() {
        let p = e.path();
        let n = p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        if n.ends_with(".extract.json") {
            let v = serde_json::from_slice::<Value>(&std::fs::read(&p)?)?;
            if groups.is_none_or(|g| g.iter().any(|x| v["group"] == x.as_str())) {
                out.push(v);
            }
        }
    }
    Ok(out)
}

pub fn analyze(runs: &Path, out_dir: &Path, extra: &AnalyzeExtra) -> Result<()> {
    let session = latest_session(runs)?;
    let mut sinfo: Value = serde_json::from_slice(&std::fs::read(session.join("session.json"))?)?;
    let mut extracts = read_extracts(&session, None)?;
    let mut sessions = vec![json!({"session": session.to_string_lossy(), "groups": sinfo["groups"]})];
    if let Some(inc) = &extra.include_session {
        let inc = latest_session(inc)?;
        let iinfo: Value = serde_json::from_slice(&std::fs::read(inc.join("session.json"))?)?;
        let own: Vec<String> = extracts.iter().filter_map(|e| e["group"].as_str().map(String::from)).collect();
        let groups: Vec<String> = extra.include_groups.iter().filter(|g| !own.contains(g)).cloned().collect();
        let more = read_extracts(&inc, Some(&groups))?;
        eprintln!("memcal analyze: {} captures of {:?} from {}", more.len(), groups, inc.display());
        extracts.extend(more);
        // rejected runs of the included groups
        let rej: Vec<Value> = iinfo["rejected_runs"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| groups.iter().any(|g| r["run"].as_str().is_some_and(|n| n.starts_with(&format!("{g}_c")))))
            .collect();
        if let Some(a) = sinfo["rejected_runs"].as_array_mut() {
            a.extend(rej);
        }
        sessions.push(json!({"session": inc.to_string_lossy(), "groups": groups, "settings": iinfo["settings"], "cuda_context": iinfo["cuda_context"]}));
    }
    if extracts.is_empty() {
        bail!("no accepted captures in {}", session.display());
    }
    extracts.sort_by_key(|e| (e["group"].as_str().unwrap_or("").to_string(), e["capture"].as_u64()));
    let reference = sinfo.get("reference").cloned().unwrap_or(Value::Null);
    let ref_gpc = reference.pointer("/gpc_mhz/p90").and_then(Value::as_f64);
    let ref_vram = reference.pointer("/vram_mhz/median").and_then(Value::as_f64);

    // ---- join ----
    let mut cases: BTreeMap<String, Value> = BTreeMap::new();
    let mut meas: Vec<Meas> = Vec::new();
    let mut captures = Vec::new();
    let mut device = Value::Null;
    for ex in &extracts {
        let cap_name = format!("{}_c{}", ex["group"].as_str().unwrap_or(""), ex["capture"]);
        device = ex["run"]["device"].clone();
        for c in ex["run"]["cases"].as_array().cloned().unwrap_or_default() {
            cases.entry(c["id"].as_str().unwrap_or("").to_string()).or_insert(c);
        }
        let shader: BTreeMap<String, Value> =
            ex["run"]["measurements"].as_array().cloned().unwrap_or_default().into_iter().map(|m| (m["label"].as_str().unwrap_or("").to_string(), m)).collect();
        let mut cap_meas = Vec::new();
        for m in ex["measured"].as_array().cloned().unwrap_or_default() {
            let label = m["label"].as_str().unwrap_or("").to_string();
            let case = m["case"].as_str().unwrap_or("").to_string();
            let iters = cases.get(&case).and_then(|c| c["iters"].as_f64()).unwrap_or(0.0);
            // iters can differ per capture (calibrated per run): take this run's value
            let iters = ex["run"]["cases"].as_array().and_then(|a| a.iter().find(|c| c["id"] == case.as_str())).and_then(|c| c["iters"].as_f64()).unwrap_or(iters);
            let sh = shader.get(&label);
            let mut r = Meas {
                case,
                capture: cap_name.clone(),
                round: m["round"].as_u64().unwrap_or(0) as u32,
                iters,
                shader_cpi: sh.and_then(|s| s["cycles_per_iter"].as_f64()).unwrap_or(f64::NAN),
                ok: sh.and_then(|s| s["ok"].as_bool()).unwrap_or(false),
                duration_ns: m["duration_ns"].as_f64().unwrap_or(f64::NAN),
                metrics: m["metrics"].as_object().cloned().unwrap_or_default(),
                reject: Vec::new(),
            };
            if m["actions_in_marker"] != 1 {
                r.reject.push(format!("{} actions inside the label", m["actions_in_marker"]));
            }
            if sh.is_none() {
                r.reject.push("no in-shader result for this label".into());
            } else if !r.ok {
                r.reject.push("chain check failed (final node / iteration count mismatch)".into());
            }
            if m["foreign_overlaps"].as_array().is_some_and(|a| !a.is_empty()) {
                r.reject.push(format!("overlaps foreign GPU context(s): {}", m["foreign_overlaps"]));
            }
            if m["inside_coverage"] == false {
                r.reject.push("outside PM sample coverage".into());
            }
            cap_meas.push(r);
        }
        // Clock stability within the capture (latency cases = light load, must sit at the lock).
        let is_lat = |m: &Meas| cases.get(&m.case).is_some_and(|c| c["kind"] == "latency");
        let mut g: Vec<f64> = cap_meas.iter().filter(|m| is_lat(m)).filter_map(Meas::gpc).collect();
        let mut v: Vec<f64> = cap_meas.iter().filter_map(|m| m.m("VRAM Frequency", 0)).collect();
        let gs = stats(&mut g);
        let vs = stats(&mut v);
        let mut gall: Vec<f64> = cap_meas.iter().filter_map(Meas::gpc).collect();
        let gs_all = stats(&mut gall);
        // Bandwidth-only captures have no light-load case: their reference is the lock.
        let (gm, vm) = (med(&gs).or(ref_gpc).unwrap_or(0.0), med(&vs).unwrap_or(0.0));
        for r in cap_meas.iter_mut() {
            let lat = is_lat(r);
            match (r.gpc(), r.m("VRAM Frequency", 0)) {
                (Some(gc), Some(vc)) => {
                    let lock = ref_gpc.unwrap_or(gm);
                    if lat && (gc - gm).abs() / gm * 100.0 > CLOCK_STABLE_PCT {
                        r.reject.push(format!("GPC clock {gc:.1} MHz deviates from the capture median {gm:.1} (light-load case)"));
                    }
                    if lat && (gc - lock).abs() / lock * 100.0 > GPC_REF_PCT {
                        r.reject.push(format!("GPC clock {gc:.1} MHz differs from the reference lock {lock:.1}"));
                    }
                    if !lat && (gc > lock * (1.0 + GPC_REF_PCT / 100.0) || gc < lock * (1.0 - GPC_DIP_MAX_PCT / 100.0)) {
                        r.reject.push(format!("GPC clock {gc:.1} MHz outside [lock -{GPC_DIP_MAX_PCT} %, lock +{GPC_REF_PCT} %]"));
                    }
                    if (vc - vm).abs() / vm * 100.0 > CLOCK_STABLE_PCT {
                        r.reject.push(format!("VRAM clock {vc:.1} MHz deviates from the capture median {vm:.1}"));
                    }
                    if let Some(rv) = ref_vram {
                        if (vc - rv).abs() / rv * 100.0 > VRAM_REF_PCT {
                            r.reject.push(format!("VRAM clock {vc:.1} MHz differs from the reference {rv:.1}"));
                        }
                    }
                }
                _ => r.reject.push("no clock values".into()),
            }
        }
        captures.push(json!({
            "name": cap_name,
            "trace": ex["trace"],
            "cuda_context": ex["run"]["cuda_context"],
            "trace_duration_ms": ex["trace_end_ns"].as_f64().unwrap_or(0.0) / 1e6,
            "pm_coverage_end_ms": ex["coverage_end_ns"].as_f64().unwrap_or(0.0) / 1e6,
            "pm_samples": ex["sample_count"],
            "sample_duration_ns": ex["sample_duration_ns"],
            "dropped_samples": ex["dropped_samples"],
            "notifications": ex["notifications"].as_array().map(|a| a.iter().map(|n| n["text"].clone()).collect::<Vec<_>>()),
            "gpu_clocks_setting": ex.pointer("/info_tables/Session Settings/GPU Clocks"),
            "metric_set": ex.pointer("/info_tables/Session Settings/Metric Set"),
            "foreign_contexts": ex["foreign_contexts"],
            "context_ranges": ex["context_ranges"].as_array().map_or(0, |a| a.len()),
            "preflight_busy": ex.pointer("/preflight/busy"),
            "preflight_non_shell_processes": ex.pointer("/preflight/non_shell_processes"),
            "preflight_utilization": ex.pointer("/preflight/utilization_samples"),
            "gpc_mhz_light_load": gs,
            "gpc_mhz_all_actions": gs_all,
            "vram_mhz": vs,
            "measured": cap_meas.len(),
            "rejected": cap_meas.iter().filter(|m| !m.reject.is_empty()).count(),
        }));
        meas.extend(cap_meas);
    }
    let good: Vec<&Meas> = meas.iter().filter(|m| m.reject.is_empty()).collect();
    let sm_count = device["sm_count"].as_f64().unwrap_or(170.0);

    // Baseline VRAM read traffic (display scan-out, refresh, ...): bytes/ns over L1-resident cases.
    // Only global/texture chases that hit L1 or L2 (no DRAM traffic of their own).
    let mut base: Vec<f64> = good
        .iter()
        .filter(|m| {
            let acc_ok = cases.get(&m.case).is_some_and(|c| {
                c["kind"] == "latency" && c["mode"] == "warm" && c["footprint_bytes"].as_u64().is_some_and(|f| f <= 32 * 1024 * 1024)
                    && c["access"].as_str().is_some_and(|a| a.starts_with("global") || a.starts_with("tex"))
            });
            let resident = m.m("L1TEX Hit-Rate", 0).is_some_and(|h| h > 95.0) || m.m("VidL2 Sector Hit-Rate from L1TEX Reads", 0).is_some_and(|h| h > 99.0);
            acc_ok && resident
        })
        .filter_map(|m| m.m("VRAM Read Bandwidth", 1).map(|b| b / m.duration_ns))
        .collect();
    let base_rate = med(&stats(&mut base)).unwrap_or(0.0);

    // ---- pipe kernels: SASS per source operation from the static instruction mixes ----
    let mut mixes: BTreeMap<String, Value> = BTreeMap::new();
    for ex in &extracts {
        if let Some(m) = ex["instruction_mix"].as_object() {
            for (k, v) in m {
                if v.get("records").is_some() {
                    mixes.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
        }
    }
    let sass_per_op: BTreeMap<String, Value> = cases
        .values()
        .filter(|c| c["kind"] == "pipe")
        .filter_map(|c| c["access"].as_str().map(|a| (a.to_string(), pipe_sass_per_op(&mixes, a))))
        .collect();

    // ---- per case ----
    let mut case_out: BTreeMap<String, Value> = BTreeMap::new();
    for (id, c) in &cases {
        let ms: Vec<&&Meas> = good.iter().filter(|m| &m.case == id).collect();
        let access = c["access"].as_str().unwrap_or("");
        let kind = c["kind"].as_str().unwrap_or("");
        let col = |f: &dyn Fn(&Meas) -> Option<f64>| -> Value {
            let mut v: Vec<f64> = ms.iter().filter_map(|m| f(m)).collect();
            stats(&mut v)
        };
        let caps: std::collections::BTreeSet<&str> = ms.iter().map(|m| m.capture.as_str()).collect();
        let mut o = json!({
            "id": id, "group": c["group"], "kind": kind, "access": access, "mode": c["mode"], "footprint_bytes": c["footprint_bytes"],
            "span_bytes": c["span_bytes"], "nodes": c["nodes"], "expected_level_hint": c["expected_level"], "pre_op": c["pre_op"],
            "n": ms.len(), "captures": caps.len(),
            "rejected": meas.iter().filter(|m| &m.case == id && !m.reject.is_empty()).count(),
            "gpc_mhz": col(&|m| m.gpc()),
            "vram_mhz": col(&|m| m.m("VRAM Frequency", 0)),
            "duration_us": col(&|m| Some(m.duration_ns / 1e3)),
        });
        // Every metric's median (all sub-metrics) for the record.
        let mut allm = serde_json::Map::new();
        if let Some(first) = ms.first() {
            for (name, subs) in &first.metrics {
                let n = subs.as_array().map_or(0, |a| a.len());
                let v: Vec<Value> = (0..n).map(|si| med(&col(&|m| m.m(name, si))).map_or(Value::Null, |x| json!(x))).collect();
                allm.insert(name.clone(), Value::Array(v));
            }
        }
        o["metric_medians"] = Value::Object(allm);
        if kind == "latency" {
            o["iters"] = c["iters"].clone();
            let lm = lat_metric(access);
            let lat = lm.map(|n| col(&|m| m.m(n, 0))).unwrap_or(json!({"n": 0}));
            let shader = col(&|m| Some(m.shader_cpi));
            let lat_ns = lm.map(|n| col(&|m| Some(m.m(n, 0)? / m.gpc()? * 1000.0))).unwrap_or(json!({"n": 0}));
            let shader_ns = col(&|m| Some(m.shader_cpi / m.gpc()? * 1000.0));
            let dram = col(&|m| Some((m.m("VRAM Read Bandwidth", 1)? - base_rate * m.duration_ns).max(0.0) / m.iters));
            let l2b = col(&|m| Some(m.m("VidL2 Total from L1TEX", 1)? / m.iters));
            let l1b = col(&|m| Some(m.m("L1TEX Tag-Stage Bandwidth", 1)? / m.iters));
            let l1hit = col(&|m| m.m("L1TEX Hit-Rate", 0));
            let l2hit = col(&|m| m.m("VidL2 Sector Hit-Rate from L1TEX Reads", 0));
            let (h1, h2, db) = (med(&l1hit).unwrap_or(0.0), med(&l2hit).unwrap_or(0.0), med(&dram).unwrap_or(0.0));
            // Level from the counters. DRAM bytes per load decide VRAM (a chase load reads one 32 B sector):
            // the realtime L2 hit-rate / sector counters undercount sparse single-thread traffic
            // (cold chase: L1 miss 32 B/load and DRAM 31.6 B/load, but VidL2 Total from L1TEX 17.5 B/load
            // and a 35 % hit rate), so they are evidence, not the classifier.
            let level = match access {
                "shared_ld" => "shared".to_string(),
                "const_ld" => "constant".to_string(),
                _ if h1 >= 90.0 => "L1".into(),
                _ if db >= 0.8 * 32.0 => "VRAM".into(),
                _ if db < 0.1 * 32.0 && h1 < 10.0 => "L2".into(),
                _ if h1 >= 10.0 => "L1/L2 mix".into(),
                _ => "L2/VRAM mix".into(),
            };
            let _ = h2;
            o["latency_metric"] = json!(lm);
            o["latency_cycles"] = lat.clone();
            o["latency_ns"] = lat_ns;
            o["shader_clock_cycles_per_load"] = shader.clone();
            o["shader_clock_ns_per_load"] = shader_ns;
            o["shader_minus_counter_cycles"] = match (med(&shader), med(&lat)) {
                (Some(a), Some(b)) => json!(a - b),
                _ => Value::Null,
            };
            o["level"] = json!(level);
            o["evidence"] = json!({
                "l1tex_hit_rate_pct": l1hit,
                "l1tex_global_load_hit_rate_pct": col(&|m| m.m("L1TEX Global Load Hit-Rate", 0)),
                "l1tex_texture_fetch_hit_rate_pct": col(&|m| m.m("L1TEX Texture Fetch Hit-Rate", 0)),
                "l1tex_texture_load_hit_rate_pct": col(&|m| m.m("L1TEX Texture Load Hit-Rate", 0)),
                "tsl1_hit_rate_pct": col(&|m| m.m("TSL1 Hit-Rate", 0)),
                "l2_hit_rate_from_l1tex_reads_pct": l2hit,
                "l2_hit_rate_pct": col(&|m| m.m("VidL2 Sector Hit-Rate", 0)),
                "l1tex_tag_bytes_per_load": l1b,
                "l1tex_global_load_miss_bytes_per_load": col(&|m| Some(m.m("L1TEX Global Load Miss Bytes", 1)? / m.iters)),
                "l1tex_texture_miss_bytes_per_load": col(&|m| Some((m.m("L1TEX Texture Fetch Miss Bytes", 1)? + m.m("L1TEX Texture Load Miss Bytes", 1)?) / m.iters)),
                "l2_bytes_from_l1tex_per_load": l2b,
                "vram_read_bytes_per_load_minus_baseline": dram,
                "idc_hit_rate_pct": col(&|m| m.m("IDC Hit-Rate", 0)),
                "gcc_constant_hit_rate_pct": col(&|m| m.m("GCC Constant Hit-Rate", 0)),
            });
            let spread = lat.get("spread_pct").and_then(Value::as_f64).or_else(|| shader.get("spread_pct").and_then(Value::as_f64)).unwrap_or(0.0);
            o["spread_flag"] = json!(spread > SPREAD_FLAG_PCT);
        } else if kind == "pipe" {
            // Math pipes: warp-level source operations per cycle per SM (Nsight action duration x GPC clock), times
            // the SASS instructions per operation (instruction-mix difference) = instructions per cycle per SM; the
            // pipe counter's % of peak during the action turns that into the instructions per cycle its 100 % is.
            let opi = c["ops_per_iter"].as_f64().unwrap_or(0.0);
            let ops_ipc = |m: &Meas| Some(opi * m.iters / (m.duration_ns * m.gpc()? / 1000.0) / sm_count);
            let sass = sass_per_op.get(access).cloned().unwrap_or(Value::Null);
            let (target_per_op, total_per_op) = match (sass["target_per_op"].as_f64(), sass["total_per_op"].as_f64()) {
                (Some(t), Some(a)) if t > 0.0 => (t, a),
                _ => (1.0, 1.0),
            };
            let target = c["expected_level"].as_str().unwrap_or("");
            let metric = pipe_metric(target);
            o["iters"] = c["iters"].clone();
            o["variant"] = c["variant"].clone();
            o["workgroups"] = c["workgroups"].clone();
            o["target_pipe"] = json!(target);
            o["target_metric"] = json!(metric);
            o["expected_sass"] = json!(expected_sass(access));
            o["sass_per_op"] = sass.clone();
            o["source_ops_per_clk_per_sm"] = col(&|m| ops_ipc(m));
            o["target_inst_per_clk_per_sm"] = col(&|m| Some(ops_ipc(m)? * target_per_op));
            o["inst_per_clk_per_sm"] = col(&|m| Some(ops_ipc(m)? * total_per_op));
            let pct = |n: &str| col(&|m| m.m(n, 0));
            o["nsight_pct_of_peak"] = Value::Object(PIPE_COUNTERS.iter().map(|n| (n.to_string(), pct(n))).collect());
            if let Some(mn) = metric {
                o["peak_warp_inst_per_clk_per_sm"] = col(&|m| {
                    let p = m.m(mn, 0)?;
                    if p > 1.0 { ops_ipc(m).map(|x| x * target_per_op / (p / 100.0)) } else { None }
                });
            }
            // Issue: every SASS instruction of the loop body (the ~3 loop-overhead instructions per 128 or 256
            // operations are not counted: the estimate is 1-2 % low).
            o["issue_peak_estimate"] = col(&|m| {
                let p = m.m("SM Issue Stage Throughput", 0)?;
                if p > 1.0 { ops_ipc(m).map(|x| x * total_per_op / (p / 100.0)) } else { None }
            });
            o["diagnosis"] = json!({
                "cs_warps_per_sm": pct("Sync CS SM Warps"),
                "stalls_warps_per_cycle": {
                    "math_pipe_throttle": pct("Stalled on Math Pipe Throttle"),
                    "selected": pct("Stalled on Selected"),
                    "not_selected": pct("Stalled on Not Selected"),
                    "wait": pct("Stalled on Wait"),
                    "short_scoreboard": pct("Stalled on Short Scoreboard"),
                    "dispatch_stall": pct("Stalled on Dispatch Stall"),
                    "no_instructions": pct("Stalled on No Instructions"),
                },
            });
            let spread = o["peak_warp_inst_per_clk_per_sm"].get("spread_pct").and_then(Value::as_f64).unwrap_or(0.0);
            o["spread_flag"] = json!(spread > SPREAD_FLAG_PCT);
        } else {
            // Bandwidth: bytes the shader requested / Nsight action duration.
            let bpi = c["bytes_per_iter"].as_f64().unwrap_or(0.0);
            let spi = c["sectors_per_iter"].as_f64().unwrap_or(0.0);
            let gbs = col(&|m| Some(bpi * m.iters / m.duration_ns));
            let per_clk_sm = col(&|m| Some(bpi * m.iters / (m.duration_ns * m.gpc()? / 1000.0) / sm_count));
            let per_clk = col(&|m| Some(bpi * m.iters / (m.duration_ns * m.gpc()? / 1000.0)));
            o["iters"] = c["iters"].clone();
            o["requested_gb_per_s"] = gbs.clone();
            o["requested_bytes_per_gpc_cycle"] = per_clk;
            o["requested_bytes_per_gpc_cycle_per_sm"] = per_clk_sm;
            if spi > 0.0 {
                o["sector_gb_per_s"] = col(&|m| Some(spi * 32.0 * m.iters / m.duration_ns));
            }
            o["bank_conflict_ways"] = c["bank_conflict_ways"].clone();
            if let Some(lock) = ref_gpc {
                o["gpc_dip_pct"] = col(&|m| Some((lock - m.gpc()?) / lock * 100.0));
            }
            let pct = |n: &str| col(&|m| m.m(n, 0));
            // Level the case actually ran at, from the counters (the variant's intent is only the hint):
            // L1 when L1 serves it, VRAM when DRAM reads cover at least half of the requested bytes, else
            // L2. A coalesced global-load stream that is not L1-resident must miss L1 for (nearly) all of
            // its bytes; when L1 serves more than 5 % of them (re-reads within the L1 reuse distance) the
            // case is "L1/L2 mix" and not an L2 / VRAM reference. (Texture hit rates count two lookups
            // per sector, so they are not used for this.)
            let h1 = med(&col(&|m| m.m("L1TEX Hit-Rate", 0))).unwrap_or(f64::NAN);
            let dram_share = med(&col(&|m| Some(m.m("VRAM Read Bandwidth", 1)? / (bpi * m.iters)))).unwrap_or(f64::NAN);
            let miss_share = med(&col(&|m| Some(m.m("L1TEX Global Load Miss Bytes", 1)? / (bpi * m.iters)))).unwrap_or(f64::NAN);
            let coalesced_ld = access.starts_with("bw_global_ld") || access == "bw_global_128";
            let hint = c["expected_level"].as_str().unwrap_or("");
            o["level"] = json!(match hint {
                "shared" => "shared".to_string(),
                _ if h1 >= 90.0 => "L1".into(),
                _ if coalesced_ld && miss_share < 0.95 => "L1/L2 mix".into(),
                _ if dram_share >= 0.5 => "VRAM".into(),
                _ if h1.is_finite() => "L2".into(),
                _ => hint.into(),
            });
            o["l1_miss_bytes_per_requested_byte"] = col(&|m| Some(m.m("L1TEX Global Load Miss Bytes", 1)? / (bpi * m.iters)));
            // A global-load kernel touches no shared or local memory: such traffic is register spilling
            // (to local memory and, on this driver, to shared memory). Spill traffic shares the L1TEX data
            // stage, the L1 and (local stores) the L2 with the loads, so the case does not measure the unit
            // and is excluded from the references (kept in the cases for comparison).
            if access.starts_with("bw_global") {
                let shared = med(&col(&|m| Some(m.m("L1TEX Shared Memory Bandwidth", 1)? / (bpi * m.iters)))).unwrap_or(0.0);
                let local = med(&col(&|m| Some(m.m("SM Bandwidth to Local Memory", 1)? / (bpi * m.iters)))).unwrap_or(0.0);
                o["spill_bytes_per_requested_byte"] = json!({"shared": shared, "local": local});
                if shared + local > 0.01 {
                    o["excluded"] = json!(format!(
                        "register spills: {:.0} B of shared-memory and {:.0} B of local-memory traffic per 100 B loaded (the kernel uses neither)",
                        shared * 100.0,
                        local * 100.0
                    ));
                }
            }
            o["variant"] = c["variant"].clone();
            o["workgroups"] = c["workgroups"].clone();
            o["diagnosis"] = json!({
                "sm_issue_stage_pct": pct("SM Issue Stage Throughput"),
                "l1tex_lg_data_stage_pct": pct("L1TEX Local+Global Data-Stage Throughput"),
                "l1tex_lsu_writeback_pct": pct("L1TEX LSU Writeback-Stage Throughput"),
                "l1tex_sram0_reads_pct": pct("L1TEX Data SRAM 0 Reads"),
                "l1tex_sram1_reads_pct": pct("L1TEX Data SRAM 1 Reads"),
                "sm_bandwidth_to_global_pct": pct("SM Bandwidth to Global Memory"),
                "sm_alu_pipe_pct": pct("SM ALU Pipe Throughput"),
                "sm_fma_pipe_pct": pct("SM FMA Pipe Throughput"),
                "sm_uniform_pipe_pct": pct("SM Uniform Pipe Active"),
                "vidl2_to_xbar_pct": pct("VidL2-to-XBAR Active"),
                "xbar_to_vidl2_pct": pct("XBAR-to-VidL2 Active"),
                "cs_warps_per_sm": pct("Sync CS SM Warps"),
                "cs_register_allocation_pct": pct("CS Register Allocation (Sync)"),
                "dram_read_bytes_per_requested_byte": col(&|m| Some(m.m("VRAM Read Bandwidth", 1)? / (bpi * m.iters))),
                "vidl2_sector_bytes_per_requested_byte": col(&|m| Some(m.m("VidL2 Sectors", 1)? / (bpi * m.iters))),
                "stalls_warps_per_cycle": {
                    "long_scoreboard": pct("Stalled on Long Scoreboard"),
                    "lg_throttle": pct("Stalled on LG Throttle"),
                    "mio_throttle": pct("Stalled on MIO Throttle"),
                    "short_scoreboard": pct("Stalled on Short Scoreboard"),
                    "wait": pct("Stalled on Wait"),
                    "selected": pct("Stalled on Selected"),
                    "not_selected": pct("Stalled on Not Selected"),
                    "branch_resolving": pct("Stalled on Branch Resolving"),
                    "no_instructions": pct("Stalled on No Instructions"),
                    "dispatch_stall": pct("Stalled on Dispatch Stall"),
                    "math_pipe_throttle": pct("Stalled on Math Pipe Throttle"),
                    "drain": pct("Stalled on Drain"),
                    "misc": pct("Stalled on Misc"),
                },
            });
            o["nsight_pct_of_peak"] = json!({
                "L1TEX Throughput": pct("L1TEX Throughput"),
                "L1TEX LSU Data-Stage Throughput": pct("L1TEX LSU Data-Stage Throughput"),
                "L1TEX Texture Data-Stage Throughput": pct("L1TEX Texture Data-Stage Throughput"),
                "L1TEX Texture Filter-Stage Throughput": pct("L1TEX Texture Filter-Stage Throughput"),
                "L1TEX Shared Memory Bandwidth": pct("L1TEX Shared Memory Bandwidth"),
                "SM Shared Read Bandwidth": pct("SM Shared Read Bandwidth"),
                "L1TEX Tag-Stage Bandwidth": pct("L1TEX Tag-Stage Bandwidth"),
                "XBAR-to-L1TEX Sectors": pct("XBAR-to-L1TEX Sectors"),
                "VidL2 Throughput": pct("VidL2 Throughput"),
                "VidL2 Sectors": pct("VidL2 Sectors"),
                "VidL2 Request Active": pct("VidL2 Request Active"),
                "VRAM Read Bandwidth": pct("VRAM Read Bandwidth"),
                "VRAM Total Bandwidth": pct("VRAM Total Bandwidth"),
                "SM Throughput": pct("SM Throughput"),
                "SM Issue Stage Throughput": pct("SM Issue Stage Throughput"),
                "L1TEX Local+Global Data-Stage Throughput": pct("L1TEX Local+Global Data-Stage Throughput"),
            });
            o["nsight_gb_per_s"] = json!({
                "L1TEX Tag-Stage Bandwidth": col(&|m| m.m("L1TEX Tag-Stage Bandwidth", 2)),
                "L1TEX Shared Memory Bandwidth": col(&|m| m.m("L1TEX Shared Memory Bandwidth", 2)),
                "SM Shared Read Bandwidth": col(&|m| m.m("SM Shared Read Bandwidth", 2)),
                "VidL2 Sectors": col(&|m| m.m("VidL2 Sectors", 2)),
                "VidL2 Total from L1TEX": col(&|m| m.m("VidL2 Total from L1TEX", 2)),
                "VRAM Read Bandwidth": col(&|m| m.m("VRAM Read Bandwidth", 2)),
                "VRAM Total Bandwidth": col(&|m| m.m("VRAM Total Bandwidth", 2)),
            });
            o["evidence"] = json!({
                "l1tex_hit_rate_pct": col(&|m| m.m("L1TEX Hit-Rate", 0)),
                "l2_hit_rate_from_l1tex_reads_pct": col(&|m| m.m("VidL2 Sector Hit-Rate from L1TEX Reads", 0)),
                "shared_bank_conflicts_per_request": col(&|m| m.m("SM Shared Bank Conflict Ratio for Reads", 0)),
            });
            let spread = gbs.get("spread_pct").and_then(Value::as_f64).unwrap_or(0.0);
            o["spread_flag"] = json!(spread > SPREAD_FLAG_PCT);
        }
        case_out.insert(id.clone(), o);
    }

    // ---- plateaus per (access, mode) sweep ----
    let mut sweeps: BTreeMap<(String, String), Vec<&Value>> = BTreeMap::new();
    for o in case_out.values().filter(|o| o["kind"] == "latency") {
        sweeps.entry((o["access"].as_str().unwrap_or("").into(), o["mode"].as_str().unwrap_or("").into())).or_default().push(o);
    }
    let mut plateaus = Vec::new();
    for ((access, mode), mut v) in sweeps {
        v.sort_by_key(|o| o["footprint_bytes"].as_u64().unwrap_or(0));
        let key = |o: &Value| {
            let c = med(&o["latency_cycles"]).or_else(|| med(&o["shader_clock_cycles_per_load"]));
            (o["level"].as_str().unwrap_or("").to_string(), c.unwrap_or(f64::NAN))
        };
        let mut i = 0;
        while i < v.len() {
            let (lvl, c0) = key(v[i]);
            let mut j = i + 1;
            let mut vals = vec![c0];
            while j < v.len() {
                let (l, c) = key(v[j]);
                let m = vals.iter().sum::<f64>() / vals.len() as f64;
                // Cold (VRAM) sweep: finer tolerance, so a translation (TLB) step shows as its own plateau.
                let tol = if mode == "cold" { 0.5 } else { 3.0 };
                if l != lvl || (c - m).abs() / m * 100.0 > tol {
                    break;
                }
                vals.push(c);
                j += 1;
            }
            let members: Vec<&Value> = v[i..j].to_vec();
            let mixed = lvl.contains("mix");
            // Pool every accepted measurement of the member cases.
            let ids: Vec<&str> = members.iter().filter_map(|o| o["id"].as_str()).collect();
            let lm = lat_metric(&access);
            let pool = |f: &dyn Fn(&Meas) -> Option<f64>| -> Value {
                let mut x: Vec<f64> = good.iter().filter(|m| ids.contains(&m.case.as_str())).filter_map(|m| f(m)).collect();
                stats(&mut x)
            };
            plateaus.push(json!({
                "access": access, "mode": mode, "level": lvl, "transition": mixed,
                "footprint_from_bytes": members.first().map(|o| o["footprint_bytes"].clone()),
                "footprint_to_bytes": members.last().map(|o| o["footprint_bytes"].clone()),
                "cases": ids,
                "latency_cycles": lm.map(|n| pool(&|m| m.m(n, 0))),
                "latency_ns": lm.map(|n| pool(&|m| Some(m.m(n, 0)? / m.gpc()? * 1000.0))),
                "shader_clock_cycles": pool(&|m| Some(m.shader_cpi)),
                "shader_clock_ns": pool(&|m| Some(m.shader_cpi / m.gpc()? * 1000.0)),
            }));
            i = j;
        }
    }

    // ---- headline calibration table ----
    let pick = |access: &str, mode: &str, level: &str, prefer_largest: bool| -> Value {
        let mut c: Vec<&Value> = plateaus
            .iter()
            .filter(|p| p["access"] == access && p["mode"] == mode && p["level"] == level && p["transition"] == false)
            .collect();
        c.sort_by_key(|p| p["cases"].as_array().map_or(0, |a| a.len()));
        let best = if prefer_largest { c.last() } else { c.first() };
        best.map_or(Value::Null, |p| (*p).clone())
    };
    let mut latency = serde_json::Map::new();
    for access in ["global_ld", "global_ld_rw", "tex_fetch", "tex_nearest", "tex_linear"] {
        let mut e = serde_json::Map::new();
        for lvl in ["L1", "L2"] {
            let p = pick(access, "warm", lvl, true);
            if !p.is_null() {
                e.insert(lvl.into(), p);
            }
        }
        // VRAM from the cold (L2 flushed, never revisited) cases: smallest span = TLB-warm VRAM.
        let cold: Vec<&Value> = case_out.values().filter(|o| o["access"] == access && o["mode"] == "cold" && o["level"] == "VRAM").collect();
        if !cold.is_empty() {
            let mut cs = cold.clone();
            cs.sort_by_key(|o| o["span_bytes"].as_u64().unwrap_or(0));
            // First (smallest-span) cold plateau = VRAM with warm translation; later plateaus = larger
            // spans, i.e. VRAM + address-translation (TLB) misses.
            let mut cps: Vec<Value> = plateaus
                .iter()
                .filter(|p| p["access"] == access && p["mode"] == "cold" && p["level"] == "VRAM" && p["transition"] == false)
                .cloned()
                .collect();
            cps.sort_by_key(|p| p["footprint_from_bytes"].as_u64().unwrap_or(0));
            if let Some(p0) = cps.first() {
                e.insert("VRAM".into(), p0.clone());
            }
            for (k, p) in cps.iter().enumerate().skip(1) {
                e.insert(format!("VRAM+TLB{k}"), p.clone());
            }
            let (first, last) = (cs[0], cs[cs.len() - 1]);
            let d = |o: &Value| med(&o["latency_cycles"]).unwrap_or(f64::NAN);
            e.insert(
                "VRAM_span_effect".into(),
                json!({
                    "smallest_span_bytes": first["span_bytes"], "largest_span_bytes": last["span_bytes"],
                    "latency_cycles_smallest": d(first), "latency_cycles_largest": d(last),
                    "delta_cycles": d(last) - d(first), "delta_pct": (d(last) - d(first)) / d(first) * 100.0,
                    "note": "cold chase, L2 flushed, every load a first touch: growth with span = address translation (TLB) cost",
                }),
            );
        }
        if !e.is_empty() {
            latency.insert(access.into(), Value::Object(e));
        }
    }
    let shared = pick("shared_ld", "warm", "shared", true);
    if !shared.is_null() {
        latency.insert("shared_ld".into(), json!({"shared": shared}));
    }
    let consts: Vec<Value> = plateaus.iter().filter(|p| p["access"] == "const_ld").cloned().collect();
    if !consts.is_empty() {
        latency.insert("const_ld".into(), json!({"plateaus": consts, "note": "no Nsight latency counter covers LDC; shader-clock values (include the dependent index math)"}));
    }
    let mut bandwidth = serde_json::Map::new();
    for o in case_out.values().filter(|o| o["kind"] == "bandwidth") {
        bandwidth.insert(
            o["id"].as_str().unwrap_or("").into(),
            json!({
                "access": o["access"], "level": o["level"], "expected_level_hint": o["expected_level_hint"], "variant": o["variant"],
                "footprint_bytes": o["footprint_bytes"], "gpc_dip_pct": o["gpc_dip_pct"], "diagnosis": o["diagnosis"],
                "requested_gb_per_s": o["requested_gb_per_s"], "requested_bytes_per_gpc_cycle": o["requested_bytes_per_gpc_cycle"],
                "requested_bytes_per_gpc_cycle_per_sm": o["requested_bytes_per_gpc_cycle_per_sm"], "sector_gb_per_s": o.get("sector_gb_per_s"),
                "nsight_pct_of_peak": o["nsight_pct_of_peak"], "nsight_gb_per_s": o["nsight_gb_per_s"], "evidence": o["evidence"],
                "bank_conflict_ways": o["bank_conflict_ways"], "spread_flag": o["spread_flag"], "excluded": o.get("excluded"),
            }),
        );
    }

    // ---- achievable full speed per unit: the best sustained case (median requested GB/s) of each unit,
    // among the cases that ran at that level (counters) ----
    let units: [(&str, &str, &str, &str); 8] = [
        ("L1 (global loads)", "bw_global", "L1", "B/clk/SM"),
        ("L2 (global loads)", "bw_global", "L2", "GB/s"),
        ("VRAM (global loads)", "bw_global", "VRAM", "GB/s"),
        ("Shared memory", "bw_shared", "shared", "B/clk/SM"),
        ("Texture fetch L1", "bw_tex_fetch", "L1", "B/clk/SM"),
        ("Texture fetch L2", "bw_tex_fetch", "L2", "GB/s"),
        ("Texture fetch VRAM", "bw_tex_fetch", "VRAM", "GB/s"),
        ("Texture bilinear L1", "bw_tex_linear", "L1", "B/clk/SM"),
    ];
    let mut bw_reference = Vec::new();
    for (label, prefix, level, unit) in units {
        let best = case_out
            .values()
            .filter(|o| o["kind"] == "bandwidth" && o["access"].as_str().is_some_and(|a| a.starts_with(prefix)) && o["level"] == level)
            .filter(|o| !(prefix == "bw_global" && o["access"] == "bw_global_strided"))
            .filter(|o| o.get("excluded").is_none())
            .max_by(|a, b| med(&a["requested_gb_per_s"]).unwrap_or(0.0).total_cmp(&med(&b["requested_gb_per_s"]).unwrap_or(0.0)));
        if let Some(o) = best {
            bw_reference.push(json!({
                "unit": label, "access_prefix": prefix, "level": level, "display_unit": unit,
                "case": o["id"], "variant": o["variant"],
                "requested_gb_per_s": o["requested_gb_per_s"],
                "requested_bytes_per_gpc_cycle_per_sm": o["requested_bytes_per_gpc_cycle_per_sm"],
                "gpc_dip_pct": o["gpc_dip_pct"], "spread_flag": o["spread_flag"],
                "nsight_pct_of_peak": o["nsight_pct_of_peak"],
            }));
        }
    }
    // ---- math-pipe peaks: per pipe counter, the case that loads it most (its counter at >= 20 %, the SASS count
    // read from the instruction mix); the other cases of the same pipe are kept as a consistency check ----
    let mut pipes = serde_json::Map::new();
    let pipe_cases: Vec<&Value> = case_out.values().filter(|o| o["kind"] == "pipe").collect();
    for target in ["FMA", "FMAHeavy", "ALU", "XU", "Uniform", "ALU 64-bit"] {
        let Some(metric) = pipe_metric(target) else { continue };
        let load = |o: &Value| med(&o["nsight_pct_of_peak"][metric]).unwrap_or(0.0);
        let mut cands: Vec<&Value> = pipe_cases
            .iter()
            .copied()
            .filter(|o| o["target_pipe"] == target && load(o) >= 20.0 && o["sass_per_op"]["target_per_op"].is_number())
            .filter(|o| med(&o["peak_warp_inst_per_clk_per_sm"]).is_some())
            .collect();
        cands.sort_by(|a, b| load(b).total_cmp(&load(a)));
        let Some(best) = cands.first() else { continue };
        pipes.insert(
            metric.to_string(),
            json!({
                "case": best["id"], "instruction": best["expected_sass"], "sass_per_op": best["sass_per_op"],
                "pct_of_peak": best["nsight_pct_of_peak"][metric],
                "target_inst_per_clk_per_sm": best["target_inst_per_clk_per_sm"],
                "peak_warp_inst_per_clk_per_sm": best["peak_warp_inst_per_clk_per_sm"],
                "other_cases": cands.iter().skip(1).map(|o| json!({"case": o["id"], "pct_of_peak": med(&o["nsight_pct_of_peak"][metric]),
                    "peak_warp_inst_per_clk_per_sm": med(&o["peak_warp_inst_per_clk_per_sm"])})).collect::<Vec<_>>(),
            }),
        );
    }
    // Issue: the case with the highest issue-stage load (every instruction counts there).
    let issue_load = |o: &Value| med(&o["nsight_pct_of_peak"]["SM Issue Stage Throughput"]).unwrap_or(0.0);
    if let Some(best) = pipe_cases
        .iter()
        .copied()
        .filter(|o| o["sass_per_op"]["total_per_op"].is_number() && med(&o["issue_peak_estimate"]).is_some() && issue_load(o) >= 20.0)
        .max_by(|a, b| issue_load(a).total_cmp(&issue_load(b)))
    {
        pipes.insert(
            "SM Issue Stage Throughput".into(),
            json!({
                "case": best["id"], "instruction": best["expected_sass"], "sass_per_op": best["sass_per_op"],
                "pct_of_peak": best["nsight_pct_of_peak"]["SM Issue Stage Throughput"],
                "target_inst_per_clk_per_sm": best["inst_per_clk_per_sm"],
                "peak_warp_inst_per_clk_per_sm": best["issue_peak_estimate"],
                "note": "loop body only (the ~3 loop-overhead instructions per iteration are not counted: 1-2 % low)",
            }),
        );
    }

    // Previous result's references (fastest case per unit, as the app picked them) for comparison.
    let previous = match &extra.previous_result {
        Some(p) => {
            let old: Value = serde_json::from_slice(&std::fs::read(p).with_context(|| format!("reading {}", p.display()))?)?;
            let bwo = old.pointer("/calibration/bandwidth").and_then(Value::as_object).cloned().unwrap_or_default();
            let mut v = Vec::new();
            for (label, prefix, level, _) in units {
                let best = bwo
                    .iter()
                    .filter(|(_, c)| c["access"].as_str().is_some_and(|a| a.starts_with(prefix) && a != "bw_global_strided") && c["level"] == level)
                    .max_by(|a, b| med(&a.1["requested_gb_per_s"]).unwrap_or(0.0).total_cmp(&med(&b.1["requested_gb_per_s"]).unwrap_or(0.0)));
                if let Some((id, c)) = best {
                    v.push(json!({"unit": label, "case": id, "requested_gb_per_s": med(&c["requested_gb_per_s"]),
                                  "requested_bytes_per_gpc_cycle_per_sm": med(&c["requested_bytes_per_gpc_cycle_per_sm"])}));
                }
            }
            json!({"result": p.file_name().map(|n| n.to_string_lossy().into_owned()), "created": old["created"], "references": v})
        }
        None => Value::Null,
    };

    // ---- clocks ----
    let lat_case = |m: &Meas| cases.get(&m.case).is_some_and(|c| c["kind"] == "latency");
    let mut g: Vec<f64> = good.iter().filter(|m| lat_case(m)).filter_map(|m| m.gpc()).collect();
    let mut gbw: Vec<f64> = good.iter().filter(|m| !lat_case(m)).filter_map(|m| m.gpc()).collect();
    let mut v: Vec<f64> = good.iter().filter_map(|m| m.m("VRAM Frequency", 0)).collect();
    let mut l2f: Vec<f64> = good.iter().filter_map(|m| m.m("VidL2 Frequency", 0)).collect();
    let gs = stats(&mut g);
    let vs = stats(&mut v);
    let clocks = json!({
        "gpc_mhz": gs, "gpc_mhz_note": "light-load actions (latency cases) = the GPU Trace base-clock lock",
        "gpc_mhz_full_load": stats(&mut gbw), "gpc_mhz_full_load_note": "bandwidth cases: the GPC clock dips below the lock under full-GPU load, as in real captures",
        "vram_mhz": vs, "l2_mhz": stats(&mut l2f),
        "gpu_clocks_setting": captures.first().map(|c| c["gpu_clocks_setting"].clone()),
        "cuda_context": sinfo["cuda_context"],
        "reference": reference,
        "matches_reference": match (ref_gpc, ref_vram, med(&gs), med(&vs)) {
            (Some(rg), Some(rv), Some(mg), Some(mv)) => json!((mg - rg).abs() / rg * 100.0 <= GPC_REF_PCT && (mv - rv).abs() / rv * 100.0 <= VRAM_REF_PCT),
            _ => Value::Null,
        },
        "tolerance_pct": {"stability": CLOCK_STABLE_PCT, "gpc_vs_reference": GPC_REF_PCT, "vram_vs_reference": VRAM_REF_PCT},
        "rule": "apply this calibration only to traces whose GPC and VRAM Frequency (per action) match these medians within the tolerances",
    });

    let rejected: Vec<Value> = meas
        .iter()
        .filter(|m| !m.reject.is_empty())
        .map(|m| json!({"capture": m.capture, "case": m.case, "round": m.round, "reasons": m.reject}))
        .collect();
    let flagged: Vec<&str> = case_out.values().filter(|o| o["spread_flag"] == true).filter_map(|o| o["id"].as_str()).collect();
    let (date, _) = crate::driver::date_strings();
    let gpu = device["name"].as_str().unwrap_or("gpu").to_string();
    let slug: String = gpu.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let first = &extracts[0];
    let result = json!({
        "schema": "memcal-result/1",
        "created": date,
        "session": session.to_string_lossy(),
        "gpu": gpu,
        "chip": first.pointer("/info_tables/GPU/Chip Name"),
        "driver": first.pointer("/info_tables/GPU/Driver Version"),
        "device": device,
        "nsight_version": first.pointer("/info_tables/Session/Product Version"),
        "capture_settings": sinfo["settings"],
        "trace_session_settings": first.pointer("/info_tables/Session Settings"),
        "clocks": clocks,
        "calibration": {"latency": latency, "bandwidth": bandwidth, "bandwidth_reference": bw_reference, "pipes": pipes},
        "previous_bandwidth_reference": previous,
        "published_bandwidth": published_numbers(),
        "sessions": sessions,
        "plateaus": plateaus,
        "cases": case_out,
        "captures": captures,
        "rejected_runs": sinfo["rejected_runs"],
        "rejected_measurements": rejected,
        "flagged_spread_cases": flagged,
        "baseline_vram_read_bytes_per_ns": base_rate,
        "method": method_notes(),
    });
    std::fs::create_dir_all(out_dir)?;
    let jp = out_dir.join(format!("{slug}_{date}.json"));
    std::fs::write(&jp, serde_json::to_vec_pretty(&result)?)?;
    let md = markdown(&result);
    let mp = out_dir.join(format!("{slug}_{date}.md"));
    std::fs::write(&mp, md)?;
    eprintln!("memcal: wrote {} and {}", jp.display(), mp.display());
    Ok(())
}

/// Issue / math pipe counters recorded for every pipe case (driver::PIPE_METRICS).
const PIPE_COUNTERS: &[&str] = &[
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
];

/// Nsight counter of a pipe case's target (workload "pipes" `expected_level`).
fn pipe_metric(target: &str) -> Option<&'static str> {
    Some(match target {
        "FMA" => "SM FMA Pipe Throughput",
        "FMAHeavy" => "SM FMAHeavy Pipe Throughput",
        "ALU" => "SM ALU Pipe Throughput",
        "XU" => "SM XU Pipe Throughput",
        "Uniform" => "SM Uniform Pipe Active",
        "ALU 64-bit" => "SM ALU 64-bit Pipe Throughput",
        "Issue" => "SM Issue Stage Throughput",
        _ => return None,
    })
}

/// The SASS a pipe case is written to produce (shaders/pipe.comp); the instruction mix checks the count.
fn expected_sass(access: &str) -> &'static str {
    match access {
        "pipe_ffma" => "FFMA",
        "pipe_imad" => "IMAD",
        "pipe_iadd3" => "IADD3",
        "pipe_lop3" => "LOP3",
        "pipe_fmnmx" => "FMNMX",
        "pipe_rsq" => "MUFU.RSQ",
        "pipe_ex2" => "MUFU.EX2",
        "pipe_uniform" => "UIADD3",
        "pipe_i64" => "IADD3 + IADD3.X (64-bit add)",
        "pipe_f64mnmx" => "DMNMX",
        "pipe_mix" => "FFMA + IADD3",
        _ => "",
    }
}

/// Static instruction categories of a pipe kernel build: (family, operation, pipe) id -> count.
fn mix_categories(mixes: &BTreeMap<String, Value>, access: &str, unroll: u32) -> Option<BTreeMap<(i64, i64, i64), f64>> {
    let m = mixes.get(&format!("memcal_{access}_u{unroll}"))?;
    let mut out = BTreeMap::new();
    for r in m["records"].as_array()? {
        let k = (r["family"].as_i64().unwrap_or(-1), r["operation"].as_i64().unwrap_or(-1), r["pipe"].as_i64().unwrap_or(-1));
        *out.entry(k).or_insert(0.0) += r["count"].as_f64().unwrap_or(0.0);
    }
    Some(out)
}

/// SASS instructions per source operation of a pipe kernel: the static instruction mix of its unroll-32 build
/// minus its unroll-16 build is the code of exactly 128 operations per thread (prologue and epilogue cancel).
/// `target_per_op`: the categories on the pipe of the largest category (Nsight's numeric pipe id);
/// `total_per_op`: every category. Null when a mix is missing.
fn pipe_sass_per_op(mixes: &BTreeMap<String, Value>, access: &str) -> Value {
    let (Some(a), Some(b)) = (mix_categories(mixes, access, 16), mix_categories(mixes, access, 32)) else { return Value::Null };
    let mut keys: Vec<(i64, i64, i64)> = a.keys().chain(b.keys()).copied().collect();
    keys.sort();
    keys.dedup();
    let mut diff: Vec<((i64, i64, i64), f64)> = keys
        .into_iter()
        .map(|k| (k, (b.get(&k).copied().unwrap_or(0.0) - a.get(&k).copied().unwrap_or(0.0)) / 128.0))
        .filter(|(_, d)| d.abs() > 1e-9)
        .collect();
    diff.sort_by(|x, y| y.1.total_cmp(&x.1));
    let Some(&((_, _, pipe), _)) = diff.first() else { return Value::Null };
    let target: f64 = diff.iter().filter(|((_, _, p), d)| *p == pipe && *d > 0.0).map(|(_, d)| d).sum();
    let total: f64 = diff.iter().filter(|(_, d)| *d > 0.0).map(|(_, d)| d).sum();
    let static_total = |u: u32| mixes.get(&format!("memcal_{access}_u{u}")).map_or(Value::Null, |m| m["summary"]["total_instruction_count"].clone());
    json!({
        "target_per_op": target, "total_per_op": total, "pipe_id": pipe,
        "categories": diff.iter().map(|((f, o, p), d)| json!({"family": f, "operation": o, "pipe": p, "per_op": d})).collect::<Vec<_>>(),
        "static_total_u16": static_total(16), "static_total_u32": static_total(32),
    })
}

/// Published Blackwell microbenchmarks the references are compared with (per clock, so clock-independent).
fn published_numbers() -> Value {
    json!([
        {"source": "Chips and Cheese, RTX PRO 6000 Blackwell (GB202, same die)", "url": "https://old.chipsandcheese.com/?p=36790",
         "unit": "L1 (global loads)", "bytes_per_clk_per_sm": 117.6, "note": "global loads; 126 B/clk/SM for a mixed load test"},
        {"source": "Chips and Cheese, RTX PRO 6000 Blackwell (GB202, same die)", "url": "https://old.chipsandcheese.com/?p=36790",
         "unit": "Shared memory", "bytes_per_clk_per_sm": 127.0},
        {"source": "Chips and Cheese, RTX PRO 6000 Blackwell (GB202, same die)", "url": "https://old.chipsandcheese.com/?p=36790",
         "unit": "Texture bilinear L1", "texels_per_clk_per_sm": 4.0},
        {"source": "arXiv 2507.10789 (RTX 5080, GB203)", "url": "https://arxiv.org/abs/2507.10789",
         "unit": "latency", "note": "L2 ~358-365 cycles, shared ~21-28 cycles: matches this calibration's latency"},
    ])
}

fn method_notes() -> Value {
    json!({
        "latency": "single thread dependent pointer chase over a Sattolo random cycle, nodes on distinct 128 B lines (64 B for constants), \
                    1 ms per dispatch, warm-up: L2 streamed by a many-warp pre-dispatch, L1 filled by the measuring workgroup in parallel \
                    before the timed chase (<= 256 KB). Cold: L2 evicted by streaming 256 MB, chain segment never visited before.",
        "latency_counter": "Nsight 'SM Inst. Latency per ... Read' = issue-to-data cycles of the load instruction (SM cycles) over the action.",
        "shader_clock": "clockARB() around the chase / iterations: load latency plus the dependent address arithmetic of each step \
                         (constant offset vs the counter).",
        "ns": "cycles / per-action GPC Frequency.",
        "bandwidth": "requested bytes (shader) / Nsight action duration; Nsight %-of-peak and GB/s counters as reported for the action. \
                      Global-load cases with shared / local traffic (register spills) are marked `excluded` and are not references. \
                      Level per case from the counters (L1 hit rate >= 90 % = L1, DRAM reads >= 50 % of the requested bytes = VRAM, else L2). \
                      The reference per unit (calibration.bandwidth_reference) is the case with the highest median requested GB/s at that level.",
        "separators": "every measured dispatch is surrounded by ~40 us memory-idle spin dispatches so PM samples at the boundaries see no foreign traffic",
    })
}

fn fmt_bytes(b: f64) -> String {
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.0} GB", b / 1024f64.powi(3))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.0} MB", b / 1024f64.powi(2))
    } else {
        format!("{:.0} KB", b / 1024.0)
    }
}

fn f(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_f64).map_or("-".into(), |x| format!("{x:.1}"))
}

/// Like `f`, 3 decimals (instructions per cycle).
fn f3(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_f64).map_or("-".into(), |x| format!("{x:.3}"))
}

fn markdown(r: &Value) -> String {
    let mut s = String::new();
    s += &format!("# Memory calibration: {} ({})\n\n", r["gpu"].as_str().unwrap_or(""), r["created"].as_str().unwrap_or(""));
    s += &format!(
        "Driver {}, Nsight {}, GPU Trace: {} / PM {} MB/s / shader profiler on / {}.\n\n",
        r["driver"].as_str().unwrap_or("?"),
        r["nsight_version"].as_str().unwrap_or("?"),
        r.pointer("/trace_session_settings/Metric Set").and_then(Value::as_str).unwrap_or("?"),
        r.pointer("/capture_settings/pm_bandwidth_limit").and_then(Value::as_u64).unwrap_or(0),
        r.pointer("/trace_session_settings/GPU Clocks").and_then(Value::as_str).unwrap_or("?"),
    );
    let c = &r["clocks"];
    s += &format!(
        "**Clocks** (median over accepted actions): GPC {} MHz (p10 {} / p90 {}), VRAM {} MHz, L2 {} MHz; CUDA context: {}; reference capture: GPC lock (p90 of per-action GPC) {} MHz (median {}, p10 {} under heavy passes), VRAM {} MHz; matches reference: {}.\n\n",
        f(&c["gpc_mhz"], "median"), f(&c["gpc_mhz"], "p10"), f(&c["gpc_mhz"], "p90"), f(&c["vram_mhz"], "median"), f(&c["l2_mhz"], "median"),
        c["cuda_context"], f(&c["reference"]["gpc_mhz"], "p90"), f(&c["reference"]["gpc_mhz"], "median"), f(&c["reference"]["gpc_mhz"], "p10"),
        f(&c["reference"]["vram_mhz"], "median"), c["matches_reference"]
    );
    s += "## Latency per level (Nsight counter, SM cycles)\n\n| access | level | footprint | cycles median [p10, p90] | ns | shader clock cycles | cases | n |\n|---|---|---|---|---|---|---|---|\n";
    if let Some(lat) = r.pointer("/calibration/latency").and_then(Value::as_object) {
        for (access, levels) in lat {
            if let Some(m) = levels.as_object() {
                for (lvl, p) in m {
                    if lvl == "VRAM_span_effect" || lvl == "plateaus" || lvl == "note" {
                        continue;
                    }
                    let lc = &p["latency_cycles"];
                    s += &format!(
                        "| {access} | {lvl} | {}-{} | {} [{}, {}] | {} | {} | {} | {} |\n",
                        fmt_bytes(p["footprint_from_bytes"].as_f64().unwrap_or(0.0)),
                        fmt_bytes(p["footprint_to_bytes"].as_f64().unwrap_or(0.0)),
                        f(lc, "median"), f(lc, "p10"), f(lc, "p90"), f(&p["latency_ns"], "median"), f(&p["shader_clock_cycles"], "median"),
                        p["cases"].as_array().map_or(0, |a| a.len()), lc.get("n").and_then(Value::as_u64).unwrap_or(0)
                    );
                }
                if let Some(cp) = m.get("plateaus").and_then(Value::as_array) {
                    for p in cp {
                        s += &format!(
                            "| {access} | {} | {}-{} | (no counter) | {} | {} | {} | {} |\n",
                            p["level"].as_str().unwrap_or(""),
                            fmt_bytes(p["footprint_from_bytes"].as_f64().unwrap_or(0.0)),
                            fmt_bytes(p["footprint_to_bytes"].as_f64().unwrap_or(0.0)),
                            f(&p["shader_clock_ns"], "median"), f(&p["shader_clock_cycles"], "median"),
                            p["cases"].as_array().map_or(0, |a| a.len()), p["shader_clock_cycles"]["n"]
                        );
                    }
                }
                if let Some(t) = m.get("VRAM_span_effect") {
                    s += &format!(
                        "| {access} | VRAM span {}→{} | | +{:.1} cycles ({:+.1} %) | | | | |\n",
                        fmt_bytes(t["smallest_span_bytes"].as_f64().unwrap_or(0.0)),
                        fmt_bytes(t["largest_span_bytes"].as_f64().unwrap_or(0.0)),
                        t["delta_cycles"].as_f64().unwrap_or(0.0),
                        t["delta_pct"].as_f64().unwrap_or(0.0)
                    );
                }
            }
        }
    }
    s += "\n## Latency sweep (plateau curve)\n\n| access | mode | footprint | level | counter cycles [p10, p90] | shader cycles | L1 hit % | L2 hit % (L1TEX reads) | VRAM B/load | n |\n|---|---|---|---|---|---|---|---|---|---|\n";
    if let Some(cs) = r["cases"].as_object() {
        let mut v: Vec<&Value> = cs.values().filter(|o| o["kind"] == "latency").collect();
        v.sort_by_key(|o| (o["access"].as_str().unwrap_or("").to_string(), o["mode"].as_str().unwrap_or("").to_string(), o["footprint_bytes"].as_u64().unwrap_or(0)));
        for o in v {
            let e = &o["evidence"];
            // L1/L2/VRAM evidence is meaningless for shared-memory and constant chases.
            let na = o["access"] == "shared_ld" || o["access"] == "const_ld";
            let ev = |v: &Value| if na { "-".to_string() } else { f(v, "median") };
            s += &format!(
                "| {} | {} | {} | {} | {} [{}, {}]{} | {} | {} | {} | {} | {} |\n",
                o["access"].as_str().unwrap_or(""), o["mode"].as_str().unwrap_or(""), fmt_bytes(o["footprint_bytes"].as_f64().unwrap_or(0.0)),
                o["level"].as_str().unwrap_or(""), f(&o["latency_cycles"], "median"), f(&o["latency_cycles"], "p10"), f(&o["latency_cycles"], "p90"),
                if o["spread_flag"] == true { " ⚑" } else { "" },
                f(&o["shader_clock_cycles_per_load"], "median"), ev(&e["l1tex_hit_rate_pct"]), ev(&e["l2_hit_rate_from_l1tex_reads_pct"]),
                ev(&e["vram_read_bytes_per_load_minus_baseline"]), o["n"]
            );
        }
    }
    s += "\n## Bandwidth references (\"achievable full speed\": best sustained case per unit)\n\n| unit | reference case | variant | requested GB/s | B/clk/SM | GPC dip % (median) |\n|---|---|---|---|---|---|\n";
    for u in r.pointer("/calibration/bandwidth_reference").and_then(Value::as_array).cloned().unwrap_or_default() {
        s += &format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            u["unit"].as_str().unwrap_or(""), u["case"].as_str().unwrap_or(""), u["variant"].as_str().unwrap_or(""),
            f(&u["requested_gb_per_s"], "median"), f(&u["requested_bytes_per_gpc_cycle_per_sm"], "median"), f(&u["gpc_dip_pct"], "median")
        );
    }
    if let Some(prev) = r["previous_bandwidth_reference"].as_object() {
        s += &format!(
            "\n### Compared with the previous result ({}) and published numbers\n\n| unit | previous case | previous GB/s | previous B/clk/SM | new GB/s | new B/clk/SM | change |\n|---|---|---|---|---|---|---|\n",
            prev.get("result").and_then(Value::as_str).unwrap_or("?")
        );
        for p in prev.get("references").and_then(Value::as_array).cloned().unwrap_or_default() {
            let new = r.pointer("/calibration/bandwidth_reference").and_then(Value::as_array).and_then(|a| a.iter().find(|u| u["unit"] == p["unit"]).cloned());
            let (ng, nb) = new.as_ref().map_or((f64::NAN, f64::NAN), |u| {
                (med(&u["requested_gb_per_s"]).unwrap_or(f64::NAN), med(&u["requested_bytes_per_gpc_cycle_per_sm"]).unwrap_or(f64::NAN))
            });
            let og = p["requested_gb_per_s"].as_f64().unwrap_or(f64::NAN);
            s += &format!(
                "| {} | {} | {:.1} | {:.1} | {:.1} | {:.1} | {:+.1} % |\n",
                p["unit"].as_str().unwrap_or(""), p["case"].as_str().unwrap_or(""), og,
                p["requested_bytes_per_gpc_cycle_per_sm"].as_f64().unwrap_or(f64::NAN), ng, nb, (ng / og - 1.0) * 100.0
            );
        }
        s += "\nPublished (per clock): ";
        let pubs: Vec<String> = r["published_bandwidth"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|p| {
                let v = p.get("bytes_per_clk_per_sm").map(|x| format!("{x} B/clk/SM")).or_else(|| p.get("texels_per_clk_per_sm").map(|x| format!("{x} texels/clk/SM"))).unwrap_or_default();
                let unit = p["unit"].as_str().unwrap_or("");
                let head = if v.is_empty() { unit.to_string() } else { format!("{unit} {v}") };
                format!("{head} ({}{})", p["source"].as_str().unwrap_or(""), p.get("note").and_then(Value::as_str).map(|n| format!("; {n}")).unwrap_or_default())
            })
            .collect();
        s += &pubs.join("; ");
        s += ".\n";
    }
    s += "\n## Bandwidth cases\n\n| case | level | variant | requested GB/s [p10, p90] | B/clk/SM | GPC dip % | main Nsight % of peak | issue % | LG data % | warps/SM | n |\n|---|---|---|---|---|---|---|---|---|---|---|\n";
    if let Some(cs) = r["cases"].as_object() {
        let mut bw: Vec<&Value> = cs.values().filter(|o| o["kind"] == "bandwidth").collect();
        bw.sort_by_key(|o| (o["group"].as_str().unwrap_or("").to_string(), o["id"].as_str().unwrap_or("").to_string()));
        for o in bw {
            let p = &o["nsight_pct_of_peak"];
            let mut tops: Vec<(String, f64)> = p
                .as_object()
                .map(|m| m.iter().filter_map(|(k, v)| med(v).map(|x| (k.clone(), x))).collect())
                .unwrap_or_default();
            tops.sort_by(|a, b| b.1.total_cmp(&a.1));
            let top: Vec<String> = tops.iter().take(3).map(|(k, v)| format!("{k} {v:.1}%")).collect();
            let d = &o["diagnosis"];
            s += &format!(
                "| {} | {} | {} | {} [{}, {}]{} | {} | {} | {} | {} | {} | {} | {} |\n",
                o["id"].as_str().unwrap_or(""),
                format!("{}{}", o["level"].as_str().unwrap_or(""), if o.get("excluded").is_some() { " (excluded)" } else { "" }),
                o["variant"].as_str().unwrap_or(""),
                f(&o["requested_gb_per_s"], "median"), f(&o["requested_gb_per_s"], "p10"), f(&o["requested_gb_per_s"], "p90"),
                if o["spread_flag"] == true { " ⚑" } else { "" },
                f(&o["requested_bytes_per_gpc_cycle_per_sm"], "median"), f(&o["gpc_dip_pct"], "median"), top.join(", "),
                f(&d["sm_issue_stage_pct"], "median"), f(&d["l1tex_lg_data_stage_pct"], "median"), f(&d["cs_warps_per_sm"], "median"), o["n"]
            );
        }
    }
    if let Some(cs) = r["cases"].as_object() {
        let ex: Vec<String> = cs
            .values()
            .filter_map(|o| Some(format!("- `{}`: {}\n", o["id"].as_str()?, o.get("excluded")?.as_str()?)))
            .collect();
        if !ex.is_empty() {
            s += "\nExcluded from the references:\n\n";
            s += &ex.concat();
        }
    }
    if let Some(pp) = r.pointer("/calibration/pipes").and_then(Value::as_object).filter(|m| !m.is_empty()) {
        s += "\n## Math-pipe peaks (warp instructions per cycle per SM at 100 % of the counter)\n\n";
        s += "| counter | peak [p10, p90] | case | SASS | SASS per op | counter % | measured inst/clk/SM | other cases (peak) |\n|---|---|---|---|---|---|---|---|\n";
        for (metric, p) in pp {
            let others: Vec<String> = p["other_cases"]
                .as_array()
                .map(|a| a.iter().map(|o| format!("{} {:.3}", o["case"].as_str().unwrap_or(""), o["peak_warp_inst_per_clk_per_sm"].as_f64().unwrap_or(f64::NAN))).collect())
                .unwrap_or_default();
            s += &format!(
                "| {metric} | {} [{}, {}] | {} | {} | {} | {} | {} | {} |\n",
                f3(&p["peak_warp_inst_per_clk_per_sm"], "median"), f3(&p["peak_warp_inst_per_clk_per_sm"], "p10"), f3(&p["peak_warp_inst_per_clk_per_sm"], "p90"),
                p["case"].as_str().unwrap_or(""), p["instruction"].as_str().unwrap_or(""),
                p["sass_per_op"]["target_per_op"].as_f64().map_or("?".into(), |x| format!("{x:.3}")),
                f(&p["pct_of_peak"], "median"), f3(&p["target_inst_per_clk_per_sm"], "median"), others.join(", ")
            );
        }
    }
    if let Some(cs) = r["cases"].as_object() {
        let mut pc: Vec<&Value> = cs.values().filter(|o| o["kind"] == "pipe").collect();
        if !pc.is_empty() {
            pc.sort_by_key(|o| o["id"].as_str().unwrap_or("").to_string());
            s += "\n### Pipe cases (counter % of peak, medians)\n\n| case | variant | SASS/op (target, all) | src ops/clk/SM | Issue | FMA | FMAHeavy | ALU | ALU64 | XU | Uniform | peak of target | issue peak est. |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|\n";
            for o in pc {
                let q = |n: &str| f(&o["nsight_pct_of_peak"][n], "median");
                s += &format!(
                    "| {} | {} | {}, {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                    o["id"].as_str().unwrap_or(""), o["variant"].as_str().unwrap_or(""),
                    o["sass_per_op"]["target_per_op"].as_f64().map_or("?".into(), |x| format!("{x:.3}")),
                    o["sass_per_op"]["total_per_op"].as_f64().map_or("?".into(), |x| format!("{x:.3}")),
                    f3(&o["source_ops_per_clk_per_sm"], "median"),
                    q("SM Issue Stage Throughput"), q("SM FMA Pipe Throughput"), q("SM FMAHeavy Pipe Throughput"), q("SM ALU Pipe Throughput"),
                    q("SM ALU 64-bit Pipe Throughput"), q("SM XU Pipe Throughput"), q("SM Uniform Pipe Active"),
                    f3(&o["peak_warp_inst_per_clk_per_sm"], "median"), f3(&o["issue_peak_estimate"], "median"),
                );
            }
        }
    }
    let rr = r["rejected_runs"].as_array().map_or(0, |a| a.len());
    let rm = r["rejected_measurements"].as_array().map_or(0, |a| a.len());
    s += &format!(
        "\n## Rejections\n\n{rr} rejected capture run(s), {rm} rejected measurement(s) (details in the JSON). Flagged spread > {SPREAD_FLAG_PCT} %: {}.\n",
        r["flagged_spread_cases"]
    );
    s
}
