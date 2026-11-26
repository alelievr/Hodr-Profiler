//! `hodr-profiler-mcp`: the Hodr Profiler MCP server over stdio, on the profile store opened read-only.
//! For Claude Code in a terminal when the app is not running (while it runs, the app holds the
//! DuckDB file; use its HTTP endpoint, see `--print-config`).
//!
//!   hodr-profiler-mcp [--store <profiles.duckdb>]     serve MCP on stdin/stdout
//!   hodr-profiler-mcp --print-config [--store <path>] print `claude --mcp-config` JSON (the running
//!                                                      app's HTTP endpoint if any, else this binary)
//!   hodr-profiler-mcp --list-tools                     print the tool names and exit
//!   --source-repo <dir>                                source repo for source checks / find_shader_source
//!                                                      (default: `sourceRepo` of the app's settings.json)
//!   --include-dir <dir>                                shader include folder (repeatable; default:
//!                                                      `shaderIncludeDirs` of the app's settings.json)
//!
//! Store: `--store`, else `HODR_PROFILER_STORE`, else the app's. Logs go to stderr (stdout carries the
//! protocol). `HODR_PROFILER_MCP_LOG=debug` for more.

use std::io::Write as _;
use std::path::PathBuf;

use profile_mcp::{ProfileServer, SelectionHandle, Source};

struct StderrLog(log::LevelFilter);

impl log::Log for StderrLog {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.level() <= self.0 && !m.target().starts_with("rmcp")
    }
    fn log(&self, r: &log::Record<'_>) {
        if self.enabled(r.metadata()) {
            let _ = writeln!(std::io::stderr(), "hodr-profiler-mcp {} {}", r.level(), r.args());
        }
    }
    fn flush(&self) {}
}

/// The app's settings file, when there is one.
fn app_settings() -> Option<serde_json::Value> {
    let dir = profile_mcp::app_data_dir()?;
    serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).ok()?).ok()
}

/// `sourceRepo` of the app's settings file, when set.
fn settings_source_repo(v: &serde_json::Value) -> Option<PathBuf> {
    v.get("sourceRepo").and_then(|s| s.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from)
}

/// `shaderIncludeDirs` of the app's settings file.
fn settings_include_dirs(v: &serde_json::Value) -> Vec<String> {
    v.get("shaderIncludeDirs").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|s| s.as_str()).map(str::to_string).collect()).unwrap_or_default()
}

fn usage() -> ! {
    eprintln!("usage: hodr-profiler-mcp [--store <profiles.duckdb>] [--source-repo <dir>] [--include-dir <dir>]... [--print-config | --list-tools]");
    std::process::exit(2);
}

fn main() {
    let level_var = std::env::var("HODR_PROFILER_MCP_LOG").or_else(|_| std::env::var("GPU_PROFILER_MCP_LOG"));
    let level = match level_var.as_deref() {
        Ok("debug") => log::LevelFilter::Debug,
        Ok("warn") => log::LevelFilter::Warn,
        _ => log::LevelFilter::Info,
    };
    let logger: &'static StderrLog = Box::leak(Box::new(StderrLog(level)));
    if log::set_logger(logger).is_ok() {
        log::set_max_level(level);
    }

    if std::env::var_os("HODR_PROFILER_MCP_LOG").is_none() && std::env::var_os("GPU_PROFILER_MCP_LOG").is_some() {
        log::warn!("GPU_PROFILER_MCP_LOG is deprecated: set HODR_PROFILER_MCP_LOG instead");
    }
    let mut store: Option<PathBuf> = profile_mcp::env_var_compat("HODR_PROFILER_STORE", "GPU_PROFILER_STORE").map(PathBuf::from);
    let mut include_dirs: Vec<String> = Vec::new();
    let (mut print_config, mut list_tools) = (false, false);
    let mut source_repo: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--store" => store = Some(args.next().map(PathBuf::from).unwrap_or_else(|| usage())),
            "--source-repo" => source_repo = Some(args.next().map(PathBuf::from).unwrap_or_else(|| usage())),
            "--include-dir" => include_dirs.push(args.next().unwrap_or_else(|| usage())),
            "--print-config" => print_config = true,
            "--list-tools" => list_tools = true,
            "-h" | "--help" => usage(),
            _ => usage(),
        }
    }
    if list_tools {
        for n in profile_mcp::tool_names() {
            println!("{n}");
        }
        return;
    }
    let explicit_store = store.is_some();
    let store = store.or_else(profile_mcp::default_store_path);

    if print_config {
        let endpoint = profile_mcp::app_data_dir().and_then(|d| profile_mcp::read_endpoint(&profile_mcp::endpoint_file_in(&d)));
        let cfg = match endpoint {
            Some(ep) if !explicit_store => {
                eprintln!("the app advertises {} (pid {}); this config is valid while it runs", ep.url, ep.pid);
                ep.mcp_config
            }
            _ => {
                let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("hodr-profiler-mcp"));
                profile_mcp::mcp_config_stdio(&exe, store.as_deref())
            }
        };
        println!("{}", serde_json::to_string_pretty(&cfg).unwrap_or_default());
        return;
    }

    let Some(store) = store else {
        eprintln!("hodr-profiler-mcp: no store path (pass --store or set HODR_PROFILER_STORE)");
        std::process::exit(2);
    };
    let source = match Source::open_read_only(&store) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("hodr-profiler-mcp: {e}");
            std::process::exit(1);
        }
    };
    log::info!("serving {} over stdio (read-only)", store.display());
    let settings = app_settings();
    let repo = source_repo.or_else(|| settings.as_ref().and_then(settings_source_repo));
    if include_dirs.is_empty() {
        include_dirs = settings.as_ref().map(settings_include_dirs).unwrap_or_default();
    }
    match &repo {
        Some(r) => log::info!("source repo {} (include folders: {include_dirs:?})", r.display()),
        None => log::info!("no source repo (--source-repo): source refs are not checked against a repository"),
    }
    let server = ProfileServer::new(source, SelectionHandle::default()).with_source_repo(move || repo.clone()).with_include_dirs(move || include_dirs.clone());
    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("hodr-profiler-mcp: runtime: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = rt.block_on(profile_mcp::serve_stdio(server)) {
        eprintln!("hodr-profiler-mcp: {e}");
        std::process::exit(1);
    }
}
