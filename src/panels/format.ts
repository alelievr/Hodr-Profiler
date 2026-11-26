// Pure formatting / classification helpers for the panels. No DOM, no React (tested by src/state/selftest.ts).

/** Microseconds with precision that keeps ~3 significant digits for short passes. */
export function formatUs(ns: number | null | undefined): string {
  if (ns === null || ns === undefined || !Number.isFinite(ns)) return "–";
  const us = ns / 1000;
  const a = Math.abs(us);
  if (a === 0) return "0";
  if (a < 1) return us.toFixed(3);
  if (a < 10) return us.toFixed(2);
  if (a < 100) return us.toFixed(1);
  return us.toFixed(0);
}

/** Duration with an automatic unit: ns, µs, ms, s. */
export function formatDuration(ns: number | null | undefined): string {
  if (ns === null || ns === undefined || !Number.isFinite(ns)) return "–";
  const a = Math.abs(ns);
  if (a < 1000) return `${ns.toFixed(0)} ns`;
  if (a < 1e6) return `${formatUs(ns)} µs`;
  if (a < 1e9) return `${trim(ns / 1e6, a < 1e7 ? 3 : a < 1e8 ? 2 : 1)} ms`;
  return `${trim(ns / 1e9, 3)} s`;
}

function trim(v: number, digits: number): string {
  return v.toFixed(digits);
}

/** Metric value with ~3–4 significant digits. */
export function formatValue(v: number | null | undefined): string {
  if (v === null || v === undefined || !Number.isFinite(v)) return "–";
  const a = Math.abs(v);
  if (a === 0) return "0";
  if (a >= 1e6) return v.toExponential(2);
  if (a < 0.01) return v.toExponential(1);
  if (a < 10) return v.toFixed(2);
  if (a < 100) return v.toFixed(1);
  return v.toFixed(0);
}

/** CV as a percentage: "3.2%", "48%", "1.2k%". */
export function formatCv(cv: number | null | undefined): string {
  if (cv === null || cv === undefined || Number.isNaN(cv)) return "–";
  if (!Number.isFinite(cv)) return "∞";
  const p = cv * 100;
  if (p < 10) return `${p.toFixed(1)}%`;
  if (p < 1000) return `${p.toFixed(0)}%`;
  return `${(p / 1000).toFixed(1)}k%`;
}

export type CvClass = "ok" | "rough" | "noise" | "na";

export interface CvVerdict {
  cls: CvClass;
  /** Tooltip text explaining the verdict. */
  reason: string;
}

export const CV_OK = 0.1;
export const CV_ROUGH = 0.25;

/**
 * Trust badge for a per-pass metric: < 10% ok, 10–25% rough, > 25% noise; also noise when the pass median
 * duration is shorter than two sample intervals (the metric is then mostly neighbouring work).
 */
export function classifyCv(
  cv: number | null | undefined,
  passMedianNs: number | null | undefined,
  sampleIntervalNs: number | null | undefined,
): CvVerdict {
  if (
    sampleIntervalNs !== null &&
    sampleIntervalNs !== undefined &&
    sampleIntervalNs > 0 &&
    passMedianNs !== null &&
    passMedianNs !== undefined &&
    Number.isFinite(passMedianNs) &&
    passMedianNs < 2 * sampleIntervalNs
  ) {
    return {
      cls: "noise",
      reason: `Pass median ${formatDuration(passMedianNs)} < 2 × sample interval (${formatDuration(sampleIntervalNs)}): value is dominated by neighbouring work`,
    };
  }
  if (cv === null || cv === undefined || Number.isNaN(cv)) return { cls: "na", reason: "Not enough values" };
  if (cv < CV_OK) return { cls: "ok", reason: `CV ${formatCv(cv)} < 10%: stable across frames` };
  if (cv <= CV_ROUGH) return { cls: "rough", reason: `CV ${formatCv(cv)} between 10% and 25%: compare with care` };
  return { cls: "noise", reason: `CV ${formatCv(cv)} > 25%: frame-to-frame noise dominates` };
}

export function formatFrameRange(range: [number, number] | null, frameCount: number): string {
  if (!range) return frameCount > 0 ? `all ${frameCount} frames` : "whole trace";
  const [a, b] = range;
  return a === b ? `frame ${a}` : `frames ${a}–${b} (${b - a + 1})`;
}

/** Split a command line into arguments; double quotes group, backslash-quote escapes a quote. */
export function parseArgs(line: string): string[] {
  const out: string[] = [];
  let cur = "";
  let inQ = false;
  let has = false;
  for (let i = 0; i < line.length; i++) {
    const c = line[i];
    if (c === "\\" && line[i + 1] === '"') {
      cur += '"';
      has = true;
      i++;
    } else if (c === '"') {
      inQ = !inQ;
      has = true;
    } else if (!inQ && /\s/.test(c)) {
      if (has) out.push(cur);
      cur = "";
      has = false;
    } else {
      cur += c;
      has = true;
    }
  }
  if (has) out.push(cur);
  return out;
}

/** File name without directory and last extension. */
export function fileStem(path: string): string {
  const base = path.split(/[\\/]/).pop() ?? path;
  const dot = base.lastIndexOf(".");
  return dot > 0 ? base.slice(0, dot) : base;
}

export function formatBandwidth(mb: number | null | undefined): string {
  if (mb === null || mb === undefined) return "–";
  return `${mb.toLocaleString("en-US")} MB/s`;
}

export function formatCount(n: number): string {
  return n.toLocaleString("en-US");
}
