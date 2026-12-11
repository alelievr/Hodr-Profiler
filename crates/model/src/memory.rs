//! Memory analysis (roadmap item 5, docs/MEMORY_ANALYSIS.md): per memory unit (L1TEX global / local, L1TEX texture
//! / surface, groupshared, the L1TEX ↔ L2 links, L2, VRAM) the bytes moved, the throughput **while the unit is
//! active** against the calibrated achievable rate and the share of time it is active; the access patterns the
//! Top-Level Triage counters can show; and the latency per read measured by Nsight against the latency expected
//! from the GPU's calibration (`tools/mem-calibration`), with the extra latency attributed to its likely causes.
//!
//! Everything here is pure: the store reads the per-sample series ([`MEM_INPUTS`]) over a pass or a time range into a
//! [`MemInput`], and [`analyze_memory`] turns them into a [`MemoryAnalysis`]. The calibration of a GPU is loaded
//! from the `memcal` result JSON ([`parse_calibration`]), keyed by GPU name ([`match_calibration`]).
//!
//! Definitions (see the doc for the reasoning and the measurements behind them):
//! - **Active**: a PM sample is active for a unit when the unit's limiting counter is at least [`ACTIVE_PCT`] % of
//!   Nsight's peak in that sample. Share active = active time / scope time (overlap-weighted).
//! - **% of achievable**: the limiting counter's % of Nsight's peak divided by the % the same counter reached in
//!   the calibration's full-speed case for that unit (e.g. VRAM Total Bandwidth 77.1 % when streaming at
//!   1362 GB/s). Both are per elapsed cycle of the unit's own clock, so the ratio holds at any clock.
//! - **Throughput while active** = time-weighted mean of the per-sample % of achievable over the active samples.
//!   A PM sample is ≈ 6 µs: bursts shorter than that are averaged, so this is a lower bound of the burst rate.
//! - **Expected latency per read** = calibration levels weighted by where the reads were served: the L1 hit share
//!   from the hit / miss **bytes**, and the share of L1 misses that went to VRAM from VRAM read bytes / L1 miss
//!   bytes (Nsight's L2 hit rate reads too high under sparse traffic, so it is not used).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{OnceLock, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

// ------------------------------------------------------------------------------------------------
// Calibration
// ------------------------------------------------------------------------------------------------

/// One latency plateau of the calibration (unloaded latency of a level, Nsight counter cycles).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyLevel {
    /// `global_ld`, `global_ld_rw`, `tex_fetch`, `tex_linear`, `tex_nearest`, `shared_ld`, `const_ld`.
    pub access: String,
    /// `L1`, `L2`, `VRAM`, `VRAM+TLB1`, `shared`, `constant`.
    pub level: String,
    /// Nsight "SM Inst. Latency per … Read" (SM cycles), median; `None` when no counter covers the access.
    pub cycles: Option<f64>,
    /// In-shader `clockARB()` cycles (load latency + the dependent address arithmetic).
    pub shader_clock_cycles: Option<f64>,
}

/// One bandwidth case of the calibration ("full speed while accessed").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BandwidthCase {
    pub case: String,
    /// `bw_global_128`, `bw_global_strided`, `bw_shared_128`, `bw_shared_32`, `bw_tex_fetch_rgba32f`, …
    pub access: String,
    /// `L1`, `L2`, `VRAM`, `shared`.
    pub level: String,
    pub conflict_ways: u32,
    /// Bytes the shader requested per second, GB/s (median).
    pub requested_gbs: Option<f64>,
    pub requested_bytes_per_clk_sm: Option<f64>,
    /// Nsight counters' % of peak during the case (median), by metric name.
    pub pct_of_peak: BTreeMap<String, f64>,
    /// Nsight byte counters during the case, GB/s (median), by metric name.
    pub gbs: BTreeMap<String, f64>,
}

/// Measured peak of one SM issue / math pipe counter (`tools/mem-calibration` group "pipes"): the warp
/// instructions per cycle per SM the counter's 100 % stands for. Per cycle, so it holds at any clock.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipePeak {
    /// Nsight metric name ("SM FMA Pipe Throughput", "SM Issue Stage Throughput", …).
    pub metric: String,
    /// Warp instructions per cycle per SM at 100 % (median over the accepted measurements).
    pub peak_ipc: f64,
    /// The calibration case it was measured with ("pipe_ffma").
    pub case: String,
    /// SASS instruction(s) the case saturates the pipe with ("FFMA").
    pub instruction: Option<String>,
}

/// A GPU's memory calibration (`tools/mem-calibration` result).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemCalibration {
    pub gpu: String,
    /// Date of the calibration (UTC, `YYYY-MM-DD`).
    pub created: String,
    /// Result file name.
    pub source: String,
    pub driver: Option<String>,
    pub sm_count: Option<u32>,
    /// Clocks the calibration ran at (medians): GPC (the GPU Trace "Locked to Base" lock), L2, VRAM.
    pub gpc_mhz: Option<f64>,
    pub l2_mhz: Option<f64>,
    pub vram_mhz: Option<f64>,
    /// Tolerances within which a trace's clocks must match (README "Clocks"): GPC 1 %, VRAM 0.5 %.
    pub gpc_tolerance_pct: f64,
    pub vram_tolerance_pct: f64,
    pub latency: Vec<LatencyLevel>,
    pub bandwidth: Vec<BandwidthCase>,
    /// Math-pipe peaks (calibrations from 2026-12-01 on; may be the only content of a pipes-only run).
    #[serde(default)]
    pub pipes: Vec<PipePeak>,
}

fn stat_median(v: Option<&Value>) -> Option<f64> {
    v.and_then(|x| x.get("median")).and_then(Value::as_f64).filter(|x| x.is_finite())
}

/// Parse a `memcal-result/1` JSON (only the fields the profiler uses are read).
pub fn parse_calibration(json: &str, source: &str) -> Result<MemCalibration, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("{source}: not JSON: {e}"))?;
    let gpu = v.get("gpu").and_then(Value::as_str).ok_or_else(|| format!("{source}: no \"gpu\""))?.to_string();
    let cal = v.get("calibration").ok_or_else(|| format!("{source}: no \"calibration\""))?;
    let clocks = v.get("clocks");
    let tol = clocks.and_then(|c| c.get("tolerance_pct"));
    let mut latency = Vec::new();
    if let Some(Value::Object(acc)) = cal.get("latency") {
        for (access, levels) in acc {
            let Value::Object(levels) = levels else { continue };
            for (key, p) in levels {
                // a plateau object's key names the level ("VRAM+TLB1" has level "VRAM" inside); list items carry it
                let mut push = |p: &Value| {
                    let level = if key == "plateaus" { p.get("level").and_then(Value::as_str) } else { Some(key.as_str()) };
                    if let Some(level) = level.filter(|_| p.get("level").is_some()) {
                        latency.push(LatencyLevel {
                            access: access.clone(),
                            level: level.to_string(),
                            cycles: stat_median(p.get("latency_cycles")),
                            shader_clock_cycles: stat_median(p.get("shader_clock_cycles")),
                        });
                    }
                };
                match p {
                    Value::Array(list) if key == "plateaus" => list.iter().for_each(&mut push),
                    Value::Object(_) if !key.contains("span_effect") => push(p),
                    _ => {}
                }
            }
        }
    }
    let mut bandwidth = Vec::new();
    if let Some(Value::Object(cases)) = cal.get("bandwidth") {
        // Cases the calibration excluded from the references (e.g. a kernel that spills registers) are kept in the
        // file for comparison but are not full-speed cases.
        for (name, c) in cases.iter().filter(|(_, c)| c.get("excluded").is_none_or(Value::is_null)) {
            let map = |k: &str| -> BTreeMap<String, f64> {
                match c.get(k) {
                    Some(Value::Object(m)) => m.iter().filter_map(|(n, s)| stat_median(Some(s)).map(|x| (n.clone(), x))).collect(),
                    _ => BTreeMap::new(),
                }
            };
            bandwidth.push(BandwidthCase {
                case: name.clone(),
                access: c.get("access").and_then(Value::as_str).unwrap_or("").to_string(),
                level: c.get("level").and_then(Value::as_str).unwrap_or("").to_string(),
                conflict_ways: c.get("bank_conflict_ways").and_then(Value::as_u64).unwrap_or(0) as u32,
                requested_gbs: stat_median(c.get("requested_gb_per_s")),
                requested_bytes_per_clk_sm: stat_median(c.get("requested_bytes_per_gpc_cycle_per_sm")),
                pct_of_peak: map("nsight_pct_of_peak"),
                gbs: map("nsight_gb_per_s"),
            });
        }
    }
    let mut pipes = Vec::new();
    if let Some(Value::Object(m)) = cal.get("pipes") {
        for (metric, p) in m {
            let Some(peak_ipc) = stat_median(p.get("peak_warp_inst_per_clk_per_sm")).filter(|x| *x > 0.0) else { continue };
            pipes.push(PipePeak {
                metric: metric.clone(),
                peak_ipc,
                case: p.get("case").and_then(Value::as_str).unwrap_or("").to_string(),
                instruction: p.get("instruction").and_then(Value::as_str).map(str::to_string),
            });
        }
    }
    if latency.is_empty() && bandwidth.is_empty() && pipes.is_empty() {
        return Err(format!("{source}: no latency, bandwidth or pipe results"));
    }
    Ok(MemCalibration {
        gpu,
        created: v.get("created").and_then(Value::as_str).unwrap_or("").to_string(),
        source: source.to_string(),
        driver: v.get("driver").and_then(Value::as_str).map(str::to_string),
        sm_count: v.get("device").and_then(|d| d.get("sm_count")).and_then(Value::as_u64).map(|x| x as u32),
        gpc_mhz: stat_median(clocks.and_then(|c| c.get("gpc_mhz"))),
        l2_mhz: stat_median(clocks.and_then(|c| c.get("l2_mhz"))),
        vram_mhz: stat_median(clocks.and_then(|c| c.get("vram_mhz"))),
        gpc_tolerance_pct: tol.and_then(|t| t.get("gpc_vs_reference")).and_then(Value::as_f64).unwrap_or(1.0),
        vram_tolerance_pct: tol.and_then(|t| t.get("vram_vs_reference")).and_then(Value::as_f64).unwrap_or(0.5),
        latency,
        bandwidth,
        pipes,
    })
}

impl MemCalibration {
    /// Has memory results (latency or bandwidth); a pipes-only calibration has none.
    pub fn has_memory(&self) -> bool {
        !self.latency.is_empty() || !self.bandwidth.is_empty()
    }

    /// Measured peak of a pipe metric, by Nsight metric name.
    pub fn pipe_peak(&self, metric: &str) -> Option<&PipePeak> {
        self.pipes.iter().find(|p| p.metric == metric)
    }

    /// Unloaded latency of `access` at `level`, cycles.
    pub fn latency(&self, access: &str, level: &str) -> Option<f64> {
        self.latency.iter().find(|l| l.access == access && l.level == level).and_then(|l| l.cycles)
    }

    fn cases(&self, access_prefix: &str, level: &str) -> std::vec::IntoIter<&BandwidthCase> {
        self.bandwidth.iter().filter(|c| c.access.starts_with(access_prefix) && (level.is_empty() || c.level == level)).collect::<Vec<_>>().into_iter()
    }

    /// The % of Nsight's peak `counter` reached at full speed: its highest median over the cases of that access
    /// and level (e.g. "VRAM Total Bandwidth", any access, level VRAM → 77.1). A calibration without the
    /// Local+Global data-stage counter (before 2026-11-20) answers for it with the whole LSU data stage.
    pub fn full_speed_pct(&self, counter: &str, access_prefix: &str, level: &str) -> Option<f64> {
        let max = |name: &str| self.cases(access_prefix, level).filter_map(|c| c.pct_of_peak.get(name).copied()).filter(|x| *x > 1.0).reduce(f64::max);
        max(counter).or_else(|| (counter == LG_DATA_STAGE).then(|| max("L1TEX LSU Data-Stage Throughput")).flatten())
    }

    /// Nsight byte counter `counter` at full speed (GB/s at the calibration clocks) and the case.
    pub fn full_speed_gbs(&self, counter: &str, access_prefix: &str, level: &str) -> Option<(f64, &str)> {
        self.cases(access_prefix, level)
            .filter_map(|c| c.gbs.get(counter).map(|g| (*g, c.case.as_str())))
            .filter(|x| x.0 > 0.0)
            .reduce(|a, b| if b.0 > a.0 { b } else { a })
    }

    /// The fastest case of that access and level by requested bytes.
    pub fn fastest_case(&self, access_prefix: &str, level: &str) -> Option<&BandwidthCase> {
        self.cases(access_prefix, level).filter(|c| c.requested_gbs.is_some()).reduce(|a, b| if b.requested_gbs > a.requested_gbs { b } else { a })
    }

    /// Filter-stage / data-stage ratio of the point-sampled (fetch) and bilinear texture cases at L1.
    pub fn filter_ratios(&self) -> (f64, f64) {
        let r = |prefix: &str| {
            self.cases(prefix, "L1")
                .filter_map(|c| {
                    let d = c.pct_of_peak.get("L1TEX Texture Data-Stage Throughput")?;
                    let f = c.pct_of_peak.get("L1TEX Texture Filter-Stage Throughput")?;
                    (*d > 1.0).then(|| f / d)
                })
                .next()
        };
        let point = r("bw_tex_fetch").unwrap_or(0.25);
        let bilinear = r("bw_tex_linear").unwrap_or(1.0);
        if bilinear > point + 0.1 { (point, bilinear) } else { (0.25, 1.0) }
    }
}

/// GPU name as compared: upper case, single spaces.
pub fn norm_gpu_name(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_uppercase()
}

include!(concat!(env!("OUT_DIR"), "/builtin_calibrations.rs"));

fn registry() -> &'static RwLock<Vec<MemCalibration>> {
    static R: OnceLock<RwLock<Vec<MemCalibration>>> = OnceLock::new();
    R.get_or_init(|| {
        let mut v = Vec::new();
        for (name, json) in BUILTIN_CALIBRATIONS {
            match parse_calibration(json, name) {
                Ok(c) => v.push(c),
                Err(e) => eprintln!("memory calibration {name} ignored: {e}"),
            }
        }
        RwLock::new(v)
    })
}

/// Every known calibration: the ones built in, plus those added with [`register_calibration_dir`].
pub fn calibrations() -> Vec<MemCalibration> {
    registry().read().map(|r| r.clone()).unwrap_or_default()
}

/// Add the `*.json` calibration results of a directory (a later `memcal calibrate` run). A file whose GPU and date
/// equal a known calibration replaces it. Returns the number of files read; bad files are skipped with a message.
pub fn register_calibration_dir(dir: &Path) -> (usize, Vec<String>) {
    let mut errors = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return (0, errors) };
    let mut found = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("calibration.json").to_string();
        match std::fs::read_to_string(&p).map_err(|e| e.to_string()).and_then(|s| parse_calibration(&s, &name)) {
            Ok(c) => found.push(c),
            Err(e) => errors.push(e),
        }
    }
    let n = found.len();
    if let Ok(mut r) = registry().write() {
        for c in found {
            r.retain(|x| !(norm_gpu_name(&x.gpu) == norm_gpu_name(&c.gpu) && x.created == c.created));
            r.push(c);
        }
    }
    (n, errors)
}

/// Clocks of a trace, compared with a calibration's.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TraceClocks {
    /// The GPC clock lock: p90 of the stored GPC Frequency samples with SM activity (heavy passes dip below it).
    pub gpc_lock_mhz: Option<f64>,
    /// Median VRAM Frequency.
    pub vram_mhz: Option<f64>,
}

/// The calibration to apply to a trace of `gpu`: same GPU name; among those, the newest whose clocks match the
/// trace's within its tolerances (clocks the trace does not have are not checked). `Err` says why none applies.
pub fn match_calibration<'a>(cals: &'a [MemCalibration], gpu: Option<&str>, clocks: TraceClocks) -> Result<&'a MemCalibration, String> {
    let Some(gpu) = gpu.filter(|g| !g.trim().is_empty()) else {
        return Err("The trace does not name its GPU, so no memory calibration can be matched.".into());
    };
    let want = norm_gpu_name(gpu);
    let mut same: Vec<&MemCalibration> = cals.iter().filter(|c| c.has_memory() && norm_gpu_name(&c.gpu) == want).collect();
    if same.is_empty() {
        let known: Vec<&str> = cals.iter().filter(|c| c.has_memory()).map(|c| c.gpu.as_str()).collect();
        return Err(format!(
            "No memory calibration for {gpu} (calibrated: {}). Run tools/mem-calibration (`memcal calibrate`) on this GPU to add one; \
             until then bytes, active time, hit rates and measured latencies are shown without expected values.",
            if known.is_empty() { "none".to_string() } else { known.join(", ") }
        ));
    }
    same.sort_by(|a, b| b.created.cmp(&a.created));
    let off = |trace: Option<f64>, cal: Option<f64>| match (trace, cal) {
        (Some(t), Some(c)) if c > 0.0 => Some((t / c - 1.0) * 100.0),
        _ => None,
    };
    let mut why = Vec::new();
    for c in &same {
        let g = off(clocks.gpc_lock_mhz, c.gpc_mhz);
        let v = off(clocks.vram_mhz, c.vram_mhz);
        let g_ok = g.is_none_or(|x| x.abs() <= c.gpc_tolerance_pct);
        let v_ok = v.is_none_or(|x| x.abs() <= c.vram_tolerance_pct);
        if g_ok && v_ok {
            return Ok(c);
        }
        why.push(format!(
            "{} ({}): GPC {:.1} MHz vs the trace's {:.1} MHz (±{}%), VRAM {:.1} MHz vs {:.1} MHz (±{}%)",
            c.source,
            c.created,
            c.gpc_mhz.unwrap_or(f64::NAN),
            clocks.gpc_lock_mhz.unwrap_or(f64::NAN),
            c.gpc_tolerance_pct,
            c.vram_mhz.unwrap_or(f64::NAN),
            clocks.vram_mhz.unwrap_or(f64::NAN),
            c.vram_tolerance_pct
        ));
    }
    Err(format!(
        "The {gpu} calibration ran at other clocks, so it is not applied (latencies in cycles and full-speed rates depend on them): {}. \
         Calibrate with the trace's clock setting (GPU Trace locks the GPC clock to base; a CUDA context lowers the VRAM clock).",
        why.join("; ")
    ))
}

/// The math-pipe peaks of `gpu`: the newest calibration of that GPU with pipe results. Peaks are instructions per
/// cycle, so unlike the memory rule the clocks are not compared.
pub fn match_pipe_calibration<'a>(cals: &'a [MemCalibration], gpu: Option<&str>) -> Option<&'a MemCalibration> {
    let want = norm_gpu_name(gpu.filter(|g| !g.trim().is_empty())?);
    cals.iter().filter(|c| !c.pipes.is_empty() && norm_gpu_name(&c.gpu) == want).max_by(|a, b| a.created.cmp(&b.created))
}

// ------------------------------------------------------------------------------------------------
// Inputs
// ------------------------------------------------------------------------------------------------

/// A sample is active for a unit when its limiting counter is at least this % of Nsight's peak.
pub const ACTIVE_PCT: f64 = 5.0;
/// "Full speed when accessed": the time-weighted mean while active is at least this share of the achievable rate.
pub const FULL_SPEED_SHARE: f64 = 0.85;
/// Below this share of the achievable rate while active, a unit is "well below full speed".
pub const LOW_SPEED_SHARE: f64 = 0.40;
/// Utilisation cap of the queueing weights (ρ / (1 − ρ) diverges at 1).
pub const RHO_CAP: f64 = 0.95;
/// A latency within this factor of the expected one is "as expected".
pub const LATENCY_OK_RATIO: f64 = 1.15;
/// Above this factor the latency is "high" (between the two: "elevated").
pub const LATENCY_HIGH_RATIO: f64 = 1.5;
/// Bank conflicts per shared request above which the access pattern is flagged.
pub const BANK_CONFLICT_WARN: f64 = 0.25;

/// One per-sample input of the analysis: a catalog metric and the sub-metric used (`""` = the base, sub-metric 0;
/// else a derived sub-metric by its catalog name, e.g. "Bytes").
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemInputDef {
    pub metric: &'static str,
    pub sub: &'static str,
}

const fn mi(metric: &'static str, sub: &'static str) -> MemInputDef {
    MemInputDef { metric, sub }
}

/// Indices into [`MEM_INPUTS`] / [`MemInput::cols`].
pub mod slot {
    pub const GPC_MHZ: usize = 0;
    pub const LTS_MHZ: usize = 1;
    pub const DRAM_MHZ: usize = 2;
    pub const L1_THR: usize = 3;
    pub const LSU_DATA: usize = 4;
    pub const LG_DATA: usize = 5;
    pub const TEX_DATA: usize = 6;
    pub const TEX_FILTER: usize = 7;
    pub const SHARED_PCT: usize = 8;
    pub const SHARED_BYTES: usize = 9;
    pub const SHARED_READ_BYTES: usize = 10;
    pub const SHARED_CONFLICT_BYTES: usize = 11;
    pub const BANK_LD: usize = 12;
    pub const BANK_ST: usize = 13;
    pub const BANK_ATOM: usize = 14;
    pub const TAG_BYTES: usize = 15;
    pub const L1_MISS_BYTES: usize = 16;
    pub const GLOBAL_BYTES: usize = 17;
    pub const LOCAL_BYTES: usize = 18;
    pub const TEXTURE_BYTES: usize = 19;
    pub const SURFACE_BYTES: usize = 20;
    pub const GLD_HIT: usize = 21;
    pub const GLD_MISS: usize = 22;
    pub const LLD_HIT: usize = 23;
    pub const LLD_MISS: usize = 24;
    pub const LST_HIT: usize = 25;
    pub const LST_MISS: usize = 26;
    pub const TEX_HIT: usize = 27;
    pub const TEX_MISS: usize = 28;
    pub const TLD_HIT: usize = 29;
    pub const TLD_MISS: usize = 30;
    pub const SLD_HIT: usize = 31;
    pub const SLD_MISS: usize = 32;
    pub const L1_XBAR: usize = 33;
    pub const XBAR_L1: usize = 34;
    pub const L2_XBAR: usize = 35;
    pub const XBAR_L2: usize = 36;
    pub const L2_THR: usize = 37;
    pub const L2_BYTES: usize = 38;
    pub const L2_MISS_BYTES: usize = 39;
    pub const L2_FROM_L1_BYTES: usize = 40;
    pub const L2_HIT_L1_READS: usize = 41;
    pub const VRAM_PCT: usize = 42;
    pub const VRAM_BYTES: usize = 43;
    pub const VRAM_READ_BYTES: usize = 44;
    pub const VRAM_WRITE_BYTES: usize = 45;
    pub const LAT_LG: usize = 46;
    pub const LAT_SHARED: usize = 47;
    pub const LAT_TEX: usize = 48;
    pub const ST_LONGSB: usize = 49;
    pub const ST_SHORTSB: usize = 50;
    pub const ST_LG: usize = 51;
    pub const ST_TEX: usize = 52;
    pub const ST_MIO: usize = 53;
    pub const TSL1_HIT: usize = 54;
    pub const TSL1_STALL: usize = 55;
    pub const Q32: usize = 56;
    pub const Q64: usize = 57;
    pub const Q96: usize = 58;
    pub const QMIP0: usize = 59;
    pub const QMIP1: usize = 60;
    pub const QMIP2: usize = 61;
    pub const Q2DMIP: usize = 62;
    pub const Q2D: usize = 63;
    pub const Q3D: usize = 64;
    pub const QCUBE: usize = 65;
    pub const Q1D: usize = 66;
    pub const Q1DBUF: usize = 67;
    pub const COUNT: usize = 68;
}

/// The series the analysis reads, by slot (catalog names of the Blackwell Top-Level Triage set).
pub const MEM_INPUTS: [MemInputDef; slot::COUNT] = [
    mi("GPC Frequency", ""),
    mi("VidL2 Frequency", ""),
    mi("VRAM Frequency", ""),
    mi("L1TEX Throughput", ""),
    mi("L1TEX LSU Data-Stage Throughput", ""),
    mi("L1TEX Local+Global Data-Stage Throughput", ""),
    mi("L1TEX Texture Data-Stage Throughput", ""),
    mi("L1TEX Texture Filter-Stage Throughput", ""),
    mi("L1TEX Shared Memory Bandwidth", ""),
    mi("L1TEX Shared Memory Bandwidth", "Bytes"),
    mi("SM Shared Read Bandwidth", "Bytes"),
    mi("SM Shared Bank Conflict Read Imputed Bandwidth", "Bytes"),
    mi("SM Shared Bank Conflict Ratio for Reads", ""),
    mi("SM Shared Bank Conflict Ratio for Writes", ""),
    mi("SM Shared Bank Conflict Ratio for Atomics", ""),
    mi("L1TEX Tag-Stage Bandwidth", "Bytes"),
    mi("L1TEX Tag-Stage Bandwidth (miss)", "Bytes"),
    mi("SM Bandwidth to Global Memory", "Bytes"),
    mi("SM Bandwidth to Local Memory", "Bytes"),
    mi("SM Bandwidth to Texture Memory", "Bytes"),
    mi("SM Bandwidth to Surface Memory", "Bytes"),
    mi("L1TEX Global Load Hit Bytes", "Bytes"),
    mi("L1TEX Global Load Miss Bytes", "Bytes"),
    mi("L1TEX Local Load Hit Bytes", "Bytes"),
    mi("L1TEX Local Load Miss Bytes", "Bytes"),
    mi("L1TEX Local Store Hit Bytes", "Bytes"),
    mi("L1TEX Local Store Miss Bytes", "Bytes"),
    mi("L1TEX Texture Fetch Hit Bytes", "Bytes"),
    mi("L1TEX Texture Fetch Miss Bytes", "Bytes"),
    mi("L1TEX Texture Load Hit Bytes", "Bytes"),
    mi("L1TEX Texture Load Miss Bytes", "Bytes"),
    mi("L1TEX Surface Load Hit Bytes", "Bytes"),
    mi("L1TEX Surface Load Miss Bytes", "Bytes"),
    mi("L1TEX-to-XBAR Cycles Active", ""),
    mi("XBAR-to-L1TEX Sectors", ""),
    mi("VidL2-to-XBAR Active", ""),
    mi("XBAR-to-VidL2 Active", ""),
    mi("VidL2 Throughput", ""),
    mi("VidL2 Sectors", "Bytes"),
    mi("VidL2 Miss Bandwidth", "Bytes"),
    mi("VidL2 Total from L1TEX", "Bytes"),
    mi("VidL2 Sector Hit-Rate from L1TEX Reads", ""),
    mi("VRAM Total Bandwidth", ""),
    mi("VRAM Total Bandwidth", "Bytes"),
    mi("VRAM Read Bandwidth", "Bytes"),
    mi("VRAM Write Bandwidth", "Bytes"),
    mi("SM Inst. Latency per Local/Global Read", ""),
    mi("SM Inst. Latency per Shared Memory Read", ""),
    mi("SM Inst. Latency per Texture/Surface Read", ""),
    mi("Stalled on Long Scoreboard", ""),
    mi("Stalled on Short Scoreboard", ""),
    mi("Stalled on LG Throttle", ""),
    mi("Stalled on Tex Throttle", ""),
    mi("Stalled on MIO Throttle", ""),
    mi("TSL1 Hit-Rate", ""),
    mi("TEX Stalled on Descriptor Cache Miss", ""),
    mi("L1TEX Texture Quads 32-bit", "Quads"),
    mi("L1TEX Texture Quads 64-bit and 128-bit", "Quads"),
    mi("L1TEX Texture Quads 96-bit", "Quads"),
    mi("L1TEX Texture Quads Mip-Level 0", "Quads"),
    mi("L1TEX Texture Quads Mip-Level 1", "Quads"),
    mi("L1TEX Texture Quads Mip-Level 2+", "Quads"),
    mi("L1TEX Texture Quads 2D-Mip-Mapped Texture", "Quads"),
    mi("L1TEX Texture Quads 2D Texture", "Quads"),
    mi("L1TEX Texture Quads 3D Texture", "Quads"),
    mi("L1TEX Texture Quads Cubemap Texture", "Quads"),
    mi("L1TEX Texture Quads 1D-Texture", "Quads"),
    mi("L1TEX Texture Quads 1D-Buffer", "Quads"),
];

/// The per-sample series of a scope (a pass over a frame range, or a time range).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MemInput {
    /// Per PM sample overlapping the scope: `(start_ns, end_ns, overlap_ns)` (overlap with the pass instances or
    /// the range).
    pub samples: Vec<(f64, f64, f64)>,
    /// Per slot of [`MEM_INPUTS`], one value per sample: counts for "Bytes" / "Quads" sub-metrics (per sample),
    /// the base value otherwise. NaN = not stored or no data; an empty column = the metric is not in the catalog.
    pub cols: Vec<Vec<f64>>,
    /// Scope time covered by stored samples of the key series, ns.
    pub stored_ns: f64,
}

impl MemInput {
    #[inline]
    pub fn v(&self, s: usize, k: usize) -> f64 {
        self.cols.get(s).and_then(|c| c.get(k)).copied().unwrap_or(f64::NAN)
    }

    pub fn has(&self, s: usize) -> bool {
        self.cols.get(s).is_some_and(|c| !c.is_empty())
    }

    /// Share of sample `k` inside the scope.
    #[inline]
    fn frac(&self, k: usize) -> f64 {
        let (s, e, ov) = self.samples[k];
        if e > s { (ov / (e - s)).clamp(0.0, 1.0) } else { 0.0 }
    }

    /// Sum of finite values of the slots in sample `k` (NaN when none is finite).
    #[inline]
    fn sum(&self, slots: &[usize], k: usize) -> f64 {
        let mut t = f64::NAN;
        for &s in slots {
            let x = self.v(s, k);
            if x.is_finite() {
                t = if t.is_finite() { t + x } else { x };
            }
        }
        t
    }
}

// ------------------------------------------------------------------------------------------------
// Units
// ------------------------------------------------------------------------------------------------

/// A unit's limiting counter and the calibration case it is compared with (`counter` empty = not calibrated: the
/// full speed is Nsight's peak).
#[derive(Debug, Clone, Copy)]
struct Limiter {
    slot: usize,
    counter: &'static str,
    access: &'static str,
    level: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Dom {
    Gpc,
    Lts,
    Dram,
}

#[derive(Debug, Clone, Copy)]
struct UnitDef {
    id: &'static str,
    label: &'static str,
    bytes: &'static [usize],
    /// (label, slots) of the byte split shown under the unit.
    split: &'static [(&'static str, &'static [usize])],
    limiters: &'static [Limiter],
    /// Nsight byte counter of the calibration's full-speed case (achievable GB/s), access, level.
    gbs: Option<(&'static str, &'static str, &'static str)>,
    /// Requested-bytes full speed shown to the user (access, level, per SM-clock?).
    requested: Option<(&'static str, &'static str, bool)>,
    dom: Dom,
    what: &'static str,
}

/// The L1TEX local + global data stage (what global loads use; the LSU data stage also counts shared memory).
const LG_DATA_STAGE: &str = "L1TEX Local+Global Data-Stage Throughput";

const fn lim(slot: usize, counter: &'static str, access: &'static str, level: &'static str) -> Limiter {
    Limiter { slot, counter, access, level }
}

use slot::*;

const UNITS: &[UnitDef] = &[
    UnitDef {
        id: "l1_lsu",
        label: "L1TEX · global / local",
        bytes: &[GLOBAL_BYTES, LOCAL_BYTES],
        split: &[("global", &[GLOBAL_BYTES]), ("local", &[LOCAL_BYTES])],
        limiters: &[lim(LG_DATA, LG_DATA_STAGE, "bw_global", "L1")],
        gbs: Some(("L1TEX Tag-Stage Bandwidth", "bw_global", "L1")),
        requested: Some(("bw_global", "L1", true)),
        dom: Dom::Gpc,
        what: "the L1TEX local + global data stage (LSU loads and stores)",
    },
    UnitDef {
        id: "l1_tex",
        label: "L1TEX · texture / surface",
        bytes: &[TEXTURE_BYTES, SURFACE_BYTES],
        split: &[("texture", &[TEXTURE_BYTES]), ("surface", &[SURFACE_BYTES])],
        limiters: &[
            lim(TEX_DATA, "L1TEX Texture Data-Stage Throughput", "bw_tex", "L1"),
            lim(TEX_FILTER, "L1TEX Texture Filter-Stage Throughput", "bw_tex", "L1"),
        ],
        gbs: None,
        requested: None,
        dom: Dom::Gpc,
        what: "the L1TEX texture data and filter stages",
    },
    UnitDef {
        id: "shared",
        label: "Groupshared (L1TEX shared memory)",
        bytes: &[SHARED_BYTES],
        split: &[("useful reads", &[SHARED_READ_BYTES])],
        limiters: &[lim(SHARED_PCT, "L1TEX Shared Memory Bandwidth", "bw_shared", "shared")],
        gbs: Some(("L1TEX Shared Memory Bandwidth", "bw_shared", "shared")),
        requested: Some(("bw_shared", "shared", true)),
        dom: Dom::Gpc,
        what: "the L1TEX shared-memory data pipe",
    },
    UnitDef {
        id: "l1_xbar",
        label: "L1TEX ↔ XBAR links",
        bytes: &[L1_MISS_BYTES],
        split: &[],
        limiters: &[lim(L1_XBAR, "", "", ""), lim(XBAR_L1, "", "", "")],
        gbs: None,
        requested: None,
        dom: Dom::Gpc,
        what: "the L1TEX → XBAR request link and the XBAR → L1TEX return link (bytes = L1 misses)",
    },
    UnitDef {
        id: "l2",
        label: "L2 (VidL2)",
        bytes: &[L2_BYTES],
        split: &[("from L1TEX", &[L2_FROM_L1_BYTES]), ("misses", &[L2_MISS_BYTES])],
        limiters: &[lim(L2_THR, "VidL2 Throughput", "", "L2")],
        gbs: Some(("VidL2 Sectors", "", "L2")),
        requested: Some(("bw_global", "L2", false)),
        dom: Dom::Lts,
        what: "the L2 slices (VidL2 Throughput: the busiest L2 sub-unit)",
    },
    UnitDef {
        id: "l2_xbar",
        label: "XBAR ↔ L2 links",
        bytes: &[],
        split: &[],
        limiters: &[lim(L2_XBAR, "", "", ""), lim(XBAR_L2, "", "", "")],
        gbs: None,
        requested: None,
        dom: Dom::Lts,
        what: "the L2 → XBAR and XBAR → L2 links",
    },
    UnitDef {
        id: "vram",
        label: "VRAM",
        bytes: &[VRAM_BYTES],
        split: &[("read", &[VRAM_READ_BYTES]), ("write", &[VRAM_WRITE_BYTES])],
        limiters: &[lim(VRAM_PCT, "VRAM Total Bandwidth", "", "VRAM")],
        gbs: Some(("VRAM Read Bandwidth", "", "VRAM")),
        requested: Some(("bw_global", "VRAM", false)),
        dom: Dom::Dram,
        what: "the VRAM interface",
    },
];

/// The overall L1TEX limiter (shared by the LSU and texture paths: tag stage, data SRAM, miss processing).
const L1_ALL: Limiter = lim(L1_THR, "L1TEX Throughput", "", "L1");

/// Full speed of each limiter: the calibrated % of Nsight's peak, else 100 (Nsight's peak).
fn full_speeds(lims: &[Limiter], cal: Option<&MemCalibration>) -> Vec<(f64, bool)> {
    lims.iter()
        .map(|l| {
            if l.counter.is_empty() {
                return (100.0, false);
            }
            match cal.and_then(|c| c.full_speed_pct(l.counter, l.access, l.level)) {
                Some(x) => (x, true),
                None => (100.0, false),
            }
        })
        .collect()
}

/// Raw max % of Nsight's peak and the share of the achievable rate (max over the limiters) in sample `k`.
fn ratio_at(inp: &MemInput, lims: &[Limiter], fs: &[(f64, bool)], k: usize) -> (f64, f64) {
    let (mut raw, mut r) = (f64::NAN, f64::NAN);
    for (l, f) in lims.iter().zip(fs) {
        let x = inp.v(l.slot, k);
        if !x.is_finite() {
            continue;
        }
        raw = if raw.is_finite() { raw.max(x) } else { x };
        let q = x / f.0;
        r = if r.is_finite() { r.max(q) } else { q };
    }
    (raw, r)
}

/// The LG data stage, or the whole LSU data stage on a catalog without it.
fn unit_limiters(u: &UnitDef, inp: &MemInput) -> Vec<Limiter> {
    u.limiters
        .iter()
        .map(|l| if l.slot == LG_DATA && !inp.has(LG_DATA) { Limiter { slot: LSU_DATA, counter: "L1TEX LSU Data-Stage Throughput", ..*l } } else { *l })
        .collect()
}

/// A labelled value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedValue {
    pub label: String,
    pub value: f64,
}

fn nv(label: &str, value: f64) -> NamedValue {
    NamedValue { label: label.to_string(), value }
}

/// One memory unit over the scope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemUnit {
    /// `l1_lsu`, `l1_tex`, `shared`, `l1_xbar`, `l2`, `l2_xbar`, `vram`.
    pub id: String,
    pub label: String,
    /// What the unit's limiter measures.
    pub what: String,
    /// Bytes moved in the scope (`None` = no byte counter, or not stored).
    pub bytes: Option<f64>,
    pub bytes_split: Vec<NamedValue>,
    /// Share of the scope's time the unit was active, %.
    pub active_pct: Option<f64>,
    pub active_ns: f64,
    /// Bytes per second while active, GB/s.
    pub gbs_while_active: Option<f64>,
    /// The calibration's full-speed rate of the same byte counter at the scope's clock while active, GB/s.
    pub achievable_gbs: Option<f64>,
    /// The calibration's full speed as the shader requested it (the headline number of the calibration).
    pub requested_full_speed: Option<String>,
    /// Time-weighted mean of the per-sample % of achievable over the active samples.
    pub pct_of_achievable: Option<f64>,
    /// 90th percentile (time-weighted) of the per-sample % of achievable while active.
    pub p90_pct_of_achievable: Option<f64>,
    /// The limiting counter(s) and their % of Nsight's peak at full speed ("VRAM Total Bandwidth 76.9%").
    pub limiter: String,
    /// The limiting counter's mean % of Nsight's peak while active.
    pub nsight_pct_while_active: Option<f64>,
    /// Full speed comes from the calibration (else Nsight's peak).
    pub calibrated: bool,
    /// `idle`, `full_speed`, `bursts`, `below`, `far_below`, `no_data`.
    pub verdict: String,
    pub summary: String,
}

// ------------------------------------------------------------------------------------------------
// Latency
// ------------------------------------------------------------------------------------------------

/// A likely cause of extra latency per read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyCause {
    /// `l1_pipeline`, `l2_queue`, `vram_queue`, `links`, `bank_conflicts`, `filtering`, `request_queue`.
    pub id: String,
    pub label: String,
    /// Cycles per read attributed (`None` for causes outside the per-read latency, e.g. throttle stalls).
    pub cycles: Option<f64>,
    /// Share of the extra latency, %.
    pub share_pct: Option<f64>,
    /// The measurements it rests on.
    pub evidence: String,
    /// An estimate (a model on top of the measurements), not a measurement.
    pub estimate: bool,
}

/// Latency per read of one access path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyPath {
    /// `global` (local / global loads), `texture` (texture / surface reads), `shared`.
    pub id: String,
    pub label: String,
    /// Nsight "SM Inst. Latency per … Read", cycles, weighted by the path's read bytes per sample.
    pub measured: Option<f64>,
    pub expected: Option<f64>,
    /// measured − expected, cycles.
    pub excess: Option<f64>,
    /// measured / expected.
    pub ratio: Option<f64>,
    /// Read bytes the averages are weighted by.
    pub read_bytes: f64,
    /// Where the reads were served (shares of the read bytes, %): L1 hits, L2, VRAM.
    pub served: Vec<NamedValue>,
    /// Calibration levels used, cycles.
    pub levels: Vec<NamedValue>,
    /// Texture: estimated share of filtered (bilinear) reads, %.
    pub filtered_pct: Option<f64>,
    pub causes: Vec<LatencyCause>,
    /// Extra cycles no cause accounts for.
    pub unexplained: Option<f64>,
    /// `as_expected`, `elevated`, `high`, `no_reads`, `uncalibrated`.
    pub verdict: String,
    pub summary: String,
    pub notes: Vec<String>,
}

/// One access-pattern indicator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemPattern {
    pub id: String,
    pub label: String,
    pub value: Option<f64>,
    pub unit: String,
    /// `ok`, `warn`, `bad`, `info`, `no_traffic`, `not_measurable`.
    pub status: String,
    pub text: String,
}

/// Stall cycles of a memory-related warp state over the scope (the stall-cycle model: warps × clock × SMs).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemStall {
    pub metric: String,
    pub label: String,
    pub cycles: f64,
    pub meaning: String,
}

/// The calibration as applied (shown with the analysis).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalibrationRef {
    pub gpu: String,
    pub created: String,
    pub source: String,
    pub gpc_mhz: Option<f64>,
    pub l2_mhz: Option<f64>,
    pub vram_mhz: Option<f64>,
    pub latency: Vec<LatencyLevel>,
    /// Full speed per unit as the calibration measured it ("L2: 4756 GB/s requested").
    pub full_speed: Vec<NamedValue>,
}

/// What the analysis covers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemScope {
    /// `pass` or `range`.
    pub kind: String,
    pub pass_key: Option<u32>,
    pub frame_start: Option<u32>,
    pub frame_end: Option<u32>,
    pub t0_ns: f64,
    pub t1_ns: f64,
    /// Pass instances (pass scope) or 1.
    pub instances: u32,
    /// Time inside the scope (Σ instance durations, or the range), ns.
    pub duration_ns: f64,
    /// Share of the scope's inputs with Nsight's exact value stored (instances × input metrics), %.
    pub stored_pct: f64,
    /// Inputs of the analysis: one per instance (pass scope) or 1 (range), each with Nsight's values over it.
    pub samples: u32,
    /// Instance × input values still loading (fetched on demand; the analysis waits for all of them).
    #[serde(default)]
    pub pending: u32,
    /// The input lanes with pending values (what the UI asks Nsight for, `request_exact_values`).
    #[serde(default)]
    pub pending_lanes: Vec<crate::LaneSpec>,
}

/// Mean clocks of the scope (time-weighted), MHz.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemClocks {
    pub gpc_mhz: Option<f64>,
    pub l2_mhz: Option<f64>,
    pub vram_mhz: Option<f64>,
}

/// The memory analysis of a pass or a time range (`get_memory_analysis`, MCP `memory_analysis`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryAnalysis {
    pub scope: MemScope,
    /// `None` = no calibration applies (`calibration_note` says why).
    pub calibration: Option<CalibrationRef>,
    pub calibration_note: Option<String>,
    pub clocks: MemClocks,
    pub units: Vec<MemUnit>,
    pub latency: Vec<LatencyPath>,
    pub patterns: Vec<MemPattern>,
    pub stalls: Vec<MemStall>,
    /// One-line verdict.
    pub verdict: String,
    pub notes: Vec<String>,
    /// [`ACTIVE_PCT`].
    pub active_threshold_pct: f64,
}

// ------------------------------------------------------------------------------------------------
// Computation
// ------------------------------------------------------------------------------------------------

/// Time-weighted quantile of `(value, weight)`.
fn wquantile(mut v: Vec<(f64, f64)>, q: f64) -> Option<f64> {
    v.retain(|x| x.0.is_finite() && x.1 > 0.0);
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total: f64 = v.iter().map(|x| x.1).sum();
    let target = q * total;
    let mut acc = 0.0;
    for (x, w) in &v {
        acc += w;
        if acc >= target {
            return Some(*x);
        }
    }
    v.last().map(|x| x.0)
}

/// Weighted mean accumulator.
#[derive(Debug, Clone, Copy, Default)]
struct Wm {
    s: f64,
    w: f64,
}

impl Wm {
    #[inline]
    fn add(&mut self, x: f64, w: f64) {
        if x.is_finite() && w.is_finite() && w > 0.0 {
            self.s += x * w;
            self.w += w;
        }
    }
    fn get(&self) -> Option<f64> {
        (self.w > 0.0).then(|| self.s / self.w)
    }
}

fn clock_slot(d: Dom) -> usize {
    match d {
        Dom::Gpc => GPC_MHZ,
        Dom::Lts => LTS_MHZ,
        Dom::Dram => DRAM_MHZ,
    }
}

fn cal_clock(cal: &MemCalibration, d: Dom) -> Option<f64> {
    match d {
        Dom::Gpc => cal.gpc_mhz,
        Dom::Lts => cal.l2_mhz,
        Dom::Dram => cal.vram_mhz,
    }
}

fn fmt_bytes(b: f64) -> String {
    let a = b.abs();
    if a >= 1e9 {
        format!("{:.2} GB", b / 1e9)
    } else if a >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else if a >= 1e3 {
        format!("{:.1} KB", b / 1e3)
    } else {
        format!("{b:.0} B")
    }
}

fn compute_unit(u: &UnitDef, inp: &MemInput, cal: Option<&MemCalibration>, scope_ns: f64) -> MemUnit {
    let lims = unit_limiters(u, inp);
    let fs = full_speeds(&lims, cal);
    let calibrated = fs.iter().any(|f| f.1);
    let n = inp.samples.len();
    let (mut bytes, mut any_bytes) = (0.0, false);
    let mut split = vec![0.0; u.split.len()];
    let (mut act_ns, mut act_bytes, mut act_peak_bytes_ns) = (0.0, 0.0, Wm::default());
    let mut ratio_w = Wm::default();
    let mut raw_w = Wm::default();
    let mut q: Vec<(f64, f64)> = Vec::new();
    let mut seen = false;
    let gbs_ref = u.gbs.and_then(|(c, a, l)| cal.and_then(|cl| cl.full_speed_gbs(c, a, l).map(|x| (x.0, cal_clock(cl, u.dom)))));
    for k in 0..n {
        let f = inp.frac(k);
        let ov = inp.samples[k].2;
        if ov <= 0.0 {
            continue;
        }
        let b = inp.sum(u.bytes, k);
        if b.is_finite() {
            bytes += b * f;
            any_bytes = true;
        }
        for (i, (_, slots)) in u.split.iter().enumerate() {
            let x = inp.sum(slots, k);
            if x.is_finite() {
                split[i] += x * f;
            }
        }
        let (raw, r) = ratio_at(inp, &lims, &fs, k);
        if !raw.is_finite() {
            continue;
        }
        seen = true;
        if raw >= ACTIVE_PCT {
            act_ns += ov;
            if b.is_finite() {
                act_bytes += b * f;
            }
            ratio_w.add(r, ov);
            raw_w.add(raw, ov);
            q.push((r, ov));
            if let Some((g, Some(c0))) = gbs_ref {
                let c = inp.v(clock_slot(u.dom), k);
                let c = if c.is_finite() && c > 0.0 { c } else { c0 };
                act_peak_bytes_ns.add(g * c / c0, ov);
            }
        }
    }
    let active_pct = (scope_ns > 0.0 && seen).then(|| (act_ns / scope_ns * 100.0).min(100.0));
    let pct = ratio_w.get().map(|x| x * 100.0);
    let p90 = wquantile(q, 0.9).map(|x| x * 100.0);
    let gbs = (act_ns > 0.0 && any_bytes && !u.bytes.is_empty()).then(|| act_bytes / act_ns);
    let achievable = act_peak_bytes_ns.get();
    let limiter = lims
        .iter()
        .zip(&fs)
        .map(|(l, f)| {
            let name = MEM_INPUTS[l.slot].metric;
            if f.1 { format!("{name} ({:.1}% of Nsight's peak at full speed)", f.0) } else { format!("{name} (% of Nsight's peak; no calibrated full speed)") }
        })
        .collect::<Vec<_>>()
        .join(" / ");
    let requested = u.requested.and_then(|(a, l, per_sm)| {
        let c = cal?.fastest_case(a, l)?;
        Some(if per_sm {
            format!("{:.0} B/clk/SM ({:.0} GB/s, {})", c.requested_bytes_per_clk_sm?, c.requested_gbs?, c.case)
        } else {
            format!("{:.0} GB/s ({})", c.requested_gbs?, c.case)
        })
    });
    let share = active_pct.unwrap_or(0.0);
    let (verdict, summary) = if !seen {
        ("no_data", format!("{}: no stored samples in this scope.", u.label))
    } else if act_ns <= 0.0 || share < 1.0 {
        (
            "idle",
            format!(
                "{}: idle (below {ACTIVE_PCT}% of peak{}){}.",
                u.label,
                if act_ns > 0.0 { format!(" except {share:.1}% of the time") } else { String::new() },
                if any_bytes && bytes > 0.0 { format!(", {} moved", fmt_bytes(bytes)) } else { String::new() }
            ),
        )
    } else {
        let p = pct.unwrap_or(0.0);
        let p90v = p90.unwrap_or(p);
        let of = if calibrated { "of achievable" } else { "of Nsight's peak" };
        let v = if p >= FULL_SPEED_SHARE * 100.0 {
            "full_speed"
        } else if p90v >= FULL_SPEED_SHARE * 100.0 {
            "bursts"
        } else if p >= LOW_SPEED_SHARE * 100.0 {
            "below"
        } else {
            "far_below"
        };
        let text = match v {
            "full_speed" => format!("{}: at full speed when accessed ({p:.0}% {of} while active, {share:.0}% of the time).", u.label),
            "bursts" => format!("{}: reaches full speed in bursts (p90 {p90v:.0}%, mean {p:.0}% {of} while active, {share:.0}% of the time).", u.label),
            "below" => format!("{}: busy but below full speed ({p:.0}% {of} while active, {share:.0}% of the time).", u.label),
            _ => format!(
                "{}: well below full speed when accessed ({p:.0}% {of} while active, {share:.0}% of the time): not bandwidth-limited; demand or latency limits it.",
                u.label
            ),
        };
        (v, text)
    };
    MemUnit {
        id: u.id.into(),
        label: u.label.into(),
        what: u.what.into(),
        bytes: (any_bytes && !u.bytes.is_empty()).then_some(bytes),
        bytes_split: u.split.iter().zip(&split).filter(|(_, v)| **v > 0.0).map(|((l, _), v)| nv(l, *v)).collect(),
        active_pct,
        active_ns: act_ns,
        gbs_while_active: gbs,
        achievable_gbs: achievable,
        requested_full_speed: requested,
        pct_of_achievable: pct,
        p90_pct_of_achievable: p90,
        limiter,
        nsight_pct_while_active: raw_w.get(),
        calibrated,
        verdict: verdict.into(),
        summary,
    }
}

/// Per-sample classification and expected latency of a read path.
struct PathSample {
    weight: f64,
    h1: f64,
    vram_share_of_misses: f64,
    expected: f64,
    filtered: f64,
}

/// Share of L1 misses served by VRAM: VRAM read bytes / L1 miss bytes (capped at 1). VRAM reads of other clients
/// (ROP, copy engines) count too, so this overestimates in passes that mix them.
fn vram_share(inp: &MemInput, k: usize) -> f64 {
    let vr = inp.v(VRAM_READ_BYTES, k);
    let miss = {
        let m = inp.v(L1_MISS_BYTES, k);
        if m.is_finite() && m > 0.0 { m } else { inp.v(L2_FROM_L1_BYTES, k) }
    };
    if vr.is_finite() && miss.is_finite() && miss > 0.0 { (vr / miss).clamp(0.0, 1.0) } else { 0.0 }
}

fn hit_share(hit: f64, miss: f64) -> Option<f64> {
    let (h, m) = (if hit.is_finite() { hit } else { 0.0 }, if miss.is_finite() { miss } else { 0.0 });
    (h + m > 0.0).then(|| h / (h + m))
}

/// Calibrated levels of the global path (L1, L2, VRAM).
fn global_levels(cal: &MemCalibration) -> Option<[f64; 3]> {
    Some([cal.latency("global_ld", "L1")?, cal.latency("global_ld", "L2")?, cal.latency("global_ld", "VRAM")?])
}

fn tex_levels(cal: &MemCalibration, access: &str) -> Option<[f64; 3]> {
    Some([cal.latency(access, "L1")?, cal.latency(access, "L2")?, cal.latency(access, "VRAM")?])
}

/// Estimated share of filtered (bilinear) texture reads in sample `k` from the filter / data stage ratio:
/// 0 at the point-sampled calibration ratio, 1 at the bilinear one. Also returns the raw ratio.
fn filtered_share(inp: &MemInput, k: usize, ratios: (f64, f64)) -> (f64, f64) {
    let d = inp.v(TEX_DATA, k);
    let f = inp.v(TEX_FILTER, k);
    if !(d.is_finite() && f.is_finite()) || d < 1.0 {
        return (f64::NAN, f64::NAN);
    }
    let r = f / d;
    (((r - ratios.0) / (ratios.1 - ratios.0)).clamp(0.0, 1.0), r)
}

/// Global (local + global loads) classification and expected latency of sample `k`.
fn global_sample(inp: &MemInput, k: usize, cal: Option<&MemCalibration>) -> Option<PathSample> {
    let hit = inp.sum(&[GLD_HIT, LLD_HIT], k);
    let miss = inp.sum(&[GLD_MISS, LLD_MISS], k);
    let h1 = hit_share(hit, miss)?;
    let w = (if hit.is_finite() { hit } else { 0.0 }) + (if miss.is_finite() { miss } else { 0.0 });
    let f = vram_share(inp, k);
    let expected = cal.and_then(global_levels).map_or(f64::NAN, |l| h1 * l[0] + (1.0 - h1) * ((1.0 - f) * l[1] + f * l[2]));
    Some(PathSample { weight: w * inp.frac(k), h1, vram_share_of_misses: f, expected, filtered: f64::NAN })
}

fn texture_sample(inp: &MemInput, k: usize, cal: Option<&MemCalibration>, ratios: (f64, f64)) -> Option<PathSample> {
    let hit = inp.sum(&[TEX_HIT, TLD_HIT, SLD_HIT], k);
    let miss = inp.sum(&[TEX_MISS, TLD_MISS, SLD_MISS], k);
    let h1 = hit_share(hit, miss)?;
    let w = (if hit.is_finite() { hit } else { 0.0 }) + (if miss.is_finite() { miss } else { 0.0 });
    let f = vram_share(inp, k);
    let (phi, _) = filtered_share(inp, k, ratios);
    let p = if phi.is_finite() { phi } else { 0.0 };
    let expected = cal
        .and_then(|c| Some((tex_levels(c, "tex_fetch")?, tex_levels(c, "tex_linear")?)))
        .map_or(f64::NAN, |(fe, li)| {
            let t = |i: usize| (1.0 - p) * fe[i] + p * li[i];
            h1 * t(0) + (1.0 - h1) * ((1.0 - f) * t(1) + f * t(2))
        });
    Some(PathSample { weight: w * inp.frac(k), h1, vram_share_of_misses: f, expected, filtered: phi })
}

/// Expected latency per read of sample `k` (Memory view lanes): `global` or `texture`. NaN without reads.
pub fn expected_latency_at(inp: &MemInput, k: usize, cal: &MemCalibration, texture: bool) -> f64 {
    let s = if texture { texture_sample(inp, k, Some(cal), cal.filter_ratios()) } else { global_sample(inp, k, Some(cal)) };
    s.filter(|s| s.weight > 0.0).map_or(f64::NAN, |s| s.expected)
}

/// % of achievable of unit `id` in sample `k` (Memory view lanes). NaN without data.
pub fn unit_pct_at(inp: &MemInput, k: usize, cal: Option<&MemCalibration>, id: &str) -> f64 {
    let Some(u) = UNITS.iter().find(|u| u.id == id) else { return f64::NAN };
    let lims = unit_limiters(u, inp);
    let fs = full_speeds(&lims, cal);
    ratio_at(inp, &lims, &fs, k).1 * 100.0
}

/// Queueing weight of a utilisation: ρ / (1 − ρ), ρ capped at [`RHO_CAP`].
pub fn queue_weight(rho: f64) -> f64 {
    let r = if rho.is_finite() { rho.clamp(0.0, RHO_CAP) } else { 0.0 };
    r / (1.0 - r)
}

/// Split `excess` cycles over causes in proportion to their weights; when the weights sum to less than 1 (no unit
/// busy enough to queue much), only that share is attributed and the rest stays unexplained. Returns the cycles
/// per cause and the unexplained rest.
pub fn split_excess(excess: f64, weights: &[f64]) -> (Vec<f64>, f64) {
    if !(excess > 0.0) {
        return (vec![0.0; weights.len()], 0.0);
    }
    let total: f64 = weights.iter().filter(|w| w.is_finite() && **w > 0.0).sum();
    let denom = total.max(1.0);
    let parts: Vec<f64> = weights.iter().map(|w| if w.is_finite() && *w > 0.0 { excess * w / denom } else { 0.0 }).collect();
    let rest = (excess - parts.iter().sum::<f64>()).max(0.0);
    (parts, rest)
}

struct PathAcc {
    measured: Wm,
    expected: Wm,
    h1: Wm,
    l2: Wm,
    vram: Wm,
    filtered: Wm,
    rho_l1: Wm,
    rho_l2: Wm,
    rho_vram: Wm,
    rho_link: Wm,
    filter_ratio: Wm,
    bank: Wm,
    weight: f64,
}

impl PathAcc {
    fn new() -> Self {
        Self {
            measured: Wm::default(),
            expected: Wm::default(),
            h1: Wm::default(),
            l2: Wm::default(),
            vram: Wm::default(),
            filtered: Wm::default(),
            rho_l1: Wm::default(),
            rho_l2: Wm::default(),
            rho_vram: Wm::default(),
            rho_link: Wm::default(),
            filter_ratio: Wm::default(),
            bank: Wm::default(),
            weight: 0.0,
        }
    }
}

/// Per-unit ratios of sample `k` used as queueing pressure.
struct Pressure {
    l1_all: f64,
    lsu: f64,
    tex: f64,
    shared: f64,
    l2: f64,
    vram: f64,
    link: f64,
}

fn pressure_at(inp: &MemInput, k: usize, ctx: &[(Vec<Limiter>, Vec<(f64, bool)>)], l1_all: &(Vec<Limiter>, Vec<(f64, bool)>)) -> Pressure {
    let r = |i: usize| {
        let (l, f) = &ctx[i];
        let x = ratio_at(inp, l, f, k).1;
        if x.is_finite() { x } else { 0.0 }
    };
    let l1 = ratio_at(inp, &l1_all.0, &l1_all.1, k).1;
    Pressure { l1_all: if l1.is_finite() { l1 } else { 0.0 }, lsu: r(0), tex: r(1), shared: r(2), l2: r(4), vram: r(6), link: r(3).max(r(5)) }
}

fn stall_label(slot: usize) -> (&'static str, &'static str) {
    match slot {
        ST_LONGSB => ("Long Scoreboard", "waiting for L1TEX data (global, local, texture, surface reads)"),
        ST_SHORTSB => ("Short Scoreboard", "waiting for MIO results (shared memory, special math)"),
        ST_LG => ("LG Throttle", "L1TEX local/global request queue full: warps wait before issuing the load (not inside the latency per read)"),
        ST_TEX => ("Tex Throttle", "L1TEX texture request queue full: warps wait before issuing the fetch (not inside the latency per read)"),
        ST_MIO => ("MIO Throttle", "MIO instruction queue full (shared memory, special math): warps wait before issuing"),
        _ => ("", ""),
    }
}

/// Analyse a scope. `cal`: the matched calibration or why none applies; `sm_count` for the stall cycles.
pub fn analyze_memory(inp: &MemInput, cal: Result<&MemCalibration, String>, sm_count: Option<u32>, scope: MemScope) -> MemoryAnalysis {
    let (cal, cal_note) = match cal {
        Ok(c) => (Some(c), None),
        Err(e) => (None, Some(e)),
    };
    let scope_ns = scope.duration_ns;
    let n = inp.samples.len();
    let mut notes = Vec::new();

    // clocks
    let mut ck = [Wm::default(), Wm::default(), Wm::default()];
    for k in 0..n {
        let ov = inp.samples[k].2;
        for (i, s) in [GPC_MHZ, LTS_MHZ, DRAM_MHZ].iter().enumerate() {
            let x = inp.v(*s, k);
            if x > 0.0 {
                ck[i].add(x, ov);
            }
        }
    }
    let clocks = MemClocks { gpc_mhz: ck[0].get(), l2_mhz: ck[1].get(), vram_mhz: ck[2].get() };

    // units
    let units: Vec<MemUnit> = UNITS.iter().map(|u| compute_unit(u, inp, cal, scope_ns)).collect();

    // latency paths
    let unit_ctx: Vec<(Vec<Limiter>, Vec<(f64, bool)>)> = UNITS
        .iter()
        .map(|u| {
            let l = unit_limiters(u, inp);
            let f = full_speeds(&l, cal);
            (l, f)
        })
        .collect();
    let l1_all = (vec![L1_ALL], full_speeds(&[L1_ALL], cal));
    let ratios = cal.map_or((0.25, 1.0), |c| c.filter_ratios());
    let mut g = PathAcc::new();
    let mut t = PathAcc::new();
    let mut s = PathAcc::new();
    for k in 0..n {
        let p = pressure_at(inp, k, &unit_ctx, &l1_all);
        if let Some(x) = global_sample(inp, k, cal).filter(|x| x.weight > 0.0) {
            let w = x.weight;
            g.weight += w;
            g.measured.add(inp.v(LAT_LG, k), w);
            if inp.v(LAT_LG, k).is_finite() {
                g.expected.add(x.expected, w);
                g.h1.add(x.h1, w);
                g.l2.add((1.0 - x.h1) * (1.0 - x.vram_share_of_misses), w);
                g.vram.add((1.0 - x.h1) * x.vram_share_of_misses, w);
                g.rho_l1.add(p.l1_all.max(p.lsu), w);
                g.rho_l2.add(p.l2, w);
                g.rho_vram.add(p.vram, w);
                g.rho_link.add(p.link, w);
            }
        }
        if let Some(x) = texture_sample(inp, k, cal, ratios).filter(|x| x.weight > 0.0) {
            let w = x.weight;
            t.weight += w;
            t.measured.add(inp.v(LAT_TEX, k), w);
            if inp.v(LAT_TEX, k).is_finite() {
                t.expected.add(x.expected, w);
                t.h1.add(x.h1, w);
                t.l2.add((1.0 - x.h1) * (1.0 - x.vram_share_of_misses), w);
                t.vram.add((1.0 - x.h1) * x.vram_share_of_misses, w);
                t.filtered.add(x.filtered, w);
                t.filter_ratio.add(filtered_share(inp, k, ratios).1, w);
                t.rho_l1.add(p.l1_all.max(p.tex), w);
                t.rho_l2.add(p.l2, w);
                t.rho_vram.add(p.vram, w);
                t.rho_link.add(p.link, w);
            }
        }
        let sw = inp.v(SHARED_READ_BYTES, k) * inp.frac(k);
        if sw > 0.0 {
            s.weight += sw;
            s.measured.add(inp.v(LAT_SHARED, k), sw);
            if inp.v(LAT_SHARED, k).is_finite() {
                s.bank.add(inp.v(BANK_LD, k), sw);
                s.rho_l1.add(p.shared.max(inp.v(LSU_DATA, k) / 100.0), sw);
            }
        }
    }
    let mut latency = Vec::new();
    latency.push(finish_path("global", "Local / global loads", &g, cal, ratios, &units));
    latency.push(finish_path("texture", "Texture / surface reads", &t, cal, ratios, &units));
    latency.push(finish_shared(&s, cal));

    // stall cycles (stall-cycle model): Σ warps × overlap µs × clock × SMs
    let sms = f64::from(sm_count.or(cal.and_then(|c| c.sm_count)).unwrap_or(1));
    let mut stalls = Vec::new();
    for st in [ST_LONGSB, ST_SHORTSB, ST_LG, ST_TEX, ST_MIO] {
        if !inp.has(st) {
            continue;
        }
        let mut cyc = 0.0;
        for k in 0..n {
            let (v, c) = (inp.v(st, k), inp.v(GPC_MHZ, k));
            let c = if c > 0.0 { c } else { clocks.gpc_mhz.unwrap_or(0.0) };
            if v.is_finite() {
                cyc += v * inp.samples[k].2 / 1000.0 * c * sms;
            }
        }
        let (label, meaning) = stall_label(st);
        stalls.push(MemStall { metric: MEM_INPUTS[st].metric.into(), label: label.into(), cycles: cyc, meaning: meaning.into() });
    }
    // request-queue stalls next to the per-read latency they precede
    let cyc_of = |slot: usize| stalls.iter().find(|x| x.metric == MEM_INPUTS[slot].metric).map(|x| x.cycles);
    let long_sb = cyc_of(ST_LONGSB).unwrap_or(0.0);
    for (path, st) in [("global", ST_LG), ("texture", ST_TEX), ("shared", ST_MIO)] {
        let Some(c) = cyc_of(st) else { continue };
        let Some(lp) = latency.iter_mut().find(|l| l.id == path) else { continue };
        if lp.read_bytes <= 0.0 {
            continue;
        }
        let base = if st == ST_MIO { cyc_of(ST_SHORTSB).unwrap_or(0.0) } else { long_sb };
        let share = if c + base > 0.0 { c / (c + base) * 100.0 } else { 0.0 };
        let (label, _) = stall_label(st);
        lp.causes.push(LatencyCause {
            id: "request_queue".into(),
            label: format!("L1 request queue full ({label})"),
            cycles: None,
            share_pct: None,
            evidence: format!(
                "{} warp-cycles of {label} = {share:.1}% of the {} wait (not inside the latency per read: warps wait before issuing)",
                fmt_cycles(c),
                if st == ST_MIO { "MIO (Short Scoreboard + MIO Throttle)" } else { "memory (Long Scoreboard + throttle)" }
            ),
            estimate: false,
        });
    }

    let patterns = patterns(inp, cal, ratios, &units, &latency);

    if scope.stored_pct < 99.5 {
        notes.push(format!(
            "Only {:.0}% of the scope's time has every series stored; the rest is still loading (no data, not zero).",
            scope.stored_pct
        ));
    }
    notes.push(format!(
        "Active = PM samples (≈ {:.1} µs) where the unit's limiting counter is ≥ {ACTIVE_PCT}% of Nsight's peak; throughput while active averages each sample, so bursts shorter than a sample read lower than they were.",
        inp.samples.first().map_or(6.1, |s| (s.1 - s.0) / 1000.0)
    ));
    // an empty column = not in the catalog (Jetson Thor: no L1TEX / VidL2 / VRAM counters, see model::THOR_ONLY_METRICS)
    let no_counters = scope.pending == 0 && [L1_THR, L2_THR, VRAM_PCT].iter().all(|&slot| inp.cols.get(slot).is_none_or(|c| c.is_empty()));
    let verdict = verdict_line(&units, &latency, cal.is_some(), no_counters);
    MemoryAnalysis {
        scope,
        calibration: cal.map(calibration_ref),
        calibration_note: cal_note,
        clocks,
        units,
        latency,
        patterns,
        stalls,
        verdict,
        notes,
        active_threshold_pct: ACTIVE_PCT,
    }
}

fn fmt_cycles(c: f64) -> String {
    let a = c.abs();
    if a >= 1e9 {
        format!("{:.2} G", c / 1e9)
    } else if a >= 1e6 {
        format!("{:.1} M", c / 1e6)
    } else if a >= 1e3 {
        format!("{:.1} k", c / 1e3)
    } else {
        format!("{c:.0}")
    }
}

fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().chain(c).collect(),
        None => String::new(),
    }
}

fn calibration_ref(c: &MemCalibration) -> CalibrationRef {
    let mut full = Vec::new();
    for (label, a, l, per_sm) in [("L1 (global loads)", "bw_global", "L1", true), ("Groupshared", "bw_shared", "shared", true), ("L2", "bw_global", "L2", false), ("VRAM", "bw_global", "VRAM", false)] {
        if let Some(x) = c.fastest_case(a, l) {
            let v = if per_sm { x.requested_bytes_per_clk_sm } else { x.requested_gbs };
            if let Some(v) = v {
                full.push(nv(&format!("{label}{}", if per_sm { " B/clk/SM" } else { " GB/s" }), v));
            }
        }
    }
    CalibrationRef {
        gpu: c.gpu.clone(),
        created: c.created.clone(),
        source: c.source.clone(),
        gpc_mhz: c.gpc_mhz,
        l2_mhz: c.l2_mhz,
        vram_mhz: c.vram_mhz,
        latency: c.latency.iter().filter(|l| l.cycles.is_some() && matches!(l.access.as_str(), "global_ld" | "tex_fetch" | "tex_linear" | "shared_ld")).cloned().collect(),
        full_speed: full,
    }
}

fn latency_verdict(ratio: Option<f64>) -> &'static str {
    match ratio {
        None => "uncalibrated",
        Some(r) if r <= LATENCY_OK_RATIO => "as_expected",
        Some(r) if r <= LATENCY_HIGH_RATIO => "elevated",
        Some(_) => "high",
    }
}

fn unit_pct(units: &[MemUnit], id: &str) -> f64 {
    units.iter().find(|u| u.id == id).and_then(|u| u.pct_of_achievable).unwrap_or(0.0)
}

fn finish_path(id: &str, label: &str, a: &PathAcc, cal: Option<&MemCalibration>, ratios: (f64, f64), units: &[MemUnit]) -> LatencyPath {
    let measured = a.measured.get();
    let expected = a.expected.get();
    let mut notes = Vec::new();
    let mut levels = Vec::new();
    if let Some(c) = cal {
        let acc = if id == "texture" { "tex_fetch" } else { "global_ld" };
        for l in ["L1", "L2", "VRAM"] {
            if let Some(x) = c.latency(acc, l) {
                levels.push(nv(&format!("{l}{}", if id == "texture" { " (point)" } else { "" }), x));
            }
        }
        if id == "texture" {
            for l in ["L1", "L2", "VRAM"] {
                if let Some(x) = c.latency("tex_linear", l) {
                    levels.push(nv(&format!("{l} (bilinear)"), x));
                }
            }
        }
    }
    let served = match (a.h1.get(), a.l2.get(), a.vram.get()) {
        (Some(h), Some(l2), Some(v)) => vec![nv("L1 hit", h * 100.0), nv("L2", l2 * 100.0), nv("VRAM", v * 100.0)],
        _ => Vec::new(),
    };
    if a.weight <= 0.0 || measured.is_none() {
        return LatencyPath {
            id: id.into(),
            label: label.into(),
            measured,
            expected: None,
            excess: None,
            ratio: None,
            read_bytes: a.weight,
            served,
            levels,
            filtered_pct: None,
            causes: Vec::new(),
            unexplained: None,
            verdict: "no_reads".into(),
            summary: format!("{label}: no reads in this scope."),
            notes,
        };
    }
    let m = measured.unwrap_or(f64::NAN);
    let (excess, ratio) = match expected {
        Some(e) if e > 0.0 => (Some(m - e), Some(m / e)),
        _ => (None, None),
    };
    let mut causes = Vec::new();
    let mut unexplained = None;
    let filtered = a.filtered.get();
    if let (Some(ex), Some(c)) = (excess, cal) {
        if ex > 0.0 && ratio.is_some_and(|r| r > 1.02) {
            let mut rest = ex;
            // texture: filtering heavier than bilinear (trilinear / anisotropic) is not in the calibration
            if id == "texture" {
                if let (Some(r), Some(l1f), Some(l1l)) = (a.filter_ratio.get(), c.latency("tex_fetch", "L1"), c.latency("tex_linear", "L1")) {
                    let heavier = ((r - ratios.1) / (ratios.1 - ratios.0).max(0.1)).clamp(0.0, 1.0);
                    if heavier > 0.05 {
                        let cyc = (heavier * (l1l - l1f)).min(rest);
                        rest -= cyc;
                        causes.push(LatencyCause {
                            id: "filtering".into(),
                            label: "Filtering heavier than bilinear (trilinear / anisotropic)".into(),
                            cycles: Some(cyc),
                            share_pct: Some(cyc / ex * 100.0),
                            evidence: format!(
                                "filter / data stage ratio {r:.2} vs {:.2} for bilinear in the calibration: about one more filter pass on {:.0}% of the reads, ≈ {:.0} cycles each (the bilinear − point L1 difference)",
                                ratios.1,
                                heavier * 100.0,
                                l1l - l1f
                            ),
                            estimate: true,
                        });
                    }
                }
            }
            let rho = [a.rho_l1.get().unwrap_or(0.0), a.rho_l2.get().unwrap_or(0.0), a.rho_vram.get().unwrap_or(0.0), a.rho_link.get().unwrap_or(0.0)];
            let reach_miss = 1.0 - a.h1.get().unwrap_or(1.0);
            let reach_vram = a.vram.get().unwrap_or(0.0);
            let weights = [queue_weight(rho[0]), reach_miss * queue_weight(rho[1]), reach_vram * queue_weight(rho[2]), reach_miss * queue_weight(rho[3])];
            let (parts, left) = split_excess(rest, &weights);
            let stage = if id == "texture" { "texture data / filter stages and the shared L1TEX" } else { "LSU data stage and the shared L1TEX" };
            let defs = [
                ("l1_pipeline", format!("Queueing in the L1TEX ({stage})"), format!("L1TEX busy {:.0}% of achievable while these reads ran; every read passes it", rho[0] * 100.0)),
                (
                    "l2_queue",
                    "Queueing at L2".to_string(),
                    format!("L2 {:.0}% of achievable while these reads ran (unit mean while active {:.0}%); {:.1}% of the reads go past L1", rho[1] * 100.0, unit_pct(units, "l2"), reach_miss * 100.0),
                ),
                (
                    "vram_queue",
                    "Queueing at VRAM".to_string(),
                    format!("VRAM {:.0}% of achievable while these reads ran (unit mean while active {:.0}%); {:.1}% of the reads reach VRAM", rho[2] * 100.0, unit_pct(units, "vram"), reach_vram * 100.0),
                ),
                (
                    "links",
                    "Link saturation (L1TEX ↔ XBAR ↔ L2)".to_string(),
                    format!("busiest link {:.0}% of Nsight's peak while these reads ran{}", rho[3] * 100.0, if rho[3] >= 0.9 { " (saturated)" } else { "" }),
                ),
            ];
            for ((id2, label2, ev), cyc) in defs.into_iter().zip(parts) {
                if cyc >= 0.5 {
                    causes.push(LatencyCause { id: id2.into(), label: label2, cycles: Some(cyc), share_pct: Some(cyc / ex * 100.0), evidence: ev, estimate: true });
                }
            }
            unexplained = Some(left);
            if left > 0.25 * ex {
                notes.push(format!(
                    "{left:.0} of the {ex:.0} extra cycles are not explained by unit load (no unit busy enough to queue much): scattered addresses (a request completes when its last sector arrives), DRAM page misses, TLB misses on large footprints (+9 cycles above 512 MB) or few reads (a noisy average) are the usual reasons; none of them has a counter in this metric set."
                ));
            }
        } else {
            unexplained = Some(0.0);
        }
    }
    if a.weight < 1e6 {
        notes.push(format!("Only {} of reads: the average latency rests on few instructions.", fmt_bytes(a.weight)));
    }
    if id == "texture" {
        if let Some(r) = a.filter_ratio.get() {
            if r > ratios.1 * 1.1 {
                notes.push(format!(
                    "The filter stage works {r:.2}× the data stage (bilinear ≈ {:.2}): filtering heavier than bilinear; the calibration has no trilinear / anisotropic case, so the expected latency uses bilinear.",
                    ratios.1
                ));
            }
        }
    }
    let verdict = latency_verdict(ratio);
    let summary = match (expected, excess, ratio) {
        (Some(e), Some(x), Some(r)) => {
            let top = causes.iter().filter(|c| c.cycles.is_some()).max_by(|a, b| a.cycles.unwrap_or(0.0).total_cmp(&b.cycles.unwrap_or(0.0)));
            let why = match (verdict, top) {
                ("as_expected", _) => String::new(),
                (_, Some(c)) => format!("; mostly {} (≈ {:.0} cycles, estimate)", lower_first(&c.label), c.cycles.unwrap_or(0.0)),
                _ => String::new(),
            };
            format!("{label}: {m:.0} cycles per read vs {e:.0} expected ({}{x:.0}, ×{r:.2}){why}.", if x >= 0.0 { "+" } else { "" })
        }
        _ => format!("{label}: {m:.0} cycles per read (no expected value without a calibration)."),
    };
    LatencyPath {
        id: id.into(),
        label: label.into(),
        measured,
        expected,
        excess,
        ratio,
        read_bytes: a.weight,
        served,
        levels,
        filtered_pct: if id == "texture" { filtered.map(|x| x * 100.0) } else { None },
        causes,
        unexplained,
        verdict: verdict.into(),
        summary,
        notes,
    }
}

fn finish_shared(a: &PathAcc, cal: Option<&MemCalibration>) -> LatencyPath {
    let label = "Groupshared reads";
    let measured = a.measured.get();
    let expected = cal.and_then(|c| c.latency("shared_ld", "shared"));
    let levels = expected.map(|e| vec![nv("shared", e)]).unwrap_or_default();
    if a.weight <= 0.0 || measured.is_none() {
        return LatencyPath {
            id: "shared".into(),
            label: label.into(),
            measured,
            expected: None,
            excess: None,
            ratio: None,
            read_bytes: a.weight,
            served: Vec::new(),
            levels,
            filtered_pct: None,
            causes: Vec::new(),
            unexplained: None,
            verdict: "no_reads".into(),
            summary: format!("{label}: no shared-memory reads in this scope."),
            notes: Vec::new(),
        };
    }
    let m = measured.unwrap_or(f64::NAN);
    let (excess, ratio) = match expected {
        Some(e) if e > 0.0 => (Some(m - e), Some(m / e)),
        _ => (None, None),
    };
    let mut causes = Vec::new();
    let mut unexplained = None;
    if let Some(ex) = excess {
        if ex > 0.0 && ratio.is_some_and(|r| r > 1.02) {
            let bank = a.bank.get().unwrap_or(0.0).max(0.0);
            let rho = a.rho_l1.get().unwrap_or(0.0);
            let (parts, left) = split_excess(ex, &[bank, queue_weight(rho)]);
            if parts[0] > 0.0 {
                causes.push(LatencyCause {
                    id: "bank_conflicts".into(),
                    label: "Bank conflicts".into(),
                    cycles: Some(parts[0]),
                    share_pct: Some(parts[0] / ex * 100.0),
                    evidence: format!("{bank:.2} conflicts per read request: each one replays the request through the data pipe"),
                    estimate: true,
                });
            }
            if parts[1] > 0.0 {
                causes.push(LatencyCause {
                    id: "l1_pipeline".into(),
                    label: "Queueing in the shared-memory data pipe".into(),
                    cycles: Some(parts[1]),
                    share_pct: Some(parts[1] / ex * 100.0),
                    evidence: format!("shared data pipe / LSU data stage {:.0}% busy while these reads ran", rho * 100.0),
                    estimate: true,
                });
            }
            unexplained = Some(left);
        } else {
            unexplained = Some(0.0);
        }
    }
    let verdict = latency_verdict(ratio);
    let summary = match (expected, excess, ratio) {
        (Some(e), Some(x), Some(r)) => format!("{label}: {m:.0} cycles per read vs {e:.0} expected ({}{x:.0}, ×{r:.2}).", if x >= 0.0 { "+" } else { "" }),
        _ => format!("{label}: {m:.0} cycles per read."),
    };
    LatencyPath {
        id: "shared".into(),
        label: label.into(),
        measured,
        expected,
        excess,
        ratio,
        read_bytes: a.weight,
        served: Vec::new(),
        levels,
        filtered_pct: None,
        causes,
        unexplained,
        verdict: verdict.into(),
        summary,
        notes: Vec::new(),
    }
}

/// Scope totals of slots (Σ value × share of the sample in the scope).
fn total(inp: &MemInput, slots: &[usize]) -> Option<f64> {
    let mut t = 0.0;
    let mut any = false;
    for k in 0..inp.samples.len() {
        let x = inp.sum(slots, k);
        if x.is_finite() {
            t += x * inp.frac(k);
            any = true;
        }
    }
    any.then_some(t)
}

/// Mean of a ratio slot weighted by the scope totals of `w` per sample.
fn weighted(inp: &MemInput, slot: usize, w: &[usize]) -> Option<f64> {
    let mut a = Wm::default();
    for k in 0..inp.samples.len() {
        let ww = inp.sum(w, k) * inp.frac(k);
        a.add(inp.v(slot, k), ww);
    }
    a.get()
}

fn pat(id: &str, label: &str, value: Option<f64>, unit: &str, status: &str, text: String) -> MemPattern {
    MemPattern { id: id.into(), label: label.into(), value, unit: unit.into(), status: status.into(), text }
}

fn patterns(inp: &MemInput, cal: Option<&MemCalibration>, ratios: (f64, f64), units: &[MemUnit], latency: &[LatencyPath]) -> Vec<MemPattern> {
    let mut out = Vec::new();
    let unit = |id: &str| units.iter().find(|u| u.id == id);

    // global coalescing: no request counters
    out.push(pat(
        "global_coalescing",
        "Global / local coalescing (L1 sectors per request)",
        None,
        "",
        "not_measurable",
        "Not measurable on this GPU's metric set: Blackwell GPU Trace records only Top-Level Triage, which has no L1TEX request counters \
         (l1tex__t_requests), so sectors per request cannot be computed. Bytes and hit rates are shown instead."
            .into(),
    ));

    // shared bank conflicts
    let shared_bytes = total(inp, &[SHARED_BYTES]).unwrap_or(0.0);
    if shared_bytes > 0.0 {
        let ld = weighted(inp, BANK_LD, &[SHARED_READ_BYTES]).or_else(|| weighted(inp, BANK_LD, &[SHARED_BYTES]));
        let st = weighted(inp, BANK_ST, &[SHARED_BYTES]);
        let at = weighted(inp, BANK_ATOM, &[SHARED_BYTES]);
        let conflict = total(inp, &[SHARED_CONFLICT_BYTES]).unwrap_or(0.0);
        let worst = [ld, st].iter().flatten().fold(0.0f64, |a, b| a.max(*b));
        let status = if worst > 1.0 { "bad" } else if worst > BANK_CONFLICT_WARN { "warn" } else { "ok" };
        out.push(pat(
            "shared_bank_conflicts",
            "Shared-memory bank conflicts",
            ld,
            "conflicts / request",
            status,
            format!(
                "Reads {:.2}, writes {:.2}, atomics {:.2} conflicts per request ({:.2} wavefronts per read request); conflict replays are {:.1}% of the {} through the shared data pipe.",
                ld.unwrap_or(0.0),
                st.unwrap_or(0.0),
                at.unwrap_or(0.0),
                1.0 + ld.unwrap_or(0.0),
                conflict / shared_bytes * 100.0,
                fmt_bytes(shared_bytes)
            ),
        ));
    } else {
        out.push(pat("shared_bank_conflicts", "Shared-memory bank conflicts", None, "conflicts / request", "no_traffic", "No shared-memory traffic.".into()));
    }

    // register spills
    let local = total(inp, &[LOCAL_BYTES]).unwrap_or(0.0);
    let lsu = unit("l1_lsu").and_then(|u| u.bytes).unwrap_or(0.0);
    let local_miss = total(inp, &[LLD_MISS, LST_MISS]).unwrap_or(0.0);
    let local_ld = total(inp, &[LLD_HIT, LLD_MISS]).unwrap_or(0.0);
    let local_st = total(inp, &[LST_HIT, LST_MISS]).unwrap_or(0.0);
    if local > 0.0 {
        let share = if lsu > 0.0 { local / lsu * 100.0 } else { 100.0 };
        let status = if share > 10.0 || local_miss > 0.25 * local { "bad" } else { "warn" };
        out.push(pat(
            "register_spills",
            "Register spills (local memory)",
            Some(local),
            "bytes",
            status,
            format!(
                "{} of local-memory traffic ({share:.1}% of the L1TEX global/local bytes): {} loaded, {} stored, {} missed L1 and went to L2. Local memory is register spills or per-thread arrays.",
                fmt_bytes(local),
                fmt_bytes(local_ld),
                fmt_bytes(local_st),
                fmt_bytes(local_miss)
            ),
        ));
    } else {
        out.push(pat("register_spills", "Register spills (local memory)", Some(0.0), "bytes", "ok", "No local-memory traffic: no register spills.".into()));
    }

    // L1 hit rates (from bytes)
    let ghit = total(inp, &[GLD_HIT]).unwrap_or(0.0);
    let gmiss = total(inp, &[GLD_MISS]).unwrap_or(0.0);
    if ghit + gmiss > 0.0 {
        let h = ghit / (ghit + gmiss) * 100.0;
        out.push(pat(
            "global_l1_hit",
            "Global loads: L1 hit share",
            Some(h),
            "% of bytes",
            if h >= 80.0 { "ok" } else if h >= 50.0 { "info" } else { "warn" },
            format!("{h:.1}% of the {} of global loads hit L1 (from the hit / miss bytes).", fmt_bytes(ghit + gmiss)),
        ));
    }
    // L2 hit: Nsight's rate vs the robust estimate
    if let Some(l2r) = weighted(inp, L2_HIT_L1_READS, &[L1_MISS_BYTES]) {
        let tex = latency.iter().find(|l| l.id == "texture");
        let glo = latency.iter().find(|l| l.id == "global");
        let est = [tex, glo]
            .iter()
            .flatten()
            .filter(|l| l.read_bytes > 0.0 && l.served.len() == 3)
            .map(|l| (l.served[1].value, l.served[2].value, l.read_bytes))
            .fold((0.0, 0.0, 0.0), |a, b| (a.0 + b.0 * b.2, a.1 + b.1 * b.2, a.2 + b.2));
        let robust = if est.2 > 0.0 && est.0 + est.1 > 0.0 { Some(est.0 / (est.0 + est.1) * 100.0) } else { None };
        out.push(pat(
            "l2_hit",
            "L2 hit rate of L1TEX reads",
            Some(l2r.clamp(0.0, 100.0)),
            "% (Nsight)",
            "info",
            format!(
                "Nsight reports {:.1}%{}. Nsight's L2 counters undercount sparse traffic (the calibration's cold chase read ≈ 35–40% for loads that all missed L2), so the expected latency classifies misses from VRAM read bytes / L1 miss bytes instead.",
                l2r.clamp(0.0, 100.0),
                robust.map_or(String::new(), |r| format!("; from VRAM bytes, ≈ {r:.1}% of L1 misses hit L2"))
            ),
        ));
    }

    // texture
    let tex_bytes = total(inp, &[TEX_HIT, TEX_MISS, TLD_HIT, TLD_MISS]).unwrap_or(0.0);
    let quads_all = total(inp, &[Q32, Q64, Q96]).unwrap_or(0.0);
    if tex_bytes > 0.0 || quads_all > 0.0 {
        let thit = total(inp, &[TEX_HIT, TLD_HIT]).unwrap_or(0.0);
        if tex_bytes > 0.0 {
            let h = thit / tex_bytes * 100.0;
            out.push(pat(
                "texture_l1_hit",
                "Texture: L1 hit share",
                Some(h),
                "% of bytes",
                if h >= 80.0 { "ok" } else if h >= 50.0 { "info" } else { "warn" },
                format!("{h:.1}% of the {} of texture reads hit L1 (the texture L1 behaves like ≈ 24 KB per SM in the calibration).", fmt_bytes(tex_bytes)),
            ));
        }
        if quads_all > 0.0 {
            let spq = tex_bytes / 32.0 / quads_all;
            out.push(pat(
                "texture_sectors_per_quad",
                "Texture: L1 sectors per quad",
                Some(spq),
                "sectors / quad",
                if spq > 8.0 { "warn" } else { "info" },
                format!(
                    "{spq:.2} 32-byte sectors per 2×2 quad looked up. Coherent sampling of 4-byte texels stays near 1–2 (bilinear up to ≈ 4); more means wide texels, scattered coordinates or minified footprints (the closest to sectors per request this metric set offers)."
                ),
            ));
            let q32 = total(inp, &[Q32]).unwrap_or(0.0);
            let q64 = total(inp, &[Q64]).unwrap_or(0.0);
            let q96 = total(inp, &[Q96]).unwrap_or(0.0);
            out.push(pat(
                "texture_formats",
                "Texture: texel size",
                Some(q64 / quads_all * 100.0),
                "% 64/128-bit",
                if q64 + q96 > 0.5 * quads_all { "info" } else { "ok" },
                format!(
                    "Quads by texel size: {:.0}% 32-bit, {:.0}% 64/128-bit, {:.0}% 96-bit. Wider texels cost more data-stage cycles per quad.",
                    q32 / quads_all * 100.0,
                    q64 / quads_all * 100.0,
                    q96 / quads_all * 100.0
                ),
            ));
            let m0 = total(inp, &[QMIP0]).unwrap_or(0.0);
            let m1 = total(inp, &[QMIP1]).unwrap_or(0.0);
            let m2 = total(inp, &[QMIP2]).unwrap_or(0.0);
            let mips = m0 + m1 + m2;
            let mipped = total(inp, &[Q2DMIP]).unwrap_or(0.0);
            let flat = total(inp, &[Q2D]).unwrap_or(0.0);
            let other = total(inp, &[Q3D, QCUBE, Q1D, Q1DBUF]).unwrap_or(0.0);
            let dims = mipped + flat + other;
            if mips > 0.0 {
                out.push(pat(
                    "texture_mips",
                    "Texture: mip levels",
                    Some(m0 / mips * 100.0),
                    "% mip 0",
                    "info",
                    format!(
                        "Quads by mip level: {:.0}% level 0, {:.0}% level 1, {:.0}% level 2+{}.",
                        m0 / mips * 100.0,
                        m1 / mips * 100.0,
                        m2 / mips * 100.0,
                        if dims > 0.0 {
                            format!("; {:.0}% from mip-mapped 2D textures, {:.0}% from 2D textures without mips, {:.0}% 3D / cube / 1D", mipped / dims * 100.0, flat / dims * 100.0, other / dims * 100.0)
                        } else {
                            String::new()
                        }
                    ),
                ));
            }
        }
        // filtering
        let mut fr = Wm::default();
        for k in 0..inp.samples.len() {
            let w = inp.sum(&[TEX_HIT, TEX_MISS, TLD_HIT, TLD_MISS], k) * inp.frac(k);
            fr.add(filtered_share(inp, k, ratios).1, w);
        }
        if let Some(r) = fr.get() {
            let kind = if r <= ratios.0 * 1.5 {
                "≈ point sampling / fetches"
            } else if r <= ratios.1 * 1.1 {
                "≈ bilinear"
            } else {
                "heavier than bilinear (trilinear or anisotropic)"
            };
            out.push(pat(
                "texture_filtering",
                "Texture: filtering",
                Some(r),
                "filter / data stage",
                "info",
                format!("The filter stage works {r:.2}× the data stage: {kind} (calibration: point {:.2}, bilinear {:.2}).", ratios.0, ratios.1),
            ));
        }
        // TSL1
        let tsl1 = weighted(inp, TSL1_HIT, &[Q32, Q64, Q96]);
        let tsl1_stall = total(inp, &[TSL1_STALL]);
        if let Some(h) = tsl1 {
            let h = h.clamp(0.0, 100.0);
            out.push(pat(
                "tsl1",
                "Texture descriptor cache (TSL1)",
                Some(h),
                "% hits",
                if h >= 95.0 { "ok" } else if h >= 80.0 { "warn" } else { "bad" },
                format!(
                    "TSL1 hit rate {h:.1}%{}. Misses stall the texture input while descriptors (texture / sampler headers) load.",
                    tsl1_stall.map_or(String::new(), |c| format!(", {} cycles stalled on descriptor misses", fmt_cycles(c)))
                ),
            ));
        }
    } else {
        out.push(pat("texture_l1_hit", "Texture", None, "", "no_traffic", "No texture traffic.".into()));
    }
    let _ = cal;
    out
}

fn verdict_line(units: &[MemUnit], latency: &[LatencyPath], calibrated: bool, no_counters: bool) -> String {
    let active: Vec<&MemUnit> = units.iter().filter(|u| matches!(u.verdict.as_str(), "full_speed" | "bursts" | "below" | "far_below")).collect();
    let full: Vec<String> = active.iter().filter(|u| u.verdict == "full_speed").map(|u| format!("{} {:.0}%", u.label, u.pct_of_achievable.unwrap_or(0.0))).collect();
    let mut parts = Vec::new();
    if !full.is_empty() {
        parts.push(format!("At full speed when accessed: {}", full.join(", ")));
    } else if let Some(b) = active.iter().filter(|u| u.calibrated).max_by(|a, b| a.pct_of_achievable.unwrap_or(0.0).total_cmp(&b.pct_of_achievable.unwrap_or(0.0))) {
        parts.push(format!(
            "No unit reaches full speed when accessed (busiest: {} at {:.0}% of achievable while active)",
            b.label,
            b.pct_of_achievable.unwrap_or(0.0)
        ));
    } else if no_counters {
        parts.push("No L1TEX / L2 / VRAM unit counters in this GPU's metric set".into());
    } else if active.is_empty() {
        parts.push("Memory units idle".into());
    }
    for l in latency.iter().filter(|l| l.measured.is_some() && l.read_bytes > 0.0) {
        match (l.expected, l.ratio) {
            (Some(e), Some(r)) if l.verdict != "as_expected" => parts.push(format!("{} {:.0} vs {e:.0} cycles expected (×{r:.2})", l.id, l.measured.unwrap_or(0.0))),
            (Some(_), Some(_)) => parts.push(format!("{} latency as expected ({:.0} cycles)", l.id, l.measured.unwrap_or(0.0))),
            _ if !calibrated => parts.push(format!("{} {:.0} cycles per read", l.id, l.measured.unwrap_or(0.0))),
            _ => {}
        }
    }
    if !calibrated {
        parts.push("not calibrated for this GPU".into());
    }
    parts.join(" · ")
}

// ------------------------------------------------------------------------------------------------
// Memory view lanes (computed per sample from the stored series)
// ------------------------------------------------------------------------------------------------

/// Metric index of the first computed memory lane; computed lanes sit far above any catalog index.
pub const MEM_LANE_BASE: u32 = 0xF000;

/// A computed lane of the Memory view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemLaneDef {
    pub index: u32,
    pub label: &'static str,
    pub unit: &'static str,
    /// `unit:<id>` (% of achievable of a unit) or `lat:global` / `lat:texture` (expected latency).
    pub what: &'static str,
}

pub const MEM_LANES: &[MemLaneDef] = &[
    MemLaneDef { index: MEM_LANE_BASE, label: "L1TEX global / local", unit: "% of achievable", what: "unit:l1_lsu" },
    MemLaneDef { index: MEM_LANE_BASE + 1, label: "L1TEX texture / surface", unit: "% of achievable", what: "unit:l1_tex" },
    MemLaneDef { index: MEM_LANE_BASE + 2, label: "Groupshared", unit: "% of achievable", what: "unit:shared" },
    MemLaneDef { index: MEM_LANE_BASE + 3, label: "L2", unit: "% of achievable", what: "unit:l2" },
    MemLaneDef { index: MEM_LANE_BASE + 4, label: "VRAM", unit: "% of achievable", what: "unit:vram" },
    MemLaneDef { index: MEM_LANE_BASE + 5, label: "Global read · expected", unit: "cycles", what: "lat:global" },
    MemLaneDef { index: MEM_LANE_BASE + 6, label: "Texture read · expected", unit: "cycles", what: "lat:texture" },
];

pub fn mem_lane(index: u32) -> Option<&'static MemLaneDef> {
    MEM_LANES.iter().find(|l| l.index == index)
}

pub fn is_mem_lane(index: u32) -> bool {
    index >= MEM_LANE_BASE
}

/// Slots a computed lane reads.
pub fn mem_lane_slots(index: u32) -> Vec<usize> {
    let Some(l) = mem_lane(index) else { return Vec::new() };
    if let Some(id) = l.what.strip_prefix("unit:") {
        return UNITS.iter().find(|u| u.id == id).map(|u| u.limiters.iter().map(|x| x.slot).chain(if id == "l1_lsu" { Some(LSU_DATA) } else { None }).collect()).unwrap_or_default();
    }
    let mut v = vec![VRAM_READ_BYTES, L1_MISS_BYTES, L2_FROM_L1_BYTES];
    if l.what == "lat:texture" {
        v.extend([TEX_HIT, TEX_MISS, TLD_HIT, TLD_MISS, SLD_HIT, SLD_MISS, TEX_DATA, TEX_FILTER]);
    } else {
        v.extend([GLD_HIT, GLD_MISS, LLD_HIT, LLD_MISS]);
    }
    v
}

/// Value of computed lane `index` in sample `k`.
pub fn mem_lane_value(index: u32, inp: &MemInput, k: usize, cal: &MemCalibration) -> f64 {
    let Some(l) = mem_lane(index) else { return f64::NAN };
    if let Some(id) = l.what.strip_prefix("unit:") {
        return unit_pct_at(inp, k, Some(cal), id);
    }
    expected_latency_at(inp, k, cal, l.what == "lat:texture")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small calibration with the RTX 5090 numbers that matter.
    fn cal() -> MemCalibration {
        let lat = |a: &str, l: &str, c: f64| LatencyLevel { access: a.into(), level: l.into(), cycles: Some(c), shader_clock_cycles: None };
        let case = |name: &str, access: &str, level: &str, req: f64, pct: &[(&str, f64)], gbs: &[(&str, f64)]| BandwidthCase {
            case: name.into(),
            access: access.into(),
            level: level.into(),
            conflict_ways: 0,
            requested_gbs: Some(req),
            requested_bytes_per_clk_sm: Some(req / (2017.5e-3 * 170.0)),
            pct_of_peak: pct.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            gbs: gbs.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        };
        MemCalibration {
            gpu: "NVIDIA GeForce RTX 5090".into(),
            created: "2026-11-19".into(),
            source: "test.json".into(),
            driver: None,
            sm_count: Some(170),
            gpc_mhz: Some(2017.5),
            l2_mhz: Some(1815.0),
            vram_mhz: Some(13788.0),
            gpc_tolerance_pct: 1.0,
            vram_tolerance_pct: 0.5,
            latency: vec![
                lat("global_ld", "L1", 27.1),
                lat("global_ld", "L2", 343.3),
                lat("global_ld", "VRAM", 755.3),
                lat("tex_fetch", "L1", 88.0),
                lat("tex_fetch", "L2", 398.0),
                lat("tex_fetch", "VRAM", 819.0),
                lat("tex_linear", "L1", 112.0),
                lat("tex_linear", "L2", 421.0),
                lat("tex_linear", "VRAM", 843.0),
                lat("shared_ld", "shared", 21.0),
            ],
            bandwidth: vec![
                case("bw_global_128_l1_32K", "bw_global_128", "L1", 27204.0, &[("L1TEX LSU Data-Stage Throughput", 96.0), ("L1TEX Throughput", 96.0)], &[("L1TEX Tag-Stage Bandwidth", 30587.0)]),
                case("bw_global_128_l2_32M", "bw_global_128", "L2", 4756.0, &[("VidL2 Throughput", 104.5)], &[("VidL2 Sectors", 5827.0)]),
                case("bw_global_128_vram_2G", "bw_global_128", "VRAM", 1360.0, &[("VRAM Total Bandwidth", 75.9)], &[("VRAM Read Bandwidth", 1330.0)]),
                case("bw_shared_128", "bw_shared_128", "shared", 43601.0, &[("L1TEX Shared Memory Bandwidth", 99.3)], &[("L1TEX Shared Memory Bandwidth", 43580.0)]),
                case(
                    "bw_tex_fetch_rgba32f_l1_16K",
                    "bw_tex_fetch_rgba32f",
                    "L1",
                    10949.0,
                    &[("L1TEX Texture Data-Stage Throughput", 99.7), ("L1TEX Texture Filter-Stage Throughput", 24.9), ("L1TEX Throughput", 99.7)],
                    &[],
                ),
                case(
                    "bw_tex_linear_rgba8_l1_16K",
                    "bw_tex_linear_rgba8",
                    "L1",
                    5426.0,
                    &[("L1TEX Texture Data-Stage Throughput", 99.0), ("L1TEX Texture Filter-Stage Throughput", 99.0)],
                    &[],
                ),
            ],
            pipes: Vec::new(),
        }
    }

    fn input(n: usize) -> MemInput {
        MemInput { samples: (0..n).map(|k| (k as f64 * 6000.0, (k + 1) as f64 * 6000.0, 6000.0)).collect(), cols: vec![Vec::new(); slot::COUNT], stored_ns: n as f64 * 6000.0 }
    }

    fn set(inp: &mut MemInput, s: usize, v: &[f64]) {
        inp.cols[s] = v.to_vec();
    }

    fn scope(inp: &MemInput) -> MemScope {
        let d = inp.samples.iter().map(|x| x.2).sum();
        MemScope { kind: "range".into(), pass_key: None, frame_start: None, frame_end: None, t0_ns: 0.0, t1_ns: d, instances: 1, duration_ns: d, stored_pct: 100.0, samples: inp.samples.len() as u32, pending: 0, pending_lanes: Vec::new() }
    }

    #[test]
    fn active_throughput_counts_only_active_samples() {
        // VRAM at 75.9 % of peak (= full speed) for 2 samples, idle (1 %) for 2: active half the time, 100 % while active
        let c = cal();
        let mut inp = input(4);
        set(&mut inp, VRAM_PCT, &[75.9, 75.9, 1.0, 1.0]);
        set(&mut inp, VRAM_BYTES, &[8.0e6, 8.0e6, 0.1e6, 0.1e6]);
        set(&mut inp, DRAM_MHZ, &[13788.0; 4]);
        let a = analyze_memory(&inp, Ok(&c), Some(170), scope(&inp));
        let v = a.units.iter().find(|u| u.id == "vram").unwrap();
        assert!((v.active_pct.unwrap() - 50.0).abs() < 1e-9, "{v:?}");
        assert!((v.pct_of_achievable.unwrap() - 100.0).abs() < 1e-9);
        assert_eq!(v.verdict, "full_speed");
        assert!((v.bytes.unwrap() - 16.2e6).abs() < 1.0);
        // 16 MB in 12 µs = 1333 GB/s while active; achievable = the calibrated 1330 at the same clock
        assert!((v.gbs_while_active.unwrap() - 16.0e6 / 12000.0).abs() < 1e-6);
        assert!((v.achievable_gbs.unwrap() - 1330.0).abs() < 1e-6);
        // a sample only half inside the scope counts half its bytes and its overlap
        let mut half = input(2);
        half.samples[1].2 = 3000.0;
        set(&mut half, VRAM_PCT, &[37.95, 37.95]);
        set(&mut half, VRAM_BYTES, &[4.0e6, 4.0e6]);
        let a = analyze_memory(&half, Ok(&c), Some(170), scope(&half));
        let v = a.units.iter().find(|u| u.id == "vram").unwrap();
        assert!((v.bytes.unwrap() - 6.0e6).abs() < 1.0);
        assert!((v.pct_of_achievable.unwrap() - 50.0).abs() < 1e-9);
        assert_eq!(v.verdict, "below");
        // the texture path takes the max of its data and filter stages
        let mut tx = input(1);
        set(&mut tx, TEX_DATA, &[39.88]);
        set(&mut tx, TEX_FILTER, &[52.47]);
        let a = analyze_memory(&tx, Ok(&c), Some(170), scope(&tx));
        let u = a.units.iter().find(|u| u.id == "l1_tex").unwrap();
        assert!((u.pct_of_achievable.unwrap() - 52.47 / 99.0 * 100.0).abs() < 1e-9, "{u:?}");
        assert!(u.calibrated);
        // bursts: p90 at full speed, mean below
        let mut b = input(10);
        set(&mut b, L2_THR, &[104.5, 104.5, 30.0, 30.0, 30.0, 30.0, 30.0, 30.0, 30.0, 30.0]);
        let a = analyze_memory(&b, Ok(&c), Some(170), scope(&b));
        let u = a.units.iter().find(|u| u.id == "l2").unwrap();
        assert_eq!(u.verdict, "bursts", "{u:?}");
        // idle below the threshold
        let mut idle = input(3);
        set(&mut idle, L2_THR, &[2.0, 3.0, 4.9]);
        let a = analyze_memory(&idle, Ok(&c), Some(170), scope(&idle));
        assert_eq!(a.units.iter().find(|u| u.id == "l2").unwrap().verdict, "idle");
    }

    #[test]
    fn expected_latency_weights_levels_by_hits_and_vram_bytes() {
        let c = cal();
        // global loads: 90 % L1 hits; of the misses, VRAM read bytes say half went to VRAM
        let mut inp = input(1);
        set(&mut inp, GLD_HIT, &[900.0]);
        set(&mut inp, GLD_MISS, &[100.0]);
        set(&mut inp, L1_MISS_BYTES, &[100.0]);
        set(&mut inp, VRAM_READ_BYTES, &[50.0]);
        set(&mut inp, LAT_LG, &[100.0]);
        let e = expected_latency_at(&inp, 0, &c, false);
        let want = 0.9 * 27.1 + 0.1 * (0.5 * 343.3 + 0.5 * 755.3);
        assert!((e - want).abs() < 1e-9, "{e} vs {want}");
        let a = analyze_memory(&inp, Ok(&c), Some(170), scope(&inp));
        let g = a.latency.iter().find(|l| l.id == "global").unwrap();
        assert!((g.expected.unwrap() - want).abs() < 1e-9);
        assert!((g.excess.unwrap() - (100.0 - want)).abs() < 1e-9);
        assert_eq!(g.served.iter().map(|x| (x.value * 10.0).round() / 10.0).collect::<Vec<_>>(), vec![90.0, 5.0, 5.0]);
        // VRAM bytes above the L1 misses are capped: every miss went to VRAM
        set(&mut inp, VRAM_READ_BYTES, &[400.0]);
        let e = expected_latency_at(&inp, 0, &c, false);
        assert!((e - (0.9 * 27.1 + 0.1 * 755.3)).abs() < 1e-9);
        // texture: all L1 hits, filter / data ratio of bilinear → the bilinear L1 latency
        let mut t = input(1);
        set(&mut t, TEX_HIT, &[1000.0]);
        set(&mut t, TEX_MISS, &[0.0]);
        set(&mut t, TEX_DATA, &[40.0]);
        set(&mut t, TEX_FILTER, &[40.0]);
        assert!((expected_latency_at(&t, 0, &c, true) - 112.0).abs() < 1e-9);
        // point sampling (ratio of the fetch case) → the fetch L1 latency; halfway → halfway
        set(&mut t, TEX_FILTER, &[40.0 * 24.9 / 99.7]);
        assert!((expected_latency_at(&t, 0, &c, true) - 88.0).abs() < 1e-6);
        let (p, b) = c.filter_ratios();
        set(&mut t, TEX_FILTER, &[40.0 * (p + b) / 2.0]);
        assert!((expected_latency_at(&t, 0, &c, true) - 100.0).abs() < 1e-6);
        // per-sample weighting: a heavy sample dominates
        let mut w = input(2);
        set(&mut w, GLD_HIT, &[1000.0, 1.0]);
        set(&mut w, GLD_MISS, &[0.0, 0.0]);
        set(&mut w, LAT_LG, &[30.0, 1000.0]);
        let a = analyze_memory(&w, Ok(&c), Some(170), scope(&w));
        let g = a.latency.iter().find(|l| l.id == "global").unwrap();
        assert!((g.measured.unwrap() - (30.0 * 1000.0 + 1000.0) / 1001.0).abs() < 1e-9);
        assert!((g.expected.unwrap() - 27.1).abs() < 1e-9);
    }

    #[test]
    fn excess_split_and_queue_weights() {
        assert_eq!(queue_weight(0.5), 1.0);
        assert!((queue_weight(2.0) - 19.0).abs() < 1e-9); // capped at 0.95
        assert_eq!(queue_weight(f64::NAN), 0.0);
        // weights summing over 1: everything attributed in proportion
        let (p, rest) = split_excess(30.0, &[2.0, 1.0]);
        assert!((p[0] - 20.0).abs() < 1e-9 && (p[1] - 10.0).abs() < 1e-9 && rest.abs() < 1e-9);
        // under 1: only that share, the rest is unexplained
        let (p, rest) = split_excess(30.0, &[0.2, 0.1]);
        assert!((p[0] - 6.0).abs() < 1e-9 && (p[1] - 3.0).abs() < 1e-9 && (rest - 21.0).abs() < 1e-9);
        let (p, rest) = split_excess(-5.0, &[1.0]);
        assert_eq!((p, rest), (vec![0.0], 0.0));
    }

    #[test]
    fn missing_calibration_says_so() {
        let cals = vec![cal()];
        let e = match_calibration(&cals, Some("NVIDIA GeForce RTX 4090"), TraceClocks::default()).unwrap_err();
        assert!(e.contains("No memory calibration for NVIDIA GeForce RTX 4090") && e.contains("RTX 5090"), "{e}");
        assert!(match_calibration(&cals, None, TraceClocks::default()).is_err());
        // name match ignores case and spacing; clocks within tolerance
        let ok = match_calibration(&cals, Some("nvidia  geforce rtx 5090"), TraceClocks { gpc_lock_mhz: Some(2010.0), vram_mhz: Some(13800.0) });
        assert!(ok.is_ok());
        // VRAM clock of a pure-Vulkan process (13988 MHz, +1.45 %) is beyond the 0.5 % tolerance
        let e = match_calibration(&cals, Some("NVIDIA GeForce RTX 5090"), TraceClocks { gpc_lock_mhz: Some(2017.5), vram_mhz: Some(13988.0) }).unwrap_err();
        assert!(e.contains("other clocks"), "{e}");
        // the analysis without a calibration: measured values, no expected ones, verdicts say uncalibrated
        let mut inp = input(2);
        set(&mut inp, VRAM_PCT, &[60.0, 60.0]);
        set(&mut inp, VRAM_BYTES, &[1e6, 1e6]);
        set(&mut inp, GLD_HIT, &[100.0, 100.0]);
        set(&mut inp, GLD_MISS, &[0.0, 0.0]);
        set(&mut inp, LAT_LG, &[40.0, 40.0]);
        let a = analyze_memory(&inp, Err("No memory calibration for X".into()), Some(170), scope(&inp));
        assert!(a.calibration.is_none());
        assert_eq!(a.calibration_note.as_deref(), Some("No memory calibration for X"));
        let v = a.units.iter().find(|u| u.id == "vram").unwrap();
        assert!(!v.calibrated && v.achievable_gbs.is_none() && v.requested_full_speed.is_none());
        assert!((v.pct_of_achievable.unwrap() - 60.0).abs() < 1e-9); // of Nsight's peak
        assert!(v.summary.contains("of Nsight's peak"));
        let g = a.latency.iter().find(|l| l.id == "global").unwrap();
        assert_eq!(g.measured, Some(40.0));
        assert_eq!(g.expected, None);
        assert_eq!(g.verdict, "uncalibrated");
        assert!(a.verdict.contains("not calibrated"));
    }

    #[test]
    fn texture_excess_goes_to_the_busy_pipeline() {
        // gather_far-like: texture reads all L1 hits, filter stage 52 %, data 39 %, L2 idle, measured 145
        let c = cal();
        let mut inp = input(4);
        set(&mut inp, TEX_HIT, &[1e7; 4]);
        set(&mut inp, TEX_MISS, &[1e4; 4]);
        set(&mut inp, TEX_DATA, &[39.0; 4]);
        set(&mut inp, TEX_FILTER, &[52.0; 4]);
        set(&mut inp, L1_THR, &[52.0; 4]);
        set(&mut inp, L2_THR, &[2.6; 4]);
        set(&mut inp, LAT_TEX, &[145.0; 4]);
        let a = analyze_memory(&inp, Ok(&c), Some(170), scope(&inp));
        let t = a.latency.iter().find(|l| l.id == "texture").unwrap();
        assert!(t.expected.unwrap() > 111.0 && t.expected.unwrap() < 113.0, "{t:?}");
        let total: f64 = t.causes.iter().filter_map(|c| c.cycles).sum::<f64>() + t.unexplained.unwrap();
        // causes under half a cycle are not listed
        assert!((total - t.excess.unwrap()).abs() < 2.0, "causes add up to the excess: {total} vs {:?}", t.excess);
        let top = t.causes.iter().max_by(|a, b| a.cycles.unwrap_or(0.0).total_cmp(&b.cycles.unwrap_or(0.0))).unwrap();
        assert_eq!(top.id, "l1_pipeline");
        assert!(t.causes.iter().all(|c| c.estimate));
        assert!(t.causes.iter().any(|c| c.id == "filtering"), "ratio 1.33 > bilinear: heavier filtering");
    }

    /// The newest embedded RTX 5090 result (file names end in the date).
    fn newest_5090() -> (&'static str, &'static str) {
        // the newest memory calibration (a pipes-only result has no latency or bandwidth)
        *BUILTIN_CALIBRATIONS
            .iter()
            .filter(|(n, j)| n.contains("rtx-5090") && parse_calibration(j, n).is_ok_and(|c| c.has_memory()))
            .max_by_key(|(n, _)| *n)
            .expect("RTX 5090 result embedded")
    }

    #[test]
    fn parses_the_real_result_file() {
        let (name, json) = newest_5090();
        assert!(name.ends_with("2026-11-20.json"), "{name}");
        let c = parse_calibration(json, name).unwrap();
        assert_eq!(c.gpu, "NVIDIA GeForce RTX 5090");
        assert_eq!(c.sm_count, Some(170));
        assert!((c.latency("global_ld", "L1").unwrap() - 27.07).abs() < 0.05);
        assert!((c.latency("global_ld", "L2").unwrap() - 343.3).abs() < 0.1);
        assert!((c.latency("global_ld", "VRAM").unwrap() - 755.3).abs() < 0.1);
        assert!((c.latency("tex_fetch", "L1").unwrap() - 88.05).abs() < 0.1);
        assert!((c.latency("tex_linear", "L1").unwrap() - 112.07).abs() < 0.1);
        assert!((c.latency("shared_ld", "shared").unwrap() - 21.0).abs() < 0.01);
        assert!((c.latency("global_ld", "VRAM+TLB1").unwrap() - 763.6).abs() < 0.1, "the TLB plateau keeps its own level");
        // Bandwidth references of the 2026-11-20 rerun (variants of shaders/bw_ld.comp); the 2026-11-19 kernel spilled
        // registers and is excluded (kept in the file for comparison).
        assert!(c.bandwidth.iter().all(|b| !b.case.starts_with("bw_global_128_")), "spilling cases are not full-speed cases");
        assert!((c.full_speed_pct("VidL2 Throughput", "", "L2").unwrap() - 98.4).abs() < 0.1);
        assert!((c.full_speed_pct("VRAM Total Bandwidth", "", "VRAM").unwrap() - 77.1).abs() < 0.1);
        assert!((c.full_speed_pct(LG_DATA_STAGE, "bw_global", "L1").unwrap() - 98.6).abs() < 0.1);
        assert!((c.full_speed_pct("L1TEX LSU Data-Stage Throughput", "bw_global", "L1").unwrap() - 98.6).abs() < 0.1);
        let l1 = c.fastest_case("bw_global", "L1").unwrap();
        assert_eq!(l1.case, "bw_ld_l1_64K_w4_u8_ro");
        assert!((l1.requested_bytes_per_clk_sm.unwrap() - 126.2).abs() < 0.1);
        assert!((c.fastest_case("bw_global", "L2").unwrap().requested_gbs.unwrap() - 5443.1).abs() < 0.5);
        assert!((c.fastest_case("bw_global", "VRAM").unwrap().requested_gbs.unwrap() - 1362.5).abs() < 0.5);
        assert!((c.full_speed_gbs("VidL2 Sectors", "", "L2").unwrap().0 - 5438.7).abs() < 0.5);
        assert!((c.fastest_case("bw_shared", "shared").unwrap().requested_bytes_per_clk_sm.unwrap() - 127.2).abs() < 0.1);
        assert!((c.gpc_mhz.unwrap() - 2017.5).abs() < 0.1 && (c.vram_mhz.unwrap() - 13788.2).abs() < 0.1);
        let (p, b) = c.filter_ratios();
        assert!((p - 0.25).abs() < 0.01 && (b - 1.0).abs() < 0.01, "{p} {b}");
        assert!(calibrations().iter().any(|x| x.gpu == c.gpu));
        assert!(parse_calibration("{}", "x").is_err());
    }

    #[test]
    fn pipes_only_result_gives_pipe_peaks_not_memory() {
        let json = r#"{"gpu": "NVIDIA GeForce RTX 5090", "created": "2026-12-01", "device": {"sm_count": 170},
            "clocks": {"gpc_mhz": {"median": 2017.5}, "vram_mhz": {"median": 13988.0}},
            "calibration": {"latency": {}, "bandwidth": {}, "pipes": {
                "SM FMA Pipe Throughput": {"case": "pipe_ffma_u16", "instruction": "FFMA", "peak_warp_inst_per_clk_per_sm": {"median": 4.0}},
                "SM XU Pipe Throughput": {"case": "pipe_rsq_u16", "peak_warp_inst_per_clk_per_sm": {"median": 0.5}},
                "SM Uniform Pipe Active": {"case": "x", "peak_warp_inst_per_clk_per_sm": {"n": 0}}}}}"#;
        let p = parse_calibration(json, "pipes.json").unwrap();
        assert!(!p.has_memory());
        assert_eq!(p.pipes.len(), 2, "a peak without a median is skipped");
        assert_eq!(p.pipe_peak("SM FMA Pipe Throughput").map(|x| (x.peak_ipc, x.instruction.as_deref())), Some((4.0, Some("FFMA"))));
        let mem = cal();
        let cals = vec![mem.clone(), p.clone()];
        let clocks = TraceClocks { gpc_lock_mhz: Some(2017.5), vram_mhz: Some(13788.0) };
        assert_eq!(match_calibration(&cals, Some("NVIDIA GeForce RTX 5090"), clocks).unwrap().created, "2026-11-19", "pipes-only file is no memory calibration");
        assert_eq!(match_pipe_calibration(&cals, Some("nvidia  geforce rtx 5090")).unwrap().created, "2026-12-01", "pipes match by name, any clock");
        assert!(match_pipe_calibration(&cals, Some("NVIDIA GeForce RTX 4090")).is_none());
        assert!(match_pipe_calibration(&[mem], Some("NVIDIA GeForce RTX 5090")).is_none(), "no pipe results");

        // lanes: busy SM-cycles per µs (pipe scale) and % of peak both turn into instructions per cycle per SM
        let stall = crate::StallScale::new(Some(170), Some(2000.0));
        let lane = |name: &str, scale: crate::LaneScale, unit: &str| crate::ViewLane {
            lane: crate::LaneSpec { metric_index: 1, sub_index: 0, scale },
            metric_name: name.into(),
            label: name.into(),
            unit: unit.into(),
            max_value: 100.0,
            color: None,
            sums: false,
            pass_unit: unit.into(),
            peak_ipc: None,
            ipc_per_value: None,
        };
        let mut views = vec![crate::MetricView {
            id: "compute".into(),
            label: "Compute".into(),
            description: String::new(),
            groups: vec![crate::ViewGroup {
                id: "cp_pipes".into(),
                label: "pipes".into(),
                stacked: false,
                lanes: vec![
                    lane("SM FMA Pipe Throughput", crate::LaneScale::Pipe, "cycles/µs"),
                    lane("SM XU Pipe Throughput", crate::LaneScale::None, "% of peak"),
                    lane("SM ALU Pipe Throughput", crate::LaneScale::Pipe, "cycles/µs"),
                ],
                stats: vec![],
            }],
        }];
        crate::apply_pipe_peaks(&mut views, &p, &stall);
        let l = &views[0].groups[0].lanes;
        // FMA at 50 %: 0.5 × 170 SMs × 2000 cycles/µs busy → 2 instructions per cycle per SM
        assert!((170_000.0 * l[0].ipc_per_value.unwrap() - 2.0).abs() < 1e-9);
        assert_eq!(l[0].peak_ipc, Some(4.0));
        assert!((50.0 * l[1].ipc_per_value.unwrap() - 0.25).abs() < 1e-12, "XU 50 % of 0.5");
        assert!(l[2].peak_ipc.is_none() && l[2].ipc_per_value.is_none(), "ALU not measured");
    }

    #[test]
    fn newest_matching_calibration_wins() {
        let cals: Vec<MemCalibration> =
            BUILTIN_CALIBRATIONS.iter().filter(|(n, _)| n.contains("rtx-5090")).map(|(n, j)| parse_calibration(j, n).unwrap()).collect();
        assert!(cals.len() >= 2, "both RTX 5090 results embedded");
        let clocks = TraceClocks { gpc_lock_mhz: Some(2017.6), vram_mhz: Some(13788.2) };
        let c = match_calibration(&cals, Some("NVIDIA GeForce RTX 5090"), clocks).unwrap();
        assert_eq!(c.created, "2026-11-20");
        // The older file keeps its own (LSU data-stage) L1 reference: the Local+Global counter falls back to it.
        let old = cals.iter().find(|x| x.created == "2026-11-19").unwrap();
        assert!((old.full_speed_pct(LG_DATA_STAGE, "bw_global", "L1").unwrap() - 96.0).abs() < 0.1);
    }

    #[test]
    fn computed_lanes_cover_units_and_latency() {
        let c = cal();
        let mut inp = input(1);
        set(&mut inp, VRAM_PCT, &[37.95]);
        assert!((mem_lane_value(MEM_LANE_BASE + 4, &inp, 0, &c) - 50.0).abs() < 1e-9);
        assert!(mem_lane_value(MEM_LANE_BASE + 5, &inp, 0, &c).is_nan(), "no reads: no expected latency");
        assert!(is_mem_lane(MEM_LANE_BASE) && !is_mem_lane(363));
        assert!(mem_lane_slots(MEM_LANE_BASE + 6).contains(&TEX_FILTER));
        for l in MEM_LANES {
            assert!(!mem_lane_slots(l.index).is_empty(), "{}", l.label);
        }
    }
}
