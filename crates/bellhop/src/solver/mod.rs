mod boundary;
mod influence;
mod integrator;
mod reflection;
mod ssp;

use crate::Case;
use crate::diagnostic::{Diagnostic, DiagnosticReport, SourceLocation};
use crate::model::{
    BeamFamily, BoundaryCondition, ReceiverGrid, RunKind, SourceBeamPattern, SspInterpolation,
};
pub use crate::result::*;

use boundary::{BoundaryGeometry, BoundarySide};
use influence::{
    Effects, InfluenceCounts, InfluenceLimits, InfluenceTarget, Recorder, UniformDepthGrid,
    cerveny_cartesian, cerveny_ray_centered, detect_uniform_depth_grid, geo_gaussian_cartesian,
    geo_hat_cartesian, geo_hat_ray_centered, scale_arrivals, scale_pressure, simple_gaussian,
};
use integrator::{
    AnalyticMunkKind, CLinearKind, CubicSplineKind, N2LinearKind, PchipKind, QuadrilateralKind,
    RayState, SspKind, StepLimits, step_2d,
};
use num_complex::{Complex32, Complex64};
use reflection::reflect_2d;
use ssp::{SegmentState, SoundSpeedModel};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Rays evaluated ahead of the next to apply, per thread, for dense fields.
const FIELD_RAYS_PER_THREAD: usize = 4;
/// Rays evaluated ahead of the next to apply, per thread, for sparse runs
/// (arrivals, eigenrays, trajectories) whose recorded products are tiny.
const SPARSE_RAYS_PER_THREAD: usize = 16;
/// Recorded ray products waiting to be applied; no ray starts while they hold more.
const BATCH_BYTES: usize = 256 << 20;
/// Influence a worker records for one ray; a larger ray is given up and applied
/// by the calling thread instead.
const RAY_RECORD_BYTES: usize = 32 << 20;

/// Resource limits for deterministic simulation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SimulationLimits {
    pub max_rays: usize,
    pub max_steps_per_ray: usize,
    pub max_total_ray_points: usize,
    pub max_arrivals_per_receiver: usize,
    pub max_total_arrivals: usize,
    pub max_eigenrays: usize,
    pub max_total_eigenray_points: usize,
    pub max_field_cells: usize,
}

impl Default for SimulationLimits {
    fn default() -> Self {
        Self {
            max_rays: 1_000_000,
            max_steps_per_ray: 100_000,
            max_total_ray_points: 20_000_000,
            max_arrivals_per_receiver: 20_000_000,
            max_total_arrivals: 20_000_000,
            max_eigenrays: 1_000_000,
            max_total_eigenray_points: 20_000_000,
            max_field_cells: 20_000_000,
        }
    }
}

/// Runs a loaded case using the deterministic compatibility path.
///
/// Runs ray traces, eigenrays, arrivals, or coherent/semi-coherent/incoherent
/// pressure fields with the supported two-dimensional influence models.
/// Unsupported run-kind and beam-family combinations return a structured
/// diagnostic.
///
/// # Errors
///
/// Returns diagnostics for unsupported modes, exceeded resource limits, or
/// non-finite and otherwise invalid numerical states.
pub fn run(case: &Case, limits: SimulationLimits) -> Result<SimulationResult, DiagnosticReport> {
    let result = crate::cancellation::check()
        .map_err(|message| resource_report(case, message))
        .and_then(|()| run_inner(case, limits, RAY_RECORD_BYTES));
    if crate::cancellation::cancelled() {
        return Err(report(Diagnostic::error(
            "BH0304",
            "simulation cancelled",
            "execution",
            SourceLocation::file(&case.environment.source_path),
        )));
    }
    result
}

#[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
fn run_inner(
    case: &Case,
    limits: SimulationLimits,
    ray_record_bytes: usize,
) -> Result<SimulationResult, DiagnosticReport> {
    let influence_supported = matches!(
        case.environment.run.beam_family,
        Some(
            BeamFamily::GeometricHatCartesian
                | BeamFamily::GeometricHatRayCentered
                | BeamFamily::GeometricGaussianCartesian
        )
    ) || (case.environment.run.kind == RunKind::Eigenrays
        && case.environment.run.beam_family == Some(BeamFamily::SimpleGaussian));
    let field_run = matches!(
        case.environment.run.kind,
        RunKind::Coherent | RunKind::SemiCoherent | RunKind::Incoherent
    );
    let field_influence_supported = matches!(
        case.environment.run.beam_family,
        Some(
            BeamFamily::GeometricHatCartesian
                | BeamFamily::GeometricHatRayCentered
                | BeamFamily::GeometricGaussianCartesian
                | BeamFamily::SimpleGaussian
                | BeamFamily::CervenyCartesian
                | BeamFamily::CervenyRayCentered
        )
    );
    if (matches!(
        case.environment.run.kind,
        RunKind::Eigenrays | RunKind::Arrivals
    ) && !influence_supported)
        || (field_run && !field_influence_supported)
    {
        return Err(report(Diagnostic::error(
            "BH0301",
            "the selected influence model is not yet supported for this run kind",
            "run.beam_family",
            SourceLocation::file(&case.environment.source_path),
        )));
    }
    let ray_count = selected_angles(case)
        .len()
        .checked_mul(case.environment.positions.source_depths_m.len())
        .ok_or_else(|| resource_report(case, "ray count overflowed"))?;
    let receiver_count = checked_receiver_count(case)
        .ok_or_else(|| resource_report(case, "receiver count overflowed"))?;
    let requested_field_cells = if field_run {
        receiver_count
            .checked_mul(case.environment.positions.source_depths_m.len())
            .ok_or_else(|| resource_report(case, "field cell count overflowed"))?
    } else {
        0
    };
    if requested_field_cells > limits.max_field_cells {
        return Err(resource_report(
            case,
            &format!(
                "simulation requests {requested_field_cells} field cells; limit is {}",
                limits.max_field_cells
            ),
        ));
    }
    if ray_count > limits.max_rays {
        return Err(report(Diagnostic::error(
            "BH0303",
            format!(
                "simulation requests {ray_count} rays; limit is {}",
                limits.max_rays
            ),
            "simulation_limits.max_rays",
            SourceLocation::file(&case.environment.source_path),
        )));
    }
    if limits.max_steps_per_ray < 2
        || limits.max_total_ray_points < ray_count
        || (case.environment.run.kind == RunKind::Arrivals
            && (limits.max_arrivals_per_receiver == 0 || limits.max_total_arrivals == 0))
        || (case.environment.run.kind == RunKind::Eigenrays
            && (limits.max_eigenrays == 0 || limits.max_total_eigenray_points == 0))
    {
        return Err(report(Diagnostic::error(
            "BH0303",
            "simulation resource limits are too small",
            "simulation_limits",
            SourceLocation::file(&case.environment.source_path),
        )));
    }
    if matches!(
        case.environment.top_boundary.condition,
        BoundaryCondition::WriteReflectionCoefficient
    ) || matches!(
        case.environment.bottom_boundary.condition,
        BoundaryCondition::WriteReflectionCoefficient
    ) {
        return Err(report(Diagnostic::error(
            "BH0301",
            "W boundary reflection-table generation is not supported",
            "boundary.condition",
            SourceLocation::file(&case.environment.source_path),
        )));
    }

    let sound_speed = SoundSpeedModel::new(case).map_err(report)?;
    let boundaries = BoundaryGeometry::new(case);
    let step_m = if case.environment.trace.step_m == 0.0 {
        (case.environment.sound_speed.bottom_depth_m - case.environment.sound_speed.top_depth_m)
            / 10.0
    } else {
        case.environment.trace.step_m
    };
    let step_limits = StepLimits {
        base_step_m: step_m,
        max_range_m: case.environment.trace.max_range_m,
        max_depth_m: case.environment.trace.max_depth_m,
    };

    let reference_max_arrivals = (limits.max_total_arrivals / receiver_count.max(1)).max(10);
    let influence_limits = InfluenceLimits {
        max_arrivals_per_receiver: limits.max_arrivals_per_receiver.min(reference_max_arrivals),
        max_total_arrivals: limits.max_total_arrivals,
        max_eigenrays: limits.max_eigenrays,
        max_eigenray_points: limits.max_total_eigenray_points,
    };
    let all_angles = &case.environment.trace.launch_angles_degrees;
    let angular_spacing_radians = if all_angles.len() == 1 {
        0.0
    } else {
        ((all_angles[all_angles.len() - 1] - all_angles[0]) / (all_angles.len() - 1) as f64)
            .to_radians()
    };
    let mut counts = InfluenceCounts {
        arrivals: 0,
        eigenrays: 0,
        eigenray_points: 0,
    };
    let mut total_points = 0_usize;
    let mut sources = Vec::new();
    let mut arrival_sources = Vec::new();
    let mut eigenray_sources = Vec::new();
    let mut field_sources = Vec::new();
    let depths_sorted = case.environment.run.kind != RunKind::Rays
        && matches!(
            case.environment.run.beam_family,
            Some(BeamFamily::GeometricHatCartesian | BeamFamily::GeometricGaussianCartesian)
        )
        && case.environment.run.receiver_grid == ReceiverGrid::Rectilinear
        && case.environment.positions.receiver_depths_m.is_sorted();
    let uniform_depth_grid = if depths_sorted && case.environment.run.kind == RunKind::Coherent {
        detect_uniform_depth_grid(&case.environment.positions.receiver_depths_m)
    } else {
        None
    };
    let cancel_token = crate::cancellation::current();
    let angles = selected_angles(case);
    // Workers trace and evaluate rays ahead; this thread applies them in launch
    // order, so every sum, merge, limit and error is that of one thread.
    let workers = crate::parallelism::effective_workers()
        .min(angles.len())
        .max(1);
    let rays_per_thread = if field_run {
        FIELD_RAYS_PER_THREAD
    } else {
        SPARSE_RAYS_PER_THREAD
    };
    let window = workers.saturating_mul(rays_per_thread).max(1);
    let max_recycled_bytes = BATCH_BYTES / window;
    let max_scratch_bytes = BATCH_BYTES / workers;
    let inputs = RayInputs {
        case,
        sound_speed: &sound_speed,
        boundaries: &boundaries,
        step_limits,
        limits,
        angular_spacing_radians,
        depths_sorted,
        uniform_depth_grid,
        cancel_token,
        ray_record_bytes,
        max_scratch_bytes,
        oversized: AtomicBool::new(false),
    };
    for &source_depth_m in &case.environment.positions.source_depths_m {
        let mut rays = Vec::with_capacity(angles.len());
        let mut arrival_receivers = if case.environment.run.kind == RunKind::Arrivals {
            make_arrival_receivers(case, receiver_count)
        } else {
            Vec::new()
        };
        let mut eigenray_receivers = if case.environment.run.kind == RunKind::Eigenrays {
            make_eigenray_receivers(case, receiver_count)
        } else {
            Vec::new()
        };
        let mut pressure = if field_run {
            vec![Complex32::new(0.0, 0.0); receiver_count]
        } else {
            Vec::new()
        };
        let mut source_speed_mps = 0.0;
        // At most the ray points of the rays before any ray still being evaluated.
        let applied_points = AtomicUsize::new(total_points);
        crate::parallelism::for_each_ordered_with(
            angles.len(),
            window,
            BATCH_BYTES,
            |ray: &Result<EvaluatedRay, _>| ray.as_ref().map_or(0, EvaluatedRay::bytes),
            || Vec::with_capacity(limits.max_steps_per_ray.min(256)),
            |states_scratch, recycled_effects, index| {
                evaluate_ray(
                    &inputs,
                    states_scratch,
                    recycled_effects,
                    source_depth_m,
                    angles[index],
                    applied_points.load(Ordering::Relaxed),
                    workers > 1 && (!field_run || u32::try_from(receiver_count).is_ok()),
                )
            },
            |index, ray| {
                let launch_angle_degrees = angles[index];
                crate::cancellation::check_token(inputs.cancel_token.as_deref())
                    .map_err(|m| resource_report(case, m))?;
                let ray = ray.map_err(|message| {
                    report(Diagnostic::error(
                        "BH0302",
                        format!(
                            "ray at source depth {source_depth_m} m and launch angle {launch_angle_degrees}° failed: {message}"
                        ),
                        "ray_trace",
                        SourceLocation::file(&case.environment.source_path),
                    ))
                })?;
                source_speed_mps = ray.source_speed_mps;
                total_points = total_points
                    .checked_add(ray.point_count)
                    .ok_or_else(|| resource_report(case, "total ray-point count overflowed"))?;
                if total_points > limits.max_total_ray_points {
                    return Err(resource_report(
                        case,
                        &format!(
                            "simulation traced more than {} ray points",
                            limits.max_total_ray_points
                        ),
                    ));
                }
                applied_points.store(total_points, Ordering::Relaxed);
                let mut recycled_effects = None;
                let mut recycled_states = None;
                match ray.product {
                    RayProduct::OverLimit => unreachable!("the ray-point check rejects this ray"),
                    RayProduct::Trajectory(trajectory) => rays.push(trajectory),
                    RayProduct::Influence {
                        mut states,
                        recorded,
                    } => {
                        let mut target = match case.environment.run.kind {
                            RunKind::Eigenrays => {
                                InfluenceTarget::Eigenrays(&mut eigenray_receivers)
                            }
                            RunKind::Arrivals => InfluenceTarget::Arrivals(&mut arrival_receivers),
                            _ => InfluenceTarget::Field(&mut pressure),
                        };
                        let outcome = if let Some((mut effects, failure)) = recorded {
                            let applied = influence::apply(
                                &mut effects,
                                &mut target,
                                &states,
                                case.environment.frequency_hz,
                                &influence_limits,
                                &mut counts,
                            );
                            let effects_cap = effects.capacity_bytes();
                            let mut recycled_bytes = 0_usize;
                            if effects_cap <= max_recycled_bytes {
                                recycled_effects = Some(effects);
                                recycled_bytes = effects_cap;
                            }
                            if !states.is_empty()
                                && recycled_bytes.saturating_add(
                                    states
                                        .capacity()
                                        .saturating_mul(std::mem::size_of::<RayState>()),
                                ) <= max_recycled_bytes
                            {
                                states.clear();
                                recycled_states = Some(states);
                            }
                            applied.and_then(|()| failure.map_or(Ok(()), Err))
                        } else {
                            // Apply each effect as it is found, as a single thread does.
                            let outcome = record_influence(
                                case,
                                &sound_speed,
                                &states,
                                launch_angle_degrees.to_radians(),
                                angular_spacing_radians,
                                depths_sorted,
                                uniform_depth_grid,
                                inputs.cancel_token.as_deref(),
                                &mut Recorder::Apply {
                                    target: &mut target,
                                    coherent: case.environment.run.kind == RunKind::Coherent,
                                    states: &states,
                                    limits: &influence_limits,
                                    counts: &mut counts,
                                },
                            );
                            if states
                                .capacity()
                                .saturating_mul(std::mem::size_of::<RayState>())
                                <= max_recycled_bytes
                            {
                                states.clear();
                                recycled_states = Some(states);
                            }
                            outcome
                        };
                        outcome.map_err(|message| resource_report(case, message))?;
                    }
                }
                let recycled = (recycled_effects.is_some() || recycled_states.is_some()).then_some(
                    RayRecycle {
                        effects: recycled_effects,
                        states: recycled_states,
                    },
                );
                Ok(recycled)
            },
        )?;
        match case.environment.run.kind {
            RunKind::Rays => sources.push(SourceRaySet {
                source_depth_m,
                rays,
            }),
            RunKind::Eigenrays => eigenray_sources.push(SourceEigenrays {
                source_depth_m,
                receivers: eigenray_receivers,
            }),
            RunKind::Arrivals => {
                scale_arrivals(case, &mut arrival_receivers);
                arrival_sources.push(SourceArrivals {
                    source_depth_m,
                    receivers: arrival_receivers,
                });
            }
            RunKind::Coherent | RunKind::SemiCoherent | RunKind::Incoherent => {
                scale_pressure(
                    case,
                    angular_spacing_radians,
                    source_speed_mps,
                    &mut pressure,
                );
                if pressure
                    .iter()
                    .any(|value| !value.re.is_finite() || !value.im.is_finite())
                {
                    return Err(report(Diagnostic::error(
                        "BH0302",
                        "pressure field scaling produced a non-finite value",
                        "pressure_field",
                        SourceLocation::file(&case.environment.source_path),
                    )));
                }
                let mut samples = Vec::with_capacity(receiver_count);
                let positions = &case.environment.positions;
                match case.environment.run.receiver_grid {
                    ReceiverGrid::Rectilinear => {
                        let mut pressure_iter = pressure.into_iter();
                        for &range_m in &positions.receiver_ranges_m {
                            for &depth_m in &positions.receiver_depths_m {
                                samples.push(FieldSample {
                                    range_m,
                                    depth_m,
                                    pressure: pressure_iter
                                        .next()
                                        .expect("pressure length matches receiver count"),
                                });
                            }
                        }
                    }
                    ReceiverGrid::Irregular => {
                        for ((&range_m, &depth_m), pressure) in positions
                            .receiver_ranges_m
                            .iter()
                            .zip(&positions.receiver_depths_m)
                            .zip(pressure)
                        {
                            samples.push(FieldSample {
                                range_m,
                                depth_m,
                                pressure,
                            });
                        }
                    }
                }
                field_sources.push(SourceField {
                    source_depth_m,
                    samples,
                });
            }
        }
    }
    Ok(SimulationResult {
        title: case.environment.title.clone(),
        frequency_hz: case.environment.frequency_hz,
        legacy_run_options: case.environment.run.legacy.clone(),
        sources,
        arrival_sources,
        eigenray_sources,
        field_sources,
    })
}

fn selected_angles(case: &Case) -> &[f64] {
    match case.environment.trace.selected_launch_angle {
        Some(index) => &case.environment.trace.launch_angles_degrees[index - 1..index],
        None => &case.environment.trace.launch_angles_degrees,
    }
}

/// Shared inputs of every ray of a run.
struct RayInputs<'a> {
    case: &'a Case,
    sound_speed: &'a SoundSpeedModel,
    boundaries: &'a BoundaryGeometry,
    step_limits: StepLimits,
    limits: SimulationLimits,
    angular_spacing_radians: f64,
    depths_sorted: bool,
    uniform_depth_grid: Option<UniformDepthGrid>,
    cancel_token: Option<Arc<AtomicBool>>,
    ray_record_bytes: usize,
    max_scratch_bytes: usize,
    /// Set once a ray outgrows `ray_record_bytes`: the calling thread then
    /// applies every later ray itself instead of evaluating it twice.
    oversized: AtomicBool,
}

/// One traced ray and what it contributes, evaluated independently of other rays.
struct EvaluatedRay {
    source_speed_mps: f64,
    point_count: usize,
    product: RayProduct,
}

impl EvaluatedRay {
    fn bytes(&self) -> usize {
        match &self.product {
            RayProduct::OverLimit => 0,
            RayProduct::Trajectory(trajectory) => {
                trajectory.points.len() * std::mem::size_of::<RayPoint>()
            }
            RayProduct::Influence { states, recorded } => {
                states.len() * std::mem::size_of::<RayState>()
                    + recorded.as_ref().map_or(0, |(effects, _)| effects.bytes())
            }
        }
    }
}

enum RayProduct {
    /// Exceeds the ray-point limit whatever the rays before it hold, so nothing
    /// more is evaluated.
    OverLimit,
    Trajectory(RayTrajectory),
    Influence {
        /// Kept for eigenrays, whose hits copy a prefix of the ray, and for
        /// rays the calling thread evaluates.
        states: Vec<RayState>,
        /// The recorded effects and the influence error raised after them, or
        /// `None` when the calling thread applies the ray as it evaluates it.
        recorded: Option<(Effects, Option<&'static str>)>,
    },
}

/// Empty buffers returned by `apply` for reuse by workers under the pipeline lock.
struct RayRecycle {
    effects: Option<Effects>,
    states: Option<Vec<RayState>>,
}

fn park_states_scratch(
    states_scratch: &mut Vec<RayState>,
    mut states: Vec<RayState>,
    max_bytes: usize,
) {
    if states
        .capacity()
        .saturating_mul(std::mem::size_of::<RayState>())
        <= max_bytes
    {
        states.clear();
        *states_scratch = states;
    }
}

/// Trace one ray and, when `record`, record its influence without applying it.
/// `points_before` is at most the ray-point total of the rays before this one.
fn evaluate_ray(
    inputs: &RayInputs<'_>,
    states_scratch: &mut Vec<RayState>,
    recycled: Option<RayRecycle>,
    source_depth_m: f64,
    launch_angle_degrees: f64,
    points_before: usize,
    record: bool,
) -> Result<EvaluatedRay, &'static str> {
    let case = inputs.case;
    let (recycled_effects, recycled_states) = match recycled {
        Some(recycle) => (recycle.effects, recycle.states),
        None => (None, None),
    };
    let states_buf = if states_scratch.capacity() > 0 {
        std::mem::take(states_scratch)
    } else if let Some(buf) = recycled_states {
        buf
    } else {
        Vec::with_capacity(inputs.limits.max_steps_per_ray.min(256))
    };
    let traced = match trace_ray(
        case,
        inputs.sound_speed,
        inputs.boundaries,
        inputs.step_limits,
        source_depth_m,
        launch_angle_degrees,
        inputs.limits,
        inputs.cancel_token.as_deref(),
        states_buf,
    ) {
        Ok(traced) => traced,
        Err((message, states)) => {
            park_states_scratch(states_scratch, states, inputs.max_scratch_bytes);
            return Err(message);
        }
    };
    let states_buf = traced.states;
    let kind = case.environment.run.kind;
    let source_speed_mps = states_buf[0].speed_mps;
    let point_count = states_buf.len();
    let product = if points_before.saturating_add(point_count) > inputs.limits.max_total_ray_points
    {
        park_states_scratch(states_scratch, states_buf, inputs.max_scratch_bytes);
        RayProduct::OverLimit
    } else if kind == RunKind::Rays {
        let trajectory =
            trajectory_from_states(launch_angle_degrees, &states_buf, traced.termination);
        park_states_scratch(states_scratch, states_buf, inputs.max_scratch_bytes);
        RayProduct::Trajectory(trajectory)
    } else {
        let recorded = if record && !inputs.oversized.load(Ordering::Relaxed) {
            record_alone(inputs, &states_buf, launch_angle_degrees, recycled_effects)
        } else {
            None
        };
        let keep_states = kind == RunKind::Eigenrays || recorded.is_none();
        let states = if keep_states {
            states_buf
        } else {
            park_states_scratch(states_scratch, states_buf, inputs.max_scratch_bytes);
            Vec::new()
        };
        RayProduct::Influence { states, recorded }
    };
    Ok(EvaluatedRay {
        source_speed_mps,
        point_count,
        product,
    })
}

/// Record a ray's influence for later application, or `None` if it outgrows
/// `ray_record_bytes`; the calling thread then applies it, and every later ray.
fn record_alone(
    inputs: &RayInputs<'_>,
    states: &[RayState],
    launch_angle_degrees: f64,
    recycled_effects: Option<Effects>,
) -> Option<(Effects, Option<&'static str>)> {
    let mut effects =
        recycled_effects.unwrap_or_else(|| Effects::new(inputs.case.environment.run.kind));
    let mut recorder = Recorder::Record {
        effects: &mut effects,
        limit: inputs.ray_record_bytes,
        full: false,
    };
    let failure = record_influence(
        inputs.case,
        inputs.sound_speed,
        states,
        launch_angle_degrees.to_radians(),
        inputs.angular_spacing_radians,
        inputs.depths_sorted,
        inputs.uniform_depth_grid,
        inputs.cancel_token.as_deref(),
        &mut recorder,
    )
    .err();
    if recorder.is_full() {
        inputs.oversized.store(true, Ordering::Relaxed);
        return None;
    }
    Some((effects, failure))
}

#[allow(clippy::too_many_arguments)]
fn record_influence(
    case: &Case,
    sound_speed: &SoundSpeedModel,
    states: &[RayState],
    launch_angle_radians: f64,
    angular_spacing_radians: f64,
    depths_sorted: bool,
    uniform_depth_grid: Option<UniformDepthGrid>,
    cancel_token: Option<&AtomicBool>,
    recorder: &mut Recorder<'_, '_>,
) -> Result<(), &'static str> {
    match case.environment.run.beam_family {
        Some(BeamFamily::GeometricHatCartesian) => geo_hat_cartesian(
            case,
            states,
            launch_angle_radians,
            angular_spacing_radians,
            depths_sorted,
            uniform_depth_grid,
            cancel_token,
            recorder,
        ),
        Some(BeamFamily::GeometricHatRayCentered) => geo_hat_ray_centered(
            case,
            states,
            launch_angle_radians,
            angular_spacing_radians,
            recorder,
        ),
        Some(BeamFamily::GeometricGaussianCartesian) => geo_gaussian_cartesian(
            case,
            states,
            launch_angle_radians,
            angular_spacing_radians,
            depths_sorted,
            uniform_depth_grid,
            cancel_token,
            recorder,
        ),
        Some(BeamFamily::SimpleGaussian) => simple_gaussian(
            case,
            states,
            launch_angle_radians,
            angular_spacing_radians,
            recorder,
        ),
        Some(BeamFamily::CervenyCartesian) => cerveny_cartesian(
            case,
            sound_speed,
            states,
            launch_angle_radians,
            angular_spacing_radians,
            recorder,
        ),
        Some(BeamFamily::CervenyRayCentered) => cerveny_ray_centered(
            case,
            sound_speed,
            states,
            launch_angle_radians,
            angular_spacing_radians,
            recorder,
        ),
        _ => unreachable!("unsupported beam families were rejected"),
    }
}

fn checked_receiver_count(case: &Case) -> Option<usize> {
    match case.environment.run.receiver_grid {
        ReceiverGrid::Rectilinear => case
            .environment
            .positions
            .receiver_ranges_m
            .len()
            .checked_mul(case.environment.positions.receiver_depths_m.len()),
        ReceiverGrid::Irregular => Some(case.environment.positions.receiver_ranges_m.len()),
    }
}

fn make_arrival_receivers(case: &Case, receiver_count: usize) -> Vec<ReceiverArrivals> {
    let mut receivers = Vec::with_capacity(receiver_count);
    for_each_receiver_coordinate(case, |range_m, depth_m| {
        receivers.push(ReceiverArrivals {
            range_m,
            depth_m,
            arrivals: Vec::new(),
        });
    });
    receivers
}

fn make_eigenray_receivers(case: &Case, receiver_count: usize) -> Vec<ReceiverEigenrays> {
    let mut receivers = Vec::with_capacity(receiver_count);
    for_each_receiver_coordinate(case, |range_m, depth_m| {
        receivers.push(ReceiverEigenrays {
            range_m,
            depth_m,
            eigenrays: Vec::new(),
        });
    });
    receivers
}

fn for_each_receiver_coordinate(case: &Case, mut visit: impl FnMut(f64, f64)) {
    let positions = &case.environment.positions;
    match case.environment.run.receiver_grid {
        ReceiverGrid::Rectilinear => {
            for &range_m in &positions.receiver_ranges_m {
                for &depth_m in &positions.receiver_depths_m {
                    visit(range_m, depth_m);
                }
            }
        }
        ReceiverGrid::Irregular => {
            for (&range_m, &depth_m) in positions
                .receiver_ranges_m
                .iter()
                .zip(&positions.receiver_depths_m)
            {
                visit(range_m, depth_m);
            }
        }
    }
}

struct TracedRay {
    states: Vec<RayState>,
    termination: RayTermination,
}

#[allow(clippy::too_many_arguments)]
fn trace_ray(
    case: &Case,
    sound_speed: &SoundSpeedModel,
    boundaries: &BoundaryGeometry,
    step_limits: StepLimits,
    source_depth_m: f64,
    launch_angle_degrees: f64,
    limits: SimulationLimits,
    cancel_token: Option<&AtomicBool>,
    states: Vec<RayState>,
) -> Result<TracedRay, (&'static str, Vec<RayState>)> {
    match sound_speed.kind() {
        SspInterpolation::AnalyticMunk => trace_ray_with::<AnalyticMunkKind>(
            case,
            sound_speed,
            boundaries,
            step_limits,
            source_depth_m,
            launch_angle_degrees,
            limits,
            cancel_token,
            states,
        ),
        SspInterpolation::N2Linear => trace_ray_with::<N2LinearKind>(
            case,
            sound_speed,
            boundaries,
            step_limits,
            source_depth_m,
            launch_angle_degrees,
            limits,
            cancel_token,
            states,
        ),
        SspInterpolation::CLinear => trace_ray_with::<CLinearKind>(
            case,
            sound_speed,
            boundaries,
            step_limits,
            source_depth_m,
            launch_angle_degrees,
            limits,
            cancel_token,
            states,
        ),
        SspInterpolation::Pchip => trace_ray_with::<PchipKind>(
            case,
            sound_speed,
            boundaries,
            step_limits,
            source_depth_m,
            launch_angle_degrees,
            limits,
            cancel_token,
            states,
        ),
        SspInterpolation::CubicSpline => trace_ray_with::<CubicSplineKind>(
            case,
            sound_speed,
            boundaries,
            step_limits,
            source_depth_m,
            launch_angle_degrees,
            limits,
            cancel_token,
            states,
        ),
        SspInterpolation::Quadrilateral => trace_ray_with::<QuadrilateralKind>(
            case,
            sound_speed,
            boundaries,
            step_limits,
            source_depth_m,
            launch_angle_degrees,
            limits,
            cancel_token,
            states,
        ),
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn trace_ray_with<K: SspKind>(
    case: &Case,
    sound_speed: &SoundSpeedModel,
    boundaries: &BoundaryGeometry,
    step_limits: StepLimits,
    source_depth_m: f64,
    launch_angle_degrees: f64,
    limits: SimulationLimits,
    cancel_token: Option<&AtomicBool>,
    mut states: Vec<RayState>,
) -> Result<TracedRay, (&'static str, Vec<RayState>)> {
    states.clear();
    let mut sound_segments = SegmentState::default();
    let source_position_m = [0.0, source_depth_m];
    let source_sample = match K::evaluate(sound_speed, source_position_m, &mut sound_segments) {
        Ok(sample) => sample,
        Err(message) => return Err((message, states)),
    };
    let launch_angle_radians = launch_angle_degrees.to_radians();
    let mut amplitude = source_amplitude(case.source_beam_pattern.as_ref(), launch_angle_degrees);
    if case.environment.run.kind == RunKind::SemiCoherent {
        let angular_frequency = 2.0 * std::f64::consts::PI * case.environment.frequency_hz;
        // The reference evaluates SQRT(2.0) in default (single) precision.
        amplitude *= f64::from(2.0_f32.sqrt())
            * (angular_frequency / source_sample.speed_mps
                * source_depth_m
                * launch_angle_radians.sin())
            .sin()
            .abs();
    }
    // Preserve reference RG initialization: p/q are not exported for ray runs,
    // but still participate in non-finite-state rejection. JSON round-trip ray
    // outcomes are characterized in tests/ray_solver.rs; that is not proof this
    // legacy branch is safe to remove for all inputs.
    let geometric_q = case.environment.run.beam_family == Some(BeamFamily::GeometricHatCartesian)
        || case
            .environment
            .run
            .legacy
            .chars()
            .nth(1)
            .is_some_and(|option| option == 'G');
    let initial = RayState {
        position_m: source_position_m,
        tangent: [
            launch_angle_radians.cos() / source_sample.speed_mps,
            launch_angle_radians.sin() / source_sample.speed_mps,
        ],
        p: [1.0, 0.0],
        q: if geometric_q { [0.0, 0.0] } else { [0.0, 1.0] },
        speed_mps: source_sample.speed_mps,
        travel_time_s: Complex64::new(0.0, 0.0),
        amplitude,
        phase_radians: 0.0,
        top_bounces: 0,
        bottom_bounces: 0,
    };
    states.push(initial);
    let mut top_segment = boundaries.top.segment_for_range(0.0);
    let mut bottom_segment = boundaries.bottom.segment_for_range(0.0);
    let mut beginning_top_distance = boundaries
        .top
        .signed_inside_distance(source_position_m, top_segment);
    let mut beginning_bottom_distance = boundaries
        .bottom
        .signed_inside_distance(source_position_m, bottom_segment);
    if beginning_top_distance <= 0.0 || beginning_bottom_distance <= 0.0 {
        return Ok(TracedRay {
            states,
            termination: RayTermination::SourceOutsideBoundaries,
        });
    }

    let mut consecutive_small_steps = 0_usize;
    let mut termination = RayTermination::StepLimit;
    while states.len() < limits.max_steps_per_ray {
        if states.len().is_multiple_of(256)
            && let Err(message) = crate::cancellation::check_token(cancel_token)
        {
            return Err((message, states));
        }
        let incident = *states.last().expect("initial state is present");
        let stepped = match step_2d::<K>(
            incident,
            sound_speed,
            &mut sound_segments,
            &boundaries.top,
            top_segment,
            &boundaries.bottom,
            bottom_segment,
            step_limits,
            &mut consecutive_small_steps,
        ) {
            Ok(stepped) => stepped,
            Err(message) => return Err((message, states)),
        };
        states.push(stepped);

        let top_interval = boundaries.top.range_interval(top_segment);
        if stepped.position_m[0] < top_interval[0] || stepped.position_m[0] > top_interval[1] {
            top_segment = boundaries.top.segment_for_range(stepped.position_m[0]);
        }
        let bottom_interval = boundaries.bottom.range_interval(bottom_segment);
        if stepped.position_m[0] < bottom_interval[0] || stepped.position_m[0] > bottom_interval[1]
        {
            bottom_segment = boundaries.bottom.segment_for_range(stepped.position_m[0]);
        }

        let mut ending_top_distance = boundaries
            .top
            .signed_inside_distance(stepped.position_m, top_segment);
        let mut ending_bottom_distance = boundaries
            .bottom
            .signed_inside_distance(stepped.position_m, bottom_segment);

        if beginning_top_distance > 0.0 && ending_top_distance <= 0.0 {
            if states.len() >= limits.max_steps_per_ray {
                break;
            }
            let (tangent, normal) = boundaries
                .top
                .reflection_frame(stepped.position_m, top_segment);
            let reflected = match reflect_2d(
                stepped,
                BoundarySide::Top,
                boundaries.top.segment(top_segment),
                tangent,
                normal,
                &case.environment.top_boundary.condition,
                case.top_reflection.as_ref(),
                None,
                &case.environment,
                sound_speed,
                &mut sound_segments,
                case.environment.run.beam_shift,
            ) {
                Ok(reflected) => reflected,
                Err(message) => return Err((message, states)),
            };
            states.push(reflected);
            ending_top_distance = boundaries
                .top
                .signed_inside_distance(reflected.position_m, top_segment);
            ending_bottom_distance = boundaries
                .bottom
                .signed_inside_distance(reflected.position_m, bottom_segment);
        } else if beginning_bottom_distance > 0.0 && ending_bottom_distance <= 0.0 {
            if states.len() >= limits.max_steps_per_ray {
                break;
            }
            let (tangent, normal) = boundaries
                .bottom
                .reflection_frame(stepped.position_m, bottom_segment);
            let reflected = match reflect_2d(
                stepped,
                BoundarySide::Bottom,
                boundaries.bottom.segment(bottom_segment),
                tangent,
                normal,
                &case.environment.bottom_boundary.condition,
                case.bottom_reflection.as_ref(),
                case.internal_reflection.as_ref(),
                &case.environment,
                sound_speed,
                &mut sound_segments,
                case.environment.run.beam_shift,
            ) {
                Ok(reflected) => reflected,
                Err(message) => return Err((message, states)),
            };
            states.push(reflected);
            ending_top_distance = boundaries
                .top
                .signed_inside_distance(reflected.position_m, top_segment);
            ending_bottom_distance = boundaries
                .bottom
                .signed_inside_distance(reflected.position_m, bottom_segment);
        }

        let current = *states.last().expect("step state is present");
        if current.position_m[0].abs() > step_limits.max_range_m
            || current.position_m[1].abs() > step_limits.max_depth_m
        {
            termination = RayTermination::ExitedTraceBox;
            break;
        }
        if current.amplitude < 0.005 {
            termination = RayTermination::LostEnergy;
            break;
        }
        if (beginning_top_distance < 0.0 && ending_top_distance < 0.0)
            || (beginning_bottom_distance < 0.0 && ending_bottom_distance < 0.0)
        {
            termination = RayTermination::EscapedBoundary;
            break;
        }
        beginning_top_distance = ending_top_distance;
        beginning_bottom_distance = ending_bottom_distance;
    }

    Ok(TracedRay {
        states,
        termination,
    })
}

fn source_amplitude(pattern: Option<&SourceBeamPattern>, angle_degrees: f64) -> f64 {
    let Some(pattern) = pattern else {
        return 1.0;
    };
    let points = &pattern.points;
    let insertion = points.partition_point(|point| point.angle_degrees < angle_degrees);
    let left = insertion.saturating_sub(1).min(points.len() - 2);
    let fraction = (angle_degrees - points[left].angle_degrees)
        / (points[left + 1].angle_degrees - points[left].angle_degrees);
    (1.0 - fraction) * points[left].amplitude + fraction * points[left + 1].amplitude
}

fn trajectory_from_states(
    launch_angle_degrees: f64,
    states: &[RayState],
    termination: RayTermination,
) -> RayTrajectory {
    let final_state = *states.last().expect("ray has an initial state");
    RayTrajectory {
        launch_angle_degrees,
        points: states
            .iter()
            .map(|state| RayPoint {
                range_m: state.position_m[0],
                depth_m: state.position_m[1],
                travel_time_s: state.travel_time_s.re,
                attenuation_time_s: state.travel_time_s.im,
                amplitude: state.amplitude,
                phase_radians: state.phase_radians,
            })
            .collect(),
        top_bounces: final_state.top_bounces,
        bottom_bounces: final_state.bottom_bounces,
        termination,
    }
}

fn resource_report(case: &Case, message: &str) -> DiagnosticReport {
    report(Diagnostic::error(
        "BH0303",
        message,
        "simulation_limits",
        SourceLocation::file(&case.environment.source_path),
    ))
}

fn report(diagnostic: Diagnostic) -> DiagnosticReport {
    DiagnosticReport::from_diagnostic(diagnostic)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroUsize;
    use std::path::{Path, PathBuf};

    fn fixtures() -> Vec<(PathBuf, Case)> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let mut paths: Vec<PathBuf> = [root.clone(), root.join("golden")]
            .iter()
            .flat_map(|directory| std::fs::read_dir(directory).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "env"))
            .collect();
        paths.sort();
        paths
            .into_iter()
            .map(|path| {
                let case = crate::legacy::load_case(&path).unwrap().value;
                (path, case)
            })
            .collect()
    }

    /// Small ray records make workers give up rays for the calling thread to
    /// apply; outcomes, failures included, must not change.
    #[test]
    fn record_sizes_never_change_outcomes() {
        let default = SimulationLimits::default();
        let points = SimulationLimits {
            max_total_ray_points: 4_000,
            ..default
        };
        let arrivals = SimulationLimits {
            max_total_arrivals: 30,
            ..default
        };
        let eigenrays = SimulationLimits {
            max_eigenrays: 3,
            ..default
        };
        for (path, case) in fixtures() {
            let mut variants = vec![default, points];
            match case.environment.run.kind {
                RunKind::Arrivals => variants.push(arrivals),
                RunKind::Eigenrays => variants.push(eigenrays),
                _ => {}
            }
            for limits in variants {
                let expected = format!("{:?}", run_inner(&case, limits, RAY_RECORD_BYTES));
                for ray_record_bytes in [1, 4096] {
                    for threads in [1, 4] {
                        let actual = crate::parallelism::with_threads(
                            NonZeroUsize::new(threads).unwrap(),
                            || format!("{:?}", run_inner(&case, limits, ray_record_bytes)),
                        );
                        assert!(
                            actual == expected,
                            "{} differs with {threads} threads, {ray_record_bytes}-byte ray records and {limits:?}",
                            path.display(),
                        );
                    }
                }
            }
        }
    }

    /// Regression for Blocker #1: a valid cubic-spline case whose interpolated
    /// sound speed goes negative can invert the depth window bounds; slicing
    /// must treat an inverted window as empty instead of panicking.
    #[test]
    fn negative_spline_sound_speed_inverted_depth_window_returns_empty_arrivals() {
        const CASE_JSON: &[u8] =
            include_bytes!("../../../../examples/cases/bellhop/field-g/field-g.json");

        let loaded = crate::json::load_case_document(CASE_JSON).unwrap();
        let mut definition = loaded.value.into_definition();
        definition.environment.frequency_hz = 1.0e-100;
        definition.environment.top_options.interpolation = SspInterpolation::CubicSpline;
        definition.environment.top_options.development_options = true;
        definition.environment.run.kind = RunKind::Arrivals;
        definition.environment.run.arrival_encoding =
            Some(crate::model::LegacyArrivalEncoding::Ascii);
        definition.environment.run.beam_family = Some(BeamFamily::GeometricGaussianCartesian);
        let template = definition.environment.sound_speed.points[0].clone();
        definition.environment.sound_speed.top_depth_m = 0.0;
        definition.environment.sound_speed.bottom_depth_m = 3.0;
        definition.environment.sound_speed.points = [
            (0.0, 1.0e-100),
            (1.0, 1.0e-100),
            (2.0, 1.0e-100),
            (3.0, 1.0e-98),
        ]
        .into_iter()
        .map(|(depth_m, speed)| {
            let mut point = template.clone();
            point.depth_m = depth_m;
            point.compressional_speed_mps = speed;
            point
        })
        .collect();
        definition.environment.positions.source_depths_m = vec![1.5];
        definition.environment.positions.receiver_depths_m = vec![1.5];
        definition.environment.positions.receiver_ranges_m = vec![5.0e-231];
        definition.environment.trace.step_m = 1.0e-230;
        definition.environment.trace.max_depth_m = 10.0;
        definition.environment.trace.max_range_m = 1.0;
        definition.environment.trace.launch_angles_degrees = vec![0.0, 1.0e230];
        definition.environment.trace.selected_launch_angle = Some(1);

        let case = Case::from_definition(definition).unwrap().value;
        for threads in [1, 4] {
            let result =
                crate::parallelism::with_threads(NonZeroUsize::new(threads).unwrap(), || {
                    run(&case, SimulationLimits::default())
                })
                .unwrap();
            assert_eq!(result.arrival_sources.len(), 1);
            assert!(
                result.arrival_sources[0]
                    .receivers
                    .iter()
                    .all(|receiver| receiver.arrivals.is_empty()),
                "expected empty arrivals with {threads} threads"
            );
        }
    }

    /// Regression for Bug #2: when step reduction underflows `step_m` and
    /// `full_step` to `+0.0`, `0.0 / 0.0` must still yield `NaN` (`BH0302`)
    /// rather than taking the `step_m == full_step` fast path as weight `1.0`.
    #[test]
    fn subnormal_step_underflow_returns_bh0302() {
        const CASE_JSON: &[u8] =
            include_bytes!("../../../../examples/cases/bellhop/field-g/field-g.json");

        let loaded = crate::json::load_case_document(CASE_JSON).unwrap();
        let mut definition = loaded.value.into_definition();
        definition.environment.run.kind = RunKind::Rays;
        definition.environment.run.beam_family = None;
        definition.environment.top_options.interpolation = SspInterpolation::CLinear;
        let template = definition.environment.sound_speed.points[0].clone();
        definition.environment.sound_speed.top_depth_m = 0.0;
        definition.environment.sound_speed.bottom_depth_m = 100.0;
        definition.environment.sound_speed.points = [(0.0, 1500.0), (100.0, 1500.0)]
            .into_iter()
            .map(|(depth_m, speed)| {
                let mut point = template.clone();
                point.depth_m = depth_m;
                point.compressional_speed_mps = speed;
                point
            })
            .collect();
        definition.environment.positions.source_depths_m = vec![50.0];
        definition.environment.positions.receiver_depths_m = vec![50.0];
        definition.environment.positions.receiver_ranges_m = vec![10.0];
        let tiny = f64::from_bits(2);
        definition.environment.trace.step_m = tiny;
        definition.environment.trace.max_range_m = tiny;
        definition.environment.trace.max_depth_m = 100.0;
        definition.environment.trace.launch_angles_degrees = vec![0.0];
        definition.environment.trace.selected_launch_angle = None;

        let case = Case::from_definition(definition).unwrap().value;
        let limits = SimulationLimits {
            max_steps_per_ray: 4,
            ..SimulationLimits::default()
        };
        let report = run(&case, limits).unwrap_err();
        assert!(
            report
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.code == "BH0302"),
            "expected BH0302 diagnostic, got {report:?}"
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn make_isovelocity_case(
        kind: RunKind,
        beam_family: BeamFamily,
        source_geometry: crate::model::SourceGeometry,
        frequency_hz: f64,
        top_depth_m: f64,
        bottom_depth_m: f64,
        source_depth_m: f64,
        receiver_depths_m: Vec<f64>,
        receiver_ranges_m: Vec<f64>,
        launch_angles_degrees: Vec<f64>,
        selected_launch_angle: Option<usize>,
        step_m: f64,
        max_depth_m: f64,
        max_range_m: f64,
        beam_pattern_amplitude: Option<f64>,
    ) -> Case {
        const CASE_JSON: &[u8] =
            include_bytes!("../../../../examples/cases/bellhop/field-g/field-g.json");

        let loaded = crate::json::load_case_document(CASE_JSON).unwrap();
        let mut definition = loaded.value.into_definition();
        definition.environment.frequency_hz = frequency_hz;
        definition.environment.top_options.interpolation = SspInterpolation::CLinear;
        definition.environment.top_options.development_options = selected_launch_angle.is_some();
        definition.environment.run.kind = kind;
        definition.environment.run.beam_family = Some(beam_family);
        definition.environment.run.source_geometry = source_geometry;
        let template = definition.environment.sound_speed.points[0].clone();
        definition.environment.sound_speed.top_depth_m = top_depth_m;
        definition.environment.sound_speed.bottom_depth_m = bottom_depth_m;
        definition.environment.sound_speed.points =
            [(top_depth_m, 1500.0), (bottom_depth_m, 1500.0)]
                .into_iter()
                .map(|(depth_m, speed)| {
                    let mut point = template.clone();
                    point.depth_m = depth_m;
                    point.compressional_speed_mps = speed;
                    point
                })
                .collect();
        definition.environment.positions.source_depths_m = vec![source_depth_m];
        definition.environment.positions.receiver_depths_m = receiver_depths_m;
        definition.environment.positions.receiver_ranges_m = receiver_ranges_m;
        definition.environment.trace.launch_angles_degrees = launch_angles_degrees;
        definition.environment.trace.selected_launch_angle = selected_launch_angle;
        definition.environment.trace.step_m = step_m;
        definition.environment.trace.max_depth_m = max_depth_m;
        definition.environment.trace.max_range_m = max_range_m;
        if let Some(amplitude) = beam_pattern_amplitude {
            definition.environment.run.has_source_beam_pattern = true;
            definition.source_beam_pattern = Some(crate::model::SourceBeamPattern {
                points: vec![
                    crate::model::SourceBeamPatternPoint {
                        angle_degrees: -90.0,
                        level_db: 20.0 * amplitude.log10(),
                        amplitude,
                    },
                    crate::model::SourceBeamPatternPoint {
                        angle_degrees: 90.0,
                        level_db: 20.0 * amplitude.log10(),
                        amplitude,
                    },
                ],
            });
        }
        Case::from_definition(definition).unwrap().value
    }

    /// Regression for P2 Blocker #1: a receiver lying exactly on the P1
    /// `normal_distance == 4 * sigma` boundary must remain rejected in both
    /// coherent and incoherent Gaussian runs rather than flipping to an `exp(-8)` hit.
    #[test]
    fn gaussian_4sigma_cutoff_preserves_p1_miss_at_boundary() {
        use crate::model::SourceGeometry;

        for kind in [RunKind::Coherent, RunKind::Incoherent] {
            // Single-depth case routes through the lean exact kernel.
            let single = make_isovelocity_case(
                kind,
                BeamFamily::GeometricGaussianCartesian,
                SourceGeometry::Point,
                10_000.0,
                0.0,
                100.0,
                1.0,
                vec![3.087_413_785_385_218],
                vec![29.9],
                vec![0.0, 1.0],
                Some(1),
                32.0,
                100.0,
                100.0,
                None,
            );
            let single_pressure = run(&single, SimulationLimits::default())
                .unwrap()
                .field_sources[0]
                .samples[0]
                .pressure;
            assert_eq!(
                single_pressure,
                num_complex::Complex32::new(0.0, 0.0),
                "expected exact zero pressure for single-depth {kind:?} at 4*sigma boundary"
            );

            // Multi-depth uniform coherent grid (`depth_count >= 12` inside the beam window)
            // enters the certified fast path and delegates the boundary cell to
            // `gaussian_field_exact_cold`.
            if kind == RunKind::Coherent {
                let target = 3.087_413_785_385_218;
                let step = (target - 1.0) / 11.0;
                let mut depths: Vec<f64> = (0..12).map(|i| 1.0 + f64::from(i) * step).collect();
                depths[11] = target;
                let multi = make_isovelocity_case(
                    kind,
                    BeamFamily::GeometricGaussianCartesian,
                    SourceGeometry::Point,
                    10_000.0,
                    0.0,
                    100.0,
                    1.0,
                    depths,
                    vec![29.9],
                    vec![0.0, 1.0],
                    Some(1),
                    32.0,
                    100.0,
                    100.0,
                    None,
                );
                influence::reset_fast_path_telemetry();
                let result = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                    run(&multi, SimulationLimits::default())
                })
                .unwrap();
                let telemetry = influence::read_fast_path_telemetry();
                assert!(
                    telemetry.cold_boundary_hits >= 1,
                    "expected gaussian_field_exact_cold to fire at 4*sigma boundary for {kind:?}, got {telemetry:?}"
                );
                let boundary_pressure = result.field_sources[0].samples[11].pressure;
                assert_eq!(
                    boundary_pressure,
                    num_complex::Complex32::new(0.0, 0.0),
                    "expected exact zero pressure for multi-depth {kind:?} at 4*sigma boundary"
                );
            }
        }
    }

    /// Regression for P2 Blocker #2: large-phase segments and ultra-high-frequency
    /// fine grids must bypass fast fraction/recurrence and match same-platform exact P1.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn hat_large_phase_and_high_frequency_match_p1() {
        use crate::model::SourceGeometry;

        // 2a: f = 1e18 Hz, where 1 ULP in `fraction` becomes radians of phase.
        let case_large = make_isovelocity_case(
            RunKind::Coherent,
            BeamFamily::GeometricHatCartesian,
            SourceGeometry::Point,
            1.0e18,
            0.0,
            100.0,
            50.0,
            vec![49.0, 50.0, 51.0],
            vec![3.0],
            vec![0.0, 30.0],
            Some(1),
            10.0,
            100.0,
            100.0,
            None,
        );
        let expected_large = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            influence::with_forced_exact_p1(|| run(&case_large, SimulationLimits::default()))
        })
        .unwrap();
        let result_large = run(&case_large, SimulationLimits::default()).unwrap();
        for (idx, (a, e)) in result_large.field_sources[0]
            .samples
            .iter()
            .zip(&expected_large.field_sources[0].samples)
            .enumerate()
        {
            assert_eq!(
                (a.pressure.re.to_bits(), a.pressure.im.to_bits()),
                (e.pressure.re.to_bits(), e.pressure.im.to_bits()),
                "large-phase cell {idx} must match exact P1: got {:?} ref {:?}",
                a.pressure,
                e.pressure
            );
        }
        assert!(
            result_large.field_sources[0].samples[1].pressure.norm() > 0.0,
            "large-phase center cell must be non-zero"
        );

        // 2b: f = 1e12 Hz on an exact uniform fine grid (dz = 2^-20 m).
        let step = 2.0_f64.powi(-20);
        let depths: Vec<f64> = (0..8).map(|j| 59.0 + f64::from(j) * step).collect();
        let case_hf = make_isovelocity_case(
            RunKind::Coherent,
            BeamFamily::GeometricHatCartesian,
            SourceGeometry::Point,
            1.0e12,
            0.0,
            100.0,
            50.0,
            depths.clone(),
            vec![16.0],
            vec![30.0, 60.0],
            Some(1),
            32.0,
            100.0,
            100.0,
            None,
        );
        let expected_hf = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            influence::with_forced_exact_p1(|| run(&case_hf, SimulationLimits::default()))
        })
        .unwrap();
        let result_hf = run(&case_hf, SimulationLimits::default()).unwrap();
        let samples_hf = &result_hf.field_sources[0].samples;
        for (idx, (a, e)) in samples_hf
            .iter()
            .zip(&expected_hf.field_sources[0].samples)
            .enumerate()
        {
            assert_eq!(
                (a.pressure.re.to_bits(), a.pressure.im.to_bits()),
                (e.pressure.re.to_bits(), e.pressure.im.to_bits()),
                "high-frequency cell {idx} must match exact P1: got {:?} ref {:?}",
                a.pressure,
                e.pressure
            );
        }
        assert!(
            samples_hf[5].pressure.norm() > 0.0,
            "high-frequency cell 5 must be non-zero"
        );
        // Every cell in the uniform multi-depth grid must match running that depth alone.
        for (idx, &depth) in depths.iter().enumerate() {
            let single = make_isovelocity_case(
                RunKind::Coherent,
                BeamFamily::GeometricHatCartesian,
                SourceGeometry::Point,
                1.0e12,
                0.0,
                100.0,
                50.0,
                vec![depth],
                vec![16.0],
                vec![30.0, 60.0],
                Some(1),
                32.0,
                100.0,
                100.0,
                None,
            );
            let single_p = run(&single, SimulationLimits::default())
                .unwrap()
                .field_sources[0]
                .samples[0]
                .pressure;
            assert_eq!(
                (
                    samples_hf[idx].pressure.re.to_bits(),
                    samples_hf[idx].pressure.im.to_bits()
                ),
                (single_p.re.to_bits(), single_p.im.to_bits()),
                "depth index {idx} must match single-depth exact result"
            );
        }
    }

    /// Regression for P2 Bug #3: large-offset grids `[D, D, D+1]` and `[D, D+2, D+3]`
    /// with `D = 2^52` must not be misclassified as uniform; identical coordinates must
    /// yield identical pressures and uneven grids must match single-depth runs.
    #[test]
    fn large_offset_duplicate_and_uneven_depths_disable_recurrence() {
        use crate::model::SourceGeometry;

        #[allow(clippy::cast_precision_loss)]
        let big = (1_u64 << 52) as f64;
        for depths in [vec![big, big, big + 1.0], vec![big, big + 2.0, big + 3.0]] {
            let case = make_isovelocity_case(
                RunKind::Coherent,
                BeamFamily::GeometricHatCartesian,
                SourceGeometry::Point,
                1000.0,
                big - 50.0,
                big + 50.0,
                big - 10.0,
                depths.clone(),
                vec![16.0],
                vec![30.0, 60.0],
                Some(1),
                32.0,
                big + 50.0,
                100.0,
                None,
            );
            let result = run(&case, SimulationLimits::default()).unwrap();
            let samples = &result.field_sources[0].samples;
            assert!(
                samples
                    .iter()
                    .any(|s| s.pressure.re != 0.0 || s.pressure.im != 0.0),
                "expected non-zero field on {depths:?}"
            );
            if depths[0].to_bits() == depths[1].to_bits() {
                assert_eq!(
                    (
                        samples[0].pressure.re.to_bits(),
                        samples[0].pressure.im.to_bits()
                    ),
                    (
                        samples[1].pressure.re.to_bits(),
                        samples[1].pressure.im.to_bits()
                    ),
                    "identical depth coordinates must produce bit-identical pressure"
                );
            }
            for (idx, &depth) in depths.iter().enumerate() {
                let single = make_isovelocity_case(
                    RunKind::Coherent,
                    BeamFamily::GeometricHatCartesian,
                    SourceGeometry::Point,
                    1000.0,
                    big - 50.0,
                    big + 50.0,
                    big - 10.0,
                    vec![depth],
                    vec![16.0],
                    vec![30.0, 60.0],
                    Some(1),
                    32.0,
                    big + 50.0,
                    100.0,
                    None,
                );
                let single_p = run(&single, SimulationLimits::default())
                    .unwrap()
                    .field_sources[0]
                    .samples[0]
                    .pressure;
                assert_eq!(
                    (
                        samples[idx].pressure.re.to_bits(),
                        samples[idx].pressure.im.to_bits()
                    ),
                    (single_p.re.to_bits(), single_p.im.to_bits()),
                    "cell {idx} in {depths:?} must match single-depth pressure"
                );
            }
        }
    }

    /// Regression for P2 Bug #4: catastrophic cancellation in `previous.q + fraction * delta_q`
    /// where exact P1 yields `q == 0` (`BH0302`) must trigger exact re-evaluation rather than
    /// returning a finite pressure from fast `fraction`.
    #[test]
    fn gaussian_q_cancellation_preserves_p1_bh0302() {
        use crate::model::SourceGeometry;

        for kind in [RunKind::Coherent, RunKind::Incoherent] {
            let case = make_isovelocity_case(
                kind,
                BeamFamily::GeometricGaussianCartesian,
                SourceGeometry::Point,
                500.0,
                0.0,
                500.0,
                8.0,
                vec![1.900_227_567_189_806_3],
                vec![16.758_987_022_957_772],
                vec![70.0, 75.0],
                Some(1),
                49.0,
                505.0,
                40.221_568_855_098_65,
                None,
            );
            let report = run(&case, SimulationLimits::default()).unwrap_err();
            assert!(
                report
                    .diagnostics()
                    .iter()
                    .any(|diagnostic| diagnostic.code == "BH0302"),
                "expected BH0302 for {kind:?} q-cancellation case, got {report:?}"
            );
        }
    }

    /// Regression for P2 Edge-case #5: extreme subnormal/near-overflow `abs_q`
    /// where P1's eliminated intermediates (`q0 / q`, `speed / abs_q`) overflow must
    /// take the exact path and match P1's result (`0` or `BH0302`).
    #[test]
    fn extreme_dynamic_range_intermediates_match_p1() {
        use crate::model::SourceGeometry;

        // 5a: Gaussian incoherent line source at r = 1e-307 -> P1 `q0 / q` overflows -> 0.
        let case_gauss = make_isovelocity_case(
            RunKind::Incoherent,
            BeamFamily::GeometricGaussianCartesian,
            SourceGeometry::Line,
            1000.0,
            0.0,
            100.0,
            50.0,
            vec![50.0],
            vec![1.0e-307],
            vec![0.0, 1.0],
            Some(1),
            10.0,
            100.0,
            100.0,
            None,
        );
        let result_gauss = run(&case_gauss, SimulationLimits::default()).unwrap();
        assert_eq!(
            result_gauss.field_sources[0].samples[0].pressure,
            num_complex::Complex32::new(0.0, 0.0),
            "expected exact zero pressure when q0/q overflows"
        );

        // 5b: Hat coherent line source at r = 1e-310 with source amplitude 1e-150 ->
        // P1 `speed / abs_q` overflows before sqrt -> BH0302.
        let case_hat = make_isovelocity_case(
            RunKind::Coherent,
            BeamFamily::GeometricHatCartesian,
            SourceGeometry::Line,
            1000.0,
            0.0,
            100.0,
            50.0,
            vec![50.0],
            vec![1.0e-310],
            vec![0.0, 1.0],
            Some(1),
            10.0,
            100.0,
            100.0,
            Some(1.0e-150),
        );
        let report = run(&case_hat, SimulationLimits::default()).unwrap_err();
        assert!(
            report
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.code == "BH0302"),
            "expected BH0302 when speed/abs_q overflows before sqrt, got {report:?}"
        );
    }

    /// Runs a case under both P2 (1T and 2T) and same-platform forced exact P1 (1T),
    /// asserting identical `Ok` complex sample bit patterns or identical `Err` diagnostic
    /// `(severity, code, field)` lists. Using same-platform exact P1 avoids platform-specific
    /// libm 1-ULP differences on boundary-tuned cases while preserving strict bit-identity.
    fn assert_case_matches_exact_p1(
        label: &str,
        json: &[u8],
    ) -> Result<SimulationResult, crate::DiagnosticReport> {
        let case = crate::json::load_case_document(json).unwrap().value;
        let expected = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            influence::with_forced_exact_p1(|| run(&case, SimulationLimits::default()))
        });
        let actual_1t = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            run(&case, SimulationLimits::default())
        });
        let actual_2t = crate::parallelism::with_threads(NonZeroUsize::new(2).unwrap(), || {
            run(&case, SimulationLimits::default())
        });

        let compare =
            |tag: &str,
             actual: &Result<SimulationResult, crate::DiagnosticReport>,
             expected: &Result<SimulationResult, crate::DiagnosticReport>| {
                match (actual, expected) {
                    (Ok(a), Ok(e)) => {
                        assert_eq!(
                            a.field_sources.len(),
                            e.field_sources.len(),
                            "{label} ({tag}): field source count mismatch"
                        );
                        for (si, (sa, se)) in
                            a.field_sources.iter().zip(&e.field_sources).enumerate()
                        {
                            assert_eq!(
                                sa.samples.len(),
                                se.samples.len(),
                                "{label} ({tag}): sample count mismatch at source {si}"
                            );
                            for (ci, (pa, pe)) in sa.samples.iter().zip(&se.samples).enumerate() {
                                assert_eq!(
                                    (pa.pressure.re.to_bits(), pa.pressure.im.to_bits()),
                                    (pe.pressure.re.to_bits(), pe.pressure.im.to_bits()),
                                    "{label} ({tag}): pressure bits mismatch at source {si} cell {ci}: got={:?} exact_p1={:?}",
                                    pa.pressure,
                                    pe.pressure
                                );
                            }
                        }
                    }
                    (Err(a), Err(e)) => {
                        fn norm(
                            rep: &crate::DiagnosticReport,
                        ) -> Vec<(crate::Severity, &'static str, Option<&str>)>
                        {
                            rep.diagnostics()
                                .iter()
                                .map(|d| (d.severity, d.code, d.field.as_deref()))
                                .collect()
                        }
                        assert_eq!(
                            norm(a),
                            norm(e),
                            "{label} ({tag}): diagnostic mismatch: got={a:?} exact_p1={e:?}"
                        );
                    }
                    (a, e) => panic!(
                        "{label} ({tag}): outcome mismatch between P2 and exact P1: got={a:?} exact_p1={e:?}"
                    ),
                }
            };

        compare("1T", &actual_1t, &expected);
        compare("2T", &actual_2t, &expected);
        actual_1t
    }

    /// Regression for P2 Review #2 Finding 1: negative `fraction` in a lossy medium
    /// extrapolates `delay.im > 0`, which can amplify toward `f32`/`f64` overflow
    /// boundaries (`BH0302` or `0 * Inf = NaN`). Lossy segments must take exact P1
    /// and match same-platform P1 bit-for-bit (or exact diagnostics).
    #[test]
    fn lossy_amplifying_projection_matches_p1_overflow_and_zero_amplitude() {
        let loss_12 = br#"{
            "pelagic": 2, "model": "bellhop", "title": "loss-12",
            "frequency": 10000, "interpolation": "c_linear",
            "media": [{"to": 500, "ssp": [[0, 1500, 0, 1, 0.5, 0], [500, 1500, 0, 1, 0.5, 0]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [4]},
            "receivers": {"depth": [0.7317658286387173], "range": [1]},
            "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [-20, 70], "step": 12, "box": {"depth": 505, "range": 180}, "selected_angle": 2},
            "attenuation": {"unit": "loss_parameter"}
        }"#;
        let _ = assert_case_matches_exact_p1("loss-12", loss_12);

        let loss_29 = br#"{
            "pelagic": 2, "model": "bellhop", "title": "loss-29",
            "frequency": 10000, "interpolation": "c_linear",
            "media": [{"to": 500, "ssp": [[0, 1500, 0, 1, 0.5, 0], [500, 1500, 0, 1, 0.5, 0]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [4]},
            "receivers": {"depth": [0.7317658286387173], "range": [1]},
            "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [-20, 70], "step": 29, "box": {"depth": 505, "range": 180}, "selected_angle": 2},
            "attenuation": {"unit": "loss_parameter"}
        }"#;
        assert!(assert_case_matches_exact_p1("loss-29", loss_29).is_ok());

        let loss_zero = br#"{
            "pelagic": 2, "model": "bellhop", "title": "loss-zero",
            "frequency": 10000, "interpolation": "c_linear",
            "media": [{"to": 500, "ssp": [[0, 1500, 0, 1, 0.5, 0], [500, 1500, 0, 1, 0.5, 0]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [25], "pattern": [[-90, -10000], [90, -10000]]},
            "receivers": {"depth": [2.0956616217976514], "range": [1]},
            "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [-20, 70], "step": 37, "box": {"depth": 505, "range": 180}, "selected_angle": 2},
            "attenuation": {"unit": "loss_parameter"}
        }"#;
        let p_zero = assert_case_matches_exact_p1("loss-zero", loss_zero)
            .unwrap()
            .field_sources[0]
            .samples[0]
            .pressure;
        assert_eq!(
            (p_zero.re.to_bits(), p_zero.im.to_bits()),
            ((-0.0_f32).to_bits(), (-0.0_f32).to_bits()),
            "loss-zero must preserve P1 zero pressure, got {p_zero:?}"
        );
    }

    /// Regression for P2 Review #2 Finding 2: Hat hits very close to `normal_distance == radius`
    /// amplify 1-ULP radius differences in `(radius - normal_distance) / radius`; such cells
    /// must re-evaluate via `hat_field_exact_cold` and match P1 bit-for-bit.
    #[test]
    fn hat_near_cutoff_edge_preserves_p1_weight_accuracy_and_overflow() {
        let hat_near = br#"{
            "pelagic": 2, "model": "bellhop", "title": "hat-near",
            "frequency": 10000, "interpolation": "c_linear",
            "media": [{"to": 100, "ssp": [[0, 1500], [100, 1500]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [1], "pattern": [[-90, 160], [90, 160]]},
            "receivers": {"depth": [1.5218534463462476], "range": [29.9]},
            "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [0, 1], "step": 32, "box": {"depth": 100, "range": 100}, "selected_angle": 1}
        }"#;
        assert!(assert_case_matches_exact_p1("hat-near", hat_near).is_ok());

        // Uniform 12-depth coherent variant (`depth_count >= 12` inside the beam window)
        // enters the certified fast path and delegates the near-edge cell via cold fallback.
        let edge = 1.521_853_446_346_247_6_f64;
        let step = (edge - 1.0) / 11.0;
        let mut depths: Vec<f64> = (0..12).map(|i| 1.0 + f64::from(i) * step).collect();
        depths[11] = edge;
        let depth_list = depths
            .iter()
            .map(|d| format!("{d:.17}"))
            .collect::<Vec<_>>()
            .join(", ");
        let hat_near_multi_json = format!(
            r#"{{
            "pelagic": 2, "model": "bellhop", "title": "hat-near-coherent-12",
            "frequency": 10000, "interpolation": "c_linear",
            "media": [{{"to": 100, "ssp": [[0, 1500], [100, 1500]], "mesh": 2}}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {{"depth": [1], "pattern": [[-90, 160], [90, 160]]}},
            "receivers": {{"depth": [{depth_list}], "range": [29.9]}},
            "bellhop": {{"run": "coherent", "beam": "geometric_hat_cartesian", "angles": [0, 1], "step": 32, "box": {{"depth": 100, "range": 100}}, "selected_angle": 1}}
        }}"#
        );
        let case_near_multi = crate::json::load_case_document(hat_near_multi_json.as_bytes())
            .unwrap()
            .value;
        influence::reset_fast_path_telemetry();
        let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            run(&case_near_multi, SimulationLimits::default())
        })
        .unwrap();
        let near_telemetry = influence::read_fast_path_telemetry();
        assert!(
            near_telemetry.certified_field_hits >= 10 && near_telemetry.cold_rounding_hits >= 1,
            "hat-near-coherent-12 must certify interior hits and trigger cold fallback at edge, got {near_telemetry:?}"
        );
        assert!(
            assert_case_matches_exact_p1("hat-near-coherent-12", hat_near_multi_json.as_bytes())
                .is_ok()
        );

        let hat_overflow = br#"{
            "pelagic": 2, "model": "bellhop", "title": "hat-overflow",
            "frequency": 10000, "interpolation": "c_linear",
            "media": [{"to": 100, "ssp": [[0, 1500], [100, 1500]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [1], "pattern": [[-90, 529.7002242915714], [90, 529.7002242915714]]},
            "receivers": {"depth": [1.5218534463462476], "range": [29.9]},
            "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [0, 1], "step": 32, "box": {"depth": 100, "range": 100}, "selected_angle": 1}
        }"#;
        assert!(assert_case_matches_exact_p1("hat-overflow", hat_overflow).is_ok());

        let hat_unit_scaled = br#"{
            "pelagic": 2, "model": "bellhop", "title": "hat-unit-scaled",
            "frequency": 10000, "interpolation": "c_linear",
            "media": [{"to": 0.00152587890625, "ssp": [[0, 1500], [0.00152587890625, 1500]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [1.52587890625e-05]},
            "receivers": {"depth": [2.3221640721836054e-05], "range": [0.00045623779296875]},
            "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [0, 1], "step": 0.00048828125, "box": {"depth": 0.00152587890625, "range": 0.00152587890625}, "selected_angle": 1}
        }"#;
        assert!(assert_case_matches_exact_p1("hat-unit-scaled", hat_unit_scaled).is_ok());
    }

    /// Regression for P2 Review #2 Finding 3: near-focus windows where `|q|` stays
    /// non-zero and same-sign but loses precision through cancellation must fall back
    /// to exact P1 so amplitudes do not drift.
    #[test]
    fn near_focus_small_q_preserves_p1_amplitude_accuracy() {
        let focus_hat = br#"{
            "pelagic": 2, "model": "bellhop", "title": "focus-hat",
            "frequency": 500.0, "interpolation": "pchip",
            "media": [{"to": 128, "ssp": [[0, 1540], [64, 1500], [128, 1540]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [64]},
            "receivers": {"depth": [64], "range": [870.3518068298474]},
            "bellhop": {"run": "coherent", "beam": "geometric_hat_cartesian", "angles": [0, 1], "step": 12.0, "box": {"depth": 128, "range": 1100}, "selected_angle": 1}
        }"#;
        assert!(assert_case_matches_exact_p1("focus-hat", focus_hat).is_ok());

        let q_small = br#"{
            "pelagic": 2, "model": "bellhop", "title": "q-small",
            "frequency": 500, "interpolation": "c_linear",
            "media": [{"to": 500, "ssp": [[0, 1500], [500, 1500]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [8], "pattern": [[-90, 200], [90, 200]]},
            "receivers": {"depth": [1.9002275672137063], "range": [16.758987022957772]},
            "bellhop": {"run": "coherent", "beam": "geometric_gaussian_cartesian", "angles": [70, 75], "step": 49, "box": {"depth": 505, "range": 40.22156885509865}, "selected_angle": 1}
        }"#;
        assert!(assert_case_matches_exact_p1("q-small", q_small).is_ok());

        let q_small_unit = br#"{
            "pelagic": 2, "model": "bellhop", "title": "q-small-unit",
            "frequency": 500, "interpolation": "c_linear",
            "media": [{"to": 500, "ssp": [[0, 1500], [500, 1500]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [8]},
            "receivers": {"depth": [1.9002275672137063], "range": [16.758987022957772]},
            "bellhop": {"run": "coherent", "beam": "geometric_gaussian_cartesian", "angles": [70, 75], "step": 49, "box": {"depth": 505, "range": 40.22156885509865}, "selected_angle": 1}
        }"#;
        assert!(assert_case_matches_exact_p1("q-small-unit", q_small_unit).is_ok());
    }

    /// Regression for P2 Review #3 Finding 1: multi-ray accumulation and extreme
    /// post-scaling near `f32::MAX` must not flip between finite pressure and `BH0302`
    /// in either direction (`certified_f32` enforces bit-identical per-ray `Complex32`).
    #[test]
    fn multi_ray_f32_overflow_boundary_preserves_p1_outcome() {
        let mixed_p2err = br#"{
            "pelagic": 2, "model": "bellhop", "title": "mixed-intensity-p2err",
            "frequency": 3456, "interpolation": "c_linear",
            "media": [{"to": 100.0, "ssp": [[0.0, 1500], [100.0, 1500]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [50.0], "pattern": [[0.0, 322.56576808818505], [11.0, 247.43132586279856], [22.0, 398.31550513978806]]},
            "receivers": {"depth": [50.0], "range": [1.0]},
            "bellhop": {"run": "incoherent", "beam": "geometric_gaussian_cartesian", "angles": [0.0, 11.0, 22.0], "step": 3.1, "box": {"depth": 100.0, "range": 4.65}}
        }"#;
        let _ = assert_case_matches_exact_p1("mixed-intensity-p2err", mixed_p2err);

        let mixed_p1err = br#"{
            "pelagic": 2, "model": "bellhop", "title": "mixed-intensity-p1err",
            "frequency": 1000, "interpolation": "c_linear",
            "media": [{"to": 100.0, "ssp": [[0.0, 1500], [100.0, 1500]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [50.0], "pattern": [[0.0, 316.66803101426177], [13.0, 242.3330434999009], [26.0, 395.1297194475221]]},
            "receivers": {"depth": [49.97], "range": [1.0]},
            "bellhop": {"run": "incoherent", "beam": "geometric_gaussian_cartesian", "angles": [0.0, 13.0, 26.0], "step": 3.1, "box": {"depth": 100.0, "range": 4.65}}
        }"#;
        let _ = assert_case_matches_exact_p1("mixed-intensity-p1err", mixed_p1err);

        let mixed_overflow = br#"{
            "pelagic": 2, "model": "bellhop", "title": "mixed-overflow",
            "frequency": 4.330611363029689e+35, "interpolation": "c_linear",
            "media": [{"to": 3.155443620884047e-28, "ssp": [[0.0, 1500], [3.155443620884047e-28, 1500]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [5.99534287967969e-29], "pattern": [[0.0, 38.08479773225989], [10.0, -102.58977168888485], [20.0, 208.1186665626323]]},
            "receivers": {"depth": [5.99534287967969e-29], "range": [3.1554436208840472e-30]},
            "bellhop": {"run": "coherent", "beam": "geometric_gaussian_cartesian", "angles": [0.0, 10.0, 20.0], "step": 9.781875224740547e-30, "box": {"depth": 3.155443620884047e-28, "range": 1.467281283711082e-29}}
        }"#;
        let _ = assert_case_matches_exact_p1("mixed-overflow", mixed_overflow);

        let only_scale = br#"{
            "pelagic": 2, "model": "bellhop", "title": "only-scale",
            "frequency": 1000, "interpolation": "c_linear",
            "media": [{"to": 100.0, "ssp": [[0.0, 1500], [100.0, 1500]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [50.0], "pattern": [[-90.0, 218.18941832326038], [90.0, 218.18941832326038]]},
            "receivers": {"depth": [50.91], "range": [1.0195788231247695e-56]},
            "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [32.0, 77.0], "step": 3.1, "box": {"depth": 100.0, "range": 4.65}, "selected_angle": 2}
        }"#;
        let _ = assert_case_matches_exact_p1("only-scale", only_scale);

        let only_max = br#"{
            "pelagic": 2, "model": "bellhop", "title": "only-max",
            "frequency": 1000, "interpolation": "c_linear",
            "media": [{"to": 100.0, "ssp": [[0.0, 1500], [100.0, 1500]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [50.0], "pattern": [[-90.0, 784.6599265416801], [90.0, 784.6599265416801]]},
            "receivers": {"depth": [51.1], "range": [1.0]},
            "bellhop": {"run": "coherent", "beam": "geometric_gaussian_cartesian", "angles": [0.0, 60.0], "step": 3.1, "box": {"depth": 100.0, "range": 4.65}, "selected_angle": 1}
        }"#;
        let _ = assert_case_matches_exact_p1("only-max", only_max);
    }

    /// Regression for P2 Review #3 Finding 2: coherent destructive-interference nulls
    /// must match same-platform exact P1 bit-for-bit without 1-ULP amplification.
    #[test]
    fn coherent_null_cases_match_exact_p1_bits() {
        let null_near = br#"{
            "pelagic": 2, "model": "bellhop", "title": "null-near-f32",
            "frequency": 68009.39070371243, "interpolation": "c_linear",
            "media": [{"to": 1.0, "ssp": [[0.0, 1500], [1.0, 1500]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [0.5], "pattern": [[-20.0, -5.724268980203512e-07], [20.0, -5.956090996574849]]},
            "receivers": {"depth": [0.5161216949411856], "range": [0.16]},
            "bellhop": {"run": "coherent", "beam": "geometric_hat_cartesian", "angles": [-20.0, 20.0], "step": 0.33, "box": {"depth": 1.0, "range": 0.495}}
        }"#;
        assert!(assert_case_matches_exact_p1("null-near-f32", null_near).is_ok());

        let null_exact = br#"{
            "pelagic": 2, "model": "bellhop", "title": "null-f32",
            "frequency": 68009.39070371243, "interpolation": "c_linear",
            "media": [{"to": 1.0, "ssp": [[0.0, 1500], [1.0, 1500]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [0.5], "pattern": [[-20.0, -5.724268980203512e-07], [20.0, -5.956190996574849]]},
            "receivers": {"depth": [0.5161216949411856], "range": [0.16]},
            "bellhop": {"run": "coherent", "beam": "geometric_hat_cartesian", "angles": [-20.0, 20.0], "step": 0.33, "box": {"depth": 1.0, "range": 0.495}}
        }"#;
        assert!(assert_case_matches_exact_p1("null-f32", null_exact).is_ok());
    }

    /// Regression for P2 Review #3 Finding 3: lossy `f32` subnormal midpoints (`2^-150`)
    /// must match same-platform exact P1 bit-for-bit.
    #[test]
    fn lossy_subnormal_midpoint_cases_match_exact_p1_bits() {
        let under_normal = br#"{
            "pelagic": 2, "model": "bellhop", "title": "under-normal",
            "frequency": 30521.825250201957, "interpolation": "c_linear",
            "media": [{"to": 100.0, "ssp": [[0, 1500, 0, 1, 0.5, 0], [100.0, 1500, 0, 1, 0.5, 0]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [50.0]},
            "receivers": {"depth": [50.0], "range": [1.025]},
            "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [10.0, 30.0], "step": 3.1, "box": {"depth": 100.0, "range": 4.65}, "selected_angle": 1},
            "attenuation": {"unit": "loss_parameter"}
        }"#;
        assert!(assert_case_matches_exact_p1("under-normal", under_normal).is_ok());

        let under_sym = br#"{
            "pelagic": 2, "model": "bellhop", "title": "under-symmetric",
            "frequency": 4.517535585353571e+34, "interpolation": "c_linear",
            "media": [{"to": 1.0000000000000001e-28, "ssp": [[0, 1500, 0, 1, 0.5, 0], [1.0000000000000001e-28, 1500, 0, 1, 0.5, 0]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [5.0000000000000004e-29], "pattern": [[-90.0, -85.0], [90.0, -85.0]]},
            "receivers": {"depth": [5.0000000000000004e-29], "range": [1.019e-30]},
            "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [-8.0, 8.0], "step": 3.1000000000000003e-30, "box": {"depth": 1.0000000000000001e-28, "range": 4.650000000000001e-30}},
            "attenuation": {"unit": "loss_parameter"}
        }"#;
        assert!(assert_case_matches_exact_p1("under-symmetric", under_sym).is_ok());
    }

    /// Regression for P2 Review #4 Blocker #1: when `projection * fl(1 / segment_length)`
    /// stays finite (`f64::MAX`) while P1's `projection / segment_length` overflows to
    /// `+Inf` (producing `Inf * 0.0 = NaN` -> `BH0302`), the fast plan must reject
    /// near-overflow fractions and preserve P1's `BH0302` diagnostic on 1T and 2T.
    #[test]
    fn projection_division_overflow_preserves_p1_bh0302() {
        let public_two = br#"{
            "pelagic": 2, "model": "bellhop", "title": "division-boundary",
            "frequency": 100, "interpolation": "c_linear",
            "media": [{"to": 1.79e+308, "ssp": [[0, 1], [2.5, 1], [3.5, 10.285451839466631], [1.79e+308, 10.285451839466631]], "mesh": 4}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [1]},
            "receivers": {"depth": [2.7458274935418714e+306], "range": [0.4176723118705888]},
            "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [75.0, 85], "step": 0.0142, "box": {"depth": 2.66, "range": 0.9}}
        }"#;
        let report = assert_case_matches_exact_p1("division-boundary", public_two).unwrap_err();
        assert!(
            report
                .diagnostics()
                .iter()
                .any(|d| d.code == "BH0302" && d.field.as_deref() == Some("pressure_field")),
            "division-boundary must preserve P1 BH0302 on pressure_field, got {report:?}"
        );

        // Multi-depth incoherent variant verifies exact-kernel multi-depth parity
        // alongside the single-depth repro above.
        let public_two_multi = br#"{
            "pelagic": 2, "model": "bellhop", "title": "division-boundary-multi",
            "frequency": 100, "interpolation": "c_linear",
            "media": [{"to": 1.79e+308, "ssp": [[0, 1], [2.5, 1], [3.5, 10.285451839466631], [1.79e+308, 10.285451839466631]], "mesh": 4}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [1]},
            "receivers": {"depth": [0.5, 1.0, 2.7458274935418714e+306], "range": [0.4176723118705888]},
            "bellhop": {"run": "incoherent", "beam": "geometric_hat_cartesian", "angles": [75.0, 85], "step": 0.0142, "box": {"depth": 2.66, "range": 0.9}}
        }"#;
        let report_multi =
            assert_case_matches_exact_p1("division-boundary-multi", public_two_multi).unwrap_err();
        assert!(
            report_multi
                .diagnostics()
                .iter()
                .any(|d| d.code == "BH0302" && d.field.as_deref() == Some("pressure_field")),
            "division-boundary-multi must preserve P1 BH0302 on pressure_field, got {report_multi:?}"
        );
    }

    /// Regression for P2 Review #7: a wavelength-aligned horizontal ray (15 kHz,
    /// `0°` launch angle, 1.0 m = 10 wavelengths range spacing) has `sin(phase) ≈ 0`
    /// across all depths in the window. Adaptive bailout must cap repeated cold
    /// rounding fallbacks while keeping the angled ray (`5°`) accelerated and
    /// preserving exact bit-identity with P1.
    #[test]
    fn wavelength_aligned_horizontal_ray_bails_out_and_matches_exact_p1() {
        for beam in ["geometric_gaussian_cartesian", "geometric_hat_cartesian"] {
            let zero_only_json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "phase0-one-{beam}",
                "frequency": 15000.0, "interpolation": "c_linear",
                "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [50.0]}},
                "receivers": {{"depth": {{"from": 40.0, "to": 60.0, "count": 12}}, "range": {{"from": 0.0, "to": 1.0, "count": 1001, "unit": "km"}}}},
                "bellhop": {{"run": "coherent", "beam": "{beam}", "angles": [0.0, 5.0], "selected_angle": 1, "step": 10.0, "box": {{"depth": 110.0, "range": 1100.0}}}}
            }}"#
            );
            let zero_case = crate::json::load_case_document(zero_only_json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&zero_case, SimulationLimits::default())
            })
            .unwrap();
            let tel_zero = influence::read_fast_path_telemetry();
            assert!(
                tel_zero.cold_rounding_hits > 0 && tel_zero.cold_rounding_hits <= 16,
                "{beam}: adaptive bailout must trigger and cap cold_rounding_hits on 0-deg ray, got {tel_zero:?}"
            );
            assert!(assert_case_matches_exact_p1(beam, zero_only_json.as_bytes()).is_ok());

            let two_ray_json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "phase0-two-{beam}",
                "frequency": 15000.0, "interpolation": "c_linear",
                "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [50.0]}},
                "receivers": {{"depth": {{"from": 40.0, "to": 60.0, "count": 12}}, "range": {{"from": 0.0, "to": 1.0, "count": 1001, "unit": "km"}}}},
                "bellhop": {{"run": "coherent", "beam": "{beam}", "angles": [0.0, 5.0], "step": 10.0, "box": {{"depth": 110.0, "range": 1100.0}}}}
            }}"#
            );
            let two_case = crate::json::load_case_document(two_ray_json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&two_case, SimulationLimits::default())
            })
            .unwrap();
            let tel_two = influence::read_fast_path_telemetry();
            assert!(
                tel_two.certified_field_hits >= 1_000,
                "{beam}: angled ray must still use certified fast path, got {tel_two:?}"
            );
            assert!(
                tel_two.cold_rounding_hits * 20 <= tel_two.certified_field_hits,
                "{beam}: 0-deg ray bailout must keep cold_rounding_hits small relative to certified hits, got {tel_two:?}"
            );
            assert!(assert_case_matches_exact_p1(beam, two_ray_json.as_bytes()).is_ok());
        }
    }

    /// Regression for P2 Review #8: a single uncertified bailout (`bail_score == 2`)
    /// before a boundary reflection must reset to `0` at the reflection so a single
    /// post-reflection cold window does not accumulate to `4` and disable fast
    /// certification for the entire post-reflection ray leg.
    #[test]
    fn boundary_reflection_resets_partial_bail_score_and_matches_exact_p1() {
        let launch_deg = 4.0_f64.atan2(3.0).to_degrees();
        let mut ranges = vec![35.0_f64, 40.0];
        ranges.extend((0..128).map(|i| 40.36 + 0.004 * f64::from(i)));
        let ranges_json = ranges
            .iter()
            .map(|r| format!("{r:.6}"))
            .collect::<Vec<_>>()
            .join(", ");
        for beam in ["geometric_gaussian_cartesian", "geometric_hat_cartesian"] {
            let json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "bounce-reset-{beam}",
                "frequency": 1500.0, "interpolation": "c_linear",
                "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [50.0]}},
                "receivers": {{"depth": {{"from": 78.75, "to": 97.5, "count": 16}}, "range": [{ranges_json}]}},
                "bellhop": {{"run": "coherent", "beam": "{beam}", "angles": [{launch_deg:.17}, 80.0], "selected_angle": 1, "step": 10.0, "box": {{"depth": 110.0, "range": 100.0}}}}
            }}"#
            );
            let case = crate::json::load_case_document(json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&case, SimulationLimits::default())
            })
            .unwrap();
            let tel = influence::read_fast_path_telemetry();
            assert!(
                tel.certified_field_hits >= 1_000,
                "{beam}: post-reflection leg must stay on certified fast path after partial pre-reflection bail, got {tel:?}"
            );
            assert!(assert_case_matches_exact_p1(beam, json.as_bytes()).is_ok());
        }
    }

    /// Regression for P2 Reviews #9–#10:
    /// - A narrow 61-angle steep Hat fan (`steep-h61`) on 12 depths must route
    ///   to the lean exact kernel (`0` fast hits) even when the tracing box
    ///   extends far beyond the receiver range span (`box.range = 8000 m` vs
    ///   receivers `0..1000 m`).
    /// - A wider 7-angle steep Hat fan (`steep-h`) on 12 depths and a thin
    ///   32-depth steep Hat fan (`steep-h-thin32`) must stay on the certified
    ///   fast path (`certified_field_hits > 0`), and all cases remain
    ///   bit-identical to exact P1.
    #[test]
    fn narrow_steep_hat_fan_skips_fast_path_while_wide_steep_hat_accelerates() {
        for (label, box_range) in [("steep-h61-box1100", 1100.0), ("steep-h61-box8000", 8000.0)] {
            let narrow_json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "{label}",
                "frequency": 1000.0, "interpolation": "c_linear",
                "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [50.0]}},
                "receivers": {{"depth": {{"from": 0.5, "to": 99.5, "count": 12}}, "range": {{"from": 0.0, "to": 1.0, "count": 1001, "unit": "km"}}}},
                "bellhop": {{"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {{"from": 70.0, "to": 71.0, "count": 61}}, "step": 10.0, "box": {{"depth": 110.0, "range": {box_range}}}}}
            }}"#
            );
            let narrow_case = crate::json::load_case_document(narrow_json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&narrow_case, SimulationLimits::default())
            })
            .unwrap();
            let tel_narrow = influence::read_fast_path_telemetry();
            assert_eq!(
                tel_narrow.certified_field_hits
                    + tel_narrow.cold_rounding_hits
                    + tel_narrow.cold_boundary_hits,
                0,
                "{label}: narrow 61-angle steep Hat fan must be routed to exact P1 at ray entry, got {tel_narrow:?}"
            );
            assert!(assert_case_matches_exact_p1(label, narrow_json.as_bytes()).is_ok());
        }

        let wide_json = br#"{
            "pelagic": 2, "model": "bellhop", "title": "steep-h7-wide",
            "frequency": 1000.0, "interpolation": "c_linear",
            "media": [{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [50.0]},
            "receivers": {"depth": {"from": 0.5, "to": 99.5, "count": 12}, "range": {"from": 0.0, "to": 1.0, "count": 1001, "unit": "km"}},
            "bellhop": {"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {"from": 70.0, "to": 71.0, "count": 7}, "step": 10.0, "box": {"depth": 110.0, "range": 1100.0}}
        }"#;
        let wide_case = crate::json::load_case_document(wide_json.as_slice())
            .unwrap()
            .value;
        influence::reset_fast_path_telemetry();
        let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            run(&wide_case, SimulationLimits::default())
        })
        .unwrap();
        let tel_wide = influence::read_fast_path_telemetry();
        assert!(
            tel_wide.certified_field_hits >= 1_000,
            "wider 7-angle steep Hat fan must stay on certified fast path, got {tel_wide:?}"
        );
        assert!(assert_case_matches_exact_p1("steep-h7-wide", wide_json).is_ok());

        let thin32_json = br#"{
            "pelagic": 2, "model": "bellhop", "title": "steep-h-thin32",
            "frequency": 1000.0, "interpolation": "c_linear",
            "media": [{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [50.0]},
            "receivers": {"depth": {"from": 0.5, "to": 99.5, "count": 32}, "range": {"from": 0.0, "to": 1.0, "count": 1001, "unit": "km"}},
            "bellhop": {"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {"from": 70.0, "to": 70.02, "count": 7}, "step": 10.0, "box": {"depth": 110.0, "range": 1100.0}}
        }"#;
        let thin32_case = crate::json::load_case_document(thin32_json.as_slice())
            .unwrap()
            .value;
        influence::reset_fast_path_telemetry();
        let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            run(&thin32_case, SimulationLimits::default())
        })
        .unwrap();
        let tel_thin32 = influence::read_fast_path_telemetry();
        assert!(
            tel_thin32.certified_field_hits >= 100,
            "32-depth steep Hat fan must keep certified fast path for long-window fdiv savings, got {tel_thin32:?}"
        );
        assert!(assert_case_matches_exact_p1("steep-h-thin32", thin32_json).is_ok());
    }

    /// Regression for P2 Review #11:
    /// - Appending a real far receiver (`7800 m`) to a dense near-range 12-depth
    ///   narrow steep Hat grid (`0..1000 m`) lets the ray enter `FAST_FIELD` for
    ///   the wide far station, while segment setup skips `step_phasor` on all
    ///   narrow near-range segments (`certified_field_hits` stays small and
    ///   non-zero instead of running fast plans on near ranges).
    /// - A 64-depth grid with short `12..15`-depth diagonal windows
    ///   (`diag-local64`, `step = 30 m`) skips fast plans (`0` fast hits),
    ///   whereas long 64-depth diagonal windows (`diag-orig64`, `step = 150 m`)
    ///   still accelerate (`>= 1000` certified hits).
    #[test]
    fn segment_hit_width_guards_far_station_and_local_diagonal_windows() {
        let mut ranges: Vec<f64> = (0..=1000).map(f64::from).collect();
        ranges.push(7800.0);
        let ranges_json = ranges
            .iter()
            .map(|r| format!("{r:.1}"))
            .collect::<Vec<_>>()
            .join(", ");
        let plus1_json = format!(
            r#"{{
            "pelagic": 2, "model": "bellhop", "title": "steep-h61-box8000-plus1",
            "frequency": 1000.0, "interpolation": "c_linear",
            "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {{"depth": [50.0]}},
            "receivers": {{"depth": {{"from": 0.5, "to": 99.5, "count": 12}}, "range": [{ranges_json}]}},
            "bellhop": {{"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {{"from": 70.0, "to": 71.0, "count": 61}}, "step": 10.0, "box": {{"depth": 110.0, "range": 8000.0}}}}
        }}"#
        );
        let plus1_case = crate::json::load_case_document(plus1_json.as_bytes())
            .unwrap()
            .value;
        influence::reset_fast_path_telemetry();
        let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            run(&plus1_case, SimulationLimits::default())
        })
        .unwrap();
        let tel_plus1 = influence::read_fast_path_telemetry();
        let total_fast = tel_plus1.certified_field_hits
            + tel_plus1.cold_rounding_hits
            + tel_plus1.cold_boundary_hits;
        assert!(
            tel_plus1.certified_field_hits > 0 && total_fast <= 2_000,
            "far station should certify while narrow near-range segments stay on exact P1, got {tel_plus1:?}"
        );
        assert!(
            assert_case_matches_exact_p1("steep-h61-box8000-plus1", plus1_json.as_bytes()).is_ok()
        );

        let local64_json = br#"{
            "pelagic": 2, "model": "bellhop", "title": "diag-local64",
            "frequency": 1000.0, "interpolation": "c_linear",
            "media": [{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [50.0]},
            "receivers": {"depth": {"from": 0.5, "to": 99.5, "count": 64}, "range": {"from": 0.0, "to": 1.0, "count": 1001, "unit": "km"}},
            "bellhop": {"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {"from": 44.0, "to": 45.0, "count": 61}, "step": 30.0, "box": {"depth": 110.0, "range": 1100.0}}
        }"#;
        let local64_case = crate::json::load_case_document(local64_json.as_slice())
            .unwrap()
            .value;
        influence::reset_fast_path_telemetry();
        let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            run(&local64_case, SimulationLimits::default())
        })
        .unwrap();
        let tel_local64 = influence::read_fast_path_telemetry();
        assert_eq!(
            tel_local64.fast_field_rays, 0,
            "short 12-15 depth local diagonal windows on 64-depth grid must skip FAST_FIELD at ray entry, got {tel_local64:?}"
        );
        assert!(assert_case_matches_exact_p1("diag-local64", local64_json).is_ok());

        let orig64_json = br#"{
            "pelagic": 2, "model": "bellhop", "title": "diag-orig64",
            "frequency": 1000.0, "interpolation": "c_linear",
            "media": [{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}],
            "surface": "vacuum", "bottom": "rigid",
            "source": {"depth": [50.0]},
            "receivers": {"depth": {"from": 0.5, "to": 99.5, "count": 64}, "range": {"from": 0.0, "to": 1.0, "count": 1001, "unit": "km"}},
            "bellhop": {"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {"from": 44.0, "to": 45.0, "count": 61}, "step": 150.0, "box": {"depth": 110.0, "range": 1100.0}}
        }"#;
        let orig64_case = crate::json::load_case_document(orig64_json.as_slice())
            .unwrap()
            .value;
        influence::reset_fast_path_telemetry();
        let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
            run(&orig64_case, SimulationLimits::default())
        })
        .unwrap();
        let tel_orig64 = influence::read_fast_path_telemetry();
        assert!(
            tel_orig64.fast_field_rays == 61 && tel_orig64.certified_field_hits >= 1_000,
            "long 64-depth diagonal windows must stay on certified fast path, got {tel_orig64:?}"
        );
        assert!(assert_case_matches_exact_p1("diag-orig64", orig64_json).is_ok());
    }

    /// Regression for P2 Review #12: mid-depth Hat fans (`26` depths) flip
    /// optimal routing with local receiver-range density — sparse (`251`) and
    /// medium (`1001`) ranges stay on exact P1 (`fast_field_rays == 0`), while
    /// dense (`10001`) ranges amortize segment setup and keep full fast plans.
    #[test]
    fn mid_depth_hat_fan_routes_by_local_range_density() {
        for (range_count, expect_fast) in [(251_usize, false), (1001, false), (10_001, true)] {
            let json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "fan26-r{range_count}",
                "frequency": 1000.0, "interpolation": "c_linear",
                "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [50.0]}},
                "receivers": {{"depth": {{"from": 0.5, "to": 99.5, "count": 26}}, "range": {{"from": 0.0, "to": 1.0, "count": {range_count}, "unit": "km"}}}},
                "bellhop": {{"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {{"from": 70.0, "to": 71.0, "count": 61}}, "step": 10.0, "box": {{"depth": 110.0, "range": 1100.0}}}}
            }}"#
            );
            let case = crate::json::load_case_document(json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&case, SimulationLimits::default())
            })
            .unwrap();
            let tel = influence::read_fast_path_telemetry();
            if expect_fast {
                assert!(
                    tel.fast_field_rays == 61 && tel.certified_field_hits >= 100_000,
                    "fan26-r{range_count}: dense ranges must stay on certified fast path, got {tel:?}"
                );
            } else {
                assert_eq!(
                    tel.fast_field_rays, 0,
                    "fan26-r{range_count}: sparse/medium ranges must stay on exact P1 at ray entry, got {tel:?}"
                );
            }
            assert!(
                assert_case_matches_exact_p1(&format!("fan26-r{range_count}"), json.as_bytes())
                    .is_ok()
            );
        }
    }

    /// Regression for P2 Review #13:
    /// - Inserting an isolated 8-range dense cluster (`997.00..997.63 m` or
    ///   `1.00..1.63 m`) into a sparse 32-depth × 251-range steep Hat grid
    ///   must not route the whole ray into `FAST_FIELD` (`fast_field_rays == 0`).
    /// - A uniform 32-depth × 351-range grid (at most 2 ranges per segment)
    ///   stays on exact P1 (`fast_field_rays == 0`), while 32-depth × 1001
    ///   ranges (`>= 3` ranges per segment) uses the fast path
    ///   (`fast_field_rays == 61`). All cases match exact P1 bit-for-bit.
    #[test]
    fn sparse_grid_with_isolated_dense_cluster_stays_on_exact_p1() {
        for (label, cluster_start) in [("far-cluster", 997.0_f64), ("near-cluster", 1.0_f64)] {
            let mut ranges: Vec<f64> = (0..=250).map(|i| 4.0 * f64::from(i)).collect();
            ranges.extend((0..8).map(|i| cluster_start + 0.09 * f64::from(i)));
            ranges.sort_by(f64::total_cmp);
            let ranges_json = ranges
                .iter()
                .map(|r| format!("{r:.6}"))
                .collect::<Vec<_>>()
                .join(", ");
            let json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "fan32-251-{label}",
                "frequency": 1000.0, "interpolation": "c_linear",
                "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [50.0]}},
                "receivers": {{"depth": {{"from": 0.5, "to": 99.5, "count": 32}}, "range": [{ranges_json}]}},
                "bellhop": {{"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {{"from": 70.0, "to": 71.0, "count": 61}}, "step": 10.0, "box": {{"depth": 110.0, "range": 1100.0}}}}
            }}"#
            );
            let case = crate::json::load_case_document(json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&case, SimulationLimits::default())
            })
            .unwrap();
            let tel = influence::read_fast_path_telemetry();
            assert_eq!(
                tel.fast_field_rays, 0,
                "fan32-251-{label}: isolated 8-range cluster on sparse grid must stay on exact P1, got {tel:?}"
            );
            assert!(
                assert_case_matches_exact_p1(&format!("fan32-251-{label}"), json.as_bytes())
                    .is_ok()
            );
        }

        for (range_count, expect_fast) in [(351_usize, false), (1001, true)] {
            let json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "fan32-r{range_count}",
                "frequency": 1000.0, "interpolation": "c_linear",
                "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [50.0]}},
                "receivers": {{"depth": {{"from": 0.5, "to": 99.5, "count": 32}}, "range": {{"from": 0.0, "to": 1.0, "count": {range_count}, "unit": "km"}}}},
                "bellhop": {{"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {{"from": 70.0, "to": 71.0, "count": 61}}, "step": 10.0, "box": {{"depth": 110.0, "range": 1100.0}}}}
            }}"#
            );
            let case = crate::json::load_case_document(json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&case, SimulationLimits::default())
            })
            .unwrap();
            let tel = influence::read_fast_path_telemetry();
            if expect_fast {
                assert_eq!(
                    tel.fast_field_rays, 61,
                    "fan32-r{range_count}: >=3 ranges/segment must use certified fast path, got {tel:?}"
                );
            } else {
                assert_eq!(
                    tel.fast_field_rays, 0,
                    "fan32-r{range_count}: <=2 ranges/segment must stay on exact P1, got {tel:?}"
                );
            }
            assert!(
                assert_case_matches_exact_p1(&format!("fan32-r{range_count}"), json.as_bytes())
                    .is_ok()
            );
        }
    }

    /// Regression for P2 Review #14:
    /// - Adding a sparse station (`0 m` or `100 m`) ahead of a dense `800..1000 m`
    ///   survey band (`2001` ranges) leaves empty range gaps uncounted in the
    ///   narrow-beam denominator, keeping all 61 rays on `FAST_FIELD` with
    ///   bit-identical pressures across all original survey stations.
    /// - A dense band (`980..998 m`, `1001` stations) dominating a `251`-station
    ///   sparse grid (~80% of active ranges) routes all 61 rays to `FAST_FIELD`
    ///   rather than capping dense segments at 8 ranges.
    /// - A dense prefix or suffix (`96` or `250` stations on top of `251` sparse
    ///   stations, `< 75%` of active ranges) stays symmetrically on exact P1
    ///   (`fast_field_rays == 0`), and every case matches exact P1 bit-for-bit.
    #[test]
    fn narrow_ray_entry_routes_by_whole_ray_active_range_share() {
        let run_fan = |title: &str, depth_count: usize, ranges: &[f64]| {
            let ranges_json = ranges
                .iter()
                .map(|r| format!("{r:.6}"))
                .collect::<Vec<_>>()
                .join(", ");
            let json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "{title}",
                "frequency": 1000.0, "interpolation": "c_linear",
                "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [50.0]}},
                "receivers": {{"depth": {{"from": 0.5, "to": 99.5, "count": {depth_count}}}, "range": [{ranges_json}]}},
                "bellhop": {{"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {{"from": 70.0, "to": 71.0, "count": 61}}, "step": 10.0, "box": {{"depth": 110.0, "range": 1100.0}}}}
            }}"#
            );
            let case = crate::json::load_case_document(json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let result = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&case, SimulationLimits::default())
            })
            .unwrap();
            let tel = influence::read_fast_path_telemetry();
            assert!(
                assert_case_matches_exact_p1(title, json.as_bytes()).is_ok(),
                "{title}: must match exact P1 bit-for-bit"
            );
            (tel, result)
        };

        // 1. Dense survey band (`800..1000 m`, 2001 ranges) alone and with a
        //    single leading station at `0 m` or `100 m` separated by empty gaps.
        let survey: Vec<f64> = (0..=2000).map(|i| 800.0 + 0.1 * f64::from(i)).collect();
        let (tel_only, res_only) = run_fan("z32-survey-only", 32, &survey);
        assert!(
            tel_only.fast_field_rays == 61 && tel_only.certified_field_hits >= 100_000,
            "z32-survey-only must route all 61 rays to FAST_FIELD, got {tel_only:?}"
        );
        for (label, extra_r) in [("z32-survey-plus0", 0.0_f64), ("z32-survey-plus100", 100.0)] {
            let mut ranges = Vec::with_capacity(survey.len() + 1);
            ranges.push(extra_r);
            ranges.extend_from_slice(&survey);
            let (tel, res) = run_fan(label, 32, &ranges);
            assert!(
                tel.fast_field_rays == 61 && tel.certified_field_hits >= 100_000,
                "{label}: empty gap before dense survey must not disable FAST_FIELD, got {tel:?}"
            );
            let orig_samples = &res_only.field_sources[0].samples;
            let shifted_samples = &res.field_sources[0].samples[32..];
            assert_eq!(orig_samples.len(), shifted_samples.len());
            for (idx, (a, b)) in orig_samples.iter().zip(shifted_samples).enumerate() {
                assert_eq!(
                    (a.pressure.re.to_bits(), a.pressure.im.to_bits()),
                    (b.pressure.re.to_bits(), b.pressure.im.to_bits()),
                    "{label}: original survey sample {idx} changed bits"
                );
            }
        }

        // 2. Dense band (`1001` ranges in `980..998 m`) dominating `251` sparse ranges (~80%).
        let plain: Vec<f64> = (0..=250).map(|i| 4.0 * f64::from(i)).collect();
        let mut band = plain.clone();
        band.extend((0..1001).map(|i| 980.001 + 0.018 * f64::from(i)));
        band.sort_by(f64::total_cmp);
        let (tel_band, _) = run_fan("fan-z32-band1001", 32, &band);
        assert!(
            tel_band.fast_field_rays == 61 && tel_band.certified_field_hits >= 50_000,
            "fan-z32-band1001: dense band covering ~80% of active ranges must use FAST_FIELD, got {tel_band:?}"
        );

        // 3. Dense prefix or suffix (`96` or `250` ranges) below 75% share stays on exact P1.
        for (label, start_r, count) in [
            ("fan-z32-head96", 0.13_f64, 96_u32),
            ("fan-z32-tail96", 967.13, 96),
            ("fan-z32-head250", 0.13, 250),
            ("fan-z32-tail250", 967.13, 250),
        ] {
            let mut ranges = plain.clone();
            ranges.extend((0..count).map(|i| start_r + (32.0 * f64::from(i)) / f64::from(count)));
            ranges.sort_by(f64::total_cmp);
            let (tel, _) = run_fan(label, 32, &ranges);
            assert_eq!(
                tel.fast_field_rays, 0,
                "{label}: sub-75% dense band must stay symmetrically on exact P1, got {tel:?}"
            );
        }
    }

    /// Regression for P2 Review #15:
    /// - Non-steep narrow rays weight each active range by its clamped depth-window
    ///   length (with a 4-depth floor), so adding short grazing-window stations
    ///   (`slab-short334/335/500`, uniform `nonsteep-slab-0`) does not disable
    ///   `FAST_FIELD` for long qualifying windows (`> 90%` of depth iterations).
    /// - Dense bands where `range_fast_field_plan` cannot keep `q(z)` single-sign
    ///   (`fan-z32-nearband1001`) or `compute_step_phasor` rejects `grid_phase_err`
    ///   (`fan-z32-band1001-f8000`) do not accumulate narrow-beam fast qualification
    ///   and route to exact P1 (`fast_field_rays == 0`). All cases match exact P1
    ///   bit-for-bit.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn nonsteep_depth_work_weighting_and_zero_plan_guards() {
        let run_slab = |title: &str, ranges: &[f64]| {
            let ranges_json = ranges
                .iter()
                .map(|r| format!("{r:.9}"))
                .collect::<Vec<_>>()
                .join(", ");
            let json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "{title}",
                "frequency": 1000.0, "interpolation": "c_linear",
                "media": [{{"to": 1500.0, "ssp": [[0.0, 1500.0], [1500.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [50.0]}},
                "receivers": {{"depth": {{"from": 849.5, "to": 857.25, "count": 32}}, "range": [{ranges_json}]}},
                "bellhop": {{"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {{"from": 44.95, "to": 45.05, "count": 61}}, "step": 10.0, "box": {{"depth": 1510.0, "range": 1050.0}}}}
            }}"#
            );
            let case = crate::json::load_case_document(json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let result = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&case, SimulationLimits::default())
            })
            .unwrap();
            let tel = influence::read_fast_path_telemetry();
            assert!(
                assert_case_matches_exact_p1(title, json.as_bytes()).is_ok(),
                "{title}: must match exact P1 bit-for-bit"
            );
            (tel, result)
        };

        // 1. Paired non-steep slab cases (`334` vs `335` vs `500` short-window stations,
        //    plus continuous uniform `799..809 m` band).
        let long_band: Vec<f64> = (0..=1001).map(|i| 801.0 + f64::from(i) / 350.0).collect();
        let mut r334 = long_band.clone();
        r334.extend((0..334).map(|i| 807.0 + 0.003 * f64::from(i)));
        let (tel334, res334) = run_slab("slab-short334", &r334);
        assert!(
            tel334.fast_field_rays == 61 && tel334.certified_field_hits >= 10_000,
            "slab-short334 must keep all 61 rays on FAST_FIELD, got {tel334:?}"
        );
        for (label, short_count) in [("slab-short335", 335_u32), ("slab-short500", 500)] {
            let mut ranges = long_band.clone();
            ranges.extend((0..short_count).map(|i| 807.0 + 0.003 * f64::from(i)));
            let (tel, res) = run_slab(label, &ranges);
            assert!(
                tel.fast_field_rays == 61 && tel.certified_field_hits >= 10_000,
                "{label}: short grazing stations must not turn off FAST_FIELD for dominant long windows, got {tel:?}"
            );
            if short_count == 335 {
                let orig = &res334.field_sources[0].samples;
                let prefix = &res.field_sources[0].samples[..orig.len()];
                for (idx, (a, b)) in orig.iter().zip(prefix).enumerate() {
                    assert_eq!(
                        (a.pressure.re.to_bits(), a.pressure.im.to_bits()),
                        (b.pressure.re.to_bits(), b.pressure.im.to_bits()),
                        "slab-short335 sample {idx} changed bits relative to slab-short334"
                    );
                }
            }
        }
        let uniform_slab: Vec<f64> = (0..=2000).map(|i| 799.0 + 0.005 * f64::from(i)).collect();
        let (tel_unif, _) = run_slab("nonsteep-slab-0", &uniform_slab);
        assert!(
            tel_unif.fast_field_rays == 61 && tel_unif.certified_field_hits >= 10_000,
            "nonsteep-slab-0 continuous band must route all 61 rays to FAST_FIELD, got {tel_unif:?}"
        );

        // 2. Near-source dense band (`0.001..16.001 m`, `q` flips sign across depth window)
        //    and 8 kHz `grid_phase_err`-rejected dense band must both stay on exact P1.
        let plain: Vec<f64> = (0..=250).map(|i| 4.0 * f64::from(i)).collect();
        let mut near_band = plain.clone();
        near_band.extend((0..1001).map(|i| 0.001 + 0.016 * f64::from(i)));
        near_band.sort_by(f64::total_cmp);
        let mut far_band = plain;
        far_band.extend((0..1001).map(|i| 980.001 + 0.018 * f64::from(i)));
        far_band.sort_by(f64::total_cmp);
        for (title, freq, ranges) in [
            ("fan-z32-nearband1001", 1000.0_f64, &near_band),
            ("fan-z32-band1001-f8000", 8000.0, &far_band),
        ] {
            let ranges_json = ranges
                .iter()
                .map(|r| format!("{r:.6}"))
                .collect::<Vec<_>>()
                .join(", ");
            let json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "{title}",
                "frequency": {freq}, "interpolation": "c_linear",
                "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [50.0]}},
                "receivers": {{"depth": {{"from": 0.5, "to": 99.5, "count": 32}}, "range": [{ranges_json}]}},
                "bellhop": {{"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {{"from": 70.0, "to": 71.0, "count": 61}}, "step": 10.0, "box": {{"depth": 110.0, "range": 1100.0}}}}
            }}"#
            );
            let case = crate::json::load_case_document(json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let _ = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&case, SimulationLimits::default())
            })
            .unwrap();
            let tel = influence::read_fast_path_telemetry();
            assert_eq!(
                tel.fast_field_rays, 0,
                "{title}: zero-plan dense band must stay on exact P1, got {tel:?}"
            );
            assert!(
                assert_case_matches_exact_p1(title, json.as_bytes()).is_ok(),
                "{title}: must match exact P1 bit-for-bit"
            );
        }
    }

    /// Regression for P2 Review #16:
    /// - Adding an out-of-window receiver depth (`465 m` or `455 m` ahead of
    ///   `475..615 m`) must not reject a non-steep Gaussian segment whose actual
    ///   discrete window depths (`475..615 m`) keep `q(z)` strictly single-sign;
    ///   all 61 rays remain on `FAST_FIELD` with bit-identical original pressures.
    /// - Prepending zero-plan near-source stations (`667`, `668`, or `1001`
    ///   stations in `0.001..16.001 m`) ahead of a profitable far-field survey
    ///   (`800..1000 m`, `2001` stations) must keep all 61 rays on `FAST_FIELD`
    ///   for both 32-depth and 26-depth fans while preserving exact bits on all
    ///   shared stations; a tiny 200-station far survey overwhelmed by 2,000
    ///   near-source stations stays on exact P1.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn discrete_q_endpoint_and_mixed_near_far_survey_routing() {
        // 1. Out-of-window Gaussian depth prefix (`475`, `465`, `455` m).
        let gauss_ranges: Vec<f64> = (0..=80).map(|i| 43.0 + 0.1 * f64::from(i)).collect();
        let gauss_ranges_json = gauss_ranges
            .iter()
            .map(|r| format!("{r:.6}"))
            .collect::<Vec<_>>()
            .join(", ");
        let run_gauss = |title: &str, depth_from: f64, depth_count: usize| {
            let json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "{title}",
                "frequency": 590.0, "interpolation": "c_linear",
                "media": [{{"to": 1000.0, "ssp": [[0.0, 1500.0], [1000.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [500.0]}},
                "receivers": {{"depth": {{"from": {depth_from}, "to": 615.0, "count": {depth_count}}}, "range": [{gauss_ranges_json}]}},
                "bellhop": {{"run": "coherent", "beam": "geometric_gaussian_cartesian", "angles": {{"from": 58.95, "to": 59.05, "count": 61}}, "step": 100.0, "box": {{"depth": 1010.0, "range": 260.0}}}}
            }}"#
            );
            let case = crate::json::load_case_document(json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let result = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&case, SimulationLimits::default())
            })
            .unwrap();
            let tel = influence::read_fast_path_telemetry();
            assert!(
                assert_case_matches_exact_p1(title, json.as_bytes()).is_ok(),
                "{title}: must match exact P1 bit-for-bit"
            );
            (tel, result)
        };

        let (tel475, res475) = run_gauss("gauss-r81-z475", 475.0, 15);
        assert!(
            tel475.fast_field_rays == 61 && tel475.certified_field_hits >= 40_000,
            "gauss-r81-z475 must keep all 61 rays on FAST_FIELD, got {tel475:?}"
        );
        for (title, depth_from, depth_count, skip_depths) in [
            ("gauss-r81-z465", 465.0_f64, 16_usize, 1_usize),
            ("gauss-r81-z455", 455.0, 17, 2),
        ] {
            let (tel, res) = run_gauss(title, depth_from, depth_count);
            assert!(
                tel.fast_field_rays == 61 && tel.certified_field_hits >= 40_000,
                "{title}: out-of-window depth must not reject valid Gaussian fast plans, got {tel:?}"
            );
            let orig = &res475.field_sources[0].samples;
            let cand = &res.field_sources[0].samples;
            for r_idx in 0..gauss_ranges.len() {
                for z_idx in 0..15 {
                    let a = orig[r_idx * 15 + z_idx].pressure;
                    let b = cand[r_idx * depth_count + skip_depths + z_idx].pressure;
                    assert_eq!(
                        (a.re.to_bits(), a.im.to_bits()),
                        (b.re.to_bits(), b.im.to_bits()),
                        "{title}: sample (r={r_idx}, z={z_idx}) changed bits"
                    );
                }
            }
        }

        // 2. Mixed near-source zero-plan band + profitable far-field survey.
        let survey: Vec<f64> = (0..=2000).map(|i| 800.0 + 0.1 * f64::from(i)).collect();
        let run_mix = |title: &str, depth_count: usize, ranges: &[f64]| {
            let ranges_json = ranges
                .iter()
                .map(|r| format!("{r:.6}"))
                .collect::<Vec<_>>()
                .join(", ");
            let json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "{title}",
                "frequency": 1000.0, "interpolation": "c_linear",
                "media": [{{"to": 100.0, "ssp": [[0.0, 1500.0], [100.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [50.0]}},
                "receivers": {{"depth": {{"from": 0.5, "to": 99.5, "count": {depth_count}}}, "range": [{ranges_json}]}},
                "bellhop": {{"run": "coherent", "beam": "geometric_hat_cartesian", "angles": {{"from": 70.0, "to": 71.0, "count": 61}}, "step": 10.0, "box": {{"depth": 110.0, "range": 1100.0}}}}
            }}"#
            );
            let case = crate::json::load_case_document(json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let result = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&case, SimulationLimits::default())
            })
            .unwrap();
            let tel = influence::read_fast_path_telemetry();
            assert!(
                assert_case_matches_exact_p1(title, json.as_bytes()).is_ok(),
                "{title}: must match exact P1 bit-for-bit"
            );
            (tel, result)
        };

        let mut r667: Vec<f64> = (0..667).map(|i| 0.001 + 0.016 * f64::from(i)).collect();
        r667.extend_from_slice(&survey);
        let (tel667, res667) = run_mix("mix-z32-near667", 32, &r667);
        assert!(
            tel667.fast_field_rays == 61 && tel667.certified_field_hits >= 100_000,
            "mix-z32-near667 must keep all 61 rays on FAST_FIELD, got {tel667:?}"
        );
        for (title, depth_count, near_count) in [
            ("mix-z32-near668", 32_usize, 668_u32),
            ("mix-z32-near1001", 32, 1001),
            ("mix-z26-near668", 26, 668),
        ] {
            let mut ranges: Vec<f64> = (0..near_count)
                .map(|i| 0.001 + 0.016 * f64::from(i))
                .collect();
            ranges.extend_from_slice(&survey);
            let (tel, res) = run_mix(title, depth_count, &ranges);
            assert!(
                tel.fast_field_rays == 61 && tel.certified_field_hits >= 100_000,
                "{title}: near-source zero-plan band must not disable profitable far survey, got {tel:?}"
            );
            if title == "mix-z32-near668" {
                let a = &res667.field_sources[0].samples;
                let b = &res.field_sources[0].samples;
                // First 667 near stations and trailing 2001 survey stations match bit-for-bit.
                for idx in 0..(667 * 32) {
                    assert_eq!(
                        (a[idx].pressure.re.to_bits(), a[idx].pressure.im.to_bits()),
                        (b[idx].pressure.re.to_bits(), b[idx].pressure.im.to_bits()),
                        "mix-z32-near668 near sample {idx} changed bits"
                    );
                }
                for idx in 0..(2001 * 32) {
                    let pa = a[667 * 32 + idx].pressure;
                    let pb = b[668 * 32 + idx].pressure;
                    assert_eq!(
                        (pa.re.to_bits(), pa.im.to_bits()),
                        (pb.re.to_bits(), pb.im.to_bits()),
                        "mix-z32-near668 survey sample {idx} changed bits"
                    );
                }
            }
        }

        // Tiny 200-station far survey overwhelmed by 2,000 zero-plan near-source
        // stations must route to exact P1.
        let mut r_overwhelmed: Vec<f64> = (0..2000)
            .map(|i| 0.001 + (16.0 * f64::from(i)) / 2000.0)
            .collect();
        r_overwhelmed.extend((0..200).map(|i| 800.0 + 0.1 * f64::from(i)));
        let (tel_overwhelmed, _) = run_mix("mix-z32-near2000-s200", 32, &r_overwhelmed);
        assert_eq!(
            tel_overwhelmed.fast_field_rays, 0,
            "mix-z32-near2000-s200: tiny far survey under 2000 near-source stations must stay on exact P1, got {tel_overwhelmed:?}"
        );

        // 3. Review #17: non-steep Gaussian segments whose actual receiver ranges
        //    cannot keep `q(z)` single-sign across the discrete depth window
        //    (`g801-z500-r32`, `gauss-r81-z465-at24`, `gauss-r81-z475-at24`) must
        //    stay on exact P1 (`fast_field_rays == 0`), even though an unoccupied
        //    farther geometric segment endpoint would have kept `q(z)` positive.
        for (title, z_from, z_to, z_count, r_from, r_to, r_count, expect_nonzero) in [
            (
                "g801-z500-r32",
                466.0_f64,
                500.0_f64,
                18_usize,
                32.0_f64,
                40.0_f64,
                801_usize,
                true,
            ),
            (
                "gauss-r81-z465-at24",
                465.0,
                615.0,
                16,
                24.0,
                32.0,
                81,
                false,
            ),
            (
                "gauss-r81-z475-at24",
                475.0,
                615.0,
                15,
                24.0,
                32.0,
                81,
                false,
            ),
        ] {
            let json = format!(
                r#"{{
                "pelagic": 2, "model": "bellhop", "title": "{title}",
                "frequency": 590.0, "interpolation": "c_linear",
                "media": [{{"to": 1000.0, "ssp": [[0.0, 1500.0], [1000.0, 1500.0]], "mesh": 2}}],
                "surface": "vacuum", "bottom": "rigid",
                "source": {{"depth": [500.0]}},
                "receivers": {{"depth": {{"from": {z_from}, "to": {z_to}, "count": {z_count}}}, "range": {{"from": {r_from}, "to": {r_to}, "count": {r_count}}}}},
                "bellhop": {{"run": "coherent", "beam": "geometric_gaussian_cartesian", "angles": {{"from": 58.95, "to": 59.05, "count": 61}}, "step": 100.0, "box": {{"depth": 1010.0, "range": 260.0}}}}
            }}"#
            );
            let case = crate::json::load_case_document(json.as_bytes())
                .unwrap()
                .value;
            influence::reset_fast_path_telemetry();
            let result = crate::parallelism::with_threads(NonZeroUsize::MIN, || {
                run(&case, SimulationLimits::default())
            })
            .unwrap();
            let tel = influence::read_fast_path_telemetry();
            assert_eq!(
                tel.fast_field_rays, 0,
                "{title}: zero-plan actual receiver range band must stay on exact P1, got {tel:?}"
            );
            if expect_nonzero {
                let nonzero = result.field_sources[0]
                    .samples
                    .iter()
                    .filter(|s| s.pressure.re != 0.0 || s.pressure.im != 0.0)
                    .count();
                assert!(
                    nonzero >= 1_000,
                    "{title}: expected substantial non-zero field, got {nonzero}"
                );
            }
            assert!(
                assert_case_matches_exact_p1(title, json.as_bytes()).is_ok(),
                "{title}: must match exact P1 bit-for-bit"
            );
        }
    }
}
