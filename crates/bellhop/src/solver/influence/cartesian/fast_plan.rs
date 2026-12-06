//! Error envelopes for rounding a uniform-depth coherent recurrence to exact f32 cells.
#[cfg(test)]
use super::testing::bump_fast_path_telemetry;
use super::{Complex32, Complex64, RayState};
#[cfg(test)]
mod tests;

/// Maximum consecutive depth hits advanced by complex-phasor multiplication
/// before re-anchoring directly from `sin_cos`.
pub(super) const PHASE_REANCHOR_INTERVAL: usize = 64;

/// Safe normal floating-point range for fast-algebra inputs so no eliminated
/// intermediate (`speed / abs_q`, `q0 / abs_q`, `sigma * spreading`,
/// `constant^2`, or `dtheta`) can overflow, underflow, or enter subnormals.
pub(super) const FAST_MIN_NORMAL: f64 = 1.0e-40;
pub(super) const FAST_MAX_NORMAL: f64 = 1.0e40;

/// Uniformly spaced sorted receiver-depth grid metadata used to advance
/// lossless coherent phases by complex multiplication instead of calling
/// `sin_cos` on every receiver depth.
#[derive(Clone, Copy, Debug)]
pub(in crate::solver) struct UniformDepthGrid {
    pub(super) dz: f64,
    pub(super) max_step_err: f64,
}

/// Detects whether a sorted rectilinear receiver-depth axis has strictly
/// positive, nearly equal adjacent steps within relative tolerance `1e-11`.
pub(in crate::solver) fn detect_uniform_depth_grid(depths: &[f64]) -> Option<UniformDepthGrid> {
    let n = depths.len();
    if n < 3 {
        return None;
    }
    let first = depths[0];
    let last = depths[n - 1];
    if !first.is_finite() || !last.is_finite() {
        return None;
    }
    #[allow(clippy::cast_precision_loss)]
    let span_count = (n - 1) as f64;
    let dz = (last - first) / span_count;
    if !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&dz) {
        return None;
    }
    let max_allowed_step_err = 1.0e-11 * dz;
    let mut max_step_err = 0.0_f64;
    for pair in depths.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if !a.is_finite() || !b.is_finite() {
            return None;
        }
        // Exact TwoSum(b, -a) gives `b - a = step + step_rem` without rounding loss.
        let step = b - a;
        let v = step - b;
        let step_rem = (b - (step - v)) + ((-a) - v);
        if !step.is_finite() || !step_rem.is_finite() || step <= 0.0 {
            return None;
        }
        // Within `max_allowed_step_err = 1e-11 * dz`, `step` and `dz` are within a
        // factor of 2 so `step - dz` is exact by Sterbenz's lemma.
        let err = (step - dz).abs() + step_rem.abs();
        if err > max_allowed_step_err {
            return None;
        }
        if err > max_step_err {
            max_step_err = err;
        }
    }
    Some(UniformDepthGrid { dz, max_step_err })
}

/// Tracks the unit phasor `exp(-i * (omega * delay_re - base_phase))` across
/// consecutive uniform receiver depths, re-anchoring after skipped depths or
/// [`PHASE_REANCHOR_INTERVAL`] steps so phase drift stays well below `f32`
/// precision while preserving cross-thread bit-invariance.
pub(super) struct PhaseRecurrence {
    step_cos: f64,
    step_sin: f64,
    pub(super) cos: f64,
    pub(super) sin: f64,
    last_offset: usize,
    steps_since_anchor: usize,
}

impl PhaseRecurrence {
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(super) fn new(step_cos: f64, step_sin: f64) -> Self {
        Self {
            step_cos,
            step_sin,
            cos: 1.0,
            sin: 0.0,
            last_offset: usize::MAX,
            steps_since_anchor: PHASE_REANCHOR_INTERVAL,
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(super) fn can_step(&self, offset: usize) -> bool {
        self.steps_since_anchor < PHASE_REANCHOR_INTERVAL && offset == self.last_offset + 1
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(super) fn step(&mut self, offset: usize, caustic_shift: bool) -> (f64, f64) {
        let next_cos = self.cos * self.step_cos - self.sin * self.step_sin;
        let next_sin = self.sin * self.step_cos + self.cos * self.step_sin;
        self.cos = next_cos;
        self.sin = next_sin;
        self.last_offset = offset;
        self.steps_since_anchor += 1;
        #[cfg(test)]
        bump_fast_path_telemetry(|t| t.recurrence_steps += 1);
        if caustic_shift {
            #[cfg(test)]
            bump_fast_path_telemetry(|t| t.caustic_rotation_steps += 1);
            (-self.sin, self.cos)
        } else {
            (self.cos, self.sin)
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(super) fn anchor(
        &mut self,
        offset: usize,
        delay_re: f64,
        base_phase: f64,
        angular_frequency: f64,
        caustic_shift: bool,
    ) -> Option<(f64, f64)> {
        let wt = angular_frequency * delay_re;
        let arg_re = wt - base_phase;
        if !(wt.abs() <= 1.0e7 && arg_re.abs() <= 1.0e7) {
            self.steps_since_anchor = PHASE_REANCHOR_INTERVAL;
            return None;
        }
        #[cfg(test)]
        if self.steps_since_anchor == PHASE_REANCHOR_INTERVAL
            && self.last_offset != usize::MAX
            && offset == self.last_offset + 1
        {
            bump_fast_path_telemetry(|t| t.reanchors_after_interval += 1);
        }
        let (sin, cos) = (0.0 - arg_re).sin_cos();
        self.cos = cos;
        self.sin = sin;
        self.last_offset = offset;
        self.steps_since_anchor = 0;
        Some(if caustic_shift {
            #[cfg(test)]
            bump_fast_path_telemetry(|t| t.caustic_rotation_anchors += 1);
            (-self.sin, self.cos)
        } else {
            (self.cos, self.sin)
        })
    }
}

/// Minimum sorted uniform receiver-depth count (both total grid size and
/// per-segment active window) required to enter the certified-`f32` coherent
/// recurrence fast path. Below 12 depths, per-range envelope setup and anchor
/// `sin_cos` do not reliably amortize over the lean exact P1 loop (especially
/// on narrow Gaussian beams).
pub(super) const FAST_MIN_WINDOW_DEPTHS: usize = 12;

#[derive(Clone, Copy)]
pub(super) struct StepPhasor {
    pub(super) cos: f64,
    pub(super) sin: f64,
    pub(super) dtheta_abs: f64,
    pub(super) grid_phase_err: f64,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compute_step_phasor(
    uniform_depth_grid: Option<UniformDepthGrid>,
    window_len: usize,
    previous: &RayState,
    current: &RayState,
    tangent_z: f64,
    inv_segment_length: f64,
    delta_time: Complex64,
    caustic_phase: f64,
    base_phase: f64,
    angular_frequency: f64,
) -> Option<StepPhasor> {
    let grid = uniform_depth_grid?;
    let dt_re_abs = delta_time.re.abs();
    let tz_abs = tangent_z.abs();
    if window_len < FAST_MIN_WINDOW_DEPTHS
        || previous.travel_time_s.im.to_bits() != 0
        || current.travel_time_s.im.to_bits() != 0
        || !previous.travel_time_s.re.is_finite()
        || !current.travel_time_s.re.is_finite()
        || !previous.phase_radians.is_finite()
        || !caustic_phase.is_finite()
        || !base_phase.is_finite()
        || !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&angular_frequency)
        || !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&inv_segment_length)
        || (delta_time.re != 0.0 && !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&dt_re_abs))
        || (tangent_z != 0.0 && !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&tz_abs))
    {
        return None;
    }
    let seg_phase = angular_frequency * dt_re_abs;
    if !seg_phase.is_finite() || seg_phase > 1.0e5 {
        return None;
    }
    let dt_per_m = (tangent_z * inv_segment_length) * delta_time.re;
    let dtheta = -(angular_frequency * (grid.dz * dt_per_m));
    let dtheta_abs = dtheta.abs();
    if !dtheta.is_finite() || dtheta_abs > 1.0e3 {
        return None;
    }
    #[allow(clippy::cast_precision_loss)]
    let grid_phase_err = if grid.max_step_err == 0.0 {
        0.0
    } else {
        (PHASE_REANCHOR_INTERVAL as f64) * (dtheta_abs / grid.dz) * grid.max_step_err
    };
    if grid_phase_err <= 1.0e-11 {
        let (sin, cos) = dtheta.sin_cos();
        Some(StepPhasor {
            cos,
            sin,
            dtheta_abs,
            grid_phase_err,
        })
    } else {
        None
    }
}

/// Fast-path complex certification for lossless coherent recurrence windows where
/// `FastRangePlan` already guarantees every hit has `|val| <= 1e18` (finite `f32`,
/// never `Inf`) and `err >= 1e-42 >> 0.5 * f32::MIN_SUBNORMAL` (so any interval
/// touching `0.0` has at least one endpoint `>= 1e-42`, guaranteeing `lo != hi`
/// and preventing `-0.0`/`+0.0` confusion). Compiles to a single `fcmp` + `fccmp`
/// with zero GPR transfers; must only be called under `normal_f32_range`.
#[inline(always)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::float_cmp,
    clippy::inline_always
)]
pub(super) fn certified_complex32_normal(re: f64, im: f64, err: f64) -> Option<Complex32> {
    let re_lo = (re - err) as f32;
    let re_hi = (re + err) as f32;
    let im_lo = (im - err) as f32;
    let im_hi = (im + err) as f32;
    if re_lo == re_hi && im_lo == im_hi {
        Some(Complex32::new(re_lo, im_lo))
    } else {
        None
    }
}

/// Loop-invariant safety and error-bound envelope computed once per
/// `(segment, receiver_range)` for sorted rectilinear lossless coherent
/// uniform-depth Cartesian field loops.
#[derive(Clone, Copy)]
pub(super) struct FastRangePlan {
    /// Guaranteed miss/hit boundary: `diff <= -miss_margin` proves exact P1 rejects,
    /// `diff > miss_margin` proves exact P1 accepts.
    pub(super) miss_margin: f64,
    /// Upper bound on coherent `(re, im)` error relative to `|amplitude|` (Gaussian)
    /// or `|constant|` (Hat), covering amplitude, weight, and recurrence phase.
    pub(super) coherent_err: f64,
    pub(super) caustic_shift: bool,
}

/// Verifies once per `(segment, receiver_range)` that the lossless coherent
/// recurrence fast path has a tight, rigorous `f64` error envelope for
/// [`certified_complex32_normal`] interval rounding:
/// - `travel_time_s.im` is strictly `+0.0` on both endpoints (lossy segments take
///   exact P1 directly),
/// - `depth_delta` and `fraction` stay well below `f64::MAX / 2` so P1's
///   `projection / segment_length` cannot overflow to `±Inf` while fast
///   `projection * inv_segment_length` stays finite,
/// - `q(z)` stays strictly single-sign, well inside normal range, and well conditioned,
/// - recurrence phase error bounds stay tiny (`<= 1e-5`) under standard IEEE-754
///   `libm` accuracy assumptions (`sin_cos` within ~1-2 ULP; `fast_exp_neg8` within
///   4 ULP on `[-8, 0]`), and
/// - `normal_f32_range` guarantees finite `f32` outputs (`|val| <= 1e18`) and
///   `tol >= 1e-42 >> 0.5 * f32::MIN_SUBNORMAL` so `certified_complex32_normal`
///   resolves >99% of cells on the hot path and delegates ambiguous `f32`
///   midpoints or zero-crossing intervals to exact P1 cold fallbacks.
#[inline]
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::neg_cmp_op_on_partial_ord
)]
pub(super) fn range_fast_field_plan(
    is_hat: bool,
    depths: &[f64],
    window_start: usize,
    window_end: usize,
    previous: &RayState,
    current: &RayState,
    tangent_z: f64,
    inv_segment_length: f64,
    delta_q: f64,
    inv_abs_q0: f64,
    base_const: f64,
    diffraction_floor: f64,
    inv_diffraction_floor: f64,
    q_old: f64,
    delta_time: Complex64,
    base_phase: f64,
    range_dot_t: f64,
    range_dot_n: f64,
    angular_frequency: f64,
    sp: StepPhasor,
) -> Option<FastRangePlan> {
    if window_start >= window_end
        || previous.travel_time_s.im.to_bits() != 0
        || current.travel_time_s.im.to_bits() != 0
        || !range_dot_t.is_finite()
        || !range_dot_n.is_finite()
    {
        return None;
    }

    let first_depth = depths[window_start];
    let last_depth = depths[window_end - 1];
    let d0 = first_depth - previous.position_m[1];
    let d1 = last_depth - previous.position_m[1];
    if !d0.is_finite() || !d1.is_finite() {
        return None;
    }
    let f0 = (range_dot_t + d0 * tangent_z) * inv_segment_length;
    let f1 = (range_dot_t + d1 * tangent_z) * inv_segment_length;
    if !f0.is_finite() || !f1.is_finite() {
        return None;
    }
    // Reject near-overflow fractions so exact P1's `projection / segment_length`
    // is guaranteed finite across the entire monotonic depth window and cannot
    // overflow to `±Inf` (which would produce `Inf * 0.0 = NaN` when `delta_q == 0`).
    let max_abs_f = f0.abs().max(f1.abs());
    if max_abs_f > 0.5 * f64::MAX {
        return None;
    }
    let max_f = max_abs_f.max(1.0);

    let t0 = previous.travel_time_s.re + f0 * delta_time.re;
    let t1 = previous.travel_time_s.re + f1 * delta_time.re;
    let wt0 = angular_frequency * t0;
    let wt1 = angular_frequency * t1;
    let a0 = wt0 - base_phase;
    let a1 = wt1 - base_phase;
    let frac_phase_span = angular_frequency * delta_time.re.abs() * max_f;
    let max_wt = wt0.abs().max(wt1.abs());
    let max_a = a0.abs().max(a1.abs());
    if !(max_wt <= 1.0e7 && max_a <= 1.0e7 && frac_phase_span <= 1.0e5) {
        return None;
    }
    // Exact P1 evaluates `range_dot_t + (z - prev_z) * tangent_z` per depth,
    // whereas recurrence advances by `m * dz * tangent_z` from the anchor.
    // Bound any cancellation rounding between `range_dot_t` and `depth_delta * tz`.
    let depth_scale = first_depth.abs().max(last_depth.abs()) + previous.position_m[1].abs();
    let proj_scale_f = (range_dot_t.abs() + depth_scale * tangent_z.abs()) * inv_segment_length;
    let recurrence_proj_span = angular_frequency * delta_time.re.abs() * proj_scale_f;
    if !recurrence_proj_span.is_finite() {
        return None;
    }
    // Rigorous upper bound over all phase error terms (including `fl(prev.t + f*dt)`
    // and `fl(omega*delay - phase)` `f64` midpoint jumps, projection cancellation,
    // fraction rounding, 64-step `dtheta` rounding, 64 complex multiplies + `sin_cos`,
    // and grid step error).
    let phase_err = 1.5
        * (f64::EPSILON
            * (2.0 * max_wt
                + 1.5 * max_a
                + 4.0 * frac_phase_span
                + 3.0 * recurrence_proj_span
                + 224.0 * sp.dtheta_abs
                + 320.0)
            + sp.grid_phase_err);

    // `q(z)` is affine across the sorted depth window; checking both endpoints
    // guarantees sign invariance (constant `caustic_shift`), normal dynamic range,
    // and tight relative `|q|` error (`q_rel <= 9e-11`).
    let q_w0 = previous.q[0] + f0 * delta_q;
    let q_w1 = previous.q[0] + f1 * delta_q;
    let same_sign = (q_w0 > 0.0 && q_w1 > 0.0) || (q_w0 < 0.0 && q_w1 < 0.0);
    if !same_sign {
        return None;
    }
    let min_abs_q = q_w0.abs().min(q_w1.abs());
    let max_abs_q = q_w0.abs().max(q_w1.abs());
    let q_scale_max = previous.q[0].abs() + max_f * delta_q.abs();
    if !(min_abs_q >= 2.0 * FAST_MIN_NORMAL
        && max_abs_q <= 0.5 * FAST_MAX_NORMAL
        && min_abs_q >= 1.0e-5 * q_scale_max)
    {
        return None;
    }

    let q_rel = 4.0 * f64::EPSILON * (q_scale_max / min_abs_q);
    let amp_err = if is_hat {
        1.52 * q_rel + 12.0 * f64::EPSILON
    } else {
        18.0 * q_rel + 80.0 * f64::EPSILON
    };
    let coherent_err = 1.1 * (amp_err + phase_err) + 8.0 * f64::EPSILON;
    if !(coherent_err <= 1.0e-5) {
        return None;
    }

    let cutoff_multiplier = if is_hat { 1.0 } else { 4.0 };
    let max_sigma = (max_abs_q * inv_abs_q0).max(diffraction_floor);
    let max_cutoff = cutoff_multiplier * max_sigma;
    let err_scale = max_cutoff + cutoff_multiplier * q_scale_max * inv_abs_q0;
    let miss_margin = 64.0 * f64::EPSILON * err_scale;
    if !miss_margin.is_finite() {
        return None;
    }

    let base_const_sq = base_const * base_const;
    let min_scale_w = if is_hat {
        1.0
    } else if inv_diffraction_floor == 0.0 {
        3.3e-4
    } else {
        // `exp(-8) > 3.3e-4`, so every accepted Gaussian hit has
        // `|amplitude| >= 3.3e-4 * min_constant * min_scale_w`.
        3.3e-4 * ((min_abs_q * inv_abs_q0) * inv_diffraction_floor).min(1.0)
    };
    let tol_factor = base_const * min_scale_w * coherent_err;
    // Require `normal_f32_range` for `certified_complex32_normal`:
    // - `base_const^2 <= 1e36 * min_abs_q` => `|re|, |im| <= 1e18` (finite `f32`, far below `f32::MAX`),
    // - `(base_const * min_scale_w * coherent_err)^2 >= 1e-84 * max_abs_q` =>
    //   `tol >= 1e-42 >> 0.5 * f32::MIN_SUBNORMAL` (cannot straddle `-0.0`/`+0.0`).
    // Checking squared inequalities avoids `sqrt` and `fdiv` per range.
    if !(base_const_sq <= 1.0e36 * min_abs_q && tol_factor * tol_factor >= 1.0e-84 * max_abs_q) {
        return None;
    }

    let caustic_shift = (q_old > 0.0 && q_w0 < 0.0) || (q_old < 0.0 && q_w0 > 0.0);
    Some(FastRangePlan {
        miss_margin,
        coherent_err,
        caustic_shift,
    })
}

#[cold]
#[inline(never)]
fn exp_cold(x: f64) -> f64 {
    x.exp()
}

/// High-accuracy `exp(x)` specialized for Gaussian beam exponents
/// `x in [-8.0, 0.0]` (degree-12 Taylor polynomial on reduced `|r| <= ln(2)/2`;
/// absolute truncation error `<= 1.72e-16` across the reduced interval, total
/// error within `<= 4 ULP` of IEEE-754 `f64::exp`), avoiding libm call overhead
/// in tight inner loops. Falls back to `f64::exp` outside `[-8.0, 0.0]`
/// (including `NaN`).
#[inline(always)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::inline_always
)]
pub(super) fn fast_exp_neg8(x: f64) -> f64 {
    const INV_LN2: f64 = std::f64::consts::LOG2_E;
    // Exact Cody-Waite split of ln(2): LN2_HI has its low 21 mantissa bits
    // zeroed so `k * LN2_HI` is exact for all integer `k` in `[-12, 0]`.
    const LN2_HI: f64 = f64::from_bits(0x3fe6_2e42_fee0_0000);
    const LN2_LO: f64 = f64::from_bits(0x3dea_39ef_3579_3c76);
    const C2: f64 = 1.0 / 2.0;
    const C3: f64 = 1.0 / 6.0;
    const C4: f64 = 1.0 / 24.0;
    const C5: f64 = 1.0 / 120.0;
    const C6: f64 = 1.0 / 720.0;
    const C7: f64 = 1.0 / 5_040.0;
    const C8: f64 = 1.0 / 40_320.0;
    const C9: f64 = 1.0 / 362_880.0;
    const C10: f64 = 1.0 / 3_628_800.0;
    const C11: f64 = 1.0 / 39_916_800.0;
    const C12: f64 = 1.0 / 479_001_600.0;

    if !(-8.0..=0.0).contains(&x) {
        return exp_cold(x);
    }

    let k_f = (x * INV_LN2).round_ties_even();
    let k_i = k_f as i32;
    let r = (x - k_f * LN2_HI) - k_f * LN2_LO;
    let r2 = r * r;
    let r4 = r2 * r2;
    let r8 = r4 * r4;
    let p01 = 1.0 + r;
    let p23 = C2 + r * C3;
    let p45 = C4 + r * C5;
    let p67 = C6 + r * C7;
    let p89 = C8 + r * C9;
    let p1012 = C10 + r * (C11 + r * C12);
    let p03 = p01 + r2 * p23;
    let p47 = p45 + r2 * p67;
    let p812 = p89 + r2 * p1012;
    let p07 = p03 + r4 * p47;
    let poly = p07 + r8 * p812;
    let scale = f64::from_bits(((1023_i64 + i64::from(k_i)) as u64) << 52);
    poly * scale
}
