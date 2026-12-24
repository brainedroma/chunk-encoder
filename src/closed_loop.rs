//! Closed-loop quality controls: rolling CRF history for warm starts, grain/dark
//! warm-start offsets, upward probe, adaptive retry steps and acceptance rules.
//! Split out of `chunk_encode.rs` on 2026-12-19 - pure move, no behavior change.

use std::collections::VecDeque;
use std::sync::Mutex;

use crate::chunk_encode::{CRF_CEIL, CRF_FLOOR};

/// Thread-safe rolling window of winning CRFs, shared across encode workers so later
/// chunks can warm-start near the recently-observed effective compression level.
#[derive(Default)]
pub struct CrfHistory {
    inner: Mutex<VecDeque<f64>>,
    /// Total records since creation: `len()` is capped at WINDOW, so the warm-up
    /// gate needs the cumulative count to tell "first chunks of the job" from
    /// "converged run".
    total: Mutex<u64>,
}

impl CrfHistory {
    /// Maximum number of recent winning CRFs retained.
    pub const WINDOW: usize = 6;

    pub fn new() -> Self {
        Self { inner: Mutex::new(VecDeque::new()), total: Mutex::new(0) }
    }

    /// Record a winning CRF, evicting the oldest entry beyond the window size.
    pub fn record(&self, crf: f64) {
        let mut inner = self.inner.lock().unwrap();
        inner.push_back(crf);
        while inner.len() > Self::WINDOW {
            inner.pop_front();
        }
        *self.total.lock().unwrap() += 1;
    }

    /// Number of recorded winning CRFs.
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    /// Total records since creation (never capped): distinguishes the job's warm-up
    /// phase from a converged run even though the rolling window stays at WINDOW.
    pub fn total(&self) -> u64 {
        *self.total.lock().unwrap()
    }

    /// Mean of the last WINDOW winning CRFs (all stored entries when fewer are present).
    pub fn rolling_mean(&self) -> Option<f64> {
        let inner = self.inner.lock().unwrap();
        if inner.is_empty() {
            return None;
        }
        Some(inner.iter().sum::<f64>() / inner.len() as f64)
    }
}

/// Warm-start starting CRF for a chunk: blend the rolling mean of recent winning CRFs with
/// this chunk's relative scene-complexity offset vs. the base CRF, then clamp to range.
pub(crate) fn warm_start_crf(rolling_avg: f64, r_crf: u32, base_crf: f64) -> f64 {
    (rolling_avg + (r_crf as f64 - base_crf)).clamp(CRF_FLOOR, CRF_CEIL)
}

/// CRF offset (points to subtract from the starting CRF) for the grain warm-start, normalised
/// against the active model's default target (91.0 for the v1.0.16/HDR family, 101.0 for the
/// 2160p variants) instead of the old v0.6.1-era fixed 94.0 threshold: grained chunks start
/// closer to lossless so the closed loop burns fewer retries on noisy scenes. One extra point
/// when the requested target exceeds the model default. Returns 0 below the activation target
/// or for light/no grain; the caller applies the clamp to the source's deep-sweep floor.
pub fn grain_warm_start_offset(film_grain: u32, target_quality: f64, model_default: f64) -> f64 {
    if target_quality < model_default - 2.0 {
        return 0.0;
    }
    let base = match film_grain {
        0..=7 => return 0.0,
        8..=11 => 2.0,
        12..=17 => 3.0,
        _ => 4.0,
    };
    let high_target_bonus = if target_quality >= model_default + 1.0 { 1.0 } else { 0.0 };
    base + high_target_bonus
}

/// Combine the warm-start offsets (grain `grain_off` points closer to lossless, dark scene
/// `dark_off` negative) onto the starting CRF and clamp the result to the source's dynamic
/// deep-sweep floor: the warm-start may start closer to lossless but never below the floor
/// the closed loop itself respects.
pub fn apply_warm_start_crf(base_crf: f64, grain_off: f64, dark_off: f64, floor: f64) -> f64 {
    (base_crf - grain_off + dark_off).clamp(floor, CRF_CEIL)
}

/// Ceiling of the upward probe: beyond this CRF the chunk is already compressed enough
/// for the target, so stepping further up only buys encode time.
const UPWARD_PROBE_CEIL: f64 = 35.0;

/// Compute the upward-probe CRF for a first attempt that overshoots the target: the step
/// scales with the excess (>= +8 with p5 >= +5 -> +6, else +5 CRF) and requires margin on
/// the mean (+3) and the p5 (+1.5, relaxed from +3.5 in the same experiment: the +3.5
/// p5 guard kept 287 of the 387 chunks in the 3-6 overshoot band out of probing). The
/// mean margin is +3 (trigger-3 experiment, 2026-12-19: the +6 trigger left the whole
/// 3-6 overshoot band - 387 chunks / 2248 MB on one episode - uncompressed while the
/// +6 band alone was already probed); the earlier +6 narrowing (2026-12-18) had kept
/// small-overshoot chunks from spending an encode for ~0.2 MB each.
/// Returns None when there is nothing to gain (start CRF above 31, insufficient margins,
/// or probe at/below the ceiling).
pub fn compute_upward_probe_crf(current_crf: f64, mean: f64, p5: f64, target: f64) -> Option<(f64, i32)> {
    if current_crf > 31.0 {
        return None;
    }
    let mean_excess = mean - target;
    let p5_excess = p5 - target;
    if mean_excess < 3.0 || p5_excess < 1.5 {
        return None;
    }
    let step = if mean_excess >= 8.0 && p5_excess >= 5.0 {
        6.0
    } else {
        5.0
    };
    let candidate = (current_crf + step).min(UPWARD_PROBE_CEIL);
    if candidate > current_crf {
        Some((candidate, (candidate - current_crf) as i32))
    } else {
        None
    }
}

/// CRF value recorded into the shared history after an accepted chunk. When the very first
/// attempt already overshoots the target by more than 1.5 VMAF points, the chunk needed less
/// compression than requested: record a nudged-up CRF (clamped to [CRF_FLOOR, CRF_CEIL], not
/// capped at base_crf) so the rolling average — and the next chunk's warm start — can naturally
/// climb above the base CRF. The upward step scales with the VMAF overshoot so the rolling
/// average reaches the optimal high CRF in a few chunks instead of ~25.
pub(crate) fn crf_to_record(used_crf: f64, _base_crf: f64, attempt_zero: bool, mean: f64, target_quality: f64) -> f64 {
    let overshoot = mean - target_quality;
    if attempt_zero && overshoot > 1.5 {
        let step = if overshoot > 4.0 { 4.0 } else if overshoot > 2.0 { 3.0 } else { 2.0 };
        (used_crf + step).clamp(CRF_FLOOR, CRF_CEIL)
    } else {
        used_crf
    }
}
/// Map the measured VMAF deficit below `target_quality` to a discrete CRF reduction step for the
/// closed-loop retry. A small deficit (quality already met, only the bitrate floor failed) gets a
/// surgical single-CRF nudge; larger deficits jump far enough to cover complex/high-motion scenes in
/// one retry instead of burning through the whole budget with tiny steps.
pub(crate) fn adaptive_retry_step(mean: f64, p5: f64, target_quality: f64, met_bits: bool) -> f64 {
    let mean_gap = (target_quality - mean).max(0.0);
    // p5-only failure (mean already at target): the p5 gap IS the whole deficit, so weight
    // it fully. Halving it kept the step at 4-6 and made stubborn grained chunks burn
    // 3-6 attempts each (overnight soak: 1408 extra attempts, p5 81-88 vs target 91
    // with mean >= 91; each chunk only converged once the mean surplus opened the wider
    // p5 band several CRF steps later).
    let p5_weight = if mean >= target_quality { 1.0 } else { 0.5 };
    let p5_gap = (target_quality - p5).max(0.0) * p5_weight;
    let deficit = mean_gap.max(p5_gap);
    if deficit <= 0.6 {
        if !met_bits { 4.0 } else { 2.0 }
    } else if deficit <= 2.5 {
        4.0
    } else if deficit <= 4.5 {
        6.0
    } else {
        // Cap lifted 2026-12-18 (measured on two episode runs): chunks whose first retry
        // sits 2.5-4 points below target needed 2.5-3.8 attempts under the uniform -4
        // cap; the old reason for the cap (jumping 17 -> 12 -> 8 misses the sweet spot)
        // no longer applies because the upward probe now pulls overshoot back down.
        8.0
    }
}

/// Length-aware retry step for long spans (2026-12-24, film validation): above
/// `LONG_SPAN_RETRY_S` the table steps (up to -8) make a single attempt explode in size —
/// measured on a 5-minute scene (mean 89 vs target 91, step -6 → 58 → 89 MB). Interpolate from
/// the measured mean deficit instead (~`LONG_SPAN_CRF_SLOPE` mean points per CRF point), clamped
/// to [`LONG_SPAN_MIN_STEP`, `LONG_SPAN_MAX_STEP`]; p5-only failures (mean already at target)
/// keep the adaptive step under the same bounds. The floor is 2 (2026-12-24, user rule): on
/// long, heavy spans a -1 step buys too little mean per attempt (~0.3-0.5 points) and burns
/// whole encodes for nothing. Short spans are untouched.
pub(crate) const LONG_SPAN_RETRY_S: f64 = 60.0;
pub(crate) const LONG_SPAN_CRF_SLOPE: f64 = 1.5;
pub(crate) const LONG_SPAN_MIN_STEP: f64 = 2.0;
pub(crate) const LONG_SPAN_MAX_STEP: f64 = 3.0;

pub(crate) fn length_aware_retry_step(
    mean: f64,
    p5: f64,
    target_quality: f64,
    met_bits: bool,
    dur_s: f64,
) -> f64 {
    let base = adaptive_retry_step(mean, p5, target_quality, met_bits);
    if dur_s <= LONG_SPAN_RETRY_S {
        return base;
    }
    if mean >= target_quality {
        // p5-only (or bitrate-floor) failure: adaptive step under the long-span bounds.
        base.clamp(LONG_SPAN_MIN_STEP, LONG_SPAN_MAX_STEP)
    } else {
        let aim = (target_quality - mean).max(0.0);
        (aim / LONG_SPAN_CRF_SLOPE).ceil().clamp(LONG_SPAN_MIN_STEP, LONG_SPAN_MAX_STEP)
    }
}

/// Decide whether an encoded attempt meets the quality/bitrate acceptance criteria. When the mean already
/// overshoots the target by >= 2.0 points, the worst-case p5 margin is widened so a single end-credit or
/// fade-to-black frame does not force endless retries down to near-lossless CRF; otherwise the strict
/// per-attempt thresholds apply.
pub(crate) fn would_accept(m: f64, p: f64, met_bits: bool, attempt: usize, target_quality: f64, tol: f64, grain: u32, dur_s: f64) -> bool {
    let p_threshold = if m >= target_quality + 2.0 {
        // Mean surplus buys the p5 deficit (user rule 2026-12-19); band was -3.5 before.
        target_quality - 4.0
    } else if attempt == 0 {
        target_quality - 0.2
    } else {
        target_quality
    };
    // Synthesized grain oscillates the 5th percentile even at full visual quality: on grained
    // chunks whose mean already reaches the target, widen the p5 margin instead of retrying
    // down to near-lossless CRF over random-grain noise. The trigger is "mean at target"
    // (not target + 0.5): the mean gate already proves the chunk cleared the target, so a
    // p5 dip below it on grained content is grain noise, not quality loss (one episode,
    // CHUNK 325: mean 91.27 vs target 91.0, p5 89.66 — accepted at grain 15).
    let grain_relief = if grain >= 8 && m >= target_quality {
        1.5
    } else if grain >= 4 && m >= target_quality - 0.2 {
        0.75
    } else if m >= target_quality + 1.0 && m < target_quality + 2.0 {
        // Grain-free relief (2026-12-18): 1508 retry lines across two episode runs had
        // mean >= target but p5 < target, and only half were grained. A mean a full
        // point above target proves the gate cleared, so a p5 dip below it is noise
        // on clean content too; without this the loop re-encodes to chase p5.
        // Bounded below target+2: above that the widened -3.5 band already owns the
        // minor-dip case and the two reliefs must not stack.
        1.5
    } else {
        0.0
    };
    let p_threshold = p_threshold - grain_relief;
    // Long-span p5 relief (2026-12-24, film validation): above LONG_SPAN_RETRY_S a mean that cleared the target proves the gate; a p5 six points below it on a multi-minute scene is distributed dark/grain content, not a spike. Chunk 354 attempt1 (mean 92, p5 85) failed the strict gate and cost a crf-18 re-encode that marginal-gain then discarded. Only relax when the mean cleared the target.
    let p_threshold = if dur_s > LONG_SPAN_RETRY_S && m >= target_quality { p_threshold.min(target_quality - 6.0) } else { p_threshold };
    if attempt == 0 {
        m >= target_quality - tol && p >= p_threshold && met_bits
    } else {
        m >= target_quality && p >= p_threshold && met_bits
    }
}

/// Adaptive tolerance for the first-attempt early-exit: the VMAF scale compresses near the
/// top end, so high targets get a tighter mean tolerance.
pub fn warm_tolerance(target_quality: f64) -> f64 {
    if target_quality >= 96.0 { 0.25 } else { 0.40 }
}
