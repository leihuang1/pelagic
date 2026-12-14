//! KRAKEN and KRAKENC: one ordered solve per request, never one solve per frequency.
use std::cell::Cell;

use axum::Json;
use axum::body::Bytes;
use axum::response::IntoResponse;
use kraken::input::FieldInput;
use kraken::json::Model;
use kraken::{
    DiagnosticReport, FieldCase, FieldPropagation, ModeAddition, ModeSet, ModeSolver, NormalMode,
    PressureField, SourceGeometry,
};
use output::kraken::RunError;
use serde::ser::SerializeSeq;
use serde::{Serialize, Serializer};
use tokio::sync::OwnedSemaphorePermit;
use utoipa::ToSchema;

use super::json::{self, Array};
use super::{
    ApiError, ApiResult, AppState, DiagnosticResponse, RESULT_VERSION, ServerConfig,
    ValidationResponse, blocking_worker, download,
};

fn invalid(report: &DiagnosticReport) -> ApiError {
    let malformed = report.diagnostics().iter().any(|d| d.code == "KR0103");
    ApiError::invalid(malformed).with_diagnostics(report.diagnostics())
}

fn simulation(report: &DiagnosticReport, index: usize) -> ApiError {
    ApiError::simulation().with_diagnostics(&report.in_frequency(index))
}

async fn with_case(
    state: &AppState,
    bytes: Bytes,
    work: impl FnOnce(&ServerConfig, &FieldInput) -> ApiResult + Send + 'static,
) -> ApiResult {
    blocking_worker(state, move |config, token| {
        let input = kraken::input::load_request(&bytes).map_err(|report| invalid(&report))?;
        kraken::cancellation::with_token(token, || {
            kraken::parallelism::with_threads(config.solver_threads, || work(config, &input))
        })
    })
    .await
}

pub(super) async fn validate(state: &AppState, bytes: Bytes) -> ApiResult {
    with_case(state, bytes, |_, _| {
        Ok(Json(ValidationResponse {
            valid: true,
            warnings: Vec::new(),
        })
        .into_response())
    })
    .await
}

pub(super) async fn run(state: &AppState, bytes: Bytes, permit: OwnedSemaphorePermit) -> ApiResult {
    with_case(state, bytes, move |config, input| {
        download(
            permit,
            "attachment; filename=\"kraken-result.h5\"",
            |path| {
                output::kraken::write_hdf5(input, path, config.kraken_max_output_bytes)
                    .map(|_| ())
                    .map_err(|error| match error {
                        RunError::Input(report) => invalid(&report),
                        RunError::Simulation {
                            frequency_index,
                            report,
                            ..
                        } => simulation(&report, frequency_index),
                        RunError::Limit(_) => {
                            ApiError::limit("KRAKEN HDF5 exceeded the configured byte limit")
                        }
                        RunError::Output(message) => ApiError::output(message),
                    })
            },
        )
    })
    .await
}

enum Projection {
    Field,
    Modes,
}

// Serde can only return a serializer error. Preserve a solver diagnostic separately
// so a late failure discards the buffer and reports the original frequency index.
struct Frequencies<'a> {
    cases: &'a [FieldCase],
    projection: Projection,
    failure: Cell<Option<ApiError>>,
}

impl Serialize for Frequencies<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.cases.len()))?;
        for (index, result) in kraken::solve_frequencies(self.cases).enumerate() {
            let result = match result {
                Ok(result) => result,
                Err(report) => {
                    self.failure.set(Some(simulation(&report, index)));
                    break;
                }
            };
            let case = &self.cases[index];
            let first = &case.profiles()[0];
            match self.projection {
                Projection::Field => seq.serialize_element(&KrakenFieldFrequency {
                    frequency_hz: first.frequency_hz,
                    field_propagation: case.propagation(),
                    mode_addition: first.mode_addition,
                    source_geometry: first.source_geometry,
                    field: KrakenField::from(&result.field),
                })?,
                Projection::Modes => seq.serialize_element(&KrakenModeFrequency {
                    frequency_hz: first.frequency_hz,
                    profiles: Profiles {
                        case,
                        modes: &result.modes,
                    },
                })?,
            }
        }
        seq.end()
    }
}

macro_rules! projection {
    ($handler:ident, $kind:ident, $response:ident, $block:ident) => {
        #[derive(Serialize, ToSchema)]
        pub(super) struct $response<'a> {
            #[schema(minimum = 2, maximum = 2)]
            schema_version: u32,
            model: Model,
            solver: ModeSolver,
            title: &'a str,
            warnings: Vec<DiagnosticResponse>,
            #[schema(value_type = Vec<$block>)]
            frequencies: &'a Frequencies<'a>,
        }

        pub(super) async fn $handler(
            state: &AppState,
            bytes: Bytes,
            permit: OwnedSemaphorePermit,
        ) -> ApiResult {
            with_case(state, bytes, move |config, input| {
                let cases = input.cases();
                let first = &cases[0].profiles()[0];
                let frequencies = Frequencies {
                    cases,
                    projection: Projection::$kind,
                    failure: Cell::new(None),
                };
                let response = json::response(
                    &$response {
                        schema_version: RESULT_VERSION,
                        model: Model::Kraken,
                        solver: first.mode_solver,
                        title: &first.title,
                        warnings: Vec::new(),
                        frequencies: &frequencies,
                    },
                    config.max_json_response_bytes,
                    permit,
                );
                frequencies.failure.take().map_or(response, Err)
            })
            .await
        }
    };
}

projection!(field, Field, KrakenFieldResponse, KrakenFieldFrequency);
projection!(modes, Modes, KrakenModesResponse, KrakenModeFrequency);

#[derive(Serialize, ToSchema)]
struct KrakenFieldFrequency<'a> {
    frequency_hz: f64,
    field_propagation: FieldPropagation,
    mode_addition: ModeAddition,
    source_geometry: SourceGeometry,
    field: KrakenField<'a>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum KrakenReceiverGrid {
    Rectilinear,
}

/// One field per frequency, not per profile. Pressure is [source][depth][range].
#[derive(Serialize, ToSchema)]
struct KrakenField<'a> {
    grid: KrakenReceiverGrid,
    source_depth_m: &'a [f64],
    receiver_depth_m: &'a [f64],
    receiver_range_m: &'a [f64],
    receiver_offset_m: &'a [f64],
    #[schema(value_type = Vec<Vec<Vec<f32>>>)]
    pressure_real: Pressure<'a>,
    #[schema(value_type = Vec<Vec<Vec<f32>>>)]
    pressure_imaginary: Pressure<'a>,
}

impl<'a> From<&'a PressureField> for KrakenField<'a> {
    fn from(field: &'a PressureField) -> Self {
        Self {
            grid: KrakenReceiverGrid::Rectilinear,
            source_depth_m: &field.source_depths_m,
            receiver_depth_m: &field.receiver_depths_m,
            receiver_range_m: &field.receiver_ranges_m,
            receiver_offset_m: &field.receiver_offsets_m,
            pressure_real: Pressure {
                field,
                imaginary: false,
            },
            pressure_imaginary: Pressure {
                field,
                imaginary: true,
            },
        }
    }
}

struct Pressure<'a> {
    field: &'a PressureField,
    imaginary: bool,
}
impl Serialize for Pressure<'_> {
    #[allow(clippy::cast_possible_truncation)] // Match KRAKEN HDF5's float32 pressure components.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let ranges = self.field.receiver_ranges_m.len();
        let per_source = self.field.receiver_depths_m.len() * ranges;
        serializer.collect_seq(self.field.pressure.chunks_exact(per_source).map(|source| {
            Array(source.chunks_exact(ranges).map(|row| {
                Array(
                    row.iter()
                        .map(|p| if self.imaginary { p.im } else { p.re } as f32),
                )
            }))
        }))
    }
}

#[derive(Serialize, ToSchema)]
struct KrakenModeFrequency<'a> {
    frequency_hz: f64,
    #[schema(value_type = Vec<KrakenProfileModes>)]
    profiles: Profiles<'a>,
}

struct Profiles<'a> {
    case: &'a FieldCase,
    modes: &'a [ModeSet],
}
impl Serialize for Profiles<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.modes
                .iter()
                .enumerate()
                .map(|(i, set)| KrakenProfileModes {
                    range_m: self.case.ranges_m()[i],
                    title: &self.case.profiles()[i].title,
                    modes: KrakenModes {
                        sample_depth_m: &set.sampled_depths_m,
                        horizontal_wavenumber_real: Column(set, |m| {
                            m.horizontal_wavenumber_rad_per_m.re
                        }),
                        horizontal_wavenumber_imaginary: Column(set, |m| {
                            m.horizontal_wavenumber_rad_per_m.im
                        }),
                        phase_speed_mps: Column(set, |m| m.phase_speed_mps),
                        group_speed_mps: Column(set, |m| m.group_speed_mps),
                        attenuation_nepers_per_m: Column(set, |m| m.attenuation_nepers_per_m),
                        eigenfunction_real: Eigenfunctions {
                            set,
                            imaginary: false,
                        },
                        eigenfunction_imaginary: Eigenfunctions {
                            set,
                            imaginary: true,
                        },
                    },
                }),
        )
    }
}

#[derive(Serialize, ToSchema)]
struct KrakenProfileModes<'a> {
    range_m: f64,
    title: &'a str,
    modes: KrakenModes<'a>,
}

/// Wavenumbers in rad/m. Eigenfunctions are [mode][sample depth].
#[derive(Serialize, ToSchema)]
struct KrakenModes<'a> {
    sample_depth_m: &'a [f64],
    #[schema(value_type = Vec<f64>)]
    horizontal_wavenumber_real: Column<'a>,
    #[schema(value_type = Vec<f64>)]
    horizontal_wavenumber_imaginary: Column<'a>,
    #[schema(value_type = Vec<f64>)]
    phase_speed_mps: Column<'a>,
    #[schema(value_type = Vec<f64>)]
    group_speed_mps: Column<'a>,
    #[schema(value_type = Vec<f64>)]
    attenuation_nepers_per_m: Column<'a>,
    #[schema(value_type = Vec<Vec<f64>>)]
    eigenfunction_real: Eigenfunctions<'a>,
    #[schema(value_type = Vec<Vec<f64>>)]
    eigenfunction_imaginary: Eigenfunctions<'a>,
}

struct Column<'a>(&'a ModeSet, fn(&NormalMode) -> f64);
impl Serialize for Column<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.modes.iter().map(self.1))
    }
}

struct Eigenfunctions<'a> {
    set: &'a ModeSet,
    imaginary: bool,
}
impl Serialize for Eigenfunctions<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.set.modes.iter().map(|mode| {
            Array(
                mode.eigenfunction
                    .iter()
                    .map(|v| if self.imaginary { v.im } else { v.re }),
            )
        }))
    }
}
