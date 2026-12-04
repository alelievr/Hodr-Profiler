//! The triage playbook (`triage_guide` tool) and the short server instructions sent at `initialize`.

/// Sent as the server's `instructions`: the flow in a few lines, pointing at `triage_guide`.
pub const INSTRUCTIONS: &str = "\
Hodr Profiler store: NVIDIA GPU Trace data (Nsight Graphics) already imported and normalised. The analysis tools are \
read-only and fast. To get new data, the running app does the Nsight work as background jobs: collect_trace (launch \
an application and capture it), import_trace (.ngfx-gputrace file), analyze_trace (SM breakdown; estimate_analysis \
first), load_metrics; follow them with job_status (wait_s) and stop them with cancel_job. trace_screenshot shows what a \
trace captured. Triage top-down (NVIDIA P3 method): \
list_traces -> trace_overview -> insights (findings already recorded: build on them, do not repeat them) -> frame_summary (frame -> top passes by GPU time, idle gaps) -> pass_stats \
(per pass: duration + metrics with reliability) -> pass_frames (per-frame values: which frames spike) -> query_range / metric_in_range / api_calls for evidence -> \
pass_breakdown / action_stalls / range_stall_cycles / occupancy_limiter (analysis window; trace_overview.analysis says if analysed; stalls and pipes in cycles) \
-> memory_analysis (memory-bound pass or span: does each memory unit reach its calibrated full speed when accessed, latency per read vs expected and where the excess comes from) -> atomics_analysis (passes using atomics; L2 atomic unit, shared bank conflicts) / raytracing_analysis (passes casting rays: API vs HW rays, RT core busy, RT core stalls) / gpu_idle (idle gaps, outlier gaps, GPU activity outside the app, preemption; no CPU-side data) \
-> shaders_in_flight (which shaders share the GPU in a time span) -> shaders / shader_hotspots (shader files and hot source lines) -> shader_lines (every line with data; executed instructions and active threads per warp in shader-profiling captures) -> find_shader_source (source-repo location of a shader whose hot lines are SPIR-V only). \
A result carrying timings_perturbed is a shader profiling capture: never draw timing conclusions from it. Every claim must cite evidence from tool \
output: trace id, frame(s), pass key or action id, time range in ns, metric name, value and unit. Record each \
finding with report_insight (its evidence is re-checked against the store). Call triage_guide once for the \
full playbook (stall taxonomy, headroom rule, evidence kinds). get_selection returns what the user has \
selected in the app.";

/// Returned by `triage_guide`.
pub const TRIAGE_GUIDE: &str = r#"# GPU trace triage playbook (NVIDIA "Peak-Performance-Percentage" / P3 method)

## Order of work
0. insights: what earlier runs already recorded on this trace (and pass). Do not report the same finding
   again; extend it with new evidence, or say why the new evidence contradicts it.
1. trace_overview: clocks must say "Locked to Base" for timings to compare across runs; note the PM sample
   interval (metric time resolution), metric coverage end (metrics are missing after it), warnings
   (dropped samples), and which metrics have per-action values.
2. frame_summary: frame time (median, p10-p90), GPU busy % per queue and the largest idle gaps (a GPU-idle
   gap is a CPU/sync/present problem, not a shader problem). Then the passes taking most of the frame.
3. top_passes / pass_stats on the 2-5 heaviest passes: median duration with p10-p90, CV and reliability.
   Passes < 5 us are noise for timing, 5-10 us marginal, >= 10 us reliable. A high CV or p90 far above
   the median: pass_frames lists the frames (outliers flagged) to cite or to inspect with query_range. Metric values on passes
   shorter than 2 PM sample intervals are averaged over a sample longer than the pass: do not trust them.
4. Per pass, find the top limiter: the unit with the highest "% of peak" (SM Throughput, SM Issue Stage,
   L1TEX, VidL2, VRAM bandwidth, pipe throughputs). > 80% = that unit is the limiter (throughput bound);
   all units < 60% = latency bound (look at stalls and occupancy).
5. Stall breakdown (pass_breakdown / action_stalls / range_stall_cycles when analysed), in CYCLES:
   - PM stall cycles (pass_breakdown.cycles, action_stalls.stall_cycles, range_stall_cycles.stalls): cycles of
     reason R = PM "Stalled on R" (average warps per SM in that state per cycle) x SM-cycles elapsed (duration
     x SM clock "GPC Frequency", MHz = cycles/us) x SM count. Each stalled warp counts once per cycle
     (warp-cycles), so the 19 states sum to resident warps x elapsed SM-cycles and one reason can exceed the
     elapsed SM-cycles (several warps stalled at once). Compare reasons with each other and with
     elapsed_sm_cycles; "Selected" is issuing (not a stall), "Not Selected" is eligible-but-not-picked (not a
     latency stall). Unit "cycles per SM" = unknown GPU (no SM count). cycles.available false = analysed
     before the clock was read: values are average warps; say so (the user can re-run the analysis).
   - Per shader (stall_samples.shaders[].reasons[].est_cycles): the reason's PM cycles over the same actions
     x the shader's share of that reason's profiler samples: an estimate. pct_of_samples is a share of
     profiler samples, not of time. Under 200 samples = low confidence; "mixed" = other pipelines' shaders may
     have leaked in.
   - Pipes (cycles.issue, cycles.math_pipes): busy SM-cycles = % of peak x elapsed SM-cycles. Issue (warp
     instructions issued, 4 per cycle per SM) is the shared limit; the math pipes run in parallel, so never
     add their cycles. "issued" pipes = instructions at the pipe's peak rate; "active" = counted busy cycles.
     SM Throughput is the busiest SM unit's % of peak, not a sum of pipes.
   - A span (frame range, time window): range_stall_cycles integrates the PM series over ALL work in it
     (overlap and idle included); it covers only the analysed part (covered_ns).
   - Who was resident during a span or a stall spike: shaders_in_flight(t0_ns, t1_ns) lists the shaders
     holding the GPU's warp slots (Nsight per-shader warp occupancy: mean / max % of warp slots, warps per
     SM, time present). Stalls are GPU-wide, so a spike while two shaders overlap (a long dispatch running
     next to a draw, or the tail of one pass under the next) can belong to either: check each shader's
     own stalls (pass_breakdown / action_stalls per shader, est_cycles) before blaming one. Low total
     warp-slot use with a dominant shader = an occupancy problem of that shader (occupancy_limiter).
     There is no per-SM data in GPU Trace: never claim which SMs ran a shader.
   - Ray tracing (passes with rays: raytracing_analysis without a scope lists them): API rays (TraceRay /
     RayQuery calls) vs HW rays (with recasts), RT core busy % of peak, Long Scoreboard (RTCore) = waiting
     for RT core results, MIO Throttle (RTCore) = RT core queue full, L1TEX hit rate as BVH-fetch context.
     Inline ray queries (e.g. an inline ray query in a compute shader) run in the caller's stage: they
     show in rays and RT core metrics, not in the ray tracing shader-stage warp counters.
6. Occupancy limiter (occupancy_limiter): why more warps cannot be resident to hide latency, or
   "inconclusive" with what would decide it.
7. Source: shaders / shader_hotspots give the shader files and hottest lines (whole analysis window);
   shader_lines lists every line with data (sort by samples, inst_executed or divergence).
   - Shader profiling captures (trace_overview.capture.timings_perturbed, and `timings_perturbed` on every
     result naming the trace): lines carry Nsight's SASS counters: inst_executed (warp instructions),
     thread_inst_executed_pred_on and active_threads_per_warp (divergence: < 16 of 32 threads active = heavy
     divergence). derived_pred_on_threads_per_warp is derived, say so. Their durations, frame times and
     time-based metrics are perturbed by the shader patching: no timing claims, no compare_traces deltas.
   - Source hotspots (source_kind "source", e.g. a GLSL file embedded in the trace): cite those lines as
     they are (file name as shader_hotspots gives it); report_insight stores them with origin "trace".
   - SPIR-V-only shaders (source_kind "intermediate": file "comp.10000.spv (…)", text = SPIR-V
     disassembly; shaders built without debug info): call find_shader_source(shader_index) to map the
     shader to the source repository by entry point, stage and the resource names in its SPIR-V lines.
     Cite the top candidate's repo-relative file:line (the entry point, or a resource_lines line) in
     sourceRefs: report_insight checks it exists (origin "repo"). Say the mapping is by entry point, not
     line-exact; never present a SPIR-V line number as a source line. For line-exact hotspots, recapture
     with shaders built with debug info (find_shader_source's debug_info says how).
   - Captures with debug info: hotspot files are the application's shader sources (absolute paths of the
     build machine, source_kind "source") and lines are real source lines: cite them directly after
     normalising the path separators (DXC can mix \ and / in include paths); find_shader_source's
     debug_info_files maps them onto repo files. If the app names its passes, prefer pass labels over
     "entry point · vkCmdDispatch" names. Debug info built on optimised code leaves the instructions
     unchanged, so timings compare with a capture without it.
   - Any other file: find it in the source repo (Glob / Grep) before citing; a sourceRef that is neither in
     the repo nor a shader file of the trace is rejected with similar file names.
8. Fix candidates, each with its evidence and an expected headroom range; record each finding with
   report_insight.

## Stall taxonomy (warp states; group them before reasoning)
- Memory latency: Long Scoreboard (waiting on L1TEX: global/local/texture/surface data), LG Throttle
  (local/global queue full), Tex Throttle (texture pipe queue full).
- Shared memory / MIO: Short Scoreboard (MIO results: shared memory, special math, ...), MIO Throttle.
- ALU / execution: Math Pipe Throttle (a math pipe is saturated), Wait (fixed-latency dependency),
  Dispatch Stall.
- Synchronisation: Barrier (bar.sync / workgroup barrier), Membar (memory fence).
- Front-end / control: No Instruction (i-cache miss / no instructions), Branch Resolving (divergence,
  branch target), Drain (waiting for memory writes at exit).
- Idle / not limiting: Not Selected (eligible but another warp issued: good, means enough warps),
  Selected (issuing: report it as issuing cycles, not a stall), Sleeping.
Long Scoreboard dominant + low L1TEX/L2/VRAM throughput = latency bound: raise occupancy, prefetch,
improve locality. Long Scoreboard + high throughput = bandwidth bound: reduce bytes (formats,
compression, caching).

## Headroom rule
If a limiter accounts for a fraction f of the pass time, removing it gives at best t_new >= t * (1 - f).
The gain is capped by the next limiter's throughput (a unit already at 70% of peak caps the speed-up
at about 1/0.7). Always state headroom as a range with its assumptions, never a single number.

## Evidence rule
Every claim cites: trace id, frame or frame range, pass key/label or action id, time range [t0_ns, t1_ns],
metric name with unit and value (median and p10-p90 across frames when available), and the reliability
flag. Say "unknown" or name the missing data (e.g. "stall analysis not available yet") instead of guessing.
Compare runs only when both have locked clocks and the same PM bandwidth; use compare_traces' noise
estimate before calling a delta real; compare_traces(metrics=[...]) gives the same per-pass deltas for
metrics (e.g. L2 hit rate before / after a change).

## report_insight evidence
kind pass_time (actionId, or passKey + frames: median GPU time per frame; unit us / ns / ms, or "%" of
the median frame), metric / occupancy (metric name or key; of an action, the pass's median across frames,
or the duration-weighted mean over t0Ns..t1Ns; for "Stalled on <R>" and the Issue / math pipe metrics,
unit "cycles" checks the cycle values exactly as pass_breakdown.cycles (median per frame),
action_stalls.stall_cycles or range_stall_cycles (t0Ns..t1Ns) report them), stall (stall type name /
short name or taxonomy group; unit "%" of samples or "samples"; or "cycles": the type's PM cycles over the
scope's stall-analysed actions, with shaderIndex that shader's est_cycles; scope action / pass / time range
(not for cycles); shaderIndex optional), gap (t0Ns,
t1Ns: an idle interval on some queue; value = its length). Values are recomputed: off by more than
max(2%, the p10-p90 spread across frames) rejects the insight with the actual numbers. headroom
{conservativePct, optimisticPct, rationale}: optimisticPct <= the cited stall % and <= 100 - the busiest
unit's % of peak.
sourceRefs [{file, line?, note}]: repo-relative engine files (must exist, line inside the file: origin
"repo"), or a shader file of the trace with one of its stored hot lines (origin "trace"); anything else
is rejected with candidates.
"#;
