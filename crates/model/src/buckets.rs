//! Per-bucket aggregates of the all-metrics lanes (docs/ALL_METRICS.md, "Bucket aggregates"): zoomed-out views
//! draw Nsight's exact range aggregates (`get_metric_data query=value` over a time range, ≈ 1–1.3 ms per call
//! whatever its length) instead of waiting for every PM sample (≈ 0.2–0.45 ms per sample).
//!
//! - [`BucketGrid`]: power-of-two bucket levels over `[0, end_ns)`, the trace's PM coverage. Level `L` has `2^L`
//!   equal buckets. A level serves every zoom coarser than its bucket.
//! - [`BucketGrid::level_for`]: the level a visible span needs (≈ [`TARGET_VIEW_BUCKETS`] buckets in view, never finer
//!   than [`MIN_SAMPLES_PER_BUCKET`] samples per bucket: below that, samples cost less than buckets).
//! - [`BucketGrid::wants_samples`]: under [`SAMPLE_ZOOM_SAMPLES`] samples in view, the samples themselves are
//!   fetched instead.
//! - [`bucket_lane_value`]: a bucket aggregate in the unit of the lane's per-sample values (counts are sums over the
//!   bucket: per-sample equivalent = sum × sample length / bucket length).
//! - [`LaneSources`] / [`pack_metric_lanes_ext`]: the `get_metric_lanes` trailer that says where a lane is drawn
//!   from bucket means, so the UI labels it ("average over 257 µs buckets; zoom in for samples").

use serde::{Deserialize, Serialize};

use crate::{LaneScale, SubKind};

/// Fewer grid samples than this in the visible span: fetch the samples (≈ 0.3 ms each) rather than buckets.
pub const SAMPLE_ZOOM_SAMPLES: f64 = 2_000.0;
/// Buckets a view aims for over its visible span (≈ one per 1.5 px of a 1,500 px plot).
pub const TARGET_VIEW_BUCKETS: u32 = 1_024;
/// The fewest buckets a view asks for, whatever its pixel width.
pub const MIN_VIEW_BUCKETS: u32 = 128;
/// Coarsest level fetched (16 buckets).
pub const MIN_BUCKET_LEVEL: u8 = 4;
/// Finest level ever fetched (bounded further by [`MIN_SAMPLES_PER_BUCKET`]).
pub const MAX_BUCKET_LEVEL: u8 = 20;
/// A bucket holds at least this many PM samples: a `value` call (≈ 1.1 ms) costs about 4 samples (≈ 0.3 ms each),
/// so finer buckets would cost more than the samples they summarise.
pub const MIN_SAMPLES_PER_BUCKET: f64 = 8.0;
/// The coarse pass of a view is this many levels above its level (8× fewer buckets): every lane shows fast, then
/// the finer pass sharpens it.
pub const COARSE_LEVEL_STEP: u8 = 3;
/// Buckets per fetch task (≈ 70 ms of `value` calls on one ngfx-mcp worker).
pub const BUCKET_TASK_BUCKETS: u32 = 64;

/// The bucket levels of one trace: `2^L` equal buckets over `[0, end_ns)` per level `L`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BucketGrid {
    /// End of the PM coverage (the sample grid's end, else the metric coverage end, else the trace end), ns.
    pub end_ns: f64,
    /// PM samples over `[0, end_ns)` (the grid when stored, else `end_ns / sample interval`).
    pub samples: u32,
}

impl BucketGrid {
    pub fn new(end_ns: f64, samples: u32) -> Self {
        Self { end_ns: if end_ns.is_finite() && end_ns > 0.0 { end_ns } else { 0.0 }, samples }
    }

    pub fn is_valid(&self) -> bool {
        self.end_ns > 0.0 && self.samples > 0
    }

    /// Buckets of a level.
    pub fn count(level: u8) -> u32 {
        1u32 << level.min(31)
    }

    /// Bucket length of a level, ns.
    pub fn width(&self, level: u8) -> f64 {
        self.end_ns / f64::from(Self::count(level))
    }

    /// `[start, end)` of bucket `b` of a level (the last one ends exactly at `end_ns`).
    pub fn span(&self, level: u8, b: u32) -> (f64, f64) {
        let n = Self::count(level);
        let w = self.width(level);
        let s = f64::from(b) * w;
        let e = if b + 1 >= n { self.end_ns } else { f64::from(b + 1) * w };
        (s, e)
    }

    /// Buckets of a level overlapping `[t0, t1)`: `[b0, b1)` (empty when the span misses the grid).
    pub fn range(&self, level: u8, t0: f64, t1: f64) -> (u32, u32) {
        let n = Self::count(level);
        let (a, b) = (t0.max(0.0), t1.min(self.end_ns));
        if !(b > a) || self.end_ns <= 0.0 {
            return (0, 0);
        }
        let w = self.width(level);
        let b0 = ((a / w).floor() as u32).min(n);
        let b1 = ((b / w).ceil() as u32).clamp(b0, n);
        (b0, b1)
    }

    /// Mean PM sample length, ns.
    pub fn sample_ns(&self) -> f64 {
        if self.samples > 0 { self.end_ns / f64::from(self.samples) } else { f64::NAN }
    }

    /// The finest level whose buckets still hold [`MIN_SAMPLES_PER_BUCKET`] samples (at least
    /// [`MIN_BUCKET_LEVEL`]).
    pub fn max_level(&self) -> u8 {
        let mut l = MIN_BUCKET_LEVEL;
        while l < MAX_BUCKET_LEVEL && f64::from(self.samples) / f64::from(Self::count(l + 1)) >= MIN_SAMPLES_PER_BUCKET {
            l += 1;
        }
        l
    }

    /// The level a view of `[t0, t1)` drawn `want` buckets wide needs: about `min(want, TARGET_VIEW_BUCKETS)`
    /// buckets (at least [`MIN_VIEW_BUCKETS`]) in the span, clamped to `[MIN_BUCKET_LEVEL, max_level]`.
    pub fn level_for(&self, t0: f64, t1: f64, want: u32) -> u8 {
        let span = t1.min(self.end_ns) - t0.max(0.0);
        if !(span > 0.0) || self.end_ns <= 0.0 {
            return MIN_BUCKET_LEVEL;
        }
        let want = f64::from(want.clamp(MIN_VIEW_BUCKETS, TARGET_VIEW_BUCKETS));
        let l = (self.end_ns * want / span).log2().ceil();
        let l = if l.is_finite() { l.max(0.0).min(f64::from(MAX_BUCKET_LEVEL)) as u8 } else { MAX_BUCKET_LEVEL };
        l.clamp(MIN_BUCKET_LEVEL, self.max_level())
    }

    /// The coarse pass of `level` (every lane drawn fast, sharpened by `level` after).
    pub fn coarse_level(level: u8) -> u8 {
        level.saturating_sub(COARSE_LEVEL_STEP).max(MIN_BUCKET_LEVEL).min(level)
    }

    /// PM samples in `[t0, t1)` (proportional estimate over the grid).
    pub fn samples_in(&self, t0: f64, t1: f64) -> f64 {
        let span = t1.min(self.end_ns) - t0.max(0.0);
        if !(span > 0.0) || self.end_ns <= 0.0 { 0.0 } else { f64::from(self.samples) * span / self.end_ns }
    }

    /// Zoomed in far enough that the samples of `[t0, t1)` are fetched rather than bucket aggregates.
    pub fn wants_samples(&self, t0: f64, t1: f64) -> bool {
        self.samples_in(t0, t1) <= SAMPLE_ZOOM_SAMPLES
    }
}

/// A bucket aggregate (Nsight's `value` of the lane's sub-metric over the bucket) in the unit of the lane's
/// per-sample values: counts are sums over the bucket, so their per-sample equivalent is the sum × the mean sample
/// length / the bucket length; means (rates, clocks, ratios, % of peak) are used as returned. Then the lane's scale
/// (stall cycles = warps × `rate`, pipe busy cycles = % of peak / 100 × `rate`). A ratio's 0 is "no data" (Nsight's
/// 0/0) when `zero_no_data`. NaN when the aggregate is missing.
pub fn bucket_lane_value(v: Option<f64>, kind: SubKind, zero_no_data: bool, bucket_ns: f64, sample_ns: f64, scale: LaneScale, rate: f64) -> f64 {
    let Some(v) = v.filter(|x| x.is_finite()) else { return f64::NAN };
    if zero_no_data && v == 0.0 {
        return f64::NAN;
    }
    let v = if kind == SubKind::Count {
        if bucket_ns > 0.0 && sample_ns.is_finite() { v * sample_ns / bucket_ns } else { f64::NAN }
    } else {
        v
    };
    v * match scale {
        LaneScale::None => 1.0,
        LaneScale::Stall => rate,
        LaneScale::Pipe => rate / 100.0,
    }
}

/// Where the lanes of a `get_metric_lanes` answer come from, besides the samples (`pack_metric_lanes`'s `loaded`
/// spans then cover samples and bucket means alike).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LaneSources {
    /// PM samples in the requested range (the UI fetches samples below [`SAMPLE_ZOOM_SAMPLES`]).
    pub samples_in_range: f64,
    /// Spans where at least one lane is drawn from bucket means: `(start, end, bucket length)`, sorted.
    pub approx: Vec<(f64, f64, f64)>,
    /// Per lane: bit 0 = some values from samples, bit 1 = some from bucket means.
    pub lane_flags: Vec<u8>,
}

/// Lane flag: some values come from stored samples.
pub const LANE_FROM_SAMPLES: u8 = 1;
/// Lane flag: some values are bucket means.
pub const LANE_FROM_BUCKETS: u8 = 2;
/// Bytes of one approximate span in the trailer.
pub const METRIC_LANES_APPROX_BYTES: usize = 24;

/// `get_metric_lanes` buffer with the source trailer: [`crate::pack_metric_lanes`]'s layout, then
/// `f64 samples_in_range`, `u32 m`, `m × (f64 start, f64 end, f64 bucket_ns)` bucket-mean spans, and one `u8`
/// source flag per lane ([`LANE_FROM_SAMPLES`] | [`LANE_FROM_BUCKETS`]). A reader of the older layout ignores it.
pub fn pack_metric_lanes_ext(lane_count: u32, buckets: u32, t0: f64, bucket_ns: f64, values: &[f32], loaded: &[(f64, f64)], src: &LaneSources) -> Vec<u8> {
    let mut out = crate::pack_metric_lanes(lane_count, buckets, t0, bucket_ns, values, loaded);
    out.extend_from_slice(&src.samples_in_range.to_le_bytes());
    out.extend_from_slice(&(src.approx.len() as u32).to_le_bytes());
    for &(a, b, w) in &src.approx {
        out.extend_from_slice(&a.to_le_bytes());
        out.extend_from_slice(&b.to_le_bytes());
        out.extend_from_slice(&w.to_le_bytes());
    }
    for k in 0..lane_count as usize {
        out.push(src.lane_flags.get(k).copied().unwrap_or(0));
    }
    out
}

/// Per-metric data state for the "All metrics" browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum MetricDataState {
    /// Nothing stored.
    #[default]
    None,
    /// Only bucket aggregates (zoomed-out views).
    Buckets,
    /// Part of the samples.
    Partial,
    /// Every sample (or known zero).
    Full,
}

impl MetricDataState {
    /// From the stored sample share and whether bucket aggregates exist.
    pub fn of(sample_share: f64, full: bool, has_buckets: bool) -> Self {
        if full {
            MetricDataState::Full
        } else if sample_share > 0.0 {
            MetricDataState::Partial
        } else if has_buckets {
            MetricDataState::Buckets
        } else {
            MetricDataState::None
        }
    }
}

/// Merge `(start, end, width)` spans of the same width that touch (sorted by start on output).
pub fn merge_approx_spans(mut v: Vec<(f64, f64, f64)>) -> Vec<(f64, f64, f64)> {
    v.retain(|s| s.1 > s.0);
    // per bucket length (lanes of one envelope may come from different levels), then by start
    v.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.0.total_cmp(&b.0)));
    let mut out: Vec<(f64, f64, f64)> = Vec::with_capacity(v.len());
    for s in v {
        if let Some(last) = out.last_mut() {
            if s.0 <= last.1 + 1e-6 && (s.2 - last.2).abs() <= 1e-6 * last.2.max(1.0) {
                last.1 = last.1.max(s.1);
                continue;
            }
        }
        out.push(s);
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0).then(b.2.total_cmp(&a.2)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// rt_scene trace 4 (a ray-tracing trace): 43,016 samples over 263.8 ms.
    fn t4() -> BucketGrid {
        BucketGrid::new(263_812_288.0, 43_016)
    }

    #[test]
    fn grid_spans_and_ranges() {
        let g = t4();
        assert_eq!(BucketGrid::count(10), 1024);
        assert!((g.width(10) - 257_629.2).abs() < 1.0, "{}", g.width(10));
        let (s, e) = g.span(10, 1023);
        assert_eq!(e, g.end_ns, "the last bucket ends at the grid end");
        assert!((e - s - g.width(10)).abs() < 1e-3);
        assert_eq!(g.range(10, 0.0, g.end_ns), (0, 1024));
        assert_eq!(g.range(10, -5.0, 1e12), (0, 1024), "clamped to the grid");
        // a span inside one bucket
        let w = g.width(10);
        assert_eq!(g.range(10, 3.2 * w, 3.7 * w), (3, 4));
        // straddling a boundary
        assert_eq!(g.range(10, 3.5 * w, 4.5 * w), (3, 5));
        assert_eq!(g.range(10, g.end_ns, g.end_ns + 5.0), (0, 0), "outside the grid");
        assert!((g.samples_in(0.0, g.end_ns) - 43_016.0).abs() < 1e-6);
    }

    #[test]
    fn zoom_level_selection() {
        let g = t4();
        // finest level: ≥ 8 samples per bucket → 4,096 buckets (10.5 samples each), not 8,192 (5.3)
        assert_eq!(g.max_level(), 12);
        // the whole trace on a wide plot: 1,024 buckets of 257.6 µs
        assert_eq!(g.level_for(0.0, g.end_ns, 3_000), 10);
        // a narrow plot asks for fewer, never under MIN_VIEW_BUCKETS
        assert_eq!(g.level_for(0.0, g.end_ns, 500), 9);
        assert_eq!(g.level_for(0.0, g.end_ns, 10), 7);
        // half the trace: one level finer for the same buckets in view
        assert_eq!(g.level_for(0.0, g.end_ns / 2.0, 3_000), 11);
        // 50 ms: would need level 13; capped at the finest useful level
        assert_eq!(g.level_for(100e6, 150e6, 3_000), 12);
        // the coarse pass: 8× fewer buckets, at least MIN_BUCKET_LEVEL
        assert_eq!(BucketGrid::coarse_level(10), 7);
        assert_eq!(BucketGrid::coarse_level(5), MIN_BUCKET_LEVEL);
        // a tiny trace: never below the minimum level
        let tiny = BucketGrid::new(1e6, 40);
        assert_eq!(tiny.max_level(), MIN_BUCKET_LEVEL);
        assert_eq!(tiny.level_for(0.0, 1e6, 3_000), MIN_BUCKET_LEVEL);
        // samples instead of buckets: < 2,000 samples in view (≈ 12.2 ms on trace 4)
        assert!(g.wants_samples(50e6, 60e6), "10 ms = 1,630 samples");
        assert!(!g.wants_samples(50e6, 65e6), "15 ms = 2,446 samples");
        assert!(!g.wants_samples(0.0, g.end_ns));
    }

    #[test]
    fn bucket_values_in_lane_units() {
        let w = 257_629.0;
        let s = 6_133.0;
        // a mean (GB/s, % of peak) as returned
        assert_eq!(bucket_lane_value(Some(35.9), SubKind::PerCycle, false, w, s, LaneScale::None, 1.0), 35.9);
        // a count: the bucket sum as a per-sample value
        let v = bucket_lane_value(Some(42.0 * w / s), SubKind::Count, false, w, s, LaneScale::None, 1.0);
        assert!((v - 42.0).abs() < 1e-9);
        // stall warps → cycles per µs, pipe % of peak → busy cycles per µs
        assert_eq!(bucket_lane_value(Some(2.0), SubKind::PerCycle, false, w, s, LaneScale::Stall, 340_000.0), 680_000.0);
        assert_eq!(bucket_lane_value(Some(50.0), SubKind::PerCycle, false, w, s, LaneScale::Pipe, 340_000.0), 170_000.0);
        // a ratio's 0 is no data; a missing aggregate is NaN
        assert!(bucket_lane_value(Some(0.0), SubKind::Ratio, true, w, s, LaneScale::None, 1.0).is_nan());
        assert_eq!(bucket_lane_value(Some(0.0), SubKind::Ratio, false, w, s, LaneScale::None, 1.0), 0.0);
        assert!(bucket_lane_value(None, SubKind::PerCycle, false, w, s, LaneScale::None, 1.0).is_nan());
    }

    #[test]
    fn trailer_and_states() {
        let src = LaneSources { samples_in_range: 43_016.0, approx: vec![(0.0, 10.0, 2.5)], lane_flags: vec![LANE_FROM_BUCKETS, LANE_FROM_SAMPLES | LANE_FROM_BUCKETS] };
        let b = pack_metric_lanes_ext(2, 1, 0.0, 10.0, &[0.0; 6], &[(0.0, 10.0)], &src);
        let base = crate::CATEGORY_ENVELOPE_HEADER_BYTES + 2 * 12 + 4 + 16;
        assert_eq!(b.len(), base + 8 + 4 + METRIC_LANES_APPROX_BYTES + 2);
        assert_eq!(f64::from_le_bytes(b[base..base + 8].try_into().unwrap()), 43_016.0);
        assert_eq!(u32::from_le_bytes(b[base + 8..base + 12].try_into().unwrap()), 1);
        assert_eq!(f64::from_le_bytes(b[base + 28..base + 36].try_into().unwrap()), 2.5);
        assert_eq!(&b[b.len() - 2..], &[2, 3]);
        assert_eq!(MetricDataState::of(0.0, false, true), MetricDataState::Buckets);
        assert_eq!(MetricDataState::of(0.2, false, true), MetricDataState::Partial);
        assert_eq!(MetricDataState::of(1.0, true, false), MetricDataState::Full);
        assert_eq!(MetricDataState::of(0.0, false, false), MetricDataState::None);
        let m = merge_approx_spans(vec![(10.0, 20.0, 2.0), (0.0, 10.0, 2.0), (20.0, 30.0, 4.0), (25.0, 25.0, 4.0)]);
        assert_eq!(m, vec![(0.0, 20.0, 2.0), (20.0, 30.0, 4.0)]);
    }
}
