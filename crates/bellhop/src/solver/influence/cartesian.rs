//! Geometric beam influence on Cartesian receiver coordinates.
// Erased before type checking in release builds, including the counter expressions.
macro_rules! observe {
    ($event:expr) => {
        #[cfg(test)]
        {
            crate::solver::influence::cartesian::testing::observe($event);
        }
    };
}

pub(super) mod fast_plan;
mod profile;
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
    CERTIFIED_LIBM_TARGET, FAST_MAX_NORMAL, FAST_MIN_NORMAL, FAST_MIN_WINDOW_DEPTHS, FastRangePlan,
    GaussRecurrence, GaussStep, PhaseRecurrence, StepPhasor, UniformDepthGrid,
    certified_complex32_normal, compute_gauss_step, compute_step_phasor, range_fast_field_plan,
    same_sign,
};
use profile::{BeamProfile, Gaussian, Hat};
use routing::{amortizes_setup, crossed_ranges};
use sink::{InfluenceSink, dispatch_cartesian};
use std::sync::atomic::AtomicBool;
/// Invariants of a single ray; sink and beam shape are statically dispatched.
struct CartesianRay<'a> {
    case: &'a Case,
    states: &'a [RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    sorted: bool,
    uniform_depth_grid: Option<UniformDepthGrid>,
}

#[allow(clippy::too_many_arguments)]
pub(in crate::solver) fn geo_cartesian(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    sorted: bool,
    uniform_depth_grid: Option<UniformDepthGrid>,
    cancel: Option<&AtomicBool>,
    recorder: &mut Recorder<'_, '_>,
) -> Result<(), &'static str> {
    let ray = CartesianRay {
        case,
        states,
        launch_angle_radians,
        angular_spacing_radians,
        sorted,
        uniform_depth_grid,
    };
    if case.environment.run.beam_family == Some(crate::model::BeamFamily::GeometricHatCartesian) {
        dispatch_cartesian::<Hat>(&ray, cancel, recorder)
    } else {
        dispatch_cartesian::<Gaussian>(&ray, cancel, recorder)
    }
}

impl CartesianRay<'_> {
    fn run<B: BeamProfile, S: InfluenceSink>(&self, sink: &mut S) -> Result<(), &'static str> {
        if self.states.len() < 2 {
            return Ok(());
        }
        #[cfg(test)]
        if testing::force_exact_cartesian() {
            return self.accumulate::<B, S, false>(sink);
        }
        if CERTIFIED_LIBM_TARGET
            && S::IS_COHERENT_FIELD
            && self.sorted
            && self.uniform_depth_grid.is_some()
            && self.case.environment.run.receiver_grid == ReceiverGrid::Rectilinear
            && self.case.environment.positions.receiver_depths_m.len() >= FAST_MIN_WINDOW_DEPTHS
            && self.states[0].travel_time_s.im.to_bits() == 0
            && self.states[1].travel_time_s.im.to_bits() == 0
        {
            self.accumulate::<B, S, true>(sink)
        } else {
            self.accumulate::<B, S, false>(sink)
        }
    }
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
    launch_angle_degrees: f64,
    frequency_hz: f64,
    angular_frequency: f64,
}

#[derive(Clone, Copy)]
struct Segment<B> {
    profile: B,
    length: f64,
    tangent: [f64; 2],
    normal: [f64; 2],
    delta_q: f64,
    delta_time: Complex64,
    minimum_depth: f64,
    maximum_depth: f64,
    window_start: usize,
    window_end: usize,
    base_phase: f64,
}

/// Outcome of running a certified-`f32` coherent recurrence depth window.
/// When a window suffers repeated rounding-certification fallbacks (e.g. a
/// horizontal ray aligned to an integer half-wavelength where `sin(phase) ≈ 0`
/// across every depth), it bails out early so the caller finishes the remaining
/// depths directly on the exact path and disables fast evaluation if consecutive
/// windows keep failing without certifying any cell.
enum FastWindowOutcome {
    Completed,
    Bailed {
        next_offset: usize,
        had_certified: bool,
    },
}

/// Accept the recurrence only when the entire error interval rounds to one cell.
#[inline(always)]
#[allow(clippy::too_many_arguments, clippy::inline_always)]
fn eval_certified_coherent_value(
    fraction: f64,
    amplitude: f64,
    tol: f64,
    base_phase: f64,
    delta_time: Complex64,
    ctx: &RangeHitContext<'_>,
    caustic_shift: bool,
    recurrence: &mut PhaseRecurrence,
) -> Option<Complex32> {
    let (cos, sin) = recurrence.next(caustic_shift, base_phase, || {
        ctx.angular_frequency * (ctx.previous.travel_time_s.re + fraction * delta_time.re)
    })?;
    certified_complex32_normal(amplitude * cos, amplitude * sin, tol)
}

/// Geometry computed with the reference divisions, including the strict cutoff.
struct Hit {
    fraction: f64,
    q: f64,
    width: f64,
    distance: f64,
}

impl<B: BeamProfile> Segment<B> {
    fn project_range(&self, range: f64, ctx: &mut RangeHitContext<'_>) {
        let dr = range - ctx.previous.position_m[0];
        ctx.range_dot_t = dr * self.tangent[0];
        ctx.range_dot_n = dr * self.normal[0];
    }

    #[inline]
    fn exact_hit(&self, depth_delta: f64, ctx: &RangeHitContext<'_>) -> Option<Hit> {
        let fraction = (ctx.range_dot_t + depth_delta * self.tangent[1]) / self.length;
        let distance = (ctx.range_dot_n + depth_delta * self.normal[1]).abs();
        let q = ctx.previous.q[0] + fraction * self.delta_q;
        let width = self.profile.width((q / ctx.q0).abs());
        if distance >= B::CUTOFF * width {
            None
        } else {
            Some(Hit {
                fraction,
                q,
                width,
                distance,
            })
        }
    }

    #[inline]
    fn exact_amplitude(
        &self,
        ctx: &RangeHitContext<'_>,
        hit: &Hit,
        needs_incoherent: bool,
    ) -> (f64, f64, bool) {
        let constant =
            ctx.ratio * (ctx.current.speed_mps / hit.q.abs()).sqrt() * ctx.current.amplitude;
        let weight = self
            .profile
            .exact_weight(ctx.q0, hit.q, hit.width, hit.distance);
        let intensity = if needs_incoherent {
            B::normalization() * constant.powi(2) * weight
        } else {
            0.0
        };
        (
            constant * weight,
            intensity,
            crosses_caustic(hit.q, ctx.previous.q[0]),
        )
    }

    fn phase(&self, after_caustic: bool) -> f64 {
        if after_caustic {
            self.base_phase + PI / 2.0
        } else {
            self.base_phase
        }
    }

    // Don't pass the sink or the recurrence by reference across the rare libm fallback.
    #[cold]
    #[inline(never)]
    fn exact_field_cold(&self, depth_delta: f64, ctx: &RangeHitContext<'_>) -> Option<Complex32> {
        let hit = self.exact_hit(depth_delta, ctx)?;
        let (amplitude, _, shift) = self.exact_amplitude(ctx, &hit, false);
        let phase = self.phase(shift);
        let delay = ctx.previous.travel_time_s + hit.fraction * self.delta_time;
        Some(coherent_field_contribution(
            amplitude,
            phase,
            delay,
            ctx.angular_frequency,
        ))
    }

    /// Runs the certified-`f32` coherent recurrence depth window for Gaussian
    /// beams with the near-field multiplicative Gaussian recurrence active,
    /// avoiding per-depth `exp` and division calls on consecutive near-field hits.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn accumulate_fast_gaussian_window<S: InfluenceSink>(
        &self,
        sink: &mut S,
        depths: &[f64],
        base_cell: usize,
        ctx: &RangeHitContext<'_>,
        plan: FastRangePlan,
        fast: &FastSegment,
        gauss_step: GaussStep,
    ) -> Result<FastWindowOutcome, &'static str> {
        let mut recurrence = PhaseRecurrence::new(fast.phasor.cos, fast.phasor.sin);
        let mut gauss = GaussRecurrence::new(gauss_step);
        let floor = self.profile.floor();
        let cutoff_floor = B::CUTOFF * floor;
        let inv_floor = self.profile.inv_floor();
        let near_base = gauss_step.near_base;
        let p_z = ctx.previous.position_m[1];
        let p_q = ctx.previous.q[0];
        let mut hit_count = 0_u32;
        let mut cold_rounding = 0_u32;
        for (offset, &receiver_depth) in depths.iter().enumerate() {
            let cell_index = base_cell + offset;
            let depth_delta = receiver_depth - p_z;
            let fraction = (ctx.range_dot_t + depth_delta * self.tangent[1]) * fast.inv_length;
            let signed_normal = ctx.range_dot_n + depth_delta * self.normal[1];
            let normal_distance = signed_normal.abs();
            let abs_q = (p_q + fraction * self.delta_q).abs();
            let geometric = abs_q * ctx.inv_abs_q0;
            let (amplitude, tol) = if geometric < floor {
                match profile::interior(cutoff_floor - normal_distance, plan.miss_margin) {
                    Err(profile::Edge::Miss) => {
                        recurrence.skip();
                        gauss.skip();
                        continue;
                    }
                    Err(profile::Edge::Uncertain) => {
                        recurrence.skip();
                        gauss.skip();
                        observe!(|t| t.cold_boundary_hits += 1);
                        if let Some(value) = self.exact_field_cold(depth_delta, ctx) {
                            sink.record_field_value(cell_index, value)?;
                        }
                        continue;
                    }
                    Ok(_) => {
                        observe!(|t| t.fast_near_field_hits += 1);
                        let e = gauss.next(signed_normal * inv_floor);
                        let amplitude = (near_base * abs_q.sqrt()) * e;
                        (amplitude, amplitude.abs() * plan.coherent_err)
                    }
                }
            } else {
                gauss.skip();
                match profile::interior(B::CUTOFF * geometric - normal_distance, plan.miss_margin) {
                    Err(profile::Edge::Miss) => {
                        recurrence.skip();
                        continue;
                    }
                    Err(profile::Edge::Uncertain) => {
                        recurrence.skip();
                        observe!(|t| t.cold_boundary_hits += 1);
                        if let Some(value) = self.exact_field_cold(depth_delta, ctx) {
                            sink.record_field_value(cell_index, value)?;
                        }
                        continue;
                    }
                    Ok(_) => {
                        observe!(|t| t.fast_far_field_hits += 1);
                        profile::gaussian_far_field_sample(
                            fast.base_const,
                            abs_q,
                            geometric,
                            normal_distance,
                            plan.far_coherent_err,
                        )
                    }
                }
            };
            hit_count += 1;
            if let Some(v) = eval_certified_coherent_value(
                fraction,
                amplitude,
                tol,
                self.base_phase,
                self.delta_time,
                ctx,
                plan.caustic_shift,
                &mut recurrence,
            ) {
                observe!(|t| t.certified_field_hits += 1);
                sink.record_field_value(cell_index, v)?;
                continue;
            }
            observe!(|t| t.cold_rounding_hits += 1);
            if let Some(value) = self.exact_field_cold(depth_delta, ctx) {
                sink.record_field_value(cell_index, value)?;
            }
            cold_rounding += 1;
            if cold_rounding >= 2 && cold_rounding * 2 >= hit_count {
                return Ok(FastWindowOutcome::Bailed {
                    next_offset: offset + 1,
                    had_certified: hit_count > cold_rounding,
                });
            }
        }
        Ok(FastWindowOutcome::Completed)
    }

    /// Runs the certified-`f32` coherent recurrence depth window, bailing out
    /// early to the exact suffix if repeated rounding-certification
    /// fallbacks dominate the window.
    #[inline(always)]
    #[allow(clippy::too_many_arguments, clippy::inline_always)]
    fn accumulate_fast_window<S: InfluenceSink>(
        &self,
        sink: &mut S,
        depths: &[f64],
        base_cell: usize,
        ctx: &RangeHitContext<'_>,
        plan: FastRangePlan,
        fast: &FastSegment,
    ) -> Result<FastWindowOutcome, &'static str> {
        let mut recurrence = PhaseRecurrence::new(fast.phasor.cos, fast.phasor.sin);
        let mut hit_count = 0_u32;
        let mut cold_rounding = 0_u32;
        for (offset, &receiver_depth) in depths.iter().enumerate() {
            let cell_index = base_cell + offset;
            let depth_delta = receiver_depth - ctx.previous.position_m[1];
            let fraction = (ctx.range_dot_t + depth_delta * self.tangent[1]) * fast.inv_length;
            let normal_distance = (ctx.range_dot_n + depth_delta * self.normal[1]).abs();
            let abs_q = (ctx.previous.q[0] + fraction * self.delta_q).abs();
            let geometric = abs_q * ctx.inv_abs_q0;
            let is_rounding_miss = match self.profile.fast_sample(
                fast.base_const,
                abs_q,
                geometric,
                normal_distance,
                plan.miss_margin,
            ) {
                Err(profile::Edge::Miss) => {
                    recurrence.skip();
                    continue;
                }
                Ok((amplitude, err_scale)) => {
                    hit_count += 1;
                    if let Some(v) = eval_certified_coherent_value(
                        fraction,
                        amplitude,
                        err_scale * plan.coherent_err,
                        self.base_phase,
                        self.delta_time,
                        ctx,
                        plan.caustic_shift,
                        &mut recurrence,
                    ) {
                        observe!(|t| t.certified_field_hits += 1);
                        sink.record_field_value(cell_index, v)?;
                        continue;
                    }
                    observe!(|t| t.cold_rounding_hits += 1);
                    true
                }
                Err(profile::Edge::Uncertain) => {
                    recurrence.skip();
                    observe!(|t| t.cold_boundary_hits += 1);
                    false
                }
            };
            if let Some(value) = self.exact_field_cold(depth_delta, ctx) {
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

    /// Sorted exact window, including any suffix left by certification.
    #[inline]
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
    #[allow(clippy::too_many_arguments, clippy::inline_always)]
    fn accumulate_exact<S: InfluenceSink>(
        &self,
        sink: &mut S,
        cell_index: usize,
        receiver_depth: f64,
        ctx: &RangeHitContext<'_>,
        receiver_angle_degrees: &mut Option<f64>,
    ) -> Result<(), &'static str> {
        let depth_delta = receiver_depth - ctx.previous.position_m[1];
        let Some(hit) = self.exact_hit(depth_delta, ctx) else {
            return Ok(());
        };
        sink.record_hit(cell_index, ctx, || {
            let (amplitude, incoherent_intensity, shift) =
                self.exact_amplitude(ctx, &hit, S::NEEDS_INCOHERENT);
            super::ArrivalCandidate {
                amplitude,
                incoherent_intensity,
                phase_radians: self.phase(shift),
                delay: ctx.previous.travel_time_s + hit.fraction * self.delta_time,
                source_angle_degrees: ctx.launch_angle_degrees,
                receiver_angle_degrees: if S::NEEDS_RECEIVER_ANGLE {
                    *receiver_angle_degrees
                        .get_or_insert_with(|| segment_angle_degrees(self.tangent))
                } else {
                    0.0
                },
                top_bounces: ctx.current.top_bounces,
                bottom_bounces: ctx.current.bottom_bounces,
            }
        })
    }
}

/// Segment-wide constants needed only by the coherent recurrence specialization.
#[derive(Clone, Copy)]
struct FastSegment {
    inv_length: f64,
    base_const: f64,
    phasor: StepPhasor,
    gauss: Option<GaussStep>,
}

impl<B: BeamProfile> Segment<B> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ray: &CartesianRay<'_>,
        ctx: &RangeHitContext<'_>,
        delta: [f64; 2],
        length: f64,
        depth_count: usize,
        caustic_phase: f64,
    ) -> Self {
        let (p, c) = (ctx.previous, ctx.current);
        let tangent = [delta[0] / length, delta[1] / length];
        let profile = B::new(p, c, ctx.frequency_hz);
        let (minimum_depth, maximum_depth, window) = if tangent[0].abs() > 0.5 {
            let projected = p.q[0].abs().max(c.q[0].abs()) / ctx.q0.abs() / tangent[0].abs();
            let radius = B::CUTOFF * profile.width(projected);
            let lo = p.position_m[1].min(c.position_m[1]) - radius;
            let hi = p.position_m[1].max(c.position_m[1]) + radius;
            let depths = &ray.case.environment.positions.receiver_depths_m;
            (
                lo,
                hi,
                depth_window(depths, ray.sorted, depth_count, lo, hi),
            )
        } else {
            (f64::NEG_INFINITY, f64::INFINITY, 0..depth_count)
        };
        Self {
            profile,
            length,
            tangent,
            normal: [-tangent[1], tangent[0]],
            delta_q: c.q[0] - p.q[0],
            delta_time: c.travel_time_s - p.travel_time_s,
            minimum_depth,
            maximum_depth,
            window_start: window.start,
            window_end: window.end,
            base_phase: p.phase_radians + caustic_phase,
        }
    }

    fn prepare_step(
        &self,
        grid: UniformDepthGrid,
        columns: &[f64],
        depths: &[f64],
        ctx: &RangeHitContext<'_>,
    ) -> Option<FastSegment> {
        let len = self.window_end - self.window_start;
        let (p, c) = (ctx.previous, ctx.current);
        let width = self
            .profile
            .width(p.q[0].abs().max(c.q[0].abs()) * ctx.inv_abs_q0);
        let floor = self.profile.floor();
        if len < FAST_MIN_WINDOW_DEPTHS
            || !amortizes_setup(
                len,
                columns.len(),
                2.0 * B::CUTOFF * width,
                grid.dz * self.tangent[0].abs(),
            )
            || ctx.inv_abs_q0 == 0.0
            || !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&self.length)
            || (floor != 0.0 && !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&floor))
            || !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&c.speed_mps)
            || !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&c.amplitude.abs())
            || !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&ctx.ratio.abs())
            || p.q[0].abs() > FAST_MAX_NORMAL
            || c.q[0].abs() > FAST_MAX_NORMAL
            || !self.delta_q.is_finite()
        {
            return None;
        }
        let inv_length = 1.0 / self.length;
        // q is affine in (range, depth). The columns whose depth interval
        // straddles zero form one interval; if it contains both ends, skip setup.
        let can_plan = |r: f64| {
            let rt = (r - p.position_m[0]) * self.tangent[0];
            let q = |z: f64| {
                let fraction = (rt + (z - p.position_m[1]) * self.tangent[1]) * inv_length;
                p.q[0] + fraction * self.delta_q
            };
            same_sign(q(depths[self.window_start]), q(depths[self.window_end - 1]))
        };
        if !can_plan(columns[0]) && !can_plan(columns[columns.len() - 1]) {
            return None;
        }
        let phasor = compute_step_phasor(
            grid,
            p,
            c,
            self.tangent[1],
            inv_length,
            self.delta_time.re,
            ctx.angular_frequency,
        )?;
        let base_const = ctx.ratio * c.speed_mps.sqrt() * c.amplitude;
        let gauss = if B::IS_HAT {
            None
        } else {
            compute_gauss_step(
                grid,
                self.normal[1],
                floor,
                self.profile.inv_floor(),
                base_const,
                ctx.inv_abs_q0,
            )
        };
        Some(FastSegment {
            inv_length,
            base_const,
            phasor,
            gauss,
        })
    }

    /// Consume eligible columns, leaving the exact suffix in `stations` on bailout.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn coherent_columns<S: InfluenceSink>(
        &self,
        sink: &mut S,
        ranges: &[f64],
        depths: &[f64],
        stations: &mut impl Iterator<Item = usize>,
        ctx: &mut RangeHitContext<'_>,
        fast: &FastSegment,
        bail_score: &mut u8,
    ) -> Result<(), &'static str> {
        let window = &depths[self.window_start..self.window_end];
        for rx in stations {
            self.project_range(ranges[rx], ctx);
            let base_cell = rx * depths.len();
            let mut start = self.window_start;
            observe!(|t| t.fast_plan_attempts += 1);
            if let Some(plan) = range_fast_field_plan(window, self, ctx, fast) {
                let outcome = if !B::IS_HAT
                    && plan.use_gauss_recurrence
                    && let Some(gauss_step) = fast.gauss
                {
                    self.accumulate_fast_gaussian_window(
                        sink,
                        window,
                        base_cell + start,
                        ctx,
                        plan,
                        fast,
                        gauss_step,
                    )?
                } else {
                    self.accumulate_fast_window(sink, window, base_cell + start, ctx, plan, fast)?
                };
                match outcome {
                    FastWindowOutcome::Completed => {
                        *bail_score = bail_score.saturating_sub(1);
                        continue;
                    }
                    FastWindowOutcome::Bailed {
                        next_offset,
                        had_certified,
                    } => {
                        start += next_offset;
                        if !had_certified {
                            *bail_score += 2;
                        }
                    }
                }
            }
            self.accumulate_exact_window(sink, depths, start, base_cell, ctx, &mut None)?;
            if *bail_score >= 4 {
                break;
            }
        }
        Ok(())
    }
}

impl CartesianRay<'_> {
    #[allow(clippy::too_many_lines)]
    fn accumulate<B: BeamProfile, S: InfluenceSink, const FAST_FIELD: bool>(
        &self,
        sink: &mut S,
    ) -> Result<(), &'static str> {
        let Self {
            case,
            states,
            launch_angle_radians,
            angular_spacing_radians,
            sorted,
            uniform_depth_grid,
        } = *self;
        let positions = &case.environment.positions;
        let ranges = &positions.receiver_ranges_m;
        let depths = &positions.receiver_depths_m;
        let rectilinear =
            FAST_FIELD || case.environment.run.receiver_grid == ReceiverGrid::Rectilinear;
        let depth_count = if rectilinear { depths.len() } else { 1 };
        let frequency_hz = case.environment.frequency_hz;
        let angular_frequency = 2.0 * PI * frequency_hz;
        let q0 = states[0].speed_mps / angular_spacing_radians;
        let inv_abs_q0 = if FAST_FIELD && (FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&q0.abs()) {
            1.0 / q0.abs()
        } else {
            0.0
        };
        let launch_angle_degrees = launch_angle_radians.to_degrees();
        let ratio = match case.environment.run.source_geometry {
            SourceGeometry::Point => launch_angle_radians.cos().abs().sqrt(),
            SourceGeometry::Line => 1.0,
        } / B::normalization();
        let mut caustic_phase = 0.0;
        let mut q_old = states[0].q[0];
        let mut range_a = states[0].position_m[0];
        let mut cursor = ranges.iter().position(|&r| r > range_a).unwrap_or(0);
        if states[0].tangent[0] < 0.0 {
            cursor = cursor.saturating_sub(1);
        }
        let mut bail_score = 0_u8;
        for (index, pair) in states.windows(2).enumerate() {
            let (previous, current) = (&pair[0], &pair[1]);
            if FAST_FIELD
                && (current.top_bounces != previous.top_bounces
                    || current.bottom_bounces != previous.bottom_bounces)
            {
                bail_score = 0;
            }
            let range_b = current.position_m[0];
            let delta = [
                range_b - previous.position_m[0],
                current.position_m[1] - previous.position_m[1],
            ];
            let min_length = 1.0e3 * spacing(range_b);
            let short = if delta[0].abs() >= min_length || delta[1].abs() >= min_length {
                None
            } else {
                let length = delta[0].hypot(delta[1]);
                if length < min_length {
                    continue;
                }
                Some(length)
            };
            if crosses_caustic(previous.q[0], q_old) {
                caustic_phase += PI / 2.0;
            }
            q_old = previous.q[0];
            let forward = range_b >= range_a;
            let mut columns = crossed_ranges(ranges, &mut cursor, range_a, range_b);
            range_a = range_b;
            if columns.is_empty() {
                continue;
            }
            let mut ctx = RangeHitContext {
                state_index: index + 1,
                previous,
                current,
                range_dot_t: 0.0,
                range_dot_n: 0.0,
                q0,
                inv_abs_q0,
                ratio,
                launch_angle_degrees,
                frequency_hz,
                angular_frequency,
            };
            let length = short.unwrap_or_else(|| delta[0].hypot(delta[1]));
            let geom = Segment::<B>::new(self, &ctx, delta, length, depth_count, caustic_phase);
            if geom.window_start == geom.window_end {
                continue;
            }
            let fast = if FAST_FIELD && bail_score < 4 {
                uniform_depth_grid.and_then(|grid| {
                    geom.prepare_step(grid, &ranges[columns.clone()], depths, &ctx)
                })
            } else {
                None
            };
            let mut stations = std::iter::from_fn(|| {
                if forward {
                    columns.next()
                } else {
                    columns.next_back()
                }
            });
            let mut angle = None;
            if let Some(step) = fast {
                geom.coherent_columns(
                    sink,
                    ranges,
                    depths,
                    &mut stations,
                    &mut ctx,
                    &step,
                    &mut bail_score,
                )?;
            }
            for rx in stations {
                geom.project_range(ranges[rx], &mut ctx);
                let base_cell = rx * depth_count;
                if FAST_FIELD || sorted {
                    geom.accumulate_exact_window(
                        sink,
                        depths,
                        geom.window_start,
                        base_cell,
                        &ctx,
                        &mut angle,
                    )?;
                } else {
                    for iz in geom.window_start..geom.window_end {
                        let z = depths[if rectilinear { iz } else { rx }];
                        if z < geom.minimum_depth || z > geom.maximum_depth {
                            continue;
                        }
                        geom.accumulate_exact(sink, base_cell + iz, z, &ctx, &mut angle)?;
                    }
                }
            }
        }
        Ok(())
    }
}
