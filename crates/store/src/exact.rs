//! Nsight-exact values (docs/ALL_METRICS.md "Nsight-exact values"): the readers behind every per-pass, per-frame and
//! per-range metric value the UI and the MCP tools show, and what the metric load still has to fetch for them.
//!
//! A value is, in order:
//! 1. Nsight's `value` over the action, stored in `action_values` with `exact` (the metric load's per-action tasks,
//!    the analysis's metric phase, the import's first frames), or over a time range in `metric_range_values`;
//! 2. for a PM stall metric (`model::is_local_exact_counter`, sub-metric 0) whose per-trace spot check passed
//!    (`exact_checks`): the time-weighted mean of its stored samples over the action / range (equal to Nsight's);
//! 3. otherwise pending: the UI shows "…" and asks for it (`request_exact_values`); a sample estimate never stands in.

use std::collections::{HashMap, HashSet};

use duckdb::params;
use model::{ExactCheck, LaneScale, LaneSpec, MetricKey, TraceId};

use crate::{ActionRef, ExactAction, Result, Store};

/// A lane over one action or range from its exact source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ExactCell {
    /// Nsight's value (or the checked local stall value), in the lane's unit; `None` = Nsight has none there.
    Value(Option<f64>),
    /// Not stored yet.
    Pending,
}

/// The input of a slot-based analysis (memory, atomics) over a scope, from Nsight's exact values: one pseudo-sample
/// per instance (pass scope: each action of the pass in the frame range; range scope: the range) with every slot's
/// value over it (`cols[slot][instance]`, NaN where Nsight has none or the value is pending).
pub(crate) struct ExactScope {
    /// `(start, end, weight = duration)` per instance.
    pub samples: Vec<(f64, f64, f64)>,
    pub cols: Vec<Vec<f64>>,
    /// Instance × slot values still pending, and the lanes they belong to.
    pub pending: u32,
    pub pending_lanes: Vec<LaneSpec>,
    /// Instance × slot values in total (resolved slots only).
    pub total: u32,
}

impl Store {
    /// [`ExactScope`] of `scope` for the resolved slots `specs` (`None` = the catalog lacks that input).
    pub(crate) fn exact_scope_columns(&self, id: TraceId, scope: crate::MemoryScope, specs: &[Option<LaneSpec>]) -> Result<ExactScope> {
        let lanes: Vec<LaneSpec> = {
            let mut v: Vec<LaneSpec> = specs.iter().flatten().copied().collect();
            let mut seen = HashSet::new();
            v.retain(|l| seen.insert((l.metric_index, l.sub_index)));
            v
        };
        let mut out = ExactScope { samples: Vec::new(), cols: vec![Vec::new(); specs.len()], pending: 0, pending_lanes: Vec::new(), total: 0 };
        let mut pending_lane: HashSet<(u32, u32)> = HashSet::new();
        // per lane (dedup order), per instance
        let cells: Vec<Vec<ExactCell>> = match scope {
            crate::MemoryScope::Pass { pass_key, frames, window } => {
                let keys: Vec<MetricKey> = lanes.iter().map(|l| l.key()).collect();
                let (exact, mut acts) = self.exact_action_rows(id, frames, window, Some(pass_key), &keys)?;
                acts.retain(|a| a.end_ns > a.start_ns);
                out.samples = acts.iter().map(|a| (a.start_ns, a.end_ns, a.end_ns - a.start_ns)).collect();
                self.exact_lane_cells(id, &lanes, &acts, &exact)?.0
            }
            crate::MemoryScope::Range { t0, t1 } => {
                out.samples = vec![(t0, t1, t1 - t0)];
                lanes
                    .iter()
                    .map(|l| {
                        Ok(vec![match self.exact_range_value(id, l.metric_index, l.sub_index, t0, t1)? {
                            Some(v) => ExactCell::Value(v),
                            None => ExactCell::Pending,
                        }])
                    })
                    .collect::<Result<_>>()?
            }
        };
        let idx: HashMap<(u32, u32), usize> = lanes.iter().enumerate().map(|(i, l)| ((l.metric_index, l.sub_index), i)).collect();
        for (slot, spec) in specs.iter().enumerate() {
            let Some(l) = spec else { continue };
            let Some(&li) = idx.get(&(l.metric_index, l.sub_index)) else { continue };
            out.cols[slot] = cells[li]
                .iter()
                .map(|c| match c {
                    ExactCell::Value(Some(v)) => *v,
                    _ => f64::NAN,
                })
                .collect();
        }
        for (li, l) in lanes.iter().enumerate() {
            out.total += cells[li].len() as u32;
            let p = cells[li].iter().filter(|c| matches!(c, ExactCell::Pending)).count() as u32;
            if p > 0 && pending_lane.insert((l.metric_index, l.sub_index)) {
                out.pending_lanes.push(*l);
            }
            out.pending += p;
        }
        Ok(out)
    }

    /// Spot checks of the trace's locally computed metrics.
    pub fn exact_checks(&self, id: TraceId) -> Result<Vec<ExactCheck>> {
        let mut st = self.conn.prepare_cached(
            "SELECT metric_index, pairs, max_rel_err, ok, checked_ms FROM exact_checks WHERE trace_id = ? ORDER BY metric_index",
        )?;
        let rows = st.query_map(params![id], |r| {
            Ok(ExactCheck { metric_index: r.get(0)?, pairs: r.get(1)?, max_rel_err: r.get(2)?, ok: r.get(3)?, checked_ms: r.get(4)? })
        })?;
        Ok(rows.collect::<duckdb::Result<_>>()?)
    }

    /// Store (replace) the spot check of one metric.
    pub fn set_exact_check(&mut self, id: TraceId, c: &ExactCheck) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM exact_checks WHERE trace_id = ? AND metric_index = ?", params![id, c.metric_index])?;
        tx.execute(
            "INSERT INTO exact_checks VALUES (?, ?, ?, ?, ?, ?)",
            params![id, c.metric_index, c.pairs, c.max_rel_err, c.ok, c.checked_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The trace's PM stall metrics (sub-metric 0 matches `model::is_local_exact_counter`): candidates for the local
    /// computation, by metric index.
    pub fn local_exact_candidates(&self, id: TraceId) -> Result<Vec<u32>> {
        let subs = self.metric_subs(id)?;
        let subs = if subs.is_empty() { self.subs_from_import_catalog(id)? } else { subs };
        let mut v: Vec<u32> = subs.iter().filter(|r| r.sub_index == 0 && model::is_local_exact_counter(&r.full_id)).map(|r| r.metric_index).collect();
        v.sort_unstable();
        v.dedup();
        Ok(v)
    }

    /// Metrics computed from samples on this trace: the stall candidates whose spot check passed.
    pub fn local_exact_metrics(&self, id: TraceId) -> Result<HashSet<u32>> {
        let ok: HashSet<u32> = self.exact_checks(id)?.into_iter().filter(|c| c.ok).map(|c| c.metric_index).collect();
        Ok(self.local_exact_candidates(id)?.into_iter().filter(|m| ok.contains(m)).collect())
    }

    /// SQL condition on `action_values` alias `v`: a value this app may show, i.e. Nsight's own (`exact`) or a
    /// sample-derived value of a stall metric whose spot check passed (docs/ALL_METRICS.md "Nsight-exact values").
    pub fn shown_value_filter(&self, id: TraceId) -> Result<String> {
        let mut local: Vec<u32> = self.local_exact_metrics(id)?.into_iter().collect();
        local.sort_unstable();
        Ok(if local.is_empty() {
            "v.exact".to_string()
        } else {
            format!("(v.exact OR (v.sub_index = 0 AND v.metric_index IN ({})))", crate::int_list(&local))
        })
    }

    /// Time-weighted means of the stored samples of `metrics` over each action whose samples are all stored:
    /// `(action, metric) → mean` (no entry = not fully stored, or no data).
    pub(crate) fn sample_means(&self, id: TraceId, metrics: &[u32], spans: &[(u32, f64, f64)]) -> Result<HashMap<(u32, u32), f64>> {
        let mut out = HashMap::new();
        if metrics.is_empty() || spans.is_empty() {
            return Ok(out);
        }
        let t0 = spans.iter().map(|a| a.1).fold(f64::INFINITY, f64::min);
        let t1 = spans.iter().map(|a| a.2).fold(f64::NEG_INFINITY, f64::max).max(t0 + 1.0);
        let lanes: Vec<LaneSpec> = metrics.iter().map(|&m| LaneSpec { metric_index: m, sub_index: 0, scale: LaneScale::None }).collect();
        let inp = self.lane_inputs(id, &lanes, t0, t1)?;
        let starts: Vec<f64> = inp.timings.iter().map(|x| x.0).collect();
        let mut v = Vec::new();
        for (li, l) in lanes.iter().enumerate() {
            inp.lane_values(li, l, &mut v);
            let stored = inp.lane_coverage(li, l);
            for &(aid, s, e) in spans {
                let mut c = crate::allmetrics::LaneCell::default();
                inp.add_action(&starts, &v, stored.as_ref(), s, e, &mut c);
                if let Some(m) = c.mean() {
                    out.insert((aid, l.metric_index), m);
                }
            }
        }
        Ok(out)
    }

    /// Each lane over each action from its exact source (`cells[lane][action]`, in `acts` order), in the lane's unit
    /// (stall / pipe lanes: cycles over the action). Also returns which lanes are computed from samples.
    pub(crate) fn exact_lane_cells(&self, id: TraceId, lanes: &[LaneSpec], acts: &[ExactAction], exact: &HashMap<(u32, MetricKey), Option<f64>>) -> Result<(Vec<Vec<ExactCell>>, Vec<bool>)> {
        let local = self.local_exact_metrics(id)?;
        let is_local = |l: &LaneSpec| l.sub_index == 0 && local.contains(&l.metric_index);
        let local_lanes: Vec<bool> = lanes.iter().map(is_local).collect();
        let mut lm: Vec<u32> = lanes.iter().filter(|l| is_local(l)).map(|l| l.metric_index).collect();
        lm.sort_unstable();
        lm.dedup();
        // local means only where no Nsight value is stored
        let need: Vec<(u32, f64, f64)> = acts
            .iter()
            .filter(|a| lanes.iter().any(|l| is_local(l) && !exact.contains_key(&(a.id, l.key()))))
            .map(|a| (a.id, a.start_ns, a.end_ns))
            .collect();
        let means = self.sample_means(id, &lm, &need)?;
        let rate = if lanes.iter().any(|l| l.scale != LaneScale::None) { self.metric_stall_scale(id)?.rate_factor } else { 1.0 };
        let cells = lanes
            .iter()
            .map(|l| {
                acts.iter()
                    .map(|a| {
                        let dur = (a.end_ns - a.start_ns).max(0.0);
                        if model::is_mem_lane(l.metric_index) {
                            return ExactCell::Value(None);
                        }
                        match exact.get(&(a.id, l.key())) {
                            Some(v) => ExactCell::Value(v.map(|x| model::lane_action_value(l, x, dur, rate))),
                            None => match means.get(&(a.id, l.metric_index)).filter(|_| is_local(l)) {
                                Some(&m) => ExactCell::Value(Some(model::lane_action_value(l, m, dur, rate))),
                                None if a.in_coverage => ExactCell::Pending,
                                None => ExactCell::Value(None),
                            },
                        }
                    })
                    .collect()
            })
            .collect();
        Ok((cells, local_lanes))
    }

    /// Actions of `passes` (all passes when empty) in frames `[f0, f1]` (all with `None`) inside the metric coverage
    /// whose value of `lane` is neither stored exact nor computable from samples (a checked stall metric with its
    /// samples stored): what the metric load fetches for the lane, with each action's pass. In `passes` order, then
    /// time order.
    pub fn exact_missing_actions(&self, id: TraceId, lane: LaneSpec, frames: Option<(u32, u32)>, passes: &[u32]) -> Result<Vec<(u32, ActionRef)>> {
        self.exact_missing_actions_in(id, lane, frames, None, passes)
    }

    /// [`Self::exact_missing_actions`] limited to the actions overlapping `window` (`[t0, t1)` ns; `None` = no time
    /// filter): the instances a precise time selection shows.
    pub fn exact_missing_actions_in(
        &self,
        id: TraceId,
        lane: LaneSpec,
        frames: Option<(u32, u32)>,
        window: Option<(f64, f64)>,
        passes: &[u32],
    ) -> Result<Vec<(u32, ActionRef)>> {
        if model::is_mem_lane(lane.metric_index) {
            return Ok(Vec::new());
        }
        let refs = self.actions_without_exact_value_in(id, lane.metric_index, lane.sub_index, frames, window)?;
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        // pass and span of each action
        let mut st = self.conn.prepare_cached("SELECT id, pass_key, start_ns, end_ns FROM actions WHERE trace_id = ?")?;
        let info: HashMap<u32, (u32, f64, f64)> =
            st.query_map(params![id], |r| Ok((r.get::<_, u32>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?.collect::<duckdb::Result<_>>()?;
        let order: HashMap<u32, usize> = passes.iter().enumerate().map(|(i, p)| (*p, i)).collect();
        let mut refs: Vec<(usize, u32, ActionRef)> = refs
            .into_iter()
            .filter_map(|a| {
                let p = info.get(&a.id)?.0;
                if passes.is_empty() { Some((0, p, a)) } else { order.get(&p).map(|&i| (i, p, a)) }
            })
            .collect();
        refs.sort_by_key(|x| x.0);
        let mut refs: Vec<(u32, ActionRef)> = refs.into_iter().map(|x| (x.1, x.2)).collect();
        if lane.sub_index == 0 && self.local_exact_metrics(id)?.contains(&lane.metric_index) {
            let spans: Vec<(u32, f64, f64)> = refs.iter().filter_map(|(_, a)| info.get(&a.id).map(|i| (a.id, i.1, i.2))).collect();
            let means = self.sample_means(id, &[lane.metric_index], &spans)?;
            refs.retain(|(_, a)| !means.contains_key(&(a.id, lane.metric_index)));
        }
        Ok(refs)
    }

    /// Nsight's value of `(metric, sub)` over exactly `[t0, t1)` when stored (`Some(None)` = Nsight has none there),
    /// else the time-weighted sample mean for a checked stall metric whose samples cover the range, else `None`
    /// (pending).
    pub fn exact_range_value(&self, id: TraceId, metric: u32, sub: u32, t0: f64, t1: f64) -> Result<Option<Option<f64>>> {
        let hit = self.metric_range_values(id, metric, sub, t0 - 0.5, t1 + 0.5)?.into_iter().find(|r| (r.0 - t0).abs() <= 0.5 && (r.1 - t1).abs() <= 0.5);
        if let Some(r) = hit {
            return Ok(Some(r.2));
        }
        if sub == 0 && self.local_exact_metrics(id)?.contains(&metric) {
            if let Some(m) = self.sample_means(id, &[metric], &[(0, t0, t1)])?.get(&(0, metric)) {
                return Ok(Some(Some(*m)));
            }
        }
        Ok(None)
    }

    /// Time-weighted sample means of one metric over these spans `(action, start, end)` where all their samples are
    /// stored (the spot check's local side).
    pub fn exact_sample_means(&self, id: TraceId, metric: u32, spans: &[(u32, f64, f64)]) -> Result<HashMap<u32, f64>> {
        Ok(self.sample_means(id, &[metric], spans)?.into_iter().map(|((a, _), v)| (a, v)).collect())
    }

    /// Actions for the spot check of each of `metrics`: up to `per_metric` actions spread over the trace whose samples
    /// of the metric are all stored, preferring a non-zero mean (a zero says little): `(metric, action, start, end)`.
    pub fn exact_check_actions(&self, id: TraceId, metrics: &[u32], per_metric: usize) -> Result<Vec<(u32, ActionRef, f64, f64)>> {
        let mut st = self.conn.prepare_cached(
            "SELECT a.id, q.device_index, q.queue_index, a.queue_range_index, a.start_ns, a.end_ns FROM actions a
             JOIN queues q ON q.trace_id = a.trace_id AND q.row = a.queue_row
             WHERE a.trace_id = ?1 AND a.end_ns > a.start_ns
               AND a.end_ns <= coalesce((SELECT metric_coverage_end_ns FROM traces WHERE trace_id = ?1), 'infinity'::DOUBLE)
             ORDER BY a.start_ns",
        )?;
        let all: Vec<(ActionRef, f64, f64)> = st
            .query_map(params![id], |r| {
                Ok((ActionRef { id: r.get(0)?, device_index: r.get(1)?, queue_index: r.get(2)?, queue_range_index: r.get(3)? }, r.get(4)?, r.get(5)?))
            })?
            .collect::<duckdb::Result<_>>()?;
        let mut out = Vec::new();
        if all.is_empty() || metrics.is_empty() {
            return Ok(out);
        }
        // a deterministic spread of candidates (every k-th action, offset by the trace id)
        let step = (all.len() / 256).max(1);
        let cand: Vec<&(ActionRef, f64, f64)> = all.iter().skip((id as usize * 7) % step).step_by(step).collect();
        let spans: Vec<(u32, f64, f64)> = cand.iter().map(|c| (c.0.id, c.1, c.2)).collect();
        let means = self.sample_means(id, metrics, &spans)?;
        for &m in metrics {
            let mut have: Vec<&&(ActionRef, f64, f64)> = cand.iter().filter(|c| means.get(&(c.0.id, m)).is_some_and(|v| *v != 0.0)).collect();
            if have.len() < per_metric {
                have.extend(cand.iter().filter(|c| means.get(&(c.0.id, m)).is_some_and(|v| *v == 0.0)));
            }
            let n = have.len();
            for k in 0..per_metric.min(n) {
                let c = have[k * n / per_metric.min(n)];
                out.push((m, c.0, c.1, c.2));
            }
        }
        Ok(out)
    }

    /// The ranges of `ranges` whose value of `(metric, sub)` is pending (neither stored nor computable locally).
    pub fn exact_missing_ranges(&self, id: TraceId, metric: u32, sub: u32, ranges: &[(f64, f64)]) -> Result<Vec<(f64, f64)>> {
        let valid: Vec<(f64, f64)> = ranges.iter().copied().filter(|&(a, b)| b > a).collect();
        let local = if sub == 0 { self.local_exact_metrics(id)? } else { HashSet::new() };
        let vals = self.exact_range_values(id, metric, sub, &valid, &local)?;
        Ok(valid.into_iter().zip(vals).filter(|(_, v)| v.is_none()).map(|(r, _)| r).collect())
    }

    /// [`Self::exact_range_value`] of many ranges at once (one store read per call, not per range), in `ranges` order.
    /// `local`: [`Self::local_exact_metrics`] of the trace (read once by the caller).
    pub fn exact_range_values(&self, id: TraceId, metric: u32, sub: u32, ranges: &[(f64, f64)], local: &HashSet<u32>) -> Result<Vec<Option<Option<f64>>>> {
        let mut out: Vec<Option<Option<f64>>> = vec![None; ranges.len()];
        if ranges.is_empty() {
            return Ok(out);
        }
        let lo = ranges.iter().map(|r| r.0).fold(f64::INFINITY, f64::min);
        let hi = ranges.iter().map(|r| r.1).fold(f64::NEG_INFINITY, f64::max);
        // by start, then end (the store's order)
        let stored = self.metric_range_values(id, metric, sub, lo - 0.5, hi + 0.5)?;
        for (i, &(a, b)) in ranges.iter().enumerate() {
            let j = stored.partition_point(|r| r.0 < a - 0.5);
            for r in &stored[j..] {
                if r.0 > a + 0.5 {
                    break;
                }
                if (r.1 - b).abs() <= 0.5 {
                    out[i] = Some(r.2);
                    break;
                }
            }
        }
        if sub == 0 && local.contains(&metric) {
            let miss: Vec<(u32, f64, f64)> = out.iter().enumerate().filter(|(_, v)| v.is_none()).map(|(i, _)| (i as u32, ranges[i].0, ranges[i].1)).collect();
            if !miss.is_empty() {
                let means = self.sample_means(id, &[metric], &miss)?;
                for (i, _, _) in miss {
                    if let Some(m) = means.get(&(i, metric)) {
                        out[i as usize] = Some(Some(*m));
                    }
                }
            }
        }
        Ok(out)
    }
}
