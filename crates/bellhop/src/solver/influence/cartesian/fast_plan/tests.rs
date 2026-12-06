use super::{Complex64, RayState};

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
