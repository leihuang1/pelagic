use super::{
    Case, Complex64, PI, RayState, ReceiverGrid, Recorder, RunKind, SourceGeometry, dot,
    record_raw_field, spacing, uniform_receiver_index,
};
use crate::model::{BeamComponent, BeamWidth};
use crate::solver::ssp::{SegmentState, SoundSpeedModel};
#[cfg(test)]
mod tests;

#[allow(
    clippy::cast_sign_loss,
    clippy::needless_range_loop,
    clippy::too_many_arguments,
    clippy::too_many_lines
)]
pub(in crate::solver) fn cerveny_cartesian(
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
pub(in crate::solver) fn cerveny_ray_centered(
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
