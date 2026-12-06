use super::{
    AtomicBool, CartesianRay, Complex32, RangeHitContext, RayState, Recorder,
    coherent_field_contribution, incoherent_field_contribution,
};
use crate::solver::influence::{
    ArrivalCandidate, Effects, EigenrayHit, FieldRun, InfluenceCounts, InfluenceLimits,
    InfluenceTarget, ReceiverArrivals, ReceiverEigenrays, add_arrival, add_eigenray,
};
#[cfg(test)]
mod tests;

#[inline]
fn check_cell(cell: usize, cancel: Option<&AtomicBool>) -> Result<(), &'static str> {
    if cell.is_multiple_of(256) {
        crate::cancellation::check_token(cancel)?;
    }
    Ok(())
}

/// Exact hits are lazy: an eigenray needs the intersection, not the weight,
/// phase or delay. Certified coherent fields can write a rounded cell directly.
pub(super) trait InfluenceSink {
    const NEEDS_RECEIVER_ANGLE: bool = false;
    const NEEDS_INCOHERENT: bool = false;
    const IS_COHERENT_FIELD: bool = false;

    // Keep the exact Gaussian weight and field write in the same depth loop.
    // Otherwise LLVM outlines a call per accepted cell, even on lossy rays.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn record_hit(
        &mut self,
        cell: usize,
        ctx: &RangeHitContext<'_>,
        candidate: impl FnOnce() -> ArrivalCandidate,
    ) -> Result<(), &'static str> {
        let c = candidate();
        let value = if Self::IS_COHERENT_FIELD {
            coherent_field_contribution(
                c.amplitude,
                c.phase_radians,
                c.delay,
                ctx.angular_frequency,
            )
        } else {
            incoherent_field_contribution(c.incoherent_intensity, c.delay.im, ctx.angular_frequency)
        };
        self.record_field_value(cell, value)
    }
    fn record_field_value(&mut self, _cell: usize, _value: Complex32) -> Result<(), &'static str> {
        unreachable!("only field sinks receive rounded contributions")
    }
}

struct ApplyField<'a, const COHERENT: bool> {
    pressure: &'a mut [Complex32],
    cancel: Option<&'a AtomicBool>,
}
impl<const COHERENT: bool> InfluenceSink for ApplyField<'_, COHERENT> {
    const NEEDS_INCOHERENT: bool = !COHERENT;
    const IS_COHERENT_FIELD: bool = COHERENT;
    #[inline]
    fn record_field_value(&mut self, cell: usize, value: Complex32) -> Result<(), &'static str> {
        check_cell(cell, self.cancel)?;
        self.pressure[cell] += value;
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
    const NEEDS_INCOHERENT: bool = !COHERENT;
    const IS_COHERENT_FIELD: bool = COHERENT;
    #[inline]
    fn record_field_value(&mut self, cell: usize, value: Complex32) -> Result<(), &'static str> {
        check_cell(cell, self.0.cancel)?;
        self.0.push(cell, value)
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
    #[inline]
    fn record_hit(
        &mut self,
        cell: usize,
        ctx: &RangeHitContext<'_>,
        candidate: impl FnOnce() -> ArrivalCandidate,
    ) -> Result<(), &'static str> {
        check_cell(cell, self.cancel)?;
        add_arrival(
            &mut self.receivers[cell],
            candidate(),
            ctx.frequency_hz,
            self.limits,
            self.counts,
        )
    }
}

struct ApplyEigenrays<'a> {
    receivers: &'a mut [ReceiverEigenrays],
    states: &'a [RayState],
    limits: &'a InfluenceLimits,
    counts: &'a mut InfluenceCounts,
    cancel: Option<&'a AtomicBool>,
}
impl RangeHitContext<'_> {
    fn eigenray(&self, cell_index: usize) -> EigenrayHit {
        EigenrayHit {
            cell_index,
            state_index: self.state_index,
            source_angle_degrees: self.launch_angle_degrees,
        }
    }
}
impl InfluenceSink for ApplyEigenrays<'_> {
    #[inline]
    fn record_hit(
        &mut self,
        cell: usize,
        ctx: &RangeHitContext<'_>,
        _: impl FnOnce() -> ArrivalCandidate,
    ) -> Result<(), &'static str> {
        check_cell(cell, self.cancel)?;
        add_eigenray(
            self.receivers,
            ctx.eigenray(cell),
            self.states,
            self.limits,
            self.counts,
        )
    }
}

/// Fixed-size records, unlike the compressed field runs. Reaching (not
/// exceeding) the byte budget gives the ray back to the applying thread.
struct Limited<'a, T> {
    items: &'a mut Vec<T>,
    max_len: usize,
    full: &'a mut bool,
    cancel: Option<&'a AtomicBool>,
}
impl<'a, T> Limited<'a, T> {
    fn new(
        items: &'a mut Vec<T>,
        limit: usize,
        full: &'a mut bool,
        cancel: Option<&'a AtomicBool>,
    ) -> Self {
        Self {
            items,
            max_len: limit.div_ceil(std::mem::size_of::<T>()),
            full,
            cancel,
        }
    }
    #[inline]
    fn push(&mut self, item: T) -> Result<(), &'static str> {
        self.items.push(item);
        if self.items.len() < self.max_len {
            Ok(())
        } else {
            *self.full = true;
            Err("influence record limit reached")
        }
    }
}
impl InfluenceSink for Limited<'_, (usize, ArrivalCandidate)> {
    const NEEDS_RECEIVER_ANGLE: bool = true;
    #[inline]
    fn record_hit(
        &mut self,
        cell: usize,
        _: &RangeHitContext<'_>,
        candidate: impl FnOnce() -> ArrivalCandidate,
    ) -> Result<(), &'static str> {
        check_cell(cell, self.cancel)?;
        self.push((cell, candidate()))
    }
}
impl InfluenceSink for Limited<'_, EigenrayHit> {
    #[inline]
    fn record_hit(
        &mut self,
        cell: usize,
        ctx: &RangeHitContext<'_>,
        _: impl FnOnce() -> ArrivalCandidate,
    ) -> Result<(), &'static str> {
        check_cell(cell, self.cancel)?;
        self.push(ctx.eigenray(cell))
    }
}

pub(super) fn dispatch_cartesian<B: super::BeamProfile>(
    ray: &CartesianRay<'_>,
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
            InfluenceTarget::Field(pressure) if *coherent => {
                ray.run::<B, _>(&mut ApplyField::<true> { pressure, cancel })
            }
            InfluenceTarget::Field(pressure) => {
                ray.run::<B, _>(&mut ApplyField::<false> { pressure, cancel })
            }
            InfluenceTarget::Arrivals(receivers) => ray.run::<B, _>(&mut ApplyArrivals {
                receivers,
                limits,
                counts,
                cancel,
            }),
            InfluenceTarget::Eigenrays(receivers) => ray.run::<B, _>(&mut ApplyEigenrays {
                receivers,
                states: ray_states,
                limits,
                counts,
                cancel,
            }),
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
            } if *coherent => ray.run::<B, _>(&mut RecordField::<true>(FieldRunWriter::new(
                runs, values, *limit, full, cancel,
            ))),
            Effects::Field { runs, values, .. } => ray.run::<B, _>(&mut RecordField::<false>(
                FieldRunWriter::new(runs, values, *limit, full, cancel),
            )),
            Effects::Arrivals(candidates) => {
                ray.run::<B, _>(&mut Limited::new(candidates, *limit, full, cancel))
            }
            Effects::Eigenrays(hits) => {
                ray.run::<B, _>(&mut Limited::new(hits, *limit, full, cancel))
            }
        },
    }
}
