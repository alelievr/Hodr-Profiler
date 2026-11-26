//! User settings, persisted as JSON (`settings.json` in the app config dir).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Mirrors `Settings` in `src/api/types.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    /// Explicit `ngfx-mcp.exe`; `None` = auto-locate (`NGFX_MCP_EXE`, then the newest Nsight Graphics).
    #[serde(default)]
    pub ngfx_mcp_exe: Option<String>,
    /// DuckDB profile store.
    pub store_path: String,
    /// Where live collection writes `.ngfx-gputrace` files.
    pub trace_output_dir: String,
    /// Serve the agent's MCP tools on 127.0.0.1 while the app runs (applies at the next start).
    #[serde(default = "default_true")]
    pub mcp_server: bool,
    /// Source repository of the profiled application, which the agent may read (its working
    /// directory) and shaders are mapped to. Empty = none configured (the default).
    #[serde(default)]
    pub source_repo: String,
    /// Shader include folders of the source repository (repo-relative, or absolute inside it), searched
    /// after the including file's folder when `find_shader_source` resolves `#include`s.
    #[serde(default)]
    pub shader_include_dirs: Vec<String>,
    /// Run the agent's `triage_frame` after every completed analysis.
    #[serde(default)]
    pub auto_triage: bool,
    /// Explicit `claude` executable; `None` = `PATH`, then `~/.local/bin`.
    #[serde(default)]
    pub claude_path: Option<String>,
    /// `claude --model` (alias or full name); `None` = the CLI's default.
    #[serde(default)]
    pub agent_model: Option<String>,
    /// `claude --max-budget-usd` per run.
    #[serde(default = "default_budget")]
    pub agent_max_budget_usd: f64,
}

fn default_true() -> bool {
    true
}

/// Default spend cap per agent run, USD.
pub const DEFAULT_AGENT_BUDGET_USD: f64 = 1.0;

fn default_budget() -> f64 {
    DEFAULT_AGENT_BUDGET_USD
}

/// On-disk form: every field optional so a partial or older file still loads.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SettingsFile {
    ngfx_mcp_exe: Option<String>,
    store_path: Option<String>,
    trace_output_dir: Option<String>,
    mcp_server: Option<bool>,
    source_repo: Option<String>,
    shader_include_dirs: Option<Vec<String>>,
    auto_triage: Option<bool>,
    claude_path: Option<String>,
    agent_model: Option<String>,
    agent_max_budget_usd: Option<f64>,
}

impl Settings {
    /// Defaults under the app data dir: `profiles.duckdb` and `traces/`.
    pub fn defaults(app_data_dir: &Path) -> Self {
        Self {
            ngfx_mcp_exe: None,
            store_path: app_data_dir.join("profiles.duckdb").to_string_lossy().into_owned(),
            trace_output_dir: app_data_dir.join("traces").to_string_lossy().into_owned(),
            mcp_server: true,
            source_repo: String::new(),
            shader_include_dirs: Vec::new(),
            auto_triage: false,
            claude_path: None,
            agent_model: None,
            agent_max_budget_usd: DEFAULT_AGENT_BUDGET_USD,
        }
    }

    /// Load `file`, filling missing or invalid fields from `defaults`. Never fails: a missing or
    /// unreadable file gives the defaults (logged).
    pub fn load(file: &Path, defaults: Settings) -> Self {
        let text = match std::fs::read_to_string(file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return defaults,
            Err(e) => {
                log::warn!("settings: cannot read {}: {e}; using defaults", file.display());
                return defaults;
            }
        };
        let f: SettingsFile = match serde_json::from_str(&text) {
            Ok(f) => f,
            Err(e) => {
                log::warn!("settings: cannot parse {}: {e}; using defaults", file.display());
                return defaults;
            }
        };
        Self {
            ngfx_mcp_exe: non_empty(f.ngfx_mcp_exe),
            store_path: non_empty(f.store_path).unwrap_or(defaults.store_path),
            trace_output_dir: non_empty(f.trace_output_dir).unwrap_or(defaults.trace_output_dir),
            mcp_server: f.mcp_server.unwrap_or(defaults.mcp_server),
            source_repo: non_empty(f.source_repo).unwrap_or(defaults.source_repo),
            shader_include_dirs: f.shader_include_dirs.unwrap_or(defaults.shader_include_dirs),
            auto_triage: f.auto_triage.unwrap_or(defaults.auto_triage),
            claude_path: non_empty(f.claude_path),
            agent_model: non_empty(f.agent_model),
            agent_max_budget_usd: f
                .agent_max_budget_usd
                .filter(|b| b.is_finite() && *b > 0.0)
                .unwrap_or(defaults.agent_max_budget_usd),
        }
        .normalized()
    }

    /// Write atomically (temp file + rename).
    pub fn save(&self, file: &Path) -> std::io::Result<()> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = file.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, file)
    }

    /// Trim strings; empty `ngfxMcpExe` means auto-locate.
    pub fn normalized(mut self) -> Self {
        self.ngfx_mcp_exe = non_empty(self.ngfx_mcp_exe);
        self.claude_path = non_empty(self.claude_path);
        self.agent_model = non_empty(self.agent_model);
        self.source_repo = self.source_repo.trim().to_string();
        self.shader_include_dirs = self.shader_include_dirs.iter().map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).collect();
        self.store_path = self.store_path.trim().to_string();
        self.trace_output_dir = self.trace_output_dir.trim().to_string();
        self
    }

    /// Reject settings that cannot work, with a message for the user.
    pub fn validate(&self) -> Result<(), String> {
        if self.store_path.is_empty() {
            return Err("Store path must not be empty.".into());
        }
        if self.trace_output_dir.is_empty() {
            return Err("Trace output folder must not be empty.".into());
        }
        if let Some(exe) = &self.ngfx_mcp_exe {
            if !Path::new(exe).is_file() {
                return Err(format!("ngfx-mcp.exe not found at {exe}. Leave the field empty to auto-locate it."));
            }
        }
        if let Some(exe) = &self.claude_path {
            if !Path::new(exe).is_file() {
                return Err(format!("claude not found at {exe}. Leave the field empty to find it on PATH."));
            }
        }
        if !(self.agent_max_budget_usd.is_finite() && self.agent_max_budget_usd > 0.0 && self.agent_max_budget_usd <= 100.0) {
            return Err("Agent budget per run must be between 0 and 100 USD.".into());
        }
        Ok(())
    }

    /// The source repository, when one is configured.
    pub fn source_repo_path(&self) -> Option<PathBuf> {
        Some(PathBuf::from(&self.source_repo)).filter(|p| !p.as_os_str().is_empty())
    }

    pub fn ngfx_exe_path(&self) -> Option<PathBuf> {
        self.ngfx_mcp_exe.as_ref().map(PathBuf::from)
    }
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hodr-profiler-settings-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn defaults_and_roundtrip() {
        let dir = tmp("rt");
        let d = Settings::defaults(&dir);
        assert!(d.store_path.ends_with("profiles.duckdb"));
        assert!(d.trace_output_dir.ends_with("traces"));
        let file = dir.join("settings.json");
        assert_eq!(Settings::load(&file, d.clone()), d);
        let s = Settings { ngfx_mcp_exe: Some("C:/x/ngfx-mcp.exe".into()), source_repo: "C:/src/engine".into(), shader_include_dirs: vec!["shaders/include".into()], ..d.clone() };
        s.save(&file).unwrap();
        assert_eq!(Settings::load(&file, d), s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_and_broken_files_fall_back() {
        let dir = tmp("partial");
        std::fs::create_dir_all(&dir).unwrap();
        let d = Settings::defaults(&dir);
        let file = dir.join("settings.json");
        std::fs::write(&file, r#"{"traceOutputDir": "D:/t", "ngfxMcpExe": "  "}"#).unwrap();
        let s = Settings::load(&file, d.clone());
        assert_eq!(s.trace_output_dir, "D:/t");
        assert_eq!(s.store_path, d.store_path);
        assert_eq!(s.ngfx_mcp_exe, None);
        std::fs::write(&file, "{ nope").unwrap();
        assert_eq!(Settings::load(&file, d.clone()), d);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validation() {
        let d = Settings::defaults(Path::new("C:/data"));
        assert!(d.validate().is_ok());
        // no source repository until the user sets one
        assert!(d.source_repo.is_empty() && d.source_repo_path().is_none() && d.shader_include_dirs.is_empty());
        assert!(Settings { store_path: String::new(), ..d.clone() }.validate().is_err());
        let e = Settings { ngfx_mcp_exe: Some("Z:/missing/ngfx-mcp.exe".into()), ..d }.validate().unwrap_err();
        assert!(e.contains("not found"));
    }
}
