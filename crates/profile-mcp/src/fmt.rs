//! Number formatting, statistics, reliability flags and the result-size cap shared by the tools.
//!
//! Units are carried by field-name suffixes: `_ns` (integer nanoseconds from trace start), `_us`
//! (microseconds, 2 decimals), `_pct` (percent, 1 decimal), `_mb` (MB/s). Metric values carry a
//! `unit` field next to them.

use serde_json::{Value, json};

/// Results larger than this are trimmed (largest list first) with a note saying how to page.
pub const MAX_RESULT_BYTES: usize = 20_000;

/// Pass-duration reliability thresholds (agent plan): ≥ 10 µs reliable, < 5 µs noise.
pub const RELIABLE_US: f64 = 10.0;
pub const NOISE_US: f64 = 5.0;

/// Nanoseconds as an integer JSON number (trace times are integer ns in Nsight).
pub fn ns(x: f64) -> Value {
    if x.is_finite() { json!(x.round() as i64) } else { Value::Null }
}

/// Nanoseconds → microseconds, 2 decimals.
pub fn us(x_ns: f64) -> f64 {
    round_to(x_ns / 1e3, 2)
}

/// Percent with 1 decimal.
pub fn pct(x: f64) -> f64 {
    round_to(x, 1)
}

pub fn round_to(x: f64, decimals: i32) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let p = 10f64.powi(decimals);
    (x * p).round() / p + 0.0 // + 0.0 turns -0.0 into 0.0
}

/// Round to 4 significant digits, but never below integer precision (metric values span 1e-3 … 1e12).
pub fn sig(x: f64) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x;
    }
    let d = 3 - x.abs().log10().floor() as i32;
    if d <= 0 { x.round() + 0.0 } else { round_to(x, d.min(9)) }
}

/// Distribution of one quantity (per-frame values of a pass, frame durations…).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Dist {
    pub n: usize,
    pub mean: f64,
    pub median: f64,
    pub p10: f64,
    pub p90: f64,
    pub min: f64,
    pub max: f64,
    /// stddev_pop / mean (0 when the mean is 0).
    pub cv: f64,
}

/// Linear-interpolated quantile of sorted data (DuckDB `quantile_cont`).
fn quantile(sorted: &[f64], q: f64) -> f64 {
    let n = sorted.len();
    if n == 1 {
        return sorted[0];
    }
    let pos = q * (n - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
}

impl Dist {
    pub fn of(values: &[f64]) -> Option<Dist> {
        let mut v: Vec<f64> = values.iter().copied().filter(|x| x.is_finite()).collect();
        if v.is_empty() {
            return None;
        }
        v.sort_by(f64::total_cmp);
        let n = v.len();
        let mean = v.iter().sum::<f64>() / n as f64;
        let var = v.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / n as f64;
        Some(Dist {
            n,
            mean,
            median: quantile(&v, 0.5),
            p10: quantile(&v, 0.1),
            p90: quantile(&v, 0.9),
            min: v[0],
            max: v[n - 1],
            cv: if mean == 0.0 { 0.0 } else { var.sqrt() / mean.abs() },
        })
    }

    /// Durations given in ns, reported in µs.
    pub fn json_us(&self) -> Value {
        json!({
            "n": self.n, "median_us": us(self.median), "p10_us": us(self.p10), "p90_us": us(self.p90),
            "min_us": us(self.min), "max_us": us(self.max), "mean_us": us(self.mean), "cv_pct": pct(self.cv * 100.0),
        })
    }

    /// Metric values in their own unit.
    pub fn json_values(&self) -> Value {
        json!({
            "n": self.n, "median": sig(self.median), "p10": sig(self.p10), "p90": sig(self.p90),
            "min": sig(self.min), "max": sig(self.max), "mean": sig(self.mean), "cv_pct": pct(self.cv * 100.0),
        })
    }
}

/// Duration reliability of a pass from its median duration.
pub fn duration_reliability(median_ns: f64) -> &'static str {
    let u = median_ns / 1e3;
    if u >= RELIABLE_US {
        "reliable"
    } else if u >= NOISE_US {
        "marginal"
    } else {
        "noise"
    }
}

/// Reliability of a metric's per-frame values (CONTRACT: CV < 10% ok, 10–25% rough, > 25% noise;
/// also noise when the pass is shorter than 2 PM sample intervals).
pub fn metric_reliability(cv: f64, pass_median_ns: f64, sample_interval_ns: Option<f64>) -> &'static str {
    if let Some(si) = sample_interval_ns {
        if si > 0.0 && pass_median_ns < 2.0 * si {
            return "noise_short_pass";
        }
    }
    if cv < 0.10 {
        "ok"
    } else if cv <= 0.25 {
        "rough"
    } else {
        "noise"
    }
}

/// Unit of a metric from its value type and, for sub-metrics after the first, the sub-metric name that
/// ingest appends ("VRAM Total Bandwidth (GB/s)"). Sub-metric 0 keeps the catalog name, which may itself
/// end in parentheses ("CS Register Allocation (Sync)").
pub fn metric_unit(name: &str, sub_index: u32, value_type: Option<&str>) -> String {
    if let (true, Some(open), true) = (sub_index > 0, name.rfind(" ("), name.ends_with(')')) {
        let inner = &name[open + 2..name.len() - 1];
        if !inner.is_empty() && inner.len() <= 24 {
            return inner.to_string();
        }
    }
    match value_type {
        Some("rate_percent") => "%".into(),
        Some("rate") => "per second".into(),
        Some("count") => "count".into(),
        Some(other) => other.to_string(),
        None => "unknown".into(),
    }
}

/// Unit of a stored metric as the catalog shows it: Nsight's sub-metric name ("Rays/kCycles", "Throughput %", ...)
/// through `model::display_unit`; falls back to `metric_unit` when the trace has no sub-metric rows (older stores).
/// `metric_unit` alone calls every "rate" value "per second", which is wrong for per-cycle counters.
pub fn sub_unit(c: &duckdb::Connection, trace: model::TraceId, m: &model::MetricInfo) -> String {
    let row: Option<(String, String)> = c
        .query_row(
            "SELECT name, metric_name FROM metric_subs WHERE trace_id = ? AND metric_index = ? AND sub_index = ?",
            duckdb::params![trace, m.key.metric_index, m.key.sub_index],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    match row {
        Some((sub, name)) if !sub.trim().is_empty() => model::display_unit(&sub, &name),
        _ => metric_unit(&m.name, m.key.sub_index, m.value_type.as_deref()),
    }
}

/// Trim the largest arrays of `v` until its compact JSON fits `MAX_RESULT_BYTES`, recording what was
/// cut in `truncated` so the model knows to page.
pub fn cap_size(mut v: Value) -> Value {
    let mut cut: Vec<String> = Vec::new();
    for _ in 0..24 {
        let size = v.to_string().len();
        if size <= MAX_RESULT_BYTES {
            break;
        }
        let Some((path, len)) = largest_array(&v, String::new()) else { break };
        if len <= 1 {
            break;
        }
        if let Some(arr) = array_at(&mut v, &path) {
            let keep = len / 2;
            arr.truncate(keep);
            cut.push(format!("{path}: kept {keep} of {len}"));
        } else {
            break;
        }
    }
    if !cut.is_empty() {
        if let Value::Object(m) = &mut v {
            m.insert(
                "truncated".into(),
                json!({"reason": format!("result capped at {} KB", MAX_RESULT_BYTES / 1000), "lists": cut,
                       "hint": "use limit/offset or a narrower frame/time range"}),
            );
        }
    }
    v
}

fn largest_array(v: &Value, path: String) -> Option<(String, usize)> {
    let mut best: Option<(String, usize, usize)> = None; // path, len, bytes
    let mut consider = |p: String, a: &Vec<Value>| {
        let bytes = serde_json::to_string(a).map(|s| s.len()).unwrap_or(0);
        if best.as_ref().is_none_or(|b| bytes > b.2) {
            best = Some((p, a.len(), bytes));
        }
    };
    if let Value::Object(m) = v {
        for (k, x) in m {
            let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
            match x {
                Value::Array(a) => consider(p, a),
                Value::Object(_) => {
                    if let Some((sp, _)) = largest_array(x, p) {
                        if let Some(a) = get_path(v, &sp) {
                            consider(sp, a);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    best.map(|(p, n, _)| (p, n))
}

fn get_path<'a>(v: &'a Value, path: &str) -> Option<&'a Vec<Value>> {
    let mut cur = v;
    for k in path.split('.') {
        cur = cur.get(k)?;
    }
    cur.as_array()
}

fn array_at<'a>(v: &'a mut Value, path: &str) -> Option<&'a mut Vec<Value>> {
    let mut cur = v;
    for k in path.split('.') {
        cur = cur.get_mut(k)?;
    }
    cur.as_array_mut()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dist_matches_quantile_cont() {
        let d = Dist::of(&[1.0, 2.0, 3.0, 4.0, 5.0]).unwrap();
        assert_eq!((d.n, d.median, d.min, d.max), (5, 3.0, 1.0, 5.0));
        assert!((d.p10 - 1.4).abs() < 1e-9);
        assert!((d.p90 - 4.6).abs() < 1e-9);
        assert!(Dist::of(&[]).is_none());
    }

    #[test]
    fn rounding() {
        assert_eq!(sig(123456.789), 123457.0); // large values keep integer precision
        assert_eq!(sig(0.0012345), 0.001235);
        assert_eq!(us(12345.0), 12.35);
        assert_eq!(ns(12.6), json!(13));
    }

    #[test]
    fn units() {
        assert_eq!(metric_unit("VRAM Total Bandwidth (GB/s)", 2, Some("rate")), "GB/s");
        assert_eq!(metric_unit("SM Throughput", 0, Some("rate_percent")), "%");
        assert_eq!(metric_unit("CS Register Allocation (Sync)", 0, Some("rate_percent")), "%");
    }

    #[test]
    fn cap_trims_largest_list() {
        let big: Vec<Value> = (0..2000).map(|i| json!({"i": i, "pad": "xxxxxxxxxxxxxxxxxxxx"})).collect();
        let v = cap_size(json!({"a": [1, 2], "nested": {"rows": big}}));
        assert!(v.to_string().len() <= MAX_RESULT_BYTES);
        assert_eq!(v["a"].as_array().unwrap().len(), 2);
        assert!(v["truncated"]["lists"][0].as_str().unwrap().starts_with("nested.rows"));
    }
}
