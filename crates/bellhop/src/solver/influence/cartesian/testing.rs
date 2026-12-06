#[derive(Clone, Copy, Default, Debug)]
pub(in crate::solver) struct FastPathTelemetry {
    pub(in crate::solver) fast_field_rays: usize,
    pub(in crate::solver) recurrence_steps: usize,
    pub(in crate::solver) reanchors_after_interval: usize,
    pub(in crate::solver) caustic_rotation_steps: usize,
    pub(in crate::solver) caustic_rotation_anchors: usize,
    pub(in crate::solver) fast_far_field_hits: usize,
    pub(in crate::solver) fast_near_field_hits: usize,
    pub(in crate::solver) certified_field_hits: usize,
    pub(in crate::solver) cold_boundary_hits: usize,
    pub(in crate::solver) cold_rounding_hits: usize,
}

thread_local! {
    static FAST_PATH_TELEMETRY: std::cell::Cell<FastPathTelemetry> =
        const { std::cell::Cell::new(FastPathTelemetry {
            fast_field_rays: 0,
            recurrence_steps: 0,
            reanchors_after_interval: 0,
            caustic_rotation_steps: 0,
            caustic_rotation_anchors: 0,
            fast_far_field_hits: 0,
            fast_near_field_hits: 0,
            certified_field_hits: 0,
            cold_boundary_hits: 0,
            cold_rounding_hits: 0,
        }) };
    static FORCE_EXACT_P1: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(in crate::solver) fn reset_fast_path_telemetry() {
    FAST_PATH_TELEMETRY.with(|cell| cell.set(FastPathTelemetry::default()));
}

pub(in crate::solver) fn read_fast_path_telemetry() -> FastPathTelemetry {
    FAST_PATH_TELEMETRY.with(std::cell::Cell::get)
}

pub(in crate::solver) fn bump_fast_path_telemetry(f: impl FnOnce(&mut FastPathTelemetry)) {
    FAST_PATH_TELEMETRY.with(|cell| {
        let mut t = cell.get();
        f(&mut t);
        cell.set(t);
    });
}

/// Runs `f` on the current thread with the P2 Cartesian fast paths disabled so
/// tests can compare P2 against same-platform exact P1 without hardcoded
/// platform-specific libm hex expectations. Call inside single-threaded scope
/// (`parallelism::with_threads(NonZeroUsize::MIN, ...)`).
pub(in crate::solver) fn with_forced_exact_p1<T>(f: impl FnOnce() -> T) -> T {
    FORCE_EXACT_P1.with(|cell| {
        struct Reset<'a>(&'a std::cell::Cell<bool>, bool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.set(self.1);
            }
        }
        let _guard = Reset(cell, cell.replace(true));
        f()
    })
}

#[inline(always)]
#[allow(clippy::inline_always)]
pub(super) fn force_exact_p1() -> bool {
    FORCE_EXACT_P1.with(std::cell::Cell::get)
}
