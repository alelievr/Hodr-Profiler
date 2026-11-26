# GPU idle gaps, GPU activity outside the app, and atomics

Two analyses built on the stored GPU Trace data (2026-11-20):

1. **GPU idle and outside-app activity** (whole trace, per range): where the captured app's GPU work stops, how
   long, which gaps are outliers, and whether anything else used the GPU meanwhile.
2. **Atomics** (per pass and per range): which kind of atomics run, how busy L2's atomic unit is, shared-memory
   bank conflicts, the related stalls, and a one-line verdict.

## GPU Trace has no CPU-side data

GPU Trace records the GPU side only: the app's queue ranges (submits, command buffers, actions) with GPU
timestamps and GPU-wide PM counters. It records no CPU thread, CPU timing or driver call stack. An idle gap shows
**where** the CPU did not feed the GPU in time (a CPU-side stall, a wait on a fence, presentation pacing, a
slow submit thread), never **why**. To find the why, take a CPU profile (Nsight Systems, PIX, Superluminal) of
the same frames. Every idle tooltip, the panels and the MCP tool `gpu_idle` repeat this note.

## 1. GPU idle and outside-app activity

Code: `crates/model/src/activity.rs` (definitions, analysis), `crates/store/src/activity.rs` (reads actions,
submits and the engine series), `src-tauri/src/idle_atomics.rs` (command + cache), `src/timeline/activity.ts`
(scene, hit testing, tooltips, totals), `src/timeline/overlay.ts` (drawing), `src/panels/IdleAtomics.tsx`.

### Definitions

- **Idle between submits**: time where none of the app's submit ranges runs (union over all queues). For a trace
  without submits: between actions.
- **Idle inside submits**: submit time not covered by any action (barriers, front-end work between draws).
  Pieces shorter than 100 ns are timestamp rounding between back-to-back actions and are dropped.
- **Outlier**: a gap longer than **3 × the median inter-submit gap** of the trace (needs ≥ 3 gaps).
- **Outside-app activity**: PM samples (≈ 6.1 µs) at most 5% covered by the app's actions in which a GPU-wide
  engine counter is ≥ 1% of its peak. Engines read: 3D Engine Activity (the 3D front end), Sync / Async Compute in
  Flight, Sync Copy Engine Active, Async Copy Engine 0 Active, 2D Engine Activity, resolved **by name** in the
  catalog. Consecutive such samples are one **burst**.
- **Burst place**: *in submit* (inside a submit, between the app's actions), *boundary* (within 100 µs of a
  submit start or end: the app's own front-end / copy / semaphore work around its submits), *elsewhere*.
- **Periodic**: ≥ 4 elsewhere bursts, ≥ 60% of their intervals within 10% of one period between 2 and 50 ms (a
  compositor, an overlay or another process at the display refresh).
- **Preemption evidence**: samples ≥ 95% covered by the app's draws / dispatches with every engine below 1%:
  nothing in flight while the app's work should be running. Consecutive ones form a span.

### Numbers (rt_bw16000_s300, trace 4: 100 frames, 3,400 actions, 300 submits, 43,016 PM samples)

| | |
|---|---|
| Idle between submits | **76.95 ms** of 262 ms, **299 gaps**; median 227.9 µs, p90 366.3 µs, max **2.209 ms** |
| Outlier threshold (3 × median) | 683.6 µs → **5 outliers**: 2,208.6 µs (9.7×, 34.984–37.193 ms, between submits 41 and 42), 979.4, 757.2, 752.0, 733.8 µs |
| Idle inside submits | 6.91 ms in 2,409 pieces, max 20.9 µs (median 1.3 µs) |
| Outside-app bursts | **914**: 806 at a submit boundary, 104 inside submits between actions, **4 elsewhere**, 0 periodic |
| Engines in the bursts | 3D front end + sync copy engine 720, 3D front end alone 187, 3D + sync compute + sync copy 7 |
| Burst durations | 6 µs 276, 12 µs 222, 18 µs 269, 24–61 µs 147 (bursts merge the engines, so a 3D blip next to a copy-engine blip is one burst) |
| Elsewhere | 4 bursts (6–18 µs) in the middle of the outlier gaps at 194.7 and 244.2 ms, 170–195 µs from a submit edge: copy + 3D front end, not periodic |
| Preemption | **0** of 25,979 samples inside draws / dispatches idle: no evidence |
| `get_gpu_activity` | 17–27 ms (first call), 156 KB JSON; repeat calls hit the cache (signature query ≈ 6 ms) |

The user's own check counted 1,039 bursts ≤ 18 µs on the 3D front end alone; the analysis merges the six engine
counters into one burst per contiguous run (copy-engine blips ≈ 48 µs before a submit extend the 3D blip next to
them), hence 914 bursts with some up to 61 µs. Everything lands at submit boundaries except the four bursts inside
two outlier gaps; no other GPU context was captured (the trace has only the application's context).

OIT (trace 3, 3 frames, after its metric load): 5 gaps between submits (0.17 ms, max 49 µs, median 33.5 µs) and
16 inside submits (0.76 ms); 2 outliers, both inside frame 2's submit (270 and 238 µs, 8.1× and 7.1×: the rule
applies to every gap, against the inter-submit median); 9 bursts; `get_gpu_activity` 6–12 ms.

rt_bw4000_d1020 (trace 5, 500 frames): 1,499 gaps between submits, 346.3 ms, max 2.18 ms, 9 outliers; its
engine series are not stored (no outside-app row content). `get_gpu_activity` 17–22 ms, 561 KB.

### Where it shows

- **Timeline**: the queues' action rows hatch every idle gap ≥ 1 px wide; outliers are tinted orange and outlined
  at every zoom (≥ 3 px), labelled "idle 2.21 ms · 9.7×". Hover a gap: duration, × median, the submits / actions
  around it, the outside-app activity inside it, the CPU-side note. Under the queues, the row **GPU outside app**
  draws the bursts (muted = in submit / boundary, orange = elsewhere, red = periodic) and preemption spans
  (magenta, lower lane); its tooltip has the burst's place, edge distance, engines, peak and the trace totals.
- **Selected range statistics** panel: a "GPU idle" line (between submits, inside submits, longest gap with a
  link that zooms the timeline to it, outliers, outside-app bursts) over the frame range (whole trace without one).
- **Breakdown tab, Selection block**: a "GPU idle" section with the same totals as bars.
- **MCP** `gpu_idle` (`trace`, `t0_ns`/`t1_ns` or `frame_start`/`frame_end`, `limit`): totals, longest gap,
  outliers with frame and the submits around them, burst classes / engines / period, elsewhere list, preemption.

### Cost

The analysis is a whole-trace scan (actions, submits, six engine series): the app computes it once per trace and
caches the columns in memory, keyed by `Store::gpu_activity_signature` (action count / last end + each engine
series' load state), so it recomputes while the metric load progresses and never after. Range totals are computed
in the UI from the columns (binary search, < 1 ms). The MCP process opens the store read-only and computes per
call (≈ 20 ms). Nothing is written to the store.

## 2. Atomics

Code: `crates/model/src/atomics.rs` (view groups, inputs by name, analysis, verdict), `crates/store/src/atomics.rs`
(series over a scope, passes using atomics), `src/panels/IdleAtomics.tsx` (Breakdown section).

### Counters (Top-Level Triage, Blackwell catalog indices for reference; resolved by name)

| Index | Metric | Meaning |
|---|---|---|
| 210 / 215 | L1TEX Global / Surface Atomic Bytes | atomics and reductions sent L1TEX → L2 (`l1tex__m_l1tex2xbar_write_sectors_mem_{global,surface}_op_atom_or_red`) |
| 30 / 25 | VidL2 / SysL2 Atomic Stage Active | % of L2 cycles the atomic unit's input is busy |
| 233 / 236 | VidL2 / SysL2 Sector Hit-Rate from L1TEX Atomics | hits of the atomics' L2 sector lookups |
| 255 | SM Shared Atomic Bandwidth | bytes ATOMS / ATOM requested |
| 260 / 257 | SM Shared Atomic Imputed Bandwidth / … Overhead | shared data-stage wavefronts (128 B) for atomics, and the part beyond the requested bytes |
| 264 / 268 | SM Shared Bank Conflict Atomic Imputed Bandwidth / Conflict Ratio for Atomics | bank-conflict wavefronts, conflicts per request |
| — | Stalled on LG Throttle, MIO Throttle, Long Scoreboard, Membar | related warp stalls (all causes in the scope) |

No other catalog metric names atomics (checked: every metric whose name contains "atomic" is one of the 11).

### Atomics view

View "Atomics" (after Caches): Global / surface atomics (GB/s), L2 atomic unit ("% of L2 cycles busy"),
shared-memory atomics (requested, data stage, overhead), shared bank conflicts (conflicts / request, GB/s), L2 hit
rate ("% of atomic L2 lookups that hit"), related stalls (cycles). Each metric stays in its home group of the
other views too. MCP `metric_catalog view=atomics` lists the same metrics.

### Analysis (Breakdown "Atomics" section, MCP `atomics_analysis`)

- **Traffic**: bytes of global, surface and shared atomics over the scope, share, GB/s, share of the samples with
  traffic. When the global and surface counters read the same bytes (within 5%), the global counter includes the
  surface atomics on this GPU (OIT spinlock: 410.8 MB both; rt_scene has global traffic without surface): the total
  counts them once and a note says so.
- **L2 atomic unit**: busy share of the L2 cycles (time-weighted), its level while active (samples ≥ 5%) and the
  p90; verdict `saturated` (≥ 85% while active), `bursts` (p90 ≥ 85%), `busy` (≥ 40%), `light`, `idle`.
- **L2 hit rate for atomics**.
- **Shared**: requested vs data-stage bytes, overhead share, bank-conflict share, conflicts per request (≥ 0.25
  costs throughput, ≥ 1 heavy), data-stage busy share.
- **Stalls**: LG / MIO throttle, Long Scoreboard, Membar in SM cycles (warps × clock × SMs, as the memory analysis).
- **Verdict**: `none`, `light` ("Atomics light: global 2.6 MB; L2 atomic unit busy 0.3% of the L2 cycles"),
  `l2_saturated`, `l2_bursts`, `shared_conflicts`, `moderate`.
- **Zero rule**: a value that would show as 0 (bytes / cycles < 0.5, % < 0.05) is not listed; a scope without
  atomic traffic hides the whole section.
- Without a scope, MCP `atomics_analysis` lists the passes using atomics: bytes per frame ≥ 1 kB in some frame
  (PM samples straddling a pass edge leak up to a few hundred bytes into neighbours).

### Which passes use atomics

- **rt_bw16000_s300** (trace 4): light atomics only. Global: `#3 vkCmdBuildAccelerationStructuresKHR` (6.1 kB
  per frame), `#5 reset`, `#6 enumerate` (29 kB per frame; analysis: 2.6 MB over 100 frames, VidL2 atomic unit 0.3%
  busy, L2 hit 80%, verdict light), `#7 prepare`. Shared: `#19 compute_coc_tiles` (62 kB requested per frame; 6.2 MB
  over the trace, 820 MB of data-stage wavefronts = 99% overhead, 0.026 conflicts per request; verdict light),
  `#18 compute_coc_texture`, `#20 pyramid_downsample`.
- **vk_order_independent_transparency** (trace 3, "oitSpinlock"): `LockColor/vkCmdDrawIndexed` = 137 MB of
  surface (image) atomics per frame, 324 GB/s; VidL2 atomic unit 11.6% busy, 12.6% while active (p90 18%), L2 hit
  94.5%; MIO / LG throttle 25 M / 14 M cycles, Long Scoreboard 5.5 G cycles; verdict moderate. Its neighbours
  (`LockClear`, `LockComposite`) show 0.1–0.4 MB of edge leakage.

### Cost (real store)

| Request | Measured | Budget |
|---|---|---|
| `get_atomics_analysis`, a pass over 3 frames or a 4 ms range | 6–13 ms | < 30 ms |
| `get_atomics_analysis`, a pass over all frames / whole trace (43k samples × 19 series) | 37–45 ms | < 100 ms |
| `atomic_passes` (MCP list, 100 frames) | 19–27 ms | < 50 ms |
