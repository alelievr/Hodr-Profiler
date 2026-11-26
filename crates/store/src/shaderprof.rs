//! Shader profiling capture (schema v12): how the app collected a trace (`trace_capture`) and every line with
//! shader-profiler data of the analysed shaders (`shader_line_shaders`, `shader_lines`), with Nsight's per-line
//! SASS counters when the trace has them.

use duckdb::{OptionalExt, params};
use model::{CaptureInfo, CollectPreset, SassCounters, ShaderLine, ShaderLines, StallReason, TraceId};

use crate::{Result, Store};

/// Every line with data of one shader over the analysis window, as the analyze job writes it.
#[derive(Debug, Clone, PartialEq)]
pub struct ShaderLinesRecord {
    pub shader_index: u32,
    /// "source" | "intermediate".
    pub source_type: String,
    /// The shader's samples in the window.
    pub samples: u64,
    pub sass: Option<SassCounters>,
    /// Lines in the shader's code files read.
    pub code_lines: u32,
    pub window_start_ns: f64,
    pub window_end_ns: f64,
    /// Lines with samples or executed instructions; `pct_of_shader` and the stall `pct`s are recomputed on read.
    pub lines: Vec<ShaderLine>,
}

/// Sort orders of `Store::shader_lines`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineSort {
    /// Most samples first.
    #[default]
    Samples,
    /// Most executed warp instructions first (Nsight `inst_executed`).
    InstExecuted,
    /// Fewest active threads per warp first (most divergent; lines without SASS counters last).
    Divergence,
    /// File, then line.
    Line,
}

impl LineSort {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "samples" => Some(LineSort::Samples),
            "inst_executed" | "instExecuted" => Some(LineSort::InstExecuted),
            "divergence" => Some(LineSort::Divergence),
            "line" => Some(LineSort::Line),
            _ => None,
        }
    }

    fn order_by(self) -> &'static str {
        match self {
            LineSort::Samples => "samples DESC, file_index, line",
            LineSort::InstExecuted => "inst_executed DESC NULLS LAST, samples DESC, file_index, line",
            LineSort::Divergence => "active_threads ASC NULLS LAST, inst_executed DESC NULLS LAST, file_index, line",
            LineSort::Line => "file_index, line",
        }
    }
}

/// `SassCounters` from its stored JSON (`None` for NULL or unreadable JSON).
pub(crate) fn sass_json(s: Option<&str>) -> Option<SassCounters> {
    s.and_then(|s| serde_json::from_str(s).ok())
}

impl Store {
    /// Record how the app collected trace `id` (replaces an earlier record).
    pub fn set_trace_capture(&mut self, id: TraceId, preset: CollectPreset, effective_config: &serde_json::Value) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM trace_capture WHERE trace_id = ?", params![id])?;
        tx.execute(
            "INSERT INTO trace_capture VALUES (?, ?, ?)",
            params![id, preset.as_str(), serde_json::to_string(effective_config)?],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// How trace `id` was captured: the app's collect record and whether its shaders carry SASS counters.
    /// `None` when neither is known (an imported file without SASS counters).
    pub fn capture_info(&self, id: TraceId) -> Result<Option<CaptureInfo>> {
        let rec: Option<(String, String)> = self
            .conn
            .prepare_cached("SELECT preset, effective_config FROM trace_capture WHERE trace_id = ? LIMIT 1")?
            .query_row(params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let found = self.sass_counters_found(id)?;
        let (preset, eff) = match &rec {
            Some((p, e)) => (CollectPreset::parse(p), serde_json::from_str(e).unwrap_or(serde_json::Value::Null)),
            None => (None, serde_json::Value::Null),
        };
        Ok(CaptureInfo::build(preset, &eff, found))
    }

    /// True when any analysed shader of trace `id` has Nsight SASS counters.
    pub fn sass_counters_found(&self, id: TraceId) -> Result<bool> {
        let n: i64 = self.conn.prepare_cached(
            "SELECT (SELECT count(*) FROM hotspot_shaders WHERE trace_id = ?1 AND sass IS NOT NULL)
                  + (SELECT count(*) FROM shader_line_shaders WHERE trace_id = ?1 AND sass IS NOT NULL)",
        )?
        .query_row(params![id], |r| r.get(0))?;
        Ok(n > 0)
    }

    /// Replace the per-line data of the given shaders (one transaction).
    pub fn set_shader_lines(&mut self, id: TraceId, v: &[ShaderLinesRecord]) -> Result<()> {
        if v.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        for r in v {
            tx.execute("DELETE FROM shader_line_shaders WHERE trace_id = ? AND shader_index = ?", params![id, r.shader_index])?;
            tx.execute("DELETE FROM shader_lines WHERE trace_id = ? AND shader_index = ?", params![id, r.shader_index])?;
        }
        {
            let mut app = tx.appender("shader_line_shaders")?;
            for r in v {
                let sass = r.sass.as_ref().map(serde_json::to_string).transpose()?;
                app.append_row(params![
                    id,
                    r.shader_index,
                    r.source_type,
                    r.samples,
                    sass,
                    r.code_lines,
                    r.window_start_ns,
                    r.window_end_ns
                ])?;
            }
            app.flush()?;
        }
        {
            let mut app = tx.appender("shader_lines")?;
            for r in v {
                for l in &r.lines {
                    let stalls: Vec<(u32, u64)> = l.stalls.iter().map(|s| (s.type_index, s.samples)).collect();
                    app.append_row(params![
                        id,
                        r.shader_index,
                        l.file_index,
                        l.file,
                        l.line,
                        l.text,
                        l.samples,
                        serde_json::to_string(&stalls)?,
                        l.sass.map(|s| s.inst_executed),
                        l.sass.map(|s| s.thread_inst_executed_pred_on),
                        l.sass.map(|s| s.active_threads_per_warp)
                    ])?;
                }
            }
            app.flush()?;
        }
        tx.commit()?;
        Ok(())
    }

    /// `(shader_index, window_start_ns, window_end_ns)` of every shader whose per-line data is stored.
    pub fn shader_line_shaders(&self, id: TraceId) -> Result<Vec<(u32, f64, f64)>> {
        Ok(self
            .conn
            .prepare_cached("SELECT shader_index, window_start_ns, window_end_ns FROM shader_line_shaders WHERE trace_id = ? ORDER BY shader_index")?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<duckdb::Result<_>>()?)
    }

    /// The stored lines of one shader, `sort`ed, `offset` / `limit` applied. `None` when its lines were not read.
    pub fn shader_lines(&self, id: TraceId, shader: u32, sort: LineSort, offset: u32, limit: u32) -> Result<Option<ShaderLines>> {
        type Head = (String, u64, Option<String>, u32, f64, f64);
        let head: Option<Head> = self
            .conn
            .prepare_cached(
                "SELECT source_type, samples, sass, code_lines, window_start_ns, window_end_ns FROM shader_line_shaders
                 WHERE trace_id = ? AND shader_index = ? LIMIT 1",
            )?
            .query_row(params![id, shader], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
            .optional()?;
        let Some((source_type, samples, sass, code_lines, w0, w1)) = head else { return Ok(None) };
        let total: i64 = self
            .conn
            .prepare_cached("SELECT count(*) FROM shader_lines WHERE trace_id = ? AND shader_index = ?")?
            .query_row(params![id, shader], |r| r.get(0))?;
        type Row = (u32, String, u32, Option<String>, u64, String, Option<u64>, Option<u64>, Option<f64>);
        // ORDER BY comes from a fixed list (`LineSort::order_by`), never from the caller's text
        let sql = format!(
            "SELECT file_index, file, line, text, samples, stalls, inst_executed, thread_inst_pred_on, active_threads
             FROM shader_lines WHERE trace_id = ? AND shader_index = ? ORDER BY {} LIMIT ? OFFSET ?",
            sort.order_by()
        );
        let rows: Vec<Row> = self
            .conn
            .prepare_cached(&sql)?
            .query_map(params![id, shader, limit, offset], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))
            })?
            .collect::<duckdb::Result<_>>()?;
        let mut lines = Vec::with_capacity(rows.len());
        for (file_index, file, line, text, n, stalls, inst, pred_on, active) in rows {
            let raw: Vec<(u32, u64)> = serde_json::from_str(&stalls)?;
            let mut stalls: Vec<StallReason> = raw
                .into_iter()
                .filter(|s| s.1 > 0)
                .map(|(t, c)| StallReason { type_index: t, samples: c, pct: if n > 0 { 100.0 * c as f64 / n as f64 } else { 0.0 }, est_cycles: None })
                .collect();
            stalls.sort_by(|a, b| b.samples.cmp(&a.samples).then(a.type_index.cmp(&b.type_index)));
            let sass = match (inst, pred_on, active) {
                (Some(i), Some(p), Some(a)) => {
                    Some(SassCounters { inst_executed: i, thread_inst_executed_pred_on: p, active_threads_per_warp: a })
                }
                _ => None,
            };
            lines.push(ShaderLine {
                file_index,
                file,
                line,
                text,
                samples: n,
                pct_of_shader: if samples > 0 { 100.0 * n as f64 / samples as f64 } else { 0.0 },
                stalls,
                sass,
            });
        }
        Ok(Some(ShaderLines {
            shader_index: shader,
            source_type,
            samples,
            sass: sass_json(sass.as_deref()),
            window_start_ns: w0,
            window_end_ns: w1,
            code_lines,
            total: total.clamp(0, i64::from(u32::MAX)) as u32,
            lines,
        }))
    }
}
