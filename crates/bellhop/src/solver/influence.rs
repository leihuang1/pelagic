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

/// Monomorphized sink for Cartesian geometric influence loops so each run kind
/// and Apply/Record mode gets a branch-free inner loop with dead fields
/// (such as `atan2` receiver angles in field runs) statically eliminated.
trait InfluenceSink {
    const NEEDS_RECEIVER_ANGLE: bool;
    const NEEDS_INCOHERENT: bool;
    const IS_EIGENRAYS: bool;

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
}

struct ApplyField<'a, const COHERENT: bool> {
    pressure: &'a mut [Complex32],
    cancel: Option<&'a AtomicBool>,
}

impl<const COHERENT: bool> InfluenceSink for ApplyField<'_, COHERENT> {
    const NEEDS_RECEIVER_ANGLE: bool = false;
    const NEEDS_INCOHERENT: bool = !COHERENT;
    const IS_EIGENRAYS: bool = false;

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

trait CartesianKernel {
    fn run<S: InfluenceSink>(
        case: &Case,
        states: &[RayState],
        launch_angle_radians: f64,
        angular_spacing_radians: f64,
        sorted: bool,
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
        sink: &mut S,
    ) -> Result<(), &'static str> {
        geo_hat_cartesian_with(
            case,
            states,
            launch_angle_radians,
            angular_spacing_radians,
            sorted,
            sink,
        )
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
        sink: &mut S,
    ) -> Result<(), &'static str> {
        geo_gaussian_cartesian_with(
            case,
            states,
            launch_angle_radians,
            angular_spacing_radians,
            sorted,
            sink,
        )
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn dispatch_cartesian<K: CartesianKernel>(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    sorted: bool,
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
                &mut ApplyField::<true> { pressure, cancel },
            ),
            InfluenceTarget::Field(pressure) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                &mut ApplyField::<false> { pressure, cancel },
            ),
            InfluenceTarget::Arrivals(receivers) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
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
                &mut RecordField::<true>(FieldRunWriter::new(runs, values, *limit, full, cancel)),
            ),
            Effects::Field { runs, values, .. } => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                &mut RecordField::<false>(FieldRunWriter::new(runs, values, *limit, full, cancel)),
            ),
            Effects::Arrivals(candidates) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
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

#[allow(clippy::too_many_arguments)]
pub(super) fn geo_hat_cartesian(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    sorted: bool,
    cancel: Option<&AtomicBool>,
    recorder: &mut Recorder<'_, '_>,
) -> Result<(), &'static str> {
    dispatch_cartesian::<GeoHatCartesian>(
        case,
        states,
        launch_angle_radians,
        angular_spacing_radians,
        sorted,
        cancel,
        recorder,
    )
}

#[derive(Clone, Copy)]
struct HatSegment {
    segment_length: f64,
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

impl HatSegment {
    #[inline(always)]
    #[allow(clippy::too_many_arguments, clippy::inline_always)]
    fn accumulate_receiver<S: InfluenceSink>(
        &self,
        sink: &mut S,
        cell_index: usize,
        receiver_depth: f64,
        state_index: usize,
        previous: RayState,
        current: RayState,
        range_dot_t: f64,
        range_dot_n: f64,
        q0: f64,
        ratio: f64,
        q_old_pos: bool,
        q_old_neg: bool,
        launch_angle_degrees: f64,
        receiver_angle_degrees: &mut Option<f64>,
        frequency_hz: f64,
        angular_frequency: f64,
    ) -> Result<(), &'static str> {
        let depth_delta = receiver_depth - previous.position_m[1];
        let fraction = (range_dot_t + depth_delta * self.tangent[1]) / self.segment_length;
        let normal_distance = (range_dot_n + depth_delta * self.normal[1]).abs();
        let interpolated_q = previous.q[0] + fraction * self.delta_q;
        let radius = (interpolated_q / q0).abs();
        if normal_distance >= radius {
            return Ok(());
        }
        if S::IS_EIGENRAYS {
            return sink.record_hit(
                cell_index,
                state_index,
                0.0,
                0.0,
                Complex64::new(0.0, 0.0),
                launch_angle_degrees,
                0.0,
                current.top_bounces,
                current.bottom_bounces,
                0.0,
                frequency_hz,
                angular_frequency,
            );
        }
        let delay = previous.travel_time_s + fraction * self.delta_time;
        let constant =
            ratio * (current.speed_mps / interpolated_q.abs()).sqrt() * current.amplitude;
        let hat_weight = (radius - normal_distance) / radius;
        let amplitude = constant * hat_weight;
        let mut phase = self.base_phase;
        if (q_old_pos && interpolated_q <= 0.0) || (q_old_neg && interpolated_q >= 0.0) {
            phase += PI / 2.0;
        }
        let receiver_angle = if S::NEEDS_RECEIVER_ANGLE {
            *receiver_angle_degrees.get_or_insert_with(|| segment_angle_degrees(self.tangent))
        } else {
            0.0
        };
        let incoherent = if S::NEEDS_INCOHERENT {
            constant.powi(2) * hat_weight
        } else {
            0.0
        };
        sink.record_hit(
            cell_index,
            state_index,
            amplitude,
            phase,
            delay,
            launch_angle_degrees,
            receiver_angle,
            current.top_bounces,
            current.bottom_bounces,
            incoherent,
            frequency_hz,
            angular_frequency,
        )
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn geo_hat_cartesian_with<S: InfluenceSink>(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    sorted: bool,
    sink: &mut S,
) -> Result<(), &'static str> {
    if states.len() < 2 {
        return Ok(());
    }
    let positions = &case.environment.positions;
    let ranges = &positions.receiver_ranges_m;
    let depths = &positions.receiver_depths_m;
    let rectilinear = case.environment.run.receiver_grid == ReceiverGrid::Rectilinear;
    let depth_count = if rectilinear { depths.len() } else { 1 };
    let frequency_hz = case.environment.frequency_hz;
    let angular_frequency = 2.0 * PI * frequency_hz;
    let q0 = states[0].speed_mps / angular_spacing_radians;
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

    for state_index in 1..states.len() {
        let previous = states[state_index - 1];
        let current = states[state_index];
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
                let geom = *segment_geom.get_or_insert_with(|| {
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
                    HatSegment {
                        segment_length,
                        tangent,
                        normal,
                        delta_q,
                        delta_time,
                        minimum_depth,
                        maximum_depth,
                        window_start: window.start,
                        window_end: window.end,
                        base_phase,
                    }
                });

                let base_cell = receiver_index * depth_count;
                let range_delta = receiver_range - previous.position_m[0];
                let range_dot_t = range_delta * geom.tangent[0];
                let range_dot_n = range_delta * geom.normal[0];
                let q_old_pos = q_old > 0.0;
                let q_old_neg = q_old < 0.0;

                if sorted {
                    for (offset, &receiver_depth) in depths[geom.window_start..geom.window_end]
                        .iter()
                        .enumerate()
                    {
                        geom.accumulate_receiver(
                            sink,
                            base_cell + geom.window_start + offset,
                            receiver_depth,
                            state_index,
                            previous,
                            current,
                            range_dot_t,
                            range_dot_n,
                            q0,
                            ratio,
                            q_old_pos,
                            q_old_neg,
                            launch_angle_degrees,
                            &mut receiver_angle_degrees,
                            frequency_hz,
                            angular_frequency,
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
                        geom.accumulate_receiver(
                            sink,
                            base_cell + depth_index,
                            receiver_depth,
                            state_index,
                            previous,
                            current,
                            range_dot_t,
                            range_dot_n,
                            q0,
                            ratio,
                            q_old_pos,
                            q_old_neg,
                            launch_angle_degrees,
                            &mut receiver_angle_degrees,
                            frequency_hz,
                            angular_frequency,
                        )?;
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
    cancel: Option<&AtomicBool>,
    recorder: &mut Recorder<'_, '_>,
) -> Result<(), &'static str> {
    dispatch_cartesian::<GeoGaussianCartesian>(
        case,
        states,
        launch_angle_radians,
        angular_spacing_radians,
        sorted,
        cancel,
        recorder,
    )
}

#[derive(Clone, Copy)]
struct GaussianSegment {
    segment_length: f64,
    tangent: [f64; 2],
    normal: [f64; 2],
    delta_q: f64,
    delta_time: Complex64,
    diffraction_floor: f64,
    minimum_depth: f64,
    maximum_depth: f64,
    window_start: usize,
    window_end: usize,
    base_phase: f64,
}

impl GaussianSegment {
    #[inline(always)]
    #[allow(clippy::too_many_arguments, clippy::inline_always)]
    fn accumulate_receiver<S: InfluenceSink>(
        &self,
        sink: &mut S,
        cell_index: usize,
        receiver_depth: f64,
        state_index: usize,
        previous: RayState,
        current: RayState,
        range_dot_t: f64,
        range_dot_n: f64,
        q0: f64,
        sqrt_two_pi: f64,
        ratio: f64,
        q_old_pos: bool,
        q_old_neg: bool,
        launch_angle_degrees: f64,
        receiver_angle_degrees: &mut Option<f64>,
        frequency_hz: f64,
        angular_frequency: f64,
    ) -> Result<(), &'static str> {
        let depth_delta = receiver_depth - previous.position_m[1];
        let fraction = (range_dot_t + depth_delta * self.tangent[1]) / self.segment_length;
        let normal_distance = (range_dot_n + depth_delta * self.normal[1]).abs();
        let interpolated_q = previous.q[0] + fraction * self.delta_q;
        let mut sigma = (interpolated_q / q0).abs();
        sigma = sigma.max(self.diffraction_floor);
        if normal_distance >= 4.0 * sigma {
            return Ok(());
        }
        if S::IS_EIGENRAYS {
            return sink.record_hit(
                cell_index,
                state_index,
                0.0,
                0.0,
                Complex64::new(0.0, 0.0),
                launch_angle_degrees,
                0.0,
                current.top_bounces,
                current.bottom_bounces,
                0.0,
                frequency_hz,
                angular_frequency,
            );
        }
        let spreading = (q0 / interpolated_q).abs();
        let delay = previous.travel_time_s + fraction * self.delta_time;
        let constant =
            ratio * (current.speed_mps / interpolated_q.abs()).sqrt() * current.amplitude;
        let gaussian_weight =
            (-0.5 * (normal_distance / sigma).powi(2)).exp() / (sigma * spreading);
        let amplitude = constant * gaussian_weight;
        let mut phase = self.base_phase;
        if (q_old_pos && interpolated_q <= 0.0) || (q_old_neg && interpolated_q >= 0.0) {
            phase += PI / 2.0;
        }
        let receiver_angle = if S::NEEDS_RECEIVER_ANGLE {
            *receiver_angle_degrees.get_or_insert_with(|| segment_angle_degrees(self.tangent))
        } else {
            0.0
        };
        let incoherent = if S::NEEDS_INCOHERENT {
            sqrt_two_pi * constant.powi(2) * gaussian_weight
        } else {
            0.0
        };
        sink.record_hit(
            cell_index,
            state_index,
            amplitude,
            phase,
            delay,
            launch_angle_degrees,
            receiver_angle,
            current.top_bounces,
            current.bottom_bounces,
            incoherent,
            frequency_hz,
            angular_frequency,
        )
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn geo_gaussian_cartesian_with<S: InfluenceSink>(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    sorted: bool,
    sink: &mut S,
) -> Result<(), &'static str> {
    if states.len() < 2 {
        return Ok(());
    }
    let positions = &case.environment.positions;
    let ranges = &positions.receiver_ranges_m;
    let depths = &positions.receiver_depths_m;
    let rectilinear = case.environment.run.receiver_grid == ReceiverGrid::Rectilinear;
    let depth_count = if rectilinear { depths.len() } else { 1 };
    let frequency_hz = case.environment.frequency_hz;
    let angular_frequency = 2.0 * PI * frequency_hz;
    let q0 = states[0].speed_mps / angular_spacing_radians;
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

    for state_index in 1..states.len() {
        let previous = states[state_index - 1];
        let current = states[state_index];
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
                let geom = *segment_geom.get_or_insert_with(|| {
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
                    GaussianSegment {
                        segment_length,
                        tangent,
                        normal,
                        delta_q,
                        delta_time,
                        diffraction_floor,
                        minimum_depth,
                        maximum_depth,
                        window_start: window.start,
                        window_end: window.end,
                        base_phase,
                    }
                });

                let base_cell = receiver_index * depth_count;
                let range_delta = receiver_range - previous.position_m[0];
                let range_dot_t = range_delta * geom.tangent[0];
                let range_dot_n = range_delta * geom.normal[0];
                let q_old_pos = q_old > 0.0;
                let q_old_neg = q_old < 0.0;

                if sorted {
                    for (offset, &receiver_depth) in depths[geom.window_start..geom.window_end]
                        .iter()
                        .enumerate()
                    {
                        geom.accumulate_receiver(
                            sink,
                            base_cell + geom.window_start + offset,
                            receiver_depth,
                            state_index,
                            previous,
                            current,
                            range_dot_t,
                            range_dot_n,
                            q0,
                            sqrt_two_pi,
                            ratio,
                            q_old_pos,
                            q_old_neg,
                            launch_angle_degrees,
                            &mut receiver_angle_degrees,
                            frequency_hz,
                            angular_frequency,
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
                        geom.accumulate_receiver(
                            sink,
                            base_cell + depth_index,
                            receiver_depth,
                            state_index,
                            previous,
                            current,
                            range_dot_t,
                            range_dot_n,
                            q0,
                            sqrt_two_pi,
                            ratio,
                            q_old_pos,
                            q_old_neg,
                            launch_angle_degrees,
                            &mut receiver_angle_degrees,
                            frequency_hz,
                            angular_frequency,
                        )?;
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
}
