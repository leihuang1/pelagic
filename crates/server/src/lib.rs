#![forbid(unsafe_code)]

//! Synchronous HTTP v2 adapter for self-contained BELLHOP and KRAKEN cases.

mod bh;
mod json;
mod kr;
#[cfg(test)]
mod tests;

use std::io::{self, Read};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::StatusCode;
use axum::http::header::{
    AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, WWW_AUTHENTICATE,
};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bellhop::json::CaseDocument as BellhopCaseDocument;
use bellhop::solver::SimulationLimits;
use kraken::json::CaseDocument as KrakenCaseDocument;
use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower_http::trace::{DefaultMakeSpan, DefaultOnResponse, TraceLayer};
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{Modify, OpenApi, ToSchema};
use utoipa_swagger_ui::SwaggerUi;

use bh::{BellhopArrivalsResponse, BellhopFieldResponse};
use kr::{KrakenFieldResponse, KrakenModesResponse};

pub const HDF5_MEDIA_TYPE: &str = "application/x-hdf5";
const JSON_MEDIA_TYPE: &str = "application/json";
const RESULT_VERSION: u32 = 2;

type ApiResult = Result<Response, ApiError>;

#[derive(Clone)]
pub struct ServerConfig {
    pub workers: usize,
    pub request_timeout: Duration,
    pub max_body_bytes: usize,
    pub max_json_response_bytes: usize,
    pub kraken_max_output_bytes: u64,
    pub simulation_limits: SimulationLimits,
    pub solver_threads: NonZeroUsize,
    pub auth_token: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            workers: std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
            request_timeout: Duration::from_secs(120),
            max_body_bytes: 16 * 1024 * 1024,
            max_json_response_bytes: 64 * 1024 * 1024,
            kraken_max_output_bytes: output::kraken::DEFAULT_MAX_OUTPUT_BYTES,
            simulation_limits: SimulationLimits::default(),
            solver_threads: NonZeroUsize::MIN,
            auth_token: None,
        }
    }
}

#[derive(Clone)]
struct AppState {
    config: Arc<ServerConfig>,
    request_slots: Arc<Semaphore>,
    worker_slots: Arc<Semaphore>,
    download_slots: Arc<Semaphore>,
    json_slots: Arc<Semaphore>,
}

impl AppState {
    fn new(config: ServerConfig) -> Self {
        Self {
            request_slots: Arc::new(Semaphore::new(config.workers)),
            worker_slots: Arc::new(Semaphore::new(config.workers)),
            download_slots: Arc::new(Semaphore::new(config.workers)),
            json_slots: Arc::new(Semaphore::new(config.workers)),
            config: Arc::new(config),
        }
    }
}

/// Builds the service, including public readiness and documentation routes.
/// # Panics
/// Panics for zero worker or byte limits or an empty configured token.
pub fn app(config: ServerConfig) -> Router {
    assert!(
        config.workers > 0
            && config.max_body_bytes > 0
            && config.max_json_response_bytes > 0
            && config.kraken_max_output_bytes > 0
    );
    assert!(
        config
            .auth_token
            .as_ref()
            .is_none_or(|token| !token.trim().is_empty())
    );
    router(AppState::new(config))
}

fn router(state: AppState) -> Router {
    let config = &state.config;
    let kraken_limit = usize::try_from(kraken::legacy::MAX_INPUT_BYTES).unwrap_or(usize::MAX);
    let bellhop = Router::new()
        .route("/v2/bellhop/validate", post(bellhop_validate))
        .route("/v2/bellhop/run", post(bellhop_run))
        .route("/v2/bellhop/arrivals", post(bellhop_arrivals))
        .route("/v2/bellhop/field", post(bellhop_field))
        .layer(DefaultBodyLimit::max(config.max_body_bytes));
    let kraken = Router::new()
        .route("/v2/kraken/validate", post(kraken_validate))
        .route("/v2/kraken/run", post(kraken_run))
        .route("/v2/kraken/modes", post(kraken_modes))
        .route("/v2/kraken/field", post(kraken_field))
        .layer(DefaultBodyLimit::max(
            config.max_body_bytes.min(kraken_limit),
        ));
    let api = bellhop
        .merge(kraken)
        .layer(middleware::from_fn_with_state(state.clone(), admit_request))
        .with_state(state);
    Router::new()
        .route("/healthz", get(healthz))
        .merge(api)
        .merge(SwaggerUi::new("/docs").url("/openapi.json", ApiDoc::openapi()))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(DefaultMakeSpan::new().level(tracing::Level::INFO))
                .on_response(DefaultOnResponse::new().level(tracing::Level::INFO)),
        )
}

#[derive(OpenApi)]
#[openapi(
    info(title = "Pelagic HTTP v2", description = "Post a self-contained JSON v2 case. KRAKENC uses /v2/kraken with kraken.solver set to krakenc. Use run for complete HDF5 results."),
    paths(healthz, bellhop_validate, bellhop_run, bellhop_arrivals, bellhop_field,
          kraken_validate, kraken_run, kraken_modes, kraken_field),
    components(schemas(
        // Referenced by the custom name-or-object schemas.
        bellhop::json::document::BoundaryDocument, bellhop::json::document::VolumeAttenuationDocument,
        kraken::json::BoundaryDocument, kraken::json::VolumeAttenuation
    )),
    modifiers(&SecurityAddon),
    tags((name = "service"), (name = "bellhop"), (name = "kraken"))
)]
pub struct ApiDoc;

struct SecurityAddon;
impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        if let Some(components) = openapi.components.as_mut() {
            components.add_security_scheme(
                "bearer_auth",
                SecurityScheme::Http(
                    HttpBuilder::new()
                        .scheme(HttpAuthScheme::Bearer)
                        .description(Some(
                            "Static bearer token when PELAGIC_SERVER_AUTH_TOKEN is configured",
                        ))
                        .build(),
                ),
            );
        }
    }
}

#[derive(Serialize, ToSchema)]
struct HealthResponse {
    status: &'static str,
}

#[utoipa::path(get, path = "/healthz", tag = "service",
    responses((status = 200, description = "Service is ready", body = HealthResponse)))]
async fn healthz() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

#[derive(Serialize, ToSchema)]
struct ValidationResponse {
    valid: bool,
    warnings: Vec<DiagnosticResponse>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum DiagnosticSeverity {
    Warning,
    Error,
}

#[derive(Serialize, ToSchema)]
struct DiagnosticSource {
    path: String,
    line: usize,
    column: usize,
}

#[derive(Serialize, ToSchema)]
struct DiagnosticResponse {
    severity: DiagnosticSeverity,
    code: &'static str,
    message: String,
    field: Option<String>,
    source: DiagnosticSource,
}

impl From<&bellhop::diagnostic::Diagnostic> for DiagnosticResponse {
    fn from(d: &bellhop::diagnostic::Diagnostic) -> Self {
        Self {
            severity: match d.severity {
                bellhop::diagnostic::Severity::Warning => DiagnosticSeverity::Warning,
                bellhop::diagnostic::Severity::Error => DiagnosticSeverity::Error,
            },
            code: d.code,
            message: d.message.clone(),
            field: d.field.clone(),
            source: DiagnosticSource {
                path: d.location.path.to_string_lossy().into_owned(),
                line: d.location.line,
                column: d.location.column,
            },
        }
    }
}

impl From<&kraken::Diagnostic> for DiagnosticResponse {
    fn from(d: &kraken::Diagnostic) -> Self {
        Self {
            severity: DiagnosticSeverity::Error,
            code: d.code,
            message: d.message.clone(),
            field: Some(d.field.clone()),
            source: DiagnosticSource {
                path: d.path.to_string_lossy().into_owned(),
                line: d.line,
                column: d.column,
            },
        }
    }
}

#[derive(Serialize, ToSchema)]
struct ErrorResponse {
    error: ApiError,
}

#[derive(Serialize, ToSchema)]
struct ApiError {
    #[serde(skip)]
    status: StatusCode,
    code: &'static str,
    message: String,
    diagnostics: Vec<DiagnosticResponse>,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            diagnostics: Vec::new(),
        }
    }

    fn with_diagnostics<'a, D>(mut self, diagnostics: &'a [D]) -> Self
    where
        DiagnosticResponse: From<&'a D>,
    {
        self.diagnostics = diagnostics.iter().map(DiagnosticResponse::from).collect();
        self
    }

    fn invalid(malformed: bool) -> Self {
        if malformed {
            Self::new(
                StatusCode::BAD_REQUEST,
                "malformed_json",
                "request body is not a valid JSON case",
            )
        } else {
            Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_case",
                "request body describes an invalid case",
            )
        }
    }

    fn simulation() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "simulation_failed",
            "the case could not be simulated",
        )
    }

    fn limit(message: &'static str) -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "resource_limit_exceeded",
            message,
        )
    }

    fn output(error: impl std::fmt::Display) -> Self {
        tracing::error!(%error, "failed to encode simulation output");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "output_failed",
            "unable to create the simulation result",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(ErrorResponse { error: self })).into_response()
    }
}

async fn read_json(request: Request) -> Result<Bytes, ApiError> {
    let media = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(str::trim);
    if !media.is_some_and(|m| m.eq_ignore_ascii_case(JSON_MEDIA_TYPE) || m.ends_with("+json")) {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Content-Type must be application/json",
        ));
    }
    Bytes::from_request(request, &())
        .await
        .map_err(|rejection| {
            ApiError::new(
                rejection.status(),
                if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    "body_too_large"
                } else {
                    "body_read_failed"
                },
                rejection.body_text(),
            )
        })
}

// One declaration per operation keeps its request, result and worker together.
macro_rules! endpoint {
    ($name:ident, $path:tt, $tag:tt, $input:ident, $output:ident, $media:tt, $handler:path $(, $slots:ident, $limit:tt)?) => {
        #[utoipa::path(post, path = $path, tag = $tag,
            request_body(content = $input, content_type = "application/json"),
            security((), ("bearer_auth" = [])),
            responses(
                (status = 200, description = "Success", body = $output, content_type = $media),
                (status = 400, description = "Malformed JSON case", body = ErrorResponse),
                (status = 401, description = "Bearer authentication failed", body = ErrorResponse),
                (status = 413, description = "Request body too large", body = ErrorResponse),
                (status = 415, description = "Request is not JSON", body = ErrorResponse),
                (status = 422, description = "Invalid case, unsupported operation or simulation failure", body = ErrorResponse),
                $((status = 429, description = $limit, body = ErrorResponse),)?
                (status = 500, description = "Worker or output failure", body = ErrorResponse),
                (status = 504, description = "Request timed out", body = ErrorResponse)
            ))]
        async fn $name(State(state): State<AppState>, request: Request) -> ApiResult {
            // Never occupy shared body or worker capacity while waiting for a slow reader.
            $(let $slots = acquire(&state.$slots).await?;)?
            let _request = acquire(&state.request_slots).await?;
            let bytes = read_json(request).await?;
            $handler(&state, bytes $(, $slots)?).await
        }
    };
}

endpoint!(
    bellhop_validate,
    "/v2/bellhop/validate",
    "bellhop",
    BellhopCaseDocument,
    ValidationResponse,
    "application/json",
    bh::validate
);
endpoint!(
    bellhop_run,
    "/v2/bellhop/run",
    "bellhop",
    BellhopCaseDocument,
    Hdf5Response,
    "application/x-hdf5",
    bh::run,
    download_slots,
    "Simulation limit exceeded"
);
endpoint!(
    bellhop_field,
    "/v2/bellhop/field",
    "bellhop",
    BellhopCaseDocument,
    BellhopFieldResponse,
    "application/json",
    bh::field,
    json_slots,
    "Simulation or JSON size limit exceeded"
);
endpoint!(
    bellhop_arrivals,
    "/v2/bellhop/arrivals",
    "bellhop",
    BellhopCaseDocument,
    BellhopArrivalsResponse,
    "application/json",
    bh::arrivals,
    json_slots,
    "Simulation or JSON size limit exceeded"
);
endpoint!(
    kraken_validate,
    "/v2/kraken/validate",
    "kraken",
    KrakenCaseDocument,
    ValidationResponse,
    "application/json",
    kr::validate
);
endpoint!(
    kraken_run,
    "/v2/kraken/run",
    "kraken",
    KrakenCaseDocument,
    Hdf5Response,
    "application/x-hdf5",
    kr::run,
    download_slots,
    "HDF5 size limit exceeded"
);
endpoint!(
    kraken_field,
    "/v2/kraken/field",
    "kraken",
    KrakenCaseDocument,
    KrakenFieldResponse,
    "application/json",
    kr::field,
    json_slots,
    "JSON size limit exceeded"
);
endpoint!(
    kraken_modes,
    "/v2/kraken/modes",
    "kraken",
    KrakenCaseDocument,
    KrakenModesResponse,
    "application/json",
    kr::modes,
    json_slots,
    "JSON size limit exceeded"
);

async fn acquire(slots: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ApiError> {
    slots.clone().acquire_owned().await.map_err(|_| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "worker_pool_failed",
            "worker pool closed",
        )
    })
}

struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn blocking_worker(
    state: &AppState,
    work: impl FnOnce(&ServerConfig, Arc<AtomicBool>) -> ApiResult + Send + 'static,
) -> ApiResult {
    let permit = acquire(&state.worker_slots).await?;
    let config = state.config.clone();
    let cancel = CancelOnDrop(Arc::new(AtomicBool::new(false)));
    let token = cancel.0.clone();
    // The async future owns cancellation; the blocking task owns admission even after a timeout.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work(&config, token)
    })
    .await
    .map_err(|error| {
        tracing::error!(%error, "blocking simulation task failed");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "execution_failed",
            "simulation worker failed",
        )
    })?
}

#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
struct Hdf5Response(Body);

impl IntoResponse for Hdf5Response {
    fn into_response(self) -> Response {
        ([(CONTENT_TYPE, HDF5_MEDIA_TYPE)], self.0).into_response()
    }
}

struct Download {
    file: std::fs::File,
    _directory: tempfile::TempDir,
    _permit: OwnedSemaphorePermit,
}

fn download(
    permit: OwnedSemaphorePermit,
    disposition: &'static str,
    write: impl FnOnce(&Path) -> Result<(), ApiError>,
) -> ApiResult {
    let mut builder = tempfile::Builder::new();
    builder.prefix("pelagic-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let directory = builder.tempdir().map_err(ApiError::output)?;
    let path = directory.path().join("result.h5");
    write(&path)?;
    let file = std::fs::File::open(path).map_err(ApiError::output)?;
    let length = file.metadata().map_err(ApiError::output)?.len();
    let download = Download {
        file,
        _directory: directory,
        _permit: permit,
    };
    // A dropped body, even during a read, releases the file before its directory and permit.
    let stream = futures_util::stream::try_unfold(download, |mut download| async move {
        tokio::task::spawn_blocking(move || {
            let mut bytes = vec![0; 64 * 1024];
            let n = download.file.read(&mut bytes)?;
            bytes.truncate(n);
            Ok::<_, io::Error>((n != 0).then_some((bytes, download)))
        })
        .await?
    });
    Ok((
        [
            (CONTENT_DISPOSITION, disposition),
            (CONTENT_LENGTH, &length.to_string()),
        ],
        Hdf5Response(Body::from_stream(stream)),
    )
        .into_response())
}

async fn admit_request(State(state): State<AppState>, request: Request, next: Next) -> ApiResult {
    if let Some(expected) = state.config.auth_token.as_deref() {
        let token = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        if token != Some(expected) {
            return Ok((
                [(WWW_AUTHENTICATE, "Bearer")],
                ApiError::new(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "a valid bearer token is required",
                ),
            )
                .into_response());
        }
    }
    tokio::time::timeout(state.config.request_timeout, next.run(request))
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "request_timeout",
                "the request exceeded the server timeout",
            )
        })
}
