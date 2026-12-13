# HTTP service

`pelagic-server` runs BELLHOP and KRAKEN/KRAKENC synchronously. Send one
self-contained [BELLHOP JSON case](../bellhop/json.md) or
[KRAKEN JSON case](../kraken/json.md) per request, just as you would on the
CLI. No upload step, file paths, job IDs or stored results are needed.

## Start the service

From a checkout, bind to loopback for a local test:

```sh
cargo run --locked -p server --release -- --listen 127.0.0.1:8080
```

In another terminal, run the [standard-library Python client](../../examples/http/client.py)
or try a field and a complete result:

```sh
python3 examples/http/client.py http://127.0.0.1:8080

curl --fail-with-body -H 'Content-Type: application/json' \
  --data-binary @examples/cases/bellhop/field-g/field-g.json \
  http://127.0.0.1:8080/v2/bellhop/field

curl --fail -H 'Content-Type: application/json' \
  --data-binary @examples/cases/kraken/pekeris/pekeris.json \
  http://127.0.0.1:8080/v2/kraken/run --output pekeris.h5
```

The default listener is `0.0.0.0:8080`, with authentication **off**. Set
`PELAGIC_SERVER_AUTH_TOKEN` to require a deployment-wide static token on every
v2 POST. Add `-H "Authorization: Bearer $PELAGIC_SERVER_AUTH_TOKEN"` to curl.
Terminate TLS at a reverse proxy or load balancer. `GET /healthz` (readiness),
`GET /docs` (Swagger UI) and `GET /openapi.json` remain public.

## Endpoints

POST the case itself as `application/json`. The path must match `model`.
KRAKENC uses `model: "kraken"` and `kraken.solver: "krakenc"`, not a separate URL.

| BELLHOP | KRAKEN / KRAKENC | Success (200) |
| --- | --- | --- |
| `/v2/bellhop/validate` | `/v2/kraken/validate` | Parse and validate the entire case without solving. Returns `{"valid":true,"warnings":[]}` if there are no warnings. |
| `/v2/bellhop/run` | `/v2/kraken/run` | Complete HDF5 file, including BELLHOP ray or eigenray runs. |
| `/v2/bellhop/field` | `/v2/kraken/field` | Complex pressure as JSON. BELLHOP requires `bellhop.run` = `coherent`, `semi_coherent` or `incoherent`. |
| `/v2/bellhop/arrivals` | — | JSON arrival lists. Requires `bellhop.run` = `arrivals`. |
| — | `/v2/kraken/modes` | JSON spectra and sampled eigenfunctions for each profile. |

KRAKEN `field` and `modes` both solve modes **and** FIELD. A failure in either
stage fails the request. If you need both products, call `run` once.

### Complete results

`run` returns `application/x-hdf5` with `Content-Length` and an attachment
named `bellhop-result.h5` ([schema v3](bellhop-hdf5.md)) or `kraken-result.h5`
([schema v1](kraken-hdf5.md)). The input is recorded as `request.json` with
the SHA-256 of the exact request bytes. Use `--data-binary` to preserve them.
The file is finished before the response starts. If a transfer fails after
headers, discard the incomplete download; there is no trailing JSON error.

### Focused JSON results

`field`, `arrivals` and `modes` return `schema_version: 2`, `model`, `title`,
`warnings` and a `frequencies` array. KRAKEN also returns `solver`. Each block
has `frequency_hz`. BELLHOP always has one block. KRAKEN keeps frequency order
and duplicates; index by position, not Hz. See [worked JSON examples](../development/kraken-http.md#focused-json-v2).

For either model, read `frequencies[i].field`. Coordinates are in metres,
depth positive downward. Combine `pressure_real` and `pressure_imaginary` as
single-precision relative complex pressure. Neither array drops singleton axes.

| `grid` | Pressure indexing | Coordinates |
| --- | --- | --- |
| `rectilinear` | `[source][depth][range]` | `source_depth_m`, `receiver_depth_m`, `receiver_range_m` are independent axes; range varies fastest. |
| `irregular` (BELLHOP only) | `[source][receiver]` | `receiver_depth_m[j]` and `receiver_range_m[j]` are a pair. |

BELLHOP records `run_kind` in the block. Its HDF5 samples are range-major;
do not reshape that flat list directly to this JSON shape. KRAKEN has one
synthesized field per block even with multiple profiles. It adds
`field_propagation`, `mode_addition` and `source_geometry` to the block and
`receiver_offset_m` (one per depth) to the field. See the [FIELD offset rules](kraken-hdf5.md#field).

For `arrivals`, read `frequencies[0].sources[s].receivers[j].arrivals`.
Each source has `source_depth_m`; each receiver has `depth_m` and `range_m`.
Empty lists are retained. Arrivals carry `amplitude` (relative pressure),
`phase_radians`, `travel_time_s`, `attenuation_time_s`, `source_angle_degrees`
and `receiver_angle_degrees` (positive downward), `top_bounces` and `bottom_bounces`.

For `modes`, read `frequencies[i].profiles[j]`. The first profile is at 0 m,
followed by the additional profiles in input order. Each carries `range_m`,
`title` and the [modal arrays](kraken-hdf5.md#modes) under `modes`. Values are
float64, eigenfunctions are `[mode][sample depth]`, and mode counts can differ.
`kraken.mode_limit` caps FIELD summation, not the modes returned here.

## Errors

Errors on these routes use `application/json`. Branch on `error.code` and
[diagnostic codes](../development/interface-contract.md#diagnostics), not
message text. `diagnostics` can be empty. For example:

```json
{
  "error": {
    "code": "invalid_case",
    "message": "request body describes an invalid case",
    "diagnostics": [{
      "severity": "error", "code": "KR0202", "field": "model",
      "message": "this is a \"bellhop\" case, not a KRAKEN case",
      "source": {"path": "request.json", "line": 1, "column": 1}
    }]
  }
}
```

| HTTP | Code | Meaning |
| --- | --- | --- |
| 400 | `malformed_json`, `body_read_failed` | Invalid UTF-8, syntax, shape, unknown field/enum or unreadable body. |
| 401 | `unauthorized` | Configured Bearer token missing or incorrect. |
| 413 | `body_too_large` | Body exceeds the selected model's input limit. |
| 415 | `unsupported_media_type` | `Content-Type` is not JSON. |
| 422 | `invalid_case`, `unsupported_run_kind`, `simulation_failed` | Invalid case (including model/version mismatch), incompatible BELLHOP projection or solver failure. |
| 429 | `resource_limit_exceeded` | BELLHOP simulation limit, JSON result size or KRAKEN HDF5 quota exceeded. |
| 500 | `worker_pool_failed`, `execution_failed`, `output_failed` | Worker, file or serialization error, including non-finite JSON results. |
| 504 | `request_timeout` | Admission, body read or execution exceeded the deadline. |

A failed frequency discards the entire pending response. KRAKEN solver
diagnostics locate the failing block, e.g. `frequencies[1].phase_speed_limits`.
Unlisted paths, including v1, return 404.

## Configuration

Every option has a flag; see `pelagic-server --help`. Logging uses `RUST_LOG`
(default `info`). Limits and thread counts must be positive.

| Environment variable | Default | Purpose |
| --- | ---: | --- |
| `PELAGIC_SERVER_LISTEN` | `0.0.0.0:8080` | listener address |
| `PELAGIC_SERVER_WORKERS` | available CPUs | shared request and solver concurrency |
| `PELAGIC_SERVER_SOLVER_THREADS` | `1` | threads per simulation |
| `PELAGIC_SERVER_REQUEST_TIMEOUT_SECONDS` | `120` | deadline up to the start of the response, not download time |
| `PELAGIC_SERVER_MAX_BODY_BYTES` | `16777216` | request limit; KRAKEN also has a hard 1 MiB ceiling |
| `PELAGIC_SERVER_MAX_JSON_RESPONSE_BYTES` | `67108864` | serialized `field`, `arrivals` or `modes` limit |
| `PELAGIC_SERVER_AUTH_TOKEN` | unset | optional static Bearer token |
| `KRAKEN_MAX_OUTPUT_BYTES` | `268435456` | KRAKEN HDF5 payload and file quota (`--kraken-max-output-bytes`) |
| `BELLHOP_MAX_RAYS` | `1000000` | total launch rays |
| `BELLHOP_MAX_STEPS_PER_RAY` | `100000` | integration steps per ray |
| `BELLHOP_MAX_TOTAL_POINTS` | `20000000` | stored ray/eigenray points |
| `BELLHOP_MAX_ARRIVALS_PER_RECEIVER` | `20000000` | arrivals retained per receiver |
| `BELLHOP_MAX_TOTAL_ARRIVALS` | `20000000` | total arrivals per request |
| `BELLHOP_MAX_FIELD_CELLS` | `20000000` | source–receiver cells across a field, arrivals or eigenray result |

Budget CPU for `WORKERS × SOLVER_THREADS`. More threads can also increase
[solver memory](../development/architecture.md#concurrency-and-cancellation).
The JSON cap is not a solver memory cap. Use `run` for large arrays. KRAKEN
also limits [expanded titles](../kraken/json.md#limits) to 5,000,000 UTF-8
bytes, including on `validate`. Its HDF5 quota checks both cumulative datasets
and the file at flush points; an intermediate file can exceed the final download size.

Both models share up to `WORKERS` HDF5 files and, separately, `WORKERS` focused
JSON buffers in preparation or in transit. Waiting for either pool counts toward
the request deadline but does not occupy a request-body or solver slot. A slow
download cannot block `validate` or the other output format. A timeout signals
cooperative cancellation; a blocking task keeps its worker slot until it exits.

## Migration from v1

- Change `/v1/<operation>` to `/v2/bellhop/<operation>`. There are no aliases.
  Update proxies and regenerate clients from `/openapi.json` together with the
  server. Case JSON and HDF5 versions have not changed.
- Read JSON `frequency_hz`, `run_kind` and arrival `sources` inside
  `frequencies[0]`. For pressure, replace per-receiver objects with the field
  axes and arrays above. Diagnostics now use `source` instead of `location`.
- Rename the seven shared `BELLHOP_*` variables to `PELAGIC_SERVER_*` as
  listed above. The server refuses to start if a retired variable is present,
  even if the new one is also set. Keep the model-specific `BELLHOP_MAX_*`
  limits listed above. Existing command-line flag names are unchanged.
