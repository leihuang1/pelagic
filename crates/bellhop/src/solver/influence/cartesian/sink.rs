use super::{
    AtomicBool, CartesianKernel, Case, Complex32, Complex64, RayState, Recorder, UniformDepthGrid,
    coherent_field_contribution, incoherent_field_contribution,
};
use crate::solver::influence::{
    ArrivalCandidate, Effects, EigenrayHit, FieldRun, InfluenceCounts, InfluenceLimits,
    InfluenceTarget, ReceiverArrivals, ReceiverEigenrays, add_arrival, add_eigenray,
};
#[cfg(test)]
mod tests;

/// Monomorphized sink for Cartesian geometric influence loops so each run kind
/// and Apply/Record mode gets a branch-free inner loop with dead fields
/// (such as `atan2` receiver angles in field runs) statically eliminated.
pub(super) trait InfluenceSink {
    const NEEDS_RECEIVER_ANGLE: bool;
    const NEEDS_INCOHERENT: bool;
    const IS_EIGENRAYS: bool;
    const IS_FIELD: bool;
    const IS_COHERENT_FIELD: bool;

    #[allow(clippy::too_many_arguments)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        state_index: usize,
        amplitude: f64,
        phase_radians: f64,
        delay: Complex64,
        source_angle_degrees: f64,
        receiver_angle_degrees: f64,
        top_bounces: u32,
        bottom_bounces: u32,
        incoherent_intensity: f64,
        frequency_hz: f64,
        angular_frequency: f64,
    ) -> Result<(), &'static str>;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_field_value(
        &mut self,
        _cell_index: usize,
        _value: Complex32,
    ) -> Result<(), &'static str> {
        unreachable!("only implemented for field sinks")
    }
}

struct ApplyField<'a, const COHERENT: bool> {
    pressure: &'a mut [Complex32],
    cancel: Option<&'a AtomicBool>,
}

impl<const COHERENT: bool> InfluenceSink for ApplyField<'_, COHERENT> {
    const NEEDS_RECEIVER_ANGLE: bool = false;
    const NEEDS_INCOHERENT: bool = !COHERENT;
    const IS_EIGENRAYS: bool = false;
    const IS_FIELD: bool = true;
    const IS_COHERENT_FIELD: bool = COHERENT;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        _state_index: usize,
        amplitude: f64,
        phase_radians: f64,
        delay: Complex64,
        _source_angle_degrees: f64,
        _receiver_angle_degrees: f64,
        _top_bounces: u32,
        _bottom_bounces: u32,
        incoherent_intensity: f64,
        _frequency_hz: f64,
        angular_frequency: f64,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.cancel)?;
        }
        let contribution = if COHERENT {
            coherent_field_contribution(amplitude, phase_radians, delay, angular_frequency)
        } else {
            incoherent_field_contribution(incoherent_intensity, delay.im, angular_frequency)
        };
        self.pressure[cell_index] += contribution;
        Ok(())
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_field_value(
        &mut self,
        cell_index: usize,
        value: Complex32,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.cancel)?;
        }
        self.pressure[cell_index] += value;
        Ok(())
    }
}

/// Shared run-length writer for recorded coherent and incoherent field hits.
/// Flushes the open run on drop so early error or cancellation keeps `runs` and
/// `values` consistent.
struct FieldRunWriter<'a> {
    runs: &'a mut Vec<FieldRun>,
    values: &'a mut Vec<Complex32>,
    run_start: u32,
    run_len: u32,
    next_cell: usize,
    limit: usize,
    full: &'a mut bool,
    cancel: Option<&'a AtomicBool>,
}

impl<'a> FieldRunWriter<'a> {
    fn new(
        runs: &'a mut Vec<FieldRun>,
        values: &'a mut Vec<Complex32>,
        limit: usize,
        full: &'a mut bool,
        cancel: Option<&'a AtomicBool>,
    ) -> Self {
        Self {
            runs,
            values,
            run_start: 0,
            run_len: 0,
            next_cell: usize::MAX,
            limit,
            full,
            cancel,
        }
    }

    #[inline(always)]
    #[allow(clippy::cast_possible_truncation, clippy::inline_always)]
    fn push(&mut self, cell_index: usize, value: Complex32) -> Result<(), &'static str> {
        self.values.push(value);
        if cell_index == self.next_cell && self.run_len < u32::MAX {
            self.run_len += 1;
            self.next_cell += 1;
        } else {
            if self.run_len > 0 {
                self.runs.push(FieldRun {
                    start_cell: self.run_start,
                    len: self.run_len,
                });
            }
            self.run_start = cell_index as u32;
            self.run_len = 1;
            self.next_cell = cell_index + 1;
        }
        let bytes = self.values.len() * std::mem::size_of::<Complex32>()
            + (self.runs.len() + 1) * std::mem::size_of::<FieldRun>();
        if bytes < self.limit {
            Ok(())
        } else {
            *self.full = true;
            Err("influence record limit reached")
        }
    }
}

impl Drop for FieldRunWriter<'_> {
    fn drop(&mut self) {
        if self.run_len > 0 {
            self.runs.push(FieldRun {
                start_cell: self.run_start,
                len: self.run_len,
            });
            self.run_len = 0;
        }
    }
}

struct RecordField<'a, const COHERENT: bool>(FieldRunWriter<'a>);

impl<const COHERENT: bool> InfluenceSink for RecordField<'_, COHERENT> {
    const NEEDS_RECEIVER_ANGLE: bool = false;
    const NEEDS_INCOHERENT: bool = !COHERENT;
    const IS_EIGENRAYS: bool = false;
    const IS_FIELD: bool = true;
    const IS_COHERENT_FIELD: bool = COHERENT;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        _state_index: usize,
        amplitude: f64,
        phase_radians: f64,
        delay: Complex64,
        _source_angle_degrees: f64,
        _receiver_angle_degrees: f64,
        _top_bounces: u32,
        _bottom_bounces: u32,
        incoherent_intensity: f64,
        _frequency_hz: f64,
        angular_frequency: f64,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.0.cancel)?;
        }
        let value = if COHERENT {
            coherent_field_contribution(amplitude, phase_radians, delay, angular_frequency)
        } else {
            incoherent_field_contribution(incoherent_intensity, delay.im, angular_frequency)
        };
        self.0.push(cell_index, value)
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_field_value(
        &mut self,
        cell_index: usize,
        value: Complex32,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.0.cancel)?;
        }
        self.0.push(cell_index, value)
    }
}

struct ApplyArrivals<'a> {
    receivers: &'a mut [ReceiverArrivals],
    limits: &'a InfluenceLimits,
    counts: &'a mut InfluenceCounts,
    cancel: Option<&'a AtomicBool>,
}

impl InfluenceSink for ApplyArrivals<'_> {
    const NEEDS_RECEIVER_ANGLE: bool = true;
    const NEEDS_INCOHERENT: bool = false;
    const IS_EIGENRAYS: bool = false;
    const IS_FIELD: bool = false;
    const IS_COHERENT_FIELD: bool = false;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        _state_index: usize,
        amplitude: f64,
        phase_radians: f64,
        delay: Complex64,
        source_angle_degrees: f64,
        receiver_angle_degrees: f64,
        top_bounces: u32,
        bottom_bounces: u32,
        _incoherent_intensity: f64,
        frequency_hz: f64,
        _angular_frequency: f64,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.cancel)?;
        }
        add_arrival(
            &mut self.receivers[cell_index],
            ArrivalCandidate {
                amplitude,
                phase_radians,
                delay,
                source_angle_degrees,
                receiver_angle_degrees,
                top_bounces,
                bottom_bounces,
                incoherent_intensity: 0.0,
            },
            frequency_hz,
            self.limits,
            self.counts,
        )
    }
}

struct RecordArrivals<'a> {
    candidates: &'a mut Vec<(usize, ArrivalCandidate)>,
    max_len: usize,
    full: &'a mut bool,
    cancel: Option<&'a AtomicBool>,
}

impl InfluenceSink for RecordArrivals<'_> {
    const NEEDS_RECEIVER_ANGLE: bool = true;
    const NEEDS_INCOHERENT: bool = false;
    const IS_EIGENRAYS: bool = false;
    const IS_FIELD: bool = false;
    const IS_COHERENT_FIELD: bool = false;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        _state_index: usize,
        amplitude: f64,
        phase_radians: f64,
        delay: Complex64,
        source_angle_degrees: f64,
        receiver_angle_degrees: f64,
        top_bounces: u32,
        bottom_bounces: u32,
        _incoherent_intensity: f64,
        _frequency_hz: f64,
        _angular_frequency: f64,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.cancel)?;
        }
        self.candidates.push((
            cell_index,
            ArrivalCandidate {
                amplitude,
                phase_radians,
                delay,
                source_angle_degrees,
                receiver_angle_degrees,
                top_bounces,
                bottom_bounces,
                incoherent_intensity: 0.0,
            },
        ));
        if self.candidates.len() < self.max_len {
            Ok(())
        } else {
            *self.full = true;
            Err("influence record limit reached")
        }
    }
}

struct ApplyEigenrays<'a> {
    receivers: &'a mut [ReceiverEigenrays],
    states: &'a [RayState],
    limits: &'a InfluenceLimits,
    counts: &'a mut InfluenceCounts,
    cancel: Option<&'a AtomicBool>,
}

impl InfluenceSink for ApplyEigenrays<'_> {
    const NEEDS_RECEIVER_ANGLE: bool = false;
    const NEEDS_INCOHERENT: bool = false;
    const IS_EIGENRAYS: bool = true;
    const IS_FIELD: bool = false;
    const IS_COHERENT_FIELD: bool = false;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        state_index: usize,
        _amplitude: f64,
        _phase_radians: f64,
        _delay: Complex64,
        source_angle_degrees: f64,
        _receiver_angle_degrees: f64,
        _top_bounces: u32,
        _bottom_bounces: u32,
        _incoherent_intensity: f64,
        _frequency_hz: f64,
        _angular_frequency: f64,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.cancel)?;
        }
        add_eigenray(
            self.receivers,
            EigenrayHit {
                cell_index,
                state_index,
                source_angle_degrees,
            },
            self.states,
            self.limits,
            self.counts,
        )
    }
}

struct RecordEigenrays<'a> {
    hits: &'a mut Vec<EigenrayHit>,
    max_len: usize,
    full: &'a mut bool,
    cancel: Option<&'a AtomicBool>,
}

impl InfluenceSink for RecordEigenrays<'_> {
    const NEEDS_RECEIVER_ANGLE: bool = false;
    const NEEDS_INCOHERENT: bool = false;
    const IS_EIGENRAYS: bool = true;
    const IS_FIELD: bool = false;
    const IS_COHERENT_FIELD: bool = false;

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell_index: usize,
        state_index: usize,
        _amplitude: f64,
        _phase_radians: f64,
        _delay: Complex64,
        source_angle_degrees: f64,
        _receiver_angle_degrees: f64,
        _top_bounces: u32,
        _bottom_bounces: u32,
        _incoherent_intensity: f64,
        _frequency_hz: f64,
        _angular_frequency: f64,
    ) -> Result<(), &'static str> {
        if cell_index.is_multiple_of(256) {
            crate::cancellation::check_token(self.cancel)?;
        }
        self.hits.push(EigenrayHit {
            cell_index,
            state_index,
            source_angle_degrees,
        });
        if self.hits.len() < self.max_len {
            Ok(())
        } else {
            *self.full = true;
            Err("influence record limit reached")
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn dispatch_cartesian<K: CartesianKernel>(
    case: &Case,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    sorted: bool,
    uniform_depth_grid: Option<UniformDepthGrid>,
    cancel: Option<&AtomicBool>,
    recorder: &mut Recorder<'_, '_>,
) -> Result<(), &'static str> {
    match recorder {
        Recorder::Apply {
            target,
            coherent,
            states: ray_states,
            limits,
            counts,
        } => match target {
            InfluenceTarget::Field(pressure) if *coherent => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                uniform_depth_grid,
                &mut ApplyField::<true> { pressure, cancel },
            ),
            InfluenceTarget::Field(pressure) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                &mut ApplyField::<false> { pressure, cancel },
            ),
            InfluenceTarget::Arrivals(receivers) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                &mut ApplyArrivals {
                    receivers,
                    limits,
                    counts,
                    cancel,
                },
            ),
            InfluenceTarget::Eigenrays(receivers) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                &mut ApplyEigenrays {
                    receivers,
                    states: ray_states,
                    limits,
                    counts,
                    cancel,
                },
            ),
        },
        Recorder::Record {
            effects,
            limit,
            full,
        } => match &mut **effects {
            Effects::Field {
                coherent,
                runs,
                values,
            } if *coherent => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                uniform_depth_grid,
                &mut RecordField::<true>(FieldRunWriter::new(runs, values, *limit, full, cancel)),
            ),
            Effects::Field { runs, values, .. } => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                &mut RecordField::<false>(FieldRunWriter::new(runs, values, *limit, full, cancel)),
            ),
            Effects::Arrivals(candidates) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                &mut RecordArrivals {
                    candidates,
                    max_len: limit.div_ceil(std::mem::size_of::<(usize, ArrivalCandidate)>()),
                    full,
                    cancel,
                },
            ),
            Effects::Eigenrays(hits) => K::run(
                case,
                states,
                launch_angle_radians,
                angular_spacing_radians,
                sorted,
                None,
                &mut RecordEigenrays {
                    hits,
                    max_len: limit.div_ceil(std::mem::size_of::<EigenrayHit>()),
                    full,
                    cancel,
                },
            ),
        },
    }
}
