// Colour helpers (pure, dependency-free; node-testable).
// Pass colours come from a stable integer hash mapped onto an OKLCH ring, so every pass keeps its colour
// across traces and sessions, and all colours share a similar perceived lightness on the dark theme.

export type RGB = [number, number, number];

/** 32-bit integer hash (lowbias32). Stable across runs and platforms. */
export function hash32(x: number): number {
  x = x >>> 0;
  x ^= x >>> 16;
  x = Math.imul(x, 0x7feb352d);
  x ^= x >>> 15;
  x = Math.imul(x, 0x846ca68b);
  x ^= x >>> 16;
  return x >>> 0;
}

/** FNV-1a over UTF-16 code units, finalised with hash32. */
export function hashString(s: string): number {
  let h = 0x811c9dc5;
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 0x01000193);
  }
  return hash32(h);
}

const gammaEncode = (c: number): number => {
  const v = c <= 0.0031308 ? 12.92 * c : 1.055 * Math.pow(c, 1 / 2.4) - 0.055;
  return v < 0 ? 0 : v > 1 ? 1 : v;
};

/** OKLCH (L 0..1, C ~0..0.3, hue in degrees) → gamma-encoded sRGB in 0..1, clamped. */
export function oklchToSrgb(L: number, C: number, hueDeg: number): RGB {
  const h = (hueDeg * Math.PI) / 180;
  const a = C * Math.cos(h);
  const b = C * Math.sin(h);
  const l_ = L + 0.3963377774 * a + 0.2158037573 * b;
  const m_ = L - 0.1055613458 * a - 0.0638541728 * b;
  const s_ = L - 0.0894841775 * a - 1.291485548 * b;
  const l = l_ * l_ * l_;
  const m = m_ * m_ * m_;
  const s = s_ * s_ * s_;
  return [
    gammaEncode(4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s),
    gammaEncode(-1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s),
    gammaEncode(-0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s),
  ];
}

const PASS_L = [0.66, 0.72, 0.78];
const PASS_C = [0.1, 0.13];

/** Stable, pleasant colour for a pass key (dark theme: mid-light, moderate chroma). */
export function passColor(passKey: number): RGB {
  const h = hash32((passKey ^ 0x9e3779b9) >>> 0);
  const hue = ((h & 0xffff) / 65536) * 360;
  const L = PASS_L[(h >>> 16) % 3];
  const C = PASS_C[(h >>> 20) & 1];
  return oklchToSrgb(L, C, hue);
}

/** Muted colour for debug markers (by name), so actions stay the focus. */
export function markerColor(name: string): RGB {
  const h = hashString(name);
  return oklchToSrgb(0.5, 0.05, ((h & 0xffff) / 65536) * 360);
}

/** Distinct lane colours (index-based, not hashed: lanes are few and adjacent). */
export const LANE_COLORS: RGB[] = [
  [0.36, 0.78, 0.86],
  [0.95, 0.72, 0.33],
  [0.69, 0.56, 0.95],
  [0.47, 0.84, 0.5],
  [0.96, 0.5, 0.6],
  [0.4, 0.62, 0.98],
  [0.88, 0.86, 0.42],
  [0.9, 0.58, 0.85],
];

const SHADER_L = [0.74, 0.62, 0.84];

/**
 * Colour of the rank-th shader of a trace ("Shaders in flight"; rank = position in shader index order, so it is
 * stable for a trace): golden-angle hues on the OKLCH ring with three lightness steps, so neighbours in the
 * stack differ in hue and lightness and stay readable on the dark theme.
 */
export function shaderColor(rank: number): RGB {
  const r = Math.max(0, Math.floor(rank));
  return oklchToSrgb(SHADER_L[r % 3], 0.14, (25 + r * 137.508) % 360);
}

/** 0..1 RGB → "#rrggbb". */
export function rgbHex(c: RGB): string {
  const q = (v: number) => Math.round(Math.max(0, Math.min(1, v)) * 255).toString(16).padStart(2, "0");
  return `#${q(c[0])}${q(c[1])}${q(c[2])}`;
}

/** Pack 0..1 floats into a u32 laid out for WGSL unpack4x8unorm (x = low byte). */
export function packRGBA(r: number, g: number, b: number, a: number): number {
  const q = (v: number) => Math.max(0, Math.min(255, Math.round(v * 255)));
  return (q(r) | (q(g) << 8) | (q(b) << 16) | (q(a) << 24)) >>> 0;
}

export function unpackRGBA(v: number): [number, number, number, number] {
  return [(v & 255) / 255, ((v >>> 8) & 255) / 255, ((v >>> 16) & 255) / 255, ((v >>> 24) & 255) / 255];
}

export function css(c: RGB, a = 1): string {
  const q = (v: number) => Math.round(v * 255);
  return a >= 1 ? `rgb(${q(c[0])},${q(c[1])},${q(c[2])})` : `rgba(${q(c[0])},${q(c[1])},${q(c[2])},${a})`;
}

/** Mix towards white by k (0..1). */
export function brighten(c: RGB, k: number): RGB {
  return [c[0] + (1 - c[0]) * k, c[1] + (1 - c[1]) * k, c[2] + (1 - c[2]) * k];
}

export function scaleRGB(c: RGB, k: number): RGB {
  return [c[0] * k, c[1] * k, c[2] * k];
}

/** Highlight factors shared by the WebGPU shader and the Canvas2D fallback. */
export const HIGHLIGHT_MIX = 0.35;
export const DIM_FACTOR = 0.3;

// ------------------------------------------------------------------------------------------ queue ranges

/** Named pipelines: stable colour from the debug name (same pipeline → same colour in every frame/trace). */
export function pipelineColor(name: string): RGB {
  const h = hashString(name);
  const hue = ((h & 0xffff) / 65536) * 360;
  return oklchToSrgb(PIPE_L[(h >>> 16) % 2], 0.115, hue);
}
const PIPE_L = [0.7, 0.76];

/** Unnamed pipeline handles: desaturated and darker (drawn hatched), still hashed so neighbours differ. */
export function unnamedPipelineColor(name: string): RGB {
  const h = hashString(name);
  return oklchToSrgb(0.46, 0.025, ((h & 0xffff) / 65536) * 360);
}

export const RANGE_COLORS = {
  submit: [0.39, 0.47, 0.6] as RGB,
  commandBuffer: [0.33, 0.41, 0.52] as RGB,
  barrier: [0.9, 0.64, 0.2] as RGB,
  sync: [0.55, 0.5, 0.62] as RGB,
};
