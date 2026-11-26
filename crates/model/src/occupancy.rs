//! "Shaders in flight" (roadmap item 3): per-shader warp occupancy over time, from Nsight's "Per Shader
//! Warp Occupancy" metrics (one PM metric per shader of the trace, named by entry point + hash). GPU Trace
//! has no per-SM data, so this is the closest to an "SM map": which shaders are resident on the GPU at a
//! time and how much of its warp slots each holds. See docs/FEATURE3_PASS_BREAKDOWN.md "Shaders in flight".

use serde::{Deserialize, Serialize};

use crate::{MetricKey, ShaderHotspots, ShaderStalls, StallScale, pack_category_envelope};

/// Metric catalog `category` of the per-shader occupancy metrics.
pub const SHADER_OCCUPANCY_CATEGORY: &str = "Per Shader Warp Occupancy";
/// Counter id fragment of a per-shader occupancy metric: `…tpc__warps_active_shader_node_device-<D>-shader-<N>.…`.
pub const SHADER_OCCUPANCY_ID: &str = "warps_active_shader_node_device-";
/// Timeline category id of "Shaders in flight" (`CategoryDef::lanes_from_shaders`).
pub const SHADERS_CATEGORY: &str = "shaders";
/// Sub-metric name of the share of warp slots ("Occupancy %" = average resident warps of the shader per SM /
/// the SM's warp slots).
pub const OCCUPANCY_PCT_SUB: &str = "Occupancy %";

/// `(device index, shader index)` of a per-shader occupancy counter id
/// (`GPUTrace.PCSampler.tpc__warps_active_shader_node_device-0-shader-20.avg.per_cycle_elapsed` → `(0, 20)`).
/// The shader index is the device's shader catalog index (`ShaderInfo::index`).
pub fn parse_shader_occupancy_id(full_id: &str) -> Option<(u32, u32)> {
    let rest = &full_id[full_id.find(SHADER_OCCUPANCY_ID)? + SHADER_OCCUPANCY_ID.len()..];
    let (dev, rest) = rest.split_once("-shader-")?;
    let digits: &str = &rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())];
    Some((dev.parse().ok()?, digits.parse().ok()?))
}

/// Entry point of a per-shader occupancy metric name: the trailing `_0x<hex>` hash (and a
/// " (Occupancy %)" sub-metric suffix) removed. "gather_far_0xfaa5e3917b3fc3e4" → "gather_far";
/// "Internal Function" stays as it is.
pub fn shader_entry_name(metric_name: &str) -> &str {
    let n = metric_name.trim();
    let n = n.strip_suffix(" (Occupancy %)").unwrap_or(n).trim_end();
    match n.rfind("_0x") {
        Some(i) if i > 0 && n.len() > i + 3 && n[i + 3..].bytes().all(|b| b.is_ascii_hexdigit()) => &n[..i],
        _ => n,
    }
}

/// A per-shader occupancy metric resolved from a trace's metric catalog (analysis job).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShaderOccupancyMetric {
    /// Shader catalog index (`ShaderInfo::index`) on `device_index`.
    pub shader_index: u32,
    pub device_index: u32,
    /// Catalog name: entry point + hash, e.g. "gather_far_0xfaa5e3917b3fc3e4".
    pub name: String,
    /// The "Occupancy %" sub-metric (% of the SM's warp slots held by the shader's warps).
    pub key: MetricKey,
    pub full_id: String,
    /// Warp slots per SM: the "Avg Warps" sub-metric's catalog `max_value` (48 on Blackwell), else
    /// `MAX_WARPS_PER_SM`.
    pub max_warps: f64,
    /// The catalog's `max_value` of the "Occupancy %" sub-metric: the highest value over the whole trace (0 =
    /// never resident; the analysis skips such shaders without fetching them). `None` when absent.
    pub trace_max_pct: Option<f64>,
}

/// Resolve the per-shader occupancy metrics of a metric catalog (`get_metric_catalog query=metrics`
/// records): every entry whose counter id names a shader node (`category` "Per Shader Warp Occupancy"),
/// its "Occupancy %" sub-metric (sub-metric 1; else the one named so). Sorted by (device, shader).
/// Accessors are passed in so the model crate stays free of a JSON dependency.
pub fn resolve_shader_occupancy<'a, R>(
    records: &'a [R],
    name: impl Fn(&'a R) -> Option<&'a str>,
    subs: impl Fn(&'a R) -> Vec<CatalogSub<'a>>,
    metric_index: impl Fn(&'a R) -> Option<u32>,
) -> Vec<ShaderOccupancyMetric> {
    let mut out: Vec<ShaderOccupancyMetric> = Vec::new();
    for r in records {
        let Some(mi) = metric_index(r) else { continue };
        let subs = subs(r);
        let pct = subs.iter().find(|s| s.name.trim() == OCCUPANCY_PCT_SUB).or_else(|| subs.iter().find(|s| s.index == 1));
        let Some(pct) = pct else { continue };
        let Some((device_index, shader_index)) = parse_shader_occupancy_id(pct.full_id) else { continue };
        let warps = subs.iter().find(|s| s.index != pct.index && s.full_id.contains(".per_cycle_elapsed"));
        let max_warps = warps.and_then(|s| s.max_value).filter(|v| v.is_finite() && *v > 0.0).unwrap_or(crate::MAX_WARPS_PER_SM);
        if out.iter().any(|m| m.device_index == device_index && m.shader_index == shader_index) {
            continue;
        }
        out.push(ShaderOccupancyMetric {
            shader_index,
            device_index,
            name: name(r).unwrap_or("").trim().to_string(),
            key: MetricKey { metric_index: mi, sub_index: pct.index },
            full_id: pct.full_id.to_string(),
            max_warps,
            trace_max_pct: pct.max_value.filter(|v| v.is_finite()),
        });
    }
    out.sort_by_key(|m| (m.device_index, m.shader_index));
    out
}

/// One sub-metric of a catalog record, for [`resolve_shader_occupancy`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CatalogSub<'a> {
    pub index: u32,
    pub name: &'a str,
    pub full_id: &'a str,
    pub max_value: Option<f64>,
}

/// `get_occupancy_shaders`: a shader with occupancy samples stored (resident at some point of the analysed
/// series), for the "Shaders in flight" lanes (one series per shader, in this order = shader index order).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OccupancyShader {
    pub shader_index: u32,
    /// Entry point (hash stripped), e.g. "gather_far".
    pub name: String,
    /// Catalog metric name with the hash, e.g. "gather_far_0xfaa5e3917b3fc3e4".
    pub metric_name: String,
    /// "vertex" | "fragment" | "compute" | … from the shader catalog ("" when unknown).
    pub stage: String,
    pub file: String,
    /// Warp slots per SM (48 on Blackwell): warps per SM = % / 100 × this.
    pub max_warps: f64,
    /// Highest sample stored, % of warp slots.
    pub peak_pct: f64,
}

/// Per-shader occupancy over a time range ([`shaders_in_flight`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShaderInFlight {
    pub shader_index: u32,
    pub name: String,
    pub metric_name: String,
    pub stage: String,
    /// Mean over the covered part of the range, % of the GPU's warp slots (0 where not resident).
    pub mean_pct: f64,
    /// Highest PM sample in the range, % of warp slots.
    pub max_pct: f64,
    /// `mean_pct` as average resident warps per SM (of `max_warps`).
    pub mean_warps: f64,
    /// `max_pct` as warps per SM.
    pub max_warps_per_sm: f64,
    /// Warp slots per SM.
    pub max_warps: f64,
    /// Time with a non-zero sample inside the range, ns.
    pub present_ns: f64,
    /// Mean while resident (Σ value × overlap / `present_ns`), % of warp slots.
    pub mean_pct_while_present: f64,
}

/// `shaders_in_flight`: who held the GPU's warp slots over `[t0, t1)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ShadersInFlight {
    pub t0_ns: f64,
    pub t1_ns: f64,
    /// Part of the range covered by the analysed per-shader series, ns (0 = not analysed).
    pub covered_ns: f64,
    /// Sum of every shader's `mean_pct`: % of the GPU's warp slots in use on average.
    pub total_pct: f64,
    /// Resident shaders, largest `mean_pct` first.
    pub shaders: Vec<ShaderInFlight>,
}

/// One stored (non-zero) occupancy sample: `(shader index, start ns, end ns, % of warp slots)`.
pub type OccupancySample = (u32, f64, f64, f64);

/// Per shader over `[t0, t1)` ∩ `coverage` (the analysed part of the series): Σ value × overlap and the max,
/// and the time present. Zero samples are not stored, so the mean divides by the covered time, not the time
/// with samples. Returns `(covered ns, [(shader, Σ value × overlap, max, present ns)])` sorted by shader.
pub fn occupancy_in_range(rows: &[OccupancySample], coverage: (f64, f64), t0: f64, t1: f64) -> (f64, Vec<(u32, f64, f64, f64)>) {
    let (c0, c1) = (t0.max(coverage.0), t1.min(coverage.1));
    let covered = (c1 - c0).max(0.0);
    let mut acc: Vec<(u32, f64, f64, f64)> = Vec::new();
    if covered <= 0.0 {
        return (0.0, acc);
    }
    for &(sh, s, e, v) in rows {
        let ov = e.min(c1) - s.max(c0);
        if ov <= 0.0 || v <= 0.0 || !v.is_finite() {
            continue;
        }
        let i = match acc.iter().position(|a| a.0 == sh) {
            Some(i) => i,
            None => {
                acc.push((sh, 0.0, 0.0, 0.0));
                acc.len() - 1
            }
        };
        let a = &mut acc[i];
        a.1 += v * ov;
        a.2 = a.2.max(v);
        a.3 += ov;
    }
    acc.sort_by_key(|a| a.0);
    (covered, acc)
}

/// [`ShadersInFlight`] from the stored samples and the shader list (names, stage, warp slots).
pub fn shaders_in_flight(rows: &[OccupancySample], coverage: (f64, f64), t0: f64, t1: f64, shaders: &[OccupancyShader]) -> ShadersInFlight {
    let (covered, acc) = occupancy_in_range(rows, coverage, t0, t1);
    let mut out: Vec<ShaderInFlight> = acc
        .into_iter()
        .filter(|a| a.1 > 0.0)
        .map(|(sh, sum, max, present)| {
            let info = shaders.iter().find(|s| s.shader_index == sh);
            let max_warps = info.map_or(crate::MAX_WARPS_PER_SM, |s| s.max_warps);
            let mean = sum / covered;
            ShaderInFlight {
                shader_index: sh,
                name: info.map_or_else(|| format!("shader {sh}"), |s| s.name.clone()),
                metric_name: info.map_or_else(String::new, |s| s.metric_name.clone()),
                stage: info.map_or_else(String::new, |s| s.stage.clone()),
                mean_pct: mean,
                max_pct: max,
                mean_warps: mean / 100.0 * max_warps,
                max_warps_per_sm: max / 100.0 * max_warps,
                max_warps,
                present_ns: present,
                mean_pct_while_present: if present > 0.0 { sum / present } else { 0.0 },
            }
        })
        .collect();
    out.sort_by(|a, b| b.mean_pct.total_cmp(&a.mean_pct).then(a.shader_index.cmp(&b.shader_index)));
    ShadersInFlight { t0_ns: t0, t1_ns: t1, covered_ns: covered, total_pct: out.iter().map(|s| s.mean_pct).sum(), shaders: out }
}

/// Bytes per lane id after the values of the "shaders" category buffer ([`pack_shader_envelope`]).
pub const SHADER_LANE_ID_BYTES: usize = 4;

/// The "Shaders in flight" envelope over `[t0, t1)` in `buckets` buckets: one lane per shader with a
/// non-zero sample overlapping the range (shader index order). Per bucket and lane: min / mean / max of the
/// shader's % of warp slots, the mean weighted by time over the bucket's covered part (missing samples
/// inside the coverage count as 0, they are the zeros the analysis did not store); NaN outside the
/// coverage. Returns `(lane shader indices, values)` (`values` in `pack_category_envelope` order).
pub fn shader_envelope(rows: &[OccupancySample], coverage: (f64, f64), t0: f64, t1: f64, buckets: u32) -> (Vec<u32>, Vec<f32>) {
    let valid = buckets > 0 && t0.is_finite() && t1.is_finite() && t1 > t0;
    if !valid {
        return (Vec::new(), Vec::new());
    }
    let nb = buckets as usize;
    let w = (t1 - t0) / f64::from(buckets);
    // lanes: shaders with a non-zero sample overlapping [t0, t1) inside the coverage
    let (c0, c1) = (coverage.0.max(t0), coverage.1.min(t1));
    let mut ids: Vec<u32> = rows.iter().filter(|r| r.3 > 0.0 && r.1 < c1 && r.2 > c0).map(|r| r.0).collect();
    ids.sort_unstable();
    ids.dedup();
    let nl = ids.len();
    let mut values = vec![f32::NAN; nb * nl * 3];
    if nl == 0 {
        return (ids, values);
    }
    let max_id = ids.last().copied().unwrap_or(0) as usize;
    let mut lane_of = vec![usize::MAX; max_id + 1];
    for (i, &s) in ids.iter().enumerate() {
        lane_of[s as usize] = i;
    }
    // per cell: Σ value × overlap, Σ overlap (time with samples), max, min
    let mut sw = vec![0.0f64; nb * nl];
    let mut cov = vec![0.0f64; nb * nl];
    let mut mx = vec![f64::NEG_INFINITY; nb * nl];
    let mut mn = vec![f64::INFINITY; nb * nl];
    let last = (nb - 1) as f64;
    for &(sh, s, e, v) in rows {
        let (s, e) = (s.max(c0), e.min(c1));
        if !(e > s) || !(v > 0.0) {
            continue;
        }
        let Some(&lane) = lane_of.get(sh as usize) else { continue };
        if lane == usize::MAX {
            continue;
        }
        let b0 = ((s - t0) / w).floor().clamp(0.0, last) as usize;
        let b1 = ((((e - t0) / w).ceil() - 1.0).clamp(0.0, last) as usize).max(b0);
        for b in b0..=b1 {
            let lo = t0 + b as f64 * w;
            let ov = e.min(lo + w) - s.max(lo);
            if ov <= 0.0 {
                continue;
            }
            let k = b * nl + lane;
            sw[k] += v * ov;
            cov[k] += ov;
            mx[k] = mx[k].max(v);
            mn[k] = mn[k].min(v);
        }
    }
    for b in 0..nb {
        let lo = t0 + b as f64 * w;
        let covered = (lo + w).min(c1) - lo.max(c0);
        if covered <= 0.0 {
            continue;
        }
        for l in 0..nl {
            let k = b * nl + l;
            let o = k * 3;
            if cov[k] <= 0.0 {
                values[o] = 0.0;
                values[o + 1] = 0.0;
                values[o + 2] = 0.0;
                continue;
            }
            // part of the covered bucket without a (non-zero) sample: the shader had 0 % there
            let gap = cov[k] < covered * (1.0 - 1e-9);
            values[o] = if gap { 0.0 } else { mn[k] as f32 };
            values[o + 1] = (sw[k] / covered) as f32;
            values[o + 2] = mx[k] as f32;
        }
    }
    (ids, values)
}

/// Binary layout of `get_category_lanes("shaders")`: the `pack_category_envelope` buffer over the lanes
/// (`CATEGORY_ENVELOPE_HEADER_BYTES` header, then per bucket per lane `f32 min | mean | max`), followed by one
/// `u32` shader index per lane (lane order). `lane_count` = `shader_ids.len()`.
pub fn pack_shader_envelope(shader_ids: &[u32], bucket_count: u32, t0_ns: f64, bucket_ns: f64, values: &[f32]) -> Vec<u8> {
    let mut out = pack_category_envelope(shader_ids.len() as u32, bucket_count, t0_ns, bucket_ns, values);
    out.reserve(shader_ids.len() * SHADER_LANE_ID_BYTES);
    for s in shader_ids {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// `get_shader_breakdown`: one shader (selected in "Shaders in flight") over a frame range: its
/// shader-profiler stalls summed over the stall-analysed actions in range where it has samples (with
/// estimated cycles: the PM stall cycles of those actions × its share of each reason's samples), its
/// occupancy over the range and its stored hot source lines.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShaderBreakdown {
    pub shader_index: u32,
    /// Entry point (hash stripped).
    pub name: String,
    /// Catalog occupancy metric name with the hash ("" when the trace has none).
    pub metric_name: String,
    pub stage: String,
    pub file: String,
    /// `None` when no stall-analysed action in range has samples of this shader.
    pub stalls: Option<ShaderStalls>,
    /// Stall-analysed actions in range with samples of this shader.
    pub actions_analysed: u32,
    /// Some of those actions had no known pipeline (overlapping work may have leaked in).
    pub mixed: bool,
    /// Scale of `StallReason::est_cycles`.
    pub stall_scale: StallScale,
    /// Pass keys of those actions, most samples first.
    pub passes: Vec<u32>,
    /// Occupancy over the frame range's time span (the analysed part); `None` without occupancy data.
    pub occupancy: Option<ShaderInFlight>,
    /// Time span the occupancy covers, ns.
    pub span_ns: Option<(f64, f64)>,
    #[serde(default)]
    pub hotspots: Option<ShaderHotspots>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_counter_ids() {
        assert_eq!(parse_shader_occupancy_id("GPUTrace.PCSampler.tpc__warps_active_shader_node_device-0-shader-20.avg.per_cycle_elapsed"), Some((0, 20)));
        assert_eq!(parse_shader_occupancy_id("GPUTrace.PCSampler.tpc__warps_active_shader_node_device-1-shader-0.avg.pct_of_peak_sustained_elapsed"), Some((1, 0)));
        assert_eq!(parse_shader_occupancy_id("x.tpc__warps_active_shader_node_device-12-shader-345"), Some((12, 345)));
        // the stage-wide "Workgraph Node Warps" metric has no shader index
        assert_eq!(parse_shader_occupancy_id("GPUTrace.PCSampler.tpc__warps_active_shader_node.avg.per_cycle_elapsed"), None);
        assert_eq!(parse_shader_occupancy_id("GPUTrace.PCSampler.tpc__warps_active_shader_node_device-x-shader-1.avg"), None);
        assert_eq!(parse_shader_occupancy_id("GPUTrace.sm__throughput.avg.pct_of_peak_sustained_elapsed"), None);
    }

    #[test]
    fn entry_names() {
        assert_eq!(shader_entry_name("gather_far_0xfaa5e3917b3fc3e4"), "gather_far");
        assert_eq!(shader_entry_name("uber_post_0xb3f824dc10d7bd9f (Occupancy %)"), "uber_post");
        assert_eq!(shader_entry_name("frag_1_0x9663951b8c246e94"), "frag_1");
        assert_eq!(shader_entry_name("Internal Function"), "Internal Function");
        assert_eq!(shader_entry_name("weird_0xnothex"), "weird_0xnothex");
        assert_eq!(shader_entry_name("_0xabc"), "_0xabc");
    }

    #[test]
    fn envelope_counts_missing_samples_as_zero_inside_the_coverage() {
        // shader 20: 60 % over [0, 10), shader 3: 20 % over [5, 10); coverage [0, 20); 4 buckets of 5 over [0, 20)
        let rows = vec![(20, 0.0, 10.0, 60.0), (3, 5.0, 10.0, 20.0), (7, 30.0, 40.0, 50.0)];
        let (ids, v) = shader_envelope(&rows, (0.0, 20.0), 0.0, 20.0, 4);
        assert_eq!(ids, vec![3, 20], "only shaders resident in the range, by index");
        let at = |b: usize, l: usize, k: usize| v[(b * 2 + l) * 3 + k];
        // bucket 0: shader 3 absent (0), shader 20 at 60
        assert_eq!((at(0, 0, 1), at(0, 1, 0), at(0, 1, 1), at(0, 1, 2)), (0.0, 60.0, 60.0, 60.0));
        // bucket 1: both
        assert_eq!((at(1, 0, 1), at(1, 1, 1)), (20.0, 60.0));
        // buckets 2-3: covered, nobody resident
        assert_eq!((at(2, 0, 1), at(3, 1, 2)), (0.0, 0.0));
        // a bucket half covered by a sample: mean over the bucket, min 0
        let (_, v) = shader_envelope(&[(1, 0.0, 5.0, 40.0)], (0.0, 20.0), 0.0, 20.0, 2);
        assert_eq!((v[0], v[1], v[2]), (0.0, 20.0, 40.0));
        // outside the coverage: NaN
        let (ids, v) = shader_envelope(&rows, (0.0, 10.0), 0.0, 20.0, 2);
        assert_eq!(ids, vec![3, 20]);
        assert!(v[6..].iter().all(|x| x.is_nan()));
        assert_eq!(v[4], 60.0); // shader 20 in bucket 0
        // nothing resident / invalid
        assert!(shader_envelope(&rows, (0.0, 20.0), 20.0, 30.0, 2).0.is_empty());
        assert!(shader_envelope(&rows, (0.0, 20.0), 5.0, 5.0, 2).1.is_empty());
    }

    #[test]
    fn packs_lane_ids_after_the_values() {
        let (ids, v) = shader_envelope(&[(20, 0.0, 10.0, 60.0), (3, 0.0, 10.0, 20.0)], (0.0, 10.0), 0.0, 10.0, 1);
        let b = pack_shader_envelope(&ids, 1, 0.0, 10.0, &v);
        assert_eq!(b.len(), crate::CATEGORY_ENVELOPE_HEADER_BYTES + 2 * 12 + 2 * SHADER_LANE_ID_BYTES);
        assert_eq!(u32::from_le_bytes([b[0], b[1], b[2], b[3]]), 2);
        let tail = &b[b.len() - 8..];
        assert_eq!((u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]), u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]])), (3, 20));
    }

    #[test]
    fn in_flight_summary() {
        let shaders = vec![
            OccupancyShader { shader_index: 20, name: "gather_far".into(), metric_name: "gather_far_0x1".into(), stage: "compute".into(), file: String::new(), max_warps: 48.0, peak_pct: 100.0 },
            OccupancyShader { shader_index: 3, name: "prepare".into(), metric_name: "prepare_0x2".into(), stage: "compute".into(), file: String::new(), max_warps: 48.0, peak_pct: 50.0 },
        ];
        let rows = vec![(20, 0.0, 10.0, 75.0), (20, 10.0, 20.0, 25.0), (3, 15.0, 20.0, 50.0)];
        let r = shaders_in_flight(&rows, (0.0, 100.0), 0.0, 20.0, &shaders);
        assert_eq!(r.covered_ns, 20.0);
        assert_eq!(r.shaders.len(), 2);
        let g = &r.shaders[0];
        assert_eq!((g.shader_index, g.name.as_str(), g.mean_pct, g.max_pct, g.present_ns), (20, "gather_far", 50.0, 75.0, 20.0));
        assert_eq!((g.mean_warps, g.max_warps_per_sm), (24.0, 36.0));
        let p = &r.shaders[1];
        assert_eq!((p.mean_pct, p.present_ns, p.mean_pct_while_present), (12.5, 5.0, 50.0));
        assert_eq!(r.total_pct, 62.5);
        // a range past the coverage end: only the covered part counts
        let r = shaders_in_flight(&rows, (0.0, 10.0), 0.0, 20.0, &shaders);
        assert_eq!((r.covered_ns, r.shaders.len(), r.shaders[0].mean_pct), (10.0, 1, 75.0));
        assert_eq!(shaders_in_flight(&rows, (0.0, 0.0), 0.0, 20.0, &shaders).shaders.len(), 0);
    }

    #[test]
    fn resolves_catalog_records() {
        struct R {
            mi: u32,
            name: &'static str,
            subs: Vec<(u32, &'static str, &'static str, Option<f64>)>,
        }
        let recs = vec![
            R { mi: 144, name: "Workgraph Node Warps", subs: vec![(0, "Avg Warps", "GPUTrace.PCSampler.tpc__warps_active_shader_node.avg.per_cycle_elapsed", Some(48.0))] },
            R {
                mi: 342,
                name: "gather_far_0xfaa5e3917b3fc3e4",
                subs: vec![
                    (0, "Avg Warps", "GPUTrace.PCSampler.tpc__warps_active_shader_node_device-0-shader-20.avg.per_cycle_elapsed", Some(48.0)),
                    (1, "Occupancy %", "GPUTrace.PCSampler.tpc__warps_active_shader_node_device-0-shader-20.avg.pct_of_peak_sustained_elapsed", Some(99.9)),
                ],
            },
            R {
                mi: 329,
                name: "reset_0xde095db675da1dea",
                subs: vec![
                    (0, "Avg Warps", "GPUTrace.PCSampler.tpc__warps_active_shader_node_device-0-shader-0.avg.per_cycle_elapsed", Some(64.0)),
                    (1, "Occupancy %", "GPUTrace.PCSampler.tpc__warps_active_shader_node_device-0-shader-0.avg.pct_of_peak_sustained_elapsed", Some(0.0)),
                ],
            },
        ];
        let m = resolve_shader_occupancy(
            &recs,
            |r| Some(r.name),
            |r| r.subs.iter().map(|&(index, name, full_id, max_value)| CatalogSub { index, name, full_id, max_value }).collect(),
            |r| Some(r.mi),
        );
        assert_eq!(m.len(), 2);
        assert_eq!((m[0].shader_index, m[0].key, m[0].max_warps, m[0].trace_max_pct), (0, MetricKey { metric_index: 329, sub_index: 1 }, 64.0, Some(0.0)));
        assert_eq!((m[1].shader_index, m[1].device_index, m[1].name.as_str(), m[1].max_warps), (20, 0, "gather_far_0xfaa5e3917b3fc3e4", 48.0));
    }
}
