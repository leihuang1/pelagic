use crate::{ServerConfig, app};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::Value;
use tower::ServiceExt;

/// Requests follow the published schema; responses must also have no unpublished fields.
pub(super) fn conforms(value: &Value, schema: &Value, root: &Value) -> bool {
    check(value, schema, root, false)
}

fn check(value: &Value, schema: &Value, root: &Value, response: bool) -> bool {
    let matches = |v: &Value, s: &Value| check(v, s, root, response);
    let object = match schema {
        Value::Bool(accepts) => return *accepts,
        Value::Object(object) => object,
        other => panic!("unsupported schema {other}"),
    };
    // A keyword this check does not apply would let any value pass. The
    // last three only annotate, as `format` does by default in JSON Schema.
    let keywords = "$ref oneOf anyOf allOf enum type minimum maximum properties \
                    required items minItems maxItems description example format";
    for (keyword, argument) in object {
        assert!(
            keywords.split(' ').any(|known| known == keyword)
                || (keyword == "additionalProperties" && argument.is_boolean()),
            "unsupported schema keyword {keyword}"
        );
    }
    if let Some(reference) = schema["$ref"].as_str() {
        let name = reference.strip_prefix("#/components/schemas/").unwrap();
        let target = &root["components"]["schemas"][name];
        assert!(target.is_object(), "unregistered component {name}");
        if !matches(value, target) {
            return false;
        }
    }
    if let Some(options) = schema["oneOf"].as_array()
        && options.iter().filter(|o| matches(value, o)).count() != 1
    {
        return false;
    }
    if let Some(options) = schema["anyOf"].as_array()
        && !options.iter().any(|o| matches(value, o))
    {
        return false;
    }
    if let Some(options) = schema["allOf"].as_array()
        && !options.iter().all(|o| matches(value, o))
    {
        return false;
    }
    if let Some(allowed) = schema["enum"].as_array()
        && !allowed.contains(value)
    {
        return false;
    }
    let types: Vec<&str> = match &schema["type"] {
        Value::String(name) => vec![name],
        Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if !types.is_empty()
        && !types.iter().any(|name| match *name {
            "null" => value.is_null(),
            "boolean" => value.is_boolean(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.is_i64() || value.is_u64(),
            "array" => value.is_array(),
            "object" => value.is_object(),
            other => panic!("unexpected schema type {other}"),
        })
    {
        return false;
    }
    if let Some(number) = value.as_f64()
        && (schema["minimum"]
            .as_f64()
            .is_some_and(|minimum| number < minimum)
            || schema["maximum"]
                .as_f64()
                .is_some_and(|maximum| number > maximum))
    {
        return false;
    }
    if let Value::Object(object) = value {
        let properties = schema["properties"].as_object();
        let closed = (response && properties.is_some()) || schema["additionalProperties"] == false;
        let required = schema["required"].as_array().into_iter().flatten();
        if required
            .filter_map(Value::as_str)
            .any(|key| !object.contains_key(key))
        {
            return false;
        }
        for (key, item) in object {
            match properties.and_then(|properties| properties.get(key)) {
                Some(property) if !matches(item, property) => return false,
                None if closed => return false,
                _ => {}
            }
        }
    }
    if let Value::Array(items) = value {
        let len = items.len() as u64;
        return len >= schema["minItems"].as_u64().unwrap_or(0)
            && len <= schema["maxItems"].as_u64().unwrap_or(u64::MAX)
            && schema
                .get("items")
                .is_none_or(|item| items.iter().all(|v| matches(v, item)));
    }
    true
}

pub(super) async fn published_openapi() -> Value {
    let openapi = app(ServerConfig::default())
        .oneshot(Request::get("/openapi.json").body(Body::empty()).unwrap())
        .await
        .unwrap();
    serde_json::from_slice(&to_bytes(openapi.into_body(), usize::MAX).await.unwrap()).unwrap()
}

// Independently pin the names: renaming a field in both the encoder and its
// derived schema would otherwise pass the conformance check.
#[tokio::test]
async fn v2_response_members() {
    let spec = published_openapi().await;
    let schemas = &spec["components"]["schemas"];
    let members = "\
ValidationResponse: valid warnings
DiagnosticResponse: severity code message field source
DiagnosticSource: path line column
ErrorResponse: error
ApiError: code message diagnostics
BellhopFieldResponse: schema_version model title warnings frequencies
BellhopFieldFrequency: frequency_hz run_kind field
BellhopField: grid source_depth_m receiver_depth_m receiver_range_m pressure_real pressure_imaginary
BellhopArrivalsResponse: schema_version model title warnings frequencies
ArrivalFrequency: frequency_hz run_kind sources
ArrivalSourceResponse: source_depth_m receivers
ArrivalReceiverResponse: range_m depth_m arrivals
ArrivalResponse: amplitude phase_radians travel_time_s attenuation_time_s source_angle_degrees receiver_angle_degrees top_bounces bottom_bounces
KrakenFieldResponse: schema_version model solver title warnings frequencies
KrakenFieldFrequency: frequency_hz field_propagation mode_addition source_geometry field
KrakenField: grid source_depth_m receiver_depth_m receiver_range_m receiver_offset_m pressure_real pressure_imaginary
KrakenModesResponse: schema_version model solver title warnings frequencies
KrakenModeFrequency: frequency_hz profiles
KrakenProfileModes: range_m title modes
KrakenModes: sample_depth_m horizontal_wavenumber_real horizontal_wavenumber_imaginary phase_speed_mps group_speed_mps attenuation_nepers_per_m eigenfunction_real eigenfunction_imaginary";
    for line in members.lines() {
        let (name, keys) = line.split_once(": ").unwrap();
        let schema = &schemas[name];
        let variants = schema["oneOf"]
            .as_array()
            .map_or(std::slice::from_ref(schema), Vec::as_slice);
        for variant in variants {
            let properties = variant["properties"].as_object().unwrap();
            assert_eq!(properties.len(), keys.split_whitespace().count(), "{name}");
            for key in keys.split_whitespace() {
                assert!(properties.contains_key(key), "missing {name}.{key}");
            }
        }
    }
}

/// Checks `response` against what `openapi` publishes for `method path` and its
/// status: a listed status, the one listed media type and, for JSON, the schema.
pub(super) async fn assert_published(
    openapi: &Value,
    method: &str,
    path: &str,
    response: axum::response::Response,
) -> (StatusCode, Value) {
    let status = response.status();
    let published = &openapi["paths"][path][method]["responses"][status.as_str()];
    assert!(published.is_object(), "{method} {path} returned {status}");
    let media_type = response.headers()[header::CONTENT_TYPE].to_str().unwrap();
    let content = published["content"].as_object().unwrap();
    assert_eq!(
        content.keys().collect::<Vec<_>>(),
        [media_type],
        "{method} {path} {status}"
    );
    let schema = content[media_type]["schema"].clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    if schema["$ref"] == "#/components/schemas/Hdf5Response" {
        assert_eq!(&body[..8], b"\x89HDF\r\n\x1a\n");
        return (status, Value::Null);
    }
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        check(&body, &schema, openapi, true),
        "{method} {path} {status}"
    );
    (status, body)
}
