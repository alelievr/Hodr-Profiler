# Roadmap

Work queue for the profiler, in order. Status: **running** (an agent is on it), **next**, **queued**, **done**.
Decisions behind each item are in the linked docs; numbers come from measurements on the RTX 5090 rt_scene captures.

## Running

## Next

## Queued

- **Per-line SASS counters need a replayer.** Live captures get "SASS counter collection is only supported on a
  replayer" (2026-11-21). Find whether the documented ngfx-mcp tools can run GPU Trace on a replayed Graphics capture;
  if so, add it as the way to get executed instructions / active threads per line.
- **GPU counters blocked by another app (2026-11-20/21):** every collect failed with "Periodic sampler: GPU BeginSession
  failed status=NVPA_STATUS_ERROR / _INTERNAL_ERROR", a reboot did not help; closing Discord, Steam and Epic (overlays)
  fixed it (Parsec restarted afterwards and captures kept working). Which of the three is not isolated. The collect
  error could say so ("close GPU overlays / monitoring apps").
- Nsight-exact follow-ups: the trace median clock (stall-lane units, range fallback) still takes the median of all
  stored per-action clock values, sample-derived ones included; the timeline's per-action envelopes read the
  sample-derived action values (labelled "PM samples"); `report_insight` range checks fall back to per-action / series
  means when Nsight's range value is not stored; the MCP fetch path (`ExactFetch`) is not exercised against a live
  app yet (tests cover the read-only branch: pending + `nsight_fetch.fetched = false`).
- Per-shader ≈ cycles are totals over the stall-analysed actions while pass rows are per-frame medians: divide
  per frame so they compare directly.
- Cache the stall-lane clock median (≈ 1.5 ms per timeline stall-lane request).
- Timeline pipes are still % of peak; show busy cycles/µs like the stall row.
- All metrics: "Load all samples" while an on-demand load runs turns that load into the full one with its
  workers. Restart it with the RAM-chosen count instead.
- ~~All metrics: per-bucket `value` aggregates for zoomed-out views~~ **done** (2026-11-20, see Done: "Bucket
  aggregates + on-demand loading").
6. **Estimated cycles per hot source line**: same split as per shader (exact stall cycles × the line's share of
   profiler samples per reason), shown on the hot lines and in Claude's tools.
- **Metric load: shader indices per session** (**done for the metric load**, 2026-11-20: each worker maps the
  store's reference shader names to its session's indices; `occupancy_from_store` stays off until the analysis
  maps by name too): the per-shader counters (`…shader-<N>…`) are named by the session's
  shader catalog index, which varies between ngfx-mcp sessions (trace 4: shaders 31 / 32 swap in ≈ 1 session in
  3). The load fetches a series with several sessions, so a stored per-shader series can mix two shaders (metric
  355: 1,487 non-zero samples stored, 6,497 in one session). Map each worker's indices by shader identity, as the
  analysis's stall workers do, then turn on `AnalyzeOptions::occupancy_from_store` (occupancy phase ≈ 240 s → 0.4 s).
- **UI cleanup** (running): app title in the top bar, Breakdown fills the width, "Selected range statistics" panel chosen
  by clicking a timeline lane (no drop-down), trace name once, trace facts and warnings out of the app bar.
- **Breakdown order and pass slices** (2026-12-03, user: "too much information for the panel available all the time";
  "display the stats of the selected range but over all the frames of the capture all the time"). Pass and Selection
  blocks: verdict, then Occupancy and Divergence always shown; Stalls (cycles, per shader, instance), Pipes and
  "Memory & atomics" (memory head, units, latency per read, access patterns, atomics in one place) are folds,
  collapsed by default, open state remembered (`hodr.breakdown.folds`). The pass breakdown always covers every
  analysed frame; a precise selection inside an instance picks a slice applied to every instance (Nsight values over
  each slice span), docs/FEATURE3_PASS_BREAKDOWN.md. To check in the running app: slice load time on rt_scene
  (instances × ~56 inputs). Pass memory / atomics still follow the selection's frames (the exact request plans pass
  instances in the selection's frames).
8. **Collect dialog**: show how long the metric buffer lasts at the chosen bandwidth (and how many frames that is
   at the app's last measured frame time) before capturing. `ingest::collect_verified` already recaptures when
   it overflows; its first live run from the app is still to be checked.
9. **Check the dashed frame lines in the running app** (only covered by tests so far).
10. **Insight hover zoom**: hovering an insight whose scope covers all frames does not zoom the timeline.
11. **Timing + metrics trace pairing**: pair a Timing-preset capture (4000 MB/s, timings within noise) with a
    Metrics-preset capture (16000 MB/s) of the same app, matching passes, so durations come from the low-overhead
    one and metrics from the other.
12. **Capture re-export pooling**: reuse open ngfx-mcp sessions / traces between jobs instead of reopening
    (opening a trace costs ≈ 8–14 s).
13. **IPC wire format**: 16-bit lanes for `get_category_lanes` (≈ 5.5 ms of transfer/decode left per call).

## Not possible with GPU Trace (checked)

- Per-SM map of which shader runs where: no query returns an SM id; counters and samples are GPU-wide. Closest
  real data: "Shaders in flight" (item 3, done).
- Choosing which metrics a capture records: Blackwell has one metric set (Top-Level Triage), no multi-pass.
- Global-memory coalescing (sectors per request): no request counters in that set.
- **Bulk load of a trace's metric samples** (checked 2026-11-20, docs/ALL_METRICS.md "Bulk paths checked"):
  - `ngfx.exe --auto-export` (capture 36.5 s → 60.2 s with the export) and the Workflow profile's `metrics`
    entity give only the 718 whole-trace aggregates. They match MCP `value` within 1e-5, and the loader already
    has them.
  - Neither exists for an existing trace.
  - MCP `samples` stays the only documented source: 0.2–0.5 ms per sample, one sub-metric per call, ≤ 10k per
    page, served one request at a time per process.
  - Nsight Systems GPU Metrics (`gb20x-top`) exports samples ≈ 600× faster per value (27.7 M in 15 s). But it is
    a separate run that cannot overlap a GPU Trace, covers 159 of the 363 metrics, and overflowed after 0.5 s at
    200 kHz.
  - Adopting it would make a second capture backend (pending decision, not queued).

## Pending decision

- **Commit**: items up to the Memory analysis are committed (642c305); commit new work when the user says so.
- Old rt_scene trace 2 (`long16000`, metrics stop at frame 133) holds the two `gather_far` insights; delete it from
  the app when no longer needed.

## Done (uncommitted)

- **Refused PM buffer fallback** (2026-12-06, owner ask: captures failed with "GPU Performance Counters unavailable"
  because every collection asked for the 4 GiB PM buffer). `collect` takes the buffer size; `collect_verified` retries a
  launch the driver refuses ("Periodic sampler: GPU BeginSession failed") with 2 then 1 GiB on a fresh ngfx-mcp
  (`McpCall::restart`), remembers the accepted size for the process, notes it on the trace with the GPU time it holds,
  and names the causes when every size fails. mem-calibration follows. docs/CONTRACT.md "Refused PM buffer". Live
  check: DoF benchmark, submit 21, 30 submits, 4295 MB refused, 2160 MB captured with metrics over the whole trace
  (without `--profiling-debug`, which crashes the app under ngfx-mcp: "Debug layers under ngfx-mcp").

- **MCP capture and job tools** (2026-12-03, user ask: "Add missing features for the MCP (capture, etc.)"; 37 tools).
  The MCP could only read traces imported in the UI. Added `collect_trace`, `import_trace`, `analyze_trace`,
  `estimate_analysis`, `load_metrics`, `job_status`, `cancel_job` (through the running app's job runner,
  `AppControl`), and `trace_screenshot` (an image block, also over stdio). New job log behind the emitter. Agent
  runs cannot start or stop work. docs/AGENT.md "Capture and job tools". Not live-tested yet: a capture started
  from a terminal Claude against the running app.

- **Precise time-range selection** (2026-11-26, user: "drag on timeline should select a PRECISE time range, double
  click on a marker selects the time range of this marker, shift drag or alt drag pans"). Timeline: drag = exact
  `[t0, t1]` (overlay-only preview), shift / alt-drag = pan, double-click on a marker / queue range / action / frame /
  annotation / idle gap = its exact span, double-click on empty space = fit. State: `timeRange` (precise or whole
  frames) with `frameRange` derived (the frames containing it), `src/state/selRange.ts`. Pass-scoped commands and
  `ExactRequest` take `windowStartNs / windowEndNs` (actions overlapping the window, whole actions); the Breakdown
  Selection block, range memory / atomics and idle use the exact span; frame-only data (frame times, analysis frames,
  triage) is labelled "frames N–M, which contain the selection". MCP `get_selection`: `t0Ns / t1Ns` = the selection,
  `rangePrecise`, `viewT0Ns / viewT1Ns`. docs/CONTRACT.md "Precise time selection".

- **Analyse a window on demand** (2026-11-26, user: "these text should be clickable so that it actually analyze
  then"). Backend: `analyze_trace` takes an explicit window (`t0Ns`/`t1Ns`, `frameStart`/`frameEnd`), every run's
  window is recorded (`analysis_windows`, no schema bump) and listed in `AnalysisState.windows` / `partial`;
  duplicates return the covering job; `estimate_analysis` gives the MCP-time estimate with a budget cap; analyze
  `job-progress` carries the trace and window. Series are copied per window (grid traces); "Shaders in flight" stays
  read from the trace start (`occupancyEndNs`, skipped for far windows); hot lines are read once per shader, over the
  first window that saw it (`hotspotWindows`). docs/FEATURE3_PASS_BREAKDOWN.md "Analysis job". UI: every "not analysed" text starts the analysis
  (`src/state/analyseWindow.ts`): the timeline veil labels are links (pointer, `estimate_analysis` tooltip, click =
  the gap's visible part capped to 120 s of Nsight calls, "analysing… n%" over the window while it runs), "Analyse"
  buttons in the SM breakdown menu and the Breakdown tab (selection, else the visible range), the Trace info / status
  bar "not analysed" texts (default window). "Shaders in flight" is greyed beyond `occupancyEndNs`; the Breakdown says
  "partly analysed" over `partial` spans and which window a shader's hot lines were read over.

- **Resizable table columns** (2026-11-26, user: "I also want to be able to resize table columns"). Drag a header's
  right edge (min 28 px), double-click = fit to the rendered cells; widths persisted per table + column key
  (localStorage `hodr-profiler.colwidths.v1`, `src/state/colWidths.ts`, `src/panels/ColResize.tsx`). Pass stats and
  API calls (virtualised grids: grid tracks), Selected range statistics tables and shader lines (HTML tables: fixed
  layout after the first resize), the All metrics browser (CSS variable). Resizing never sorts.

- **Trace screenshot and "Show in folder"** (2026-11-26, user asks "Add a button to open the folder location of the
  original NSIGHT capture/trace" and "get the screenshot too so we can see what we captured in the frame").
  - Schema v13: `trace_screenshots` + `trace_screenshot_state`; import / collect store Nsight's screenshot (PNG +
    ≈ 320 px thumbnail) and the "Collect Screenshot" setting; older traces read theirs lazily from the file on open
    (`ensure_trace_screenshots`). Trace info shows the thumbnail (click: lightbox, fit to window / 1:1), captioned
    "Captured by Nsight at the end of the capture (frame not reported)", or "No screenshot: the app did not present a
    frame during the capture."
  - "Show in folder" (Trace info next to the path, and the trace picker): Explorer with the `.ngfx-gputrace`
    selected; a missing file opens the nearest existing folder and says so. docs/CONTRACT.md "Trace screenshots".
  - The trace picker is a native `<select>`: no thumbnails in its rows.

- **Post-restart round** (2026-11-21).
  - Ray tracing capture: scene_viewer (an app whose shaders are built with debug info) running its path tracer on
    rt_scene (msaa_4x, 16 spp), 10 frames, imported into a store copy through the release app; `raytracing_analysis`
    ran end to end with exact values fetched by the app (1.8 s cold, 0.14 s warm). Indirect lighting pass #1: 2.42 M
    API rays per frame, recast ratio 1.00 (inline
    RayQuery), RT cores 28% busy, Long Scoreboard (RTCore) 25.7% of the stall cycles → "rt_latency_bound"; no RT
    shader-stage warps (inline queries), as documented.
  - Debug-info hot lines are HLSL source lines (e.g. `shaders/rt/helpers.hlsl:139 query.Proceed();`, 29% of the
    shader); the UI opens them in VS Code (`open_source_location` command, `SourceLineLink`, `src/state/sourceLinks.ts`
    normalises DXC's mixed separators); insight source links go through the same command.
  - MCP units: `pass_stats`, `metric_in_range`, `trace_overview`, `pass_frames` labelled every "rate" metric "per
    second", also per-cycle counters (HW Rays Cast is rays/kcycle); they now use the catalog's sub-metric unit
    (`fmt::sub_unit`).
  - Shader profiling preset: sweep measured (docs/ALL_METRICS.md table), `SHADER_PROFILING_PC_SAMPLES` = 100; SASS
    counters are replay-only, so live captures are no longer marked "timings perturbed".
  - Building the shaders with debug info (`-Zi -Qembed_debug`, `-O3` kept) does not change GPU timings: same
    path-traced scene with / without, every pass within ±1.3%, the same spread as two debug runs (±1–2%). `compare_traces` now pairs passes by pass key when the labels differ but both
    traces have the same passes and API calls (`matched_by_pass_key`; test `compare_traces_pairs_relabelled_passes_by_key`).
  - Pipeline debug names that are absolute shader paths (`<path>/file::kernel`) are shortened at import to
    `render.graphics::frag` (`derive::shorten_path_name`): pass labels stay readable and carry no extra "/".
    Traces imported before keep the long names until re-imported.

- **MCP gaps closed** (2026-11-21, user ask "Is there anything missing in the mcp of our app?" then "do 1 to 6"; 29 tools).
  - Debug-info guidance (`DEBUG_INFO_NOTE`, triage guide, docs/AGENT.md) says how to build shaders with debug info
    (DXC `-Zi -Qembed_debug` with `-O3` kept, glslang / glslc `-g`, slangc `-g`; without it, map by entry point with
    `find_shader_source`); the guide says what changes in such captures (source lines, pass names, same -O3 code).
  - `metric_catalog` description lists the atomics / raytracing views; the guide has a ray tracing step.
  - New `insights` (read recorded findings before a triage), `pass_frames` (per-frame values with outlier flags),
    `raytracing_analysis` (rays, recast ratio, RT core busy, RTCore stall cycles, provisional verdict thresholds) and
    `compare_traces metrics=[…]` (per-pass metric deltas with the p10-p90 noise rule). Nsight values only; pending
    values fetched through `exact::ensure`. Tests: `tests/insights_frames.rs`, `tests/raytracing_compare.rs`.
  - Open: verdict thresholds and the per-action ray counts (`rtcore__rays*.sum`) are unchecked on a real ray tracing
    capture; `compare_traces` rejects non-derivable sub-metrics (e.g. "API Rays Cast / Rays") like `metric_stats`,
    though exact values do not need the derivation; no absolute noise floor on metric significance; no "debug info
    differs" settings warning.

- **Ray tracing layout** (2026-11-20, `crates/model/src/raytracing.rs`). User ask: "add a raytracing layout with dedicated
  raytracing metrics". The Blackwell Top-Level Triage set has 12 RT metrics: RTCORE Throughput, API Rays Cast, HW Rays
  Cast, 7 ray tracing shader-stage warp counters (PC sampler) and the 2 RTCore stalls. The view shows them plus SM /
  L1TEX throughput and the L1TEX hit rate as context (15 lanes), curated like Atomics; MCP `metric_catalog
  view=raytracing`. Test: `crates/ingest/tests/raytracing_view.rs` (every RT metric of the catalog is a lane).
- **Shader profiling preset + every per-line shader line** (docs/CONTRACT.md "Shader profiling preset", docs/ALL_METRICS.md
  "Shader profiling capture", schema v12, 2026-11-20). User ask: "Capture with all shader instruction profiling … not for
  being precise in terms of timings, but it gets all the data for detailed profiling."
  - Collect dialog: third preset **Shader profiling** (16000 MB/s, `pc_samples_per_pm_interval_per_sm` 2000,
    `per_line_active_threads_per_warp`), card and badge "timings perturbed". `collect_verified` recaptures on dropped
    samples as for Metrics (PC samples share the PM budget per the schema) and notes Nsight's effective-config changes.
  - Every collected trace records its preset + Nsight's effective configuration (`trace_capture`); a shader-profiling
    capture, or any trace whose shaders carry SASS counters, shows "Shader profiling capture: timings perturbed" in Trace
    info, a status-bar badge and the warnings; every MCP result naming it carries `timings_perturbed`.
  - The analysis reads every line with data of each sampled shader (`line_performance`; Nsight's `hotspots_shader` stops
    at 40) with Nsight's SASS counters per line (executed instructions, predicated-on threads, active threads per
    warp) when present: Shader block "All N lines with data" table (sort by samples / executed / divergence / line),
    active threads per warp on the hot lines, MCP `shader_hotspots` (`sass`) and new `shader_lines` (26 tools).
  - Measured on the existing Metrics trace `rt_bw16000_s300` (whole trace): 24.8 M PC samples, 38 shaders;
    `gather_far` 336 sampled SPIR-V lines of 1,226 (40 kept before), `line_performance` 79 ms + text 13 ms; SASS counters
    `available: false` on every shader and line (Metrics preset); Session Settings has no entry for the new options;
    `scoreboard_producer_summary` and `instruction_mix` give family / operation / pipe codes with empty names
    (not imported). Blackwell: `get_metric_sets` → one set, `supports_multi_pass_metrics: false`.

- **Nsight-exact values everywhere** (docs/ALL_METRICS.md "Nsight-exact values", schema v11, user decision
  2026-11-20: "we require the same metrics as Nsight displays"). Every per-pass / per-frame / per-range value shown
  in the app or returned by the MCP tools is Nsight's `value` over that instance or span, cached in the store
  (`action_values` exact, `metric_range_values`): Pass stats columns of every view, Selected range statistics,
  the Breakdown's Selection block, memory and atomics analyses, `metric_stats` / `pass_stats` / `top_passes` /
  `metric_in_range` / `range_stall_cycles`. Missing values read "…" (tooltip: N of M instances loading) and are
  fetched on demand, selection first, then the visible rows × columns, then the sorted column; the newest request
  replaces the queued exact work; nothing whole-trace × all-metrics is ever queued automatically. The 17 "Stalled
  on X" metrics stay local from the samples after a per-trace spot check (`exact_checks`; a failure warns and
  falls back to Nsight). Sample-defined figures (zoomed-in lane samples, outside-app bursts, idle spans inside
  actions, PM-sample min / max) are labelled. `metric_catalog` reports each metric's data state. Trace 6
  (100 frames × 34 passes, 2 workers by the RAM rule): before, 30,600 of 40,800 Overview cell values were
  sample-derived; selected pass × 12 Overview columns exact in **10.8 s cold** (≈ 10 s opening the workers),
  every pass × Overview in 18.9 s; warm, the selected pass × 7 Caches columns in **0.47 s**, one lane in 0.24 s,
  every pass × Caches (23,800 values) in 6.8 s, a 10-frame span × 12 lanes in 0.20 s. Spot checks: 17 of 17 stall
  metrics equal (max rel err 0); 50 of 50 shown values equal to direct Nsight `value` calls (% of peak, hit
  rates, counts, GB/s, cycles, GPC Frequency; a pass and a frame range). The MCP schema has one `range_selector`
  per call and no batch tool: ≈ 1–1.3 ms per value per ngfx-mcp process. Release app: selecting a pass → its
  row and Selected range statistics exact in 0.81–1.06 s with the workers open (8.8 s cold), 3–6 ms cached.

- **Bucket aggregates + on-demand loading, no automatic full load** (docs/ALL_METRICS.md "Bucket aggregates",
  schema v10, 2026-11-20). Zoomed out, each lane is Nsight's `value` over each bucket of a power-of-two grid (≈ 1,024
  per view, coarse level first), cached in `metric_buckets` (any coarser zoom reuses them); zoomed in (< 2,000
  samples in view) the samples of the span replace them. Tooltips say "Nsight average over 256 µs buckets; zoom in
  for samples", values read "≈", the gutter "≈ avg" / "≈ partly". Import and analysis start no metric load; "Load
  all samples" (browser, Trace info) is the explicit, resumable full load; the browser shows each metric's data
  (full / N% / ≈ buckets / –) and pinning loads its samples. `metric_range_values` caches Nsight's value over any
  range for the Nsight-exact follow-up. Fresh import of trace 4's capture, 4 workers: every lane of every view
  within **10.4–11.6 s** of a cold start (≈ 10 s opening the workers), the view level in 14.5–33.5 s; switching
  views with the workers open 0–2.7 s; zoom to 10 ms → samples 1.2–9.6 s; +7.6 MB for all 9 views' buckets;
  ≈ 20 GiB for the 4 ngfx-mcp processes. Before: a zoomed-out view of an unloaded trace waited for whole series
  (≈ 3 min for trace 5's Overview), and every import queued a 12-minute full load.
  - Shader indices per session fixed in the metric load (workers map per-shader metrics by name to the store's
    reference indices); worker budget shared with the analysis's stall workers (`LIVE_WORKERS`).


- **Analysis reuses the loaded series + parallel stall sampling** (docs/FEATURE3_PASS_BREAKDOWN.md, ALL_METRICS.md
  "One copy per series"). Trace 4, 100 frames, 3,400 actions, analysis results cleared, loader series kept:
  **1,077 s → 486 s**. Open 9 → 8 s; metrics 103 → 100 s (unchanged, per-action values); stalls 202 → 114 s
  (2 ngfx-mcp processes by the RAM rule at 17–20 GiB available: 98.8 ms per action per process, 49.5 ms wall);
  series 523 → 1.1 s (57 series reused, 0 samples fetched, 2.45 M copied); occupancy 240 → 261 s (still paged
  in-session, see the queued per-session item; 0.4 s from the store); hotspots 0.9 s. Peak 9.3 GB for the two
  processes (min 10.1 GiB available). Range switches scale with processes (1 / 2 / 3: 89 / 97 / 100 ms each).
  Results equal the earlier analysis: 2,300 of 2,300 stall actions identical, 26 of 26 occupancy series, all 34
  pass breakdowns within 7e-16, samples within f32 rounding (5.96e-8).
  - `metric_values` is the one store of every fetched base series (load and analysis share the page writer,
    which merges coverage under one lock). `series_reused` was 0 because an earlier 4-frame analysis had left a
    few samples of each series in `samples`, and the old copy only ran into an empty `samples` series.
  - Shader catalog order is not stable between ngfx-mcp sessions (trace 4: shaders 31 / 32 swap in ≈ 1 session
    in 3, pipeline indices always differ): stall workers map shader indices by identity.

- **GPU idle gaps and outside-app activity** (docs/GPU_IDLE_AND_ATOMICS.md). Trace 4 (rt_bw16000_s300): idle
  between submits 76.95 ms of 262 ms in 299 gaps (median 227.9 µs, p90 366.3 µs); 5 outliers > 3 × median
  (683.6 µs): 2,208.6 µs (9.7×, 34.98–37.19 ms, submits 41 → 42), 979, 757, 752, 734 µs; inside submits 6.91 ms in
  2,409 pieces (max 20.9 µs). 914 outside-app bursts (engines merged): 806 at a submit boundary (≤ 100 µs), 104
  inside submits between actions, 4 elsewhere (inside two outlier gaps, copy + 3D front end), 0 periodic; 0 of
  25,979 samples inside draws / dispatches idle (no preemption). Timeline hatching + outlier labels, row "GPU
  outside app", GPU idle totals in Selected range statistics and the Breakdown Selection block, MCP `gpu_idle`.
  `get_gpu_activity` 17–27 ms once per trace (cached), 156 KB. GPU Trace has no CPU-side data: the gaps say where,
  not why.

- **Atomics layout** (docs/GPU_IDLE_AND_ATOMICS.md). Atomics view (15 lanes in 6 groups, every catalog metric
  naming atomics, resolved by name), Breakdown "Atomics" section for the pass and the Selection block (traffic by
  kind, L2 atomic unit busy share + level while active, L2 hit rate, shared bank conflicts per request + overhead,
  LG / MIO / Long Scoreboard / Membar cycles, verdict; hidden without traffic; zero rule), MCP `atomics_analysis`
  (also lists the passes using atomics). Trace 4: 7 passes with light atomics (global: AS build, reset, enumerate
  2.6 MB / 100 frames, prepare; shared: compute_coc_tiles 6.2 MB requested with 99% data-stage overhead,
  0.026 conflicts per request). OIT spinlock (trace 3): LockColor draw 137 MB of image atomics per frame, 324 GB/s,
  VidL2 atomic unit 11.6% busy (12.6% while active, p90 18%), L2 hit 94.5%, verdict moderate. The global counter
  includes surface atomics on this GPU (both read 410.8 MB on OIT): counted once. `get_atomics_analysis` 6–13 ms
  (few frames), 37–45 ms (all frames).

- **Calibration bandwidth rerun** (`tools/mem-calibration`, result `results/nvidia-geforce-rtx-5090_2026-11-20.json`,
  the app uses it as the newest match; latency reused from the 2026-11-19 captures). New global-load variants
  (`shaders/bw_ld.comp`: 32/64/128-bit, 4/8/16 loads per iteration, qualifiers, occupancy, footprints, grid-stride),
  same capture settings and clocks (GPC 2017.5, VRAM 13788 MHz, CUDA context), 0 rejections. References: L1 126.2
  B/clk/SM (was 80; published 117.6), L2 5443 GB/s (was 4756; texture 5357), VRAM 1362 GB/s (was 1360: the
  capture-clock ceiling for every variant). Cause of the old numbers: the 2026-11-19 kernel spilled registers to
  shared and local memory (L1TEX data stage 96% with 77% loads; spill stores written to L2 = 1.22 L2 bytes per
  loaded byte). Spilling cases are marked `excluded`; the L1 limiter uses the Local+Global data-stage counter.

- **7. Analysis window = 100 frames by default** (`ingest::analyze::DEFAULT_MAX_FRAMES`), no time cap on the stall
  phase (cancellable, resumable; only actions < 1 µs skipped once range switches are expensive). Trace 4: all 100
  frames analysed in 18 min (stalls 2231 actions at 91 ms each, 2044 with samples, every frame covered; series
  9 min; occupancy 4 min); no warnings left.

- **5. Memory analysis** (docs/MEMORY_ANALYSIS.md): per pass (frame range) and per selected range, in the Breakdown
  tab (pass + Selection block), the Memory view (calibrated groups) and MCP `memory_analysis`.
  - Per unit (L1TEX global / local, L1TEX texture / surface, groupshared, L1TEX ↔ XBAR, L2, XBAR ↔ L2, VRAM): bytes,
    share of time active, throughput while active vs the calibrated achievable peak, verdict "full speed when
    accessed?".
  - Latency per read measured vs expected (calibration weighted by L1 hit bytes and VRAM bytes / L1 miss bytes);
    the excess attributed to heavier filtering, L1TEX / L2 / VRAM queueing, links, bank conflicts (estimates) and
    throttle stalls reported apart.
  - Access patterns: bank conflicts, spills, hit shares, texture sectors / quad, texel sizes, mips, filtering,
    TSL1; global coalescing "not measurable" (no request counters).
  - Calibration from the result JSON by GPU name + clocks (built in + `<app data>/calibration/`); none = said so.
  - rt_scene gather_far (100 frames): L1TEX texture 49% of achievable while active (84.5% of the time), L2 7%;
    texture 144 vs 117 cycles expected (filtering ≈ 11, L1TEX queueing ≈ 17), global 70 vs 55.
  - Metric load RAM floor: a worker retires under 6 GiB available and comes back at ≥ 13 GiB.

- **4. All GPU metrics, in layout views** (docs/ALL_METRICS.md, schema v9):
  - All 363 metrics of a capture are stored in the background. Sub-metric 0 is stored per PM sample and the other
    sub-metrics are derived from it (checked against fetched samples). Ratios keep 0/0 = no data.
  - The load runs beside the job queue:
    - 4 ngfx-mcp workers, fewer when free RAM is low (**since 2026-12-04: 1 worker, one ngfx-mcp process in the
      app at a time**: parallel Nsight processes destabilise the driver, captures lost their NVIDIA markers; a job
      stops the running load, which resumes after it; docs/ALL_METRICS.md "Load job");
    - order: the analysis window, then the view in focus, then the rest;
    - resumable and cancellable, with progress on the job UI;
    - starts after the analysis, or from "Load all metrics".
  - On-demand window fetch at top priority. Lanes are greyed "loading…" until stored, never drawn as zeros.
  - Views: Overview, Compute, Stalls, Occupancy, Memory, Caches, Graphics, System, plus the "All metrics" browser
    (search, pin any metric as a row and a pass column). They replace the metric picker. Stalls and pipes are in
    cycles, and every % says what it is of. MCP tools: `metric_catalog`, `metric_stats`.
  - rt_scene trace 4 (100 frames, 43k samples):
    - full load **710 s** with 4 workers;
    - analysis window of every metric stored after **34 s**;
    - 12.6 M samples fetched; 63 zero series skipped; 59 reused from the import;
    - 353 sub-metrics derived (173 checks, 0 failed); 2 Peak IPC constants not derivable;
    - store 32.5 → 63.2 MB (2.4 B/sample);
    - ngfx-mcp peak 17.2 GB (4 × 4.3 GB);
    - `get_metric_lanes` per group median 15.7 ms, worst 36.8 ms over the whole trace, ≤ 10.9 ms over 10 ms;
    - pass stats per view 12–40 ms.

- **Polish pass: names, labels, warnings, zeros** (docs/FEATURE3_PASS_BREAKDOWN.md "Display names, pass labels,
  warnings and zeros", schema v8):
  - A stall reason that shows as 0 is hidden. One that is 0 in the median frame but not in others goes on a dim
    "non-zero in some frames only" line with p95 / max. The same rule covers the ≈ cycles legend, the Selection
    block, pipes and the MCP.
  - Analysis warnings are replaced by the latest run's, without duplicates. The real store was cleaned by the v8
    migration (backup taken first).
  - Shaders are shown by their entry point, with the file as secondary text: resolved by shader index, then by
    module hash, and stored.
  - Passes in traces without debug names are labelled with their shaders ("#26 gather_far · vkCmdDispatch"), with
    a tooltip saying where the name comes from.
  - The Math pipes header is one row.
  - rt_scene trace 4: 21 passes labelled from stall samples. A re-analysis would label the rest from the pipeline.

- **3. "Shaders in flight" timeline row** (docs/FEATURE3_PASS_BREAKDOWN.md "Shaders in flight"): per-shader warp
  occupancy (Nsight "Per Shader Warp Occupancy", named by entry point) read by the analysis job for the window
  (resumable, non-zero samples only, schema v7), drawn as stacked bands in % of the GPU's warp slots (collapsed:
  dominant shader, brighter with total occupancy); the stall row's tooltip lists the resident shaders; click a
  band → the Breakdown tab's Shader block (stalls ≈ cycles, occupancy, passes, hot lines); MCP
  `shaders_in_flight`. rt_scene trace 4: `gather_far` holds 74.4% of the warp slots during its 1 ms dispatch
  (35.7 warps/SM, 100% for ≈ 725 µs then a ≈ 280 µs tail) with nothing else resident; `get_category_lanes`
  0.7–1.9 ms on the real store.

- **Memory latency / bandwidth calibration** (`tools/mem-calibration/`, result
  `results/nvidia-geforce-rtx-5090_2026-11-19.json`): global L1 27.1 / L2 343.3 / VRAM 755.3 cycles (TLB +9), texture
  88 / 398 / 819 (+24 bilinear), shared 21; full speed under capture clocks: L1 80 B/clk/SM, L2 4756 GB/s, VRAM
  1360 GB/s, shared 127 B/clk/SM. Clocks locked 2017.5 MHz GPC / 13788 MHz VRAM (CUDA context = P2 state).
- **Stall and pipe cycles** (`docs/FEATURE3_PASS_BREAKDOWN.md`): stall reasons as cycle counts, Issuing apart, every
  non-zero reason; ≈ cycles per shader; Math pipes foldout; range-selection stats (`get_range_stall_cycles`); MCP
  `cycles` / `est_cycles` / `range_stall_cycles`. rt_scene gather_far: 342 M SM-cycles per frame, 4.12 G Long Scoreboard.
- API calls, debug names, queue range rows; SM breakdown categories; MCP server, Claude runner, Claude panel.
- Dashed frame boundaries on the timeline.
- Metric buffer guard: captures that drop PM samples are recaptured with fewer frames, never imported.
- Clean rt_scene recaptures imported (traces 4 and 5).
