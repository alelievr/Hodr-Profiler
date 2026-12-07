# Hodr Profiler — build contract

Desktop app (Tauri 2) that collects and imports NVIDIA GPU Trace data through Nsight Graphics' MCP server
(`ngfx-mcp.exe`, Native profile), stores it in DuckDB, and shows a fast timeline with per-pass statistics
across frames.

**The overriding requirement is responsiveness.** The UI never waits on the MCP or on a slow query:
ingest runs once, in a background job, into the local store; the UI reads only from the store, through
async commands; pan/zoom never goes through React or IPC.

## Layout and ownership

| Path | What | Notes |
| --- | --- | --- |
| `crates/model` | Shared types (the contract in code) | Change only with the UI mirror `src/api/types.ts` |
| `crates/ngfx-client` | Native-profile MCP client, `McpCall` trait, fixture record/replay | |
| `crates/store` | DuckDB schema, writes, all read queries | |
| `crates/ingest` | MCP → store import and live collect | Depends on the two above |
| `src-tauri` | Tauri app: commands, job runner, settings | |
| `src/api` | TS types mirror, typed command wrappers, browser mock | |
| `src/timeline` | GPU timeline renderer (WebGPU + Canvas2D overlay) | No React inside the render loop |
| `src/panels`, `src/App.tsx`, `src/state` | App shell, panels, state | |
| `fixtures/mcp` | Recorded MCP sessions (jsonl) for tests | Produced by ngfx-client's recorder |

Rules for everyone: stay in your paths; add Rust deps only to your own crate's `Cargo.toml`; no new npm
deps without a clear need (the UI shell owner owns `package.json`); `cargo test` and `npm run build` must
pass for your part; no `unwrap()` on data from the MCP or the store in non-test code.

## Performance budgets (RTX 5090 dev box)

| Operation | Budget |
| --- | --- |
| Timeline pan/zoom, 100k actions + 8 metric lanes, 4K window | < 8 ms per frame (60 fps with margin) |
| `get_actions_packed`, 100k actions | < 30 ms |
| `get_series` envelope, 100k samples → 2,000 buckets | < 20 ms |
| `get_pass_stats`, 500 frames × 34 passes × 7 metrics | < 50 ms |
| `get_metric_lanes`, one view group (≤ 40 lanes) → 3,200 buckets | < 40 ms over 43k samples; < 15 ms over a 10 ms window |
| `get_metric_pass_stats`, one view's columns × 34 passes, 100 frames | < 50 ms |
| Nsight values of the selected pass (one view's columns × 100 frames), workers open | < 1 s (measured 0.47 s for 7 columns, 0.24 s for 1 lane) |
| Nsight values of every pass × one view's columns (≈ 24k–41k values), workers open | < 15 s (measured 6.8 s for 23,800 values with 2 workers) |
| `request_exact_values` round trip (plans or replaces the queued exact work; nothing missing: no load started) | < 20 ms (measured median 1.8–2.2 ms, max 14.7 ms) |
| Selecting a pass → its row and Selected range statistics are Nsight's values (release app, trace 6, 2 workers) | warm < 1.5 s (measured 0.81–1.06 s, 16 columns + charted lane × 100 frames); cached 3–6 ms; cold ≈ worker start + 1 s (measured 8.8 s) |
| `get_memory_analysis`, a pass over a few frames or a ≤ 10 ms range | < 30 ms (measured 15–22 ms) |
| `get_memory_analysis`, a pass over all frames or the whole trace (43k samples × ≈ 60 series) | < 150 ms (measured 97–100 ms) |
| `get_atomics_analysis`, a pass over a few frames or a ≤ 10 ms range | < 30 ms (measured 6–13 ms) |
| `get_atomics_analysis`, a pass over all frames or the whole trace (43k samples × 19 series) | < 100 ms (measured 37–45 ms) |
| `get_gpu_activity`, whole trace (43k samples × 6 engines, 3,400 actions, 300 submits), first call | < 60 ms (measured 17–27 ms, 156 KB JSON) |
| `get_gpu_activity`, repeat call (cached per trace / engine-series state) | < 15 ms (signature query ≈ 6 ms) |
| GPU idle totals of a range in the UI (from the cached columns) | < 1 ms |
| Any UI interaction → visual feedback | < 16 ms (results may stream in after) |

## Nsight facts the code must respect (measured in Phase 0, 2026-11-19)

- `ngfx-mcp.exe` lives at `C:\Program Files\NVIDIA Corporation\Nsight Graphics <ver>\host\windows-desktop-nomad-x64\`.
  Needs version ≥ 2026.4 and driver ≥ 620. Pick the newest installed; `NGFX_MCP_EXE` env overrides.
- Launch: `ngfx-mcp.exe --profile native --transport stdio --tool-discovery flat-detailed --log-level warning`.
  Newline-delimited JSON-RPC 2.0 on stdin/stdout.
- Every request's `params` must carry
  `"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {"elicitation": {"form": {}}}, "io.modelcontextprotocol/clientInfo": {"name": "hodr-profiler", "version": "0.1"}}`.
  No `initialize` handshake is needed. Requests without it are rejected.
- Tool call: `{"jsonrpc":"2.0","id":N,"method":"tools/call","params":{"_meta":…,"name":…,"arguments":{…}}}`.
  Result payload = `result.structuredContent`, else JSON in `result.content[*].text`.
  Tool errors come as `result.isError` or a payload with `error_code` (+ `message`).
- `graphics_debugging_replay.go_online` (and possibly others) return `result.resultType == "input_required"` with
  `inputRequests: {key: {params: {message, requestedSchema}}}` and `requestState`. Answer by re-calling the
  same tool with extra params `inputResponses: {key: {"action":"accept","content":{<bool props>: true}}}` and the
  same `requestState`. Also answer any server→client request (`elicitation/create`) instead of hanging.
- Trace ids returned by `gpu_trace.open_trace` die with the server process.
- List queries take `limit` (max 10000, default 500) and `offset`; payload has `total`, `records`,
  `records_truncated`. Page until `offset >= total`.
- `get_timeline_events query=markers` on a queue without markers fails with `gpu_trace_gtapi_failed`
  (`gt_result` 4): treat as "no markers".
- Most list queries need `device_index`; queue queries also `queue_index`. Wrong shapes fail with RPC -32602
  "Value does not satisfy the schema combinator".
- Settings (`get_trace_info query=info_tables`, then `info_table_entries`) carry "GPU Clocks" ("Locked to Base"),
  "Metric Set", "Warp State Sampling Interval". Notifications carry "Sample duration = 6086ns; …" and warnings
  such as "Some periodic sampling data was dropped…" (metrics stop part-way) and "…samples merged…".
- PM buffer: Nsight allocates min(`pm_bandwidth_limit` × `duration_ms`, 4294.9 MB) ("GPU PMA Buffer Size (MB)" in
  the notifications) and fills it at about 0.8 × the bandwidth limit for the whole GPU timeline. `duration_ms` only
  sizes the buffer; it does **not** stop the trace (the frame / submit limit does). At 16000 MB/s 4 GiB holds about
  0.27–0.34 s of GPU time (rt_scene: ~110–135 frames), at 4000 MB/s about 1.35 s. A trace that overflows has no
  metrics after that point, so collections go through `ingest::collect_verified`: on the dropped-samples warning it
  measures the coverage (`sample_timings` last row vs `trace_time_range`), deletes the file and recaptures with the
  limit × coverage × 0.85, failing after 3 captures rather than importing a trace with missing metrics.
- ✱ **Refused PM buffer** (2026-12-06, RTX 5090, driver 621.47, Nsight 2026.4.1). The driver can refuse the 4 GiB
  buffer, and the capture then fails once the target has connected. The ngfx CLI prints "TARGET ERROR: GPU Performance
  Counters unavailable. Please close any existing GPU profiling sessions, or enable access to GPU performance
  counters." (an NVIDIA forum report shows `NV_ERR_NO_MEMORY` from `NVB0CC_CTRL_CMD_INTERNAL_ALLOC_PMA_STREAM` behind
  it). Through ngfx-mcp, `launch_session` fails after ≈ 26 s with the tool error `error_code:
  "gpu_trace_session_target_failed"`, "Periodic sampler: GPU BeginSession failed status=NVPA_STATUS_ERROR". It depends
  on the app: on the same machine within minutes, the DoF benchmark (Vulkan, 1080p) was refused 4294.9 MB and captured at
  2160 MB, while Nsight's vk_order_independent_transparency sample captured at 4294.9 MB. With the ngfx CLI, the
  benchmark failed at 4294.9 MB on every attempt across two reboots and a driver reinstall, and captured at 2400 MB
  (16000 MB/s × 150 ms) and 600 MB (2000 MB/s × 300 ms). Why 4 GiB worked for it until 2026-12-04 is unknown.
  `collect` therefore takes the buffer size in MB (`duration_ms` = size / bandwidth, rounded up, 30–10000), and
  `collect_verified` tries `PM_BUFFER_STEPS_MB` in turn (4295, 2147, 1074 MB: 4295, 2160 and 1088 MB at 16000 MB/s)
  while the launch fails that way (or carries "GPU Performance Counters unavailable"), each retry on a fresh ngfx-mcp
  (`McpCall::restart`: the process crashed with 0xc0000005 on the launch after a failed one). The accepted size is
  remembered for the rest of the process, so later collections start there; a capture below 4 GiB gets a collect
  note with its size and the GPU time it holds. When every size fails, the error names the causes: the driver refusing
  even the smallest buffer, another GPU profiling session holding the counters, or restricted counter access (NVIDIA
  Control Panel, Developer, Manage GPU Performance Counters). The dropped-samples recaptures use the accepted size; a
  refused launch is not one of their 3 captures.
- ✱ **Debug layers under ngfx-mcp**: launched by `launch_session`, the DoF benchmark with `--profiling-debug` (Vulkan
  validation layer on) crashes in `vulkan-1.dll` (0xc0000409) within 4 s, at any buffer size, with the console hidden
  or not; ngfx-mcp then answers `gpu_trace_session_connection_failed` ("Timed out connecting to the GPU Trace target.",
  or "Failed to connect to the GPU Trace target. Last TPS connection result: GenericFailure") after its 60 s
  `connection_timeout_ms`. The ngfx CLI captures the same command line. Not a buffer failure: no
  smaller-buffer retry.
- Actions: `get_timeline_events query=queue_ranges kind=actions` → `{action_index, name "vkCmdDispatch (15)",
  time_range {start_ns,end_ns,duration_ns}, raw_time_range, batch_count, in_frame_index}`.
- Frames: `get_timeline_structure query=frames`. Headless apps (no present) have none → detect frames by the
  smallest period P at which the action base-name sequence repeats (≤ 2% mismatches).
- Metric catalog: `get_metric_catalog query=metrics limit=1000` → records `{metric_index, name, base_id,
  category, description, sub_metrics:[{full_id, has_samples, max_value, …}]}`.
- Series: `get_metric_data query=samples metric_index sub_metric_index offset limit` → records
  `{sample_index, time_range, value, value_type}`; 10k samples ≈ 1.8 s per page.
- Exact per-action value: `get_metric_data query=value metric_index sub_metric_index range_selector:{type:
  "queue_range", device_index, queue_index, queue_range_kind:"actions", queue_range_index}` → `{value|null,
  value_type}`; ≈ 0.6 ms per call. Null beyond metric coverage. The overlap-weighted mean of the series over the
  action range matches it within 0.05 for most actions but not all.
- Context ranges (interference): `get_timeline_structure query=context_ranges` → GPU contexts with process
  name and pid over time.
- Live collect: `gpu_trace.launch_session` with `mode: "collect"`, `executable`, `arguments`, `working_dir`,
  `output_dir`, `output_file`, `trace_configuration: {architectures:[{architecture:"Blackwell GB20x",
  real_time_shader_profiler:true, pm_bandwidth_limit, allocated_hes_buffer_memory_kb:10000}], trigger:{type,
  frame|submit|delay_ms}, limit_frames|limit_submits, duration_ms 30–10000}`. `duration_ms` is the PM buffer size over
  the bandwidth ("Refused PM buffer" above). Returns `path`, `warnings`, effective `trace_configuration`. Takes
  40–60 s. `real_time_shader_profiler` is forced on by the metric set.
- Never collect at 32000 MB/s (unstable). Presets: timing = 4000, metrics = 16000, shader profiling = 16000 + every
  shader-profiling option ("Shader profiling preset" below).
- ✱ **No bulk path for samples** (checked 2026-11-20, docs/ALL_METRICS.md "Bulk paths checked").
  - `get_metric_data query=samples` (one sub-metric per call, `limit` ≤ 10,000) is the only documented source of
    a GPU Trace's PM series. It costs 0.2–0.5 ms per sample whatever the page size.
  - Requests pipelined on one ngfx-mcp process are served one after another.
  - `ngfx.exe --auto-export` and the Workflow profile's `metrics` entity hold only whole-trace aggregates (718
    values, equal to `query=value` over the trace).
  - CLI equivalent of the Metrics preset: `ngfx.exe --activity "GPU Trace Profiler" --exe <exe> --dir <dir>
    --args "<args>" --output-dir <dir> --start-after-submits 2000 --limit-to-submits 300 --max-duration-ms 10000
    --architecture "Blackwell GB20x" --metric-set-name "Top-Level Triage" --real-time-shader-profiler
    --pm-bandwidth-limit 16000 --allocated-hes-buffer-memory-kb 10000`. It captures in 36.5 s; the report
    (REPRO_INFO) shows a hardware event buffer of 5000 kB.
  - A first run from Git Bash, with `--platform "Windows (x86_64)"` added, hung for 3 minutes without launching
    the app. The run from PowerShell without `--platform` worked. Which of the two caused the hang was not
    isolated.

## ngfx-client

```rust
pub struct StdioClient;                      // implements McpCall
impl StdioClient {
    pub fn locate_exe() -> Result<PathBuf>;
    pub fn spawn(exe: Option<&Path>) -> Result<Self>;          // kills the child on Drop
    pub fn set_timeout(&mut self, ms: u64);                    // per call; collect needs ≥ 300 s
    pub fn set_cancel(&mut self, flag: Arc<AtomicBool>);       // checked while waiting
}
pub fn call_paged(mcp: &mut dyn McpCall, tool: &str, args: Value, page: u32) -> Result<Vec<Value>>;
pub struct Recorder<T: McpCall>;   // wraps a client, appends {"tool","args","response"|"error"} lines to a jsonl
pub struct Replayer;               // implements McpCall from a jsonl; matches tool + args with any "trace_id"
                                   // value normalised; returns the recorded error when one was recorded
```
Typed helpers are optional; ingest may work on `Value`. Fixtures: record full import-shaped sessions for
`C:/traces/long16000.ngfx-gputrace`
(headless rt_scene, 17,000 actions, no frames, 134 frames of metrics) and
`C:/traces/vk_order_independent_transparency.ngfx-gputrace`
(presenting app, 3 frames, 27 debug markers). Keep fixtures small enough for git (trim series pages and
value calls to what the ingest tests need, or gzip them).

## store (DuckDB)

One database file (default `%APPDATA%\com.hodr.profiler\profiles.duckdb`, the folder named after the Tauri identifier;
`storePath` in settings overrides it); every table keyed by `trace_id`.

**First-start migration** (`src-tauri/src/migrate.rs`). If the app-data folder has no store and no settings yet
and the legacy `%APPDATA%\com.gpuprofiler.app` folder has a store or settings, the app **copies** the store (with its
`.wal`), `settings.json`, the `calibration/` folder and the agent transcripts (`agent/runs/`) into
`%APPDATA%\com.hodr.profiler\`, and rewrites the copied settings' `storePath` / `traceOutputDir` where they pointed
at the old folder's defaults (custom paths are kept). Each file is copied under a temporary name and renamed, so an
interrupted copy leaves nothing half-written. The old folder is never written, moved or deleted. Trace files are not
moved (the store records their absolute paths); new collects write to the new folder's traces directory. The result
is logged. Until the app has run once, `hodr-profiler-mcp` falls back to the legacy store.
Tables: `traces, frames, queues, markers, actions, passes, contexts, metrics, samples(trace_id, metric_index,
sub_index, start_ns, end_ns, value), action_values(trace_id, action_id, metric_index, sub_index, value, exact)`.

```rust
impl Store {
    pub fn open(path: &Path) -> Result<Self>;  pub fn open_in_memory() -> Result<Self>;
    pub fn try_clone(&self) -> Result<Self>;   // second connection for the ingest thread
    // writes (ingest), batched with the Appender API
    pub fn create_trace(&mut self, meta: &TraceMeta) -> Result<TraceId>;   // meta.id ignored
    pub fn update_trace_meta(&mut self, meta: &TraceMeta) -> Result<()>;
    pub fn insert_frames(&mut self, id: TraceId, v: &[Frame]) -> Result<()>;
    // … insert_queues, insert_markers, insert_actions, insert_passes, insert_contexts, insert_metrics
    pub fn insert_samples(&mut self, id: TraceId, key: MetricKey, v: &[(f64, f64, f64)]) -> Result<()>;
    pub fn insert_action_values(&mut self, id: TraceId, key: MetricKey, v: &[(u32, Option<f64>)], exact: bool) -> Result<()>;
    pub fn derive_action_values(&mut self, id: TraceId, key: MetricKey) -> Result<()>; // overlap-weighted, SQL
    pub fn delete_trace(&mut self, id: TraceId) -> Result<()>;
    // reads (UI)
    pub fn list_traces(&self) -> Result<Vec<TraceMeta>>;
    pub fn trace_detail(&self, id: TraceId) -> Result<TraceDetail>;
    pub fn actions(&self, id: TraceId) -> Result<Vec<Action>>;
    pub fn actions_packed(&self, id: TraceId) -> Result<Vec<u8>>;          // model::pack_actions layout
    pub fn series_envelope(&self, id: TraceId, key: MetricKey, t0: f64, t1: f64, buckets: u32) -> Result<SeriesEnvelope>;
    pub fn pass_stats(&self, id: TraceId, frames: Option<(u32, u32)>, keys: &[MetricKey]) -> Result<Vec<PassStats>>;
    pub fn pass_frame_values(&self, id: TraceId, pass_key: u32, key: Option<MetricKey>, frames: Option<(u32, u32)>) -> Result<Vec<PassFrameValue>>;
}
```
Stats in SQL (`quantile_cont`, `stddev_pop`); `cv = stddev/mean`. Frame range is inclusive.

## ingest

```rust
pub struct Progress<'a>(pub &'a mut dyn FnMut(&str /*phase*/, u64 /*done*/, u64 /*total*/, &str /*msg*/));
pub fn import_trace(mcp: &mut dyn McpCall, store: &mut Store, path: &str, opts: &ImportOptions,
                    progress: &mut dyn FnMut(&str, u64, u64, &str), cancel: &AtomicBool) -> Result<TraceId>;
pub fn collect(mcp: &mut dyn McpCall, req: &CollectRequest, pm_buffer_mb: u32, output_dir: &Path,
               progress: &mut dyn FnMut(&str, u64, u64, &str), cancel: &AtomicBool) -> Result<CollectOutcome>; // path + warnings
pub fn collect_verified(mcp: &mut dyn McpCall, req: &CollectRequest, output_dir: &Path,
                        progress: &mut dyn FnMut(&str, u64, u64, &str), cancel: &AtomicBool) -> Result<CollectOutcome>; // + notes
```
Steps: open → settings/notifications/devices → frames, queues, context ranges → actions (paged) and markers
per queue → frames (api or period) → pass keys → metric catalog → series for selected metrics → per-action
values (exact or derived) for actions inside metric coverage, capped by `max_value_frames` → meta update.
Pass keys: with markers, marker path + ordinal in marker; else `#<position in frame> <base name>`.
Target context = the context overlapping the most action time; others are interference.

## Tauri commands (snake_case names, camelCase args)

| Command | Args | Returns |
| --- | --- | --- |
| `list_traces` | – | `TraceMeta[]` |
| `get_trace_detail` | `traceId` | `TraceDetail` |
| `get_actions_packed` | `traceId` | raw bytes (`ArrayBuffer`), `ACTION_RECORD_BYTES` layout |
| `get_series` | `traceId, key, t0, t1, buckets` | `SeriesEnvelope` |
| `get_pass_stats` | `traceId, frameStart?, frameEnd?, keys, windowStartNs?, windowEndNs?` | `PassStats[]` (metric stats from Nsight's per-instance values only; `pending[k]` = instances still to fetch, stats null meanwhile) |
| `get_pass_frames` | `traceId, passKey, key?, frameStart?, frameEnd?, windowStartNs?, windowEndNs?` | `PassFrameValue[]` (`pending` = the frame's Nsight value is still to fetch) |
| `import_trace` | `path, options` | `jobId` |
| `collect_trace` | `request, options` | `jobId` (collect, then import) |
| `cancel_job` | `jobId` | – |
| `delete_trace` | `traceId` | – |
| `ensure_trace_screenshots` | `traceId` | `TraceScreenshots {count, screenshots: TraceScreenshot[] {index, width, height, byteCount, hasThumb}, fileMissing, error}` (see "Trace screenshots") |
| `get_trace_screenshot` | `traceId, index?, thumb?` | raw bytes (`ArrayBuffer`): the stored PNG, or its ≈ 320 px copy with `thumb` (the full PNG when it has none) |
| `show_trace_in_folder` | `traceId` | `RevealResult {fileFound, path}`: Explorer with `TraceMeta.path` selected (`explorer.exe /select,"<path>"`, one argument, no shell); a missing file opens its nearest existing parent folder (`fileFound` false) |
| `get_settings` / `set_settings` | `{ngfxMcpExe?, storePath, traceOutputDir}` | settings |
| `get_stall_scale` | `traceId` | `StallScale` (feature 3: SM count, clock, cycle units; see "Stall and pipe cycles") |
| `get_range_stall_cycles` | `traceId, t0Ns, t1Ns` | `RangeCycles` (SM cycles of all work in a time span) |
| `get_memory_analysis` | `traceId, passKey?, frameStart?, frameEnd?, t0Ns?, t1Ns?, windowStartNs?, windowEndNs?` | `MemoryAnalysis` (a pass over a frame range, or a time range: units vs calibrated full speed, latency vs expected, access patterns; docs/MEMORY_ANALYSIS.md) |
| `get_atomics_analysis` | `traceId, passKey?, frameStart?, frameEnd?, t0Ns?, t1Ns?, windowStartNs?, windowEndNs?` | `AtomicsAnalysis` (atomics of a pass over a frame range, or a time range: traffic by kind, L2 atomic unit, shared bank conflicts, stalls, verdict; docs/GPU_IDLE_AND_ATOMICS.md) |
| `get_gpu_activity` | `traceId` | `GpuActivityCols` (whole trace: idle gaps between / inside submits with outliers, outside-app bursts by place, preemption spans; cached in memory per trace) |
| `get_occupancy_shaders` | `traceId` | `OccupancyShader[]` ("Shaders in flight" series: shaders with occupancy samples, shader index order) |
| `get_shader_breakdown` | `traceId, shaderIndex, frameStart?, frameEnd?, windowStartNs?, windowEndNs?` | `ShaderBreakdown` (one shader over a frame range: stalls ≈ cycles, passes, occupancy, hot lines) |
| `get_metric_catalog` | `traceId` | `CatalogMetric[]` (all 363 metrics: view / group, sub-metrics with unit + derivation, load state, share stored) |
| `get_metric_views` | `traceId` | `MetricView[]` (Overview … System: groups of `ViewLane`s with unit, axis max, pass unit) |
| `get_metric_lanes` | `traceId, lanes: LaneSpec[], t0, t1, buckets` | raw bytes: category envelope + the spans where every lane has a source + source trailer (`model::pack_metric_lanes_ext`: f64 samples in range, u32 m, m × (f64 start, f64 end, f64 bucket ns) spans drawn from Nsight's bucket averages, u8 per lane: 1 = from samples, 2 = from buckets) |
| `get_metric_pass_stats` | `traceId, frameStart?, frameEnd?, lanes, sums, windowStartNs?, windowEndNs?` | `MetricPassStats[]` (per pass, per lane stats across frames of Nsight's value per instance; `pending` / `instances` per lane) |
| `get_metric_pass_frames` | `traceId, passKey, lane: LaneSpec, sum, frameStart?, frameEnd?, windowStartNs?, windowEndNs?` | `PassFrameValue[]` (one pass's lane value per frame: the cells behind `get_metric_pass_stats`; the stats panel's chart of a clicked metric lane) |
| `get_metric_load_status` | `traceId` | `MetricLoadStatus` (`running / window / queued / partial / done / none`, series done, samples stored, job id) |
| `load_all_metrics` | `traceId` | `jobId` ("Load all samples": the trace's explicit, resumable full load; a running on-demand load becomes it; never started automatically) |
| `request_metric_window` | `traceId, metrics, t0, t1` | `jobId` (the samples of a zoomed-in span, under 2,000 samples in view: the running load, or an on-demand load) |
| `request_metric_buckets` | `traceId, lanes: LaneSpec[], t0, t1, buckets` | `jobId`, or 0 when the stored buckets / samples already serve the view (no load started): Nsight's `value` over each bucket of the view's level (≈ `buckets` per span), coarse level first, visible lanes first, then the other views when idle |
| `request_exact_values` | `traceId, request: ExactRequest {frameStart?, frameEnd?, windowStartNs?, windowEndNs?, groups: ExactGroup[] {passes, lanes, ranges: [t0, t1][], tier}}` | `jobId`, or 0 when nothing is missing and no load runs: Nsight's `value` of what the UI shows (pass instances into `action_values` exact, spans into `metric_range_values`), blocks in order; replaces the previous request's queued exact work (docs/ALL_METRICS.md "Nsight-exact values") |
| `load_metric_samples` | `traceId, metrics` | `jobId`: the whole sample series of these metrics (a metric pinned in the browser) |
| `set_metric_focus` | `traceId, metrics` | – (these series load before the rest) |

The other feature-3 commands (`analyze_trace`, `get_pass_breakdown`, `get_action_stalls`, `get_categories`,
`get_category_lanes`, `get_action_stall_bars`, `get_stall_colors`, `get_stall_types`) are listed in
docs/FEATURE3_PASS_BREAKDOWN.md.

**Analysing a window on demand.** `analyze_trace {traceId, frames?, t0Ns?, t1Ns?, frameStart?, frameEnd?}` → `jobId`:
without a window the default one (the first `frames` covered frames); with `t0Ns`/`t1Ns` and/or
`frameStart`/`frameEnd` that window (their intersection). A queued or running analyze job of the trace that covers the
request is returned instead of a new one. `estimate_analysis {traceId, t0Ns, t1Ns, budgetMs?}` → `AnalysisEstimate`
(MCP time, ms, from the store; `budgetMs` caps the end). `TraceMeta.analysis` (`AnalysisState`) adds `windows`
(every analysed window, merged), `partial` (parts no finished run covers), `occupancyEndNs` ("Shaders in flight" read
over `[0, occupancyEndNs)` only) and `hotspotWindows`; `JobProgress` of an analyze job adds `traceId` and, for an
explicit window, `windowStartNs` / `windowEndNs`. Details: docs/FEATURE3_PASS_BREAKDOWN.md "Analysis job".

**Precise time selection (`windowStartNs`, `windowEndNs`).** The UI's selection is a time range: a timeline drag or
a double-clicked marker / action / frame gives an exact `[t0, t1)` in ns, a frame control gives whole frames. The
pass-scoped commands (`get_pass_stats`, `get_pass_frames`, `get_pass_breakdown`, `get_shader_breakdown`,
`get_metric_pass_stats`, `get_metric_pass_frames`, and `get_memory_analysis` / `get_atomics_analysis` with
`passKey`) take optional `windowStartNs, windowEndNs`: when both are set and `end > start`, only the actions
overlapping `[windowStartNs, windowEndNs)` count (`end_ns > windowStartNs AND start_ns < windowEndNs`), ANDed with
the frame filter. Each kept action counts whole: its full duration and Nsight's value over the whole action (never a
part of it), so a precise selection lists the pass instances it touches. `get_shader_breakdown` reads occupancy over
the window itself. `ExactRequest.windowStartNs / windowEndNs` plan the groups' pass instances the same way (the
groups' `ranges` stay exact spans, e.g. the selection itself). Unset or empty window = the frame filter alone, as
before (a whole-frame selection sends frames only: an action starting in the previous frame and running into the
range is not part of a frame selection). `get_memory_analysis` / `get_atomics_analysis` keep `t0Ns, t1Ns` for the
range scope (without `passKey`). Store: `pass_stats_in`, `pass_frame_values_in`, `metric_pass_stats_in`,
`metric_pass_frames_in`, `pass_breakdown_in`, `shader_breakdown_in`, `exact_missing_actions_in`,
`MemoryScope::Pass { window }`; the frame-only methods are wrappers with no window.

**App selection for the agent (`set_mcp_selection` → MCP `get_selection`).** `McpSelection` fields: `traceId`,
`frameStart / frameEnd` = the frames containing the selected range, `t0Ns / t1Ns` = the selected time range (the
precise range, or the selected frames' span), `rangePrecise` (true = a precise time range, not whole frames: tools
filtered by frames cover the containing frames), `viewT0Ns / viewT1Ns` = the visible window, `actionId`,
`passKey`, `rangeId`, `markerId`, `apiEvent`, `metric`, `view`. `get_selection` reports them as `frames`,
`time_range {t0_ns, t1_ns, precise}` and `visible_window`.

Events: `job-progress` (`JobProgress`), `job-done` (`JobDone`). All read commands run on a blocking thread
pool, never on the main thread, concurrently, each on a pooled DuckDB connection (up to 16 kept warm: a
fresh clone re-prepares its statements, ~6 ms on `get_pass_breakdown`); one job runs at a time, others
queue. `cargo run -p hodr-profiler --release --example read_concurrency` times a UI burst through the
`Backend`.

## Stall and pipe cycles (feature 3, 2026-11-20)

Warp stalls are reported as cycle counts everywhere (Breakdown tab, timeline, MCP); details, real numbers
and perf in docs/FEATURE3_PASS_BREAKDOWN.md, "Stall cycles, pipe cycles and range cycles".

- **Definition**: PM "Stalled on R" (sub 0) = average warps per SM in state R per cycle. Stall cycles of R =
  Σ over the actions `value_R × dur_ns / 1000 × clock_MHz × SMs` (`model::stall_cycles`): warp-cycles, a
  stalled warp counted once per cycle, so the 19 states sum to resident warps × elapsed SM-cycles. Elapsed
  SM-cycles = Σ `dur_ns / 1000 × clock_MHz × SMs`. "Stalled on Selected" is shown as Issuing; "Not
  Selected" is kept but is not a latency stall.
- **Clock**: breakdown metric "GPC Frequency" (group `clock`, sub 0), MHz = cycles per µs, read per action
  by the analysis job. Each action uses its own value; else the pass median, else the trace median
  (`StallScale.clockMhz`).
- **SM count**: `model::sm_count_for_gpu(gpu_name)`, a table of desktop RTX 30 / 40 / 50 and RTX 6000 Ada /
  PRO 6000 Blackwell parts (RTX 5090 = 170). Laptop / Mobile / Max-Q and unknown names → `None`.
- **Fallbacks**: unknown SM count → "cycles per SM"; no clock values (analysed before the clock was read)
  → values stay average warps (unit "warps"), the UI asks to re-run the analysis, MCP says
  `cycles.available: false`.
- **Pipes**: busy SM-cycles = % of peak / 100 × elapsed SM-cycles; never summed across pipes (they run
  in parallel; Issue is the shared limit). SM Throughput = the busiest SM unit's % of peak.
- **Per shader**: estimated cycles = the reason's PM cycles over the same actions × the shader's share of
  that reason's profiler samples.
- **Range**: `get_range_stall_cycles` integrates the PM series over the span (Σ value × overlap × clock at
  the sample × SMs); `coveredNs` = the analysed part it covers.
- **Timeline**: `get_category_lanes("stalls")` lanes = PM warps × `StallScale.rateFactor` (median clock ×
  SMs): GPU-wide stall cycles per µs, unnormalised.

## Shaders in flight (feature 3, roadmap item 3, 2026-11-20)

Per-shader warp occupancy replaces the impossible per-SM map (GPU Trace has no SM ids); details, real numbers
and perf in docs/FEATURE3_PASS_BREAKDOWN.md, "Shaders in flight".

- **Data**: Nsight "Per Shader Warp Occupancy" (`…warps_active_shader_node_device-<D>-shader-<N>…`, `N` = shader
  catalog index), sub-metric "Occupancy %" = average warps per SM / 48 warp slots × 100. Read by the analysis
  phase "occupancy" for the analysis window only, append-only and resumable per shader; shaders never resident
  in the trace (catalog max 0) are skipped, only non-zero samples are stored.
- **Store (schema v7)**: `shader_occupancy` (one row per shader: metric key, name, warp slots, `next_offset`,
  `checked_end_ns`, `nonzero`, `peak_pct`) and `shader_occupancy_samples(trace_id, shader_index, start_ns,
  end_ns, pct)`. Coverage = [0, max `checked_end_ns`): missing samples inside = 0, outside = NaN.
- **Timeline**: `get_category_lanes("shaders")` (category `lanesFromShaders`): lanes = only the shaders resident
  in the range, values as for every category, then one u32 shader index per lane (`SHADER_LANE_ID_BYTES`).
- **Types** (`crates/model/src/occupancy.rs` ↔ `src/api/types.ts`): `OccupancyShader`, `ShaderInFlight`,
  `ShaderBreakdown`, `ShaderHotspots`.
- **MCP**: `shaders_in_flight {trace?, t0_ns, t1_ns, limit?}`.

## Display names, pass labels, warnings and zeros (schema v8, 2026-11-20)

The rules live in `crates/model/src/labels.rs`. Details and real numbers are in docs/FEATURE3_PASS_BREAKDOWN.md,
"Display names, pass labels, warnings and zeros".

- **Store (schema v8)**: `shaders.display_name` (the entry point, resolved by shader index, then by module hash),
  `passes.api_label` / `label_source` (`pipeline` | `stall_samples` | `occupancy`) / `label_shaders`, and the new
  table `shader_pipelines(trace_id, pipeline_index, name)` (the catalog's pipeline → shaders binding).
  The v7 → v8 migration adds the columns with `ADD COLUMN IF NOT EXISTS`, then runs `backfill_v8` per trace:
  display names, derived pass labels and warning normalisation. The version becomes 8 only after the backfill.
- **Shader names**: everywhere a shader is shown, the primary text is its entry point (`ShaderInfo.displayName`)
  and the file is secondary. Generic `main` shows as `main (<hash8>)`, or as the file name when the file is not
  a hash. Trace-origin `SourceRef`s carry `shader`.
- **Pass labels**: only for traces without pipeline debug names. Format `#26 gather_far · vkCmdDispatch` (pass)
  and `gather_far · vkCmdDispatch` (action). Labels are derived once per trace at the end of each analysis, and
  deterministically. `TraceDetail.passLabelNotes: PassLabelNote[] {passKey, apiLabel, source, shaders}` drives
  the "name from …" tooltips. MCP pass rows add `api_label` and `label_from`, and pass matching
  (`compare_traces`, pass lookup) also accepts the API label.
- **Warnings**: an analysis run replaces the earlier runs' analysis warnings (kinds by text prefix,
  `ANALYSIS_WARNING_KINDS`). Import and collect warnings are kept. Duplicates are removed. The stall coverage
  warning is restated from the store ("Stall samples cover X of the Y analysed frames …").
- **Zero rule**: a value that displays as 0 (< 0.5 cycles, or < 0.005 warps) is not listed. A stall reason with
  median 0 but non-zero in some frames goes on a dim "Non-zero in some frames only" line with p95 / max. The rule
  applies to stall reasons, the per-shader ≈ cycles legend, the range Selection block, pipes and the MCP
  (`pass_breakdown`: `stalls_nonzero_in_some_frames` and `stall_reasons_nonzero_in_some_frames`; `stalls`:
  `reasons_zero_pm_cycles`; `range_stall_cycles` and `action_stalls` drop zeros).

## Bucket aggregates and on-demand loading (schema v10, 2026-11-20)

Details and numbers: docs/ALL_METRICS.md "Bucket aggregates".

- **Store (schema v10)**: new tables `metric_bucket_grid` (per trace: `end_ns`, PM samples; set once), `metric_buckets`
  (`metric_index, sub_index, level, bucket, value FLOAT`: Nsight's `value` of the sub-metric over bucket `bucket` of
  level `level`, i.e. `[bucket·w, (bucket+1)·w)` with `w = end_ns / 2^level`), `metric_bucket_series` (coverage per
  metric, sub-metric, level) and `metric_range_values` (Nsight's `value` over any `[start_ns, end_ns)`: the general
  exact-value cache for ranges, frames and pass instances). The v8/v9 → v10 migration only creates them. One copy per
  key, as for the samples (`Store::store_metric_buckets` merges under one lock).
- **No automatic full load.** Import and analysis start no metric load. Views ask for what they show:
  `request_metric_buckets` zoomed out, `request_metric_window` zoomed in (< 2,000 samples in view), a pinned metric
  `load_metric_samples`. "Load all samples" (`load_all_metrics`, browser and Trace info) is the explicit full load:
  resumable, progress on the job UI, `model::choose_workers(4, free RAM)` workers. Traces already loaded keep their
  samples.
- **Lanes.** `get_metric_lanes` draws each output bucket from the samples where all are stored, else from the finest
  stored bucket level that covers it (overlap-weighted mean of Nsight's bucket values; min = max = mean), and says
  which spans and lanes are bucket averages. Counts become per-sample values (`sum × sample_ns / bucket_ns`); "% of
  peak", ratios and rates are Nsight's values as returned. The UI marks those spans ("Nsight average over N µs
  buckets; zoom in for samples" in the tooltip, "≈" on the values, a dotted rule and "Nsight avg / N µs" in the
  lane, "≈ buckets" / "samples + buckets" in the gutter); a lane never mixes the two without saying so.
- **Load order** (`ingest::metrics_load::Priority`): Urgent (zoomed-in samples), the exact spot check, the
  selection's Nsight values, coarse buckets of the view (level − 3), the visible rows' Nsight values, its fine
  buckets, the analysis window, checks, the rest of the requested Nsight values, focus, rest, then the other views'
  buckets (coarse, fine) when idle, retries. A new view's bucket request drops the previous view's queued buckets.
- **One ngfx-mcp process at a time** (`model::MAX_NGFX_PROCESSES` = 1, 2026-12-04: Nsight processes in parallel
  destabilise the driver; captures lost their NVIDIA markers). Every process is counted in the backend
  (`MetricLoader::live`) and `Backend::open_mcp` refuses a connection while one is alive. A job or a screenshot read
  takes ngfx-mcp exclusively (`Backend::acquire_nsight`): the running load stops and resumes after it under the
  same job id. Loads run one at a time with one worker (the view's trace first, then full loads FIFO); the
  analysis samples stalls on its own connection. Per-shader metrics are mapped by shader
  identity (entry point + hash) from each worker's session to the store's reference indices.
- **Pass stats** are Nsight's values (next section).
- **Budgets measured**: `get_metric_lanes` from buckets, a whole view's lanes over trace 4 at 1,200 buckets:
  15.6–56.1 ms (one group < 40 ms); every lane of a view drawn within 10.4–11.6 s of a cold start with 4 workers.

## Nsight-exact values (schema v11, 2026-11-20)

Details, sources and numbers: docs/ALL_METRICS.md "Nsight-exact values".

- **Rule**: every per-pass / per-frame / per-range metric value the app or an MCP tool shows equals Nsight's `value`
  for that instance or span. Pending values are "…" / `pending`, never a sample estimate. The 17 PM stall metrics are
  computed from the stored samples (equal to Nsight's) once the per-trace spot check passed.
- **Store (schema v11)**: new table `exact_checks (trace_id, metric_index, pairs, max_rel_err, ok, checked_ms)`; the
  v8–v10 → v11 migration only creates it. `action_values.exact` separates Nsight's values from sample-derived ones
  (kept for the timeline's per-action envelopes, labelled sample-defined); readers of shown values use
  `Store::shown_value_filter` (exact, or a stall metric whose check passed).
- **Model / types**: `ExactRequest`, `ExactGroup`, `ExactCheck`; `PassStats.pending`, `PassFrameValue.pending`,
  `MetricPassStats.pending / instances`, `MemScope.pending / pendingLanes`, `RangeCycles.pending / pendingLanes`
  (all `serde(default)`, mirrored in `src/api/types.ts`).
- **Loader**: priorities ExactCheck, ExactSelected, ExactVisible, ExactRest (`ingest::metrics_load::Priority`), tasks of
  `ACTION_TASK_ACTIONS` = 25 targets (actions or spans), planned in request order; the newest `request_exact_values`
  replaces the queued exact tasks. A failed spot check adds a trace warning and sends the metric back to Nsight.
- **MCP**: `profile_mcp::ExactFetch` (the app passes `Backend::fetch_exact_values`): a tool missing values asks the
  load and waits, ≤ 20,000 values and ≤ 60 s per call; the stdio binary reports pending values. `metric_catalog`
  gives each metric's data state (`data.values_source`, `nsight_values_stored`, `local_checks`).

## All GPU metrics (schema v9, roadmap item 4, 2026-11-20)

Details, the layout decision and real numbers are in docs/ALL_METRICS.md.

- **Store (schema v9)**: new tables `metric_timings`, `metric_values` (sub-metric 0 per grid sample, FLOAT, NULL =
  no data), `metric_series` (state + coverage per series), `metric_subs` (derivation of every sub-metric) and
  `metric_loads` (resumable load state). The v8 → v9 migration only creates them.
- ✱ **One copy per series** (2026-11-20): `metric_values` is the canonical store of every fetched base series,
  written by the metric load and by the analysis job (`Store::store_metric_page` merges each page with the stored
  coverage under one in-process lock: never two rows for a sample, even with both running). The analysis reads
  its window series from it, fetches only the missing grid samples (into it), and copies the window into
  `samples` (the breakdown readers' table), so a reused series gives the same rows as a fetched one. Per-shader
  occupancy is not reused by default: its counters are named by the session's shader catalog index, which
  varies between ngfx-mcp sessions (`AnalyzeOptions::occupancy_from_store` reads it from the store). `samples` keeps its own fetched rows only for the
  import's default series (which the load copies into `metric_values` instead of fetching) and for traces
  without a PM grid.
- **One sub-metric per counter**: the others derive as `base × factor × cycles^q × dur_ns^p`, checked against
  fetched samples (median relative error < 2e-3). Ratios keep 0/0 = NULL.
- **Load lane** (`src-tauri/src/metric_loader.rs`): beside the job queue, never blocking it (a job stops the
  running load, which resumes after: one ngfx-mcp at a time), reported as job kind `metrics` (its job-done does
  not reopen the trace).
  - Loads run one at a time with one ngfx-mcp worker (`model::DEFAULT_LOAD_WORKERS` = 1); the library's
    `choose_workers` RAM rule (8 GiB headroom, 5 GiB per worker) still bounds explicit worker counts.
  - RAM floor while a load runs (`model::adjust_workers`, polled every 2 s): one worker retires when the
    available RAM (free + standby) falls under 6 GiB (at least one stays), and comes back at ≥ 13 GiB, 60 s after
    the last retirement; changes ≥ 15 s apart. `LoadReport` counts `workers_retired` / `workers_readded` and the
    lowest available RAM.
  - Order: on-demand windows, then the analysis window, derivation checks, the view in focus, the rest.
  - Loads resume at app start, pause while a Collect job runs, and are cancelled by `cancel_job` or delete.
  - Window-only loads (≤ 2 workers) serve on-demand requests and end after 90 s idle. The UI stops them when it
    leaves the trace.
- ✱ **Analysis job workers**: the analyze job's stall phase runs on up to 4 ngfx-mcp processes, its own included
  (`model::analysis_stall_workers(available RAM)` once its trace is open: the load's 5 GiB per worker above the 8
  GiB headroom; the 6 GiB floor retires one while it runs). The extra workers open the trace during the per-action
  values and map shader indices to their own session's by shader identity (catalog order varies per session).
  Everything else in the job stays on its one connection.
- **On-demand**: the UI asks for the whole visible span of a view's metrics. The newest request drops the queued
  on-demand pages outside its span.
- **Never fake zeros**: lanes are NaN where not stored. The envelope carries the stored spans, and the timeline
  greys the rest "loading…".
- **Stall scale** of the metric lanes: the analysis' clock, else the median of the stored GPC Frequency series
  (`Store::metric_stall_scale`), else warps.
- **MCP**: `metric_catalog`, `metric_stats`.

## UI

- `src/api/types.ts` mirrors `crates/model`. `src/api/client.ts` wraps every command and event; outside Tauri
  (`npm run dev` in a browser) it falls back to `src/api/mock.ts`, which synthesises a realistic trace
  (300 frames × 34 passes, 8 metrics, a foreign-context interval, a dropped-samples coverage end).
- **Timeline** (`src/timeline`): imperative `TimelineRenderer` class owned by a thin React wrapper. WebGPU
  instanced quads for actions, markers, frames and context spans, uploaded once; Canvas2D overlay for labels,
  axis, selection and metric-lane envelopes (or WebGPU lines). Canvas2D fallback when WebGPU is unavailable.
  Rows top to bottom: interference lane, frames lane, per queue (markers stacked by depth, then actions),
  metric lanes. Input: wheel = zoom at cursor, drag = select a precise time range (`onSelectTimeRange`, exact
  `[t0, t1]`, previewed on the overlay only), shift-drag / alt-drag = pan (view + row scroll), WASD/arrows,
  double-click on a timed item (debug marker, queue range, action, frame, annotation span, idle gap) = select its
  exact span (`onSelectTimeRange`), double-click on empty space / 0 / Home = fit, click = select action, Esc = clear
  the selection and the time range. "not analysed" veil labels are links when `onAnalyseGap` is set (hover:
  `onHoverAnalyseGap`, tooltip pushed with `setAnalyseTip`; a running analysis is drawn with `setAnalysing`);
  `categoryWindows` gives a category its own analysed windows (e.g. "Shaders in flight" up to `occupancyEndNs`). Hit test by binary search. View changes never
  trigger React renders; selection is reported through a callback.
  Colour encodes the pass (stable hash of pass key); the selected pass is highlighted in every frame.
  Hatched red over spans where a foreign context holds the GPU; greyed area after metric coverage end.
- **Layout**: the top bar ("Hodr Profiler") holds app-level controls only: trace selector (the one place the trace
  name is shown), Delete / Import / Collect, metric view switcher + "All metrics" browser (docs/ALL_METRICS.md),
  jobs, insights, Claude. The trace's facts live in the status bar: an "ⓘ" summary always showing the GPU and its
  clocks ("Locked to Base") and the SM breakdown frames, opening Trace info (GPU, clocks, sampling, metric set,
  coverage, frames, actions, analysis + "Analyse more frames"); a "⚠ N" indicator opens the warnings in full
  (import warnings, unlocked clocks, partial coverage, foreign contexts, analysis errors). The timeline's own
  controls (per-queue rows, SM breakdown categories) sit in its toolbar.
- **Panels**: trace list + import/collect dialog with job progress; pass stats table (virtualised, sortable): pass
  label, duration median and p5–p95, per metric median [p5, p95] with a CV badge (< 10% ok, 10–25% rough,
  > 25% noise; also "noise" when the pass is shorter than 2 sample intervals); "Selected range statistics": the
  selected pass's instances over the frame range, per-frame sparklines and histogram of the duration and of one
  metric, chosen by clicking a metric lane in the timeline (default: the first imported metric; the active lane
  is marked in the gutter); Breakdown tab: the sections pack into a column flow over the full width.
  Linked selection everywhere: action ↔ pass
  ↔ table row ↔ frame range.
- Stats requests are debounced (50 ms) and cancel stale ones; show the previous result until the new one lands.
- Dark theme by default, dense layout, keyboard first.

## Recorded response shapes

Verified against `ngfx-mcp.exe` 2026.4.0 (2026-11-19) and recorded in `fixtures/mcp/` by
`cargo run -p ngfx-client --example record_fixtures` (gzip jsonl; first line `{"meta":…}`, then one
`{"tool","args","response"|"error"}` line per call; errors as `{kind, code, message, payload}`).

| Fixture | Size | Calls | Content |
| --- | --- | --- | --- |
| `oit.jsonl.gz` | 42 KB | 262 | every call below; series for every sub-metric of the 7 `DEFAULT_METRICS` (12 series × 112 samples); `value` for all 19 actions (both devices) × those 12 sub-metrics |
| `rt_scene.jsonl.gz` | 2.1 MB | 32 | every call below; 17,000 actions (2 pages); `sample_timings` and SM Throughput (metric 10, sub 0) samples, 55,700 each (6 pages); **no** `value` calls (ingest tests on it must derive values: `exact_values: false`, metrics `["SM Throughput"]`) |

**Replay matching** (`Replayer`): tool + args with keys sorted; string values of `trace_id` and `path` are
normalised (any trace id / trace path matches); `limit` is ignored and `offset: 0` equals no offset, so any page
size works with `call_paged` (it advances by the records received, so page starts line up with the recording).
Otherwise args must be exactly as below — an extra key (e.g. `kind` on markers, a `range_selector`) makes the call
unmatched (`Error::Protocol` naming it). Recorded calls (`T` = trace id; list queries through `call_paged`):

- `gpu_trace.open_trace {path}` · `get_trace_info {T, query: summary}`
- `get_trace_info {T, query: notifications | warnings | info_tables}`; `{T, query: info_table_entries, table_index}` per table
- `get_timeline_structure {T, query: devices | frames | context_ranges}`; `{T, query: queues | marker_domains, device_index}` per device
- `get_timeline_events {T, query: queue_ranges, kind: actions, device_index, queue_index}` and `{T, query: markers, device_index, queue_index}` per queue
- `get_metric_catalog {T, query: metrics}` (limit 1000) · `get_metric_data {T, query: sample_timings}` · `{T, query: samples, metric_index, sub_metric_index}`
- oit only: `get_metric_data {T, query: value, metric_index, sub_metric_index, range_selector: {type: queue_range, device_index, queue_index, queue_range_kind: actions, queue_range_index: <action_index>}}`

**Common envelope.** Every payload carries `schema_version: 1`, `trace_id`, `query` and usually `path` (Windows
backslash path). List payloads: `{count, record_count, offset, total, records_truncated, records: […]}`, some with
`type` (= query). Times: `time_range {start_ns, end_ns, duration_ns}` relative to trace start (integers), plus
`raw_time_range` (absolute GPU timestamps ≈ 1.8e18, beyond 2^53 — use `time_range`).

**Shapes** (✱ = differs from or adds to the Nsight facts above):

- `open_trace` / `summary`: `{opened, trace_id, trace_info: {frame_count, device_count, main_device_index,
  context_range_count, info_table_count, notification_count, warning_count, screenshot_count,
  running_process_count, target_process_id, trace_time_range, raw_trace_time_range}}`. rt_scene opens in 12–16 s, oit 0.4 s.
- `notifications`: `{notification_index, severity: "info"|"warning", text}`. ✱ The dropped-samples message is a
  notification with severity `warning` ("Some periodic sampling data was dropped due to running out of resources…");
  the `warnings` query returned 0 records on both traces. Sample duration / warp interval come from the text
  "Sample duration = 6086ns; Warp State Sampling Interval = 2048; …" (oit: 24347 ns, 8192).
- `info_tables`: `{table_index, table_name, entry_count, for_diagnosis}` — System, GPU, Session, Session Settings.
  `info_table_entries`: `{entry_index, name, value}` (strings; payload also has `table`). "GPU": "Device Name"
  ("NVIDIA GeForce RTX 5090"), "Driver Version"; "Session": "Process File Name", "Command Line"; "Session Settings":
  "GPU Clocks" ("Locked to Base"), "Metric Set" ("Top-Level Triage"), "Warp State Sampling Interval", "Limited To"
  ("3 Frames"). ✱ Names can carry trailing spaces ("Max Duration "): trim before matching. No PM-bandwidth entry.
  A `table_index` out of range → tool error `gpu_trace_gtapi_failed` (gt_result 4).
- `devices`: `{device_index, api: "vulkan"|"d3d12"|"cuda", name, queue_count, marker_count, marker_domain_count,
  gpu_arch, internal_id, shader_profiler{…}}`. ✱ Both traces have 2 devices: oit = Vulkan + a D3D12 device (DXGI
  layer: 1 queue "DXGI Layer" with 1 `CopyResource (0)` action at 1.78 ms, inside frame 2 but after the Vulkan work of frame 1 ended); rt_scene = Vulkan + CUDA with
  `queue_count: 0` (`queues` returns 0 records, no error). Iterate all devices.
- `queues`: `{queue_index, id, name, type: "graphics"|…, api, action_count, submit_count, command_buffer_count,
  barrier_count, marker_hierarchy_count, pipeline_count, qmd_count, semaphore_event_count, sync_event_count}`.
  rt_scene's queue name is `""`. A non-existent queue → `gpu_trace_gtapi_failed` gt_result 4 (`GT_Device_GetQueue`).
- `frames`: `{frame_index, index, time_range, raw_time_range}`. ✱ The headless rt_scene trace returns **one** frame
  spanning the whole trace (`frame_count: 1`), not zero: treat "a single frame covering the trace" as no API frames
  and use period detection.
- `context_ranges`: `{context_range_index, context_id, device_index | null, name, process_id, time_range,
  raw_time_range}`. ✱ No process name for the target: `name` is "Vulkan Context"/"D3D12 Context"; foreign contexts
  have `device_index: null` and the process image as `name` (rt_scene: "devenv.exe", 273 µs). Target =
  `process_id == trace_info.target_process_id` (app name: "Process File Name" in the Session table).
  ✱ rt_scene's first range has `raw_time_range.start_ns: 0` (bogus) — use `time_range`.
- `marker_domains`: `{domain_index, id, name}` (NVTX default, "Unknown Markers (0)", "Markers" id 4294967295).
- `queue_ranges kind=actions`: `{action_index, name, type: "draw"|"dispatch"|"copy"|"build_acceleration_structure"|…,
  batch_count, in_frame_index, time_range, raw_time_range}`. ✱ Batched actions are named with a range,
  `"vkCmdDrawIndexed (2-11)"` with `batch_count: 10` — strip `\s*\(\d+(-\d+)?\)$` for the base name.
  `in_frame_index` is the per-frame API-call ordinal (the first number in the parentheses), not the action's position;
  without API frames it keeps counting through the trace (rt_scene's last action is `vkCmdDrawIndirect (4999)`).
  oit: 6 actions per frame on the Vulkan queue. Actions can have `duration_ns: 1`.
- `markers`: payload adds `hierarchy {domain_id, top_level_marker_count, total_marker_count, independent_marker_count}`;
  records `{marker_index, name, kind: "marker", domain_id, color_index, child_count, children: [marker_index…],
  time_range, raw_time_range}`. ✱ Flat list in pre-order with no `parent`/`depth` — derive them from `children`
  (top-level = nobody's child). oit nests same-named markers twice with identical ranges (`Sample::onRender` ›
  `Sample::onRender`, `Sample::copyOffscreenToBackBuffer` › same), 9 markers per frame (27 total, 6 top-level).
  No markers on a queue → `gpu_trace_gtapi_failed` gt_result 4 (`GT_Queue_GetMarkerHierarchy`), as documented.
- `metrics` catalog: payload adds `sampling {available, metric_count, sample_count}`; records `{metric_index, name,
  base_id, category, description, color, sub_metric_count, sub_metrics: [{sub_metric_index, name ("Throughput %",
  "Bytes", "GB/s", "Occupancy %", "Avg Registers per SM", …), full_id, value_type ("rate_percent"|"rate"|"count"),
  has_samples, max_value, multiplier}]}`. oit 335 metrics, rt_scene 363; `category` is "" for almost all.
  ✱ Names are not unique ("Unallocated Warps in Active SMs" twice): take the first match. DEFAULT_METRICS on both
  traces: SM Throughput 10 (1 sub), L1TEX Throughput 11 (1), VRAM Total Bandwidth 7 (3: %, Bytes, GB/s),
  SM Issue Stage Throughput 32 (1), CS Register Allocation (Sync) 148 (2), Pixel Register Allocation 151 (2),
  Active Thread Groups in SM (sync) 152 (2). Sub-metric 0 is the percentage one in all seven.
- `sample_timings`: `{sample_index, time_range}`; contiguous (no gaps), first sample short (2112 / 8576 ns), then
  ≈ the sample duration (6080/6112 ns alternating at 16000 MB/s). rt_scene: 55,700 samples ending at 339,353,440 ns
  (= metric coverage end; the trace lasts 1,250,163,584 ns). oit: 112 samples covering the whole 2.70 ms trace.
- `samples`: `{sample_index, time_range, value, value_type}` (no nulls seen); the payload repeats the full `metric`
  object and `sub_metric_index` on every page. 10k-sample pages take ~2 s on rt_scene.
- `value`: `{value, value_type, metric_index, sub_metric_index, range_selector, time_range, raw_time_range}`.
  ✱ For an action after the metric coverage end the call does **not** return null: it fails with tool error
  `gpu_trace_gtapi_failed`, **gt_result 5** (`GT_SubMetric_GetValueInRange`) — map that to "no value". An out-of-range
  `queue_range_index` gives `invalid_gpu_trace_arguments` (payload has `total`). oit: 228/228 values present.
- Errors: a schema mismatch (e.g. `markers` without `queue_index`) is a JSON-RPC `error` (→ `Error::Rpc`); tool
  failures are a payload with `error_code` (→ `Error::Tool`; `payload.gt_result` holds the GTAPI code).

## API calls and debug names (feature 2, 2026-11-19)

Goal: the timeline shows, per queue, submits / command buffers / named pipelines / barriers next to markers
and actions; actions are labelled with their best debug name; an "API calls" panel lists every API call in
call order, linked both ways with the timeline selection.

Nsight sources (verified on the OIT trace):
- `get_timeline_events query=api_events` (no device/queue args, paged): records `{event_index, function_name,
  call_type, device_index, queue_index, frame_index, marker_index (4294967295 = none), range_indices[],
  time_range?}`. call_type ∈ action, barrier, bind_pipeline, begin_marker, end_marker, submit,
  generic_rangeless (no time_range). OIT: 169 events, 97 with time. Times are GPU execution times of the
  linked ranges; there are no CPU call times. `range_indices` index into the queue's ranges of the kind
  matching the call type (action → actions, bind_pipeline → pipelines, barrier → barriers, submit → submits).
- `queue_ranges kind=pipelines` → `{name "InterlockColor | VkPipeline" or "0x000001ad80729cd0 | VkPipeline",
  pipeline_index, pipeline_binding_index, time_range}`; debug name = text before " | " unless it is a 0x handle.
  An action's pipeline = the pipeline range on the same queue containing the action's start.
- `kind=command_buffers` → `{name "VkCommandBuffer (0)", command_buffer_index}`; `kind=submits` →
  `{name "vkQueueSubmit2 (0)", submit_index, type, command_buffer_count}`; `kind=barriers` →
  `{name "vkCmdPipelineBarrier2 (1)", barrier_index}`; `kind=sync_events` → `{label, operation, fence_count,
  sync_event_index}` (name = label or operation).
- Debug names come from markers (already imported) and object names (pipelines, and command buffers when
  the app names them). Apps must call vkSetDebugUtilsObjectNameEXT / vkCmdBeginDebugUtilsLabelEXT.

New model types: `RangeKind`, `QueueRange`, `ApiEvent`, `ApiEventPage`, `pack_ranges` + `RANGE_RECORD_BYTES`;
`Action` gains `pipeline` and `label`; `TraceDetail` gains `range_names` and `api_event_count`, and its
`action_names` now holds the unique `Action::label`s.

New commands:

| Command | Args | Returns |
| --- | --- | --- |
| `get_ranges_packed` | `traceId` | raw bytes, `RANGE_RECORD_BYTES` layout, ids in order |
| `get_api_events` | `traceId, offset, limit (≤ 5000)` | `ApiEventPage` |
| `find_api_event` | `traceId, actionId?, rangeId?` | `number \| null` — index of the API event linked to that action or range |

Budgets: `get_ranges_packed` 100k ranges < 30 ms; `get_api_events` any page of 500 < 10 ms;
`find_api_event` < 5 ms.

Also in this feature (bug found in the live run): an import interrupted by a crash or kill must not leave a
trace that looks complete. Traces get a `complete` flag set only at the end of import; `list_traces` hides
incomplete traces and the app deletes them at startup.

### Feature 2 backend: as built (2026-11-19)

**Fixtures** re-recorded with `api_events` (paged, limit 10000) and `queue_ranges` kinds pipelines,
command_buffers, submits, barriers, sync_events on every queue: `oit.jsonl.gz` 47 KB / 273 calls,
`rt_scene.jsonl.gz` 4.5 MB / 46 calls (60,500 API events in 7 pages; 14,000 pipelines, 1,500 command
buffers, 1,500 submits, 14,000 barriers, 0 sync events). Extra recorded calls:
`get_timeline_events {T, query: queue_ranges, kind: <kind>, device_index, queue_index}` per queue × 5 kinds and
`get_timeline_events {T, query: api_events}`.

**Shapes** (✱ = new findings):
- ✱ `api_events` payload adds `available`. Records carry `raw_time_range` too. `event_index` is dense (0..n-1).
  ✱ `frame_index` is `-1` on the headless rt_scene trace's first events (signed; treat negatives as none).
- ✱ `range_indices` of `begin_marker` / `end_marker` hold the `marker_index` of the marker opened/closed
  (`marker_index` of the event is the *enclosing* marker). Rangeless calls have `[]`.
- ✱ Batched actions: one action range is linked from every call of the batch ("vkCmdDrawIndexed (2-11)" ← 10
  `action` events with the same `range_indices`). OIT: 49 action events for 19 actions.
- ✱ The pipeline index that `range_indices` (bind_pipeline) refers to is `pipeline_binding_index` (the record's
  ordinal); `pipeline_index` identifies the pipeline object and repeats across frames (0, 1, 2, 0, …).
  Pipeline ranges on a queue do not overlap (checked on rt_scene's 14,000).
- ✱ `submits` also holds presents: `{name: "vkQueuePresentKHR (0)", type: "present", command_buffer_count: 0}`;
  their call is `call_type: submit`. ✱ `barriers` includes `vkCmdBeginRenderPass (2)` (layout transitions).
- ✱ `sync_events` records have no `name`: `{label: "Signal: VkSemaphore=1 Value=122", operation: "signal",
  fence_count, sync_event_index, time_range}`. D3D12 command lists are named "ID3D12CommandList (0)".
- rt_scene: every pipeline is a raw handle and every command buffer "VkCommandBuffer (n)": no debug names.

**Ingest.** Range kinds are read per queue in the "timeline" phase; API events in a new phase **"api"**
(after the timeline is stored, before the metric catalog), page by page, each page inserted as it arrives.
A failing kind on a queue (tool / RPC / protocol error or malformed payload) is logged and skipped; a failing
`api_events` keeps the pages already stored and adds a trace warning "API calls could not be read completely
(n imported): …". Cancellation, timeouts and I/O errors still abort.
- Range ids: (kind code, queue row, Nsight index) order; `index` = submit_index / command_buffer_index /
  pipeline_binding_index / barrier_index / sync_event_index; `frame` = frame containing the start.
- Debug names: pipeline = text before " | " unless empty or a `0x` handle; command buffer = none for
  "<ApiType> (n)" defaults (`Vk*`, `ID3D*`, `CU*`), else as pipelines; others none. Sync name = label, else operation.
- `Action.pipeline` = latest-starting pipeline range on the same queue containing the action start
  (`start <= t < end`, or `t == start`). `Action.label` = "<pipeline debug name> · <base name>" or the base name
  (OIT: "InterlockColor · vkCmdDrawIndexed", "InterlockComposite · vkCmdDraw", "vkCmdDrawIndexed" for the batch
  under the unnamed pipeline).
- Pass labels on queues without markers: "#14 vkCmdDispatch · InterlockColor" when the pipeline has a debug
  name (the label is the pass identity, so a position whose pipeline changes between frames splits). Marker
  pass labels are unchanged.
- `ApiEvent`: `queue_row` from (device_index, queue_index); `action` from `range_indices[0]` for `action` calls;
  `range` for bind_pipeline → pipeline, barrier → barrier, submit → submit; ✱ **`marker` of begin_marker /
  end_marker is the marker it opens/closes**, else the innermost enclosing marker. `frame`: frame containing the
  start; for rangeless calls Nsight's `frame_index` with API frames, else the last frame seen on that queue.
- `store.mark_trace_complete(id)` is the import's last write.

**Store (schema v2).** New tables `queue_ranges(trace_id, id, kind UTINYINT, queue_row, idx, name, debug_name,
start_ns, end_ns, frame)` and `api_events(trace_id, pos, idx, queue_row, frame, function_name, call_type, marker,
action, range_id, start_ns, end_ns)`; `traces.complete`; `actions.pipeline`, `actions.label`. Migration from v1
(in a transaction): `complete` added with default true (old traces stay listed), `label = base_name`,
`pipeline` null. New API:
```rust
pub fn mark_trace_complete(&mut self, id) -> Result<()>;      // last write of an import
pub fn delete_incomplete_traces(&mut self) -> Result<Vec<TraceId>>;
pub fn trace_ids(&self) -> Result<Vec<TraceId>>;             // complete or not (job cleanup)
pub fn trace_complete(&self, id) -> Result<Option<bool>>;
pub fn insert_ranges(&mut self, id, v: &[QueueRange]) -> Result<()>;
pub fn insert_api_events(&mut self, id, v: &[ApiEvent]) -> Result<()>;   // in call order, pageable
pub fn ranges(&self, id) -> Result<Vec<QueueRange>>;
pub fn ranges_packed(&self, id) -> Result<Vec<u8>>;
pub fn api_events(&self, id, offset: u32, limit: u32) -> Result<ApiEventPage>;
pub fn find_api_event(&self, id, action: Option<u32>, range: Option<u32>) -> Result<Option<u32>>;
```
`list_traces` returns complete traces only. `api_events` pages by **position** in call order (stored `pos`,
assigned on insert); `find_api_event` returns that position — the `offset` to request — which equals
`ApiEvent.index` because Nsight's indices are dense. It returns the first event linked to the action (action
wins when both ids are given), else the first linked to the range; ✱ a range nothing links to (command buffers,
sync events) falls back to the first timed event on its queue starting inside it. `range_names` = unique
`coalesce(debug_name, name)` in id order; `action_names` = unique labels.

**App.** `Db::open` (startup, and a store-path switch) deletes incomplete traces and logs
"store: deleted n incomplete trace(s) left by an interrupted import: [ids]". The job runner finds a failed
job's partial trace with `trace_ids()` (incomplete traces are not listed). Commands `get_ranges_packed`,
`get_api_events` (limit clamped to 1..=5000), `find_api_event` as specified.

**Perf** (`cargo test -p store --release -- --ignored --nocapture`, 100k ranges + 300k API events on the 100k-action
trace, warm median): `ranges_packed` 11.4 ms (< 30); `api_events` 500 at offset 0 / 150k / end 1.3 ms (< 10);
`find_api_event` by action 0.4 ms, by range 0.6 ms, by range with time fallback 1.6 ms (< 5). Inserts: 100k
ranges 66 ms, 300k events in 30 pages 331 ms. `trace_detail` with 100k unique action labels + ~60k range names
28 ms.

**Live** (`smoke_import`, ngfx-mcp 2026.4, default import options):
- OIT: job 0.68 s — open 0.18, timeline 0.015, frames 0.021, **api 0.010**, metrics 0.024, series 0.07, values 0.33 s.
  55 ranges (23 unique names), 169 API events, 6 unique action labels.
- rt_scene (long16000): job 125 s — open 10.6, timeline 1.7 (17,000 actions + 31,000 other ranges), frames 0.2,
  **api 2.6 s (60,500 events, 7 pages)**, series 83, values 26 s. Reads: `get_ranges_packed` 20 ms
  (31,000 ranges, 17,026 unique names), `get_api_events` 500 @ 30k 6.9 ms, `find_api_event` 2.4 ms,
  `get_trace_detail` 46 ms.

## Memory analysis (roadmap item 5, 2026-11-20)

Details, definitions and real numbers are in docs/MEMORY_ANALYSIS.md.

- **Command** `get_memory_analysis(traceId, passKey?, frameStart?, frameEnd?, t0Ns?, t1Ns?)` → `MemoryAnalysis`
  (`crates/model/src/memory.rs`, mirrored in `src/api/types.ts`). `passKey` = the pass's instances in the frame
  range (all frames without one); else `[t0Ns, t1Ns)`. Reads only the stored all-metrics series.
- **Calibration**: the `tools/mem-calibration` result files, built in from `tools/mem-calibration/results/` and
  registered at startup from `<app data>/calibration/` and `$HODR_PROFILER_CALIBRATION_DIR` (the old `GPU_PROFILER_CALIBRATION_DIR` is still
  read as a deprecated fallback). Matched by GPU name and clocks (GPC 1%, VRAM 0.5%); no match = `calibration: null` + `calibrationNote`, never a guess.
- **Units**: bytes, share of time active (limiting counter ≥ 5% of Nsight's peak per PM sample), % of the
  calibrated achievable while active (mean, p90) and a verdict (`full_speed` ≥ 85%, `bursts`, `below`,
  `far_below` < 40%, `idle`, `no_data`).
- **Latency**: measured (Nsight latency per read, read-byte weighted) vs expected (calibrated levels weighted by
  L1 hit bytes and VRAM bytes / L1 miss bytes); the excess split over filtering / queueing / bank-conflict causes
  (estimates, flagged) with the rest unexplained; throttle stalls reported apart (before issue).
- **Memory view**: groups `mem_achieved` and `mem_latency_expected` lead the view when a calibration matches. Their
  computed lanes use metric indices ≥ `0xF000` (`MEM_LANE_BASE`); `get_metric_lanes`, range and pass stats compute
  them; `request_metric_window` / `set_metric_focus` expand them into their input series.
- **UI**: Breakdown tab "Memory" block under the selected pass and in the Selection block; refetched at each tenth
  of the metric load.
- **MCP**: `memory_analysis` (pass key / label + frames, or `t0_ns` / `t1_ns`).

## GPU idle, outside-app activity, atomics (2026-11-20)

Details, definitions and real numbers are in docs/GPU_IDLE_AND_ATOMICS.md.

- **Commands** `get_gpu_activity(traceId)` → `GpuActivityCols` and `get_atomics_analysis(traceId, passKey?,
  frameStart?, frameEnd?, t0Ns?, t1Ns?)` → `AtomicsAnalysis` (`crates/model/src/activity.rs`, `atomics.rs`,
  mirrored in `src/api/types.ts`; commands in `src-tauri/src/idle_atomics.rs`). Read-only; the activity columns are
  cached in memory per trace, keyed by `Store::gpu_activity_signature`.
- **GPU Trace has no CPU-side data**: idle gaps show where the CPU did not feed the GPU, not why.
- **Timeline**: idle gaps hatched on the queues' action rows, outliers (> 3 × the median inter-submit gap) tinted
  and labelled at every zoom; row "GPU outside app" under the queues (bursts by place, preemption spans).
- **Panels**: "GPU idle" line in Selected range statistics; "GPU idle" and "Atomics" sections in the Breakdown
  tab (Atomics under the pass and in the Selection block; hidden without atomic traffic; zero rule).
- **Atomics view** after Caches; MCP `metric_catalog view=atomics`.
- **Ray tracing view** after Atomics (`model::RAYTRACING_VIEW`: 12 RT metrics + 3 context lanes, curated); MCP
  `metric_catalog view=raytracing`.
- **MCP**: `gpu_idle`, `atomics_analysis`; 25 tools (26 with `shader_lines`, below).

## Shader profiling preset (schema v12, 2026-11-20)

The third Collect preset, for instruction-level shader data rather than timings. Details and numbers: docs/ALL_METRICS.md
"Shader profiling capture".

- **Preset** `CollectPreset::ShaderProfiling` (serde `"shaderProfiling"`, `src/api/types.ts` `CollectPreset`):
  `pm_bandwidth_limit` 16000 (as Metrics), `real_time_shader_profiler: true`, `pc_samples_per_pm_interval_per_sm:
  model::SHADER_PROFILING_PC_SAMPLES` (100: the 512-cycle warp sampling floor with the shortest PM samples, measured
  2026-11-21, table in docs/ALL_METRICS.md) and `per_line_active_threads_per_warp: true`.
  `metric_set` and `multi_pass_metrics` are left out: Blackwell GB20x has one set (Top-Level Triage) and
  `get_metric_sets` reports `supports_multi_pass_metrics: false`. ✱ On a live app Nsight answers "SASS counter collection
  is only supported on a replayer" and applies `per_line_active_threads_per_warp: false`; `CaptureInfo::timings_perturbed`
  follows what was applied (per-line counters on, or SASS counters found), not the preset.
- ✱ **Effective configuration** (`launch_session` result `trace_configuration`, flat for the applied architecture):
  carries `per_line_active_threads_per_warp`, `multi_pass_metrics`, `metric_set`, `pc_sampling_interval_cycles` (2048 at
  16000 MB/s, 8192 at 4000: the PC sampling interval follows the PM bandwidth, and drops to 512 with
  `pc_samples_per_pm_interval_per_sm` ≥ 100). It does not echo `pc_samples_per_pm_interval_per_sm` (measured 2026-11-21), so
  `CaptureInfo` keeps the requested value. The schema says the target "may disable" the per-line counters "with a warning":
  `ingest::effective_config_notes` turns a `false` (or a different PC sample count) into a collect note on the trace.
- **PC samples and the PM buffer**: the schema describes `pm_bandwidth_limit` as the bandwidth "for PM counters and
  warp-state sampling", so PC samples share the PM budget and buffer. `collect_verified` treats this preset like the
  others (recapture with the stop condition × coverage × 0.85 on "sampling data was dropped"); when it gives up, the
  message says that PC samples share the PM buffer and to lower the frame / submit count (no Timing-preset hint).
- **SASS counters** (`model::SassCounters`, Nsight `sass_counters` of a shader / line in `get_shader_profile`):
  `inst_executed` (warp instructions), `thread_inst_executed_pred_on`, `active_threads_per_warp`; `available: false` and
  zeros in every trace captured without the per-line option. `pred_on_threads_per_warp()` = `thread_inst_executed_pred_on
  / inst_executed` is derived and labelled so everywhere.
- **Capture record** (store table `trace_capture(trace_id, preset, effective_config JSON)`): written by the collect job
  (`jobs::annotate_collected`) for every preset. `Store::capture_info` → `model::CaptureInfo {preset,
  pc_samples_per_pm_interval_per_sm, pc_sampling_interval_cycles, per_line_sass_counters, sass_counters_found,
  timings_perturbed, note}` = `TraceDetail.capture` (`None` for an imported file without SASS counters). An imported file
  whose analysed shaders carry SASS counters is marked perturbed from the data alone. The Session Settings info table
  has no entry for these options (checked on a Metrics trace: "Real-Time Shader Profiler", "Multi-Pass Metrics",
  "Warp State Sampling Interval" only; a shader-profiling trace is still to be checked), so the app's record is the source.
- **Per-line data** (analysis phase "hotspots", step **"lines"**, `crates/ingest/src/shader_lines.rs`): for each shader
  with stall samples in the window, on the window's time range: `get_shader_profile query=performance` (shader samples +
  SASS counters), `get_shader_code query=code_files` (source files, else the intermediate module),
  `query=line_performance` per file (`line_number` / `limit` 10000 pages; every line of the file with `self` samples,
  stall reasons and SASS counters; `total` is null) and `get_shader_code query=source` for the text of the lines with
  data. Lines with samples or executed instructions are kept. ✱ `hotspots_shader` stops at 40 lines whatever the
  `limit`; rt_scene's `gather_far` has 336 sampled SPIR-V lines of 1,226 (line_performance 79 ms, text 13 ms).
  A `Protocol` error (a fixture recorded before this step) ends the step silently; 3 failing shaders in a row add the
  trace warning "Per-line shader data could not be read.".
- **Store (schema v12)**: tables `trace_capture`, `shader_line_shaders(trace_id, shader_index, source_type, samples, sass
  JSON, code_lines, window_start_ns, window_end_ns)`, `shader_lines(trace_id, shader_index, file_index, file, line, text,
  samples, stalls JSON, inst_executed, thread_inst_pred_on, active_threads)`; columns `hotspot_shaders.sass` and
  `shader_hotspots.sass` (JSON `SassCounters`, NULL = not available). The v8–v11 → v12 migration adds the two columns
  (`ADD COLUMN IF NOT EXISTS`); the tables come from the DDL. `HotspotLine.sass`, `ShaderHotspots.sass` and
  `ShaderHotspots.lines_stored` are `serde(default)`.
- **Command** `get_shader_lines(traceId, shaderIndex, sort?, offset?, limit?)` → `ShaderLines | null` (sort `samples` |
  `inst_executed` | `divergence` (fewest active threads first) | `line`; limit ≤ 5000).
- **UI**: the Collect dialog's third card ("Shader profiling", badge "timings perturbed"); Trace info line "Capture:
  Shader profiling capture: timings perturbed · 2,000 PC samples / PM interval / SM · per-line SASS counters", a
  "timings perturbed" badge in the status-bar summary and the note in the warnings; the Shader block's hot lines add
  the active threads per warp per line (< 16 marked) and the shader's executed instructions, and "All N lines with
  data" opens the sortable per-line table (`src/panels/ShaderLinesTable.tsx`). A shader's name under "Stalls by
  shader" now opens its Shader block.
- **MCP**: every tool result naming a perturbed trace (`trace`, `trace_a` / `trace_b`, rows of `traces`) gets
  `timings_perturbed {traces, caveat}` (`profile_mcp::shaderprof::annotate`, in `tools::call`); `trace_overview.capture`;
  `compare_traces` adds a settings warning; `shader_hotspots` lines carry `sass` and the shader `shader_sass`,
  `lines_with_data`; new tool **`shader_lines`** {trace?, shader_index, sort?, offset?, limit? (40, ≤ 400)}: 26 tools.

## MCP: recorded insights and per-frame pass values (2026-11-21)

- **MCP** `insights` {trace?, pass_key? / pass_label?, run_id?, offset?, limit? (20, ≤ 50)}
  (`crates/profile-mcp/src/insights_read.rs`): the trace's stored insights (`Store::insights`, what `list_insights`
  lists, without its source-ref re-check), newest first: `id, run_id, mode` (from `agent_runs`), `created_at_ms, title,
  finding, category, severity, confidence, scope {pass_key, pass_label, action_id, frames, t0_ns, t1_ns}, evidence
  [{kind, metric, value, unit, actual, pass_key, action_id, shader_index, frames, t0_ns, t1_ns}], headroom, fix_candidates,
  source_refs [{file, line, note, origin, shader}], doc_citation`; `total`, `recorded_for_trace` (when filtered),
  `next_offset`. The pass filter matches the scope's or an evidence's pass key, or an action of the pass. The
  description asks the model to call it before a triage / investigate and to build on or contradict earlier findings
  instead of repeating them.
- **MCP** `pass_frames` {trace?, pass_key / pass_label, frame_start?, frame_end?, metrics? (≤ 8, as `pass_stats`),
  sort? (frame | duration | metric, largest first), outliers_only?, offset?, limit? (100, ≤ 500)}
  (`crates/profile-mcp/src/pass_frames.rs`): one pass in every frame of the range as `columns` + `rows` [frame,
  action_id (first action), t0_ns, t1_ns (span of the pass's actions), gpu_time_ns, (actions when a frame has several),
  one cell per metric, outlier]. Durations = `Store::pass_frame_values` (`get_pass_frames`), metric cells =
  `Store::metric_pass_frames` with an unscaled lane (`get_metric_pass_frames`), so they equal the UI's: Nsight's value
  unrounded, `"pending"` while not stored (fetched through `exact::ensure` when the app runs, never estimated), null
  where Nsight has none. `gpu_time {median_ns, p90_ns, median_us, max_us, outlier_frames, outlier_count}`, per metric
  `{name, key, unit, source, frames_with_value, median, p90}` (no median / flags while values are pending); a frame is
  flagged when its GPU time or a metric is above the range's p90 or above 1.5× its median.

## Ray tracing analysis and metric comparison (MCP, 2026-11-21)

- **`raytracing_analysis`** {trace?, pass_key? | pass_label?, frame_start?, frame_end?, t0_ns?, t1_ns?, limit?}
  (`crates/profile-mcp/src/raytracing.rs`, same scope rules as `memory_analysis` / `atomics_analysis`): a pass over a
  frame range, a time range [t0_ns, t1_ns), or neither = the passes casting rays (some frame with >= 1 API or HW ray),
  ranked by median HW rays per frame (`limit` 20, <= 100). Inputs: the Ray tracing view's metrics (`model::RAYTRACING_VIEW`;
  rays read as their "Rays" count sub-metric, Nsight's `.sum`), the 18 PM stall states but Selected (denominator of the
  stall shares) and GPC Frequency. Answer: `rays.api` / `rays.hw` (per frame, total, per second), `rays.recast_ratio`
  (HW / API, only with API > 0), `rt_core` (% of RT core peak), `rt_core_stalls` (Long Scoreboard / MIO Throttle (RTCore):
  Nsight's warps per SM per cycle, cycles = warps × GPC clock × SMs × duration as `atomics_analysis`, share of the stall
  cycles, top stall reason), `rt_shader_warps` (7 stages + derived total; inline RayQuery from compute / pixel shaders, e.g.
  `shaders/rt/indirect.compute`, shows in rays and RT core but not here: `inline_ray_queries` when rays are cast with no stage
  warps), `context` (SM / L1TEX throughput, L1TEX hit rate), `verdict_kind` none / light / rt_core_bound / rt_queue_bound /
  rt_latency_bound / recast_heavy / moderate (checked in that order; also no_data, pending) and `thresholds`.
- **Values**: every metric value is Nsight's (per instance or over the range, via `Store::metric_pass_frames` /
  `exact_range_value`; checked stall metrics may be their sample means); per-frame stats are of those values; computed
  values (totals, per second, ratios, cycles, shares, stage-warp sum) carry a `derived` field saying how. Pending values are
  fetched through the app (`exact::ensure`) or reported as `scope.pending` / `pending_frames`, never estimated.
- **Verdict thresholds** (`raytracing.rs` constants, **provisional**: no real ray tracing capture yet): RT core bound >= 80%
  of peak; queue bound MIO Throttle (RTCore) >= 10% of the stall cycles; latency bound Long Scoreboard (RTCore) >= 25% with
  the RT cores < 60%; light RT cores < 5% and both RT stalls < 5%; recast heavy >= 1.5 HW rays per API ray.
- **`compare_traces`** adds optional `metrics` (1-8 names / indices, resolved in trace_a and matched by name in trace_b) and
  `subs` (as `metric_stats`, derivable only) (`crates/profile-mcp/src/compare_metrics.rs`): each shown pass gets
  `metrics[]` with `a` / `b` = median, p10, p90, n of Nsight's per-frame values, `delta`, `delta_pct`, `noise` (half the
  wider p10-p90 spread) and `significant` (|delta| > noise, >= 3 frames each; the duration rule without its 0.5 µs floor),
  or `pending_frames_a/b`; top level adds `metrics` (units, indices per trace), `metrics_pending_values`, `metrics_note`,
  `nsight_fetch {a, b}`. Default row limit 10 with metrics (25 without). Without `metrics` the answer is unchanged; the
  settings warnings (clocks, PM settings, GPU, shader profiling capture) are reported either way.
- One new tool (`raytracing_analysis`); the tool count in `tests/tools.rs` is set by the integrator.

## Trace screenshots and "Show in folder" (schema v13, 2026-11-26)

- Nsight stores the frame the application presented when the capture ended: `gpu_trace.get_trace_info {query:
  "screenshots", include_data: true, limit?, offset?}` returns the list envelope `records: [{screenshot_index,
  byte_count, payload: {encoding: "base64", byte_count, data}}]` (PNG inline, 8-bit RGB; not an MCP resource;
  without `include_data` only `{screenshot_index, byte_count}`). `range_selector` is rejected
  (`invalid_gpu_trace_arguments`): no frame or time is attached, so the image is trace-level and never pinned to a
  frame. `trace_info.screenshot_count` is 0 for headless, submit-triggered captures. A 1080p PNG is ≈ 3 MB and the
  reply line carries it twice (structuredContent + text, ≈ 8 MB): the stdio reader has no line limit; ingest reads one
  image per call (`limit` 1, at most 8). Recording: `fixtures/mcp/oit_screenshots_small.jsonl.gz` (200×128 downscale).
- Import (and collect, which imports the final `.ngfx-gputrace` Nsight reports) reads them after the summary when
  `screenshot_count > 0`, never failing the import: `trace_screenshots(trace_id, idx, width, height, byte_count, png,
  thumb_png)` (size from the PNG's IHDR, `thumb_png` ≈ 320 px wide RGB, NULL when the image is smaller or not
  decodable) and `trace_screenshot_state(trace_id, screenshot_count, collect_screenshot, read_ms)` (Session Settings
  "Collect Screenshot"). `TraceMeta.screenshotCount` (null = not read) and `collectScreenshot` come from the state
  row. A reported count with no readable image is left unrecorded.
- Traces imported before v13 have no state row: `ensure_trace_screenshots` reads them once from the file (an
  ngfx-mcp session: open, settings, screenshots, close; the store is written after the MCP calls) when it still
  exists, else answers `fileMissing`; a failed read returns `error` and is retried on the next open. A second call
  while one reads answers "already reading".
