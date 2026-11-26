//! GPU idle gaps and GPU activity outside the captured app (docs/GPU_IDLE_AND_ATOMICS.md).
//!
//! GPU Trace records GPU-side data only: the target's queue ranges (submits, actions) and GPU-wide PM counters.
//! From them:
//!
//! - **Idle gaps**: time where none of the target's work runs. Between submits (the union of the target's submit
//!   ranges, all queues) and inside submits (submit time not covered by any action: barriers, front-end work).
//!   A gap longer than [`OUTLIER_FACTOR`] × the median inter-submit gap is an outlier. GPU Trace has no CPU-side
//!   data, so a long gap shows *where* the CPU did not feed the GPU, not *why*.
//! - **Outside-app activity**: PM samples (≈ 6 µs) at most [`OUTSIDE_MAX_COVER`] covered by the target's actions
//!   in which a GPU-wide engine counter ([`ENGINES`]) is ≥ [`ENGINE_ACTIVE_PCT`] % of its peak. Consecutive such
//!   samples form a burst. A burst inside a submit or within [`BOUNDARY_NS`] of a submit edge is the app's own
//!   front-end / synchronisation work ("boundary"); the others are "elsewhere". Elsewhere bursts that repeat at a
//!   steady period between 2 and 50 ms (a compositor or another process at the display refresh) are "periodic".
//! - **Preemption evidence**: samples at least [`INSIDE_MIN_COVER`] covered by the target's draws / dispatches in
//!   which every engine counter is below [`ENGINE_ACTIVE_PCT`] (nothing in flight while the app's work should run).

use serde::{Deserialize, Serialize};

/// An engine counter of the Top-Level Triage set, by catalog name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineDef {
    pub name: &'static str,
    /// Short label (tooltips, MCP).
    pub short: &'static str,
}

/// GPU-wide engine counters (sub-metric 0 = % of cycles active). Bit `i` of [`ActivityBurst::engines`] is `ENGINES[i]`.
pub const ENGINES: [EngineDef; 6] = [
    EngineDef { name: "3D Engine Activity", short: "3D front end" },
    EngineDef { name: "Sync Compute in Flight", short: "sync compute" },
    EngineDef { name: "Async Compute in Flight", short: "async compute" },
    EngineDef { name: "Sync Copy Engine Active", short: "sync copy engine" },
    EngineDef { name: "Async Copy Engine 0 Active", short: "async copy engine" },
    EngineDef { name: "2D Engine Activity", short: "2D engine" },
];

/// An engine counter at or above this % of its peak in a sample = the engine is active in it.
pub const ENGINE_ACTIVE_PCT: f64 = 1.0;
/// A sample at most this share covered by the target's actions is "outside the app's actions".
pub const OUTSIDE_MAX_COVER: f64 = 0.05;
/// A sample at least this share covered by the target's draws / dispatches is "inside" (preemption check).
pub const INSIDE_MIN_COVER: f64 = 0.95;
/// A burst within this distance of a submit edge belongs to the app's own submit boundary (front end, semaphores).
/// Trace 4: the app's pre-submit front-end / copy-engine blips start up to ≈ 50 µs before its submit.
pub const BOUNDARY_NS: f64 = 100_000.0;
/// An idle gap longer than this × the median inter-submit gap is an outlier.
pub const OUTLIER_FACTOR: f64 = 3.0;
/// Idle pieces inside a submit shorter than this are timestamp rounding between back-to-back actions, not gaps.
pub const MIN_INSIDE_GAP_NS: f64 = 100.0;
/// Periodicity: the elsewhere bursts' period must be in this range (20–500 Hz: display refresh rates).
pub const PERIOD_MIN_NS: f64 = 2.0e6;
pub const PERIOD_MAX_NS: f64 = 50.0e6;
/// Periodicity: at least this many elsewhere bursts, and this share of their intervals within ±10% of a multiple
/// (1–4×) of the median interval.
pub const PERIOD_MIN_BURSTS: usize = 4;
pub const PERIOD_MIN_SHARE: f64 = 0.6;
const PERIOD_TOL: f64 = 0.1;

/// Where an outside-app burst sits relative to the target's submits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BurstPlace {
    /// Inside one of the target's submits, between its actions (barriers, front end).
    InSubmit,
    /// Within [`BOUNDARY_NS`] of a submit start or end (the app's own submit / semaphore processing).
    Boundary,
    /// Away from every submit: another process (compositor, other app) or unattributed work.
    Elsewhere,
}

impl BurstPlace {
    pub fn code(self) -> u8 {
        match self {
            BurstPlace::InSubmit => 0,
            BurstPlace::Boundary => 1,
            BurstPlace::Elsewhere => 2,
        }
    }
}

/// Kind of an idle gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GapKind {
    /// Between two of the target's submits (no submit of any queue in flight).
    BetweenSubmits,
    /// Inside a submit, not covered by any action.
    InsideSubmit,
    /// Between actions, for traces without submit ranges.
    BetweenActions,
}

impl GapKind {
    pub fn code(self) -> u8 {
        match self {
            GapKind::BetweenSubmits => 0,
            GapKind::InsideSubmit => 1,
            GapKind::BetweenActions => 2,
        }
    }
}

/// A run of outside-app active samples.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityBurst {
    pub start_ns: f64,
    pub end_ns: f64,
    pub samples: u32,
    pub place: BurstPlace,
    pub periodic: bool,
    /// Distance to the nearest submit edge (0 inside a submit); `None` = the trace has no submits or actions.
    pub edge_dist_ns: Option<f64>,
    /// Engines active in it: bit i = [`ENGINES`]\[i\].
    pub engines: u32,
    /// Highest engine counter in it, % of peak.
    pub peak_pct: f64,
}

/// An interval with none of the target's work.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdleGap {
    pub start_ns: f64,
    pub end_ns: f64,
    pub kind: GapKind,
    pub outlier: bool,
    /// Between submits: the queue-range id of the submit before / after it. Inside a submit / between actions: the
    /// action id before / after it (`None` at a submit edge).
    pub prev: Option<u32>,
    pub next: Option<u32>,
    /// Outside-app activity (bursts) inside it, ns.
    pub active_ns: f64,
}

impl IdleGap {
    pub fn dur(&self) -> f64 {
        self.end_ns - self.start_ns
    }
}

/// Samples inside the target's draws / dispatches with every engine idle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreemptSpan {
    pub start_ns: f64,
    pub end_ns: f64,
    pub samples: u32,
    /// The draw / dispatch covering it.
    pub action: u32,
}

/// Whole-trace figures of [`gpu_activity`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityStats {
    /// Engines of [`ENGINES`] present in the catalog (short names), in bit order of `ActivityBurst::engines`.
    pub engines: Vec<String>,
    /// Bit mask of the present engines.
    pub engine_mask: u32,
    /// Share of the grid samples with every present engine series stored, %.
    pub engine_stored_pct: f64,
    pub grid_samples: u32,
    /// Stored samples outside the target's actions (≤ [`OUTSIDE_MAX_COVER`] covered), and the active ones.
    pub samples_outside: u32,
    pub samples_outside_active: u32,
    /// Stored samples inside the target's draws / dispatches (≥ [`INSIDE_MIN_COVER`]), and those with every engine idle.
    pub samples_inside: u32,
    pub samples_inside_idle: u32,
    pub bursts: u32,
    pub bursts_in_submit: u32,
    pub bursts_boundary: u32,
    pub bursts_elsewhere: u32,
    pub bursts_periodic: u32,
    pub longest_burst_ns: f64,
    /// Longest burst that is not the app's own (elsewhere), ns.
    pub longest_elsewhere_ns: f64,
    /// Period of the periodic elsewhere bursts, ns.
    pub period_ns: Option<f64>,
    pub has_submits: bool,
    /// Median / p90 of the gaps between submits (between actions without submits), ns; the outlier threshold.
    pub median_gap_ns: Option<f64>,
    pub p90_gap_ns: Option<f64>,
    pub outlier_threshold_ns: Option<f64>,
    /// Time from the first to the last submit (action), ns.
    pub busy_span_ns: f64,
}

/// GPU idle gaps, outside-app bursts and preemption evidence of a trace (`get_gpu_activity`, MCP `gpu_idle`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuActivity {
    pub stats: ActivityStats,
    pub bursts: Vec<ActivityBurst>,
    /// Sorted by start.
    pub gaps: Vec<IdleGap>,
    pub preempt: Vec<PreemptSpan>,
    pub notes: Vec<String>,
}

/// One of the target's actions. `shader_work`: a draw, dispatch or ray-tracing call (the preemption check).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ActionSpan {
    pub id: u32,
    pub start: f64,
    pub end: f64,
    pub shader_work: bool,
}

/// One of the target's submits (queue-range id).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SubmitSpan {
    pub id: u32,
    pub start: f64,
    pub end: f64,
}

/// Inputs of [`gpu_activity`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActivityInput {
    pub actions: Vec<ActionSpan>,
    pub submits: Vec<SubmitSpan>,
    /// The PM sample grid.
    pub samples: Vec<(f64, f64)>,
    /// Per [`ENGINES`] entry: `None` = not in the catalog; else one value per grid sample (% of peak, NaN = not stored).
    pub engines: Vec<Option<Vec<f64>>>,
}

/// Is this API call shader work (draw / dispatch / trace rays), by its base name?
pub fn is_shader_work(base_name: &str) -> bool {
    let n = base_name.to_ascii_lowercase();
    n.contains("draw") || n.contains("dispatch") || n.contains("traceray") || n.contains("executeindirect")
}

/// A merged interval with the ids of its first-starting and last-ending members.
#[derive(Debug, Clone, Copy)]
struct Merged {
    start: f64,
    end: f64,
    first: u32,
    last: u32,
}

/// Union of intervals (any order), sorted.
fn union(mut v: Vec<(f64, f64, u32)>) -> Vec<Merged> {
    v.retain(|x| x.0.is_finite() && x.1.is_finite() && x.1 >= x.0);
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<Merged> = Vec::with_capacity(v.len());
    for (s, e, id) in v {
        match out.last_mut() {
            Some(m) if s <= m.end => {
                if e >= m.end {
                    m.end = e;
                    m.last = id;
                }
            }
            _ => out.push(Merged { start: s, end: e, first: id, last: id }),
        }
    }
    out
}

/// Overlap of each sample with a sorted union (both sorted by start).
fn coverage(samples: &[(f64, f64)], u: &[Merged]) -> Vec<f64> {
    let mut out = vec![0.0; samples.len()];
    let mut j = 0;
    for (k, &(s, e)) in samples.iter().enumerate() {
        while j < u.len() && u[j].end <= s {
            j += 1;
        }
        let mut i = j;
        let mut ov = 0.0;
        while i < u.len() && u[i].start < e {
            ov += u[i].end.min(e) - u[i].start.max(s);
            i += 1;
        }
        out[k] = ov.max(0.0);
    }
    out
}

/// Sorted values' quantile (linear interpolation).
pub fn quantile(sorted: &[f64], q: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let p = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let (i, f) = (p.floor() as usize, p - p.floor());
    let a = sorted[i];
    let b = sorted[(i + 1).min(sorted.len() - 1)];
    Some(a + (b - a) * f)
}

/// Distance from [a, b] to the nearest of the sorted edges (0 when an edge falls inside).
fn edge_distance(edges: &[f64], a: f64, b: f64) -> Option<f64> {
    if edges.is_empty() {
        return None;
    }
    let i = edges.partition_point(|&x| x < a);
    if i < edges.len() && edges[i] <= b {
        return Some(0.0);
    }
    let mut d = f64::INFINITY;
    if i < edges.len() {
        d = d.min(edges[i] - b);
    }
    if i > 0 {
        d = d.min(a - edges[i - 1]);
    }
    Some(d.max(0.0))
}

/// Is `t` inside one of the sorted, disjoint intervals?
fn inside(u: &[Merged], t: f64) -> bool {
    let i = u.partition_point(|m| m.end <= t);
    i < u.len() && u[i].start <= t
}

/// The period of a set of burst starts, when they repeat: the median interval M (in [`PERIOD_MIN_NS`],
/// [`PERIOD_MAX_NS`]) with at least [`PERIOD_MIN_SHARE`] of the intervals within ±10% of 1–4 × M.
pub fn detect_period(starts: &[f64]) -> Option<f64> {
    if starts.len() < PERIOD_MIN_BURSTS {
        return None;
    }
    let mut iv: Vec<f64> = starts.windows(2).map(|w| w[1] - w[0]).filter(|d| *d > 0.0).collect();
    if iv.len() + 1 < PERIOD_MIN_BURSTS {
        return None;
    }
    iv.sort_by(f64::total_cmp);
    // the base period: the smallest interval cluster that explains the others as multiples
    let med = quantile(&iv, 0.5)?;
    let mut best: Option<(f64, f64)> = None;
    for cand in [med, med / 2.0, med / 3.0, iv[0]] {
        if !(PERIOD_MIN_NS..=PERIOD_MAX_NS).contains(&cand) {
            continue;
        }
        let fit = iv
            .iter()
            .filter(|&&d| {
                let m = (d / cand).round();
                (1.0..=4.0).contains(&m) && (d - m * cand).abs() <= PERIOD_TOL * cand
            })
            .count() as f64
            / iv.len() as f64;
        if fit >= PERIOD_MIN_SHARE && best.is_none_or(|b| fit > b.1 + 1e-9) {
            best = Some((cand, fit));
        }
    }
    best.map(|b| b.0)
}

/// Idle gaps, outside-app bursts and preemption evidence (see the module docs).
pub fn gpu_activity(inp: &ActivityInput) -> GpuActivity {
    let mut st = ActivityStats { grid_samples: inp.samples.len() as u32, has_submits: !inp.submits.is_empty(), ..Default::default() };
    let present: Vec<(usize, &Vec<f64>)> = inp.engines.iter().enumerate().filter_map(|(i, e)| e.as_ref().map(|v| (i, v))).collect();
    for &(i, _) in &present {
        st.engines.push(ENGINES.get(i).map_or_else(|| format!("engine {i}"), |e| e.short.to_string()));
        st.engine_mask |= 1 << i;
    }
    let all = union(inp.actions.iter().map(|a| (a.start, a.end, a.id)).collect());
    let work = union(inp.actions.iter().filter(|a| a.shader_work).map(|a| (a.start, a.end, a.id)).collect());
    let subs = union(inp.submits.iter().map(|s| (s.start, s.end, s.id)).collect());
    let mut notes = Vec::new();

    // ---------------------------------------------------------------- idle gaps
    let mut gaps: Vec<IdleGap> = Vec::new();
    let between_kind = if subs.is_empty() { GapKind::BetweenActions } else { GapKind::BetweenSubmits };
    let outer = if subs.is_empty() { &all } else { &subs };
    for w in outer.windows(2) {
        if w[1].start > w[0].end {
            gaps.push(IdleGap { start_ns: w[0].end, end_ns: w[1].start, kind: between_kind, outlier: false, prev: Some(w[0].last), next: Some(w[1].first), active_ns: 0.0 });
        }
    }
    st.busy_span_ns = match (outer.first(), outer.last()) {
        (Some(a), Some(b)) => b.end - a.start,
        _ => 0.0,
    };
    if !subs.is_empty() {
        // submit time not covered by actions: pieces of each submit minus the action union
        let mut j = 0;
        for s in &subs {
            while j < all.len() && all[j].end <= s.start {
                j += 1;
            }
            let mut t = s.start;
            let mut prev: Option<u32> = None;
            let mut i = j;
            while i < all.len() && all[i].start < s.end {
                let a = &all[i];
                if a.start > t && a.start - t >= MIN_INSIDE_GAP_NS {
                    gaps.push(IdleGap { start_ns: t, end_ns: a.start, kind: GapKind::InsideSubmit, outlier: false, prev, next: Some(a.first), active_ns: 0.0 });
                }
                t = t.max(a.end);
                prev = Some(a.last);
                i += 1;
            }
            if s.end > t && s.end - t >= MIN_INSIDE_GAP_NS {
                gaps.push(IdleGap { start_ns: t, end_ns: s.end, kind: GapKind::InsideSubmit, outlier: false, prev, next: None, active_ns: 0.0 });
            }
        }
        gaps.sort_by(|a, b| a.start_ns.total_cmp(&b.start_ns));
    }
    let mut between: Vec<f64> = gaps.iter().filter(|g| g.kind == between_kind).map(IdleGap::dur).collect();
    between.sort_by(f64::total_cmp);
    st.median_gap_ns = quantile(&between, 0.5);
    st.p90_gap_ns = quantile(&between, 0.9);
    if between.len() >= 3 {
        let thr = st.median_gap_ns.unwrap_or(0.0) * OUTLIER_FACTOR;
        if thr > 0.0 {
            st.outlier_threshold_ns = Some(thr);
            for g in gaps.iter_mut() {
                g.outlier = g.dur() > thr;
            }
        }
    }

    // ---------------------------------------------------------------- outside-app bursts, preemption
    let n = inp.samples.len();
    let cov_all = coverage(&inp.samples, &all);
    let cov_work = coverage(&inp.samples, &work);
    let mut edges: Vec<f64> = if subs.is_empty() { all.iter().flat_map(|m| [m.start, m.end]).collect() } else { subs.iter().flat_map(|m| [m.start, m.end]).collect() };
    edges.sort_by(f64::total_cmp);
    let mut bursts: Vec<ActivityBurst> = Vec::new();
    let mut preempt: Vec<PreemptSpan> = Vec::new();
    let mut stored = 0u32;
    let mut cur: Option<ActivityBurst> = None;
    let mut cur_pre: Option<PreemptSpan> = None;
    let close = |b: &mut Option<ActivityBurst>, out: &mut Vec<ActivityBurst>| {
        if let Some(b) = b.take() {
            out.push(b);
        }
    };
    for k in 0..n {
        let (s, e) = inp.samples[k];
        let dur = e - s;
        // every present engine stored in this sample?
        let mut ok = !present.is_empty();
        let mut peak = f64::NEG_INFINITY;
        let mut mask = 0u32;
        for &(i, v) in &present {
            let x = v.get(k).copied().unwrap_or(f64::NAN);
            if !x.is_finite() {
                ok = false;
                continue;
            }
            peak = peak.max(x);
            if x >= ENGINE_ACTIVE_PCT {
                mask |= 1 << i;
            }
        }
        if !ok || dur <= 0.0 {
            close(&mut cur, &mut bursts);
            if let Some(p) = cur_pre.take() {
                preempt.push(p);
            }
            continue;
        }
        stored += 1;
        let outside = cov_all[k] <= OUTSIDE_MAX_COVER * dur;
        let active = mask != 0;
        if outside {
            st.samples_outside += 1;
        }
        if outside && active {
            st.samples_outside_active += 1;
            match cur.as_mut() {
                Some(b) => {
                    b.end_ns = e;
                    b.samples += 1;
                    b.engines |= mask;
                    b.peak_pct = b.peak_pct.max(peak);
                }
                None => {
                    cur = Some(ActivityBurst { start_ns: s, end_ns: e, samples: 1, place: BurstPlace::Elsewhere, periodic: false, edge_dist_ns: None, engines: mask, peak_pct: peak })
                }
            }
        } else {
            close(&mut cur, &mut bursts);
        }
        let in_work = cov_work[k] >= INSIDE_MIN_COVER * dur;
        if in_work {
            st.samples_inside += 1;
        }
        if in_work && !active {
            st.samples_inside_idle += 1;
            let mid = (s + e) / 2.0;
            let wi = work.partition_point(|m| m.end <= mid);
            let action = inp
                .actions
                .iter()
                .filter(|a| a.shader_work && a.start <= mid && a.end > mid)
                .map(|a| a.id)
                .next()
                .or_else(|| work.get(wi).map(|m| m.first))
                .unwrap_or(0);
            match cur_pre.as_mut() {
                Some(p) if p.action == action => {
                    p.end_ns = e;
                    p.samples += 1;
                }
                _ => {
                    if let Some(p) = cur_pre.take() {
                        preempt.push(p);
                    }
                    cur_pre = Some(PreemptSpan { start_ns: s, end_ns: e, samples: 1, action });
                }
            }
        } else if let Some(p) = cur_pre.take() {
            preempt.push(p);
        }
    }
    close(&mut cur, &mut bursts);
    if let Some(p) = cur_pre.take() {
        preempt.push(p);
    }
    st.engine_stored_pct = if n > 0 { f64::from(stored) / n as f64 * 100.0 } else { 0.0 };

    // place, then periodicity of the elsewhere bursts
    for b in bursts.iter_mut() {
        b.edge_dist_ns = edge_distance(&edges, b.start_ns, b.end_ns);
        let mid = (b.start_ns + b.end_ns) / 2.0;
        b.place = if !subs.is_empty() && inside(&subs, mid) {
            BurstPlace::InSubmit
        } else if b.edge_dist_ns.is_some_and(|d| d <= BOUNDARY_NS) {
            BurstPlace::Boundary
        } else {
            BurstPlace::Elsewhere
        };
    }
    let starts: Vec<f64> = bursts.iter().filter(|b| b.place == BurstPlace::Elsewhere).map(|b| b.start_ns).collect();
    st.period_ns = detect_period(&starts);
    if let Some(p) = st.period_ns {
        // a burst is periodic when it lands on the period grid of its predecessor or successor
        let idx: Vec<usize> = (0..bursts.len()).filter(|&i| bursts[i].place == BurstPlace::Elsewhere).collect();
        let on = |d: f64| {
            let m = (d / p).round();
            (1.0..=4.0).contains(&m) && (d - m * p).abs() <= PERIOD_TOL * p
        };
        for (w, &i) in idx.iter().enumerate() {
            let prev = w.checked_sub(1).map(|x| bursts[i].start_ns - bursts[idx[x]].start_ns);
            let next = idx.get(w + 1).map(|&x| bursts[x].start_ns - bursts[i].start_ns);
            bursts[i].periodic = prev.is_some_and(on) || next.is_some_and(on);
        }
    }
    for b in &bursts {
        let d = b.end_ns - b.start_ns;
        st.bursts += 1;
        st.longest_burst_ns = st.longest_burst_ns.max(d);
        match b.place {
            BurstPlace::InSubmit => st.bursts_in_submit += 1,
            BurstPlace::Boundary => st.bursts_boundary += 1,
            BurstPlace::Elsewhere => {
                st.bursts_elsewhere += 1;
                st.longest_elsewhere_ns = st.longest_elsewhere_ns.max(d);
            }
        }
        if b.periodic {
            st.bursts_periodic += 1;
        }
    }

    // outside-app activity inside each gap
    let mut j = 0;
    for g in gaps.iter_mut() {
        while j < bursts.len() && bursts[j].end_ns <= g.start_ns {
            j += 1;
        }
        let mut i = j;
        while i < bursts.len() && bursts[i].start_ns < g.end_ns {
            g.active_ns += bursts[i].end_ns.min(g.end_ns) - bursts[i].start_ns.max(g.start_ns);
            i += 1;
        }
    }

    if present.is_empty() {
        notes.push("No GPU engine counter in this capture's metric set: outside-app activity cannot be measured.".into());
    } else if st.engine_stored_pct < 99.5 {
        notes.push(format!(
            "Engine counters stored for {:.0}% of the samples: outside-app activity and preemption are measured there only (the rest is still loading).",
            st.engine_stored_pct
        ));
    }
    notes.push(CPU_NOTE.into());
    GpuActivity { stats: st, bursts, gaps, preempt, notes }
}

/// What GPU Trace cannot show about idle gaps.
pub const CPU_NOTE: &str = "GPU Trace records no CPU-side data: idle gaps show where the CPU did not feed the GPU in time (CPU-side stalls show here), but not why.";

/// GPU idle over a time range (the selection statistics, MCP `gpu_idle`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdleSummary {
    pub t0_ns: f64,
    pub t1_ns: f64,
    /// Idle time between submits (between actions for traces without submits) in the range, ns, and the gaps
    /// overlapping it.
    pub between_ns: f64,
    pub between_count: u32,
    /// Idle time inside submits (no action running), ns, and its pieces.
    pub inside_ns: f64,
    pub inside_count: u32,
    /// The longest gap overlapping the range (whole gap).
    pub longest: Option<IdleGap>,
    /// Outlier gaps overlapping the range (whole gaps), longest first.
    pub outliers: Vec<IdleGap>,
    pub outlier_count: u32,
    /// Trace-wide median gap between submits and the outlier threshold.
    pub median_gap_ns: Option<f64>,
    pub outlier_threshold_ns: Option<f64>,
    /// Outside-app bursts overlapping the range, by place.
    pub bursts: u32,
    pub bursts_in_submit: u32,
    pub bursts_boundary: u32,
    pub bursts_elsewhere: u32,
    pub bursts_periodic: u32,
    /// Burst time in the range, ns.
    pub burst_ns: f64,
    pub longest_burst_ns: f64,
    /// Preemption evidence: idle samples inside draws / dispatches in the range.
    pub preempt_samples: u32,
}

/// [`IdleSummary`] of `[t0, t1)`: gap and burst time clipped to the range, counts of those overlapping it.
pub fn idle_summary(a: &GpuActivity, t0: f64, t1: f64, max_outliers: usize) -> IdleSummary {
    let mut s = IdleSummary { t0_ns: t0, t1_ns: t1, median_gap_ns: a.stats.median_gap_ns, outlier_threshold_ns: a.stats.outlier_threshold_ns, ..Default::default() };
    let clip = |x0: f64, x1: f64| (x1.min(t1) - x0.max(t0)).max(0.0);
    let mut outliers: Vec<&IdleGap> = Vec::new();
    let i0 = a.gaps.partition_point(|g| g.end_ns <= t0);
    for g in a.gaps[i0..].iter().take_while(|g| g.start_ns < t1) {
        let d = clip(g.start_ns, g.end_ns);
        if d <= 0.0 {
            continue;
        }
        if g.kind == GapKind::InsideSubmit {
            s.inside_ns += d;
            s.inside_count += 1;
        } else {
            s.between_ns += d;
            s.between_count += 1;
        }
        if s.longest.as_ref().is_none_or(|l| g.dur() > l.dur()) {
            s.longest = Some(g.clone());
        }
        if g.outlier {
            outliers.push(g);
        }
    }
    outliers.sort_by(|a, b| b.dur().total_cmp(&a.dur()));
    s.outlier_count = outliers.len() as u32;
    s.outliers = outliers.into_iter().take(max_outliers).cloned().collect();
    let b0 = a.bursts.partition_point(|b| b.end_ns <= t0);
    for b in a.bursts[b0..].iter().take_while(|b| b.start_ns < t1) {
        let d = clip(b.start_ns, b.end_ns);
        if d <= 0.0 {
            continue;
        }
        s.bursts += 1;
        s.burst_ns += d;
        s.longest_burst_ns = s.longest_burst_ns.max(b.end_ns - b.start_ns);
        match b.place {
            BurstPlace::InSubmit => s.bursts_in_submit += 1,
            BurstPlace::Boundary => s.bursts_boundary += 1,
            BurstPlace::Elsewhere => s.bursts_elsewhere += 1,
        }
        if b.periodic {
            s.bursts_periodic += 1;
        }
    }
    s.preempt_samples = a.preempt.iter().filter(|p| p.end_ns > t0 && p.start_ns < t1).map(|p| p.samples).sum();
    s
}

/// Short names of the engines of a burst's mask.
pub fn engine_names(mask: u32) -> Vec<&'static str> {
    ENGINES.iter().enumerate().filter(|(i, _)| mask & (1 << i) != 0).map(|(_, e)| e.short).collect()
}

/// `get_gpu_activity` wire format: the gaps, bursts and preemption spans as columns (compact JSON for the timeline).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuActivityCols {
    pub stats: ActivityStats,
    pub notes: Vec<String>,
    pub gap_start: Vec<f64>,
    pub gap_end: Vec<f64>,
    /// [`GapKind::code`].
    pub gap_kind: Vec<u8>,
    pub gap_outlier: Vec<u8>,
    /// -1 = none.
    pub gap_prev: Vec<i64>,
    pub gap_next: Vec<i64>,
    pub gap_active_ns: Vec<f64>,
    pub burst_start: Vec<f64>,
    pub burst_end: Vec<f64>,
    /// [`BurstPlace::code`].
    pub burst_place: Vec<u8>,
    pub burst_periodic: Vec<u8>,
    pub burst_engines: Vec<u32>,
    pub burst_peak: Vec<f64>,
    /// -1 = unknown.
    pub burst_edge_ns: Vec<f64>,
    pub preempt_start: Vec<f64>,
    pub preempt_end: Vec<f64>,
    pub preempt_action: Vec<u32>,
}

impl From<&GpuActivity> for GpuActivityCols {
    fn from(a: &GpuActivity) -> Self {
        let opt = |x: Option<u32>| x.map_or(-1, i64::from);
        GpuActivityCols {
            stats: a.stats.clone(),
            notes: a.notes.clone(),
            gap_start: a.gaps.iter().map(|g| g.start_ns).collect(),
            gap_end: a.gaps.iter().map(|g| g.end_ns).collect(),
            gap_kind: a.gaps.iter().map(|g| g.kind.code()).collect(),
            gap_outlier: a.gaps.iter().map(|g| u8::from(g.outlier)).collect(),
            gap_prev: a.gaps.iter().map(|g| opt(g.prev)).collect(),
            gap_next: a.gaps.iter().map(|g| opt(g.next)).collect(),
            gap_active_ns: a.gaps.iter().map(|g| g.active_ns).collect(),
            burst_start: a.bursts.iter().map(|b| b.start_ns).collect(),
            burst_end: a.bursts.iter().map(|b| b.end_ns).collect(),
            burst_place: a.bursts.iter().map(|b| b.place.code()).collect(),
            burst_periodic: a.bursts.iter().map(|b| u8::from(b.periodic)).collect(),
            burst_engines: a.bursts.iter().map(|b| b.engines).collect(),
            burst_peak: a.bursts.iter().map(|b| b.peak_pct).collect(),
            burst_edge_ns: a.bursts.iter().map(|b| b.edge_dist_ns.unwrap_or(-1.0)).collect(),
            preempt_start: a.preempt.iter().map(|p| p.start_ns).collect(),
            preempt_end: a.preempt.iter().map(|p| p.end_ns).collect(),
            preempt_action: a.preempt.iter().map(|p| p.action).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const US: f64 = 1000.0;

    /// A 6 µs grid over [0, n·6 µs) with engine 0 (3D) at `f(k)` and the other present engines at 0.
    fn grid(n: usize, f: impl Fn(usize) -> f64) -> (Vec<(f64, f64)>, Vec<Option<Vec<f64>>>) {
        let samples: Vec<(f64, f64)> = (0..n).map(|k| (k as f64 * 6.0 * US, (k + 1) as f64 * 6.0 * US)).collect();
        let e0: Vec<f64> = (0..n).map(&f).collect();
        let zero = vec![0.0; n];
        (samples, vec![Some(e0), Some(zero.clone()), Some(zero), None, None, None])
    }

    fn act(id: u32, a: f64, b: f64) -> ActionSpan {
        ActionSpan { id, start: a * US, end: b * US, shader_work: true }
    }

    fn sub(id: u32, a: f64, b: f64) -> SubmitSpan {
        SubmitSpan { id, start: a * US, end: b * US }
    }

    #[test]
    fn gaps_between_and_inside_submits_with_outliers() {
        // three submits, each with two actions; gaps 100, 400 µs; inside gaps 10 µs between the actions
        let submits = vec![sub(100, 0.0, 50.0), sub(101, 150.0, 200.0), sub(102, 600.0, 650.0), sub(103, 750.0, 800.0)];
        let actions = vec![
            act(0, 0.0, 20.0),
            act(1, 30.0, 50.0),
            act(2, 150.0, 170.0),
            act(3, 180.0, 200.0),
            act(4, 600.0, 650.0),
            act(5, 755.0, 800.0),
        ];
        let a = gpu_activity(&ActivityInput { actions, submits, samples: vec![], engines: vec![] });
        let between: Vec<(f64, bool)> = a.gaps.iter().filter(|g| g.kind == GapKind::BetweenSubmits).map(|g| (g.dur() / US, g.outlier)).collect();
        assert_eq!(between, vec![(100.0, false), (400.0, true), (100.0, false)], "median 100 µs: 400 > 3 × 100 is an outlier");
        assert_eq!(a.stats.median_gap_ns, Some(100.0 * US));
        assert_eq!(a.stats.outlier_threshold_ns, Some(300.0 * US));
        let g = a.gaps.iter().find(|g| g.outlier).unwrap();
        assert_eq!((g.prev, g.next), (Some(101), Some(102)), "named by the submits around it");
        let inside: Vec<f64> = a.gaps.iter().filter(|g| g.kind == GapKind::InsideSubmit).map(|g| g.dur() / US).collect();
        assert_eq!(inside, vec![10.0, 10.0, 5.0], "between actions of a submit, and the preamble before the first action");
        let s = idle_summary(&a, 0.0, 800.0 * US, 10);
        assert_eq!((s.between_count, s.inside_count, s.outlier_count), (3, 3, 1));
        assert!((s.between_ns - 600.0 * US).abs() < 1e-6 && (s.inside_ns - 25.0 * US).abs() < 1e-6);
        assert_eq!(s.longest.as_ref().map(|g| g.dur() / US), Some(400.0));
        // a range cutting the outlier: clipped time, whole gap listed
        let s = idle_summary(&a, 300.0 * US, 600.0 * US, 10);
        assert!((s.between_ns - 300.0 * US).abs() < 1e-6, "{}", s.between_ns);
        assert_eq!((s.between_count, s.outlier_count), (1, 1));
        assert_eq!(s.outliers[0].dur(), 400.0 * US);
    }

    #[test]
    fn no_outliers_without_enough_gaps_and_actions_only_traces() {
        // no submits: gaps between actions; two gaps only → no threshold
        let a = gpu_activity(&ActivityInput { actions: vec![act(0, 0.0, 10.0), act(1, 20.0, 30.0), act(2, 1000.0, 1010.0)], ..Default::default() });
        assert!(a.gaps.iter().all(|g| g.kind == GapKind::BetweenActions && !g.outlier));
        assert_eq!(a.stats.outlier_threshold_ns, None);
    }

    /// Burst classification: at the target's submit boundary, inside a submit, and elsewhere; periodic or not.
    #[test]
    fn bursts_boundary_in_submit_elsewhere_and_periodic() {
        // 0.36 s at 6 µs; submits every 2 ms (1 ms each, one action covering 0.2–0.9 ms); a 60 Hz-like burst every
        // 16 ms at +1.5 ms (in the idle half, ≥ 100 µs from any submit edge)
        let n = 60_000;
        let mut submits = Vec::new();
        let mut actions = Vec::new();
        for i in 0..180u32 {
            let t = f64::from(i) * 2000.0;
            submits.push(sub(1000 + i, t, t + 1000.0));
            actions.push(act(i, t + 200.0, t + 900.0));
        }
        let (samples, engines) = grid(n, |k| {
            let t = k as f64 * 6.0; // µs
            let ph = t % 2000.0;
            let comp = t % 16_000.0;
            if (1500.0..1560.0).contains(&comp) {
                40.0 // the "compositor": 60 µs bursts every 16 ms
            } else if (1000.0..1012.0).contains(&ph) {
                30.0 // just after each submit ends: the app's boundary work
            } else if (100.0..106.0).contains(&ph) {
                20.0 // inside a submit, before its action
            } else {
                0.0
            }
        });
        let a = gpu_activity(&ActivityInput { actions, submits, samples, engines });
        let st = &a.stats;
        assert_eq!(st.bursts_boundary, 180, "{st:?}");
        assert_eq!(st.bursts_in_submit, 180);
        assert_eq!(st.bursts_elsewhere, 23, "one every 16 ms over 0.36 s");
        assert_eq!(st.bursts_periodic, 23);
        assert!((st.period_ns.unwrap() - 16.0e6).abs() < 0.2e6, "{:?}", st.period_ns);
        let comp = a.bursts.iter().find(|b| b.place == BurstPlace::Elsewhere).unwrap();
        assert!((comp.end_ns - comp.start_ns - 60.0 * US).abs() < 6.0 * US + 1.0 && comp.periodic && comp.engines == 1);
        assert!(comp.edge_dist_ns.unwrap() >= BOUNDARY_NS);
        assert!(a.bursts.iter().filter(|b| b.place != BurstPlace::Elsewhere).all(|b| !b.periodic), "the app's own bursts are never periodic");
        // the gaps hold the elsewhere and boundary activity
        assert!(a.gaps.iter().filter(|g| g.kind == GapKind::BetweenSubmits).any(|g| g.active_ns >= 54.0 * US));
        // irregular elsewhere bursts: not periodic
        let starts = [3.0e6, 9.5e6, 11.0e6, 25.0e6, 26.0e6, 40.0e6];
        assert_eq!(detect_period(&starts), None);
        let p = detect_period(&[1.0e6, 17.0e6, 33.1e6, 65.0e6, 81.2e6]).unwrap();
        assert!((p - 16.1e6).abs() < 0.2e6, "a missed frame (32 ms) still fits: {p}");
        assert_eq!(detect_period(&[0.0, 1.0e5, 2.0e5, 3.0e5]), None, "100 µs apart: not a display rate");
    }

    #[test]
    fn preemption_inside_draws_and_unstored_samples() {
        // one 600 µs dispatch over samples 0..100; engines idle in samples 40..45 (preempted), not stored in 70..80
        let (samples, mut engines) = grid(100, |k| if (40..45).contains(&k) { 0.0 } else { 60.0 });
        if let Some(v) = engines[1].as_mut() {
            for x in v[70..80].iter_mut() {
                *x = f64::NAN;
            }
        }
        let a = gpu_activity(&ActivityInput { actions: vec![act(7, 0.0, 600.0)], submits: vec![sub(1, 0.0, 600.0)], samples, engines });
        assert_eq!(a.stats.samples_inside, 90, "unstored samples are not counted");
        assert_eq!(a.stats.samples_inside_idle, 5);
        assert_eq!(a.preempt.len(), 1);
        assert_eq!((a.preempt[0].samples, a.preempt[0].action), (5, 7));
        assert!((a.preempt[0].start_ns - 240.0 * US).abs() < 1e-6);
        assert!((a.stats.engine_stored_pct - 90.0).abs() < 1e-9);
        assert!(a.notes.iter().any(|n| n.contains("90%")));
        assert_eq!(idle_summary(&a, 0.0, 600.0 * US, 5).preempt_samples, 5);
        // a busy dispatch: nothing idle
        let (samples, engines) = grid(100, |_| 50.0);
        let a = gpu_activity(&ActivityInput { actions: vec![act(7, 0.0, 600.0)], submits: vec![], samples, engines });
        assert_eq!((a.stats.samples_inside, a.stats.samples_inside_idle, a.preempt.len()), (100, 0, 0));
    }

    #[test]
    fn partly_covered_samples_are_neither_outside_nor_inside() {
        // action [3, 9) µs covers half of samples 0 and 1
        let (samples, engines) = grid(4, |_| 50.0);
        let a = gpu_activity(&ActivityInput { actions: vec![act(0, 3.0, 9.0)], submits: vec![], samples, engines });
        assert_eq!((a.stats.samples_outside, a.stats.samples_inside), (2, 0));
        assert_eq!(a.bursts.len(), 1, "samples 2–3 form one burst");
        assert_eq!(a.bursts[0].samples, 2);
        assert_eq!(a.bursts[0].place, BurstPlace::Boundary, "within 100 µs of the action edge (no submits)");
        assert_eq!(engine_names(a.bursts[0].engines), vec!["3D front end"]);
        let c = GpuActivityCols::from(&a);
        assert_eq!((c.burst_start.len(), c.burst_place[0], c.burst_edge_ns[0]), (1, 1, 3.0 * US));
    }

    #[test]
    fn shader_work_names() {
        assert!(is_shader_work("vkCmdDispatch") && is_shader_work("vkCmdDrawIndexedIndirect") && is_shader_work("vkCmdTraceRaysKHR"));
        assert!(!is_shader_work("vkCmdCopyBuffer") && !is_shader_work("vkCmdClearColorImage") && !is_shader_work("vkCmdBuildAccelerationStructuresKHR"));
    }
}
