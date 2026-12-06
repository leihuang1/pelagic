use super::*;
use crate::solver::influence::apply;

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
        let mut writer = FieldRunWriter::new(&mut runs, &mut values, exact_limit, &mut full, None);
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
