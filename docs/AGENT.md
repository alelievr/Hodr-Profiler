# Agent: MCP server over the profile store + in-app Claude runner

Status: phase 1 (MCP server) built 2026-11-19; phase 2 (feature-3 tools, `report_insight` with checked
evidence, shader hotspots, the Claude Code runner in the app) built 2026-11-19; `shaders_in_flight` (20 tools;
the triage guide's step 5 tells the agent to check each resident shader before blaming one for a GPU-wide stall)
added 2026-11-20. Crates `crates/profile-mcp`
(library + binary `hodr-profiler-mcp`) and `src-tauri/src/agent.rs`. **The UI panel can be built from the
"Agent runner (phase 2)" section alone.**

## Rules the agent works by

- The analysis tools read the **normalised DuckDB store** only. No analysis tool talks to Nsight live: imports
  already did the chatty `ngfx-mcp` work, and every analysis tool answers in milliseconds. New data (captures,
  imports, analyses, metric loads) comes from the app's background jobs, which the capture and job tools start
  and follow (see "Capture and job tools").
- Triage top-down, NVIDIA's P3 method: frame → top passes by GPU time → top limiter per pass → stall
  breakdown → occupancy limiter → fix candidates with a headroom range. The `triage_guide` tool returns the
  playbook: the order of work, the warp-stall taxonomy groups, the headroom rule (`t_new ≥ t·(1−f)`, capped
  by the next limiter, always a range) and the evidence rule.
- **Every claim carries evidence.** Every tool result includes what is needed to cite it: trace id, frame
  (range), pass key and label, action id, time range in ns, metric name + key + unit, value, and a
  reliability flag.

## Architecture

```
            Claude Code CLI  (claude -p … --mcp-config …)
               │ streamable HTTP + bearer            │ stdio
   ┌───────────▼───────────────┐          ┌──────────▼─────────────────┐
   │ Hodr Profiler app (Tauri) │          │ hodr-profiler-mcp (binary) │
   │  src-tauri/src/mcp.rs     │          │  store opened READ-ONLY    │
   │  HttpServer 127.0.0.1:rnd │          │  (only when the app is     │
   │  Source = clone of app Db │          │   not running)             │
   └───────────┬───────────────┘          └──────────┬─────────────────┘
               └──────── profile_mcp::ProfileServer ──┘
                         tools.rs (SQL on store tables) · analysis.rs (feature-3 adapter)
```

- **One process owns the DuckDB file.** When the app runs, the agent must go through the app's HTTP
  endpoint; the stdio binary fails with a message saying so (DuckDB file lock).
- `ProfileServer` (rmcp `ServerHandler`, SDK `rmcp` **=3.11.0**, the official Rust MCP SDK) lists the tools
  and runs each call on the blocking pool with a **connection of its own** (`Source`): in the app a clone of
  the current `Db` (follows a store switch in Settings), in the binary a clone of the read-only connection.
- Tools run only their own `SELECT`s. There is no raw-SQL tool, so the app's read-write connection is safe.
- Queries are SQL in the crate against the store tables (schema v2+), not `store::Store` methods: `Store`
  cannot be built on a read-only connection today. A `Store::open_read_only` would let the tools reuse store
  methods (suggested follow-up).
- **HTTP transport** (`http.rs`): rmcp `StreamableHttpService` behind axum 0.8, bound to `127.0.0.1` on a
  random port, on its own 2-thread tokio runtime (independent of Tauri's). A bearer token (random 256-bit)
  is required on every request (401 otherwise); rmcp's default Host check also only accepts loopback hosts.
  Sessions: legacy session mode for clients on protocol versions before 2026-07-28, stateless after.
- **Endpoint file**: `%APPDATA%\com.hodr.profiler\mcp-endpoint.json` =
  `{url, token, pid, startedAtMs, mcpConfig}`. Written at start, removed on exit (only if still ours). A crash
  leaves it stale; check `pid`.
- **Selection** (`get_selection`): the UI pushes its selection with the Tauri command `set_mcp_selection`
  (`Selection` = `{traceId, frameStart, frameEnd, t0Ns, t1Ns, actionId, passKey, rangeId, markerId, apiEvent,
  metric, view}`, all optional; `null` clears). Tools default `trace` to the selected trace, else the latest.
- **App hook** (`src-tauri/src/mcp.rs`): `mcp::start(&backend, &data_dir)` in setup when
  `Settings.mcpServer` (default **true**, applies at the next start), `McpState::stop()` on exit, commands
  `get_mcp_config` (the CLI `--mcp-config` JSON) and `set_mcp_selection`. The endpoint is logged:
  `mcp: serving http://127.0.0.1:PORT/mcp`.

### Result conventions

- Compact JSON (one text content block), capped at **20 KB**: if a result is larger, its largest list is
  halved until it fits and a `truncated` field says which list and how to page.
- Units are in field names: `_ns` integer ns from trace start, `_us` µs (2 decimals), `_pct` percent,
  `_mb` MB/s. Metric values carry `unit` (`%`, `GB/s`, `Bytes`, …), rounded to 4 significant digits.
- Stats across frames: `{n, median, p10, p90, min, max, mean, cv_pct}`.
- Reliability: pass timing `reliable` ≥ 10 µs, `marginal` 5–10 µs, `noise` < 5 µs; metrics `ok` CV < 10%,
  `rough` 10–25%, `noise` > 25%, `noise_short_pass` when the pass is shorter than 2 PM sample intervals.
- Errors are tool results with `isError: true` and body `{error, message, hint?}` (codes:
  `invalid_arguments`, `unknown_trace`, `no_traces`, `no_frames`, `no_values`, `no_instances`, `not_found`,
  `analysis_not_available`, `store_unavailable`, `store_error`, `unknown_tool`).

## Tools

All take an optional `trace` (default: the app's selected trace, else the latest import) unless noted.
Schemas are strict (`additionalProperties: false`), inlined, with descriptions per field.

| Tool | Arguments | Returns |
| --- | --- | --- |
| `triage_guide` | – | The playbook text. |
| `list_traces` | `limit?, offset?` | Traces newest first: id, app, GPU, clocks, frames, actions, duration. |
| `trace_overview` | `trace?` | Clocks (+ `clocks_locked`), metric set, PM bandwidth / sample interval / warp sampling, frames (count, source, frame-time stats, slowest frame, frames with metrics), metric coverage end, frames with per-action values, queues (actions, time), markers / passes / API calls / pipelines (with debug names), foreign GPU contexts, metrics with data (`name, key, unit, per_action_values, series`), analysis state, warnings, notes. |
| `frame_summary` | `frame?` or `frame_start?, frame_end?`, `limit?` (12), `min_gap_us?` | Frame window + frame-time stats + slowest frame; per queue busy %, busy µs/frame, idle gaps; the 8 largest idle gaps with the actions before/after; top passes by median GPU time: `pass_key, label, queue, gpu_time_us{median,p10,p90}, pct_of_frame, frames, timing, typical{frame, action_id, t0_ns, t1_ns}, marker_path, actions_per_frame`. |
| `top_passes` | `frame_start?, frame_end?, sort_by? (time\|metric), metric?, limit? (20), offset?` | Same pass rows, ranked by time or by a metric's median; with `metric` each row has `metric{median,p10,p90,n,cv_pct,reliability}`. |
| `pass_stats` | `pass_key` or `pass_label`, `frame_start?, frame_end?, metrics?` (default: all with per-action values) | Pass (label, queue, marker path, pipeline debug name), `gpu_time` stats + reliability, per metric `stats`, `reliability`, `exact`, and instances to cite (typical / fastest / slowest / first 3: frame, action id, time range, µs). |
| `pass_frames` | `pass_key` or `pass_label`, frame range, `metrics?` (≤ 8), `sort?` (frame\|duration\|metric), `outliers_only?`, `offset?, limit?` (100, ≤ 500) | Per frame: frame, first action id, t0/t1, `gpu_time_ns`, Nsight's value per metric (`"pending"` = not fetched, never estimated; null when the pass has several actions in the frame), median / p90 and outlier flags (> p90 or > 1.5× median). |
| `query_range` | `t0_ns, t1_ns`, `include?` (actions, markers, ranges, api_events; default actions+markers), `limit?` (40), `offset?` | Per kind `{total, offset, items}`: actions (label, call, pass, pipeline, marker path, frame, times), markers (depth, parent), queue ranges (kind, name, debug name), timed API calls. |
| `metric_in_range` | `metric, t0_ns, t1_ns, buckets?` (0–64), `actions_limit?` (20) | Series: samples, overlap-weighted mean, min, max, peak and low sample windows; optional buckets `{t0_ns, t1_ns, min, mean, max}`; per-action values in the window with duration-weighted mean. Coverage note when the window passes the metric coverage end. |
| `api_calls` | `offset?, limit? (40)`, anchor `action_id?` / `range_id?` + `context?` (5), filters `function?` (substring), `call_type?`, `frame?` | Calls in call order: `pos, function, call_type, frame, queue_row, marker, action{id,label}, range{id,name}, t0_ns, t1_ns`; `total_matching`, `anchor_pos`, `next_offset`. |
| `compare_traces` | `trace_a, trace_b` (required), per-trace frame ranges, `limit?` (25), `min_delta_us?` | Frame-time delta; settings warnings (clocks, PM bandwidth, GPU); passes matched by label (repeated labels by order in frame) sorted by \|Δ\|: medians with p10–p90, `delta_us, delta_pct, noise_us, significant`, typical instance of each; unmatched passes. With `metrics?` (≤ 8) and `subs?`: per pass each metric's median per frame in A and B (Nsight's values), delta, delta %, `significant` (|delta| > half the wider p10-p90 spread, ≥ 3 frames each). |
| `pass_breakdown` | `pass_key`, frame range | Over the analysis window: `verdict {top_unit {name, pct_of_peak}, top_stall {type, group, pct_of_samples}, top_stall_cycles {metric, label, cycles, unit, pct_of_stall_cycles}, bound}` (throughput bound ≥ 80%, latency bound < 60%, else mixed); `stall_samples {samples, actions_analysed, mixed, low_confidence (< 200), shaders: [{shader_index, shader, stage, file, samples, low_confidence, reasons: [{type, short, type_index, group, samples, pct_of_samples, est_cycles}] (every reason), by_group_pct}], est_cycles_note}`; `cycles {unit ("cycles" / "cycles per SM"), sm_count, clock_mhz, elapsed_sm_cycles, issuing_cycles, stall_reasons [{metric, label, cycles {median, p10, p90, n, cv_pct}, pct_of_elapsed}], issue, math_pipes [{metric, label, kind (issued / active), busy_cycles, pct_of_elapsed, active_cycles, lanes, instructions}], pipes_note, how}` or `{available: false, note}` (analysed before the clock was read); `metrics {pipes, stalls (in cycles with `pct_of_stall_cycles`, or warps with `pct_of_stalled_warps`), memory, divergence, occupancy: [{name, key, unit, stats {median, p10, p90, n, cv_pct}, reliability}]}`; `frames {start, end, analysed}`; `gpu_time_us`; notes. |
| `action_stalls` | `action_id` | Action (label, frame, pass, t0/t1, µs), `analysed`, `samples`, `mixed`, `low_confidence`, shaders as above (with `est_cycles` from this action's own PM cycles), `stall_cycles {unit, clock_mhz, sm_count, issuing_cycles, reasons [{metric, label, cycles}], how}`; when not analysed a `note` says why (outside window / not shader work / partial). |
| `range_stall_cycles` | `t0_ns, t1_ns` | SM cycles of all work in the span from the PM series: `t0Ns, t1Ns, coveredNs, elapsedSmCycles, clockMhz, clockSource (series / median / none), smCount, perSm, cycleUnit, stalls [{metric, label, cycles}] (non-zero, Selected apart), issuingCycles, issue, pipes, smThroughputPct`, a coverage `note`, `pipes_note`, `how`. |
| `shaders_in_flight` | `t0_ns, t1_ns`, `limit?` (12, max 64) | Which shaders held the GPU's warp slots over the span (Nsight per-shader warp occupancy, analysis window only): `covered_ns`, `warp_slots_in_use_pct`, `resident_shaders`, `shaders [{shader_index, name (entry point), metric_name (with hash), stage, mean_pct_of_warp_slots, max_pct_of_warp_slots, mean_warps_per_sm, max_warps_per_sm, warp_slots_per_sm, present_us, present_pct_of_covered, mean_pct_while_present}]` largest share first, `truncated?`, a coverage `note`, `how`. No per-SM data exists: it says which shaders share the GPU, not where. Without occupancy data (analysed before schema v7) a note asks to re-run the analysis. |
| `raytracing_analysis` | `pass_key` / `pass_label` + frame range, or `t0_ns, t1_ns`, or neither (passes casting rays) | API and HW rays (count, per frame, per second), recast ratio, RT core busy %, Long Scoreboard / MIO Throttle (RTCore) cycles and share of stall cycles, RT shader-stage warps (inline RayQuery not included), L1TEX / SM context, `verdict` (provisional thresholds). Derived values carry `derived`. |
| `occupancy_limiter` | `pass_key`, frame range | `dominant_stage`, `warps {vtg, pixel, compute, unallocated, capacity, achieved_occupancy_pct}`, `resources [{resource: warps_per_sm \| registers \| shared_memory \| cta_slots, value, unit, utilisation_pct, implied_max_warps}]`, `limiter` (a resource or `inconclusive`), `confidence`, `reason`, `caveats`, `would_decide`. Analytic: capacity = active + unallocated warps; each resource implies max warps = active / utilisation; the smallest below capacity is the limiter, two within 10% → inconclusive, resident warps < 80% of it → work supply (inconclusive), ≥ 95% of capacity → warps_per_sm. Shared memory capacity assumed 100 KB/SM (Blackwell/Ada). |
| `shaders` | `pass_key?`, frame range | Shaders (of the pass when given), most samples first: `shader_index, name, stage, file` (Nsight `main_filename`), `pipelines` (debug names of the non-mixed actions it sampled in), `catalog_pipeline_indices`, `samples`, `actions_with_samples`, `low_confidence`, `hotspot_lines`. |
| `shader_hotspots` | `pass_key?` / `action_id?` / `shader_index?`, frame range, `limit?` (10, max 40) | Per shader (max 4) of the scope: `samples_in_window`, `samples_in_scope`, `lines_reported`, `window`, `lines [{file, line, text, samples, pct_of_shader, pct_of_all_samples, top_stalls [{type, group, pct_of_line}]}]` sorted by samples. Hotspots cover the whole analysis window, not only the pass. |
| `find_shader_source` | `shader_index?` / `entry_point?`, `stage?`, `limit?` (5, max 10) | Candidate source locations of a trace shader in the source repository: `candidates [{file, line (entry point definition), entry_point, stage (inferred), body_lines [a, b], confidence (high/medium/low), score, ambiguous?, evidence [..], resource_lines [{name, source_name, lines}]}]`, the shader (`source_kind`), `spirv_names`, `debug_info_files` (debug-info source paths of the trace mapped onto repo files, when the shader has them), a `note` (mapping by entry point, not line-exact) and, for SPIR-V-only shaders, `debug_info` (how to get line-exact hotspots). Needs a source repository (`source_repo_unavailable` with a hint to set it in Settings otherwise). See "Shader source mapping". |
| `get_selection` | – | The app's selection resolved to labels and time ranges (action, pass, range, marker, metric, frames); `available: false` in stdio mode. |
| `insights` | `trace?`, `pass_key?` / `pass_label?`, `run_id?`, `offset?, limit?` (20, ≤ 50) | Insights already recorded (newest first) with run mode, scope, evidence (claimed / actual), headroom, sourceRefs: read before a triage so findings are not repeated. |
| `report_insight` | insight (camelCase, see "Insights") | The only writing tool. `{accepted, stored, id?, insight}` or an `evidence_rejected` error listing every problem with the actual values (`details.problems[] {field, problem, claimed, actual, tolerance}`). Every `sourceRefs[]` is checked and stored with its `origin` (see "Insights"). Stores only in the app (HTTP); stdio validates and returns `stored: false`. |

Server `instructions` (sent at `initialize`) summarise the flow and point at `triage_guide`, which now also
documents the evidence kinds. Without an analysis (state `none`, or a pre-v3 store) the feature-3 tools return
`analysis_not_available` with a hint. `trace_overview.analysis` = `{state: none|partial|done, frames, t0_ns,
t1_ns, stall_analysed_actions, breakdown_metrics, hotspot_shaders, insights, note}`.

### Shader hotspots (analysis phase "hotspots", store schema v4)

`ingest::analyze_trace` ends with an optional phase **hotspots** (`AnalyzeOptions.hotspots`, default on): for
every shader with stall samples in the window (`store.shaders_with_samples`), two calls on the same range
(the analysis window as `{type: time_range, start_ns, end_ns}`, so the GTAPI range is set once):
`get_shader_profile query=performance kind=shader` (the shader's samples in the window, for "% of shader") and
`query=hotspots_shader source_type=source include_source_line_text=true limit=40`. Shaders already read for
the same window are skipped; 3 failing shaders in a row stop the phase with a trace warning.

Live response shape (OIT, 2026-11-19, recorded in `fixtures/mcp/oit_analyze.jsonl.gz`): `{available, count,
total (lines), records_truncated, sample_summary {total_sample_count, has_unattributed_perf}, range {time_range,
profiler_range_cache}, records: [{hotspot_index, shader_index, source_type, instance_index, function_scopes,
performance {sample_count, percent_of_total (of all samples in the range, not of the shader), stall_reasons
[{type_index, sample_count, percent_of_scope}], sass_counters {available: false}}, source_location {address,
file_index, file_name, line_number, source_line {text, tool, arguments}}}]}`. Records are not strictly ordered
by samples (the store sorts them). Shaders without source (SPV-only) return `count: 0`: ✱ the phase then asks
`source_type=intermediate` on the same range (cheap) and stores those lines, whose `file` is the module
("comp.10000.spv (faa5e3917b3fc3e4)") and `text` the SPIR-V disassembly (`%308 = OpFDiv %float %305 %307`).
The `shader_hotspots` tool marks such shaders `source_kind: "intermediate"` with a note to find the source by
the entry point name. ✱ rt_scene: every application shader has `source_file_count: 0`,
`intermediate_file_count: 1` (built without debug info), so all 22 sampled shaders get SPIR-V lines; the
entry points resolve in the source repository with `find_shader_source` (e.g. `gather_far` →
`shaders/post/dof/gather.compute:468`), generic ones (`frag`, `vert`, `main`) are ambiguous.
OIT: 5 shaders, 54 lines; `oitSpinlock.frag.glsl` top lines 135 (`}`), 87 (`if(old == 0u)`), 107 (`imageLoad(imgAbuffer…)`), each
~87–98% Long Scoreboard.

Store: tables `hotspot_shaders (shader_index, samples, total_lines, window)` and `shader_hotspots (shader_index,
rank, file, line, line_text, samples, pct_of_total, stalls JSON)`; `set_shader_hotspots`, `hotspot_shaders`,
`shader_hotspots(trace, shader?)` (→ `model::ShaderHotspots {shaderIndex, samples, totalLines, window…, lines:
[HotspotLine {rank, file, line, lineText, samples, pctOfShader, pctOfTotal, stalls}]}`), `shaders_with_samples`.

### Shader source mapping (`find_shader_source`, `crates/profile-mcp/src/source.rs`)

Shaders built without debug info carry no source in a GPU trace: their files are modules like
`comp.10000.spv (faa5e3917b3fc3e4)` and their hotspots are SPIR-V lines (`source_kind: "intermediate"`). The tool
maps such a shader to the application's source repository (`sourceRepo`):
- **Sources**: every shader file in the repo, found by extension: HLSL `.hlsl .hlsli .fx .fxh`; GLSL `.glsl .vert
  .frag .comp .geom .tesc .tese .mesh .task` and the ray-tracing stages `.rgen .rchit .rmiss .rahit .rint .rcall`;
  Slang `.slang`; WGSL `.wgsl`; Metal `.metal`; Unity / Unreal-style `.compute .raytrace .shader .usf .ush`; and
  `.graphics`. Build and VCS directories are skipped. No engine-specific registration file is parsed and no
  include folder is assumed.
- **Includes**: `#include "x"` and `#include <x>` resolve relative to the including file, then against each
  `shaderIncludeDirs` folder (setting; repo-relative or absolute inside the repo; empty by default), then the repo
  root.
- **Query**: the shader's entry point (catalog `name`; Nsight's de-duplicated names `vert_2` / `frag_1` fall back to
  `vert` / `frag` when only the base name exists), its stage, and the resource / type names of its SPIR-V hot lines
  (`%CameraData`, `%_ColorTexture`, `%in_var_POSITION_RWS` → semantic `POSITION_RWS`; numeric ids, scalar / vector /
  pointer / image type names, constants and builtins are dropped).
- **Candidates**: the functions defining the entry point. Each candidate's stage is inferred from the file extension
  and the attributes around the definition (`[numthreads]`, `[shader("…")]`, `SV_Target`, GLSL
  `layout(local_size_x…)`).
- **Ranking**: entry point definition + agreement of the inferred stage with the trace's stage, plus the share of
  SPIR-V names found (in the file counts fully, only via an `#include` less). `high` = a clear lead over the next
  candidate; candidates within 0.05 of the best are flagged `ambiguous`. `resource_lines` = the lines inside the
  entry function (brace-matched) using each name.
- **Debug-info paths**: when the trace has debug-info source paths (shaders built with debug info), hotspot files are
  real source paths; the tool also reports them mapped onto repo files by path suffix (`debug_info_files`), and the
  UI links them.
- **Cache**: one index per repo root (and include dirs), kept in memory: files are listed on every call and re-read
  when their mtime changes. First call on a mid-size engine repo ~0.5 s, then ~7 ms.
- **No source repository**: `find_shader_source` returns `source_repo_unavailable` with a hint to set it in Settings.

rt_scene replayed (`cargo run -p profile-mcp --release --example find_source -- <source repo>`; measured 2026-11-19
with an earlier ranking): `gather_far` → `shaders/post/dof/gather.compute:468` high (DOFGatherFar; `CameraData` 471,
`_ColorTexture` 478, `_FarColorTextureRW` 488/536), `uber_post` → `uber_post_effects.compute:29` high,
`gather_near` → `gather.compute:540`, `compute_coc_tiles` → `coc.compute:102`, `main` (resolve) →
`forward/resolve.compute:19` high (`_ColorTextureMS`) ahead of `vg_buffer/resolve.compute`; the generic `frag`
shaders rank `forward/render.graphics:41` first but tie with `vg_buffer/render.graphics:60` (same material /
env-map / varying names: `ambiguous`), sky box `frag` → `sky_box.graphics:26` (tied with forward).

**Line-exact hotspots need debug info.** Build the shaders with debug info embedded and optimisation unchanged:
DXC `-Zi -Qembed_debug` (keep `-O3`: the instruction stream is identical to the release build), glslang / glslc
`-g`, slangc `-g`. The SPIR-V then embeds the source (OpSource) with OpLine markers on the real files, flattened
kernels included (e.g. `gather_far` → `post/dof/gather.compute:468`; include paths can mix `\` and `/`). Turning on
debug markers and object names (without the validation layer) also labels the passes and names the shader modules.
Measured on scene_viewer, an app whose shaders are built with debug info: shader build +2 s, binaries ~9× larger.
DXC's `-fspv-debug=vulkan-with-source` was rejected: it changes the optimised code (+34% instructions on
`gather_far`). Captures without debug info have SPIR-V lines only: map them by entry point with
`find_shader_source`. This advice is the tools' `DEBUG_INFO_NOTE`.

## Capture and job tools (2026-12-03, `crates/profile-mcp/src/control.rs`)

Until now the MCP could only read traces someone had already imported in the UI. These tools let a terminal
Claude get new data itself. They go through the **running app** (`ProfileServer::with_app_control`,
`profile_mcp::AppControl`, implemented by `src-tauri/src/mcp.rs::AppJobs`): the app owns the store and the
job runner and spawns `ngfx-mcp`. The tools queue the same jobs as the UI's commands, so a job started here
shows in the UI's job list, and the UI opens the trace an import creates. The stdio binary has no app and
answers `app_not_running` (with a hint to use `--print-config`). The one exception is `trace_screenshot`.

| Tool | Arguments | Returns |
| --- | --- | --- |
| `collect_trace` | `executable` (absolute), `arguments?`, `working_dir?`, `trigger?` (frame \| submit \| timer, default frame), `trigger_value?` (100), `limit_frames?` (3) or `limit_submits?` (1 for submit triggers), `preset?` (timing \| metrics (default) \| shader_profiling), `metrics?`, `wait_s?` | `{job, request, note}`. The app launches the program under GPU Trace, captures, imports (`collect_verified` retakes an overflowing capture, and a launch whose 4 GiB PM buffer the driver refuses with 2 then 1 GiB), then queues the analysis. Defaults = the Collect dialog's. |
| `import_trace` | `path` (absolute `.ngfx-gputrace`), `metrics?`, `wait_s?` | `{job, already_imported_as?}` (a re-import makes a new trace). |
| `analyze_trace` | `trace?`, `frames?` or `t0_ns, t1_ns` and/or `frame_start, frame_end`, `wait_s?` | `{job, trace, estimate?}`. A covering queued / running analysis is returned instead (`analyze_trace_in`). |
| `estimate_analysis` | `trace?`, `t0_ns?` (0), `t1_ns?` (trace end), `budget_ms?` | `{trace, estimate {t0_ns, t1_ns, capped, frames, actions, value_calls, stall_actions, series_samples, occupancy_samples, estimated_s, requested_s}}`. |
| `load_metrics` | `trace?`, `metrics?` (≤ 64 catalog indices; none = every metric, the full load), `wait_s?` | `{job, trace, scope, load_status}`; `job: null` when nothing is left to load. |
| `job_status` | `job_id?`, `wait_s?`, `limit?` (20) | One job, or every queued / running job, then the recent finished ones: `{job_id, kind, label, state (queued \| running \| done \| error \| cancelled), phase, done, total, progress_pct, message, trace_id, error, window_*, queued/started/ended_at_ms, elapsed_s, follow_up_job (an import's analysis), next}`. |
| `cancel_job` | `job_id` | `{cancel_requested, job}` (waits up to 5 s for the job to stop). |
| `trace_screenshot` | `trace?`, `index?` (0), `full?` (false: the ~320 px thumbnail) | JSON (size, count) + an **image content block** (PNG). Reads the store, so it also works over stdio. In the app, a trace imported before schema v13 has its screenshots read from the file first. |

- `wait_s` (0–300, `MAX_WAIT_S`) blocks the call until the job finishes. Past that, the result says the job is
  still running, and the caller polls with `job_status(job_id, wait_s)`. A capture takes ≈ 40–60 s plus the
  import. An analysis of 100 frames takes minutes, so call `estimate_analysis` first.
- **Job log** (`src-tauri/src/joblog.rs`): `Backend::new` wraps the event emitter, so every `job-progress` /
  `job-done` also updates a per-job record. `enqueue` records queued jobs. Jobs with no event yet come from the
  queue or the metric loader. The log keeps 100 finished jobs. The follow-up analysis of a finished import or
  collect is linked by trace id.
- **Agent runs stay read-only.** The tools that start or stop work (`APP_ACTION_TOOLS`: collect, import,
  analyze, load_metrics, cancel_job) are refused (`not_allowed`) to calls carrying `X-Agent-Run`, and the runner
  adds them to `--disallowedTools`. `job_status`, `estimate_analysis` and `trace_screenshot` stay available to
  agent runs.
- Not exposed: deleting traces or insights, and changing settings.
- Tests: `crates/profile-mcp/tests/control.rs` (fake `AppControl`: validation, Collect-dialog defaults, wait cap,
  agent-run refusal, screenshot image outside the size cap, no-app errors) and `joblog.rs` unit tests.

## Using it from Claude Code in a terminal

Build: `cargo build -p profile-mcp --release` → `target\release\hodr-profiler-mcp.exe`.

**App closed** (stdio, store opened read-only; default store = `storePath` from the app's settings, else
`%APPDATA%\com.hodr.profiler\profiles.duckdb`):

```powershell
claude mcp add hodr-profiler -- <repo>\target\release\hodr-profiler-mcp.exe
# or an explicit store, source repository and include folders:
claude mcp add hodr-profiler -- <repo>\target\release\hodr-profiler-mcp.exe --store D:\profiles.duckdb `
  --source-repo C:\src\engine --include-dir shaders --include-dir third_party\shaders
```

`--source-repo <dir>` and the repeatable `--include-dir <dir>` default to `sourceRepo` / `shaderIncludeDirs` of the
app's `settings.json`.

**App running** (the app holds the file; use its HTTP endpoint — the port and token change at each start):

```powershell
hodr-profiler-mcp --print-config > $env:TEMP\hodr-profiler-mcp.json   # HTTP config from mcp-endpoint.json
claude --mcp-config $env:TEMP\hodr-profiler-mcp.json
```

`--print-config` prints the stdio config instead when no endpoint file exists (or with `--store`).
`hodr-profiler-mcp --list-tools` lists the tools. Logs go to stderr (`HODR_PROFILER_MCP_LOG=debug`; the old
`GPU_PROFILER_*` environment variable names are still read as deprecated fallbacks).

One-shot, non-interactive (what the live check ran):

```powershell
claude -p "Using the hodr-profiler MCP tools, give a short triage of the slowest pass in trace 1. Cite metric names, time ranges and values." `
  --mcp-config mcp.json --allowedTools "mcp__hodr-profiler__*" --output-format json
```

To try it without the app: `cargo run -p profile-mcp --example import_store -- <trace.ngfx-gputrace> <profiles.duckdb>`
imports a trace with the live `ngfx-mcp.exe` into a store file.

## Agent runner (phase 2): in-app Claude Code runs

`src-tauri/src/agent.rs`. The app runs the **installed Claude Code CLI** (`claude`, logged in through
claude.ai; no API key) against its own MCP server, read-only on the application's source repository
(`sourceRepo`), and streams progress to the UI. One run at a time per trace; several traces may run in parallel.
Without a source repository the agent still runs, from the trace only: its working directory is then an empty
folder under the app data dir, and the prompt tells it there is no source.

### Commands

| Command | Arguments | Returns |
| --- | --- | --- |
| `agent_status` | – | `AgentStatus {cliFound, cliPath, version, loggedIn, email?, authMethod?, loginInProgress, error?}` (runs `claude --version` and `claude auth status`, ~1–2 s: call it when the panel opens and while polling a login, not per frame). |
| `agent_login` | – | `()`. Spawns `claude auth login --claudeai` in a console window of its own (it opens the browser). Poll `agent_status` (e.g. every 2 s) until `loggedIn`; `loginInProgress` is true while that process lives. A second call while one runs is a no-op. |
| `agent_run` | `request: AgentRunRequest {traceId, mode, prompt?, passKey?, sessionId?, frameStart?, frameEnd?}` | `runId` (string) at once; progress arrives as `agent-event`. Errors (as strings) before start: MCP server off, unknown trace / pass, `why_slow` without `passKey`, `chat` without `prompt`, a run already active on the trace. |
| `agent_cancel` | `runId` | `()`. Kills the run's process tree; the run ends with an `error` event of kind `cancelled`. Unknown ids are ignored. |
| `list_insights` | `traceId` | `Insight[]`, oldest first. Source refs stored before the origin check get one here (file in `sourceRepo` → "repo", a shader file of the trace → "trace", else "unresolved"; the stored body is updated once). |
| `delete_insight` | `id` | `()`; error when no such id. Emits `insights-changed` {traceId}. |
| `list_agent_runs` | `traceId` | `AgentRunRecord[]`, newest first (see "Run journal"). |
| `get_agent_run_events` | `runId` | `AgentEvent[]` of a past run, re-parsed from its raw transcript: the same shape as the live events (run / trace / mode / pass on every event, `seq` 0…), plus an `insight` event after each accepted `report_insight` (from its full result), and a terminal `error` from the record when the transcript has none (cancelled, app closed). |

`mode` (snake_case):
- `explain_selection`: explain the user's selection; the agent calls `get_selection` (push it first with
  `set_mcp_selection`). `prompt` optional (extra instructions).
- `why_slow`: needs `passKey`; frame range = `frameStart/frameEnd`, else the selection's frames (same trace),
  else every frame. The prompt names the pass label and asks for the P3 steps + `report_insight`.
- `triage_frame`: `frame_summary` → up to 3 heaviest passes + large idle gaps, one insight each.
- `chat`: `prompt` required; the selection is available to the agent through `get_selection`.
- Follow-ups: pass the `sessionId` from an earlier run's events → `--resume <sessionId>` (same conversation,
  any mode; typically `chat`).

### Events: `agent-event`

```ts
{ runId: string; seq: number;           // 0, 1, 2… per run, in order
  traceId: number; mode: string;         // every event: the run's trace and mode ("why_slow", …)
  passKey?: number;                      // every event of a run that has a pass
  kind: "init" | "text" | "thinking" | "tool_use" | "tool_result" | "insight" | "done" | "error";
  sessionId?: string;                    // on init / assistant events / done: keep it for follow-ups
  text?: string;                         // text / thinking content; done: the final answer (markdown);
                                         // error: the message; insight: its title; init: the model
  toolName?: string;                     // tool_use: "pass_breakdown" (this app's tools without the
                                         // "mcp__hodr-profiler__" prefix), "Read", "Grep", "Glob"
  toolUseId?: string;                    // pairs tool_use ↔ tool_result
  toolInput?: object;                    // tool_use arguments (strings cut at 600 chars)
  resultPreview?: string;                // tool_result text, cut at 600 chars
  isError?: boolean;                     // tool_result (e.g. a rejected report_insight) / error
  insight?: Insight;                     // kind "insight": the stored insight (with id)
  costUsd?: number; durationMs?: number; numTurns?: number;   // done (and error when the CLI reported them)
  errorKind?: "auth" | "cli_not_found" | "budget" | "cancelled" | "cli" | "spawn";
  detail?: object }                      // init: {model, cwd, permissionMode, mcpServers [{name, status}],
                                         //        tools, version}; done/error: {subtype, stopReason, usage}
```

- Every run ends with exactly **one** `done` or `error`. After it, the run is gone (cancel is a no-op).
- `insight` is emitted when `report_insight` stores an insight during the run (the MCP server learns the run
  from the `X-Agent-Run` header of the run's MCP config). Rejected attempts show up only as `tool_result`
  with `isError: true` and the problems in `resultPreview`; the agent usually retries with the actual values.
- `errorKind`: `auth` = not logged in / expired (show "Log in" → `agent_login`); `cli_not_found` = install
  Claude Code or set `claudePath`; `budget` = `agentMaxBudgetUsd` reached; `cancelled`; `spawn` = the repo
  folder or the run files are missing; `cli` = anything else (message has the CLI's stderr tail).
- Unknown stream events (rate limits, hooks, new event types) are dropped; a non-JSON stdout line comes as
  `text`.
- A second event, **`insights-changed`** `{traceId}`, fires whenever an insight is stored (also from a
  terminal `claude` using the app's endpoint): refresh `list_insights`.
- The UI routes events by `traceId` as they arrive (no hold for runs it did not start: a run started elsewhere,
  e.g. auto-triage, gets a "Background run (…)" header from its `mode`).
- Raw transcripts are kept in `<app data>/agent/runs/<runId>.stream.jsonl`; `get_agent_run_events` re-parses them.
  The per-run MCP config (it holds the bearer token) is deleted when the run ends.

### Run journal (store schema v6, table `agent_runs`)

The runner journals every run through `AgentRunner::set_journal` (the app: `Backend::save_agent_run`): once at the
start (status "running") and once at the terminal event. `AgentRunRecord {runId, traceId, mode, prompt?, passKey?,
passLabel?, frameStart?, frameEnd?, sessionId?, resumedSession? (the session a follow-up continued), model?,
startedAtMs, endedAtMs?, costUsd?, durationMs?, numTurns?, status: running | done | error | cancelled | interrupted,
errorKind?, insights}`; `list_agent_runs` reports a stored "running" run that is not active as "interrupted" (the app
stopped). Store API: `save_agent_run` (insert or replace by run id), `agent_runs(trace)` (newest first),
`agent_run(id)`; `delete_trace` removes a trace's runs.

UI (Conversation tab): "Past runs" (collapsed) lists the trace's runs with mode, prompt, time, status, cost,
duration, insights. "Open" restores the run's conversation (every run of its session chain, following
`sessionId` / `resumedSession`, oldest first) in place of the current transcript; the next message resumes that
session (`--resume`).

### Insights

`report_insight` arguments = the stored `Insight` minus the server-filled fields (all camelCase):

```ts
Insight {
  id: number; runId?: string; createdAtMs: number;              // filled by the app
  title: string; finding: string;
  category: "memory_latency" | "memory_throughput" | "shared_memory_mio" | "alu_execution" | "warp_sync"
          | "front_end" | "occupancy" | "frame" | "idle_gap" | "sync";
  severity: "info" | "low" | "medium" | "high";
  scope: { traceId: number; passKey?: number; actionId?: number;
           frameRange?: {start: number; end: number}; timeRange?: {t0Ns: number; t1Ns: number} };
  evidence: Evidence[];                                         // 1–12
  headroom?: { conservativePct: number; optimisticPct: number; rationale: string; boundPct?: number };
  confidence: "low" | "medium" | "high";
  fixCandidates: string[];
  sourceRefs: { file: string /* repo-relative, "/" */; line?: number; note: string;
                origin: "repo" | "trace" | "unresolved"; lineText?: string /* origin trace: the hot line's text */ }[];
  docCitation?: string }
Evidence { kind: "pass_time" | "metric" | "stall" | "occupancy" | "gap"; metric?: string; passKey?: number;
           actionId?: number; shaderIndex?: number; t0Ns?: number; t1Ns?: number;
           frames?: {start: number; end: number}; value: number; unit: string;
           actual?: number; tolerance?: number }                // actual/tolerance: filled by the server
```

Click targets for the UI: `scope.passKey` / `actionId` / `timeRange` / `frameRange` select in the timeline;
each evidence row carries its own pass / action / time range / frames (defaults from the scope).

**Validation** (`crates/profile-mcp/src/insight.rs`); every problem is reported at once:
- ids: `traceId` must be a complete trace; `passKey` / `actionId` must exist; frame ranges inside the trace;
  time ranges inside the trace duration. Unknown ids reject.
- each evidence is **recomputed from the store**:
  - `pass_time`: `actionId` → its duration; `passKey` (+ frames) → median per-frame GPU time of the pass. Units
    ns / us / ms, or `%` = % of the median frame time.
  - `metric` / `occupancy`: metric by name / counter id / key; `actionId` → the action's value; `passKey` → the
    pass's median across frames of the duration-weighted per-frame values (as `pass_stats`); `t0Ns..t1Ns` →
    duration-weighted per-action mean, else the series mean.
  - `stall`: stall type name / short name ("Long Scoreboard", "LGSB") or taxonomy group ("memory_latency");
    unit `%` (of shader-profiler samples) or `samples`; scope action / pass (+ frames) / actions starting in
    `t0Ns..t1Ns`; `shaderIndex` = one shader, else all shaders summed. A metric starting with "Stalled on" is
    checked as the PM metric instead.
  - ✱ unit `cycles` (2026-11-20): a `metric` "Stalled on R", the Issue stage or a math pipe is recomputed as
    the cycles `pass_breakdown.cycles` (median per frame), `action_stalls.stall_cycles` or
    `range_stall_cycles` (`t0Ns..t1Ns`) report; a `stall` type is the PM cycles of that type over the scope's
    stall-analysed actions, or with `shaderIndex` that shader's `est_cycles`.
  - `gap`: `t0Ns..t1Ns` must be idle on some queue (no action overlapping beyond max(2%, 1 µs)); value = the
    idle interval's length around its midpoint (ns / us / ms).
  - accepted when |claimed − actual| ≤ max(**2%** of actual, the **p10–p90 spread** across frames when frames
    are aggregated, a rounding floor: 0.1 for %, 10 ns for times). Otherwise rejected with the actual value,
    the basis ("pass 2 median GPU time per frame over frames 0..=2 (n=3)") and alternatives (p10, p90, mean,
    per-shader shares).
- `headroom`: 0 ≤ conservative ≤ optimistic ≤ 100 and a rationale; `optimisticPct` ≤ bound + 1 pt where the
  bound = min(sum of the cited stall `%` evidence (t_new ≥ t·(1−f)), 100 − the pass's busiest unit's % of peak
  (next-limiter cap: SM / issue / pipes / L1TEX / L2 / VRAM throughput)) when computable; `boundPct` records it.
- `sourceRefs[].file` must be repo-relative (no drive / leading `/` / `..`); backslashes become `/`. Each reference
  is then checked (`source::check_source_ref`): **"repo"** when `sourceRepo/file` exists and `line` ≤ its line
  count (a line past the end rejects); else **"trace"** when it names a shader file the trace knows (Nsight
  `main_filename` or a hotspot file, by file name, e.g. `oitSpinlock.frag.glsl` or `comp.10000.spv (…)`) and, with
  a line, one of its stored hot lines (the file is normalised to the trace's name and `lineText` stored); otherwise
  rejected with similar repo file names ("did you mean"). Without a configured repo, unknown files are stored as
  **"unresolved"**. The repo comes from the app's `sourceRepo` setting on every call; the stdio binary takes
  `--source-repo <dir>`, else `sourceRepo` of the app's settings file.
- UI: a VS Code link only for origin "repo"; "from trace" + the stored line text for "trace"; "unresolved" dimmed.
- Stored only by the in-app HTTP server (table `insights`, schema v4, with `runId` and `createdAtMs`);
  the stdio binary returns the validated insight with `stored: false`. Store API: `insert_insight`,
  `insights(trace)`, `insight(id)`, `delete_insight(id)`; `delete_trace` removes a trace's insights.

### Settings (new fields, `settings.json` / `get_settings` / `set_settings`)

| Field | Default | Meaning |
| --- | --- | --- |
| `sourceRepo` | none (empty) | The application's source repository: the CLI's working directory (read-only) and the root `find_shader_source` searches. Set it in the Claude panel's settings. Empty = the agent works from the trace only. |
| `shaderIncludeDirs` | `[]` | Extra `#include` search folders for `find_shader_source` (repo-relative, or absolute inside the repo), tried after the including file's folder and before the repo root. |
| `autoTriage` | `false` | Run `triage_frame` after every successful analysis (events arrive like any run; no UI action needed to start it). |
| `claudePath` | `null` | Explicit `claude` executable; `null` = `PATH`, then `%USERPROFILE%\.local\bin\claude.exe`. Validated as a file. |
| `agentModel` | `null` | `--model` (e.g. `sonnet`, `opus`); `null` = the CLI's default. |
| `agentMaxBudgetUsd` | `1.0` | `--max-budget-usd` per run (0 < x ≤ 100). |

### How a run is spawned

```
claude -p --output-format stream-json --verbose
       --restricted --tools Read,Grep,Glob
       --allowedTools Read,Grep,Glob,mcp__hodr-profiler__*
       --disallowedTools Bash,PowerShell,Edit,Write,MultiEdit,NotebookEdit,WebFetch,WebSearch,Task,Agent
       --permission-mode dontAsk --permission-prompts none
       --strict-mcp-config --mcp-config <app data>/agent/runs/<runId>.mcp.json
       --append-system-prompt-file <app data>/agent/runs/system-prompt.md
       [--model M] --max-budget-usd B [--resume <sessionId>]
       (prompt on stdin; cwd = sourceRepo, or an empty folder under the app data dir when none is set)
```

- **Read-only**: `--tools` limits the built-in tools to Read / Grep / Glob (verified: the init event lists only
  `Glob, Grep, Read` plus this server's tools); `--restricted` ignores user / project / local settings (so no
  user hooks or extra permissions) and confines the file tools to the working directory; `dontAsk` +
  `--permission-prompts none` deny anything not pre-approved without prompting. No `--dangerously-*` flag.
- `--strict-mcp-config`: only this app's server; its config adds the header `X-Agent-Run: <runId>`.
- The prompt goes through stdin (no command-line length / quoting limits); the system prompt (P3 order,
  evidence rule, headroom rule, `report_insight` for every finding, read-only, cite repo `file:line`, say when
  the code is not in the repo or that there is no source repository, ≤ ~200 words) through a file.
- Windows: the child runs without a console window, in a job object of its own nested in the app's job:
  cancel terminates the whole tree, and quitting the app kills it.
- Before a run the UI should check `agent_status` (`cliFound`, `loggedIn`); a run started while logged out
  ends with `error` kind `auth`.

## Tests and budgets

- `cargo test -p profile-mcp`: unit tests (stats, rounding, size cap), tool-level tests on the OIT fixture
  replayed into an in-memory store (cross-checked against `store::Store` pass stats, envelopes and
  `find_api_event`), an rmcp client round trip over stdio against the binary (initialize → tools/list →
  trace_overview / frame_summary / an error result), and an HTTP round trip (401 without / with a wrong
  token, initialize, session, tools/call, endpoint file lifecycle, the `X-Agent-Run` header reaching the
  insight sink). `tests/analysis.rs`: pass_breakdown / action_stalls / occupancy_limiter / shaders /
  shader_hotspots on the analysed OIT store, `report_insight` accept / reject / headroom-cap / unknown-id /
  path cases, and the store round trip of insights.
- `cargo test -p hodr-profiler`: `agent.rs` unit tests (read-only argument list, MCP config with the run
  header, mode prompts, stream-json parsing incl. the recorded live run `fixtures/agent/why_slow_oit.stream.jsonl`)
  and `tests/agent_runner.rs` (custom harness: the test binary re-runs itself as a fake `claude`; event
  mapping, cancel kills the tree and yields `cancelled`, auth / crash / missing-CLI errors, `agent_status`).
- Perf: `cargo test -p profile-mcp --release --test perf -- --ignored --nocapture` on a 100k-action store
  (500 frames × 200 actions, 10k markers, 7 metrics × 100k exact values, 2 × 100k samples, 300k API events).
  Budget: every tool < 50 ms warm.

### Measured (2026-11-19, release, RTX 5090 dev box, warm median of 7, includes the per-call connection clone)

| Tool (100k-action store) | ms | | Tool | ms |
| --- | ---: | --- | --- | ---: |
| list_traces | 1.6 | | query_range (1 frame, all kinds) | 16.9 |
| trace_overview | 15.8 | | metric_in_range (whole trace, 32 buckets) | 25.1 |
| frame_summary (500 frames) | 41.4 | | metric_in_range (1 frame) | 8.9 |
| frame_summary (1 frame) | 15.4 | | api_calls (offset 150k / anchored / filtered) | 5.3 / 6.1 / 6.8 |
| top_passes by time | 25.4 | | compare_traces | 34.9 |
| top_passes by metric | 43.1 | | get_selection | 4.1 |
| pass_stats (7 metrics, 500 frames) | 14.8 | | triage_guide | 0.0 |

frame_summary computes busy time and idle gaps in one ordered Arrow scan (two window queries cost 90 ms),
and typical instances are looked up only for the passes shown.

## Live check (OIT trace, Claude Code 2.1.319)

The OIT trace imported with the live `ngfx-mcp.exe` (0.45 s), then
`claude -p "Using the hodr-profiler MCP tools, give a short triage of the slowest pass in trace 1. …"` with the
stdio binary: 25–29 s, 7–9 turns, about $0.25–0.30 per run. Calls: trace_overview → frame_summary → triage_guide →
pass_stats(pass 2) → metric_in_range(SM Issue Stage Throughput / SM Throughput over action 8's
[805632, 1229375] ns, 4 buckets) (→ pass_breakdown, which returned analysis_not_available). Every result was 1–4 KB.

Answer quality: correct and well cited. It found LockColor (`InterlockColor` pipeline) at 423.74 µs median (p10–p90
419.29–424.05, 55.9% of the frame). It cited every throughput metric at about 10–11% of peak, so latency-bound,
not throughput-bound, with the instances' time ranges. It flagged the interlock serialisation hypothesis as
unconfirmed, because no stall data exists yet. It refused to give a headroom number without the stall
breakdown. It also found the 654.63 µs GPU-idle gap in frame 2 ([1375838, 2030463] ns) as the real reason
frame 2 is slow.

Gaps it hit:
- No warp-stall data (feature 3), which is the evidence it needed to confirm the hypothesis.
- No shader names/sources linked to the pipeline (later: the source repository + `shader_hotspots`).
- It read CS Register Allocation = 0 on a graphics draw correctly, but the tools do not say which metrics
  apply to which shader stage.

## Live run: in-app runner (phase 2, 2026-11-19, Claude Code 2.1.319, default model)

`cargo run -p hodr-profiler --example agent_live -- --mode why_slow --pass LockColor --budget 1.0` (the OIT
import + analysis fixtures replayed into a store, the app's HTTP MCP server with an insight sink, the real
`AgentRunner`). Result: `done`, **$0.43, 38 s, 10 turns, 9 tool calls** (pass_stats, pass_breakdown,
occupancy_limiter, shader_hotspots, Glob + Grep on the repo, 3 × report_insight).

- Insights stored (2): "LockColor OIT spinlock draw is memory-latency bound on A-buffer image loads/atomics
  (86.8% Long Scoreboard)" (memory_latency, high; evidence pass time 423.74 µs, Long Scoreboard 86.8% on shader
  0, VidL2 60.01%, SM 10.62%, L1TEX hit 18.47%; headroom 15–39%, under the 40% next-limiter cap) and "LockColor
  runs at 37% warp occupancy, limited by work supply rather than registers or shared memory" (occupancy, low;
  marked inconclusive with the capture that would decide it).
- One rejection: the occupancy insight first cited "Unallocated Warps in Active SMs", which has no values for
  pass 2 in the window; the agent dropped that evidence and resubmitted.
- Hot lines cited from `shader_hotspots` (oitSpinlock.frag.glsl lines 87 / 93 / 107 / 135). The agent grepped
  the configured source repository (a different engine), found that the shader and the `InterlockColor` pipeline
  are not in it (the OIT trace is a Vulkan sample), and said so rather than inventing file:line references.

## Live run: source refs on rt_scene (2026-11-19, release app, Claude Code 2.1.319, claude-opus-5-5)

"Why is #26 vkCmdDispatch slow?" (rt_scene, `gather_far`, frames 0–499) from the Claude panel of the release
build, source repo = the engine's checkout. Result: `done`, **$0.50, 41.4 s, 10 turns, 9 tool calls**: pass_stats,
pass_breakdown, occupancy_limiter, shader_hotspots, **find_shader_source(shader 20)**, Read gather.compute, Grep,
2 × report_insight. No rejection.

- "DOF gather_far (pass 26) latency-bound on dependent texture fetch chains per tap" (memory_latency, high, conf
  medium; Long Scoreboard 34.4% on shader 20, L1TEX 41.2% / hit 98.3%, texture latency 144.5 cycles, SM 66.7%;
  headroom 10–30%, bound 33.3%). Refs, all `origin: "repo"`: `shaders/post/dof/gather.compute`
  468 (entry point), 374 (`load_far_tap` dependent fetches), 221 (`sample_layer_color` fallback Load).
- "gather_far: XU (transcendental/convert) pipe at 57.6% is the next limiter" (alu_execution, medium; headroom
  3–15%, bound 16.7%). Refs `gather.compute` 513 and 228, `origin: "repo"`.
- Both summaries say the mapping is by entry point, not line-exact. The run journal holds the run (`list_agent_runs`:
  done, session id, $0.50, 2 insights, pass 26); `get_agent_run_events` re-parses 23 events (init, 9 tool_use /
  tool_result, 2 insight, text, done) carrying trace / mode; reopening it from "Past runs" after Clear restores
  the transcript and enables the follow-up composer.
