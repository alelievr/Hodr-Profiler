// WGSL for the WebGPU backend. Instance layouts: see instances.ts.

import { COLORS, K, TIME_SPLIT } from "./instances.ts";
import { DIM_FACTOR, HIGHLIGHT_MIX } from "./color.ts";

const f = (v: number) => v.toFixed(6);
const v3 = (c: readonly number[]) => `vec3f(${f(c[0])}, ${f(c[1])}, ${f(c[2])})`;

const COMMON = /* wgsl */ `
struct U {
  viewHi: i32, viewLo: f32, scale: f32, dpr: f32,
  plotX: f32, plotY: f32, plotW: f32, plotH: f32,
  canvasW: f32, canvasH: f32, scrollY: f32, highlight: u32,
  hasHighlight: u32, selected: u32, hasSelected: u32, hlRange: u32,
  // row of the highlighted range (0xffffffff = none): that row is dimmed except the range itself
  hlRow: u32, _p0: u32, _p1: u32, _p2: u32,
};
@group(0) @binding(0) var<uniform> u: U;
// per row: y (content coords, device px), height
@group(0) @binding(1) var<storage, read> rows: array<vec2f>;

// x in device px relative to the plot's left edge. hi parts are subtracted as integers (exact), so precision
// only depends on the distance to the view start, not on the absolute time.
fn timeX(hi: i32, lo: f32) -> f32 {
  return (f32(hi - u.viewHi) * ${TIME_SPLIT}.0 + (lo - u.viewLo)) * u.scale;
}
fn toClip(p: vec2f) -> vec4f {
  return vec4f(p.x / u.canvasW * 2.0 - 1.0, 1.0 - p.y / u.canvasH * 2.0, 0.0, 1.0);
}
// quad corner for vertex 0..5 (two triangles): x bits 0b110010, y bits 0b101100
fn corner(vi: u32) -> vec2f {
  return vec2f(f32((0x32u >> vi) & 1u), f32((0x2Cu >> vi) & 1u));
}
const CULLED = vec4f(0.0, 0.0, 2.0, 1.0); // z > 1: clipped
`;

export const RECT_WGSL = /* wgsl */ `
${COMMON}
struct Rect { hi: i32, lo: f32, dur: f32, color: u32, rowKind: u32, yr: u32, passKey: u32, id: u32 };
@group(0) @binding(2) var<storage, read> rects: array<Rect>;

struct VOut {
  @builtin(position) pos: vec4f,
  @location(0) color: vec4f,
  @location(1) local: vec2f,
  @location(2) @interpolate(flat) size: vec2f,
  @location(3) @interpolate(flat) kind: u32,
};

@vertex fn vs(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> VOut {
  var o: VOut;
  let r = rects[ii];
  let kind = (r.rowKind >> 16u) & 0xffu;
  let row = r.rowKind & 0xffffu;
  let x0 = timeX(r.hi, r.lo);
  let wTrue = r.dur * u.scale;
  // sub-pixel rects stay visible: at least one device pixel wide
  let x1 = x0 + max(wTrue, 1.0);
  var y0: f32;
  var y1: f32;
  if (row == 0xffffu) {
    y0 = u.plotY;
    y1 = u.plotY + u.plotH;
  } else {
    let rr = rows[row];
    if (rr.y <= 0.0) {
      // toggled-off sub-row
      o.pos = CULLED;
      return o;
    }
    let top = u.plotY + rr.x - u.scrollY;
    let yr = unpack2x16unorm(r.yr);
    y0 = floor(top + yr.x * rr.y + 0.5);
    y1 = max(floor(top + yr.y * rr.y + 0.5), y0 + 1.0);
  }
  if (x1 < 0.0 || x0 > u.plotW || y1 < u.plotY || y0 > u.plotY + u.plotH) {
    o.pos = CULLED;
    return o;
  }
  let c = corner(vi);
  // clamp to the plot (+ margin) so huge zoom factors never produce huge coordinates
  let cx0 = max(x0, -4.0);
  let cx1 = min(x1, u.plotW + 4.0);
  let p = vec2f(mix(cx0, cx1, c.x) + u.plotX, mix(y0, y1, c.y));
  o.pos = toClip(p);
  o.local = vec2f(p.x - (x0 + u.plotX), p.y - y0);
  o.size = vec2f(wTrue, y1 - y0);
  o.kind = kind;

  var col = unpack4x8unorm(r.color);
  if (kind == ${K.action}u) {
    if (u.hasHighlight != 0u) {
      if (r.passKey == u.highlight) {
        col = vec4f(mix(col.rgb, vec3f(1.0), ${f(HIGHLIGHT_MIX)}), col.a);
      } else {
        col = vec4f(col.rgb * ${f(DIM_FACTOR)}, col.a);
      }
    }
    if (u.hasSelected != 0u && r.id == u.selected) {
      col = vec4f(mix(col.rgb, vec3f(1.0), 0.55), 1.0);
    }
  } else if (kind == ${K.range}u || kind == ${K.rangeUnnamed}u) {
    if (row == u.hlRow) {
      if (r.id == u.hlRange) {
        col = vec4f(mix(col.rgb, vec3f(1.0), 0.3), 1.0);
      } else {
        col = vec4f(col.rgb * ${f(DIM_FACTOR)}, col.a);
      }
    }
  } else if (kind == ${K.frameBand}u) {
    col.a = col.a * smoothstep(3.0 * u.dpr, 8.0 * u.dpr, wTrue);
  } else if (kind == ${K.frameLane}u) {
    col = vec4f(mix(${v3(COLORS.frameLaneMean)}, col.rgb, smoothstep(2.0 * u.dpr, 6.0 * u.dpr, wTrue)), col.a);
  }
  o.color = col;
  return o;
}

@fragment fn fs(in: VOut) -> @location(0) vec4f {
  var c = in.color;
  if (in.kind == ${K.hatch}u) {
    let d = (in.pos.x + in.pos.y) / u.dpr;
    let m = d - 9.0 * floor(d / 9.0);
    c.a = select(0.07, 0.42, m < 2.5);
  } else if (in.kind <= ${K.frameLane}u || in.kind == ${K.range}u || in.kind == ${K.rangeUnnamed}u) {
    if (in.kind == ${K.rangeUnnamed}u) {
      // unnamed pipeline handle: dark diagonal stripes
      let d = (in.pos.x - in.pos.y) / u.dpr;
      if (d - 6.0 * floor(d / 6.0) < 2.0) {
        c = vec4f(c.rgb * 0.62, c.a);
      }
    }
    // 1 px darker left edge separates adjacent rects of the same colour
    if (in.size.x > 4.0 * u.dpr && in.local.x < u.dpr) {
      c = vec4f(c.rgb * 0.55, c.a);
    }
  }
  return vec4f(c.rgb * c.a, c.a);
}
`;

export const LINE_WGSL = /* wgsl */ `
${COMMON}
struct Line { hi: i32, lo: f32, dt: f32, v0: f32, v1: f32, color: u32, row: u32, _pad: u32 };
@group(0) @binding(2) var<storage, read> lines: array<Line>;

struct VOut {
  @builtin(position) pos: vec4f,
  @location(0) color: vec4f,
};

@vertex fn vs(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> VOut {
  var o: VOut;
  let l = lines[ii];
  let rr = rows[l.row];
  let top = u.plotY + rr.x - u.scrollY;
  let xa = timeX(l.hi, l.lo);
  let xb = xa + l.dt * u.scale;
  if (xb < -8.0 || xa > u.plotW + 8.0 || top + rr.y < u.plotY || top > u.plotY + u.plotH) {
    o.pos = CULLED;
    return o;
  }
  let pa = vec2f(clamp(xa, -64.0, u.plotW + 64.0) + u.plotX, top + (1.0 - l.v0) * rr.y);
  let pb = vec2f(clamp(xb, -64.0, u.plotW + 64.0) + u.plotX, top + (1.0 - l.v1) * rr.y);
  let d = pb - pa;
  let len = length(d);
  let dir = select(vec2f(1.0, 0.0), d / max(len, 1e-6), len > 1e-4);
  let n = vec2f(-dir.y, dir.x);
  let hw = 0.75 * u.dpr;
  let c = corner(vi);
  let p = mix(pa - dir * hw * 0.5, pb + dir * hw * 0.5, c.x) + n * (c.y * 2.0 - 1.0) * hw;
  o.pos = toClip(p);
  o.color = unpack4x8unorm(l.color);
  return o;
}

@fragment fn fs(in: VOut) -> @location(0) vec4f {
  return vec4f(in.color.rgb * in.color.a, in.color.a);
}
`;

/** Category draw kinds (CatDesc.kind). */
export const CK = { lines: 0, stack: 1, argmax: 2, max: 3, bars: 4 } as const;

// Category lanes, read straight from the uploaded envelope (no CPU tessellation). One draw per row with a
// 64-byte CatDesc (dynamic uniform offset). Envelope: f32 [(b·S + s)·3 + {min, mean, max}], NaN = no data.
// Series table: vec4u(series index, rgba8, bitcast(1/maxValue), 0). Instances:
//   lines  2·n·B (series-major: bands of every series, then mean-line segments b → b+1)
//   stack  n·B (series-major), tops computed by summing the row's series in the vertex shader
//   argmax / max  B
//   bars   records × T (firstInstance = first visible record · T), record = 4 + ceil(T/2) words:
//          hi i32, lo f32, dur f32, hatched << 24, then T unorm16 stack tops (cumulative, normalised)
export const CAT_WGSL = /* wgsl */ `
${COMMON}
struct D {
  t0Hi: i32, t0Lo: f32, bdur: f32, buckets: u32,
  S: u32, tabOff: u32, n: u32, row: u32,
  kind: u32, flags: u32, invMax: f32, words: u32,
  y0: f32, y1: f32, _p0: u32, _p1: u32,
};
@group(1) @binding(0) var<uniform> d: D;
@group(1) @binding(1) var<storage, read> env: array<u32>;
@group(1) @binding(2) var<storage, read> tab: array<vec4u>;

struct VOut {
  @builtin(position) pos: vec4f,
  @location(0) color: vec4f,
  @location(1) @interpolate(flat) hatch: u32,
};

fn isNum(bits: u32) -> bool { return (bits & 0x7f800000u) != 0x7f800000u; }
// mean (k = 1) / min (0) / max (2) of bucket b, series s; returns -1e30 when missing
fn ev(b: u32, s: u32, k: u32) -> f32 {
  let bits = env[(b * d.S + s) * 3u + k];
  return select(-1e30, bitcast<f32>(bits), isNum(bits));
}
fn heatRamp(v: f32) -> vec3f {
  let x = clamp(v, 0.0, 1.0) * 4.0;
  let c0 = vec3f(0.1, 0.12, 0.22);
  let c1 = vec3f(0.24, 0.2, 0.52);
  let c2 = vec3f(0.62, 0.26, 0.58);
  let c3 = vec3f(0.95, 0.47, 0.32);
  let c4 = vec3f(1.0, 0.86, 0.5);
  if (x < 1.0) { return mix(c0, c1, x); }
  if (x < 2.0) { return mix(c1, c2, x - 1.0); }
  if (x < 3.0) { return mix(c2, c3, x - 2.0); }
  return mix(c3, c4, x - 3.0);
}

@vertex fn vs(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> VOut {
  var o: VOut;
  o.pos = CULLED;
  o.hatch = 0u;
  let rr = rows[d.row];
  if (rr.y <= 0.0) { return o; }
  let top = u.plotY + rr.x - u.scrollY;
  let ya = top + d.y0 * rr.y;
  let yb = top + d.y1 * rr.y;
  let hh = yb - ya;
  let c = corner(vi);
  var x0: f32;
  var x1: f32;
  var v0: f32;
  var v1: f32;
  var col: vec4f;

  if (d.kind == ${CK.bars}u) {
    let T = d.n;
    let rec = ii / T;
    let k = ii - rec * T;
    let base = rec * d.words;
    let hi = bitcast<i32>(env[base]);
    let lo = bitcast<f32>(env[base + 1u]);
    let dur = bitcast<f32>(env[base + 2u]);
    let pk = env[base + 4u + k / 2u];
    let top1 = f32((pk >> ((k & 1u) * 16u)) & 0xffffu) / 65535.0;
    var top0 = 0.0;
    if (k > 0u) {
      let pk0 = env[base + 4u + (k - 1u) / 2u];
      top0 = f32((pk0 >> (((k - 1u) & 1u) * 16u)) & 0xffffu) / 65535.0;
    }
    if (top1 <= top0) { return o; }
    x0 = timeX(hi, lo);
    x1 = x0 + max(dur * u.scale, 1.0);
    v0 = top0;
    v1 = top1;
    col = unpack4x8unorm(tab[d.tabOff + k].y);
    o.hatch = env[base + 3u] >> 24u;
  } else {
    let B = d.buckets;
    let xs = timeX(d.t0Hi, d.t0Lo);
    let w = d.bdur * u.scale;
    if (d.kind == ${CK.lines}u) {
      let nb = d.n * B;
      let isLine = ii >= nb;
      let j = select(ii, ii - nb, isLine);
      let k = j / B;
      let b = j - k * B;
      let t = tab[d.tabOff + k];
      let s = t.x;
      let rgb = unpack4x8unorm(t.y).rgb;
      if (isLine) {
        if (b + 1u >= B) { return o; }
        let m0 = ev(b, s, 1u);
        let m1 = ev(b + 1u, s, 1u);
        if (m0 < -1e29 || m1 < -1e29) { return o; }
        let xa = xs + (f32(b) + 0.5) * w;
        let xb = xa + w;
        if (xb < -8.0 || xa > u.plotW + 8.0) { return o; }
        let pa = vec2f(clamp(xa, -64.0, u.plotW + 64.0) + u.plotX, yb - clamp(m0 * d.invMax, 0.0, 1.0) * hh);
        let pb = vec2f(clamp(xb, -64.0, u.plotW + 64.0) + u.plotX, yb - clamp(m1 * d.invMax, 0.0, 1.0) * hh);
        let dd = pb - pa;
        let len = length(dd);
        let dir = select(vec2f(1.0, 0.0), dd / max(len, 1e-6), len > 1e-4);
        let nrm = vec2f(-dir.y, dir.x);
        let hw = 0.75 * u.dpr;
        let p = mix(pa - dir * hw * 0.5, pb + dir * hw * 0.5, c.x) + nrm * (c.y * 2.0 - 1.0) * hw;
        o.pos = toClip(p);
        o.color = vec4f(rgb, 1.0);
        return o;
      }
      let lo = ev(b, s, 0u);
      let hi = ev(b, s, 2u);
      if (lo < -1e29 || hi < -1e29) { return o; }
      x0 = xs + f32(b) * w;
      x1 = x0 + w;
      v0 = clamp(lo * d.invMax, 0.0, 1.0);
      v1 = clamp(hi * d.invMax, 0.0, 1.0);
      // keep flat bands visible (≥ 1 px)
      if ((v1 - v0) * hh < u.dpr) { v1 = v0 + u.dpr / max(hh, 1.0); }
      col = vec4f(rgb, 0.3);
    } else if (d.kind == ${CK.stack}u) {
      let k = ii / B;
      let b = ii - k * B;
      var total = 0.0;
      var below = 0.0;
      var mine = 0.0;
      var hasAny = false;
      for (var q = 0u; q < d.n; q++) {
        let m = ev(b, tab[d.tabOff + q].x, 1u);
        if (m > -1e29) { hasAny = true; }
        let v = max(m, 0.0);
        total += v;
        if (q < k) { below += v; }
        if (q == k) { mine = v; }
      }
      if (!hasAny || mine <= 0.0) { return o; }
      let sc = select(d.invMax, 1.0 / max(total, 1e-30), (d.flags & 1u) != 0u);
      v0 = min(below * sc, 1.0);
      v1 = min((below + mine) * sc, 1.0);
      if (v1 <= v0) { return o; }
      x0 = xs + f32(b) * w;
      x1 = x0 + w;
      col = vec4f(unpack4x8unorm(tab[d.tabOff + k].y).rgb, 1.0);
    } else {
      // argmax / max heat strip
      let b = ii;
      var best = -1e30;
      var bestK = 0xffffffffu;
      var total = 0.0;
      let norm = (d.flags & 1u) != 0u;
      for (var q = 0u; q < d.n; q++) {
        let t = tab[d.tabOff + q];
        let m = ev(b, t.x, 1u);
        if (m < -1e29) { continue; }
        total += max(m, 0.0);
        let v = select(m * bitcast<f32>(t.z), m, norm);
        if (v > best) { best = v; bestK = q; }
      }
      if (bestK == 0xffffffffu) { return o; }
      x0 = xs + f32(b) * w;
      x1 = x0 + w;
      v0 = 0.0;
      v1 = 1.0;
      if (d.kind == ${CK.max}u) {
        col = vec4f(heatRamp(best), 1.0);
      } else {
        let mbest = ev(b, tab[d.tabOff + bestK].x, 1u);
        var val = select(clamp(best, 0.0, 1.0), max(mbest, 0.0) / max(total, 1e-30), norm);
        if ((d.flags & 2u) != 0u) { val = clamp(total * d.invMax, 0.0, 1.0); }
        let rgb = unpack4x8unorm(tab[d.tabOff + bestK].y).rgb;
        col = vec4f(mix(${v3(COLORS.background)}, rgb, 0.3 + 0.7 * val), 1.0);
      }
    }
  }
  if (x1 < 0.0 || x0 > u.plotW) { return o; }
  let cx0 = max(x0, -4.0);
  let cx1 = min(x1, u.plotW + 4.0);
  let y0 = yb - v1 * hh;
  let y1 = yb - v0 * hh;
  let p = vec2f(mix(cx0, cx1, c.x) + u.plotX, mix(y0, y1, c.y));
  o.pos = toClip(p);
  o.color = col;
  return o;
}

@fragment fn fs(in: VOut) -> @location(0) vec4f {
  var c = in.color;
  if (in.hatch != 0u) {
    // low-confidence stall bar: dark diagonal stripes
    let dd = (in.pos.x - in.pos.y) / u.dpr;
    if (dd - 6.0 * floor(dd / 6.0) < 2.5) {
      c = vec4f(c.rgb * 0.45, c.a);
    }
  }
  return vec4f(c.rgb * c.a, c.a);
}
`;
