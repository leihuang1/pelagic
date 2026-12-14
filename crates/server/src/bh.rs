//! BELLHOP request intake and borrowing result views.
use std::marker::PhantomData;

use axum::Json;
use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use bellhop::Case;
use bellhop::diagnostic::Diagnostic;
use bellhop::json::DocumentErrorKind;
use bellhop::json::document::Model;
use bellhop::model::RunKind;
use bellhop::solver::{Arrival, FieldGrid, ReceiverArrivals, SimulationResult, SourceArrivals};
use serde::{Serialize, Serializer};
use tokio::sync::OwnedSemaphorePermit;
use utoipa::ToSchema;

use super::json::{self, Array};
use super::{
    ApiError, ApiResult, AppState, DiagnosticResponse, RESULT_VERSION, ServerConfig,
    ValidationResponse, blocking_worker, download,
};

async fn with_case(
    state: &AppState,
    bytes: Bytes,
    work: impl FnOnce(&ServerConfig, &Case, &[Diagnostic]) -> ApiResult + Send + 'static,
) -> ApiResult {
    blocking_worker(state, move |config, token| {
        let outcome = bellhop::json::load_case_document(&bytes).map_err(|error| {
            ApiError::invalid(error.kind() == DocumentErrorKind::Malformed)
                .with_diagnostics(error.report().diagnostics())
        })?;
        bellhop::cancellation::with_token(token, || {
            bellhop::parallelism::with_threads(config.solver_threads, || {
                work(config, &outcome.value, &outcome.warnings)
            })
        })
    })
    .await
}

fn simulate(case: &Case, config: &ServerConfig) -> Result<SimulationResult, ApiError> {
    bellhop::solver::run(case, config.simulation_limits).map_err(|report| {
        let error = if report.diagnostics().iter().any(|d| d.code == "BH0303") {
            ApiError::limit("simulation exceeded a server resource limit")
        } else {
            ApiError::simulation()
        };
        error.with_diagnostics(report.diagnostics())
    })
}

pub(super) async fn validate(state: &AppState, bytes: Bytes) -> ApiResult {
    with_case(state, bytes, |_, _, warnings| {
        Ok(Json(ValidationResponse {
            valid: true,
            warnings: warnings.iter().map(DiagnosticResponse::from).collect(),
        })
        .into_response())
    })
    .await
}

pub(super) async fn run(state: &AppState, bytes: Bytes, permit: OwnedSemaphorePermit) -> ApiResult {
    with_case(state, bytes.clone(), move |config, case, warnings| {
        let result = simulate(case, config)?;
        download(
            permit,
            "attachment; filename=\"bellhop-result.h5\"",
            |path| {
                output::bellhop::write_hdf5(path, "request.json", &bytes, &result, warnings)
                    .map_err(ApiError::output)
            },
        )
    })
    .await
}

fn unsupported(message: &'static str) -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "unsupported_run_kind",
        message,
    )
}

pub(super) async fn arrivals(
    state: &AppState,
    bytes: Bytes,
    permit: OwnedSemaphorePermit,
) -> ApiResult {
    with_case(state, bytes, move |config, case, warnings| {
        if case.environment.run.kind != RunKind::Arrivals {
            return Err(unsupported("bellhop.run must be arrivals"));
        }
        let result = simulate(case, config)?;
        json::response(
            &BellhopArrivalsResponse {
                schema_version: RESULT_VERSION,
                model: Model::Bellhop,
                title: &result.title,
                warnings: warnings.iter().map(DiagnosticResponse::from).collect(),
                frequencies: [ArrivalFrequency {
                    frequency_hz: result.frequency_hz,
                    run_kind: ArrivalKind::Arrivals,
                    sources: Views::new(&result.arrival_sources),
                }],
            },
            config.max_json_response_bytes,
            permit,
        )
    })
    .await
}

pub(super) async fn field(
    state: &AppState,
    bytes: Bytes,
    permit: OwnedSemaphorePermit,
) -> ApiResult {
    with_case(state, bytes, move |config, case, warnings| {
        let run_kind = match case.environment.run.kind {
            RunKind::Coherent => FieldKind::Coherent,
            RunKind::SemiCoherent => FieldKind::SemiCoherent,
            RunKind::Incoherent => FieldKind::Incoherent,
            _ => {
                return Err(unsupported(
                    "bellhop.run must be coherent, semi_coherent or incoherent",
                ));
            }
        };
        let result = simulate(case, config)?;
        let grid = result.field_grid(case).map_err(ApiError::output)?;
        let shape = grid.shape();
        let pos = &case.environment.positions;
        let component = |imaginary| Pressure {
            grid: &grid,
            shape: &shape,
            imaginary,
        };
        let field = if shape.len() == 2 {
            BellhopField::Irregular {
                source_depth_m: &pos.source_depths_m,
                receiver_depth_m: &pos.receiver_depths_m,
                receiver_range_m: &pos.receiver_ranges_m,
                pressure_real: component(false),
                pressure_imaginary: component(true),
            }
        } else {
            BellhopField::Rectilinear {
                source_depth_m: &pos.source_depths_m,
                receiver_depth_m: &pos.receiver_depths_m,
                receiver_range_m: &pos.receiver_ranges_m,
                pressure_real: component(false),
                pressure_imaginary: component(true),
            }
        };
        json::response(
            &BellhopFieldResponse {
                schema_version: RESULT_VERSION,
                model: Model::Bellhop,
                title: &result.title,
                warnings: warnings.iter().map(DiagnosticResponse::from).collect(),
                frequencies: [BellhopFieldFrequency {
                    frequency_hz: result.frequency_hz,
                    run_kind,
                    field,
                }],
            },
            config.max_json_response_bytes,
            permit,
        )
    })
    .await
}

#[derive(Serialize, ToSchema)]
pub(super) struct BellhopFieldResponse<'a> {
    #[schema(minimum = 2, maximum = 2)]
    schema_version: u32,
    model: Model,
    title: &'a str,
    warnings: Vec<DiagnosticResponse>,
    #[schema(min_items = 1, max_items = 1)]
    frequencies: [BellhopFieldFrequency<'a>; 1],
}

#[derive(Serialize, ToSchema)]
struct BellhopFieldFrequency<'a> {
    frequency_hz: f64,
    run_kind: FieldKind,
    field: BellhopField<'a>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum FieldKind {
    Coherent,
    SemiCoherent,
    Incoherent,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "grid", rename_all = "snake_case")]
enum BellhopField<'a> {
    /// [source][receiver depth][range].
    Rectilinear {
        source_depth_m: &'a [f64],
        receiver_depth_m: &'a [f64],
        receiver_range_m: &'a [f64],
        #[schema(value_type = Vec<Vec<Vec<f32>>>)]
        pressure_real: Pressure<'a>,
        #[schema(value_type = Vec<Vec<Vec<f32>>>)]
        pressure_imaginary: Pressure<'a>,
    },
    /// [source][paired receiver].
    Irregular {
        source_depth_m: &'a [f64],
        receiver_depth_m: &'a [f64],
        receiver_range_m: &'a [f64],
        #[schema(value_type = Vec<Vec<f32>>)]
        pressure_real: Pressure<'a>,
        #[schema(value_type = Vec<Vec<f32>>)]
        pressure_imaginary: Pressure<'a>,
    },
}

struct Pressure<'a> {
    grid: &'a FieldGrid<'a>,
    shape: &'a [usize],
    imaginary: bool,
}
impl Serialize for Pressure<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let row = |s, d| {
            Array(
                self.grid
                    .row(s, d)
                    .map(|p| if self.imaginary { p.im } else { p.re }),
            )
        };
        let sources = 0..self.shape[0];
        if let [_, depths, _] = self.shape {
            serializer.collect_seq(sources.map(|s| Array((0..*depths).map(move |d| row(s, d)))))
        } else {
            serializer.collect_seq(sources.map(|s| row(s, 0)))
        }
    }
}

#[derive(Serialize, ToSchema)]
pub(super) struct BellhopArrivalsResponse<'a> {
    #[schema(minimum = 2, maximum = 2)]
    schema_version: u32,
    model: Model,
    title: &'a str,
    warnings: Vec<DiagnosticResponse>,
    #[schema(min_items = 1, max_items = 1)]
    frequencies: [ArrivalFrequency<'a>; 1],
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum ArrivalKind {
    Arrivals,
}

#[derive(Serialize, ToSchema)]
struct ArrivalFrequency<'a> {
    frequency_hz: f64,
    run_kind: ArrivalKind,
    #[schema(value_type = Vec<ArrivalSourceResponse>)]
    sources: Views<'a, SourceArrivals, ArrivalSourceResponse<'a>>,
}

/// Serializes a result slice as a JSON array of response views, each made from
/// its item as it is written, so a large result is never cloned or collected.
struct Views<'a, T, V>(&'a [T], PhantomData<fn() -> V>);

impl<'a, T, V> Views<'a, T, V> {
    fn new(items: &'a [T]) -> Self {
        Self(items, PhantomData)
    }
}

impl<'a, T, V: From<&'a T> + Serialize> Serialize for Views<'a, T, V> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(self.0.iter().map(V::from))
    }
}

#[derive(Serialize, ToSchema)]
struct ArrivalSourceResponse<'a> {
    source_depth_m: f64,
    #[schema(value_type = Vec<ArrivalReceiverResponse>)]
    receivers: Views<'a, ReceiverArrivals, ArrivalReceiverResponse<'a>>,
}

impl<'a> From<&'a SourceArrivals> for ArrivalSourceResponse<'a> {
    fn from(source: &'a SourceArrivals) -> Self {
        Self {
            source_depth_m: source.source_depth_m,
            receivers: Views::new(&source.receivers),
        }
    }
}

#[derive(Serialize, ToSchema)]
struct ArrivalReceiverResponse<'a> {
    range_m: f64,
    depth_m: f64,
    #[schema(value_type = Vec<ArrivalResponse>)]
    arrivals: Views<'a, Arrival, ArrivalResponse>,
}

impl<'a> From<&'a ReceiverArrivals> for ArrivalReceiverResponse<'a> {
    fn from(receiver: &'a ReceiverArrivals) -> Self {
        Self {
            range_m: receiver.range_m,
            depth_m: receiver.depth_m,
            arrivals: Views::new(&receiver.arrivals),
        }
    }
}

#[derive(Serialize, ToSchema)]
struct ArrivalResponse {
    amplitude: f32,
    phase_radians: f32,
    travel_time_s: f32,
    attenuation_time_s: f32,
    source_angle_degrees: f32,
    receiver_angle_degrees: f32,
    top_bounces: u32,
    bottom_bounces: u32,
}

impl From<&Arrival> for ArrivalResponse {
    fn from(arrival: &Arrival) -> Self {
        Self {
            amplitude: arrival.amplitude,
            phase_radians: arrival.phase_radians,
            travel_time_s: arrival.travel_time_s,
            attenuation_time_s: arrival.attenuation_time_s,
            source_angle_degrees: arrival.source_angle_degrees,
            receiver_angle_degrees: arrival.receiver_angle_degrees,
            top_bounces: arrival.top_bounces,
            bottom_bounces: arrival.bottom_bounces,
        }
    }
}
