//! Geometric beam influence on Cartesian receiver coordinates.
pub(super) mod fast_plan;
mod routing;
mod sink;
#[cfg(test)]
pub(super) mod testing;
#[cfg(test)]
mod tests;

use super::{
    Case, Complex32, Complex64, PI, RayState, ReceiverGrid, Recorder, SourceGeometry,
    coherent_field_contribution, crosses_caustic, depth_window, incoherent_field_contribution,
    segment_angle_degrees, spacing,
};
use fast_plan::{
    FAST_MAX_NORMAL, FAST_MIN_NORMAL, FAST_MIN_WINDOW_DEPTHS, FastRangePlan, PhaseRecurrence,
    StepPhasor, UniformDepthGrid, certified_complex32_normal, compute_step_phasor, fast_exp_neg8,
    range_fast_field_plan,
};
use routing::{can_use_fast_cartesian_field, fast_min_hit_width_steps, segment_range_tier};
use sink::{InfluenceSink, dispatch_cartesian};
use std::sync::atomic::AtomicBool;
#[cfg(test)]
use testing::{bump_fast_path_telemetry, force_exact_p1};

#[cfg(not(test))]
#[inline(always)]
#[allow(clippy::inline_always)]
const fn force_exact_p1() -> bool {
    false
}

trait CartesianKernel {
    fn run<S: InfluenceSink>(
        case: &Case,
        states: &[RayState],
        launch_angle_radians: f64,
        angular_spacing_radians: f64,
        sorted: bool,
        uniform_depth_grid: Option<UniformDepthGrid>,
        sink: &mut S,
    ) -> Result<(), &'static str>;
}

struct GeoHatCartesian;

impl CartesianKernel for GeoHatCartesian {
    fn run<S: InfluenceSink>(
        case: &Case,
        states: &[RayState],
        launch_angle_radians: f64,
        angular_spacing_radians: f64,
        sorted: bool,
        uniform_depth_grid: Option<UniformDepthGrid>,
        sink: &mut S,
    ) -> Result<(), &'static str> {
        if can_use_fast_cartesian_field::<S>(
            true,
            case,
            states,
            angular_spacing_radians,
            sorted,
            uniform_depth_grid,
        ) {
            geo_hat_cartesian_with::<S, true>(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                uniform_depth_grid,
                sink,
            )
        } else {
            geo_hat_cartesian_with::<S, false>(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                sink,
            )
        }
    }
}

struct GeoGaussianCartesian;

impl CartesianKernel for GeoGaussianCartesian {
    fn run<S: InfluenceSink>(
        case: &Case,
        states: &[RayState],
        launch_angle_radians: f64,
        angular_spacing_radians: f64,
        sorted: bool,
        uniform_depth_grid: Option<UniformDepthGrid>,
        sink: &mut S,
    ) -> Result<(), &'static str> {
        if can_use_fast_cartesian_field::<S>(
            false,
            case,
            states,
            angular_spacing_radians,
            sorted,
            uniform_depth_grid,
        ) {
            geo_gaussian_cartesian_with::<S, true>(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                uniform_depth_grid,
                sink,
            )
        } else {
            geo_gaussian_cartesian_with::<S, false>(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                sink,
            )
        }
    }
}

/// Single source of truth for exact P1 Hat hit geometry (`normal_distance < radius`).
#[inline(always)]
#[allow(clippy::too_many_arguments, clippy::inline_always)]
fn eval_hat_exact_geometry(
    depth_delta: f64,
    range_dot_t: f64,
    range_dot_n: f64,
    tangent_z: f64,
    normal_z: f64,
    segment_length: f64,
    previous_q: f64,
    delta_q: f64,
    q0: f64,
) -> Option<(f64, f64, f64, f64)> {
    let fraction = (range_dot_t + depth_delta * tangent_z) / segment_length;
    let normal_distance = (range_dot_n + depth_delta * normal_z).abs();
    let interpolated_q = previous_q + fraction * delta_q;
    let radius = (interpolated_q / q0).abs();
    if normal_distance >= radius {
        None
    } else {
        Some((fraction, interpolated_q, radius, normal_distance))
    }
}

/// Single source of truth for exact P1 Hat amplitude, incoherent intensity, and caustic shift.
#[inline(always)]
#[allow(clippy::too_many_arguments, clippy::inline_always)]
fn eval_hat_exact_amplitude(
    needs_incoherent: bool,
    ratio: f64,
    speed_mps: f64,
    ray_amplitude: f64,
    interpolated_q: f64,
    radius: f64,
    normal_distance: f64,
    q_old_pos: bool,
    q_old_neg: bool,
) -> (f64, f64, bool) {
    let constant = ratio * (speed_mps / interpolated_q.abs()).sqrt() * ray_amplitude;
    let hat_weight = (radius - normal_distance) / radius;
    let amplitude = constant * hat_weight;
    let caustic_shift =
        (q_old_pos && interpolated_q <= 0.0) || (q_old_neg && interpolated_q >= 0.0);
    let incoherent = if needs_incoherent {
        constant.powi(2) * hat_weight
    } else {
        0.0
    };
    (amplitude, incoherent, caustic_shift)
}

/// Single source of truth for exact P1 Gaussian hit geometry (`normal_distance < 4 * sigma`).
#[inline(always)]
#[allow(clippy::too_many_arguments, clippy::inline_always)]
fn eval_gaussian_exact_geometry(
    depth_delta: f64,
    range_dot_t: f64,
    range_dot_n: f64,
    tangent_z: f64,
    normal_z: f64,
    segment_length: f64,
    previous_q: f64,
    delta_q: f64,
    q0: f64,
    diffraction_floor: f64,
) -> Option<(f64, f64, f64, f64)> {
    let fraction = (range_dot_t + depth_delta * tangent_z) / segment_length;
    let normal_distance = (range_dot_n + depth_delta * normal_z).abs();
    let interpolated_q = previous_q + fraction * delta_q;
    let mut sigma = (interpolated_q / q0).abs();
    sigma = sigma.max(diffraction_floor);
    if normal_distance >= 4.0 * sigma {
        None
    } else {
        Some((fraction, interpolated_q, sigma, normal_distance))
    }
}

/// Single source of truth for exact P1 Gaussian amplitude, incoherent intensity, and caustic shift.
#[inline(always)]
#[allow(clippy::too_many_arguments, clippy::inline_always)]
fn eval_gaussian_exact_amplitude(
    needs_incoherent: bool,
    q0: f64,
    sqrt_two_pi: f64,
    ratio: f64,
    speed_mps: f64,
    ray_amplitude: f64,
    interpolated_q: f64,
    sigma: f64,
    normal_distance: f64,
    q_old_pos: bool,
    q_old_neg: bool,
) -> (f64, f64, bool) {
    let spreading = (q0 / interpolated_q).abs();
    let constant = ratio * (speed_mps / interpolated_q.abs()).sqrt() * ray_amplitude;
    let gaussian_weight = (-0.5 * (normal_distance / sigma).powi(2)).exp() / (sigma * spreading);
    let amplitude = constant * gaussian_weight;
    let caustic_shift =
        (q_old_pos && interpolated_q <= 0.0) || (q_old_neg && interpolated_q >= 0.0);
    let incoherent = if needs_incoherent {
        sqrt_two_pi * constant.powi(2) * gaussian_weight
    } else {
        0.0
    };
    (amplitude, incoherent, caustic_shift)
}

/// Pure cold fallback for computing a field cell contribution when a fast
/// path encounters degenerate or boundary-ambiguous values, keeping `sink` and
/// `PhaseRecurrence` scalar-replaced in registers on the hot path.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn field_contribution_cold(
    coherent: bool,
    amplitude: f64,
    incoherent_intensity: f64,
    base_phase: f64,
    caustic_shift: bool,
    previous_time: Complex64,
    delta_time: Complex64,
    fraction: f64,
    angular_frequency: f64,
) -> Complex32 {
    let delay = previous_time + fraction * delta_time;
    if coherent {
        let phase = if caustic_shift {
            base_phase + PI / 2.0
        } else {
            base_phase
        };
        coherent_field_contribution(amplitude, phase, delay, angular_frequency)
    } else {
        incoherent_field_contribution(incoherent_intensity, delay.im, angular_frequency)
    }
}

#[cold]
#[inline(never)]
fn hat_field_exact_cold(
    coherent: bool,
    depth_delta: f64,
    geom: &HatSegment,
    ctx: &RangeHitContext<'_>,
) -> Option<Complex32> {
    let (fraction, interpolated_q, radius, normal_distance) = eval_hat_exact_geometry(
        depth_delta,
        ctx.range_dot_t,
        ctx.range_dot_n,
        geom.tangent[1],
        geom.normal[1],
        geom.segment_length,
        ctx.previous.q[0],
        geom.delta_q,
        ctx.q0,
    )?;
    let (amplitude, incoherent, caustic_shift) = eval_hat_exact_amplitude(
        !coherent,
        ctx.ratio,
        ctx.current.speed_mps,
        ctx.current.amplitude,
        interpolated_q,
        radius,
        normal_distance,
        ctx.q_old_pos,
        ctx.q_old_neg,
    );
    Some(field_contribution_cold(
        coherent,
        amplitude,
        incoherent,
        geom.base_phase,
        caustic_shift,
        ctx.previous.travel_time_s,
        geom.delta_time,
        fraction,
        ctx.angular_frequency,
    ))
}

#[cold]
#[inline(never)]
fn gaussian_field_exact_cold(
    coherent: bool,
    depth_delta: f64,
    sqrt_two_pi: f64,
    geom: &GaussianSegment,
    ctx: &RangeHitContext<'_>,
) -> Option<Complex32> {
    let (fraction, interpolated_q, sigma, normal_distance) = eval_gaussian_exact_geometry(
        depth_delta,
        ctx.range_dot_t,
        ctx.range_dot_n,
        geom.tangent[1],
        geom.normal[1],
        geom.segment_length,
        ctx.previous.q[0],
        geom.delta_q,
        ctx.q0,
        geom.diffraction_floor,
    )?;
    let (amplitude, incoherent, caustic_shift) = eval_gaussian_exact_amplitude(
        !coherent,
        ctx.q0,
        sqrt_two_pi,
        ctx.ratio,
        ctx.current.speed_mps,
        ctx.current.amplitude,
        interpolated_q,
        sigma,
        normal_distance,
        ctx.q_old_pos,
        ctx.q_old_neg,
    );
    Some(field_contribution_cold(
        coherent,
        amplitude,
        incoherent,
        geom.base_phase,
        caustic_shift,
        ctx.previous.travel_time_s,
        geom.delta_time,
        fraction,
        ctx.angular_frequency,
    ))
}

/// Per-(segment, `receiver_range`) invariants shared across all receiver depths
/// in a Cartesian geometric beam loop. Borrows `previous`/`current` directly from
/// the ray trajectory slice to avoid copying `RayState` per receiver range.
#[derive(Clone, Copy)]
struct RangeHitContext<'a> {
    state_index: usize,
    previous: &'a RayState,
    current: &'a RayState,
    range_dot_t: f64,
    range_dot_n: f64,
    q0: f64,
    inv_abs_q0: f64,
    ratio: f64,
    q_old_pos: bool,
    q_old_neg: bool,
    launch_angle_degrees: f64,
    frequency_hz: f64,
    angular_frequency: f64,
}

#[inline(always)]
#[allow(clippy::too_many_arguments, clippy::inline_always)]
fn emit_cartesian_hit<S: InfluenceSink>(
    sink: &mut S,
    cell_index: usize,
    ctx: &RangeHitContext<'_>,
    tangent: [f64; 2],
    delta_time: Complex64,
    base_phase: f64,
    fraction: f64,
    amplitude: f64,
    incoherent: f64,
    caustic_shift: bool,
    receiver_angle_degrees: &mut Option<f64>,
) -> Result<(), &'static str> {
    let delay = ctx.previous.travel_time_s + fraction * delta_time;
    let phase = if caustic_shift {
        base_phase + PI / 2.0
    } else {
        base_phase
    };
    let receiver_angle = if S::NEEDS_RECEIVER_ANGLE {
        *receiver_angle_degrees.get_or_insert_with(|| segment_angle_degrees(tangent))
    } else {
        0.0
    };
    sink.record_hit(
        cell_index,
        ctx.state_index,
        amplitude,
        phase,
        delay,
        ctx.launch_angle_degrees,
        receiver_angle,
        ctx.current.top_bounces,
        ctx.current.bottom_bounces,
        incoherent,
        ctx.frequency_hz,
        ctx.angular_frequency,
    )
}

#[allow(clippy::too_many_arguments)]
pub(in crate::solver) fn geo_hat_cartesian(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    sorted: bool,
    uniform_depth_grid: Option<UniformDepthGrid>,
    cancel: Option<&AtomicBool>,
    recorder: &mut Recorder<'_, '_>,
) -> Result<(), &'static str> {
    dispatch_cartesian::<GeoHatCartesian>(
        case,
        states,
        launch_angle_radians,
        angular_spacing_radians,
        sorted,
        uniform_depth_grid,
        cancel,
        recorder,
    )
}

#[derive(Clone, Copy)]
struct HatSegment {
    segment_length: f64,
    inv_segment_length: f64,
    tangent: [f64; 2],
    normal: [f64; 2],
    delta_q: f64,
    delta_time: Complex64,
    minimum_depth: f64,
    maximum_depth: f64,
    window_start: usize,
    window_end: usize,
    base_phase: f64,
    base_const: f64,
    step_phasor: Option<StepPhasor>,
}

/// Outcome of running a certified-`f32` coherent recurrence depth window.
/// When a window suffers repeated rounding-certification fallbacks (e.g. a
/// horizontal ray aligned to an integer half-wavelength where `sin(phase) ≈ 0`
/// across every depth), it bails out early so the caller finishes the remaining
/// depths directly on exact P1 and disables fast evaluation if consecutive
/// windows keep failing without certifying any cell.
enum FastWindowOutcome {
    Completed,
    Bailed {
        next_offset: usize,
        had_certified: bool,
    },
}

/// Evaluates a lossless coherent recurrence contribution and certifies via
/// [`certified_complex32_normal`] that the resulting finite `Complex32` is
/// bit-identical to exact P1. Returns `None` when the error interval straddles
/// an `f32` rounding midpoint or touches zero, signaling the caller to invoke
/// its cold exact P1 fallback.
#[inline(always)]
#[allow(clippy::too_many_arguments, clippy::inline_always)]
fn eval_certified_coherent_value(
    offset: usize,
    fraction: f64,
    amplitude: f64,
    coherent_err_scale: f64,
    base_phase: f64,
    delta_time: Complex64,
    ctx: &RangeHitContext<'_>,
    plan: FastRangePlan,
    recurrence: &mut PhaseRecurrence,
) -> Option<Complex32> {
    let (cos, sin) = if recurrence.can_step(offset) {
        recurrence.step(offset, plan.caustic_shift)
    } else {
        let delay_re = ctx.previous.travel_time_s.re + fraction * delta_time.re;
        recurrence.anchor(
            offset,
            delay_re,
            base_phase,
            ctx.angular_frequency,
            plan.caustic_shift,
        )?
    };
    let tol = coherent_err_scale * plan.coherent_err;
    certified_complex32_normal(amplitude * cos, amplitude * sin, tol)
}

impl HatSegment {
    /// Runs the certified-`f32` coherent recurrence depth window, bailing out
    /// early to the exact P1 suffix if repeated rounding-certification
    /// fallbacks dominate the window.
    #[inline(always)]
    #[allow(
        clippy::too_many_arguments,
        clippy::neg_cmp_op_on_partial_ord,
        clippy::inline_always
    )]
    fn accumulate_fast_window<S: InfluenceSink>(
        &self,
        sink: &mut S,
        depths: &[f64],
        base_cell: usize,
        ctx: &RangeHitContext<'_>,
        plan: FastRangePlan,
        step_phasor: StepPhasor,
    ) -> Result<FastWindowOutcome, &'static str> {
        let mut recurrence = PhaseRecurrence::new(step_phasor.cos, step_phasor.sin);
        let mut hit_count = 0_u32;
        let mut cold_rounding = 0_u32;
        for (offset, &receiver_depth) in depths[self.window_start..self.window_end]
            .iter()
            .enumerate()
        {
            let cell_index = base_cell + self.window_start + offset;
            let depth_delta = receiver_depth - ctx.previous.position_m[1];
            let fraction =
                (ctx.range_dot_t + depth_delta * self.tangent[1]) * self.inv_segment_length;
            let normal_distance = (ctx.range_dot_n + depth_delta * self.normal[1]).abs();
            let abs_q = (ctx.previous.q[0] + fraction * self.delta_q).abs();
            let radius = abs_q * ctx.inv_abs_q0;
            let diff = radius - normal_distance;
            if diff <= -plan.miss_margin {
                continue;
            }
            let is_rounding_miss = if diff > plan.miss_margin {
                hit_count += 1;
                let constant = self.base_const / abs_q.sqrt();
                let amplitude = constant * (diff / radius);
                if let Some(v) = eval_certified_coherent_value(
                    offset,
                    fraction,
                    amplitude,
                    constant.abs(),
                    self.base_phase,
                    self.delta_time,
                    ctx,
                    plan,
                    &mut recurrence,
                ) {
                    #[cfg(test)]
                    bump_fast_path_telemetry(|t| t.certified_field_hits += 1);
                    sink.record_field_value(cell_index, v)?;
                    continue;
                }
                #[cfg(test)]
                bump_fast_path_telemetry(|t| t.cold_rounding_hits += 1);
                true
            } else {
                #[cfg(test)]
                bump_fast_path_telemetry(|t| t.cold_boundary_hits += 1);
                false
            };
            if let Some(value) = hat_field_exact_cold(true, depth_delta, self, ctx) {
                sink.record_field_value(cell_index, value)?;
            }
            if is_rounding_miss {
                cold_rounding += 1;
                if cold_rounding >= 2 && cold_rounding * 2 >= hit_count {
                    return Ok(FastWindowOutcome::Bailed {
                        next_offset: offset + 1,
                        had_certified: hit_count > cold_rounding,
                    });
                }
            }
        }
        Ok(FastWindowOutcome::Completed)
    }

    /// Runs the exact P1 depth window out-of-line for no-plan fallback segments
    /// and bailout suffixes inside `FAST_FIELD = true`, isolating register
    /// allocation from the inlined recurrence loop.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn accumulate_exact_window<S: InfluenceSink>(
        &self,
        sink: &mut S,
        depths: &[f64],
        start: usize,
        base_cell: usize,
        ctx: &RangeHitContext<'_>,
        receiver_angle_degrees: &mut Option<f64>,
    ) -> Result<(), &'static str> {
        for (offset, &receiver_depth) in depths[start..self.window_end].iter().enumerate() {
            self.accumulate_exact(
                sink,
                base_cell + start + offset,
                receiver_depth,
                ctx,
                receiver_angle_degrees,
            )?;
        }
        Ok(())
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn accumulate_exact<S: InfluenceSink>(
        &self,
        sink: &mut S,
        cell_index: usize,
        receiver_depth: f64,
        ctx: &RangeHitContext<'_>,
        receiver_angle_degrees: &mut Option<f64>,
    ) -> Result<(), &'static str> {
        let depth_delta = receiver_depth - ctx.previous.position_m[1];
        let Some((fraction, interpolated_q, radius, normal_distance)) = eval_hat_exact_geometry(
            depth_delta,
            ctx.range_dot_t,
            ctx.range_dot_n,
            self.tangent[1],
            self.normal[1],
            self.segment_length,
            ctx.previous.q[0],
            self.delta_q,
            ctx.q0,
        ) else {
            return Ok(());
        };
        if S::IS_EIGENRAYS {
            return sink.record_hit(
                cell_index,
                ctx.state_index,
                0.0,
                0.0,
                Complex64::new(0.0, 0.0),
                ctx.launch_angle_degrees,
                0.0,
                ctx.current.top_bounces,
                ctx.current.bottom_bounces,
                0.0,
                ctx.frequency_hz,
                ctx.angular_frequency,
            );
        }
        let (amplitude, incoherent, caustic_shift) = eval_hat_exact_amplitude(
            S::NEEDS_INCOHERENT,
            ctx.ratio,
            ctx.current.speed_mps,
            ctx.current.amplitude,
            interpolated_q,
            radius,
            normal_distance,
            ctx.q_old_pos,
            ctx.q_old_neg,
        );
        emit_cartesian_hit(
            sink,
            cell_index,
            ctx,
            self.tangent,
            self.delta_time,
            self.base_phase,
            fraction,
            amplitude,
            incoherent,
            caustic_shift,
            receiver_angle_degrees,
        )
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn geo_hat_cartesian_with<S: InfluenceSink, const FAST_FIELD: bool>(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    sorted: bool,
    uniform_depth_grid: Option<UniformDepthGrid>,
    sink: &mut S,
) -> Result<(), &'static str> {
    if states.len() < 2 {
        return Ok(());
    }
    #[cfg(test)]
    if FAST_FIELD {
        bump_fast_path_telemetry(|t| t.fast_field_rays += 1);
    }
    let positions = &case.environment.positions;
    let ranges = &positions.receiver_ranges_m;
    let depths = &positions.receiver_depths_m;
    let rectilinear = case.environment.run.receiver_grid == ReceiverGrid::Rectilinear;
    let depth_count = if rectilinear { depths.len() } else { 1 };
    let frequency_hz = case.environment.frequency_hz;
    let angular_frequency = 2.0 * PI * frequency_hz;
    let q0 = states[0].speed_mps / angular_spacing_radians;
    let inv_abs_q0 = if FAST_FIELD
        && S::IS_FIELD
        && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&angular_frequency)
        && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&q0.abs())
    {
        1.0 / q0.abs()
    } else {
        0.0
    };
    let launch_angle_degrees = launch_angle_radians.to_degrees();
    let ratio = match case.environment.run.source_geometry {
        SourceGeometry::Point => launch_angle_radians.cos().abs().sqrt(),
        SourceGeometry::Line => 1.0,
    };
    let mut caustic_phase = 0.0;
    let mut q_old = states[0].q[0];
    let mut range_a = states[0].position_m[0];
    let mut receiver_index = ranges
        .iter()
        .position(|range| *range > range_a)
        .unwrap_or(0);
    if states[0].tangent[0] < 0.0 && receiver_index > 0 {
        receiver_index -= 1;
    }
    let mut ray_fast_disabled = false;
    let mut bail_score = 0_u32;

    for state_index in 1..states.len() {
        let previous = &states[state_index - 1];
        let current = &states[state_index];
        if FAST_FIELD
            && (current.top_bounces != previous.top_bounces
                || current.bottom_bounces != previous.bottom_bounces)
        {
            ray_fast_disabled = false;
            bail_score = 0;
        }
        let range_b = current.position_m[0];
        let segment = [
            current.position_m[0] - previous.position_m[0],
            current.position_m[1] - previous.position_m[1],
        ];
        let min_segment_length = 1.0e3 * spacing(current.position_m[0]);
        let known_length =
            if segment[0].abs() >= min_segment_length || segment[1].abs() >= min_segment_length {
                None
            } else {
                let length = segment[0].hypot(segment[1]);
                if length < min_segment_length {
                    continue;
                }
                Some(length)
            };
        let segment_q = previous.q[0];
        if crosses_caustic(segment_q, q_old) {
            caustic_phase += PI / 2.0;
        }
        q_old = segment_q;

        let min_range = range_a.min(range_b);
        let max_range = range_a.max(range_b);
        let mut segment_geom: Option<HatSegment> = None;
        let mut receiver_angle_degrees = None;

        loop {
            let receiver_range = ranges[receiver_index];
            if receiver_range >= min_range && receiver_range < max_range {
                let geom = &*segment_geom.get_or_insert_with(|| {
                    let segment_length =
                        known_length.unwrap_or_else(|| segment[0].hypot(segment[1]));
                    let tangent = [segment[0] / segment_length, segment[1] / segment_length];
                    let normal = [-tangent[1], tangent[0]];
                    let delta_q = current.q[0] - previous.q[0];
                    let delta_time = current.travel_time_s - previous.travel_time_s;
                    let radius_projected =
                        previous.q[0].abs().max(current.q[0].abs()) / q0.abs() / tangent[0].abs();
                    let (minimum_depth, maximum_depth) = if tangent[0].abs() > 0.5 {
                        (
                            previous.position_m[1].min(current.position_m[1]) - radius_projected,
                            previous.position_m[1].max(current.position_m[1]) + radius_projected,
                        )
                    } else {
                        (f64::NEG_INFINITY, f64::INFINITY)
                    };
                    let window =
                        depth_window(depths, sorted, depth_count, minimum_depth, maximum_depth);
                    let base_phase = previous.phase_radians + caustic_phase;
                    let window_len = window.end.saturating_sub(window.start);
                    let (inv_segment_length, base_const, step_phasor) = if FAST_FIELD
                        && S::IS_COHERENT_FIELD
                        && !ray_fast_disabled
                        && window_len >= FAST_MIN_WINDOW_DEPTHS
                        && uniform_depth_grid.is_some_and(|grid| {
                            let tier = segment_range_tier(
                                ranges,
                                receiver_index,
                                min_range,
                                max_range,
                                range_b >= range_a,
                            );
                            let min_hit = fast_min_hit_width_steps(window_len, tier) * grid.dz;
                            min_hit == 0.0 || 2.0 * radius_projected >= min_hit
                        })
                        && (tangent[0].abs() > 0.5
                            || !radius_projected.is_finite()
                            || (depths[window.start]
                                <= previous.position_m[1].max(current.position_m[1])
                                    + radius_projected
                                && depths[window.end - 1]
                                    >= previous.position_m[1].min(current.position_m[1])
                                        - radius_projected))
                        && previous.travel_time_s.im.to_bits() == 0
                        && current.travel_time_s.im.to_bits() == 0
                        && inv_abs_q0 > 0.0
                        && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&segment_length)
                        && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&current.speed_mps)
                        && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&ratio.abs())
                        && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&current.amplitude.abs())
                        && previous.q[0].abs() <= FAST_MAX_NORMAL
                        && current.q[0].abs() <= FAST_MAX_NORMAL
                        && delta_q.is_finite()
                    {
                        let inv_seg = 1.0 / segment_length;
                        if let Some(sp) = compute_step_phasor(
                            uniform_depth_grid,
                            window_len,
                            previous,
                            current,
                            tangent[1],
                            inv_seg,
                            delta_time,
                            caustic_phase,
                            base_phase,
                            angular_frequency,
                        ) {
                            let bc = ratio * current.speed_mps.sqrt() * current.amplitude;
                            if bc.is_finite() {
                                (inv_seg, bc, Some(sp))
                            } else {
                                (0.0, f64::NAN, None)
                            }
                        } else {
                            (0.0, f64::NAN, None)
                        }
                    } else {
                        (0.0, f64::NAN, None)
                    };
                    HatSegment {
                        segment_length,
                        inv_segment_length,
                        tangent,
                        normal,
                        delta_q,
                        delta_time,
                        minimum_depth,
                        maximum_depth,
                        window_start: window.start,
                        window_end: window.end,
                        base_phase,
                        base_const,
                        step_phasor,
                    }
                });

                if geom.window_start < geom.window_end {
                    let base_cell = receiver_index * depth_count;
                    let range_delta = receiver_range - previous.position_m[0];
                    let range_dot_t = range_delta * geom.tangent[0];
                    let range_dot_n = range_delta * geom.normal[0];
                    let ctx = RangeHitContext {
                        state_index,
                        previous,
                        current,
                        range_dot_t,
                        range_dot_n,
                        q0,
                        inv_abs_q0,
                        ratio,
                        q_old_pos: q_old > 0.0,
                        q_old_neg: q_old < 0.0,
                        launch_angle_degrees,
                        frequency_hz,
                        angular_frequency,
                    };

                    if FAST_FIELD {
                        let fast_plan = if S::IS_COHERENT_FIELD
                            && !ray_fast_disabled
                            && let Some(step_phasor) = geom.step_phasor
                            && !force_exact_p1()
                        {
                            range_fast_field_plan(
                                true,
                                depths,
                                geom.window_start,
                                geom.window_end,
                                previous,
                                current,
                                geom.tangent[1],
                                geom.inv_segment_length,
                                geom.delta_q,
                                inv_abs_q0,
                                geom.base_const,
                                0.0,
                                0.0,
                                q_old,
                                geom.delta_time,
                                geom.base_phase,
                                range_dot_t,
                                range_dot_n,
                                angular_frequency,
                                step_phasor,
                            )
                            .map(|plan| (plan, step_phasor))
                        } else {
                            None
                        };
                        let exact_start = if let Some((plan, step_phasor)) = fast_plan {
                            match geom.accumulate_fast_window(
                                sink,
                                depths,
                                base_cell,
                                &ctx,
                                plan,
                                step_phasor,
                            )? {
                                FastWindowOutcome::Completed => {
                                    bail_score = bail_score.saturating_sub(1);
                                    None
                                }
                                FastWindowOutcome::Bailed {
                                    next_offset,
                                    had_certified,
                                } => {
                                    if !had_certified {
                                        bail_score += 2;
                                        if bail_score >= 4 {
                                            ray_fast_disabled = true;
                                        }
                                    }
                                    Some(geom.window_start + next_offset)
                                }
                            }
                        } else {
                            Some(geom.window_start)
                        };
                        if let Some(start) = exact_start {
                            geom.accumulate_exact_window(
                                sink,
                                depths,
                                start,
                                base_cell,
                                &ctx,
                                &mut receiver_angle_degrees,
                            )?;
                        }
                    } else if sorted {
                        for (offset, &receiver_depth) in depths[geom.window_start..geom.window_end]
                            .iter()
                            .enumerate()
                        {
                            geom.accumulate_exact(
                                sink,
                                base_cell + geom.window_start + offset,
                                receiver_depth,
                                &ctx,
                                &mut receiver_angle_degrees,
                            )?;
                        }
                    } else {
                        for depth_index in geom.window_start..geom.window_end {
                            let receiver_depth = if rectilinear {
                                depths[depth_index]
                            } else {
                                depths[receiver_index]
                            };
                            if receiver_depth < geom.minimum_depth
                                || receiver_depth > geom.maximum_depth
                            {
                                continue;
                            }
                            geom.accumulate_exact(
                                sink,
                                base_cell + depth_index,
                                receiver_depth,
                                &ctx,
                                &mut receiver_angle_degrees,
                            )?;
                        }
                    }
                }
            }

            let next_index = if ranges[receiver_index] < range_b {
                if receiver_index + 1 >= ranges.len() {
                    break;
                }
                let next = receiver_index + 1;
                if ranges[next] >= range_b {
                    break;
                }
                next
            } else {
                if receiver_index == 0 {
                    break;
                }
                let next = receiver_index - 1;
                if ranges[next] <= range_b {
                    break;
                }
                next
            };
            receiver_index = next_index;
        }
        range_a = range_b;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(in crate::solver) fn geo_gaussian_cartesian(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    sorted: bool,
    uniform_depth_grid: Option<UniformDepthGrid>,
    cancel: Option<&AtomicBool>,
    recorder: &mut Recorder<'_, '_>,
) -> Result<(), &'static str> {
    dispatch_cartesian::<GeoGaussianCartesian>(
        case,
        states,
        launch_angle_radians,
        angular_spacing_radians,
        sorted,
        uniform_depth_grid,
        cancel,
        recorder,
    )
}

#[derive(Clone, Copy)]
struct GaussianSegment {
    segment_length: f64,
    inv_segment_length: f64,
    tangent: [f64; 2],
    normal: [f64; 2],
    delta_q: f64,
    delta_time: Complex64,
    diffraction_floor: f64,
    inv_diffraction_floor: f64,
    minimum_depth: f64,
    maximum_depth: f64,
    window_start: usize,
    window_end: usize,
    base_phase: f64,
    base_const: f64,
    step_phasor: Option<StepPhasor>,
}

impl GaussianSegment {
    /// Runs the certified-`f32` coherent recurrence depth window, bailing out
    /// early to the exact P1 suffix if repeated rounding-certification
    /// fallbacks dominate the window.
    #[inline(always)]
    #[allow(
        clippy::too_many_arguments,
        clippy::neg_cmp_op_on_partial_ord,
        clippy::inline_always
    )]
    fn accumulate_fast_window<S: InfluenceSink>(
        &self,
        sink: &mut S,
        depths: &[f64],
        base_cell: usize,
        ctx: &RangeHitContext<'_>,
        plan: FastRangePlan,
        sqrt_two_pi: f64,
        step_phasor: StepPhasor,
    ) -> Result<FastWindowOutcome, &'static str> {
        let mut recurrence = PhaseRecurrence::new(step_phasor.cos, step_phasor.sin);
        let mut hit_count = 0_u32;
        let mut cold_rounding = 0_u32;
        for (offset, &receiver_depth) in depths[self.window_start..self.window_end]
            .iter()
            .enumerate()
        {
            let cell_index = base_cell + self.window_start + offset;
            let depth_delta = receiver_depth - ctx.previous.position_m[1];
            let fraction =
                (ctx.range_dot_t + depth_delta * self.tangent[1]) * self.inv_segment_length;
            let normal_distance = (ctx.range_dot_n + depth_delta * self.normal[1]).abs();
            let abs_q = (ctx.previous.q[0] + fraction * self.delta_q).abs();
            let sigma_raw = abs_q * ctx.inv_abs_q0;
            let use_far_field = sigma_raw >= self.diffraction_floor;
            let sigma = if use_far_field {
                sigma_raw
            } else {
                self.diffraction_floor
            };
            let diff = 4.0 * sigma - normal_distance;
            if diff <= -plan.miss_margin {
                continue;
            }
            let is_rounding_miss = if diff > plan.miss_margin {
                hit_count += 1;
                #[cfg(test)]
                bump_fast_path_telemetry(|t| {
                    if use_far_field {
                        t.fast_far_field_hits += 1;
                    } else {
                        t.fast_near_field_hits += 1;
                    }
                });
                let (ratio_n, scale_w) = if use_far_field {
                    (normal_distance / sigma_raw, 1.0)
                } else {
                    (
                        normal_distance * self.inv_diffraction_floor,
                        sigma_raw * self.inv_diffraction_floor,
                    )
                };
                let constant = self.base_const / abs_q.sqrt();
                let gaussian_weight = fast_exp_neg8(-0.5 * ratio_n * ratio_n) * scale_w;
                let amplitude = constant * gaussian_weight;
                if let Some(v) = eval_certified_coherent_value(
                    offset,
                    fraction,
                    amplitude,
                    amplitude.abs(),
                    self.base_phase,
                    self.delta_time,
                    ctx,
                    plan,
                    &mut recurrence,
                ) {
                    #[cfg(test)]
                    bump_fast_path_telemetry(|t| t.certified_field_hits += 1);
                    sink.record_field_value(cell_index, v)?;
                    continue;
                }
                #[cfg(test)]
                bump_fast_path_telemetry(|t| t.cold_rounding_hits += 1);
                true
            } else {
                #[cfg(test)]
                bump_fast_path_telemetry(|t| t.cold_boundary_hits += 1);
                false
            };
            if let Some(value) =
                gaussian_field_exact_cold(true, depth_delta, sqrt_two_pi, self, ctx)
            {
                sink.record_field_value(cell_index, value)?;
            }
            if is_rounding_miss {
                cold_rounding += 1;
                if cold_rounding >= 2 && cold_rounding * 2 >= hit_count {
                    return Ok(FastWindowOutcome::Bailed {
                        next_offset: offset + 1,
                        had_certified: hit_count > cold_rounding,
                    });
                }
            }
        }
        Ok(FastWindowOutcome::Completed)
    }

    /// Runs the exact P1 depth window out-of-line for no-plan fallback segments
    /// and bailout suffixes inside `FAST_FIELD = true`, isolating register
    /// allocation from the inlined recurrence loop.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn accumulate_exact_window<S: InfluenceSink>(
        &self,
        sink: &mut S,
        depths: &[f64],
        start: usize,
        base_cell: usize,
        ctx: &RangeHitContext<'_>,
        sqrt_two_pi: f64,
        receiver_angle_degrees: &mut Option<f64>,
    ) -> Result<(), &'static str> {
        for (offset, &receiver_depth) in depths[start..self.window_end].iter().enumerate() {
            self.accumulate_exact(
                sink,
                base_cell + start + offset,
                receiver_depth,
                ctx,
                sqrt_two_pi,
                receiver_angle_degrees,
            )?;
        }
        Ok(())
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments, clippy::inline_always)]
    fn accumulate_exact<S: InfluenceSink>(
        &self,
        sink: &mut S,
        cell_index: usize,
        receiver_depth: f64,
        ctx: &RangeHitContext<'_>,
        sqrt_two_pi: f64,
        receiver_angle_degrees: &mut Option<f64>,
    ) -> Result<(), &'static str> {
        let depth_delta = receiver_depth - ctx.previous.position_m[1];
        let Some((fraction, interpolated_q, sigma, normal_distance)) = eval_gaussian_exact_geometry(
            depth_delta,
            ctx.range_dot_t,
            ctx.range_dot_n,
            self.tangent[1],
            self.normal[1],
            self.segment_length,
            ctx.previous.q[0],
            self.delta_q,
            ctx.q0,
            self.diffraction_floor,
        ) else {
            return Ok(());
        };
        if S::IS_EIGENRAYS {
            return sink.record_hit(
                cell_index,
                ctx.state_index,
                0.0,
                0.0,
                Complex64::new(0.0, 0.0),
                ctx.launch_angle_degrees,
                0.0,
                ctx.current.top_bounces,
                ctx.current.bottom_bounces,
                0.0,
                ctx.frequency_hz,
                ctx.angular_frequency,
            );
        }
        let (amplitude, incoherent, caustic_shift) = eval_gaussian_exact_amplitude(
            S::NEEDS_INCOHERENT,
            ctx.q0,
            sqrt_two_pi,
            ctx.ratio,
            ctx.current.speed_mps,
            ctx.current.amplitude,
            interpolated_q,
            sigma,
            normal_distance,
            ctx.q_old_pos,
            ctx.q_old_neg,
        );
        emit_cartesian_hit(
            sink,
            cell_index,
            ctx,
            self.tangent,
            self.delta_time,
            self.base_phase,
            fraction,
            amplitude,
            incoherent,
            caustic_shift,
            receiver_angle_degrees,
        )
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn geo_gaussian_cartesian_with<S: InfluenceSink, const FAST_FIELD: bool>(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    sorted: bool,
    uniform_depth_grid: Option<UniformDepthGrid>,
    sink: &mut S,
) -> Result<(), &'static str> {
    if states.len() < 2 {
        return Ok(());
    }
    #[cfg(test)]
    if FAST_FIELD {
        bump_fast_path_telemetry(|t| t.fast_field_rays += 1);
    }
    let positions = &case.environment.positions;
    let ranges = &positions.receiver_ranges_m;
    let depths = &positions.receiver_depths_m;
    let rectilinear = case.environment.run.receiver_grid == ReceiverGrid::Rectilinear;
    let depth_count = if rectilinear { depths.len() } else { 1 };
    let frequency_hz = case.environment.frequency_hz;
    let angular_frequency = 2.0 * PI * frequency_hz;
    let q0 = states[0].speed_mps / angular_spacing_radians;
    let inv_abs_q0 = if FAST_FIELD
        && S::IS_FIELD
        && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&angular_frequency)
        && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&q0.abs())
    {
        1.0 / q0.abs()
    } else {
        0.0
    };
    let launch_angle_degrees = launch_angle_radians.to_degrees();
    let sqrt_two_pi = (2.0 * PI).sqrt();
    let ratio = match case.environment.run.source_geometry {
        SourceGeometry::Point => launch_angle_radians.cos().abs().sqrt() / sqrt_two_pi,
        SourceGeometry::Line => 1.0 / sqrt_two_pi,
    };
    let mut caustic_phase = 0.0;
    let mut q_old = states[0].q[0];
    let mut range_a = states[0].position_m[0];
    let mut receiver_index = ranges
        .iter()
        .position(|range| *range > range_a)
        .unwrap_or(0);
    if states[0].tangent[0] < 0.0 && receiver_index > 0 {
        receiver_index -= 1;
    }
    let mut ray_fast_disabled = false;
    let mut bail_score = 0_u32;

    for state_index in 1..states.len() {
        let previous = &states[state_index - 1];
        let current = &states[state_index];
        if FAST_FIELD
            && (current.top_bounces != previous.top_bounces
                || current.bottom_bounces != previous.bottom_bounces)
        {
            ray_fast_disabled = false;
            bail_score = 0;
        }
        let range_b = current.position_m[0];
        let segment = [
            current.position_m[0] - previous.position_m[0],
            current.position_m[1] - previous.position_m[1],
        ];
        let min_segment_length = 1.0e3 * spacing(current.position_m[0]);
        let known_length =
            if segment[0].abs() >= min_segment_length || segment[1].abs() >= min_segment_length {
                None
            } else {
                let length = segment[0].hypot(segment[1]);
                if length < min_segment_length {
                    continue;
                }
                Some(length)
            };
        let segment_q = previous.q[0];
        if crosses_caustic(segment_q, q_old) {
            caustic_phase += PI / 2.0;
        }
        q_old = segment_q;

        let min_range = range_a.min(range_b);
        let max_range = range_a.max(range_b);
        let mut segment_geom: Option<GaussianSegment> = None;
        let mut receiver_angle_degrees = None;

        loop {
            let receiver_range = ranges[receiver_index];
            if receiver_range >= min_range && receiver_range < max_range {
                let geom = &*segment_geom.get_or_insert_with(|| {
                    let segment_length =
                        known_length.unwrap_or_else(|| segment[0].hypot(segment[1]));
                    let tangent = [segment[0] / segment_length, segment[1] / segment_length];
                    let normal = [-tangent[1], tangent[0]];
                    let delta_q = current.q[0] - previous.q[0];
                    let delta_time = current.travel_time_s - previous.travel_time_s;
                    let wavelength = previous.speed_mps / frequency_hz;
                    let mut projected_sigma =
                        previous.q[0].abs().max(current.q[0].abs()) / q0.abs() / tangent[0].abs();
                    // The reference's near-field coefficient is a default-real literal.
                    let diffraction_floor =
                        (f64::from(0.2_f32) * frequency_hz * current.travel_time_s.re)
                            .min(PI * wavelength);
                    projected_sigma = projected_sigma.max(diffraction_floor);
                    let radius = 4.0 * projected_sigma;
                    let (minimum_depth, maximum_depth) = if tangent[0].abs() > 0.5 {
                        (
                            previous.position_m[1].min(current.position_m[1]) - radius,
                            previous.position_m[1].max(current.position_m[1]) + radius,
                        )
                    } else {
                        (f64::NEG_INFINITY, f64::INFINITY)
                    };
                    let window =
                        depth_window(depths, sorted, depth_count, minimum_depth, maximum_depth);
                    let base_phase = previous.phase_radians + caustic_phase;
                    let window_len = window.end.saturating_sub(window.start);
                    let (inv_segment_length, inv_diffraction_floor, base_const, step_phasor) =
                        if FAST_FIELD
                            && S::IS_COHERENT_FIELD
                            && !ray_fast_disabled
                            && window_len >= FAST_MIN_WINDOW_DEPTHS
                            && uniform_depth_grid.is_some_and(|grid| {
                                let tier = segment_range_tier(
                                    ranges,
                                    receiver_index,
                                    min_range,
                                    max_range,
                                    range_b >= range_a,
                                );
                                let min_hit = fast_min_hit_width_steps(window_len, tier) * grid.dz;
                                min_hit == 0.0
                                    || 8.0
                                        * (previous.q[0].abs().max(current.q[0].abs()) * inv_abs_q0)
                                            .max(diffraction_floor)
                                        >= min_hit * tangent[0].abs()
                            })
                            && (tangent[0].abs() > 0.5 || {
                                let steep_hw =
                                    radius.max(4.0 * diffraction_floor / tangent[0].abs());
                                !steep_hw.is_finite()
                                    || (depths[window.start]
                                        <= previous.position_m[1].max(current.position_m[1])
                                            + steep_hw
                                        && depths[window.end - 1]
                                            >= previous.position_m[1].min(current.position_m[1])
                                                - steep_hw)
                            })
                            && previous.travel_time_s.im.to_bits() == 0
                            && current.travel_time_s.im.to_bits() == 0
                            && inv_abs_q0 > 0.0
                            && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&segment_length)
                            && (diffraction_floor == 0.0
                                || (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&diffraction_floor))
                            && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&current.speed_mps)
                            && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&ratio.abs())
                            && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL)
                                .contains(&current.amplitude.abs())
                            && previous.q[0].abs() <= FAST_MAX_NORMAL
                            && current.q[0].abs() <= FAST_MAX_NORMAL
                            && delta_q.is_finite()
                        {
                            let inv_seg = 1.0 / segment_length;
                            if let Some(sp) = compute_step_phasor(
                                uniform_depth_grid,
                                window_len,
                                previous,
                                current,
                                tangent[1],
                                inv_seg,
                                delta_time,
                                caustic_phase,
                                base_phase,
                                angular_frequency,
                            ) {
                                let bc = ratio * current.speed_mps.sqrt() * current.amplitude;
                                if bc.is_finite() {
                                    let inv_floor = if diffraction_floor > 0.0 {
                                        1.0 / diffraction_floor
                                    } else {
                                        0.0
                                    };
                                    (inv_seg, inv_floor, bc, Some(sp))
                                } else {
                                    (0.0, 0.0, f64::NAN, None)
                                }
                            } else {
                                (0.0, 0.0, f64::NAN, None)
                            }
                        } else {
                            (0.0, 0.0, f64::NAN, None)
                        };
                    GaussianSegment {
                        segment_length,
                        inv_segment_length,
                        tangent,
                        normal,
                        delta_q,
                        delta_time,
                        diffraction_floor,
                        inv_diffraction_floor,
                        minimum_depth,
                        maximum_depth,
                        window_start: window.start,
                        window_end: window.end,
                        base_phase,
                        base_const,
                        step_phasor,
                    }
                });

                if geom.window_start < geom.window_end {
                    let base_cell = receiver_index * depth_count;
                    let range_delta = receiver_range - previous.position_m[0];
                    let range_dot_t = range_delta * geom.tangent[0];
                    let range_dot_n = range_delta * geom.normal[0];
                    let ctx = RangeHitContext {
                        state_index,
                        previous,
                        current,
                        range_dot_t,
                        range_dot_n,
                        q0,
                        inv_abs_q0,
                        ratio,
                        q_old_pos: q_old > 0.0,
                        q_old_neg: q_old < 0.0,
                        launch_angle_degrees,
                        frequency_hz,
                        angular_frequency,
                    };

                    if FAST_FIELD {
                        let fast_plan = if S::IS_COHERENT_FIELD
                            && !ray_fast_disabled
                            && let Some(step_phasor) = geom.step_phasor
                            && !force_exact_p1()
                        {
                            range_fast_field_plan(
                                false,
                                depths,
                                geom.window_start,
                                geom.window_end,
                                previous,
                                current,
                                geom.tangent[1],
                                geom.inv_segment_length,
                                geom.delta_q,
                                inv_abs_q0,
                                geom.base_const,
                                geom.diffraction_floor,
                                geom.inv_diffraction_floor,
                                q_old,
                                geom.delta_time,
                                geom.base_phase,
                                range_dot_t,
                                range_dot_n,
                                angular_frequency,
                                step_phasor,
                            )
                            .map(|plan| (plan, step_phasor))
                        } else {
                            None
                        };
                        let exact_start = if let Some((plan, step_phasor)) = fast_plan {
                            match geom.accumulate_fast_window(
                                sink,
                                depths,
                                base_cell,
                                &ctx,
                                plan,
                                sqrt_two_pi,
                                step_phasor,
                            )? {
                                FastWindowOutcome::Completed => {
                                    bail_score = bail_score.saturating_sub(1);
                                    None
                                }
                                FastWindowOutcome::Bailed {
                                    next_offset,
                                    had_certified,
                                } => {
                                    if !had_certified {
                                        bail_score += 2;
                                        if bail_score >= 4 {
                                            ray_fast_disabled = true;
                                        }
                                    }
                                    Some(geom.window_start + next_offset)
                                }
                            }
                        } else {
                            Some(geom.window_start)
                        };
                        if let Some(start) = exact_start {
                            geom.accumulate_exact_window(
                                sink,
                                depths,
                                start,
                                base_cell,
                                &ctx,
                                sqrt_two_pi,
                                &mut receiver_angle_degrees,
                            )?;
                        }
                    } else if sorted {
                        for (offset, &receiver_depth) in depths[geom.window_start..geom.window_end]
                            .iter()
                            .enumerate()
                        {
                            geom.accumulate_exact(
                                sink,
                                base_cell + geom.window_start + offset,
                                receiver_depth,
                                &ctx,
                                sqrt_two_pi,
                                &mut receiver_angle_degrees,
                            )?;
                        }
                    } else {
                        for depth_index in geom.window_start..geom.window_end {
                            let receiver_depth = if rectilinear {
                                depths[depth_index]
                            } else {
                                depths[receiver_index]
                            };
                            if receiver_depth < geom.minimum_depth
                                || receiver_depth > geom.maximum_depth
                            {
                                continue;
                            }
                            geom.accumulate_exact(
                                sink,
                                base_cell + depth_index,
                                receiver_depth,
                                &ctx,
                                sqrt_two_pi,
                                &mut receiver_angle_degrees,
                            )?;
                        }
                    }
                }
            }

            let next_index = if range_b > ranges[receiver_index] {
                if receiver_index + 1 >= ranges.len() {
                    break;
                }
                let next = receiver_index + 1;
                if ranges[next] >= range_b {
                    break;
                }
                next
            } else {
                if receiver_index == 0 {
                    break;
                }
                let next = receiver_index - 1;
                if ranges[next] <= range_b {
                    break;
                }
                next
            };
            receiver_index = next_index;
        }
        range_a = range_b;
    }
    Ok(())
}
