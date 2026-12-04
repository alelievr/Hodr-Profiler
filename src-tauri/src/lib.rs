//! Hodr Profiler desktop app: Tauri commands over the DuckDB profile store, plus a background job
//! runner that imports and collects GPU traces through Nsight Graphics' `ngfx-mcp.exe`.
//!
//! Threading: the main thread only runs the window event loop. Commands are async; store reads run on
//! Tauri's blocking pool (each on a pooled DuckDB connection), jobs on one dedicated worker thread.

pub mod agent;
pub mod backend;
pub mod commands;
pub mod db;
pub mod idle_atomics;
pub mod joblog;
pub mod jobs;
pub mod logger;
pub mod mcp;
pub mod metric_loader;
pub mod migrate;
pub mod screenshots;
pub mod settings;
pub mod winjob;

use std::sync::Arc;
use std::time::Duration;

use tauri::{Emitter as _, Manager, RunEvent};

use crate::backend::Backend;
use crate::db::DbSlot;
use crate::jobs::{Emitter, JobEvent};
use crate::settings::Settings;

/// How long quitting waits for a running job to stop (and its ngfx-mcp to be killed).
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            let config_dir = app.path().app_config_dir()?;
            let log_path = logger::init(&data_dir.join("logs"));
            log::info!("Hodr Profiler {} starting; log {:?}", env!("CARGO_PKG_VERSION"), log_path);
            if std::env::var_os("HODR_PROFILER_LOG").is_none() && std::env::var_os("GPU_PROFILER_LOG").is_some() {
                log::warn!("GPU_PROFILER_LOG is deprecated: set HODR_PROFILER_LOG instead");
            }
            winjob::kill_children_on_exit();

            // first start after the rename: copy the store and settings of the old app-data folder
            if let (Some(old_data), Some(old_config)) = (migrate::legacy_sibling(&data_dir), migrate::legacy_sibling(&config_dir)) {
                match migrate::migrate_legacy(&old_data, &data_dir, &old_config, &config_dir) {
                    Ok(Some(m)) => log::info!(
                        "migrated from {} (copied, the old folder is untouched; trace files stay where they are): {} files{}: {:?}",
                        old_data.display(),
                        m.copied.len(),
                        if m.settings_rewritten { ", settings paths moved to the new folder" } else { "" },
                        m.copied
                    ),
                    Ok(None) => {}
                    Err(e) => log::error!("migration from {} failed: {e}; starting with a new store", old_data.display()),
                }
            }

            // memory calibrations beyond the built-in ones (docs/MEMORY_ANALYSIS.md): <app data>/calibration and
            // HODR_PROFILER_CALIBRATION_DIR, result files of tools/mem-calibration
            let mut cal_dirs = vec![data_dir.join("calibration")];
            if let Some(d) = profile_mcp::env_var_compat("HODR_PROFILER_CALIBRATION_DIR", "GPU_PROFILER_CALIBRATION_DIR") {
                cal_dirs.push(std::path::PathBuf::from(d));
            }
            for d in cal_dirs.iter().filter(|d| d.is_dir()) {
                let (n, errors) = model::register_calibration_dir(d);
                log::info!("memory calibrations: {n} from {}", d.display());
                for e in errors {
                    log::warn!("memory calibration: {e}");
                }
            }

            let settings_file = config_dir.join("settings.json");
            let mut settings = Settings::load(&settings_file, Settings::defaults(&data_dir));
            // HODR_PROFILER_STORE: open another store for this run (tests, screenshots on a store copy); not saved
            if let Some(p) = profile_mcp::env_var_compat("HODR_PROFILER_STORE", "GPU_PROFILER_STORE") {
                settings.store_path = std::path::PathBuf::from(p).to_string_lossy().into_owned();
                log::info!("store path from HODR_PROFILER_STORE: {}", settings.store_path);
            }
            log::info!("settings ({}): {settings:?}", settings_file.display());

            let handle = app.handle().clone();
            let emit: Emitter = Arc::new(move |ev| {
                let r = match &ev {
                    JobEvent::Progress(p) => handle.emit("job-progress", p),
                    JobEvent::Done(d) => handle.emit("job-done", d),
                };
                if let Err(e) = r {
                    log::warn!("emit {ev:?}: {e}");
                }
            });
            let backend = Backend::new(DbSlot::opening(), settings, Some(settings_file), jobs::stdio_factory(), emit);
            // Open DuckDB off the main thread; commands wait for it.
            {
                let b = Arc::clone(&backend);
                std::thread::Builder::new().name("store-open".into()).spawn(move || {
                    b.open_store();
                    b.resume_metric_loads();
                })?;
            }
            backend.start_worker()?;

            // Agent: runner (events to the UI), insight sink for the MCP server, auto-triage hook.
            let h = app.handle().clone();
            let runner = agent::AgentRunner::new(
                Arc::new(move |e| {
                    if let Err(err) = h.emit("agent-event", &e) {
                        log::warn!("emit agent-event: {err}");
                    }
                }),
                data_dir.join("agent"),
            );
            // every run is journaled in the store (its raw transcript stays in data_dir/agent/runs)
            {
                let b = Arc::clone(&backend);
                runner.set_journal(Some(Arc::new(move |r: &model::AgentRunRecord| {
                    if let Err(e) = b.save_agent_run(r) {
                        log::warn!("agent: run {} not journaled: {e}", r.run_id);
                    }
                })));
            }
            let sink = agent::insight_sink(&backend, &runner, app.handle().clone());
            let mcp_state = mcp::start(&backend, &data_dir, Some(sink));
            agent::install_auto_triage(&backend, &runner, mcp_state.config(), mcp_state.selection().clone());
            app.manage(agent::AgentState::new(runner));
            app.manage(mcp_state);
            app.manage(backend);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_traces,
            commands::get_trace_detail,
            commands::get_actions_packed,
            commands::get_ranges_packed,
            commands::get_api_events,
            commands::find_api_event,
            commands::get_series,
            commands::get_pass_stats,
            commands::get_pass_frames,
            commands::import_trace,
            commands::collect_trace,
            commands::analyze_trace,
            commands::estimate_analysis,
            commands::get_categories,
            commands::get_stall_types,
            commands::get_stall_scale,
            commands::get_range_stall_cycles,
            commands::get_memory_analysis,
            idle_atomics::get_atomics_analysis,
            idle_atomics::get_gpu_activity,
            commands::get_pass_breakdown,
            commands::get_action_stalls,
            commands::get_occupancy_shaders,
            commands::get_shader_breakdown,
            commands::get_shader_lines,
            commands::open_source_location,
            commands::get_action_stall_bars,
            commands::get_stall_colors,
            commands::get_category_lanes,
            commands::load_all_metrics,
            commands::get_metric_catalog,
            commands::get_metric_views,
            commands::get_metric_lanes,
            commands::get_metric_pass_stats,
            commands::get_metric_pass_frames,
            commands::request_metric_window,
            commands::request_metric_buckets,
            commands::request_exact_values,
            commands::load_metric_samples,
            commands::set_metric_focus,
            commands::get_metric_load_status,
            commands::cancel_job,
            commands::delete_trace,
            screenshots::ensure_trace_screenshots,
            screenshots::get_trace_screenshot,
            screenshots::show_trace_in_folder,
            commands::get_settings,
            commands::set_settings,
            mcp::get_mcp_config,
            mcp::set_mcp_selection,
            agent::agent_status,
            agent::agent_login,
            agent::agent_run,
            agent::agent_cancel,
            agent::list_insights,
            agent::delete_insight,
            agent::list_agent_runs,
            agent::get_agent_run_events,
        ])
        .build(tauri::generate_context!());
    let app = match app {
        Ok(a) => a,
        Err(e) => {
            log::error!("cannot start: {e}");
            eprintln!("Hodr Profiler cannot start: {e}");
            std::process::exit(1);
        }
    };
    app.run(|handle, event| {
        if let RunEvent::Exit = event {
            log::info!("exiting");
            if let Some(a) = handle.try_state::<agent::AgentState>() {
                a.runner.cancel_all();
            }
            if let Some(m) = handle.try_state::<mcp::McpState>() {
                m.stop();
            }
            if let Some(b) = handle.try_state::<Arc<Backend>>() {
                b.shutdown(SHUTDOWN_WAIT);
            }
            log::logger().flush();
        }
    });
}
