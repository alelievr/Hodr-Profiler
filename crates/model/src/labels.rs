//! Display names and notices that every consumer (store reads, MCP tools, UI) must agree on:
//! - shader display names: the entry point, resolved through the per-shader occupancy metric names
//!   (`<entry point>_0x<hash>`) by shader catalog index, else by the module hash in the file name;
//! - pass labels derived from the shaders a pass runs, for traces without debug names
//!   ("#26 gather_far · vkCmdDispatch");
//! - analysis warnings: which trace warnings an analysis run owns, so a run replaces the previous run's;
//! - the zero rule of stall reasons: a reason is shown when its displayed value is not 0.
//!
//! See docs/FEATURE3_PASS_BREAKDOWN.md "Display names, pass labels, warnings and zeros".

use serde::{Deserialize, Serialize};

use crate::{ShaderInfo, shader_entry_name};

// ------------------------------------------------------------------------------------------------
// shader display names
// ------------------------------------------------------------------------------------------------

/// Entry points too generic to name a shader on their own (the GLSL / HLSL default "main").
pub fn is_generic_entry(name: &str) -> bool {
    let n = name.trim();
    n.is_empty() || n.eq_ignore_ascii_case("main")
}

/// Module hash of a shader file as Nsight names SPIR-V without debug info:
/// "comp.10000.spv (faa5e3917b3fc3e4)" → "faa5e3917b3fc3e4". `None` for a real file name.
pub fn shader_file_hash(file: &str) -> Option<&str> {
    let inner = file.trim().strip_suffix(')')?;
    let open = inner.rfind('(')?;
    let h = inner[open + 1..].trim();
    (!h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit())).then_some(h)
}

/// Hash of a per-shader occupancy metric name: "gather_far_0xfaa5e3917b3fc3e4" → "faa5e3917b3fc3e4".
pub fn shader_metric_hash(metric_name: &str) -> Option<&str> {
    let n = metric_name.trim();
    let n = n.strip_suffix(" (Occupancy %)").unwrap_or(n).trim_end();
    let i = n.rfind("_0x")?;
    let h = &n[i + 3..];
    (i > 0 && !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit())).then_some(h)
}

/// File name without the module hash: "comp.10000.spv (faa5e3917b3fc3e4)" → "comp.10000.spv".
pub fn shader_file_stem(file: &str) -> &str {
    let f = file.trim();
    match (shader_file_hash(f), f.rfind('(')) {
        (Some(_), Some(i)) => f[..i].trim_end(),
        _ => f,
    }
}

/// One per-shader occupancy metric of a trace's catalog, for [`resolve_shader_display_names`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OccupancyName<'a> {
    pub device: u32,
    /// Shader catalog index (`device-<D>-shader-<N>` of the counter id).
    pub shader_index: u32,
    /// Catalog metric name, "<entry point>_0x<hash>".
    pub name: &'a str,
}

fn same_hash(a: Option<&str>, b: Option<&str>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b))
}

/// Display name of every shader (aligned with `shaders`): the entry point. The per-shader occupancy metric
/// of the same catalog index names it ("gather_far_0xfaa5e3917b3fc3e4" → "gather_far"). Catalog indices can
/// differ between Nsight sessions (the metric catalog stored at import vs the shader catalog read by the
/// analysis), so the hashes arbitrate: an index's metric whose hash contradicts the module hash of the
/// shader's file, or belongs to another shader's file, is not used; the metric carrying the file's hash is.
/// A generic entry point ("main") falls back to the catalog name, then "main (<hash prefix>)" for SPIR-V
/// modules, the file name for real files ("oitSpinlock.frag.glsl"), then "shader N".
pub fn resolve_shader_display_names(shaders: &[ShaderInfo], occ: &[OccupancyName<'_>]) -> Vec<String> {
    let mut sorted: Vec<&OccupancyName<'_>> = occ.iter().collect();
    sorted.sort_by_key(|o| (o.device, o.shader_index));
    let claimed: Vec<&str> = shaders.iter().filter_map(|s| shader_file_hash(&s.file)).collect();
    let claimed_by_other = |o: &OccupancyName<'_>, own: Option<&str>| {
        shader_metric_hash(o.name).is_some_and(|h| !same_hash(Some(h), own) && claimed.iter().any(|c| c.eq_ignore_ascii_case(h)))
    };
    shaders
        .iter()
        .map(|s| {
            let file_hash = shader_file_hash(&s.file);
            let by_index: Vec<&OccupancyName<'_>> = sorted.iter().copied().filter(|o| o.shader_index == s.index).collect();
            let matched: Option<&OccupancyName<'_>> = match file_hash {
                Some(_) => by_index
                    .iter()
                    .copied()
                    .find(|o| same_hash(shader_metric_hash(o.name), file_hash))
                    .or_else(|| sorted.iter().copied().find(|o| same_hash(shader_metric_hash(o.name), file_hash)))
                    // the index's metric carries no hash to contradict the file: trust the index
                    .or_else(|| by_index.iter().copied().find(|o| shader_metric_hash(o.name).is_none())),
                None => by_index.iter().copied().find(|o| !claimed_by_other(o, None)),
            };
            let entry = matched.map(|o| shader_entry_name(o.name));
            display_name_of(entry, s)
        })
        .collect()
}

/// [`resolve_shader_display_names`] for one shader whose entry point (from its occupancy metric) is known.
pub fn display_name_of(entry: Option<&str>, s: &ShaderInfo) -> String {
    if let Some(e) = entry.map(str::trim).filter(|e| !is_generic_entry(e)) {
        return e.to_string();
    }
    if !is_generic_entry(&s.name) {
        return s.name.trim().to_string();
    }
    let generic = if s.name.trim().is_empty() { "main" } else { s.name.trim() };
    if let Some(h) = shader_file_hash(&s.file) {
        return format!("{generic} ({})", &h[..h.len().min(8)]);
    }
    let file = s.file.trim();
    if !file.is_empty() {
        return file.to_string();
    }
    if !s.name.trim().is_empty() {
        return s.name.trim().to_string();
    }
    format!("shader {}", s.index)
}

/// Secondary text of a shader shown by its display name: the file (with its hash) when it adds anything.
pub fn shader_secondary(display: &str, file: &str) -> Option<String> {
    let f = file.trim();
    (!f.is_empty() && f != display).then(|| f.to_string())
}

// ------------------------------------------------------------------------------------------------
// pass labels from shaders
// ------------------------------------------------------------------------------------------------

/// Label source: the shaders of the pipeline bound for the pass's actions (the shader catalog's
/// pipeline → shaders, matched by pipeline handle).
pub const LABEL_SOURCE_PIPELINE: &str = "pipeline";
/// Label source: the shaders with shader-profiler stall samples in the pass's actions (the analysis keeps
/// only the pipeline's shaders), or in other actions bound to the same pipeline.
pub const LABEL_SOURCE_STALLS: &str = "stall_samples";
/// Label source: the dominant resident shader(s) of the right stage during the pass's actions (per-shader
/// warp occupancy of the analysis window).
pub const LABEL_SOURCE_OCCUPANCY: &str = "occupancy";

/// A shader keeps its place in a label with at least this share of the evidence of its stage group.
pub const LABEL_MIN_SHARE: f64 = 0.05;
/// Occupancy evidence needs the pass's covered actions to last this long on average (ns): shorter actions
/// sit inside one PM sample (≈ 6 µs) with their neighbours.
pub const LABEL_MIN_OCCUPANCY_ACTION_NS: f64 = 1_000.0;
/// Occupancy evidence needs the top shader at this mean % of warp slots over the pass's covered actions.
pub const LABEL_MIN_OCCUPANCY_PCT: f64 = 0.5;

/// Which shader stages an API call runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallKind {
    Compute,
    Graphics,
    RayTracing,
}

/// The kind of shader work of an API call base name; `None` for calls without user shaders (copies,
/// clears, acceleration-structure builds, barriers).
pub fn call_kind(base_name: &str) -> Option<CallKind> {
    let b = base_name.to_ascii_lowercase();
    if b.contains("traceray") || b.contains("dispatchrays") {
        Some(CallKind::RayTracing)
    } else if b.contains("dispatch") || b.contains("launch") {
        Some(CallKind::Compute)
    } else if b.contains("draw") || b.contains("meshtask") {
        Some(CallKind::Graphics)
    } else {
        None
    }
}

/// Order of a stage in a label (pipeline order): task, mesh, vertex, tessellation, geometry, fragment,
/// compute, ray tracing.
pub fn stage_rank(stage: &str) -> u8 {
    match stage.to_ascii_lowercase().as_str() {
        "task" | "amplification" => 0,
        "mesh" => 1,
        "vertex" => 2,
        "tess_control" | "tessellation_control" | "hull" => 3,
        "tess_eval" | "tessellation_evaluation" | "domain" => 4,
        "geometry" => 5,
        "fragment" | "pixel" => 6,
        "compute" => 7,
        _ => 8,
    }
}

fn stage_fits(kind: CallKind, stage: &str) -> bool {
    let r = stage_rank(stage);
    match kind {
        CallKind::Compute => r == 7,
        CallKind::Graphics => r <= 6,
        CallKind::RayTracing => r == 8 && !stage.is_empty(),
    }
}

/// What is known about the shaders of one pass (all over the trace's analysed data).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PassShaderEvidence {
    /// API call base name of the pass ("vkCmdDispatch").
    pub base_name: String,
    /// Shaders of the pipeline(s) bound for the pass's actions (shader catalog), with how many of the
    /// pass's actions ran each (ties keep catalog order).
    pub pipeline: Vec<(u32, u64)>,
    /// Shader-profiler samples per shader over the pass's stall-analysed actions with a known pipeline (or,
    /// when the pass has none, over other analysed actions bound to the same pipeline).
    pub stall_samples: Vec<(u32, u64)>,
    /// Per-shader occupancy over the pass's actions inside the occupancy coverage: Σ % × overlap ns.
    pub occupancy: Vec<(u32, f64)>,
    /// Covered action time of the pass (ns) and the number of covered actions.
    pub occupancy_ns: f64,
    pub occupancy_actions: u32,
}

/// The shaders a pass label names, in stage order, and where they come from.
#[derive(Debug, Clone, PartialEq)]
pub struct PassShaders {
    pub shaders: Vec<u32>,
    pub source: &'static str,
}

/// Top shader per stage among `(shader, weight)` whose stage fits `kind` and whose weight is at least
/// `LABEL_MIN_SHARE` of the fitting total; stage order.
fn top_per_stage<'s>(kind: CallKind, ev: &[(u32, f64)], min_share: f64, info: &dyn Fn(u32) -> Option<&'s ShaderInfo>) -> Vec<u32> {
    let fit: Vec<(u32, f64, &ShaderInfo)> =
        ev.iter().filter(|e| e.1 > 0.0).filter_map(|&(s, w)| info(s).filter(|i| stage_fits(kind, &i.stage)).map(|i| (s, w, i))).collect();
    let total: f64 = fit.iter().map(|f| f.1).sum();
    if total <= 0.0 {
        return Vec::new();
    }
    let mut best: Vec<(u8, u32, f64)> = Vec::new();
    for (s, w, i) in fit {
        if w < total * min_share {
            continue;
        }
        let r = stage_rank(&i.stage);
        match best.iter_mut().find(|b| b.0 == r) {
            Some(b) if w > b.2 || (w == b.2 && s < b.1) => *b = (r, s, w),
            Some(_) => {}
            None => best.push((r, s, w)),
        }
    }
    best.sort_by_key(|b| (b.0, b.1));
    best.into_iter().map(|b| b.1).collect()
}

/// The shaders a pass's label names: the bound pipeline's shaders, else the shaders with stall samples,
/// else (actions long enough, top shader resident enough) the dominant resident shaders; one per stage,
/// only stages the call runs (compute for dispatches, graphics stages for draws). `None` for calls
/// without user shaders or without evidence. Deterministic (ties → lower shader index).
pub fn pick_pass_shaders(ev: &PassShaderEvidence, shaders: &[ShaderInfo]) -> Option<PassShaders> {
    let kind = call_kind(&ev.base_name)?;
    let info = |s: u32| shaders.iter().find(|i| i.index == s);
    let as_f = |v: &[(u32, u64)]| v.iter().map(|&(s, n)| (s, n as f64)).collect::<Vec<_>>();
    let p = top_per_stage(kind, &as_f(&ev.pipeline), LABEL_MIN_SHARE, &info);
    if !p.is_empty() {
        return Some(PassShaders { shaders: p, source: LABEL_SOURCE_PIPELINE });
    }
    let s = top_per_stage(kind, &as_f(&ev.stall_samples), LABEL_MIN_SHARE, &info);
    if !s.is_empty() {
        return Some(PassShaders { shaders: s, source: LABEL_SOURCE_STALLS });
    }
    let long_enough = ev.occupancy_actions > 0 && ev.occupancy_ns / f64::from(ev.occupancy_actions) >= LABEL_MIN_OCCUPANCY_ACTION_NS;
    let top_mean = ev.occupancy.iter().filter(|o| info(o.0).is_some_and(|i| stage_fits(kind, &i.stage))).map(|o| o.1).fold(0.0, f64::max)
        / ev.occupancy_ns.max(1e-9);
    if long_enough && top_mean >= LABEL_MIN_OCCUPANCY_PCT {
        let o = top_per_stage(kind, &ev.occupancy, LABEL_MIN_SHARE, &info);
        if !o.is_empty() {
            return Some(PassShaders { shaders: o, source: LABEL_SOURCE_OCCUPANCY });
        }
    }
    None
}

/// Action label naming the shaders: "gather_far · vkCmdDispatch", "vert_2 / frag · vkCmdDrawIndirect".
pub fn shader_action_label(names: &[String], base_name: &str) -> String {
    format!("{} · {base_name}", names.join(" / "))
}

/// Pass label with the call replaced by the shader action label: "#26 vkCmdDispatch" →
/// "#26 gather_far · vkCmdDispatch" (the call's last occurrence; appended when the label lacks it).
pub fn shader_pass_label(api_label: &str, base_name: &str, names: &[String]) -> String {
    let action = shader_action_label(names, base_name);
    match api_label.rfind(base_name) {
        Some(at) if !base_name.is_empty() => format!("{}{action}{}", &api_label[..at], &api_label[at + base_name.len()..]),
        _ => format!("{api_label} · {}", names.join(" / ")),
    }
}

/// A pass label derived from its shaders (`TraceDetail::pass_label_notes`): where the name comes from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PassLabelNote {
    pub pass_key: u32,
    /// The label from the API call alone ("#26 vkCmdDispatch").
    pub api_label: String,
    /// `LABEL_SOURCE_*`.
    pub source: String,
    /// Display names of the shaders the label names, stage order.
    pub shaders: Vec<String>,
}

/// One-line explanation of a label source, for tooltips and the MCP.
pub fn label_source_text(source: &str) -> &'static str {
    match source {
        LABEL_SOURCE_PIPELINE => "the shaders of the pipeline bound for the pass (Nsight shader catalog)",
        LABEL_SOURCE_STALLS => "the shaders with shader-profiler stall samples in the pass's analysed actions (its pipeline's shaders)",
        LABEL_SOURCE_OCCUPANCY => {
            "the dominant resident shader of the pass's stage during its actions (per-shader warp occupancy of the analysis window; PM samples are ≈ 6 µs, so neighbouring work can blend in)"
        }
        _ => "the API call",
    }
}

// ------------------------------------------------------------------------------------------------
// analysis warnings
// ------------------------------------------------------------------------------------------------

/// Kinds of trace warnings written by the analysis job, by the start of their text. A run replaces the
/// warnings of earlier runs (import and collect warnings are kept).
pub const ANALYSIS_WARNING_KINDS: &[(&str, &str)] = &[
    ("metrics_missing", " breakdown metric(s) are not in this trace's catalog"),
    ("stall_types", "Shader profiler stall samples are not available"),
    ("shader_catalog", "Shader catalog not available"),
    ("stall_read", "Stall samples could not be read"),
    ("stall_unavailable", "Shader profiler data is not available in this trace"),
    ("stall_coverage", "Stall samples cover "),
    ("hotspots", "Shader source hotspots could not be read"),
    ("occupancy", "Per-shader occupancy (Shaders in flight) could not be read"),
];

/// The analysis warning kind of a trace warning (`None` = an import / collect warning).
pub fn analysis_warning_kind(w: &str) -> Option<&'static str> {
    let w = w.trim_start();
    ANALYSIS_WARNING_KINDS.iter().find(|(_, p)| if p.starts_with(' ') { w.contains(p) && w.starts_with(|c: char| c.is_ascii_digit()) } else { w.starts_with(p) }).map(|k| k.0)
}

fn push_unique(out: &mut Vec<String>, w: &str) {
    let w = w.trim();
    if !w.is_empty() && !out.iter().any(|x| x == w) {
        out.push(w.to_string());
    }
}

/// Trace warnings after an analysis run: import / collect warnings kept (de-duplicated, in order), then
/// the analysis warnings. `complete`: the run finished, so its warnings replace every earlier analysis
/// warning; otherwise (cancelled / failed) only earlier warnings of the kinds it re-emitted are replaced.
pub fn merge_analysis_warnings(existing: &[String], run: &[String], complete: bool) -> Vec<String> {
    let run_kinds: Vec<&str> = run.iter().filter_map(|w| analysis_warning_kind(w)).collect();
    let mut out = Vec::new();
    for w in existing {
        match analysis_warning_kind(w) {
            None => push_unique(&mut out, w),
            Some(_) if complete => {}
            Some(k) if run_kinds.contains(&k) => {}
            Some(_) => push_unique(&mut out, w),
        }
    }
    for w in run {
        push_unique(&mut out, w);
    }
    normalize_warnings(&out)
}

/// Stored warnings cleaned up: identical ones once, and only the latest (last) warning of each analysis
/// kind (earlier runs' warnings accumulated before runs replaced them).
pub fn normalize_warnings(ws: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (i, w) in ws.iter().enumerate() {
        if let Some(k) = analysis_warning_kind(w) {
            if ws[i + 1..].iter().any(|x| analysis_warning_kind(x) == Some(k)) {
                continue;
            }
        }
        push_unique(&mut out, w);
    }
    out
}

/// The analysis warning when stall samples cover only part of the analysed frames (budget limit).
pub fn stall_coverage_warning(covered_frames: u32, analysed_frames: u32, ms_per_action: f64) -> String {
    format!(
        "Stall samples cover {covered_frames} of the {analysed_frames} analysed frames: shader-profiler range switches cost about \
         {ms_per_action:.0} ms per action on this trace. Re-run the analysis to sample the rest."
    )
}

/// The "about N ms per action" of a stall coverage warning.
pub fn stall_coverage_ms(w: &str) -> Option<f64> {
    let i = w.find("about ")? + 6;
    let rest = &w[i..];
    rest[..rest.find(" ms")?].trim().parse().ok()
}

// ------------------------------------------------------------------------------------------------
// the zero rule
// ------------------------------------------------------------------------------------------------

/// Does a stall value display as 0? Cycle counts under half a cycle round to 0 cycles; average warps
/// (traces analysed before the clock) are shown with 2 decimals.
pub fn shows_as_zero(v: f64, warps: bool) -> bool {
    !(v.is_finite() && v >= if warps { 0.005 } else { 0.5 })
}

/// How a stall reason with per-frame stats is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StallVisibility {
    /// The median per frame is not 0: listed with its value.
    Shown,
    /// The median is 0 but some analysed frames are not: listed apart ("non-zero in some frames only"),
    /// with its max / p95.
    SomeFrames,
    /// 0 in every frame: not listed.
    Hidden,
}

/// The zero rule: shown when the median per frame does not display as 0, "some frames" when only the max
/// does not, hidden otherwise.
pub fn stall_visibility(median: f64, max: f64, warps: bool) -> StallVisibility {
    if !shows_as_zero(median, warps) {
        StallVisibility::Shown
    } else if !shows_as_zero(max, warps) {
        StallVisibility::SomeFrames
    } else {
        StallVisibility::Hidden
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(index: u32, name: &str, stage: &str, file: &str) -> ShaderInfo {
        ShaderInfo { index, name: name.into(), stage: stage.into(), file: file.into(), pipelines: vec![], display_name: String::new() }
    }

    #[test]
    fn hashes_and_stems() {
        assert_eq!(shader_file_hash("comp.10000.spv (faa5e3917b3fc3e4)"), Some("faa5e3917b3fc3e4"));
        assert_eq!(shader_file_hash("oitSpinlock.frag.glsl"), None);
        assert_eq!(shader_file_hash("x (not hex)"), None);
        assert_eq!(shader_metric_hash("gather_far_0xfaa5e3917b3fc3e4"), Some("faa5e3917b3fc3e4"));
        assert_eq!(shader_metric_hash("gather_far_0xFAA5 (Occupancy %)"), Some("FAA5"));
        assert_eq!(shader_metric_hash("Internal Function"), None);
        assert_eq!(shader_file_stem("comp.10000.spv (faa5e3917b3fc3e4)"), "comp.10000.spv");
        assert_eq!(shader_file_stem("a (b).glsl"), "a (b).glsl");
        assert!(is_generic_entry("main") && is_generic_entry(" ") && !is_generic_entry("gather_far"));
    }

    /// Shader names: by catalog index first, by hash when the index's metric contradicts the file's hash or
    /// is missing, then catalog name / file / index.
    #[test]
    fn resolves_display_names_by_index_then_hash() {
        let shaders = vec![
            sh(20, "main", "compute", "comp.10000.spv (faa5e3917b3fc3e4)"), // index → gather_far
            sh(21, "main", "compute", "comp.10000.spv (65b70d051e0a8d45)"), // index 21 metric has another hash → hash match
            sh(22, "main", "compute", "comp.10000.spv (b3f824dc10d7bd9f)"), // no metric with the index → hash
            sh(0, "main", "fragment", "oitSpinlock.frag.glsl"),             // generic entry → file
            sh(3, "main", "vertex", ""),                                     // nothing better than "main"
            sh(9, "frag_rgba", "fragment", "frag.10000.spv (7340412866887df9)"), // no metric → catalog name
            sh(5, "", "vertex", ""),
            sh(6, "main", "vertex", "vert.10000.spv (777692e4860f0230)"),   // generic everywhere → "main (hash)"
            // catalog indices shuffled between sessions: index 31's metric is 32's file hash and vice versa
            sh(31, "vert_2", "vertex", "vert.10000.spv (59b2d2e1e9716d93)"),
            sh(32, "frag_1", "fragment", ""), // index 32's metric holds shader 31's hash: not used
        ];
        let occ = vec![
            OccupancyName { device: 0, shader_index: 20, name: "gather_far_0xfaa5e3917b3fc3e4" },
            OccupancyName { device: 0, shader_index: 21, name: "other_0x0123" },
            OccupancyName { device: 1, shader_index: 7, name: "gather_near_0x65b70d051e0a8d45" },
            OccupancyName { device: 0, shader_index: 30, name: "uber_post_0xb3f824dc10d7bd9f" },
            OccupancyName { device: 0, shader_index: 0, name: "main_0xca2dc924dbdfb3ce" },
            OccupancyName { device: 0, shader_index: 6, name: "main_0x777692e4860f0230" },
            OccupancyName { device: 0, shader_index: 31, name: "frag_1_0x9663951b8c246e94" },
            OccupancyName { device: 0, shader_index: 32, name: "vert_2_0x59b2d2e1e9716d93" },
        ];
        let names = resolve_shader_display_names(&shaders, &occ);
        assert_eq!(
            names,
            vec!["gather_far", "gather_near", "uber_post", "oitSpinlock.frag.glsl", "main", "frag_rgba", "shader 5", "main (777692e4)", "vert_2", "frag_1"]
        );
        // the index wins when its metric has no hash to compare
        let names = resolve_shader_display_names(&[sh(4, "main", "compute", "c.spv (abcd)")], &[OccupancyName { device: 0, shader_index: 4, name: "Internal Function" }]);
        assert_eq!(names, vec!["Internal Function"]);
        // no hash in the file: the index alone (lowest device first)
        let names = resolve_shader_display_names(
            &[sh(2, "main", "fragment", "x.frag")],
            &[OccupancyName { device: 1, shader_index: 2, name: "late_0x1" }, OccupancyName { device: 0, shader_index: 2, name: "early_0x2" }],
        );
        assert_eq!(names, vec!["early"]);
        assert_eq!(shader_secondary("gather_far", "comp.10000.spv (faa5)"), Some("comp.10000.spv (faa5)".into()));
        assert_eq!(shader_secondary("x.frag", "x.frag"), None);
    }

    fn catalog() -> Vec<ShaderInfo> {
        vec![
            sh(20, "gather_far", "compute", ""),
            sh(21, "gather_near", "compute", ""),
            sh(32, "vert_2", "vertex", ""),
            sh(5, "frag", "fragment", ""),
            sh(6, "frag", "fragment", ""),
            sh(33, "Ray Tracing Internal Logic", "ray_tracing", ""),
        ]
    }

    #[test]
    fn pass_shaders_from_pipeline_then_stalls_then_occupancy() {
        let c = catalog();
        // stall samples: compute shader only for a dispatch; a 2% sliver of another shader is dropped
        let ev = PassShaderEvidence { base_name: "vkCmdDispatch".into(), stall_samples: vec![(20, 980), (21, 20)], ..Default::default() };
        assert_eq!(pick_pass_shaders(&ev, &c), Some(PassShaders { shaders: vec![20], source: LABEL_SOURCE_STALLS }));
        // the pipeline binding wins over samples
        let ev = PassShaderEvidence { pipeline: vec![(21, 3)], ..ev };
        assert_eq!(pick_pass_shaders(&ev, &c), Some(PassShaders { shaders: vec![21], source: LABEL_SOURCE_PIPELINE }));
        // graphics: one shader per stage, stage order (vertex before fragment), compute never
        let ev = PassShaderEvidence { base_name: "vkCmdDrawIndirect".into(), stall_samples: vec![(5, 500), (32, 100), (6, 50), (20, 900)], ..Default::default() };
        assert_eq!(pick_pass_shaders(&ev, &c).unwrap().shaders, vec![32, 5]);
        // occupancy: only with long enough actions and a resident shader of the right stage
        let occ = PassShaderEvidence {
            base_name: "vkCmdDispatch".into(),
            occupancy: vec![(21, 30_000.0), (20, 4_000.0), (5, 90_000.0)],
            occupancy_ns: 4_000.0,
            occupancy_actions: 2,
            ..Default::default()
        };
        assert_eq!(pick_pass_shaders(&occ, &c), Some(PassShaders { shaders: vec![21], source: LABEL_SOURCE_OCCUPANCY }));
        let short = PassShaderEvidence { occupancy_actions: 8, ..occ.clone() };
        assert_eq!(pick_pass_shaders(&short, &c), None, "500 ns actions blend into one PM sample");
        let faint = PassShaderEvidence { occupancy: vec![(21, 1.0)], ..occ.clone() };
        assert_eq!(pick_pass_shaders(&faint, &c), None);
        // calls without user shaders, or no evidence
        let copy = PassShaderEvidence { base_name: "vkCmdCopyBuffer".into(), stall_samples: vec![(20, 10)], ..Default::default() };
        assert_eq!(pick_pass_shaders(&copy, &c), None);
        let as_build = PassShaderEvidence { base_name: "vkCmdBuildAccelerationStructuresKHR".into(), occupancy: vec![(33, 1e9)], occupancy_ns: 7e4, occupancy_actions: 1, ..Default::default() };
        assert_eq!(pick_pass_shaders(&as_build, &c), None);
        assert_eq!(pick_pass_shaders(&PassShaderEvidence { base_name: "vkCmdDispatch".into(), ..Default::default() }, &c), None);
        // samples of "mixed" actions (pipeline unknown, every shader of the time window kept) are never used:
        // on rt_scene they name the neighbouring long dispatch for 5 of 22 passes
        // ties: lower index
        let tie = PassShaderEvidence { base_name: "vkCmdDraw".into(), stall_samples: vec![(6, 10), (5, 10)], ..Default::default() };
        assert_eq!(pick_pass_shaders(&tie, &c).unwrap().shaders, vec![5]);
    }

    #[test]
    fn pass_label_text() {
        let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(shader_action_label(&n(&["gather_far"]), "vkCmdDispatch"), "gather_far · vkCmdDispatch");
        assert_eq!(shader_pass_label("#26 vkCmdDispatch", "vkCmdDispatch", &n(&["gather_far"])), "#26 gather_far · vkCmdDispatch");
        assert_eq!(shader_pass_label("#10 vkCmdDrawIndirect", "vkCmdDrawIndirect", &n(&["vert_2", "frag"])), "#10 vert_2 / frag · vkCmdDrawIndirect");
        assert_eq!(shader_pass_label("odd", "vkCmdDraw", &n(&["x"])), "odd · x");
        assert_eq!(call_kind("vkCmdDispatchIndirect"), Some(CallKind::Compute));
        assert_eq!(call_kind("vkCmdTraceRaysKHR"), Some(CallKind::RayTracing));
        assert_eq!(call_kind("vkCmdDrawMeshTasksEXT"), Some(CallKind::Graphics));
        assert_eq!(call_kind("vkCmdClearColorImage"), None);
    }

    /// Analysis warnings: a finished run replaces earlier runs' warnings, import / collect warnings stay,
    /// identical ones appear once.
    #[test]
    fn analysis_warnings_are_replaced() {
        let dropped = "Some periodic sampling data was dropped due to running out of resources.".to_string();
        let old2 = "Stall samples cover 2 of the analysed frames: shader-profiler range switches cost about 72 ms per action on this trace. Re-run the analysis to sample the rest.".to_string();
        let old1 = "Stall samples cover 1 of the analysed frames: shader-profiler range switches cost about 106 ms per action on this trace. Re-run the analysis to sample the rest.".to_string();
        let hot = "Shader source hotspots could not be read.".to_string();
        assert_eq!(analysis_warning_kind(&old2), Some("stall_coverage"));
        assert_eq!(analysis_warning_kind("3 breakdown metric(s) are not in this trace's catalog: a, b, c"), Some("metrics_missing"));
        assert_eq!(analysis_warning_kind(&dropped), None);
        let existing = vec![dropped.clone(), old2.clone(), old1.clone(), hot.clone(), dropped.clone()];
        // a finished run with no warning: only the import warning stays
        assert_eq!(merge_analysis_warnings(&existing, &[], true), vec![dropped.clone()]);
        // a finished run's own warning replaces the old ones
        let new = stall_coverage_warning(3, 4, 106.0);
        assert_eq!(merge_analysis_warnings(&existing, &[new.clone(), new.clone()], true), vec![dropped.clone(), new.clone()]);
        // a cancelled run replaces only the kinds it re-emitted
        assert_eq!(merge_analysis_warnings(&existing, &[new.clone()], false), vec![dropped.clone(), hot.clone(), new.clone()]);
        // cleanup of stored warnings: the latest per kind, identical ones once
        assert_eq!(normalize_warnings(&existing), vec![dropped.clone(), old1.clone(), hot.clone()]);
        assert_eq!(stall_coverage_ms(&old1), Some(106.0));
        assert_eq!(stall_coverage_ms(&new), Some(106.0));
        assert_eq!(analysis_warning_kind(&new), Some("stall_coverage"));
    }

    /// The zero rule: shown when the displayed median is not 0, "some frames" when only the max is not.
    #[test]
    fn zero_rule() {
        assert_eq!(stall_visibility(4.1e9, 4.2e9, false), StallVisibility::Shown);
        assert_eq!(stall_visibility(0.0, 1.2e6, false), StallVisibility::SomeFrames);
        assert_eq!(stall_visibility(0.3, 0.4, false), StallVisibility::Hidden, "under half a cycle displays as 0 cycles");
        assert_eq!(stall_visibility(0.0, 0.0, false), StallVisibility::Hidden);
        assert_eq!(stall_visibility(0.01, 0.02, true), StallVisibility::Shown, "average warps keep 2 decimals");
        assert_eq!(stall_visibility(0.001, 0.02, true), StallVisibility::SomeFrames);
        assert!(shows_as_zero(f64::NAN, false) && !shows_as_zero(1.0, false));
    }
}
