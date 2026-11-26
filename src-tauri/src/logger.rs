//! Minimal file logger for the `log` facade: `<dir>/hodr-profiler.log` (previous run kept as
//! `hodr-profiler.old.log`), also echoed to stderr in debug builds. Level: `HODR_PROFILER_LOG`
//! (error|warn|info|debug|trace), default info; window-system crates are capped at warn.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use log::{Level, LevelFilter, Log, Metadata, Record};

struct FileLogger {
    file: Mutex<Option<File>>,
    level: LevelFilter,
}

const NOISY: &[&str] = &["tao", "wry", "tauri", "tracing", "mio", "hyper", "reqwest"];

impl FileLogger {
    fn target_level(&self, target: &str) -> LevelFilter {
        if NOISY.iter().any(|n| target == *n || target.starts_with(&format!("{n}::"))) {
            self.level.min(LevelFilter::Warn)
        } else {
            self.level
        }
    }
}

impl Log for FileLogger {
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        m.level() <= self.target_level(m.target())
    }

    fn log(&self, r: &Record<'_>) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let line = format!("{} {:<5} {}: {}\n", timestamp(), r.level(), r.target(), r.args());
        let mut wrote = false;
        if let Ok(mut f) = self.file.lock() {
            if let Some(f) = f.as_mut() {
                wrote = f.write_all(line.as_bytes()).is_ok();
            }
        }
        if cfg!(debug_assertions) || (!wrote && r.level() <= Level::Warn) {
            eprint!("{line}");
        }
    }

    fn flush(&self) {
        if let Ok(mut f) = self.file.lock() {
            if let Some(f) = f.as_mut() {
                let _ = f.flush();
            }
        }
    }
}

/// UTC `YYYY-MM-DD HH:MM:SS.mmm` without a date crate.
fn timestamp() -> String {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}.{:03}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

/// Install the logger writing into `dir`. Returns the log file path. Safe to call once; later calls
/// are ignored by `log`.
pub fn init(dir: &Path) -> Option<PathBuf> {
    // the pre-rename GPU_PROFILER_LOG still works (deprecated; logged by `lib.rs` once the logger runs)
    let level = std::env::var("HODR_PROFILER_LOG")
        .or_else(|_| std::env::var("GPU_PROFILER_LOG"))
        .ok()
        .and_then(|v| v.parse::<LevelFilter>().ok())
        .unwrap_or(LevelFilter::Info);
    let path = dir.join("hodr-profiler.log");
    let file = std::fs::create_dir_all(dir)
        .and_then(|_| {
            if path.exists() {
                let _ = std::fs::rename(&path, dir.join("hodr-profiler.old.log"));
            }
            OpenOptions::new().create(true).append(true).open(&path)
        })
        .map_err(|e| eprintln!("logger: cannot open {}: {e}", path.display()))
        .ok();
    let opened = file.is_some();
    let logger = FileLogger { file: Mutex::new(file), level };
    if log::set_logger(Box::leak(Box::new(logger))).is_ok() {
        log::set_max_level(level);
    }
    opened.then_some(path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn timestamp_shape() {
        let t = super::timestamp();
        assert_eq!(t.len(), 23, "{t}");
        assert!(t.starts_with("20"));
    }
}
