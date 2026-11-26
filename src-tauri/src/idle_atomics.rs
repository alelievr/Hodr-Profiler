//! Tauri commands of the GPU idle / outside-app activity and the atomics analysis (docs/GPU_IDLE_AND_ATOMICS.md).
//!
//! `get_gpu_activity` is a whole-trace scan (≈ 17–27 ms on a 43k-sample ray-tracing trace): its result is cached
//! in memory per trace and store, keyed by `Store::gpu_activity_signature` (actions + the engine series' load
//! state), so a repeat request costs the signature query only. Nothing is written to the store.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use model::{AtomicsAnalysis, GpuActivityCols, TraceId};
use tauri::State;

use crate::backend::Backend;

type CmdResult<T> = Result<T, String>;
type B<'a> = State<'a, Arc<Backend>>;

/// (store identity, trace) → (signature, columns).
type Cache = HashMap<(usize, TraceId), (String, Arc<GpuActivityCols>)>;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
/// Traces kept (each ≤ ≈ 1 MB of columns).
const CACHE_TRACES: usize = 8;

async fn blocking<T: Send + 'static>(name: &'static str, f: impl FnOnce() -> CmdResult<T> + Send + 'static) -> CmdResult<T> {
    let t = Instant::now();
    let r = tauri::async_runtime::spawn_blocking(f).await.map_err(|e| format!("{name}: internal error: {e}"))?;
    let ms = t.elapsed().as_secs_f64() * 1e3;
    match &r {
        Err(e) => log::warn!("{name} failed after {ms:.1} ms: {e}"),
        Ok(_) if ms > 100.0 => log::info!("{name} took {ms:.1} ms"),
        Ok(_) => log::debug!("{name} took {ms:.1} ms"),
    }
    r
}

impl Backend {
    /// The trace's GPU activity (cached per signature).
    pub fn gpu_activity(&self, id: TraceId) -> Result<Arc<GpuActivityCols>, String> {
        let db = self.db.get()?;
        let key = (Arc::as_ptr(&db) as usize, id);
        let sig = db.read(|s| s.gpu_activity_signature(id))?;
        if let Some((s, c)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&key)) {
            if *s == sig {
                return Ok(Arc::clone(c));
            }
        }
        let t = Instant::now();
        let act = db.read(|s| s.gpu_activity(id))?;
        let cols = Arc::new(GpuActivityCols::from(&act));
        log::info!(
            "gpu activity of trace {id}: {} gaps, {} bursts, {} preemption spans in {:.1} ms",
            act.gaps.len(),
            act.bursts.len(),
            act.preempt.len(),
            t.elapsed().as_secs_f64() * 1e3
        );
        let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() >= CACHE_TRACES && !m.contains_key(&key) {
            if let Some(k) = m.keys().next().copied() {
                m.remove(&k);
            }
        }
        m.insert(key, (sig, Arc::clone(&cols)));
        Ok(cols)
    }

    pub fn atomics_analysis(&self, id: TraceId, scope: store::MemoryScope) -> Result<AtomicsAnalysis, String> {
        self.db.get()?.read(|s| s.atomics_analysis(id, scope))
    }
}

/// Whole-trace GPU idle gaps, activity outside the app's actions and preemption evidence (columns).
#[tauri::command]
pub async fn get_gpu_activity(b: B<'_>, trace_id: TraceId) -> CmdResult<GpuActivityCols> {
    let b = Arc::clone(&b);
    blocking("get_gpu_activity", move || b.gpu_activity(trace_id).map(|c| (*c).clone())).await
}

/// Atomics analysis of a pass over a frame range (`passKey`), or of `[t0Ns, t1Ns)`.
#[tauri::command]
pub async fn get_atomics_analysis(
    b: B<'_>,
    trace_id: TraceId,
    pass_key: Option<u32>,
    frame_start: Option<u32>,
    frame_end: Option<u32>,
    t0_ns: Option<f64>,
    t1_ns: Option<f64>,
    window_start_ns: Option<f64>,
    window_end_ns: Option<f64>,
) -> CmdResult<AtomicsAnalysis> {
    let window = store::window_of(window_start_ns, window_end_ns);
    let scope = match (pass_key, t0_ns, t1_ns) {
        (Some(pass_key), _, _) => store::MemoryScope::Pass { pass_key, frames: frame_start.zip(frame_end), window },
        (None, Some(t0), Some(t1)) => store::MemoryScope::Range { t0, t1 },
        _ => return Err("get_atomics_analysis needs passKey, or t0Ns and t1Ns.".into()),
    };
    let b = Arc::clone(&b);
    blocking("get_atomics_analysis", move || b.atomics_analysis(trace_id, scope)).await
}
