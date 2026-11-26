// Collect presets and how a trace was captured (model::CollectPreset, model::CaptureInfo): the Collect dialog's cards
// and the Trace info "Capture" line. Pure, so the self-test covers them.

import type { CaptureInfo, CollectPreset } from "../api/types.ts";
import { formatCount } from "../panels/format.ts";

export interface PresetCard {
  id: CollectPreset;
  title: string;
  /** PM bandwidth limit, MB/s (model::CollectPreset::pm_bandwidth_mb). */
  mb: number;
  text: string;
}

export const PRESETS: PresetCard[] = [
  { id: "timing", title: "Timing", mb: 4000, text: "~24 µs samples: timings within noise of an unprofiled run; metrics are coarse." },
  { id: "metrics", title: "Metrics", mb: 16000, text: "~6 µs samples: best stable metric resolution, < 1% frame overhead." },
  {
    id: "shaderProfiling",
    title: "Shader profiling",
    mb: 16000,
    text: "Most PC samples (4× the default: warp sampling every 512 cycles) with ~16 µs metric samples. Per-line executed instructions / active threads need a capture replay: a live app keeps them off and its timings unperturbed.",
  },
];

export const PRESET_NAME: Record<CollectPreset, string> = { timing: "Timing", metrics: "Metrics", shaderProfiling: "Shader profiling" };

/** The Trace info "Capture" line: the Collect preset and, for a shader-profiling capture, that its timings are
 *  perturbed. Null when nothing is known (an imported file without SASS counters). */
export function captureText(c: CaptureInfo | null | undefined): { text: string; warn: boolean; tip: string } | null {
  if (!c) return null;
  const parts: string[] = [];
  if (c.timingsPerturbed) parts.push("Shader profiling capture: timings perturbed");
  else if (c.preset) parts.push(`${PRESET_NAME[c.preset] ?? c.preset} preset`);
  if (c.pcSamplesPerPmIntervalPerSm !== null) parts.push(`${formatCount(c.pcSamplesPerPmIntervalPerSm)} PC samples / PM interval / SM`);
  if (c.timingsPerturbed) parts.push(c.perLineSassCounters || c.sassCountersFound ? "per-line SASS counters" : "SASS counters off");
  else if (c.preset === "shaderProfiling") parts.push("no SASS counters (live capture: replay only)");
  const tip = [
    c.preset ? `Collected with the ${PRESET_NAME[c.preset] ?? c.preset} preset.` : "Imported file: its shaders carry per-line SASS counters.",
    c.note ?? "",
    c.pcSamplingIntervalCycles !== null ? `PC sampling interval: ${c.pcSamplingIntervalCycles} cycles.` : "",
  ]
    .filter(Boolean)
    .join("\n");
  return { text: parts.join(" · "), warn: c.timingsPerturbed, tip };
}
