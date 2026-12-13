mod schema;

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use futures_util::FutureExt;
use hdf5::types::VarLenUnicode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use super::{AppState, HDF5_MEDIA_TYPE, ServerConfig, app, blocking_worker, router};
use schema::{assert_published, conforms, published_openapi};

const BH: &str = include_str!("../../../examples/cases/bellhop/field-g/field-g.json");
const KR: &str = include_str!("../../../examples/cases/kraken/pekeris/pekeris.json");
const VALIDATE: &str = "/v2/bellhop/validate";
const RUN: &str = "/v2/bellhop/run";
const ARRIVALS: &str = "/v2/bellhop/arrivals";
const FIELD: &str = "/v2/bellhop/field";
const K_VALIDATE: &str = "/v2/kraken/validate";
const K_RUN: &str = "/v2/kraken/run";
const K_FIELD: &str = "/v2/kraken/field";
const MODES: &str = "/v2/kraken/modes";
const ROUTES: [&str; 8] = [
    VALIDATE, RUN, ARRIVALS, FIELD, K_VALIDATE, K_RUN, K_FIELD, MODES,
];

fn post(path: &str, body: impl Into<Body>) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.into())
        .unwrap()
}

fn configured(change: impl FnOnce(&mut ServerConfig)) -> Router {
    let mut config = ServerConfig::default();
    change(&mut config);
    app(config)
}

async fn send(service: &Router, path: &str, case: impl Into<Body>, status: u16) -> Bytes {
    let response = service.clone().oneshot(post(path, case)).await.unwrap();
    let actual = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        actual,
        status,
        "{path} {actual}: {}",
        String::from_utf8_lossy(&bytes[..bytes.len().min(500)])
    );
    bytes
}

async fn body(service: &Router, path: &str, case: impl Into<Body>, status: u16) -> Value {
    serde_json::from_slice(&send(service, path, case, status).await).unwrap()
}

fn bellhop(run: &str) -> Value {
    let mut case: Value = serde_json::from_str(BH).unwrap();
    case["bellhop"]["run"] = json!(run);
    case
}

fn kraken(frequencies: Value) -> Value {
    let mut case: Value = serde_json::from_str(KR).unwrap();
    case["frequency"] = frequencies;
    case
}

#[tokio::test]
async fn openapi_covers_every_case_and_keeps_the_two_inputs_distinct() {
    let openapi = published_openapi().await;
    let schemas = &openapi["components"]["schemas"];
    let service = app(ServerConfig::default());
    for (model, path, name, other) in [
        ("bellhop", VALIDATE, "BellhopCaseDocument", KR),
        ("kraken", K_VALIDATE, "KrakenCaseDocument", BH),
    ] {
        let schema = &schemas[name];
        let cases = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/cases")
            .join(model);
        let mut count = 0;
        let files = std::fs::read_dir(cases)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|folder| folder.is_dir())
            .flat_map(|folder| std::fs::read_dir(folder).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|file| file.extension().is_some_and(|ext| ext == "json"));
        for file in files {
            let bytes = std::fs::read(&file).unwrap();
            let case: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(conforms(&case, schema, &openapi), "{}", file.display());
            let response = service.clone().oneshot(post(path, bytes)).await.unwrap();
            assert_eq!(response.status(), 200, "{}", file.display());
            assert_published(&openapi, "post", path, response).await;
            count += 1;
        }
        assert!(count >= 12);
        assert!(!conforms(
            &serde_json::from_str(other).unwrap(),
            schema,
            &openapi
        ));
    }
    for (mut case, name) in [
        (bellhop("coherent"), "BellhopCaseDocument"),
        (kraken(json!(50)), "KrakenCaseDocument"),
    ] {
        case["attenuation"] = json!({"volume":"thorp"});
        assert!(conforms(&case, &schemas[name], &openapi));
        case["surface"] = json!("sand");
        assert!(!conforms(&case, &schemas[name], &openapi));
    }
    let mut profile = kraken(json!([50, 75]));
    profile["profiles"] = json!([{"range":500,"bottom":"rigid","kraken":{"mesh_frequency":null}}]);
    profile["kraken"]["propagation"] = json!("adiabatic");
    assert!(conforms(&profile, &schemas["KrakenCaseDocument"], &openapi));
    let automatic = json!({"from":1,"to":3});
    assert!(conforms(&automatic, &schemas["BellhopGrid"], &openapi));
    assert!(!conforms(&automatic, &schemas["KrakenGrid"], &openapi));
}

#[tokio::test]
async fn openapi_rejects_unknown_grid_keys_and_out_of_bounds_counts() {
    let spec = published_openapi().await;
    let service = app(ServerConfig::default());
    for (mut case, name, path) in [
        (bellhop("coherent"), "BellhopCaseDocument", VALIDATE),
        (kraken(json!(50)), "KrakenCaseDocument", K_VALIDATE),
    ] {
        for (grid, status) in [
            (json!({"from":500,"to":1000,"count":2,"step":500}), 400),
            (json!({"from":500,"to":1000,"count":0}), 422),
            (json!({"from":500,"to":1000,"count":1_000_001}), 422),
        ] {
            case["receivers"]["range"] = grid;
            assert!(
                !conforms(&case, &spec["components"]["schemas"][name], &spec),
                "{name}: {case}"
            );
            send(&service, path, case.to_string(), status).await;
        }
    }
}

#[tokio::test]
async fn openapi_preserves_fixed_array_lengths() {
    let spec = published_openapi().await;
    let schemas = &spec["components"]["schemas"];
    for name in ["KrakenOptions", "KrakenProfileOptions"] {
        let schema = &schemas[name]["properties"]["phase_speed"];
        for len in 1..=3 {
            assert_eq!(
                conforms(&json!(vec![1500; len]), schema, &spec),
                len == 2,
                "{name}"
            );
        }
    }
    for name in ["BellhopSource", "KrakenSource"] {
        let pattern = &schemas[name]["properties"]["pattern"];
        assert!(conforms(&json!(null), pattern, &spec));
        assert!(conforms(&json!([[1, 2], [3, 4]]), pattern, &spec));
        assert!(!conforms(&json!([[1], [3, 4]]), pattern, &spec));
    }
    for name in ["BellhopFieldResponse", "BellhopArrivalsResponse"] {
        let schema = &schemas[name]["properties"]["frequencies"];
        assert_eq!(schema["minItems"], 1);
        assert_eq!(schema["maxItems"], 1);
    }
}

#[tokio::test]
async fn every_published_route_and_status_matches_the_wire() {
    let spec = published_openapi().await;
    let normal = app(ServerConfig::default());
    let protected = configured(|c| c.auth_token = Some("secret".into()));
    let tiny = configured(|c| c.max_body_bytes = 5);
    let limited = configured(|c| {
        c.max_json_response_bytes = 8;
        c.simulation_limits.max_rays = 1;
        c.kraken_max_output_bytes = 1;
    });
    let pending = configured(|c| c.request_timeout = Duration::ZERO);
    let closed = AppState::new(ServerConfig::default());
    closed.worker_slots.close();
    let closed = router(closed);
    let health = protected
        .clone()
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        assert_published(&spec, "get", "/healthz", health).await.1,
        json!({"status":"ok"})
    );
    assert_eq!(spec["paths"].as_object().unwrap().len(), ROUTES.len() + 1);
    assert_eq!(
        spec["components"]["schemas"]["Hdf5Response"]["format"],
        "binary"
    );
    let arrivals = bellhop("arrivals").to_string();
    for path in ROUTES {
        let op = &spec["paths"][path]["post"];
        assert_eq!(
            op["operationId"],
            path.trim_start_matches("/v2/").replace('/', "_")
        );
        let bh = path.starts_with("/v2/bellhop/");
        let schema_name = if bh {
            "BellhopCaseDocument"
        } else {
            "KrakenCaseDocument"
        };
        assert_eq!(
            op["requestBody"]["content"]["application/json"]["schema"]["$ref"],
            format!("#/components/schemas/{schema_name}")
        );
        let own = if path == ARRIVALS {
            arrivals.clone()
        } else if bh {
            BH.into()
        } else {
            KR.into()
        };
        let stalled =
            Body::from_stream(futures_util::stream::pending::<Result<Bytes, std::io::Error>>());
        let mut requests = vec![
            (&normal, 200, post(path, own.clone())),
            (&normal, 400, post(path, "{")),
            (&protected, 401, post(path, "{")),
            (&tiny, 413, post(path, own.clone())),
            (
                &normal,
                415,
                Request::post(path).body(Body::empty()).unwrap(),
            ),
            (&normal, 422, post(path, if bh { KR } else { BH })),
            (&closed, 500, post(path, own.clone())),
            (&pending, 504, post(path, stalled)),
        ];
        if !path.ends_with("/validate") {
            requests.push((&limited, 429, post(path, own)));
        }
        let mut seen = BTreeSet::new();
        for (service, expected, req) in requests {
            let response = service.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), expected, "{path}");
            if expected == 401 {
                assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
            }
            let (status, data) = assert_published(&spec, "post", path, response).await;
            if expected == 422 {
                let d = &data["error"]["diagnostics"][0];
                assert_eq!(d["code"], if bh { "BH0202" } else { "KR0202" });
                assert_eq!(d["source"]["path"], "request.json");
                assert!(d.get("location").is_none());
            }
            seen.insert(status.as_str().to_owned());
        }
        assert_eq!(
            seen,
            op["responses"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        );
    }
}

#[tokio::test]
async fn removed_and_unsupported_paths_are_not_aliases() {
    let service = app(ServerConfig::default());
    for path in [
        "/v1/validate",
        "/v1/run",
        "/v1/field",
        "/v1/arrivals",
        "/v2/kraken/arrivals",
        "/v2/bellhop/modes",
        "/v2/krakenc/run",
    ] {
        send(&service, path, BH, 404).await;
    }
}

#[tokio::test]
async fn warning_diagnostics_and_authenticated_validation() {
    let service = configured(|c| c.auth_token = Some("secret".to_owned()));
    for (path, data) in [(VALIDATE, BH), (K_VALIDATE, KR)] {
        let mut request = post(path, data);
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
        let response = service.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), 200);
        let value: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(value["valid"], true);
        if path == VALIDATE {
            let warning = &value["warnings"][0];
            assert_eq!(warning["code"], "BH1003");
            assert_eq!(warning["source"]["path"], "request.json");
        } else {
            assert_eq!(value["warnings"], json!([]));
        }
    }
}

#[tokio::test]
async fn input_and_size_limits_have_distinct_errors() {
    let service = app(ServerConfig::default());
    let mut invalid = bellhop("coherent");
    invalid["bellhop"]["angles"] = json!([]);
    for (route, case, code) in [
        (VALIDATE, invalid, "BH0201"),
        (K_VALIDATE, kraken(json!([])), "KR0201"),
    ] {
        let result = body(&service, route, case.to_string(), 422).await;
        assert_eq!(result["error"]["diagnostics"][0]["code"], code);
    }
    for path in [VALIDATE, K_VALIDATE] {
        let result = body(&service, path, vec![0xff], 400).await;
        assert_eq!(result["error"]["code"], "malformed_json");
    }
    let mut padded = KR.as_bytes().to_vec();
    padded.resize(1 << 20, b' ');
    send(&service, K_VALIDATE, padded.clone(), 200).await;
    padded.push(b' ');
    assert_eq!(
        body(&service, K_VALIDATE, padded, 413).await["error"]["code"],
        "body_too_large"
    );
    let mut padded = BH.as_bytes().to_vec();
    padded.resize((1 << 20) + 1, b' ');
    send(&service, VALIDATE, padded, 200).await;
    for (path, case) in [(FIELD, BH), (K_FIELD, KR), (MODES, KR)] {
        let expected = send(&service, path, case, 200).await;
        let exact = configured(|c| c.max_json_response_bytes = expected.len());
        assert_eq!(send(&exact, path, case, 200).await, expected);
        let small = configured(|c| c.max_json_response_bytes = expected.len() - 1);
        assert_eq!(
            body(&small, path, case, 429).await["error"]["code"],
            "resource_limit_exceeded"
        );
    }
}

#[tokio::test]
async fn kraken_limits_expanded_title_bytes_even_on_validate() {
    let service = app(ServerConfig::default());
    let mut case = kraken(json!(vec![50; 100]));
    case["kraken"]["propagation"] = json!("adiabatic");
    case["title"] = json!("海".repeat(7500));
    // (22,500 + 22,500 inherited + 5,000 overridden) bytes × 100 frequencies.
    case["profiles"] = json!([{"range":500}, {"range":1000,"title":"x".repeat(5000)}]);
    send(&service, K_VALIDATE, case.to_string(), 200).await;
    case["profiles"][1]["title"] = json!("x".repeat(5001));
    let error = body(&service, K_VALIDATE, case.to_string(), 422).await;
    assert_eq!(error["error"]["code"], "invalid_case");
    let diagnostic = &error["error"]["diagnostics"][0];
    assert_eq!(diagnostic["code"], "KR0201");
    assert_eq!(diagnostic["field"], "profiles[1].title");
}

#[tokio::test]
async fn receiver_cell_budget_covers_every_source_but_not_ray_traces() {
    let service = configured(|c| c.simulation_limits.max_field_cells = 33);
    for (kind, path) in [
        ("arrivals", ARRIVALS),
        ("arrivals", RUN),
        ("eigenrays", RUN),
    ] {
        let mut input = bellhop(kind);
        input["source"]["depth"] = json!([45, 50]);
        let error = body(&service, path, input.to_string(), 429).await;
        assert_eq!(error["error"]["diagnostics"][0]["code"], "BH0303");
    }
    send(&service, ARRIVALS, bellhop("arrivals").to_string(), 200).await;
    let mut rays = bellhop("rays");
    rays["bellhop"].as_object_mut().unwrap().remove("beam");
    rays["source"]["depth"] = json!([45, 50]);
    send(&service, RUN, rays.to_string(), 200).await;
}

#[tokio::test]
async fn bellhop_fields_match_both_grids_and_all_run_kinds() {
    let service = app(ServerConfig::default());
    let spec = published_openapi().await;
    for run in ["coherent", "semi_coherent", "incoherent"] {
        for irregular in [false, true] {
            let mut input = bellhop(run);
            input["source"]["depth"] = json!([45, 50]);
            input["receivers"] = if irregular {
                json!({"grid":"irregular","depth":[40,50,60],"range":[500,750,1000]})
            } else {
                json!({"depth":[40,60],"range":[500,750,1000]})
            };
            let case = bellhop::json::load_case_document(input.to_string().as_bytes())
                .unwrap()
                .value;
            let result = bellhop::solver::run(&case, super::SimulationLimits::default()).unwrap();
            let response = service
                .clone()
                .oneshot(post(FIELD, input.to_string()))
                .await
                .unwrap();
            let (status, value) = assert_published(&spec, "post", FIELD, response).await;
            assert_eq!(status, 200);
            assert_eq!(value["schema_version"], 2);
            let block = &value["frequencies"][0];
            assert_eq!(block["run_kind"], run);
            let field = &block["field"];
            assert_eq!(field["source_depth_m"], json!([45.0, 50.0]));
            assert_eq!(
                field["grid"],
                if irregular {
                    "irregular"
                } else {
                    "rectilinear"
                }
            );
            for (s, source) in result.field_sources.iter().enumerate() {
                for (i, sample) in source.samples.iter().enumerate() {
                    let (d, r) = if irregular { (i, i) } else { (i % 2, i / 2) };
                    assert_eq!(field["receiver_depth_m"][d], sample.depth_m);
                    assert_eq!(field["receiver_range_m"][r], sample.range_m);
                    for (key, expected) in [
                        ("pressure_real", sample.pressure.re),
                        ("pressure_imaginary", sample.pressure.im),
                    ] {
                        let row = &field[key][s];
                        let actual = if irregular { &row[r] } else { &row[d][r] };
                        assert_eq!(
                            serde_json::from_value::<f32>(actual.clone())
                                .unwrap()
                                .to_bits(),
                            expected.to_bits()
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn arrivals_keep_receivers_and_reject_incompatible_runs() {
    let service = app(ServerConfig::default());
    let input = bellhop("arrivals").to_string();
    let output = body(&service, ARRIVALS, input.clone(), 200).await;
    let block = &output["frequencies"][0];
    assert_eq!(block["run_kind"], "arrivals");
    let receivers = block["sources"][0]["receivers"].as_array().unwrap();
    assert_eq!(receivers.len(), 33);
    assert!(
        receivers
            .iter()
            .any(|r| r["arrivals"][0]["travel_time_s"].is_number())
    );
    for (route, case) in [(FIELD, input.clone()), (ARRIVALS, BH.to_owned())] {
        let error = body(&service, route, case, 422).await;
        assert_eq!(error["error"]["code"], "unsupported_run_kind");
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("bellhop.run")
        );
    }
    let limited = configured(|c| c.simulation_limits.max_total_arrivals = 1);
    let error = body(&limited, ARRIVALS, input, 429).await;
    assert_eq!(error["error"]["diagnostics"][0]["code"], "BH0303");
}

#[tokio::test]
async fn invalid_json_results_never_turn_into_null() {
    let mut case: Value = serde_json::from_str(include_str!(
        "../../../examples/cases/bellhop/beam-pattern/beam-pattern.json"
    ))
    .unwrap();
    case["bellhop"]["run"] = json!("arrivals");
    let error = body(
        &app(ServerConfig::default()),
        ARRIVALS,
        case.to_string(),
        500,
    )
    .await;
    assert_eq!(error["error"]["code"], "output_failed");
    let state = AppState::new(ServerConfig {
        workers: 1,
        ..ServerConfig::default()
    });
    let permit = || state.json_slots.clone().try_acquire_owned().unwrap();
    for value in [f32::INFINITY, f32::NAN] {
        let error = super::json::response(&[[value]], 1024, permit()).unwrap_err();
        assert_eq!(error.code, "output_failed");
    }
    assert!(super::json::response(&[f64::NEG_INFINITY], 1024, permit()).is_err());
}

fn attr(loc: &hdf5::Location, name: &str) -> String {
    loc.attr(name)
        .unwrap()
        .read_scalar::<VarLenUnicode>()
        .unwrap()
        .to_string()
}

async fn hdf5(service: &Router, path: &str, input: &str) -> (tempfile::TempDir, hdf5::File) {
    let model = if path == RUN { "bellhop" } else { "kraken" };
    let response = service
        .clone()
        .oneshot(post(path, input.to_owned()))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()[header::CONTENT_TYPE], HDF5_MEDIA_TYPE);
    assert_eq!(
        response.headers()[header::CONTENT_DISPOSITION],
        format!("attachment; filename=\"{model}-result.h5\"")
    );
    let len = response.headers()[header::CONTENT_LENGTH]
        .to_str()
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(len, bytes.len());
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("response.h5");
    std::fs::write(&output, bytes).unwrap();
    let file = hdf5::File::open(output).unwrap();
    let hash = format!("{:x}", Sha256::digest(input.as_bytes()));
    if path == RUN {
        assert_eq!(
            file.attr("schema_version")
                .unwrap()
                .read_scalar::<u32>()
                .unwrap(),
            3
        );
        assert_eq!(attr(&file, "input_filename"), "request.json");
        assert_eq!(attr(&file, "input_sha256"), hash);
    } else {
        let source = file.group("inputs/json").unwrap();
        assert_eq!(attr(&source, "filename"), "request.json");
        assert_eq!(attr(&source, "sha256"), hash);
    }
    (dir, file)
}

#[tokio::test]
async fn kraken_projections_keep_the_cross_frequency_search_bound() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../kraken/tests/fixtures/FiniteElasticPower.env");
    let input = kraken::input::load(&path, None, None).unwrap();
    let mut case = input.document().unwrap();
    let service = app(ServerConfig::default());
    // The 50 Hz block narrows the next search. A fresh 62.5 Hz solve finds seven modes.
    let sequence = serde_json::to_string(&case).unwrap();
    case.frequency = kraken::json::Grid::Values(vec![62.5]);
    let single = serde_json::to_string(&case).unwrap();
    for (json, index, expected) in [(sequence, 2, 6), (single, 0, 7)] {
        let modes = body(&service, MODES, json.clone(), 200).await;
        let speeds = &modes["frequencies"][index]["profiles"][0]["modes"]["phase_speed_mps"];
        assert_eq!(speeds.as_array().unwrap().len(), expected);
        let (_dir, file) = hdf5(&service, K_RUN, &json).await;
        let dataset = file
            .dataset(&format!("frequencies/{index}/modes/phase_speed_mps"))
            .unwrap();
        assert_eq!(dataset.size(), expected);
    }
}

fn assert_modes(modes: &Value, group: &hdf5::Group) {
    for key in group.member_names().unwrap() {
        let ds = group.dataset(&key).unwrap();
        let actual = &modes[&key];
        let values: Vec<f64> = if key.starts_with("eigenfunction") {
            let rows: Vec<Vec<f64>> = serde_json::from_value(actual.clone()).unwrap();
            let shape = ds.shape();
            assert_eq!(rows.len(), shape[0]);
            assert!(rows.iter().all(|row| row.len() == shape[1]));
            rows.concat()
        } else {
            serde_json::from_value(actual.clone()).unwrap()
        };
        assert_eq!(values, ds.read_raw::<f64>().unwrap(), "{key}");
    }
}

#[tokio::test]
async fn kraken_blocks_hold_all_modes_but_one_field_per_frequency() {
    let service = app(ServerConfig::default());
    let mut case = kraken(json!([100, 50, 100]));
    case["kraken"]["mode_limit"] = json!(1);
    case["source"]["depth"] = json!([25, 75]);
    case["receivers"]["range"] = json!([500, 1000]);
    case["receivers"]["offset"] = json!([0, 1, 2]);
    let input = format!("  {case}\n");
    let (_dir, file) = hdf5(&service, K_RUN, &input).await;
    assert_eq!(attr(&file, "schema_name"), "kraken");
    assert_eq!(
        file.attr("schema_version")
            .unwrap()
            .read_scalar::<u32>()
            .unwrap(),
        1
    );
    let modes = body(&service, MODES, input.clone(), 200).await;
    let fields = body(&service, K_FIELD, input.clone(), 200).await;
    let parallel = configured(|c| c.solver_threads = NonZeroUsize::new(3).unwrap());
    assert_eq!(
        send(&parallel, FIELD, BH, 200).await,
        send(&service, FIELD, BH, 200).await
    );
    for (route, output) in [(MODES, &modes), (K_FIELD, &fields)] {
        assert_eq!(output["schema_version"], 2);
        assert_eq!(output["solver"], "kraken");
        assert_eq!(output["frequencies"].as_array().unwrap().len(), 3);
        assert_eq!(&body(&parallel, route, input.clone(), 200).await, output);
    }
    for (i, count) in [6, 3, 6].into_iter().enumerate() {
        let block = file.group(&format!("frequencies/{i}")).unwrap();
        let profile = &modes["frequencies"][i]["profiles"][0];
        assert_eq!(profile["range_m"], 0.0);
        assert_eq!(
            profile["modes"]["phase_speed_mps"]
                .as_array()
                .unwrap()
                .len(),
            count
        );
        assert_modes(&profile["modes"], &block.group("modes").unwrap());
        let frequency = &fields["frequencies"][i];
        assert_eq!(frequency["frequency_hz"], [100.0, 50.0, 100.0][i]);
        let field = &frequency["field"];
        assert_eq!(field["receiver_offset_m"], json!([0.0, 1.0, 2.0]));
        for key in ["pressure_real", "pressure_imaginary"] {
            let values: Vec<Vec<Vec<f32>>> = serde_json::from_value(field[key].clone()).unwrap();
            assert_eq!(
                (values.len(), values[0].len(), values[0][0].len()),
                (2, 3, 2)
            );
            assert_eq!(
                values.concat().concat(),
                block
                    .dataset(&format!("field/{key}"))
                    .unwrap()
                    .read_raw::<f32>()
                    .unwrap()
            );
        }
    }
}

#[tokio::test]
async fn multi_profile_and_complex_cases_do_not_lose_axes() {
    let service = app(ServerConfig::default());
    let spec = published_openapi().await;
    let mut case = kraken(json!(50));
    case["kraken"]["propagation"] = json!("adiabatic");
    case["profiles"] =
        json!([{"range":1000,"title":"second","kraken":{"mode_depths":[0,25,50,75,99,100]}}]);
    let mut leaky: Value = serde_json::from_str(include_str!(
        "../../../examples/cases/kraken/leaky-modes/leaky-modes.json"
    ))
    .unwrap();
    leaky["receivers"] = json!({"range":500,"depth":50});
    for (input, count, solver) in [(case, 2, "kraken"), (leaky, 1, "krakenc")] {
        for route in [K_FIELD, MODES] {
            let response = service
                .clone()
                .oneshot(post(route, input.to_string()))
                .await
                .unwrap();
            let (status, output) = assert_published(&spec, "post", route, response).await;
            assert_eq!(status, 200, "{output}");
            assert_eq!(output["solver"], solver);
            let block = &output["frequencies"][0];
            if route == K_FIELD {
                assert!(block["field"]["pressure_real"][0][0][0].is_number());
                assert!(block.get("profiles").is_none());
            } else {
                let profiles = block["profiles"].as_array().unwrap();
                assert_eq!(profiles.len(), count);
                let (_dir, file) = hdf5(&service, K_RUN, &input.to_string()).await;
                for (i, profile) in profiles.iter().enumerate() {
                    let path = if count == 1 {
                        "frequencies/0/modes".to_owned()
                    } else {
                        format!("frequencies/0/profiles/{i}/modes")
                    };
                    assert_modes(&profile["modes"], &file.group(&path).unwrap());
                }
                if count == 2 {
                    assert_eq!(profiles[1]["title"], "second");
                    assert_eq!(profiles[1]["range_m"], 1000.0);
                } else {
                    assert!(
                        profiles[0]["modes"]["horizontal_wavenumber_imaginary"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|v| v.as_f64().unwrap() != 0.0)
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn failed_later_blocks_have_no_successful_prefix_and_release_slots() {
    let service = configured(|c| c.workers = 1);
    let case = kraken(json!([50, 5, 100])).to_string();
    for route in [MODES, K_FIELD, K_RUN] {
        let data = body(&service, route, case.clone(), 422).await;
        let d = &data["error"]["diagnostics"][0];
        assert_eq!(d["code"], "KR0301");
        assert_eq!(d["field"], "frequencies[1].phase_speed_limits");
        assert!(data.get("frequencies").is_none());
    }
    for maximum in [71, 4096] {
        let small = configured(|c| c.kraken_max_output_bytes = maximum);
        assert_eq!(
            body(&small, K_RUN, KR, 429).await["error"]["code"],
            "resource_limit_exceeded"
        );
        hdf5(&small, RUN, BH).await;
    }
    // The flushed file may be larger than the download before HDF5 releases free space.
    let size = send(&service, K_RUN, KR, 200).await.len() as u64;
    let small = configured(|c| c.kraken_max_output_bytes = size - 1);
    send(&small, K_RUN, KR, 429).await;
}

#[tokio::test]
async fn private_files_follow_the_download_lifetime() {
    let state = AppState::new(ServerConfig::default());
    for (fail, consume) in [(true, false), (false, false), (false, true)] {
        let mut directory = None;
        let permit = state.download_slots.clone().acquire_owned().await.unwrap();
        let response = super::download(permit, "attachment", |path| {
            directory = path.parent().map(Path::to_owned);
            std::fs::write(path, vec![17; 131_073]).unwrap();
            if fail {
                return Err(super::ApiError::output("write failed"));
            }
            Ok(())
        });
        let directory = directory.unwrap();
        if fail {
            assert!(response.is_err());
        } else {
            assert!(directory.is_dir());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    directory.metadata().unwrap().permissions().mode() & 0o077,
                    0
                );
            }
            let stream = response
                .unwrap_or_else(|e| panic!("{}", e.message))
                .into_body();
            if consume {
                let bytes = to_bytes(stream, usize::MAX).await.unwrap();
                assert_eq!(bytes, vec![17; 131_073]);
            } else {
                drop(stream);
            }
        }
        assert!(!directory.exists());
    }
}

#[tokio::test]
async fn dropped_request_signals_cancellation_without_releasing_worker_early() {
    let state = AppState::new(ServerConfig {
        workers: 1,
        ..ServerConfig::default()
    });
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let request_state = state.clone();
    let request = tokio::spawn(async move {
        blocking_worker(&request_state, move |_, token| {
            started.send(token).unwrap();
            wait.recv().unwrap();
            Ok(StatusCode::OK.into_response())
        })
        .await
    });
    let token = ready.await.unwrap();
    request.abort();
    assert!(request.await.is_err());
    assert!(token.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(state.worker_slots.available_permits(), 0);
    release.send(()).unwrap();
    drop(state.worker_slots.clone().acquire_owned().await.unwrap());
    let error = blocking_worker(&state, |_, _| panic!("worker failure"))
        .await
        .unwrap_err();
    assert_eq!(error.code, "execution_failed");
    assert_eq!(state.worker_slots.available_permits(), 1);
}

#[tokio::test]
async fn worker_and_download_limits_are_shared_and_independent() {
    let mut state = AppState::new(ServerConfig {
        workers: 1,
        ..ServerConfig::default()
    });
    let service = router(state.clone());
    // The two routers share permits. Only deliberately blocked requests have a zero deadline.
    std::sync::Arc::make_mut(&mut state.config).request_timeout = Duration::ZERO;
    let waiting = router(state.clone());
    let permit = state.request_slots.clone().acquire_owned().await.unwrap();
    send(&waiting, K_VALIDATE, KR, 504).await;
    drop(permit);
    let permit = state.worker_slots.clone().acquire_owned().await.unwrap();
    for path in [VALIDATE, K_VALIDATE] {
        assert_eq!(
            body(&waiting, path, "{", 504).await["error"]["code"],
            "request_timeout"
        );
    }
    drop(permit);
    let download = service.clone().oneshot(post(K_RUN, KR)).await.unwrap();
    assert_eq!(download.status(), 200);
    assert_eq!(state.download_slots.available_permits(), 0);
    send(&waiting, RUN, BH, 504).await;
    let mut queued = std::pin::pin!(service.clone().oneshot(post(RUN, BH)));
    assert!(queued.as_mut().now_or_never().is_none());
    assert_eq!(state.request_slots.available_permits(), 1);
    send(&service, VALIDATE, BH, 200).await;
    send(&service, FIELD, BH, 200).await;
    drop(download);
    assert_eq!(queued.await.unwrap().status(), 200);
    assert_eq!(state.download_slots.available_permits(), 1);
}

#[tokio::test]
async fn json_slots_follow_the_bytes_not_the_worker_or_response_body() {
    let state = AppState::new(ServerConfig {
        workers: 1,
        ..ServerConfig::default()
    });
    let service = router(state.clone());
    let held = send(&service, MODES, KR, 200).await;
    let mut queued = std::pin::pin!(service.clone().oneshot(post(FIELD, BH)));
    assert!(queued.as_mut().now_or_never().is_none());
    assert_eq!(state.request_slots.available_permits(), 1);
    assert_eq!(state.worker_slots.available_permits(), 1);
    send(&service, VALIDATE, BH, 200).await;
    send(&service, K_RUN, KR, 200).await;
    drop(held);
    assert_eq!(queued.await.unwrap().status(), 200);
    send(&service, K_FIELD, KR, 200).await;
}
