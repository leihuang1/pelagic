//! Per-thread counters and exact-path override for numerical regression tests.
use std::cell::Cell;

#[derive(Clone, Copy, Default, Debug)]
pub(in crate::solver) struct FastPathTelemetry {
    pub(in crate::solver) recurrence_steps: usize,
    pub(in crate::solver) reanchors_after_interval: usize,
    pub(in crate::solver) caustic_rotation_steps: usize,
    pub(in crate::solver) caustic_rotation_anchors: usize,
    pub(in crate::solver) fast_far_field_hits: usize,
    pub(in crate::solver) gauss_recurrence_steps: usize,
    pub(in crate::solver) gauss_reanchors_after_interval: usize,
    pub(in crate::solver) fast_near_field_hits: usize,
    pub(in crate::solver) fast_plan_attempts: usize,
    pub(in crate::solver) certified_field_hits: usize,
    pub(in crate::solver) cold_boundary_hits: usize,
    pub(in crate::solver) cold_rounding_hits: usize,
}

thread_local! {
    static FAST_PATH_TELEMETRY: Cell<FastPathTelemetry> = Cell::default();
    static FORCE_EXACT_CARTESIAN: Cell<bool> = const { Cell::new(false) };
}

pub(in crate::solver) fn reset_fast_path_telemetry() {
    FAST_PATH_TELEMETRY.with(|cell| cell.set(FastPathTelemetry::default()));
}

pub(in crate::solver) fn read_fast_path_telemetry() -> FastPathTelemetry {
    FAST_PATH_TELEMETRY.with(Cell::get)
}

pub(super) fn observe(f: impl FnOnce(&mut FastPathTelemetry)) {
    FAST_PATH_TELEMETRY.with(|cell| {
        let mut t = cell.get();
        f(&mut t);
        cell.set(t);
    });
}

/// Compare against the same platform's scalar libm. Use inside a 1-thread solve.
pub(in crate::solver) fn with_forced_exact_cartesian<T>(f: impl FnOnce() -> T) -> T {
    FORCE_EXACT_CARTESIAN.with(|cell| {
        struct Reset<'a>(&'a Cell<bool>, bool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.set(self.1);
            }
        }
        let _guard = Reset(cell, cell.replace(true));
        f()
    })
}

pub(super) fn force_exact_cartesian() -> bool {
    FORCE_EXACT_CARTESIAN.with(Cell::get)
}
