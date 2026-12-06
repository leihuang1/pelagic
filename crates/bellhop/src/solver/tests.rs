use super::*;
use influence::CERTIFIED_LIBM_TARGET;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

fn fixtures() -> Vec<(PathBuf, Case)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut paths: Vec<PathBuf> = [root.clone(), root.join("golden")]
        .iter()
        .flat_map(|directory| std::fs::read_dir(directory).unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "env"))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let case = crate::legacy::load_case(&path).unwrap().value;
            (path, case)
        })
        .collect()
}

/// Small ray records make workers give up rays for the calling thread to
/// apply; outcomes, failures included, must not change.
#[test]
fn record_sizes_never_change_outcomes() {
    let default = SimulationLimits::default();
    let points = SimulationLimits {
        max_total_ray_points: 4_000,
        ..default
    };
    let arrivals = SimulationLimits {
        max_total_arrivals: 30,
        ..default
    };
    let eigenrays = SimulationLimits {
        max_eigenrays: 3,
        ..default
    };
    for (path, case) in fixtures() {
        let mut variants = vec![default, points];
        match case.environment.run.kind {
            RunKind::Arrivals => variants.push(arrivals),
            RunKind::Eigenrays => variants.push(eigenrays),
            _ => {}
        }
        for limits in variants {
            let expected = format!("{:?}", run_inner(&case, limits, RAY_RECORD_BYTES));
            for ray_record_bytes in [1, 4096] {
                for threads in [1, 4] {
                    let actual = crate::parallelism::with_threads(
                        NonZeroUsize::new(threads).unwrap(),
                        || format!("{:?}", run_inner(&case, limits, ray_record_bytes)),
                    );
                    assert!(
                        actual == expected,
                        "{} differs with {threads} threads, {ray_record_bytes}-byte ray records and {limits:?}",
                        path.display(),
                    );
                }
            }
        }
    }
}

/// A valid cubic-spline case whose interpolated
/// sound speed goes negative can invert the depth window bounds; slicing
/// must treat an inverted window as empty instead of panicking.
#[test]
fn negative_spline_sound_speed_inverted_depth_window_returns_empty_arrivals() {
    const CASE_JSON: &[u8] =
        include_bytes!("../../../../examples/cases/bellhop/field-g/field-g.json");

    let loaded = crate::json::load_case_document(CASE_JSON).unwrap();
    let mut definition = loaded.value.into_definition();
    definition.environment.frequency_hz = 1.0e-100;
    definition.environment.top_options.interpolation = SspInterpolation::CubicSpline;
    definition.environment.top_options.development_options = true;
    definition.environment.run.kind = RunKind::Arrivals;
    definition.environment.run.arrival_encoding = Some(crate::model::LegacyArrivalEncoding::Ascii);
    definition.environment.run.beam_family = Some(BeamFamily::GeometricGaussianCartesian);
    let template = definition.environment.sound_speed.points[0].clone();
    definition.environment.sound_speed.top_depth_m = 0.0;
    definition.environment.sound_speed.bottom_depth_m = 3.0;
    definition.environment.sound_speed.points = [
        (0.0, 1.0e-100),
        (1.0, 1.0e-100),
        (2.0, 1.0e-100),
        (3.0, 1.0e-98),
    ]
    .into_iter()
    .map(|(depth_m, speed)| {
        let mut point = template.clone();
        point.depth_m = depth_m;
        point.compressional_speed_mps = speed;
        point
    })
    .collect();
    definition.environment.positions.source_depths_m = vec![1.5];
    definition.environment.positions.receiver_depths_m = vec![1.5];
    definition.environment.positions.receiver_ranges_m = vec![5.0e-231];
    definition.environment.trace.step_m = 1.0e-230;
    definition.environment.trace.max_depth_m = 10.0;
    definition.environment.trace.max_range_m = 1.0;
    definition.environment.trace.launch_angles_degrees = vec![0.0, 1.0e230];
    definition.environment.trace.selected_launch_angle = Some(1);

    let case = Case::from_definition(definition).unwrap().value;
    for threads in [1, 4] {
        let result = crate::parallelism::with_threads(NonZeroUsize::new(threads).unwrap(), || {
            run(&case, SimulationLimits::default())
        })
        .unwrap();
        assert_eq!(result.arrival_sources.len(), 1);
        assert!(
            result.arrival_sources[0]
                .receivers
                .iter()
                .all(|receiver| receiver.arrivals.is_empty()),
            "expected empty arrivals with {threads} threads"
        );
    }
}

/// When step reduction underflows `step_m` and
/// `full_step` to `+0.0`, `0.0 / 0.0` must still yield `NaN` (`BH0302`)
/// rather than taking the `step_m == full_step` fast path as weight `1.0`.
#[test]
fn subnormal_step_underflow_returns_bh0302() {
    const CASE_JSON: &[u8] =
        include_bytes!("../../../../examples/cases/bellhop/field-g/field-g.json");

    let loaded = crate::json::load_case_document(CASE_JSON).unwrap();
    let mut definition = loaded.value.into_definition();
    definition.environment.run.kind = RunKind::Rays;
    definition.environment.run.beam_family = None;
    definition.environment.top_options.interpolation = SspInterpolation::CLinear;
    let template = definition.environment.sound_speed.points[0].clone();
    definition.environment.sound_speed.top_depth_m = 0.0;
    definition.environment.sound_speed.bottom_depth_m = 100.0;
    definition.environment.sound_speed.points = [(0.0, 1500.0), (100.0, 1500.0)]
        .into_iter()
        .map(|(depth_m, speed)| {
            let mut point = template.clone();
            point.depth_m = depth_m;
            point.compressional_speed_mps = speed;
            point
        })
        .collect();
    definition.environment.positions.source_depths_m = vec![50.0];
    definition.environment.positions.receiver_depths_m = vec![50.0];
    definition.environment.positions.receiver_ranges_m = vec![10.0];
    let tiny = f64::from_bits(2);
    definition.environment.trace.step_m = tiny;
    definition.environment.trace.max_range_m = tiny;
    definition.environment.trace.max_depth_m = 100.0;
    definition.environment.trace.launch_angles_degrees = vec![0.0];
    definition.environment.trace.selected_launch_angle = None;

    let case = Case::from_definition(definition).unwrap().value;
    let limits = SimulationLimits {
        max_steps_per_ray: 4,
        ..SimulationLimits::default()
    };
    let report = run(&case, limits).unwrap_err();
    assert!(
        report
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code == "BH0302"),
        "expected BH0302 diagnostic, got {report:?}"
    );
}

#[allow(clippy::too_many_arguments)]
fn make_isovelocity_case(
    kind: RunKind,
    beam_family: BeamFamily,
    source_geometry: crate::model::SourceGeometry,
    frequency_hz: f64,
    top_depth_m: f64,
    bottom_depth_m: f64,
    source_depth_m: f64,
    receiver_depths_m: Vec<f64>,
    receiver_ranges_m: Vec<f64>,
    launch_angles_degrees: Vec<f64>,
    selected_launch_angle: Option<usize>,
    step_m: f64,
    max_depth_m: f64,
    max_range_m: f64,
    beam_pattern_amplitude: Option<f64>,
) -> Case {
    const CASE_JSON: &[u8] =
        include_bytes!("../../../../examples/cases/bellhop/field-g/field-g.json");

    let loaded = crate::json::load_case_document(CASE_JSON).unwrap();
    let mut definition = loaded.value.into_definition();
    definition.environment.frequency_hz = frequency_hz;
    definition.environment.top_options.interpolation = SspInterpolation::CLinear;
    definition.environment.top_options.development_options = selected_launch_angle.is_some();
    definition.environment.run.kind = kind;
    definition.environment.run.beam_family = Some(beam_family);
    definition.environment.run.source_geometry = source_geometry;
    let template = definition.environment.sound_speed.points[0].clone();
    definition.environment.sound_speed.top_depth_m = top_depth_m;
    definition.environment.sound_speed.bottom_depth_m = bottom_depth_m;
    definition.environment.sound_speed.points = [(top_depth_m, 1500.0), (bottom_depth_m, 1500.0)]
        .into_iter()
        .map(|(depth_m, speed)| {
            let mut point = template.clone();
            point.depth_m = depth_m;
            point.compressional_speed_mps = speed;
            point
        })
        .collect();
    definition.environment.positions.source_depths_m = vec![source_depth_m];
    definition.environment.positions.receiver_depths_m = receiver_depths_m;
    definition.environment.positions.receiver_ranges_m = receiver_ranges_m;
    definition.environment.trace.launch_angles_degrees = launch_angles_degrees;
    definition.environment.trace.selected_launch_angle = selected_launch_angle;
    definition.environment.trace.step_m = step_m;
    definition.environment.trace.max_depth_m = max_depth_m;
    definition.environment.trace.max_range_m = max_range_m;
    if let Some(amplitude) = beam_pattern_amplitude {
        definition.environment.run.has_source_beam_pattern = true;
        definition.source_beam_pattern = Some(crate::model::SourceBeamPattern {
            points: vec![
                crate::model::SourceBeamPatternPoint {
                    angle_degrees: -90.0,
                    level_db: 20.0 * amplitude.log10(),
                    amplitude,
                },
                crate::model::SourceBeamPatternPoint {
                    angle_degrees: 90.0,
                    level_db: 20.0 * amplitude.log10(),
                    amplitude,
                },
            ],
        });
    }
    Case::from_definition(definition).unwrap().value
}

/// A receiver lying exactly on the reference
/// `normal_distance == 4 * sigma` boundary must remain rejected in both
/// coherent and incoherent Gaussian runs rather than flipping to an `exp(-8)` hit.
#[test]
fn gaussian_4sigma_cutoff_preserves_reference_miss_at_boundary() {
    use crate::model::SourceGeometry;

    for kind in [RunKind::Coherent, RunKind::Incoherent] {
        // Single-depth case routes through the lean exact kernel.
        let single = make_isovelocity_case(
            kind,
            BeamFamily::GeometricGaussianCartesian,
            SourceGeometry::Point,
            10_000.0,
            0.0,
            100.0,
            1.0,
            vec![3.087_413_785_385_218],
            vec![29.9],
            vec![0.0, 1.0],
            Some(1),
            32.0,
            100.0,
            100.0,
            None,
        );
        let single_pressure = run(&single, SimulationLimits::default())
            .unwrap()
            .field_sources[0]
            .samples[0]
            .pressure;
        assert_eq!(
            single_pressure,
            num_complex::Complex32::new(0.0, 0.0),
            "expected exact zero pressure for single-depth {kind:?} at 4*sigma boundary"
        );

        // Multi-depth uniform coherent grid (`depth_count >= 12` inside the beam window)
        // enters the certified fast path and delegates the boundary cell to
        // `exact_field_cold`.
        if kind == RunKind::Coherent {
            let target = 3.087_413_785_385_218;
            let step = (target - 1.0) / 11.0;
            let mut depths: Vec<f64> = (0..12).map(|i| 1.0 + f64::from(i) * step).collect();
            depths[11] = target;
            let multi = make_isovelocity_case(
                kind,
                BeamFamily::GeometricGaussianCartesian,
                SourceGeometry::Point,
                10_000.0,
                0.0,
                100.0,
                1.0,
                depths,
                vec![29.9],
                vec![0.0, 1.0],
                Some(1),
                32.0,
                100.0,
                100.0,
                None,
            );
            influence::reset_fast_path_telemetry();
            let result = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&multi, SimulationLimits::default())
            })
            .unwrap();
            let telemetry = influence::read_fast_path_telemetry();
            assert_eq!(
                telemetry.cold_boundary_hits >= 1,
                CERTIFIED_LIBM_TARGET,
                "expected exact_field_cold to fire at 4*sigma boundary for {kind:?}, got {telemetry:?}"
            );
            let boundary_pressure = result.field_sources[0].samples[11].pressure;
            assert_eq!(
                boundary_pressure,
                num_complex::Complex32::new(0.0, 0.0),
                "expected exact zero pressure for multi-depth {kind:?} at 4*sigma boundary"
            );
        }
    }
}

/// Large-phase segments and ultra-high-frequency
/// fine grids must bypass fast fraction/recurrence and match the same-platform exact path.
#[test]
#[allow(clippy::too_many_lines)]
fn hat_large_phase_and_high_frequency_match_reference() {
    use crate::model::SourceGeometry;

    // 2a: f = 1e18 Hz, where 1 ULP in `fraction` becomes radians of phase.
    let case_large = make_isovelocity_case(
        RunKind::Coherent,
        BeamFamily::GeometricHatCartesian,
        SourceGeometry::Point,
        1.0e18,
        0.0,
        100.0,
        50.0,
        vec![49.0, 50.0, 51.0],
        vec![3.0],
        vec![0.0, 30.0],
        Some(1),
        10.0,
        100.0,
        100.0,
        None,
    );
    let expected_large = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
        influence::with_forced_exact_cartesian(|| run(&case_large, SimulationLimits::default()))
    })
    .unwrap();
    let result_large = run(&case_large, SimulationLimits::default()).unwrap();
    for (idx, (a, e)) in result_large.field_sources[0]
        .samples
        .iter()
        .zip(&expected_large.field_sources[0].samples)
        .enumerate()
    {
        assert_eq!(
            (a.pressure.re.to_bits(), a.pressure.im.to_bits()),
            (e.pressure.re.to_bits(), e.pressure.im.to_bits()),
            "large-phase cell {idx} must match the exact path: got {:?} ref {:?}",
            a.pressure,
            e.pressure
        );
    }
    assert!(
        result_large.field_sources[0].samples[1].pressure.norm() > 0.0,
        "large-phase center cell must be non-zero"
    );

    // 2b: f = 1e12 Hz on an exact uniform fine grid (dz = 2^-20 m).
    let step = 2.0_f64.powi(-20);
    let depths: Vec<f64> = (0..8).map(|j| 59.0 + f64::from(j) * step).collect();
    let case_hf = make_isovelocity_case(
        RunKind::Coherent,
        BeamFamily::GeometricHatCartesian,
        SourceGeometry::Point,
        1.0e12,
        0.0,
        100.0,
        50.0,
        depths.clone(),
        vec![16.0],
        vec![30.0, 60.0],
        Some(1),
        32.0,
        100.0,
        100.0,
        None,
    );
    let expected_hf = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
        influence::with_forced_exact_cartesian(|| run(&case_hf, SimulationLimits::default()))
    })
    .unwrap();
    let result_hf = run(&case_hf, SimulationLimits::default()).unwrap();
    let samples_hf = &result_hf.field_sources[0].samples;
    for (idx, (a, e)) in samples_hf
        .iter()
        .zip(&expected_hf.field_sources[0].samples)
        .enumerate()
    {
        assert_eq!(
            (a.pressure.re.to_bits(), a.pressure.im.to_bits()),
            (e.pressure.re.to_bits(), e.pressure.im.to_bits()),
            "high-frequency cell {idx} must match the exact path: got {:?} ref {:?}",
            a.pressure,
            e.pressure
        );
    }
    assert!(
        samples_hf[5].pressure.norm() > 0.0,
        "high-frequency cell 5 must be non-zero"
    );
    // Every cell in the uniform multi-depth grid must match running that depth alone.
    for (idx, &depth) in depths.iter().enumerate() {
        let single = make_isovelocity_case(
            RunKind::Coherent,
            BeamFamily::GeometricHatCartesian,
            SourceGeometry::Point,
            1.0e12,
            0.0,
            100.0,
            50.0,
            vec![depth],
            vec![16.0],
            vec![30.0, 60.0],
            Some(1),
            32.0,
            100.0,
            100.0,
            None,
        );
        let single_p = run(&single, SimulationLimits::default())
            .unwrap()
            .field_sources[0]
            .samples[0]
            .pressure;
        assert_eq!(
            (
                samples_hf[idx].pressure.re.to_bits(),
                samples_hf[idx].pressure.im.to_bits()
            ),
            (single_p.re.to_bits(), single_p.im.to_bits()),
            "depth index {idx} must match single-depth exact result"
        );
    }
}

/// Large-offset grids `[D, D, D+1]` and `[D, D+2, D+3]`
/// with `D = 2^52` must not be misclassified as uniform; identical coordinates must
/// yield identical pressures and uneven grids must match single-depth runs.
#[test]
fn large_offset_duplicate_and_uneven_depths_disable_recurrence() {
    use crate::model::SourceGeometry;

    #[allow(clippy::cast_precision_loss)]
    let big = (1_u64 << 52) as f64;
    for depths in [vec![big, big, big + 1.0], vec![big, big + 2.0, big + 3.0]] {
        let case = make_isovelocity_case(
            RunKind::Coherent,
            BeamFamily::GeometricHatCartesian,
            SourceGeometry::Point,
            1000.0,
            big - 50.0,
            big + 50.0,
            big - 10.0,
            depths.clone(),
            vec![16.0],
            vec![30.0, 60.0],
            Some(1),
            32.0,
            big + 50.0,
            100.0,
            None,
        );
        let result = run(&case, SimulationLimits::default()).unwrap();
        let samples = &result.field_sources[0].samples;
        assert!(
            samples
                .iter()
                .any(|s| s.pressure.re != 0.0 || s.pressure.im != 0.0),
            "expected non-zero field on {depths:?}"
        );
        if depths[0].to_bits() == depths[1].to_bits() {
            assert_eq!(
                (
                    samples[0].pressure.re.to_bits(),
                    samples[0].pressure.im.to_bits()
                ),
                (
                    samples[1].pressure.re.to_bits(),
                    samples[1].pressure.im.to_bits()
                ),
                "identical depth coordinates must produce bit-identical pressure"
            );
        }
        for (idx, &depth) in depths.iter().enumerate() {
            let single = make_isovelocity_case(
                RunKind::Coherent,
                BeamFamily::GeometricHatCartesian,
                SourceGeometry::Point,
                1000.0,
                big - 50.0,
                big + 50.0,
                big - 10.0,
                vec![depth],
                vec![16.0],
                vec![30.0, 60.0],
                Some(1),
                32.0,
                big + 50.0,
                100.0,
                None,
            );
            let single_p = run(&single, SimulationLimits::default())
                .unwrap()
                .field_sources[0]
                .samples[0]
                .pressure;
            assert_eq!(
                (
                    samples[idx].pressure.re.to_bits(),
                    samples[idx].pressure.im.to_bits()
                ),
                (single_p.re.to_bits(), single_p.im.to_bits()),
                "cell {idx} in {depths:?} must match single-depth pressure"
            );
        }
    }
}

/// Catastrophic cancellation in `previous.q + fraction * delta_q`
/// where the exact path yields `q == 0` (`BH0302`) must trigger exact re-evaluation rather than
/// returning a finite pressure from fast `fraction`.
#[test]
fn gaussian_q_cancellation_preserves_reference_bh0302() {
    use crate::model::SourceGeometry;

    for kind in [RunKind::Coherent, RunKind::Incoherent] {
        let case = make_isovelocity_case(
            kind,
            BeamFamily::GeometricGaussianCartesian,
            SourceGeometry::Point,
            500.0,
            0.0,
            500.0,
            8.0,
            vec![1.900_227_567_189_806_3],
            vec![16.758_987_022_957_772],
            vec![70.0, 75.0],
            Some(1),
            49.0,
            505.0,
            40.221_568_855_098_65,
            None,
        );
        let report = run(&case, SimulationLimits::default()).unwrap_err();
        assert!(
            report
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.code == "BH0302"),
            "expected BH0302 for {kind:?} q-cancellation case, got {report:?}"
        );
    }
}

/// Extreme subnormal/near-overflow `abs_q`
/// where reference intermediates (`q0 / q`, `speed / abs_q`) overflow must
/// preserve the reference outcome (`0` or `BH0302`).
#[test]
fn extreme_dynamic_range_intermediates_match_reference() {
    use crate::model::SourceGeometry;

    // 5a: Gaussian incoherent line source at r = 1e-307 -> reference `q0 / q` overflows -> 0.
    let case_gauss = make_isovelocity_case(
        RunKind::Incoherent,
        BeamFamily::GeometricGaussianCartesian,
        SourceGeometry::Line,
        1000.0,
        0.0,
        100.0,
        50.0,
        vec![50.0],
        vec![1.0e-307],
        vec![0.0, 1.0],
        Some(1),
        10.0,
        100.0,
        100.0,
        None,
    );
    let result_gauss = run(&case_gauss, SimulationLimits::default()).unwrap();
    assert_eq!(
        result_gauss.field_sources[0].samples[0].pressure,
        num_complex::Complex32::new(0.0, 0.0),
        "expected exact zero pressure when q0/q overflows"
    );

    // 5b: Hat coherent line source at r = 1e-310 with source amplitude 1e-150 ->
    // reference `speed / abs_q` overflows before sqrt -> BH0302.
    let case_hat = make_isovelocity_case(
        RunKind::Coherent,
        BeamFamily::GeometricHatCartesian,
        SourceGeometry::Line,
        1000.0,
        0.0,
        100.0,
        50.0,
        vec![50.0],
        vec![1.0e-310],
        vec![0.0, 1.0],
        Some(1),
        10.0,
        100.0,
        100.0,
        Some(1.0e-150),
    );
    let report = run(&case_hat, SimulationLimits::default()).unwrap_err();
    assert!(
        report
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code == "BH0302"),
        "expected BH0302 when speed/abs_q overflows before sqrt, got {report:?}"
    );
}

/// Compare 1T and 2T to a forced scalar solve with the same libm. Compare
/// component bits on success and ordered diagnostics on failure.
fn assert_case_matches_exact(
    label: &str,
    json: &[u8],
) -> Result<SimulationResult, crate::DiagnosticReport> {
    compare_cartesian_paths(label, json).0
}

fn compare_cartesian_paths(
    label: &str,
    json: &[u8],
) -> (
    Result<SimulationResult, crate::DiagnosticReport>,
    influence::FastPathTelemetry,
) {
    let case = crate::json::load_case_document(json).unwrap().value;
    let expected = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
        influence::with_forced_exact_cartesian(|| run(&case, SimulationLimits::default()))
    });
    influence::reset_fast_path_telemetry();
    let actual_1t = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
        run(&case, SimulationLimits::default())
    });
    let telemetry = influence::read_fast_path_telemetry();
    if !CERTIFIED_LIBM_TARGET {
        assert_eq!(telemetry.fast_plan_attempts, 0);
    }
    let actual_2t = crate::parallelism::with_threads(NonZeroUsize::new(2).unwrap(), || {
        run(&case, SimulationLimits::default())
    });

    let compare = |tag: &str,
                   actual: &Result<SimulationResult, crate::DiagnosticReport>,
                   expected: &Result<SimulationResult, crate::DiagnosticReport>| {
        match (actual, expected) {
            (Ok(a), Ok(e)) => {
                assert_eq!(
                    a.field_sources.len(),
                    e.field_sources.len(),
                    "{label} ({tag}): field source count mismatch"
                );
                for (si, (sa, se)) in a.field_sources.iter().zip(&e.field_sources).enumerate() {
                    assert_eq!(
                        sa.samples.len(),
                        se.samples.len(),
                        "{label} ({tag}): sample count mismatch at source {si}"
                    );
                    for (ci, (pa, pe)) in sa.samples.iter().zip(&se.samples).enumerate() {
                        assert_eq!(
                            (pa.pressure.re.to_bits(), pa.pressure.im.to_bits()),
                            (pe.pressure.re.to_bits(), pe.pressure.im.to_bits()),
                            "{label} ({tag}): pressure bits mismatch at source {si} cell {ci}: got={:?} exact={:?}",
                            pa.pressure,
                            pe.pressure
                        );
                    }
                }
            }
            (Err(a), Err(e)) => {
                fn norm(
                    rep: &crate::DiagnosticReport,
                ) -> Vec<(crate::Severity, &'static str, Option<&str>)> {
                    rep.diagnostics()
                        .iter()
                        .map(|d| (d.severity, d.code, d.field.as_deref()))
                        .collect()
                }
                assert_eq!(
                    norm(a),
                    norm(e),
                    "{label} ({tag}): diagnostic mismatch: got={a:?} exact={e:?}"
                );
            }
            (a, e) => panic!(
                "{label} ({tag}): outcome mismatch between recurrence and the exact path: got={a:?} exact={e:?}"
            ),
        }
    };

    compare("1T", &actual_1t, &expected);
    compare("2T", &actual_2t, &expected);
    (actual_1t, telemetry)
}

/// Negative `fraction` in a lossy medium
/// extrapolates `delay.im > 0`, which can amplify toward `f32`/`f64` overflow
/// boundaries (`BH0302` or `0 * Inf = NaN`). Lossy segments must take the exact path
/// and match same-platform reference bit-for-bit (or exact diagnostics).
#[test]
fn lossy_amplifying_projection_matches_reference_overflow_and_zero_amplitude() {
    let loss_12 = br#"{
        "pelagic": 2, "model": "bellhop", "title": "loss-12",
        "frequency": 10000, "interpolation": "c_linear",
        "media": [{"to": 500, "ssp": [[0, 1500, 0, 1, 0.5, 0], [500, 1500, 0, 1, 0.5, 0]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [4]},
        "receivers": {"depth": [0.7317658286387173], "range": [1]},
        "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [-20, 70], "step": 12, "box": {"depth": 505, "range": 180}, "selected_angle": 2},
        "attenuation": {"unit": "loss_parameter"}
    }"#;
    let _ = assert_case_matches_exact("loss-12", loss_12);

    let loss_29 = br#"{
        "pelagic": 2, "model": "bellhop", "title": "loss-29",
        "frequency": 10000, "interpolation": "c_linear",
        "media": [{"to": 500, "ssp": [[0, 1500, 0, 1, 0.5, 0], [500, 1500, 0, 1, 0.5, 0]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [4]},
        "receivers": {"depth": [0.7317658286387173], "range": [1]},
        "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [-20, 70], "step": 29, "box": {"depth": 505, "range": 180}, "selected_angle": 2},
        "attenuation": {"unit": "loss_parameter"}
    }"#;
    assert!(assert_case_matches_exact("loss-29", loss_29).is_ok());

    let loss_zero = br#"{
        "pelagic": 2, "model": "bellhop", "title": "loss-zero",
        "frequency": 10000, "interpolation": "c_linear",
        "media": [{"to": 500, "ssp": [[0, 1500, 0, 1, 0.5, 0], [500, 1500, 0, 1, 0.5, 0]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [25], "pattern": [[-90, -10000], [90, -10000]]},
        "receivers": {"depth": [2.0956616217976514], "range": [1]},
        "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [-20, 70], "step": 37, "box": {"depth": 505, "range": 180}, "selected_angle": 2},
        "attenuation": {"unit": "loss_parameter"}
    }"#;
    let p_zero = assert_case_matches_exact("loss-zero", loss_zero)
        .unwrap()
        .field_sources[0]
        .samples[0]
        .pressure;
    assert_eq!(
        (p_zero.re.to_bits(), p_zero.im.to_bits()),
        ((-0.0_f32).to_bits(), (-0.0_f32).to_bits()),
        "loss-zero must preserve reference zero pressure, got {p_zero:?}"
    );
}

/// Hat hits very close to `normal_distance == radius`
/// amplify 1-ULP radius differences in `(radius - normal_distance) / radius`; such cells
/// must re-evaluate via `exact_field_cold` and match reference bit-for-bit.
#[test]
fn hat_near_cutoff_edge_preserves_reference_weight_accuracy_and_overflow() {
    let hat_near = br#"{
        "pelagic": 2, "model": "bellhop", "title": "hat-near",
        "frequency": 10000, "interpolation": "c_linear",
        "media": [{"to": 100, "ssp": [[0, 1500], [100, 1500]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [1], "pattern": [[-90, 160], [90, 160]]},
        "receivers": {"depth": [1.5218534463462476], "range": [29.9]},
        "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [0, 1], "step": 32, "box": {"depth": 100, "range": 100}, "selected_angle": 1}
    }"#;
    assert!(assert_case_matches_exact("hat-near", hat_near).is_ok());

    // Uniform 12-depth coherent variant (`depth_count >= 12` inside the beam window)
    // enters the certified fast path and delegates the near-edge cell via cold fallback.
    let edge = 1.521_853_446_346_247_6_f64;
    let step = (edge - 1.0) / 11.0;
    let mut depths: Vec<f64> = (0..12).map(|i| 1.0 + f64::from(i) * step).collect();
    depths[11] = edge;
    let depth_list = depths
        .iter()
        .map(|d| format!("{d:.17}"))
        .collect::<Vec<_>>()
        .join(", ");
    let hat_near_multi_json = format!(
        r#"{{
        "pelagic": 2, "model": "bellhop", "title": "hat-near-coherent-12",
        "frequency": 10000, "interpolation": "c_linear",
        "media": [{{"to": 100, "ssp": [[0, 1500], [100, 1500]], "mesh": 2}}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {{"depth": [1], "pattern": [[-90, 160], [90, 160]]}},
        "receivers": {{"depth": [{depth_list}], "range": [29.9]}},
        "bellhop": {{"run": "coherent", "beam": "geometric_hat_cartesian", "angles": [0, 1], "step": 32, "box": {{"depth": 100, "range": 100}}, "selected_angle": 1}}
    }}"#
    );
    let case_near_multi = crate::json::load_case_document(hat_near_multi_json.as_bytes())
        .unwrap()
        .value;
    influence::reset_fast_path_telemetry();
    let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
        run(&case_near_multi, SimulationLimits::default())
    })
    .unwrap();
    let near_telemetry = influence::read_fast_path_telemetry();
    assert_eq!(
        near_telemetry.certified_field_hits >= 10 && near_telemetry.cold_rounding_hits >= 1,
        CERTIFIED_LIBM_TARGET,
        "hat-near-coherent-12 must certify interior hits and trigger cold fallback at edge, got {near_telemetry:?}"
    );
    assert!(
        assert_case_matches_exact("hat-near-coherent-12", hat_near_multi_json.as_bytes()).is_ok()
    );

    let hat_overflow = br#"{
        "pelagic": 2, "model": "bellhop", "title": "hat-overflow",
        "frequency": 10000, "interpolation": "c_linear",
        "media": [{"to": 100, "ssp": [[0, 1500], [100, 1500]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [1], "pattern": [[-90, 529.7002242915714], [90, 529.7002242915714]]},
        "receivers": {"depth": [1.5218534463462476], "range": [29.9]},
        "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [0, 1], "step": 32, "box": {"depth": 100, "range": 100}, "selected_angle": 1}
    }"#;
    assert!(assert_case_matches_exact("hat-overflow", hat_overflow).is_ok());

    let hat_unit_scaled = br#"{
        "pelagic": 2, "model": "bellhop", "title": "hat-unit-scaled",
        "frequency": 10000, "interpolation": "c_linear",
        "media": [{"to": 0.00152587890625, "ssp": [[0, 1500], [0.00152587890625, 1500]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [1.52587890625e-05]},
        "receivers": {"depth": [2.3221640721836054e-05], "range": [0.00045623779296875]},
        "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [0, 1], "step": 0.00048828125, "box": {"depth": 0.00152587890625, "range": 0.00152587890625}, "selected_angle": 1}
    }"#;
    assert!(assert_case_matches_exact("hat-unit-scaled", hat_unit_scaled).is_ok());
}

/// Near-focus windows where `|q|` stays
/// non-zero and same-sign but loses precision through cancellation must fall back
/// to the exact path so amplitudes do not drift.
#[test]
fn near_focus_small_q_preserves_reference_amplitude_accuracy() {
    let focus_hat = br#"{
        "pelagic": 2, "model": "bellhop", "title": "focus-hat",
        "frequency": 500.0, "interpolation": "pchip",
        "media": [{"to": 128, "ssp": [[0, 1540], [64, 1500], [128, 1540]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [64]},
        "receivers": {"depth": [64], "range": [870.3518068298474]},
        "bellhop": {"run": "coherent", "beam": "geometric_hat_cartesian", "angles": [0, 1], "step": 12.0, "box": {"depth": 128, "range": 1100}, "selected_angle": 1}
    }"#;
    assert!(assert_case_matches_exact("focus-hat", focus_hat).is_ok());

    let q_small = br#"{
        "pelagic": 2, "model": "bellhop", "title": "q-small",
        "frequency": 500, "interpolation": "c_linear",
        "media": [{"to": 500, "ssp": [[0, 1500], [500, 1500]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [8], "pattern": [[-90, 200], [90, 200]]},
        "receivers": {"depth": [1.9002275672137063], "range": [16.758987022957772]},
        "bellhop": {"run": "coherent", "beam": "geometric_gaussian_cartesian", "angles": [70, 75], "step": 49, "box": {"depth": 505, "range": 40.22156885509865}, "selected_angle": 1}
    }"#;
    assert!(assert_case_matches_exact("q-small", q_small).is_ok());

    let q_small_unit = br#"{
        "pelagic": 2, "model": "bellhop", "title": "q-small-unit",
        "frequency": 500, "interpolation": "c_linear",
        "media": [{"to": 500, "ssp": [[0, 1500], [500, 1500]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [8]},
        "receivers": {"depth": [1.9002275672137063], "range": [16.758987022957772]},
        "bellhop": {"run": "coherent", "beam": "geometric_gaussian_cartesian", "angles": [70, 75], "step": 49, "box": {"depth": 505, "range": 40.22156885509865}, "selected_angle": 1}
    }"#;
    assert!(assert_case_matches_exact("q-small-unit", q_small_unit).is_ok());
}

/// Multi-ray accumulation and extreme
/// post-scaling near `f32::MAX` must not flip between finite pressure and `BH0302`
/// in either direction (`certified_f32` enforces bit-identical per-ray `Complex32`).
#[test]
fn multi_ray_f32_overflow_boundary_preserves_reference_outcome() {
    let mixed_above = br#"{
        "pelagic": 2, "model": "bellhop", "title": "mixed-intensity-above",
        "frequency": 3456, "interpolation": "c_linear",
        "media": [{"to": 100.0, "ssp": [[0.0, 1500], [100.0, 1500]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [50.0], "pattern": [[0.0, 322.56576808818505], [11.0, 247.43132586279856], [22.0, 398.31550513978806]]},
        "receivers": {"depth": [50.0], "range": [1.0]},
        "bellhop": {"run": "incoherent", "beam": "geometric_gaussian_cartesian", "angles": [0.0, 11.0, 22.0], "step": 3.1, "box": {"depth": 100.0, "range": 4.65}}
    }"#;
    let _ = assert_case_matches_exact("mixed-intensity-above", mixed_above);

    let mixed_below = br#"{
        "pelagic": 2, "model": "bellhop", "title": "mixed-intensity-below",
        "frequency": 1000, "interpolation": "c_linear",
        "media": [{"to": 100.0, "ssp": [[0.0, 1500], [100.0, 1500]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [50.0], "pattern": [[0.0, 316.66803101426177], [13.0, 242.3330434999009], [26.0, 395.1297194475221]]},
        "receivers": {"depth": [49.97], "range": [1.0]},
        "bellhop": {"run": "incoherent", "beam": "geometric_gaussian_cartesian", "angles": [0.0, 13.0, 26.0], "step": 3.1, "box": {"depth": 100.0, "range": 4.65}}
    }"#;
    let _ = assert_case_matches_exact("mixed-intensity-below", mixed_below);

    let mixed_overflow = br#"{
        "pelagic": 2, "model": "bellhop", "title": "mixed-overflow",
        "frequency": 4.330611363029689e+35, "interpolation": "c_linear",
        "media": [{"to": 3.155443620884047e-28, "ssp": [[0.0, 1500], [3.155443620884047e-28, 1500]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [5.99534287967969e-29], "pattern": [[0.0, 38.08479773225989], [10.0, -102.58977168888485], [20.0, 208.1186665626323]]},
        "receivers": {"depth": [5.99534287967969e-29], "range": [3.1554436208840472e-30]},
        "bellhop": {"run": "coherent", "beam": "geometric_gaussian_cartesian", "angles": [0.0, 10.0, 20.0], "step": 9.781875224740547e-30, "box": {"depth": 3.155443620884047e-28, "range": 1.467281283711082e-29}}
    }"#;
    let _ = assert_case_matches_exact("mixed-overflow", mixed_overflow);

    let only_scale = br#"{
        "pelagic": 2, "model": "bellhop", "title": "only-scale",
        "frequency": 1000, "interpolation": "c_linear",
        "media": [{"to": 100.0, "ssp": [[0.0, 1500], [100.0, 1500]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [50.0], "pattern": [[-90.0, 218.18941832326038], [90.0, 218.18941832326038]]},
        "receivers": {"depth": [50.91], "range": [1.0195788231247695e-56]},
        "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [32.0, 77.0], "step": 3.1, "box": {"depth": 100.0, "range": 4.65}, "selected_angle": 2}
    }"#;
    let _ = assert_case_matches_exact("only-scale", only_scale);

    let only_max = br#"{
        "pelagic": 2, "model": "bellhop", "title": "only-max",
        "frequency": 1000, "interpolation": "c_linear",
        "media": [{"to": 100.0, "ssp": [[0.0, 1500], [100.0, 1500]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [50.0], "pattern": [[-90.0, 784.6599265416801], [90.0, 784.6599265416801]]},
        "receivers": {"depth": [51.1], "range": [1.0]},
        "bellhop": {"run": "coherent", "beam": "geometric_gaussian_cartesian", "angles": [0.0, 60.0], "step": 3.1, "box": {"depth": 100.0, "range": 4.65}, "selected_angle": 1}
    }"#;
    let _ = assert_case_matches_exact("only-max", only_max);
}

/// Coherent destructive-interference nulls
/// must match the same-platform exact path bit-for-bit without 1-ULP amplification.
#[test]
fn coherent_null_cases_match_exact_bits() {
    let null_near = br#"{
        "pelagic": 2, "model": "bellhop", "title": "null-near-f32",
        "frequency": 68009.39070371243, "interpolation": "c_linear",
        "media": [{"to": 1.0, "ssp": [[0.0, 1500], [1.0, 1500]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [0.5], "pattern": [[-20.0, -5.724268980203512e-07], [20.0, -5.956090996574849]]},
        "receivers": {"depth": [0.5161216949411856], "range": [0.16]},
        "bellhop": {"run": "coherent", "beam": "geometric_hat_cartesian", "angles": [-20.0, 20.0], "step": 0.33, "box": {"depth": 1.0, "range": 0.495}}
    }"#;
    assert!(assert_case_matches_exact("null-near-f32", null_near).is_ok());

    let null_exact = br#"{
        "pelagic": 2, "model": "bellhop", "title": "null-f32",
        "frequency": 68009.39070371243, "interpolation": "c_linear",
        "media": [{"to": 1.0, "ssp": [[0.0, 1500], [1.0, 1500]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [0.5], "pattern": [[-20.0, -5.724268980203512e-07], [20.0, -5.956190996574849]]},
        "receivers": {"depth": [0.5161216949411856], "range": [0.16]},
        "bellhop": {"run": "coherent", "beam": "geometric_hat_cartesian", "angles": [-20.0, 20.0], "step": 0.33, "box": {"depth": 1.0, "range": 0.495}}
    }"#;
    assert!(assert_case_matches_exact("null-f32", null_exact).is_ok());
}

/// Lossy `f32` subnormal midpoints (`2^-150`)
/// must match the same-platform exact path bit-for-bit.
#[test]
fn lossy_subnormal_midpoint_cases_match_exact_bits() {
    let under_normal = br#"{
        "pelagic": 2, "model": "bellhop", "title": "under-normal",
        "frequency": 30521.825250201957, "interpolation": "c_linear",
        "media": [{"to": 100.0, "ssp": [[0, 1500, 0, 1, 0.5, 0], [100.0, 1500, 0, 1, 0.5, 0]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [50.0]},
        "receivers": {"depth": [50.0], "range": [1.025]},
        "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [10.0, 30.0], "step": 3.1, "box": {"depth": 100.0, "range": 4.65}, "selected_angle": 1},
        "attenuation": {"unit": "loss_parameter"}
    }"#;
    assert!(assert_case_matches_exact("under-normal", under_normal).is_ok());

    let under_sym = br#"{
        "pelagic": 2, "model": "bellhop", "title": "under-symmetric",
        "frequency": 4.517535585353571e+34, "interpolation": "c_linear",
        "media": [{"to": 1.0000000000000001e-28, "ssp": [[0, 1500, 0, 1, 0.5, 0], [1.0000000000000001e-28, 1500, 0, 1, 0.5, 0]], "mesh": 2}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [5.0000000000000004e-29], "pattern": [[-90.0, -85.0], [90.0, -85.0]]},
        "receivers": {"depth": [5.0000000000000004e-29], "range": [1.019e-30]},
        "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [-8.0, 8.0], "step": 3.1000000000000003e-30, "box": {"depth": 1.0000000000000001e-28, "range": 4.650000000000001e-30}},
        "attenuation": {"unit": "loss_parameter"}
    }"#;
    assert!(assert_case_matches_exact("under-symmetric", under_sym).is_ok());
}

/// When `projection * fl(1 / segment_length)`
/// stays finite (`f64::MAX`) while the exact path's `projection / segment_length` overflows to
/// `+Inf` (producing `Inf * 0.0 = NaN` -> `BH0302`), the fast plan must reject
/// near-overflow fractions and preserve the exact path's `BH0302` diagnostic on 1T and 2T.
#[test]
fn projection_division_overflow_preserves_reference_bh0302() {
    let public_two = br#"{
        "pelagic": 2, "model": "bellhop", "title": "division-boundary",
        "frequency": 100, "interpolation": "c_linear",
        "media": [{"to": 1.79e+308, "ssp": [[0, 1], [2.5, 1], [3.5, 10.285451839466631], [1.79e+308, 10.285451839466631]], "mesh": 4}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [1]},
        "receivers": {"depth": [2.7458274935418714e+306], "range": [0.4176723118705888]},
        "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [75.0, 85], "step": 0.0142, "box": {"depth": 2.66, "range": 0.9}}
    }"#;
    let report = assert_case_matches_exact("division-boundary", public_two).unwrap_err();
    assert!(
        report
            .diagnostics()
            .iter()
            .any(|d| d.code == "BH0302" && d.field.as_deref() == Some("pressure_field")),
        "division-boundary must preserve reference BH0302 on pressure_field, got {report:?}"
    );

    // Multi-depth incoherent variant verifies exact-kernel multi-depth parity
    // alongside the single-depth repro above.
    let public_two_multi = br#"{
        "pelagic": 2, "model": "bellhop", "title": "division-boundary-multi",
        "frequency": 100, "interpolation": "c_linear",
        "media": [{"to": 1.79e+308, "ssp": [[0, 1], [2.5, 1], [3.5, 10.285451839466631], [1.79e+308, 10.285451839466631]], "mesh": 4}],
        "surface": "vacuum", "bottom": "rigid",
        "source": {"depth": [1]},
        "receivers": {"depth": [0.5, 1.0, 2.7458274935418714e+306], "range": [0.4176723118705888]},
        "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [75.0, 85], "step": 0.0142, "box": {"depth": 2.66, "range": 0.9}}
    }"#;
    let report_multi =
        assert_case_matches_exact("division-boundary-multi", public_two_multi).unwrap_err();
    assert!(
        report_multi
            .diagnostics()
            .iter()
            .any(|d| d.code == "BH0302" && d.field.as_deref() == Some("pressure_field")),
        "division-boundary-multi must preserve reference BH0302 on pressure_field, got {report_multi:?}"
    );
}

/// A wavelength-aligned horizontal ray (15 kHz,
/// `0°` launch angle, 1.0 m = 10 wavelengths range spacing) has `sin(phase) ≈ 0`
/// across all depths in the window. Adaptive bailout must cap repeated cold
/// rounding fallbacks while keeping the angled ray (`5°`) accelerated and
/// preserving exact bit-identity with reference.
#[test]
fn wavelength_aligned_horizontal_ray_bails_out_and_matches_exact() {
    for beam in ["geometric_gaussian_cartesian", "geometric_hat_cartesian"] {
        let zero_only_json = format!(
            r#"{{
            "pelagic": 2, "model": "bellhop", "title": "phase0-one-{beam}",
            "frequency": 15000.0, "interpolation": "c_linear",
            "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {{"depth": [50.0]}},
            "receivers": {{"depth": {{"from": 40.0, "to": 60.0, "count": 12}}, "range": {{"from": 0.0, "to": 1.0, "count": 1001, "unit": "km"}}}},
            "bellhop": {{"run": "coherent", "beam": "{beam}", "angles": [0.0, 5.0], "selected_angle": 1, "step": 10.0, "box": {{"depth": 110.0, "range": 1100.0}}}}
        }}"#
        );
        let zero_case = crate::json::load_case_document(zero_only_json.as_bytes())
            .unwrap()
            .value;
        influence::reset_fast_path_telemetry();
        let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            run(&zero_case, SimulationLimits::default())
        })
        .unwrap();
        let tel_zero = influence::read_fast_path_telemetry();
        assert_eq!(
            tel_zero.cold_rounding_hits > 0 && tel_zero.cold_rounding_hits <= 16,
            CERTIFIED_LIBM_TARGET,
            "{beam}: adaptive bailout must trigger and cap cold_rounding_hits on 0-deg ray, got {tel_zero:?}"
        );
        assert!(assert_case_matches_exact(beam, zero_only_json.as_bytes()).is_ok());

        let two_ray_json = format!(
            r#"{{
            "pelagic": 2, "model": "bellhop", "title": "phase0-two-{beam}",
            "frequency": 15000.0, "interpolation": "c_linear",
            "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {{"depth": [50.0]}},
            "receivers": {{"depth": {{"from": 40.0, "to": 60.0, "count": 12}}, "range": {{"from": 0.0, "to": 1.0, "count": 1001, "unit": "km"}}}},
            "bellhop": {{"run": "coherent", "beam": "{beam}", "angles": [0.0, 5.0], "step": 10.0, "box": {{"depth": 110.0, "range": 1100.0}}}}
        }}"#
        );
        let two_case = crate::json::load_case_document(two_ray_json.as_bytes())
            .unwrap()
            .value;
        influence::reset_fast_path_telemetry();
        let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            run(&two_case, SimulationLimits::default())
        })
        .unwrap();
        let tel_two = influence::read_fast_path_telemetry();
        assert_eq!(
            tel_two.certified_field_hits >= 1_000,
            CERTIFIED_LIBM_TARGET,
            "{beam}: angled ray must still use certified fast path, got {tel_two:?}"
        );
        assert!(
            tel_two.cold_rounding_hits * 20 <= tel_two.certified_field_hits,
            "{beam}: 0-deg ray bailout must keep cold_rounding_hits small relative to certified hits, got {tel_two:?}"
        );
        assert!(assert_case_matches_exact(beam, two_ray_json.as_bytes()).is_ok());
    }
}

/// A single uncertified bailout (`bail_score == 2`)
/// before a boundary reflection must reset to `0` at the reflection so a single
/// post-reflection cold window does not accumulate to `4` and disable fast
/// certification for the entire post-reflection ray leg.
#[test]
fn boundary_reflection_resets_partial_bail_score_and_matches_exact() {
    let launch_deg = 4.0_f64.atan2(3.0).to_degrees();
    let mut ranges = vec![35.0_f64, 40.0];
    ranges.extend((0..128).map(|i| 40.36 + 0.004 * f64::from(i)));
    let ranges_json = ranges
        .iter()
        .map(|r| format!("{r:.6}"))
        .collect::<Vec<_>>()
        .join(", ");
    for beam in ["geometric_gaussian_cartesian", "geometric_hat_cartesian"] {
        let json = format!(
            r#"{{
            "pelagic": 2, "model": "bellhop", "title": "bounce-reset-{beam}",
            "frequency": 1500.0, "interpolation": "c_linear",
            "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {{"depth": [50.0]}},
            "receivers": {{"depth": {{"from": 78.75, "to": 97.5, "count": 16}}, "range": [{ranges_json}]}},
            "bellhop": {{"run": "coherent", "beam": "{beam}", "angles": [{launch_deg:.17}, 80.0], "selected_angle": 1, "step": 10.0, "box": {{"depth": 110.0, "range": 100.0}}}}
        }}"#
        );
        let case = crate::json::load_case_document(json.as_bytes())
            .unwrap()
            .value;
        influence::reset_fast_path_telemetry();
        let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            run(&case, SimulationLimits::default())
        })
        .unwrap();
        let tel = influence::read_fast_path_telemetry();
        assert_eq!(
            tel.certified_field_hits >= 1_000,
            CERTIFIED_LIBM_TARGET,
            "{beam}: post-reflection leg must stay on certified fast path after partial pre-reflection bail, got {tel:?}"
        );
        assert!(assert_case_matches_exact(beam, json.as_bytes()).is_ok());
    }
}

// Exercise observable routing (actual certified hits, not the score or tier
// of a particular implementation) and compare *every* cell to scalar evaluation.
use serde_json::{Value, json};

fn axis(from: f64, to: f64, count: usize) -> Value {
    json!({"from":from,"to":to,"count":count})
}

fn survey(nz: usize, ranges: Value) -> Value {
    let mut doc = json!({"pelagic":2,"model":"bellhop","title":"Cartesian survey","frequency":1000.0,
        "interpolation":"c_linear","media":[{"to":100.0,"ssp":[[0.0,1500.0],[100.0,1500.0]],"mesh":2}],
        "surface":"vacuum","bottom":"rigid","source":{"depth":[50.0]},
        "receivers":{"depth":axis(0.5,99.5,nz)},
        "bellhop":{"run":"coherent","beam":"geometric_hat_cartesian","angles":axis(70.0,71.0,61),
        "step":10.0,"box":{"depth":110.0,"range":1100.0}}});
    doc["receivers"]["range"] = ranges;
    doc
}

fn checked_survey(doc: &Value) -> (Vec<(u32, u32)>, usize) {
    let (result, telemetry) = compare_cartesian_paths("survey", &serde_json::to_vec(doc).unwrap());
    let result = result.unwrap();
    let bits = result.field_sources[0]
        .samples
        .iter()
        .map(|s| (s.pressure.re.to_bits(), s.pressure.im.to_bits()))
        .collect();
    (bits, telemetry.certified_field_hits)
}

#[test]
fn dense_columns_amortize_narrow_24_depth_beams() {
    let mut doc = survey(24, axis(800.25, 1000.25, 801));
    doc["receivers"]["depth"] = axis(3.0, 95.0, 24);
    for (beam, frequency, end_angle) in [("hat", 925, 68.2), ("gaussian", 9200, 67.4)] {
        doc["frequency"] = json!(frequency);
        doc["bellhop"]["beam"] = json!(format!("geometric_{beam}_cartesian"));
        doc["bellhop"]["angles"] = axis(67.0, end_angle, 101);
        doc["bellhop"]["step"] = json!(11);
        let (result, t) = compare_cartesian_paths(beam, &serde_json::to_vec(&doc).unwrap());
        result.unwrap();
        assert_eq!(
            t.fast_plan_attempts > 0 && t.certified_field_hits >= 10_000,
            CERTIFIED_LIBM_TARGET,
            "dense {beam}: {t:?}"
        );
    }
    // Medium-width 14- and 20-depth dense Gaussians (< 4 projected steps) still amortize setup.
    doc["media"][0] = json!({"to":110,"ssp":[[0,1500],[110,1500]],"mesh":2});
    doc["source"]["depth"] = json!([55.0]);
    doc["bellhop"]["box"]["depth"] = json!(111);
    doc["bellhop"]["beam"] = json!("geometric_gaussian_cartesian");
    doc["bellhop"]["angles"] = axis(67.0, 67.4, 101);
    doc["bellhop"]["step"] = json!(28);
    for (label, frequency, z1, nz, nr) in [
        ("dense gaussian 20", 6400, 79.0, 20, 801),
        ("dense gaussian 14", 3575, 107.0, 14, 801),
    ] {
        doc["frequency"] = json!(frequency);
        doc["receivers"]["depth"] = axis(3.0, z1, nz);
        doc["receivers"]["range"] = axis(800.25, 900.25, nr);
        let (result, t) = compare_cartesian_paths(label, &serde_json::to_vec(&doc).unwrap());
        result.unwrap();
        assert_eq!(
            t.fast_plan_attempts > 0 && t.certified_field_hits >= 10_000,
            CERTIFIED_LIBM_TARGET,
            "{label}: {t:?}"
        );
    }
}

#[test]
fn short_arrays_use_recurrence_for_wide_beams_or_amortized_columns() {
    let mut doc = survey(12, axis(0.0, 1000.0, 1001));
    for box_end in [1100.0, 8000.0] {
        doc["bellhop"]["box"]["range"] = json!(box_end);
        assert_eq!(checked_survey(&doc).1, 0, "thin beam over twelve depths");
    }
    let mut ranges: Vec<_> = (0..=1000).map(f64::from).collect();
    ranges.push(7800.0);
    doc["receivers"]["range"] = json!(ranges);
    assert_eq!(
        (1..=2000).contains(&checked_survey(&doc).1),
        CERTIFIED_LIBM_TARGET,
        "only the far station has a wide beam"
    );
    doc["receivers"]["range"] = axis(0.0, 1000.0, 1001);
    doc["bellhop"]["box"]["range"] = json!(1100.0);
    doc["bellhop"]["angles"] = axis(70.0, 71.0, 7);
    assert_eq!(
        checked_survey(&doc).1 >= 1000,
        CERTIFIED_LIBM_TARGET,
        "wide beam"
    );
    doc["receivers"]["depth"] = axis(0.5, 99.5, 32);
    doc["bellhop"]["angles"] = axis(70.0, 70.02, 7);
    assert_eq!(
        checked_survey(&doc).1 >= 100,
        CERTIFIED_LIBM_TARGET,
        "long shared window"
    );

    for (nz, sparse, dense) in [(26, 251, 10_001), (32, 351, 1001)] {
        assert_eq!(checked_survey(&survey(nz, axis(0.0, 1000.0, sparse))).1, 0);
        assert_eq!(
            checked_survey(&survey(nz, axis(0.0, 1000.0, dense))).1 > 0,
            CERTIFIED_LIBM_TARGET
        );
    }
    checked_survey(&survey(26, axis(0.0, 1000.0, 1001)));
    let mut diag = survey(64, axis(0.0, 1000.0, 1001));
    diag["bellhop"]["angles"] = axis(44.0, 45.0, 61);
    for (step, wide) in [(30.0, false), (150.0, true)] {
        diag["bellhop"]["step"] = json!(step);
        assert_eq!(checked_survey(&diag).1 > 0, wide && CERTIFIED_LIBM_TARGET);
    }
}

#[test]
fn mixed_density_does_not_change_shared_stations() {
    let far: Vec<_> = (0..=2000).map(|i| 800.0 + 0.1 * f64::from(i)).collect();
    let (reference, hits) = checked_survey(&survey(32, json!(far)));
    assert_eq!(hits >= 100_000, CERTIFIED_LIBM_TARGET);
    for r in [0.0, 100.0] {
        let mut ranges = vec![r];
        ranges.extend_from_slice(&far);
        let (bits, _) = checked_survey(&survey(32, json!(ranges)));
        assert_eq!(bits[32..], reference);
    }
    let mut prefix = Vec::new();
    for (nz, n) in [(32, 667), (32, 668), (32, 1001), (26, 668)] {
        let mut r: Vec<_> = (0..n).map(|i| 0.001 + 0.016 * f64::from(i)).collect();
        r.extend_from_slice(&far);
        let (bits, hits) = checked_survey(&survey(nz, json!(r)));
        assert_eq!(
            hits > 0,
            CERTIFIED_LIBM_TARGET,
            "far survey still uses recurrence"
        );
        if nz == 32 {
            assert_eq!(bits[bits.len() - reference.len()..], reference);
            if prefix.is_empty() {
                prefix.extend_from_slice(&bits[..667 * 32]);
            } else {
                assert_eq!(bits[..667 * 32], prefix);
            }
        }
    }
    let mut near: Vec<_> = (0..2000)
        .map(|i| 0.001 + 16.0 * f64::from(i) / 2000.0)
        .collect();
    near.extend_from_slice(&far[..200]);
    checked_survey(&survey(32, json!(near)));

    let plain: Vec<_> = (0..=250).map(|i| 4.0 * f64::from(i)).collect();
    for (start, dr, n, freq) in [
        (1.0, 0.09, 8, 1000),
        (997.0, 0.09, 8, 1000),
        (0.13, 32.0 / 96.0, 96, 1000),
        (967.13, 32.0 / 96.0, 96, 1000),
        (0.13, 32.0 / 250.0, 250, 1000),
        (967.13, 32.0 / 250.0, 250, 1000),
        (980.001, 0.018, 1001, 1000),
        (0.001, 0.016, 1001, 1000),
        (980.001, 0.018, 1001, 8000),
    ] {
        let mut ranges = plain.clone();
        ranges.extend((0..n).map(|i| start + dr * f64::from(i)));
        ranges.sort_by(f64::total_cmp);
        let mut doc = survey(32, json!(ranges));
        doc["frequency"] = json!(freq);
        checked_survey(&doc);
    }
}

#[test]
fn clipped_depth_windows_preserve_shared_pressures() {
    let mut slab = survey(32, Value::Null);
    slab["media"][0] = json!({"to":1500,"ssp":[[0,1500],[1500,1500]],"mesh":2});
    slab["receivers"]["depth"] = axis(849.5, 857.25, 32);
    slab["bellhop"]["angles"] = axis(44.95, 45.05, 61);
    slab["bellhop"]["box"] = json!({"depth":1510,"range":1050});
    let mut prefix = Vec::new();
    for n in [334, 335, 500] {
        let ranges: Vec<_> = (0..=1001)
            .map(|i| 801.0 + f64::from(i) / 350.0)
            .chain((0..n).map(|i| 807.0 + 0.003 * f64::from(i)))
            .collect();
        slab["receivers"]["range"] = json!(ranges);
        let (bits, hits) = checked_survey(&slab);
        assert_eq!(
            hits >= 10_000,
            CERTIFIED_LIBM_TARGET,
            "slab-short{n}: {hits} certified hits"
        );
        if prefix.is_empty() {
            prefix = bits;
        } else {
            assert_eq!(bits[..prefix.len()], prefix);
        }
    }
    slab["receivers"]["range"] = axis(799.0, 809.0, 2001);
    assert_eq!(
        checked_survey(&slab).1 >= 10_000,
        CERTIFIED_LIBM_TARGET,
        "uniform slab"
    );

    let mut gaussian = gaussian_survey();
    let mut original = Vec::new();
    for (start, nz) in [(475.0, 15), (465.0, 16), (455.0, 17)] {
        gaussian["receivers"]["depth"] = axis(start, 615.0, nz);
        let (bits, hits) = checked_survey(&gaussian);
        assert_eq!(hits > 0, CERTIFIED_LIBM_TARGET);
        if original.is_empty() {
            original = bits;
        } else {
            for (a, b) in original
                .as_chunks::<15>()
                .0
                .iter()
                .zip(bits.chunks_exact(nz))
            {
                assert_eq!(a, &b[nz - 15..]);
            }
        }
    }
}

fn gaussian_survey() -> Value {
    let mut doc = survey(15, axis(43.0, 51.0, 81));
    doc["frequency"] = json!(590);
    doc["source"]["depth"] = json!([500.0]);
    doc["media"][0] = json!({"to":1000,"ssp":[[0,1500],[1000,1500]],"mesh":2});
    doc["bellhop"] = json!({"run":"coherent","beam":"geometric_gaussian_cartesian","angles":axis(58.95,59.05,61),"step":100,"box":{"depth":1010,"range":260}});
    doc
}

#[test]
fn sign_changing_gaussian_windows_skip_column_plans() {
    let mut gaussian = gaussian_survey();
    for (z0, z1, nz, r0, r1, nr) in [
        (466.0, 500.0, 18, 32.0, 40.0, 801),
        (465.0, 615.0, 16, 24.0, 32.0, 81),
        (475.0, 615.0, 15, 24.0, 32.0, 81),
    ] {
        gaussian["receivers"] = json!({"depth":axis(z0,z1,nz),"range":axis(r0,r1,nr)});
        let (result, telemetry) =
            compare_cartesian_paths("sign change", &serde_json::to_vec(&gaussian).unwrap());
        let field = result.unwrap();
        assert_eq!(telemetry.fast_plan_attempts, 0, "{nz}-depth window");
        if nz == 18 {
            assert!(
                field.field_sources[0]
                    .samples
                    .iter()
                    .filter(|s| s.pressure.re != 0.0 || s.pressure.im != 0.0)
                    .count()
                    >= 1000
            );
        }
    }
}
