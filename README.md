# Hodr Profiler

A desktop GPU trace profiler for NVIDIA GPUs (Tauri 2 + Rust + TypeScript). It collects and imports
NVIDIA Nsight Graphics GPU Trace captures through Nsight's MCP server (`ngfx-mcp`), stores them in a local
DuckDB file and shows a fast GPU timeline with per-pass statistics across frames: every PM metric in layout
views, warp-stall and pipe breakdowns in cycles, shaders in flight, hot source lines, memory, atomics, ray
tracing and GPU idle analyses. An MCP server over the store and an in-app Claude Code runner let an agent
triage a trace with checked evidence and map shaders back to your source repository.

![Hodr Profiler: GPU timeline with per-pass statistics across 300 frames](docs/images/screenshot.png)

## Prerequisites

- Windows with an NVIDIA GPU (the measured numbers in `docs/` are from an RTX 5090).
- **Nsight Graphics ≥ 2026.4** with `ngfx-mcp.exe`, and driver ≥ 620. The newest installed Nsight is picked;
  set `NGFX_MCP_EXE` to override.
- **Rust ≥ 1.90** (`rustup update stable`), MSVC target. Tauri 2.12 needs 1.90; an older toolchain stops
  with a "requires rustc 1.90" error.
- **Visual Studio Build Tools** with the "Desktop development with C++" workload (MSVC and a Windows SDK).
  Tauri links with it and DuckDB's bundled C++ sources are compiled with it; the first build takes several
  minutes.
- **Node.js ≥ 22.18** (with npm). Vite 8 needs ≥ 22.12, and `npm test` runs `.ts` files directly, which needs
  22.18. `npm install` refuses an older Node (`engine-strict` in `.npmrc`).
- WebView2 runtime (shipped with Windows 11; on Windows 10 install it from Microsoft).
- Optional, for the agent: the Claude Code CLI (`claude`), logged in.

## Build and run

```powershell
npm install
npm run tauri dev      # development build with hot reload
npm run tauri build    # release build -> target\release\hodr-profiler.exe
```

The MCP stdio binary for use from a terminal: `cargo build -p profile-mcp --release` →
`target\release\hodr-profiler-mcp.exe` (see docs/AGENT.md).

## Tests

```powershell
npm test                                  # UI state self-tests
node src/timeline/tests/pure.test.ts      # timeline pure-function tests
cargo test -p <crate>                     # model, ngfx-client, store, ingest, profile-mcp, hodr-profiler
```

`tools/mem-calibration` is a separate Cargo workspace, built and run from its own folder.

## Data and configuration

- App data: `%APPDATA%\com.hodr.profiler\` (store `profiles.duckdb`, `settings.json`, `calibration\`,
  `mcp-endpoint.json`, log `hodr-profiler.log`). On first start, a store from the legacy
  `%APPDATA%\com.gpuprofiler.app\` folder is copied over (the old folder is left untouched).
- Agent settings (Claude panel → Settings): `sourceRepo` (the application's source repository; empty by default,
  the agent then works from the trace only) and `shaderIncludeDirs` (extra `#include` folders).
- Environment: `HODR_PROFILER_STORE` (open another store for one run), `HODR_PROFILER_LOG` (log level),
  `HODR_PROFILER_MCP_LOG` (MCP binary log level), `HODR_PROFILER_CALIBRATION_DIR` (extra memory calibrations).
  The old `GPU_PROFILER_*` names are still read as deprecated fallbacks.

## Documentation

- [docs/CONTRACT.md](docs/CONTRACT.md): architecture, crate ownership, Nsight facts, store, commands, budgets.
- [docs/AGENT.md](docs/AGENT.md): MCP server tools, shader source mapping, in-app Claude runner.
- [docs/FEATURE3_PASS_BREAKDOWN.md](docs/FEATURE3_PASS_BREAKDOWN.md): stall / pipe breakdown and the analysis job.
- [docs/ALL_METRICS.md](docs/ALL_METRICS.md): all-metrics loading, views, Nsight-exact values.
- [docs/MEMORY_ANALYSIS.md](docs/MEMORY_ANALYSIS.md), [docs/GPU_IDLE_AND_ATOMICS.md](docs/GPU_IDLE_AND_ATOMICS.md):
  memory, idle-gap and atomics analyses.
- [tools/mem-calibration/README.md](tools/mem-calibration/README.md): per-GPU memory latency / bandwidth calibration.
- [docs/ROADMAP.md](docs/ROADMAP.md): work queue and done log.
