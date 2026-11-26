# Memory analysis (roadmap item 5)

Per pass (its instances in a frame range) and per selected time range, from the stored all-metrics series
(docs/ALL_METRICS.md) and the GPU's memory calibration (`tools/mem-calibration/`):

- **Units**: per memory unit, the bytes moved, the share of time it is active, and its throughput **while active**
  against the calibrated achievable peak. The verdict answers "when accessed, does it reach full speed?". A unit
  that is idle most of the time is fine; it only has to run at full speed while it works.
- **Access patterns**: what the Top-Level Triage counters can show, and what they cannot.
- **Latency**: latency per read measured by Nsight vs the latency expected from the calibration, with the extra
  latency attributed to its likely causes.

Where it shows:

- The Breakdown tab: a "Memory" block under the selected pass, and one in the frame range's Selection block.
- The Memory view: two calibrated groups at the top.
- The MCP: tool `memory_analysis`.

Code:

| What | Where |
|---|---|
| Definitions, calibration parsing / registry / matching, analysis, Memory view lanes | `crates/model/src/memory.rs` |
| Reading the series over a scope, clocks, Memory view groups | `crates/store/src/memory.rs` |
| Computed lanes inside `metric_lanes` / range and pass stats | `crates/store/src/allmetrics.rs` (`LaneInputs::virt`) |
| Command `get_memory_analysis`, calibration dirs at startup | `src-tauri/src/commands.rs`, `src-tauri/src/lib.rs` |
| UI | `src/panels/MemoryAnalysis.tsx`, `src/state/breakdownActions.ts` (`memPass`, `memRange`) |
| MCP | `crates/profile-mcp/src/allmetrics.rs` (`memory_analysis`) |
| Real-store check with timings | `cargo run -p store --release --example memory_analysis -- <db> <trace> pass <key> [f0 f1] \| range <t0> <t1> \| lanes <t0> <t1>` |

## Calibration

- **Files.** The calibration is the result JSON of `tools/mem-calibration` (`results/<gpu>_<date>.json`).
- **Built in.** `crates/model/build.rs` embeds every file in `tools/mem-calibration/results/` at build time.
- **More GPUs without a rebuild.** At startup the app also registers every `*.json` in:
  - `<app data>/calibration/`;
  - `$HODR_PROFILER_CALIBRATION_DIR` (the old `GPU_PROFILER_CALIBRATION_DIR` is still read as a deprecated
    fallback).

  A later calibration run on another GPU only has to drop its result file there.
  `model::register_calibration_dir` replaces an entry with the same GPU and date.
- **Several results for one GPU.** `model::match_calibration` takes the newest (`created`) whose clocks match.
  The RTX 5090 has two: 2026-11-19 (full calibration) and 2026-11-20 (bandwidth rerun, same latency captures);
  the 2026-11-20 one applies.
- **Bandwidth cases.** A full-speed rate is the highest a counter reached over the result's bandwidth cases of
  that unit and level. Cases the calibration marks `excluded` (a global-load kernel that spilled registers) stay
  in the file for comparison and are skipped. `calibration.bandwidth_reference` names the best case per unit.
- **Matching** (`model::match_calibration`):
  - **GPU name.** It must match after normalisation (case, "NVIDIA", "GeForce" and spaces ignored).
  - **Clocks.** The trace's clocks must be within the calibration's tolerances: GPC 1%, VRAM 0.5%.
    - Trace GPC clock = p90 of the stored GPC Frequency samples. Heavy passes dip below the lock; the p90 is the
      lock.
    - Trace VRAM clock = median VRAM Frequency.
    - Latencies in cycles and peaks in bytes per clock only transfer at the same clocks.
    - A clock whose series is not stored yet is not compared: the GPU name decides. Until those series load,
      the analysis has no data anyway.
- **No match.** The analysis says so instead of guessing:
  - `calibration: null`, with `calibrationNote`, e.g. "No memory calibration for NVIDIA GeForce RTX 4090
    (calibrated: NVIDIA GeForce RTX 5090). Run tools/mem-calibration on this GPU and add its result file", or
    "… ran at other clocks …".
  - Units then fall back to Nsight's % of peak (marked uncalibrated).
  - There is no expected latency (verdict `uncalibrated`).
  - The Memory view's calibrated groups are not added.
- **RTX 5090 values** (2026-11-20, GPC 2017.5 / L2 1815 / VRAM 13788 MHz; latency from the 2026-11-19 captures,
  bandwidth rerun with `shaders/bw_ld.comp`, tools/mem-calibration/README.md "Bandwidth under the capture"):

  | | |
  |---|---|
  | Latency, global | L1 27.1 / L2 343.3 / VRAM 755.3 cycles (+TLB miss 763.6) |
  | Latency, texture fetch | 88 / 398 / 819 cycles |
  | Latency, texture bilinear | 112 / 421 / 843 cycles |
  | Latency, shared | 21 cycles |
  | Full speed, L1 global loads | 126 B/clk/SM, 43.3 TB/s (L1TEX Local+Global data stage at 98.6% of Nsight's peak; was 80 B/clk/SM at 96.0%) |
  | Full speed, shared | 127 B/clk/SM (99.7%) |
  | Full speed, texture | data stage 99.6%, filter stage 99.2% |
  | Full speed, L2 | 5443 GB/s requested (VidL2 Throughput 98.4% highest, 97.5% on the read streams; was 4756 GB/s at 104.5%) |
  | Full speed, VRAM | 1362 GB/s (VRAM Total Bandwidth 77.1%; was 1360 GB/s at 76.9%) |

  The 2026-11-19 global-load kernel spilled registers (shared + local memory traffic): its L1 case lost a third of
  the data stage to the spills and its L2 / VRAM cases wrote spills to L2, which inflated VidL2 Throughput to
  104.5% while reads got 4756 GB/s. Its cases are excluded.

## Definitions

### Active

- A PM sample (≈ 6.1 µs on the rt_scene captures) is **active** for a unit when the unit's limiting counter is at
  least `ACTIVE_PCT` = 5% of Nsight's peak in that sample.
- **Share active** = active time / scope time, overlap-weighted. A pass scope counts only the parts of the samples
  inside its instances.
- A unit active less than 1% of the time is **idle**.
- 5% keeps background traffic (display, copies, the tail of the previous pass) from counting as activity, and is
  low enough that a texture-bound pass counts its whole dispatch (gather_far: L1TEX texture active 84.5% of its
  instances' time).

### % of achievable

- **Formula**: the limiting counter's % of Nsight's peak ÷ the % the same counter reached in the calibration's
  full-speed case. Example: VRAM Total Bandwidth at 38% ÷ 77.1% = 49% of achievable.
- **Clock-independent**: both percentages are per elapsed cycle of the unit's own clock.
- **Throughput while active** = the time-weighted mean of the per-sample ratio over the active samples. The p90 is
  shown as the whisker.

### Units and their limiters

| Unit | Limiting counter(s) | Calibrated |
|---|---|---|
| L1TEX · global / local | L1TEX Local+Global Data-Stage Throughput (LSU Data-Stage when absent, against the LSU calibration) | yes, 98.6% |
| L1TEX · texture / surface | Texture Data-Stage and Filter-Stage Throughput, the busier one per sample | yes, 99.6% / 99.2% |
| Groupshared | L1TEX Shared Memory Bandwidth | yes, 99.7% |
| L1TEX ↔ XBAR links | L1TEX-to-XBAR Cycles Active / XBAR-to-L1TEX Sectors | no (Nsight's peak) |
| L2 (VidL2) | VidL2 Throughput (the busiest L2 sub-unit) | yes, 98.4% |
| XBAR ↔ L2 links | VidL2-to-XBAR / XBAR-to-VidL2 Active | no (Nsight's peak) |
| VRAM | VRAM Total Bandwidth | yes, 77.1% |

Bytes come from the derived "Bytes" sub-metrics (`base × factor × cycles`, docs/ALL_METRICS.md). The links count
L1 misses.

### Verdicts

| Verdict | Rule |
|---|---|
| `full_speed` | mean while active ≥ 85% of achievable |
| `bursts` | mean < 85% but p90 ≥ 85% |
| `below` | 40–85% |
| `far_below` | < 40%: demand or latency limits the unit, not bandwidth |
| `idle` | active < 1% of the time |
| `no_data` | not stored |

### Expected latency per read

Per sample, weighted by the path's read bytes in that sample:

- **h1** (L1 hit share) = hit bytes / (hit + miss bytes).
  - Global path: global + local loads.
  - Texture path: texture + texture-load + surface reads.
- **f** (VRAM share of L1 misses) = VRAM read bytes / L1 miss bytes, capped at 1.
  - Nsight's L2 hit rate is not used. It undercounts sparse traffic: the calibration's cold pointer chase, which
    missed L2 on every load, read 35–40%. VRAM bytes are robust.
- **expected** = h1·L1 + (1 − h1)·((1 − f)·L2 + f·VRAM), using the calibration's levels.
- **Texture: filtering.** The levels mix `tex_fetch` and `tex_linear` by the filtered share φ.
  - φ = (filter/data stage ratio − 0.25) / (1.00 − 0.25), where 0.25 is point sampling and 1.00 is bilinear in
    the calibration.
- **Shared**: expected = 21 cycles.

### Measured latency

- Nsight's "SM Inst. Latency per Local/Global Read", "… per Texture/Surface Read" and "… per Shared Memory Read".
- Each is weighted by the path's read bytes per sample, like the expectation.

### Where the extra latency comes from

All causes are **estimates** (flagged `estimate: true`). Only measured − expected is a measurement.

1. **Texture filtering heavier than bilinear** comes first.
   - The calibration has no trilinear or anisotropic case. A filter/data ratio above bilinear means extra filter
     passes.
   - Cycles = clamp((ratio − 1.00) / 0.75) × (bilinear − point L1 latency).
2. **Queueing**. The rest is split over the units the reads pass through.
   - Weight = reach × ρ / (1 − ρ), where ρ = the unit's % of achievable while these reads ran, capped at 0.95.
   - Reach:
     - L1TEX: 1 (every read passes it);
     - L2 and the links: 1 − h1;
     - VRAM: f.
   - For groupshared, the weights are the bank conflicts per request and L1TEX queueing.
   - `split_excess`:
     - When the weights sum to ≥ 1, the excess is split in proportion.
     - Otherwise only that share is attributed and the rest stays **unexplained**: no unit is busy enough to
       explain it.
3. **Request-queue stalls** (LG / Tex / MIO Throttle) are reported apart, as warp-cycles and their share of the
   memory wait.
   - These warps wait **before** issuing, so the wait is not inside the latency per read and is not split.
   - Warp-cycles use the stall-cycle model: Σ warps × overlap × GPC clock × SMs.

## Access patterns

| Indicator | Source | Status rule |
|---|---|---|
| Global / local coalescing | — | **not measurable**: Blackwell GPU Trace records only Top-Level Triage, which has no L1TEX request counters (`l1tex__t_requests`), so sectors per request cannot be computed. Reported as such, never estimated. |
| Shared bank conflicts | bank-conflict ratios per read / write / atomic request (byte-weighted), conflict replay bytes | warn > 0.25 conflicts per request (reads or writes), poor > 1 |
| Register spills | local load / store bytes and their L1 misses | ok at 0 bytes; any local traffic warns; poor when > 10% of the L1TEX global/local bytes or > 25% of it misses L1 |
| Global L1 hit share | hit / miss bytes | ok ≥ 80%, info ≥ 50%, warn below |
| L2 hit rate | Nsight's rate next to the VRAM-bytes estimate | info (Nsight's rate undercounts sparse traffic) |
| Texture L1 hit share | hit / miss bytes | ok ≥ 80%, info ≥ 50%, warn below |
| Texture sectors per quad | L1 sectors / quads (the closest to sectors per request this metric set offers) | info |
| Texture texel sizes | quads by format width | info when > 50% of quads are 64-bit or wider, else ok |
| Texture mip levels | quads by mip level and texture kind | info |
| Texture filtering | filter / data stage ratio vs the calibration | info |
| TSL1 | descriptor cache hit rate and miss stall cycles | ok ≥ 95%, warn ≥ 80%, poor below |

## Memory view

The Memory view starts with two calibrated groups when a calibration matches:

- **"Achievable bandwidth used (calibrated)"**:
  - lanes L1TEX global / local, L1TEX texture / surface, Groupshared, L2 and VRAM;
  - each in % of achievable per sample.
- **"Latency per read vs expected (calibrated)"**:
  - the measured global and texture latency lanes;
  - next to each, the computed expected latency (cycles).

Notes on the computed lanes:

- They use virtual metric indices `0xF000 + i` (`model::MEM_LANES`).
- `get_metric_lanes`, range stats and pass stats compute them per sample from their input series.
- Their stored coverage is the intersection of the inputs' coverage.
- `request_metric_window` / `set_metric_focus` expand them into the series they read
  (`Store::expand_metric_indices`), so on-demand loading works as for any lane.
- Pinned computed lanes are found again by name in the views (`resolvePinned`).

## Real numbers (trace 4 `rt_bw16000_s300`, RTX 5090, 100 frames)

With the 2026-11-20 calibration (numbers from the 2026-11-19 one in brackets where they changed).

### Pass 26 `gather_far` (texture-bound compute dispatch, ≈ 1 ms per frame)

All 100 instances: 100.16 ms, 16,544 samples, 100% stored.

**Verdict line:** "No unit reaches full speed when accessed (busiest: L1TEX · texture / surface at 49% of
achievable while active) · global 70 vs 55 cycles expected (×1.28) · texture 144 vs 117 cycles expected (×1.23) ·
shared latency as expected (23 cycles)".

**Units:**

| Unit | Bytes | Active | % of achievable while active (p90) | Verdict |
|---|---|---|---|---|
| L1TEX texture / surface | 928.3 GB | 84.5% | 49.0% (53.5%) | below |
| L2 | 9.35 GB | 7.6% | 7.2% (9.1%) [6.7% (8.6%)] | far below |
| XBAR ↔ L2 | – | 7.4% | 6.9% | far below |
| L1TEX ↔ XBAR | 15.9 GB | 0.9% | – | idle |
| L1TEX global / local | 208 MB | 0% | – | idle |
| Groupshared | 7.44 GB | 0% | – | idle |
| VRAM | 63 MB | 0% | – | idle |

**Latency:**

| Path | Measured | Expected | Served | Excess attributed |
|---|---|---|---|---|
| Texture | 144.1 | 117.1 (bilinear) | 98.4% L1, 1.6% L2 | filtering heavier than bilinear ≈ 10.6 (filter/data ratio 1.33, mips 53% level 2+); L1TEX queueing ≈ 16.5 (L1TEX at ≈ 51% while these reads ran); unexplained 0 |
| Global | 69.8 | 54.6 | 91.3% L1, 8.7% L2 | L1TEX queueing ≈ 13.9; unexplained 1.1; LG Throttle 0 |
| Shared | 22.5 | 21 | – | bank conflicts 0.23 per request ≈ 0.3; MIO Throttle 75.4 G warp-cycles (37% of the MIO wait, before issue) |

Nsight's own pass view reads ≈ 144 cycles (texture) and ≈ 71 (global).

**Sanity check against the raw series**, with an independent SQL over `metric_values` and the pass's action spans:

- 16,544 samples, 100.16 ms.
- Texture latency weighted by texture bytes × overlap: 144.1. Global weighted by global bytes: 70.7. The analysis
  weights by global *read* bytes, hence 69.8.
- Texture bytes: 927.43 GB, the same as the analysis' texture split.

**Frames 0–3 only** (4 instances, 662 samples) give the same picture: texture 144.0 vs 117.0, global 69.7 vs
56.4, L1TEX texture 48.9% while active.

### Frame range 0–3 ([0, 10.016 ms), all work)

**Verdict line:** "No unit reaches full speed when accessed (busiest: L2 at 55% of achievable while active) ·
global 302 vs 88 (×3.44) · texture 186 vs 130 (×1.43) · shared 39 vs 21 (×1.87)".

- **L2**: active 30%, mean 54.7% while active, p90 93.1% [51.5%, 87.7%]. Verdict `bursts`: it reaches full speed
  in bursts.
- **VRAM**: 34.6% (p90 51%), active 18%.
- **L1TEX global / local**: 30.0% while active [30.8%].
- **Global latency**: +214 cycles, split as:
  - L2 queueing ≈ 75 [59];
  - L1TEX queueing ≈ 69 [77];
  - links ≈ 67 [75];
  - VRAM ≈ 3.

  13% of global reads go past L1 and 4.6% reach VRAM.
- **Shared latency**: +18 cycles, split as:
  - bank conflicts ≈ 9.4;
  - L1TEX queueing ≈ 8.7.

The whole trace span (43,016 samples) gives the same picture.

### Performance (release, warm)

| Call | Median |
|---|---|
| `memory_analysis`, one pass instance (≈ 170 samples) | 15 ms |
| Frames 0–3 (1,645 samples) | 20 ms |
| `gather_far` over all 100 frames (reads the 260 ms span, 43k grid samples × ≈ 60 series) | 97 ms |
| Whole trace range | 100 ms |
| Memory view's 9 calibrated lanes, `metric_lanes` 3,200 buckets + range stats, whole trace | ≈ 22 ms each |

The UI shows the last result while a new one loads, and re-fetches at each tenth of the metric load and at its
end.

## Limits

- **Global coalescing is not measurable** on Blackwell GPU Trace (no request counters). Texture sectors per quad
  is the only per-request indicator.
- **PM samples are ≈ 6 µs.** Bursts shorter than a sample are averaged, so "while active" is a lower bound of the
  burst rate, and the p90 helps.
- **The link and XBAR ↔ L2 units have no calibrated full speed.** Their % is Nsight's peak.
- **The calibration covers point and bilinear filtering only.** Heavier filtering is estimated from the
  filter/data stage ratio.
- **Queueing attribution is a model**: ρ/(1 − ρ) per unit the reads cross, on the means while the reads ran. The
  split is an estimate, and so is the cause list. When no unit is busy, the excess stays unexplained instead of
  being forced onto a cause.
- **Calibration is per GPU and clock.** Traces at other clocks, or on other GPUs, get no expected latency until
  `tools/mem-calibration` runs there.
- **A pass that overlaps other work** on the GPU shares the samples with it. The pass scope keeps only the
  samples' overlap with its instances, but the counters cover everything that ran in them.

## Metric load: RAM floor (the small fix shipped with this item)

The start rule is unchanged: `model::choose_workers(4, available RAM)` keeps an 8 GiB headroom with 5 GiB per
worker.

The runtime rule is new. The running load polls the available physical RAM every 2 s (`ullAvailPhys` = free +
standby):

- **Retire**: it retires one worker when the available RAM falls under the **6 GiB floor**
  (`WORKER_RAM_FLOOR_BYTES`), keeping at least one.
- **Add back**: it adds a worker back when ≥ 13 GiB is available again (one worker + the 8 GiB headroom), at the
  earliest 60 s after the last retirement.
- **Spacing**: changes are at least 15 s apart (`model::adjust_workers`).
- **What retiring does**: a retired worker finishes its current page and exits. Its ngfx-mcp process and the
  ≈ 4.3–4.7 GB it holds are freed. Nothing is fetched twice.

Why 6 GiB:

- On trace 4's full load, available RAM dipped to 1.6 GB free (standby not counted) while 4 workers held 17.2 GB.
  Windows starts paging the workers' working sets well before 0, so the load and the desktop stall.
- 6 GiB leaves room for the app, DuckDB's cache and a browser, and is still under the start headroom (8 GiB). A
  load that started with 4 workers does not retire one just because the workers grew to their working size.

Checked:

- On this 64 GB machine (63.5 GiB visible), the start rule picks 4 workers from ≥ 28 GiB available (tests: 50 GiB
  → 4, 29 → 4, 27 → 3), so a load with nothing else open starts as before. The floor only acts below 6 GiB
  available, which 4 workers (≈ 17 GB) do not reach on their own, so the load keeps the measured 4-worker speed.
- Test `running_load_keeps_the_ram_floor` replays the recorded trace-4 sequence: one worker retires only during
  the ≈ 15 s dip and comes back afterwards.
- Test `low_ram_retires_workers_and_brings_them_back` drives the real load loop with a fake probe. Pages are never
  fetched twice.
