//! Error envelopes for rounding a uniform-depth coherent recurrence to exact f32 cells.
use super::{BeamProfile, Complex32, FastSegment, RangeHitContext, RayState, Segment};
#[cfg(test)]
mod tests;

// Exact release target triples from tools/ci/plan.py. Rust does not specify
// libm accuracy; every other target uses the same-platform exact path.
pub(in crate::solver) const fn is_certified_libm_target(target: &str) -> bool {
    matches!(
        target.as_bytes(),
        b"x86_64-unknown-linux-gnu"
            | b"aarch64-unknown-linux-gnu"
            | b"aarch64-apple-darwin"
            | b"x86_64-apple-darwin"
            | b"x86_64-pc-windows-msvc"
    )
}

pub(in crate::solver) const CERTIFIED_LIBM_TARGET: bool =
    is_certified_libm_target(env!("BELLHOP_TARGET"));

/// Maximum consecutive depth hits advanced by complex-phasor multiplication
/// before re-anchoring directly from `sin_cos`.
const PHASE_REANCHOR_INTERVAL: usize = 64;

/// Maximum consecutive near-field Gaussian hits advanced by the second-order
/// multiplicative recurrence `E_{k+1} = E_k * M_k, M_{k+1} = M_k * C` before
/// re-anchoring directly from `exp`.
const GAUSS_REANCHOR_INTERVAL: usize = 64;

// For the stored r0, dr, E_k = exp(-0.5*(r0+k*dr)^2) = E0 * M0^k * C^T,
// T=k(k-1)/2. Bound log-relative error with u=EPS/2, h(x)=-ln(1-x).
// |r0|<=4 and |r0*dr|+dr²/2<16: rounding the E0, M0, C arguments costs
// <=9u, 33u, 9u respectively (absolute, including tiny products rounding to 0).
// Each exp on [-8,0] costs <=h(4*EPS) under the certified libm premise. The
// optional reciprocal costs h(u), propagated k times; rounding the M and E
// multiplies costs (T+k)*h(u). Thus the absolute log error is bounded by
// L=(9+33k+9T)*u + (1+k+T)*h(4*EPS) + (T+2k)*h(u).
// expm1(L)<19530*EPS at k<=64. At fixed q the reference and cancelled
// prefactors together cost <32*h(u) (products, divisions, reciprocals, sqrt),
// within the slack. q mismatch and the reference exp are budgeted in amp_err.
const GAUSS_STEP_ERR: f64 = {
    assert!(GAUSS_REANCHOR_INTERVAL <= 64);
    25_000.0 * f64::EPSILON
};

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
    max_step_err: f64,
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
        // Exact TwoSum(b, -a) gives `b - a = step + step_rem` without rounding loss.
        let step = b - a;
        let v = step - b;
        let step_rem = (b - (step - v)) + ((-a) - v);
        // Within `max_allowed_step_err = 1e-11 * dz`, `step` and `dz` are within a
        // factor of 2 so `step - dz` is exact by Sterbenz's lemma.
        let err = (step - dz).abs() + step_rem.abs();
        if err <= max_allowed_step_err {
            max_step_err = max_step_err.max(err);
        } else {
            return None; // also rejects non-finite steps and remainders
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
    cos: f64,
    sin: f64,
    steps_since_anchor: usize,
}

#[cold]
#[inline(never)]
fn phase_anchor_values(wt: f64, base_phase: f64) -> Option<(f64, f64)> {
    let phase = wt - base_phase;
    if !(wt.abs() <= 1.0e7 && phase.abs() <= 1.0e7) {
        return None;
    }
    let (sin, cos) = (0.0 - phase).sin_cos();
    Some((cos, sin))
}

#[cold]
#[inline(never)]
fn gauss_anchor_values(
    steps: usize,
    prev_m: f64,
    prev_e: f64,
    signed_r: f64,
    dr: f64,
    half_dr_sq: f64,
) -> (f64, f64, usize) {
    if steps == 0 {
        let d = -(prev_m * dr) - half_dr_sq;
        if (-8.0..=0.0).contains(&d) {
            let m = d.exp();
            return (prev_e * m, m, 1);
        }
        if (0.0..=8.0).contains(&d) {
            let m = 1.0 / (-d).exp();
            return (prev_e * m, m, 1);
        }
    }
    // interior requires 4*floor - distance > miss_margin >= 64*EPS*4*floor,
    // more than the rounding of 1/floor and distance*inv_floor. Guard even a
    // direct caller outside that invariant rather than extrapolate the libm bound.
    let arg = -0.5 * signed_r * signed_r;
    if (-8.0..=0.0).contains(&arg) {
        (arg.exp(), signed_r, 0)
    } else {
        // A NaN interval cannot certify: use the common exact fallback for this
        // hit and reset the chain so the next valid hit is a fresh anchor.
        (f64::NAN, 0.0, usize::MAX)
    }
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
            steps_since_anchor: usize::MAX,
        }
    }

    /// A gap breaks the chain; only consecutive hit depths can share a phasor.
    #[inline]
    pub(super) fn skip(&mut self) {
        self.steps_since_anchor = usize::MAX;
    }

    /// Evaluate the exact phase argument only at an anchor, keeping the
    /// recurrence itself unrotated across a change of caustic branch.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(super) fn next(
        &mut self,
        shift: bool,
        base_phase: f64,
        omega_delay: impl FnOnce() -> f64,
    ) -> Option<(f64, f64)> {
        if self.steps_since_anchor < PHASE_REANCHOR_INTERVAL {
            (self.cos, self.sin) = (
                self.cos * self.step_cos - self.sin * self.step_sin,
                self.sin * self.step_cos + self.cos * self.step_sin,
            );
            self.steps_since_anchor += 1;
            observe!(|t| {
                t.recurrence_steps += 1;
                t.caustic_rotation_steps += usize::from(shift);
            });
        } else {
            let Some((cos, sin)) = phase_anchor_values(omega_delay(), base_phase) else {
                self.skip();
                return None;
            };
            observe!(|t| {
                t.reanchors_after_interval +=
                    usize::from(self.steps_since_anchor == PHASE_REANCHOR_INTERVAL);
                t.caustic_rotation_anchors += usize::from(shift);
            });
            self.cos = cos;
            self.sin = sin;
            self.steps_since_anchor = 0;
        }
        Some(if shift {
            (-self.sin, self.cos)
        } else {
            (self.cos, self.sin)
        })
    }
}

/// Segment-wide constants for the near-field Gaussian multiplicative recurrence
/// `E_k = exp(-0.5 * (r0 + k * dr)^2)` on a uniform receiver-depth grid.
#[derive(Clone, Copy)]
pub(super) struct GaussStep {
    pub(super) dr: f64,
    pub(super) half_dr_sq: f64,
    pub(super) c_step: f64,
    pub(super) near_base: f64,
    grid_drift: f64,
}

/// Advances `exp(-0.5 * r_k^2)` across consecutive near-field uniform depths
/// using two multiplies per step (`m *= c_step; e *= m`), anchoring lazily so
/// runs of length 1 or 2 never call more `exp`s than direct evaluation.
pub(super) struct GaussRecurrence {
    dr: f64,
    half_dr_sq: f64,
    c_step: f64,
    e: f64,
    /// Holds `r0` when `steps == 0`, and the ratio `M_{k-1}` when `steps >= 1`.
    m: f64,
    steps: usize,
}

impl GaussRecurrence {
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(super) fn new(step: GaussStep) -> Self {
        Self {
            dr: step.dr,
            half_dr_sq: step.half_dr_sq,
            c_step: step.c_step,
            e: 1.0,
            m: 0.0,
            steps: usize::MAX,
        }
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(super) fn skip(&mut self) {
        self.steps = usize::MAX;
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(super) fn next(&mut self, signed_r: f64) -> f64 {
        if self.steps >= 1 && self.steps < GAUSS_REANCHOR_INTERVAL {
            self.m *= self.c_step;
            self.e *= self.m;
            self.steps += 1;
            observe!(|t| t.gauss_recurrence_steps += 1);
        } else {
            observe!(|t| t.gauss_reanchors_after_interval +=
                usize::from(self.steps == GAUSS_REANCHOR_INTERVAL));
            (self.e, self.m, self.steps) = gauss_anchor_values(
                self.steps,
                self.m,
                self.e,
                signed_r,
                self.dr,
                self.half_dr_sq,
            );
            observe!(|t| t.gauss_recurrence_steps += usize::from(self.steps == 1));
        }
        self.e
    }
}

#[allow(clippy::neg_cmp_op_on_partial_ord)]
pub(super) fn compute_gauss_step(
    grid: UniformDepthGrid,
    normal_z: f64,
    floor: f64,
    inv_floor: f64,
    base_const: f64,
    inv_abs_q0: f64,
) -> Option<GaussStep> {
    if !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&floor)
        || !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&inv_floor)
        || !normal_z.is_finite()
    {
        return None;
    }
    let near_base = (base_const * inv_abs_q0) * inv_floor;
    if !near_base.is_finite() || !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&near_base.abs()) {
        return None;
    }
    let dr = (grid.dz * normal_z) * inv_floor;
    let dr_sq = dr * dr;
    if !(dr_sq <= 8.0) {
        return None;
    }
    #[allow(clippy::cast_precision_loss)]
    let grid_drift = (GAUSS_REANCHOR_INTERVAL as f64) * (dr.abs() / grid.dz) * grid.max_step_err;
    if !(4.5 * grid_drift <= 1.0e-10) {
        return None;
    }
    Some(GaussStep {
        dr,
        half_dr_sq: 0.5 * dr_sq,
        c_step: (-dr_sq).exp(),
        near_base,
        grid_drift,
    })
}

/// Shorter windows rarely repay range certification and the anchor `sin_cos`.
pub(super) const FAST_MIN_WINDOW_DEPTHS: usize = 12;

#[derive(Clone, Copy)]
pub(super) struct StepPhasor {
    pub(super) cos: f64,
    pub(super) sin: f64,
    dtheta_abs: f64,
    grid_phase_err: f64,
}

pub(super) fn compute_step_phasor(
    grid: UniformDepthGrid,
    previous: &RayState,
    current: &RayState,
    tangent_z: f64,
    inv_segment_length: f64,
    delta_time_re: f64,
    angular_frequency: f64,
) -> Option<StepPhasor> {
    let dt_re_abs = delta_time_re.abs();
    let tz_abs = tangent_z.abs();
    if previous.travel_time_s.im.to_bits() != 0
        || current.travel_time_s.im.to_bits() != 0
        || !previous.travel_time_s.re.is_finite()
        || !current.travel_time_s.re.is_finite()
        || !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&angular_frequency)
        || !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&inv_segment_length)
        || (delta_time_re != 0.0 && !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&dt_re_abs))
        || (tangent_z != 0.0 && !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&tz_abs))
    {
        return None;
    }
    let seg_phase = angular_frequency * dt_re_abs;
    if seg_phase > 1.0e5 {
        return None;
    }
    let dt_per_m = (tangent_z * inv_segment_length) * delta_time_re;
    let dtheta = -(angular_frequency * (grid.dz * dt_per_m));
    let dtheta_abs = dtheta.abs();
    if dtheta_abs > 1.0e3 {
        return None;
    }
    #[allow(clippy::cast_precision_loss)]
    let grid_phase_err =
        PHASE_REANCHOR_INTERVAL as f64 * (dtheta_abs / grid.dz) * grid.max_step_err;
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

/// [`FastRangePlan`] bounds the value by `1e18` and the error below by `1e-42`.
/// Thus both rounded endpoints are finite, and an interval crossing zero
/// cannot pass just because `+0.0 == -0.0`.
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
    /// Guaranteed miss/hit boundary: `diff <= -miss_margin` proves the exact path rejects,
    /// `diff > miss_margin` proves the exact path accepts.
    pub(super) miss_margin: f64,
    /// Upper bound on coherent `(re, im)` error relative to `|amplitude|` (Gaussian)
    /// or `|constant|` (Hat), covering amplitude, weight, and recurrence phase.
    pub(super) coherent_err: f64,
    /// Phase-only kernel tolerance; far hits incur no Gaussian recurrence error.
    pub(super) far_coherent_err: f64,
    pub(super) caustic_shift: bool,
    pub(super) use_gauss_recurrence: bool,
}

pub(super) fn same_sign(a: f64, b: f64) -> bool {
    (a > 0.0 && b > 0.0) || (a < 0.0 && b < 0.0)
}

/// A lossless step alone is not a certificate. Bound the projection, phase
/// drift and variation of q over the *actual* depth interval before rounding.
#[inline]
#[allow(clippy::neg_cmp_op_on_partial_ord, clippy::too_many_lines)]
pub(super) fn range_fast_field_plan<B: BeamProfile>(
    depths: &[f64],
    segment: &Segment<B>,
    ctx: &RangeHitContext<'_>,
    fast: &FastSegment,
) -> Option<FastRangePlan> {
    let first_depth = *depths.first()?;
    let last_depth = *depths.last()?;
    if !ctx.range_dot_n.is_finite() {
        return None;
    }
    let previous = ctx.previous;
    let tangent_z = segment.tangent[1];
    let angular_frequency = ctx.angular_frequency;
    let range_dot_t = ctx.range_dot_t;
    let inv_segment_length = fast.inv_length;
    let delta_q = segment.delta_q;
    let delta_time = segment.delta_time;
    let d0 = first_depth - previous.position_m[1];
    let d1 = last_depth - previous.position_m[1];
    let f0 = (range_dot_t + d0 * tangent_z) * inv_segment_length;
    let f1 = (range_dot_t + d1 * tangent_z) * inv_segment_length;
    if !f0.is_finite() || !f1.is_finite() {
        return None;
    }
    // Reject near-overflow fractions so the exact path's `projection / segment_length`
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
    let a0 = wt0 - segment.base_phase;
    let a1 = wt1 - segment.base_phase;
    let frac_phase_span = angular_frequency * delta_time.re.abs() * max_f;
    let max_wt = wt0.abs().max(wt1.abs());
    let max_a = a0.abs().max(a1.abs());
    // Leave room for the exact path's caustic shift (pi/2) and argument rounding.
    if !(max_wt <= 1.0e7 && max_a <= 1.0e7 - 2.0 && frac_phase_span <= 1.0e5) {
        return None;
    }
    // The exact path evaluates `range_dot_t + (z - prev_z) * tangent_z` per depth,
    // whereas recurrence advances by `m * dz * tangent_z` from the anchor.
    // Bound any cancellation rounding between `range_dot_t` and `depth_delta * tz`.
    let depth_scale = first_depth.abs().max(last_depth.abs()) + previous.position_m[1].abs();
    let proj_scale_f = (range_dot_t.abs() + depth_scale * tangent_z.abs()) * inv_segment_length;
    let recurrence_proj_span = angular_frequency * delta_time.re.abs() * proj_scale_f;
    // On the release libms we assume sin_cos within 4 ULP per component on
    // [-1e7, 1e7]. Fast and exact arguments can differ: the 320*EPSILON term
    // budgets both evaluations (up to 8 ULP), step-phasor error and up to 64
    // complex multiplies. The other terms cover argument and grid errors.
    let phase_err = 1.5
        * (f64::EPSILON
            * (2.0 * max_wt
                + 1.5 * max_a
                + 4.0 * frac_phase_span
                + 3.0 * recurrence_proj_span
                + 224.0 * fast.phasor.dtheta_abs
                + 320.0)
            + fast.phasor.grid_phase_err);

    // `q(z)` is affine across the sorted depth window; checking both endpoints
    // guarantees sign invariance (constant `caustic_shift`), normal dynamic range,
    // and tight relative `|q|` error (`q_rel <= 9e-11`).
    let q_w0 = previous.q[0] + f0 * delta_q;
    let q_w1 = previous.q[0] + f1 * delta_q;
    if !same_sign(q_w0, q_w1) {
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
    let amp_err = if B::IS_HAT {
        1.52 * q_rel + 12.0 * f64::EPSILON
    } else {
        // At 4 sigma, |d ln(weight)/d ln(sigma)| <= 16 for the exponential.
        // The 80*EPSILON budget includes both libm exp errors (up to 8 ULP total).
        18.0 * q_rel + 80.0 * f64::EPSILON
    };
    let envelope = |amp| 1.1 * (amp + phase_err) + 8.0 * f64::EPSILON;
    let far_coherent_err = envelope(amp_err);
    let mut coherent_err = far_coherent_err;
    let mut use_gauss_recurrence = false;
    if !B::IS_HAT
        && min_abs_q * ctx.inv_abs_q0 < segment.profile.floor()
        && let Some(gauss) = fast.gauss
    {
        let normal_proj_scale = (ctx.range_dot_n.abs() + depth_scale * segment.normal[1].abs())
            * segment.profile.inv_floor();
        // Budget both endpoint projections (subtract, multiply, add, scale),
        // and k rounded dr steps. The unit term covers absolute underflow errors
        // even after scaling by inv_floor <= 1e40. For |r|<=4 the log change
        // is <=4*delta_r + delta_r²/2; at the admitted cutoff 4.5*delta_r
        // covers expm1 of that change and its product with the step error.
        // Consecutive interior hits therefore keep E near [exp(-8),1] and
        // their ratios normal; the recurrence multiply bounds apply throughout.
        #[allow(clippy::cast_precision_loss)]
        let delta_r = gauss.grid_drift
            + 6.0
                * f64::EPSILON
                * (1.0 + normal_proj_scale + (GAUSS_REANCHOR_INTERVAL as f64) * gauss.dr.abs());
        let gauss_err = GAUSS_STEP_ERR + 4.5 * delta_r;
        if gauss_err <= 1.0e-8 {
            coherent_err = envelope(amp_err + gauss_err);
            use_gauss_recurrence = true;
        }
    }
    if !(coherent_err <= 1.0e-5) {
        return None;
    }

    let cutoff_multiplier = B::CUTOFF;
    let max_sigma = (max_abs_q * ctx.inv_abs_q0).max(segment.profile.floor());
    let max_cutoff = cutoff_multiplier * max_sigma;
    let err_scale = max_cutoff + cutoff_multiplier * q_scale_max * ctx.inv_abs_q0;
    let miss_margin = 64.0 * f64::EPSILON * err_scale;
    if !miss_margin.is_finite() {
        return None;
    }

    let base_const = fast.base_const;
    let base_const_sq = base_const * base_const;
    let min_scale_w = if B::IS_HAT {
        1.0
    } else if segment.profile.inv_floor() == 0.0 {
        3.3e-4
    } else {
        // `exp(-8) > 3.3e-4`, so every accepted Gaussian hit has
        // `|amplitude| >= 3.3e-4 * min_constant * min_scale_w`.
        3.3e-4 * ((min_abs_q * ctx.inv_abs_q0) * segment.profile.inv_floor()).min(1.0)
    };
    // Use the smaller tolerance even in mixed windows: the signed-zero
    // premise must hold for the actual interval passed on every far hit.
    let tol_factor = base_const * min_scale_w * far_coherent_err;
    // Require `normal_f32_range` for `certified_complex32_normal`:
    // - `base_const^2 <= 1e36 * min_abs_q` => `|re|, |im| <= 1e18` (finite `f32`, far below `f32::MAX`),
    // - `(base_const * min_scale_w * far_coherent_err)^2 >= 1e-84 * max_abs_q` =>
    //   `tol >= 1e-42 >> 0.5 * f32::MIN_SUBNORMAL` (cannot straddle `-0.0`/`+0.0`).
    // Checking squared inequalities avoids `sqrt` and `fdiv` per range.
    if !(base_const_sq <= 1.0e36 * min_abs_q && tol_factor * tol_factor >= 1.0e-84 * max_abs_q) {
        return None;
    }

    let caustic_shift = super::crosses_caustic(q_w0, previous.q[0]);
    Some(FastRangePlan {
        miss_margin,
        coherent_err,
        far_coherent_err,
        caustic_shift,
        use_gauss_recurrence,
    })
}
