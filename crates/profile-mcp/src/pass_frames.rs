//! `pass_frames`: one pass's value in every frame of a range (GPU time and Nsight's metric values), sortable, with
//! outlier flags, so the model can find the frames that spike (`pass_stats` gives only distributions + examples).
//!
//! Read through the store functions behind the app's `get_pass_frames` (durations: `Store::pass_frame_values`) and
//! `get_metric_pass_frames` (metric values: `Store::metric_pass_frames`, unscaled lane), so the numbers equal the
//! UI's. Metric values are Nsight's own per instance (docs/ALL_METRICS.md "Nsight-exact values"): missing ones are
//! fetched through the app when it runs (`crate::exact::ensure`) and otherwise reported as "pending", never estimated.

use std::collections::HashMap;

use duckdb::params;
use model::{MetricInfo, PassFrameValue};
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::db::{ToolError, ToolResult, rows};
use crate::fmt::{Dist, ns, us};
use crate::tools::{Ctx, metrics, resolve_metric, resolve_pass, resolve_trace};

/// Rows returned at most per call.
pub const MAX_ROWS: u32 = 500;
/// Metrics per call at most.
pub const MAX_METRICS: usize = 8;
/// A value above this multiple of the median is an outlier.
pub const OUTLIER_MEDIAN_FACTOR: f64 = 1.5;

#[derive(Debug, Deserialize, JsonSchema, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum FrameSort {
    /// Frame index, ascending (default).
    Frame,
    /// GPU time, longest first.
    Duration,
    /// The first metric's value, largest first (pending / no value last).
    Metric,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PassFramesArgs {
    /// Trace id (default: the trace selected in the app, else the latest import).
    #[serde(default)]
    pub trace: Option<i64>,
    /// Pass key from frame_summary / top_passes.
    #[serde(default)]
    pub pass_key: Option<u32>,
    /// Alternative to pass_key: exact pass label, or a unique substring of one.
    #[serde(default)]
    pub pass_label: Option<String>,
    /// First frame (inclusive, default 0).
    #[serde(default)]
    pub frame_start: Option<u32>,
    /// Last frame (inclusive, default last).
    #[serde(default)]
    pub frame_end: Option<u32>,
    /// Metric names / counter ids / keys "metric:sub" (as pass_stats), up to 8. Default: none (GPU time only).
    #[serde(default)]
    pub metrics: Option<Vec<String>>,
    /// Row order: "frame" (default), "duration" (longest first) or "metric" (first metric, largest first).
    #[serde(default)]
    pub sort: Option<FrameSort>,
    /// Only frames flagged as outliers (GPU time or a metric above p90 or above 1.5x the median).
    #[serde(default)]
    pub outliers_only: Option<bool>,
    /// Skip this many rows (after sorting / filtering).
    #[serde(default)]
    pub offset: Option<u32>,
    /// Rows to return (default 100, max 500).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// One frame of the pass: what `get_pass_frames` returns plus the span of its actions.
struct FrameRow {
    frame: u32,
    action_id: u32,
    actions: u32,
    t0: f64,
    t1: f64,
    dur: f64,
}

/// A metric value cell, as `get_metric_pass_frames` gives it.
#[derive(Clone, Copy)]
enum Cell {
    Value(f64),
    /// Nsight has no value (beyond the metric coverage, 0/0, or several actions of the pass in the frame).
    None,
    Pending,
}

impl Cell {
    fn of(v: &PassFrameValue) -> Cell {
        match (v.value, v.pending) {
            (_, true) => Cell::Pending,
            (Some(x), false) if x.is_finite() => Cell::Value(x),
            _ => Cell::None,
        }
    }
    fn json(self) -> Value {
        match self {
            Cell::Value(x) => json!(x),
            Cell::None => Value::Null,
            Cell::Pending => json!("pending"),
        }
    }
    fn sort_key(self) -> f64 {
        match self {
            Cell::Value(x) => x,
            _ => f64::NEG_INFINITY,
        }
    }
}

/// Outlier thresholds of a distribution: above p90, above 1.5x the median.
fn above(x: f64, d: &Dist) -> Vec<&'static str> {
    let mut v = Vec::new();
    if x > d.p90 {
        v.push(">p90");
    }
    if d.median > 0.0 && x > OUTLIER_MEDIAN_FACTOR * d.median {
        v.push(">1.5x_median");
    }
    v
}

pub fn pass_frames(ctx: &Ctx<'_>, a: PassFramesArgs) -> ToolResult<Value> {
    let c = ctx.conn;
    let m = resolve_trace(ctx, a.trace)?;
    let id = m.id;
    let (key, label, qrow) = resolve_pass(c, id, a.pass_key, a.pass_label.as_deref())?;
    let (f0, f1, last) = frame_bounds(c, id, a.frame_start, a.frame_end)?;
    let sort = a.sort.unwrap_or(FrameSort::Frame);

    let all_m = metrics(c, id)?;
    let names = a.metrics.clone().unwrap_or_default();
    if names.len() > MAX_METRICS {
        return Err(ToolError::bad_args(format!("{} metrics given, max {MAX_METRICS} per call", names.len())).hint("split the metrics over several calls"));
    }
    let wanted: Vec<&MetricInfo> = names.iter().map(|q| resolve_metric(&all_m, q)).collect::<ToolResult<_>>()?;
    if sort == FrameSort::Metric && wanted.is_empty() {
        return Err(ToolError::bad_args("sort=metric needs at least one metric").hint("pass metrics: [\"SM Throughput\"]"));
    }

    // durations: the store function behind get_pass_frames (exact action timings)
    let st = crate::allmetrics::store_of(ctx)?;
    let durs = st.pass_frame_values(id, key, None, Some((f0, f1))).map_err(crate::allmetrics::store_err)?;
    if durs.is_empty() {
        return Err(ToolError::new("no_instances", format!("pass {key} has no actions in frames {f0}..={f1}"))
            .hint("frame_summary / top_passes list the passes of a frame range"));
    }
    // span and action count of the pass per frame (to cite)
    let spans: HashMap<u32, (f64, f64, u32)> = rows(
        c,
        "SELECT frame, min(start_ns), max(end_ns), count(*) FROM actions
         WHERE trace_id = ?1 AND pass_key = ?2 AND frame BETWEEN ?3 AND ?4 GROUP BY frame",
        params![id, key, f0, f1],
        |r| Ok((r.get::<_, u32>(0)?, (r.get::<_, f64>(1)?, r.get::<_, f64>(2)?, r.get::<_, i64>(3)?.max(0) as u32))),
    )?
    .into_iter()
    .collect();
    let frames: Vec<FrameRow> = durs
        .iter()
        .map(|d| {
            let (t0, t1, n) = spans.get(&d.frame).copied().unwrap_or((0.0, 0.0, 1));
            FrameRow { frame: d.frame, action_id: d.action_id, actions: n, t0, t1, dur: d.duration_ns }
        })
        .collect();

    // metric values: the store function behind get_metric_pass_frames (unscaled lane = the metric's own unit)
    let lane = |mi: &MetricInfo| model::LaneSpec { metric_index: mi.key.metric_index, sub_index: mi.key.sub_index, scale: model::LaneScale::None };
    let read = |st: &store::Store| -> ToolResult<Vec<HashMap<u32, Cell>>> {
        wanted
            .iter()
            .map(|mi| {
                let v = st.metric_pass_frames(id, key, Some((f0, f1)), lane(mi), false).map_err(crate::allmetrics::store_err)?;
                Ok(v.iter().map(|x| (x.frame, Cell::of(x))).collect())
            })
            .collect()
    };
    let mut cells = read(&st)?;
    let pending_of = |cells: &[HashMap<u32, Cell>]| -> u64 { cells.iter().map(|m| m.values().filter(|c| matches!(c, Cell::Pending)).count() as u64).sum() };
    let pending = pending_of(&cells);
    let fetch = if pending > 0 {
        let req = model::ExactRequest {
            frame_start: Some(f0),
            frame_end: Some(f1),
            window_start_ns: None,
            window_end_ns: None,
            groups: vec![model::ExactGroup { passes: vec![key], lanes: wanted.iter().map(|mi| lane(mi)).collect(), ranges: Vec::new(), tier: 0 }],
        };
        let r = crate::exact::ensure(ctx, id, req, pending);
        cells = read(&st)?;
        r
    } else {
        None
    };

    // distributions over every frame of the range (not only the page) and outlier flags
    let dd = Dist::of(&frames.iter().map(|f| f.dur).collect::<Vec<_>>()).ok_or_else(|| ToolError::new("no_instances", "no durations"))?;
    let local = st.local_exact_metrics(id).unwrap_or_default();
    let candidates = st.local_exact_candidates(id).unwrap_or_default();
    let failed: Vec<u32> = st.exact_checks(id).unwrap_or_default().into_iter().filter(|x| !x.ok).map(|x| x.metric_index).collect();
    let mut metric_dists: Vec<Option<Dist>> = Vec::new();
    let mut metric_json: Vec<Value> = Vec::new();
    for (mi, cm) in wanted.iter().zip(&cells) {
        let waiting = cm.values().filter(|c| matches!(c, Cell::Pending)).count();
        let xs: Vec<f64> = cm.values().filter_map(|c| if let Cell::Value(x) = c { Some(*x) } else { None }).collect();
        let d = if waiting == 0 { Dist::of(&xs) } else { None };
        let source = if mi.key.sub_index == 0 { crate::exact::value_source(&local, &candidates, mi.key.metric_index, &failed) } else { "nsight" };
        let mut v = json!({
            "name": mi.name, "key": format!("{}:{}", mi.key.metric_index, mi.key.sub_index),
            "unit": crate::fmt::sub_unit(ctx.conn, id, mi),
            "source": source, "frames_with_value": xs.len(),
        });
        match &d {
            Some(d) => {
                v["median"] = json!(d.median);
                v["p90"] = json!(d.p90);
            }
            None if waiting > 0 => {
                v["pending_frames"] = json!(waiting);
                v["note"] = json!("Nsight values still to fetch for these frames: no median / outlier flags until all are in (never estimated)");
            }
            None => {
                v["note"] = json!("Nsight has no value for this pass in this frame range (beyond metric coverage, 0/0, or several actions per frame)");
            }
        }
        metric_dists.push(d);
        metric_json.push(v);
    }
    let flags_of = |f: &FrameRow| -> Vec<String> {
        let mut out: Vec<String> = above(f.dur, &dd).into_iter().map(|s| format!("gpu_time{s}")).collect();
        for ((mi, cm), d) in wanted.iter().zip(&cells).zip(&metric_dists) {
            if let (Some(d), Some(Cell::Value(x))) = (d, cm.get(&f.frame)) {
                out.extend(above(*x, d).into_iter().map(|s| format!("{}{s}", mi.name)));
            }
        }
        out
    };

    let mut order: Vec<(usize, Vec<String>)> = frames.iter().enumerate().map(|(i, f)| (i, flags_of(f))).collect();
    let outlier_frames: Vec<u32> = order.iter().filter(|(_, fl)| fl.iter().any(|s| s.starts_with("gpu_time"))).map(|(i, _)| frames[*i].frame).collect();
    let n_outliers = order.iter().filter(|(_, fl)| !fl.is_empty()).count();
    if a.outliers_only.unwrap_or(false) {
        order.retain(|(_, fl)| !fl.is_empty());
    }
    match sort {
        FrameSort::Frame => {}
        FrameSort::Duration => order.sort_by(|x, y| frames[y.0].dur.total_cmp(&frames[x.0].dur).then(frames[x.0].frame.cmp(&frames[y.0].frame))),
        FrameSort::Metric => {
            let k = |i: usize| cells[0].get(&frames[i].frame).copied().unwrap_or(Cell::None).sort_key();
            order.sort_by(|x, y| k(y.0).total_cmp(&k(x.0)).then(frames[x.0].frame.cmp(&frames[y.0].frame)));
        }
    }
    let matching = order.len();
    let offset = a.offset.unwrap_or(0) as usize;
    let limit = a.limit.unwrap_or(100).clamp(1, MAX_ROWS) as usize;
    let multi = frames.iter().any(|f| f.actions > 1);
    let mut columns: Vec<Value> = vec![json!("frame"), json!("action_id"), json!("t0_ns"), json!("t1_ns"), json!("gpu_time_ns")];
    if multi {
        columns.push(json!("actions"));
    }
    columns.extend(wanted.iter().map(|mi| json!(mi.name)));
    columns.push(json!("outlier"));
    let out_rows: Vec<Value> = order
        .iter()
        .skip(offset)
        .take(limit)
        .map(|(i, fl)| {
            let f = &frames[*i];
            let mut r = vec![json!(f.frame), json!(f.action_id), ns(f.t0), ns(f.t1), ns(f.dur)];
            if multi {
                r.push(json!(f.actions));
            }
            r.extend(cells.iter().map(|cm| cm.get(&f.frame).copied().unwrap_or(Cell::None).json()));
            r.push(if fl.is_empty() { Value::Null } else { json!(fl) });
            Value::Array(r)
        })
        .collect();

    let mut out = json!({
        "trace": id,
        "pass": {"pass_key": key, "label": label, "queue_row": qrow},
        "frames": {"start": f0, "end": f1, "with_pass": frames.len(), "of": last + 1},
        "gpu_time": {"median_ns": ns(dd.median), "p90_ns": ns(dd.p90), "median_us": us(dd.median), "max_us": us(dd.max),
                     "outlier_frames": outlier_frames.iter().take(50).collect::<Vec<_>>(), "outlier_count": outlier_frames.len()},
        "metrics": metric_json,
        "sort": match sort { FrameSort::Frame => "frame", FrameSort::Duration => "duration", FrameSort::Metric => "metric" },
        "frames_flagged": n_outliers,
        "total": matching,
        "offset": offset,
        "columns": columns,
        "rows": out_rows,
        "nsight_fetch": fetch,
        "notes": "one row per frame with the pass: action_id = the pass's first action in the frame, t0_ns..t1_ns = the span of its actions (cite these), gpu_time_ns = summed action durations (exact timing). Metric cells are Nsight's value over the pass's instance in the frame (source nsight; pm_samples_checked = a PM stall metric equal to Nsight's after the per-trace spot check); \"pending\" = not fetched yet (never estimated), null = Nsight has none. outlier: above the range's p90 or above 1.5x its median (with few frames the top frame is always > p90).",
    });
    if offset + limit < matching {
        out["next_offset"] = json!(offset + limit);
    }
    if multi {
        out["note_actions"] = json!("some frames have several actions of this pass: their metric cells are null (Nsight's value is per action)");
    }
    Ok(out)
}

/// Inclusive frame range from frame_start / frame_end (default: every frame); also the last frame index.
fn frame_bounds(c: &duckdb::Connection, id: model::TraceId, start: Option<u32>, end: Option<u32>) -> ToolResult<(u32, u32, u32)> {
    let last = crate::db::row(c, "SELECT max(idx) FROM frames WHERE trace_id = ?", params![id], |r| r.get::<_, Option<u32>>(0))?.flatten();
    let Some(last) = last else {
        return Err(ToolError::new("no_frames", format!("trace {id} has no frames")).hint("use query_range with a time window instead"));
    };
    let (f0, f1) = (start.unwrap_or(0), end.unwrap_or(last).min(last));
    if f0 > f1 || f0 > last {
        return Err(ToolError::bad_args(format!("frame range {f0}..={f1} is outside 0..={last}")));
    }
    Ok((f0, f1, last))
}
