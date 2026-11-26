// Mock get_memory_analysis (model::MemoryAnalysis): a texture-heavy pass modelled on the real trace's gather_far
// (docs/MEMORY_ANALYSIS.md), varied per pass / range so the UI shows different verdicts. Browser mode only.

import type { LatencyPath, MemoryAnalysis, MemPattern, MemUnit } from "./types.ts";

function hash01(x: number): number {
  let h = Math.imul(x ^ 0x9e3779b9, 0x85ebca6b);
  h ^= h >>> 13;
  h = Math.imul(h, 0xc2b2ae35);
  h ^= h >>> 16;
  return (h >>> 0) / 4294967296;
}

const ACTIVE = 5;

function unit(id: string, label: string, what: string, bytes: number, activePct: number, pct: number | null, limiter: string, calibrated = true): MemUnit {
  const idle = activePct < 1;
  const verdict = idle ? "idle" : pct === null ? "no_data" : pct >= 85 ? "full_speed" : pct >= 40 ? "below" : "far_below";
  const text: Record<string, string> = {
    idle: "idle (below 5% of peak)",
    full_speed: `at full speed when accessed (${Math.round(pct ?? 0)}% of achievable while active)`,
    below: `busy but below full speed (${Math.round(pct ?? 0)}% of achievable while active, ${Math.round(activePct)}% of the time)`,
    far_below: `well below full speed when accessed (${Math.round(pct ?? 0)}% of achievable while active)`,
    no_data: "no data",
  };
  return {
    id,
    label,
    what,
    bytes,
    bytesSplit: [],
    activePct,
    activeNs: 0,
    gbsWhileActive: idle ? null : bytes / 1e9 / 0.01,
    achievableGbs: null,
    requestedFullSpeed: null,
    pctOfAchievable: idle ? null : pct,
    p90PctOfAchievable: idle || pct === null ? null : Math.min(100, pct * 1.1),
    limiter,
    nsightPctWhileActive: pct,
    calibrated,
    verdict,
    summary: `${label}: ${text[verdict]}.`,
  };
}

export function mockMemoryAnalysis(seed: number, scope: { passKey: number | null; frameStart: number | null; frameEnd: number | null; t0Ns: number; t1Ns: number }): MemoryAnalysis {
  const r = hash01(seed);
  const texPct = 30 + r * 65;
  const l2Pct = 5 + hash01(seed + 1) * 60;
  const texMeasured = 120 + r * 60;
  const texExpected = 117;
  const glMeasured = 55 + hash01(seed + 2) * 40;
  const glExpected = 54.6;
  const dur = scope.t1Ns - scope.t0Ns;
  const units: MemUnit[] = [
    unit("l1_lsu", "L1TEX · global / local", "the L1TEX local + global data stage (LSU loads and stores)", 2.1e8 * (1 + r), 0.4, 3, "L1TEX Local+Global Data-Stage Throughput (98.6% of Nsight's peak at full speed)"),
    unit("l1_tex", "L1TEX · texture / surface", "the L1TEX texture data and filter stages", 9.3e9 * (0.5 + r), 84, texPct, "L1TEX Texture Data-Stage Throughput / Filter-Stage Throughput"),
    unit("shared", "Groupshared (L1TEX shared memory)", "the L1TEX shared-memory data pipe", 7.5e7, 0.2, 2, "L1TEX Shared Memory Bandwidth (99.8% of Nsight's peak at full speed)"),
    unit("l1_xbar", "L1TEX ↔ XBAR links", "the L1TEX → XBAR request link and the XBAR → L1TEX return link", 1.6e8, 8, 11, "L1TEX-to-XBAR Cycles Active (no calibrated full speed)", false),
    unit("l2", "L2 (VidL2)", "the L2 slices (VidL2 Throughput: the busiest L2 sub-unit)", 9.3e7 * (1 + 10 * r), 8, l2Pct, "VidL2 Throughput (98.4% of Nsight's peak at full speed)"),
    unit("vram", "VRAM", "the VRAM interface", 6e5, 0.5, null, "VRAM Total Bandwidth (77.1% of Nsight's peak at full speed)"),
  ];
  const tex: LatencyPath = {
    id: "texture",
    label: "Texture / surface reads",
    measured: texMeasured,
    expected: texExpected,
    excess: texMeasured - texExpected,
    ratio: texMeasured / texExpected,
    readBytes: 9.28e9,
    served: [
      { label: "L1 hit", value: 98.4 },
      { label: "L2", value: 1.6 },
      { label: "VRAM", value: 0.01 },
    ],
    levels: [
      { label: "L1", value: 112 },
      { label: "L2", value: 421 },
      { label: "VRAM", value: 843 },
    ],
    filteredPct: 100,
    causes: [
      { id: "filtering", label: "Filtering heavier than bilinear (trilinear / anisotropic)", cycles: (texMeasured - texExpected) * 0.4, sharePct: 40, evidence: "filter / data stage ratio 1.33 vs 1.00 for bilinear in the calibration", estimate: true },
      { id: "l1_pipeline", label: "Queueing in the L1TEX (texture data / filter stages and the shared L1TEX)", cycles: (texMeasured - texExpected) * 0.55, sharePct: 55, evidence: `L1TEX busy ${Math.round(texPct)}% of achievable while these reads ran`, estimate: true },
      { id: "request_queue", label: "L1 request queue full (Tex Throttle)", cycles: null, sharePct: null, evidence: "351 k warp-cycles of Tex Throttle (not inside the latency per read: warps wait before issuing)", estimate: false },
    ],
    unexplained: (texMeasured - texExpected) * 0.05,
    verdict: texMeasured / texExpected > 1.5 ? "high" : texMeasured / texExpected > 1.15 ? "elevated" : "as_expected",
    summary: `Texture / surface reads: ${Math.round(texMeasured)} cycles per read vs ${texExpected} expected.`,
    notes: [],
  };
  const gl: LatencyPath = {
    id: "global",
    label: "Local / global loads",
    measured: glMeasured,
    expected: glExpected,
    excess: glMeasured - glExpected,
    ratio: glMeasured / glExpected,
    readBytes: 2.1e8,
    served: [
      { label: "L1 hit", value: 91.3 },
      { label: "L2", value: 8.7 },
      { label: "VRAM", value: 0.01 },
    ],
    levels: [
      { label: "L1", value: 27.1 },
      { label: "L2", value: 343.3 },
      { label: "VRAM", value: 755.3 },
    ],
    filteredPct: null,
    causes: [{ id: "l1_pipeline", label: "Queueing in the L1TEX (LSU data stage and the shared L1TEX)", cycles: (glMeasured - glExpected) * 0.9, sharePct: 90, evidence: "L1TEX busy while these reads ran", estimate: true }],
    unexplained: (glMeasured - glExpected) * 0.1,
    verdict: glMeasured / glExpected > 1.5 ? "high" : glMeasured / glExpected > 1.15 ? "elevated" : "as_expected",
    summary: `Local / global loads: ${Math.round(glMeasured)} cycles per read vs ${glExpected} expected.`,
    notes: [],
  };
  const shared: LatencyPath = {
    id: "shared",
    label: "Groupshared reads",
    measured: 22.5,
    expected: 21,
    excess: 1.5,
    ratio: 22.5 / 21,
    readBytes: 1.8e7,
    served: [],
    levels: [{ label: "shared", value: 21 }],
    filteredPct: null,
    causes: [],
    unexplained: null,
    verdict: "as_expected",
    summary: "Groupshared reads: 23 cycles per read vs 21 expected.",
    notes: [],
  };
  const patterns: MemPattern[] = [
    { id: "global_coalescing", label: "Global / local coalescing (L1 sectors per request)", value: null, unit: "", status: "not_measurable", text: "Not measurable on this GPU's metric set (no L1TEX request counters in Top-Level Triage)." },
    { id: "shared_bank_conflicts", label: "Shared-memory bank conflicts", value: 0.23, unit: "conflicts / request", status: "ok", text: "Reads 0.23 conflicts per request." },
    { id: "register_spills", label: "Register spills (local memory)", value: 0, unit: "bytes", status: "ok", text: "No local-memory traffic: no register spills." },
    { id: "global_l1_hit", label: "Global loads: L1 hit share", value: 91.2, unit: "% of bytes", status: "ok", text: "91.2% of global loads hit L1." },
    { id: "texture_l1_hit", label: "Texture: L1 hit share", value: 98.4, unit: "% of bytes", status: "ok", text: "98.4% of texture reads hit L1." },
    { id: "texture_sectors_per_quad", label: "Texture: L1 sectors per quad", value: 1.33, unit: "sectors / quad", status: "info", text: "1.33 32-byte sectors per 2×2 quad." },
    { id: "texture_filtering", label: "Texture: filtering", value: 1.33, unit: "filter / data stage", status: "info", text: "Heavier than bilinear." },
  ];
  return {
    scope: {
      kind: scope.passKey !== null ? "pass" : "range",
      passKey: scope.passKey,
      frameStart: scope.frameStart,
      frameEnd: scope.frameEnd,
      t0Ns: scope.t0Ns,
      t1Ns: scope.t1Ns,
      instances: scope.passKey !== null ? 1 + Math.floor(r * 4) : 1,
      durationNs: dur,
      storedPct: 100,
      samples: Math.max(1, Math.round(dur / 6100)),
    },
    calibration: {
      gpu: "NVIDIA GeForce RTX 5090",
      created: "2026-11-20",
      source: "mock",
      gpcMhz: 2017.5,
      l2Mhz: 1815,
      vramMhz: 13788,
      latency: [
        { access: "global_ld", level: "L1", cycles: 27.1, shaderClockCycles: 52 },
        { access: "global_ld", level: "L2", cycles: 343.3, shaderClockCycles: 368 },
        { access: "global_ld", level: "VRAM", cycles: 755.3, shaderClockCycles: 780 },
        { access: "tex_linear", level: "L1", cycles: 112, shaderClockCycles: null },
        { access: "shared_ld", level: "shared", cycles: 21, shaderClockCycles: null },
      ],
      fullSpeed: [
        { label: "L2 GB/s", value: 5443 },
        { label: "VRAM GB/s", value: 1362 },
      ],
    },
    calibrationNote: null,
    clocks: { gpcMhz: 2010, l2Mhz: 1815, vramMhz: 13788 },
    units,
    latency: [gl, tex, shared],
    patterns,
    stalls: [
      { metric: "Stalled on Long Scoreboard", label: "Long Scoreboard", cycles: 4.13e9, meaning: "waiting for L1TEX data (global, local, texture, surface reads)" },
      { metric: "Stalled on Short Scoreboard", label: "Short Scoreboard", cycles: 1.29e9, meaning: "waiting for MIO results (shared memory, special math)" },
    ],
    verdict: `No unit reaches full speed when accessed (busiest: L1TEX · texture / surface at ${Math.round(texPct)}% of achievable while active) · texture ${Math.round(texMeasured)} vs ${texExpected} cycles expected`,
    notes: [],
    activeThresholdPct: ACTIVE,
  };
}
