//! Agent phase 2: shader source hotspots (analysis phase "hotspots") and evidence-checked insights
//! (`report_insight`). See docs/AGENT.md. Mirrored by hand in `src/api/types.ts`.

use serde::{Deserialize, Serialize};

use crate::{StallReason, TraceId};

// ------------------------------------------------------------------------------------------------
// Shader hotspots
// ------------------------------------------------------------------------------------------------

/// One hot source line of a shader over the analysis window (`get_shader_profile query=hotspots_shader`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HotspotLine {
    /// 0 = hottest.
    pub rank: u32,
    /// Source file name as Nsight reports it (e.g. "oitSpinlock.frag.glsl"); empty when unknown.
    pub file: String,
    /// 1-based line, when Nsight resolved one.
    pub line: Option<u32>,
    /// The source line's text, when available.
    pub line_text: Option<String>,
    pub samples: u64,
    /// Percent (0–100) of the shader's samples in the window.
    pub pct_of_shader: f64,
    /// Percent of all shader-profiler samples in the window (Nsight `percent_of_total`).
    pub pct_of_total: f64,
    /// Stall reasons on this line, largest first, `pct` = % of the line's samples.
    pub stalls: Vec<StallReason>,
    /// Nsight's SASS counters of the line (executed instructions, active threads per warp): only in traces
    /// captured with per-line SASS counters (the ShaderProfiling preset).
    #[serde(default)]
    pub sass: Option<crate::SassCounters>,
}

/// Hot lines of one shader over the analysis window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShaderHotspots {
    pub shader_index: u32,
    /// Shader samples in the window (`performance` over the same time range).
    pub samples: u64,
    /// Number of lines Nsight reported (only the hottest are stored).
    pub total_lines: u32,
    pub window_start_ns: f64,
    pub window_end_ns: f64,
    pub lines: Vec<HotspotLine>,
    /// The shader's SASS counters over the window (shader-profiling captures only).
    #[serde(default)]
    pub sass: Option<crate::SassCounters>,
    /// Lines with data stored in the full per-line table (`get_shader_lines`); 0 when not read.
    #[serde(default)]
    pub lines_stored: u32,
}

// ------------------------------------------------------------------------------------------------
// Insights
// ------------------------------------------------------------------------------------------------

/// Insight categories: the P3 stall-taxonomy groups plus frame-level kinds.
pub const INSIGHT_CATEGORIES: &[&str] = &[
    "memory_latency",
    "memory_throughput",
    "shared_memory_mio",
    "alu_execution",
    "warp_sync",
    "front_end",
    "occupancy",
    "frame",
    "idle_gap",
    "sync",
];

/// Insight severities, least to most severe.
pub const INSIGHT_SEVERITIES: &[&str] = &["info", "low", "medium", "high"];

/// Inclusive frame range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameRange {
    pub start: u32,
    pub end: u32,
}

/// Time range in ns from the trace start.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeRange {
    pub t0_ns: f64,
    pub t1_ns: f64,
}

/// What an insight is about (the UI selects it when the insight is clicked).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InsightScope {
    pub trace_id: TraceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_key: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_range: Option<FrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_range: Option<TimeRange>,
}

/// One checked piece of evidence. `kind`: "pass_time" | "metric" | "stall" | "occupancy" | "gap".
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Evidence {
    pub kind: String,
    /// Metric name / key ("metric", "occupancy"), stall type name or short name ("stall").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_key: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<u32>,
    /// Shader of a "stall" evidence (default: all shaders of the scope summed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shader_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t0_ns: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t1_ns: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames: Option<FrameRange>,
    /// The value the agent claims.
    pub value: f64,
    pub unit: String,
    /// Filled by the server: the value recomputed from the store, in `unit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<f64>,
    /// Filled by the server: the accepted absolute deviation, in `unit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance: Option<f64>,
}

/// Expected gain of a fix, % of the scope's GPU time (always a range).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Headroom {
    pub conservative_pct: f64,
    pub optimistic_pct: f64,
    pub rationale: String,
    /// Filled by the server: the cap on `optimistic_pct` from the stall fraction / next-limiter rule,
    /// when computable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_pct: Option<f64>,
}

/// `SourceRef::origin`: the file exists in the engine repo (and the line is inside it).
pub const SOURCE_ORIGIN_REPO: &str = "repo";
/// `SourceRef::origin`: a shader file / hot line known only to the trace (Nsight-embedded source, SPIR-V lines).
pub const SOURCE_ORIGIN_TRACE: &str = "trace";
/// `SourceRef::origin`: neither could be confirmed (no repo configured, or a reference stored before the check).
pub const SOURCE_ORIGIN_UNRESOLVED: &str = "unresolved";

/// A source location: in the engine repo (repo-relative path, `/` separators) or in the trace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceRef {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default)]
    pub note: String,
    /// "repo" | "trace" | "unresolved", set by `report_insight`; empty on insights stored before the
    /// check (the app fills it when it lists them).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub origin: String,
    /// origin "trace": the line's text from the stored shader hotspot (source or SPIR-V).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_text: Option<String>,
    /// origin "trace": display name (entry point) of the shader(s) whose file this is, shown instead of the
    /// module name ("gather_far" for "comp.10000.spv (faa5e3917b3fc3e4)").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shader: Option<String>,
}

/// An evidence-checked finding reported by the agent (`report_insight`), as stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Insight {
    /// Store id (0 before it is stored).
    #[serde(default)]
    pub id: i64,
    /// Agent run that reported it (`agent_run`'s run id), when known.
    #[serde(default)]
    pub run_id: Option<String>,
    /// Unix epoch ms.
    #[serde(default)]
    pub created_at_ms: i64,
    pub title: String,
    pub finding: String,
    /// One of [`INSIGHT_CATEGORIES`].
    pub category: String,
    /// One of [`INSIGHT_SEVERITIES`].
    pub severity: String,
    pub scope: InsightScope,
    pub evidence: Vec<Evidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headroom: Option<Headroom>,
    /// "low" | "medium" | "high".
    pub confidence: String,
    #[serde(default)]
    pub fix_candidates: Vec<String>,
    #[serde(default)]
    pub source_refs: Vec<SourceRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_citation: Option<String>,
}

// ------------------------------------------------------------------------------------------------
// Agent runs (the in-app runner's journal)
// ------------------------------------------------------------------------------------------------

/// One in-app agent run as stored (`list_agent_runs`); its raw transcript stays on disk
/// (`<app data>/agent/runs/<runId>.stream.jsonl`, re-parsed by `get_agent_run_events`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRunRecord {
    pub run_id: String,
    pub trace_id: TraceId,
    /// "explain_selection" | "why_slow" | "triage_frame" | "chat".
    pub mode: String,
    /// The user's text: the chat prompt or extra instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_key: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_start: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_end: Option<u32>,
    /// Claude Code session (from the run's events): resume it for a follow-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The session this run resumed (a follow-up), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Unix epoch ms.
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_turns: Option<u64>,
    /// "running" | "done" | "error" | "cancelled" | "interrupted" (was running when the app stopped).
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    /// Insights stored during the run.
    #[serde(default)]
    pub insights: u32,
}
