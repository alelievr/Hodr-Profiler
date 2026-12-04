//! The trace's screenshots (stored at import, or read lazily from the `.ngfx-gputrace` file for traces imported
//! before schema v13) and "Show in folder" for the trace file.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};

use model::{RevealResult, TraceId, TraceScreenshots};

use crate::backend::Backend;
use crate::db::lock;
use crate::jobs::{describe_ingest_error, describe_mcp_error};

/// ngfx-mcp call timeout of the lazy read (opening a large trace can take a while).
const READ_TIMEOUT_MS: u64 = 120_000;

/// Traces whose screenshots are being read from their file (a second request answers "not read yet").
fn reading() -> &'static Mutex<HashSet<TraceId>> {
    static R: OnceLock<Mutex<HashSet<TraceId>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

impl Backend {
    /// The trace's screenshots; read from its file (and stored) when the import predates them. Blocks for the MCP
    /// session (seconds) on that first read, after the running job if any (one ngfx-mcp at a time: the read takes
    /// it like a job, and the running metric load stops for it).
    pub fn ensure_trace_screenshots(self: &Arc<Self>, id: TraceId) -> Result<TraceScreenshots, String> {
        let db = self.db.get()?;
        let (meta, count) = db.read(|s| Ok((s.trace_meta(id)?, s.trace_screenshot_count(id)?)))?;
        if let Some(count) = count {
            let screenshots = db.read(|s| s.trace_screenshots(id))?;
            return Ok(TraceScreenshots { count: Some(count), screenshots, file_missing: false, error: None });
        }
        if !Path::new(&meta.path).is_file() {
            return Ok(TraceScreenshots { count: None, screenshots: Vec::new(), file_missing: true, error: None });
        }
        if !lock(reading()).insert(id) {
            return Ok(TraceScreenshots { count: None, screenshots: Vec::new(), file_missing: false, error: Some("already reading the trace file".into()) });
        }
        let r = (|| -> Result<TraceScreenshots, String> {
            let exe = self.settings().ngfx_exe_path();
            let cancel = Arc::new(AtomicBool::new(false));
            let nsight = self.acquire_nsight(&cancel, &format!("screenshot read of trace {id}"))?;
            let mut mcp: Box<dyn crate::jobs::JobMcp> = Box::new(self.open_mcp(exe.as_deref(), Arc::clone(&cancel)).map_err(|e| describe_mcp_error(&e))?);
            mcp.set_timeout_ms(READ_TIMEOUT_MS);
            let read = ingest::screenshots::read_trace_screenshots(&mut *mcp, &meta.path, &cancel).map_err(|e| describe_ingest_error(&e))?;
            drop(mcp);
            drop(nsight);
            db.write(|s| s.set_trace_screenshots(id, read.count, read.collect_setting.as_deref(), &read.shots))?;
            log::info!("trace {id}: read {} of {} screenshot(s) from {}", read.shots.len(), read.count, meta.path);
            Ok(TraceScreenshots { count: Some(read.count), screenshots: db.read(|s| s.trace_screenshots(id))?, file_missing: false, error: None })
        })();
        lock(reading()).remove(&id);
        r.or_else(|e| Ok(TraceScreenshots { count: None, screenshots: Vec::new(), file_missing: false, error: Some(e) }))
    }

    /// PNG bytes of a stored screenshot (`thumb`: the ≈ 320 px copy).
    pub fn trace_screenshot_png(&self, id: TraceId, index: u32, thumb: bool) -> Result<Vec<u8>, String> {
        self.db.get()?.read(|s| s.trace_screenshot_png(id, index, thumb))?.ok_or_else(|| format!("Trace {id} has no stored screenshot {index}."))
    }

    /// Show the trace file in the OS file manager (selected); its nearest existing parent folder when it is gone.
    pub fn show_trace_in_folder(&self, id: TraceId) -> Result<RevealResult, String> {
        let meta = self.db.get()?.read(|s| s.trace_meta(id))?;
        reveal(&meta.path)
    }
}

/// The path to show: the file when it exists, else its nearest existing parent folder (`None`: nothing exists).
pub fn reveal_target(path: &str) -> Option<(bool, PathBuf)> {
    let p = PathBuf::from(normalize(path));
    if p.is_file() {
        return Some((true, p));
    }
    p.ancestors().skip(1).find(|a| !a.as_os_str().is_empty() && a.is_dir()).map(|a| (false, a.to_path_buf()))
}

#[cfg(windows)]
fn normalize(path: &str) -> String {
    path.trim().replace('/', "\\")
}

#[cfg(not(windows))]
fn normalize(path: &str) -> String {
    path.trim().to_string()
}

/// Open the file manager on `path` (no shell: the path is one argument).
pub fn reveal(path: &str) -> Result<RevealResult, String> {
    let (found, target) = reveal_target(path).ok_or_else(|| format!("Neither the trace file nor any of its folders exists: {path}"))?;
    let shown = target.display().to_string();
    #[cfg(windows)]
    let spawned = {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new("explorer.exe");
        // `/select,"<file>"` must reach explorer verbatim (it parses its own command line); a Windows path cannot
        // contain `"`, so quoting it is enough
        if found { c.raw_arg(format!("/select,\"{shown}\"")) } else { c.arg(&target) };
        c.spawn()
    };
    #[cfg(target_os = "macos")]
    let spawned = if found { std::process::Command::new("open").arg("-R").arg(&target).spawn() } else { std::process::Command::new("open").arg(&target).spawn() };
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawned = std::process::Command::new("xdg-open").arg(if found { target.parent().unwrap_or(&target) } else { &target }).spawn();
    spawned.map_err(|e| format!("Could not open the file manager on {shown}: {e}"))?;
    Ok(RevealResult { file_found: found, path: shown })
}

// ------------------------------------------------------------------------------------------------ commands

type B<'a> = tauri::State<'a, Arc<Backend>>;

async fn blocking<T: Send + 'static>(name: &'static str, f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| format!("{name}: internal error: {e}"))?
}

/// The trace's screenshots (docs/CONTRACT.md "Trace screenshots"); the first call for a trace imported before
/// schema v13 reads them from its `.ngfx-gputrace` (an ngfx-mcp session: seconds).
#[tauri::command]
pub async fn ensure_trace_screenshots(b: B<'_>, trace_id: TraceId) -> Result<TraceScreenshots, String> {
    let b = Arc::clone(&b);
    blocking("ensure_trace_screenshots", move || b.ensure_trace_screenshots(trace_id)).await
}

/// PNG bytes (an `ArrayBuffer` on the JS side) of stored screenshot `index` (default 0); `thumb`: the ≈ 320 px copy.
#[tauri::command]
pub async fn get_trace_screenshot(b: B<'_>, trace_id: TraceId, index: Option<u32>, thumb: Option<bool>) -> Result<tauri::ipc::Response, String> {
    let b = Arc::clone(&b);
    blocking("get_trace_screenshot", move || b.trace_screenshot_png(trace_id, index.unwrap_or(0), thumb.unwrap_or(false)))
        .await
        .map(tauri::ipc::Response::new)
}

/// Show the trace's `.ngfx-gputrace` selected in Explorer (its nearest existing folder when the file is gone).
#[tauri::command]
pub async fn show_trace_in_folder(b: B<'_>, trace_id: TraceId) -> Result<RevealResult, String> {
    let b = Arc::clone(&b);
    blocking("show_trace_in_folder", move || b.show_trace_in_folder(trace_id)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reveal_target_falls_back_to_the_nearest_folder() {
        let dir = std::env::temp_dir().join(format!("gp-reveal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t.ngfx-gputrace");
        std::fs::write(&f, b"x").unwrap();
        assert_eq!(reveal_target(&f.display().to_string()), Some((true, f.clone())));
        let gone = dir.join("sub").join("gone.ngfx-gputrace");
        assert_eq!(reveal_target(&gone.display().to_string()), Some((false, dir.clone())));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
