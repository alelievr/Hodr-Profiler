//! Full per-line shader-profiler data of one shader over the analysis window (analysis phase "hotspots", step
//! "lines"): `get_shader_code query=code_files` → `get_shader_profile query=line_performance` per code file (every
//! line of the file, with `self` samples, stall reasons and Nsight's SASS counters) → `get_shader_code query=source`
//! for the text of the lines with data. All calls use the same range, so the shader-profiler range is set once.
//! `hotspots_shader` stops at 40 lines; this keeps every line with samples or executed instructions.

use std::collections::HashMap;

use model::{SassCounters, ShaderLine, StallReason};
use serde_json::{Value, json};
use store::ShaderLinesRecord;

use crate::{Ctx, s, u, u32_of};

const T_SHADER_CODE: &str = "gpu_trace.get_shader_code";
const T_SHADER_PROFILE: &str = "gpu_trace.get_shader_profile";
/// Lines per `line_performance` / `source` page (schema maximum).
const LINE_PAGE: u64 = 10_000;
/// Code files read per shader at most (a source shader's includes).
const MAX_FILES: usize = 64;

/// Lines with data of one `line_performance` page: `self.sample_count > 0` or SASS `inst_executed > 0`. Text is
/// filled later. Returns `(lines, records on the page, last line number on the page)`.
pub fn parse_line_performance(payload: &Value, file_index: u32, file: &str) -> (Vec<ShaderLine>, usize, u32) {
    let recs = payload.get("records").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let mut last = 0;
    let mut out = Vec::new();
    for r in recs {
        let Some(line) = u32_of(r, "line_number") else { continue };
        last = last.max(line);
        let Some(me) = r.get("performance").and_then(|p| p.get("self")).filter(|v| v.is_object()) else { continue };
        let samples = u(me, "sample_count").unwrap_or(0);
        let sass = me.get("sass_counters").and_then(SassCounters::from_nsight);
        if samples == 0 && sass.is_none_or(|x| x.inst_executed == 0) {
            continue;
        }
        let stalls = me
            .get("stall_reasons")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| Some(StallReason { type_index: u32_of(x, "type_index")?, samples: u(x, "sample_count")?, pct: 0.0, est_cycles: None }))
                    .filter(|x| x.samples > 0)
                    .collect()
            })
            .unwrap_or_default();
        out.push(ShaderLine { file_index, file: file.to_string(), line, text: None, samples, pct_of_shader: 0.0, stalls, sass });
    }
    (out, recs.len(), last)
}

/// `get_shader_code query=source` page → line number → text.
pub fn parse_code_text(payload: &Value) -> HashMap<u32, String> {
    payload
        .get("records")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| Some((u32_of(r, "line_number")?, s(r, "text")?.to_string())))
        .collect()
}

/// The code files of a shader of `source_type`: `(file_index, name, line_count)`.
fn code_files(ctx: &mut Ctx<'_>, device: u32, shader: u32, source_type: &str) -> Result<Vec<(u32, String, u32)>, ngfx_client::Error> {
    let v = ctx.call(
        T_SHADER_CODE,
        json!({"device_index": device, "query": "code_files", "shader_index": shader, "file_type": source_type, "limit": MAX_FILES}),
    )?;
    Ok(v.get("records")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let name = s(r, "name").or_else(|| s(r, "short_name")).unwrap_or("").to_string();
            Some((u32_of(r, "file_index")?, name, u32_of(r, "line_count").unwrap_or(0)))
        })
        .collect())
}

/// Every line with data of one code file over `range`, paged by line number.
fn file_lines(
    ctx: &mut Ctx<'_>,
    device: u32,
    shader: u32,
    source_type: &str,
    range: &Value,
    file: (u32, &str, u32),
) -> Result<Vec<ShaderLine>, ngfx_client::Error> {
    let (fi, name, line_count) = file;
    let mut out = Vec::new();
    let mut first: u64 = 1;
    loop {
        let v = ctx.call(
            T_SHADER_PROFILE,
            json!({
                "device_index": device, "query": "line_performance", "shader_index": shader, "code_index": fi,
                "source_type": source_type, "range_selector": range, "line_number": first, "limit": LINE_PAGE,
            }),
        )?;
        let (lines, n, last) = parse_line_performance(&v, fi, name);
        out.extend(lines);
        let truncated = v.get("records_truncated").and_then(Value::as_bool).unwrap_or(false);
        let next = u64::from(last) + 1;
        if n == 0 || !truncated || next <= first || (line_count > 0 && next > u64::from(line_count)) {
            break;
        }
        first = next;
    }
    if out.is_empty() {
        return Ok(out);
    }
    // text of the lines with data: one page covers most files (SPIR-V modules are ≈ 400–1,300 lines)
    let (lo, hi) = out.iter().fold((u32::MAX, 0), |(a, b), l| (a.min(l.line), b.max(l.line)));
    let mut text: HashMap<u32, String> = HashMap::new();
    let mut at = u64::from(lo);
    while at <= u64::from(hi) {
        let v = ctx.call(
            T_SHADER_CODE,
            json!({"device_index": device, "query": "source", "shader_index": shader, "file_index": fi, "file_type": source_type,
                   "line_number": at, "limit": LINE_PAGE}),
        )?;
        let page = parse_code_text(&v);
        let Some(&max) = page.keys().max() else { break };
        text.extend(page);
        if u64::from(max) < at {
            break;
        }
        at = u64::from(max) + 1;
    }
    for l in &mut out {
        l.text = text.remove(&l.line);
    }
    Ok(out)
}

/// Per-line data of `shader` over `range`: the source files when the trace has them and they carry data, else the
/// intermediate (SPIR-V / DXIL) module. `samples` / `sass` are the shader's over the same range
/// (`query=performance`). `Ok(None)` when no file has a line with data.
pub(crate) fn read_shader_lines(
    ctx: &mut Ctx<'_>,
    device: u32,
    shader: u32,
    range: &Value,
    window: (f64, f64),
) -> Result<Option<ShaderLinesRecord>, ngfx_client::Error> {
    let perf = ctx.call(
        T_SHADER_PROFILE,
        json!({"device_index": device, "query": "performance", "kind": "shader", "shader_index": shader, "range_selector": range}),
    )?;
    let p = perf.get("performance").cloned().unwrap_or(Value::Null);
    let samples = u(&p, "sample_count").unwrap_or(0);
    let sass = p.get("sass_counters").and_then(SassCounters::from_nsight);
    for source_type in ["source", "intermediate"] {
        let files = code_files(ctx, device, shader, source_type)?;
        let mut lines = Vec::new();
        let mut code_lines = 0u32;
        for (fi, name, n) in files.iter().take(MAX_FILES) {
            code_lines = code_lines.saturating_add(*n);
            lines.extend(file_lines(ctx, device, shader, source_type, range, (*fi, name, *n))?);
        }
        if !lines.is_empty() {
            return Ok(Some(ShaderLinesRecord {
                shader_index: shader,
                source_type: source_type.to_string(),
                samples,
                sass,
                code_lines,
                window_start_ns: window.0,
                window_end_ns: window.1,
                lines,
            }));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(line: u32, samples: u64, inst: u64, avail: bool) -> Value {
        json!({"line_number": line, "performance": {"self": {"percent_of_total": 0.0, "sample_count": samples,
            "sass_counters": {"active_threads_per_warp": if avail { 24.0 } else { 0.0 }, "available": avail,
                              "inst_executed": inst, "thread_inst_executed_pred_on": inst * 20},
            "stall_reasons": [{"type_index": 13, "sample_count": samples, "percent_of_scope": 100.0}, {"type_index": 2, "sample_count": 0}]},
            "total": null}})
    }

    #[test]
    fn keeps_lines_with_samples_or_executed_instructions() {
        let page = json!({"records": [rec(1, 0, 0, false), rec(2, 5, 0, false), rec(3, 0, 40, true), rec(4, 0, 0, true), {"line_number": 5}]});
        let (lines, n, last) = parse_line_performance(&page, 0, "comp.spv");
        assert_eq!((n, last), (5, 5));
        assert_eq!(lines.iter().map(|l| l.line).collect::<Vec<_>>(), vec![2, 3]);
        assert_eq!(lines[0].samples, 5);
        assert_eq!(lines[0].stalls.len(), 1, "zero-sample reasons dropped");
        assert_eq!(lines[0].sass, None);
        let s = lines[1].sass.unwrap();
        assert_eq!((s.inst_executed, s.thread_inst_executed_pred_on, s.active_threads_per_warp), (40, 800, 24.0));
        assert_eq!(lines[1].file, "comp.spv");
    }

    #[test]
    fn code_text_by_line() {
        let t = parse_code_text(&json!({"records": [{"line_number": 425, "text": "%308 = OpFDiv %float %305 %307"}, {"text": "x"}]}));
        assert_eq!(t.len(), 1);
        assert_eq!(t[&425], "%308 = OpFDiv %float %305 %307");
    }
}
