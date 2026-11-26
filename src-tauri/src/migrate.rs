//! First start after the rename to Hodr Profiler: the app-data folder moved with the Tauri identifier
//! (`com.gpuprofiler.app` → `com.hodr.profiler`, see [`profile_mcp::LEGACY_APP_ID`]). When the new
//! folder has no store and no settings yet, the old folder's store, settings, memory calibrations and
//! agent transcripts are COPIED into it. The old folder is never written, moved or deleted.
//!
//! Trace files stay where they are: the store records their absolute paths. Copied settings whose store
//! path or trace output folder pointed at the old folder's defaults are rewritten to the new folder's,
//! so new collects go to the new `traces` folder; custom paths are kept.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// Store file name in the app-data folder (and its DuckDB write-ahead log).
const STORE: &str = "profiles.duckdb";
const STORE_WAL: &str = "profiles.duckdb.wal";
const SETTINGS: &str = "settings.json";
/// Folders copied file by file (memory calibrations, agent run transcripts).
const DIRS: &[&str] = &["calibration", "agent/runs"];

/// What a migration copied.
#[derive(Debug, Default, PartialEq)]
pub struct Migration {
    /// Destination files, in copy order.
    pub copied: Vec<PathBuf>,
    /// The copied settings had paths into the old folder that now point into the new one.
    pub settings_rewritten: bool,
}

/// The legacy folder next to `dir` (`…\com.gpuprofiler.app` for `…\com.hodr.profiler`).
pub fn legacy_sibling(dir: &Path) -> Option<PathBuf> {
    Some(dir.parent()?.join(profile_mcp::LEGACY_APP_ID))
}

/// Run the migration if it applies: `new_data` / `new_config` have no store and no settings, and
/// `old_data` has a store or `old_config` settings. `Ok(None)` = nothing to do.
pub fn migrate_legacy(old_data: &Path, new_data: &Path, old_config: &Path, new_config: &Path) -> std::io::Result<Option<Migration>> {
    if new_data.join(STORE).exists() || new_config.join(SETTINGS).exists() {
        return Ok(None);
    }
    let (old_store, old_settings) = (old_data.join(STORE), old_config.join(SETTINGS));
    if !old_store.is_file() && !old_settings.is_file() {
        return Ok(None);
    }
    let mut m = Migration::default();
    std::fs::create_dir_all(new_data)?;
    // the WAL first: the store file's appearance marks the migration as done
    for name in [STORE_WAL, STORE] {
        let src = old_data.join(name);
        if src.is_file() {
            m.copied.push(copy_new(&src, &new_data.join(name))?);
        }
    }
    if old_settings.is_file() {
        let text = std::fs::read_to_string(&old_settings)?;
        let (text, rewritten) = rewrite_settings(&text, old_data, new_data);
        m.settings_rewritten = rewritten;
        std::fs::create_dir_all(new_config)?;
        let dst = new_config.join(SETTINGS);
        let tmp = dst.with_extension("json.migrating");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &dst)?;
        m.copied.push(dst);
    }
    for d in DIRS {
        let src = old_data.join(d);
        let Ok(rd) = std::fs::read_dir(&src) else { continue };
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_file()) {
                let dst = new_data.join(d).join(e.file_name());
                if !dst.exists() {
                    std::fs::create_dir_all(dst.parent().unwrap_or(new_data))?;
                    m.copied.push(copy_new(&e.path(), &dst)?);
                }
            }
        }
    }
    Ok(Some(m))
}

/// Copy `src` to `dst` through a temporary name, so an interrupted copy leaves no partial `dst`.
fn copy_new(src: &Path, dst: &Path) -> std::io::Result<PathBuf> {
    let mut tmp = dst.as_os_str().to_owned();
    tmp.push(".migrating");
    let tmp = PathBuf::from(tmp);
    std::fs::copy(src, &tmp)?;
    std::fs::rename(&tmp, dst)?;
    Ok(dst.to_path_buf())
}

fn same_path(a: &str, b: &Path) -> bool {
    let norm = |s: &str| s.trim().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase();
    norm(a) == norm(&b.to_string_lossy())
}

/// Point `storePath` / `traceOutputDir` at the new folder when they are the old folder's defaults.
/// Text that does not parse is copied unchanged.
fn rewrite_settings(text: &str, old_data: &Path, new_data: &Path) -> (String, bool) {
    let Ok(mut v) = serde_json::from_str::<Value>(text) else { return (text.to_string(), false) };
    let mut changed = false;
    for (key, name) in [("storePath", STORE), ("traceOutputDir", "traces")] {
        if v.get(key).and_then(Value::as_str).is_some_and(|p| same_path(p, &old_data.join(name))) {
            v[key] = Value::String(new_data.join(name).to_string_lossy().into_owned());
            changed = true;
        }
    }
    if !changed {
        return (text.to_string(), false);
    }
    (serde_json::to_string_pretty(&v).unwrap_or_else(|_| text.to_string()), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hodr-profiler-migrate-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    out.push((e.path().strip_prefix(dir).unwrap().to_string_lossy().into_owned(), std::fs::read(e.path()).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn copies_store_settings_and_folders_once_and_leaves_the_old_folder_untouched() {
        let root = tmp("copy");
        let (old, new) = (root.join(profile_mcp::LEGACY_APP_ID), root.join(profile_mcp::APP_ID));
        assert_eq!(legacy_sibling(&new).as_deref(), Some(old.as_path()));
        std::fs::create_dir_all(old.join("calibration")).unwrap();
        std::fs::create_dir_all(old.join("agent/runs")).unwrap();
        std::fs::create_dir_all(old.join("traces")).unwrap();
        std::fs::write(old.join(STORE), b"duckdb bytes").unwrap();
        std::fs::write(old.join(STORE_WAL), b"wal").unwrap();
        std::fs::write(old.join("traces/a.ngfx-gputrace"), b"trace").unwrap();
        std::fs::write(old.join("calibration/gpu.json"), b"{}").unwrap();
        std::fs::write(old.join("agent/runs/r1.stream.jsonl"), b"{}\n").unwrap();
        // default store / traces paths (written with the other separator style) and a custom repo
        let settings = serde_json::json!({
            "storePath": old.join(STORE).to_string_lossy().replace('\\', "/"),
            "traceOutputDir": format!("{}\\", old.join("traces").display()),
            "sourceRepo": "D:/src/app",
        });
        std::fs::write(old.join(SETTINGS), serde_json::to_string_pretty(&settings).unwrap()).unwrap();
        let before = snapshot(&old);

        let m = migrate_legacy(&old, &new, &old, &new).unwrap().expect("migrated");
        assert!(m.settings_rewritten);
        assert_eq!(std::fs::read(new.join(STORE)).unwrap(), b"duckdb bytes");
        assert_eq!(std::fs::read(new.join(STORE_WAL)).unwrap(), b"wal");
        assert_eq!(std::fs::read(new.join("calibration/gpu.json")).unwrap(), b"{}");
        assert!(new.join("agent/runs/r1.stream.jsonl").is_file());
        assert!(!new.join("traces").exists(), "trace files stay where the store says they are");
        let s: Value = serde_json::from_str(&std::fs::read_to_string(new.join(SETTINGS)).unwrap()).unwrap();
        assert_eq!(s["storePath"], new.join(STORE).to_string_lossy().as_ref());
        assert_eq!(s["traceOutputDir"], new.join("traces").to_string_lossy().as_ref());
        assert_eq!(s["sourceRepo"], "D:/src/app");
        // nothing left half-copied; the old folder is byte for byte as it was
        assert!(snapshot(&new).iter().all(|(p, _)| !p.ends_with(".migrating")));
        assert_eq!(snapshot(&old), before);
        // the new folder has a store now: never again
        std::fs::write(new.join(STORE), b"newer").unwrap();
        assert_eq!(migrate_legacy(&old, &new, &old, &new).unwrap(), None);
        assert_eq!(std::fs::read(new.join(STORE)).unwrap(), b"newer");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn custom_paths_kept_and_nothing_to_do_without_an_old_store() {
        let root = tmp("custom");
        let (old, new) = (root.join("old"), root.join("new"));
        // no old folder at all
        assert_eq!(migrate_legacy(&old, &new, &old, &new).unwrap(), None);
        assert!(!new.exists());
        // settings only, with a custom store elsewhere: copied as is
        std::fs::create_dir_all(&old).unwrap();
        let text = r#"{"storePath": "E:/profiles/big.duckdb", "traceOutputDir": "E:/traces"}"#;
        std::fs::write(old.join(SETTINGS), text).unwrap();
        let m = migrate_legacy(&old, &new, &old, &new).unwrap().unwrap();
        assert!(!m.settings_rewritten);
        assert_eq!(m.copied, [new.join(SETTINGS)]);
        assert_eq!(std::fs::read_to_string(new.join(SETTINGS)).unwrap(), text);
        // the new folder has settings now: never again
        assert_eq!(migrate_legacy(&old, &new, &old, &new).unwrap(), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unparsable_settings_copied_verbatim() {
        let (old, new) = (Path::new("C:/a/old"), Path::new("C:/a/new"));
        assert_eq!(rewrite_settings("{ nope", old, new), ("{ nope".to_string(), false));
        let (t, ch) = rewrite_settings(r#"{"storePath": "c:\\A\\OLD\\profiles.duckdb"}"#, old, new);
        assert!(ch && t.contains("new"), "{t}");
    }
}
