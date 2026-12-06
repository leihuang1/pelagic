//! Influence kernels and the ordered effects of one traced ray.
mod cartesian;
mod cerveny;
mod geo_beams;
#[cfg(test)]
mod tests;

pub(super) use cartesian::fast_plan::{UniformDepthGrid, detect_uniform_depth_grid};
#[cfg(test)]
pub(super) use cartesian::testing::{
    read_fast_path_telemetry, reset_fast_path_telemetry, with_forced_exact_p1,
};
pub(super) use cartesian::{geo_gaussian_cartesian, geo_hat_cartesian};
pub(super) use cerveny::{cerveny_cartesian, cerveny_ray_centered};
pub(super) use geo_beams::{geo_hat_ray_centered, simple_gaussian};

use std::f64::consts::PI;

use num_complex::{Complex32, Complex64};

use crate::Case;
use crate::model::{BeamFamily, ReceiverGrid, RunKind, SourceGeometry};

use super::integrator::RayState;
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
