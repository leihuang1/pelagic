use super::fast_plan::detect_uniform_depth_grid;
use super::testing::{
    read_fast_path_telemetry, reset_fast_path_telemetry, with_forced_exact_cartesian,
};
use super::{Complex32, Complex64, RayState, Recorder, geo_cartesian};
use crate::model::BeamFamily;
use crate::solver::influence::{Effects, InfluenceCounts, InfluenceLimits, InfluenceTarget, apply};

#[test]
#[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
fn cartesian_matches_independent_reference_and_apply_record_is_bit_identical() {
    use crate::Case;
    use crate::model::{RunKind, SourceGeometry};
    use std::f64::consts::PI;

    const CASE_JSON: &[u8] =
        include_bytes!("../../../../../../examples/cases/bellhop/field-g/field-g.json");

    #[derive(Default)]
    struct CoverageStats {
        total_hits: usize,
        mid_window_sign_flips: usize,
    }

    // Independent scalar formulas: no production geometry, weighting or phase recurrence.
    let reference = |case: &Case,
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
                (f64::from(0.2_f32) * frequency_hz * current.travel_time_s.re).min(PI * wavelength);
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
                        let weight =
                            (-0.5 * (normal_distance / sigma).powi(2)).exp() / (sigma * spreading);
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
        // Four-segment ray exercising every Cartesian recurrence path on the same uniform grid:
        // - Seg 1 (`[0,200]->[180,260]`, `q: 1.5M -> 1.2M`, `r = 30`): wide far-field
        //   `q > 0` segment so both Hat and Gaussian have enough consecutive hits to
        //   cross the 64-step phase re-anchor boundary on the production fast path.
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

    // Half-metre spacing gives segment 2 an uninterrupted 66+ hit near-field run.
    let depths: Vec<f64> = (0..=1200).map(|i| 0.5 * f64::from(i)).collect();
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
        for (label, coherent, angular_spacing, t_im0, t_im1, t_re_scale, require_rich_coverage) in
            scenarios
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
            definition.environment.positions.receiver_ranges_m = vec![30.0, 220.0, 350.0, 450.0];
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
                geo_cartesian(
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
                geo_cartesian(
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
                field
            };

            reset_fast_path_telemetry();
            let direct_apply = run_apply();
            let telemetry = read_fast_path_telemetry();
            let (recorded_apply, fast_runs, fast_values) = run_record();
            let (_, exact_runs, exact_values) = with_forced_exact_cartesian(run_record);
            let (expected, coverage) = reference(&case, &states, 0.3, angular_spacing, coherent);

            // Prove directly from production telemetry that the fast path actually
            // certified and wrote hits (not merely entered before falling back),
            // and exercised recurrence, 64-step re-anchor, caustic rotation steps,
            // and Gaussian near/far-field branches.
            if require_rich_coverage {
                assert!(
                    coverage.mid_window_sign_flips >= 1,
                    "{beam_family:?}/{label}: expected mid-window caustic sign flip"
                );
                if coherent && super::CERTIFIED_LIBM_TARGET {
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
                                && telemetry.fast_near_field_hits >= 66
                                && telemetry.gauss_recurrence_steps >= 64
                                && telemetry.gauss_reanchors_after_interval >= 1,
                            "{beam_family:?}/{label}: expected far hits and a periodic near-field Gaussian anchor, got {telemetry:?}"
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
                fast_runs, exact_runs,
                "raw FieldRun layout mismatch for {beam_family:?}/{label}"
            );
            assert_eq!(
                fast_values.len(),
                exact_values.len(),
                "raw hit count mismatch for {beam_family:?}/{label}"
            );
            for (hit, (a, e)) in fast_values.iter().zip(&exact_values).enumerate() {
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
                    "certified-f32 recurrence vs independent reference mismatch at cell {cell} for {beam_family:?}/{label}: got={a:?} ref={e:?}"
                );
            }
        }
    }
}

#[test]
fn gaussian_far_hits_keep_the_phase_only_tolerance_in_far_and_mixed_windows() {
    use crate::model::RunKind;
    use serde_json::json;

    for (depth, mixed, amplitude) in [
        (10_000_000.0, false, 1.0),
        (262_144.0, true, 1.0),
        (262_144.0, true, 1.0e-26),
    ] {
        let depths: Vec<_> = (0..=128).map(|i| depth + f64::from(i) / 32.0).collect();
        let grid = detect_uniform_depth_grid(&depths).unwrap();
        let bottom = depth + 10.0;
        let doc = json!({"pelagic":2,"model":"bellhop","title":"Gaussian width crossing",
            "frequency":1.0,"interpolation":"c_linear","surface":"vacuum","bottom":"rigid",
            "media":[{"to":bottom,"ssp":[[0,1500],[bottom,1500]],"mesh":2}],
            "source":{"depth":[depth]},"receivers":{"depth":depths,"range":[1.5]},
            "bellhop":{"run":"coherent","beam":"geometric_gaussian_cartesian","angles":[0,57],
            "step":5,"box":{"depth":bottom,"range":10}}});
        let case = crate::json::load_case_document(&serde_json::to_vec(&doc).unwrap())
            .unwrap()
            .value;
        // The 3-4-5 segment has constant phase. |sin| ~ 0.001 makes the imaginary
        // f32 bin ~1e-10 * amplitude: wider than the far tolerance, narrower than
        // the mixed window's ~1e-9 near tolerance. Passing the latter to far hits
        // bails after two cells, before reaching the width crossing at depth + 2.
        let p = RayState {
            position_m: [0.0, depth],
            tangent: [0.6 / 1500.0, 0.8 / 1500.0],
            p: [1.0, 0.0],
            q: [2000.0, 0.0],
            speed_mps: 1500.0,
            amplitude,
            phase_radians: 0.001,
            travel_time_s: Complex64::new(5.0, 0.0),
            top_bounces: 0,
            bottom_bounces: 0,
        };
        let states = [
            p,
            RayState {
                position_m: [3.0, depth + 4.0],
                q: [if mixed { 1000.0 } else { 2000.0 }, 0.0],
                ..p
            },
        ];
        let record = || {
            let mut effects = Effects::new(RunKind::Coherent);
            let mut recorder = Recorder::Record {
                effects: &mut effects,
                limit: usize::MAX,
                full: false,
            };
            geo_cartesian(
                &case,
                &states,
                0.0,
                1.0,
                true,
                Some(grid),
                None,
                &mut recorder,
            )
            .unwrap();
            let Effects::Field { values, .. } = effects else {
                unreachable!()
            };
            values
                .into_iter()
                .map(|v| (v.re.to_bits(), v.im.to_bits()))
                .collect::<Vec<_>>()
        };
        reset_fast_path_telemetry();
        let bits = record();
        let t = read_fast_path_telemetry();
        assert_eq!(bits.len(), depths.len());
        assert_eq!(bits, with_forced_exact_cartesian(record));
        if super::CERTIFIED_LIBM_TARGET {
            if amplitude < 1.0 {
                // Only the wider near tolerance passes the squared 1e-42 guard.
                // Admitting this mixed window with it invalidates the far certificate.
                assert_eq!(t.fast_plan_attempts, 1);
                assert_eq!(t.fast_far_field_hits, 0, "{t:?}");
                continue;
            }
            assert!(
                t.certified_field_hits >= 50 && t.fast_far_field_hits >= 50,
                "{t:?}"
            );
            assert_eq!(t.gauss_recurrence_steps > 0, mixed, "{t:?}");
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn projection_division_overflow_matches_exact() {
    use crate::model::{RunKind, SourceGeometry};
    // `z * (1 / L) == f64::MAX`
    // (finite) while the exact path's `z / L == +Inf` turns `Inf * 0.0` into `NaN`. recurrence must
    // never return a finite certified value or false miss when reference produces `NaN`.
    let doc = include_bytes!("../../../../../../examples/cases/bellhop/field-g/field-g.json");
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
                geo_cartesian(&case, &states, 0.0, 1.0, true, None, None, &mut recorder).unwrap();
                match effects {
                    Effects::Field { values, .. } => values,
                    _ => unreachable!(),
                }
            };
            let fast = run_raw();
            let exact = with_forced_exact_cartesian(run_raw);
            assert_eq!(fast.len(), exact.len(), "{beam_family:?}/{kind:?}");
            assert!(
                exact.iter().any(|v| v.re.is_nan()),
                "expected reference NaN for {beam_family:?}/{kind:?}, got {exact:?}"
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
fn controlled_exact_destructive_null_matches_reference_across_platforms() {
    use crate::model::RunKind;
    // Platform-independent controlled exact destructive-interference null:
    // two identical rays with opposite amplitudes (+1, -1) cancel to exact zero
    // across every libm platform while exercising certified fast-path writes.
    let doc = include_bytes!("../../../../../../examples/cases/bellhop/field-g/field-g.json");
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
    let grid = detect_uniform_depth_grid(&depths);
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
                geo_cartesian(&case, states, 0.0, 0.05, true, grid, None, &mut recorder).unwrap();
            }
            field
        };
        reset_fast_path_telemetry();
        let fast = run_two();
        let tel = read_fast_path_telemetry();
        let exact = with_forced_exact_cartesian(run_two);
        assert_eq!(
            tel.certified_field_hits >= 10,
            super::CERTIFIED_LIBM_TARGET,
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
