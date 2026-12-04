# Feature 3: per-pass SM breakdown (pipes, stalls, memory, divergence, occupancy)

Status: spec, 2026-11-19. Builds on CONTRACT.md (features 1 and 2). Merge this into CONTRACT.md once
feature 2 has landed.

The user's ask: per pass, show where the SM's cycles went: ALU / FMA / XU / tensor pipe usage, stall
types, memory operations, branching and divergence. All of this exists in a GPU Trace already. The app
imports only `DEFAULT_METRICS` (7 metrics) and has no view for the rest.

## What Nsight gives us (verified on the OIT trace, 2026-11-19)

1. **PM metrics in every GPU Trace (359 in the catalog)**, read per action with `get_metric_data
   query=value` (same path as the existing per-action values, about 0.6 ms per action per metric).
   - Pipe metrics are "% of peak sustained issue rate".
   - Stall metrics are "average warps per SM in this state per cycle".
   - The full list is under "Breakdown metric set" below.
2. **Stall reasons from PC sampling**: `gpu_trace.get_shader_profile query=performance kind=shader
   shader_index=S range_selector={type: queue_range, queue_range_kind: actions, queue_index: Q,
   queue_range_index: A, device_index: 0}`.
   - Returns `performance.sample_count` and `stall_reasons[] {type_index, sample_count,
     percent_of_scope}` for that shader inside that action's time window.
   - Measured at under 1 ms per call. Calls on the same range should be kept consecutive, because
     range changes update GTAPI state.
   - Stall type names come from `get_shader_catalog query=stall_reason_types`: 17 types with `name`,
     `short_name` and `color_rgba` (Selected, Not Selected, Barrier, Sleeping, Branch Resolving, Wait,
     Long Scoreboard, Short Scoreboard, MIO / LG / Tex / Math throttle, No Instruction, Dispatch,
     Drain, Membar, Misc).
   - **Attribution is by time window, not by draw.** Overlapping work from the previous or next draw
     leaks in. Keep only the shaders of the action's pipeline. `get_shader_catalog query=pipelines`
     gives `{name, pipeline_index, shader_indices}`; match its `name` to the pipeline queue range's
     name or debug name from feature 2. When the pipeline is unknown, keep every shader with
     samples > 0 and flag the result as "mixed".
   - Example (OIT): `InterlockColor` draws, fragment shader: LGSB (long scoreboard, i.e. waiting on
     L1TEX/memory) 87%, WAIT 5%, SELECT 2%, about 15k samples per 420 µs draw.
   - Sample density at the default warp-sampling interval (8192 cycles) on the 5090 is roughly
     50 samples per µs of fully occupied GPU. At 16000 MB/s (2048 cycles) it is about 4× that. Passes
     under 2 µs have too few samples: show the sample count and a low-confidence badge under 200.
3. **Static per-shader data**: `get_shader_analysis query=instruction_mix kind=shader` returns
   instruction counts per (family, operation, pipe) code with empty names.
   - It is static (compiled SASS), not the executed instruction mix. Store only the total instruction
     count per shader.
   - Low priority; skip if time is short.

### What we still can't get (unchanged)

- **Executed instruction counts per pipe / opcode** (`sass_counters`): replayer-only and not exposed
  by `export_gpu_trace`. Pipe % of peak is the closest proxy.
- **Branch instruction counts.** Branching shows up only as the "Branch Resolving" stall,
  active / predicated-on threads per warp (divergence), and the static mix.
- **Per-SM and per-warp breakdowns.**

## Breakdown metric set

`model::BREAKDOWN_METRICS`, as display names, which is what `ImportOptions.metrics` takes. Groups are
for the UI.

- **pipes** (% of peak): SM Issue Stage Throughput, SM ALU Pipe Throughput, SM FMA Pipe Throughput,
  SM FMAHeavy Pipe Throughput, SM XU Pipe Throughput, SM Uniform Pipe Active, SM ALU 64-bit Pipe
  Throughput, SM Tensor Pipe Active, SM Throughput; ✱ (2026-11-20) SM FMA Pipe Active, SM FMAHeavy Pipe
  Active (counted busy cycles, % of peak), Active Threads Per {ALU, ALU 64-bit, FMA, FMA Heavy, XU}
  Instruction (ratios, lanes of 32), SM Tensor Instructions with {FP16, Integer} Output (sub-metric 1,
  "(Total)": instruction counts)
- **stalls** (avg warps per SM; ✱ reported as stall cycles, see "Stall cycles" below): Stalled on Long Scoreboard, Stalled on Short Scoreboard, Stalled on Wait,
  Stalled on Math Pipe Throttle, Stalled on MIO Throttle, Stalled on LG Throttle, Stalled on Tex
  Throttle, Stalled on Branch Resolving, Stalled on Barrier, Stalled on Membar, Stalled on No
  Instructions, Stalled on Dispatch Stall, Stalled on Drain, Stalled on Sleeping, Stalled on Selected,
  Stalled on Not Selected, Stalled on Misc, Stalled on Long Scoreboard (RTCore), Stalled on MIO
  Throttle (RTCore)
- **divergence** (threads / warp, out of 32): Active Threads Per Warp, Predicated-On Active Threads
  Per Warp, Threads Launched Per Warp
- **memory**: L1TEX Throughput, L1TEX LSU Data-Stage Throughput, L1TEX Texture Data-Stage
  Throughput, L1TEX Hit-Rate, VidL2 Throughput, VidL2 Sector Hit-Rate, VRAM Total Bandwidth, SM
  Bandwidth to Global Memory, SM Bandwidth to Local Memory, L1TEX Shared Memory Bandwidth, SM
  Bandwidth to Texture Memory, SM Bandwidth to Surface Memory, SM Inst. Latency per Local/Global Read,
  SM Inst. Latency per Texture/Surface Read
- **occupancy**: Vertex/Tess/Geometry Warps, Pixel Warps, Sync CS SM Warps, Unallocated Warps in
  Active SMs, Pixel Register Allocation, VTG Register Allocation, CS Register Allocation (Sync), Shared
  Mem CLQ0 Allocated, Active Thread Groups in SM (sync)
- ✱ **clock** (no UI section): GPC Frequency (sub-metric 0, MHz = SM cycles per µs), read only to turn
  warps and % of peak into cycles.

Metric names can repeat in the catalog with different `base_id`s (e.g. two "Unallocated Warps in
Active SMs"). Resolve each one to the first sub-metric of the catalog entry whose `name` matches,
preferring the `Top_Level_Triage.`/`GPUTrace.` variant, and record the `full_id` used. A missing
metric is skipped and logged, never fatal: older architectures have fewer metrics.

## Analysis job (keeps import fast)

- Import stays as it is. The trace becomes visible and `complete` as soon as the normal import ends.
- A second job `analyze_trace {traceId, frames: Option<u32>}` → JobId is queued automatically after
  every import or collect. It can also be started from the UI and cancelled. Job kind is "analyze";
  progress phases are "metrics" and "stalls".
- **Window:** the first `frames` frames with metric coverage (default: all covered frames up to a
  budget of about 30 s of MCP time, estimated as actions × metrics × 0.6 ms). Record the window used.
- **Metrics:** per-action `value` for `BREAKDOWN_METRICS` not already imported, over the window,
  stored like the existing per-action values. Existing pass stats then work for these keys unchanged.
- **Stalls:** for every action in the window that has shader work (draw / dispatch / trace rays),
  store `(action, shader_index, type_index, samples)` rows plus `(action, shader_index, total
  samples)`. Store the shader catalog (`index, name, stage, file, pipeline indices`) and the stall
  types (`index, name, short_name, color`).
- **Resumable:** analysis rows are append-only per action. A re-run skips actions already analysed,
  and a cancelled run keeps what it finished.
- `TraceMeta` gains `analysis: {state: "none" | "partial" | "done", frames: u32}`.
- ✱ **Explicit windows (2026-11-26, user: "these text should be clickable so that it actually analyze then").**
  `analyze_trace {traceId, t0Ns?, t1Ns?, frameStart?, frameEnd?}` analyses that window instead of the default one
  (the intersection when both a time and a frame range are given; actions *starting* in it, clipped to the metric
  coverage, as the default window). Each run's window is a row of `analysis_windows` (created by the DDL, no schema
  bump; traces analysed before get their default window from `traces.analysis_*` on open), `done` once the run
  finishes. `AnalysisState` lists them:
  - `windows`: every analysed window, merged and sorted (feeds the timeline's `analysedWindows`);
  - `partial`: the parts of `windows` no finished run covers (running, cancelled, failed): label their figures;
  - `occupancyEndNs`: "Shaders in flight" is read over `[0, occupancyEndNs)` only (see below);
  - `hotspotWindows`: the spans the stored hot lines / per-line data were read over.
  `frames` / `windowStartNs` / `windowEndNs` keep describing the default window (an explicit run leaves them, and
  sets only `state`).
  - Phases: **metrics** (per-action values) and **stalls** (per-action samples) are per action: any set of windows
    is exact. **Series** (breakdown lanes, `samples`): with the PM grid each window copies its own grid samples
    from the all-metrics store, fetching only what it lacks (`copy_missing_metric_values_to_samples`), so a window
    anywhere reads only itself; without a grid (old traces) a series is still paged from its stored end, i.e. it
    covers `[0, window end)`, correct but costlier. **Occupancy** ("Shaders in flight") is paged per shader from the
    trace start (`next_offset` / `checked_end_ns`): an explicit window extends it only when the unread part before
    it is at most `OCCUPANCY_EXTEND_FACTOR` (4) × the window, else the phase is skipped for that window and
    `occupancyEndNs` stays before it: the UI must grey "Shaders in flight" outside `[0, occupancyEndNs)` (zero there
    means "not read", not "no shader resident"). **Hotspots / per-line data** are read over the run's window, per
    shader; an explicit window reads only the shaders no window read yet (a default-window run re-reads its
    window as before), so each shader's lines cover one window (its record's `windowStartNs/EndNs`; all of them in
    `hotspotWindows`), not every window it ran in: label them with their window.
  - Duplicates: a request that a queued or running analyze job of the trace already covers (same default window, or
    an explicit window containing the requested one) returns that job's id; anything else is queued (FIFO, one job
    at a time). Cancelling keeps what was finished; the window stays `partial` until a run over it finishes.
  - `job-progress` of an analyze job carries `traceId`, and `windowStartNs` / `windowEndNs` for an explicit window
    (the default window's span is in `partial` once the run starts).
  - `estimate_analysis {traceId, t0Ns, t1Ns, budgetMs?}` → `AnalysisEstimate` (store reads only, no MCP): actions,
    value calls still missing, stall actions, series and occupancy samples still to read, and the estimated MCP
    time (0.6 ms per value call, 0.18 ms per sample, the stall prior per action). With `budgetMs` the end moves
    earlier until the estimate fits (`capped`, `t1Ns` < `requestedT1Ns`).

## Commands

- `analyze_trace {traceId, frames?, t0Ns?, t1Ns?, frameStart?, frameEnd?}` → JobId (✱ explicit window, see
  "Analysis job"; a covering queued / running job's id instead of a duplicate).
- ✱ `estimate_analysis {traceId, t0Ns, t1Ns, budgetMs?}` → `AnalysisEstimate`.
- `get_pass_breakdown {traceId, passKey, frameStart?, frameEnd?, windowStartNs?, windowEndNs?, sliceStart?, sliceEnd?}` → `PassBreakdown` (the window: only the pass instances overlapping a precise time selection, docs/CONTRACT.md):
  - ✱ (2026-12-03, user: "display the stats of the selected range but over all the frames of the capture all the
    time") The UI always asks for every frame: a frame selection no longer scopes it. A precise selection inside an
    instance becomes a **slice** `[sliceStart, sliceEnd]` (fractions of the instance's duration, the instance it
    overlaps most; `selRange.passSliceOf`); one holding an instance whole = whole instances. Each analysed instance
    then counts over `[start + a·d, start + b·d)` with Nsight's value of every input over that span
    (`metric_range_values`, asked for with `request_exact_values` ranges; `clippedSpans`, `pending`, `pendingLanes`),
    so the slice gets medians and p5–p95 across frames. `stalls` (profiler samples, no timestamps) still cover the
    whole instances.
  - `metrics: [{key, group, name, unit, stats}]`: stats across frames in range, same `Stats` as pass
    stats. ✱ Stall metrics with a clock: per-frame stall cycles, `unit` = `stallScale.cycleUnit`.
  - `stalls: [{shaderIndex, shaderName, stage, samples, reasons: [{typeIndex, samples, pct, estCycles}]}]`:
    samples summed over the pass's actions in range.
  - `stallTypes`, `framesAnalysed`, `mixed: bool`.
  - ✱ `stallScale`, `elapsedCycles` (Stats of SM-cycles per frame), `issueCycles`, `pipeCycles` (see below).
  - Budget: < 20 ms from DuckDB.
- `get_action_stalls {traceId, actionId}` → the same `stalls` shape for one action, ✱ plus `stallScale`.
- ✱ `get_stall_scale {traceId}` → `StallScale` (SM count, median clock, units, timeline rate factor).
- ✱ `get_range_stall_cycles {traceId, t0Ns, t1Ns}` → `RangeCycles` (SM cycles of all work in a time span).
- `get_category_lanes {traceId, category, t0, t1, buckets, source: "action" | "samples"}` →
  packed buffer with all lanes of one category: per bucket, min/mean/max per lane. Budget < 15 ms.
- `get_action_stall_bars {traceId}` → packed buffer, uploaded once per trace: per analysed action,
  a u32 action id, a u32 total sample count and a u8 flags field (bit 0 = mixed), then one u16 per-mille share
  per shader-profiler stall type, in `stall_reason_types` order (17 on this GPU; the count is sent in
  a header).
- `get_stall_colors {traceId}` → packed `u8` per action: index of the top stall type, 255 = none. Used
  to colour the timeline.
- ✱ `get_occupancy_shaders {traceId}` → `OccupancyShader[]` and `get_shader_breakdown {traceId, shaderIndex,
  frameStart?, frameEnd?}` → `ShaderBreakdown` ("Shaders in flight", see the section at the end).

## UI

**Analyse on demand (2026-11-26).** Every "not analysed" text starts the analysis of what it stands for
(`src/state/analyseWindow.ts`): a timeline veil label ("not analysed · analyse", a link: pointer cursor, tooltip from
`estimate_analysis` with the Nsight-call estimate) analyses its gap's visible part, capped to `ANALYSE_BUDGET_MS`
(120 s; the tooltip says where it stops); the SM breakdown menu and the Breakdown tab's "Analyse" buttons analyse the
selected time range, else the visible range; the Trace info / status-bar "not analysed" texts start the default
window. While the job runs, "analysing… phase n%" is drawn over its window on the category rows (and in the job chip);
a second click on a covered span starts nothing (the backend also returns the covering job). Job-done refreshes the
analysis (no reopen). "Shaders in flight" is greyed beyond `occupancyEndNs` (`TimelineProps.categoryWindows`); the
Breakdown shows "partly analysed" when the selection overlaps `partial` spans, and a shader's hot lines say which
window they were read over.

### Timeline categories (primary view)

The user wants cycle usage on the same timeline as the debug markers and API calls, as more
categories, not only in a side panel. Every breakdown metric has a time series in the trace
(`has_samples: true` for all 359 catalog metrics), so the timeline gains collapsible category groups
under the queue rows. All share the time axis, cursor, selection and frame-range highlight with the
markers and calls:

| Category | Expanded lanes | Collapsed (1 row) |
|---|---|---|
| **SM pipes** | One lane per pipe: Issue, ALU, FMA, FMAHeavy, XU, Uniform, ALU64, Tensor, in % of peak | ✱ The Issue lane (the shared limit of the pipes) |
| **✱ Stall cycles** | Stacked area of the 19 PM stall metrics as GPU-wide stall cycles per µs (not normalised; full scale = 48 warps' worth), with Nsight's stall colours | Strip coloured by the top stall at each pixel |
| **✱ Shaders in flight** | One stacked lane, one band per shader resident in the range: its share of the GPU's warp slots ("% of warp slots", Nsight's per-shader "Occupancy %"), not normalised | Strip coloured by the dominant shader, brighter with the total occupancy |
| **Stall sample share** | One stacked 100% bar per action spanning its duration, from the shader-profiler samples of its pipeline's shaders. Hatched when under 200 samples or "mixed" | The same, at 1 row height |
| **Memory** | L1TEX, L2 and VRAM throughput lanes; hit-rate lanes; a stacked bandwidth lane by space (global / local / shared / texture / surface) | Heat strip of the highest of L1TEX, L2 and VRAM |
| **Divergence** | Active and predicated-on threads per warp (0–32) | One lane |
| **Occupancy** | Stacked warps by stage, plus unallocated warps; register and shared-memory lanes | Stacked warps lane |

- **Two data sources per lane, switchable per category:**
  - "per action": step lane, one value per action from the exact per-action values;
  - "samples": raw series envelope, which shows the shape inside a pass.
  - Default: per action when zoomed out to more than about 20 actions on screen, samples when zoomed
    in further.
  - Outside the analysed window the lanes are greyed with a "not analysed" label, like the existing
    metric-coverage greying.
- **Series import for the window:** the analyze job also pages the series of the breakdown metrics,
  but only for the analysis window. Series paging costs about 1.8 s per 10k samples per metric, so the
  window is the budget lever. The renderer receives multi-series envelopes for stacked lanes in one
  packed buffer per category.
- **Category headers** sit in the left gutter like the queue names. Click to collapse or expand; the
  state is persisted.
- **Toggling categories** uses the same `RowVisibility`-style prop, extended with `categories:
  Record<CategoryId, "hidden" | "collapsed" | "expanded">`.
- **Tooltip on any category lane:** values of every lane in that category at the cursor time, plus
  the action under the cursor.
- **Performance:**
  - stacked and heat lanes are drawn as instanced quads from per-bucket data, with no per-frame CPU
    tessellation;
  - keep < 8 ms per frame at 4K with all categories expanded;
  - fetch envelopes per visible range, throttled the same way as the existing metric lanes.

### Breakdown tab (selected pass, across frames)

- New **"Breakdown"** tab next to "Pass stats" / "API calls". It shows the selected pass over the
  current frame range and reads only from the store. Sections:
  1. **Verdict line**: top unit by % of peak, top stall reason with %, and occupancy limiter hint.
     ✱ Every % says of what. Example: "Memory latency bound: Long Scoreboard 36% of stall cycles ·
     L1TEX 41% of peak · VRAM 12% of peak · 18/48 warps".
  2. **Pipes** (✱ cycles): a "Math pipes" foldout whose header is the Issue stage ("Issue 228 M of 342 M
     SM-cycles, 67%"); expanded, one row per busy pipe (busy SM-cycles, kind, Active cycles, lanes of 32,
     tensor instruction counts) and the note that pipes overlap and are never added. SM Throughput as
     "busiest SM unit at X% of peak". Traces without a clock keep the % of peak bars.
  3. **Stall cycles** (✱): the pass's elapsed SM-cycles ("pass: 342 M SM-cycles on 170 SMs at 2.01 GHz"),
     Issuing (Selected), then every non-zero stall reason as cycles, largest first (median per frame,
     p5–p95 whisker). Then "By shader (share of profiler samples)": one stacked 100% bar per shader in
     the pipeline (VS / FS / CS), coloured with Nsight's stall colours, with every reason's estimated
     cycles ("≈ 16.4 G cycles"). Shows sample count, a low-confidence badge under 200 samples, and a
     "mixed" badge.
  4. **Memory**: throughput bars, hit rates, bandwidth by space (global / local / shared / texture /
     surface), and latencies in cycles.
  5. **Divergence**: active and predicated-on threads per warp out of 32, with a note when below 24.
  6. **Occupancy**: warps by stage, unallocated warps, registers, shared memory.
- When the window has not been analysed: an inline "Analyse N frames (≈ T s)" button, never a
  blocking dialog. While the job runs, sections fill in as data arrives.
- **Timeline colour mode** (in addition to the categories above): "Colour actions by: pass | pipeline | top stall | top pipe". The stall
  mode uses `get_stall_colors`, uploaded once. A switch must not re-upload actions; patch the colour
  attribute only.
- The status bar shows the hovered action's top stall.

## Budgets

- `get_pass_breakdown` < 20 ms; tab switch to first paint < 50 ms; analysis of the OIT trace < 5 s.
- rt_scene (long16000): report the measured time. If it exceeds 60 s, reduce the default window.

## Implementation notes (backend, 2026-11-19)

### Model (`crates/model/src/breakdown.rs`, re-exported from `model`)

- `BREAKDOWN_METRICS: &[BreakdownMetric {name, group, ratio, ✱ sub_index, count}]` (✱ 64 names: 63 in
  `BREAKDOWN_GROUPS` = pipes, stalls, divergence, memory, occupancy, plus the `clock` group) and `ResolvedMetric {name, group, unit, key, fullId}` (one per
  name found in a trace's catalog; `unit` = the sub-metric name, e.g. "Throughput %", "Avg Warps").
- ✱ `ratio` (`is_ratio_metric(name)`, `ResolvedMetric::is_ratio()`): the 7 ratio metrics (active /
  predicated-on / launched threads per warp, L1TEX and VidL2 hit rates, the two latencies). Nsight reports
  a ratio as **0 when its denominator is 0** (no warps launched, no instructions, no requests: clears,
  copies, the idle samples and the tail of a draw after its last warp launched), so a 0 is "nothing to
  measure", not a value: per-action zeros are stored as no value, zero samples are skipped by the
  envelopes (`category_envelope`, `series_envelope`, the agent's `metric_in_range`). A genuine 0% hit
  rate is dropped too (indistinguishable).
- ✱ "Threads Launched Per Warp" is Nsight's own number (OIT `InterlockColor`: 2.9 vs 21.4 active),
  verified live: it is (threads launched) / (warps launched) over all stages, `(949,678 CS+VTG + 231,250
  pixel threads) / (33,121 VTG + 354,557 pixel warps) = 3.05`; "Threads Launched Masked Off" is exactly
  32 × warps − threads. The pixel-thread counters register 0.65 threads per pixel warp in that pass, so
  they miss most of its fragment threads; active / predicated-on are per executed instruction. Not
  comparable with active, and not a divergence measure for pixel passes; the UI should label it so.
  ✱ Done: lane label "Launch packing (all stages)" (`DIVERGENCE_LANES`), the Breakdown tab's bar has a tooltip
  saying it is launched threads per launched warp across stages, not divergence, and the divergence hint ("only
  N of 32 threads …") uses min(active, predicated-on) only.
- `CATEGORIES: &[CategoryDef {id, label, group, lanes: [LaneDef {metric, label, unit, maxValue, color,
  stallType, stack}], lanesFromStallTypes}]`, ids pipes (8 lanes), stalls (19), stallSamples (lanes =
  the trace's stall types), memory (12), divergence (3), occupancy (9). `stallType` = shader-profiler
  `short_name` of the matching stall type (use its Nsight colour); `stack` groups stacked lanes
  ("stalls", "bandwidth", "warps"). `EnvelopeSource` = "action" | "samples".
- `StallType {index, name, shortName, color: [f32; 4]}`, `ShaderInfo {index, name, stage, file,
  pipelines}`, `StallReason {typeIndex, samples, pct}` (pct 0–100 of the shader's samples),
  `ShaderStalls {shaderIndex, shaderName, stage, file, samples, reasons}`, `BreakdownMetricStats {key,
  group, name, unit, stats}`, `PassBreakdown {passKey, metrics, stalls, stallTypes, framesAnalysed,
  actionsAnalysed, samples, mixed}`, `ActionStalls {actionId, analysed, mixed, samples, stalls}`.
- `TraceMeta.analysis: AnalysisState {state: "none" | "partial" | "done", frames, windowStartNs?,
  windowEndNs?}` (`#[serde(default)]`).
- Packed: `pack_category_envelope` (header `u32 lanes | u32 buckets | f64 t0 | f64 bucketNs`, then per
  bucket per lane `f32 min | mean | max`, NaN = no data; `CATEGORY_ENVELOPE_HEADER_BYTES` = 24) and
  `pack_action_stall_bars` (header `u32 typeCount | u32 records`, then per analysed action in id order
  `u32 actionId | u32 samples | u8 flags (bit 0 mixed) | u8 0 | u16 per-mille × typeCount`;
  `stall_bar_record_bytes(17)` = 44). `get_stall_colors`: one u8 per action, `NO_STALL` = 255.

### Analysis job (`ingest::analyze_trace`, `crates/ingest/src/analyze.rs`)

- Re-opens the stored trace path through the MCP. Phases: **open**, **metrics** (catalog → resolution →
  per-action `value`s), **stalls**, **series**, ✱ **occupancy** (per-shader warp occupancy, see "Shaders in
  flight" below), **hotspots**. Stalls run before series: they are cheap per call on
  small traces and the most useful data, and series paging is what a user is most likely to cancel.
- Resolution: exact name, else case-insensitive; repeated names prefer `Top_Level_Triage.` then
  `GPUTrace.` (oit/rt_scene: "Unallocated Warps in Active SMs" → metric 184, not the `GPUTrace.PCSampler.`
  147). All 54 resolve on both traces. Missing names are logged and added as one trace warning.
- Window = the first covered frames (start before the coverage end); `frames` requested, or as many as
  fit 30 s of `actions × value-metrics × 0.6 ms + samples × series-metrics × 0.18 ms + stall actions ×
  stall-action ms` (metrics already imported with values / series and actions already stall-sampled are
  not counted), at least 1. ✱ Stall-action ms = one shader-profiler range switch + 1 ms; the switch
  prior is `0.1 ms × trace ms` (`STALL_SWITCH_MS_PER_TRACE_MS`): GTAPI re-filters the whole trace's
  samples on every range change, so it grows with the trace, not the range (live, rt_scene 1.25 s trace:
  118–180 ms per switch for ranges from 2 µs to 15 ms, pipeline ranges too, ~1 ms for a repeat on the same
  range, no cache of earlier ranges; OIT < 1 ms). `WindowCost`, `Window.stall_ms`. A default run never shrinks a larger
  earlier window. Without frames the covered trace is one frame. Window actions = start in
  `[windowStart, windowEnd)` and end ≤ coverage end.
- Values: per window action (time order), every resolved metric without an exact row for that action
  (so the 7 imported defaults are skipped) — same-range calls consecutive. Stored like import values
  (`insert_action_values`, exact), so `get_pass_stats` works for these keys unchanged. Buffered and
  written every 4,000 rows, and on cancel/failure. gt_result 5 → stored "no value"; other failures are
  logged and not stored (retried by the next run); a metric failing 5 times in a row is skipped for the
  run. ✱ A ratio metric's 0 is stored as no value.
- Stalls: actions whose base name contains draw / dispatch / traceray / launch / executeindirect /
  meshtask (the store has no action type; Nsight's `type` field would be better), on the one device with
  most of that work. `get_shader_catalog {device_index, query}` for `stall_reason_types`, `shaders`,
  `pipelines` (paged). Pipeline match: catalog `name` = the pipeline range's debug name, else the handle
  before " | ". Unknown pipeline → every catalog shader, `mixed`. Shaders with `sample_count` 0 are not
  stored; when `sample_summary.total_sample_count` is 0 the remaining shaders of that action are not
  asked. `available: false` stops the phase with a warning. Written per 64 actions (append-only; an
  action is written once with all its shaders, so a resumed run skips it).
  ✱ Cost control: when a range switch costs ≥ 20 ms (prior or measured), shader work shorter than 1 µs
  is not sampled (it cannot reach 200 samples; rt_scene: 5 of 28 per frame). After 4 actions the measured
  ms per action is checked against the plan (`window.stall_ms × 1.5 + 1 s`); when the rest would overrun
  it, only the whole frames that fit are kept (at least the current one) and a trace warning says how many
  frames have stall samples (a re-run samples the rest). Report: `stall_estimate_ms`,
  `stall_ms_per_action`, `stall_skipped_short`, `stall_skipped_budget`. Fewer calls by merging
  consecutive same-pipeline actions was measured and rejected: rt_scene binds a pipeline per dispatch
  (169 shader actions → 163 runs in 6 frames), and a range covering several actions loses the per-action
  attribution.
  ✱ **Parallel stall sampling** (`analyze_trace_workers`, `AnalysisWorkers`; the app's analyze job uses it):
  the actions go into one queue; the analysis's own ngfx-mcp connection and up to 3 extra ngfx-mcp worker
  processes (each with the trace open) take one action at a time, all of its shaders on the same connection
  (the range switch stays one per action). Count = `model::analysis_stall_workers(available RAM)`, measured once
  the analysis's own process holds the trace: the metric load's rule (≈ 5 GiB per worker above the 8 GiB
  headroom), at most 4 processes in all; the load's RAM floor (`model::adjust_workers`, 6 GiB) retires a worker
  while the phase runs. The workers open the trace while the per-action values are read (8–14 s each), so they
  are ready when the stall phase starts. Results are written by the coordinating thread only (same rows
  whoever sampled the action; resumable through `stall_analysed_actions` as before). Cancel interrupts the
  workers' calls and keeps every action already returned. A worker whose connection fails (timeout, I/O)
  stops and its action goes back to the queue once. The expensive-switch rule (≥ 20 ms: skip shader work
  < 1 µs) and the probe after 4 actions are unchanged. Report: `stall_workers`, `stall_ms_per_action` (per
  process), `stall_wall_ms_per_action`.
  Shader indices are per session: the shader catalog order is not stable between ngfx-mcp sessions (trace 4:
  `vert_2` and `frag_1` swap catalog indices 31 and 32 in about one session in three; pipeline indices differ
  every session, pipeline names and handles do not). Each worker pages its own session's shader catalog, maps
  the analysis session's indices to its own by identity (type | name | main file | module hash; ambiguous
  identities are left out), asks for its own indices and returns the rows in the analysis session's indices.
  An action with a shader the worker cannot identify goes back to the analysis's own connection. Without
  this, 53 of 2,300 actions of trace 4 stored the other shader's samples under shader 32 (first 2-process run).
  The range-switch cost is GTAPI re-filtering inside each ngfx-mcp process, so it scales with processes
  (measured on trace 4, 40 switches per process, concurrent: 1 process 89 ms per switch, 2 → 97 ms, 3 → 100
  ms, i.e. 1.0×/1.84×/2.7× the throughput; nothing serialises across processes).
- ✱ Series: per resolved metric whose stored `samples` series ends before the window end. **One copy per
  series**: with the trace's PM sample grid (`metric_timings`, read and stored by the analysis when the
  all-metrics load has not yet), a base series (sub-metric 0) lives in the all-metrics store `metric_values`
  (docs/ALL_METRICS.md). The analysis fetches only the grid samples of the window the store does not hold (its
  coverage gaps, pages of `samples` by sample index, written with the load's own page writer: f32, a ratio's
  0/0 as no data, merged with whatever the load stored meanwhile), then copies the window part into `samples`
  (`Store::copy_metric_values_to_samples`; NULL → 0 as Nsight reports it). Fetched and reused series therefore
  give identical rows; against the old direct paging they differ only by the f32 rounding of the store
  (≤ 6e-8 relative). Series the catalog says are 0 over the trace (the load's `zero` rule) are written as
  zeros without a fetch. Without a grid (or for a non-zero sub-metric other than the base, which the load
  does not store: the two tensor "(Total)" counts) the series is paged into `samples` directly as before:
  offset = samples already stored, `limit` = expected remaining + 16, until a record ends at/after the window
  end. Report: `series_metrics` (needing samples), `series_reused` (nothing fetched), `series_samples`
  (fetched), `series_copied`.
- `AnalysisState` is "partial" from the moment the window is chosen, "done" at the end; cancel keeps the
  rows written (state partial). Before each flush the job checks the trace still exists;
  `Backend::delete_trace` also cancels a queued/running analysis of that trace and waits ≤ 3 s.
- `AnalyzeOptions {frames, budget_ms}` + `analyze_trace_with`; `analyze_trace(mcp, store, trace, frames,
  progress, cancel) -> AnalysisReport` (window, estimate, calls, errors, rows).

### Store (schema v3; ✱ v5)

New tables `breakdown_metrics`, `stall_types`, `shaders`, `analysed_actions(action_id, samples, mixed,
top_type, type_counts BLOB)`, `action_shader_samples`, `action_stalls(action_id, shader_index,
type_index, samples)`; `traces.analysis_*` columns (migration v2 → v3, and v1 → v3).
`update_trace_meta` does not touch the analysis state (`set_analysis_state`). Per-action type counts and
the top type are computed at insert time, so bars and colours never aggregate `action_stalls`.
`category_envelope` reads the rows (values ⋈ actions, or samples) and buckets them in Rust (a
one-bucket fast path); a SQL `GROUP BY` / `unnest` version was 2× slower.
`pass_breakdown.framesAnalysed` = frames in range where the pass ran inside the analysis window;
`actionsAnalysed` / `samples` / `mixed` come from the stall-analysed actions.
✱ v4 → v5 is a data migration: per-action zeros of ratio breakdown metrics already stored become NULL.
`is_ratio_key(trace, key)`; envelopes skip ratio zeros.

### Fixtures

✱ Re-recorded 2026-11-20 for the 64 metrics (clock, Pipe Active, lane ratios, tensor counts):
`oit_analyze` 227 KB / 2,385 calls, `rt_scene_analyze` 1.02 MB / 4,540 calls, 0 errors. Before:
`fixtures/mcp/oit_analyze.jsonl.gz` (180 KB, 1,961 calls: a normal run plus a run with the pipeline
catalog hidden, i.e. every shader for every draw) and `rt_scene_analyze.jsonl.gz` (✱ 873 KB, 3,850
calls, 2-frame window: 3,672 values, 53 series × ~810 samples, 54 shader-profile calls on 46 actions (10
under 1 µs skipped), hotspots of 22 shaders: 575 SPIR-V lines). Recorded by
`cargo run -p ingest --example record_analysis [oit|rt_scene]`, which replays the import fixture into
memory and records `analyze_trace` against the live server (so the recording is exactly the analyzer's
calls). rt_scene fixtures total ✱ 5.36 MB. `Replayer::open_all` replays import + analysis as one session.
Shapes (✱ new):
- ✱ `get_shader_catalog` needs `device_index`; payloads are paged lists. `shaders` records `{shader_index,
  name ("main"), type ("fragment"|"vertex"|"compute"), main_filename, category, shader_module_hash…}`;
  `pipelines` `{name, pipeline_index, shader_indices, shader_count, type}`; ✱ `pipeline_index` order
  differs between server sessions (InterlockColor was 2 in one session, 1 in another) — match by name.
- `get_shader_profile query=performance`: `{available, performance {sample_count, percent_of_total,
  stall_reasons [{type_index, sample_count, percent_of_scope}], sass_counters {available: false}},
  sample_summary {total_sample_count, has_unattributed_perf}, range {…, profiler_range_cache}}`.

### Results

- OIT (live, `smoke_import`): analysis job **0.98 s** — open 0.13, metrics 1.0 (893 values), stalls 0.10
  (9 draws × 2 shaders), series 0.41 (47 × 112 samples). Window 3 frames. 138 stall rows. InterlockColor
  draws: fragment shader 44,344 samples, **LGSB 86.8%**, WAIT 5.8%, SELECT 2.3%; L2 60%, SM 10.6%.
- rt_scene (long16000, live): analysis job **56.0 s** (< 60 s, default window kept) — open 10.3,
  metrics 6.0 (9,588 values, 0.63 ms each), **stalls 16.9 s** (168 actions, ✱ ~100 ms per
  `get_shader_profile` call on this trace vs < 1 ms on OIT: the range switch dominates; not in the window
  estimate), series 23.5 s (112,565 samples, 0.21 ms each). Window 6 frames (0–14.57 ms), estimate
  26.6 s. 168 analysed actions, 0 mixed, 1,458 stall rows, 38 shaders.
  - `#26 vkCmdDispatch` (1.0 ms): issue 66.7%, L1TEX 41%, shader `gather_far` 884k samples: LGSB 34.4%,
    WAIT 16.7%, NOTSEL 15.4%.
  - `#11 vkCmdDrawIndirect` (382 µs): issue 37.8%, L2 85.7%, VRAM 29.7%, fragment shader 97k samples:
    LGSB 38.8%, WAIT 21.0%, SELECT 15.8%.
  - `#3 vkCmdBuildAccelerationStructuresKHR` (72 µs): no shader-profiler samples (not shader work by
    name), SM 0.1%.
- ✱ rt_scene with stalls in the estimate (live `smoke_import`, 2026-11-19): analysis job **41.1 s** (was
  56.0) — open 10.9, metrics 3.3 (6,392 values), **stalls 10.9 s** (92 actions, 118 ms each, matching the
  126 ms prior; 20 actions under 1 µs skipped), series 16.1 (75,247 samples), hotspots 0.3 (23 shaders,
  SPIR-V lines). Window 4 frames (0–9.74 ms). Per-pass results unchanged (gather_far LGSB 34.4%, frag
  LGSB 38.9%).
- Perf (`cargo test -p store --release -- --ignored`, warm medians): `pass_breakdown` 500 frames ×
  54 metrics + stalls 16.8 ms (cold 25), 100 frames 13.6; `action_stall_bars` 50k analysed / 1M stall
  rows 12.3; `stall_colors` 100k actions 1.3; `category_envelope` stalls (19 lanes → 2000 buckets):
  action source on a 10k-action window 6.9, whole 100k trace 9.5, samples 19 × 20k 9.8; stallSamples
  50k actions 12.6; worst case 19 lanes × 100k per-action values 68 ms (over 15 ms, only if a whole
  100k-action trace is analysed). Inserts: 1M stall rows 0.45 s.

### ✱ Lane payload (2026-11-19, release app, rt_scene, 19 view changes + 5 pass selections, DPR 1)

`get_category_lanes` invoke round trip measured in the UI (`globalThis.__ipcPerf`, n = 54) against the Rust
handler time from the log: Rust 4.1 ms median both times, so the rest is transfer + decode of the envelope
(12 bytes per lane per bucket). Stacked rows and heat strips draw only the bucket means, so
`breakdownActions.meansOnly(def, mode)` (collapsed strips, a collapsed category whose summary points at a stacked
row, an expanded category whose rows are all stacked) asks 1 bucket per device px instead of 2; line rows keep 2
(min / max envelope).

| | median | p90 | max | mean payload |
|---|---|---|---|---|
| before | 11.5 ms | 13.6 ms | 16.8 ms | 412 KiB |
| after | 9.6 ms | 11.1 ms | 12.6 ms | 312 KiB |

`get_pass_breakdown` is not payload-bound (17–19 ms invoke vs 15–16 ms in Rust).

## ✱ Stall cycles, pipe cycles and range cycles (2026-11-20)

The Breakdown tab, the timeline's stall lanes and the MCP tools report warp stalls as **cycle counts**
instead of % of samples / average warps.

### Definition

- PM "Stalled on R" (sub-metric 0, `tpc__warps_issue_stalled_<r>.avg.per_cycle_elapsed`) = average warps
  per SM in state R per cycle (0–48). The 19 states, Selected included, sum to the resident warps per SM.
- **Stall cycles of R** = Σ over the actions of `value_R × dur_ns / 1000 × clock_MHz × SMs`
  (`model::stall_cycles`). A stalled warp counts once per cycle (warp-cycles), so one reason can exceed
  the elapsed SM-cycles, and Σ19 / elapsed SM-cycles = average resident warps per SM.
- **Elapsed SM-cycles** = Σ `dur_ns / 1000 × clock_MHz × SMs` over the same actions (actions with stall
  values). For a pass: per frame, then `Stats` across frames (the UI and MCP show the median).
- "Stalled on Selected" is shown as **Issuing** (the warp issued an instruction), apart from the stall
  list. "Not Selected" (eligible, another warp issued) stays in the list but is not a latency stall: the
  verdict never picks it as the top reason. The verdict's share = the reason / all stall cycles but
  Issuing ("36% of stall cycles").
- **Clock**: "GPC Frequency" (catalog metric 319 on the 5090, sub 0, `gpc__cycles_elapsed.avg.per_second`
  scaled to MHz, i.e. cycles per µs), imported as a breakdown metric of group `clock` (no UI section).
  Per action its own value; a pass uses its actions' values (`model::pass_clock` = their median for the
  scale shown); when an action has no clock value the pass median, else the trace median
  (`StallScale.clockMhz` = median over the trace's actions with a value > 0). On the rt_scene traces the
  clock is 1,98–2,06 GHz ("Locked to Base"; live ≈ 2,059 MHz, max 2,062).
- **SM count**: not in the trace; `model::sm_count_for_gpu(gpu_name)` (upper-cased, single spaces, word
  boundary, most specific first): RTX PRO 6000 Blackwell 188, RTX 6000 Ada 142, RTX 5090 170, 5080 84,
  5070 Ti 70, 5070 48, 5060 Ti 36, 5060 30, RTX 4090 128, 4080 SUPER 80, 4080 76, 4070 Ti SUPER 66,
  4070 Ti 60, 4070 SUPER 56, 4070 46, 4060 Ti 34, 4060 24, RTX 3090 Ti 84, 3090 82, 3080 Ti 80, 3080 68,
  3070 Ti 48, 3070 46. Laptop / Mobile / Max-Q names → unknown (same names, fewer SMs).
- **Fallbacks** (`StallScale`): unknown GPU → counts per SM (unit "cycles per SM", rate "cycles/µs per
  SM"); no clock values (analysed before the clock existed) → values stay average warps (unit "warps",
  rate factor 1), the UI says "re-run the analysis for cycle counts", MCP returns `cycles.available:
  false`. A re-run of the analysis only fetches the missing metrics (trace 2: 10 metrics, 15 s).
- **Per-shader estimate**: `estCycles(shader, R)` = the PM stall cycles of R over the same stall-analysed
  actions × samples(shader, R) / samples(all shaders, R) (`model::est_stall_cycles`,
  `apply_est_cycles`). The shader-profiler type of a PM metric is its stall lane's `stallType`
  (= `StallType.shortName`); both RTCore variants add to LGSB / MIOT. A reason with no PM counterpart or
  no samples gets `null` and is shown as "% of samples". The estimates are **totals over the
  stall-analysed actions in range**, not per frame (the UI subhead says so).
- **Pipes**: busy SM-cycles = % of peak / 100 × elapsed SM-cycles, per action, summed per frame
  (`PipeCycles`, `model::pipe_rows`, `MATH_PIPES`). `kind` = "issued" for instruction-issue metrics
  (`sm__inst_executed_pipe_*`: the Throughput metrics and, despite its name, "SM Uniform Pipe Active"),
  "active" for `*_cycles_active` (SM Tensor Pipe Active). FMA and FMAHeavy also carry `activeCycles` from
  their "Pipe Active" metrics (counted busy cycles; an instruction occupies the pipe for several cycles).
  `lanes` = Active Threads Per <pipe> Instruction (of 32); Tensor carries its instruction counts when
  non-zero. Pipes run in parallel, so their cycles overlap and are **never added**; the Issue stage is the
  shared limit. SM Throughput is the busiest SM unit's % of peak ("busiest SM unit at X% of peak"), not a
  sum.
- **Range** (`get_range_stall_cycles`, `model::integrate_range`): the PM series (all work in the span,
  overlap and idle included) integrated as Σ `value × overlap_ns / 1000 × clock_at_sample × SMs`, the
  clock series matched by sample start (else the trace median, `clockSource` "median"). `coveredNs` = the
  part of the span with stall samples: cycles cover only the analysed part. Ratios are overlap-weighted
  (zeros skipped), counts are pro-rated by overlap. Returns `{t0Ns, t1Ns, coveredNs, elapsedSmCycles,
  clockMhz, clockSource, smCount, perSm, cycleUnit, stalls [{metric, label, cycles}] (all but Selected),
  issuingCycles, issue, pipes, smThroughputPct}`.
- **Timeline**: `category_envelope("stalls")` multiplies the PM warps by `StallScale.rateFactor` (median
  clock × SMs) server-side: lanes are GPU-wide stall cycles per µs ("cycles/µs", or "cycles/µs per SM").
  The stack is not normalised (full scale 48 × rate factor); tooltips show the unit and never a share %.
  The pipes category stays in % of peak with the Issue lane as its collapsed row.

### Types (`crates/model/src/breakdown.rs` ↔ `src/api/types.ts`)

`StallScale {smCount?, clockMhz?, cycleUnit, rateUnit, rateFactor}`; `PipeCycles {metric, label, kind,
busyCycles, pctOfElapsed?, stats?, ops, activeCycles?, lanes?, instructions: [InstructionCount {label,
metric, count}]}`; `RangeCycles` as above with `RangeStall {metric, label, cycles}`; `StallReason.estCycles`;
`ActionStalls.stallScale`; `PassBreakdown.{stallScale, elapsedCycles, pipeCycles, issueCycles}`.
`BreakdownMetric` gains `sub_index` (the resolver picks that sub-metric) and `count` (summed per frame,
not averaged). `BREAKDOWN_METRICS` = 64 (54 + 2 Pipe Active + 5 lane ratios + 2 tensor counts + clock).

### MCP (`profile-mcp`)

- `pass_breakdown`: `cycles {unit, sm_count, clock_mhz, elapsed_sm_cycles, issuing_cycles,
  stall_reasons [{metric, label, cycles (median/p10/p90 per frame), pct_of_elapsed}], issue, math_pipes,
  pipes_note, how}` or `{available: false, note}`; `verdict.top_stall_cycles {metric, label, cycles, unit,
  pct_of_stall_cycles}`; stall metrics in cycles with `pct_of_stall_cycles`; per shader reason
  `est_cycles` (every reason, no top-N) next to `pct_of_samples`.
- `action_stalls`: `stall_cycles {unit, clock_mhz, sm_count, issuing_cycles, reasons}` and `est_cycles`.
- New tool `range_stall_cycles {trace?, t0_ns, t1_ns}` (19 tools).
- `report_insight`: evidence with unit "cycles" is recomputed: `metric` "Stalled on R" / Issue / a math
  pipe for an action, a pass (median per frame) or a time range; `stall` (type) for the PM cycles of the
  scope's stall-analysed actions, or a shader's `est_cycles` with `shaderIndex`.
- `triage_guide` step 5 explains cycles, estimates, pipes and ranges.

### Real numbers (RTX 5090, 170 SMs; rt_scene traces re-analysed for 4 frames, 2026-11-20)

Trace 2 (`long16000`, already analysed: the re-run fetched only the 10 new metrics, 15.4 s) and trace 4
(`rt_bw16000_s300`, 36.9 s), pass key 26 (`#26 vkCmdDispatch`, shader `gather_far`, ≈ 1.0 ms), medians
per frame over 4 frames:

| | trace 2 | trace 4 |
|---|---|---|
| clock (pass median) | 2,011.8 MHz | 2,007.6 MHz |
| elapsed SM-cycles | 342.2 M | 342.1 M |
| Issuing (Selected) | 920 M | 924 M |
| Long Scoreboard | 4.12 G | 4.11 G |
| Not Selected | 2.12 G | 2.12 G |
| Wait | 1.94 G | 1.94 G |
| Short Scoreboard | 1.28 G | 1.28 G |
| MIO Throttle | 754 M | 759 M |
| Branch Resolving | 415 M | 420 M |
| No Instructions | 409 M | 418 M |
| Dispatch | 169 M | 170 M |
| Math Throttle | 93.5 M | 92.2 M |
| Misc | 7.29 M | 6.32 M |
| Tex Throttle | 180 k | 320 k |
| Drain | 63.2 k | 21.9 k |
| Σ19 / elapsed | **35.73 warps** | **35.79 warps** |
| Issue | 228 M (66.7%) | 228 M (66.6%) |
| XU / FMAHeavy / ALU / FMA / Uniform | 197 M / 119 M / 88.4 M / 61.7 M / 11.4 M | same |
| FMA / FMAHeavy Pipe Active | 63.8 M / 122.7 M | 63.8 M / 122.7 M |
| lanes (ALU / FMA / FMAHeavy / XU) | 31.6 / 31.0 / 31.6 / 31.4 of 32 | same |

LG Throttle, Barrier, Membar, Sleeping and both RTCore states are 0. Long Scoreboard is 36% of the stall
cycles (all but Issuing), consistent with the 34.4% of profiler samples measured before. `gather_far`'s
estimated cycles over the stall-analysed actions: trace 2 (4 actions) ≈ 16.4 G Long Scoreboard, 48.9 G
in all; trace 4 (2 actions) ≈ 8.24 G, 24.5 G. The whole 4-frame window as a range (trace 2, 9.74 ms):
3.29 G SM-cycles at 1.99 GHz, Σ19 / elapsed = 19.9 warps (idle and light passes included), Issue 1.28 G.

### Perf (release)

Synthetic (`cargo test -p store --release --test perf -- --ignored`, warm medians, 2026-11-20):
`pass_breakdown` 500 frames × 63 metrics + clock + stalls **17.2 ms** (was 17.2 with 54 metrics and no
cycles; a first version was 21.9 ms until `aggregate_pass_frames` moved to dense key / frame slots and a
multiplicative u32 hash: 6.6 → 0.6 ms), 100 frames 12.0–12.5; `stall_scale` 1.5 (paid by every
`category_envelope("stalls")`); `category_envelope` stalls action window 9.6, whole trace 11.3, samples
11.4 (were 7.1 / 8.8 / 9.2: + the scale query).
Real store (rt_scene, 4 analysed frames, best of 10): `pass_breakdown(26)` 9.3 ms (trace 2) / 8.6 ms
(trace 4); `range_stall_cycles` over the 4 frames 9.2 / 8.5 ms (budget < 20 ms); `category_envelope`
stalls samples 4 frames → 2000 buckets 4.4 / 4.3 ms.

## ✱ Shaders in flight (roadmap item 3, 2026-11-20)

GPU Trace has no per-SM data (no query returns an SM id), so the "SM map" is replaced by the closest real
data: Nsight's **Per Shader Warp Occupancy** metrics, one per shader, GPU-wide.

### Data

- Catalog: `GPUTrace.PCSampler.tpc__warps_active_shader_node_device-<D>-shader-<N>.avg.{per_cycle_elapsed |
  pct_of_peak_sustained_elapsed}`; `N` = the device's shader catalog index, the metric name is
  `<entry point>_0x<hash>`. Sub-metric 0 "Avg Warps" (catalog max = 48, the warp slots per SM), sub-metric 1
  "Occupancy %" = warps / 48 × 100 (catalog max = the highest value over the whole trace, 0 = never resident).
  `model::resolve_shader_occupancy` (name → shader index from `full_id`, the "Occupancy %" sub-metric,
  warp slots from sub-metric 0); the stored catalog (`TraceDetail::metrics`) is the fallback.
- Analysis phase **occupancy** (after series): for the shaders of the stall / shader-work device whose
  catalog max is not 0 (rt_scene trace 4: 34 metrics, 8 never resident → 26 read), `samples` of the
  "Occupancy %" sub-metric from the shader's `next_offset` up to the window end. Only samples > 0 are stored
  (a shader is resident for a small part of a frame: 1,488 of 43,212 samples on trace 4); an all-zero series
  is recorded as read and empty. Each page writes the shader's progress (`next_offset`, `checked_end_ns`,
  `nonzero`, `peak_pct`) and its samples in one transaction, so a cancelled run resumes per page and a re-run
  reads nothing (append-only per series). 5 shaders failing in a row stop the phase with a trace warning.
  The window estimate counts the unread occupancy series as series. Report: `occupancy_metrics`,
  `occupancy_skipped_idle`, `occupancy_series`, `occupancy_samples`, `occupancy_nonzero`, `occupancy_empty`,
  `occupancy_errors`.
  ✱ Not reused from the all-metrics store by default. The per-shader counter names carry the session's
  shader catalog index (`…shader-<N>…`), and that order is not stable between ngfx-mcp sessions (above). The
  metric load fetches a series with several worker sessions, so a stored per-shader series can mix two shaders.
  On trace 4 the stored `vert_2` series (metric 355, shader 32) had 1,487 non-zero samples where the analysis's
  own session reads 6,497; every other shader matched to f32 rounding. So the occupancy phase pages
  "Occupancy %" in the analysis's own session, whose indices match its stall rows and shader names.
  `AnalyzeOptions::occupancy_from_store` (off) computes it from the stored base "Avg Warps" × 100 / warp slots
  instead (Nsight's definition; ≤ 1.02e-7 relative to the fetched sub-metric on trace 4), fetching missing base
  samples first: 26 series in 0.4 s instead of ≈ 240 s. Turn it on once the load maps shader indices per
  session (ROADMAP). Report: `occupancy_reused` (nothing fetched), `occupancy_fetched`.
- Store schema v7: `shader_occupancy(trace_id, shader_index, device_index, metric_index, sub_index, name,
  full_id, max_warps, next_offset, checked_end_ns, nonzero, peak_pct)` and
  `shader_occupancy_samples(trace_id, shader_index, start_ns, end_ns, pct)`. Coverage = [0, max
  `checked_end_ns`): inside it a missing sample is 0 (not resident), outside it NaN.

### Commands and envelope

- `get_category_lanes` category `"shaders"` (`CategoryDef.lanesFromShaders`): lanes = only the shaders with a
  sample in the range (so a 1 ms view sends 2–3 lanes, not 26), the usual header + `lanes × buckets × (min,
  mean, max)` floats, then one u32 shader index per lane (`SHADER_LANE_ID_BYTES`). Mean = the time-weighted
  % over the covered part of the bucket. Always the occupancy series (no per-action source).
  `decodeShaderEnvelope` expands it to every series of the category (absent = 0 where covered, NaN elsewhere).
- `get_occupancy_shaders {traceId}` → `OccupancyShader[]` (shader index order; shaders with ≥ 1 non-zero
  sample): entry point (hash stripped), `metricName` (with the hash), stage, file, `maxWarps`, `peakPct`.
- `get_shader_breakdown {traceId, shaderIndex, frameStart?, frameEnd?}` → `ShaderBreakdown`: the shader's stalls
  over the stall-analysed actions in range where it has samples (≈ cycles: PM stall cycles of those actions ×
  its share of each reason's samples, `apply_est_cycles`), `passes` (most samples first), occupancy
  (`ShaderInFlight`) over the frame range's span (the analysis window without a range), hot lines.
- MCP tool `shaders_in_flight {trace?, t0_ns, t1_ns, limit?}` (20 tools): per resident shader mean / max % of
  warp slots, warps per SM, time present, mean while present; `warp_slots_in_use_pct`, coverage note.

### UI

- Timeline category "Shaders in flight" after "Stall cycles", collapsed by default. Series = the shaders of
  `get_occupancy_shaders`, colours `shaderColor(rank)` (golden-angle OKLCH hues, 3 lightness steps; stable per
  trace). Expanded: one stacked row "% of warp slots", 0–100 %, not normalised. Collapsed: argmax strip with
  `totalMax: 100` (dominant shader's colour, brightness = total occupancy; WGSL flag bit 1).
- Tooltip (`tipPresentOnly`): "Warp slots in use" then only the resident shaders, largest first: entry point,
  % of warp slots · warps/SM, and a dim line with the hashed name and the stage. The "Stall cycles" tooltip
  (`residentsFrom: "shaders"`) appends the top 5 resident shaders when the Shaders row is visible.
- Click a band (or the strip: the dominant shader) → `selectedShader`; the band is outlined in the stacked row
  and ticked under the strip; the Breakdown tab opens with a "Shader" block (occupancy line, passes, the
  per-shader stall bar with ≈ cycles, top 5 hot lines, × to clear). Click empty space in the row clears it.
- Outside the analysis window the row is greyed "not analysed" like the other categories.

### Real numbers (rt_scene trace 4, 4-frame window 0–10.02 ms, re-analysed 2026-11-20)

Occupancy phase 9.7 s of the 21.1 s re-run (34 metrics, 8 skipped, 26 series, 1 empty).
`gather_far` dispatch (pass 26, frame 0, 1.006 ms): **gather_far 74.4% of warp slots on average (35.7
warps/SM, max 100% = 48)**, resident for the whole dispatch: ≥ 90% for ≈ 725 µs, then a ≈ 280 µs ramp-down
tail. Nothing else shares the GPU: gather_near 0.02% (≤ 8 µs of overlap at the tail, max 31.5%),
dilate_coc_tiles ≈ 0. Frame 2: 74.4% / gather_near 0.03%. The 35.7 warps/SM match Σ19 stall states / elapsed
= 35.79 warps from the stall cycles above. Over frame 0 (2.48 ms): 40.7% of the warp slots in use on average,
23 resident shaders: gather_far 30.3%, vert_2 3.7% (402 µs, max 36.6%), frag (shader 6) 1.6% (402 µs),
uber_post 1.3% (max 96%), gather_near 0.8%, pyramid_downsample 0.8%, the rest < 0.5%. Over the 4 frames:
40.3%, 25 shaders, gather_far 29.9%. `get_shader_breakdown(gather_far, frame 0)`: Long Scoreboard ≈ 4.14 G
cycles (34.6% of its samples), Not Selected 2.12 G, Wait 1.93 G, Short Scoreboard 1.29 G, Selected 0.91 G.

### Perf (release)

Real store (`cargo run -p profile-mcp --release --example in_flight -- <db> 4 <t0> <t1> [buckets]`, median of
15): `category_envelope("shaders")` → 2000 buckets: the 1 ms dispatch 0.69 ms (3 lanes), one frame 1.80 ms
(23 lanes), 4 frames 1.84 ms (25), the whole trace 1.80 ms; 4000 buckets 2.86 ms. `get_shader_breakdown`
23.6 ms (with hot lines; on selection only). Synthetic worst case (`cargo test -p store --release --test perf
-- --ignored shader_occupancy_budget`: 34 shaders resident in every frame, 138,666 samples): 100 frames →
2000 buckets 10.97 ms, 4 frames 3.16 ms, 300 µs 1.03 ms (8 lanes sent); `shaders_in_flight` over 4 frames
2.27 ms.

## ✱ Display names, pass labels, warnings and zeros (polish pass, 2026-11-20)

Rules every consumer (store reads, Tauri commands, MCP tools, UI) shares, in `crates/model/src/labels.rs`
(re-exported from `model`; TS mirrors in `src/api/types.ts` and `src/state/breakdown.ts`). Store side in
`crates/store/src/labels.rs`. Schema v8.

### Shader display names

A shader is shown by its **entry point**, with Nsight's file / module hash as dim secondary text
(`gather_far` + `comp.10000.spv (faa5e3917b3fc3e4)`).

- Resolution (`resolve_shader_display_names`): the per-shader occupancy metric names (`<entry>_0x<hash>`,
  `shader_occupancy.name`, else the import-time metric catalog) by **shader catalog index**, cross-checked by
  the **module hash** in the shader's file name. Catalog indices can differ between Nsight sessions (import vs
  analysis), so a name whose hash belongs to another shader's file is "claimed" by that shader and the index
  match is dropped. If the index does not match, the hash alone is used. If neither matches, the catalog name is used.
- Generic entry points: `main` with a hashed SPIR-V file shows as `main (b0dbe0a9)` (first 8 hex digits of the
  hash). `main` with a real file name shows the file (`oitSpinlock.frag.glsl`).
- Persisted in `shaders.display_name`. It is refreshed after `set_shaders` and after every analysis run
  (`refresh_shader_names`). `ShaderInfo.display_name` / `shown_name()` and TS `ShaderInfo.displayName`.
- Used by By-shader bars, the Shader block, Shaders in flight lanes and tooltips, `get_shader_breakdown`, hot
  lines, insight source refs from the trace (`SourceRef.shader`: the card shows `gather_far:425` with the file
  dim), and the MCP tools `shaders`, `shader_hotspots`, `shaders_in_flight`, `pass_breakdown` and `action_stalls`.
  The MCP `shaders` tool also returns `catalog_entry_point`.

### Pass labels from shaders

For traces **without any pipeline debug name**, user-shader passes are labelled with their shaders:
`#26 gather_far · vkCmdDispatch`, `#10 vert_2 / frag · vkCmdDrawIndirect`. The action label drops the `#n`.
If any debug name exists, the trace keeps its debug-name labels. Marker passes and calls without user shaders
(copies, clears, acceleration-structure builds) keep the API label.

- Evidence, in priority order (`pick_pass_shaders`, one shader per stage, only stages the call runs, a shader
  needs ≥ 5% of the evidence, ties go to the lower shader index):
  1. `pipeline`: the shaders of the pipeline bound for the pass (`shader_pipelines`, written by the
     analysis job from the catalog's pipeline → shaders binding).
  2. `stall_samples`: shaders with stall samples in the pass's non-mixed analysed actions, or in other
     actions on the same pipeline handle.
  3. `occupancy`: the dominant resident shader of the pass's stage, only when the mean action is ≥ 1 µs and
     the top shader averages ≥ 0.5%.
  Stall samples of mixed actions (several passes inside one sample window) are **not** evidence. On trace 2
  they named the neighbouring work for 5 of 22 passes.
- Computed once per trace (`derive_pass_labels`, one transaction, deterministic). It runs at the end of every
  analysis and in the v8 migration. Stored as `passes.label` (the API label is kept in `passes.api_label`),
  `label_source` and `label_shaders`. Actions get the short form.
- `TraceDetail.passLabelNotes` (`PassLabelNote {passKey, apiLabel, source, shaders}`) feeds the tooltips:
  "name from the shader-profiler samples · API: #26 vkCmdDispatch" on the timeline action, the Pass stats row,
  the Pass detail and Breakdown titles. The MCP pass rows carry `api_label` and `label_from`. `compare_traces`
  and pass lookups also match the API label, so traces labelled in different ways still pair up.

### Analysis warnings

An analysis run **replaces** the analysis warnings of earlier runs. Import and collect warnings are kept.
Duplicates are removed.

- Kinds (`ANALYSIS_WARNING_KINDS`, matched by text prefix): metrics_missing, stall_types, shader_catalog,
  stall_read, stall_unavailable, stall_coverage, hotspots, occupancy.
- `merge_analysis_warnings(existing, run, complete)`: a finished run drops every earlier analysis warning. A
  cancelled or failed run only replaces the kinds it re-emitted. `normalize_warnings` keeps the last warning
  of each kind.
- The stall coverage warning is restated from the store after each run: "Stall samples cover 3 of the 4
  analysed frames: shader-profiler range switches cost about 106 ms per action on this trace. Re-run the
  analysis to sample the rest." It counts the frames that hold samples, not this run's progress.
- The v8 migration normalises every trace's stored warnings once. The trace header also de-duplicates
  defensively.

### Zero rule

A value that would **display as 0** is not shown: < 0.5 cycles, or < 0.005 when the unit is warps
(`shows_as_zero` / TS `showsAsZero`).

- Stall reasons (`stall_visibility(median, max)`): median shown → listed. Median 0 but max not 0 → a dim
  "Non-zero in some frames only: Tex Throttle (max 7923 cycles, p95 6735 cycles), …" line under the list.
  Its tooltip gives max / p95 / mean over the analysed frames. 0 in every frame → hidden.
- The same rule applies to the per-shader "≈ cycles" legend (a dim "≈ 0" line lists reasons that round to 0),
  the range Selection block, the Math pipes list and the MCP. `pass_breakdown` returns
  `stalls_nonzero_in_some_frames` (metrics) and `stall_reasons_nonzero_in_some_frames` (cycles: median 0,
  p90, max, frames_nonzero, frames). `stalls` returns `reasons_zero_pm_cycles`. `range_stall_cycles` and
  `action_stalls` drop zero reasons.

### Math pipes header

The collapsed "Math pipes" foldout is one row: label, bar, "Issue 67%". The full sentence is in the tooltip.

### Real store (2026-11-20, v8 migration on app open, backup taken first)

The migration took ≈ 140 ms for the whole store (`derive_pass_labels` on trace 4: 37 ms).

- Trace 4 (`rt_bw16000_s300`): 21 passes labelled from stall samples (gather_far, vert_2 / frag,
  dilate_coc_tiles, …). Passes 0, 5, 12, 13 and 31–33 keep API labels until a re-analysis writes
  `shader_pipelines` (the fresh-analysis test labels every user-shader pass from the pipeline). Warnings went
  from 2 to 1.
- Trace 2 keeps API labels: its only evidence is mixed samples, which are rejected.
- Trace 3 (OIT) has debug names, so its labels are unchanged.
