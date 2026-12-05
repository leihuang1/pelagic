use num_complex::Complex64;

use super::boundary::{BoundaryCurve, add, dot, scale, subtract};
use super::ssp::{SegmentState, SoundSpeedModel, SoundSpeedSample};

#[derive(Clone, Copy, Debug)]
pub(crate) struct RayState {
    pub position_m: [f64; 2],
    pub tangent: [f64; 2],
    pub p: [f64; 2],
    pub q: [f64; 2],
    pub speed_mps: f64,
    pub travel_time_s: Complex64,
    pub amplitude: f64,
    pub phase_radians: f64,
    pub top_bounces: u32,
    pub bottom_bounces: u32,
}

#[derive(Clone, Copy, Debug)]
#[allow(clippy::struct_field_names)]
pub(crate) struct StepLimits {
    pub base_step_m: f64,
    pub max_range_m: f64,
    pub max_depth_m: f64,
}

/// Specialization hook so `trace_ray` monomorphizes `step_2d` per sound-speed
/// interpolation kind instead of branching 3× per step inside one large frame.
pub(crate) trait SspKind {
    const RANGE_DEPENDENT: bool = false;

    fn evaluate(
        model: &SoundSpeedModel,
        position_m: [f64; 2],
        segments: &mut SegmentState,
    ) -> Result<SoundSpeedSample, &'static str>;
}

pub(crate) struct AnalyticMunkKind;
pub(crate) struct N2LinearKind;
pub(crate) struct CLinearKind;
pub(crate) struct PchipKind;
pub(crate) struct CubicSplineKind;
pub(crate) struct QuadrilateralKind;

impl SspKind for AnalyticMunkKind {
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn evaluate(
        _model: &SoundSpeedModel,
        position_m: [f64; 2],
        segments: &mut SegmentState,
    ) -> Result<SoundSpeedSample, &'static str> {
        Ok(SoundSpeedModel::evaluate_analytic_munk(
            position_m, segments,
        ))
    }
}

impl SspKind for N2LinearKind {
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn evaluate(
        model: &SoundSpeedModel,
        position_m: [f64; 2],
        segments: &mut SegmentState,
    ) -> Result<SoundSpeedSample, &'static str> {
        Ok(model.evaluate_n2_linear(position_m, segments))
    }
}

impl SspKind for CLinearKind {
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn evaluate(
        model: &SoundSpeedModel,
        position_m: [f64; 2],
        segments: &mut SegmentState,
    ) -> Result<SoundSpeedSample, &'static str> {
        Ok(model.evaluate_c_linear(position_m, segments))
    }
}

impl SspKind for PchipKind {
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn evaluate(
        model: &SoundSpeedModel,
        position_m: [f64; 2],
        segments: &mut SegmentState,
    ) -> Result<SoundSpeedSample, &'static str> {
        Ok(model.evaluate_pchip(position_m, segments))
    }
}

impl SspKind for CubicSplineKind {
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn evaluate(
        model: &SoundSpeedModel,
        position_m: [f64; 2],
        segments: &mut SegmentState,
    ) -> Result<SoundSpeedSample, &'static str> {
        Ok(model.evaluate_cubic_spline(position_m, segments))
    }
}

impl SspKind for QuadrilateralKind {
    const RANGE_DEPENDENT: bool = true;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn evaluate(
        model: &SoundSpeedModel,
        position_m: [f64; 2],
        segments: &mut SegmentState,
    ) -> Result<SoundSpeedSample, &'static str> {
        model.evaluate_quadrilateral(position_m, segments)
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn step_2d<K: SspKind>(
    initial: RayState,
    sound_speed: &SoundSpeedModel,
    segments: &mut SegmentState,
    top: &BoundaryCurve,
    top_segment: usize,
    bottom: &BoundaryCurve,
    bottom_segment: usize,
    limits: StepLimits,
    consecutive_small_steps: &mut usize,
) -> Result<RayState, &'static str> {
    let sample0 = K::evaluate(sound_speed, initial.position_m, segments)?;
    let c0_squared = sample0.speed_mps * sample0.speed_mps;
    let curvature0 = normal_curvature(&initial, &sample0);
    let initial_segments = *segments;
    let mut step_m = limits.base_step_m;
    let unit_tangent0 = scale(initial.tangent, sample0.speed_mps);
    reduce_step::<K>(
        initial.position_m,
        unit_tangent0,
        initial_segments,
        sound_speed,
        top,
        top_segment,
        bottom,
        bottom_segment,
        limits,
        &mut step_m,
        consecutive_small_steps,
    );
    let half_step = 0.5 * step_m;

    let midpoint = RayState {
        position_m: add(initial.position_m, scale(unit_tangent0, half_step)),
        tangent: subtract(
            initial.tangent,
            scale(sample0.gradient, half_step / c0_squared),
        ),
        p: subtract(initial.p, scale(initial.q, half_step * curvature0)),
        q: add(initial.q, scale(initial.p, half_step * sample0.speed_mps)),
        ..initial
    };

    let sample1 = K::evaluate(sound_speed, midpoint.position_m, segments)?;
    let c1_squared = sample1.speed_mps * sample1.speed_mps;
    let curvature1 = normal_curvature(&midpoint, &sample1);
    let unit_tangent1 = scale(midpoint.tangent, sample1.speed_mps);
    reduce_step::<K>(
        initial.position_m,
        unit_tangent1,
        initial_segments,
        sound_speed,
        top,
        top_segment,
        bottom,
        bottom_segment,
        limits,
        &mut step_m,
        consecutive_small_steps,
    );

    let full_step = 2.0 * half_step;
    let (weighted_initial_step, weighted_midpoint_step) = step_weights(step_m, full_step);
    let initial_tangent_step = if weighted_initial_step == 0.0
        && weighted_initial_step.is_sign_positive()
        && c0_squared > 0.0
        && c0_squared.is_finite()
    {
        0.0
    } else {
        weighted_initial_step / c0_squared
    };
    let mut final_state = RayState {
        position_m: add(
            add(
                initial.position_m,
                scale(unit_tangent0, weighted_initial_step),
            ),
            scale(unit_tangent1, weighted_midpoint_step),
        ),
        tangent: subtract(
            subtract(
                initial.tangent,
                scale(sample0.gradient, initial_tangent_step),
            ),
            scale(sample1.gradient, weighted_midpoint_step / c1_squared),
        ),
        p: subtract(
            subtract(
                initial.p,
                scale(initial.q, weighted_initial_step * curvature0),
            ),
            scale(midpoint.q, weighted_midpoint_step * curvature1),
        ),
        q: add(
            add(
                initial.q,
                scale(initial.p, weighted_initial_step * sample0.speed_mps),
            ),
            scale(midpoint.p, weighted_midpoint_step * sample1.speed_mps),
        ),
        travel_time_s: initial.travel_time_s
            + real_div_complex(
                weighted_initial_step,
                sample0.speed_mps,
                sample0.imaginary_speed_mps,
                c0_squared,
            )
            + real_div_complex(
                weighted_midpoint_step,
                sample1.speed_mps,
                sample1.imaginary_speed_mps,
                c1_squared,
            ),
        ..initial
    };

    let sample2 = K::evaluate(sound_speed, final_state.position_m, segments)?;
    final_state.speed_mps = sample2.speed_mps;
    if *segments != initial_segments {
        let gradient_jump = subtract(sample2.gradient, sample0.gradient);
        let ray_normal = [-final_state.tangent[1], final_state.tangent[0]];
        let normal_jump = dot(gradient_jump, ray_normal);
        let tangent_jump = dot(gradient_jump, final_state.tangent);
        let incidence_tangent = if segments.depth == initial_segments.depth {
            -final_state.tangent[1] / final_state.tangent[0]
        } else {
            final_state.tangent[0] / final_state.tangent[1]
        };
        let curvature_jump = incidence_tangent
            * (2.0 * normal_jump - incidence_tangent * tangent_jump)
            / sample2.speed_mps;
        final_state.p = subtract(final_state.p, scale(final_state.q, curvature_jump));
    }

    if state_is_finite(final_state) {
        Ok(final_state)
    } else {
        Err("ray integrator produced a non-finite state")
    }
}

/// Computes `(step_m * (1 - step_m / full_step), step_m * (step_m / full_step))`
/// bit for bit, skipping the division when `step_m` is positive, finite, and
/// bit-identical to `full_step` (so `step_m / full_step == 1.0` exactly).
#[inline(always)]
#[allow(clippy::inline_always)]
fn step_weights(step_m: f64, full_step: f64) -> (f64, f64) {
    if step_m > 0.0 && step_m.is_finite() && step_m.to_bits() == full_step.to_bits() {
        (0.0, step_m)
    } else {
        let midpoint_weight = step_m / full_step;
        let initial_weight = 1.0 - midpoint_weight;
        (step_m * initial_weight, step_m * midpoint_weight)
    }
}

/// `numerator / Complex64::new(re, im)` bit for bit, reusing `re_squared` and
/// skipping the imaginary division (or all divisions when `numerator == 0.0`)
/// when the sound speed has no attenuation (`im == +0.0`).
#[inline(always)]
#[allow(clippy::inline_always)]
fn real_div_complex(numerator: f64, re: f64, im: f64, re_squared: f64) -> Complex64 {
    if im.to_bits() == 0
        && re > 0.0
        && re_squared > 0.0
        && re_squared.is_finite()
        && numerator.is_finite()
        && numerator.is_sign_positive()
    {
        if numerator == 0.0 {
            Complex64::new(0.0, 0.0)
        } else {
            Complex64::new((numerator * re) / re_squared, 0.0)
        }
    } else {
        numerator / Complex64::new(re, im)
    }
}

fn normal_curvature(ray: &RayState, sample: &super::ssp::SoundSpeedSample) -> f64 {
    sample.c_rr * ray.tangent[1].powi(2) - 2.0 * sample.c_rz * ray.tangent[0] * ray.tangent[1]
        + sample.c_zz * ray.tangent[0].powi(2)
}

// Measured hot path: called twice in every ray step.
#[allow(clippy::too_many_arguments, clippy::inline_always)]
#[inline(always)]
fn reduce_step<K: SspKind>(
    initial_position_m: [f64; 2],
    unit_tangent: [f64; 2],
    initial_segments: SegmentState,
    sound_speed: &SoundSpeedModel,
    top: &BoundaryCurve,
    top_segment: usize,
    bottom: &BoundaryCurve,
    bottom_segment: usize,
    limits: StepLimits,
    step_m: &mut f64,
    consecutive_small_steps: &mut usize,
) {
    let trial_position_m = add(initial_position_m, scale(unit_tangent, *step_m));
    let mut interface_step = f64::MAX;
    if unit_tangent[1].abs() > f64::EPSILON {
        if sound_speed.depth_interface(initial_segments.depth) > trial_position_m[1] {
            interface_step = (sound_speed.depth_interface(initial_segments.depth)
                - initial_position_m[1])
                / unit_tangent[1];
        } else if sound_speed.depth_interface(initial_segments.depth + 1) < trial_position_m[1] {
            interface_step = (sound_speed.depth_interface(initial_segments.depth + 1)
                - initial_position_m[1])
                / unit_tangent[1];
        }
    }

    let top_boundary = top.segment(top_segment);
    let mut top_step = f64::MAX;
    if dot(
        top_boundary.normal,
        subtract(trial_position_m, top_boundary.origin_m),
    ) > f64::EPSILON
    {
        top_step = -dot(
            subtract(initial_position_m, top_boundary.origin_m),
            top_boundary.normal,
        ) / dot(unit_tangent, top_boundary.normal);
    }

    let bottom_boundary = bottom.segment(bottom_segment);
    let mut bottom_step = f64::MAX;
    if dot(
        bottom_boundary.normal,
        subtract(trial_position_m, bottom_boundary.origin_m),
    ) > f64::EPSILON
    {
        bottom_step = -dot(
            subtract(initial_position_m, bottom_boundary.origin_m),
            bottom_boundary.normal,
        ) / dot(unit_tangent, bottom_boundary.normal);
    }

    let top_interval = top.range_interval(top_segment);
    let bottom_interval = bottom.range_interval(bottom_segment);
    let mut range_interval = [
        top_interval[0].max(bottom_interval[0]),
        top_interval[1].min(bottom_interval[1]),
    ];
    if K::RANGE_DEPENDENT {
        range_interval[0] = range_interval[0].max(
            sound_speed
                .range_interface(initial_segments.range)
                .expect("range-dependent model"),
        );
        range_interval[1] = range_interval[1].min(
            sound_speed
                .range_interface(initial_segments.range + 1)
                .expect("range-dependent model"),
        );
    }
    let mut segment_step = f64::MAX;
    if unit_tangent[0].abs() > f64::EPSILON {
        if trial_position_m[0] < range_interval[0] {
            segment_step = -(initial_position_m[0] - range_interval[0]) / unit_tangent[0];
        } else if trial_position_m[0] > range_interval[1] {
            segment_step = -(initial_position_m[0] - range_interval[1]) / unit_tangent[0];
        }
    }

    let range_box_step = if trial_position_m[0].abs() > limits.max_range_m {
        (limits.max_range_m - initial_position_m[0].abs()) / unit_tangent[0].abs()
    } else {
        f64::MAX
    };
    let depth_box_step = if trial_position_m[1].abs() > limits.max_depth_m {
        (limits.max_depth_m - initial_position_m[1].abs()) / unit_tangent[1].abs()
    } else {
        f64::MAX
    };

    *step_m = step_m
        .min(interface_step)
        .min(top_step)
        .min(bottom_step)
        .min(segment_step)
        .min(range_box_step)
        .min(depth_box_step);
    if *step_m < 1.0e-4 * limits.base_step_m {
        *step_m = 1.0e-4 * limits.base_step_m;
        *consecutive_small_steps += 1;
    } else {
        *consecutive_small_steps = 0;
    }
}

fn state_is_finite(state: RayState) -> bool {
    state.position_m.iter().all(|value| value.is_finite())
        && state.tangent.iter().all(|value| value.is_finite())
        && state.p.iter().all(|value| value.is_finite())
        && state.q.iter().all(|value| value.is_finite())
        && state.speed_mps.is_finite()
        && state.travel_time_s.re.is_finite()
        && state.travel_time_s.im.is_finite()
        && state.amplitude.is_finite()
        && state.phase_radians.is_finite()
}

#[cfg(test)]
mod tests {
    use super::{real_div_complex, step_weights};
    use num_complex::Complex64;

    #[test]
    fn step_weights_matches_reference_bit_for_bit() {
        let values = [
            0.0,
            -0.0,
            f64::from_bits(1),
            f64::from_bits(2),
            f64::from_bits(3),
            f64::MIN_POSITIVE,
            1.0e-12,
            1.0,
            50.0,
            -50.0,
            f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
        ];
        for &step_m in &values {
            for &full_step in &values {
                let fast = step_weights(step_m, full_step);
                let midpoint_weight = step_m / full_step;
                let initial_weight = 1.0 - midpoint_weight;
                let reference = (step_m * initial_weight, step_m * midpoint_weight);
                assert_eq!(
                    (fast.0.to_bits(), fast.1.to_bits()),
                    (reference.0.to_bits(), reference.1.to_bits()),
                    "step_m={step_m:?} full_step={full_step:?}"
                );
            }
        }
    }

    #[test]
    fn real_div_complex_matches_num_complex_bit_for_bit() {
        let numerators = [
            0.0,
            -0.0,
            1.0e-300,
            1.0,
            500.0,
            1.234_567_89e5,
            f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
        ];
        let reals = [
            0.0,
            -0.0,
            1.0e-300,
            1500.0,
            1548.52,
            -1500.0,
            f64::MAX,
            f64::INFINITY,
            f64::NAN,
        ];
        let imags = [0.0, -0.0, 1.0e-300, 0.01, -0.01, f64::INFINITY, f64::NAN];
        for &n in &numerators {
            for &re in &reals {
                for &im in &imags {
                    let fast = real_div_complex(n, re, im, re * re);
                    let reference = n / Complex64::new(re, im);
                    assert_eq!(
                        (fast.re.to_bits(), fast.im.to_bits()),
                        (reference.re.to_bits(), reference.im.to_bits()),
                        "n={n:?} re={re:?} im={im:?}"
                    );
                }
            }
        }
    }
}
