use super::{
    coherent_field_contribution, crosses_caustic, depth_window, exp, incoherent_field_contribution,
    spacing,
};
use num_complex::{Complex32, Complex64};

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
                        let ref_c = amp * exp(Complex64::new(0.0, -1.0) * (omega * delay - phase));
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
