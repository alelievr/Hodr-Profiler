//! Nsight-exact values for the tools (docs/ALL_METRICS.md "Nsight-exact values"): every per-pass / per-frame /
//! per-range metric value a tool reports is Nsight's own `value` (cached in the store) or, for the 17 PM stall
//! metrics whose per-trace spot check passed, the mean of the stored samples (equal to Nsight's). What is not stored
//! yet is reported as pending, never estimated from the samples. Inside the app the tools can ask the app to fetch
//! it (the app's metric load, [`ExactFetch`]); the stdio binary only reads the store.

use std::sync::Arc;
use std::time::{Duration, Instant};

use duckdb::Connection;
use model::{ExactRequest, TraceId};
use serde_json::{Value, json};

use crate::db::ToolResult;

/// Fetch Nsight's values for `request` and wait up to the timeout: `Ok(true)` = everything stored, `Ok(false)` =
/// still pending at the timeout. The app passes its metric loader (`Backend::fetch_exact_values`).
pub type ExactFetch = Arc<dyn Fn(TraceId, ExactRequest, Duration) -> Result<bool, String> + Send + Sync>;

/// Longest a tool call waits for Nsight values.
pub const TOOL_FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// Largest fetch a tool call starts (instances × metrics): ≈ 1.2 ms per value per worker, so about 10-15 s.
pub const TOOL_FETCH_MAX_VALUES: u64 = 20_000;

/// The source of a metric's per-pass / per-range values on this trace.
pub fn value_source(local: &std::collections::HashSet<u32>, candidates: &[u32], metric: u32, checks_failed: &[u32]) -> &'static str {
    if local.contains(&metric) {
        "pm_samples_checked"
    } else if checks_failed.contains(&metric) {
        "nsight (local check failed)"
    } else if candidates.contains(&metric) {
        "nsight (local check not run yet)"
    } else {
        "nsight"
    }
}

/// SQL condition on `action_values v`: the values a tool may report (see `store::Store::shown_value_filter`).
pub(crate) fn shown_filter(conn: &Connection, trace: TraceId) -> ToolResult<String> {
    let st = store::Store::from_connection(conn.try_clone()?).map_err(crate::allmetrics::store_err)?;
    // stores older than the exact-checks table: Nsight's values only
    Ok(st.shown_value_filter(trace).unwrap_or_else(|_| "v.exact".to_string()))
}

/// Ask the app for `req` when it is small enough (`values` = instances × metrics, an upper bound) and wait.
/// Returns what happened, for the tool's answer (`None` = nothing was pending).
pub(crate) fn ensure(ctx: &crate::tools::Ctx<'_>, trace: TraceId, req: ExactRequest, values: u64) -> Option<Value> {
    if req.is_empty() {
        return None;
    }
    let Some(fetch) = ctx.exact else {
        return Some(json!({"fetched": false, "reason": "the app is not running: Nsight values are fetched by the app (open the trace there, or call again from the app's MCP server)"}));
    };
    if values > TOOL_FETCH_MAX_VALUES {
        return Some(json!({"fetched": false, "reason": format!("about {values} Nsight values to fetch (max {TOOL_FETCH_MAX_VALUES} per call): narrow the frame range or the metrics")}));
    }
    let t = Instant::now();
    let r = fetch(trace, req, TOOL_FETCH_TIMEOUT);
    let ms = t.elapsed().as_millis() as u64;
    Some(match r {
        Ok(true) => json!({"fetched": true, "waited_ms": ms}),
        Ok(false) => json!({"fetched": false, "waited_ms": ms, "reason": "still loading at the timeout: call again"}),
        Err(e) => json!({"fetched": false, "reason": e}),
    })
}
