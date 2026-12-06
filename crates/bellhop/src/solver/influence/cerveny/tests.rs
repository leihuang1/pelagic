use super::*;
use crate::model::{BeamFamily, CervenyOptions, CurvatureCondition};
use crate::solver::influence::{InfluenceCounts, InfluenceLimits, InfluenceTarget};
use num_complex::Complex32;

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
        include_bytes!("../../../../../../examples/cases/bellhop/field-g/field-g.json");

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
        let normal_depth: Vec<f64> = states.iter().map(|s| -s.tangent[0] * s.speed_mps).collect();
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
                            (receiver_depth - (2.0 * top_depth - states[state_index].position_m[1]))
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
                    let range_b =
                        states[state_index].position_m[0] + normal_b * normal_range[state_index];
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
        definition.environment.positions.receiver_ranges_m = vec![50.0, 150.0, 250.0, 350.0, 450.0];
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
