//! Shared data model. This is the contract between ngfx ingest, the DuckDB store, the Tauri
//! commands and the UI (mirrored by hand in `src/api/types.ts`). Change both sides together.
//!
//! Conventions
//! - Times are nanoseconds relative to the trace start, as `f64` (exact below 2^53 ns ≈ 104 days),
//!   so they cross the IPC boundary into JavaScript without loss.
//! - Every row carries the store-assigned `TraceId`.
//! - JSON field names are camelCase.

use serde::{Deserialize, Serialize};

mod breakdown;
pub use breakdown::*;
mod insight;
pub use insight::*;
mod occupancy;
pub use occupancy::*;
mod labels;
pub use labels::*;
mod allmetrics;
pub use allmetrics::*;
mod buckets;
pub use buckets::*;
mod memory;
pub use memory::*;
mod activity;
pub use activity::*;
mod atomics;
pub use atomics::*;
mod raytracing;
pub use raytracing::*;
mod exact;
pub use exact::*;
mod shaderprof;
pub use shaderprof::*;

/// Store-assigned trace id.
pub type TraceId = i64;

/// A metric is addressed by its GPU Trace metric index and sub-metric index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetricKey {
    pub metric_index: u32,
    pub sub_index: u32,
}

/// Where the trace came from and how it was collected. Shown in the trace header.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceMeta {
    pub id: TraceId,
    /// Absolute path of the `.ngfx-gputrace` file.
    pub path: String,
    /// Display name (file stem unless renamed).
    pub name: String,
    /// Unix epoch milliseconds of the import.
    pub imported_at_ms: i64,
    /// Process name of the traced application, when known.
    pub app_name: Option<String>,
    /// GPU name, e.g. "NVIDIA GeForce RTX 5090".
    pub gpu_name: Option<String>,
    /// GPU Trace setting "GPU Clocks", e.g. "Locked to Base". Always shown next to timings.
    pub gpu_clocks: Option<String>,
    /// Metric set name, e.g. "Top-Level Triage".
    pub metric_set: Option<String>,
    /// PM sample duration in ns (24347 at 4000 MB/s, 6086 at 16000 MB/s).
    pub sample_interval_ns: Option<f64>,
    /// Warp state sampling interval in cycles.
    pub warp_sampling_interval: Option<u32>,
    /// PM bandwidth limit used for collection, MB/s, when known.
    pub pm_bandwidth_mb: Option<u32>,
    /// Whole trace duration.
    pub duration_ns: f64,
    pub frame_count: u32,
    pub action_count: u32,
    /// Metrics are only valid for actions ending before this time (counter buffer may run out).
    /// `None` = whole trace covered.
    pub metric_coverage_end_ns: Option<f64>,
    /// How frames were found: "api" (present/frame boundaries) or "period" (repeating action pattern).
    pub frame_source: String,
    /// Notices from Nsight worth surfacing (dropped samples, merged samples, missing events).
    pub warnings: Vec<String>,
    /// State of the SM breakdown analysis (feature 3), run as a separate "analyze" job after import.
    #[serde(default)]
    pub analysis: AnalysisState,
    /// Screenshots Nsight stored in the trace (`trace_info.screenshot_count`, read at import). `None` = not read yet
    /// (traces imported before schema v13: `ensure_trace_screenshots` reads them from the file on first open).
    #[serde(default)]
    pub screenshot_count: Option<u32>,
    /// Session setting "Collect Screenshot" as the trace reports it (e.g. "Yes"), when known.
    #[serde(default)]
    pub collect_screenshot: Option<String>,
}

/// One screenshot Nsight stored in a trace (`get_trace_info query=screenshots`). Nsight attaches no frame or time to
/// it: it is the frame the application presented at the end of the capture (with the application's own UI).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceScreenshot {
    pub index: u32,
    pub width: u32,
    pub height: u32,
    /// Size of the PNG as stored in the trace.
    pub byte_count: u64,
    /// A downscaled PNG (≈ 320 px wide) is stored too.
    pub has_thumb: bool,
}

/// `ensure_trace_screenshots`: the trace's screenshots, read from its `.ngfx-gputrace` file when the import predates
/// them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceScreenshots {
    /// `None` = unknown (the file is missing, or reading it failed).
    pub count: Option<u32>,
    pub screenshots: Vec<TraceScreenshot>,
    /// The trace file is no longer at `TraceMeta::path` (nothing could be read).
    pub file_missing: bool,
    /// Why reading the file failed (ngfx-mcp missing, …).
    pub error: Option<String>,
}

/// `show_trace_in_folder`: what Explorer was asked to show.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevealResult {
    /// The trace file was selected in its folder; false: it is missing and `path` is its nearest existing parent folder.
    pub file_found: bool,
    pub path: String,
}

/// One frame. Index is 0-based in trace order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Frame {
    pub index: u32,
    pub start_ns: f64,
    pub end_ns: f64,
}

/// A GPU queue. `row` is the timeline row index assigned by ingest (stable, 0-based).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Queue {
    pub device_index: u32,
    pub queue_index: u32,
    pub row: u32,
    /// e.g. "graphics", "compute", "copy".
    pub kind: String,
    pub name: String,
}

/// A GPU action (draw, dispatch, copy, clear, ...), from `queue_ranges kind=actions`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Action {
    /// Global 0-based index in trace order across all queues (the store's primary key with trace id).
    pub id: u32,
    pub queue_row: u32,
    /// Index of the action within its queue as Nsight numbers it (`queue_range_index`).
    pub queue_range_index: u32,
    /// Frame containing the action start, if any.
    pub frame: Option<u32>,
    /// Name as Nsight reports it, e.g. "vkCmdDispatch (15)".
    pub name: String,
    /// Name with the trailing " (n)" removed, e.g. "vkCmdDispatch".
    pub base_name: String,
    pub start_ns: f64,
    pub end_ns: f64,
    /// Identity of the pass across frames (see `PassKey`).
    pub pass_key: u32,
    /// Innermost enclosing marker id, if any.
    pub marker: Option<u32>,
    /// Pipeline binding (`QueueRange` id of kind `Pipeline`) the action ran under, if known.
    pub pipeline: Option<u32>,
    /// Best display name, most specific debug name first: "<pipeline debug name> · <API call>" when the
    /// pipeline has a debug name (not a raw "0x… | VkPipeline" handle), else the API call name.
    /// Marker context is shown by the marker rows, so it is not repeated here.
    pub label: String,
}

/// A debug marker (`vkCmdBeginDebugUtilsLabelEXT` etc.). Nested markers form a tree via `parent`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Marker {
    pub id: u32,
    pub queue_row: u32,
    pub parent: Option<u32>,
    pub depth: u32,
    pub name: String,
    pub start_ns: f64,
    pub end_ns: f64,
    pub frame: Option<u32>,
}

/// Kind of a GPU queue range other than actions and markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RangeKind {
    Submit,
    CommandBuffer,
    Pipeline,
    Barrier,
    Sync,
}

impl RangeKind {
    /// Stable small integer used in the packed range buffer.
    pub fn code(self) -> u8 {
        match self {
            RangeKind::Submit => 0,
            RangeKind::CommandBuffer => 1,
            RangeKind::Pipeline => 2,
            RangeKind::Barrier => 3,
            RangeKind::Sync => 4,
        }
    }
}

/// A queue range from `queue_ranges kind=submits|command_buffers|pipelines|barriers|sync_events`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueRange {
    /// Global 0-based id within the trace, in (kind, queue row, index) order.
    pub id: u32,
    pub kind: RangeKind,
    pub queue_row: u32,
    /// Nsight's index within the queue and kind.
    pub index: u32,
    /// Name as Nsight reports it, e.g. "InterlockColor | VkPipeline", "vkQueueSubmit2 (0)".
    pub name: String,
    /// Object debug name when one was set ("InterlockColor"); None for raw handles
    /// ("0x0000… | VkPipeline") and API-call names.
    pub debug_name: Option<String>,
    pub start_ns: f64,
    pub end_ns: f64,
    pub frame: Option<u32>,
}

/// One API call from `get_timeline_events query=api_events`, in call order. Times are when the call's
/// GPU work ran (GPU Trace does not expose CPU-side call times); rangeless calls (descriptor binds,
/// push constants…) have none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiEvent {
    /// Nsight's event_index (0-based, call order).
    pub index: u32,
    pub queue_row: Option<u32>,
    pub frame: Option<u32>,
    /// e.g. "vkCmdBindPipeline".
    pub function_name: String,
    /// Nsight call_type: "action", "barrier", "bind_pipeline", "begin_marker", "end_marker", "submit",
    /// "generic_rangeless", …
    pub call_type: String,
    /// Innermost marker id (store marker id), if any.
    pub marker: Option<u32>,
    /// Linked action id when `call_type == "action"`.
    pub action: Option<u32>,
    /// Linked queue range id (pipeline, barrier, submit) for other ranged calls.
    pub range: Option<u32>,
    pub start_ns: Option<f64>,
    pub end_ns: Option<f64>,
}

/// One page of API events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiEventPage {
    pub total: u32,
    pub offset: u32,
    pub events: Vec<ApiEvent>,
}

/// A pass = the same piece of work recognised in every frame, so stats can be computed across frames.
/// With markers: the marker path ("Frame/Lighting/Shadows") plus the action's ordinal inside that marker.
/// Without markers: the action's position inside its frame plus its base name ("#14 vkCmdDispatch").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PassKey {
    pub key: u32,
    pub label: String,
    pub queue_row: u32,
    /// Median start offset inside the frame, for sorting passes in frame order.
    pub order_ns: f64,
}

/// A foreign GPU context (another process) occupying the GPU: the interference lane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextRange {
    pub process_name: String,
    pub pid: Option<u32>,
    /// True when this is the traced application's own context.
    pub is_target: bool,
    pub start_ns: f64,
    pub end_ns: f64,
}

/// A metric from the trace's catalog (`get_metric_catalog query=metrics`), one row per sub-metric.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetricInfo {
    pub key: MetricKey,
    /// Display name, e.g. "SM Throughput".
    pub name: String,
    /// Counter id, e.g. "GPUTrace.sm__throughput.avg.pct_of_peak_sustained_elapsed".
    pub full_id: String,
    pub category: String,
    pub description: String,
    /// e.g. "rate_percent", "rate", "count".
    pub value_type: Option<String>,
    pub max_value: Option<f64>,
    /// True when the time series was imported (metric lanes are available).
    pub has_series: bool,
    /// True when per-action values were imported (pass stats are available).
    pub has_values: bool,
}

/// Distribution of one quantity across frames.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub n: u32,
    pub mean: f64,
    pub median: f64,
    pub p5: f64,
    pub p95: f64,
    pub min: f64,
    pub max: f64,
    /// Coefficient of variation = stddev / mean (0 when mean is 0). The UI flags values with a high CV
    /// as unreliable: with identical frames it measures the sampling error, not real variation.
    pub cv: f64,
}

/// Stats for one pass over a frame range.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PassStats {
    pub pass: PassKey,
    pub duration_ns: Stats,
    /// Per requested metric: stats across the frames of the range from Nsight's exact per-action values; `None`
    /// while an instance has no exact value yet (`pending`) or when no frame had a value (beyond metric coverage).
    pub metrics: Vec<(MetricKey, Option<Stats>)>,
    /// Per requested metric: instances in range still without an exact value (0 = complete).
    #[serde(default)]
    pub pending: Vec<u32>,
}

/// One pass's value in each frame, for sparklines and histograms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PassFrameValue {
    pub frame: u32,
    pub action_id: u32,
    pub duration_ns: f64,
    /// Nsight's exact value (or the spot-checked local value of a stall metric); `None` = none (yet).
    pub value: Option<f64>,
    /// No exact value stored yet: fetched on demand ("…" in the UI), never replaced by a sample estimate.
    #[serde(default)]
    pub pending: bool,
}

/// Downsampled metric series for a lane: min/max envelope per bucket so spikes survive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesEnvelope {
    pub key: MetricKey,
    /// Bucket start times, ns.
    pub t: Vec<f64>,
    pub min: Vec<f32>,
    pub max: Vec<f32>,
    pub mean: Vec<f32>,
}

/// Everything the UI needs for a trace except the bulk arrays.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceDetail {
    pub meta: TraceMeta,
    pub frames: Vec<Frame>,
    pub queues: Vec<Queue>,
    pub markers: Vec<Marker>,
    pub passes: Vec<PassKey>,
    pub contexts: Vec<ContextRange>,
    pub metrics: Vec<MetricInfo>,
    /// Unique action display labels (`Action::label`); the packed action buffer refers to them by index.
    pub action_names: Vec<String>,
    /// Unique queue-range display names (debug name when set, else Nsight's name); the packed range
    /// buffer refers to them by index.
    pub range_names: Vec<String>,
    /// Number of API events (for the API calls panel).
    pub api_event_count: u32,
    /// Passes whose label names the shaders they run (traces without debug names): the API-call label and
    /// where the shader names come from, for tooltips. Empty when no label was derived.
    #[serde(default)]
    pub pass_label_notes: Vec<PassLabelNote>,
    /// How the trace was captured, when the app collected it or its data shows shader-profiling settings
    /// (per-line SASS counters). `None` = nothing known beyond `meta`.
    #[serde(default)]
    pub capture: Option<CaptureInfo>,
}

/// Binary layout of the packed queue-range buffer returned by `get_ranges_packed`, little endian,
/// `RANGE_RECORD_BYTES` per range in id order:
/// `f64 start_ns | f64 end_ns | u32 name_index | u32 frame (u32::MAX = none) | u16 queue_row | u8 kind code | u8 has_debug_name | u32 index`
pub const RANGE_RECORD_BYTES: usize = 32;

/// Encode queue ranges into the packed layout above.
pub fn pack_ranges(ranges: &[QueueRange], name_index: impl Fn(&QueueRange) -> u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(ranges.len() * RANGE_RECORD_BYTES);
    for r in ranges {
        out.extend_from_slice(&r.start_ns.to_le_bytes());
        out.extend_from_slice(&r.end_ns.to_le_bytes());
        out.extend_from_slice(&name_index(r).to_le_bytes());
        out.extend_from_slice(&r.frame.unwrap_or(u32::MAX).to_le_bytes());
        out.extend_from_slice(&(r.queue_row as u16).to_le_bytes());
        out.push(r.kind.code());
        out.push(u8::from(r.debug_name.is_some()));
        out.extend_from_slice(&r.index.to_le_bytes());
    }
    out
}

/// Binary layout of the packed action buffer returned by `get_actions_packed`, little endian,
/// `ACTION_RECORD_BYTES` per action, in action id order:
/// `f64 start_ns | f64 end_ns | u32 name_index | u32 pass_key | u32 frame (u32::MAX = none) | u16 queue_row | u16 depth`
/// `depth` = marker nesting depth of the action (0 without markers).
pub const ACTION_RECORD_BYTES: usize = 32;

/// Encode actions into the packed layout above. `name_index` maps each action to `TraceDetail::action_names`.
pub fn pack_actions(actions: &[Action], name_index: impl Fn(&Action) -> u32, depth: impl Fn(&Action) -> u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(actions.len() * ACTION_RECORD_BYTES);
    for a in actions {
        out.extend_from_slice(&a.start_ns.to_le_bytes());
        out.extend_from_slice(&a.end_ns.to_le_bytes());
        out.extend_from_slice(&name_index(a).to_le_bytes());
        out.extend_from_slice(&a.pass_key.to_le_bytes());
        out.extend_from_slice(&a.frame.unwrap_or(u32::MAX).to_le_bytes());
        out.extend_from_slice(&(a.queue_row as u16).to_le_bytes());
        out.extend_from_slice(&depth(a).to_le_bytes());
    }
    out
}

/// Import settings. Defaults follow the Phase 0 measurements (docs/CONTRACT.md).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ImportOptions {
    /// Metric display names to import as series and per-action values. Empty = `DEFAULT_METRICS`.
    pub metrics: Vec<String>,
    /// Fetch Nsight's exact per-action `value` (≈0.6 ms per action per metric) instead of deriving it
    /// from the series locally. Derived values are close but not identical.
    pub exact_values: bool,
    /// Cap on frames whose per-action values are fetched (metrics usually stop earlier anyway).
    pub max_value_frames: u32,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self { metrics: Vec::new(), exact_values: true, max_value_frames: 200 }
    }
}

/// Metrics imported when `ImportOptions::metrics` is empty (names as in the Top-Level Triage catalog). A default
/// absent from a trace's catalog is skipped without a warning (the Thor GB10B names on a desktop GPU and the reverse).
pub const DEFAULT_METRICS: &[&str] = &[
    "SM Throughput",
    "L1TEX Throughput",
    "VRAM Total Bandwidth",
    "SM Issue Stage Throughput",
    "CS Register Allocation (Sync)",
    "Pixel Register Allocation",
    "Active Thread Groups in SM (sync)",
    "L2 Throughput",
    "GPU Reads",
    "GPU Writes",
    "CS SM Warp Occupancy",
];

/// Live collection request (`gpu_trace.launch_session`, mode collect).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectRequest {
    pub executable: String,
    pub arguments: Vec<String>,
    pub working_dir: Option<String>,
    /// "frame" | "submit" | "timer"
    pub trigger_type: String,
    /// Frame index, submit count or delay in ms depending on `trigger_type`.
    pub trigger_value: u32,
    /// Exactly one of these is used: frames for presenting apps, submits for headless apps.
    pub limit_frames: Option<u32>,
    pub limit_submits: Option<u32>,
    pub preset: CollectPreset,
}

/// Collection presets. Bandwidths come from the Phase 0 overhead sweep; 32000 MB/s is never used
/// (unstable: some runs add ~7.5 µs to most passes with no warning).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CollectPreset {
    /// 4000 MB/s, 24 µs samples: timings within noise of an unprofiled run.
    Timing,
    /// 16000 MB/s, 6 µs samples: best stable metric resolution, < 1% frame overhead. The 4 GiB PM buffer
    /// then holds only ~0.27–0.34 s of GPU time (half or a quarter of that when the driver refuses 4 GiB and
    /// `ingest::collect_verified` falls back to a smaller buffer); it shortens the capture if the buffer overflows.
    Metrics,
    /// Every documented shader-profiling option on: the Metrics bandwidth, the most PC samples per PM interval per SM
    /// (`SHADER_PROFILING_PC_SAMPLES`: warp sampling every 512 cycles, 4x the default's samples) and the per-line SASS
    /// counters (`per_line_active_threads_per_warp`). Nsight applies the SASS counters only when replaying a capture
    /// ("SASS counter collection is only supported on a replayer"): a live app capture keeps unperturbed timings and
    /// has no SASS counters (`CaptureInfo::timings_perturbed` follows what Nsight applied).
    ShaderProfiling,
}

/// `pc_samples_per_pm_interval_per_sm` of the ShaderProfiling preset (schema range 1–2000; omitted = the
/// architecture default). Measured 2026-11-21 on RTX 5090 (a path-tracing compute workload, 10 frames, 16000 MB/s): default = 5.7 M PC
/// samples, warp sampling every 2048 cycles, 6 µs PM samples; 30 = 11.3 M, 1024 cycles, 8 µs (samples merged);
/// 100 = 22.7 M, 512 cycles, 16 µs; 500 = 22.6 M, 512, 60 µs; 2000 = 22.5 M, 512, 224 µs. 100 reaches the 512-cycle
/// floor with the shortest PM samples. See docs/CONTRACT.md "Shader profiling preset".
pub const SHADER_PROFILING_PC_SAMPLES: u32 = 100;

impl CollectPreset {
    pub fn pm_bandwidth_mb(self) -> u32 {
        match self {
            CollectPreset::Timing => 4000,
            CollectPreset::Metrics | CollectPreset::ShaderProfiling => 16000,
        }
    }

    /// `pc_samples_per_pm_interval_per_sm` to send (None = the architecture default).
    pub fn pc_samples_per_pm_interval_per_sm(self) -> Option<u32> {
        match self {
            CollectPreset::ShaderProfiling => Some(SHADER_PROFILING_PC_SAMPLES),
            _ => None,
        }
    }

    /// `per_line_active_threads_per_warp`: the per-line SASS counters.
    pub fn per_line_sass_counters(self) -> bool {
        matches!(self, CollectPreset::ShaderProfiling)
    }

    /// serde name ("timing", "metrics", "shaderProfiling").
    pub fn as_str(self) -> &'static str {
        match self {
            CollectPreset::Timing => "timing",
            CollectPreset::Metrics => "metrics",
            CollectPreset::ShaderProfiling => "shaderProfiling",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [CollectPreset::Timing, CollectPreset::Metrics, CollectPreset::ShaderProfiling].into_iter().find(|p| p.as_str() == s)
    }
}

/// Progress of a background job, emitted as the `job-progress` event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobProgress {
    pub job_id: u64,
    /// "import" | "collect" | "analyze"
    pub kind: String,
    /// Human label, e.g. the trace file name or executable name.
    pub label: String,
    /// e.g. "collect", "open", "timeline", "metrics", "values", "stats"; analyze jobs report "open",
    /// "metrics", "stalls", "series".
    pub phase: String,
    pub done: u64,
    pub total: u64,
    pub message: String,
    /// Analyze jobs: the trace analysed (None for other jobs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<TraceId>,
    /// Analyze jobs with an explicit window (`analyze_trace` with `t0Ns`/`t1Ns` or `frameStart`/`frameEnd`): the
    /// window `[window_start_ns, window_end_ns)` the job analyses. None for the default window (its span is in
    /// `AnalysisState::partial` once the run starts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_start_ns: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_end_ns: Option<f64>,
}

/// Final state of a background job, emitted as the `job-done` event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobDone {
    pub job_id: u64,
    pub trace_id: Option<TraceId>,
    pub error: Option<String>,
    /// True when the job ended because of `cancel_job` (then `error` is None).
    pub cancelled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_layout_is_32_bytes_per_action() {
        let a = Action {
            id: 0, queue_row: 3, queue_range_index: 0, frame: None, name: "x (0)".into(), base_name: "x".into(),
            start_ns: 1.5, end_ns: 2.5, pass_key: 7, marker: None, pipeline: None, label: "x".into(),
        };
        let b = pack_actions(&[a.clone(), a], |_| 9, |_| 2);
        assert_eq!(b.len(), 2 * ACTION_RECORD_BYTES);
        assert_eq!(f64::from_le_bytes(b[0..8].try_into().unwrap()), 1.5);
        assert_eq!(u32::from_le_bytes(b[16..20].try_into().unwrap()), 9);
        assert_eq!(u32::from_le_bytes(b[24..28].try_into().unwrap()), u32::MAX);
        assert_eq!(u16::from_le_bytes(b[28..30].try_into().unwrap()), 3);
        assert_eq!(u16::from_le_bytes(b[30..32].try_into().unwrap()), 2);
    }

    #[test]
    fn packed_layout_is_32_bytes_per_range() {
        let r = QueueRange {
            id: 0, kind: RangeKind::Pipeline, queue_row: 5, index: 77, name: "P | VkPipeline".into(),
            debug_name: Some("P".into()), start_ns: 1.0, end_ns: 3.0, frame: Some(4),
        };
        let b = pack_ranges(&[r.clone(), QueueRange { debug_name: None, frame: None, ..r }], |_| 6);
        assert_eq!(b.len(), 2 * RANGE_RECORD_BYTES);
        assert_eq!(f64::from_le_bytes(b[8..16].try_into().unwrap()), 3.0);
        assert_eq!(u32::from_le_bytes(b[16..20].try_into().unwrap()), 6);
        assert_eq!(u32::from_le_bytes(b[20..24].try_into().unwrap()), 4);
        assert_eq!(u16::from_le_bytes(b[24..26].try_into().unwrap()), 5);
        assert_eq!((b[26], b[27]), (2, 1));
        assert_eq!(u32::from_le_bytes(b[28..32].try_into().unwrap()), 77);
        assert_eq!(u32::from_le_bytes(b[52..56].try_into().unwrap()), u32::MAX);
        assert_eq!(b[59], 0);
    }
}
