# All GPU metrics, in layout views (roadmap item 4, schema v11, 2026-11-20)

Every Top-Level Triage capture records 363 metrics (718 sub-metrics). The import and the analysis job read about
55 of them. This feature shows all of them:

- zoomed out, each lane is drawn at once from Nsight's average over each bucket of the view ("Bucket aggregates");
- zoomed in (under 2,000 samples in view), the samples of the visible span replace them;
- "Load all samples" stores every metric's series, explicitly (never automatic since 2026-11-20);
- the metrics are organised in eight layout views, plus an "All metrics" browser.

The UI reads only from DuckDB, never from the MCP.

Code:

| Part | Where |
| --- | --- |
| catalog, units, sub-metric kinds, derivation maths, worker count, views and groups | `crates/model/src/allmetrics.rs` |
| tables, lanes, pass stats, catalog, load state | `crates/store/src/allmetrics.rs` |
| the load job | `crates/ingest/src/metrics_load.rs` |
| bucket grid, level choice, lane units, trailer, data states | `crates/model/src/buckets.rs` |
| bucket tables, merge into lanes, range-value cache | `crates/store/src/buckets.rs` |
| bucket / per-action fetch planning | `crates/ingest/src/buckets.rs` |
| the load lane beside the job queue | `src-tauri/src/metric_loader.rs` |
| MCP tools | `crates/profile-mcp/src/allmetrics.rs` |
| UI: pure helpers | `src/state/metricViews.ts` |
| UI: state | `src/state/metricActions.ts` |
| UI: view menu and browser | `src/panels/TopBar.tsx` (`MetricViewsMenu`, `MetricBrowser`) |
| browser mock | `src/api/mockMetrics.ts` |

## Data

### One sub-metric per counter, the others derived

Each catalog metric has 1–3 sub-metrics over the same counter. For example, VRAM Total Bandwidth has
"Throughput %" (`dram__sectors.avg.pct_of_peak_sustained_elapsed`), "Bytes" (`.sum`) and "GB/s" (`.sum.per_second`).

Only sub-metric 0 is fetched and stored per PM sample. The others follow from it:

`value = base × factor × cycles^q × dur_ns^p`

- `q, p ∈ {-1, 0, 1}` come from the sub-metric kind (`model::sub_kind` of the counter suffix):
  - per-cycle and pct
  - count (`.sum`, `.avg`)
  - per-second
  - ratio
  - constant (`.peak_sustained`)
- `cycles` = the sample's elapsed cycles in the counter's clock domain (gpc, sys, lts, dram) = that clock's MHz
  sample × dur / 1000. The four clock metrics are ordinary stored series.
- `factor` is fitted from range aggregates (`get_metric_data query=value` over the whole trace costs ≈ 0 s per
  call).
- The clock domain is checked per sample once the analysis window is stored:
  - 256 fetched samples of the sub-metric are compared with the derived value;
  - the factor is refit as their median ratio;
  - a sub-metric is derivable when the median relative error is < 2e-3 (`CHECK_TOLERANCE`).

Sub-metrics that fail the check, or cannot be derived, stay underived and are listed as such in the catalog.

Ratios (`.ratio`, `.pct` hit rates) keep the existing rule: 0/0 is NULL ("no data"), never 0
(`model::zero_is_no_data`). A known-zero ratio series reads NaN everywhere.

### Tables (schema v9; the v8 → v9 migration only adds tables)

| Table | What |
| --- | --- |
| `metric_timings(trace_id, sample_index, start_ns, end_ns)` | the PM sample grid (`sample_timings`), shared by every series |
| `metric_values(trace_id, metric_index USMALLINT, sample_index UINTEGER, value FLOAT)` | sub-metric 0 per grid sample; NULL = no data |
| `metric_series(trace_id, metric_index, state, coverage, max_value, errors)` | load state per series: `pending / partial / done / zero / failed`; coverage = JSON `[[i0, i1), …]` |
| `metric_subs(trace_id, metric_index, sub_index, …, factor, cycles_exp, dur_exp, domain, check_error)` | every sub-metric and how it derives from sub-metric 0 |
| `metric_loads(trace_id, state, requested, workers, updated_ms, message)` | one row per trace whose load ran; `requested` = resume at app start |

**Layout decision.** A prototype on trace 4 data compared two layouts:

| Layout | Size | Whole-trace query | 400-sample window query |
| --- | --- | --- | --- |
| columnar rows (above) | 4.2 B/sample | 10.6 ms | 2.6 ms |
| f32 chunks in BLOBs | 4.05 B/sample | 12.4 ms | 1.8 ms |

The rows layout was kept: it is plain SQL (pass stats, MCP), resumes per page and shows no measured loss. On the
real trace 4 DuckDB compresses it to **2.4 B/sample**. Many series are flat or zero.

**One copy per series (canonical storage).** `metric_values` (+ `metric_timings`, `metric_series`) is the one
store of every fetched base series, whoever fetched it:
- The metric load writes it. The analysis job writes it too: for its window it fetches only the grid samples the
  store does not hold (the coverage gaps) with the same page writer, then copies the window into `samples`, the
  table the breakdown readers (pass breakdown, range cycles, category lanes, MCP) read
  (`Store::copy_metric_values_to_samples`; NULL → 0 as Nsight reports it). `AnalysisReport.series_reused` /
  `series_copied`.
- Per-shader series ("Per Shader Warp Occupancy", `…shader-<N>…`) are an exception: `N` is the session's shader
  catalog index, and the catalog order is not stable between ngfx-mcp sessions (trace 4: shaders 31 / 32 swap in
  about one session in three). The load fetches one series with several sessions, so a stored per-shader series
  can mix two shaders (trace 4, metric 355: 1,487 non-zero samples stored, 6,497 in a single session). The
  analysis therefore pages its occupancy in its own session unless `AnalyzeOptions::occupancy_from_store` is set
  (then "Occupancy %" = stored "Avg Warps" × 100 / warp slots, `occupancy_reused`).
- `Store::store_metric_page` merges every page with what is stored, inside one transaction and under an
  in-process lock: rows already covered are skipped, coverage is the union, the state follows it. The load and
  an analysis running at the same time (or on-demand window loads during an analysis) never write a sample twice
  and the load adopts the analysis's coverage (it skips those pages' rows; its planned pages may still be fetched).
- `samples` keeps fetched rows of its own only for the import's 7 default series (fetched at import, before any
  grid exists) and for traces without a PM grid. The load copies them into `metric_values` instead of fetching
  them again (59 series on trace 4), so the two tables agree to f32 rounding (checked on trace 4: 2,537,944
  base samples, 0 differ after rounding to f32, max relative difference 5.96e-8).
- Series whose catalog maximum is 0 are marked `zero` and not fetched, by the load or the analysis (63 on trace 4).
- Why the 100-frame analysis of trace 4 had reused nothing (`series_reused: 0`, 2.36 M samples paged): the old
  rule copied a stored series into `samples` only when `samples` held nothing for it, and an earlier 4-frame
  analysis had left the first ≈ 1,660 samples of each of the 57 series there, so all 57 were paged again from
  that offset.

## Load job

`ingest::metrics_load::load_metrics(factory, store, trace, opts, control, progress)`:

- **Workers.** N ngfx-mcp processes, each with the trace open, take tasks from one priority queue. **In the app
  N = 1** (2026-12-04): Nsight processes running in parallel destabilise the driver (captures taken while an
  import and a load ran lost their NVIDIA markers), so `model::DEFAULT_LOAD_WORKERS` = `model::MAX_NGFX_PROCESSES`
  = 1 and the app never has two `ngfx-mcp.exe` alive (next section). The library keeps the multi-worker machinery
  (`LoadOptions::workers`, the examples' `--workers`):
  - `model::choose_workers(N, free RAM)`: fewer when the free physical RAM (`GlobalMemoryStatusEx`) cannot hold
    ≈ 5 GiB per worker above an 8 GiB headroom, at least 1.
  - **RAM floor while running** (`model::adjust_workers`, docs/MEMORY_ANALYSIS.md "Metric load: RAM floor"): the
    load polls the available RAM (free + standby) every 2 s. Under 6 GiB a worker retires after its current page
    (its ngfx-mcp exits, ≈ 4.3–4.7 GB freed; at least one stays). At ≥ 13 GiB, 60 s after the last retirement, a
    retired worker comes back. Changes are ≥ 15 s apart. The full load of trace 4 had dipped to 1.6 GB free.
  - Measured on 16 full series of trace 4: 1 worker → 164 s, 2 → 104 s, 4 → 56 s, 8 → 138 s (8 thrash: each
    ngfx-mcp with the trace open holds ≈ 4.3–4.7 GB). The 4-worker speed is given up for stability.
- **Order** (`Priority`):
  1. Urgent: on-demand windows (zoomed-in samples)
  2. ExactCheck: the per-trace spot check of the 17 locally computed stall metrics ("Nsight-exact values")
  3. ExactSelected: Nsight values the selection shows (selected pass × columns and charted lane, the Breakdown's span)
  4. BucketsCoarse: the shown view's coarse bucket pass ("Bucket aggregates")
  5. ExactVisible: Nsight values of the visible table rows × visible columns
  6. BucketsFine: the shown view at its level
  7. Window: the analysis window, or the first 4 frames
  8. Check: derivation checks
  9. ExactRest: the rest of what the UI asked for (the sorted column for every pass)
  10. Focus: the view in focus and the pinned metrics
  11. Rest
  12. IdleCoarse, IdleFine: the other views' buckets (on-demand loads, once idle)
  13. Retry
- **Pages** are 10,000 samples (`PAGE_SAMPLES`), as the MCP allows. Each page is written with its coverage in one
  transaction, so the job can stop at any time.
- **Resumable.** A restart plans only the coverage gaps. The test `cancel_then_resume_fetches_each_page_once`
  checks that no page is fetched twice.
- **Cancellable** from the job UI. Everything stored so far stays.
- **Progress** is reported on the job UI:
  - phase: `window`, `checks`, then `series`;
  - samples stored out of samples planned;
  - "N/363 metrics · k of N workers".

The load lane (`src-tauri/src/metric_loader.rs`) runs beside the job queue and never makes a job wait. **One
ngfx-mcp process at a time** in the app: jobs, screenshot reads and loads take turns on it.
- A job (import, collect, analyze) or a screenshot read takes ngfx-mcp exclusively (`Backend::acquire_nsight`):
  the running load is stopped (its job says "Waiting for the running job") and starts again, under the same job
  id with its unanswered requests, once the job is done. No load starts while a job runs or waits.
- Loads run one at a time, one worker each: the trace a view asked for most recently first, then the full loads
  FIFO. A view's request for another trace stops a running full load, or an on-demand load whose view asked
  nothing for 5 s (`VIEW_SWITCH`); the stopped load waits and resumes after.
- **On-demand loads** serve the views of a trace (buckets, zoomed-in windows, pass values, pinned series).
  - Once idle they fetch the other views' buckets, then end 90 s after their last queued work or result
    (`WINDOW_IDLE_EXIT`). A request that queues nothing (stored, already queued, or given up by this load after its
    retries) does not extend it: the UI repeats its requests on each pan, zoom and progress event. A waiting
    on-demand load that no view asked about for 90 s is dropped instead of started.
  - They are stopped when the UI leaves the trace. A bucket request with nothing to fetch starts none.
- Requests and focus changes go to the trace's load, running or waiting (`LoadControl`).
- A full load starts only from "Load all samples" (the browser, Trace info), and again at app start when it was
  still requested. Nothing starts it automatically (since 2026-11-20).
- Deleting a trace cancels its loads. Shutdown cancels and waits.

## On-demand fetch

Each view group is a timeline category (`mv:<view>:<group>`; pinned metrics: `mv:pinned`).

`get_metric_lanes` returns the category envelope plus the time spans where every lane is stored
(`model::pack_metric_lanes`):
- Outside those spans the renderer greys the lane and the row says "loading…" (`CategoryDef.gapLabel`,
  `categoryGaps`).
- NaN inside a stored span means "no data" (a ratio's 0/0); it is never drawn as 0.

Zoomed out, a category's missing part is drawn from bucket aggregates (next section). Zoomed in (under 2,000
samples in view), when part of a category's visible span is not drawn from samples, the UI sends one
`request_metric_window(metrics, t0, t1)` for the whole visible span. It goes in at Urgent priority, and the loader
fetches only the span's gaps.
- **The newest view wins.** On each request, the on-demand pages still queued outside the new span are dropped.
  For example, zooming in after looking at the whole trace stops the whole-series fetch. Every category of a view
  asks for the same span, so their requests do not drop each other. A full load keeps its own planned pages.
- Requests are deduplicated per (metrics, span), and a span still missing is asked again after 6 s.
- Job progress refreshes the shown lanes, throttled to 1.5 s.

## Bucket aggregates (schema v10, 2026-11-20)

Zoomed out, a lane needs one value per pixel, not 43k samples. Nsight's `get_metric_data query=value` with a
`time_range` returns the metric over any span in ≈ 1.0–1.3 ms, whatever its length. So the view asks Nsight for its
lanes' value over each bucket of the visible span, draws them at once, and fetches samples only where zoomed in.

- **Grid** (`model::BucketGrid`, table `metric_bucket_grid`, set once per trace from the open trace's time range and
  the PM grid): power-of-two levels over `[0, end_ns)`; level L has 2^L buckets. Every coarser zoom is served by
  the stored levels (a bucket of level L is the mean of two of level L+1 only for rates; the merge does not assume
  it: it reads the finest stored level that covers each output bucket and weights by overlap).
- **Level of a view** (`BucketGrid::level_for`): about 1,024 buckets in view (`TARGET_VIEW_BUCKETS`, or the plot's
  pixel width, at least 128), never under 8 samples per bucket. Trace 4 (0.262 s, 43k samples): level 10, 256 µs
  buckets for the whole trace. First the coarse level (level − 3: 128 buckets, ≈ 2 ms) of every lane, then the
  view's level, so every lane shows within seconds and sharpens after.
- **Values.** Each bucket is Nsight's `value` of the lane's own (metric, sub-metric) over the bucket's time range,
  so it is exact for the bucket, not derived:
  - counts are Nsight's sum over the bucket, drawn per sample (`sum × sample_ns / bucket_ns`) so they share the
    sample lanes' axis;
  - rates and "% of peak" are Nsight's value as returned (not the sample mean: Nsight builds them from its own
    counters);
  - stall / pipe lanes take the same scale as their samples (× clock × SMs, or / 100 for pipes);
  - a ratio's 0 (no data) stays NaN.
  Computed memory lanes (`MEM_LANE_BASE`) have no buckets: they need their input samples.
- **Tables**: `metric_buckets(trace, metric, sub, level, bucket, value FLOAT)`, coverage per (metric, sub, level) in
  `metric_bucket_series`. One copy per bucket: `Store::store_metric_buckets` merges under one lock and skips stored
  buckets. `metric_range_values(trace, metric, sub, start_ns, end_ns, value)` holds Nsight's value over any other
  range (frames, pass instances, selections) with the same one-copy rule; exact per-action values stay in
  `action_values` (`exact`). Together they are the cache of every Nsight `value` call; the bucket and per-action
  fetches share the load's workers and priority queue, and a per-range task is the same pattern.
- **Lanes** (`get_metric_lanes`): per output bucket, the samples when all are stored there, else the bucket averages
  (min = max = mean: a bucket has no envelope). A trailer says where (`approx` spans with their bucket length), per
  lane whether it came from samples, buckets or both, and the samples in range (the UI's zoom rule).
- **UI.** A time drawn from bucket averages says so: the tooltip title "Nsight average per 256 µs", "≈" before each
  bucket value (no [min–max]), the line "Nsight average over 256 µs buckets; zoom in for samples"; in the lane a
  dotted rule and "Nsight avg / 256 µs" where wide enough; the gutter tag "≈ buckets", or "samples + buckets" when a
  lane mixes both. A lane never mixes the two silently.
- **Fetch rule** (`metricFetchPlan`): zoomed out (≥ 2,000 samples in view), buckets where a lane has no source or its
  buckets are > 2.5× coarser than the view wants; zoomed in, the samples of the visible span (an edge bucket left
  as an average does not count). Requests are gathered per view (40 ms), visible categories first, then hidden ones.
- **Order** (`Priority`): Urgent (zoomed-in samples) → coarse buckets of the view → its fine buckets → analysis
  window → checks → exact per-action values → focus → rest → when idle, the other views' buckets (coarse, then
  fine) → retries. The newest view's request drops the queued buckets of the previous one. A request with nothing
  to fetch starts no load (`view_buckets_pending`).
- **States** in the browser (`MetricDataState`): "full" (every sample), "N%" (+ "≈" when buckets fill the rest),
  "≈ buckets" (bucket averages only), "–" (not fetched). Pinning a metric loads its samples.

### No automatic full load

Import and analysis start no metric load. After import, only what is shown is fetched: the active view's buckets,
the samples of a zoomed-in span, what the analysis reads itself. "Load all samples" (browser, Trace info) is the
explicit full load: resumable (a restart fetches only the gaps; resumed at app start when cut by the app's exit),
progress on the job UI, RAM-chosen workers. Traces loaded before keep their samples (trace 4 full, trace 5
partial in the real store).

Process budget: one ngfx-mcp process in the app (`model::MAX_NGFX_PROCESSES` = 1; Nsight processes in parallel
destabilise the driver). Every process is counted in the backend's `MetricLoader::live`, `Backend::open_mcp`
refuses a connection while one is alive, and jobs, screenshot reads and loads take turns ("Load job" above): the
analysis samples stalls on its own connection, a load has one worker. Per-shader counters are named by each session's shader
index: every worker maps the store's reference shader names (entry point + hash) to its own session's indices, and
the coordinator writes them in reference space, so a series never mixes two shaders (ROADMAP item done for the
load; `AnalyzeOptions::occupancy_from_store` stays off until the analysis maps by name too).

Per-pass / per-frame / per-range values are Nsight's own (next section, "Nsight-exact values"), never the stored
samples.

### Measured (2026-11-20, RTX 5090, 4 ngfx-mcp workers; the app runs 1 since 2026-12-04, see "Load job")

Probe: `cargo run -p ingest --release --example view_buckets -- <store copy> <trace> 4 1200 [--cold <view>]`, on a
fresh import of `rt_bw16000_s300` (100 frames, 0.262 s, 43,062 PM samples; import 94.7 s) into a copy of the real
store. View level 10 (256 µs buckets), coarse level 7 (2.05 ms). Times are from the view's request.

| View (lanes) | Cold: first group / every lane / view level stored | Workers already open: every lane / view level |
| --- | --- | --- |
| Overview (23) | 11.3 / 11.6 / 16.4 s | 2.7 / 7.1 s (first view after import) |
| Compute (40) | 10.3 / 10.6 / 17.9 s | 0.9 / 12.2 s |
| Stalls (19) | 10.4 / 10.4 / 14.7 s | 0.0 / 4.4 s |
| Occupancy (74) | 10.4 / 11.0 / 22.7 s | 0.1 / 16.0 s |
| Memory (80) | 10.4 / 11.4 / 28.3 s | 1.1 / 35.7 s |
| Caches (81) | 10.7 / 11.5 / 33.5 s | 1.2 / 41.2 s |
| Atomics (15) | 10.7 / 11.0 / 14.5 s | 0.0 / 0.0 s |
| Graphics (41) | 10.1 / 10.5 / 17.6 s | 0.0 / 9.4 s |
| System (30) | 10.1 / 10.4 / 15.5 s | 0.5 / 8.2 s |

- **Cold** (`--cold`: the trace's buckets dropped, a new load): ≈ 10 s of it is the 4 workers opening the trace; the
  coarse level of every lane then lands in 0.3–1.3 s, the view level in 4–23 s more. Every view shows every lane
  within **10.4–11.6 s** (target 10–20 s).
- **Switching views** while the load runs (views requested in turn, the idle tier fetching the others meanwhile):
  every lane within 0–2.7 s.
- **Zoom to 10 ms → samples** (the visible span's samples and its clocks, Urgent): 1.2–4.0 s for 15–74 lanes with
  the workers open (Overview 2.2 s), 7.4 s (Memory, 80 lanes), 9.6 s (Caches, 81 lanes). In the release app on the
  same trace (Caches, 81 lanes, cold: the workers opening included) 18.6–30.5 s over two runs.
- **`get_metric_lanes`**, every lane of a view at once over the whole trace, 1,200 buckets, drawn from buckets:
  15.6–56.1 ms (Memory 80 lanes the slowest; one group stays under the 40 ms budget).
- **Store**: all 9 views at both levels = 421,632 bucket rows, +7.6 MB (≈ 18 B per bucket). No samples fetched
  for them.
- **RAM**: 4 ngfx-mcp processes 19.2–20.2 GiB peak (≈ 4.8–5 GiB each); available RAM fell to 1.1 GiB in the run
  right after the import (5.8–9.0 GiB in the cold runs). In the app the RAM rule picks fewer workers when less is
  free (`choose_workers`: 8 GiB headroom + 5 GiB per worker), which stretches these times.
- The full load (12.6 M samples, ≈ 12 min with 4 workers) is no longer needed to see any view; "Load all samples"
  remains for exact sample envelopes everywhere.
- Release app (trace 6, screenshots `<scratch>/shots12/`): the Caches view draws from the stored buckets in
  0.25 s; Graphics, never shown, in 0.3–5.5 s (sooner when the idle tier had fetched its coarse level).

Fixed on the way: a sub-metric derived with a clock's cycles is no longer skipped when only its base series is
stored (it got neither samples nor buckets: VRAM Read Bandwidth in GB/s stayed "loading…"); a known-zero series'
cycle-derived sub-metrics are 0, not NaN outside the clock's coverage; zoomed-in windows also fetch the clocks of
the span; a request with nothing to fetch (`view_buckets_pending`, `window_pending`) starts no load.

## Nsight-exact values (schema v11, 2026-11-20)

**Rule** (user decision 2026-11-20): every metric value the app shows for a pass, a frame, a frame range or a
selected time range equals what Nsight displays for it. No value is estimated from the PM samples. A value not
fetched yet reads "…" (pending), never a stand-in.

**Sources.**
- Nsight's `value` (`gpu_trace.get_metric_data query=value`, one documented `range_selector` per call: `queue_range`
  for an action, `time_range` for a span), cached in the store: `action_values` with `exact` (per action) and
  `metric_range_values` (per span, matched to ±0.5 ns). A pass has one action per frame by construction
  (`model::PassKey`), so a pass's per-frame value is its action's value; a frame where a pass has several actions
  shows no value (none on the rt_scene traces).
- The 17 PM stall metrics (`tpc__warps_issue_stalled_*.avg.per_cycle_elapsed`, `model::is_local_exact_counter`) are
  computed locally as the time-weighted mean of the stored samples over the instance: measured equal to Nsight's
  value on every action of trace 4 (rel ≤ 1e-8). Each trace gets a spot check first (`EXACT_CHECK_ACTIONS` = 2
  actions per metric, chosen spread out and non-zero, at ExactCheck priority; tolerance rel 1e-5 / abs 1e-7):
  results in `exact_checks` (schema v11). A metric whose check fails goes back to Nsight for that trace, and the
  trace gets a warning. Until the check ran, the stall metrics come from Nsight too. Only fully stored instances
  are computed locally.
- Ratios Nsight returns as 0 over a 0/0 instance stay "no value" (the existing zero rule).

**Where.**
- Pass stats table (every view's columns, imported metrics, pinned metrics): Nsight's value per instance, median
  [p5, p95] across frames. A cell with pending instances shows "…" (tooltip: N of M instances loading).
- Selected range statistics: the selected pass's per-frame values (the sparkline, numbers row "… Nsight values
  loading (x of N frames)").
- Breakdown: the Selection block's span (one Nsight call per metric over the whole span × the span's SM-cycles; GPC
  Frequency over the span is its clock), the memory and atomics analyses (one input per pass instance, or the
  range: "active" / "while active" are per instance), the per-pass breakdown (analysis values are Nsight's).
- MCP tools (below): the same values, fetched through the app when it runs.

**What stays sample-defined, labelled as such.** Zoomed-in lane envelopes and their tooltips ("PM samples
(sample-defined)"), zoomed-out bucket means ("Nsight average over … buckets", already Nsight values per bucket),
outside-app bursts and idle spans inside actions (engine-activity samples, "sample-defined" in their tooltips), and
the PM-sample min / max that `metric_stats` returns next to the value. GPU idle gaps and every duration are exact
timing from the trace.

**Requests** (`src/state/exactActions.ts`, `request_exact_values`). One request describes what is on screen, in
blocks (`ExactGroup { passes, lanes, ranges, tier }`):
- tier 0: the selected pass × (the charted lane, the visible columns, every column); the Breakdown's span and the
  selected pass's memory / atomics inputs while the Breakdown tab is open;
- tier 1: the visible table rows × visible columns (from the table's scroll viewport);
- tier 2: the sorted column × every pass.
The loader plans them in that order (pass-major within a block) as ACTIONS tasks of `ACTION_TASK_ACTIONS` = 25
actions. The newest request replaces the queued exact work of the previous one, so a selection change drops the
old selection's queue. Nothing is ever queued for the whole trace × all metrics: the UI asks for what it shows, an
MCP tool for what it was asked. A request with nothing missing starts no load. Requests are debounced 60 ms, resent
after 6 s while something is still pending; job progress refreshes the pending cells every 400 ms.

**Measured** (trace 6, rt_bw16000_s300, 100 frames × 34 passes, store copy, 2 workers by the RAM rule at
≈ 19 GiB free; `cargo run -p ingest --release --example exact_values`):

| step | values | time |
| --- | --- | --- |
| cold: selected pass × 12 Overview columns (≈ 10 s opening the workers) | 1,200 | 10.84 s |
| cold: every pass × the Overview columns (30,600 of 40,800 were pending) | 40,800 | 18.88 s |
| warm: selected pass × 7 Caches columns | 700 | 0.47 s |
| warm: selected pass × 1 lane (Selected range statistics) | 100 | 0.24 s |
| warm: every pass × the Caches columns | 23,800 | 6.80 s |
| warm: frames 10–19 span × 12 lanes | 12 | 0.20 s |

In the release app (CDP harness, store copy, Overview: 16 columns, 2 workers): opening the trace, the 18 pending
visible cells were Nsight's values after 8.6 s (≈ 8 s starting the workers); selecting a pass with the workers open,
its row and the Selected range statistics were exact after 1.06 s and 0.81 s (two passes), 3–6 ms when cached; a
cold selection (workers starting) 8.8 s. `request_exact_values` round trips: median 1.8–2.2 ms.

≈ 1.0–1.3 ms per `value` call per ngfx-mcp process (one request at a time per process). The documented schema has
one `range_selector` object per call (types `time_range`, `marker`, `queue_range`, `api_event`;
`additionalProperties: false`) and no batch tool, so there is no multi-range call to use.

Spot checks on trace 6: all 17 stall metrics passed (2 pairs each, max rel err 0). Direct comparison against
Nsight `value` calls: 50 of 50 shown values equal (SM Throughput % of peak, L1TEX / VidL2 hit rates, TEX Stalled
on Descriptor Cache Miss count, GB/s rates, stall cycles, GPC Frequency; pass 26 frames 3 and 57, and the frames
10–19 span).

## Views

`model::build_views(catalog, stall scale, typical max)`:

- **Overview**, **Atomics** and **Ray tracing** are curated (`model::ATOMICS_VIEW`, docs/GPU_IDLE_AND_ATOMICS.md;
  `model::RAYTRACING_VIEW`, crates/model/src/raytracing.rs). The other
  views are made of home groups (`model::GROUPS`); a curated view's metrics also stay in their home group.
- Every catalog metric has exactly one home group (`home_group`: by name, then by counter prefix), and every
  group belongs to a view. On the rt_scene catalog all 363 metrics land in a named group; none falls to "other".

| View | Lanes (trace 4) | Groups (examples) |
| --- | --- | --- |
| Overview | 23 | unit throughput (% of peak), issue (busy cycles), main stalls (cycles), warps, bandwidth, graphics pipes, clock |
| Compute | 40 | issue & math pipes (busy cycles), tensor, SM throughput, active threads per instruction, launches, latencies, RT cores |
| Stalls | 19 | the 19 PM warp states as stall cycles (stacked, Nsight colours) |
| Occupancy | 74 | warps by stage / shader type / shader, registers, thread groups, shared memory |
| Memory | 78 | VRAM, L2, L2 traffic by source, L1TEX by space, shared memory, links, system memory, latency |
| Caches | 81 | hit rates and hit / miss traffic: L1TEX, L2, SysL2, descriptor, constant, instruction caches |
| Atomics | 15 | global / surface atomics (GB/s), L2 atomic unit (% of L2 cycles busy), shared atomics and bank conflicts, L2 hit rate of atomics, LG / MIO throttle, Long Scoreboard, Membar (cycles) |
| Ray tracing | 15 | RT core throughput (% of RT core peak), API rays (TraceRay / RayQuery) and HW rays incl. recasts (rays/kcycle), ray tracing shader-stage warps (stacked: ray generation, closest hit, any hit, miss, intersection, callable, internal), RT core stalls Long Scoreboard / MIO Throttle (cycles), SM / L1TEX throughput and L1TEX hit rate as context. Inline ray queries run in their caller's stage, so they show in the rays and RT core lanes, not in the stage warps. MCP: `metric_catalog view=raytracing`; `raytracing_analysis` (a pass + frames or a time range: API / HW rays per frame, per second, recast ratio, RT core busy %, RT core stall cycles and their share of the stall cycles, stage warps, L1TEX / SM context, provisional verdict; no scope = the passes casting rays) |
| Graphics | 41 | ROP, raster / Z-cull, pixels, geometry, texture quads, screen / world pipes |
| System | 30 | clocks, PCIe, engines, front end, synchronisation |

**Units.** Every lane says what its percentage is of:
- "% of peak" for a throughput;
- "% hits" for a hit rate;
- "% of register file", "% of the warp slots", and so on.

**Stalls and pipes are shown as cycles**, in the trace's stall scale (`StallScale`):
- Stall lanes show PM warps × clock × SMs = stall cycles per µs, with an axis maximum of 48 warps.
- Pipe lanes show % of peak / 100 × clock × SMs = busy cycles per µs.
- Pass columns sum them as cycles.
- A trace that was never analysed has no analysis clock. It takes the median of its stored GPC Frequency series
  instead (`Store::metric_stall_scale`). Until that series is stored, stalls stay in warps.

**Pass table.** Each group's first lanes are pass-table columns (`get_metric_pass_stats`):
- Counts add up over a pass.
- Everything else is a time-weighted mean.
- Headers carry the unit.

**UI.** The top bar has a view `<select>` and the "All metrics" button. Together they replace the old metric
picker. The browser:
- searches the 363 metrics by name, description, counter, view or group;
- shows what draws each metric ("Data": full / N% / ≈ buckets / –) and its view / group;
- pins any metric (its home lane, or a chosen sub-metric) as a timeline row and a pass column, remembered by
  name across traces;
- keeps the Lane / Col checkboxes for the imported metrics;
- has the "Load all samples" button (also in Trace info, with progress and Cancel).

## Commands and MCP tools

The Tauri commands are listed in CONTRACT.md. The MCP tools:

- `metric_catalog {search?, view?, offset?, limit?}` (`view=atomics` lists the Atomics view's metrics): name, description, view / group, sub-metrics with unit,
  derivation and check error, and each metric's `data` state: `series` (sample series load state, % stored),
  `values_source` (`nsight`, `pm_samples_checked`, `nsight (local check failed)`, `nsight (local check not run
  yet)`) and `nsight_values_stored` (per action, per range); `local_checks` lists the spot checks.
- `metric_stats {metrics: 1–16 names or indices, subs?, t0_ns?, t1_ns? | per_pass + frame_start? / frame_end?,
  limit?}`: Nsight's value over a time range (plus the PM samples' min / max, labelled sample-defined), or per pass
  the stats across frames of Nsight's value per instance (`pending_instances` while values are missing).
- Missing Nsight values: inside the app the tools ask the app's metric load and wait (`ExactFetch`, at most
  `TOOL_FETCH_MAX_VALUES` = 20,000 values and `TOOL_FETCH_TIMEOUT` = 60 s per call; `nsight_fetch` in the answer
  says what happened). The stdio binary reads the store only and reports what is pending. `pass_stats`,
  `top_passes` (metric sort), `metric_in_range` (`value.nsight`), `range_stall_cycles`, `memory_analysis` and
  `atomics_analysis` follow the same rule.

## Real numbers (rt_scene trace 4 "rt_bw16000_s300", 100 frames, 43,016 grid samples, RTX 5090)

| What | Number |
| --- | --- |
| Full load, 4 workers | **710 s (11.8 min)**: 1,879 pages, 12.56 M samples fetched; 63 zero series, 59 reused, 0 failed |
| Analysis window (4 frames) of every series | **34.1 s** from the start (≈ 10 s opening the 4 workers + ≈ 2 s catalog and factor fits) |
| Derivation | 353 sub-metrics derived, 173 checks, 0 failed; 2 not derivable (the "Peak IPC" constants) |
| Check errors | dram ≤ 2e-8, lts ≤ 3e-8, gpc ≤ 4.8e-5, sys median 2.6e-8 (PCIe 1.3e-3, under the 2e-3 tolerance) |
| Peak RAM | ngfx-mcp 17.2 GB for 4 workers (≈ 4.3 GB each); the loader ≤ 200 MB; lowest free physical RAM 1.6 GB (standby not counted) |
| Store size | 32.5 MB (+ 94 KB WAL) before → 63.2 MB after (+30.7 MB, ≈ 2.4 B per stored sample) |
| `get_metric_lanes`, one group, 3,200 buckets | whole trace: median 15.7 ms, worst 36.8 ms (35 lanes); 10 ms window: worst 10.9 ms |
| `get_metric_lanes` in the running app (release build, CDP, 63 calls over the 8 views) | median 17.2 ms, p90 23.9 ms, max 42.5 ms |
| `get_metric_views` / `get_metric_catalog` | 4.1 ms / 2.7 ms |
| `get_metric_pass_stats` per view (34 passes) | 12–40 ms |

A trace never analysed (rt_scene trace 5, 500 frames), opened on the Graphics view over 12 ms:
- The stored lanes show at once, and the rest is greyed "loading…".
- The window-only load (2 workers, ≈ 10 s to open them) fetches that span.
- Its Stalls view shows cycles/µs from the stored GPC clock.

Screenshots: `<scratch>/shots8/13-…` to `15-…`.

## Limits

- Two sub-metrics cannot be derived: the "Peak IPC" constants (`.peak_sustained`), which are not per sample.
- Bucket aggregates are means over the bucket: a spike shorter than a bucket is flattened until zoomed in (the
  tooltip says so).
- Computed memory lanes have no buckets: zoomed out on a trace not loaded they stay "loading…" until zoomed in or
  loaded.
- "Load all samples" while an on-demand load runs turns that load into the full one, with its workers.
- Multi-pass metric sets are not handled: Top-Level Triage is single-pass.
- The Memory analysis (roadmap item 5) is not part of this feature. The Memory view only shows the series.

## Bulk paths checked (2026-11-20): none gives GPU Trace samples faster

Goal: replace the per-sample MCP fetch (`get_metric_data query=samples`) with a bulk path, using documented
interfaces only (GTAPI.dll has no header or docs, and the EULA forbids reverse engineering it).

Every documented interface was checked on a fresh rt_scene capture: 100 frames, 300 submits, 43,301 grid samples,
the trace 344 MB. The result: **no documented interface returns a GPU Trace's per-sample series other than
`get_metric_data query=samples`.** Nothing was built. The MCP load stays the only path.

| Path | What it holds | Cost (measured) |
| --- | --- | --- |
| `ngfx.exe --auto-export` (GPU Trace Profiler activity) | one **whole-trace aggregate** per sub-metric, no samples | capture + export 60.2 s, against 36.5 s for the same capture without export: the export adds ≈ 24 s. 105 KB of files |
| ngfx-mcp Workflow profile, `ngfx_query from=metrics` | the same 718 aggregates + `frame.gpu_time_ms` ("sampled metric values use the full trace range") | 10 ms for all 719 rows, after an 8.2 s open |
| ngfx-mcp Native `get_metric_data` | `samples`: one sub-metric per call, `limit` ≤ 10,000 (an array `metric_index` or `limit: 50000` → RPC -32602); `value`: one aggregate per call | see below |
| Nsight Graphics UI export | not scriptable: `ngfx-ui.exe` has no CLI (`--help` opens the UI); `nsight_graphics_ui.open_file` only opens a file | – |
| Nsight Graphics SDK (`SDKs/NsightGraphicsSDK`) | injection and trace control only (`NGFX_GPUTrace_*`), no trace reading | – |
| Re-exporting an existing `.ngfx-gputrace` | impossible: `--auto-export` runs only right after a capture; `--replay` takes a Graphics Capture, not a trace; no MCP tool exports metrics (`export_gpu_trace` makes a trace from a Graphics Capture) | – |
| Nsight Systems GPU Metrics (`nsys profile --gpu-metrics-set=gb20x-top`, `nsys export --type=sqlite`) | per-sample series, but from a **separate run**, not the GPU Trace: 278 sub-metrics of 159 metrics (151 named as in GPU Trace) | see below |

**`--auto-export` files** (in `<output-dir>/BASE/`, tab-separated text named `.xls`):
- `GPUTRACE_FRAME.xls`: 718 lines `<full_id>\t<value>`, exactly the catalog's sub-metrics in catalog order
  (metric index, then sub-metric). This covers all 363 metrics; one counter id appears twice because two metrics
  share it. Values are printed with 6 significant digits.
- `GPUTRACE_REGIMES.xls`: a header (`flattened_event_name` + the 718 ids) and **no rows**. The trace has no markers
  or regimes.
- `FRAME.xls`: `GPU frame time\t263.812`: the trace duration in ms, equal to `trace_time_range` and to the
  grid end, 263,812,288 ns.
- `D3DPERF_EVENTS.xls`: a header only (`event_text, time_ms`).
- `REPRO_INFO.xls`: the system and session settings, as `info_table_entries` gives them.
- `ReportGeneratorTags.txt` (next to the trace): `GPU Trace Data | BASE`.

The export has no timestamps, no time series, no per-action or per-frame rows and no shader-profiler or stall data.

**The aggregates match MCP.** All 718 values match `get_metric_data query=value` over the whole trace (and over
the grid, which equals it here) within a relative difference of 1e-5, the export's rounding.
- Counts are the sum of the MCP samples: `dram__sectors.sum` = 21,895,953,632 = Σ of the 43,301 samples.
- Rates and clocks are the time-weighted sample mean: GPC 1987.24 MHz, VRAM 82.9982 GB/s.
- Throughput % is not the time-weighted sample mean: SM Throughput 35.90 against 36.16. A range's "busiest unit"
  is not the mean of the per-sample maxima.

The loader already gets these aggregates through `value` (`fit_factors`, ≈ 1.3 ms per call), so the export adds
nothing.

**`get_metric_data query=samples` costs** (one ngfx-mcp process; this run had two other agents' ngfx-mcp
processes on the machine, so the numbers are higher than the earlier ≈ 0.2 ms):
- 0.32–0.48 ms per sample for every page size from 25 to 10,000 samples. The time is spent per sample, on the
  server.
- `sample_timings`: 0.11 ms per row.
- A re-read of the same samples is faster (cached), so only first reads count.
- A 1 ms `range_selector` window (164 samples) costs 62 ms.
- **Pipelined requests on one process run one after another**: 4 pages written at once came back at 3.8, 7.6,
  11.2 and 15.1 s. Parallelism therefore needs processes, each holding the trace (≈ 4.3–4.7 GB).
- `value` over one sample's span costs 1.0 ms, more than the sample itself.

**Nsight Systems GPU Metrics** (2025.5.2 on rt_scene, 200 kHz, `-t none`):
- 100,000 samples at a median 5.02 µs period (≈ 0.5 s of GPU time) of 278 sub-metrics, then "Sampling buffer
  overflow".
- `nsys export --type=sqlite`: 15.0 s for 27.7 M values (`GPU_METRICS(timestamp, metricId, value)`), 925 MB.
  That is about 0.5 µs per value, against ≈ 300 µs through MCP.
- nsys exited with an access violation (0xC0000005) after writing the report.
- With `--delay=12` the sampler failed to start ("Already under profiling", `GPU_PeriodicSampler_BeginSession`).
- It is a different capture: it cannot run during a GPU Trace (one PM session at a time), so its samples do not
  line up with the trace's actions. It covers 159 of the 363 metrics.
- It would be a second capture backend, not a faster loader of GPU Trace data.

Script and raw results: `<scratch>/export/` (`verify.py`, `verify1.json`, `pagesweep.json`, `cap1/`, `nsys/`).

**What can still make the load faster** (all documented):
- fetch less: the on-demand windows and zero-series skips already do this;
- per-bucket `value` aggregates for zoomed-out views: ≈ 1–1.3 ms per bucket whatever its length, so 1,000
  buckets of a 43k-sample series cost ≈ 1.3 s against ≈ 9–16 s for its samples (**done** 2026-11-20, "Bucket
  aggregates": every view's lanes within 10.4–11.6 s of a cold start);
- more worker processes when RAM allows.

## Shader profiling capture (schema v12, 2026-11-20)

The Collect dialog's third preset, "Shader profiling", is for instruction-level shader data, not timings. Contract:
docs/CONTRACT.md "Shader profiling preset".

What it turns on, beyond the Metrics preset (16000 MB/s, real-time shader profiler):

| Option (`launch_session` architecture entry) | Value | What the trace gains |
| --- | --- | --- |
| `per_line_active_threads_per_warp` | true | Nsight's SASS counters per shader and per line: `inst_executed`, `thread_inst_executed_pred_on`, `active_threads_per_warp` (else `available: false`, zeros). **Replay only**: on a live app Nsight turns it off ("SASS counter collection is only supported on a replayer") |
| `pc_samples_per_pm_interval_per_sm` | 100 | warp sampling every 512 cycles (the floor): 4× the default's PC samples per line |
| `multi_pass_metrics` | not sent | Blackwell: `supports_multi_pass_metrics: false` |
| `metric_set` | not sent | Blackwell has one set, Top-Level Triage |

**PC samples vs PM resolution (measured 2026-11-21, RTX 5090, scene_viewer (an app whose shaders are built with debug
info) on the path tracer, rt_scene msaa_4x / 16 spp, 10 frames, 16000 MB/s).** `pc_samples_per_pm_interval_per_sm` sets how many PC samples fit in one PM
sample, so a larger value stretches the PM samples:

| PC samples / PM interval / SM | PC samples | Warp sampling interval | PM sample | Note |
| --- | --- | --- | --- | --- |
| default | 5.7 M | 2048 cycles | 6.1 µs | |
| 30 | 11.3 M | 1024 | 8.3 µs | "Periodic sampling had some samples merged due to too high sample rate" |
| **100** | **22.7 M** | **512** | **15.9 µs** | preset value |
| 500 | 22.6 M | 512 | 59.6 µs | |
| 2000 | 22.5 M | 512 | 223.6 µs | |

GPU work time was 37.0–37.5 ms in every run: without SASS counters nothing is patched.

**Timings.** A live capture with this preset is not perturbed (Nsight leaves the SASS counters off); its metrics have a
coarser time resolution (16 µs PM samples instead of 6 µs). Only a trace whose SASS counters were applied (a replayed
capture, or an imported file whose shaders carry them) is marked perturbed: Trace info "Capture: Shader profiling
capture: timings perturbed", a "timings perturbed" badge in the status bar, the note in the warnings; every MCP tool
result naming the trace carries `timings_perturbed`, and `compare_traces` adds a settings warning. A live capture's
Capture line says "no SASS counters (live capture: replay only)".

**Exactness.** Everything shown per line is Nsight's: samples, stall reasons, `inst_executed`,
`thread_inst_executed_pred_on`, `active_threads_per_warp`. The one derived figure, predicated-on threads per warp
(`thread_inst_executed_pred_on / inst_executed`), is labelled "derived" in the table header, the MCP field name
(`derived_pred_on_threads_per_warp`) and the tool notes. `pct_of_shader` is line samples / the shader's samples over the
same range, as for the hot lines.

**Every line, not the hottest 40.** For every trace (any preset), the analysis now reads each sampled shader's whole code
file with `line_performance` and keeps every line with samples or executed instructions (`shader_lines`); the hot lines
(`hotspots_shader`, capped at 40 by Nsight) stay as they were. Measured on rt_scene trace `rt_bw16000_s300` (Metrics
preset, whole trace): `gather_far` has 336 sampled SPIR-V lines out of 1,226 (14.6 M samples), against 40 hot lines kept
before; reading them costs 79 ms (`line_performance`, 1,226 lines) + 13 ms (text) on the same range. That trace's
shaders have no debug info, so lines are SPIR-V lines of the module (`source_type` "intermediate"); OIT's GLSL shaders give source
lines.

**Where it shows.** The Breakdown tab's Shader block (select a shader in "Shaders in flight", or click a shader's name
under "Stalls by shader" of a pass): the hot lines add the
active threads per warp of each line (under 16 of 32 marked) and the shader's executed instructions; "All N lines with
data" opens the per-line table (line, code, % samples, top stall, executed, active threads per warp, predicated-on
threads per warp (derived)), sortable by samples, executed instructions, divergence (fewest active threads first) or
line. MCP: `shader_hotspots` (`sass` per line, `shader_sass`, `lines_with_data`) and `shader_lines`.
