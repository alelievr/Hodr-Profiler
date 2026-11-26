// Recorded live run (why_slow on the OIT trace, LockColor / InterlockColor, Claude Code 2.1.319, 2026-11-19): the
// agent-event stream and the stored insights, replayed by the mock backend (mockAgent.ts). runId / sessionId / seq
// are filled at replay time. Generated from the app's agent run log; do not edit by hand.

import type { AgentEvent, Insight } from "./types.ts";

export const RECORDED_EVENTS: Omit<AgentEvent, "runId" | "seq">[] = [
 {
  "kind": "init",
  "text": "claude-opus-5-5",
  "detail": {
   "cwd": "C:\\src\\engine",
   "mcpServers": [
    {
     "name": "hodr-profiler",
     "status": "connected"
    }
   ],
   "model": "claude-opus-5-5",
   "permissionMode": "dontAsk",
   "tools": [
    "Glob",
    "Grep",
    "Read",
    "action_stalls",
    "api_calls",
    "compare_traces",
    "frame_summary",
    "get_selection",
    "list_traces",
    "metric_in_range",
    "occupancy_limiter",
    "pass_breakdown",
    "pass_stats",
    "query_range",
    "report_insight",
    "shader_hotspots",
    "shaders",
    "top_passes",
    "trace_overview",
    "triage_guide"
   ],
   "version": "2.1.319"
  }
 },
 {
  "kind": "tool_use",
  "toolName": "pass_stats",
  "toolUseId": "toolu_0137fCFk3k6svdouFVGehdoE",
  "toolInput": {
   "frame_end": 2,
   "frame_start": 0,
   "pass_key": 2,
   "trace": 1
  }
 },
 {
  "kind": "tool_result",
  "toolUseId": "toolu_0137fCFk3k6svdouFVGehdoE",
  "resultPreview": "{\"frames\":{\"end\":2,\"n\":3,\"of\":3,\"start\":0,\"t0_ns\":0,\"t1_ns\":2696320},\"gpu_time\":{\"cv_pct\":0.6,\"max_us\":424.13,\"mean_us\":422.02,\"median_us\":423.74,\"min_us\":418.18,\"n\":3,\"p10_us\":419.29,\"p90_us\":424.05,\"reliability\":\"reliable\"},\"instances\":{\"fastest\":{\"action_id\":15,\"frame\":2,\"gpu_time_us\":418.18,\"t0_ns\":2038720,\"t1_ns\":2456895},\"first\":[{\"action_id\":2,\"frame\":0,\"gpu_time_us\":424.13,\"t0_ns\":87584,\"t1_ns\":511711},{\"action_id\":8,\"frame\":1,\"gpu_time_us\":423.74,\"t0_ns\":805632,\"t1_ns\":1229375},{\"action_id\":15,\"frame\":2,\"gpu_time_us\":418.18,\"t0_ns\":2038720,\"t1_ns\":2456895}],\"slowest\":{\"action_id\":2,\"f…",
  "isError": false
 },
 {
  "kind": "tool_use",
  "toolName": "pass_breakdown",
  "toolUseId": "toolu_018WJbpnnc2sJGtugosHdVCF",
  "toolInput": {
   "frame_end": 2,
   "frame_start": 0,
   "pass_key": 2,
   "trace": 1
  }
 },
 {
  "kind": "tool_result",
  "toolUseId": "toolu_018WJbpnnc2sJGtugosHdVCF",
  "resultPreview": "{\"analysis_window\":{\"frames\":3,\"state\":\"done\",\"t0_ns\":0,\"t1_ns\":2696320},\"frames\":{\"analysed\":3,\"end\":2,\"start\":0},\"gpu_time_us\":{\"median\":423.74,\"p10\":419.29,\"p90\":424.05},\"metrics\":{\"divergence\":[{\"key\":\"119:0\",\"name\":\"Active Threads Per Warp\",\"reliability\":\"ok\",\"stats\":{\"cv_pct\":0.1,\"median\":21.43,\"n\":3,\"p10\":21.4,\"p90\":21.43},\"unit\":\"Threads/Warp\"},{\"key\":\"118:0\",\"name\":\"Predicated-On Active Threads Per Warp\",\"reliability\":\"ok\",\"stats\":{\"cv_pct\":0.1,\"median\":20.26,\"n\":3,\"p10\":20.23,\"p90\":20.26},\"unit\":\"Threads/Warp\"},{\"key\":\"111:0\",\"name\":\"Threads Launched Per Warp\",\"reliability\":\"ok\",\"sta…",
  "isError": false
 },
 {
  "kind": "tool_use",
  "toolName": "occupancy_limiter",
  "toolUseId": "toolu_01X63Eq4hsaRDw3MXwdCFfmZ",
  "toolInput": {
   "frame_end": 2,
   "frame_start": 0,
   "pass_key": 2,
   "trace": 1
  }
 },
 {
  "kind": "tool_result",
  "toolUseId": "toolu_01X63Eq4hsaRDw3MXwdCFfmZ",
  "resultPreview": "{\"analysis_window\":{\"frames\":3,\"state\":\"done\",\"t0_ns\":0,\"t1_ns\":2696320},\"caveats\":[\"values are averages over the pass and over SMs (tpc__* metrics are per TPC): a resource can be full for part of the pass\",\"implied_max_warps = resident warps / utilisation assumes every warp allocates the same amount\"],\"confidence\":\"medium\",\"dominant_stage\":\"pixel\",\"frames\":{\"end\":2,\"start\":0},\"limiter\":\"inconclusive\",\"metrics\":[{\"key\":\"180:0\",\"name\":\"Vertex/Tess/Geometry Warps\",\"stats\":{\"cv_pct\":2.1,\"median\":0.08799,\"n\":3,\"p10\":0.08708,\"p90\":0.09066},\"unit\":\"Avg Warps\"},{\"key\":\"181:0\",\"name\":\"Pixel Warps\",\"st…",
  "isError": false
 },
 {
  "kind": "tool_use",
  "toolName": "shader_hotspots",
  "toolUseId": "toolu_01L5EdXHtc6t8aJKHfvVA1YX",
  "toolInput": {
   "frame_end": 2,
   "frame_start": 0,
   "pass_key": 2,
   "trace": 1
  }
 },
 {
  "kind": "tool_result",
  "toolUseId": "toolu_01L5EdXHtc6t8aJKHfvVA1YX",
  "resultPreview": "{\"analysis_window\":{\"frames\":3,\"state\":\"done\",\"t0_ns\":0,\"t1_ns\":2696320},\"notes\":\"hotspots cover the whole analysis window (every draw/dispatch using the shader), not only this pass; pct_of_shader = line samples / shader samples in the window. Line numbers are in Nsight's source file (file); find it in the engine repo with Glob/Grep before citing.\",\"shaders\":[{\"file\":\"oitSpinlock.frag.glsl\",\"lines\":[{\"file\":\"oitSpinlock.frag.glsl\",\"line\":135,\"pct_of_all_samples\":15.9,\"pct_of_shader\":21.3,\"samples\":9434,\"text\":\"}\",\"top_stalls\":[{\"group\":\"memory_latency\",\"pct_of_line\":86.6,\"type\":\"Long Scoreboar…",
  "isError": false
 },
 {
  "kind": "tool_use",
  "toolName": "Glob",
  "toolUseId": "toolu_01JHL1NaufqmJc6kRqYcQ3NW",
  "toolInput": {
   "pattern": "**/oitSpinlock*"
  }
 },
 {
  "kind": "tool_result",
  "toolUseId": "toolu_01JHL1NaufqmJc6kRqYcQ3NW",
  "resultPreview": "No files found",
  "isError": false
 },
 {
  "kind": "tool_use",
  "toolName": "Grep",
  "toolUseId": "toolu_01C7N5eDuQVcbo5PhUyFQBfn",
  "toolInput": {
   "output_mode": "files_with_matches",
   "pattern": "oitSpinlock|InterlockColor|imgSpin"
  }
 },
 {
  "kind": "tool_result",
  "toolUseId": "toolu_01C7N5eDuQVcbo5PhUyFQBfn",
  "resultPreview": "No files found",
  "isError": false
 },
 {
  "kind": "tool_use",
  "toolName": "report_insight",
  "toolUseId": "toolu_01MBjBy6UKwsGCNPrGMM6jYs",
  "toolInput": {
   "category": "memory_latency",
   "confidence": "high",
   "docCitation": "NVIDIA P3 triage: Long Scoreboard",
   "evidence": [
    {
     "kind": "pass_time",
     "unit": "us",
     "value": 423.74
    },
    {
     "kind": "stall",
     "metric": "Long Scoreboard",
     "shaderIndex": 0,
     "unit": "%",
     "value": 86.8
    },
    {
     "kind": "metric",
     "metric": "VidL2 Throughput",
     "unit": "%",
     "value": 60.01
    },
    {
     "kind": "metric",
     "metric": "SM Throughput",
     "unit": "%",
     "value": 10.62
    },
    {
     "kind": "metric",
     "metric": "L1TEX Hit-Rate",
     "unit": "ratio_percent",
     "value": 18.47
    },
    {
     "kind": "metric",
     "metric": "SM Inst. Latency per Local/Global Read",
     "unit": "ratio",
     "value": 950.5
    }
   ],
   "finding": "Pass 2 (InterlockColor, oitSpinlock.frag.glsl) takes 423.74 us median per frame over frames 0-2. 86.8% of the fragment shader's PC samples are Long Scoreboard stalls, on the spinlock atomic test (line 87, 20.5%), the A-buffer depth scan imageLoad (line 107, 20.0%), the counter imageStore (line 93, 14.5%) and the loop end (line 135, 21.3%). SM throughput is only 10.62% of peak. VidL2 is at 60.01% of peak with an L1TEX hit rate of 18.47%, so per-pixel global/image round trips (~950 cycles per global read) dominate.",
   "fixCandidates": [
    "Replace the imageAtomic spinlock with fragment shader interlock (VK_EXT_fragment_shader_interlock) or a per-pixel 64-bit atomic min, removing the spin and the extra imgSpin/imgAux round trips (lines 81-93, 126)",
    "Keep the per-pixel max depth/furthest index in a separate small image or register-friendly layout so the line 107 scan does not reload every A-buffer layer",
    "Reduce the A-buffer stride/size (pack color+depth into a single 64-bit texel, fewer layers) to improve L1/L2 locality",
    "Use a tiled/interleaved A-buffer layout (listPos + i*viewSize strides a full view per layer, which defeats L1)"
   ],
   "headroom": {
    "conservativePct": 15,
    "optimisticPct": 39,
    "rationale": "Long Scoreboard is 86.8% of the samples, but VidL2 already runs at 60.01% of peak, so latency hiding alone can save at most ~40%. The conservative figure assumes the traffic stays similar and only the spinlock/atomic serialisation is removed."
   },
   "scope": {
    "frameRange": {
     "end": 2,
     "start": 0
    },
    "passKey": 2,
    "traceId": 1
   },
   "severity": "high",
   "title": "LockColor OIT spinlock draw is memory-latency bound on A-buffer image loads/atomics (86.8% Long Scoreboard)"
  }
 },
 {
  "kind": "insight",
  "text": "LockColor OIT spinlock draw is memory-latency bound on A-buffer image loads/atomics (86.8% Long Scoreboard)",
  "insight": {
   "id": 1,
   "createdAtMs": 0,
   "title": "LockColor OIT spinlock draw is memory-latency bound on A-buffer image loads/atomics (86.8% Long Scoreboard)",
   "finding": "Pass 2 (InterlockColor, oitSpinlock.frag.glsl) takes 423.74 us median per frame over frames 0-2. 86.8% of the fragment shader's PC samples are Long Scoreboard stalls, on the spinlock atomic test (line 87, 20.5%), the A-buffer depth scan imageLoad (line 107, 20.0%), the counter imageStore (line 93, 14.5%) and the loop end (line 135, 21.3%). SM throughput is only 10.62% of peak. VidL2 is at 60.01% of peak with an L1TEX hit rate of 18.47%, so per-pixel global/image round trips (~950 cycles per global read) dominate.",
   "category": "memory_latency",
   "severity": "high",
   "scope": {
    "traceId": 1,
    "passKey": 2,
    "frameRange": {
     "start": 0,
     "end": 2
    }
   },
   "evidence": [
    {
     "kind": "pass_time",
     "passKey": 2,
     "frames": {
      "start": 0,
      "end": 2
     },
     "value": 423.74,
     "unit": "us",
     "actual": 423.7,
     "tolerance": 8.475
    },
    {
     "kind": "stall",
     "metric": "Long Scoreboard",
     "passKey": 2,
     "shaderIndex": 0,
     "frames": {
      "start": 0,
      "end": 2
     },
     "value": 86.8,
     "unit": "%",
     "actual": 86.82,
     "tolerance": 1.736
    },
    {
     "kind": "metric",
     "metric": "VidL2 Throughput",
     "passKey": 2,
     "frames": {
      "start": 0,
      "end": 2
     },
     "value": 60.01,
     "unit": "%",
     "actual": 60.01,
     "tolerance": 1.2
    },
    {
     "kind": "metric",
     "metric": "SM Throughput",
     "passKey": 2,
     "frames": {
      "start": 0,
      "end": 2
     },
     "value": 10.62,
     "unit": "%",
     "actual": 10.62,
     "tolerance": 0.2124
    },
    {
     "kind": "metric",
     "metric": "L1TEX Hit-Rate",
     "passKey": 2,
     "frames": {
      "start": 0,
      "end": 2
     },
     "value": 18.47,
     "unit": "ratio_percent",
     "actual": 18.47,
     "tolerance": 0.5212
    },
    {
     "kind": "metric",
     "metric": "SM Inst. Latency per Local/Global Read",
     "passKey": 2,
     "frames": {
      "start": 0,
      "end": 2
     },
     "value": 950.5,
     "unit": "ratio",
     "actual": 950.5,
     "tolerance": 163
    }
   ],
   "headroom": {
    "conservativePct": 15,
    "optimisticPct": 39,
    "rationale": "Long Scoreboard is 86.8% of the samples, but VidL2 already runs at 60.01% of peak, so latency hiding alone can save at most ~40%. The conservative figure assumes the traffic stays similar and only the spinlock/atomic serialisation is removed.",
    "boundPct": 39.99
   },
   "confidence": "high",
   "fixCandidates": [
    "Replace the imageAtomic spinlock with fragment shader interlock (VK_EXT_fragment_shader_interlock) or a per-pixel 64-bit atomic min, removing the spin and the extra imgSpin/imgAux round trips (lines 81-93, 126)",
    "Keep the per-pixel max depth/furthest index in a separate small image or register-friendly layout so the line 107 scan does not reload every A-buffer layer",
    "Reduce the A-buffer stride/size (pack color+depth into a single 64-bit texel, fewer layers) to improve L1/L2 locality",
    "Use a tiled/interleaved A-buffer layout (listPos + i*viewSize strides a full view per layer, which defeats L1)"
   ],
   "sourceRefs": [],
   "docCitation": "NVIDIA P3 triage: Long Scoreboard"
  }
 },
 {
  "kind": "tool_result",
  "toolUseId": "toolu_01MBjBy6UKwsGCNPrGMM6jYs",
  "resultPreview": "{\"accepted\":true,\"id\":1,\"insight\":{\"category\":\"memory_latency\",\"confidence\":\"high\",\"createdAtMs\":0,\"docCitation\":\"NVIDIA P3 triage: Long Scoreboard\",\"evidence\":[{\"actual\":423.7,\"frames\":{\"end\":2,\"start\":0},\"kind\":\"pass_time\",\"passKey\":2,\"tolerance\":8.475,\"unit\":\"us\",\"value\":423.74},{\"actual\":86.82,\"frames\":{\"end\":2,\"start\":0},\"kind\":\"stall\",\"metric\":\"Long Scoreboard\",\"passKey\":2,\"shaderIndex\":0,\"tolerance\":1.736,\"unit\":\"%\",\"value\":86.8},{\"actual\":60.01,\"frames\":{\"end\":2,\"start\":0},\"kind\":\"metric\",\"metric\":\"VidL2 Throughput\",\"passKey\":2,\"tolerance\":1.2,\"unit\":\"%\",\"value\":60.01},{\"actual\":10.62,…",
  "isError": false
 },
 {
  "kind": "tool_use",
  "toolName": "report_insight",
  "toolUseId": "toolu_01FXxtxEtbmFfqe1fVTmUAhn",
  "toolInput": {
   "category": "occupancy",
   "confidence": "medium",
   "evidence": [
    {
     "kind": "occupancy",
     "metric": "Pixel Warps",
     "unit": "Avg Warps",
     "value": 15.74
    },
    {
     "kind": "occupancy",
     "metric": "Unallocated Warps in Active SMs",
     "unit": "Avg Warps",
     "value": 26.91
    },
    {
     "kind": "occupancy",
     "metric": "Pixel Register Allocation",
     "unit": "%",
     "value": 32.26
    }
   ],
   "finding": "Pass 2 averages 15.74 pixel warps per SM with 26.91 warp slots unallocated (37% achieved occupancy), while pixel register allocation is only 32.26%. No resource is near its limit, so the occupancy limiter is inconclusive: the low occupancy is probably due to the raster/ROP side supplying fragments (or ordered interlock serialisation) rather than shader resources. With 86.8% Long Scoreboard stalls, this low occupancy is what lets the latency show.",
   "fixCandidates": [
    "Capture the SASS register count and per-SM raster/ZROP throughput metrics to decide whether fragment supply or pixel-ordering serialisation caps the resident warps"
   ],
   "scope": {
    "frameRange": {
     "end": 2,
     "start": 0
    },
    "passKey": 2,
    "traceId": 1
   },
   "severity": "low",
   "title": "LockColor runs at 37% warp occupancy, limited by work supply rather than registers or shared memory"
  }
 },
 {
  "kind": "tool_result",
  "toolUseId": "toolu_01FXxtxEtbmFfqe1fVTmUAhn",
  "resultPreview": "{\"details\":{\"problems\":[{\"field\":\"evidence[1]\",\"problem\":\"Unallocated Warps in Active SMs has no values for pass 2 in frames 0..=2 (outside the analysis window?)\"}]},\"error\":\"evidence_rejected\",\"hint\":\"use the actual values (or drop the claim), keep headroom under the bound, then call report_insight again\",\"message\":\"insight rejected (1 problem(s)): evidence[1]: Unallocated Warps in Active SMs has no values for pass 2 in frames 0..=2 (outside the analysis window?)\"}",
  "isError": true
 },
 {
  "kind": "tool_use",
  "toolName": "report_insight",
  "toolUseId": "toolu_0148SXPN18QQx7KAXkozC8tz",
  "toolInput": {
   "category": "occupancy",
   "confidence": "medium",
   "evidence": [
    {
     "kind": "occupancy",
     "metric": "Pixel Warps",
     "unit": "Avg Warps",
     "value": 15.74
    },
    {
     "kind": "occupancy",
     "metric": "Pixel Register Allocation",
     "unit": "%",
     "value": 32.26
    }
   ],
   "finding": "Pass 2 averages 15.74 pixel warps per SM out of about 42.7 warp slots (37% achieved occupancy, per occupancy_limiter), while pixel register allocation is only 32.26%. No resource is near its limit, so the occupancy limiter is inconclusive: the low occupancy is probably due to how fast the raster stage supplies fragments, or to pixel-ordering serialisation, rather than to shader resources. With 86.8% Long Scoreboard stalls, this low occupancy is what lets the latency show.",
   "fixCandidates": [
    "Capture the SASS register count and per-SM raster/ZROP throughput metrics to decide whether fragment supply or pixel-ordering serialisation caps the resident warps"
   ],
   "scope": {
    "frameRange": {
     "end": 2,
     "start": 0
    },
    "passKey": 2,
    "traceId": 1
   },
   "severity": "low",
   "title": "LockColor runs at 37% warp occupancy, limited by work supply rather than registers or shared memory"
  }
 },
 {
  "kind": "insight",
  "text": "LockColor runs at 37% warp occupancy, limited by work supply rather than registers or shared memory",
  "insight": {
   "id": 2,
   "createdAtMs": 0,
   "title": "LockColor runs at 37% warp occupancy, limited by work supply rather than registers or shared memory",
   "finding": "Pass 2 averages 15.74 pixel warps per SM out of about 42.7 warp slots (37% achieved occupancy, per occupancy_limiter), while pixel register allocation is only 32.26%. No resource is near its limit, so the occupancy limiter is inconclusive: the low occupancy is probably due to how fast the raster stage supplies fragments, or to pixel-ordering serialisation, rather than to shader resources. With 86.8% Long Scoreboard stalls, this low occupancy is what lets the latency show.",
   "category": "occupancy",
   "severity": "low",
   "scope": {
    "traceId": 1,
    "passKey": 2,
    "frameRange": {
     "start": 0,
     "end": 2
    }
   },
   "evidence": [
    {
     "kind": "occupancy",
     "metric": "Pixel Warps",
     "passKey": 2,
     "frames": {
      "start": 0,
      "end": 2
     },
     "value": 15.74,
     "unit": "Avg Warps",
     "actual": 15.74,
     "tolerance": 0.3147
    },
    {
     "kind": "occupancy",
     "metric": "Pixel Register Allocation",
     "passKey": 2,
     "frames": {
      "start": 0,
      "end": 2
     },
     "value": 32.26,
     "unit": "%",
     "actual": 32.26,
     "tolerance": 0.6453
    }
   ],
   "confidence": "medium",
   "fixCandidates": [
    "Capture the SASS register count and per-SM raster/ZROP throughput metrics to decide whether fragment supply or pixel-ordering serialisation caps the resident warps"
   ],
   "sourceRefs": []
  }
 },
 {
  "kind": "tool_result",
  "toolUseId": "toolu_0148SXPN18QQx7KAXkozC8tz",
  "resultPreview": "{\"accepted\":true,\"id\":2,\"insight\":{\"category\":\"occupancy\",\"confidence\":\"medium\",\"createdAtMs\":0,\"evidence\":[{\"actual\":15.74,\"frames\":{\"end\":2,\"start\":0},\"kind\":\"occupancy\",\"metric\":\"Pixel Warps\",\"passKey\":2,\"tolerance\":0.3147,\"unit\":\"Avg Warps\",\"value\":15.74},{\"actual\":32.26,\"frames\":{\"end\":2,\"start\":0},\"kind\":\"occupancy\",\"metric\":\"Pixel Register Allocation\",\"passKey\":2,\"tolerance\":0.6453,\"unit\":\"%\",\"value\":32.26}],\"finding\":\"Pass 2 averages 15.74 pixel warps per SM out of about 42.7 warp slots (37% achieved occupancy, per occupancy_limiter), while pixel register allocation is only 32.26%. No …",
  "isError": false
 },
 {
  "kind": "text",
  "text": "Pass 2 is slow because it spends most of its time waiting on memory latency, not on compute or bandwidth. In trace 1, frames 0–2, it takes **423.74 us** per frame (median; p10–p90 is 419.29–424.05 us). 86.8% of its fragment-shader stall samples are **Long Scoreboard**, which is waiting on image loads and atomics. Both findings are recorded (insights #1 and #2).\n\n**Evidence** (pass_stats, pass_breakdown, occupancy_limiter, shader_hotspots; window [0, 2696320] ns)\n- **Shader:** `oitSpinlock.frag.glsl` (pipeline `InterlockColor`) has 44,344 stall samples, and 86.8% are Long Scoreboard.\n- **Hot lines (share of the shader's samples):**\n  - 135, loop end: 21.3%\n  - 87, the lock check `if(old == 0u)`: 20.5%\n  - 107, the depth scan `imageLoad(imgAbuffer, listPos + i*viewSize)`: 20.0%\n  - 93, the counter `imageStore(imgAux…)`: 14.5%\n- **Units:** VidL2 Throughput is at 60.01% of peak, the busiest unit. SM Throughput is only 10.62%. L1TEX Hit-Rate is 18.47%, and each global read waits about 950 cycles.\n- **Occupancy:** about 15.74 pixel warps of about 42.7 warp slots per SM (37%). Registers are at 32.26%, so no shader resource limits it. The tool could not name the cause; a SASS register count plus raster/ZROP metrics would decide it.\n\n**Fix candidates.** Headroom is **15–39%** of the pass time, about 64–165 us. The ceiling is set by VidL2 already being at 60% of peak.\n1. Replace the `imgSpin` atomic spinlock (lines 81–93, 126) with `VK_EXT_fragment_shader_interlock`, or with a single 64-bit atomic per pixel.\n2. Track the furthest depth and its index per pixel separately, so line 107 stops re-reading every A-buffer layer.\n3. Pack colour and depth into one 64-bit texel, and use a tiled A-buffer layout instead of the `i*viewSize` stride, to raise the 18% L1 hit rate.\n\n**Source:** `oitSpinlock.frag.glsl` and the `InterlockColor` pipeline are not in this repository. Grep finds nothing for either, so it looks like a third-party OIT sample, and I have no repo file:line references to cite."
 },
 {
  "kind": "done",
  "text": "Pass 2 is slow because it spends most of its time waiting on memory latency, not on compute or bandwidth. In trace 1, frames 0–2, it takes **423.74 us** per frame (median; p10–p90 is 419.29–424.05 us). 86.8% of its fragment-shader stall samples are **Long Scoreboard**, which is waiting on image loads and atomics. Both findings are recorded (insights #1 and #2).\n\n**Evidence** (pass_stats, pass_breakdown, occupancy_limiter, shader_hotspots; window [0, 2696320] ns)\n- **Shader:** `oitSpinlock.frag.glsl` (pipeline `InterlockColor`) has 44,344 stall samples, and 86.8% are Long Scoreboard.\n- **Hot lines (share of the shader's samples):**\n  - 135, loop end: 21.3%\n  - 87, the lock check `if(old == 0u)`: 20.5%\n  - 107, the depth scan `imageLoad(imgAbuffer, listPos + i*viewSize)`: 20.0%\n  - 93, the counter `imageStore(imgAux…)`: 14.5%\n- **Units:** VidL2 Throughput is at 60.01% of peak, the busiest unit. SM Throughput is only 10.62%. L1TEX Hit-Rate is 18.47%, and each global read waits about 950 cycles.\n- **Occupancy:** about 15.74 pixel warps of about 42.7 warp slots per SM (37%). Registers are at 32.26%, so no shader resource limits it. The tool could not name the cause; a SASS register count plus raster/ZROP metrics would decide it.\n\n**Fix candidates.** Headroom is **15–39%** of the pass time, about 64–165 us. The ceiling is set by VidL2 already being at 60% of peak.\n1. Replace the `imgSpin` atomic spinlock (lines 81–93, 126) with `VK_EXT_fragment_shader_interlock`, or with a single 64-bit atomic per pixel.\n2. Track the furthest depth and its index per pixel separately, so line 107 stops re-reading every A-buffer layer.\n3. Pack colour and depth into one 64-bit texel, and use a tiled A-buffer layout instead of the `i*viewSize` stride, to raise the 18% L1 hit rate.\n\n**Source:** `oitSpinlock.frag.glsl` and the `InterlockColor` pipeline are not in this repository. Grep finds nothing for either, so it looks like a third-party OIT sample, and I have no repo file:line references to cite.",
  "costUsd": 0.4270573,
  "durationMs": 38237,
  "numTurns": 10,
  "detail": {
   "stopReason": "end_turn",
   "subtype": "success",
   "usage": {
    "cache_creation": {
     "ephemeral_1h_input_tokens": 38950,
     "ephemeral_5m_input_tokens": 0
    },
    "cache_creation_input_tokens": 38950,
    "cache_read_input_tokens": 154491,
    "fallback_credit": null,
    "inference_geo": "global",
    "input_tokens": 12,
    "iterations": [
     {
      "cache_creation": {
       "ephemeral_1h_input_tokens": 1253,
       "ephemeral_5m_input_tokens": 0
      },
      "cache_creation_input_tokens": 1253,
      "cache_read_input_tokens": 37697,
      "input_tokens": 2,
      "output_tokens": 892,
      "type": "message"
     }
    ],
    "output_tokens": 4212,
    "output_tokens_details": {
     "thinking_tokens": 183
    },
    "server_tool_use": {
     "web_fetch_requests": 0,
     "web_search_requests": 0
    },
    "service_tier": "standard",
    "speed": "standard"
   }
  }
 }
];

export const RECORDED_INSIGHTS: Insight[] = [
 {
  "id": 1,
  "createdAtMs": 1795109403120,
  "title": "LockColor OIT spinlock draw is memory-latency bound on A-buffer image loads/atomics (86.8% Long Scoreboard)",
  "finding": "Pass 2 (InterlockColor, oitSpinlock.frag.glsl) takes 423.74 us median per frame over frames 0-2. 86.8% of the fragment shader's PC samples are Long Scoreboard stalls, on the spinlock atomic test (line 87, 20.5%), the A-buffer depth scan imageLoad (line 107, 20.0%), the counter imageStore (line 93, 14.5%) and the loop end (line 135, 21.3%). SM throughput is only 10.62% of peak. VidL2 is at 60.01% of peak with an L1TEX hit rate of 18.47%, so per-pixel global/image round trips (~950 cycles per global read) dominate.",
  "category": "memory_latency",
  "severity": "high",
  "scope": {
   "traceId": 1,
   "passKey": 2,
   "frameRange": {
    "start": 0,
    "end": 2
   }
  },
  "evidence": [
   {
    "kind": "pass_time",
    "passKey": 2,
    "frames": {
     "start": 0,
     "end": 2
    },
    "value": 423.74,
    "unit": "us",
    "actual": 423.7,
    "tolerance": 8.475
   },
   {
    "kind": "stall",
    "metric": "Long Scoreboard",
    "passKey": 2,
    "shaderIndex": 0,
    "frames": {
     "start": 0,
     "end": 2
    },
    "value": 86.8,
    "unit": "%",
    "actual": 86.82,
    "tolerance": 1.736
   },
   {
    "kind": "metric",
    "metric": "VidL2 Throughput",
    "passKey": 2,
    "frames": {
     "start": 0,
     "end": 2
    },
    "value": 60.01,
    "unit": "%",
    "actual": 60.01,
    "tolerance": 1.2
   },
   {
    "kind": "metric",
    "metric": "SM Throughput",
    "passKey": 2,
    "frames": {
     "start": 0,
     "end": 2
    },
    "value": 10.62,
    "unit": "%",
    "actual": 10.62,
    "tolerance": 0.2124
   },
   {
    "kind": "metric",
    "metric": "L1TEX Hit-Rate",
    "passKey": 2,
    "frames": {
     "start": 0,
     "end": 2
    },
    "value": 18.47,
    "unit": "ratio_percent",
    "actual": 18.47,
    "tolerance": 0.5212
   },
   {
    "kind": "metric",
    "metric": "SM Inst. Latency per Local/Global Read",
    "passKey": 2,
    "frames": {
     "start": 0,
     "end": 2
    },
    "value": 950.5,
    "unit": "ratio",
    "actual": 950.5,
    "tolerance": 163
   }
  ],
  "headroom": {
   "conservativePct": 15,
   "optimisticPct": 39,
   "rationale": "Long Scoreboard is 86.8% of the samples, but VidL2 already runs at 60.01% of peak, so latency hiding alone can save at most ~40%. The conservative figure assumes the traffic stays similar and only the spinlock/atomic serialisation is removed.",
   "boundPct": 39.99
  },
  "confidence": "high",
  "fixCandidates": [
   "Replace the imageAtomic spinlock with fragment shader interlock (VK_EXT_fragment_shader_interlock) or a per-pixel 64-bit atomic min, removing the spin and the extra imgSpin/imgAux round trips (lines 81-93, 126)",
   "Keep the per-pixel max depth/furthest index in a separate small image or register-friendly layout so the line 107 scan does not reload every A-buffer layer",
   "Reduce the A-buffer stride/size (pack color+depth into a single 64-bit texel, fewer layers) to improve L1/L2 locality",
   "Use a tiled/interleaved A-buffer layout (listPos + i*viewSize strides a full view per layer, which defeats L1)"
  ],
  "sourceRefs": [],
  "docCitation": "NVIDIA P3 triage: Long Scoreboard"
 },
 {
  "id": 2,
  "createdAtMs": 1795109412307,
  "title": "LockColor runs at 37% warp occupancy, limited by work supply rather than registers or shared memory",
  "finding": "Pass 2 averages 15.74 pixel warps per SM out of about 42.7 warp slots (37% achieved occupancy, per occupancy_limiter), while pixel register allocation is only 32.26%. No resource is near its limit, so the occupancy limiter is inconclusive: the low occupancy is probably due to how fast the raster stage supplies fragments, or to pixel-ordering serialisation, rather than to shader resources. With 86.8% Long Scoreboard stalls, this low occupancy is what lets the latency show.",
  "category": "occupancy",
  "severity": "low",
  "scope": {
   "traceId": 1,
   "passKey": 2,
   "frameRange": {
    "start": 0,
    "end": 2
   }
  },
  "evidence": [
   {
    "kind": "occupancy",
    "metric": "Pixel Warps",
    "passKey": 2,
    "frames": {
     "start": 0,
     "end": 2
    },
    "value": 15.74,
    "unit": "Avg Warps",
    "actual": 15.74,
    "tolerance": 0.3147
   },
   {
    "kind": "occupancy",
    "metric": "Pixel Register Allocation",
    "passKey": 2,
    "frames": {
     "start": 0,
     "end": 2
    },
    "value": 32.26,
    "unit": "%",
    "actual": 32.26,
    "tolerance": 0.6453
   }
  ],
  "confidence": "medium",
  "fixCandidates": [
   "Capture the SASS register count and per-SM raster/ZROP throughput metrics to decide whether fragment supply or pixel-ordering serialisation caps the resident warps"
  ],
  "sourceRefs": []
 }
];
