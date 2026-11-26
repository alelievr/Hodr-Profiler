//! The app UI's current selection, pushed into the server so `get_selection` can give the agent the
//! context of "explain this selection".

use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use model::{MetricKey, TraceId};
use serde::{Deserialize, Serialize};

/// What the user is looking at. Every field is optional; the app sends what it has. camelCase like
/// every other app ↔ UI type (`set_mcp_selection` takes it as is).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Selection {
    pub trace_id: Option<TraceId>,
    /// Inclusive frame range: the frames containing the selected time range (`t0_ns`, `t1_ns`).
    pub frame_start: Option<u32>,
    pub frame_end: Option<u32>,
    /// The selected time range (ns from trace start): a timeline drag or a double-clicked marker / action / frame
    /// (`range_precise` true), or the span of the selected frames.
    pub t0_ns: Option<f64>,
    pub t1_ns: Option<f64>,
    /// True when `t0_ns..t1_ns` is a precise time range rather than whole frames: frame-filtered per-pass data covers
    /// frames `frame_start..=frame_end`, which contain it.
    pub range_precise: Option<bool>,
    /// The visible timeline window (ns from trace start).
    pub view_t0_ns: Option<f64>,
    pub view_t1_ns: Option<f64>,
    pub action_id: Option<u32>,
    pub pass_key: Option<u32>,
    /// Queue range id (pipeline, submit, barrier…).
    pub range_id: Option<u32>,
    pub marker_id: Option<u32>,
    /// API call position (`api_calls` offset).
    pub api_event: Option<u32>,
    /// Metric shown in the selected lane / table column.
    pub metric: Option<MetricKey>,
    /// Free text from the UI, e.g. the active panel ("Pass stats", "Breakdown").
    pub view: Option<String>,
}

/// Shared, cheaply clonable selection slot. `None` = nothing pushed (stdio mode, or no trace open).
#[derive(Debug, Clone, Default)]
pub struct SelectionHandle(Arc<RwLock<Option<(Selection, i64)>>>);

impl SelectionHandle {
    pub fn set(&self, s: Option<Selection>) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = s.map(|s| (s, now));
    }

    /// The selection and when it was set (Unix ms).
    pub fn get(&self) -> Option<(Selection, i64)> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}
