# mem-calibration (`memcal`)

Measures, once per GPU, the **unloaded latency** of every memory level and the **achievable bandwidth**
of every memory unit, through the same Nsight GPU Trace counters the profiler shows on real passes,
captured with the same GPU Trace settings as real captures. The profiler uses the result to say, for a
pass or a time range, how much latency each read paid compared to the expected latency on this GPU, and
whether each unit (L1TEX, shared memory, L2, VRAM, texture path) reaches its full bandwidth while it is
being accessed.

Standalone crate (own `[workspace]`), not part of the app's Cargo workspace.

## Requirements

- NVIDIA GPU with Vulkan 1.3, `VK_KHR_shader_clock`, `VK_NV_shader_sm_builtins` (picked by vendor ID,
  so an iGPU is ignored).
- Vulkan SDK (`glslc`, found through `VULKAN_SDK`), used by `build.rs` to compile `shaders/*.comp`.
- Nsight Graphics >= 2026.4 (`ngfx-mcp.exe`; newest install is picked, `NGFX_MCP_EXE` overrides) and
  driver >= 620.
- Rust toolchain (`export PATH="$HOME/.cargo/bin:$PATH"`).

## One command

```sh
cargo run --release -- calibrate --reference <a real capture .ngfx-gputrace>
```

Options: `--captures 3` (captures per group), `--rounds 3` (repetitions of every case per capture),
`--groups lat_global,lat_misc,lat_tex_a,lat_tex_b,bw,bw_l1,bw_l2,bw_vram`, `--runs-dir runs`, `--out-dir results`,
`--target-ms 1.0` (duration of every measured dispatch), `--cuda-context` / `--no-cuda-context`
(default: hold a CUDA context when the reference app used CUDA, see Clocks), `--max-retries 2`.
It takes about 10 minutes for the default 24 captures.

Bandwidth-only rerun (keeps the latency captures of an earlier session, compares with its result):

```sh
cargo run --release -- calibrate --reference <capture> --groups bw,bw_l1,bw_l2,bw_vram \
    --include-session <earlier runs/<session>> --include-groups lat_global,lat_misc,lat_tex_a,lat_tex_b \
    --previous results/<gpu>_<earlier date>.json
```

Other subcommands:

- `memcal run --group <g> [--rounds R] [--out f.json] [--cuda-context]`: the workload alone, no Nsight
  (prints nothing to the trace; useful to check the in-shader numbers).
- `memcal analyze [--runs-dir d] [--out-dir results] [--include-session d2 --include-groups g1,g2] [--previous old.json]`:
  re-runs the analysis of the latest session (plus the listed groups of another session).
- `MEMCAL_EXEC_PROPS=<dir> memcal run ...`: writes every pipeline's executable statistics (registers, binary size)
  to `<dir>` (debug; the NVIDIA driver exposes no SASS through VK_KHR_pipeline_executable_properties, and its
  pipeline-cache blob is compressed).
- `memcal reference --trace <file>`: GPC / VRAM clocks of a real capture.

Output: `results/<gpu>_<date>.json` (full data) and `results/<gpu>_<date>.md` (summary tables);
`runs/<session>/` keeps every trace, the workload's own JSON per capture (`*.run.json`), the extracted
Nsight data (`*.extract.json`) and `session.json` (settings, reference, rejected runs). `<date>` is UTC.

## Procedure

For each capture round and each group:

1. **Preflight**: `nvidia-smi` process table and compute-apps list are recorded; GPU utilization is
   sampled 5x over 1 s and the run waits/retries if the GPU is busy. Desktop clients that always hold a
   GPU context (DWM/compositor, explorer, idle GUI apps) are recorded, not killed. While another profiler
   process runs (`hodr-profiler.exe`, any `ngfx*` other than our own ngfx-mcp), the run waits (polls every 30 s, never kills it); the preflight records the list
   (`foreign_profiler_processes`).
2. **Capture**: `gpu_trace.launch_session` (collect) runs `memcal run --group <g>` with the real-capture
   settings: Blackwell GB20x, `real_time_shader_profiler: true`, `pm_bandwidth_limit: 16000`,
   `allocated_hes_buffer_memory_kb: 10000`, metric set default (Top-Level Triage), trigger
   `submit 64`, `limit_submits = rounds + 1`, `duration_ms 269` (the 4 GiB PM buffer). The workload builds its data and
   calibrates its iteration counts first (not captured), pads to exactly 64 submits, then submits one
   command buffer per round (+ one END submit). Captures are 50-160 ms of GPU time, far below the
   ~0.27 s the 4 GiB PM buffer holds at 16000 MB/s. When the driver refuses the 4 GiB buffer (the launch
   fails with "Periodic sampler: GPU BeginSession failed", docs/CONTRACT.md "Refused PM buffer"), the run is
   retried with 2160 then 1088 MB without counting as an attempt, and the session keeps the accepted size
   (`settings.pm_buffer_mb` in `session.json`). 2160 MB holds about 0.17 s; at 1088 MB the longest captures
   drop samples and are rejected by the capture checks.
3. **Extraction** (`*.extract.json`): settings tables, notifications, devices, context ranges (foreign
   processes), PM sample coverage, and for every measured dispatch (matched through its debug label
   `M|<case>|r<round>` to exactly one action) the value of ~50 metrics (all sub-metrics) via
   `get_metric_data query=value` on the action range.
4. **Capture checks** (reject + retry): "sampling data was dropped" notification, GPU Clocks not
   "Locked to Base", metric set not Top-Level Triage, not every dispatch matched to one action,
   workload incomplete.
5. **Measurement checks** (reject the measurement): in-shader chain check failed (final node or
   iteration count), action overlaps a foreign GPU context (+/- one PM sample), action outside PM
   coverage, clock rules below.
6. **Analysis**: per case median / p10 / p90 / spread over all accepted repetitions (cases with
   p10-p90 spread > 3 % are flagged), level per case from the counters, plateaus per sweep, headline
   table.

## Cases

Latency (one thread, dependent pointer chase, random single cycle (Sattolo), 1 ms per dispatch):

| group | cases |
|---|---|
| `lat_global` | SSBO loads (`readonly` buffer, LDG; HLSL `StructuredBuffer`), footprint 4 KB ... 256 MB, L2 pre-warmed |
| `lat_misc` | cold VRAM sweep 1 MB ... 3 GB (L2 flushed by a 256 MB stream, every load a first touch); non-readonly SSBO (`RWStructuredBuffer` reads) at 32 KB / 16 MB; shared memory 4 / 16 / 48 KB; constant buffer with dynamic index (LDC) 1 ... 64 KB |
| `lat_tex_a` | `texelFetch` (TLD, `Texture2D.Load`) and bilinear `textureLod` (TEX + filter, `SampleLevel` with a linear sampler), footprint 4 KB ... 256 MB |
| `lat_tex_b` | point-sampled `textureLod` (nearest sampler) sweep; cold texture VRAM at 64 / 256 MB for all three |
| `bw` | streaming 128-bit coalesced loads, L1-resident (32 KB), L2-resident (32 MB), VRAM (2 GB, read once) (the 2026-11-19 kernel, kept as a control); bad pattern: 32-bit loads one per 128 B line (32 sectors per request) on L2 and VRAM; shared memory 128-bit conflict-free and 32-bit with 1 / 2 / 8 / 32-way bank conflicts; texture `texelFetch` RGBA32F L1 / L2 / VRAM; bilinear RGBA8 L1 / L2 |
| `pipes` | math-pipe throughput (`shaders/pipe.comp`, see "Math-pipe peaks"): FFMA, IMAD, IADD3, LOP3, FMNMX, MUFU.RSQ, MUFU.EX2, uniform-datapath adds, 64-bit integer add, FP64 min/max, FFMA + IADD3 mix; each at unroll 16 and 32, full occupancy |
| `bw_l1`, `bw_l2`, `bw_vram` | global-load variants (`shaders/bw_ld.comp`): 32 / 64 / 128-bit loads x 4 / 8 / 16 independent loads per thread per iteration; `readonly`, `readonly restrict`, no qualifier (RWStructuredBuffer), `coherent readonly`, SPIR-V `Nontemporal`; full occupancy (one wave of the workgroups the registers allow) and 8 / 16 / 24 warps per SM; L1 footprints 16 / 32 / 64 KB (all workgroups re-read one region), L2 8 / 32 / 64 MB (chunked grid-stride) and classic grid-stride with runtime per-load offsets; VRAM 2 GB read once |

Design details that make each case measure exactly its level:

- Nodes sit on distinct 128 B lines (64 B for constants), visited in random order, so neither spatial
  locality nor prefetching helps. 32 global chains share one buffer (chain k uses word k of each line).
- Texture nodes: one per 8x8-texel block (512 B) in a per-case region, with the 2x2 quad at a hashed
  position inside the block. (A fixed in-block offset aliased the L1 sets and showed a 4x too small
  texture cache.) All 4 texels of a quad hold the same value, so a bilinear sample at the quad centre
  is exact and the chase stays on the chain while going through the filter stage.
- Warm-up: L2 is filled by a many-warp streaming pre-dispatch; for footprints <= 256 KB the measuring
  workgroup (1024 threads) first touches the working set in parallel, so its SM's L1 holds it, then one
  thread chases. Each round starts `(round + 3) * K` nodes down the cycle, so large chains never revisit
  nodes touched by the K calibration or an earlier round.
- Every measured dispatch is surrounded by ~40 us single-thread spin dispatches that touch no memory,
  so PM samples straddling the boundary see no neighbour traffic. The pre-dispatches (warm, flush) have
  their own labels (`W|`, `F|`).
- Each chain's final node is checked against the CPU walk (proves the GPU really followed the chain).
- In-shader cross-check: `clockARB()` around the chase gives cycles per load = load latency + the
  dependent address arithmetic of each step. It differs from the Nsight counter by a constant (about
  25 cycles for SSBO loads, 7 for shared memory), consistent across all levels.

## Clocks

GPU Trace locks the GPC clock to base. Under light load every action runs at the lock (2017.5 MHz on
the RTX 5090). Under heavy full-GPU load it dips below the lock (power): bandwidth cases record that as
`gpc_dip_pct`, and the reference rt_scene capture shows the same (per-action p10 1852 MHz).

The VRAM clock depends on the power state, and **a CUDA context lowers it**: VRAM Frequency 13988 MHz
for a pure Vulkan process and 13788 MHz when the process holds a CUDA context (CUDA P2 state).
rt_scene uses Vulkan + CUDA, so `calibrate` holds a CUDA context in the workload when the reference's
"APIs" entry contains CUDA.

Acceptance: latency cases within 1 % of the reference lock (p90 of the reference's per-action GPC
Frequency) and within 0.5 % of their capture's median; VRAM within 0.5 % of the reference. The result
stores the clocks and the rule; the app must not apply a calibration whose GPC lock or VRAM Frequency
differ from the trace's beyond those tolerances. Latencies are reported in SM (GPC) cycles, as the
counters are, and in ns at the per-action GPC frequency.

## Things that do not behave as one would assume

- **Vulkan timestamps** (driver 621.24): a `BOTTOM_OF_PIPE` timestamp right after a dispatch does not
  wait for it (1 us reported for a 1.3 ms kernel). `vk::Timestamps::write` therefore puts an
  `ALL_COMMANDS` barrier in front of each timestamp. Nsight action durations are used for bandwidth.
- **Realtime L2 counters undercount sparse traffic**: for the cold chase, L1 misses are exactly
  32 B/load and DRAM reads 31.6 B/load above baseline (every load misses L2), yet
  "VidL2 Total from L1TEX" shows ~17.5 B/load and "VidL2 Sector Hit-Rate from L1TEX Reads" ~35-40 %.
  Levels are therefore classified from L1 hit rate and DRAM bytes per load; the L2 counters are kept as
  evidence.
- **Texture L1 behaves smaller than global L1**: global-load chases hit L1 up to 112 KB, texture
  chases degrade from ~32 KB on. A texture node (2x2 RG32 quad) reads 2 sectors (64 B) from DRAM.
- **Address translation (TLB) is a small, separate step**: the cold VRAM chase is flat from 1 MB to
  256 MB span, then a second plateau from 512 MB (+8 cycles, +1.1 %; +9.6 cycles at 3 GB).
- **No Nsight latency counter covers constant-buffer loads (LDC)**: constants are reported with the
  shader clock only.
- **The 2026-11-19 global-load kernel spilled registers** (`bw_global.comp`, 128-bit modes): the driver
  allocated 40 registers (48 warps/SM) and spilled to shared memory and local memory. In the L1 case that is
  ~30 B of shared-memory traffic (+ local loads/stores) per 100 B loaded: the L1TEX LSU data stage ran at
  96 % with only 77 % of it local/global wavefronts, so loads got 80 B/clk/SM. In the L2 / VRAM cases the
  local-store misses wrote to L2: VidL2 Sectors = 1.22 B per loaded byte and "VidL2 Throughput" 104.6 %, so
  the reads got 4756 GB/s. The analysis now marks global-load cases with shared or local traffic `excluded`
  (kept in the result for comparison, not used as references). No SASS is available (the driver exposes no
  internal representation; its pipeline-cache blob is compressed), the counters show it.

## Bandwidth under the capture (2026-11-20 rerun)

The clock lock (GPC 2017.5 MHz, L2 1815 MHz, VRAM 13788 MHz) makes full speed lower than the datasheet; the
calibration reports full speed under capture conditions. `shaders/bw_ld.comp`: each workgroup reads chunks of
U rows x 256 elements, each warp-level load fully coalesced, the U loads at compile-time offsets from one
base (one IMAD per iteration, no masks or bounds checks per load).

| unit | reference (best sustained) | B/clk/SM | GB/s | previous (spilling kernel) | published |
|---|---|---|---|---|---|
| L1, global loads | `bw_ld_l1_64K_w4_u8_ro` (128-bit, 8 loads/iteration, 40 warps/SM) | 126.2 | 43255 | 80.0 | 117.6 global loads, 126 mixed (Chips and Cheese, GB202) |
| L2, global loads | `bw_ld_l2_32M_w2_u8_co` (64-bit, `coherent`) | 15.9 | 5443 | 4756 GB/s | texture path 5357 GB/s at the same clocks |
| VRAM, global loads | `bw_ld_vram_2G_w4_u8_co` | 4.0 | 1362 | 1360 GB/s | ~1670 GB/s at boost without Nsight |

What the variants show (3 captures x 3 rounds each, every case p10-p90 within 2.2 %):

- **L1**: 64- and 128-bit loads reach 125-126 B/clk/SM (L1TEX Local+Global data stage 98 %) from 16
  warps/SM up; 8 warps/SM give 111. 32-bit loads stop at 64 B/clk/SM (one 128 B wavefront per warp
  instruction, LSU data stage 50 %, "LG Throttle" stalls: the LSU takes one global-load instruction per
  2 cycles per SM). Footprint 16-64 KB, `readonly` / `restrict` / no qualifier / `Nontemporal` make no
  difference; `coherent` bypasses L1 (it reads from L2). Variants whose compiled code spills (U=4 with
  128-bit loads, 64-bit U=8 at 40 registers) lose what the spill traffic takes from the data stage (113-119).
- **L2**: every spill-free coalesced variant gives 5412-5443 GB/s (15.8-15.9 B/clk/SM, VidL2 Throughput
  97.5 %, 1.00 L2 sector byte per loaded byte), from 16 warps/SM up, any width, unroll or qualifier;
  8 MB region 5336, classic grid-stride 5230-5290 (some L1 re-hits). The L2 is the limit, the old 12 % gap
  to the texture path was the spill writes. The global path is now 1.6 % above the texture path.
- **VRAM**: every variant 1348-1362 GB/s (VRAM Total Bandwidth 76.3-77.1 %, DRAM bytes = loaded bytes):
  the capture-clock ceiling, independent of the kernel.
- Under full load the GPC clock dips at most 2.1 % below the lock for single actions (median dip per case
  <= 1.3 %); recorded per case as `gpc_dip_pct`.
- Nsight's "VidL2 Throughput" % of peak only exceeded 100 % (104.6 %) with the spill writes; reads alone
  saturate at 97.5 % (98.4 % for the one-sector-per-request strided case, request-bound).

## Files

- `src/main.rs`: CLI. `src/workload.rs`: cases, chains, calibration of iteration counts, measured
  rounds. `src/vk.rs`: Vulkan helpers. `src/cuda.rs`: optional CUDA context. `src/mcp.rs`: ngfx-mcp
  stdio client. `src/driver.rs`: preflight, captures, extraction. `src/analyze.rs`: statistics,
  rejections, plateaus, result files.
- `shaders/*.comp`: GLSL compute kernels (compiled by `build.rs`).
- `results/`: calibration results.
