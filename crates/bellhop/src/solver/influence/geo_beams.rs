use super::{
    ArrivalCandidate, Case, Complex64, PI, RayState, ReceiverGrid, Recorder, SourceGeometry,
    crosses_caustic, crosses_simple_caustic, record, record_raw_field, spacing,
    uniform_receiver_index,
};

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(in crate::solver) fn geo_hat_ray_centered(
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
pub(in crate::solver) fn simple_gaussian(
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
