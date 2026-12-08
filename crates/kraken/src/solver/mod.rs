pub(crate) mod complex_modes;
pub(crate) mod elastic;
mod field;
pub(crate) mod layers;
mod modes;
mod prepared;
pub use prepared::{PreparedModes, prepare_modes};
#[cfg(test)]
pub(crate) mod pekeris;
pub(crate) mod profile;
pub(crate) mod refinement;
pub(crate) mod reflection;
mod scattering;

pub use field::{solve_field, solve_frequencies};

/// First-mesh fluid interval counts for native MOD metadata; uses the solver's mesh policy.
/// # Errors
/// Returns the existing mesh diagnostic when the first mesh is inadmissible.
pub fn base_mesh_intervals(case: &Case) -> Result<Vec<usize>, DiagnosticReport> {
    layers::mesh_intervals(case, 1)
}

use crate::{
    Case, Diagnostic, DiagnosticReport, MAX_FIELD_SAMPLES, MAX_MODE_LIMIT, ModeAddition, ModeSet,
    ModeSolver, PressureField, SimulationResult, SourceGeometry,
};
use num_complex::{Complex32, Complex64};
use std::path::Path;

// ponytail: 550m contributions cover BroadBand/MunkK's 513m per frequency.
pub(crate) const MAX_FIELD_WORK: usize = 550_000_000;
// Range phases are tabulated for blocks of ranges with at most this many modal terms.
const PHASE_TABLE_VALUES: usize = 1 << 20;
// Ranges whose modal sums share a loop, one running total per range, so the
// compiler can pack them. Each range still adds its modes in order.
const FIELD_RANGE_LANES: usize = 16;
// Fewer ranges than half a lane group would mostly sum padding.
const MIN_LANE_RANGES: usize = FIELD_RANGE_LANES / 2;

#[derive(Clone, Copy)]
struct RangePhaseLanes<T = f32, const LANES: usize = FIELD_RANGE_LANES> {
    re: [T; LANES],
    im: [T; LANES],
}

enum FieldPhases {
    Scalar(Vec<Complex32>),
    RangeLanes(Vec<RangePhaseLanes>),
}

#[derive(Clone, Copy)]
enum ShapeBracket {
    Single,
    Extrapolate { index: usize, weight: f32 },
    Interior { index: usize, weight: f64 },
}

impl ShapeBracket {
    #[allow(clippy::cast_possible_truncation)]
    fn new(depths: &[f64], depth: f64) -> Self {
        if depths.len() == 1 {
            return Self::Single;
        }
        if depth < depths[0] || depth > depths[depths.len() - 1] {
            let index = if depth < depths[0] {
                0
            } else {
                depths.len() - 2
            };
            // ReadModes/Weight_sngl extrapolates complex32 samples, including at the
            // surface; do not insert a synthetic zero or clamp to the first sample.
            let weight = (depth as f32 - depths[index] as f32)
                / (depths[index + 1] as f32 - depths[index] as f32);
            return Self::Extrapolate { index, weight };
        }
        let index = depths.partition_point(|sample| *sample < depth).max(1);
        let weight = (depth - depths[index - 1]) / (depths[index] - depths[index - 1]);
        Self::Interior { index, weight }
    }

    #[inline]
    fn sample(self, values: &[Complex64]) -> Complex64 {
        match self {
            Self::Single => values[0],
            Self::Extrapolate { index, weight } => double(
                single(values[index])
                    + weight * (single(values[index + 1]) - single(values[index])),
            ),
            Self::Interior { index, weight } => {
                values[index - 1] + (values[index] - values[index - 1]) * weight
            }
        }
    }
}

#[allow(clippy::needless_range_loop)]
fn sum_range_lanes_coherent(
    offset_shapes: &[Complex32],
    phases: &[RangePhaseLanes],
) -> ([f32; FIELD_RANGE_LANES], [f32; FIELD_RANGE_LANES]) {
    let mut re = [0.0_f32; FIELD_RANGE_LANES];
    let mut im = [0.0_f32; FIELD_RANGE_LANES];
    for (offset_shape, phase) in offset_shapes.iter().zip(phases) {
        // Padded lanes are discarded; live lanes keep their modal order.
        for lane in 0..FIELD_RANGE_LANES {
            let contribution = offset_shape * Complex32::new(phase.re[lane], phase.im[lane]);
            re[lane] += contribution.re;
            im[lane] += contribution.im;
        }
    }
    (re, im)
}

#[allow(clippy::needless_range_loop)]
fn sum_range_lanes_incoherent(
    offset_shapes: &[Complex32],
    phases: &[RangePhaseLanes],
) -> ([f32; FIELD_RANGE_LANES], [f32; FIELD_RANGE_LANES]) {
    let mut re = [0.0_f32; FIELD_RANGE_LANES];
    let mut im = [0.0_f32; FIELD_RANGE_LANES];
    for (offset_shape, phase) in offset_shapes.iter().zip(phases) {
        for lane in 0..FIELD_RANGE_LANES {
            let contribution = offset_shape * Complex32::new(phase.re[lane], phase.im[lane]);
            let squared = contribution * contribution;
            re[lane] += squared.re;
            im[lane] += squared.im;
        }
    }
    (re, im)
}

pub(super) fn solve_with_limit(
    case: &Case,
    root_limit: usize,
) -> Result<SimulationResult, DiagnosticReport> {
    crate::cancellation::check()?;
    let modes = solve_modes(case, root_limit)?;
    let field = synthesize_field(case, &modes)?;
    Ok(SimulationResult { modes, field })
}

pub(crate) fn solve_modes(case: &Case, root_limit: usize) -> Result<ModeSet, DiagnosticReport> {
    match case.mode_solver {
        crate::ModeSolver::Kraken => modes::solve(case, root_limit),
        crate::ModeSolver::Krakenc => crate::solver::complex_modes::solve(case),
    }
}

/// Whether [`solve_modes`] carries the mode count forward as its root limit, so that
/// a sequence of such solves runs in order. KRAKENC takes no root limit. The rule is
/// conservative: an elastic top without finite layers replaces the carried count
/// before reading it, so such sequences could solve side by side.
pub(crate) fn carries_mode_count(case: &Case) -> bool {
    match case.mode_solver {
        crate::ModeSolver::Kraken => modes::elastic_search(case),
        crate::ModeSolver::Krakenc => false,
    }
}

fn synthesize_field(case: &Case, mode_set: &ModeSet) -> Result<PressureField, DiagnosticReport> {
    tabulate_field(case, mode_set, PHASE_TABLE_VALUES)
}

fn tabulate_field(
    case: &Case,
    mode_set: &ModeSet,
    table_values: usize,
) -> Result<PressureField, DiagnosticReport> {
    tabulate_field_query(
        case,
        &case.receiver_ranges_m,
        &case.receiver_offsets_m,
        mode_set,
        table_values,
    )
}

// For finite ik and either signed zero offset, cos is one and sin retains its sign.
fn zero_offset_phase(ik: Complex64, offset: f64) -> Complex64 {
    Complex64::new(1.0, ik.im * offset)
}

// None only for a permanently serial scope: idle siblings can join between chunks.
fn field_row_group(row_count: usize, row_work: usize, tile_len: usize) -> Option<usize> {
    let threads = crate::parallelism::thread_limit().min(crate::parallelism::MAX_WORKERS);
    (threads > 1).then(|| {
        let min_group = (crate::parallelism::INLINE_WORK / row_work.max(1)).max(1);
        let target_group = row_count.div_ceil(threads * 4).clamp(1, tile_len);
        min_group.max(target_group)
    })
}

/// FIELD at these ranges and offsets, with every other setting taken from `case`.
/// Range-phase and source-amplitude tables hold at most about `table_values`
/// modal terms each; the table size never changes the result.
#[allow(clippy::too_many_lines)]
fn tabulate_field_query(
    case: &Case,
    receiver_ranges_m: &[f64],
    receiver_offsets_m: &[f64],
    mode_set: &ModeSet,
    table_values: usize,
) -> Result<PressureField, DiagnosticReport> {
    let mode_count = mode_set.modes.len().min(case.mode_limit);
    let sample_count = case
        .source_depths_m
        .len()
        .checked_mul(case.receiver_depths_m.len())
        .and_then(|count| count.checked_mul(receiver_ranges_m.len()))
        .ok_or_else(|| error("KR0302", "field grid size overflow", "field_grid"))?;
    if sample_count > MAX_FIELD_SAMPLES
        || sample_count
            .checked_mul(mode_count)
            .is_none_or(|work| work > MAX_FIELD_WORK)
    {
        return Err(error(
            "KR0302",
            format!("field calculation exceeds the {MAX_FIELD_WORK} modal-operation limit"),
            "field_grid",
        ));
    }
    // EvaluateMod.f90: single-precision modal arithmetic and separate range/offset phases.
    #[allow(clippy::approx_constant)]
    let field_pi = 3.141_592_6_f32;
    let factor = Complex32::new(0.0, 1.0)
        * (2.0 * field_pi).sqrt()
        * Complex32::from_polar(1.0, field_pi * 0.25);
    let modes = &mode_set.modes[..mode_count];
    let incoherent = case.mode_addition == ModeAddition::Incoherent;
    // Each modal term below is evaluated with the same operations as a direct
    // sum; only factors shared by many receivers are computed once and reused.
    let wavenumbers: Vec<_> = modes
        .iter()
        .map(|mode| {
            let k = single(mode.horizontal_wavenumber_rad_per_m);
            let mut ik = Complex32::new(0.0, -1.0) * k;
            if incoherent {
                ik.im = 0.0;
            }
            (k, double(ik))
        })
        .collect();
    let all_ik_finite = wavenumbers
        .iter()
        .all(|&(_, ik)| ik.re.is_finite() && ik.im.is_finite());
    let receiver_brackets: Vec<_> = case
        .receiver_depths_m
        .iter()
        .map(|&depth| ShapeBracket::new(&mode_set.sampled_depths_m, depth))
        .collect();
    let amplitudes_at = |source_index: usize, source_depth: f64| -> Vec<Complex32> {
        let bracket = ShapeBracket::new(&mode_set.sampled_depths_m, source_depth);
        modes
            .iter()
            .zip(&wavenumbers)
            .map(|(mode, &(k, _))| {
                let shape = bracket.sample(&mode.eigenfunction);
                // Pinned FIELD applies its one source-pattern table only to the
                // first source-depth block.
                let source_shape = if source_index == 0 && !case.source_pattern.is_empty() {
                    double(
                        single(shape)
                            * source_pattern_scale(
                                case,
                                single(mode.horizontal_wavenumber_rad_per_m),
                            ),
                    )
                } else {
                    shape
                };
                factor * single(source_shape)
                    / match case.source_geometry {
                        SourceGeometry::Line => k,
                        SourceGeometry::Point | SourceGeometry::ScaledCylindrical => k.sqrt(),
                    }
            })
            .collect()
    };
    let receiver_count = case.receiver_depths_m.len();
    let range_count = receiver_ranges_m.len();
    let point_source = case.source_geometry == SourceGeometry::Point;
    let range_capacity = table_values / mode_count.max(1);
    let range_lanes = range_count >= MIN_LANE_RANGES && range_capacity >= FIELD_RANGE_LANES;
    // Round capacity, not the range count, so padding never exceeds the table budget.
    let block_len = if range_lanes {
        range_capacity / FIELD_RANGE_LANES * FIELD_RANGE_LANES
    } else {
        range_capacity
    }
    .clamp(1, range_count.max(1));
    let source_batch = range_capacity.max(1);
    let tile_len = (4096 / mode_count.max(1)).clamp(1, 8);
    let mut pressure = vec![Complex64::new(0.0, 0.0); sample_count];
    for (block_index, ranges) in receiver_ranges_m.chunks(block_len).enumerate() {
        let phases = if range_lanes && ranges.len() >= MIN_LANE_RANGES {
            let group_count = ranges.len().div_ceil(FIELD_RANGE_LANES);
            let mut flat = vec![
                RangePhaseLanes {
                    re: [0.0; FIELD_RANGE_LANES],
                    im: [0.0; FIELD_RANGE_LANES],
                };
                group_count * mode_count
            ];
            if mode_count > 0 {
                let _ = crate::parallelism::try_for_each(
                    flat.chunks_mut(mode_count).enumerate(),
                    ranges.len().saturating_mul(mode_count),
                    |(index, slot)| -> Result<(), ()> {
                        let first = index * FIELD_RANGE_LANES;
                        let lane_ranges =
                            &ranges[first..ranges.len().min(first + FIELD_RANGE_LANES)];
                        for (dst, &(_, ik)) in slot.iter_mut().zip(&wavenumbers) {
                            for (lane, &range) in lane_ranges.iter().enumerate() {
                                let phase = single((ik * range).exp());
                                dst.re[lane] = phase.re;
                                dst.im[lane] = phase.im;
                            }
                        }
                        Ok(())
                    },
                );
            }
            FieldPhases::RangeLanes(flat)
        } else {
            let mut flat = vec![Complex32::new(0.0, 0.0); ranges.len() * mode_count];
            if mode_count > 0 {
                let _ = crate::parallelism::try_for_each(
                    flat.chunks_mut(mode_count).enumerate(),
                    ranges.len().saturating_mul(mode_count),
                    |(index, slot)| -> Result<(), ()> {
                        let range = ranges[index];
                        for (dst, &(_, ik)) in slot.iter_mut().zip(&wavenumbers) {
                            *dst = single((ik * range).exp());
                        }
                        Ok(())
                    },
                );
            }
            FieldPhases::Scalar(flat)
        };
        #[allow(clippy::cast_possible_truncation)]
        let range_spreading: Vec<f32> = if point_source {
            ranges
                .iter()
                .map(|&r| if r > 0.0 { r.sqrt() as f32 } else { 0.0 })
                .collect()
        } else {
            Vec::new()
        };
        let start = block_index * block_len;
        for (batch_index, sources) in case.source_depths_m.chunks(source_batch).enumerate() {
            let first_source = batch_index * source_batch;
            let amplitudes: Vec<_> = sources
                .iter()
                .enumerate()
                .map(|(offset, &source_depth)| amplitudes_at(first_source + offset, source_depth))
                .collect();
            let row_count = sources.len() * receiver_count;
            let first_row = first_source * receiver_count;
            let batch_pressure =
                &mut pressure[first_row * range_count..(first_row + row_count) * range_count];
            let eval_tile = |scratch: &mut Vec<Complex32>,
                             tile_start: usize,
                             tile_rows: usize,
                             tile_out: &mut [Complex64]|
             -> Result<(), DiagnosticReport> {
                scratch.clear();
                scratch.reserve(tile_rows.saturating_mul(mode_count));
                for local_row in 0..tile_rows {
                    crate::cancellation::check()?;
                    let row = tile_start + local_row;
                    let receiver_index = row % receiver_count;
                    let bracket = receiver_brackets[receiver_index];
                    let receiver_offset = receiver_offsets_m[receiver_index];
                    let source_amp = &amplitudes[row / receiver_count];
                    if receiver_offset == 0.0 && all_ik_finite {
                        for ((mode, &amplitude), &(_, ik)) in
                            modes.iter().zip(source_amp).zip(&wavenumbers)
                        {
                            let receiver_shape = bracket.sample(&mode.eigenfunction);
                            let product = amplitude * single(receiver_shape);
                            scratch.push(single(
                                double(product) * zero_offset_phase(ik, receiver_offset),
                            ));
                        }
                    } else {
                        for ((mode, &amplitude), &(_, ik)) in
                            modes.iter().zip(source_amp).zip(&wavenumbers)
                        {
                            let receiver_shape = bracket.sample(&mode.eigenfunction);
                            scratch.push(single(
                                double(amplitude * single(receiver_shape))
                                    * (ik * receiver_offset).exp(),
                            ));
                        }
                    }
                }
                let finish =
                    |mut value: Complex32, range_idx: usize, range: f64, receiver_offset: f64| {
                        if incoherent {
                            value = value.sqrt();
                        }
                        if point_source {
                            if receiver_offset == 0.0 {
                                if range > 0.0 {
                                    value /= range_spreading[range_idx];
                                }
                            } else if range + receiver_offset > 0.0 {
                                #[allow(clippy::cast_possible_truncation)]
                                let spreading = (range + receiver_offset).sqrt() as f32;
                                value /= spreading;
                            }
                        }
                        if !value.re.is_finite() || !value.im.is_finite() {
                            return Err(error(
                                "KR0302",
                                "field pressure is not finite",
                                "field_grid",
                            ));
                        }
                        Ok(double(value))
                    };
                match &phases {
                    FieldPhases::Scalar(phases) => {
                        for local_row in 0..tile_rows {
                            crate::cancellation::check()?;
                            let row = tile_start + local_row;
                            let receiver_offset = receiver_offsets_m[row % receiver_count];
                            let offset_shapes =
                                &scratch[local_row * mode_count..(local_row + 1) * mode_count];
                            let dst =
                                &mut tile_out[local_row * range_count + start..][..ranges.len()];
                            for (range_idx, (&range, out)) in
                                ranges.iter().zip(dst.iter_mut()).enumerate()
                            {
                                let phase_slice =
                                    &phases[range_idx * mode_count..(range_idx + 1) * mode_count];
                                let mut value = Complex32::new(0.0, 0.0);
                                for (offset_shape, phase) in offset_shapes.iter().zip(phase_slice) {
                                    let contribution = offset_shape * phase;
                                    value += if incoherent {
                                        contribution * contribution
                                    } else {
                                        contribution
                                    };
                                }
                                *out = finish(value, range_idx, range, receiver_offset)?;
                            }
                        }
                    }
                    FieldPhases::RangeLanes(phases) => {
                        for (group_idx, lane_ranges) in ranges.chunks(FIELD_RANGE_LANES).enumerate()
                        {
                            crate::cancellation::check()?;
                            let phase_slice =
                                &phases[group_idx * mode_count..(group_idx + 1) * mode_count];
                            let col_base = group_idx * FIELD_RANGE_LANES;
                            for local_row in 0..tile_rows {
                                let row = tile_start + local_row;
                                let receiver_offset = receiver_offsets_m[row % receiver_count];
                                let offset_shapes =
                                    &scratch[local_row * mode_count..(local_row + 1) * mode_count];
                                let (re, im) = if incoherent {
                                    sum_range_lanes_incoherent(offset_shapes, phase_slice)
                                } else {
                                    sum_range_lanes_coherent(offset_shapes, phase_slice)
                                };
                                let dst = &mut tile_out
                                    [local_row * range_count + start + col_base..]
                                    [..lane_ranges.len()];
                                for (lane, (&range, out)) in
                                    lane_ranges.iter().zip(dst.iter_mut()).enumerate()
                                {
                                    *out = finish(
                                        Complex32::new(re[lane], im[lane]),
                                        col_base + lane,
                                        range,
                                        receiver_offset,
                                    )?;
                                }
                            }
                        }
                    }
                }
                crate::cancellation::check()
            };
            let run_chunk =
                |scratch: &mut Vec<Complex32>, chunk_start: usize, chunk_out: &mut [Complex64]| {
                    let chunk_rows = chunk_out.len() / range_count;
                    let mut offset = 0;
                    while offset < chunk_rows {
                        let count = tile_len.min(chunk_rows - offset);
                        eval_tile(
                            scratch,
                            chunk_start + offset,
                            count,
                            &mut chunk_out[offset * range_count..(offset + count) * range_count],
                        )?;
                        offset += count;
                    }
                    Ok(())
                };
            let row_work = mode_count.max(1).saturating_mul(ranges.len() + 1);
            if let Some(group) = field_row_group(row_count, row_work, tile_len) {
                let chunks = batch_pressure
                    .chunks_mut(group.saturating_mul(range_count))
                    .enumerate()
                    .map(|(chunk_idx, out)| (chunk_idx * group, out));
                crate::parallelism::try_for_each_init(
                    chunks,
                    row_count.saturating_mul(row_work),
                    Vec::new,
                    |scratch, (chunk_start, chunk_out)| run_chunk(scratch, chunk_start, chunk_out),
                )?;
            } else {
                run_chunk(&mut Vec::new(), 0, batch_pressure)?;
            }
        }
    }
    Ok(PressureField {
        source_depths_m: case.source_depths_m.clone(),
        receiver_depths_m: case.receiver_depths_m.clone(),
        receiver_ranges_m: receiver_ranges_m.to_vec(),
        receiver_offsets_m: receiver_offsets_m.to_vec(),
        pressure,
    })
}

#[allow(clippy::cast_possible_truncation)]
pub(crate) fn source_pattern_scale(case: &Case, k: Complex32) -> f32 {
    let omega = 2.0 * std::f64::consts::PI * case.frequency_hz;
    let kz2 = ((omega.powi(2) / 1500.0_f64.powi(2) - double(k * k).re) as f32).max(0.0);
    let angle = (f64::from(kz2).sqrt() / f64::from(k.re))
        .atan()
        .to_degrees();
    let upper = case
        .source_pattern
        .partition_point(|point| point.angle_degrees < angle)
        .clamp(1, case.source_pattern.len() - 1);
    let [left, right] = [case.source_pattern[upper - 1], case.source_pattern[upper]];
    let weight = (angle - left.angle_degrees) / (right.angle_degrees - left.angle_degrees);
    ((1.0 - weight) * left.amplitude + weight * right.amplitude) as f32
}

pub(crate) fn double(value: Complex32) -> Complex64 {
    Complex64::new(f64::from(value.re), f64::from(value.im))
}

#[allow(clippy::cast_possible_truncation)]
pub(crate) fn single(value: Complex64) -> Complex32 {
    Complex32::new(value.re as f32, value.im as f32)
}

#[cfg(test)]
fn sample_shape(depths: &[f64], values: &[Complex64], depth: f64) -> Complex64 {
    ShapeBracket::new(depths, depth).sample(values)
}

pub(super) fn error(
    code: &'static str,
    message: impl Into<String>,
    field: &str,
) -> DiagnosticReport {
    DiagnosticReport::one(Diagnostic::new(
        code,
        message,
        field,
        Path::new("<case>"),
        1,
        1,
    ))
}

#[cfg(test)]
#[test]
fn endpoint_shape_extension_uses_nearest_complex32_pair_without_clamping() {
    let depths = [1.0, 2.0, 98.0, 99.0];
    let values = [
        Complex64::new(1.0, 2.0),
        Complex64::new(3.0, 5.0),
        Complex64::new(4.0, -1.0),
        Complex64::new(2.0, 2.0),
    ];
    assert_eq!(
        sample_shape(&depths, &values, 0.0),
        Complex64::new(-1.0, -1.0)
    );
    assert_eq!(
        sample_shape(&depths, &values, 100.0),
        Complex64::new(0.0, 5.0)
    );
    assert_eq!(sample_shape(&depths, &values, 99.0), values[3]);
    assert_eq!(sample_shape(&[1.0], &values[..1], 1.0), values[0]);
}

#[cfg(test)]
#[test]
fn field_work_is_bounded_before_modal_products() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/Pekeris");
    let mut input =
        crate::legacy::load_case(root.with_extension("env"), root.with_extension("flp"))
            .unwrap()
            .into_definition();
    input.source_depths_m = vec![75.0; 100_000];
    input.receiver_depths_m = vec![75.0; 5];
    input.receiver_offsets_m = vec![0.0; 5];
    input.receiver_ranges_m = vec![500.0, 1000.0];
    let case = Case::from_definition(input).unwrap();
    let mode = crate::NormalMode {
        horizontal_wavenumber_rad_per_m: Complex64::new(1.0, 0.0),
        phase_speed_mps: 1.0,
        group_speed_mps: 1.0,
        attenuation_nepers_per_m: 0.0,
        eigenfunction: vec![],
    };
    let modes = ModeSet {
        frequency_hz: case.frequency_hz,
        sampled_depths_m: case.mode_sample_depths_m.clone(),
        modes: vec![mode; 551],
    };
    assert_eq!(
        synthesize_field(&case, &modes).unwrap_err().diagnostics()[0].field,
        "field_grid"
    );
}

#[cfg(test)]
#[test]
fn table_size_never_changes_the_field() {
    for (stem, solver, sources) in [
        (
            "FieldPattern",
            crate::ModeSolver::Krakenc,
            vec![75.0, 30.0, 60.0, 75.0, 10.0],
        ),
        ("Pekeris", crate::ModeSolver::Kraken, vec![75.0, 20.0, 50.0]),
    ] {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(stem);
        let mut input = crate::legacy::load_field_cases(
            root.with_extension("env"),
            root.with_extension("flp"),
            solver,
        )
        .unwrap()
        .remove(0)
        .profiles
        .remove(0)
        .into_definition();
        input.source_depths_m = sources;
        let case = Case::from_definition(input).unwrap();
        let modes = solve_modes(&case, MAX_MODE_LIMIT).unwrap();
        let expected = format!("{:?}", synthesize_field(&case, &modes));
        // One value per table puts each source and range in a block of its own.
        for table_values in [1, 2, modes.modes.len(), 3 * modes.modes.len() + 1] {
            assert_eq!(
                format!("{:?}", tabulate_field(&case, &modes, table_values)),
                expected,
                "{stem} with {table_values}-value tables"
            );
        }
    }
}

/// Compute normal modes and a supported range-independent FIELD.
///
/// # Errors
///
/// Returns a diagnostic if the phase-speed range contains no supported modes or
/// the field exceeds the bounded modal-work limit.
pub fn solve(case: &Case) -> Result<SimulationResult, DiagnosticReport> {
    solve_with_limit(case, MAX_MODE_LIMIT)
}

/// Compute complex normal modes without synthesizing a FIELD.
///
/// # Errors
///
/// Returns a diagnostic when the fluid complex-mode subset cannot be solved.
pub fn solve_complex_modes(case: &Case) -> Result<ModeSet, DiagnosticReport> {
    if case.mode_solver != ModeSolver::Krakenc {
        return Err(DiagnosticReport::one(crate::case::error(
            "mode_solver",
            "requires KRAKENC input",
        )));
    }
    complex_modes::solve(case)
}

#[cfg(test)]
mod field_range_lane_tests {
    use super::*;

    fn field_case(range_count: i32) -> (Case, ModeSet) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/FieldPattern");
        let mut input = crate::legacy::load_field_cases(
            root.with_extension("env"),
            root.with_extension("flp"),
            ModeSolver::Krakenc,
        )
        .unwrap()
        .remove(0)
        .profiles
        .remove(0)
        .into_definition();
        assert_ne!(input.source_pattern, []);
        input.source_depths_m = vec![75.0, 30.0, 75.0, 10.0, 20.0, 40.0, 50.0, 60.0, 75.0];
        input.receiver_depths_m = vec![0.0, 35.0, 100.0];
        input.receiver_offsets_m = vec![-25.0, 0.0, 40.0];
        input.receiver_ranges_m = (0..range_count)
            .map(|i| 25.0 + 125.0 * f64::from(i))
            .collect();
        input.mode_sample_depths_m = vec![1.0, 50.0, 99.0];
        let case = Case::from_definition(input).unwrap();
        let modes = ModeSet {
            frequency_hz: case.frequency_hz,
            sampled_depths_m: case.mode_sample_depths_m.clone(),
            modes: (0..11)
                .map(|i| {
                    let i = f64::from(i);
                    crate::NormalMode {
                        horizontal_wavenumber_rad_per_m: Complex64::new(
                            0.04 + 0.007 * i,
                            -0.000_01 * (i + 1.0),
                        ),
                        phase_speed_mps: 1500.0,
                        group_speed_mps: 1500.0,
                        attenuation_nepers_per_m: 0.000_01 * (i + 1.0),
                        eigenfunction: vec![
                            Complex64::new(-0.12 * (i + 1.0), 0.07),
                            Complex64::new(0.09, 0.014 * i),
                            Complex64::new(-0.022 * (i + 1.0), -0.031),
                        ],
                    }
                })
                .collect(),
        };
        (case, modes)
    }

    fn pressure_bytes(field: &PressureField) -> Vec<u8> {
        field
            .pressure
            .iter()
            .flat_map(|value| {
                value
                    .re
                    .to_le_bytes()
                    .into_iter()
                    .chain(value.im.to_le_bytes())
            })
            .collect()
    }

    #[test]
    fn tabulate_field_range_lanes_match_scalar_bytes() {
        for range_count in [1, 3, 7, 8, 9, 15, 16, 17, 23, 24, 31, 32, 33, 129] {
            let (base, modes) = field_case(range_count);
            for geometry in [
                SourceGeometry::Line,
                SourceGeometry::Point,
                SourceGeometry::ScaledCylindrical,
            ] {
                for addition in [ModeAddition::Coherent, ModeAddition::Incoherent] {
                    let mut input = base.clone().into_definition();
                    input.source_geometry = geometry;
                    input.mode_addition = addition;
                    let case = Case::from_definition(input).unwrap();
                    // A one-value budget forces the unchanged scalar modal sum.
                    let expected = tabulate_field(&case, &modes, 1).unwrap();
                    let mode_count = modes.modes.len();
                    for table_values in [
                        0,
                        2,
                        mode_count,
                        7 * mode_count + 1,
                        8 * mode_count,
                        9 * mode_count + 1,
                        15 * mode_count + 1,
                        16 * mode_count,
                        16 * mode_count + 1,
                        17 * mode_count + 1,
                        32 * mode_count + 1,
                        PHASE_TABLE_VALUES,
                    ] {
                        let actual = tabulate_field(&case, &modes, table_values).unwrap();
                        assert_eq!(
                            pressure_bytes(&actual),
                            pressure_bytes(&expected),
                            "{range_count} ranges, {geometry:?}, {addition:?}, {table_values} values"
                        );
                    }
                    if range_count == 129 {
                        let actual = crate::parallelism::with_threads(
                            std::num::NonZeroUsize::new(3).unwrap(),
                            || tabulate_field(&case, &modes, PHASE_TABLE_VALUES).unwrap(),
                        );
                        assert_eq!(pressure_bytes(&actual), pressure_bytes(&expected));
                    }
                }
            }
        }
    }

    #[test]
    fn tabulate_field_range_lanes_preserve_errors_and_cancellation() {
        let (case, mut modes) = field_case(17);
        let token = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        for table_values in [1, PHASE_TABLE_VALUES] {
            let report = crate::cancellation::with_token(token.clone(), || {
                crate::parallelism::with_threads(std::num::NonZeroUsize::new(3).unwrap(), || {
                    tabulate_field(&case, &modes, table_values).unwrap_err()
                })
            });
            assert_eq!(report.diagnostics()[0].code, "KR0304");
        }
        modes.modes[0].eigenfunction[0].re = f64::NAN;
        for table_values in [1, PHASE_TABLE_VALUES] {
            let report = tabulate_field(&case, &modes, table_values).unwrap_err();
            assert_eq!(report.diagnostics()[0].code, "KR0302");
            assert_eq!(
                report.diagnostics()[0].message,
                "field pressure is not finite"
            );
        }
    }

    #[test]
    fn field_row_groups_admit_late_workers_inside_a_solve_window() {
        use crate::parallelism::{INLINE_WORK, map_window, threads, with_threads};
        use std::num::NonZeroUsize;

        assert_eq!(field_row_group(32, INLINE_WORK, 8), None);
        let groups = with_threads(NonZeroUsize::new(2).unwrap(), || {
            map_window(2, |_| (threads(), field_row_group(32, INLINE_WORK, 8)))
        });
        // At least the first solve starts without a loan. Both plan for the window's
        // two workers, not just the one they own when entering FIELD.
        assert!(groups.iter().any(|&(available, _)| available == 1));
        assert!(groups.iter().all(|&(_, group)| group == Some(4)));
    }

    #[test]
    fn zero_offset_phase_matches_exp_component_bits() {
        for offset in [0.0, -0.0] {
            for im in [1.0, -1.0] {
                let ik = Complex64::new(-2.0, im);
                let expected = (ik * offset).exp();
                let actual = zero_offset_phase(ik, offset);
                assert_eq!(actual.re.to_bits(), expected.re.to_bits());
                assert_eq!(actual.im.to_bits(), expected.im.to_bits());
            }
        }
    }

    #[test]
    fn tabulate_field_tiled_zero_offset_and_subnormal_range_match_scalar() {
        let (base, modes) = field_case(35);
        let mut input = base.into_definition();
        input.source_geometry = SourceGeometry::Point;
        input.receiver_depths_m = (0..25).map(|i| f64::from(i) * 4.0).collect();
        input.receiver_depths_m[24] = 100.0;
        input.receiver_offsets_m = vec![0.0; 25];
        input.receiver_offsets_m[7] = -12.5;
        input.receiver_offsets_m[19] = 30.0;
        let case = Case::from_definition(input.clone()).unwrap();
        let expected = tabulate_field(&case, &modes, 1).unwrap();
        for threads in [1, 4] {
            let actual = crate::parallelism::with_threads(
                std::num::NonZeroUsize::new(threads).unwrap(),
                || tabulate_field(&case, &modes, PHASE_TABLE_VALUES).unwrap(),
            );
            assert_eq!(pressure_bytes(&actual), pressure_bytes(&expected));
        }

        // Zero modes still fills exact zeros across tiled depths.
        let mut empty_modes = modes.clone();
        empty_modes.modes.clear();
        let expected_empty = tabulate_field(&case, &empty_modes, 1).unwrap();
        let actual_empty =
            crate::parallelism::with_threads(std::num::NonZeroUsize::new(4).unwrap(), || {
                tabulate_field(&case, &empty_modes, PHASE_TABLE_VALUES).unwrap()
            });
        assert_eq!(
            pressure_bytes(&actual_empty),
            pressure_bytes(&expected_empty)
        );

        // Positive range whose f32 sqrt underflows to 0 still divides and reports KR0302.
        let mut tiny_input = input;
        tiny_input.receiver_ranges_m = (1..=17).map(|i| f64::from(i) * 1e-100).collect();
        tiny_input.receiver_offsets_m = vec![0.0; 25];
        let tiny_case = Case::from_definition(tiny_input).unwrap();
        for table_values in [1, PHASE_TABLE_VALUES] {
            let report = tabulate_field(&tiny_case, &modes, table_values).unwrap_err();
            assert_eq!(report.diagnostics()[0].code, "KR0302");
        }
    }
}
