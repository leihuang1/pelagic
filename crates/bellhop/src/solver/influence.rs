use std::f64::consts::PI;
use std::sync::atomic::AtomicBool;

use num_complex::{Complex32, Complex64};

use crate::Case;
use crate::model::{BeamComponent, BeamFamily, BeamWidth, ReceiverGrid, RunKind, SourceGeometry};

use super::integrator::RayState;
use super::ssp::{SegmentState, SoundSpeedModel};
use super::{Arrival, RayTermination, ReceiverArrivals, ReceiverEigenrays, trajectory_from_states};

const PHASE_TOLERANCE: f64 = 0.05;

#[allow(clippy::struct_field_names)]
pub(super) struct InfluenceLimits {
    pub max_arrivals_per_receiver: usize,
    pub max_total_arrivals: usize,
    pub max_eigenrays: usize,
    pub max_eigenray_points: usize,
}

pub(super) struct InfluenceCounts {
    pub arrivals: usize,
    pub eigenrays: usize,
    pub eigenray_points: usize,
}

pub(super) enum InfluenceTarget<'a> {
    Eigenrays(&'a mut [ReceiverEigenrays]),
    Arrivals(&'a mut [ReceiverArrivals]),
    Field(&'a mut [Complex32]),
}

/// Contiguous run of field cells written by one ray, replacing per-hit cell
/// indices with slice-based accumulation in [`apply`].
#[derive(Clone, Copy)]
pub(super) struct FieldRun {
    start_cell: u32,
    len: u32,
}

/// One ray's influence in evaluation order. A ray is evaluated without touching
/// shared receivers; [`apply`] then adds its effects exactly where and in the
/// order that direct application would have.
pub(super) enum Effects {
    Eigenrays(Vec<EigenrayHit>),
    Arrivals(Vec<(usize, ArrivalCandidate)>),
    /// Single-precision contributions, rounded as they are accumulated.
    Field {
        coherent: bool,
        runs: Vec<FieldRun>,
        values: Vec<Complex32>,
    },
}

impl Effects {
    pub(super) fn new(kind: RunKind) -> Self {
        match kind {
            RunKind::Eigenrays => Self::Eigenrays(Vec::new()),
            RunKind::Arrivals => Self::Arrivals(Vec::new()),
            RunKind::Coherent | RunKind::SemiCoherent | RunKind::Incoherent => Self::Field {
                coherent: kind == RunKind::Coherent,
                runs: Vec::new(),
                values: Vec::new(),
            },
            RunKind::Rays => unreachable!("ray traces record no influence"),
        }
    }

    pub(super) fn bytes(&self) -> usize {
        match self {
            Self::Eigenrays(hits) => hits.len() * std::mem::size_of::<EigenrayHit>(),
            Self::Arrivals(candidates) => {
                candidates.len() * std::mem::size_of::<(usize, ArrivalCandidate)>()
            }
            Self::Field { runs, values, .. } => {
                runs.len() * std::mem::size_of::<FieldRun>()
                    + values.len() * std::mem::size_of::<Complex32>()
            }
        }
    }

    pub(super) fn capacity_bytes(&self) -> usize {
        match self {
            Self::Eigenrays(hits) => hits
                .capacity()
                .saturating_mul(std::mem::size_of::<EigenrayHit>()),
            Self::Arrivals(candidates) => candidates
                .capacity()
                .saturating_mul(std::mem::size_of::<(usize, ArrivalCandidate)>()),
            Self::Field { runs, values, .. } => runs
                .capacity()
                .saturating_mul(std::mem::size_of::<FieldRun>())
                .saturating_add(
                    values
                        .capacity()
                        .saturating_mul(std::mem::size_of::<Complex32>()),
                ),
        }
    }
}

#[inline(always)]
#[allow(clippy::cast_possible_truncation, clippy::inline_always)]
fn push_field_value(
    runs: &mut Vec<FieldRun>,
    values: &mut Vec<Complex32>,
    cell_index: usize,
    value: Complex32,
) {
    values.push(value);
    if let Some(last) = runs.last_mut()
        && last.start_cell as usize + last.len as usize == cell_index
        && last.len < u32::MAX
    {
        last.len += 1;
    } else {
        runs.push(FieldRun {
            start_cell: cell_index as u32,
            len: 1,
        });
    }
}

/// Where an influence kernel sends a ray's effects.
pub(super) enum Recorder<'a, 'b> {
    /// The thread that owns the receivers applies each effect at once.
    Apply {
        target: &'a mut InfluenceTarget<'b>,
        coherent: bool,
        states: &'a [RayState],
        limits: &'a InfluenceLimits,
        counts: &'a mut InfluenceCounts,
    },
    /// A worker records effects for [`apply`], and gives up the ray as `full`
    /// at `limit` bytes; the owning thread then applies the ray itself.
    Record {
        effects: &'a mut Effects,
        limit: usize,
        full: bool,
    },
}

impl Recorder<'_, '_> {
    pub(super) fn is_full(&self) -> bool {
        matches!(self, Self::Record { full: true, .. })
    }

    fn is_eigenrays(&self) -> bool {
        match self {
            Self::Apply { target, .. } => matches!(target, InfluenceTarget::Eigenrays(_)),
            Self::Record { effects, .. } => matches!(effects, Effects::Eigenrays(_)),
        }
    }

    fn recorded(effects: &Effects, limit: usize, full: &mut bool) -> Result<(), &'static str> {
        if effects.bytes() < limit {
            Ok(())
        } else {
            *full = true;
            Err("influence record limit reached")
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct EigenrayHit {
    cell_index: usize,
    state_index: usize,
    source_angle_degrees: f64,
}

#[allow(
    clippy::cast_sign_loss,
    clippy::needless_range_loop,
    clippy::too_many_arguments,
    clippy::too_many_lines
)]
pub(super) fn cerveny_cartesian(
    case: &Case,
    sound_speed: &SoundSpeedModel,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    recorder: &mut Recorder<'_, '_>,
) -> Result<(), &'static str> {
    if states.len() < 3 {
        return Ok(());
    }
    let options = case
        .environment
        .trace
        .cerveny
        .as_ref()
        .ok_or("Cerveny beam options are missing")?;
    let angular_frequency = 2.0 * PI * case.environment.frequency_hz;
    let epsilon = pick_epsilon(
        case,
        sound_speed,
        states[0],
        launch_angle_radians,
        angular_spacing_radians,
    )?;
    let p_beam: Vec<Complex64> = states
        .iter()
        .map(|state| Complex64::new(state.p[0], 0.0) + epsilon * state.p[1])
        .collect();
    let q_beam: Vec<Complex64> = states
        .iter()
        .map(|state| Complex64::new(state.q[0], 0.0) + epsilon * state.q[1])
        .collect();
    let mut gamma = Vec::with_capacity(states.len());
    let mut branch = Vec::with_capacity(states.len());
    let mut segments = SegmentState::default();
    for (state_index, state) in states.iter().enumerate() {
        let ray_tangent = [
            state.speed_mps * state.tangent[0],
            state.speed_mps * state.tangent[1],
        ];
        let ray_normal = [ray_tangent[1], -ray_tangent[0]];
        let sample = sound_speed.evaluate(state.position_m, &mut segments)?;
        let speed_squared = sample.speed_mps.powi(2);
        let tangent_gradient = dot(sample.gradient, ray_tangent);
        let normal_gradient = dot(sample.gradient, ray_normal);
        let tangent_range = ray_tangent[0];
        let tangent_depth = ray_tangent[1];
        let value = if q_beam[state_index] == Complex64::new(0.0, 0.0) {
            Complex64::new(0.0, 0.0)
        } else {
            0.5 * (p_beam[state_index] / q_beam[state_index] * tangent_range.powi(2)
                + 2.0 * normal_gradient / speed_squared * tangent_depth * tangent_range
                - tangent_gradient / speed_squared * tangent_depth.powi(2))
        };
        gamma.push(value);
        let mut index = branch.last().copied().unwrap_or(1);
        if state_index > 0 {
            branch_cut(
                q_beam[state_index - 1],
                q_beam[state_index],
                options.width,
                &mut index,
            );
        }
        branch.push(index);
    }

    let ranges = &case.environment.positions.receiver_ranges_m;
    let depths = &case.environment.positions.receiver_depths_m;
    let depth_count = match case.environment.run.receiver_grid {
        ReceiverGrid::Rectilinear => depths.len(),
        ReceiverGrid::Irregular => 1,
    };
    let ratio = match case.environment.run.source_geometry {
        SourceGeometry::Point => launch_angle_radians.cos().abs().sqrt(),
        SourceGeometry::Line => 1.0,
    };
    let radius_max = 50.0 * states[0].speed_mps / case.environment.frequency_hz;
    let beam_window_squared = f64::from(options.beam_window).powi(2);
    let image_count = options.image_count.max(0) as usize;
    let top_depth = case.environment.sound_speed.top_depth_m;
    let bottom_depth = case.environment.sound_speed.bottom_depth_m;

    for state_index in 2..states.len() {
        if state_index % 256 == 0 {
            crate::cancellation::check()?;
        }
        let previous = states[state_index - 1];
        let current = states[state_index];
        if current.position_m[0] > ranges[ranges.len() - 1] {
            return Ok(());
        }
        let range_a = previous.position_m[0];
        let range_b = current.position_m[0];
        if (range_b - range_a).abs() < 1.0e3 * spacing(range_b) {
            continue;
        }
        let receiver_a = uniform_receiver_index(ranges, range_a);
        let receiver_b = uniform_receiver_index(ranges, range_b);
        if receiver_a >= receiver_b {
            continue;
        }

        for receiver_index in receiver_a + 1..=receiver_b {
            let fraction = (ranges[receiver_index] - range_a) / (range_b - range_a);
            let position = [
                previous.position_m[0]
                    + fraction * (current.position_m[0] - previous.position_m[0]),
                previous.position_m[1]
                    + fraction * (current.position_m[1] - previous.position_m[1]),
            ];
            let tangent = [
                previous.tangent[0] + fraction * (current.tangent[0] - previous.tangent[0]),
                previous.tangent[1] + fraction * (current.tangent[1] - previous.tangent[1]),
            ];
            let speed = previous.speed_mps + fraction * (current.speed_mps - previous.speed_mps);
            let q = q_beam[state_index - 1]
                + fraction * (q_beam[state_index] - q_beam[state_index - 1]);
            let delay = previous.travel_time_s
                + fraction * (current.travel_time_s - previous.travel_time_s);
            let interpolated_gamma =
                gamma[state_index - 1] + fraction * (gamma[state_index] - gamma[state_index - 1]);
            if interpolated_gamma.im > 0.0 {
                continue;
            }
            // A complex numerator preserves -0 on the WKB square-root branch cut.
            let mut constant = ratio * (Complex64::new(speed * epsilon.norm(), 0.0) / q).sqrt();
            let mut branch_index = branch[state_index - 1];
            branch_cut(q_beam[state_index - 1], q, options.width, &mut branch_index);
            if branch_index < 0 {
                constant = -constant;
            }

            for (depth_index, &receiver_depth) in depths.iter().take(depth_count).enumerate() {
                let mut image_sum = Complex64::new(0.0, 0.0);
                let mut depth_delta = 0.0;
                let mut polarity = 1.0;
                for image in 0..image_count {
                    match image {
                        0 => {
                            depth_delta = receiver_depth - position[1];
                            polarity = 1.0;
                        }
                        1 => {
                            depth_delta = -receiver_depth + 2.0 * top_depth - position[1];
                            polarity = -1.0;
                        }
                        2 => {
                            depth_delta = -receiver_depth + 2.0 * bottom_depth - position[1];
                            polarity = 1.0;
                        }
                        _ => {}
                    }
                    if angular_frequency * interpolated_gamma.im * depth_delta.powi(2)
                        < beam_window_squared
                    {
                        let beam_delay = delay
                            + tangent[1] * depth_delta
                            + interpolated_gamma * depth_delta.powi(2);
                        let exponent = Complex64::new(0.0, -1.0)
                            * (angular_frequency * beam_delay - current.phase_radians);
                        image_sum += polarity
                            * current.amplitude
                            * hermite(depth_delta, radius_max, 2.0 * radius_max)
                            * exponent.exp();
                    }
                }
                let contribution = if case.environment.run.kind == RunKind::Coherent {
                    constant * image_sum
                } else {
                    Complex64::new((constant * image_sum).norm_sqr(), 0.0)
                };
                let cell_index = receiver_index * depth_count + depth_index;
                record_raw_field(recorder, cell_index, contribution)?;
            }
        }
    }
    Ok(())
}

#[allow(
    clippy::cast_sign_loss,
    clippy::needless_range_loop,
    clippy::too_many_arguments,
    clippy::too_many_lines
)]
pub(super) fn cerveny_ray_centered(
    case: &Case,
    sound_speed: &SoundSpeedModel,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    recorder: &mut Recorder<'_, '_>,
) -> Result<(), &'static str> {
    if states.len() < 2 {
        return Ok(());
    }
    let options = case
        .environment
        .trace
        .cerveny
        .as_ref()
        .ok_or("Cerveny beam options are missing")?;
    let angular_frequency = 2.0 * PI * case.environment.frequency_hz;
    let epsilon = pick_epsilon(
        case,
        sound_speed,
        states[0],
        launch_angle_radians,
        angular_spacing_radians,
    )?;
    let q_beam: Vec<Complex64> = states
        .iter()
        .map(|state| Complex64::new(state.q[0], 0.0) + epsilon * state.q[1])
        .collect();
    let gamma: Vec<Complex64> = states
        .iter()
        .zip(&q_beam)
        .map(|(state, &q)| (Complex64::new(state.p[0], 0.0) + epsilon * state.p[1]) / q)
        .collect();
    let mut branch = vec![1; states.len()];
    for state_index in 1..states.len() {
        branch[state_index] = branch[state_index - 1];
        branch_cut(
            q_beam[state_index - 1],
            q_beam[state_index],
            options.width,
            &mut branch[state_index],
        );
    }
    let normal_depth: Vec<f64> = states
        .iter()
        .map(|state| -state.tangent[0] * state.speed_mps)
        .collect();
    let normal_range: Vec<f64> = states
        .iter()
        .map(|state| state.tangent[1] * state.speed_mps)
        .collect();
    let ranges = &case.environment.positions.receiver_ranges_m;
    let depths = &case.environment.positions.receiver_depths_m;
    let depth_count = match case.environment.run.receiver_grid {
        ReceiverGrid::Rectilinear => depths.len(),
        ReceiverGrid::Irregular => 1,
    };
    let ratio = match case.environment.run.source_geometry {
        SourceGeometry::Point => launch_angle_radians.cos().abs().sqrt(),
        SourceGeometry::Line => 1.0,
    };
    let radius_max = 50.0 * states[0].speed_mps / case.environment.frequency_hz;
    let beam_window_squared = f64::from(options.beam_window).powi(2);
    let image_count = options.image_count.max(0) as usize;
    let top_depth = case.environment.sound_speed.top_depth_m;
    let bottom_depth = case.environment.sound_speed.bottom_depth_m;

    let mut stale_normal = 0.0;
    let mut normal_range_flipped = false;
    for (depth_index, &receiver_depth) in depths.iter().take(depth_count).enumerate() {
        for image in 0..image_count {
            let mut prior: Option<(f64, f64, usize)> = None;
            for state_index in 1..states.len() {
                if state_index % 256 == 0 {
                    crate::cancellation::check()?;
                }
                if normal_depth[state_index].abs() < f64::EPSILON {
                    continue;
                }
                if image == 1 || image == 2 {
                    normal_range_flipped = !normal_range_flipped;
                }
                let normal_b = match image {
                    0 => {
                        (receiver_depth - states[state_index].position_m[1])
                            / normal_depth[state_index]
                    }
                    1 => {
                        (receiver_depth - (2.0 * top_depth - states[state_index].position_m[1]))
                            / normal_depth[state_index]
                    }
                    2 => {
                        (receiver_depth - (2.0 * bottom_depth - states[state_index].position_m[1]))
                            / normal_depth[state_index]
                    }
                    _ => stale_normal,
                };
                stale_normal = normal_b;
                let signed_normal_range = if normal_range_flipped {
                    -normal_range[state_index]
                } else {
                    normal_range[state_index]
                };
                let range_b = states[state_index].position_m[0] + normal_b * signed_normal_range;
                let receiver_b = uniform_receiver_index(ranges, range_b);
                let Some((normal_a, range_a, receiver_a)) = prior else {
                    prior = Some((normal_b, range_b, receiver_b));
                    continue;
                };
                if receiver_a >= receiver_b
                    || (states[state_index].position_m[0] - states[state_index - 1].position_m[0])
                        .abs()
                        < 1.0e3 * spacing(states[state_index].position_m[0])
                {
                    prior = Some((normal_b, range_b, receiver_b));
                    continue;
                }

                for receiver_index in receiver_a + 1..=receiver_b {
                    let fraction = (ranges[receiver_index] - range_a) / (range_b - range_a);
                    let q = q_beam[state_index - 1]
                        + fraction * (q_beam[state_index] - q_beam[state_index - 1]);
                    let interpolated_gamma = gamma[state_index - 1]
                        + fraction * (gamma[state_index] - gamma[state_index - 1]);
                    let normal = normal_a + fraction * (normal_b - normal_a);
                    if interpolated_gamma.im > 0.0
                        || -0.5 * angular_frequency * interpolated_gamma.im * normal.powi(2)
                            >= beam_window_squared
                    {
                        continue;
                    }
                    let delay = states[state_index - 1].travel_time_s
                        + fraction
                            * (states[state_index].travel_time_s
                                - states[state_index - 1].travel_time_s);
                    let speed = states[state_index - 1].speed_mps;
                    let mut contribution = ratio
                        * states[state_index].amplitude
                        * (Complex64::new(speed * epsilon.norm(), 0.0) / q).sqrt()
                        * (Complex64::new(0.0, -1.0)
                            * (angular_frequency
                                * (delay + 0.5 * interpolated_gamma * normal.powi(2))
                                - states[state_index].phase_radians))
                            .exp();
                    match options.component {
                        BeamComponent::Vertical => {
                            let normal_pressure = Complex64::new(0.0, -1.0)
                                * angular_frequency
                                * interpolated_gamma
                                * normal
                                * contribution;
                            let tangent_pressure = Complex64::new(0.0, -1.0) * angular_frequency
                                / speed
                                * contribution;
                            contribution = speed
                                * (normal_pressure.conj() * states[state_index].tangent[0]
                                    + tangent_pressure.conj() * states[state_index].tangent[1]);
                        }
                        BeamComponent::Horizontal => {
                            let normal_pressure = Complex64::new(0.0, -1.0)
                                * angular_frequency
                                * interpolated_gamma
                                * normal
                                * contribution;
                            let tangent_pressure = Complex64::new(0.0, -1.0) * angular_frequency
                                / speed
                                * contribution;
                            contribution = speed
                                * (-normal_pressure * states[state_index].tangent[1]
                                    + tangent_pressure * states[state_index].tangent[0]);
                        }
                        BeamComponent::Pressure | BeamComponent::Displacement => {}
                    }
                    let mut branch_index = branch[state_index - 1];
                    branch_cut(q_beam[state_index - 1], q, options.width, &mut branch_index);
                    if branch_index < 0 {
                        contribution = -contribution;
                    }
                    if image == 1 {
                        contribution = -contribution;
                    }
                    if case.environment.run.kind != RunKind::Coherent {
                        contribution = Complex64::new(contribution.norm_sqr(), 0.0);
                    }
                    contribution *= hermite(normal, radius_max, 2.0 * radius_max);
                    let cell_index = receiver_index * depth_count + depth_index;
                    record_raw_field(recorder, cell_index, contribution)?;
                }
                prior = Some((normal_b, range_b, receiver_b));
            }
        }
    }
    Ok(())
}

fn pick_epsilon(
    case: &Case,
    sound_speed: &SoundSpeedModel,
    source: RayState,
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
) -> Result<Complex64, &'static str> {
    let options = case
        .environment
        .trace
        .cerveny
        .as_ref()
        .ok_or("Cerveny beam options are missing")?;
    let angular_frequency = 2.0 * PI * case.environment.frequency_hz;
    let epsilon = match options.width {
        BeamWidth::SpaceFilling => {
            let half_width = 2.0 / (angular_frequency / source.speed_mps * angular_spacing_radians);
            Complex64::new(0.0, 0.5 * angular_frequency * half_width.powi(2))
        }
        BeamWidth::Minimum => {
            let half_width =
                (2.0 * source.speed_mps * 1000.0 * options.loop_range / angular_frequency).sqrt();
            Complex64::new(0.0, 0.5 * angular_frequency * half_width.powi(2))
        }
        BeamWidth::Wkb => {
            let sample = sound_speed.evaluate(source.position_m, &mut SegmentState::default())?;
            if sample.gradient[1] == 0.0 {
                Complex64::new(1.0e10, 0.0)
            } else {
                Complex64::new(
                    (-launch_angle_radians.sin() / launch_angle_radians.powi(2).cos())
                        * source.speed_mps.powi(2)
                        / sample.gradient[1],
                    0.0,
                )
            }
        }
    };
    Ok(options.epsilon_multiplier * epsilon)
}

fn branch_cut(q1: Complex64, q2: Complex64, width: BeamWidth, index: &mut i32) {
    let crossed = match width {
        BeamWidth::Wkb => (q1.re < 0.0 && q2.re >= 0.0) || (q1.re > 0.0 && q2.re <= 0.0),
        BeamWidth::SpaceFilling | BeamWidth::Minimum => {
            q2.re < 0.0 && ((q1.im < 0.0 && q2.im >= 0.0) || (q1.im > 0.0 && q2.im <= 0.0))
        }
    };
    if crossed {
        *index = -*index;
    }
}

fn hermite(value: f64, inner: f64, outer: f64) -> f64 {
    let absolute = value.abs();
    if absolute <= inner {
        1.0
    } else if absolute >= outer {
        0.0
    } else {
        let fraction = (absolute - inner) / (outer - inner);
        (1.0 + 2.0 * fraction) * (1.0 - fraction).powi(2)
    }
}

/// Maximum consecutive depth hits advanced by complex-phasor multiplication
/// before re-anchoring directly from `sin_cos`.
const PHASE_REANCHOR_INTERVAL: usize = 64;

#[cfg(test)]
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct FastPathTelemetry {
    pub(super) fast_field_rays: usize,
    pub(super) recurrence_steps: usize,
    pub(super) reanchors_after_interval: usize,
    pub(super) caustic_rotation_steps: usize,
    pub(super) caustic_rotation_anchors: usize,
    pub(super) fast_far_field_hits: usize,
    pub(super) fast_near_field_hits: usize,
    pub(super) certified_field_hits: usize,
    pub(super) cold_boundary_hits: usize,
    pub(super) cold_rounding_hits: usize,
}

#[cfg(test)]
thread_local! {
    static FAST_PATH_TELEMETRY: std::cell::Cell<FastPathTelemetry> =
        const { std::cell::Cell::new(FastPathTelemetry {
            fast_field_rays: 0,
            recurrence_steps: 0,
            reanchors_after_interval: 0,
            caustic_rotation_steps: 0,
            caustic_rotation_anchors: 0,
            fast_far_field_hits: 0,
            fast_near_field_hits: 0,
            certified_field_hits: 0,
            cold_boundary_hits: 0,
            cold_rounding_hits: 0,
        }) };
    static FORCE_EXACT_P1: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(super) fn reset_fast_path_telemetry() {
    FAST_PATH_TELEMETRY.with(|cell| cell.set(FastPathTelemetry::default()));
}

#[cfg(test)]
pub(super) fn read_fast_path_telemetry() -> FastPathTelemetry {
    FAST_PATH_TELEMETRY.with(std::cell::Cell::get)
}

#[cfg(test)]
fn bump_fast_path_telemetry(f: impl FnOnce(&mut FastPathTelemetry)) {
    FAST_PATH_TELEMETRY.with(|cell| {
        let mut t = cell.get();
        f(&mut t);
        cell.set(t);
    });
}

/// Runs `f` on the current thread with the P2 Cartesian fast paths disabled so
/// tests can compare P2 against same-platform exact P1 without hardcoded
/// platform-specific libm hex expectations. Call inside single-threaded scope
/// (`parallelism::with_threads(NonZeroUsize::MIN, ...)`).
#[cfg(test)]
pub(super) fn with_forced_exact_p1<T>(f: impl FnOnce() -> T) -> T {
    FORCE_EXACT_P1.with(|cell| {
        struct Reset<'a>(&'a std::cell::Cell<bool>, bool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.set(self.1);
            }
        }
        let _guard = Reset(cell, cell.replace(true));
        f()
    })
}

#[cfg(test)]
#[inline(always)]
#[allow(clippy::inline_always)]
fn force_exact_p1() -> bool {
    FORCE_EXACT_P1.with(std::cell::Cell::get)
}

#[cfg(not(test))]
#[inline(always)]
#[allow(clippy::inline_always)]
const fn force_exact_p1() -> bool {
    false
}

/// Safe normal floating-point range for fast-algebra inputs so no eliminated
/// intermediate (`speed / abs_q`, `q0 / abs_q`, `sigma * spreading`,
/// `constant^2`, or `dtheta`) can overflow, underflow, or enter subnormals.
const FAST_MIN_NORMAL: f64 = 1.0e-40;
const FAST_MAX_NORMAL: f64 = 1.0e40;

/// Uniformly spaced sorted receiver-depth grid metadata used to advance
/// lossless coherent phases by complex multiplication instead of calling
/// `sin_cos` on every receiver depth.
#[derive(Clone, Copy, Debug)]
pub(super) struct UniformDepthGrid {
    dz: f64,
    max_step_err: f64,
}

/// Detects whether a sorted rectilinear receiver-depth axis has strictly
/// positive, nearly equal adjacent steps within relative tolerance `1e-11`.
pub(super) fn detect_uniform_depth_grid(depths: &[f64]) -> Option<UniformDepthGrid> {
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
struct PhaseRecurrence {
    step_cos: f64,
    step_sin: f64,
    cos: f64,
    sin: f64,
    last_offset: usize,
    steps_since_anchor: usize,
}

impl PhaseRecurrence {
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn new(step_cos: f64, step_sin: f64) -> Self {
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
    fn can_step(&self, offset: usize) -> bool {
        self.steps_since_anchor < PHASE_REANCHOR_INTERVAL && offset == self.last_offset + 1
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn step(&mut self, offset: usize, caustic_shift: bool) -> (f64, f64) {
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
    fn anchor(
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
const FAST_MIN_WINDOW_DEPTHS: usize = 12;

#[derive(Clone, Copy)]
struct StepPhasor {
    cos: f64,
    sin: f64,
    dtheta_abs: f64,
    grid_phase_err: f64,
}

#[allow(clippy::too_many_arguments)]
fn compute_step_phasor(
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
fn certified_complex32_normal(re: f64, im: f64, err: f64) -> Option<Complex32> {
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
struct FastRangePlan {
    /// Guaranteed miss/hit boundary: `diff <= -miss_margin` proves exact P1 rejects,
    /// `diff > miss_margin` proves exact P1 accepts.
    miss_margin: f64,
    /// Upper bound on coherent `(re, im)` error relative to `|amplitude|` (Gaussian)
    /// or `|constant|` (Hat), covering amplitude, weight, and recurrence phase.
    coherent_err: f64,
    caustic_shift: bool,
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
fn range_fast_field_plan(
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
fn fast_exp_neg8(x: f64) -> f64 {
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

/// Monomorphized sink for Cartesian geometric influence loops so each run kind
/// and Apply/Record mode gets a branch-free inner loop with dead fields
/// (such as `atan2` receiver angles in field runs) statically eliminated.
trait InfluenceSink {
    const NEEDS_RECEIVER_ANGLE: bool;
    const NEEDS_INCOHERENT: bool;
    const IS_EIGENRAYS: bool;
    const IS_FIELD: bool;
    const IS_COHERENT_FIELD: bool;

    #[allow(clippy::too_many_arguments)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        state_index: usize,
        amplitude: f64,
        phase_radians: f64,
        delay: Complex64,
        source_angle_degrees: f64,
        receiver_angle_degrees: f64,
        top_bounces: u32,
        bottom_bounces: u32,
        incoherent_intensity: f64,
        frequency_hz: f64,
        angular_frequency: f64,
    ) -> Result<(), &'static str>;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_field_value(
        &mut self,
        _cell_index: usize,
        _value: Complex32,
    ) -> Result<(), &'static str> {
        unreachable!("only implemented for field sinks")
    }
}

struct ApplyField<'a, const COHERENT: bool> {
    pressure: &'a mut [Complex32],
    cancel: Option<&'a AtomicBool>,
}

impl<const COHERENT: bool> InfluenceSink for ApplyField<'_, COHERENT> {
    const NEEDS_RECEIVER_ANGLE: bool = false;
    const NEEDS_INCOHERENT: bool = !COHERENT;
    const IS_EIGENRAYS: bool = false;
    const IS_FIELD: bool = true;
    const IS_COHERENT_FIELD: bool = COHERENT;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        _state_index: usize,
        amplitude: f64,
        phase_radians: f64,
        delay: Complex64,
        _source_angle_degrees: f64,
        _receiver_angle_degrees: f64,
        _top_bounces: u32,
        _bottom_bounces: u32,
        incoherent_intensity: f64,
        _frequency_hz: f64,
        angular_frequency: f64,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.cancel)?;
        }
        let contribution = if COHERENT {
            coherent_field_contribution(amplitude, phase_radians, delay, angular_frequency)
        } else {
            incoherent_field_contribution(incoherent_intensity, delay.im, angular_frequency)
        };
        self.pressure[cell_index] += contribution;
        Ok(())
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_field_value(
        &mut self,
        cell_index: usize,
        value: Complex32,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.cancel)?;
        }
        self.pressure[cell_index] += value;
        Ok(())
    }
}

/// Shared run-length writer for recorded coherent and incoherent field hits.
/// Flushes the open run on drop so early error or cancellation keeps `runs` and
/// `values` consistent.
struct FieldRunWriter<'a> {
    runs: &'a mut Vec<FieldRun>,
    values: &'a mut Vec<Complex32>,
    run_start: u32,
    run_len: u32,
    next_cell: usize,
    limit: usize,
    full: &'a mut bool,
    cancel: Option<&'a AtomicBool>,
}

impl<'a> FieldRunWriter<'a> {
    fn new(
        runs: &'a mut Vec<FieldRun>,
        values: &'a mut Vec<Complex32>,
        limit: usize,
        full: &'a mut bool,
        cancel: Option<&'a AtomicBool>,
    ) -> Self {
        Self {
            runs,
            values,
            run_start: 0,
            run_len: 0,
            next_cell: usize::MAX,
            limit,
            full,
            cancel,
        }
    }

    #[inline(always)]
    #[allow(clippy::cast_possible_truncation, clippy::inline_always)]
    fn push(&mut self, cell_index: usize, value: Complex32) -> Result<(), &'static str> {
        self.values.push(value);
        if cell_index == self.next_cell && self.run_len < u32::MAX {
            self.run_len += 1;
            self.next_cell += 1;
        } else {
            if self.run_len > 0 {
                self.runs.push(FieldRun {
                    start_cell: self.run_start,
                    len: self.run_len,
                });
            }
            self.run_start = cell_index as u32;
            self.run_len = 1;
            self.next_cell = cell_index + 1;
        }
        let bytes = self.values.len() * std::mem::size_of::<Complex32>()
            + (self.runs.len() + 1) * std::mem::size_of::<FieldRun>();
        if bytes < self.limit {
            Ok(())
        } else {
            *self.full = true;
            Err("influence record limit reached")
        }
    }
}

impl Drop for FieldRunWriter<'_> {
    fn drop(&mut self) {
        if self.run_len > 0 {
            self.runs.push(FieldRun {
                start_cell: self.run_start,
                len: self.run_len,
            });
            self.run_len = 0;
        }
    }
}

struct RecordField<'a, const COHERENT: bool>(FieldRunWriter<'a>);

impl<const COHERENT: bool> InfluenceSink for RecordField<'_, COHERENT> {
    const NEEDS_RECEIVER_ANGLE: bool = false;
    const NEEDS_INCOHERENT: bool = !COHERENT;
    const IS_EIGENRAYS: bool = false;
    const IS_FIELD: bool = true;
    const IS_COHERENT_FIELD: bool = COHERENT;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        _state_index: usize,
        amplitude: f64,
        phase_radians: f64,
        delay: Complex64,
        _source_angle_degrees: f64,
        _receiver_angle_degrees: f64,
        _top_bounces: u32,
        _bottom_bounces: u32,
        incoherent_intensity: f64,
        _frequency_hz: f64,
        angular_frequency: f64,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.0.cancel)?;
        }
        let value = if COHERENT {
            coherent_field_contribution(amplitude, phase_radians, delay, angular_frequency)
        } else {
            incoherent_field_contribution(incoherent_intensity, delay.im, angular_frequency)
        };
        self.0.push(cell_index, value)
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_field_value(
        &mut self,
        cell_index: usize,
        value: Complex32,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.0.cancel)?;
        }
        self.0.push(cell_index, value)
    }
}

struct ApplyArrivals<'a> {
    receivers: &'a mut [ReceiverArrivals],
    limits: &'a InfluenceLimits,
    counts: &'a mut InfluenceCounts,
    cancel: Option<&'a AtomicBool>,
}

impl InfluenceSink for ApplyArrivals<'_> {
    const NEEDS_RECEIVER_ANGLE: bool = true;
    const NEEDS_INCOHERENT: bool = false;
    const IS_EIGENRAYS: bool = false;
    const IS_FIELD: bool = false;
    const IS_COHERENT_FIELD: bool = false;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        _state_index: usize,
        amplitude: f64,
        phase_radians: f64,
        delay: Complex64,
        source_angle_degrees: f64,
        receiver_angle_degrees: f64,
        top_bounces: u32,
        bottom_bounces: u32,
        _incoherent_intensity: f64,
        frequency_hz: f64,
        _angular_frequency: f64,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.cancel)?;
        }
        add_arrival(
            &mut self.receivers[cell_index],
            ArrivalCandidate {
                amplitude,
                phase_radians,
                delay,
                source_angle_degrees,
                receiver_angle_degrees,
                top_bounces,
                bottom_bounces,
                incoherent_intensity: 0.0,
            },
            frequency_hz,
            self.limits,
            self.counts,
        )
    }
}

struct RecordArrivals<'a> {
    candidates: &'a mut Vec<(usize, ArrivalCandidate)>,
    max_len: usize,
    full: &'a mut bool,
    cancel: Option<&'a AtomicBool>,
}

impl InfluenceSink for RecordArrivals<'_> {
    const NEEDS_RECEIVER_ANGLE: bool = true;
    const NEEDS_INCOHERENT: bool = false;
    const IS_EIGENRAYS: bool = false;
    const IS_FIELD: bool = false;
    const IS_COHERENT_FIELD: bool = false;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        _state_index: usize,
        amplitude: f64,
        phase_radians: f64,
        delay: Complex64,
        source_angle_degrees: f64,
        receiver_angle_degrees: f64,
        top_bounces: u32,
        bottom_bounces: u32,
        _incoherent_intensity: f64,
        _frequency_hz: f64,
        _angular_frequency: f64,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.cancel)?;
        }
        self.candidates.push((
            cell_index,
            ArrivalCandidate {
                amplitude,
                phase_radians,
                delay,
                source_angle_degrees,
                receiver_angle_degrees,
                top_bounces,
                bottom_bounces,
                incoherent_intensity: 0.0,
            },
        ));
        if self.candidates.len() < self.max_len {
            Ok(())
        } else {
            *self.full = true;
            Err("influence record limit reached")
        }
    }
}

struct ApplyEigenrays<'a> {
    receivers: &'a mut [ReceiverEigenrays],
    states: &'a [RayState],
    limits: &'a InfluenceLimits,
    counts: &'a mut InfluenceCounts,
    cancel: Option<&'a AtomicBool>,
}

impl InfluenceSink for ApplyEigenrays<'_> {
    const NEEDS_RECEIVER_ANGLE: bool = false;
    const NEEDS_INCOHERENT: bool = false;
    const IS_EIGENRAYS: bool = true;
    const IS_FIELD: bool = false;
    const IS_COHERENT_FIELD: bool = false;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        state_index: usize,
        _amplitude: f64,
        _phase_radians: f64,
        _delay: Complex64,
        source_angle_degrees: f64,
        _receiver_angle_degrees: f64,
        _top_bounces: u32,
        _bottom_bounces: u32,
        _incoherent_intensity: f64,
        _frequency_hz: f64,
        _angular_frequency: f64,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.cancel)?;
        }
        add_eigenray(
            self.receivers,
            EigenrayHit {
                cell_index,
                state_index,
                source_angle_degrees,
            },
            self.states,
            self.limits,
            self.counts,
        )
    }
}

struct RecordEigenrays<'a> {
    hits: &'a mut Vec<EigenrayHit>,
    max_len: usize,
    full: &'a mut bool,
    cancel: Option<&'a AtomicBool>,
}

impl InfluenceSink for RecordEigenrays<'_> {
    const NEEDS_RECEIVER_ANGLE: bool = false;
    const NEEDS_INCOHERENT: bool = false;
    const IS_EIGENRAYS: bool = true;
    const IS_FIELD: bool = false;
    const IS_COHERENT_FIELD: bool = false;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        state_index: usize,
        _amplitude: f64,
        _phase_radians: f64,
        _delay: Complex64,
        source_angle_degrees: f64,
        _receiver_angle_degrees: f64,
        _top_bounces: u32,
        _bottom_bounces: u32,
        _incoherent_intensity: f64,
        _frequency_hz: f64,
        _angular_frequency: f64,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.cancel)?;
        }
        self.hits.push(EigenrayHit {
            cell_index,
            state_index,
            source_angle_degrees,
        });
        if self.hits.len() < self.max_len {
            Ok(())
        } else {
            *self.full = true;
            Err("influence record limit reached")
        }
    }
}

/// Coarse local receiver-range density bucket covered by a single ray segment
/// `[min_range, max_range)`, determining how many receiver ranges share one
/// `compute_step_phasor` (`sin_cos` + `sqrt` + `fdiv`) segment initialization.
#[derive(Clone, Copy)]
enum SegmentRangeTier {
    /// 1 or 2 receiver ranges fall inside this segment.
    Sparse,
    /// 3 to 7 receiver ranges fall inside this segment.
    Medium,
    /// At least 8 receiver ranges fall inside this segment.
    Dense,
}

/// Classifies in O(1) how many strictly increasing receiver ranges lie inside
/// the segment starting from `receiver_index` (`forward = true` for advancing
/// ranges `>= min_range`, `false` for backward ranges `< max_range`).
#[inline]
fn segment_range_tier(
    ranges: &[f64],
    receiver_index: usize,
    min_range: f64,
    max_range: f64,
    forward: bool,
) -> SegmentRangeTier {
    if forward {
        if receiver_index
            .checked_add(7)
            .and_then(|i| ranges.get(i))
            .is_some_and(|&r| r < max_range)
        {
            SegmentRangeTier::Dense
        } else if receiver_index
            .checked_add(2)
            .and_then(|i| ranges.get(i))
            .is_some_and(|&r| r < max_range)
        {
            SegmentRangeTier::Medium
        } else {
            SegmentRangeTier::Sparse
        }
    } else if receiver_index >= 7 && ranges[receiver_index - 7] >= min_range {
        SegmentRangeTier::Dense
    } else if receiver_index >= 2 && ranges[receiver_index - 2] >= min_range {
        SegmentRangeTier::Medium
    } else {
        SegmentRangeTier::Sparse
    }
}

/// Minimum per-range vertical beam hit width (in uniform depth steps `dz`)
/// needed for a segment with active depth window `window_len >= 12` and local
/// receiver-range density `tier` to amortize per-segment `compute_step_phasor`
/// and per-range plan setup. Dense segments (`>= 8` ranges) amortize
/// `compute_step_phasor` so eliminating `2 * window_len` `fdiv`s already breaks
/// even by 24 depths; medium (`3..=7` ranges) breaks even by 32 depths; sparse
/// (`1..=2` ranges) requires either `>= 48` depths or multi-hit beam width up
/// to `4 * dz`.
#[inline]
fn fast_min_hit_width_steps(window_len: usize, tier: SegmentRangeTier) -> f64 {
    const INV_THREE: f64 = 1.0 / 3.0;
    #[allow(clippy::cast_precision_loss)]
    match tier {
        SegmentRangeTier::Dense => {
            (24_usize.saturating_sub(window_len) as f64 * INV_THREE).min(4.0)
        }
        SegmentRangeTier::Medium => (32_usize.saturating_sub(window_len) as f64 * 0.4).min(4.0),
        SegmentRangeTier::Sparse => (48_usize.saturating_sub(window_len) as f64 * 0.25).min(4.0),
    }
}

/// Exact zero-`sqrt`, zero-`fdiv` algebraic check for
/// `2 * cutoff / |tangent_x| >= min_hit_steps * dz`, given
/// `width_steps = 2 * cutoff / dz`.
#[inline]
fn segment_meets_hit_width(
    width_steps: f64,
    min_hit_steps: f64,
    range_sq: f64,
    depth_sq: f64,
) -> bool {
    if min_hit_steps <= 0.0 || width_steps >= min_hit_steps {
        return true;
    }
    let w_sq = width_steps * width_steps;
    let m_sq = min_hit_steps * min_hit_steps;
    w_sq * depth_sq >= (m_sq - w_sq) * range_sq
}

/// Advances `idx` forward to the smallest index `>= *idx` with `ranges[i] >= target`
/// (or `ranges.len()`), using a short linear scan for nearby ranges (`< 8` steps)
/// and L1-friendly galloping binary search for dense segments or large jumps.
#[inline]
fn advance_range_index(ranges: &[f64], idx: &mut usize, target: f64) {
    let len = ranges.len();
    let start = *idx;
    if start >= len || ranges[start] >= target {
        return;
    }
    if start + 7 < len && ranges[start + 7] < target {
        let mut lo = start + 8;
        let mut step = 8_usize;
        let mut hi = lo.saturating_add(step).min(len);
        while hi < len && ranges[hi] < target {
            lo = hi + 1;
            step = step.saturating_mul(2);
            hi = lo.saturating_add(step).min(len);
        }
        *idx = lo + ranges[lo..hi].partition_point(|&r| r < target);
        return;
    }
    let linear_end = (start + 7).min(len);
    let mut i = start + 1;
    while i < linear_end && ranges[i] < target {
        i += 1;
    }
    *idx = i;
}

/// Advances or rewinds `rx_idx` so `*rx_idx == ranges.partition_point(|&r| r < target)`,
/// taking O(1) linear steps for nearby segments and falling back to galloping or
/// binary search on large range jumps.
#[inline]
fn seek_range_index(ranges: &[f64], rx_idx: &mut usize, target: f64) {
    if *rx_idx < ranges.len() && ranges[*rx_idx] < target {
        advance_range_index(ranges, rx_idx, target);
    } else if *rx_idx > 0 && ranges[*rx_idx - 1] >= target {
        if *rx_idx >= 8 && ranges[*rx_idx - 8] >= target {
            *rx_idx = ranges[..*rx_idx].partition_point(|&r| r < target);
        } else {
            while *rx_idx > 0 && ranges[*rx_idx - 1] >= target {
                *rx_idx -= 1;
            }
        }
    }
}

/// Locates the first receiver range index in `[seg_min_r, seg_max_r)` for segment
/// `seg_idx`, advancing `rx_idx` on empty forward segments and matching
/// `geo_*_cartesian_with`'s segment-0 source-colocated exclusion.
#[inline]
#[allow(clippy::too_many_arguments)]
fn segment_first_range(
    ranges: &[f64],
    rx_idx: &mut usize,
    seg_idx: usize,
    source_r: f64,
    forward_launch: bool,
    seg_min_r: f64,
    seg_max_r: f64,
    forward_seg: bool,
) -> Option<usize> {
    seek_range_index(ranges, rx_idx, seg_min_r);
    let mut first_rx = *rx_idx;
    if seg_idx == 0 && forward_launch {
        while first_rx < ranges.len() && ranges[first_rx] <= source_r {
            first_rx += 1;
        }
        if first_rx == ranges.len() {
            first_rx = *rx_idx;
        }
    }
    if first_rx >= ranges.len() || ranges[first_rx] >= seg_max_r {
        if forward_seg {
            *rx_idx = first_rx;
        }
        return None;
    }
    Some(first_rx)
}

/// Cold fallback for [`ray_can_use_fast_window`] when the continuous inner-interval
/// `q(r, z)` sign check fails on a non-steep segment: snaps `[q_z0, q_z1]` to the
/// actual discrete receiver depths inside that conservative inner interval while
/// keeping the actual segment receiver-range projection bounds `[sr_min, sr_max]`.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn discrete_q_can_stay_same_sign(
    depths: &[f64],
    q_z0: f64,
    q_z1: f64,
    prev_z: f64,
    dz_seg: f64,
    dq: f64,
    q_base: f64,
    sr_min: f64,
    sr_max: f64,
) -> bool {
    let lo_idx = depths.partition_point(|&z| z < q_z0);
    let hi_end = depths.partition_point(|&z| z <= q_z1);
    if lo_idx >= hi_end {
        return true;
    }
    let p0 = (depths[lo_idx] - prev_z) * dz_seg * dq;
    let p1 = (depths[hi_end - 1] - prev_z) * dz_seg * dq;
    (q_base + p0.min(p1) + sr_max > 0.0) || (q_base + p0.max(p1) + sr_min < 0.0)
}

/// Ray-entry feasibility scan (with a zero-`sqrt`, zero-`fdiv` per-segment
/// loop; divisions happen once at ray entry) confirming that the ray has
/// enough amortizable lossless work inside the receiver grid to justify
/// entering `FAST_FIELD = true`. Multi-hit segments (`>= 4 * dz` vertical hit
/// width) qualify immediately; narrower segments that rely on long-window
/// `fdiv` elimination are scored across the whole ray by net gain vs fallback
/// overhead over `[seg_min_r, seg_max_r)` (with segment-0 source exclusion,
/// excluding empty range gaps and depth-missed non-steep segments). Each
/// qualifying narrow segment contributes `seg_ranges * est_window_len - 32`
/// (accounting for its `compute_step_phasor` setup), while each non-qualifying
/// active segment contributes per-segment setup + per-range exact-fallback call
/// cost (`64 + 4 * seg_ranges`, independent of `est_window_len` since the exact
/// inner depth loop is unchanged). This separates sparse non-qualifying grids
/// from dense zero-plan bands (e.g. near-source `q` sign-flip segments) and
/// short grazing windows without dropping profitable far-field survey bands.
#[allow(clippy::too_many_lines)]
fn ray_can_use_fast_window(
    is_hat: bool,
    case: &Case,
    states: &[RayState],
    angular_spacing_radians: f64,
    grid: UniformDepthGrid,
) -> bool {
    let ranges = &case.environment.positions.receiver_ranges_m;
    let (Some(&min_rx_range), Some(&max_rx_range)) = (ranges.first(), ranges.last()) else {
        return false;
    };
    let depths = &case.environment.positions.receiver_depths_m;
    let (Some(&min_rx_depth), Some(&max_rx_depth)) = (depths.first(), depths.last()) else {
        return false;
    };
    let frequency_hz = case.environment.frequency_hz;
    let angular_frequency = 2.0 * PI * frequency_hz;
    let q0 = states[0].speed_mps / angular_spacing_radians;
    if !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&angular_frequency)
        || !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&q0.abs())
    {
        return false;
    }
    let inv_abs_q0 = 1.0 / q0.abs();
    let pi_over_freq = PI / frequency_hz;
    let near_field_coeff = f64::from(0.2_f32) * frequency_hz;
    let depth_count = depths.len();
    let inv_dz = 1.0 / grid.dz;
    if !inv_dz.is_finite() {
        return false;
    }
    #[allow(clippy::cast_precision_loss)]
    let min_span = ((FAST_MIN_WINDOW_DEPTHS - 1) as f64) * 0.99 * grid.dz;
    let omega_dz = angular_frequency * grid.dz;
    // Combine `|dtheta| <= 1.01e3` and `grid_phase_err = 64 * omega * max_step_err * |dz_seg * dt_re| / len_sq <= 1.01e-11`
    // into one zero-`fdiv`, zero-`sqrt` coefficient before the loop.
    #[allow(clippy::cast_precision_loss)]
    let grid_err_scaled =
        1.0e14 * (PHASE_REANCHOR_INTERVAL as f64) * angular_frequency * grid.max_step_err;
    let phase_step_coeff = omega_dz.max(grid_err_scaled);
    let source_r = states[0].position_m[0];
    let forward_launch = states[0].tangent[0] >= 0.0;
    // When `depth_count <= FAST_MIN_WINDOW_DEPTHS` (`12`), `fast_min_hit_width_steps`
    // is `4.0` for every tier, so only wide multi-hit (`>= 4 * dz`) segments can qualify.
    let track_narrow = depth_count > FAST_MIN_WINDOW_DEPTHS;
    let mut rx_idx = 0_usize;
    let mut narrow_qual_gain = 0_usize;
    let mut non_qual_cost = 0_usize;

    for (seg_idx, pair) in states.windows(2).enumerate() {
        let prev = &pair[0];
        let curr = &pair[1];
        // Only segments overlapping `[min_rx_range, max_rx_range]` can contribute
        // receiver ranges (`receiver_range >= min_range && receiver_range < max_range`).
        // Continue (never break) because refracted/reflected rays can turn back.
        let dx = curr.position_m[0] - prev.position_m[0];
        let (seg_min_r, seg_max_r) = if dx >= 0.0 {
            (prev.position_m[0], curr.position_m[0])
        } else {
            (curr.position_m[0], prev.position_m[0])
        };
        if !(seg_min_r < seg_max_r && seg_max_r > min_rx_range && seg_min_r <= max_rx_range) {
            continue;
        }
        let (seg_ranges, seg_r_first, seg_r_last) = if track_narrow {
            let Some(first_rx) = segment_first_range(
                ranges,
                &mut rx_idx,
                seg_idx,
                source_r,
                forward_launch,
                seg_min_r,
                seg_max_r,
                dx >= 0.0,
            ) else {
                continue;
            };
            let mut end_rx = first_rx + 1;
            if end_rx < ranges.len() && ranges[end_rx] < seg_max_r {
                advance_range_index(ranges, &mut end_rx, seg_max_r);
            }
            if dx >= 0.0 {
                rx_idx = end_rx;
            }
            (end_rx - first_rx, ranges[first_rx], ranges[end_rx - 1])
        } else {
            (0, seg_min_r, seg_max_r)
        };

        let dz_seg = curr.position_m[1] - prev.position_m[1];
        let range_sq = dx * dx;
        let depth_sq = dz_seg * dz_seg;
        let len_sq = range_sq + depth_sq;
        if !(len_sq.is_finite() && len_sq > 0.0) {
            continue;
        }
        let max_q = prev.q[0].abs().max(curr.q[0].abs());
        let cutoff = if is_hat {
            max_q * inv_abs_q0
        } else {
            let floor = (near_field_coeff * curr.travel_time_s.re)
                .min(prev.speed_mps * pi_over_freq)
                .max(0.0);
            4.0 * (max_q * inv_abs_q0).max(floor)
        };
        let is_steep = 3.0 * range_sq <= depth_sq;
        let seg_lo_z = prev.position_m[1].min(curr.position_m[1]);
        let seg_hi_z = prev.position_m[1].max(curr.position_m[1]);
        let est_window_len = if is_steep || !cutoff.is_finite() {
            depth_count
        } else {
            // Upper bound on `1 / |tangent_x|`: `<= sqrt(2)` when `|dz_seg| <= |dx|`,
            // otherwise `<= 2.0` since `|tangent_x| > 0.5`.
            let inv_tx_bound = if dz_seg.abs() <= dx.abs() { 1.42 } else { 2.0 };
            let z_pad = cutoff.max(0.0) * inv_tx_bound;
            let win_lo_z = seg_lo_z - z_pad;
            let win_hi_z = seg_hi_z + z_pad;
            if win_hi_z < min_rx_depth || win_lo_z > max_rx_depth {
                // Non-steep beam window misses all receiver depths (`window_start == window_end`),
                // so neither kernel enters the depth loop on this segment.
                continue;
            }
            let clamped_span = win_hi_z.min(max_rx_depth) - win_lo_z.max(min_rx_depth);
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            let local_est = if clamped_span < min_span {
                (1.0 + clamped_span * inv_dz)
                    .max(1.0)
                    .min((FAST_MIN_WINDOW_DEPTHS - 1) as f64) as usize
            } else {
                (2.0 + clamped_span * inv_dz).min(depth_count as f64) as usize
            };
            local_est
        };
        // Per-segment setup + per-range exact-fallback call cost when `step_phasor == None`.
        let fallback_cost = 64_usize.saturating_add(seg_ranges.saturating_mul(4));

        if prev.travel_time_s.im.to_bits() != 0
            || curr.travel_time_s.im.to_bits() != 0
            || cutoff <= 0.0
            || !cutoff.is_finite()
            || est_window_len < FAST_MIN_WINDOW_DEPTHS
        {
            if track_narrow {
                non_qual_cost = non_qual_cost.saturating_add(fallback_cost);
            }
            continue;
        }
        let dt_re = curr.travel_time_s.re - prev.travel_time_s.re;
        // Necessary condition for `compute_step_phasor`: `seg_phase <= 1e5`,
        // `|dtheta| <= 1e3`, and `grid_phase_err <= 1e-11` (with 1% margin, zero `sqrt`/`fdiv`).
        if angular_frequency * dt_re.abs() > 1.01e5
            || (phase_step_coeff * dz_seg * dt_re).abs() > 1.01e3 * len_sq
        {
            if track_narrow {
                non_qual_cost = non_qual_cost.saturating_add(fallback_cost);
            }
            continue;
        }
        if is_steep {
            let depth_gap = (min_rx_depth - seg_hi_z).max(seg_lo_z - max_rx_depth);
            if depth_gap > 0.0 && !segment_meets_hit_width(cutoff, depth_gap, range_sq, depth_sq) {
                if track_narrow {
                    non_qual_cost = non_qual_cost.saturating_add(fallback_cost);
                }
                continue;
            }
        }
        // Necessary condition for `range_fast_field_plan`'s single-sign `q(z)` check
        // bounded by the segment's actual first/last receiver ranges `[seg_r_first, seg_r_last]`:
        // on steep segments the window is `[min_rx_depth, max_rx_depth]` exactly;
        // on non-steep segments `[seg_lo_z - 0.999 * cutoff, seg_hi_z + 0.999 * cutoff]`
        // clamped to receiver depths lies strictly inside `[minimum_depth, maximum_depth]`.
        // Before rejecting a non-steep segment, snap to the actual discrete receiver
        // depths inside that conservative inner interval via the cold helper so
        // out-of-window depths cannot reject valid fast plans.
        let dq = curr.q[0] - prev.q[0];
        let q_base = prev.q[0] * len_sq;
        let dx_dq = dx * dq;
        let sr0 = (seg_r_first - prev.position_m[0]) * dx_dq;
        let sr1 = (seg_r_last - prev.position_m[0]) * dx_dq;
        let sr_min = sr0.min(sr1);
        let sr_max = sr0.max(sr1);
        let (q_z0, q_z1) = if is_steep {
            (min_rx_depth, max_rx_depth)
        } else {
            let inner_pad = 0.999 * cutoff;
            (
                (seg_lo_z - inner_pad).max(min_rx_depth),
                (seg_hi_z + inner_pad).min(max_rx_depth),
            )
        };
        if q_z0 <= q_z1 {
            let p0 = (q_z0 - prev.position_m[1]) * dz_seg * dq;
            let p1 = (q_z1 - prev.position_m[1]) * dz_seg * dq;
            let q_ok = (q_base + p0.min(p1) + sr_max > 0.0)
                || (q_base + p0.max(p1) + sr_min < 0.0)
                || (!is_steep
                    && discrete_q_can_stay_same_sign(
                        depths,
                        q_z0,
                        q_z1,
                        prev.position_m[1],
                        dz_seg,
                        dq,
                        q_base,
                        sr_min,
                        sr_max,
                    ));
            if !q_ok {
                if track_narrow {
                    non_qual_cost = non_qual_cost.saturating_add(fallback_cost);
                }
                continue;
            }
        }
        let width_steps = (2.0 * cutoff) * inv_dz;
        if segment_meets_hit_width(width_steps, 4.0, range_sq, depth_sq) {
            if track_narrow {
                return true;
            }
            if let Some(first_rx) = segment_first_range(
                ranges,
                &mut rx_idx,
                seg_idx,
                source_r,
                forward_launch,
                seg_min_r,
                seg_max_r,
                dx >= 0.0,
            ) {
                let mut end_rx = first_rx + 1;
                if end_rx < ranges.len() && ranges[end_rx] < seg_max_r {
                    advance_range_index(ranges, &mut end_rx, seg_max_r);
                }
                if dx >= 0.0 {
                    rx_idx = end_rx;
                }
                let rx_sr0 = (ranges[first_rx] - prev.position_m[0]) * dx_dq;
                let rx_sr1 = (ranges[end_rx - 1] - prev.position_m[0]) * dx_dq;
                let rx_sr_min = rx_sr0.min(rx_sr1);
                let rx_sr_max = rx_sr0.max(rx_sr1);
                let rx_q_ok = if q_z0 > q_z1 {
                    true
                } else if is_steep {
                    let p0 = (min_rx_depth - prev.position_m[1]) * dz_seg * dq;
                    let p1 = (max_rx_depth - prev.position_m[1]) * dz_seg * dq;
                    (q_base + p0.min(p1) + rx_sr_max > 0.0)
                        || (q_base + p0.max(p1) + rx_sr_min < 0.0)
                } else {
                    discrete_q_can_stay_same_sign(
                        depths,
                        q_z0,
                        q_z1,
                        prev.position_m[1],
                        dz_seg,
                        dq,
                        q_base,
                        rx_sr_min,
                        rx_sr_max,
                    )
                };
                if rx_q_ok {
                    return true;
                }
            }
            continue;
        }
        if !track_narrow {
            continue;
        }
        let tier = if seg_ranges >= 8 {
            SegmentRangeTier::Dense
        } else if seg_ranges >= 3 {
            SegmentRangeTier::Medium
        } else {
            SegmentRangeTier::Sparse
        };
        let min_hit_steps = fast_min_hit_width_steps(est_window_len, tier);
        if segment_meets_hit_width(width_steps, min_hit_steps, range_sq, depth_sq) {
            narrow_qual_gain = narrow_qual_gain
                .saturating_add(seg_ranges.saturating_mul(est_window_len).saturating_sub(32));
        } else {
            non_qual_cost = non_qual_cost.saturating_add(fallback_cost);
        }
    }
    narrow_qual_gain > 0 && narrow_qual_gain >= non_qual_cost
}

/// Selects at ray entry whether a Cartesian field kernel should run the
/// certified-`f32` coherent recurrence specialization (`FAST_FIELD = true`)
/// or the lean P1-identical exact kernel (`FAST_FIELD = false`). Incoherent
/// fields, non-uniform/unsorted/irregular grids, grids with fewer than
/// [`FAST_MIN_WINDOW_DEPTHS`] depths, non-field sinks, lossy rays, and rays
/// that can never span a fast window route straight to the exact kernel so
/// they pay zero fast-path overhead.
#[inline]
fn can_use_fast_cartesian_field<S: InfluenceSink>(
    is_hat: bool,
    case: &Case,
    states: &[RayState],
    angular_spacing_radians: f64,
    sorted: bool,
    uniform_depth_grid: Option<UniformDepthGrid>,
) -> bool {
    if !(S::IS_COHERENT_FIELD
        && sorted
        && case.environment.run.receiver_grid == ReceiverGrid::Rectilinear
        && case.environment.positions.receiver_depths_m.len() >= FAST_MIN_WINDOW_DEPTHS
        && states.len() >= 2
        && states[0].travel_time_s.im.to_bits() == 0
        && states[1].travel_time_s.im.to_bits() == 0
        && !force_exact_p1())
    {
        return false;
    }
    let Some(grid) = uniform_depth_grid else {
        return false;
    };
    ray_can_use_fast_window(is_hat, case, states, angular_spacing_radians, grid)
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

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn dispatch_cartesian<K: CartesianKernel>(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    sorted: bool,
    uniform_depth_grid: Option<UniformDepthGrid>,
    cancel: Option<&AtomicBool>,
    recorder: &mut Recorder<'_, '_>,
) -> Result<(), &'static str> {
    match recorder {
        Recorder::Apply {
            target,
            coherent,
            states: ray_states,
            limits,
            counts,
        } => match target {
            InfluenceTarget::Field(pressure) if *coherent => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                uniform_depth_grid,
                &mut ApplyField::<true> { pressure, cancel },
            ),
            InfluenceTarget::Field(pressure) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                &mut ApplyField::<false> { pressure, cancel },
            ),
            InfluenceTarget::Arrivals(receivers) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                &mut ApplyArrivals {
                    receivers,
                    limits,
                    counts,
                    cancel,
                },
            ),
            InfluenceTarget::Eigenrays(receivers) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                &mut ApplyEigenrays {
                    receivers,
                    states: ray_states,
                    limits,
                    counts,
                    cancel,
                },
            ),
        },
        Recorder::Record {
            effects,
            limit,
            full,
        } => match &mut **effects {
            Effects::Field {
                coherent,
                runs,
                values,
            } if *coherent => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                uniform_depth_grid,
                &mut RecordField::<true>(FieldRunWriter::new(runs, values, *limit, full, cancel)),
            ),
            Effects::Field { runs, values, .. } => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                &mut RecordField::<false>(FieldRunWriter::new(runs, values, *limit, full, cancel)),
            ),
            Effects::Arrivals(candidates) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                &mut RecordArrivals {
                    candidates,
                    max_len: limit.div_ceil(std::mem::size_of::<(usize, ArrivalCandidate)>()),
                    full,
                    cancel,
                },
            ),
            Effects::Eigenrays(hits) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                &mut RecordEigenrays {
                    hits,
                    max_len: limit.div_ceil(std::mem::size_of::<EigenrayHit>()),
                    full,
                    cancel,
                },
            ),
        },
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
pub(super) fn geo_hat_cartesian(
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

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn geo_hat_ray_centered(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    recorder: &mut Recorder<'_, '_>,
) -> Result<(), &'static str> {
    if states.len() < 2 {
        return Ok(());
    }
    let positions = &case.environment.positions;
    let ranges = &positions.receiver_ranges_m;
    let depths = &positions.receiver_depths_m;
    let rectilinear = case.environment.run.receiver_grid == ReceiverGrid::Rectilinear;
    let depth_count = if rectilinear { depths.len() } else { 1 };
    let q0 = states[0].speed_mps / angular_spacing_radians;
    let launch_angle_degrees = launch_angle_radians.to_degrees();
    let ratio = match case.environment.run.source_geometry {
        SourceGeometry::Point => launch_angle_radians.cos().abs().sqrt(),
        SourceGeometry::Line => 1.0,
    };
    let normal_depth: Vec<f64> = states
        .iter()
        .map(|state| -state.tangent[0] * state.speed_mps)
        .collect();
    let normal_range: Vec<f64> = states
        .iter()
        .map(|state| state.tangent[1] * state.speed_mps)
        .collect();

    for (depth_index, &receiver_depth) in depths.iter().take(depth_count).enumerate() {
        let mut caustic_phase = 0.0;
        let mut q_old = states[0].q[0];
        let (mut normal_a, mut range_a, mut receiver_a) = if normal_depth[0].abs() < 1.0e-6 {
            (1.0e10, 1.0e10, 0)
        } else {
            let normal = (receiver_depth - states[0].position_m[1]) / normal_depth[0];
            let range = states[0].position_m[0] + normal * normal_range[0];
            (normal, range, uniform_receiver_index(ranges, range))
        };

        for state_index in 1..states.len() {
            if state_index % 256 == 0 {
                crate::cancellation::check()?;
            }
            let previous = states[state_index - 1];
            let current = states[state_index];
            if normal_depth[state_index].abs() < 1.0e-10 {
                continue;
            }
            let normal_b = (receiver_depth - current.position_m[1]) / normal_depth[state_index];
            let range_b = current.position_m[0] + normal_b * normal_range[state_index];
            let receiver_b = uniform_receiver_index(ranges, range_b);
            if (current.position_m[0] - previous.position_m[0]).abs()
                < 1.0e3 * spacing(current.position_m[0])
                || receiver_a == receiver_b
            {
                normal_a = normal_b;
                range_a = range_b;
                receiver_a = receiver_b;
                continue;
            }

            let segment_q = previous.q[0];
            if crosses_caustic(segment_q, q_old) {
                caustic_phase += PI / 2.0;
            }
            q_old = segment_q;
            let receiver_angle_degrees =
                (current.tangent[1]).atan2(current.tangent[0]).to_degrees();
            let backwards = receiver_b <= receiver_a;
            let mut receiver_index = if backwards {
                receiver_a
            } else {
                receiver_a + 1
            };
            let final_index = if backwards {
                receiver_b + 1
            } else {
                receiver_b
            };
            loop {
                let fraction = (ranges[receiver_index] - range_a) / (range_b - range_a);
                let normal_distance = (normal_a + fraction * (normal_b - normal_a)).abs();
                let interpolated_q = previous.q[0] + fraction * (current.q[0] - previous.q[0]);
                let radius = interpolated_q.abs() / q0;
                if normal_distance < radius {
                    let delay = previous.travel_time_s
                        + fraction * (current.travel_time_s - previous.travel_time_s);
                    let constant = ratio * current.speed_mps.sqrt() * current.amplitude
                        / interpolated_q.abs().sqrt();
                    let hat_weight = (radius - normal_distance) / radius;
                    let amplitude = constant * hat_weight;
                    let mut phase = previous.phase_radians + caustic_phase;
                    if crosses_caustic(interpolated_q, q_old) {
                        phase += PI / 2.0;
                    }
                    let cell_index = receiver_index * depth_count + depth_index;
                    record(
                        recorder,
                        cell_index,
                        state_index,
                        ArrivalCandidate {
                            amplitude,
                            phase_radians: phase,
                            delay,
                            source_angle_degrees: launch_angle_degrees,
                            receiver_angle_degrees,
                            top_bounces: current.top_bounces,
                            bottom_bounces: current.bottom_bounces,
                            incoherent_intensity: constant.powi(2) * hat_weight,
                        },
                        case.environment.frequency_hz,
                    )?;
                }
                if receiver_index == final_index {
                    break;
                }
                if backwards {
                    receiver_index -= 1;
                } else {
                    receiver_index += 1;
                }
            }
            normal_a = normal_b;
            range_a = range_b;
            receiver_a = receiver_b;
        }
    }
    Ok(())
}

#[allow(
    clippy::cast_precision_loss,
    clippy::similar_names,
    clippy::too_many_arguments,
    clippy::too_many_lines
)]
pub(super) fn simple_gaussian(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    recorder: &mut Recorder<'_, '_>,
) -> Result<(), &'static str> {
    if states.len() < 2 {
        return Ok(());
    }
    let ranges = &case.environment.positions.receiver_ranges_m;
    let depths = &case.environment.positions.receiver_depths_m;
    let depth_count = match case.environment.run.receiver_grid {
        ReceiverGrid::Rectilinear => depths.len(),
        ReceiverGrid::Irregular => 1,
    };
    let launch_angle_degrees = launch_angle_radians.to_degrees();
    let angular_frequency = 2.0 * PI * case.environment.frequency_hz;
    let ratio = launch_angle_radians.cos().sqrt();
    let beam_factor = f64::from(0.98_f32); // Reference BETA promotes a default-real literal.
    let decay = -4.0 * beam_factor.ln() / angular_spacing_radians.powi(2);
    let normalization = angular_spacing_radians * (decay / PI).sqrt();
    let step_m = if case.environment.trace.step_m == 0.0 {
        (case.environment.sound_speed.bottom_depth_m - case.environment.sound_speed.top_depth_m)
            / 10.0
    } else {
        case.environment.trace.step_m
    };
    let is_eigenrays = recorder.is_eigenrays();
    let mut phase = 0.0;
    let mut q_old = 1.0;
    let mut range_a = states[0].position_m[0];
    let mut receiver_index = 0_usize;
    for state_index in 1..states.len() {
        if state_index % 256 == 0 {
            crate::cancellation::check()?;
        }
        let previous = states[state_index - 1];
        let current = states[state_index];
        let range_b = current.position_m[0];
        let segment_q = previous.q[0];
        if crosses_simple_caustic(segment_q, q_old) {
            phase += PI / 2.0;
        }
        q_old = segment_q;
        let range_delta = range_b - range_a;
        let mut segment_hypot = None;
        while range_delta.abs() > 1.0e3 * spacing(range_a) && range_b > ranges[receiver_index] {
            let fraction = (ranges[receiver_index] - range_a) / range_delta;
            let position = [
                previous.position_m[0]
                    + fraction * (current.position_m[0] - previous.position_m[0]),
                previous.position_m[1]
                    + fraction * (current.position_m[1] - previous.position_m[1]),
            ];
            let tangent = [
                previous.tangent[0] + fraction * (current.tangent[0] - previous.tangent[0]),
                previous.tangent[1] + fraction * (current.tangent[1] - previous.tangent[1]),
            ];
            let q = previous.q[0] + fraction * (current.q[0] - previous.q[0]);
            let interpolated_delay = previous.travel_time_s
                + fraction * (current.travel_time_s - previous.travel_time_s);
            let integrated_distance = state_index as f64 * step_m + fraction * step_m;
            if crosses_simple_caustic(q, q_old) {
                phase += PI / 2.0;
            }

            let segment_hypot = if !is_eigenrays && depth_count > 0 {
                *segment_hypot.get_or_insert_with(|| {
                    range_delta.hypot(current.position_m[1] - previous.position_m[1])
                })
            } else {
                0.0
            };

            for (depth_index, &receiver_depth) in depths.iter().take(depth_count).enumerate() {
                let cell_index = receiver_index * depth_count + depth_index;
                if is_eigenrays {
                    record(
                        recorder,
                        cell_index,
                        state_index,
                        ArrivalCandidate {
                            amplitude: 0.0,
                            phase_radians: 0.0,
                            delay: Complex64::new(0.0, 0.0),
                            source_angle_degrees: launch_angle_degrees,
                            receiver_angle_degrees: 0.0,
                            top_bounces: current.top_bounces,
                            bottom_bounces: current.bottom_bounces,
                            incoherent_intensity: 0.0,
                        },
                        case.environment.frequency_hz,
                    )?;
                    continue;
                }
                let depth_delta = receiver_depth - position[1];
                let closest_approach = (depth_delta * range_delta).abs() / segment_hypot;
                let along_distance = (depth_delta.powi(2) - closest_approach.powi(2)).sqrt();
                let source_distance = integrated_distance + along_distance;
                let angle = (closest_approach / source_distance).atan();
                let contribution_delay = interpolated_delay + tangent[1] * depth_delta;
                let exponent = Complex64::new(-decay * angle.powi(2), 0.0)
                    + Complex64::new(0.0, -1.0)
                        * (angular_frequency * contribution_delay - current.phase_radians - phase);
                let contribution = ratio * normalization * current.amplitude * exponent.exp()
                    / source_distance.sqrt();
                record_raw_field(recorder, cell_index, contribution)?;
            }
            q_old = q;
            receiver_index += 1;
            if receiver_index >= ranges.len() {
                return Ok(());
            }
        }
        range_a = range_b;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn geo_gaussian_cartesian(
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

// Measured hot path: inline the per-receiver call to optimize candidate fields with the loop.
#[inline(always)]
#[allow(clippy::cast_possible_truncation, clippy::inline_always)]
fn record(
    recorder: &mut Recorder<'_, '_>,
    cell_index: usize,
    state_index: usize,
    candidate: ArrivalCandidate,
    frequency_hz: f64,
) -> Result<(), &'static str> {
    if cell_index.is_multiple_of(256) {
        crate::cancellation::check()?;
    }
    let hit = EigenrayHit {
        cell_index,
        state_index,
        source_angle_degrees: candidate.source_angle_degrees,
    };
    match recorder {
        Recorder::Apply {
            target,
            coherent,
            states,
            limits,
            counts,
        } => match target {
            InfluenceTarget::Eigenrays(receivers) => {
                add_eigenray(receivers, hit, states, limits, counts)
            }
            InfluenceTarget::Arrivals(receivers) => add_arrival(
                &mut receivers[cell_index],
                candidate,
                frequency_hz,
                limits,
                counts,
            ),
            InfluenceTarget::Field(pressure) => {
                pressure[cell_index] += field_contribution(*coherent, &candidate, frequency_hz);
                Ok(())
            }
        },
        Recorder::Record {
            effects,
            limit,
            full,
        } => {
            match &mut **effects {
                Effects::Eigenrays(hits) => hits.push(hit),
                Effects::Arrivals(candidates) => candidates.push((cell_index, candidate)),
                Effects::Field {
                    coherent,
                    runs,
                    values,
                } => push_field_value(
                    runs,
                    values,
                    cell_index,
                    field_contribution(*coherent, &candidate, frequency_hz),
                ),
            }
            Recorder::recorded(effects, *limit, full)
        }
    }
}

#[inline(always)]
#[allow(clippy::cast_possible_truncation, clippy::inline_always)]
fn coherent_field_contribution(
    amplitude: f64,
    phase_radians: f64,
    delay: Complex64,
    angular_frequency: f64,
) -> Complex32 {
    let contribution = if delay.im.to_bits() == 0
        && delay.re.is_finite()
        && angular_frequency.is_finite()
        && angular_frequency > 0.0
        && phase_radians.is_finite()
    {
        let arg_re = angular_frequency * delay.re - phase_radians;
        if arg_re.is_finite() {
            let im = 0.0 - arg_re;
            let (sin, cos) = im.sin_cos();
            Complex64::new(amplitude * cos, amplitude * sin)
        } else {
            let exponent = Complex64::new(0.0, -1.0) * (angular_frequency * delay - phase_radians);
            amplitude * exp(exponent)
        }
    } else {
        let exponent = Complex64::new(0.0, -1.0) * (angular_frequency * delay - phase_radians);
        amplitude * exp(exponent)
    };
    Complex32::new(contribution.re as f32, contribution.im as f32)
}

#[inline(always)]
#[allow(clippy::cast_possible_truncation, clippy::inline_always)]
fn incoherent_field_contribution(
    incoherent_intensity: f64,
    delay_im: f64,
    angular_frequency: f64,
) -> Complex32 {
    let value = if delay_im == 0.0 && angular_frequency.is_finite() {
        incoherent_intensity
    } else {
        let attenuation = (angular_frequency * delay_im).exp();
        incoherent_intensity * attenuation.powi(2)
    };
    Complex32::new(value as f32, 0.0)
}

#[allow(clippy::cast_possible_truncation)]
fn field_contribution(
    coherent: bool,
    candidate: &ArrivalCandidate,
    frequency_hz: f64,
) -> Complex32 {
    let angular_frequency = 2.0 * PI * frequency_hz;
    if coherent {
        coherent_field_contribution(
            candidate.amplitude,
            candidate.phase_radians,
            candidate.delay,
            angular_frequency,
        )
    } else {
        incoherent_field_contribution(
            candidate.incoherent_intensity,
            candidate.delay.im,
            angular_frequency,
        )
    }
}

/// `exponent.exp()` bit for bit. A zero real part, which a delay without
/// attenuation gives, skips `exp(±0) = 1` and the products with it; num-complex
/// treats an argument specially only when its real part is infinite or NaN.
#[allow(clippy::float_cmp)]
fn exp(exponent: Complex64) -> Complex64 {
    if exponent.re == 0.0 {
        Complex64::new(exponent.im.cos(), exponent.im.sin())
    } else {
        exponent.exp()
    }
}

fn add_eigenray(
    receivers: &mut [ReceiverEigenrays],
    hit: EigenrayHit,
    states: &[RayState],
    limits: &InfluenceLimits,
    counts: &mut InfluenceCounts,
) -> Result<(), &'static str> {
    let point_count = hit.state_index + 1;
    if counts.eigenrays >= limits.max_eigenrays
        || counts.eigenray_points.saturating_add(point_count) > limits.max_eigenray_points
    {
        return Err("eigenray resource limit exceeded");
    }
    receivers[hit.cell_index]
        .eigenrays
        .push(trajectory_from_states(
            hit.source_angle_degrees,
            &states[..=hit.state_index],
            RayTermination::ReceiverHit,
        ));
    counts.eigenrays += 1;
    counts.eigenray_points += point_count;
    Ok(())
}

/// Apply one ray's recorded effects in recording order, exactly as
/// [`Recorder::Apply`] would have. Drains `effects`, keeping its capacity.
pub(super) fn apply(
    effects: &mut Effects,
    target: &mut InfluenceTarget<'_>,
    states: &[RayState],
    frequency_hz: f64,
    limits: &InfluenceLimits,
    counts: &mut InfluenceCounts,
) -> Result<(), &'static str> {
    match (effects, target) {
        (Effects::Eigenrays(hits), InfluenceTarget::Eigenrays(receivers)) => {
            for hit in hits.drain(..) {
                add_eigenray(receivers, hit, states, limits, counts)?;
            }
        }
        (Effects::Arrivals(candidates), InfluenceTarget::Arrivals(receivers)) => {
            for (cell_index, candidate) in candidates.drain(..) {
                add_arrival(
                    &mut receivers[cell_index],
                    candidate,
                    frequency_hz,
                    limits,
                    counts,
                )?;
            }
        }
        (Effects::Field { runs, values, .. }, InfluenceTarget::Field(pressure)) => {
            let mut offset = 0_usize;
            for run in runs.drain(..) {
                let start = run.start_cell as usize;
                let len = run.len as usize;
                let dst = &mut pressure[start..start + len];
                let src = &values[offset..offset + len];
                for (cell, &value) in dst.iter_mut().zip(src) {
                    *cell += value;
                }
                offset += len;
            }
            values.clear();
        }
        _ => unreachable!("effects are recorded for the run's target"),
    }
    Ok(())
}

#[allow(clippy::cast_possible_truncation)]
pub(super) fn scale_pressure(
    case: &Case,
    angular_spacing_radians: f64,
    source_speed_mps: f64,
    pressure: &mut [Complex32],
) {
    let cerveny_scale = matches!(
        case.environment.run.beam_family,
        Some(BeamFamily::CervenyCartesian | BeamFamily::CervenyRayCentered)
    );
    let constant = if cerveny_scale {
        -angular_spacing_radians * case.environment.frequency_hz.sqrt() / source_speed_mps
    } else {
        -1.0
    };
    if case.environment.run.kind != RunKind::Coherent {
        for sample in pressure.iter_mut() {
            *sample = Complex32::new(sample.re.sqrt(), 0.0);
        }
    }
    let depth_count = match case.environment.run.receiver_grid {
        ReceiverGrid::Rectilinear => case.environment.positions.receiver_depths_m.len(),
        ReceiverGrid::Irregular => 1,
    };
    for (range_index, &range_m) in case
        .environment
        .positions
        .receiver_ranges_m
        .iter()
        .enumerate()
    {
        let factor = match case.environment.run.source_geometry {
            // ScalePressure declares its local pi and square root in single precision.
            SourceGeometry::Line => f64::from(-4.0 * std::f32::consts::PI.sqrt()) * constant,
            SourceGeometry::Point if range_m == 0.0 => 0.0,
            SourceGeometry::Point => constant / range_m.abs().sqrt(),
        } as f32;
        for depth_index in 0..depth_count {
            pressure[range_index * depth_count + depth_index] *= factor;
        }
    }
}

#[allow(clippy::cast_possible_truncation)]
pub(super) fn scale_arrivals(case: &Case, receivers: &mut [ReceiverArrivals]) {
    for receiver in receivers {
        let factor = match case.environment.run.source_geometry {
            SourceGeometry::Line => 4.0 * PI.sqrt(),
            SourceGeometry::Point if receiver.range_m == 0.0 => 1.0e5,
            SourceGeometry::Point => 1.0 / receiver.range_m.sqrt(),
        } as f32;
        for arrival in &mut receiver.arrivals {
            arrival.amplitude *= factor;
        }
    }
}

pub(super) struct ArrivalCandidate {
    amplitude: f64,
    phase_radians: f64,
    delay: Complex64,
    source_angle_degrees: f64,
    receiver_angle_degrees: f64,
    top_bounces: u32,
    bottom_bounces: u32,
    incoherent_intensity: f64,
}

fn add_arrival(
    receiver: &mut ReceiverArrivals,
    candidate: ArrivalCandidate,
    frequency_hz: f64,
    limits: &InfluenceLimits,
    counts: &mut InfluenceCounts,
) -> Result<(), &'static str> {
    let angular_frequency = 2.0 * PI * frequency_hz;
    let combine = receiver.arrivals.last().is_some_and(|last| {
        angular_frequency
            * (candidate.delay
                - Complex64::new(
                    f64::from(last.travel_time_s),
                    f64::from(last.attenuation_time_s),
                ))
            .norm()
            < PHASE_TOLERANCE
            && (f64::from(last.phase_radians) - candidate.phase_radians).abs() < PHASE_TOLERANCE
    });
    if combine {
        combine_arrival(
            receiver.arrivals.last_mut().expect("arrival was present"),
            &candidate,
        );
        return Ok(());
    }

    let arrival = candidate.into_arrival();
    if receiver.arrivals.len() >= limits.max_arrivals_per_receiver {
        let (weakest_index, weakest) = receiver
            .arrivals
            .iter()
            .enumerate()
            .min_by(|left, right| left.1.amplitude.total_cmp(&right.1.amplitude))
            .expect("arrival limit is positive");
        if arrival.amplitude > weakest.amplitude {
            receiver.arrivals[weakest_index] = arrival;
        }
        return Ok(());
    }
    if counts.arrivals >= limits.max_total_arrivals {
        return Err("total arrival resource limit exceeded");
    }
    receiver.arrivals.push(arrival);
    counts.arrivals += 1;
    Ok(())
}

#[allow(clippy::cast_possible_truncation)]
fn combine_arrival(arrival: &mut Arrival, candidate: &ArrivalCandidate) {
    let added_amplitude = candidate.amplitude as f32;
    let total_amplitude = arrival.amplitude + added_amplitude;
    let old_weight = arrival.amplitude / total_amplitude;
    let new_weight = added_amplitude / total_amplitude;
    let old_delay = Complex32::new(arrival.travel_time_s, arrival.attenuation_time_s);
    let new_delay = Complex32::new(candidate.delay.re as f32, candidate.delay.im as f32);
    let delay = old_weight * old_delay + new_weight * new_delay;
    arrival.amplitude = total_amplitude;
    arrival.travel_time_s = delay.re;
    arrival.attenuation_time_s = delay.im;
    arrival.source_angle_degrees = old_weight * arrival.source_angle_degrees
        + new_weight * candidate.source_angle_degrees as f32;
    arrival.receiver_angle_degrees = old_weight * arrival.receiver_angle_degrees
        + new_weight * candidate.receiver_angle_degrees as f32;
}

impl ArrivalCandidate {
    #[allow(clippy::cast_possible_truncation)]
    fn into_arrival(self) -> Arrival {
        Arrival {
            amplitude: self.amplitude as f32,
            phase_radians: self.phase_radians as f32,
            travel_time_s: self.delay.re as f32,
            attenuation_time_s: self.delay.im as f32,
            source_angle_degrees: self.source_angle_degrees as f32,
            receiver_angle_degrees: self.receiver_angle_degrees as f32,
            top_bounces: self.top_bounces,
            bottom_bounces: self.bottom_bounces,
        }
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
fn uniform_receiver_index(ranges: &[f64], range: f64) -> usize {
    if ranges.len() == 1 {
        return 0;
    }
    let spacing = ranges[ranges.len() - 1] - ranges[ranges.len() - 2];
    let index = ((range - ranges[0]) / spacing).trunc();
    if !index.is_finite() || index <= 0.0 {
        0
    } else if index >= (ranges.len() - 1) as f64 {
        ranges.len() - 1
    } else {
        index as usize
    }
}

#[allow(clippy::cast_possible_truncation)]
fn record_raw_field(
    recorder: &mut Recorder<'_, '_>,
    cell_index: usize,
    contribution: Complex64,
) -> Result<(), &'static str> {
    if cell_index.is_multiple_of(256) {
        crate::cancellation::check()?;
    }
    let value = Complex32::new(contribution.re as f32, contribution.im as f32);
    match recorder {
        Recorder::Apply {
            target: InfluenceTarget::Field(pressure),
            ..
        } => {
            pressure[cell_index] += value;
            Ok(())
        }
        Recorder::Record {
            effects,
            limit,
            full,
        } => {
            let Effects::Field { runs, values, .. } = &mut **effects else {
                return Err("simple-Gaussian arrivals are not supported");
            };
            push_field_value(runs, values, cell_index, value);
            Recorder::recorded(effects, *limit, full)
        }
        Recorder::Apply { .. } => Err("simple-Gaussian arrivals are not supported"),
    }
}

/// The indices of the receiver depths in `minimum..=maximum`, as the callers'
/// own test rejects the others; every index unless the depths are sorted.
#[allow(clippy::neg_cmp_op_on_partial_ord)] // a NaN bound rejects nothing, as in the test
fn depth_window(
    depths: &[f64],
    sorted: bool,
    count: usize,
    minimum: f64,
    maximum: f64,
) -> std::ops::Range<usize> {
    if !sorted {
        return 0..count;
    }
    let lo = depths.partition_point(|&depth| depth < minimum);
    let hi = depths.partition_point(|&depth| !(depth > maximum));
    lo.min(hi)..hi
}

fn crosses_caustic(q: f64, old_q: f64) -> bool {
    (q <= 0.0 && old_q > 0.0) || (q >= 0.0 && old_q < 0.0)
}

fn crosses_simple_caustic(q: f64, old_q: f64) -> bool {
    (q < 0.0 && old_q >= 0.0) || (q > 0.0 && old_q <= 0.0)
}

fn segment_angle_degrees(tangent: [f64; 2]) -> f64 {
    tangent[1].atan2(tangent[0]).to_degrees()
}

fn dot(left: [f64; 2], right: [f64; 2]) -> f64 {
    left[0] * right[0] + left[1] * right[1]
}

fn spacing(value: f64) -> f64 {
    let magnitude = value.abs();
    if !magnitude.is_finite() {
        return f64::NAN;
    }
    if magnitude == 0.0 {
        return f64::MIN_POSITIVE * f64::EPSILON;
    }
    let bits = magnitude.to_bits();
    f64::from_bits(bits + 1) - magnitude
}

#[cfg(test)]
mod tests {
    use super::{
        Effects, FieldRun, FieldRunWriter, InfluenceCounts, InfluenceLimits, InfluenceSink,
        InfluenceTarget, RayState, RecordField, Recorder, SoundSpeedModel, apply,
        cerveny_ray_centered, coherent_field_contribution, crosses_caustic, depth_window, exp,
        incoherent_field_contribution, spacing,
    };
    use crate::model::{BeamComponent, BeamFamily, BeamWidth, CervenyOptions, CurvatureCondition};
    use num_complex::{Complex32, Complex64};
    use std::sync::atomic::AtomicBool;

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn field_contribution_fast_paths_match_reference_bit_for_bit() {
        let frequencies = [
            -50.0,
            -0.0,
            0.0,
            50.0,
            200.0,
            1500.0,
            f64::INFINITY,
            f64::NAN,
        ];
        let phases = [0.0, -0.0, std::f64::consts::FRAC_PI_2, -1.5, 2.75, f64::NAN];
        let delay_res = [0.0, -0.0, 1.0e-6, 12.345, -5.0, f64::INFINITY, f64::NAN];
        let delay_ims = [0.0, -0.0, -1.0e-5, 0.01, f64::NAN];
        let amplitudes = [0.0, -0.0, 1.0e-4, 1.5, -2.0];
        for &freq in &frequencies {
            let omega = 2.0 * std::f64::consts::PI * freq;
            for &phase in &phases {
                for &re in &delay_res {
                    for &im in &delay_ims {
                        let delay = Complex64::new(re, im);
                        for &amp in &amplitudes {
                            let fast = coherent_field_contribution(amp, phase, delay, omega);
                            let ref_c =
                                amp * exp(Complex64::new(0.0, -1.0) * (omega * delay - phase));
                            let reference = Complex32::new(ref_c.re as f32, ref_c.im as f32);
                            assert_eq!(
                                (fast.re.to_bits(), fast.im.to_bits()),
                                (reference.re.to_bits(), reference.im.to_bits()),
                                "coherent freq={freq} phase={phase} delay={delay:?} amp={amp}"
                            );

                            let fast_inc = incoherent_field_contribution(amp, im, omega);
                            let ref_inc =
                                Complex32::new((amp * (omega * im).exp().powi(2)) as f32, 0.0);
                            assert_eq!(
                                (fast_inc.re.to_bits(), fast_inc.im.to_bits()),
                                (ref_inc.re.to_bits(), ref_inc.im.to_bits()),
                                "incoherent freq={freq} im={im} amp={amp}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn spacing_matches_binary64_bins() {
        assert_eq!(spacing(1.0), f64::EPSILON);
        assert_eq!(spacing(-2.0), 2.0 * f64::EPSILON);
        assert_eq!(spacing(0.0), f64::from_bits(1));
    }

    #[test]
    fn caustic_crossing_uses_reference_inclusive_zero_test() {
        assert!(crosses_caustic(0.0, 1.0));
        assert!(crosses_caustic(0.0, -1.0));
        assert!(!crosses_caustic(1.0, 1.0));
    }

    #[test]
    fn exp_matches_num_complex_bit_for_bit() {
        // Random bit patterns reach every exponent, infinities and NaNs; the
        // uniform values are phases like those of real delays.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        let mut imaginary = vec![
            0.0,
            -0.0,
            f64::from_bits(1),
            f64::MIN_POSITIVE,
            std::f64::consts::PI,
            1.0e15,
            f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
        ];
        for _ in 0..50_000 {
            imaginary.push(f64::from_bits(next()));
            #[allow(clippy::cast_precision_loss)]
            imaginary.push((next() >> 11) as f64 / (1_u64 << 53) as f64 * 2.0e6 - 1.0e6);
        }
        for im in imaginary {
            for re in [0.0, -0.0, 1.0e-300, -2.5, f64::INFINITY, f64::NAN] {
                let z = Complex64::new(re, im);
                let (trimmed, reference) = (exp(z), z.exp());
                assert_eq!(
                    (trimmed.re.to_bits(), trimmed.im.to_bits()),
                    (reference.re.to_bits(), reference.im.to_bits()),
                    "{z:?}"
                );
            }
        }
    }

    #[test]
    fn depth_window_is_exactly_the_depths_the_test_accepts() {
        let depths = [-0.0, 0.0, 10.0, 10.0, 25.5, 100.0, 4000.0];
        let bounds = [
            f64::NEG_INFINITY,
            -1.0,
            -0.0,
            0.0,
            5.0,
            10.0,
            25.5,
            99.0,
            100.0,
            5000.0,
            f64::INFINITY,
            f64::NAN,
        ];
        for minimum in bounds {
            for maximum in bounds {
                let accepted: Vec<_> = (0..depths.len())
                    .filter(|&i| !(depths[i] < minimum || depths[i] > maximum))
                    .collect();
                let range = depth_window(&depths, true, depths.len(), minimum, maximum);
                assert!(
                    range.start <= range.end && range.end <= depths.len(),
                    "non-sliceable range {range:?} for {minimum}..={maximum}"
                );
                let sliced = &depths[range.clone()];
                assert_eq!(sliced.len(), accepted.len(), "{minimum}..={maximum}");
                let window: Vec<_> = range.collect();
                assert_eq!(window, accepted, "{minimum}..={maximum}");
            }
        }
        assert_eq!(depth_window(&[5.0, 1.0], false, 2, 2.0, 3.0), 0..2);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn field_run_writer_handles_revisited_cells_exact_limit_and_cancellation() {
        let limits = InfluenceLimits {
            max_arrivals_per_receiver: 1,
            max_total_arrivals: 1,
            max_eigenrays: 1,
            max_eigenray_points: 1,
        };
        let mut counts = InfluenceCounts {
            arrivals: 0,
            eigenrays: 0,
            eigenray_points: 0,
        };

        // 1. Revisiting cells in non-monotonic order matches direct accumulation bit for bit.
        let hits = [
            (0_usize, Complex32::new(1.0, 0.5)),
            (1, Complex32::new(2.0, -1.0)),
            (2, Complex32::new(3.0, 0.25)),
            (1, Complex32::new(1.0e-7, 1.0e-7)),
            (1, Complex32::new(-0.5, 4.0)),
            (5, Complex32::new(7.0, 0.0)),
            (6, Complex32::new(0.125, -0.25)),
        ];
        let mut direct = vec![Complex32::new(0.0, 0.0); 8];
        let mut effects = Effects::Field {
            coherent: true,
            runs: Vec::new(),
            values: Vec::new(),
        };
        let mut full = false;
        if let Effects::Field { runs, values, .. } = &mut effects {
            let mut writer = FieldRunWriter::new(runs, values, 1024, &mut full, None);
            for &(cell, value) in &hits {
                direct[cell] += value;
                writer.push(cell, value).unwrap();
            }
        }
        assert!(!full);
        let mut replayed = vec![Complex32::new(0.0, 0.0); 8];
        apply(
            &mut effects,
            &mut InfluenceTarget::Field(&mut replayed),
            &[],
            100.0,
            &limits,
            &mut counts,
        )
        .unwrap();
        for (a, b) in replayed.iter().zip(&direct) {
            assert_eq!(
                (a.re.to_bits(), a.im.to_bits()),
                (b.re.to_bits(), b.im.to_bits())
            );
        }

        // 2. Reaching the exact byte limit marks `full` and flushes the open run on drop.
        let mut runs = Vec::new();
        let mut values = Vec::new();
        let mut full = false;
        let exact_limit = 2 * std::mem::size_of::<Complex32>() + std::mem::size_of::<FieldRun>();
        {
            let mut writer =
                FieldRunWriter::new(&mut runs, &mut values, exact_limit, &mut full, None);
            writer.push(3, Complex32::new(1.0, 0.0)).unwrap();
            assert!(!*writer.full);
            let err = writer.push(4, Complex32::new(2.0, 0.0)).unwrap_err();
            assert_eq!(err, "influence record limit reached");
        }
        assert!(full);
        assert_eq!(values.len(), 2);
        assert_eq!(runs.len(), 1);
        assert_eq!((runs[0].start_cell, runs[0].len), (3, 2));

        // 3. Cancellation on cell 256 leaves the preceding open run flushed cleanly on drop.
        let mut runs = Vec::new();
        let mut values = Vec::new();
        let mut full = false;
        let cancel = AtomicBool::new(false);
        {
            let mut sink = RecordField::<true>(FieldRunWriter::new(
                &mut runs,
                &mut values,
                1 << 20,
                &mut full,
                Some(&cancel),
            ));
            for cell in 1..256 {
                sink.record_hit(
                    cell,
                    0,
                    1.0,
                    0.0,
                    Complex64::new(0.1, 0.0),
                    0.0,
                    0.0,
                    0,
                    0,
                    0.0,
                    50.0,
                    2.0 * std::f64::consts::PI * 50.0,
                )
                .unwrap();
            }
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            let err = sink
                .record_hit(
                    256,
                    0,
                    1.0,
                    0.0,
                    Complex64::new(0.1, 0.0),
                    0.0,
                    0.0,
                    0,
                    0,
                    0.0,
                    50.0,
                    2.0 * std::f64::consts::PI * 50.0,
                )
                .unwrap_err();
            assert_eq!(err, "simulation cancelled");
        }
        assert!(!full);
        assert_eq!(values.len(), 255);
        assert_eq!(runs.len(), 1);
        assert_eq!((runs[0].start_cell, runs[0].len), (1, 255));
    }

    #[test]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::needless_range_loop,
        clippy::too_many_lines
    )]
    fn cerveny_ray_centered_normal_range_flip_matches_reference_with_skipped_states() {
        use super::{branch_cut, hermite, pick_epsilon, uniform_receiver_index};
        use crate::model::{ReceiverGrid, RunKind, SourceGeometry};
        use std::f64::consts::PI;

        const CASE_JSON: &[u8] =
            include_bytes!("../../../../examples/cases/bellhop/field-g/field-g.json");

        // Pre-optimization reference using explicit in-place negation of `normal_range`.
        let reference_field = |case: &crate::Case,
                               sound_speed: &SoundSpeedModel,
                               states: &[RayState],
                               launch_angle_radians: f64,
                               angular_spacing_radians: f64,
                               flip_enabled: bool|
         -> Vec<Complex32> {
            let options = case.environment.trace.cerveny.as_ref().unwrap();
            let angular_frequency = 2.0 * PI * case.environment.frequency_hz;
            let epsilon = pick_epsilon(
                case,
                sound_speed,
                states[0],
                launch_angle_radians,
                angular_spacing_radians,
            )
            .unwrap();
            let q_beam: Vec<Complex64> = states
                .iter()
                .map(|s| Complex64::new(s.q[0], 0.0) + epsilon * s.q[1])
                .collect();
            let gamma: Vec<Complex64> = states
                .iter()
                .zip(&q_beam)
                .map(|(s, &q)| (Complex64::new(s.p[0], 0.0) + epsilon * s.p[1]) / q)
                .collect();
            let mut branch = vec![1; states.len()];
            for i in 1..states.len() {
                branch[i] = branch[i - 1];
                branch_cut(q_beam[i - 1], q_beam[i], options.width, &mut branch[i]);
            }
            let normal_depth: Vec<f64> =
                states.iter().map(|s| -s.tangent[0] * s.speed_mps).collect();
            let mut normal_range: Vec<f64> =
                states.iter().map(|s| s.tangent[1] * s.speed_mps).collect();
            let ranges = &case.environment.positions.receiver_ranges_m;
            let depths = &case.environment.positions.receiver_depths_m;
            let depth_count = match case.environment.run.receiver_grid {
                ReceiverGrid::Rectilinear => depths.len(),
                ReceiverGrid::Irregular => 1,
            };
            let ratio = match case.environment.run.source_geometry {
                SourceGeometry::Point => launch_angle_radians.cos().abs().sqrt(),
                SourceGeometry::Line => 1.0,
            };
            let radius_max = 50.0 * states[0].speed_mps / case.environment.frequency_hz;
            let beam_window_squared = f64::from(options.beam_window).powi(2);
            let image_count = options.image_count.max(0) as usize;
            let top_depth = case.environment.sound_speed.top_depth_m;
            let bottom_depth = case.environment.sound_speed.bottom_depth_m;
            let mut field = vec![Complex32::new(0.0, 0.0); ranges.len() * depth_count];
            let mut stale_normal = 0.0;

            for (depth_index, &receiver_depth) in depths.iter().take(depth_count).enumerate() {
                for image in 0..image_count {
                    let mut prior: Option<(f64, f64, usize)> = None;
                    for state_index in 1..states.len() {
                        if normal_depth[state_index].abs() < f64::EPSILON {
                            continue;
                        }
                        if flip_enabled && (image == 1 || image == 2) {
                            for value in &mut normal_range {
                                *value = -*value;
                            }
                        }
                        let normal_b = match image {
                            0 => {
                                (receiver_depth - states[state_index].position_m[1])
                                    / normal_depth[state_index]
                            }
                            1 => {
                                (receiver_depth
                                    - (2.0 * top_depth - states[state_index].position_m[1]))
                                    / normal_depth[state_index]
                            }
                            2 => {
                                (receiver_depth
                                    - (2.0 * bottom_depth - states[state_index].position_m[1]))
                                    / normal_depth[state_index]
                            }
                            _ => stale_normal,
                        };
                        stale_normal = normal_b;
                        let range_b = states[state_index].position_m[0]
                            + normal_b * normal_range[state_index];
                        let receiver_b = uniform_receiver_index(ranges, range_b);
                        let Some((normal_a, range_a, receiver_a)) = prior else {
                            prior = Some((normal_b, range_b, receiver_b));
                            continue;
                        };
                        if receiver_a >= receiver_b
                            || (states[state_index].position_m[0]
                                - states[state_index - 1].position_m[0])
                                .abs()
                                < 1.0e3 * spacing(states[state_index].position_m[0])
                        {
                            prior = Some((normal_b, range_b, receiver_b));
                            continue;
                        }
                        for receiver_index in receiver_a + 1..=receiver_b {
                            let fraction = (ranges[receiver_index] - range_a) / (range_b - range_a);
                            let q = q_beam[state_index - 1]
                                + fraction * (q_beam[state_index] - q_beam[state_index - 1]);
                            let interpolated_gamma = gamma[state_index - 1]
                                + fraction * (gamma[state_index] - gamma[state_index - 1]);
                            let normal = normal_a + fraction * (normal_b - normal_a);
                            if interpolated_gamma.im > 0.0
                                || -0.5 * angular_frequency * interpolated_gamma.im * normal.powi(2)
                                    >= beam_window_squared
                            {
                                continue;
                            }
                            let delay = states[state_index - 1].travel_time_s
                                + fraction
                                    * (states[state_index].travel_time_s
                                        - states[state_index - 1].travel_time_s);
                            let speed = states[state_index - 1].speed_mps;
                            let mut contribution = ratio
                                * states[state_index].amplitude
                                * (Complex64::new(speed * epsilon.norm(), 0.0) / q).sqrt()
                                * (Complex64::new(0.0, -1.0)
                                    * (angular_frequency
                                        * (delay + 0.5 * interpolated_gamma * normal.powi(2))
                                        - states[state_index].phase_radians))
                                    .exp();
                            let mut branch_index = branch[state_index - 1];
                            branch_cut(
                                q_beam[state_index - 1],
                                q,
                                options.width,
                                &mut branch_index,
                            );
                            if branch_index < 0 {
                                contribution = -contribution;
                            }
                            if image == 1 {
                                contribution = -contribution;
                            }
                            if case.environment.run.kind != RunKind::Coherent {
                                contribution = Complex64::new(contribution.norm_sqr(), 0.0);
                            }
                            contribution *= hermite(normal, radius_max, 2.0 * radius_max);
                            let cell_index = receiver_index * depth_count + depth_index;
                            field[cell_index] +=
                                Complex32::new(contribution.re as f32, contribution.im as f32);
                        }
                        prior = Some((normal_b, range_b, receiver_b));
                    }
                }
            }
            field
        };

        let c = 1500.0_f64;
        // Include a vertical/degenerate state (`tangent[0] == 0.0`) so `normal_depth`
        // triggers the skip path in the middle of the ray, and steep non-zero `tangent[1]`
        // so flipping `normal_range` changes image contributions visibly.
        let states = vec![
            RayState {
                position_m: [0.0, 4.0],
                tangent: [0.8 / c, 0.6 / c],
                p: [1.0, 0.0],
                q: [0.0, 1.0],
                speed_mps: c,
                travel_time_s: Complex64::new(0.0, 0.0),
                amplitude: 1.0,
                phase_radians: 0.0,
                top_bounces: 0,
                bottom_bounces: 0,
            },
            RayState {
                position_m: [100.0, 6.0],
                tangent: [0.8 / c, 0.6 / c],
                p: [1.0, 0.0],
                q: [100.0, 1.0],
                speed_mps: c,
                travel_time_s: Complex64::new(100.0 / c, 0.0),
                amplitude: 1.0,
                phase_radians: 0.0,
                top_bounces: 0,
                bottom_bounces: 0,
            },
            RayState {
                position_m: [180.0, 8.0],
                tangent: [0.0, 1.0 / c],
                p: [1.0, 0.0],
                q: [180.0, 1.0],
                speed_mps: c,
                travel_time_s: Complex64::new(180.0 / c, 0.0),
                amplitude: 1.0,
                phase_radians: 0.0,
                top_bounces: 0,
                bottom_bounces: 0,
            },
            RayState {
                position_m: [280.0, 10.0],
                tangent: [0.8 / c, 0.6 / c],
                p: [1.0, 0.0],
                q: [280.0, 1.0],
                speed_mps: c,
                travel_time_s: Complex64::new(280.0 / c, 0.0),
                amplitude: 1.0,
                phase_radians: 0.0,
                top_bounces: 0,
                bottom_bounces: 0,
            },
            RayState {
                position_m: [420.0, 14.0],
                tangent: [0.8 / c, 0.6 / c],
                p: [1.0, 0.0],
                q: [420.0, 1.0],
                speed_mps: c,
                travel_time_s: Complex64::new(420.0 / c, 0.0),
                amplitude: 1.0,
                phase_radians: 0.0,
                top_bounces: 0,
                bottom_bounces: 0,
            },
        ];

        let mut fields = Vec::new();
        for image_count in [1, 2, 3] {
            let loaded = crate::json::load_case_document(CASE_JSON).unwrap();
            let mut definition = loaded.value.into_definition();
            definition.environment.frequency_hz = 50.0;
            let template = definition.environment.sound_speed.points[0].clone();
            definition.environment.sound_speed.top_depth_m = 0.0;
            definition.environment.sound_speed.bottom_depth_m = 20.0;
            definition.environment.sound_speed.points = [(0.0, 1500.0), (20.0, 1500.0)]
                .into_iter()
                .map(|(depth_m, speed)| {
                    let mut point = template.clone();
                    point.depth_m = depth_m;
                    point.compressional_speed_mps = speed;
                    point
                })
                .collect();
            definition.environment.run.beam_family = Some(BeamFamily::CervenyRayCentered);
            definition.environment.trace.cerveny = Some(CervenyOptions {
                width: BeamWidth::SpaceFilling,
                curvature: CurvatureCondition::Zero,
                epsilon_multiplier: 1.0,
                loop_range: 1.0,
                image_count,
                beam_window: 20,
                component: BeamComponent::Pressure,
            });
            definition.environment.positions.source_depths_m = vec![4.0];
            definition.environment.positions.receiver_depths_m = vec![2.0, 10.0, 18.0];
            definition.environment.positions.receiver_ranges_m =
                vec![50.0, 150.0, 250.0, 350.0, 450.0];
            let case = crate::Case::from_definition(definition).unwrap().value;
            let sound_speed = SoundSpeedModel::new(&case).unwrap();

            let receiver_count = case.environment.positions.receiver_ranges_m.len()
                * case.environment.positions.receiver_depths_m.len();
            let mut actual = vec![Complex32::new(0.0, 0.0); receiver_count];
            let limits = InfluenceLimits {
                max_arrivals_per_receiver: 1,
                max_total_arrivals: 1,
                max_eigenrays: 1,
                max_eigenray_points: 1,
            };
            let mut counts = InfluenceCounts {
                arrivals: 0,
                eigenrays: 0,
                eigenray_points: 0,
            };
            let mut target = InfluenceTarget::Field(&mut actual);
            let mut recorder = Recorder::Apply {
                target: &mut target,
                coherent: true,
                states: &states,
                limits: &limits,
                counts: &mut counts,
            };
            cerveny_ray_centered(&case, &sound_speed, &states, 0.5, 0.05, &mut recorder).unwrap();

            let expected = reference_field(&case, &sound_speed, &states, 0.5, 0.05, true);
            for (cell, (a, e)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(
                    (a.re.to_bits(), a.im.to_bits()),
                    (e.re.to_bits(), e.im.to_bits()),
                    "cell {cell} mismatch for image_count={image_count}"
                );
            }
            if image_count >= 2 {
                let unflipped = reference_field(&case, &sound_speed, &states, 0.5, 0.05, false);
                assert_ne!(
                    actual, unflipped,
                    "image_count={image_count} must be sensitive to normal_range sign flips"
                );
            }
            fields.push(actual);
        }
        assert_ne!(fields[0], fields[1], "image 1 must contribute to field");
        assert_ne!(fields[1], fields[2], "image 2 must contribute to field");
    }

    #[test]
    fn fast_exp_neg8_matches_std_exp_within_four_ulps() {
        use super::fast_exp_neg8;

        for &zero in &[0.0_f64, -0.0_f64] {
            assert_eq!(fast_exp_neg8(zero).to_bits(), 1.0_f64.to_bits());
        }
        // Include worst-case 4-ULP boundary point (`-4.505456673639364`) explicitly.
        for &x in &[-4.505_456_673_639_364_f64, -8.0, -4.0, -1.0e-12] {
            let fast = fast_exp_neg8(x);
            let exact = x.exp();
            let rel = (fast - exact).abs() / exact;
            let ulp = fast.to_bits().abs_diff(exact.to_bits());
            assert!(
                rel < 1.0e-15 && ulp <= 4,
                "x={x} fast={fast} exact={exact} rel={rel} ulp={ulp}"
            );
        }
        for i in 0..=20_000_u32 {
            let x = -8.0 * f64::from(i) / 20_000.0;
            let fast = fast_exp_neg8(x);
            let exact = x.exp();
            let rel = (fast - exact).abs() / exact;
            let ulp = fast.to_bits().abs_diff(exact.to_bits());
            assert!(
                rel < 1.0e-15 && ulp <= 4,
                "x={x} fast={fast} exact={exact} rel={rel} ulp={ulp}"
            );
        }
        // Outside [-8.0, 0.0] (and NaN), fallback matches `f64::exp` bit for bit.
        for x in [
            -8.000_001,
            -100.0,
            -1000.0,
            1.0e-15,
            1.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
        ] {
            assert_eq!(
                fast_exp_neg8(x).to_bits(),
                x.exp().to_bits(),
                "fallback mismatch for x={x:?}"
            );
        }
    }

    #[test]
    fn detect_uniform_depth_grid_validates_spacing_and_rejects_irregular() {
        use super::detect_uniform_depth_grid;

        let exact: Vec<f64> = (0..=400).map(|i| f64::from(i) * 12.5).collect();
        let grid = detect_uniform_depth_grid(&exact).expect("exact uniform grid");
        assert_eq!(grid.dz.to_bits(), 12.5_f64.to_bits());
        assert_eq!(grid.max_step_err.to_bits(), 0.0_f64.to_bits());

        let decimal: Vec<f64> = (0..=100).map(|i| f64::from(i) * 0.1).collect();
        let grid = detect_uniform_depth_grid(&decimal).expect("decimal uniform grid");
        assert!((grid.dz - 0.1).abs() <= 1.0e-15);
        assert!(grid.max_step_err <= 1.0e-14);

        // Large-offset grids where `first + i * dz` rounds identically to `first`
        // must reject duplicates and uneven steps, while accepting truly uniform ones.
        #[allow(clippy::cast_precision_loss)]
        let big = (1_u64 << 52) as f64;
        assert!(detect_uniform_depth_grid(&[big, big, big + 1.0]).is_none());
        assert!(detect_uniform_depth_grid(&[big, big + 2.0, big + 3.0]).is_none());
        let big_uniform =
            detect_uniform_depth_grid(&[big, big + 1.0, big + 2.0]).expect("exact unit-step big");
        assert_eq!(big_uniform.dz.to_bits(), 1.0_f64.to_bits());
        assert_eq!(big_uniform.max_step_err.to_bits(), 0.0_f64.to_bits());

        // Subnormal / ultra-small spacing must be rejected so `dtheta` cannot underflow.
        let tiny_step = 2.0_f64.powi(-744);
        assert!(detect_uniform_depth_grid(&[0.0, tiny_step, 2.0 * tiny_step]).is_none());

        assert!(detect_uniform_depth_grid(&[]).is_none());
        assert!(detect_uniform_depth_grid(&[0.0, 10.0]).is_none());
        assert!(detect_uniform_depth_grid(&[0.0, 0.0, 10.0]).is_none());
        assert!(detect_uniform_depth_grid(&[0.0, 10.0, 20.0, 35.0]).is_none());
        assert!(detect_uniform_depth_grid(&[10.0, 5.0, 0.0]).is_none());
        assert!(detect_uniform_depth_grid(&[0.0, f64::NAN, 10.0]).is_none());
        assert!(detect_uniform_depth_grid(&[0.0, 10.0, f64::INFINITY]).is_none());
    }

    #[test]
    fn phase_recurrence_matches_direct_sin_cos_across_reanchors_skips_and_caustics() {
        use super::PhaseRecurrence;
        use std::f64::consts::PI;

        let omega = 2.0 * PI * 250.0;
        let base_phase = 0.75;
        let delay0 = 1.234_567;
        let d_delay = 0.001_23;
        let dtheta = -(omega * d_delay);
        let (step_sin, step_cos) = dtheta.sin_cos();
        let mut rec = PhaseRecurrence::new(step_cos, step_sin);

        for offset in (0..200_usize).filter(|&i| !(21..=24).contains(&i)) {
            #[allow(clippy::cast_precision_loss)]
            let delay_re = delay0 + (offset as f64) * d_delay;
            let caustic_shift = (50..120).contains(&offset);
            let (cos, sin) = if rec.can_step(offset) {
                rec.step(offset, caustic_shift)
            } else {
                rec.anchor(offset, delay_re, base_phase, omega, caustic_shift)
                    .expect("finite phase")
            };
            let phase = if caustic_shift {
                base_phase + PI / 2.0
            } else {
                base_phase
            };
            let (ref_sin, ref_cos) = (0.0 - (omega * delay_re - phase)).sin_cos();
            assert!(
                (cos - ref_cos).abs() < 1.0e-11 && (sin - ref_sin).abs() < 1.0e-11,
                "offset={offset} caustic={caustic_shift} got=({cos}, {sin}) ref=({ref_cos}, {ref_sin})"
            );
        }

        // Large `omega * delay_re` rejects anchoring even if `base_phase` cancels it.
        assert!(
            rec.anchor(300, 1.0e5, omega * 1.0e5, omega, false)
                .is_none()
        );
        assert!(!rec.can_step(301));
        assert!(rec.anchor(301, 1.0e12, 0.0, omega, false).is_none());
        assert!(!rec.can_step(302));
        assert!(rec.anchor(302, f64::NAN, 0.0, omega, false).is_none());
        assert!(!rec.can_step(303));

        // Ultra-small step / huge segment / huge frequency must not underflow into a
        // bogus unit step phasor, and large per-segment phase must disable recurrence.
        let dummy_state = RayState {
            position_m: [0.0, 50.0],
            tangent: [0.866 / 1500.0, 0.5 / 1500.0],
            p: [1.0, 0.0],
            q: [10.0, 0.0],
            speed_mps: 1500.0,
            travel_time_s: Complex64::new(0.01, 0.0),
            amplitude: 1.0,
            phase_radians: 0.0,
            top_bounces: 0,
            bottom_bounces: 0,
        };
        assert!(
            super::compute_step_phasor(
                Some(super::UniformDepthGrid {
                    dz: 2.0_f64.powi(-744),
                    max_step_err: 0.0,
                }),
                12,
                &dummy_state,
                &dummy_state,
                0.5,
                2.0_f64.powi(-332),
                Complex64::new(2.0_f64.powi(332) / 1500.0, 0.0),
                0.0,
                0.0,
                2.0 * PI * 1.0e226,
            )
            .is_none()
        );
        assert!(
            super::compute_step_phasor(
                Some(super::UniformDepthGrid {
                    dz: 2.0_f64.powi(-20),
                    max_step_err: 0.0,
                }),
                12,
                &dummy_state,
                &dummy_state,
                0.5,
                1.0 / 32.0,
                Complex64::new(32.0 / 1500.0, 0.0),
                0.0,
                0.0,
                2.0 * PI * 1.0e12,
            )
            .is_none()
        );
    }

    #[test]
    #[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
    fn cartesian_p2_matches_independent_p1_reference_and_apply_record_is_bit_identical() {
        use super::{
            detect_uniform_depth_grid, geo_gaussian_cartesian, geo_hat_cartesian,
            read_fast_path_telemetry, reset_fast_path_telemetry,
        };
        use crate::Case;
        use crate::model::{RunKind, SourceGeometry};
        use std::f64::consts::PI;

        const CASE_JSON: &[u8] =
            include_bytes!("../../../../examples/cases/bellhop/field-g/field-g.json");

        #[derive(Default)]
        struct CoverageStats {
            total_hits: usize,
            mid_window_sign_flips: usize,
        }

        // Completely self-contained textbook P1 scalar reference (uses raw `/`,
        // `Complex64::exp`, and direct BELLHOP formulas — never calls `eval_*_exact_*`,
        // `coherent_field_contribution`, `fast_exp_neg8`, or `PhaseRecurrence`).
        let reference_p1 = |case: &Case,
                            states: &[RayState],
                            launch_angle_radians: f64,
                            angular_spacing_radians: f64,
                            coherent: bool|
         -> (Vec<Complex32>, CoverageStats) {
            let positions = &case.environment.positions;
            let ranges = &positions.receiver_ranges_m;
            let depths = &positions.receiver_depths_m;
            let depth_count = depths.len();
            let frequency_hz = case.environment.frequency_hz;
            let angular_frequency = 2.0 * PI * frequency_hz;
            let q0 = states[0].speed_mps / angular_spacing_radians;
            let sqrt_two_pi = (2.0 * PI).sqrt();
            let is_gaussian =
                case.environment.run.beam_family == Some(BeamFamily::GeometricGaussianCartesian);
            let ratio = match case.environment.run.source_geometry {
                SourceGeometry::Point if is_gaussian => {
                    launch_angle_radians.cos().abs().sqrt() / sqrt_two_pi
                }
                SourceGeometry::Point => launch_angle_radians.cos().abs().sqrt(),
                SourceGeometry::Line if is_gaussian => 1.0 / sqrt_two_pi,
                SourceGeometry::Line => 1.0,
            };

            let mut field = vec![Complex32::new(0.0, 0.0); ranges.len() * depth_count];
            let mut stats = CoverageStats::default();
            let mut caustic_phase = 0.0;
            let mut q_old = states[0].q[0];
            for state_index in 1..states.len() {
                let previous = states[state_index - 1];
                let current = states[state_index];
                let segment = [
                    current.position_m[0] - previous.position_m[0],
                    current.position_m[1] - previous.position_m[1],
                ];
                let segment_length = segment[0].hypot(segment[1]);
                if segment_length < 1.0e3 * super::spacing(current.position_m[0]) {
                    continue;
                }
                let tangent = [segment[0] / segment_length, segment[1] / segment_length];
                let normal = [-tangent[1], tangent[0]];
                let delta_q = current.q[0] - previous.q[0];
                let delta_time = current.travel_time_s - previous.travel_time_s;
                let wavelength = previous.speed_mps / frequency_hz;
                let diffraction_floor =
                    (f64::from(0.2_f32) * frequency_hz * current.travel_time_s.re)
                        .min(PI * wavelength);
                if (previous.q[0] <= 0.0 && q_old > 0.0) || (previous.q[0] >= 0.0 && q_old < 0.0) {
                    caustic_phase += PI / 2.0;
                }
                q_old = previous.q[0];
                let base_phase = previous.phase_radians + caustic_phase;
                let min_range = previous.position_m[0].min(current.position_m[0]);
                let max_range = previous.position_m[0].max(current.position_m[0]);

                for (receiver_index, &receiver_range) in ranges.iter().enumerate() {
                    if receiver_range < min_range || receiver_range >= max_range {
                        continue;
                    }
                    let range_delta = receiver_range - previous.position_m[0];
                    let range_dot_t = range_delta * tangent[0];
                    let range_dot_n = range_delta * normal[0];
                    let mut saw_pos_q = false;
                    let mut saw_neg_q = false;

                    for (depth_index, &receiver_depth) in depths.iter().enumerate() {
                        let depth_delta = receiver_depth - previous.position_m[1];
                        let fraction = (range_dot_t + depth_delta * tangent[1]) / segment_length;
                        let normal_distance = (range_dot_n + depth_delta * normal[1]).abs();
                        let interpolated_q = previous.q[0] + fraction * delta_q;
                        let (amplitude, incoherent) = if is_gaussian {
                            let sigma = (interpolated_q / q0).abs().max(diffraction_floor);
                            if normal_distance >= 4.0 * sigma {
                                continue;
                            }
                            let spreading = (q0 / interpolated_q).abs();
                            let constant = ratio
                                * (current.speed_mps / interpolated_q.abs()).sqrt()
                                * current.amplitude;
                            let weight = (-0.5 * (normal_distance / sigma).powi(2)).exp()
                                / (sigma * spreading);
                            (constant * weight, sqrt_two_pi * constant.powi(2) * weight)
                        } else {
                            let radius = (interpolated_q / q0).abs();
                            if normal_distance >= radius {
                                continue;
                            }
                            let constant = ratio
                                * (current.speed_mps / interpolated_q.abs()).sqrt()
                                * current.amplitude;
                            let weight = (radius - normal_distance) / radius;
                            (constant * weight, constant.powi(2) * weight)
                        };
                        stats.total_hits += 1;
                        if interpolated_q > 0.0 {
                            saw_pos_q = true;
                        } else if interpolated_q < 0.0 {
                            saw_neg_q = true;
                        }
                        let delay = previous.travel_time_s + fraction * delta_time;
                        let caustic_shift = (q_old > 0.0 && interpolated_q <= 0.0)
                            || (q_old < 0.0 && interpolated_q >= 0.0);
                        let contribution = if coherent {
                            let phase = if caustic_shift {
                                base_phase + PI / 2.0
                            } else {
                                base_phase
                            };
                            let exponent =
                                Complex64::new(0.0, -1.0) * (angular_frequency * delay - phase);
                            let c = amplitude * exponent.exp();
                            Complex32::new(c.re as f32, c.im as f32)
                        } else {
                            let atten = (angular_frequency * delay.im).exp();
                            Complex32::new((incoherent * atten.powi(2)) as f32, 0.0)
                        };
                        field[receiver_index * depth_count + depth_index] += contribution;
                    }
                    if saw_pos_q && saw_neg_q {
                        stats.mid_window_sign_flips += 1;
                    }
                }
            }
            (field, stats)
        };

        let make_states = |t_im0: f64, t_im1: f64, t_re_scale: f64| -> Vec<RayState> {
            let c = 1500.0_f64;
            // Four-segment ray exercising every Cartesian P2 path on the same uniform grid:
            // - Seg 1 (`[0,200]->[180,260]`, `q: 1.5M -> 1.2M`, `r = 30`): wide far-field
            //   `q > 0` segment so BOTH Hat (~95 consecutive hits) and Gaussian (~300 hits)
            //   cross the 64-step `PhaseRecurrence` re-anchor boundary on the production fast path.
            // - Seg 2 (`[180,260]->[260,270]`, `q: 80k -> 120k`, `r = 220`): narrow `q > 0`
            //   segment (`sigma_raw ~ 3.3 m < diffraction_floor ~ 7.5 m`) driving production
            //   fast-path Gaussian near-field (`fast_near_field_hits >= 50`).
            // - Seg 3 (`[260,270]->[360,280]`, `q: 120k -> -500k`, `r = 350`): shallow segment
            //   whose end range has `q < 0` across the entire window while `q_old > 0`,
            //   driving `FastRangePlan { caustic_shift: true }` + `PhaseRecurrence` `(-sin, cos)`.
            // - Seg 4 (`[360,200]->[540,440]`, `q: 5.05M -> -4.95M`, `r = 450`): steep 3-4-5
            //   caustic crossing with wide cone slope so BOTH Hat and Gaussian hit `q > 0` and
            //   `q < 0` within the same depth window (exact mid-window caustic fallback).
            let seg1_len = 180.0_f64.hypot(60.0);
            let seg2_len = 80.0_f64.hypot(10.0);
            let seg3_len = 100.0_f64.hypot(10.0);
            vec![
                RayState {
                    position_m: [0.0, 200.0],
                    tangent: [180.0 / seg1_len / c, 60.0 / seg1_len / c],
                    p: [1.0, 0.0],
                    q: [1_500_000.0, 0.0],
                    speed_mps: c,
                    travel_time_s: Complex64::new(0.2 * t_re_scale, t_im0),
                    amplitude: 1.0,
                    phase_radians: 0.3,
                    top_bounces: 0,
                    bottom_bounces: 0,
                },
                RayState {
                    position_m: [180.0, 260.0],
                    tangent: [80.0 / seg2_len / c, 10.0 / seg2_len / c],
                    p: [1.0, 0.0],
                    q: [1_200_000.0, 0.0],
                    speed_mps: c,
                    travel_time_s: Complex64::new((0.2 + seg1_len / c) * t_re_scale, t_im1),
                    amplitude: 0.95,
                    phase_radians: 0.3,
                    top_bounces: 0,
                    bottom_bounces: 0,
                },
                RayState {
                    position_m: [180.0, 260.0],
                    tangent: [80.0 / seg2_len / c, 10.0 / seg2_len / c],
                    p: [1.0, 0.0],
                    q: [80_000.0, 0.0],
                    speed_mps: c,
                    travel_time_s: Complex64::new((0.2 + seg1_len / c) * t_re_scale, t_im0),
                    amplitude: 0.95,
                    phase_radians: 0.3,
                    top_bounces: 0,
                    bottom_bounces: 0,
                },
                RayState {
                    position_m: [260.0, 270.0],
                    tangent: [100.0 / seg3_len / c, 10.0 / seg3_len / c],
                    p: [1.0, 0.0],
                    q: [120_000.0, 0.0],
                    speed_mps: c,
                    travel_time_s: Complex64::new(
                        (0.2 + (seg1_len + seg2_len) / c) * t_re_scale,
                        t_im1,
                    ),
                    amplitude: 0.92,
                    phase_radians: 0.3,
                    top_bounces: 0,
                    bottom_bounces: 0,
                },
                RayState {
                    position_m: [360.0, 280.0],
                    tangent: [0.6 / c, 0.8 / c],
                    p: [1.0, 0.0],
                    q: [-500_000.0, 0.0],
                    speed_mps: c,
                    travel_time_s: Complex64::new(
                        (0.2 + (seg1_len + seg2_len + seg3_len) / c) * t_re_scale,
                        t_im0,
                    ),
                    amplitude: 0.9,
                    phase_radians: 0.3,
                    top_bounces: 0,
                    bottom_bounces: 0,
                },
                RayState {
                    position_m: [360.0, 200.0],
                    tangent: [0.6 / c, 0.8 / c],
                    p: [1.0, 0.0],
                    q: [5_050_000.0, 0.0],
                    speed_mps: c,
                    travel_time_s: Complex64::new(0.2 * t_re_scale, t_im0),
                    amplitude: 1.0,
                    phase_radians: 0.3,
                    top_bounces: 0,
                    bottom_bounces: 0,
                },
                RayState {
                    position_m: [540.0, 440.0],
                    tangent: [0.6 / c, 0.8 / c],
                    p: [1.0, 0.0],
                    q: [-4_950_000.0, 0.0],
                    speed_mps: c,
                    travel_time_s: Complex64::new((0.2 + 300.0 / c) * t_re_scale, t_im1),
                    amplitude: 0.95,
                    phase_radians: 0.3,
                    top_bounces: 0,
                    bottom_bounces: 0,
                },
            ]
        };

        let depths: Vec<f64> = (0..=600).map(f64::from).collect();
        let grid = detect_uniform_depth_grid(&depths);
        assert!(grid.is_some());

        let scenarios = [
            // (label, coherent, dtheta_rad, t_im0, t_im1, t_re_scale, require_rich_coverage)
            ("coherent_lossless", true, 0.05_f64, 0.0, 0.0, 1.0, true),
            ("incoherent_lossless", false, 0.05_f64, 0.0, 0.0, 1.0, true),
            (
                "coherent_attenuated",
                true,
                0.05_f64,
                -0.0002,
                -0.0005,
                1.0,
                false,
            ),
            (
                "incoherent_attenuated",
                false,
                0.05_f64,
                -0.0002,
                -0.0005,
                1.0,
                false,
            ),
            (
                "single_angle_exact_fallback",
                true,
                0.0_f64,
                0.0,
                0.0,
                1.0,
                false,
            ),
            (
                "negative_floor_exact_fallback",
                true,
                0.05_f64,
                0.0,
                0.0,
                -1.0,
                false,
            ),
        ];

        for beam_family in [
            BeamFamily::GeometricGaussianCartesian,
            BeamFamily::GeometricHatCartesian,
        ] {
            for (
                label,
                coherent,
                angular_spacing,
                t_im0,
                t_im1,
                t_re_scale,
                require_rich_coverage,
            ) in scenarios
            {
                let states = make_states(t_im0, t_im1, t_re_scale);
                let loaded = crate::json::load_case_document(CASE_JSON).unwrap();
                let mut definition = loaded.value.into_definition();
                definition.environment.run.kind = if coherent {
                    RunKind::Coherent
                } else {
                    RunKind::Incoherent
                };
                definition.environment.run.beam_family = Some(beam_family);
                definition.environment.frequency_hz = 100.0;
                definition.environment.sound_speed.top_depth_m = 0.0;
                definition.environment.sound_speed.bottom_depth_m = 600.0;
                let template = definition.environment.sound_speed.points[0].clone();
                definition.environment.sound_speed.points = [(0.0, 1500.0), (600.0, 1500.0)]
                    .into_iter()
                    .map(|(depth_m, speed)| {
                        let mut point = template.clone();
                        point.depth_m = depth_m;
                        point.compressional_speed_mps = speed;
                        point
                    })
                    .collect();
                definition.environment.positions.source_depths_m = vec![200.0];
                definition.environment.positions.receiver_depths_m = depths.clone();
                // Ranges cover seg 1 far-field & 64-step re-anchor (30), seg 2 near-field (220),
                // seg 3 fast path WITH caustic_shift=true (350), and seg 4 mid-window
                // caustic sign flip (450).
                definition.environment.positions.receiver_ranges_m =
                    vec![30.0, 220.0, 350.0, 450.0];
                let case = crate::Case::from_definition(definition).unwrap().value;

                let receiver_count = depths.len() * 4;
                let limits = InfluenceLimits {
                    max_arrivals_per_receiver: 1,
                    max_total_arrivals: 1,
                    max_eigenrays: 1,
                    max_eigenray_points: 1,
                };
                let run_record = || -> (Vec<Complex32>, Vec<(u32, u32)>, Vec<Complex32>) {
                    let mut field = vec![Complex32::new(0.0, 0.0); receiver_count];
                    let mut counts = InfluenceCounts {
                        arrivals: 0,
                        eigenrays: 0,
                        eigenray_points: 0,
                    };
                    let mut effects = Effects::Field {
                        coherent,
                        runs: Vec::new(),
                        values: Vec::new(),
                    };
                    let mut recorder = Recorder::Record {
                        effects: &mut effects,
                        limit: 1 << 20,
                        full: false,
                    };
                    match beam_family {
                        BeamFamily::GeometricGaussianCartesian => {
                            geo_gaussian_cartesian(
                                &case,
                                &states,
                                0.3,
                                angular_spacing,
                                true,
                                grid,
                                None,
                                &mut recorder,
                            )
                            .unwrap();
                        }
                        BeamFamily::GeometricHatCartesian => {
                            geo_hat_cartesian(
                                &case,
                                &states,
                                0.3,
                                angular_spacing,
                                true,
                                grid,
                                None,
                                &mut recorder,
                            )
                            .unwrap();
                        }
                        _ => unreachable!(),
                    }
                    let (raw_runs, raw_values) = match &effects {
                        Effects::Field { runs, values, .. } => (
                            runs.iter().map(|r| (r.start_cell, r.len)).collect(),
                            values.clone(),
                        ),
                        _ => unreachable!(),
                    };
                    let mut target = InfluenceTarget::Field(&mut field);
                    apply(
                        &mut effects,
                        &mut target,
                        &states,
                        100.0,
                        &limits,
                        &mut counts,
                    )
                    .unwrap();
                    (field, raw_runs, raw_values)
                };
                let run_apply = || -> Vec<Complex32> {
                    let mut field = vec![Complex32::new(0.0, 0.0); receiver_count];
                    let mut counts = InfluenceCounts {
                        arrivals: 0,
                        eigenrays: 0,
                        eigenray_points: 0,
                    };
                    let mut target = InfluenceTarget::Field(&mut field);
                    let mut recorder = Recorder::Apply {
                        target: &mut target,
                        coherent,
                        states: &states,
                        limits: &limits,
                        counts: &mut counts,
                    };
                    match beam_family {
                        BeamFamily::GeometricGaussianCartesian => {
                            geo_gaussian_cartesian(
                                &case,
                                &states,
                                0.3,
                                angular_spacing,
                                true,
                                grid,
                                None,
                                &mut recorder,
                            )
                            .unwrap();
                        }
                        BeamFamily::GeometricHatCartesian => {
                            geo_hat_cartesian(
                                &case,
                                &states,
                                0.3,
                                angular_spacing,
                                true,
                                grid,
                                None,
                                &mut recorder,
                            )
                            .unwrap();
                        }
                        _ => unreachable!(),
                    }
                    field
                };

                reset_fast_path_telemetry();
                let direct_apply = run_apply();
                let telemetry = read_fast_path_telemetry();
                let (recorded_apply, p2_runs, p2_values) = run_record();
                let (_, exact_runs, exact_values) = super::with_forced_exact_p1(run_record);
                let (expected, coverage) =
                    reference_p1(&case, &states, 0.3, angular_spacing, coherent);

                // Prove directly from production telemetry that the fast path actually
                // certified and wrote hits (not merely entered before falling back),
                // and exercised recurrence, 64-step re-anchor, caustic rotation steps,
                // and Gaussian near/far-field branches.
                if require_rich_coverage {
                    assert!(
                        coverage.mid_window_sign_flips >= 1,
                        "{beam_family:?}/{label}: expected mid-window caustic sign flip"
                    );
                    if coherent {
                        assert!(
                            telemetry.certified_field_hits >= 100
                                && telemetry.recurrence_steps >= 70
                                && telemetry.reanchors_after_interval >= 1
                                && telemetry.caustic_rotation_steps >= 10
                                && telemetry.caustic_rotation_anchors >= 1,
                            "{beam_family:?}/{label}: expected >= 100 certified hits, >= 70 recurrence steps, >= 1 64-step re-anchor, and >= 10 caustic rotation steps, got {telemetry:?}"
                        );
                        if beam_family == BeamFamily::GeometricGaussianCartesian {
                            assert!(
                                telemetry.fast_far_field_hits >= 10
                                    && telemetry.fast_near_field_hits >= 10,
                                "{beam_family:?}/{label}: expected both fast far-field and near-field hits, got {telemetry:?}"
                            );
                        }
                    }
                }
                if angular_spacing > 0.0 {
                    assert!(
                        coverage.total_hits > 0
                            && direct_apply.iter().any(|v| v.re != 0.0 || v.im != 0.0),
                        "{beam_family:?}/{label}: expected non-zero field"
                    );
                }

                // Compare raw per-hit recorded runs & Complex32 values BEFORE replay
                // so even signed-zero (`-0.0` vs `+0.0`) per-hit mismatches are caught.
                assert_eq!(
                    p2_runs, exact_runs,
                    "raw FieldRun layout mismatch for {beam_family:?}/{label}"
                );
                assert_eq!(
                    p2_values.len(),
                    exact_values.len(),
                    "raw hit count mismatch for {beam_family:?}/{label}"
                );
                for (hit, (a, e)) in p2_values.iter().zip(&exact_values).enumerate() {
                    assert_eq!(
                        (a.re.to_bits(), a.im.to_bits()),
                        (e.re.to_bits(), e.im.to_bits()),
                        "raw per-hit Complex32 mismatch at hit {hit} for {beam_family:?}/{label}: got={a:?} ref={e:?}"
                    );
                }

                for (cell, (a, b)) in direct_apply.iter().zip(&recorded_apply).enumerate() {
                    assert_eq!(
                        (a.re.to_bits(), a.im.to_bits()),
                        (b.re.to_bits(), b.im.to_bits()),
                        "Apply vs Record mismatch at cell {cell} for {beam_family:?}/{label}"
                    );
                }

                for (cell, (a, e)) in direct_apply.iter().zip(&expected).enumerate() {
                    assert_eq!(
                        (a.re.to_bits(), a.im.to_bits()),
                        (e.re.to_bits(), e.im.to_bits()),
                        "certified-f32 P2 vs independent P1 mismatch at cell {cell} for {beam_family:?}/{label}: got={a:?} ref={e:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn certified_complex32_normal_rejects_zero_crossings_midpoints_and_nan() {
        // Under `normal_f32_range` (`err >= 1e-42 >> 0.5 * f32::MIN_SUBNORMAL`),
        // any interval touching `0.0` has at least one non-zero endpoint >= 1e-42,
        // so `lo != hi` rejects zero crossings and prevents `-0.0`/`+0.0` confusion.
        let min_tol = 1.0e-42;
        assert_eq!(super::certified_complex32_normal(0.0, 1.0, min_tol), None);
        assert_eq!(
            super::certified_complex32_normal(1.0e-43, 1.0, min_tol),
            None
        );
        assert_eq!(
            super::certified_complex32_normal(-1.0e-43, 1.0, min_tol),
            None
        );
        assert_eq!(
            super::certified_complex32_normal(1.0, -1.0e-43, min_tol),
            None
        );
        // Straddling an f32 midpoint or NaN must return None.
        let mid = 1.0 + 2.0_f64.powi(-24);
        assert_eq!(super::certified_complex32_normal(mid, 1.0, 1.0e-12), None);
        assert_eq!(super::certified_complex32_normal(1.0, mid, 1.0e-12), None);
        assert_eq!(
            super::certified_complex32_normal(f64::NAN, 1.0, 1.0e-12),
            None
        );
        // Well-interior normal values certify to exact f32 bits.
        let ok = super::certified_complex32_normal(1.5, -2.25, 1.0e-12).expect("normal interior");
        assert_eq!(ok.re.to_bits(), 1.5_f32.to_bits());
        assert_eq!(ok.im.to_bits(), (-2.25_f32).to_bits());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn projection_division_overflow_matches_exact_p1() {
        use super::{geo_gaussian_cartesian, geo_hat_cartesian};
        use crate::model::{RunKind, SourceGeometry};
        // Astra Review #4 Blocker #1 kernel repro — `z * (1 / L) == f64::MAX`
        // (finite) while P1's `z / L == +Inf` turns `Inf * 0.0` into `NaN`. P2 must
        // never return a finite certified value or false miss when P1 produces `NaN`.
        let doc = include_bytes!("../../../../examples/cases/bellhop/field-g/field-g.json");
        let z = f64::from_bits(0x7fee_6666_6666_6666);
        let l = 0.95_f64;
        assert_eq!(z * (1.0 / l), f64::MAX);
        assert!((z / l).is_infinite());

        for beam_family in [
            BeamFamily::GeometricHatCartesian,
            BeamFamily::GeometricGaussianCartesian,
        ] {
            for kind in [RunKind::Incoherent, RunKind::Coherent] {
                let coherent = kind == RunKind::Coherent;
                let mut def = crate::json::load_case_document(doc)
                    .unwrap()
                    .value
                    .into_definition();
                def.environment.frequency_hz = 1.0;
                def.environment.sound_speed.top_depth_m = 0.0;
                def.environment.sound_speed.bottom_depth_m = z;
                let mut top = def.environment.sound_speed.points[0].clone();
                top.depth_m = 0.0;
                let mut bottom = top.clone();
                bottom.depth_m = z;
                def.environment.sound_speed.points = vec![top, bottom];
                def.environment.positions.source_depths_m = vec![0.0];
                def.environment.positions.receiver_depths_m = vec![0.0, 0.5, z];
                def.environment.positions.receiver_ranges_m = vec![0.5e-309];
                def.environment.run.source_geometry = SourceGeometry::Line;
                def.environment.run.kind = kind;
                def.environment.run.beam_family = Some(beam_family);
                let case = crate::Case::from_definition(def).unwrap().value;
                let p = RayState {
                    position_m: [0.0, 0.0],
                    tangent: [1.0e-309, 1.0],
                    q: [8.0, 0.0],
                    p: [0.0, 0.0],
                    speed_mps: 1.0,
                    amplitude: 1.0,
                    travel_time_s: Complex64::new(5.0, 0.0),
                    phase_radians: 0.0,
                    top_bounces: 0,
                    bottom_bounces: 0,
                };
                let states = [
                    p,
                    RayState {
                        position_m: [1.0e-309, l],
                        travel_time_s: Complex64::new(5.0 + l, 0.0),
                        ..p
                    },
                ];
                let run_raw = || {
                    let mut effects = Effects::new(kind);
                    let mut recorder = Recorder::Record {
                        effects: &mut effects,
                        limit: usize::MAX,
                        full: false,
                    };
                    match beam_family {
                        BeamFamily::GeometricHatCartesian => {
                            geo_hat_cartesian(
                                &case,
                                &states,
                                0.0,
                                1.0,
                                true,
                                None,
                                None,
                                &mut recorder,
                            )
                            .unwrap();
                        }
                        BeamFamily::GeometricGaussianCartesian => {
                            geo_gaussian_cartesian(
                                &case,
                                &states,
                                0.0,
                                1.0,
                                true,
                                None,
                                None,
                                &mut recorder,
                            )
                            .unwrap();
                        }
                        _ => unreachable!(),
                    }
                    match effects {
                        Effects::Field { values, .. } => values,
                        _ => unreachable!(),
                    }
                };
                let fast = run_raw();
                let exact = super::with_forced_exact_p1(run_raw);
                assert_eq!(fast.len(), exact.len(), "{beam_family:?}/{kind:?}");
                assert!(
                    exact.iter().any(|v| v.re.is_nan()),
                    "expected P1 NaN for {beam_family:?}/{kind:?}, got {exact:?}"
                );
                for (a, e) in fast.iter().zip(&exact) {
                    assert_eq!(
                        a.re.is_nan(),
                        e.re.is_nan(),
                        "re NaN mismatch for {beam_family:?}/{kind:?} (coherent={coherent}): got={a:?} ref={e:?}"
                    );
                    assert_eq!(
                        a.im.is_nan(),
                        e.im.is_nan(),
                        "im NaN mismatch for {beam_family:?}/{kind:?} (coherent={coherent}): got={a:?} ref={e:?}"
                    );
                    if !e.re.is_nan() {
                        assert_eq!(a.re.to_bits(), e.re.to_bits());
                    }
                    if !e.im.is_nan() {
                        assert_eq!(a.im.to_bits(), e.im.to_bits());
                    }
                }
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn controlled_exact_destructive_null_matches_p1_across_platforms() {
        use super::{
            geo_gaussian_cartesian, geo_hat_cartesian, read_fast_path_telemetry,
            reset_fast_path_telemetry,
        };
        use crate::model::RunKind;
        // Platform-independent controlled exact destructive-interference null:
        // two identical rays with opposite amplitudes (+1, -1) cancel to exact zero
        // across every libm platform while exercising certified fast-path writes.
        let doc = include_bytes!("../../../../examples/cases/bellhop/field-g/field-g.json");
        let mut def = crate::json::load_case_document(doc)
            .unwrap()
            .value
            .into_definition();
        def.environment.frequency_hz = 100.0;
        def.environment.sound_speed.top_depth_m = 0.0;
        def.environment.sound_speed.bottom_depth_m = 200.0;
        let template = def.environment.sound_speed.points[0].clone();
        def.environment.sound_speed.points = [(0.0, 1500.0), (200.0, 1500.0)]
            .into_iter()
            .map(|(depth_m, speed)| {
                let mut pt = template.clone();
                pt.depth_m = depth_m;
                pt.compressional_speed_mps = speed;
                pt
            })
            .collect();
        def.environment.positions.source_depths_m = vec![100.0];
        let depths: Vec<f64> = (80..=120).map(f64::from).collect();
        let grid = super::detect_uniform_depth_grid(&depths);
        def.environment.positions.receiver_depths_m = depths.clone();
        def.environment.positions.receiver_ranges_m = vec![50.0];
        def.environment.run.kind = RunKind::Coherent;

        let make_pair = |amp: f64| {
            [
                RayState {
                    position_m: [0.0, 100.0],
                    tangent: [1.0 / 1500.0, 0.0],
                    p: [1.0, 0.0],
                    q: [200_000.0, 0.0],
                    amplitude: amp,
                    phase_radians: 0.25,
                    travel_time_s: Complex64::new(0.0, 0.0),
                    speed_mps: 1500.0,
                    top_bounces: 0,
                    bottom_bounces: 0,
                },
                RayState {
                    position_m: [100.0, 100.0],
                    tangent: [1.0 / 1500.0, 0.0],
                    p: [1.0, 0.0],
                    q: [240_000.0, 0.0],
                    amplitude: amp,
                    phase_radians: 0.25,
                    travel_time_s: Complex64::new(100.0 / 1500.0, 0.0),
                    speed_mps: 1500.0,
                    top_bounces: 0,
                    bottom_bounces: 0,
                },
            ]
        };
        let ray_pos = make_pair(1.0);
        let ray_neg = make_pair(-1.0);

        for beam_family in [
            BeamFamily::GeometricHatCartesian,
            BeamFamily::GeometricGaussianCartesian,
        ] {
            let mut d = def.clone();
            d.environment.run.beam_family = Some(beam_family);
            let case = crate::Case::from_definition(d).unwrap().value;
            let run_two = || {
                let mut field = vec![Complex32::new(0.0, 0.0); depths.len()];
                let limits = InfluenceLimits {
                    max_arrivals_per_receiver: 1,
                    max_total_arrivals: 1,
                    max_eigenrays: 1,
                    max_eigenray_points: 1,
                };
                let mut counts = InfluenceCounts {
                    arrivals: 0,
                    eigenrays: 0,
                    eigenray_points: 0,
                };
                for states in [&ray_pos, &ray_neg] {
                    let mut target = InfluenceTarget::Field(&mut field);
                    let mut recorder = Recorder::Apply {
                        target: &mut target,
                        coherent: true,
                        states,
                        limits: &limits,
                        counts: &mut counts,
                    };
                    match beam_family {
                        BeamFamily::GeometricHatCartesian => {
                            geo_hat_cartesian(
                                &case,
                                states,
                                0.0,
                                0.05,
                                true,
                                grid,
                                None,
                                &mut recorder,
                            )
                            .unwrap();
                        }
                        BeamFamily::GeometricGaussianCartesian => {
                            geo_gaussian_cartesian(
                                &case,
                                states,
                                0.0,
                                0.05,
                                true,
                                grid,
                                None,
                                &mut recorder,
                            )
                            .unwrap();
                        }
                        _ => unreachable!(),
                    }
                }
                field
            };
            reset_fast_path_telemetry();
            let fast = run_two();
            let tel = read_fast_path_telemetry();
            let exact = super::with_forced_exact_p1(run_two);
            assert!(
                tel.certified_field_hits >= 10,
                "{beam_family:?}: expected certified fast hits during exact null cancellation, got {tel:?}"
            );
            for (i, (a, e)) in fast.iter().zip(&exact).enumerate() {
                assert_eq!(a.re, 0.0, "expected exact zero re at depth {i}");
                assert_eq!(a.im, 0.0, "expected exact zero im at depth {i}");
                assert_eq!(
                    (a.re.to_bits(), a.im.to_bits()),
                    (e.re.to_bits(), e.im.to_bits()),
                    "exact null mismatch at depth {i} for {beam_family:?}"
                );
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn fast_range_plan_guards_projection_overflow_cancellation_and_lossy() {
        let depths = [0.0, 1.0, 2.0, 3.0];
        let base_state = RayState {
            position_m: [0.0, 1.0e12],
            tangent: [1.0 / 1500.0, 0.0],
            p: [1.0, 0.0],
            q: [100.0, 0.0],
            amplitude: 1.0,
            phase_radians: 0.0,
            travel_time_s: Complex64::new(0.0, 0.0),
            speed_mps: 1500.0,
            top_bounces: 0,
            bottom_bounces: 0,
        };
        let next_state = RayState {
            position_m: [1.0, 1.0e12 + 1.0],
            travel_time_s: Complex64::new(1.0, 0.0),
            ..base_state
        };
        let sp = super::StepPhasor {
            cos: 1.0,
            sin: 0.0,
            dtheta_abs: 1.0e3,
            grid_phase_err: 0.0,
        };
        // Huge cancellation between `range_dot_t = +1e12` and `(depth - prev_z) * tz = -1e12`
        // keeps `f0, f1` small while P1's per-depth projection suffers 1e-4 rounding error.
        let plan = super::range_fast_field_plan(
            false,
            &depths,
            0,
            depths.len(),
            &base_state,
            &next_state,
            1.0,
            1.0,
            0.0,
            1.0 / 1000.0,
            1.0,
            0.0,
            0.0,
            100.0,
            Complex64::new(1.0, 0.0),
            0.0,
            1.0e12,
            0.0,
            1.0e3,
            sp,
        );
        assert!(
            plan.is_none(),
            "recurrence fast plan must reject huge range_dot_t/depth_delta cancellation"
        );

        // Near-overflow fraction (`f0 > f64::MAX / 2`) must be rejected so P1's
        // `projection / segment_length` cannot overflow to `±Inf` while fast stays finite.
        // Set `delta_time = 0` so `frac_phase_span == 0` and ONLY the `max_abs_f` guard
        // rejects the window (verified by guard-removal mutation testing).
        let overflow_prev = RayState {
            position_m: [0.0, 0.0],
            ..base_state
        };
        let overflow_curr = RayState {
            position_m: [1.0e-309, 0.95],
            ..base_state
        };
        let overflow_plan = super::range_fast_field_plan(
            true,
            &[f64::from_bits(0x7fee_6666_6666_6666)],
            0,
            1,
            &overflow_prev,
            &overflow_curr,
            1.0,
            1.0 / 0.95,
            0.0,
            1.0 / 1000.0,
            1.0,
            0.0,
            0.0,
            100.0,
            Complex64::new(0.0, 0.0),
            0.0,
            0.0,
            0.0,
            1.0e3,
            sp,
        );
        assert!(
            overflow_plan.is_none(),
            "fast plan must reject near-overflow fraction where P1 division overflows"
        );
        // Same inputs with `f0 = 0.45 * f64::MAX / 0.95 < 0.5 * f64::MAX` must pass,
        // proving the `max_abs_f > 0.5 * f64::MAX` guard is what rejects `overflow_plan`.
        let below_overflow_plan = super::range_fast_field_plan(
            true,
            &[0.45 * f64::MAX],
            0,
            1,
            &overflow_prev,
            &overflow_curr,
            1.0,
            1.0 / 0.95,
            0.0,
            1.0 / 1000.0,
            1.0,
            0.0,
            0.0,
            100.0,
            Complex64::new(0.0, 0.0),
            0.0,
            0.0,
            0.0,
            1.0e3,
            sp,
        );
        assert!(
            below_overflow_plan.is_some(),
            "identical inputs below `0.5 * f64::MAX` must succeed so the overflow guard stays discriminative"
        );

        // Lossy segments (`travel_time_s.im != 0`) route directly to exact P1.
        let lossy_prev = RayState {
            position_m: [0.0, 0.0],
            travel_time_s: Complex64::new(0.1, -1.0e-4),
            ..base_state
        };
        let lossy_curr = RayState {
            position_m: [10.0, 0.0],
            travel_time_s: Complex64::new(0.2, -1.0e-4),
            ..base_state
        };
        let lossy_plan = super::range_fast_field_plan(
            false,
            &depths,
            0,
            depths.len(),
            &lossy_prev,
            &lossy_curr,
            0.0,
            0.1,
            0.0,
            1.0 / 1000.0,
            1.0,
            0.0,
            0.0,
            100.0,
            Complex64::new(0.1, 0.0),
            0.0,
            5.0,
            0.0,
            1.0e3,
            sp,
        );
        assert!(
            lossy_plan.is_none(),
            "fast plan must reject lossy segments and route them to exact P1"
        );

        // Exact TwoSum captures non-zero rounding remainder on cross-sign large steps.
        let g = super::detect_uniform_depth_grid(&[-1.0e16, 1.0, 1.0e16 + 2.0])
            .expect("nearly-uniform cross-sign grid");
        assert!(
            g.max_step_err >= 1.0,
            "TwoSum must capture rounding remainder of `1.0 - (-1e16)`, got {g:?}"
        );
    }

    #[test]
    fn seek_and_advance_range_index_match_partition_point() {
        let arrays: Vec<Vec<f64>> = vec![
            vec![],
            vec![0.0],
            vec![0.0, 0.0, 1.0, 1.0, 5.0],
            (0..8).map(f64::from).collect(),
            (0..17).map(f64::from).collect(),
            (0..65).map(|i| f64::from(i) * 0.5).collect(),
        ];
        for ranges in &arrays {
            let mut targets = vec![
                -1.0, 0.0, 0.25, 0.5, 1.0, 6.5, 7.0, 7.5, 8.0, 15.5, 16.0, 32.0, 100.0,
            ];
            targets.extend(ranges.iter().copied());
            for &target in &targets {
                let expected = ranges.partition_point(|&r| r < target);
                for start in 0..=ranges.len() {
                    let mut idx = start;
                    super::seek_range_index(ranges, &mut idx, target);
                    assert_eq!(
                        idx,
                        expected,
                        "seek_range_index(len={}, start={start}, target={target})",
                        ranges.len()
                    );
                    if start <= expected {
                        let mut adv = start;
                        super::advance_range_index(ranges, &mut adv, target);
                        assert_eq!(
                            adv,
                            expected,
                            "advance_range_index(len={}, start={start}, target={target})",
                            ranges.len()
                        );
                    }
                }
            }
        }
    }
}
