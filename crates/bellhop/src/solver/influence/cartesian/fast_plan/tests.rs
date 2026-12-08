use super::RayState;
use num_complex::Complex64;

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

    for offset in 0..200_usize {
        if (21..=24).contains(&offset) {
            rec.skip();
            continue;
        }
        #[allow(clippy::cast_precision_loss)]
        let delay_re = delay0 + (offset as f64) * d_delay;
        let caustic_shift = (50..120).contains(&offset);
        let (cos, sin) = rec
            .next(caustic_shift, base_phase, || omega * delay_re)
            .unwrap();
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
    rec.skip();
    assert!(rec.next(false, omega * 1.0e5, || omega * 1.0e5).is_none());
    assert!(rec.next(false, 0.0, || omega * 1.0e12).is_none());
    assert!(rec.next(false, 0.0, || f64::NAN).is_none());
    assert!(rec.steps_since_anchor >= super::PHASE_REANCHOR_INTERVAL);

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
            super::UniformDepthGrid {
                dz: 2.0_f64.powi(-744),
                max_step_err: 0.0,
            },
            &dummy_state,
            &dummy_state,
            0.5,
            2.0_f64.powi(-332),
            2.0_f64.powi(332) / 1500.0,
            2.0 * PI * 1.0e226,
        )
        .is_none()
    );
    assert!(
        super::compute_step_phasor(
            super::UniformDepthGrid {
                dz: 2.0_f64.powi(-20),
                max_step_err: 0.0,
            },
            &dummy_state,
            &dummy_state,
            0.5,
            1.0 / 32.0,
            32.0 / 1500.0,
            2.0 * PI * 1.0e12,
        )
        .is_none()
    );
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
fn fast_range_plan_guards_projection_overflow_cancellation_and_lossy() {
    use super::{FastSegment, RangeHitContext, Segment};
    use crate::solver::influence::cartesian::profile::Hat;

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
    let geom = Segment {
        profile: Hat,
        length: 1.0,
        tangent: [0.0, 1.0],
        normal: [-1.0, 0.0],
        delta_q: 0.0,
        delta_time: Complex64::new(1.0, 0.0),
        minimum_depth: 0.0,
        maximum_depth: 3.0,
        window_start: 0,
        window_end: 4,
        base_phase: 0.0,
    };
    let fast = FastSegment {
        inv_length: 1.0,
        base_const: 1.0,
        phasor: super::StepPhasor {
            cos: 1.0,
            sin: 0.0,
            dtheta_abs: 1.0e3,
            grid_phase_err: 0.0,
        },
        gauss: None,
    };
    let ctx = RangeHitContext {
        state_index: 1,
        previous: &base_state,
        current: &base_state,
        range_dot_t: 1.0e12,
        range_dot_n: 0.0,
        q0: 1000.0,
        inv_abs_q0: 0.001,
        ratio: 1.0,
        launch_angle_degrees: 0.0,
        frequency_hz: 1000.0 / (2.0 * std::f64::consts::PI),
        angular_frequency: 1000.0,
    };
    // A small fraction obtained by cancelling two large projected terms.
    assert!(super::range_fast_field_plan(&depths, &geom, &ctx, &fast).is_none());
    let prev = RayState {
        position_m: [0.0, 0.0],
        ..base_state
    };
    let ctx = RangeHitContext {
        previous: &prev,
        range_dot_t: 0.0,
        ..ctx
    };
    let geom = Segment {
        delta_time: Complex64::new(0.0, 0.0),
        length: 0.95,
        ..geom
    };
    let fast = FastSegment {
        inv_length: 1.0 / 0.95,
        ..fast
    };
    // Multiplication by the reciprocal stays finite where exact division overflows.
    assert!(
        super::range_fast_field_plan(&[f64::from_bits(0x7fee_6666_6666_6666)], &geom, &ctx, &fast)
            .is_none()
    );
    assert!(super::range_fast_field_plan(&[0.45 * f64::MAX], &geom, &ctx, &fast).is_some());
    // The phase domain needs headroom for the exact path's caustic shift.
    let shifted = Segment {
        base_phase: 1.0e7 - 1.0,
        ..geom
    };
    assert!(super::range_fast_field_plan(&depths, &shifted, &ctx, &fast).is_none());
    // No range plan is attempted unless both endpoints passed lossless step setup.
    let lossy = RayState {
        travel_time_s: Complex64::new(0.1, -1.0e-4),
        ..prev
    };
    let grid = super::detect_uniform_depth_grid(&depths).unwrap();
    for (p, c) in [(&lossy, &prev), (&prev, &lossy)] {
        assert!(super::compute_step_phasor(grid, p, c, 0.0, 0.1, 0.1, 1.0e3).is_none());
    }

    // Exact TwoSum captures non-zero rounding remainder on cross-sign large steps.
    let g = super::detect_uniform_depth_grid(&[-1.0e16, 1.0, 1.0e16 + 2.0])
        .expect("nearly-uniform cross-sign grid");
    assert!(
        g.max_step_err >= 1.0,
        "TwoSum must capture rounding remainder of `1.0 - (-1e16)`, got {g:?}"
    );
}

#[test]
fn certified_libm_target_matches_only_release_triples() {
    for target in [
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "x86_64-pc-windows-msvc",
    ] {
        assert!(
            super::is_certified_libm_target(target),
            "expected release target {target} to be certified"
        );
    }
    for target in [
        "aarch64_be-unknown-linux-gnu",
        "aarch64-oe-linux-gnu",
        "x86_64-oe-linux-gnu",
        "x86_64-uwp-windows-msvc",
        "x86_64-win7-windows-msvc",
        "aarch64-pc-windows-msvc",
        "x86_64h-apple-darwin",
        "x86_64-unknown-linux-musl",
        "x86_64-unknown-linux-gnuasan",
        "wasm32-unknown-unknown",
    ] {
        assert!(
            !super::is_certified_libm_target(target),
            "expected non-release target {target} to use exact path"
        );
    }
}

#[test]
fn gauss_recurrence_matches_direct_exp_across_zero_crossings_and_periodic_anchors() {
    let grid = super::UniformDepthGrid {
        dz: 1.0,
        max_step_err: 0.0,
    };
    for (r0, dr, steps) in [
        (-3.9_f64, 0.1_f64, 79_usize),
        (3.8_f64, -0.08_f64, 96_usize),
        (1.25_f64, 0.0_f64, 80_usize),
        (-3.75_f64, 2.5_f64, 4_usize), // positive startup exponent: reciprocal branch
    ] {
        let floor = 0.25;
        let normal_z = dr * floor / grid.dz;
        let step = super::compute_gauss_step(grid, normal_z, floor, 1.0 / floor, 1.0, 1.0)
            .expect("valid near-field gauss step");
        let mut rec = super::GaussRecurrence::new(step);
        for k in 0..steps {
            #[allow(clippy::cast_precision_loss)]
            let r = r0 + (k as f64) * dr;
            let got = rec.next(r);
            assert_eq!(rec.steps, k % 65, "offset {k}");
            if k == 1 && dr > 2.0 {
                assert_eq!(rec.m.to_bits(), (1.0 / (-6.25_f64).exp()).to_bits());
            }
            let exact = (-0.5 * r * r).exp();
            let rel_err = (got - exact).abs() / exact;
            assert!(
                rel_err <= super::GAUSS_STEP_ERR,
                "r0={r0} dr={dr} k={k}: rel_err={rel_err:.3e}"
            );
        }
    }
}

#[test]
fn gauss_recurrence_anchors_at_first_depth_after_a_gap() {
    let grid = super::detect_uniform_depth_grid(&[0.0, 0.25, 0.5]).unwrap();
    let step = super::compute_gauss_step(grid, 1.0, 1.0, 1.0, 1.0, 1.0).unwrap();
    let mut rec = super::GaussRecurrence::new(step);
    rec.next(0.0);
    rec.next(0.25);
    rec.skip(); // omit 0.5, 0.75 and 1.0
    let r = 1.25_f64;
    assert_eq!(rec.next(r).to_bits(), (-0.5 * r * r).exp().to_bits());
    assert_eq!(rec.steps, 0);
    // An invalid direct anchor cannot evaluate exp outside the certified domain.
    rec.skip();
    assert!(rec.next(4.1).is_nan());
    assert!(rec.next(f64::NAN).is_nan());
    assert_eq!(rec.steps, usize::MAX);
}

#[test]
fn compute_gauss_step_rejects_degenerate_floor_large_step_and_grid_drift() {
    let exact_grid = super::UniformDepthGrid {
        dz: 1.0,
        max_step_err: 0.0,
    };
    // Zero floor, an exp argument below -8, and extreme near_base must be rejected.
    assert!(super::compute_gauss_step(exact_grid, 1.0, 0.0, 0.0, 1.0, 1.0).is_none());
    assert!(super::compute_gauss_step(exact_grid, 2.9, 1.0, 1.0, 1.0, 1.0).is_none());
    assert!(super::compute_gauss_step(exact_grid, 1.0, 1.0, 1.0, 1.0e45, 1.0).is_none());
    // Grid drift pushing `grid_gauss_err > 1e-10` must disable the recurrence.
    let drifted = super::UniformDepthGrid {
        dz: 1.0,
        max_step_err: 1.0e-12,
    };
    assert!(super::compute_gauss_step(drifted, 0.5, 1.0, 1.0, 1.0, 1.0).is_none());
}
