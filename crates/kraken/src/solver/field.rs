//! Range-dependent 2D FIELD propagation.
use super::{FIELD_RANGE_LANES, MIN_LANE_RANGES};
use crate::case::MAX_SEQUENCE_VALUES;
use crate::parallelism::map_window as solve_window;
use crate::solver::{double, elastic::complex_speed, error, single, source_pattern_scale};
use crate::{
    Case, DiagnosticReport, FieldCase, FieldPropagation, ModeAddition, ModeSet, PressureField,
    ProfileSimulationResult, SourceGeometry,
};
use num_complex::{Complex, Complex32, Complex64};

// Range factors and mode amplitudes are held for blocks of at most this many
// values (1 MiB of complex doubles), so memory stays near a direct march;
// larger tables gain little. Receiver rows write directly into the result.
const TABLE_VALUES: usize = 1 << 16;
// Eight f64 complex sums leave room for interpolation in AVX2's registers.
const ADIABATIC_RANGE_LANES: usize = 8;
// Full groups beat scalar rows with many modes on M4; partial groups have little margin.
const MIN_ADIABATIC_RANGES: usize = ADIABATIC_RANGE_LANES;
// Amortize boundary-projection thread starts over several output modes.
const PROJECT_CHUNK: usize = 16;

// Solves per thread in one window: a surplus lets faster cores take more of them.
const SOLVES_PER_THREAD: usize = 4;
// Finished results one window may hold, with a factor of two for estimation error.
// Solver scratch is separate, so this limits speculation, not process memory.
const SOLVE_AHEAD_BYTES: usize = 128 * 1024 * 1024;

fn mode_storage_bytes(depths: usize, modes: usize) -> usize {
    size_of::<ModeSet>()
        .saturating_add(depths.saturating_mul(size_of::<f64>()))
        .saturating_add(
            modes.saturating_mul(
                size_of::<crate::NormalMode>()
                    .saturating_add(depths.saturating_mul(size_of::<Complex64>())),
            ),
        )
}

fn mode_set_bytes(set: &ModeSet) -> usize {
    mode_storage_bytes(set.sampled_depths_m.len(), set.modes.len())
}

// Predicts frequency blocks' result bytes. Mode shapes dominate a result, and in a
// fixed environment a profile's mode count grows roughly in proportion to frequency,
// so the largest result so far would underestimate blocks at higher frequencies.
#[derive(Default)]
struct FrequencyEstimate {
    modes_per_hz: Vec<f64>,
}

impl FrequencyEstimate {
    #[allow(clippy::cast_precision_loss)]
    fn observe(&mut self, sets: &[ModeSet]) {
        for (index, set) in sets.iter().enumerate() {
            // One mode gives a first, empty spectrum a nonzero growth estimate.
            let rate = set.modes.len().max(1) as f64 / set.frequency_hz;
            if let Some(previous) = self.modes_per_hz.get_mut(index) {
                *previous = previous.max(rate);
            } else {
                self.modes_per_hz.push(rate);
            }
        }
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn bytes(&self, case: &FieldCase) -> usize {
        let first = &case.profiles[0];
        let field = first
            .source_depths_m
            .len()
            .saturating_mul(first.receiver_depths_m.len())
            .saturating_mul(first.receiver_ranges_m.len())
            .saturating_mul(size_of::<Complex64>());
        case.profiles
            .iter()
            .enumerate()
            .map(|(index, profile)| {
                let rate = self
                    .modes_per_hz
                    .get(index)
                    .copied()
                    .unwrap_or(f64::INFINITY);
                // mode_limit caps FIELD synthesis, not the modes stored in a result.
                let modes =
                    ((rate * profile.frequency_hz).round() as usize).min(crate::MAX_MODE_LIMIT);
                mode_storage_bytes(profile.mode_sample_depths_m.len(), modes)
            })
            .fold(field, usize::saturating_add)
    }

    // Admits consecutive blocks while their predicted results, doubled for
    // estimation error, fit in the budget; an oversized block still runs alone.
    fn window_len(&self, cases: &[FieldCase], independent: bool) -> usize {
        let cap = window_cap(cases.len(), independent, !self.modes_per_hz.is_empty());
        let mut bytes = 0_usize;
        for (index, case) in cases[..cap].iter().enumerate() {
            bytes = bytes.saturating_add(self.bytes(case).saturating_mul(2));
            if bytes > SOLVE_AHEAD_BYTES {
                return index.max(1);
            }
        }
        cap
    }
}

fn independent_profiles(case: &FieldCase) -> bool {
    !case.profiles.iter().any(crate::solver::carries_mode_count)
}

// With nothing solved yet, one solve gets every thread: its size is unknown, and
// the first result then arrives as soon as it can.
fn window_cap(remaining: usize, independent: bool, solved: bool) -> usize {
    let threads = crate::parallelism::threads().min(crate::parallelism::MAX_WORKERS);
    if solved && independent && threads > 1 {
        remaining.min(threads * SOLVES_PER_THREAD)
    } else {
        remaining.min(1)
    }
}

// Profile windows judge each result by twice the largest so far.
fn solve_window_len(remaining: usize, independent: bool, largest: Option<usize>) -> usize {
    let fits = SOLVE_AHEAD_BYTES / largest.unwrap_or(0).saturating_mul(2).max(1);
    window_cap(remaining, independent, largest.is_some()).min(fits.max(1))
}

/// Compute every profile's modes and synthesize one range-dependent field.
/// # Errors
/// Returns modal, cumulative storage/work or non-finite pressure diagnostics.
pub fn solve_field(case: &FieldCase) -> Result<ProfileSimulationResult, DiagnosticReport> {
    let mut root_limit = crate::MAX_MODE_LIMIT;
    solve_field_with_limit(case, &mut root_limit)
}

/// Solve ordered frequency blocks, stopping after the first failed block.
/// Blocks must share one mode solver; a mismatch yields `KR0201` without solving it.
/// With two or more threads, independent blocks after the first solve together on demand,
/// sharing the budget, so a failure or cancellation can discard later blocks already
/// solved.
/// Real finite-elastic KRAKEN stays sequential, retaining Solve2's search bound, and
/// so, conservatively, does elastic-top KRAKEN; separate calls to `solve_field` start
/// separate reference runs.
#[allow(clippy::missing_panics_doc)] // FieldCase construction guarantees a nonempty sequence
pub fn solve_frequencies(
    cases: &[FieldCase],
) -> impl Iterator<Item = Result<ProfileSimulationResult, DiagnosticReport>> + '_ {
    let independent = cases.iter().all(independent_profiles);
    let mut root_limit = crate::MAX_MODE_LIMIT;
    let mut estimate = FrequencyEstimate::default();
    let mut next = 0;
    let mut pending = Vec::new().into_iter();
    let mut stopped = false;
    std::iter::from_fn(move || {
        if stopped || next == cases.len() {
            return None;
        }
        if cases[next].profiles[0].mode_solver == cases[0].profiles[0].mode_solver
            && let Err(report) = crate::cancellation::check()
        {
            stopped = true;
            pending = Vec::new().into_iter();
            return Some(Err(report));
        }
        if pending.len() == 0 {
            let count = estimate.window_len(&cases[next..], independent);
            pending = solve_window(count, |offset| {
                let case = &cases[next + offset];
                if case.profiles[0].mode_solver != cases[0].profiles[0].mode_solver {
                    return Err(error(
                        "KR0201",
                        "frequency blocks must share the same mode solver",
                        "mode_solver",
                    ));
                }
                let mut limit = root_limit;
                solve_field_with_limit(case, &mut limit)
            })
            .into_iter();
        }
        next += 1;
        let result = pending.next()?.and_then(|result| {
            // Cancellation can also arrive while the window was solving.
            crate::cancellation::check()?;
            root_limit = result.modes.last().unwrap().modes.len();
            estimate.observe(&result.modes);
            Ok(result)
        });
        if result.is_err() {
            stopped = true;
            pending = Vec::new().into_iter();
        }
        Some(result)
    })
}

#[allow(clippy::too_many_lines)] // FieldCase construction guarantees a nonempty sequence
fn solve_field_with_limit(
    case: &FieldCase,
    root_limit: &mut usize,
) -> Result<ProfileSimulationResult, DiagnosticReport> {
    crate::cancellation::check()?;
    if case.propagation == FieldPropagation::RangeIndependent {
        let result = crate::solver::solve_with_limit(&case.profiles[0], *root_limit)?;
        *root_limit = result.modes.modes.len();
        return Ok(ProfileSimulationResult {
            modes: vec![result.modes],
            field: result.field,
        });
    }
    let independent = independent_profiles(case);
    let mut modes = Vec::with_capacity(case.profiles.len());
    let mut shapes = 0;
    let mut largest_bytes = None;
    while modes.len() < case.profiles.len() {
        let start = modes.len();
        let window = solve_window_len(case.profiles.len() - start, independent, largest_bytes);
        let sets = solve_window(window, |offset| {
            crate::solver::solve_modes(&case.profiles[start + offset], *root_limit)
        });
        for (offset, set) in sets.into_iter().enumerate() {
            let set = set.map_err(|mut report| {
                let index = start + offset;
                for d in &mut report.diagnostics {
                    d.field = format!("profiles[{index}].{}", d.field);
                }
                report
            })?;
            *root_limit = set.modes.len();
            shapes += set.modes.len() * set.sampled_depths_m.len();
            if shapes > MAX_SEQUENCE_VALUES {
                return Err(error(
                    "KR0302",
                    "profile mode shapes exceed the cumulative storage limit",
                    "profiles",
                ));
            }
            largest_bytes = largest_bytes.max(Some(mode_set_bytes(&set)));
            modes.push(set);
        }
    }
    let first = &case.profiles[0];
    let samples =
        first.source_depths_m.len() * first.receiver_depths_m.len() * first.receiver_ranges_m.len();
    let largest = modes.iter().map(|m| m.modes.len()).max().unwrap_or(0);
    let coupling_work = if case.propagation == FieldPropagation::Coupled {
        modes
            .windows(2)
            .zip(case.profiles.windows(2))
            .map(|(m, p)| {
                let left = m[0].modes.len();
                let right = m[1].modes.len();
                let grid = m[0].sampled_depths_m.len() + m[1].sampled_depths_m.len();
                // Pressure tabulation, retabulation/projection, two half-space tails,
                // and receiver interpolation; no dense coupling matrix is stored.
                left.saturating_mul(m[0].sampled_depths_m.len())
                    .saturating_add((left + right).saturating_mul(grid))
                    .saturating_add(2_usize.saturating_mul(left).saturating_mul(right))
                    .saturating_add(right.saturating_mul(p[1].receiver_depths_m.len()))
            })
            .fold(0_usize, usize::saturating_add)
            .saturating_mul(first.source_depths_m.len())
    } else {
        0
    };
    if samples > crate::MAX_FIELD_SAMPLES
        || samples
            .saturating_mul(largest)
            .saturating_add(coupling_work)
            > crate::solver::MAX_FIELD_WORK
    {
        return Err(error(
            "KR0302",
            "profile FIELD exceeds the cumulative modal-operation limit",
            "field_grid",
        ));
    }
    let pressure = synthesize(case, &modes, samples, TABLE_VALUES)?;
    Ok(ProfileSimulationResult {
        modes,
        field: PressureField {
            source_depths_m: first.source_depths_m.clone(),
            receiver_depths_m: first.receiver_depths_m.clone(),
            receiver_ranges_m: first.receiver_ranges_m.clone(),
            receiver_offsets_m: first.receiver_offsets_m.clone(),
            pressure,
        },
    })
}

/// The pressure of every source block, holding at most about `table_values`
/// per-range modal terms per table; the size never changes the result.
fn synthesize(
    case: &FieldCase,
    modes: &[ModeSet],
    samples: usize,
    table_values: usize,
) -> Result<Vec<Complex64>, DiagnosticReport> {
    let first = &case.profiles[0];
    let mut pressure = vec![Complex64::new(0.0, 0.0); samples];
    for (source, &depth) in first.source_depths_m.iter().enumerate() {
        let count = modes[0].modes.len().min(first.mode_limit);
        let excitation: Vec<_> = modes[0]
            .modes
            .iter()
            .take(count)
            .map(|mode| {
                let shape = sample(&modes[0], mode, depth);
                if source == 0 && !first.source_pattern.is_empty() {
                    shape
                        * source_pattern_scale(first, single(mode.horizontal_wavenumber_rad_per_m))
                } else {
                    shape
                }
            })
            .collect();
        let block = &mut pressure[source * samples / first.source_depths_m.len()
            ..(source + 1) * samples / first.source_depths_m.len()];
        match case.propagation {
            FieldPropagation::Adiabatic => {
                adiabatic(case, modes, &excitation, block, table_values)?;
            }
            FieldPropagation::Coupled => coupled(case, modes, &excitation, block, table_values)?,
            FieldPropagation::RangeIndependent => unreachable!(),
        }
    }
    if pressure
        .iter()
        .any(|p| !p.re.is_finite() || !p.im.is_finite())
    {
        return Err(error(
            "KR0302",
            "field pressure is not finite",
            "field_grid",
        ));
    }
    Ok(pressure)
}

#[allow(clippy::approx_constant)]
fn factor() -> Complex32 {
    let pi = 3.141_592_6_f32;
    Complex32::new(0.0, 1.0) * (2.0 * pi).sqrt() * Complex32::from_polar(1.0, pi * 0.25)
}

fn sample(set: &ModeSet, mode: &crate::NormalMode, depth: f64) -> Complex32 {
    sample_at(mode, bracket(set, depth))
}

/// The upper sample and single-precision weight for `depth`; `None` when the
/// set has one sample. Shared by every mode of the set.
#[allow(clippy::cast_possible_truncation)]
fn bracket(set: &ModeSet, depth: f64) -> Option<(usize, f32)> {
    let z = &set.sampled_depths_m;
    if z.len() == 1 {
        return None;
    }
    let upper = z.partition_point(|d| *d < depth).clamp(1, z.len() - 1);
    let w = (depth as f32 - z[upper - 1] as f32) / (z[upper] as f32 - z[upper - 1] as f32);
    Some((upper, w))
}

fn sample_at(mode: &crate::NormalMode, bracket: Option<(usize, f32)>) -> Complex32 {
    let Some((upper, w)) = bracket else {
        return single(mode.eigenfunction[0]);
    };
    let left = single(mode.eigenfunction[upper - 1]);
    left + w * (single(mode.eigenfunction[upper]) - left)
}

#[allow(clippy::cast_possible_truncation)]
fn interpolate(left: Complex32, right: Complex32, w: f64) -> Complex32 {
    single(double(left) + w * double(right - left))
}

// Reuse each range group's table across several receiver depths.
const MAX_DEPTH_TILE: usize = 16;
// Target sampled modes per tile (2048 values ≈ 16–32 KiB for base+slope or shapes).
const TILE_MODAL_VALUES: usize = 2048;

fn depth_tile_len(mode_count: usize) -> usize {
    (TILE_MODAL_VALUES / mode_count.max(1)).clamp(1, MAX_DEPTH_TILE)
}

/// Fill a block of `len` ranges from `start` directly in the result, tiling
/// receiver depths for cache reuse. Workers retain their heap scratch between
/// tiles. Callers discard pressure on error.
fn fill_row_tiles<S>(
    pressure: &mut [Complex64],
    depths: &[f64],
    range_count: usize,
    (start, len): (usize, usize),
    mode_count: usize,
    init: impl Fn() -> S + Sync,
    tile: impl Fn(&mut S, &[f64], &mut [Complex64]) -> Result<(), DiagnosticReport> + Sync,
) -> Result<(), DiagnosticReport> {
    debug_assert_eq!(pressure.len(), depths.len() * range_count);
    debug_assert!(start + len <= range_count);
    let tile_len = depth_tile_len(mode_count);
    let run_chunk = |scratch: &mut S, depths: &[f64], output: &mut [Complex64]| {
        for (depths, output) in depths
            .chunks(tile_len)
            .zip(output.chunks_mut(tile_len.saturating_mul(range_count)))
        {
            tile(scratch, depths, output)?;
            // Also observe a cancellation during the last sums of the final tile.
            crate::cancellation::check()?;
        }
        Ok(())
    };
    let threads = crate::parallelism::threads();
    if threads == 1 {
        let mut scratch = init();
        return run_chunk(&mut scratch, depths, pressure);
    }
    // Two profile samples and one modal sum at every range.
    let row_work = len.saturating_mul(mode_count.max(1)).saturating_mul(3);
    let min_group = (crate::parallelism::INLINE_WORK / row_work.max(1)).max(1);
    let target_group = depths
        .len()
        .div_ceil(threads.saturating_mul(4))
        .clamp(1, tile_len);
    let group = min_group.max(target_group);
    let groups = depths
        .chunks(group)
        .zip(pressure.chunks_mut(group.saturating_mul(range_count)));
    crate::parallelism::try_for_each_init(
        groups,
        depths.len().saturating_mul(row_work),
        init,
        |scratch, (depths, output)| run_chunk(scratch, depths, output),
    )
}

// Parent scheduler retained only for the independent pre-tiling row/march oracles.
#[cfg(test)]
fn fill_rows(
    pressure: &mut [Complex64],
    depths: &[f64],
    range_count: usize,
    (start, len): (usize, usize),
    mode_count: usize,
    row: impl Fn(f64, &mut [Complex64]) + Sync,
) -> Result<(), DiagnosticReport> {
    debug_assert_eq!(pressure.len(), depths.len() * range_count);
    let fill = |(&depth, output): (&f64, &mut [Complex64])| {
        crate::cancellation::check()?;
        row(depth, &mut output[start..][..len]);
        Ok(())
    };
    if crate::parallelism::threads() == 1 {
        return depths
            .iter()
            .zip(pressure.chunks_mut(range_count))
            .try_for_each(fill);
    }
    // Two profile samples and one modal sum at every range.
    let row_work = len.saturating_mul(mode_count.max(1)).saturating_mul(3);
    let group = (crate::parallelism::INLINE_WORK / row_work.max(1)).max(1);
    let groups = depths
        .chunks(group)
        .zip(pressure.chunks_mut(group.saturating_mul(range_count)));
    crate::parallelism::try_for_each(
        groups,
        depths.len().saturating_mul(row_work),
        |(depths, output)| {
            depths
                .iter()
                .zip(output.chunks_mut(range_count))
                .try_for_each(fill)
        },
    )
}

/// One same-profile group; padding is charged to the table, not the output.
struct RangeGroup {
    start: usize,
    len: usize,
    segment: usize,
    lanes: bool,
}

fn range_blocks<'a, const LANES: usize>(
    ranges: &'a [f64],
    boundaries: &'a [f64],
    capacity: usize,
    min_lane_ranges: usize,
) -> impl Iterator<Item = Vec<RangeGroup>> + 'a {
    let mut start = 0;
    std::iter::from_fn(move || {
        if start == ranges.len() {
            return None;
        }
        let mut remaining = capacity.max(1);
        let mut groups = Vec::new();
        while start < ranges.len() && remaining > 0 {
            let segment = boundaries.partition_point(|&boundary| ranges[start] > boundary);
            let len = boundaries
                .get(segment)
                .map_or(ranges.len() - start, |&boundary| {
                    ranges[start..].partition_point(|&range| range <= boundary)
                })
                .min(LANES)
                .min(remaining);
            let lanes = len >= min_lane_ranges && remaining >= LANES;
            groups.push(RangeGroup {
                start,
                len,
                segment,
                lanes,
            });
            remaining -= if lanes { LANES } else { len };
            start += len;
        }
        Some(groups)
    })
}

/// Amplitudes/factors have one layout, never a scalar table plus its transpose.
enum RangeValues<T = f32, const LANES: usize = FIELD_RANGE_LANES> {
    Scalar(Vec<Complex<T>>),
    Lanes(Vec<super::RangePhaseLanes<T, LANES>>),
}

impl<T: Copy + Default, const LANES: usize> RangeValues<T, LANES> {
    fn new(group: &RangeGroup, modes: usize) -> Self {
        if group.lanes {
            Self::Lanes(
                (0..modes)
                    .map(|_| super::RangePhaseLanes {
                        re: [T::default(); LANES],
                        im: [T::default(); LANES],
                    })
                    .collect(),
            )
        } else {
            Self::Scalar(Vec::with_capacity(group.len * modes))
        }
    }

    fn mode_count(&self, group_len: usize) -> usize {
        match self {
            Self::Scalar(table) => table.len() / group_len.max(1),
            Self::Lanes(table) => table.len(),
        }
    }

    fn push_range(&mut self, lane: usize, values: impl Iterator<Item = Complex<T>>) {
        match self {
            Self::Scalar(table) => table.extend(values),
            Self::Lanes(table) => {
                for (mode, value) in table.iter_mut().zip(values) {
                    mode.re[lane] = value.re;
                    mode.im[lane] = value.im;
                }
            }
        }
    }
}

impl<const LANES: usize> RangeValues<f64, LANES> {
    fn all_finite(&self) -> bool {
        match self {
            Self::Scalar(table) => table.iter().all(|v| v.re.is_finite() && v.im.is_finite()),
            Self::Lanes(table) => table.iter().all(|lane| {
                lane.re.iter().all(|v| v.is_finite()) && lane.im.iter().all(|v| v.is_finite())
            }),
        }
    }
}

impl<const LANES: usize> RangeValues<f32, LANES> {
    fn all_finite(&self) -> bool {
        match self {
            Self::Scalar(table) => table.iter().all(|v| v.re.is_finite() && v.im.is_finite()),
            Self::Lanes(table) => table.iter().all(|lane| {
                lane.re.iter().all(|v| v.is_finite()) && lane.im.iter().all(|v| v.is_finite())
            }),
        }
    }
}

/// One receiver range of the adiabatic march: the profiles it lies between,
/// its weight, and a term per mode: the phase integral, then the range factor.
struct AdiabaticRange {
    segment: usize,
    right: usize,
    w: f64,
    range: f64,
    terms: Vec<Complex64>,
}

impl AdiabaticRange {
    /// Each mode's range factor, without changing the march's conversion points.
    #[allow(clippy::float_cmp)]
    fn factors<'a>(
        &'a self,
        first: &'a Case,
        modes: &'a [ModeSet],
        constants: &'a [Complex64],
    ) -> impl Iterator<Item = Complex64> + 'a {
        let incoherent = first.mode_addition == ModeAddition::Incoherent;
        self.terms.iter().enumerate().map(move |(m, integral)| {
            let k = interpolate(
                single(modes[self.segment].modes[m].horizontal_wavenumber_rad_per_m),
                single(modes[self.right].modes[m].horizontal_wavenumber_rad_per_m),
                self.w,
            );
            let phase = Complex64::new(integral.im, if incoherent { 0.0 } else { -integral.re });
            let h = constants[m]
                * if incoherent {
                    phase.exp()
                } else {
                    double(single(phase.exp()))
                };
            match first.source_geometry {
                SourceGeometry::Line => h / double(k),
                SourceGeometry::Point if self.range == 0.0 => Complex64::new(0.0, 0.0),
                SourceGeometry::Point => h / (double(k) * self.range).sqrt(),
                SourceGeometry::ScaledCylindrical => h / double(k.sqrt()),
            }
        })
    }
}

struct AdiabaticGroup {
    weights: [f64; ADIABATIC_RANGE_LANES],
    factors: RangeValues<f64, ADIABATIC_RANGE_LANES>,
    all_finite: bool,
}

#[derive(Default)]
struct AdiabaticTileScratch {
    base_re: Vec<f64>,
    slope_re: Vec<f64>,
    base_complex: Vec<Complex64>,
    slope_complex: Vec<Complex64>,
}

impl AdiabaticTileScratch {
    fn backfill_real(&mut self, count: usize) {
        self.base_complex.extend(
            self.base_re[..count]
                .iter()
                .map(|&re| Complex64::new(re, 0.0)),
        );
        self.slope_complex.extend(
            self.slope_re[..count]
                .iter()
                .map(|&re| Complex64::new(re, 0.0)),
        );
    }
}

/// Real-eigenfunction fast path: when `base`, `slope`, `weights`, and `table`
/// are finite with zero imaginary eigenfunction parts, `Complex64(s, +0.0) * term`
/// has the exact same IEEE-754 sum bits as `s * term.re`, `s * term.im` because
/// coherent accumulators start at `+0.0` (so never become `-0.0`) and incoherent
/// squares discard zero signs.
///
/// Kept outlined and returning split `(re, im)` arrays so LLVM vectorizes across
/// the `LANES` range dimension instead of pairing `(re[lane], im[lane])` scalarly.
#[inline(never)]
#[allow(clippy::needless_range_loop, clippy::cast_possible_truncation)]
fn adiabatic_lanes_real<const LANES: usize>(
    base: &[f64],
    slope: &[f64],
    weights: &[f64; LANES],
    table: &[super::RangePhaseLanes<f64, LANES>],
    incoherent: bool,
) -> ([f32; LANES], [f32; LANES]) {
    if incoherent {
        // f64::sum starts at -0.0; sqrt(-0.0) == -0.0 when mode count is zero.
        let mut re = [-0.0_f64; LANES];
        for ((&base, &slope), term) in base.iter().zip(slope).zip(table) {
            let mut interp = [0.0_f64; LANES];
            for lane in 0..LANES {
                interp[lane] = base + weights[lane] * slope;
            }
            let mut shape_f32 = [0.0_f32; LANES];
            for lane in 0..LANES {
                shape_f32[lane] = interp[lane] as f32;
            }
            let mut shape = [0.0_f64; LANES];
            for lane in 0..LANES {
                shape[lane] = f64::from(shape_f32[lane]);
            }
            let mut tr = [0.0_f64; LANES];
            let mut ti = [0.0_f64; LANES];
            for lane in 0..LANES {
                tr[lane] = shape[lane] * term.re[lane];
            }
            for lane in 0..LANES {
                ti[lane] = shape[lane] * term.im[lane];
            }
            for lane in 0..LANES {
                re[lane] += tr[lane] * tr[lane] + ti[lane] * ti[lane];
            }
        }
        return (
            std::array::from_fn(|lane| re[lane].sqrt() as f32),
            [0.0_f32; LANES],
        );
    }
    let mut re = [0.0_f64; LANES];
    let mut im = [0.0_f64; LANES];
    for ((&base, &slope), term) in base.iter().zip(slope).zip(table) {
        let mut interp = [0.0_f64; LANES];
        for lane in 0..LANES {
            interp[lane] = base + weights[lane] * slope;
        }
        let mut shape_f32 = [0.0_f32; LANES];
        for lane in 0..LANES {
            shape_f32[lane] = interp[lane] as f32;
        }
        let mut shape = [0.0_f64; LANES];
        for lane in 0..LANES {
            shape[lane] = f64::from(shape_f32[lane]);
        }
        for lane in 0..LANES {
            re[lane] += shape[lane] * term.re[lane];
        }
        for lane in 0..LANES {
            im[lane] += shape[lane] * term.im[lane];
        }
    }
    (
        std::array::from_fn(|lane| re[lane] as f32),
        std::array::from_fn(|lane| im[lane] as f32),
    )
}

fn adiabatic_lanes<const LANES: usize>(
    base: &[Complex64],
    slope: &[Complex64],
    weights: &[f64; LANES],
    table: &[super::RangePhaseLanes<f64, LANES>],
    incoherent: bool,
) -> [Complex64; LANES] {
    // f64::sum starts at -0.0; Complex64::sum starts at +0.0.
    let mut re = [if incoherent { -0.0 } else { 0.0 }; LANES];
    let mut im = [0.0; LANES];
    for ((&base, &slope), term) in base.iter().zip(slope).zip(table) {
        for lane in 0..LANES {
            let contribution = double(single(base + weights[lane] * slope))
                * Complex64::new(term.re[lane], term.im[lane]);
            if incoherent {
                re[lane] += contribution.norm_sqr();
            } else {
                re[lane] += contribution.re;
                im[lane] += contribution.im;
            }
        }
    }
    std::array::from_fn(|lane| {
        double(single(if incoherent {
            Complex64::new(re[lane].sqrt(), 0.0)
        } else {
            Complex64::new(re[lane], im[lane])
        }))
    })
}

#[allow(clippy::cast_possible_truncation)]
fn adiabatic_scalar_real(
    base: &[f64],
    slope: &[f64],
    weights: &[f64; ADIABATIC_RANGE_LANES],
    table: &[Complex64],
    group_len: usize,
    incoherent: bool,
    output: &mut [Complex64],
) {
    let count = table.len() / group_len;
    for (i, dst) in output.iter_mut().enumerate().take(group_len) {
        let w = weights[i];
        let terms = &table[i * count..(i + 1) * count];
        if incoherent {
            let mut sum = -0.0_f64;
            for ((&base, &slope), term) in base.iter().zip(slope).zip(terms) {
                let s = f64::from((base + w * slope) as f32);
                let r = s * term.re;
                let im = s * term.im;
                sum += r * r + im * im;
            }
            *dst = Complex64::new(f64::from(sum.sqrt() as f32), 0.0);
        } else {
            let mut re = 0.0_f64;
            let mut im = 0.0_f64;
            for ((&base, &slope), term) in base.iter().zip(slope).zip(terms) {
                let s = f64::from((base + w * slope) as f32);
                re += s * term.re;
                im += s * term.im;
            }
            *dst = double(single(Complex64::new(re, im)));
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn adiabatic_tile(
    scratch: &mut AdiabaticTileScratch,
    groups: &[RangeGroup],
    factors: &[AdiabaticGroup],
    modes: &[ModeSet],
    depths: &[f64],
    range_count: usize,
    incoherent: bool,
    output: &mut [Complex64],
) -> Result<(), DiagnosticReport> {
    let tile_depths = depths.len();
    let mut run_start = 0;
    while run_start < groups.len() {
        let segment = groups[run_start].segment;
        let mut run_end = run_start + 1;
        while run_end < groups.len() && groups[run_end].segment == segment {
            run_end += 1;
        }
        let right = (segment + 1).min(modes.len() - 1);
        let run_modes = groups[run_start..run_end]
            .iter()
            .zip(&factors[run_start..run_end])
            .map(|(g, f)| f.factors.mode_count(g.len))
            .max()
            .unwrap_or(0)
            .min(modes[segment].modes.len())
            .min(modes[right].modes.len());
        let left_modes = &modes[segment].modes[..run_modes];
        let right_modes = &modes[right].modes[..run_modes];

        scratch.base_re.clear();
        scratch.slope_re.clear();
        scratch.base_complex.clear();
        scratch.slope_complex.clear();
        scratch
            .base_re
            .reserve(tile_depths.saturating_mul(run_modes));
        scratch
            .slope_re
            .reserve(tile_depths.saturating_mul(run_modes));

        let mut real_rows = tile_depths;
        for (row, &depth) in depths.iter().enumerate() {
            crate::cancellation::check()?;
            let left_at = bracket(&modes[segment], depth);
            let right_at = bracket(&modes[right], depth);
            let mut imag_bits = 0_u32;
            let mut finite = true;
            for (left, right) in left_modes.iter().zip(right_modes) {
                let left = sample_at(left, left_at);
                let right = sample_at(right, right_at);
                imag_bits |= left.im.to_bits() | right.im.to_bits();
                let slope = right.re - left.re;
                finite &= left.re.is_finite() && right.re.is_finite() && slope.is_finite();
                scratch.base_re.push(f64::from(left.re));
                scratch.slope_re.push(f64::from(slope));
            }
            if imag_bits != 0 || !finite {
                real_rows = row;
                break;
            }
        }
        let real_tile = real_rows == tile_depths;
        if !real_tile {
            scratch
                .base_complex
                .reserve(tile_depths.saturating_mul(run_modes));
            scratch
                .slope_complex
                .reserve(tile_depths.saturating_mul(run_modes));
            // Only complete, verified real rows may be reconstructed with +0i.
            scratch.backfill_real(real_rows * run_modes);
            for &depth in &depths[real_rows..] {
                crate::cancellation::check()?;
                let left_at = bracket(&modes[segment], depth);
                let right_at = bracket(&modes[right], depth);
                for (left, right) in left_modes.iter().zip(right_modes) {
                    let left = sample_at(left, left_at);
                    let right = sample_at(right, right_at);
                    scratch.base_complex.push(double(left));
                    scratch.slope_complex.push(double(right - left));
                }
            }
        }

        for (group, group_factors) in groups[run_start..run_end]
            .iter()
            .zip(&factors[run_start..run_end])
        {
            let real_group = real_tile && group_factors.all_finite;
            if !real_group && scratch.base_complex.is_empty() {
                scratch.backfill_real(tile_depths * run_modes);
            }
            match &group_factors.factors {
                RangeValues::Lanes(table) => {
                    crate::cancellation::check()?;
                    for row in 0..tile_depths {
                        let base_offset = row * run_modes;
                        let dst = &mut output[row * range_count + group.start..][..group.len];
                        if real_group {
                            let (re, im) = adiabatic_lanes_real(
                                &scratch.base_re[base_offset..][..run_modes],
                                &scratch.slope_re[base_offset..][..run_modes],
                                &group_factors.weights,
                                table,
                                incoherent,
                            );
                            for (lane, out) in dst.iter_mut().enumerate() {
                                *out = Complex64::new(f64::from(re[lane]), f64::from(im[lane]));
                            }
                        } else {
                            let values = adiabatic_lanes(
                                &scratch.base_complex[base_offset..][..run_modes],
                                &scratch.slope_complex[base_offset..][..run_modes],
                                &group_factors.weights,
                                table,
                                incoherent,
                            );
                            dst.copy_from_slice(&values[..group.len]);
                        }
                    }
                }
                RangeValues::Scalar(table) => {
                    let count = table.len() / group.len;
                    for row in 0..tile_depths {
                        let base_offset = row * run_modes;
                        crate::cancellation::check()?;
                        let dst = &mut output[row * range_count + group.start..][..group.len];
                        if real_group {
                            adiabatic_scalar_real(
                                &scratch.base_re[base_offset..][..run_modes],
                                &scratch.slope_re[base_offset..][..run_modes],
                                &group_factors.weights,
                                table,
                                group.len,
                                incoherent,
                                dst,
                            );
                        } else {
                            let base = &scratch.base_complex[base_offset..][..run_modes];
                            let slope = &scratch.slope_complex[base_offset..][..run_modes];
                            for (i, value) in dst.iter_mut().enumerate().take(group.len) {
                                let contributions = base
                                    .iter()
                                    .zip(slope)
                                    .zip(&table[i * count..(i + 1) * count])
                                    .map(|((&base, &slope), term)| {
                                        double(single(base + group_factors.weights[i] * slope))
                                            * term
                                    });
                                *value = double(single(if incoherent {
                                    Complex64::new(
                                        contributions.map(|p| p.norm_sqr()).sum::<f64>().sqrt(),
                                        0.0,
                                    )
                                } else {
                                    contributions.sum()
                                }));
                            }
                        }
                    }
                }
            }
        }
        run_start = run_end;
    }
    Ok(())
}

/// One receiver depth's pressure at each range of a block, from its range factors.
#[cfg(test)]
fn adiabatic_row<'a>(
    groups: &'a [RangeGroup],
    factors: &'a [AdiabaticGroup],
    modes: &'a [ModeSet],
    depth: f64,
    incoherent: bool,
) -> impl Iterator<Item = Complex64> + 'a {
    // Each mode's shape at this depth in both profiles, as interpolate() takes them.
    let mut profile = None;
    let (mut base, mut slope) = (Vec::new(), Vec::new());
    groups
        .iter()
        .zip(factors)
        .flat_map(move |(group, factors)| {
            if profile != Some(group.segment) {
                profile = Some(group.segment);
                let right = (group.segment + 1).min(modes.len() - 1);
                let left_at = bracket(&modes[group.segment], depth);
                let right_at = bracket(&modes[right], depth);
                (base, slope) = modes[group.segment]
                    .modes
                    .iter()
                    .zip(&modes[right].modes)
                    .map(|(left, right)| {
                        let left = sample_at(left, left_at);
                        (double(left), double(sample_at(right, right_at) - left))
                    })
                    .unzip();
            }
            let values = match &factors.factors {
                RangeValues::Scalar(table) => {
                    let count = table.len() / group.len;
                    let mut values = [Complex64::new(0.0, 0.0); ADIABATIC_RANGE_LANES];
                    for (i, value) in values.iter_mut().enumerate().take(group.len) {
                        let contributions = base
                            .iter()
                            .zip(&slope)
                            .zip(&table[i * count..(i + 1) * count])
                            .map(|((&base, &slope), term)| {
                                double(single(base + factors.weights[i] * slope)) * term
                            });
                        *value = double(single(if incoherent {
                            Complex64::new(
                                contributions.map(|p| p.norm_sqr()).sum::<f64>().sqrt(),
                                0.0,
                            )
                        } else {
                            contributions.sum()
                        }));
                    }
                    values
                }
                RangeValues::Lanes(table) => {
                    adiabatic_lanes(&base, &slope, &factors.weights, table, incoherent)
                }
            };
            values.into_iter().take(group.len)
        })
}

#[allow(clippy::too_many_lines)]
fn adiabatic(
    case: &FieldCase,
    modes: &[ModeSet],
    excitation: &[Complex32],
    pressure: &mut [Complex64],
    table_values: usize,
) -> Result<(), DiagnosticReport> {
    let first = &case.profiles[0];
    let incoherent = first.mode_addition == ModeAddition::Incoherent;
    let mut count = excitation.len().min(modes[1].modes.len());
    let largest = modes.iter().map(|m| m.modes.len()).max().unwrap_or(0);
    let constants: Vec<_> = excitation.iter().map(|s| double(factor() * s)).collect();
    let mut integral = vec![Complex64::new(0.0, 0.0); excitation.len()];
    let mut segment = 0;
    let mut previous = 0.0_f64;
    let range_count = first.receiver_ranges_m.len();
    let capacity = (table_values.min(super::PHASE_TABLE_VALUES) / excitation.len().max(1)).max(1);
    for groups in range_blocks::<ADIABATIC_RANGE_LANES>(
        &first.receiver_ranges_m,
        &case.ranges_m[1..],
        capacity,
        MIN_ADIABATIC_RANGES,
    ) {
        let start = groups[0].start;
        let len = groups.iter().map(|g| g.len).sum();
        let ranges = &first.receiver_ranges_m[start..][..len];
        // The phase integral runs on from range to range, so the march is sequential.
        let mut steps = Vec::with_capacity(ranges.len());
        for &range in ranges {
            crate::cancellation::check()?;
            let mut left = previous.max(case.ranges_m[segment]);
            while segment + 1 < modes.len() && range > case.ranges_m[segment + 1] {
                let boundary = case.ranges_m[segment + 1];
                integrate(
                    modes,
                    &case.ranges_m,
                    segment,
                    left,
                    boundary,
                    &mut integral[..count],
                );
                left = boundary;
                segment += 1;
                if segment + 1 < modes.len() {
                    count = count.min(modes[segment + 1].modes.len());
                }
            }
            integrate(
                modes,
                &case.ranges_m,
                segment,
                left,
                range,
                &mut integral[..count],
            );
            let right = (segment + 1).min(modes.len() - 1);
            let w = if right == segment {
                0.0
            } else {
                (range - case.ranges_m[segment]) / (case.ranges_m[right] - case.ranges_m[segment])
            };
            steps.push(AdiabaticRange {
                segment,
                right,
                w,
                range,
                terms: integral[..count].to_vec(),
            });
            previous = range;
        }
        let factors = crate::parallelism::map(
            groups.len(),
            ranges.len().saturating_mul(excitation.len()),
            |index| {
                let group = &groups[index];
                let steps = &steps[group.start - start..][..group.len];
                let mut factors = AdiabaticGroup {
                    weights: [0.0; ADIABATIC_RANGE_LANES],
                    factors: RangeValues::new(group, steps[0].terms.len()),
                    all_finite: true,
                };
                for (lane, step) in steps.iter().enumerate() {
                    factors.weights[lane] = step.w;
                    factors.all_finite &= step.w.is_finite();
                    factors
                        .factors
                        .push_range(lane, step.factors(first, modes, &constants));
                }
                factors.all_finite &= factors.factors.all_finite();
                factors
            },
        );
        drop(steps);
        fill_row_tiles(
            pressure,
            &first.receiver_depths_m,
            range_count,
            (start, len),
            largest,
            AdiabaticTileScratch::default,
            |scratch, depths, output| {
                adiabatic_tile(
                    scratch,
                    &groups,
                    &factors,
                    modes,
                    depths,
                    range_count,
                    incoherent,
                    output,
                )
            },
        )?;
    }
    Ok(())
}

fn integrate(
    modes: &[ModeSet],
    ranges: &[f64],
    segment: usize,
    left: f64,
    right: f64,
    integral: &mut [Complex64],
) {
    let next = (segment + 1).min(modes.len() - 1);
    let w = if next == segment {
        0.0
    } else {
        (right.midpoint(left) - ranges[segment]) / (ranges[next] - ranges[segment])
    };
    for (m, sum) in integral.iter_mut().enumerate() {
        let k = interpolate(
            single(modes[segment].modes[m].horizontal_wavenumber_rad_per_m),
            single(modes[next].modes[m].horizontal_wavenumber_rad_per_m),
            w,
        );
        *sum += double(k) * (right - left);
    }
}

struct CoupledGroup {
    amplitudes: RangeValues,
    all_finite: bool,
}

#[derive(Default)]
struct CoupledTileScratch {
    shapes_re: Vec<f32>,
    shapes_complex: Vec<Complex32>,
}

/// Real-eigenfunction fast path for coupled mode summation: halves inner-loop
/// FP operations while keeping exact IEEE-754 sum bits on finite inputs.
#[allow(clippy::needless_range_loop)]
fn coupled_lanes_real(
    shapes: &[f32],
    table: &[super::RangePhaseLanes<f32, FIELD_RANGE_LANES>],
) -> ([f32; FIELD_RANGE_LANES], [f32; FIELD_RANGE_LANES]) {
    let mut re = [0.0_f32; FIELD_RANGE_LANES];
    let mut im = [0.0_f32; FIELD_RANGE_LANES];
    for (a, &shape) in table.iter().zip(shapes) {
        for lane in 0..FIELD_RANGE_LANES {
            re[lane] += a.re[lane] * shape;
        }
        for lane in 0..FIELD_RANGE_LANES {
            im[lane] += a.im[lane] * shape;
        }
    }
    (re, im)
}

#[allow(clippy::needless_range_loop)]
fn coupled_lanes_complex(
    shapes: &[Complex32],
    table: &[super::RangePhaseLanes<f32, FIELD_RANGE_LANES>],
) -> ([f32; FIELD_RANGE_LANES], [f32; FIELD_RANGE_LANES]) {
    let mut re = [0.0_f32; FIELD_RANGE_LANES];
    let mut im = [0.0_f32; FIELD_RANGE_LANES];
    for (a, shape) in table.iter().zip(shapes) {
        for lane in 0..FIELD_RANGE_LANES {
            let contribution = Complex32::new(a.re[lane], a.im[lane]) * shape;
            re[lane] += contribution.re;
            im[lane] += contribution.im;
        }
    }
    (re, im)
}

/// Tile of receiver depths' coupled pressure, retaining f32 modal addition order.
#[allow(clippy::float_cmp, clippy::too_many_arguments, clippy::too_many_lines)]
fn coupled_tile(
    scratch: &mut CoupledTileScratch,
    groups: &[RangeGroup],
    amplitudes: &[CoupledGroup],
    modes: &[ModeSet],
    first: &Case,
    range_sqrt: &[f64],
    block_start: usize,
    depths: &[f64],
    range_count: usize,
    output: &mut [Complex64],
) -> Result<(), DiagnosticReport> {
    let tile_depths = depths.len();
    let point = first.source_geometry == SourceGeometry::Point;
    let finish = |sum: Complex32, sqrt_range: f64| {
        double(if point && sqrt_range != 0.0 {
            single(double(sum) / sqrt_range)
        } else {
            sum
        })
    };
    let mut run_start = 0;
    while run_start < groups.len() {
        let segment = groups[run_start].segment;
        let mut run_end = run_start + 1;
        while run_end < groups.len() && groups[run_end].segment == segment {
            run_end += 1;
        }
        let set = &modes[segment];
        let run_modes = groups[run_start..run_end]
            .iter()
            .zip(&amplitudes[run_start..run_end])
            .map(|(g, a)| a.amplitudes.mode_count(g.len))
            .max()
            .unwrap_or(0)
            .min(set.modes.len());
        let seg_modes = &set.modes[..run_modes];

        scratch.shapes_re.clear();
        scratch.shapes_complex.clear();
        scratch
            .shapes_re
            .reserve(tile_depths.saturating_mul(run_modes));

        let mut real_rows = tile_depths;
        for (row, &depth) in depths.iter().enumerate() {
            crate::cancellation::check()?;
            let at = bracket(set, depth);
            let mut imag_bits = 0_u32;
            let mut finite = true;
            for mode in seg_modes {
                let s = sample_at(mode, at);
                imag_bits |= s.im.to_bits();
                finite &= s.re.is_finite();
                scratch.shapes_re.push(s.re);
            }
            if imag_bits != 0 || !finite {
                real_rows = row;
                break;
            }
        }
        let real_tile = real_rows == tile_depths;
        if !real_tile {
            scratch
                .shapes_complex
                .reserve(tile_depths.saturating_mul(run_modes));
            scratch.shapes_complex.extend(
                scratch.shapes_re[..real_rows * run_modes]
                    .iter()
                    .map(|&re| Complex32::new(re, 0.0)),
            );
            for &depth in &depths[real_rows..] {
                crate::cancellation::check()?;
                let at = bracket(set, depth);
                for mode in seg_modes {
                    scratch.shapes_complex.push(sample_at(mode, at));
                }
            }
        }

        for (group, group_amp) in groups[run_start..run_end]
            .iter()
            .zip(&amplitudes[run_start..run_end])
        {
            let sqrts = &range_sqrt[group.start - block_start..][..group.len];
            let real_group = real_tile && group_amp.all_finite;
            if !real_group && scratch.shapes_complex.is_empty() {
                scratch
                    .shapes_complex
                    .extend(scratch.shapes_re.iter().map(|&re| Complex32::new(re, 0.0)));
            }
            match &group_amp.amplitudes {
                RangeValues::Lanes(table) => {
                    crate::cancellation::check()?;
                    for row in 0..tile_depths {
                        let base_offset = row * run_modes;
                        let (re, im) = if real_group {
                            coupled_lanes_real(
                                &scratch.shapes_re[base_offset..][..run_modes],
                                table,
                            )
                        } else {
                            coupled_lanes_complex(
                                &scratch.shapes_complex[base_offset..][..run_modes],
                                table,
                            )
                        };
                        let values = &mut output[row * range_count + group.start..][..group.len];
                        for (lane, &sqrt_r) in sqrts.iter().enumerate() {
                            values[lane] = finish(Complex32::new(re[lane], im[lane]), sqrt_r);
                        }
                    }
                }
                RangeValues::Scalar(table) => {
                    let count = table.len() / group.len;
                    for row in 0..tile_depths {
                        let base_offset = row * run_modes;
                        let values = &mut output[row * range_count + group.start..][..group.len];
                        crate::cancellation::check()?;
                        if real_group {
                            let shapes = &scratch.shapes_re[base_offset..][..run_modes];
                            for (i, &sqrt_r) in sqrts.iter().enumerate() {
                                let terms = &table[i * count..(i + 1) * count];
                                let mut re = 0.0_f32;
                                let mut im = 0.0_f32;
                                for (a, &shape) in terms.iter().zip(shapes) {
                                    re += a.re * shape;
                                    im += a.im * shape;
                                }
                                values[i] = finish(Complex32::new(re, im), sqrt_r);
                            }
                        } else {
                            let shapes = &scratch.shapes_complex[base_offset..][..run_modes];
                            for (i, &sqrt_r) in sqrts.iter().enumerate() {
                                let terms = &table[i * count..(i + 1) * count];
                                let sum =
                                    terms.iter().zip(shapes).map(|(a, shape)| a * shape).sum();
                                values[i] = finish(sum, sqrt_r);
                            }
                        }
                    }
                }
            }
        }
        run_start = run_end;
    }
    Ok(())
}

#[allow(clippy::too_many_lines, clippy::float_cmp)]
fn coupled(
    case: &FieldCase,
    modes: &[ModeSet],
    excitation: &[Complex32],
    pressure: &mut [Complex64],
    table_values: usize,
) -> Result<(), DiagnosticReport> {
    let first = &case.profiles[0];
    let mut a: Vec<_> = excitation
        .iter()
        .zip(&modes[0].modes)
        .map(|(s, m)| {
            let k = single(m.horizontal_wavenumber_rad_per_m);
            if first.source_geometry == SourceGeometry::Line {
                factor() / Complex32::new(0.0, 1.0) * s / k
            } else {
                factor() * s / k.sqrt()
            }
        })
        .collect();
    let mut segment = 0;
    let mut previous = 0.0;
    let range_count = first.receiver_ranges_m.len();
    let largest = modes.iter().map(|m| m.modes.len()).max().unwrap_or(0);
    let boundaries: Vec<_> = case
        .ranges_m
        .windows(2)
        .map(|r| r[0].midpoint(r[1]))
        .collect();
    let capacity = (table_values.min(super::PHASE_TABLE_VALUES) / largest.max(1)).max(1);
    for groups in range_blocks::<FIELD_RANGE_LANES>(
        &first.receiver_ranges_m,
        &boundaries,
        capacity,
        MIN_LANE_RANGES,
    ) {
        // Write each marched amplitude directly into its final scalar/lane layout.
        let mut amplitudes = Vec::with_capacity(groups.len());
        for group in &groups {
            let ranges = &first.receiver_ranges_m[group.start..][..group.len];
            crate::cancellation::check()?;
            while segment < group.segment {
                let boundary = boundaries[segment];
                advance(&mut a, &modes[segment], boundary - previous);
                a = project(
                    &case.profiles[segment],
                    &case.profiles[segment + 1],
                    &modes[segment],
                    &modes[segment + 1],
                    &a,
                )?;
                previous = boundary;
                segment += 1;
            }
            let count = a.len().min(modes[segment].modes.len());
            let mut table = RangeValues::new(group, count);
            for (lane, &range) in ranges.iter().enumerate() {
                crate::cancellation::check()?;
                advance(&mut a, &modes[segment], range - previous);
                table.push_range(lane, a[..count].iter().copied());
                previous = range;
            }
            let all_finite = table.all_finite();
            amplitudes.push(CoupledGroup {
                amplitudes: table,
                all_finite,
            });
        }
        let block_start = groups[0].start;
        let block_len: usize = groups.iter().map(|g| g.len).sum();
        let range_sqrt: Vec<f64> = first.receiver_ranges_m[block_start..][..block_len]
            .iter()
            .map(|&r| if r == 0.0 { 0.0 } else { r.sqrt() })
            .collect();
        fill_row_tiles(
            pressure,
            &first.receiver_depths_m,
            range_count,
            (block_start, block_len),
            largest,
            CoupledTileScratch::default,
            |scratch, depths, output| {
                coupled_tile(
                    scratch,
                    &groups,
                    &amplitudes,
                    modes,
                    first,
                    &range_sqrt,
                    block_start,
                    depths,
                    range_count,
                    output,
                )
            },
        )?;
    }
    Ok(())
}

fn advance(a: &mut [Complex32], modes: &ModeSet, distance: f64) {
    for (a, m) in a.iter_mut().zip(&modes.modes) {
        let ik = Complex32::new(0.0, -1.0) * single(m.horizontal_wavenumber_rad_per_m);
        *a = single(double(*a) * (double(ik) * distance).exp());
    }
}

#[allow(clippy::approx_constant, clippy::cast_possible_truncation)]
fn gamma(case: &Case, mode: &crate::NormalMode, top: bool) -> Complex32 {
    let boundary = if top {
        &case.surface_boundary
    } else {
        &case.bottom_boundary
    };
    if !boundary.is_half_space() {
        return Complex32::new(0.0, 0.0);
    }
    let (cp, loss) = if top {
        (
            case.surface_sound_speed_mps,
            case.surface_attenuation_db_per_wavelength,
        )
    } else {
        (
            case.bottom_sound_speed_mps,
            case.bottom_attenuation_db_per_wavelength,
        )
    };
    let cp = single(complex_speed(cp, loss));
    let kb = single(
        (Complex64::new(2.0 * f64::from(3.141_592_6_f32) * case.frequency_hz, 0.0) / double(cp))
            .powi(2),
    );
    let k = single(mode.horizontal_wavenumber_rad_per_m);
    single(crate::solver::complex_modes::pekeris_root(double(
        k * k - kb,
    )))
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::too_many_lines,
    clippy::manual_midpoint
)] // preserve PLeft's f32 density-quadrature grouping
fn project(
    left: &Case,
    right: &Case,
    lm: &ModeSet,
    rm: &ModeSet,
    a: &[Complex32],
) -> Result<Vec<Complex32>, DiagnosticReport> {
    let mut z: Vec<_> = rm.sampled_depths_m.iter().map(|&z| z as f32).collect();
    for &depth in &lm.sampled_depths_m {
        if depth as f32 > *z.last().unwrap_or(&0.0) {
            z.push(depth as f32);
        }
    }
    let pl: Vec<Complex32> = (0..lm.sampled_depths_m.len())
        .map(|iz| {
            a.iter()
                .zip(&lm.modes)
                .map(|(a, m)| a * single(m.eigenfunction[iz]))
                .sum()
        })
        .collect();
    let lz: Vec<_> = lm.sampled_depths_m.iter().map(|&z| z as f32).collect();
    let bottom = right.fluid_bottom_depth_m() as f32;
    let top = right.fluid_top_depth_m() as f32;
    let mut medium = 0;
    let layers: Vec<_> = crate::solver::layers::iter(right).collect();
    let mut density = layers[0].density as f32;
    let mut p = Vec::with_capacity(z.len());
    for (iz, &depth) in z.iter().enumerate() {
        crate::cancellation::check()?;
        if depth < top {
            density = right.surface_density_g_cm3 as f32;
        } else if depth > bottom {
            density = right.bottom_density_g_cm3 as f32;
        } else if medium + 1 < layers.len() && depth > layers[medium].bottom as f32 {
            medium += 1;
            density = layers[medium].density as f32;
        }
        let below = layers[medium].bottom as f32;
        let density_below = layers
            .get(medium + 1)
            .map_or(right.bottom_density_g_cm3 as f32, |l| l.density as f32);
        let value = if (depth > left.fluid_bottom_depth_m() as f32
            && !right.bottom_boundary.is_half_space())
            || (depth < left.fluid_top_depth_m() as f32 && !right.surface_boundary.is_half_space())
        {
            Complex32::new(0.0, 0.0)
        } else if depth > left.fluid_bottom_depth_m() as f32 {
            a.iter()
                .zip(&lm.modes)
                .map(|(a, m)| {
                    a * single(*m.eigenfunction.last().unwrap())
                        * (-gamma(left, m, false) * (depth - left.fluid_bottom_depth_m() as f32))
                            .exp()
                })
                .sum()
        } else if depth < left.fluid_top_depth_m() as f32 {
            a.iter()
                .zip(&lm.modes)
                .map(|(a, m)| {
                    a * single(m.eigenfunction[0])
                        * (-gamma(left, m, true) * (left.fluid_top_depth_m() as f32 - depth)).exp()
                })
                .sum()
        } else {
            let upper = lz.partition_point(|&d| d < depth).clamp(1, lz.len() - 1);
            pl[upper - 1]
                + (depth - lz[upper - 1]) / (lz[upper] - lz[upper - 1])
                    * (pl[upper] - pl[upper - 1])
        };
        let h = if iz == 0 {
            0.5 * (z[1] - z[0]) / density
        } else if iz + 1 == z.len() {
            0.5 * (depth - z[iz - 1]) / density
        } else if z[iz - 1] < below && z[iz + 1] > below {
            0.5 * (z[iz + 1] / density_below - z[iz - 1] / density - below / density_below
                + below / density)
        } else {
            0.5 * (z[iz + 1] - z[iz - 1]) / density
        };
        p.push(h * value);
    }
    let project_mode = |mode: &crate::NormalMode| {
        crate::cancellation::check()?;
        let mut sum: Complex32 = p
            .iter()
            .enumerate()
            .map(|(iz, p)| {
                let phi = if iz < mode.eigenfunction.len() {
                    single(mode.eigenfunction[iz])
                } else if right.bottom_boundary.is_half_space() {
                    single(*mode.eigenfunction.last().unwrap())
                        * (-gamma(right, mode, false) * (z[iz] - bottom)).exp()
                } else {
                    Complex32::new(0.0, 0.0)
                };
                p * phi
            })
            .sum();
        for (top_side, boundary, density, depth) in [
            (
                true,
                &right.surface_boundary,
                right.surface_density_g_cm3,
                right.fluid_top_depth_m(),
            ),
            (
                false,
                &right.bottom_boundary,
                right.bottom_density_g_cm3,
                right.fluid_bottom_depth_m(),
            ),
        ] {
            if boundary.is_half_space() {
                let edge = if top_side { 0 } else { z.len() - 1 };
                let phi_r = single(if top_side {
                    mode.eigenfunction[0]
                } else {
                    *mode.eigenfunction.last().unwrap()
                });
                let gr = gamma(right, mode, top_side);
                let fr = phi_r / density as f32 * (-gr * (z[edge] - depth as f32)).exp();
                let dl = if top_side {
                    left.fluid_top_depth_m()
                } else {
                    left.fluid_bottom_depth_m()
                } as f32;
                let tail: Complex32 = a
                    .iter()
                    .zip(&lm.modes)
                    .map(|(a, m)| {
                        let gl = gamma(left, m, top_side);
                        let phi_l = single(if top_side {
                            m.eigenfunction[0]
                        } else {
                            *m.eigenfunction.last().unwrap()
                        });
                        a * phi_l * (-gl * (z[edge] - dl)).exp() / (gl + gr)
                    })
                    .sum();
                sum += fr * tail;
            }
        }
        Ok::<_, DiagnosticReport>(sum)
    };
    let chunks: Vec<_> = rm.modes.chunks(PROJECT_CHUNK).collect();
    let mut projected = Vec::with_capacity(rm.modes.len());
    for chunk in crate::parallelism::map(
        chunks.len(),
        rm.modes.len().saturating_mul(p.len()),
        |index| {
            chunks[index]
                .iter()
                .map(project_mode)
                .collect::<Result<Vec<_>, _>>()
        },
    ) {
        projected.extend(chunk?);
    }
    Ok(projected)
}

#[cfg(test)]
#[test]
fn table_size_never_changes_the_range_dependent_field() {
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for (stem, addition, geometry) in [
        ("ProfilesAd", ModeAddition::Coherent, SourceGeometry::Point),
        ("ProfilesAd", ModeAddition::Incoherent, SourceGeometry::Line),
        (
            "ProfilesAd",
            ModeAddition::Coherent,
            SourceGeometry::ScaledCylindrical,
        ),
        ("ProfilesCm", ModeAddition::Coherent, SourceGeometry::Point),
        ("ProfilesCm", ModeAddition::Coherent, SourceGeometry::Line),
    ] {
        let root = fixtures.join(stem);
        let field = crate::legacy::load_field_cases(
            root.with_extension("env"),
            root.with_extension("flp"),
            crate::ModeSolver::Kraken,
        )
        .unwrap()
        .remove(0);
        let profiles = field
            .profiles
            .iter()
            .map(|profile| {
                let mut input = profile.clone().into_definition();
                input.source_depths_m = vec![75.0, 25.0, 50.0];
                input.mode_addition = addition;
                input.source_geometry = geometry;
                Case::from_definition(input).unwrap()
            })
            .collect();
        let case = FieldCase::new(profiles, field.ranges_m, field.propagation).unwrap();
        let expected = solve_field(&case).unwrap();
        let largest = expected.modes.iter().map(|m| m.modes.len()).max().unwrap();
        // One value per table puts each range in a block of its own.
        for table_values in [1, 2, largest, 3 * largest + 1] {
            let pressure = synthesize(
                &case,
                &expected.modes,
                expected.field.pressure.len(),
                table_values,
            );
            assert_eq!(
                format!("{pressure:?}"),
                format!("{:?}", Ok::<_, DiagnosticReport>(&expected.field.pressure)),
                "{stem} {addition:?} {geometry:?} with {table_values}-value tables"
            );
        }
    }
}

#[cfg(test)]
mod range_lane_tests {
    use super::*;
    use std::num::NonZeroUsize;

    fn bits(values: &[Complex64]) -> Vec<(u64, u64)> {
        values
            .iter()
            .map(|p| (p.re.to_bits(), p.im.to_bits()))
            .collect()
    }

    #[test]
    fn direct_and_parallel_rows_keep_pressure_bits_and_block_offsets() {
        let depths = [1.0, 2.0, 3.0, 4.0, 5.0];
        let mut expected = vec![Complex64::new(-1.0, -0.0); 7 * depths.len()];
        for (iz, depth) in depths.into_iter().enumerate() {
            for ir in 0..3 {
                expected[iz * 7 + 2 + ir] =
                    Complex64::new(depth, f64::from(u32::try_from(ir).unwrap()));
            }
        }
        for threads in [1, 4] {
            let mut pressure = vec![Complex64::new(-1.0, -0.0); expected.len()];
            crate::parallelism::with_threads(NonZeroUsize::new(threads).unwrap(), || {
                fill_row_tiles(
                    &mut pressure,
                    &depths,
                    7,
                    (2, 3),
                    32,
                    || (),
                    |(), depths, output| {
                        for (&depth, row) in depths.iter().zip(output.chunks_mut(7)) {
                            for (ir, value) in (0..3).zip(&mut row[2..5]) {
                                *value = Complex64::new(depth, f64::from(ir));
                            }
                        }
                        Ok(())
                    },
                )
                .unwrap();
            });
            assert_eq!(bits(&pressure), bits(&expected));
        }
    }

    #[test]
    fn cancellation_during_evaluation_of_the_final_tile_is_reported() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        for threads in [1, 4] {
            let token = Arc::new(AtomicBool::new(false));
            let mut pressure = vec![Complex64::new(-1.0, 0.0); 6];
            let report = crate::cancellation::with_token(token.clone(), || {
                crate::parallelism::with_threads(NonZeroUsize::new(threads).unwrap(), || {
                    // Tiny rows share one remainder group, inline even with a parallel budget.
                    fill_row_tiles(
                        &mut pressure,
                        &[1.0, 2.0, 3.0],
                        2,
                        (0, 2),
                        1,
                        || (),
                        |(), depths, output| {
                            assert_eq!(depths.len(), 3);
                            for (&depth, row) in depths.iter().zip(output.chunks_mut(2)) {
                                row.fill(Complex64::new(depth, 0.0));
                                token.store(true, Ordering::Relaxed);
                            }
                            Ok(())
                        },
                    )
                })
            })
            .unwrap_err();
            assert_eq!(report.diagnostics()[0].code, "KR0304");
            // No contract for the contents of pressure on error.
            assert!(!crate::cancellation::cancelled());
        }
    }

    #[test]
    fn parallel_row_groups_keep_ownership_offsets_bits_and_remainder() {
        use std::sync::{Arc, Mutex, atomic::AtomicBool};
        let depths: Vec<_> = (0..65).map(f64::from).collect();
        let sentinel = Complex64::new(-1.0, -0.0);
        for mode_count in [1024, 4096] {
            let group = (crate::parallelism::INLINE_WORK / (5 * mode_count * 3)).max(1);
            assert_eq!(group, if mode_count == 1024 { 2 } else { 1 });
            let mut pressure = vec![sentinel; depths.len() * 11];
            let calls = Mutex::new(Vec::new());
            let token = Arc::new(AtomicBool::new(false));
            crate::cancellation::with_token(token.clone(), || {
                crate::parallelism::with_threads(NonZeroUsize::new(4).unwrap(), || {
                    // Above INLINE_WORK: four groups must run together, including g > 1.
                    fill_row_tiles(
                        &mut pressure,
                        &depths,
                        11,
                        (3, 5),
                        mode_count,
                        || (),
                        |(), depths, output| {
                            assert_eq!(crate::parallelism::threads(), 1);
                            assert!(Arc::ptr_eq(
                                &crate::cancellation::current().unwrap(),
                                &token
                            ));
                            for (&depth, row) in depths.iter().zip(output.chunks_mut(11)) {
                                calls
                                    .lock()
                                    .unwrap()
                                    .push((depth, std::thread::current().id()));
                                let deadline =
                                    std::time::Instant::now() + std::time::Duration::from_secs(30);
                                while calls.lock().unwrap().len() < 4 {
                                    assert!(
                                        std::time::Instant::now() < deadline,
                                        "groups did not run in parallel"
                                    );
                                    std::thread::sleep(std::time::Duration::from_millis(1));
                                }
                                for (range, value) in (0..5).zip(&mut row[3..8]) {
                                    *value = Complex64::new(depth, f64::from(range));
                                }
                            }
                            Ok(())
                        },
                    )
                    .unwrap();
                });
            });
            let mut calls = calls.into_inner().unwrap();
            calls.sort_by(|a, b| a.0.total_cmp(&b.0));
            assert_eq!(
                calls.iter().map(|&(depth, _)| depth).collect::<Vec<_>>(),
                depths,
                "each row is evaluated exactly once, including the remainder"
            );
            for rows in calls.chunks(group) {
                assert!(
                    rows.iter().all(|&(_, thread)| thread == rows[0].1),
                    "a contiguous group belongs to one worker"
                );
            }
            let first_workers: std::collections::HashSet<_> =
                (0..4).map(|index| calls[index * group].1).collect();
            assert_eq!(
                first_workers.len(),
                4,
                "heavy rows must remain separate items"
            );
            for (iz, &depth) in depths.iter().enumerate() {
                for column in 0..11 {
                    let expected = if (3..8).contains(&column) {
                        Complex64::new(depth, f64::from(u32::try_from(column - 3).unwrap()))
                    } else {
                        sentinel
                    };
                    assert_eq!(bits(&pressure[iz * 11 + column..][..1]), bits(&[expected]));
                }
            }
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "assertion `left == right` failed")]
    fn short_pressure_buffer_is_rejected_before_evaluating_rows() {
        crate::parallelism::with_threads(NonZeroUsize::new(4).unwrap(), || {
            fill_row_tiles(
                &mut [Complex64::new(0.0, 0.0); 4],
                &[1.0, 2.0, 3.0],
                2,
                (0, 2),
                1,
                || (),
                |(), _, _| panic!("tile evaluated before buffer length check"),
            )
            .unwrap();
        });
    }

    #[test]
    fn groups_charge_padding_and_keep_short_segments_scalar() {
        let boundaries = [6.0, 14.0, 23.0, 39.0, 56.0];
        let ranges: Vec<_> = (0..74).map(f64::from).collect();
        let groups = range_blocks::<FIELD_RANGE_LANES>(&ranges, &boundaries, 128, MIN_LANE_RANGES)
            .next()
            .unwrap();
        assert_eq!(
            groups.iter().map(|g| (g.len, g.lanes)).collect::<Vec<_>>(),
            [
                (7, false),
                (8, true),
                (9, true),
                (16, true),
                (16, true),
                (1, false),
                (16, true),
                (1, false)
            ]
        );
        for capacity in [1, 2, 7, 8, 15, 16, 17, 23, 31, 32, 33, 128] {
            let mut next = 0;
            for groups in
                range_blocks::<FIELD_RANGE_LANES>(&ranges, &boundaries, capacity, MIN_LANE_RANGES)
            {
                let charged: usize = groups
                    .iter()
                    .map(|g| if g.lanes { FIELD_RANGE_LANES } else { g.len })
                    .sum();
                assert!(charged <= capacity);
                for group in groups {
                    assert_eq!(group.start, next);
                    assert!(group.len > 0 && group.len <= FIELD_RANGE_LANES);
                    assert!(!group.lanes || group.len >= MIN_LANE_RANGES);
                    for &range in &ranges[group.start..][..group.len] {
                        assert_eq!(group.segment, boundaries.partition_point(|&b| range > b));
                    }
                    next += group.len;
                }
            }
            assert_eq!(next, ranges.len());
        }
    }

    #[test]
    fn adiabatic_groups_charge_padding_and_keep_profile_endpoints_on_the_left() {
        let ranges: Vec<_> = (0..68).map(f64::from).collect();
        let boundaries = [2.0, 6.0, 14.0, 31.0, 48.0];
        for capacity in [1, 3, 4, 7, 8, 9, 15, 16, 17, 31, 32, 128] {
            let mut next = 0;
            for groups in range_blocks::<ADIABATIC_RANGE_LANES>(
                &ranges,
                &boundaries,
                capacity,
                MIN_ADIABATIC_RANGES,
            ) {
                let mut remaining = capacity;
                for group in groups {
                    assert_eq!(group.start, next);
                    assert!(group.len > 0 && group.len <= ADIABATIC_RANGE_LANES);
                    assert_eq!(
                        group.lanes,
                        group.len >= MIN_ADIABATIC_RANGES && remaining >= ADIABATIC_RANGE_LANES
                    );
                    remaining -= if group.lanes {
                        ADIABATIC_RANGE_LANES
                    } else {
                        group.len
                    };
                    for &range in &ranges[group.start..][..group.len] {
                        assert_eq!(group.segment, boundaries.partition_point(|&b| range > b));
                    }
                    next += group.len;
                }
            }
            assert_eq!(next, ranges.len());
        }
    }

    /// The base row, independent of the grouped row and lane kernel.
    fn scalar_adiabatic_row(
        steps: &[AdiabaticRange],
        modes: &[ModeSet],
        depth: f64,
        incoherent: bool,
    ) -> Vec<Complex64> {
        let mut profiles = None;
        let (mut base, mut slope) = (Vec::new(), Vec::new());
        steps
            .iter()
            .map(|step| {
                if profiles != Some((step.segment, step.right)) {
                    profiles = Some((step.segment, step.right));
                    let left_at = bracket(&modes[step.segment], depth);
                    let right_at = bracket(&modes[step.right], depth);
                    (base, slope) = modes[step.segment]
                        .modes
                        .iter()
                        .zip(&modes[step.right].modes)
                        .map(|(left, right)| {
                            let left = sample_at(left, left_at);
                            (double(left), double(sample_at(right, right_at) - left))
                        })
                        .unzip();
                }
                let contributions = base
                    .iter()
                    .zip(&slope)
                    .zip(&step.terms)
                    .map(|((&base, &slope), term)| double(single(base + step.w * slope)) * term);
                double(single(if incoherent {
                    Complex64::new(contributions.map(|p| p.norm_sqr()).sum::<f64>().sqrt(), 0.0)
                } else {
                    contributions.sum()
                }))
            })
            .collect()
    }

    /// The f340749 march and factor builder, using the independent scalar row above.
    mod adiabatic_march_tests {
        use super::{scalar_adiabatic_row as adiabatic_row, *};

        #[rustfmt::skip] // Keep the parent oracle verbatim apart from indentation.
        impl AdiabaticRange {
            /// The range with each mode's phase integral replaced by its range factor.
            #[allow(clippy::float_cmp)]
            fn with_factors(&self, first: &Case, modes: &[ModeSet], constants: &[Complex64]) -> Self {
                let incoherent = first.mode_addition == ModeAddition::Incoherent;
                let factors = self
                    .terms
                    .iter()
                    .enumerate()
                    .map(|(m, integral)| {
                        let k = interpolate(
                            single(modes[self.segment].modes[m].horizontal_wavenumber_rad_per_m),
                            single(modes[self.right].modes[m].horizontal_wavenumber_rad_per_m),
                            self.w,
                        );
                        let phase =
                            Complex64::new(integral.im, if incoherent { 0.0 } else { -integral.re });
                        let h = constants[m]
                            * if incoherent {
                                phase.exp()
                            } else {
                                double(single(phase.exp()))
                            };
                        match first.source_geometry {
                            SourceGeometry::Line => h / double(k),
                            SourceGeometry::Point if self.range == 0.0 => Complex64::new(0.0, 0.0),
                            SourceGeometry::Point => h / (double(k) * self.range).sqrt(),
                            SourceGeometry::ScaledCylindrical => h / double(k.sqrt()),
                        }
                    })
                    .collect();
                Self {
                    terms: factors,
                    ..*self
                }
            }
        }

        #[rustfmt::skip]
        fn adiabatic(
            case: &FieldCase,
            modes: &[ModeSet],
            excitation: &[Complex32],
            pressure: &mut [Complex64],
            table_values: usize,
        ) -> Result<(), DiagnosticReport> {
            let first = &case.profiles[0];
            let incoherent = first.mode_addition == ModeAddition::Incoherent;
            let mut count = excitation.len().min(modes[1].modes.len());
            let largest = modes.iter().map(|m| m.modes.len()).max().unwrap_or(0);
            let constants: Vec<_> = excitation.iter().map(|s| double(factor() * s)).collect();
            let mut integral = vec![Complex64::new(0.0, 0.0); excitation.len()];
            let mut segment = 0;
            let mut previous = 0.0_f64;
            let range_count = first.receiver_ranges_m.len();
            let block_len = (table_values / excitation.len().max(1)).clamp(1, range_count.max(1));
            for (block_index, ranges) in first.receiver_ranges_m.chunks(block_len).enumerate() {
                // The phase integral runs on from range to range, so the march is sequential.
                let mut steps = Vec::with_capacity(ranges.len());
                for &range in ranges {
                    crate::cancellation::check()?;
                    let mut left = previous.max(case.ranges_m[segment]);
                    while segment + 1 < modes.len() && range > case.ranges_m[segment + 1] {
                        let boundary = case.ranges_m[segment + 1];
                        integrate(
                            modes,
                            &case.ranges_m,
                            segment,
                            left,
                            boundary,
                            &mut integral[..count],
                        );
                        left = boundary;
                        segment += 1;
                        if segment + 1 < modes.len() {
                            count = count.min(modes[segment + 1].modes.len());
                        }
                    }
                    integrate(
                        modes,
                        &case.ranges_m,
                        segment,
                        left,
                        range,
                        &mut integral[..count],
                    );
                    let right = (segment + 1).min(modes.len() - 1);
                    let w = if right == segment {
                        0.0
                    } else {
                        (range - case.ranges_m[segment]) / (case.ranges_m[right] - case.ranges_m[segment])
                    };
                    steps.push(AdiabaticRange {
                        segment,
                        right,
                        w,
                        range,
                        terms: integral[..count].to_vec(),
                    });
                    previous = range;
                }
                let steps = crate::parallelism::map(
                    steps.len(),
                    steps.len().saturating_mul(excitation.len()),
                    |index| steps[index].with_factors(first, modes, &constants),
                );
                let block = (block_index * block_len, ranges.len());
                fill_rows(
                    pressure,
                    &first.receiver_depths_m,
                    range_count,
                    block,
                    largest,
                    |depth, output| {
                        for (value, pressure) in adiabatic_row(&steps, modes, depth, incoherent)
                            .into_iter()
                            .zip(output)
                        {
                            *pressure = value;
                        }
                    },
                )?;
            }
            Ok(())
        }

        #[test]
        #[allow(clippy::too_many_lines)]
        fn adiabatic_field_matches_parent_march() {
            let root =
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ProfilesAd");
            let original = crate::legacy::load_field_cases(
                root.with_extension("env"),
                root.with_extension("flp"),
                crate::ModeSolver::Kraken,
            )
            .unwrap()
            .remove(0);
            let solved = solve_field(&original).unwrap();
            // Retain 64 modes initially, then 32; later larger profiles must not restore modes.
            let counts = [64_u16, 96, 32, 96, 48, 80];
            let profile_ranges: Vec<_> = (0..counts.len())
                .map(|i| f64::from(u32::try_from(i).unwrap()) * 1000.0)
                .collect();
            let modes: Vec<_> = counts
                .iter()
                .enumerate()
                .map(|(profile, &count)| {
                    let mut set = solved.modes[profile % solved.modes.len()].clone();
                    set.modes = set
                        .modes
                        .iter()
                        .cycle()
                        .take(usize::from(count))
                        .cloned()
                        .collect();
                    for (index, mode) in set.modes.iter_mut().enumerate() {
                        for value in &mut mode.eigenfunction {
                            value.im = value.re
                                * f64::from(u16::try_from(index + profile + 1).unwrap())
                                / 7.0;
                        }
                    }
                    set
                })
                .collect();
            let excitation: Vec<_> = (0..counts[0])
                .map(|m| Complex32::new(0.3 + f32::from(m) / 7.0, -0.125))
                .collect();
            let grids = [
                // Skip four profiles, then exercise lanes and a scalar tail beyond the last.
                [0.0, 1000.0]
                    .into_iter()
                    .chain((0..17).map(|i| 5500.0 + f64::from(i)))
                    .collect::<Vec<_>>(),
                (0..=1400).map(|i| f64::from(i) * 5.0).collect(),
            ];
            let groups = range_blocks::<ADIABATIC_RANGE_LANES>(
                &grids[1],
                &profile_ranges[1..],
                TABLE_VALUES / excitation.len(),
                MIN_ADIABATIC_RANGES,
            )
            .next()
            .unwrap();
            // The dense first block exceeds parallelism's 32,768-term inline cutoff.
            assert!(groups.len() >= 4);
            assert!(groups.iter().map(|g| g.len).sum::<usize>() * excitation.len() > 1 << 15);
            for ranges in grids {
                for geometry in [
                    SourceGeometry::Point,
                    SourceGeometry::Line,
                    SourceGeometry::ScaledCylindrical,
                ] {
                    for addition in [ModeAddition::Coherent, ModeAddition::Incoherent] {
                        let profiles = (0..counts.len())
                            .map(|i| {
                                let mut input = original.profiles[i % original.profiles.len()]
                                    .clone()
                                    .into_definition();
                                input.receiver_ranges_m.clone_from(&ranges);
                                input.receiver_depths_m = vec![0.0, 31.25, 75.0];
                                input.receiver_offsets_m = vec![0.0; 3];
                                input.source_geometry = geometry;
                                input.mode_addition = addition;
                                input.mode_limit = 128;
                                Case::from_definition(input).unwrap()
                            })
                            .collect();
                        let case = FieldCase::new(
                            profiles,
                            profile_ranges.clone(),
                            FieldPropagation::Adiabatic,
                        )
                        .unwrap();
                        let mut expected = vec![Complex64::new(1.0, 1.0); ranges.len() * 3];
                        adiabatic(&case, &modes, &excitation, &mut expected, TABLE_VALUES).unwrap();
                        let expected = bits(&expected);
                        for threads in [1, 4] {
                            for budget in
                                [7 * excitation.len(), 17 * excitation.len(), TABLE_VALUES]
                            {
                                let mut actual = vec![Complex64::new(1.0, 1.0); expected.len()];
                                crate::parallelism::with_threads(
                                    NonZeroUsize::new(threads).unwrap(),
                                    || {
                                        super::super::adiabatic(
                                            &case,
                                            &modes,
                                            &excitation,
                                            &mut actual,
                                            budget,
                                        )
                                        .unwrap();
                                    },
                                );
                                assert_eq!(
                                    bits(&actual),
                                    expected,
                                    "{} ranges, {geometry:?}, {addition:?}, threads={threads}, budget={budget}",
                                    ranges.len()
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn adiabatic_rows_match_the_base_scalar_row_bits() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ProfilesAd");
        let case = crate::legacy::load_field_cases(
            root.with_extension("env"),
            root.with_extension("flp"),
            crate::ModeSolver::Kraken,
        )
        .unwrap()
        .remove(0);
        let solved = solve_field(&case).unwrap();
        let depths = [0.0, 31.25, 100.0];
        for count in [0, 1, 64] {
            let mut modes = solved.modes.clone();
            for (profile, set) in modes.iter_mut().enumerate() {
                let original = set.modes.clone();
                set.modes = original.iter().cycle().take(count).cloned().collect();
                // Complex shapes exercise both interpolation components and cancellation.
                for (index, mode) in set.modes.iter_mut().enumerate() {
                    for value in &mut mode.eigenfunction {
                        value.im =
                            value.re * f64::from(u32::try_from(index + profile + 1).unwrap()) / 7.0;
                    }
                }
            }
            for len in 1..=17 {
                let ranges: Vec<_> = (0..len * modes.len())
                    .map(|i| f64::from(u32::try_from(i).unwrap()))
                    .collect();
                let boundaries: Vec<_> = (1..modes.len()).map(|i| ranges[i * len - 1]).collect();
                let steps: Vec<_> = ranges
                    .iter()
                    .enumerate()
                    .map(|(i, &range)| {
                        let segment = i / len;
                        AdiabaticRange {
                            segment,
                            right: (segment + 1).min(modes.len() - 1),
                            range,
                            w: f64::from(u32::try_from(i % len).unwrap())
                                / f64::from(u32::try_from(len).unwrap()),
                            terms: (0..count)
                                .map(|m| {
                                    let x = f64::from(u32::try_from(m + i + 1).unwrap());
                                    Complex64::new(x.sin(), x.cos() / 3.0)
                                })
                                .collect(),
                        }
                    })
                    .collect();
                for incoherent in [false, true] {
                    let expected: Vec<_> = depths
                        .iter()
                        .flat_map(|&depth| scalar_adiabatic_row(&steps, &modes, depth, incoherent))
                        .collect();
                    if count == 0 {
                        let zero = if incoherent { -0.0_f64 } else { 0.0 };
                        assert!(expected.iter().all(|p| p.re.to_bits() == zero.to_bits()
                            && p.im.to_bits() == 0.0_f64.to_bits()));
                    }
                    let groups = range_blocks::<ADIABATIC_RANGE_LANES>(
                        &ranges,
                        &boundaries,
                        TABLE_VALUES,
                        MIN_ADIABATIC_RANGES,
                    )
                    .next()
                    .unwrap();
                    let factors: Vec<_> = groups
                        .iter()
                        .map(|group| {
                            let mut factors = AdiabaticGroup {
                                weights: [0.0; ADIABATIC_RANGE_LANES],
                                factors: RangeValues::new(group, count),
                                all_finite: true,
                            };
                            for (lane, step) in steps[group.start..][..group.len].iter().enumerate()
                            {
                                factors.weights[lane] = step.w;
                                factors.all_finite &= step.w.is_finite();
                                factors.factors.push_range(lane, step.terms.iter().copied());
                            }
                            factors.all_finite &= factors.factors.all_finite();
                            factors
                        })
                        .collect();
                    for threads in [1, 4] {
                        let mut pressure = vec![Complex64::new(1.0, 1.0); expected.len()];
                        crate::parallelism::with_threads(
                            NonZeroUsize::new(threads).unwrap(),
                            || {
                                fill_row_tiles(
                                    &mut pressure,
                                    &depths,
                                    ranges.len(),
                                    (0, ranges.len()),
                                    count.max(1),
                                    AdiabaticTileScratch::default,
                                    |scratch, tile_depths, output| {
                                        adiabatic_tile(
                                            scratch,
                                            &groups,
                                            &factors,
                                            &modes,
                                            tile_depths,
                                            ranges.len(),
                                            incoherent,
                                            output,
                                        )
                                    },
                                )
                                .unwrap();
                            },
                        );
                        assert_eq!(
                            bits(&pressure),
                            bits(&expected),
                            "tiled {count} modes, {len} ranges/segment, incoherent={incoherent}, threads={threads}"
                        );
                        let mut pressure = vec![Complex64::new(1.0, 1.0); expected.len()];
                        crate::parallelism::with_threads(
                            NonZeroUsize::new(threads).unwrap(),
                            || {
                                fill_rows(
                                    &mut pressure,
                                    &depths,
                                    ranges.len(),
                                    (0, ranges.len()),
                                    usize::MAX,
                                    |depth, output| {
                                        for (value, pressure) in adiabatic_row(
                                            &groups, &factors, &modes, depth, incoherent,
                                        )
                                        .zip(output)
                                        {
                                            *pressure = value;
                                        }
                                    },
                                )
                                .unwrap();
                            },
                        );
                        assert_eq!(
                            bits(&pressure),
                            bits(&expected),
                            "{count} modes, {len} ranges/segment, incoherent={incoherent}, threads={threads}"
                        );
                    }
                }
            }
        }
    }

    // Compare a single scalar or lane group against the independent complex row.
    // Only the NaN classification, not a particular NaN payload, is portable.
    fn check_adiabatic_group(
        group: &RangeGroup,
        modes: &[ModeSet],
        depths: &[f64],
        terms: &[Complex64],
        incoherent: bool,
    ) -> AdiabaticTileScratch {
        let mut table = RangeValues::new(group, terms.len());
        for lane in 0..group.len {
            table.push_range(lane, terms.iter().copied());
        }
        let factors = AdiabaticGroup {
            weights: [0.5; ADIABATIC_RANGE_LANES],
            all_finite: table.all_finite(),
            factors: table,
        };
        let steps: Vec<_> = (0..group.len)
            .map(|_| AdiabaticRange {
                segment: 0,
                right: 1,
                range: 1.0,
                w: 0.5,
                terms: terms.to_vec(),
            })
            .collect();
        let mut actual = vec![Complex64::default(); depths.len() * group.len];
        let mut scratch = AdiabaticTileScratch::default();
        adiabatic_tile(
            &mut scratch,
            std::slice::from_ref(group),
            &[factors],
            modes,
            depths,
            group.len,
            incoherent,
            &mut actual,
        )
        .unwrap();
        let expected = depths
            .iter()
            .flat_map(|&z| scalar_adiabatic_row(&steps, modes, z, incoherent));
        for (a, e) in actual.iter().zip(expected) {
            for (a, e) in [(a.re, e.re), (a.im, e.im)] {
                if e.is_nan() {
                    assert!(a.is_nan());
                } else {
                    assert_eq!(a.to_bits(), e.to_bits());
                }
            }
        }
        scratch
    }

    fn profiles_ad() -> FieldCase {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ProfilesAd");
        crate::legacy::load_field_cases(
            root.with_extension("env"),
            root.with_extension("flp"),
            crate::ModeSolver::Kraken,
        )
        .unwrap()
        .remove(0)
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn real_adiabatic_tile_matches_scalar_including_zero_signed_and_non_finite() {
        let case = profiles_ad();
        let solved = solve_field(&case).unwrap();
        let max = f64::from(f32::MAX);
        for (left, right, term) in [
            (0.0, 0.0, Complex64::new(f64::INFINITY, 1.0)),
            (f64::NAN, 1.0, Complex64::new(2.0, 1.0)),
            (-max, max, Complex64::new(2.0, 1.0)),
        ] {
            let mut modes = solved.modes[..2].to_vec();
            for (set, re) in modes.iter_mut().zip([left, right]) {
                set.sampled_depths_m = vec![75.0];
                set.modes.truncate(1);
                set.modes[0].eigenfunction = vec![Complex64::new(re, 0.0)];
            }
            for len in [1, ADIABATIC_RANGE_LANES] {
                let group = RangeGroup {
                    start: 0,
                    len,
                    segment: 0,
                    lanes: len > 1,
                };
                for incoherent in [false, true] {
                    let scratch =
                        check_adiabatic_group(&group, &modes, &[75.0], &[term], incoherent);
                    assert_eq!(
                        scratch.base_complex.len(),
                        1,
                        "nonfinite case must use the complex product"
                    );
                }
            }
        }
        let depths: Vec<f64> = (0..37).map(|i| f64::from(i) * 3.0 - 5.0).collect();
        for count in [0, 1, 19] {
            let mut modes = solved.modes.clone();
            for set in &mut modes {
                let original = set.modes.clone();
                set.modes = original.iter().cycle().take(count).cloned().collect();
                for mode in &mut set.modes {
                    for value in &mut mode.eigenfunction {
                        value.im = 0.0;
                    }
                }
            }
            for len in [1, 7, 8, 9, 17] {
                let ranges: Vec<_> = (0..len * modes.len())
                    .map(|i| f64::from(u32::try_from(i).unwrap()))
                    .collect();
                let boundaries: Vec<_> = (1..modes.len()).map(|i| ranges[i * len - 1]).collect();
                let steps: Vec<_> = ranges
                    .iter()
                    .enumerate()
                    .map(|(i, &range)| {
                        let segment = i / len;
                        AdiabaticRange {
                            segment,
                            right: (segment + 1).min(modes.len() - 1),
                            range,
                            w: f64::from(u32::try_from(i % len).unwrap())
                                / f64::from(u32::try_from(len).unwrap()),
                            terms: (0..count)
                                .map(|m| {
                                    if m == 0 && i == 0 {
                                        Complex64::new(-0.0, 0.0)
                                    } else {
                                        let x = f64::from(u32::try_from(m + i + 1).unwrap());
                                        Complex64::new(x.sin(), x.cos() / 3.0)
                                    }
                                })
                                .collect(),
                        }
                    })
                    .collect();
                for incoherent in [false, true] {
                    let expected: Vec<_> = depths
                        .iter()
                        .flat_map(|&depth| scalar_adiabatic_row(&steps, &modes, depth, incoherent))
                        .collect();
                    let groups = range_blocks::<ADIABATIC_RANGE_LANES>(
                        &ranges,
                        &boundaries,
                        TABLE_VALUES,
                        MIN_ADIABATIC_RANGES,
                    )
                    .next()
                    .unwrap();
                    let factors: Vec<_> = groups
                        .iter()
                        .map(|group| {
                            let mut factors = AdiabaticGroup {
                                weights: [0.0; ADIABATIC_RANGE_LANES],
                                factors: RangeValues::new(group, count),
                                all_finite: true,
                            };
                            for (lane, step) in steps[group.start..][..group.len].iter().enumerate()
                            {
                                factors.weights[lane] = step.w;
                                factors.all_finite &= step.w.is_finite();
                                factors.factors.push_range(lane, step.terms.iter().copied());
                            }
                            factors.all_finite &= factors.factors.all_finite();
                            factors
                        })
                        .collect();
                    for threads in [1, 4] {
                        let mut pressure = vec![Complex64::new(1.0, 1.0); expected.len()];
                        crate::parallelism::with_threads(
                            NonZeroUsize::new(threads).unwrap(),
                            || {
                                fill_row_tiles(
                                    &mut pressure,
                                    &depths,
                                    ranges.len(),
                                    (0, ranges.len()),
                                    count.max(1),
                                    AdiabaticTileScratch::default,
                                    |scratch, tile_depths, output| {
                                        adiabatic_tile(
                                            scratch,
                                            &groups,
                                            &factors,
                                            &modes,
                                            tile_depths,
                                            ranges.len(),
                                            incoherent,
                                            output,
                                        )
                                    },
                                )
                                .unwrap();
                            },
                        );
                        assert_eq!(
                            bits(&pressure),
                            bits(&expected),
                            "real tiled {count} modes, len={len}, incoherent={incoherent}, threads={threads}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn solve_field_reports_nonfinite_receiver_interpolation() {
        let original = profiles_ad();
        let profiles = original
            .profiles
            .into_iter()
            .map(|case| {
                let mut input = case.into_definition();
                // Valid f64 depths, but the first pair collapses in FIELD's f32 bracket.
                input.mode_sample_depths_m = vec![50.0, 50.0_f64.next_up(), 75.0];
                input.receiver_depths_m = vec![50.0];
                input.receiver_offsets_m = vec![0.0];
                Case::from_definition(input).unwrap()
            })
            .collect();
        let case =
            FieldCase::new(profiles, original.ranges_m, FieldPropagation::Adiabatic).unwrap();
        let report = solve_field(&case).unwrap_err();
        assert_eq!(report.diagnostics()[0].code, "KR0302");
        assert_eq!(
            report.diagnostics()[0].message,
            "field pressure is not finite"
        );
    }

    #[test]
    fn late_complex_mode_in_middle_row_promotes_both_tiles() {
        let case = profiles_ad();
        let mut modes = solve_field(&case).unwrap().modes;
        let depths = [0.0, 1.0, 2.0];
        let terms = [
            Complex64::new(1.0, 2.0),
            Complex64::new(-2.0, 3.0),
            Complex64::new(4.0, -5.0),
        ];
        for (set, delta) in modes.iter_mut().zip([0.0, 0.5]) {
            set.sampled_depths_m = depths.to_vec();
            set.modes = vec![set.modes[0].clone(); 3];
            for (mode, n) in set.modes.iter_mut().zip(1..=3) {
                let base = f64::from(n) + delta;
                mode.eigenfunction = vec![
                    Complex64::new(base, 0.0),
                    Complex64::new(-base, if n == 3 { 1.0 } else { 0.0 }),
                    Complex64::new(2.0 * base, 0.0),
                ];
            }
        }
        for len in [1, ADIABATIC_RANGE_LANES] {
            let group = RangeGroup {
                start: 0,
                len,
                segment: 0,
                lanes: len > 1,
            };
            for incoherent in [false, true] {
                let scratch = check_adiabatic_group(&group, &modes, &depths, &terms, incoherent);
                assert!(
                    scratch.base_re.len() <= 2 * terms.len(),
                    "suffix should only be sampled as complex"
                );
            }
            let mut amplitudes = RangeValues::new(&group, terms.len());
            for lane in 0..len {
                amplitudes.push_range(lane, terms.iter().copied().map(single));
            }
            let mut scratch = CoupledTileScratch::default();
            let mut output = vec![Complex64::default(); depths.len() * len];
            coupled_tile(
                &mut scratch,
                &[group],
                &[CoupledGroup {
                    amplitudes,
                    all_finite: true,
                }],
                &modes,
                &case.profiles[0],
                &[1.0; ADIABATIC_RANGE_LANES][..len],
                0,
                &depths,
                len,
                &mut output,
            )
            .unwrap();
            assert!(scratch.shapes_re.len() <= 2 * terms.len());
            for (&depth, row) in depths.iter().zip(output.chunks_exact(len)) {
                let sum: Complex32 = terms
                    .iter()
                    .zip(&modes[0].modes)
                    .map(|(&a, m)| single(a) * sample(&modes[0], m, depth))
                    .sum();
                assert_eq!(bits(row), bits(&vec![double(sum); len]));
            }
        }
    }

    #[test]
    fn scalar_and_lane_fields_are_bitwise_identical() {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        for stem in ["ProfilesAd", "ProfilesCm"] {
            let root = fixtures.join(stem);
            let field = crate::legacy::load_field_cases(
                root.with_extension("env"),
                root.with_extension("flp"),
                crate::ModeSolver::Kraken,
            )
            .unwrap()
            .remove(0);
            let solved = solve_field(&field).unwrap();
            let boundaries = if field.propagation == FieldPropagation::Adiabatic {
                field.ranges_m[1..].to_vec()
            } else {
                field
                    .ranges_m
                    .windows(2)
                    .map(|r| r[0].midpoint(r[1]))
                    .collect()
            };
            for len in 1..=17 {
                let mut ranges = Vec::new();
                let mut left = 0.0;
                for segment in 0..field.profiles.len() {
                    let right = boundaries.get(segment).copied().unwrap_or(left + 1000.0);
                    for i in 1..=len {
                        ranges.push(if segment == 0 && i == 1 {
                            0.0
                        } else if i == len {
                            right
                        } else {
                            left + (right - left) * f64::from(i) / f64::from(len)
                        });
                    }
                    left = right;
                }
                for (addition, geometry) in [
                    (ModeAddition::Coherent, SourceGeometry::Point),
                    (ModeAddition::Coherent, SourceGeometry::Line),
                    (ModeAddition::Coherent, SourceGeometry::ScaledCylindrical),
                    (ModeAddition::Incoherent, SourceGeometry::Point),
                    (ModeAddition::Incoherent, SourceGeometry::Line),
                ] {
                    if field.propagation == FieldPropagation::Coupled
                        && addition == ModeAddition::Incoherent
                    {
                        continue;
                    }
                    let profiles = field
                        .profiles
                        .iter()
                        .map(|profile| {
                            let mut input = profile.clone().into_definition();
                            input.receiver_ranges_m.clone_from(&ranges);
                            input.mode_addition = addition;
                            input.source_geometry = geometry;
                            Case::from_definition(input).unwrap()
                        })
                        .collect();
                    let case = FieldCase::new(profiles, field.ranges_m.clone(), field.propagation)
                        .unwrap();
                    for count in [0, 1, usize::MAX] {
                        let mut modes = solved.modes.clone();
                        for set in &mut modes {
                            set.modes.truncate(count);
                        }
                        let largest = modes.iter().map(|m| m.modes.len()).max().unwrap().max(1);
                        let samples = ranges.len() * case.profiles[0].receiver_depths_m.len();
                        let scalar = synthesize(&case, &modes, samples, 1).unwrap();
                        for budget in [
                            (MIN_ADIABATIC_RANGES - 1) * largest,
                            MIN_ADIABATIC_RANGES * largest,
                            (MIN_ADIABATIC_RANGES + 1) * largest,
                            (ADIABATIC_RANGE_LANES + 1) * largest,
                            7 * largest,
                            8 * largest,
                            15 * largest,
                            16 * largest,
                            17 * largest,
                            31 * largest,
                            32 * largest + 1,
                            TABLE_VALUES,
                            super::super::PHASE_TABLE_VALUES + 1,
                        ] {
                            let lanes = synthesize(&case, &modes, samples, budget).unwrap();
                            assert_eq!(
                                bits(&scalar),
                                bits(&lanes),
                                "{stem} {addition:?} {geometry:?} {len} ranges/segment, {count} modes, {budget} values"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The coupled field as `57f55a3` computed it, one receiver range at a time,
    /// crossing every profile midpoint below a range first. It shares `project`
    /// and `advance` with `coupled`, so it checks the grouped march itself;
    /// `projection_matches_one_output_mode_at_a_time` checks `project`.
    #[allow(clippy::float_cmp)]
    fn sequential_coupled(case: &FieldCase, modes: &[ModeSet], samples: usize) -> Vec<Complex64> {
        let first = &case.profiles[0];
        let ranges = &first.receiver_ranges_m;
        let mut pressure = vec![Complex64::new(0.0, 0.0); samples];
        for (source, &source_depth) in first.source_depths_m.iter().enumerate() {
            let count = modes[0].modes.len().min(first.mode_limit);
            let excitation: Vec<_> = modes[0]
                .modes
                .iter()
                .take(count)
                .map(|mode| {
                    let shape = sample(&modes[0], mode, source_depth);
                    if source == 0 && !first.source_pattern.is_empty() {
                        shape
                            * source_pattern_scale(
                                first,
                                single(mode.horizontal_wavenumber_rad_per_m),
                            )
                    } else {
                        shape
                    }
                })
                .collect();
            let mut a: Vec<_> = excitation
                .iter()
                .zip(&modes[0].modes)
                .map(|(s, m)| {
                    let k = single(m.horizontal_wavenumber_rad_per_m);
                    if first.source_geometry == SourceGeometry::Line {
                        factor() / Complex32::new(0.0, 1.0) * s / k
                    } else {
                        factor() * s / k.sqrt()
                    }
                })
                .collect();
            let (mut segment, mut previous) = (0, 0.0);
            let mut steps = Vec::new();
            for &range in ranges {
                while segment + 1 < modes.len()
                    && range > case.ranges_m[segment].midpoint(case.ranges_m[segment + 1])
                {
                    let boundary = case.ranges_m[segment].midpoint(case.ranges_m[segment + 1]);
                    advance(&mut a, &modes[segment], boundary - previous);
                    a = project(
                        &case.profiles[segment],
                        &case.profiles[segment + 1],
                        &modes[segment],
                        &modes[segment + 1],
                        &a,
                    )
                    .unwrap();
                    previous = boundary;
                    segment += 1;
                }
                advance(&mut a, &modes[segment], range - previous);
                let kept = a.len().min(modes[segment].modes.len());
                steps.push((segment, range, a[..kept].to_vec()));
                previous = range;
            }
            let block = source * samples / first.source_depths_m.len();
            for (iz, &depth) in first.receiver_depths_m.iter().enumerate() {
                for (ir, (segment, range, amplitudes)) in steps.iter().enumerate() {
                    let at = bracket(&modes[*segment], depth);
                    let sum: Complex32 = amplitudes
                        .iter()
                        .zip(&modes[*segment].modes)
                        .map(|(a, mode)| a * sample_at(mode, at))
                        .sum();
                    let value = if first.source_geometry == SourceGeometry::Point && *range != 0.0 {
                        single(double(sum) / range.sqrt())
                    } else {
                        sum
                    };
                    pressure[block + iz * ranges.len() + ir] = double(value);
                }
            }
        }
        pressure
    }

    /// Projection maps chunks of output modes; one-mode calls cannot misorder them.
    /// At 600 Hz each boundary has more than one chunk and a partial last chunk, and
    /// 1,025 depths make the work large enough to start workers.
    #[test]
    fn projection_matches_one_output_mode_at_a_time() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ProfilesCm");
        let field = crate::legacy::load_field_cases(
            root.with_extension("env"),
            root.with_extension("flp"),
            crate::ModeSolver::Kraken,
        )
        .unwrap()
        .remove(0);
        let profiles: Vec<_> = field
            .profiles
            .iter()
            .map(|profile| {
                let (top, bottom) = (profile.fluid_top_depth_m(), profile.fluid_bottom_depth_m());
                let mut input = profile.clone().into_definition();
                input.frequency_hz = 600.0;
                input.mode_sample_depths_m = (0..=1024)
                    .map(|i| top + (bottom - top) * f64::from(i) / 1024.0)
                    .collect();
                Case::from_definition(input).unwrap()
            })
            .collect();
        let modes: Vec<_> = profiles
            .iter()
            .map(|profile| crate::solver::solve_modes(profile, crate::MAX_MODE_LIMIT).unwrap())
            .collect();
        let bits = |values: Vec<Complex32>| {
            values
                .into_iter()
                .map(|v| (v.re.to_bits(), v.im.to_bits()))
                .collect::<Vec<_>>()
        };
        for boundary in 0..profiles.len() - 1 {
            let (left, right) = (&profiles[boundary], &profiles[boundary + 1]);
            let (lm, rm) = (&modes[boundary], &modes[boundary + 1]);
            assert!(rm.modes.len() > PROJECT_CHUNK && rm.modes.len() % PROJECT_CHUNK != 0);
            #[allow(clippy::cast_precision_loss)]
            let a: Vec<_> = (0..lm.modes.len())
                .map(|i| Complex32::new((i + 1) as f32 * 0.125, -(i as f32) * 0.0625))
                .collect();
            let expected = bits(
                rm.modes
                    .iter()
                    .map(|mode| {
                        let one = ModeSet {
                            modes: vec![mode.clone()],
                            ..rm.clone()
                        };
                        project(left, right, lm, &one, &a).unwrap()[0]
                    })
                    .collect(),
            );
            for threads in [1, 2, 4, 8, 14] {
                let projected =
                    crate::parallelism::with_threads(NonZeroUsize::new(threads).unwrap(), || {
                        project(left, right, lm, rm, &a).unwrap()
                    });
                assert_eq!(
                    bits(projected),
                    expected,
                    "boundary {boundary}, {threads} threads"
                );
            }
        }
    }

    #[test]
    fn coupled_field_matches_the_sequential_march_when_receivers_skip_profiles() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ProfilesCm");
        let field = crate::legacy::load_field_cases(
            root.with_extension("env"),
            root.with_extension("flp"),
            crate::ModeSolver::Kraken,
        )
        .unwrap()
        .remove(0);
        assert_eq!(field.propagation, FieldPropagation::Coupled);
        let solved = solve_field(&field).unwrap();
        let mid: Vec<f64> = field
            .ranges_m
            .windows(2)
            .map(|r| r[0].midpoint(r[1]))
            .collect();
        assert!(mid.len() >= 3, "the grids below skip at least two profiles");
        let last = mid[mid.len() - 1];
        let spread = |from: f64, to: f64, n: u32| -> Vec<f64> {
            (1..=n)
                .map(|i| from + (to - from) * f64::from(i) / f64::from(n))
                .collect()
        };
        let grids = [
            // One receiver beyond every midpoint: the march crosses them all first.
            vec![last + 100.0],
            // Exact midpoints stay with the profile on their left.
            mid.clone(),
            // Scalar ranges in the first profile, then 16 lanes and a scalar tail in the last.
            [
                vec![0.0, mid[0] / 2.0, mid[0]],
                spread(last, last + 2000.0, 20),
            ]
            .concat(),
            // A first receiver past one midpoint, then a group of nine in the last profile.
            [vec![mid[0].midpoint(mid[1])], spread(last, last + 900.0, 9)].concat(),
        ];
        for ranges in &grids {
            for geometry in [
                SourceGeometry::Point,
                SourceGeometry::Line,
                SourceGeometry::ScaledCylindrical,
            ] {
                let profiles = field
                    .profiles
                    .iter()
                    .map(|profile| {
                        let mut input = profile.clone().into_definition();
                        input.receiver_ranges_m.clone_from(ranges);
                        input.source_geometry = geometry;
                        Case::from_definition(input).unwrap()
                    })
                    .collect();
                let case =
                    FieldCase::new(profiles, field.ranges_m.clone(), field.propagation).unwrap();
                let first = &case.profiles[0];
                let samples =
                    ranges.len() * first.receiver_depths_m.len() * first.source_depths_m.len();
                for count in [0, 1, usize::MAX] {
                    let mut modes = solved.modes.clone();
                    for set in &mut modes {
                        set.modes.truncate(count);
                    }
                    let largest = modes.iter().map(|m| m.modes.len()).max().unwrap().max(1);
                    let expected = bits(&sequential_coupled(&case, &modes, samples));
                    for budget in [1, 7 * largest, 16 * largest, TABLE_VALUES] {
                        let grouped = synthesize(&case, &modes, samples, budget).unwrap();
                        assert_eq!(
                            bits(&grouped),
                            expected,
                            "{ranges:?} {geometry:?}, {count} modes, {budget} values"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod solve_window_tests {
    use super::*;
    use std::num::NonZeroUsize;
    use std::sync::{Arc, atomic::AtomicBool};

    const SMALL: Option<usize> = Some(1);

    #[test]
    fn windows_scale_from_two_threads() {
        for (budget, expected) in [
            (1, 1),
            (2, 8),
            (3, 12),
            (7, 28),
            (8, 32),
            (14, 56),
            (32, 128),
        ] {
            crate::parallelism::with_threads(NonZeroUsize::new(budget).unwrap(), || {
                assert_eq!(solve_window_len(0, true, SMALL), 0);
                assert_eq!(solve_window_len(1000, true, SMALL), expected);
                assert_eq!(solve_window_len(1000, false, SMALL), 1);
                assert_eq!(solve_window_len(3, true, SMALL), expected.min(3));
            });
        }
        crate::parallelism::with_threads(NonZeroUsize::MAX, || {
            assert_eq!(
                solve_window_len(usize::MAX, true, SMALL),
                crate::parallelism::MAX_WORKERS * SOLVES_PER_THREAD
            );
        });
    }

    #[test]
    fn nested_solves_inherit_cancellation_and_keep_leaf_work_serial() {
        for budget in [3, 5, 14, 32] {
            crate::parallelism::with_threads(NonZeroUsize::new(budget).unwrap(), || {
                let token = Arc::new(AtomicBool::new(true));
                crate::cancellation::with_token(token, || {
                    solve_window(3, |_| {
                        assert!((1..=budget).contains(&crate::parallelism::threads()));
                        assert!(crate::cancellation::cancelled());
                        solve_window(2, |_| {
                            assert!(crate::cancellation::cancelled());
                            crate::solver::refinement::shape_map(3, usize::MAX, |_| {
                                assert!(crate::cancellation::cancelled());
                                assert_eq!(crate::parallelism::threads(), 1);
                                let caller = std::thread::current().id();
                                let lanes = crate::parallelism::map(2, usize::MAX, |_| {
                                    assert_eq!(std::thread::current().id(), caller);
                                    assert_eq!(crate::parallelism::threads(), 1);
                                    crate::cancellation::cancelled()
                                });
                                assert_eq!(lanes, [true, true]);
                                Ok(())
                            })
                            .unwrap();
                            assert!((1..=budget).contains(&crate::parallelism::threads()));
                        });
                    })
                });
                assert_eq!(crate::parallelism::threads(), budget);
            });
            assert_eq!(crate::parallelism::threads(), 1);
            assert!(!crate::cancellation::cancelled());
        }
    }

    #[test]
    fn more_solves_than_threads_keep_their_order() {
        crate::parallelism::with_threads(NonZeroUsize::new(3).unwrap(), || {
            let solves = solve_window(10, |index| {
                assert!((1..=3).contains(&crate::parallelism::threads()));
                index
            });
            assert_eq!(solves, (0..10).collect::<Vec<_>>());
            assert_eq!(crate::parallelism::threads(), 3);
        });
    }

    #[test]
    fn a_first_solve_gets_every_thread_because_its_size_is_unknown() {
        for budget in [1, 2, 3, 4, 8, 14] {
            crate::parallelism::with_threads(NonZeroUsize::new(budget).unwrap(), || {
                assert_eq!(solve_window_len(100, true, None), 1);
                assert_eq!(solve_window(1, |_| crate::parallelism::threads()), [budget]);
            });
        }
    }

    #[test]
    fn excessive_thread_requests_are_capped_before_subdivision() {
        crate::parallelism::with_threads(NonZeroUsize::MAX, || {
            assert_eq!(
                solve_window(1, |_| crate::parallelism::threads()),
                [crate::parallelism::MAX_WORKERS]
            );
            for available in solve_window(8, |_| crate::parallelism::threads()) {
                assert!((1..=crate::parallelism::MAX_WORKERS).contains(&available));
            }
            assert_eq!(crate::parallelism::threads(), usize::MAX);
        });
    }

    #[test]
    fn large_results_reduce_how_many_solve_together() {
        crate::parallelism::with_threads(NonZeroUsize::new(14).unwrap(), || {
            for (bytes, expected) in [
                (SOLVE_AHEAD_BYTES / 16, 8),
                (SOLVE_AHEAD_BYTES / 16 + 1, 7),
                (SOLVE_AHEAD_BYTES / 4, 2),
                (SOLVE_AHEAD_BYTES / 2, 1),
                (usize::MAX, 1),
            ] {
                assert_eq!(solve_window_len(100, true, Some(bytes)), expected);
                assert_eq!(solve_window_len(100, false, Some(bytes)), 1);
                assert_eq!(solve_window_len(0, true, Some(bytes)), 0);
            }
        });
    }

    #[test]
    fn result_sizes_count_every_mode_above_the_field_cap() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/Pekeris");
        let mut input =
            crate::legacy::load_case(root.with_extension("env"), root.with_extension("flp"))
                .unwrap()
                .into_definition();
        input.mode_limit = 1;
        let case = Case::from_definition(input).unwrap();
        let set = crate::solver::solve_modes(&case, crate::MAX_MODE_LIMIT).unwrap();
        assert!(set.modes.len() > case.mode_limit);
        let shapes = set
            .modes
            .iter()
            .map(|mode| mode.eigenfunction.len())
            .sum::<usize>();
        assert!(mode_set_bytes(&set) >= shapes * size_of::<Complex64>());
    }

    fn estimate_fixture(frequency: f64, modes: usize) -> (FieldCase, ModeSet) {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/Pekeris");
        let mut input =
            crate::legacy::load_case(root.with_extension("env"), root.with_extension("flp"))
                .unwrap()
                .into_definition();
        input.frequency_hz = frequency;
        input.mode_sample_depths_m = (0..5001).map(|i| f64::from(i) / 50.0).collect();
        input.source_depths_m = vec![50.0];
        input.receiver_depths_m = vec![50.0];
        input.receiver_offsets_m = vec![0.0];
        input.receiver_ranges_m = vec![1000.0];
        let case = Case::from_definition(input).unwrap();
        let set = ModeSet {
            frequency_hz: frequency,
            sampled_depths_m: case.mode_sample_depths_m.clone(),
            modes: vec![
                crate::NormalMode {
                    horizontal_wavenumber_rad_per_m: Complex64::default(),
                    phase_speed_mps: 1500.0,
                    group_speed_mps: 1500.0,
                    attenuation_nepers_per_m: 0.0,
                    eigenfunction: Vec::new(),
                };
                modes
            ],
        };
        (
            FieldCase::new(vec![case], vec![0.0], FieldPropagation::RangeIndependent).unwrap(),
            set,
        )
    }

    #[test]
    fn frequency_growth_reduces_admission_before_large_results_arrive() {
        let (_, small) = estimate_fixture(5.0, 10);
        let (large, _) = estimate_fixture(200.0, 400);
        let mut estimate = FrequencyEstimate::default();
        estimate.observe(std::slice::from_ref(&small));
        crate::parallelism::with_threads(NonZeroUsize::new(4).unwrap(), || {
            let cases = vec![large; 16];
            assert_eq!(solve_window_len(16, true, Some(mode_set_bytes(&small))), 16);
            assert_eq!(estimate.window_len(&cases, true), 2);
            let (half, _) = estimate_fixture(100.0, 0);
            let mixed = [half.clone(), cases[0].clone(), half, cases[0].clone()];
            assert_eq!(estimate.window_len(&mixed, true), 3);
            let (oversized, _) = estimate_fixture(400.0, 0);
            assert_eq!(
                estimate.window_len(&[mixed[0].clone(), oversized, mixed[0].clone()], true),
                1
            );
            assert_eq!(estimate.window_len(&cases, false), 1);
            assert_eq!(FrequencyEstimate::default().window_len(&cases, true), 1);
            assert_eq!(estimate.window_len(&[], true), 0);
        });
    }

    #[test]
    fn flat_and_falling_frequencies_admit_at_least_the_old_window() {
        // 29 / 7 * 7 rounds just above 29 in f64; ceil would shrink a flat window.
        for (frequency, modes) in [(200.0, 400), (400.0, 400), (7.0, 29)] {
            let (_, set) = estimate_fixture(frequency, modes);
            let mut estimate = FrequencyEstimate::default();
            estimate.observe(std::slice::from_ref(&set));
            for next_frequency in [frequency, frequency / 2.0] {
                let (case, _) = estimate_fixture(next_frequency, 0);
                let cases = vec![case; 56];
                for threads in [1, 2, 4, 8, 14] {
                    crate::parallelism::with_threads(NonZeroUsize::new(threads).unwrap(), || {
                        let old = solve_window_len(56, true, Some(mode_set_bytes(&set) + 16));
                        assert!(estimate.window_len(&cases, true) >= old);
                    });
                }
            }
        }
    }

    #[test]
    fn predictions_cap_stored_modes_not_the_field_mode_limit() {
        let (_, set) = estimate_fixture(5.0, 10);
        let (mut case, _) = estimate_fixture(f64::MAX, 0);
        let mut input = case.profiles[0].clone().into_definition();
        input.mode_limit = 1;
        case.profiles[0] = Case::from_definition(input).unwrap();
        let mut estimate = FrequencyEstimate::default();
        estimate.observe(&[set]);
        let capped = mode_storage_bytes(5001, crate::MAX_MODE_LIMIT);
        assert_eq!(estimate.bytes(&case), capped + size_of::<Complex64>());
        crate::parallelism::with_threads(NonZeroUsize::new(14).unwrap(), || {
            assert_eq!(estimate.window_len(&[case.clone(), case], true), 1);
        });
        assert_eq!(mode_storage_bytes(usize::MAX, usize::MAX), usize::MAX);
    }

    #[test]
    fn zero_modes_still_predict_growth_and_observations_never_reduce_rates() {
        let (_, zero) = estimate_fixture(5.0, 0);
        let (large, _) = estimate_fixture(200.0, 0);
        let mut estimate = FrequencyEstimate::default();
        estimate.observe(&[zero]);
        assert_eq!(estimate.bytes(&large), mode_storage_bytes(5001, 40) + 16);
        let (_, nonzero) = estimate_fixture(10.0, 20);
        estimate.observe(&[nonzero]);
        let bytes = estimate.bytes(&large);
        assert_eq!(bytes, mode_storage_bytes(5001, 400) + 16);
        let (_, fewer) = estimate_fixture(20.0, 1);
        estimate.observe(&[fewer]);
        assert_eq!(estimate.bytes(&large), bytes);
    }

    #[test]
    fn range_dependent_estimates_count_each_profiles_modes_and_one_field() {
        let (case, first) = estimate_fixture(5.0, 10);
        let (_, second) = estimate_fixture(5.0, 20);
        let mut profile = case.profiles[0].clone().into_definition();
        profile.mode_sample_depths_m = vec![0.0, 100.0];
        let field = FieldCase::new(
            vec![
                case.profiles[0].clone(),
                Case::from_definition(profile).unwrap(),
            ],
            vec![0.0, 500.0],
            FieldPropagation::Adiabatic,
        )
        .unwrap();
        let mut estimate = FrequencyEstimate::default();
        estimate.observe(&[first]);
        assert_eq!(
            estimate.bytes(&field),
            mode_storage_bytes(5001, 10) + mode_storage_bytes(2, crate::MAX_MODE_LIMIT) + 16
        );
        estimate.observe(&[second.clone(), second]);
        assert_eq!(
            estimate.bytes(&field),
            mode_storage_bytes(5001, 20) + mode_storage_bytes(2, 20) + 16
        );
    }

    #[test]
    fn only_real_elastic_layers_or_top_require_sequential_windows() {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        for (stem, real_independent) in [
            ("Pekeris", true),
            ("ElasticHalfBottomN", true),
            ("FiniteElasticPower", false),
            ("ElasticHalfTopBroadband", false),
        ] {
            for solver in [crate::ModeSolver::Kraken, crate::ModeSolver::Krakenc] {
                let root = fixtures.join(stem);
                let cases = crate::legacy::load_field_cases(
                    root.with_extension("env"),
                    root.with_extension("flp"),
                    solver,
                )
                .unwrap();
                assert_eq!(
                    cases.iter().all(independent_profiles),
                    real_independent || solver == crate::ModeSolver::Krakenc,
                    "{stem} {solver:?}"
                );
            }
        }
    }
}
