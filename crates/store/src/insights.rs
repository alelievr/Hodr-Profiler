//! Agent phase 2 tables: shader source hotspots (analysis phase "hotspots") and evidence-checked
//! insights reported by the agent.

use duckdb::{OptionalExt, params};
use model::{AgentRunRecord, HotspotLine, Insight, ShaderHotspots, StallReason, TraceId};

use crate::{Error, Result, Store};

/// Hotspots of one shader over the analysis window, as the analyze job writes them.
#[derive(Debug, Clone, PartialEq)]
pub struct HotspotRecord {
    pub shader_index: u32,
    /// Shader samples in the window.
    pub samples: u64,
    /// Lines Nsight reported (only `lines` are kept).
    pub total_lines: u32,
    pub window_start_ns: f64,
    pub window_end_ns: f64,
    /// Hottest first; `pct_of_shader` and the stall `pct`s are recomputed on read.
    pub lines: Vec<HotspotLine>,
    /// The shader's Nsight SASS counters over the window (shader-profiling captures only).
    pub sass: Option<model::SassCounters>,
}

impl Store {
    // ------------------------------------------------------------------------------------------
    // hotspots
    // ------------------------------------------------------------------------------------------

    /// Replace the hotspots of the given shaders (one transaction).
    pub fn set_shader_hotspots(&mut self, id: TraceId, v: &[HotspotRecord]) -> Result<()> {
        if v.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        for r in v {
            tx.execute("DELETE FROM hotspot_shaders WHERE trace_id = ? AND shader_index = ?", params![id, r.shader_index])?;
            tx.execute("DELETE FROM shader_hotspots WHERE trace_id = ? AND shader_index = ?", params![id, r.shader_index])?;
        }
        {
            let mut app = tx.appender("hotspot_shaders")?;
            for r in v {
                let sass = r.sass.as_ref().map(serde_json::to_string).transpose()?;
                app.append_row(params![id, r.shader_index, r.samples, r.total_lines, r.window_start_ns, r.window_end_ns, sass])?;
            }
            app.flush()?;
        }
        {
            let mut app = tx.appender("shader_hotspots")?;
            for r in v {
                for l in &r.lines {
                    let stalls: Vec<(u32, u64)> = l.stalls.iter().map(|s| (s.type_index, s.samples)).collect();
                    app.append_row(params![
                        id,
                        r.shader_index,
                        l.rank,
                        l.file,
                        l.line,
                        l.line_text,
                        l.samples,
                        l.pct_of_total,
                        serde_json::to_string(&stalls)?,
                        l.sass.as_ref().map(serde_json::to_string).transpose()?
                    ])?;
                }
            }
            app.flush()?;
        }
        tx.commit()?;
        Ok(())
    }

    /// `(shader_index, samples)` of the shaders with stall samples in actions starting in `[t0, t1)`,
    /// most samples first.
    pub fn shaders_with_samples(&self, id: TraceId, t0: f64, t1: f64) -> Result<Vec<(u32, u64)>> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT s.shader_index, sum(s.samples)::BIGINT AS n FROM action_shader_samples s
                 JOIN actions a ON a.trace_id = s.trace_id AND a.id = s.action_id
                 WHERE s.trace_id = ?1 AND a.start_ns >= ?2 AND a.start_ns < ?3 AND s.samples > 0
                 GROUP BY s.shader_index ORDER BY n DESC, s.shader_index",
            )?
            .query_map(params![id, t0, t1], |r| Ok((r.get(0)?, r.get::<_, i64>(1)?.max(0) as u64)))?
            .collect::<duckdb::Result<_>>()?)
    }

    /// `(shader_index, window_start_ns, window_end_ns)` of every shader whose hotspots are stored.
    pub fn hotspot_shaders(&self, id: TraceId) -> Result<Vec<(u32, f64, f64)>> {
        Ok(self
            .conn
            .prepare_cached("SELECT shader_index, window_start_ns, window_end_ns FROM hotspot_shaders WHERE trace_id = ? ORDER BY shader_index")?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<duckdb::Result<_>>()?)
    }

    /// Stored hotspots, per shader (most samples first), lines by samples (most first). `shader` filters one shader.
    pub fn shader_hotspots(&self, id: TraceId, shader: Option<u32>) -> Result<Vec<ShaderHotspots>> {
        type Head = (u32, u64, u32, f64, f64, Option<String>, i64);
        let heads: Vec<Head> = self
            .conn
            .prepare_cached(
                "SELECT h.shader_index, h.samples, h.total_lines, h.window_start_ns, h.window_end_ns, h.sass,
                        (SELECT count(*) FROM shader_lines l WHERE l.trace_id = h.trace_id AND l.shader_index = h.shader_index)
                 FROM hotspot_shaders h
                 WHERE h.trace_id = ?1 AND (?2 IS NULL OR h.shader_index = ?2) ORDER BY h.samples DESC, h.shader_index",
            )?
            .query_map(params![id, shader], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
            .collect::<duckdb::Result<_>>()?;
        let mut out = Vec::with_capacity(heads.len());
        for (si, samples, total_lines, w0, w1, sass, lines_stored) in heads {
            type Row = (u32, String, Option<u32>, Option<String>, u64, f64, String, Option<String>);
            let rows: Vec<Row> = self
                .conn
                .prepare_cached(
                    "SELECT rank, file, line, line_text, samples, pct_of_total, stalls, sass FROM shader_hotspots
                     WHERE trace_id = ? AND shader_index = ? ORDER BY samples DESC, rank",
                )?
                .query_map(params![id, si], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
                })?
                .collect::<duckdb::Result<_>>()?;
            let mut lines = Vec::with_capacity(rows.len());
            for (rank, file, line, line_text, n, pct_of_total, stalls, line_sass) in rows {
                let raw: Vec<(u32, u64)> = serde_json::from_str(&stalls)?;
                let mut stalls: Vec<StallReason> = raw
                    .into_iter()
                    .filter(|s| s.1 > 0)
                    .map(|(t, c)| StallReason { type_index: t, samples: c, pct: if n > 0 { 100.0 * c as f64 / n as f64 } else { 0.0 }, est_cycles: None })
                    .collect();
                stalls.sort_by(|a, b| b.samples.cmp(&a.samples).then(a.type_index.cmp(&b.type_index)));
                lines.push(HotspotLine {
                    rank,
                    file,
                    line,
                    line_text,
                    samples: n,
                    pct_of_shader: if samples > 0 { 100.0 * n as f64 / samples as f64 } else { 0.0 },
                    pct_of_total,
                    stalls,
                    sass: crate::shaderprof::sass_json(line_sass.as_deref()),
                });
            }
            out.push(ShaderHotspots {
                shader_index: si,
                samples,
                total_lines,
                window_start_ns: w0,
                window_end_ns: w1,
                lines,
                sass: crate::shaderprof::sass_json(sass.as_deref()),
                lines_stored: lines_stored.clamp(0, i64::from(u32::MAX)) as u32,
            });
        }
        Ok(out)
    }

    // ------------------------------------------------------------------------------------------
    // insights
    // ------------------------------------------------------------------------------------------

    /// Store an insight; returns its new id (`v.id` is ignored; `created_at_ms` 0 = now).
    pub fn insert_insight(&mut self, v: &Insight) -> Result<i64> {
        if self.trace_complete(v.scope.trace_id)?.is_none() {
            return Err(Error::TraceNotFound(v.scope.trace_id));
        }
        let id: i64 = self.conn.query_row("SELECT nextval('insight_id_seq')", [], |r| r.get(0))?;
        let mut ins = v.clone();
        ins.id = id;
        if ins.created_at_ms == 0 {
            ins.created_at_ms = now_ms();
        }
        self.conn.execute(
            "INSERT INTO insights VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                id,
                ins.scope.trace_id,
                ins.run_id,
                ins.created_at_ms,
                ins.category,
                ins.severity,
                ins.title,
                serde_json::to_string(&ins)?
            ],
        )?;
        Ok(id)
    }

    /// Insights of a trace, oldest first.
    pub fn insights(&self, trace: TraceId) -> Result<Vec<Insight>> {
        let bodies: Vec<String> = self
            .conn
            .prepare_cached("SELECT body FROM insights WHERE trace_id = ? ORDER BY id")?
            .query_map(params![trace], |r| r.get(0))?
            .collect::<duckdb::Result<_>>()?;
        bodies.iter().map(|b| Ok(serde_json::from_str(b)?)).collect()
    }

    /// One insight by id.
    pub fn insight(&self, id: i64) -> Result<Option<Insight>> {
        let body: Option<String> =
            self.conn.prepare_cached("SELECT body FROM insights WHERE id = ?")?.query_row(params![id], |r| r.get(0)).optional()?;
        body.map(|b| serde_json::from_str(&b).map_err(Error::from)).transpose()
    }

    /// Delete an insight; false when no insight has that id.
    pub fn delete_insight(&mut self, id: i64) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM insights WHERE id = ?", params![id])? > 0)
    }

    /// Rewrite a stored insight's body (e.g. its source refs' origins); false when no insight has its id.
    pub fn update_insight(&mut self, v: &Insight) -> Result<bool> {
        Ok(self.conn.execute("UPDATE insights SET body = ? WHERE id = ?", params![serde_json::to_string(v)?, v.id])? > 0)
    }

    // ------------------------------------------------------------------------------------------
    // agent runs
    // ------------------------------------------------------------------------------------------

    /// Insert or replace an agent run (by run id). Runs of unknown traces are refused.
    pub fn save_agent_run(&mut self, r: &AgentRunRecord) -> Result<()> {
        if self.trace_complete(r.trace_id)?.is_none() {
            return Err(Error::TraceNotFound(r.trace_id));
        }
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM agent_runs WHERE run_id = ?", params![r.run_id])?;
        tx.execute(
            "INSERT INTO agent_runs VALUES (?, ?, ?, ?, ?)",
            params![r.run_id, r.trace_id, r.started_at_ms, r.status, serde_json::to_string(r)?],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Runs of a trace, newest first.
    pub fn agent_runs(&self, trace: TraceId) -> Result<Vec<AgentRunRecord>> {
        let bodies: Vec<String> = self
            .conn
            .prepare_cached("SELECT body FROM agent_runs WHERE trace_id = ? ORDER BY started_at_ms DESC, run_id DESC")?
            .query_map(params![trace], |r| r.get(0))?
            .collect::<duckdb::Result<_>>()?;
        bodies.iter().map(|b| Ok(serde_json::from_str(b)?)).collect()
    }

    pub fn agent_run(&self, run_id: &str) -> Result<Option<AgentRunRecord>> {
        let body: Option<String> =
            self.conn.prepare_cached("SELECT body FROM agent_runs WHERE run_id = ?")?.query_row(params![run_id], |r| r.get(0)).optional()?;
        body.map(|b| serde_json::from_str(&b).map_err(Error::from)).transpose()
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}
