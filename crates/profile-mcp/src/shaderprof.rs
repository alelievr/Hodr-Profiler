//! Shader profiling captures (the ShaderProfiling collect preset, schema v12): the capture marking every tool result
//! carries (timings perturbed), Nsight's SASS counters on hot lines, and the full per-line table (`shader_lines`).

use std::collections::HashMap;

use duckdb::{Connection, params};
use model::{CaptureInfo, CollectPreset, SassCounters, TraceId};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::analysis::{shader_catalog, stall_group, stall_types};
use crate::db::{ToolError, ToolResult, has_table, row, rows};
use crate::fmt::{ns, pct};
use crate::tools::{Ctx, resolve_trace};

/// How trace `trace` was captured (`model::CaptureInfo`): the app's collect record and whether its shaders carry SASS
/// counters. `None` on stores before v12 or when nothing is known.
pub(crate) fn capture(conn: &Connection, trace: TraceId) -> Option<CaptureInfo> {
    if !has_table(conn, "trace_capture") {
        return None;
    }
    let rec = row(conn, "SELECT preset, effective_config FROM trace_capture WHERE trace_id = ? LIMIT 1", params![trace], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })
    .ok()
    .flatten();
    let found = row(
        conn,
        "SELECT (SELECT count(*) FROM hotspot_shaders WHERE trace_id = ?1 AND sass IS NOT NULL)
              + (SELECT count(*) FROM shader_line_shaders WHERE trace_id = ?1 AND sass IS NOT NULL)",
        params![trace],
        |r| r.get::<_, i64>(0),
    )
    .ok()
    .flatten()
    .unwrap_or(0)
        > 0;
    let (preset, eff) = match rec {
        Some((p, e)) => (CollectPreset::parse(&p), serde_json::from_str(&e).unwrap_or(Value::Null)),
        None => (None, Value::Null),
    };
    CaptureInfo::build(preset, &eff, found)
}

/// `capture` as tool JSON (null when nothing is known).
pub(crate) fn capture_json(conn: &Connection, trace: TraceId) -> Value {
    match capture(conn, trace) {
        Some(c) => json!({
            "preset": c.preset.map(CollectPreset::as_str),
            "timings_perturbed": c.timings_perturbed,
            "per_line_sass_counters": c.per_line_sass_counters,
            "sass_counters_found": c.sass_counters_found,
            "pc_samples_per_pm_interval_per_sm": c.pc_samples_per_pm_interval_per_sm,
            "pc_sampling_interval_cycles": c.pc_sampling_interval_cycles,
            "note": c.note,
        }),
        None => Value::Null,
    }
}

/// What every tool result about a perturbed trace carries (`timings_perturbed`).
pub(crate) const TIMING_CAVEAT: &str = "shader profiling capture: the per-line SASS counters patch the shaders, so \
    durations, frame times and time-based metrics of this trace are perturbed. Do not draw timing conclusions from it or \
    compare its timings with other captures; use it for shader-profiler samples, stall reasons, executed instructions \
    and divergence per line.";

/// Add `timings_perturbed` to a tool result naming a perturbed trace (`trace`, `trace_a`, `trace_b`, or the rows of
/// `traces`). Cheap: one lookup per trace id named.
pub(crate) fn annotate(conn: &Connection, v: &mut Value) {
    if !has_table(conn, "trace_capture") {
        return;
    }
    let mut cache: HashMap<i64, bool> = HashMap::new();
    let mut perturbed = |id: i64| *cache.entry(id).or_insert_with(|| capture(conn, id).is_some_and(|c| c.timings_perturbed));
    let Some(obj) = v.as_object_mut() else { return };
    let named: Vec<i64> = ["trace", "trace_a", "trace_b"].iter().filter_map(|k| obj.get(*k).and_then(Value::as_i64)).collect();
    let bad: Vec<i64> = named.into_iter().filter(|&id| perturbed(id)).collect();
    if !bad.is_empty() {
        obj.insert("timings_perturbed".into(), json!({"traces": bad, "caveat": TIMING_CAVEAT}));
    }
    if let Some(Value::Array(list)) = obj.get_mut("traces") {
        for t in list.iter_mut() {
            if let Some(id) = t.get("trace").and_then(Value::as_i64) {
                if perturbed(id) {
                    t["timings_perturbed"] = json!(true);
                }
            }
        }
    }
}

/// Nsight's SASS counters plus the one derived figure, labelled.
pub(crate) fn sass_json(s: &SassCounters) -> Value {
    json!({
        "inst_executed": s.inst_executed,
        "thread_inst_executed_pred_on": s.thread_inst_executed_pred_on,
        "active_threads_per_warp": (s.active_threads_per_warp * 100.0).round() / 100.0,
        "derived_pred_on_threads_per_warp": s.pred_on_threads_per_warp().map(|x| (x * 100.0).round() / 100.0),
    })
}

/// A stored SASS JSON column → tool JSON.
pub(crate) fn sass_col(s: Option<&str>) -> Value {
    s.and_then(|s| serde_json::from_str::<SassCounters>(s).ok()).map_or(Value::Null, |s| sass_json(&s))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShaderLinesArgs {
    #[serde(default)]
    pub trace: Option<i64>,
    /// The shader (from `shaders` / `shader_hotspots`).
    pub shader_index: u32,
    /// "samples" (default), "inst_executed", "divergence" (fewest active threads per warp first) or "line".
    #[serde(default)]
    pub sort: Option<String>,
    #[serde(default)]
    pub offset: Option<u32>,
    /// Lines (default 40, max 400).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Every stored line with data of one shader over the analysis window.
pub(crate) fn shader_lines(ctx: &Ctx<'_>, a: ShaderLinesArgs) -> ToolResult<Value> {
    let m = resolve_trace(ctx, a.trace)?;
    let (c, id, si) = (ctx.conn, m.id, a.shader_index);
    if !has_table(c, "shader_lines") {
        return Err(ToolError::new("analysis_not_available", "this store predates per-line shader data (schema v12)")
            .hint("open the store in the app (migration) and re-run the analysis"));
    }
    let order = match a.sort.as_deref().unwrap_or("samples") {
        "samples" => "samples DESC, file_index, line",
        "inst_executed" => "inst_executed DESC NULLS LAST, samples DESC, file_index, line",
        "divergence" => "active_threads ASC NULLS LAST, inst_executed DESC NULLS LAST, file_index, line",
        "line" => "file_index, line",
        other => return Err(ToolError::bad_args(format!("unknown sort \"{other}\" (samples, inst_executed, divergence, line)"))),
    };
    let head = row(
        c,
        "SELECT source_type, samples, sass, code_lines, window_start_ns, window_end_ns FROM shader_line_shaders
         WHERE trace_id = ? AND shader_index = ? LIMIT 1",
        params![id, si],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?.max(0) as u64,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, u32>(3)?,
                r.get::<_, f64>(4)?,
                r.get::<_, f64>(5)?,
            ))
        },
    )?;
    let Some((source_type, samples, sass, code_lines, w0, w1)) = head else {
        return Err(ToolError::new("not_found", format!("no per-line data stored for shader {si}"))
            .hint("only shaders with stall samples in the analysis window are read; re-run the analysis if it predates per-line data"));
    };
    let total = row(c, "SELECT count(*) FROM shader_lines WHERE trace_id = ? AND shader_index = ?", params![id, si], |r| r.get::<_, i64>(0))?
        .unwrap_or(0);
    let (offset, limit) = (a.offset.unwrap_or(0), a.limit.unwrap_or(40).clamp(1, 400));
    let types = stall_types(c, id)?;
    let cat = shader_catalog(c, id)?;
    type Row = (String, u32, Option<String>, u64, String, Option<i64>, Option<i64>, Option<f64>);
    let lines: Vec<Row> = rows(
        c,
        &format!(
            "SELECT file, line, text, samples, stalls, inst_executed, thread_inst_pred_on, active_threads FROM shader_lines
             WHERE trace_id = ? AND shader_index = ? ORDER BY {order} LIMIT ? OFFSET ?"
        ),
        params![id, si, limit, offset],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, i64>(3)?.max(0) as u64,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        },
    )?;
    let lines: Vec<Value> = lines
        .into_iter()
        .map(|(file, line, text, n, stalls, inst, pred, active)| {
            let mut st: Vec<(u32, u64)> = serde_json::from_str(&stalls).unwrap_or_default();
            st.sort_by(|x, y| y.1.cmp(&x.1));
            let top: Vec<Value> = st
                .iter()
                .filter(|s| s.1 > 0)
                .take(3)
                .map(|&(t, k)| {
                    let (tn, short) = types.get(&t).cloned().unwrap_or_else(|| (format!("type {t}"), String::new()));
                    json!({"type": tn, "group": stall_group(&short, &tn), "pct_of_line": pct(100.0 * k as f64 / n.max(1) as f64)})
                })
                .collect();
            let sass = match (inst, pred, active) {
                (Some(i), Some(p), Some(a)) => sass_json(&SassCounters {
                    inst_executed: i.max(0) as u64,
                    thread_inst_executed_pred_on: p.max(0) as u64,
                    active_threads_per_warp: a,
                }),
                _ => Value::Null,
            };
            json!({"file": file, "line": line, "text": text.map(|t| t.trim().chars().take(160).collect::<String>()),
                   "samples": n, "pct_of_shader": pct(100.0 * n as f64 / samples.max(1) as f64), "top_stalls": top, "sass": sass})
        })
        .collect();
    let (name, stage, file) = cat.get(&si).cloned().unwrap_or_default();
    let has_sass = sass.is_some()
        || row(c, "SELECT count(*) FROM shader_lines WHERE trace_id = ? AND shader_index = ? AND inst_executed IS NOT NULL", params![id, si], |r| {
            r.get::<_, i64>(0)
        })?
        .unwrap_or(0)
            > 0;
    let mut notes = vec![
        "samples, stall reasons, inst_executed, thread_inst_executed_pred_on and active_threads_per_warp are Nsight's values; \
         derived_pred_on_threads_per_warp = thread_inst_executed_pred_on / inst_executed (derived). Lines cover the whole \
         analysis window (every draw / dispatch using the shader)."
            .to_string(),
    ];
    if source_type == "intermediate" {
        notes.push(format!(
            "no source in the trace (shader compiled without debug info): lines are SPIR-V / DXIL disassembly lines of the \
             module, not source lines. Find the source by the entry point \"{}\" (find_shader_source).",
            name.split(" (").next().unwrap_or(&name)
        ));
    }
    if !has_sass {
        notes.push(
            "no SASS counters in this trace (executed instructions / active threads per line need a capture with the \
             Shader profiling preset)"
                .into(),
        );
    }
    Ok(json!({
        "trace": id,
        "shader_index": si, "shader": name, "stage": stage, "file": file,
        "source_kind": source_type,
        "window": {"t0_ns": ns(w0), "t1_ns": ns(w1)},
        "samples_in_window": samples,
        "shader_sass": sass_col(sass.as_deref()),
        "code_lines": code_lines,
        "lines_with_data": total,
        "offset": offset,
        "lines": lines,
        "notes": notes,
    }))
}
