//! Display names every consumer reads from the store (v8): shader display names (`shaders.display_name`,
//! the entry point resolved through the per-shader occupancy metric names), pass labels naming the shaders a
//! pass runs (`passes.label` with the API-call label kept in `passes.api_label`, and the matching action
//! labels), and the cleanup of the trace warnings an analysis run owns. Derived once per trace (after an
//! analysis, and by the v8 backfill), never on a read.

use std::collections::{HashMap, HashSet};

use duckdb::params;
use model::{OccupancyName, PassLabelNote, PassShaderEvidence, RangeKind, ShaderInfo, TraceId};

use crate::{Result, Store};

/// Is this a pass label of a queue without markers ("#14 vkCmdDispatch", "#14 vkCmdDispatch · Name")?
fn is_position_label(label: &str) -> bool {
    let rest = label.strip_prefix('#').unwrap_or("");
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && rest[digits..].starts_with(' ')
}

/// Handle part of a pipeline range name ("0x000002a2b3c2e848 | VkPipeline" → "0x000002a2b3c2e848"), as the
/// shader catalog names pipelines without a debug name.
fn handle_of(name: &str) -> &str {
    name.split(" | ").next().unwrap_or(name).trim()
}

impl Store {
    /// Resolve and store every shader's display name (`model::resolve_shader_display_names`) from the
    /// trace's metric catalog: the per-shader occupancy metrics name shaders by entry point + hash.
    pub fn refresh_shader_names(&mut self, id: TraceId) -> Result<()> {
        let shaders = self.shaders(id)?;
        if shaders.is_empty() {
            return Ok(());
        }
        // the analysis's own catalog read (shader_occupancy) first, then the metric catalog stored at import
        let metrics: Vec<(String, String)> = self
            .conn
            .prepare_cached(&format!(
                "SELECT name, full_id FROM (
                     SELECT 0 AS src, shader_index AS k, 0 AS sub, name, full_id FROM shader_occupancy WHERE trace_id = ?1
                     UNION ALL
                     SELECT 1, metric_index, sub_index, name, full_id FROM metrics WHERE trace_id = ?1 AND full_id LIKE '%{}%')
                 ORDER BY src, k, sub",
                model::SHADER_OCCUPANCY_ID
            ))?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<duckdb::Result<_>>()?;
        let mut occ: Vec<OccupancyName<'_>> = Vec::new();
        for (name, full_id) in &metrics {
            if let Some((device, shader_index)) = model::parse_shader_occupancy_id(full_id) {
                if !occ.iter().any(|o| o.device == device && o.shader_index == shader_index) {
                    occ.push(OccupancyName { device, shader_index, name });
                }
            }
        }
        let names = model::resolve_shader_display_names(&shaders, &occ);
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare("UPDATE shaders SET display_name = ? WHERE trace_id = ? AND idx = ?")?;
            for (s, n) in shaders.iter().zip(&names) {
                if s.display_name != *n {
                    st.execute(params![n, id, s.index])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Replace the shader catalog's pipelines `(pipeline_index, name)` (name = debug name or handle), written
    /// with the shader catalog (`set_shaders`) by the analysis: pass labels map a pipeline binding to its
    /// shaders through them.
    pub fn set_shader_pipelines(&mut self, id: TraceId, v: &[(u32, String)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM shader_pipelines WHERE trace_id = ?", params![id])?;
        {
            let mut app = tx.appender("shader_pipelines")?;
            for (i, n) in v {
                app.append_row(params![id, i, n])?;
            }
            app.flush()?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Label the passes of a trace without debug names by the shaders they run
    /// (`model::pick_pass_shaders`: the bound pipeline's shaders, else the shaders with stall samples, else
    /// the dominant resident shader): `passes.label` = "#26 gather_far · vkCmdDispatch" (the API-call label in
    /// `api_label`, the source in `label_source`), the pass's actions labelled "gather_far · vkCmdDispatch".
    /// Re-derives from scratch (idempotent). A trace with pipeline debug names keeps its labels (debug names
    /// win), and so do marker-keyed passes. Returns the number of passes labelled.
    pub fn derive_pass_labels(&mut self, id: TraceId) -> Result<u32> {
        let c = &self.conn;
        let has_debug: i64 = c
            .prepare_cached("SELECT count(*) FROM queue_ranges WHERE trace_id = ? AND kind = ? AND debug_name IS NOT NULL")?
            .query_row(params![id, RangeKind::Pipeline.code()], |r| r.get(0))?;
        // the API-call labels (derived labels undone)
        let passes: Vec<(u32, String)> = c
            .prepare_cached("SELECT key, coalesce(api_label, label) FROM passes WHERE trace_id = ? ORDER BY key")?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<duckdb::Result<_>>()?;
        let mut derived: Vec<(u32, String, String, &'static str, Vec<String>)> = Vec::new(); // key, pass label, action label, source, names
        if has_debug == 0 {
            derived = self.pass_shader_labels(id, &passes)?;
        }
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE passes SET label = api_label, api_label = NULL, label_source = NULL, label_shaders = NULL
             WHERE trace_id = ? AND api_label IS NOT NULL",
            params![id],
        )?;
        if has_debug == 0 {
            // without pipeline debug names an action's label is its base name (`ingest::derive::action_label`)
            tx.execute("UPDATE actions SET label = base_name WHERE trace_id = ? AND label <> base_name", params![id])?;
            let mut up_pass = tx.prepare(
                "UPDATE passes SET api_label = label, label = ?, label_source = ?, label_shaders = ? WHERE trace_id = ? AND key = ?",
            )?;
            let mut up_act = tx.prepare("UPDATE actions SET label = ? WHERE trace_id = ? AND pass_key = ?")?;
            for (key, label, action_label, source, names) in &derived {
                up_pass.execute(params![label, source, serde_json::to_string(names)?, id, key])?;
                up_act.execute(params![action_label, id, key])?;
            }
        }
        tx.commit()?;
        Ok(derived.len() as u32)
    }

    /// The derivation of [`Store::derive_pass_labels`]: `(key, pass label, action label, source, names)` per
    /// labelled pass, from the passes' API-call labels.
    #[allow(clippy::type_complexity)]
    fn pass_shader_labels(&self, id: TraceId, passes: &[(u32, String)]) -> Result<Vec<(u32, String, String, &'static str, Vec<String>)>> {
        let shaders: Vec<ShaderInfo> = self.shaders(id)?;
        if shaders.is_empty() {
            return Ok(Vec::new());
        }
        let c = &self.conn;
        // actions: (id, pass, base name, start, end, pipeline handle)
        let ranges: HashMap<u32, String> = c
            .prepare_cached("SELECT id, name FROM queue_ranges WHERE trace_id = ? AND kind = ?")?
            .query_map(params![id, RangeKind::Pipeline.code()], |r| Ok((r.get::<_, u32>(0)?, handle_of(&r.get::<_, String>(1)?).to_string())))?
            .collect::<duckdb::Result<_>>()?;
        type Act = (u32, u32, String, f64, f64, Option<u32>);
        let actions: Vec<Act> = c
            .prepare_cached("SELECT id, pass_key, base_name, start_ns, end_ns, pipeline FROM actions WHERE trace_id = ? ORDER BY id")?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<duckdb::Result<_>>()?;
        let handle = |a: &Act| a.5.and_then(|p| ranges.get(&p)).map(String::as_str);
        // catalog pipeline handle → shaders
        let pipe_names: Vec<(u32, String)> = c
            .prepare_cached("SELECT pipeline_index, name FROM shader_pipelines WHERE trace_id = ?")?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<duckdb::Result<_>>()?;
        let mut pipe_shaders: HashMap<&str, Vec<u32>> = HashMap::new();
        for (pi, name) in &pipe_names {
            let e = pipe_shaders.entry(name.trim()).or_default();
            for s in shaders.iter().filter(|s| s.pipelines.contains(pi)) {
                if !e.contains(&s.index) {
                    e.push(s.index);
                }
            }
        }
        // stall samples of analysed actions with a known pipeline: per action, and per pipeline handle
        let mixed: HashSet<u32> = c
            .prepare_cached("SELECT action_id FROM analysed_actions WHERE trace_id = ? AND mixed")?
            .query_map(params![id], |r| r.get(0))?
            .collect::<duckdb::Result<_>>()?;
        let mut samples_of: HashMap<u32, Vec<(u32, u64)>> = HashMap::new();
        for row in c
            .prepare_cached("SELECT action_id, shader_index, samples FROM action_shader_samples WHERE trace_id = ? AND samples > 0")?
            .query_map(params![id], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?, u64::from(r.get::<_, u32>(2)?))))?
        {
            let (a, s, n) = row?;
            // "mixed" actions (pipeline unknown) kept every shader of their time window: not evidence
            if !mixed.contains(&a) {
                samples_of.entry(a).or_default().push((s, n));
            }
        }
        let mut by_handle: HashMap<&str, HashMap<u32, u64>> = HashMap::new();
        for a in &actions {
            if let (Some(h), Some(ss)) = (handle(a), samples_of.get(&a.0)) {
                let e = by_handle.entry(h).or_default();
                for &(s, n) in ss {
                    *e.entry(s).or_insert(0) += n;
                }
            }
        }
        // occupancy samples (non-zero only) inside the coverage, by start
        let cov = self.occupancy_coverage(id)?;
        let mut occ = match cov {
            Some((c0, c1)) => self.occupancy_samples(id, c0, c1)?,
            None => Vec::new(),
        };
        occ.sort_by(|a, b| a.1.total_cmp(&b.1));
        let max_len = occ.iter().map(|o| o.2 - o.1).fold(0.0, f64::max);

        let mut by_pass: HashMap<u32, Vec<&Act>> = HashMap::new();
        for a in &actions {
            by_pass.entry(a.1).or_default().push(a);
        }
        let name_of: HashMap<u32, &str> = shaders.iter().map(|s| (s.index, s.shown_name())).collect();
        let mut out = Vec::new();
        for (key, api_label) in passes {
            if !is_position_label(api_label) {
                continue; // marker-keyed pass: its label is a debug label
            }
            let Some(acts) = by_pass.get(key) else { continue };
            let Some(base) = acts.first().map(|a| a.2.clone()) else { continue };
            let mut ev = PassShaderEvidence { base_name: base.clone(), ..Default::default() };
            let mut pipe: HashMap<u32, u64> = HashMap::new();
            let mut own: HashMap<u32, u64> = HashMap::new();
            let mut handles: Vec<&str> = Vec::new();
            let mut occ_sum: HashMap<u32, f64> = HashMap::new();
            for a in acts {
                if let Some(h) = handle(a) {
                    if !handles.contains(&h) {
                        handles.push(h);
                    }
                    for &s in pipe_shaders.get(h).map(Vec::as_slice).unwrap_or(&[]) {
                        *pipe.entry(s).or_insert(0) += 1;
                    }
                }
                for &(s, n) in samples_of.get(&a.0).map(Vec::as_slice).unwrap_or(&[]) {
                    *own.entry(s).or_insert(0) += n;
                }
                if let Some((c0, c1)) = cov {
                    if a.3 >= c0 && a.4 <= c1 && a.4 > a.3 {
                        ev.occupancy_ns += a.4 - a.3;
                        ev.occupancy_actions += 1;
                        let hi = occ.partition_point(|o| o.1 < a.4);
                        for o in occ[..hi].iter().rev() {
                            if o.1 + max_len < a.3 {
                                break;
                            }
                            let ov = o.2.min(a.4) - o.1.max(a.3);
                            if ov > 0.0 {
                                *occ_sum.entry(o.0).or_insert(0.0) += o.3 * ov;
                            }
                        }
                    }
                }
            }
            if own.is_empty() {
                // the same pipeline's samples in other analysed actions
                for h in &handles {
                    for (&s, &n) in by_handle.get(h).into_iter().flatten() {
                        *own.entry(s).or_insert(0) += n;
                    }
                }
            }
            let sorted = |m: HashMap<u32, u64>| {
                let mut v: Vec<(u32, u64)> = m.into_iter().collect();
                v.sort_unstable();
                v
            };
            ev.pipeline = sorted(pipe);
            ev.stall_samples = sorted(own);
            ev.occupancy = occ_sum.into_iter().collect();
            ev.occupancy.sort_by_key(|o| o.0);
            let Some(picked) = model::pick_pass_shaders(&ev, &shaders) else { continue };
            let names: Vec<String> = picked.shaders.iter().map(|s| name_of.get(s).map_or_else(|| format!("shader {s}"), |n| n.to_string())).collect();
            out.push((*key, model::shader_pass_label(api_label, &base, &names), model::shader_action_label(&names, &base), picked.source, names));
        }
        Ok(out)
    }

    /// Passes whose label was derived from shaders (`TraceDetail::pass_label_notes`).
    pub fn pass_label_notes(&self, id: TraceId) -> Result<Vec<PassLabelNote>> {
        let rows: Vec<(u32, String, Option<String>, Option<String>)> = self
            .conn
            .prepare_cached("SELECT key, api_label, label_source, label_shaders FROM passes WHERE trace_id = ? AND api_label IS NOT NULL ORDER BY key")?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<duckdb::Result<_>>()?;
        Ok(rows
            .into_iter()
            .map(|(pass_key, api_label, source, shaders)| PassLabelNote {
                pass_key,
                api_label,
                source: source.unwrap_or_default(),
                shaders: shaders.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
            })
            .collect())
    }

    // ------------------------------------------------------------------------------------------
    // warnings
    // ------------------------------------------------------------------------------------------

    /// Record an analysis run's warnings (`model::merge_analysis_warnings`): import / collect warnings kept,
    /// earlier analysis warnings replaced (all of them when the run completed).
    pub fn replace_analysis_warnings(&mut self, id: TraceId, run: &[String], complete: bool) -> Result<()> {
        let mut meta = self.trace_meta(id)?;
        let merged = model::merge_analysis_warnings(&meta.warnings, run, complete);
        if merged != meta.warnings {
            meta.warnings = merged;
            self.update_trace_meta(&meta)?;
        }
        Ok(())
    }

    /// `(frames with stall samples, analysed frames)`: frames of the analysis windows (every window, see
    /// `analysis_windows`) holding a stall-analysed action, and the frames with an action starting in a window.
    pub fn stall_frame_coverage(&self, id: TraceId) -> Result<(u32, u32)> {
        let (covered, frames): (i64, i64) = self
            .conn
            .prepare_cached(
                "WITH a AS (SELECT a.id, a.frame FROM actions a
                            WHERE a.trace_id = ?1 AND a.frame IS NOT NULL
                              AND EXISTS (SELECT 1 FROM analysis_windows w
                                          WHERE w.trace_id = ?1 AND a.start_ns >= w.start_ns AND a.start_ns < w.end_ns))
                 SELECT (SELECT count(DISTINCT a.frame) FROM a JOIN analysed_actions x ON x.trace_id = ?1 AND x.action_id = a.id),
                        (SELECT count(DISTINCT frame) FROM a)",
            )?
            .query_row(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok((covered.clamp(0, i64::from(u32::MAX)) as u32, frames.clamp(0, i64::from(u32::MAX)) as u32))
    }

    /// Clean up a trace's stored warnings (`model::normalize_warnings`: identical ones once, the latest per
    /// analysis kind) and restate the stall coverage warning from the stored samples (dropped once every
    /// analysed frame has stall samples). Returns whether anything changed.
    pub fn normalize_trace_warnings(&mut self, id: TraceId) -> Result<bool> {
        let mut meta = self.trace_meta(id)?;
        let mut ws = model::normalize_warnings(&meta.warnings);
        if let Some(i) = ws.iter().position(|w| model::analysis_warning_kind(w) == Some("stall_coverage")) {
            let (covered, frames) = self.stall_frame_coverage(id)?;
            match model::stall_coverage_ms(&ws[i]) {
                _ if frames == 0 || covered >= frames => {
                    ws.remove(i);
                }
                Some(ms) => ws[i] = model::stall_coverage_warning(covered, frames, ms),
                None => {}
            }
        }
        if ws == meta.warnings {
            return Ok(false);
        }
        meta.warnings = ws;
        self.update_trace_meta(&meta)?;
        Ok(true)
    }

    /// The v7 → v8 backfill of one trace: shader display names, pass labels, warnings.
    pub fn refresh_trace_labels(&mut self, id: TraceId) -> Result<()> {
        self.refresh_shader_names(id)?;
        self.derive_pass_labels(id)?;
        self.normalize_trace_warnings(id)?;
        Ok(())
    }

    /// v7 → v8: [`Store::refresh_trace_labels`] for every trace. A trace that fails is skipped (its labels
    /// are derived again by its next analysis); returns those failures.
    pub fn backfill_v8(&mut self) -> Result<Vec<(TraceId, String)>> {
        let mut failed = Vec::new();
        for id in self.trace_ids()? {
            if let Err(e) = self.refresh_trace_labels(id) {
                failed.push((id, e.to_string()));
            }
        }
        Ok(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_labels() {
        assert!(is_position_label("#26 vkCmdDispatch"));
        assert!(is_position_label("#14 vkCmdDispatch · InterlockColor"));
        assert!(!is_position_label("Frame/GBuffer/vkCmdDrawIndexed #2"));
        assert!(!is_position_label("#x vkCmdDraw"));
        assert!(!is_position_label("#3"));
        assert_eq!(handle_of("0x000002a2b3c2e848 | VkPipeline"), "0x000002a2b3c2e848");
    }
}
