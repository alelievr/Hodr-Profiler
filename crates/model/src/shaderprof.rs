//! Shader profiling capture (the ShaderProfiling collect preset): how a trace was captured, Nsight's per-line
//! SASS counters and the full per-line shader-profiler overlay. Mirrored by hand in `src/api/types.ts`.
//! See docs/CONTRACT.md "Shader profiling preset" and docs/ALL_METRICS.md "Shader profiling capture".

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{CollectPreset, StallReason};

/// Nsight's `sass_counters` of a scope (a shader or a line), as `get_shader_profile` returns them when the trace
/// was captured with `per_line_active_threads_per_warp` (else Nsight reports `available: false` and zeros).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SassCounters {
    /// Warp-level SASS instructions executed (Nsight `inst_executed`).
    pub inst_executed: u64,
    /// Thread-level instructions executed with the predicate on (Nsight `thread_inst_executed_pred_on`).
    pub thread_inst_executed_pred_on: u64,
    /// Average active threads per warp (Nsight `active_threads_per_warp`, 0–32).
    pub active_threads_per_warp: f64,
}

impl SassCounters {
    /// `sass_counters` of a payload scope; `None` when Nsight says they are not available.
    pub fn from_nsight(v: &Value) -> Option<Self> {
        if v.get("available").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        Some(SassCounters {
            inst_executed: v.get("inst_executed").and_then(Value::as_u64).unwrap_or(0),
            thread_inst_executed_pred_on: v.get("thread_inst_executed_pred_on").and_then(Value::as_u64).unwrap_or(0),
            active_threads_per_warp: v.get("active_threads_per_warp").and_then(Value::as_f64).unwrap_or(0.0),
        })
    }

    /// Derived, not an Nsight value: predicated-on threads per executed warp instruction
    /// (`thread_inst_executed_pred_on / inst_executed`). `None` without executed instructions.
    pub fn pred_on_threads_per_warp(&self) -> Option<f64> {
        (self.inst_executed > 0).then(|| self.thread_inst_executed_pred_on as f64 / self.inst_executed as f64)
    }
}

/// How a trace was captured, from the app's collect (preset + Nsight's effective configuration) and from the data
/// (SASS counters present).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureInfo {
    /// The Collect dialog's preset, when the app collected the trace.
    pub preset: Option<CollectPreset>,
    /// `pc_samples_per_pm_interval_per_sm` as Nsight applied it (effective configuration), else as requested.
    pub pc_samples_per_pm_interval_per_sm: Option<u32>,
    /// `pc_sampling_interval_cycles` of the effective configuration.
    pub pc_sampling_interval_cycles: Option<u32>,
    /// Per-line SASS counters were requested and Nsight kept them on (effective configuration).
    pub per_line_sass_counters: bool,
    /// Shaders of the trace carry Nsight SASS counters (found by the analysis).
    pub sass_counters_found: bool,
    /// Timings of this trace must not be compared with other captures (a shader-profiling capture).
    pub timings_perturbed: bool,
    /// One line for the UI / MCP, e.g. "Shader profiling capture: timings perturbed".
    pub note: Option<String>,
}

/// The note shown for a trace whose timings are perturbed.
pub const PERTURBED_NOTE: &str = "Shader profiling capture: timings perturbed (per-line SASS counters patch the \
    shaders). Use it for instruction-level data, not for timing comparisons.";

/// The note of a live shader-profiling capture: Nsight left the SASS counters off (replayer only).
pub const LIVE_SHADER_PROFILING_NOTE: &str = "Shader profiling capture: the most PC samples (warp sampling every 512 \
    cycles); PM samples are longer than the Metrics preset's (coarser metrics on short passes). Timings are not \
    perturbed: Nsight collects per-line SASS counters only when replaying a capture.";

impl CaptureInfo {
    /// From what the app stored at collect time (`preset`, Nsight's effective `trace_configuration`) and whether the
    /// analysis found SASS counters. `None` when nothing is known.
    pub fn build(preset: Option<CollectPreset>, effective: &Value, sass_counters_found: bool) -> Option<Self> {
        if preset.is_none() && !sass_counters_found {
            return None;
        }
        // the effective configuration is flat for the applied architecture; older outcomes may nest it
        let arch = effective.get("architectures").and_then(|a| a.get(0)).unwrap_or(&Value::Null);
        let get = |k: &str| effective.get(k).or_else(|| arch.get(k));
        let num = |k: &str| get(k).and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
        let pc_samples = num("pc_samples_per_pm_interval_per_sm").or_else(|| preset.and_then(|p| p.pc_samples_per_pm_interval_per_sm()));
        let per_line = match get("per_line_active_threads_per_warp").and_then(Value::as_bool) {
            Some(b) => b,
            None => preset.is_some_and(|p| p.per_line_sass_counters()),
        };
        // only the SASS counters patch the shaders; Nsight applies them when replaying a capture, not on a live app
        let perturbed = per_line || sass_counters_found;
        Some(CaptureInfo {
            preset,
            pc_samples_per_pm_interval_per_sm: pc_samples,
            pc_sampling_interval_cycles: num("pc_sampling_interval_cycles"),
            per_line_sass_counters: per_line,
            sass_counters_found,
            timings_perturbed: perturbed,
            note: if perturbed {
                Some(PERTURBED_NOTE.to_string())
            } else if preset == Some(CollectPreset::ShaderProfiling) {
                Some(LIVE_SHADER_PROFILING_NOTE.to_string())
            } else {
                None
            },
        })
    }
}

/// One line of a shader's code with shader-profiler data over the analysis window (`get_shader_profile
/// query=line_performance`): every line with samples or executed instructions, not only the hottest 40.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShaderLine {
    /// Code file index within the shader (source file, or intermediate module).
    pub file_index: u32,
    /// File name as Nsight reports it ("gather.hlsl", "comp.10000.spv (faa5e3917b3fc3e4)").
    pub file: String,
    /// 1-based line.
    pub line: u32,
    /// The line's text (`get_shader_code query=source`), when read.
    pub text: Option<String>,
    /// Shader-profiler samples on the line (Nsight `self.sample_count`).
    pub samples: u64,
    /// Percent of the shader's samples in the window (samples / the shader's samples).
    pub pct_of_shader: f64,
    /// Stall reasons on the line, largest first, `pct` = % of the line's samples.
    pub stalls: Vec<StallReason>,
    /// Nsight's SASS counters of the line (shader-profiling captures only).
    pub sass: Option<SassCounters>,
}

/// Every line with data of one shader over the analysis window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShaderLines {
    pub shader_index: u32,
    /// "source" (debug info in the trace) or "intermediate" (SPIR-V / DXIL lines).
    pub source_type: String,
    /// The shader's samples in the window.
    pub samples: u64,
    /// The shader's SASS counters in the window (shader-profiling captures only).
    pub sass: Option<SassCounters>,
    pub window_start_ns: f64,
    pub window_end_ns: f64,
    /// Lines in the shader's code files (with or without data).
    pub code_lines: u32,
    /// Lines with data stored for the shader (before `limit`).
    pub total: u32,
    pub lines: Vec<ShaderLine>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sass_counters_only_when_available() {
        let off = json!({"active_threads_per_warp": 0.0, "available": false, "inst_executed": 0, "thread_inst_executed_pred_on": 0});
        assert_eq!(SassCounters::from_nsight(&off), None);
        let on = json!({"active_threads_per_warp": 21.5, "available": true, "inst_executed": 1000, "thread_inst_executed_pred_on": 18000});
        let s = SassCounters::from_nsight(&on).unwrap();
        assert_eq!(s.inst_executed, 1000);
        assert_eq!(s.active_threads_per_warp, 21.5);
        assert_eq!(s.pred_on_threads_per_warp(), Some(18.0));
        assert_eq!(SassCounters { inst_executed: 0, ..s }.pred_on_threads_per_warp(), None);
    }

    #[test]
    fn capture_info_from_preset_and_effective_config() {
        assert_eq!(CaptureInfo::build(None, &Value::Null, false), None);
        let m = CaptureInfo::build(Some(CollectPreset::Metrics), &json!({"per_line_active_threads_per_warp": false}), false).unwrap();
        assert!(!m.timings_perturbed && m.note.is_none() && m.pc_samples_per_pm_interval_per_sm.is_none());
        let eff = json!({"per_line_active_threads_per_warp": true, "pc_samples_per_pm_interval_per_sm": 500, "pc_sampling_interval_cycles": 2048});
        let s = CaptureInfo::build(Some(CollectPreset::ShaderProfiling), &eff, false).unwrap();
        assert!(s.timings_perturbed && s.per_line_sass_counters);
        assert_eq!(s.pc_samples_per_pm_interval_per_sm, Some(500));
        assert_eq!(s.pc_sampling_interval_cycles, Some(2048));
        assert!(s.note.as_deref().unwrap().starts_with("Shader profiling capture: timings perturbed"));
        // a live capture: Nsight turned the counters off (replayer only), timings are not perturbed
        let off = CaptureInfo::build(Some(CollectPreset::ShaderProfiling), &json!({"per_line_active_threads_per_warp": false}), false).unwrap();
        assert!(!off.per_line_sass_counters && !off.timings_perturbed);
        assert_eq!(off.note.as_deref(), Some(LIVE_SHADER_PROFILING_NOTE));
        assert_eq!(off.pc_samples_per_pm_interval_per_sm, Some(SHADER_PROFILING_PC_SAMPLES_FOR_TEST));
        // an imported trace whose data has SASS counters
        let imp = CaptureInfo::build(None, &Value::Null, true).unwrap();
        assert!(imp.timings_perturbed && imp.sass_counters_found && imp.preset.is_none());
    }

    const SHADER_PROFILING_PC_SAMPLES_FOR_TEST: u32 = crate::SHADER_PROFILING_PC_SAMPLES;

    #[test]
    fn preset_serde_and_settings() {
        assert_eq!(serde_json::to_string(&CollectPreset::ShaderProfiling).unwrap(), "\"shaderProfiling\"");
        assert_eq!(serde_json::from_str::<CollectPreset>("\"shaderProfiling\"").unwrap(), CollectPreset::ShaderProfiling);
        for p in [CollectPreset::Timing, CollectPreset::Metrics, CollectPreset::ShaderProfiling] {
            assert_eq!(CollectPreset::parse(p.as_str()), Some(p));
            assert_eq!(serde_json::to_string(&p).unwrap(), format!("\"{}\"", p.as_str()));
        }
        assert_eq!(CollectPreset::Timing.pm_bandwidth_mb(), 4000);
        assert_eq!(CollectPreset::ShaderProfiling.pm_bandwidth_mb(), CollectPreset::Metrics.pm_bandwidth_mb());
        assert!(CollectPreset::ShaderProfiling.per_line_sass_counters() && !CollectPreset::Metrics.per_line_sass_counters());
        assert_eq!(CollectPreset::Metrics.pc_samples_per_pm_interval_per_sm(), None);
    }
}
