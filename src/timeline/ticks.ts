// Time axis ticks and duration formatting (pure, node-testable).

export interface Ticks {
  /** Step between major ticks, ns (1, 2 or 5 × 10^k). */
  step: number;
  /** Tick times, ns, ascending, inside [start, end]. */
  ticks: number[];
  /** Unit chosen for the labels. */
  unit: TimeUnit;
  /** Decimals for the labels in that unit. */
  decimals: number;
}

export interface TimeUnit {
  name: "ns" | "µs" | "ms" | "s";
  ns: number;
}

const UNITS: TimeUnit[] = [
  { name: "ns", ns: 1 },
  { name: "µs", ns: 1e3 },
  { name: "ms", ns: 1e6 },
  { name: "s", ns: 1e9 },
];

/** Smallest 1/2/5 × 10^k step ≥ raw. */
export function niceStep(raw: number): number {
  if (!(raw > 0) || !isFinite(raw)) return 1;
  const p = Math.pow(10, Math.floor(Math.log10(raw)));
  const m = raw / p;
  const k = m <= 1 + 1e-9 ? 1 : m <= 2 + 1e-9 ? 2 : m <= 5 + 1e-9 ? 5 : 10;
  return k * p;
}

/** Unit for a given step: the largest unit with step ≥ 1 unit (so labels need few decimals). */
export function unitForStep(step: number): TimeUnit {
  let u = UNITS[0];
  for (const c of UNITS) if (step >= c.ns * 0.999) u = c;
  return u;
}

export function decimalsFor(step: number, unit: TimeUnit): number {
  const s = step / unit.ns;
  if (s >= 1) return 0;
  return Math.min(9, Math.max(0, Math.ceil(-Math.log10(s) - 1e-9)));
}

/**
 * Ticks for [start, end] drawn over widthPx, with labels at least minSpacingPx apart.
 * Steps never go below 1 ns. At most ~widthPx/minSpacingPx + 2 ticks.
 */
export function generateTicks(start: number, end: number, widthPx: number, minSpacingPx = 100): Ticks {
  const span = Math.max(end - start, 1e-9);
  const maxTicks = Math.max(1, Math.floor(widthPx / minSpacingPx));
  const step = Math.max(1, niceStep(span / maxTicks));
  const unit = unitForStep(step);
  const decimals = decimalsFor(step, unit);
  const ticks: number[] = [];
  const first = Math.ceil(start / step) * step;
  for (let t = first, i = 0; t <= end && i < 1000; i++, t = first + i * step) ticks.push(t);
  return { step, ticks, unit, decimals };
}

export function formatTick(t: number, tk: Ticks): string {
  const v = t / tk.unit.ns;
  // avoid "-0"
  const s = (Math.abs(v) < 1e-12 ? 0 : v).toFixed(tk.decimals);
  return `${s} ${tk.unit.name}`;
}

/** Human duration with 3 significant digits: 850 ns, 12.3 µs, 1.25 ms, 2.50 s. */
export function formatDuration(ns: number): string {
  const a = Math.abs(ns);
  let u = UNITS[0];
  for (const c of UNITS) if (a >= c.ns) u = c;
  const v = ns / u.ns;
  const av = Math.abs(v);
  const d = u.ns === 1 ? 0 : av >= 100 ? 0 : av >= 10 ? 1 : 2;
  return `${v.toFixed(d)} ${u.name}`;
}

/** Compact metric value: 3 significant digits, k/M suffixes. */
export function formatValue(v: number): string {
  const a = Math.abs(v);
  if (a >= 1e9) return `${(v / 1e9).toPrecision(3)}G`;
  if (a >= 1e6) return `${(v / 1e6).toPrecision(3)}M`;
  if (a >= 1e4) return `${(v / 1e3).toPrecision(3)}k`;
  if (a >= 100 || a === 0) return `${Math.round(v)}`;
  return `${Number(v.toPrecision(3))}`;
}

/** Absolute time with a resolution of about `res` ns: "12.0175 s", "843.21 ms", "51.3 µs". */
export function formatTime(t: number, res: number): string {
  const a = Math.abs(t);
  const unit = a >= 1e9 ? 1e9 : a >= 1e6 ? 1e6 : a >= 1e3 ? 1e3 : 1;
  const name = unit === 1e9 ? "s" : unit === 1e6 ? "ms" : unit === 1e3 ? "µs" : "ns";
  const d = Math.max(0, Math.min(6, Math.ceil(Math.log10(unit / Math.max(res, 1e-3)))));
  return `${(t / unit).toFixed(d)} ${name}`;
}
