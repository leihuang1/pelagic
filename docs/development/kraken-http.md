# Pelagic HTTP v2: BELLHOP and KRAKEN

Design and worked responses for the [HTTP service](../guide/http.md).
One synchronous, stateless `pelagic-server` serves both models. They use the
same URL pattern and pressure axes, but keep independent
case schemas, Rust solvers and HDF5 products.

## Routes

`POST /v2/{model}/{operation}` accepts the unwrapped CLI case as
`application/json`: [BELLHOP JSON v2](../bellhop/json.md) or
[KRAKEN JSON v2](../kraken/json.md). The path selects the body limit and
OpenAPI schema before reading the case. The selected module validates the
body's `model`; a mismatch is a 422, never an override. KRAKENC uses the
`kraken` path and `model`, with `kraken.solver` set to `"krakenc"`.

| BELLHOP | KRAKEN / KRAKENC | 200 response |
| --- | --- | --- |
| `/v2/bellhop/validate` | `/v2/kraken/validate` | Check the entire case without solving. Return `{"valid":true,"warnings":[]}` when there are no warnings. |
| `/v2/bellhop/run` | `/v2/kraken/run` | `application/x-hdf5`, attachment `bellhop-result.h5` or `kraken-result.h5`. |
| `/v2/bellhop/field` | `/v2/kraken/field` | JSON relative complex pressure on the receiver grid. |
| `/v2/bellhop/arrivals` | — | JSON arrivals grouped by source and receiver. |
| — | `/v2/kraken/modes` | JSON spectra and sampled eigenfunctions per profile. |

`run` returns the full product: [BELLHOP HDF5 v3](../guide/bellhop-hdf5.md)
(including ray or eigenray runs) or [KRAKEN HDF5 v1](../guide/kraken-hdf5.md).
The JSON routes select output, not physics. BELLHOP `field` requires
`bellhop.run` = `coherent`, `semi_coherent` or `incoherent`; `arrivals` requires
`arrivals`. Both KRAKEN projections solve modes **and** FIELD and fail if either
fails. To get both, call `run` once. [Prepared modes](../kraken/prepared-modes.md)
only support a single real range-independent case; do not cache them here.

Keep `GET /healthz`, `/docs` and `/openapi.json` public. Protect every v2 POST
with the same optional Bearer token. Remove the four v1 routes (404); no
redirects, aliases or model inference. Unlisted model/operation pairs are 404.

## Focused JSON v2

All three JSON result kinds carry `schema_version: 2`, `model`, `title`,
`warnings` and `frequencies`. KRAKEN also reports `solver`. The result version
is independent of case JSON and HDF5. BELLHOP has exactly one frequency entry;
this adds no broadband input. For KRAKEN, array position identifies the
[frequency block](../../CONTEXT.md), just like `/frequencies/i` in HDF5.
Never sort, deduplicate, key by Hz, pad mode counts or squeeze singleton axes.

### Reading either field

Read `frequencies[i].field`. Each coordinate axis appears once in metres;
`pressure_real` and `pressure_imaginary` are float32 components of identical shape.

| `field.grid` | Models | Indexing |
| --- | --- | --- |
| `rectilinear` | Both | `[source][receiver depth][receiver range]`, range fastest. |
| `irregular` | BELLHOP | `[source][receiver]`; `receiver_depth_m[j]` and `receiver_range_m[j]` describe one pair, not a Cartesian product. |

For BELLHOP, use `SimulationResult::field_grid(case)` as the [Python adapter](../../crates/python/src/arrays.rs)
does. It traverses range-major samples in the requested order without allocating
another field. Do not reshape the flat BELLHOP HDF5 samples as depth-major.
This is a wire layout, not a common solver result type.

### `/v2/bellhop/field` and `/v2/bellhop/arrivals`

[Field G](../../examples/cases/bellhop/field-g/field-g.json) with
`bellhop.angles.count` set to 41 and `receivers` replaced by
`{"depth":[40,60],"range":[500,750,1000]}` gives this field:

```json
{
  "schema_version": 2, "model": "bellhop", "title": "BELLHOP field influence golden",
  "warnings": [],
  "frequencies": [{
    "frequency_hz": 1000, "run_kind": "coherent",
    "field": {
      "grid": "rectilinear", "source_depth_m": [50],
      "receiver_depth_m": [40, 60], "receiver_range_m": [500, 750, 1000],
      "pressure_real": [[[0.0013367183, -0.0012891823, -0.00033528259],
                         [0.0017901679, -0.00046646819, -0.000034255849]]],
      "pressure_imaginary": [[[0.0049115843, 0.0031753625, -0.0030478507],
                              [-0.0024185276, -0.00031546294, 0.00029208162]]]
    }
  }]
}
```

Arrivals are ragged. The frequency entry has `frequency_hz`, `run_kind` set to
`"arrivals"` and `sources` instead of `field`. Move v1's `sources` unchanged to
`frequencies[0].sources`, including empty receiver arrival lists.

### KRAKEN examples

Both use [Pekeris](../../examples/cases/kraken/pekeris/pekeris.json)
with `receivers` replaced by `{"depth":25,"range":[500,1000]}` and
`kraken.phase_speed` set to `[1400,1540]`. Values are from the CLI HDF5 output.

#### `/v2/kraken/field`

```json
{
  "schema_version": 2, "model": "kraken", "solver": "kraken",
  "title": "Pekeris fluid range independent",
  "warnings": [],
  "frequencies": [{
    "frequency_hz": 50, "field_propagation": "range_independent",
    "mode_addition": "coherent", "source_geometry": "line",
    "field": {
      "grid": "rectilinear", "source_depth_m": [75], "receiver_depth_m": [25],
      "receiver_range_m": [500, 1000], "receiver_offset_m": [0],
      "pressure_real": [[[0.069976166, -0.05477205]]],
      "pressure_imaginary": [[[-0.095245786, 0.104730345]]]
    }
  }]
}
```

One synthesized field per block, even with several profiles. Only KRAKEN has
`receiver_offset_m`, one per depth. Preserve the [FIELD conventions](../guide/kraken-hdf5.md#field):
the solver decides whether an offset applies; the adapter must not shift ranges.

#### `/v2/kraken/modes`

```json
{
  "schema_version": 2, "model": "kraken", "solver": "kraken",
  "title": "Pekeris fluid range independent",
  "warnings": [],
  "frequencies": [{
    "frequency_hz": 50,
    "profiles": [{
      "range_m": 0, "title": "Pekeris fluid range independent",
      "modes": {
        "sample_depth_m": [25, 75],
        "horizontal_wavenumber_real": [0.20764865217798714],
        "horizontal_wavenumber_imaginary": [0.0],
        "phase_speed_mps": [1512.9366940927507], "group_speed_mps": [1490.378393186296],
        "attenuation_nepers_per_m": [-0.0],
        "eigenfunction_real": [[0.08345571905374527, 0.1173158660531044]],
        "eigenfunction_imaginary": [[0.0, 0.0]]
      }
    }]
  }]
}
```

Include the top-level environment at 0 m exactly once, then the additional
profiles in order. Each has its own [modal arrays](../guide/kraken-hdf5.md#modes):
float64, wavenumbers in rad/m, eigenfunctions indexed `[mode][sample depth]`.
Keep every solved mode, even above `kraken.mode_limit` (a FIELD summation cap).

## Migration from v1

- Clients: change `/v1/<operation>` to `/v2/bellhop/<operation>`. Case bytes
  and HDF5 readers stay unchanged. For JSON, read `frequencies[0]` instead of
  top-level `frequency_hz` and `sources`. For fields use the axes above instead
  of `sources[].receivers[].pressure`. Read diagnostic `source`, not `location`.
- Operators: replace `BELLHOP_` with `PELAGIC_SERVER_` for `LISTEN`, `WORKERS`,
  `SOLVER_THREADS`, `REQUEST_TIMEOUT_SECONDS`, `MAX_BODY_BYTES`,
  `MAX_JSON_RESPONSE_BYTES` and `AUTH_TOKEN`. Keep the flags and defaults.
  Reject stale service variables at startup, naming the replacement but never
  the value. **Never silently disable authentication** or fall back to listening
  on all interfaces after a rename. Keep BELLHOP-specific solver limits under
  `BELLHOP_*`; they do not apply to KRAKEN.
- Update proxy routes and access rules, regenerate clients from OpenAPI and
  switch clients and server together. Release in a [minor, not a patch](interface-contract.md#version-rules).

## Execution and limits

1. Share authentication, timeout and media-type checks. Limit bodies while
   reading: `PELAGIC_SERVER_MAX_BODY_BYTES` (default 16 MiB) for BELLHOP and
   the smaller of that and 1 MiB for KRAKEN. Reserve a file or JSON result slot
   before shared body admission. Each pool has `WORKERS` slots; validation needs neither.
2. Share the worker semaphore, not the solver types. Admit both models **before**
   expanding grids, even on `validate`. Keep `bellhop::json::load_case_document`.
   `kraken::input::load_request` reuses `load_json` and returns `FieldInput`
   with one exact `request.json` snapshot and no consumed paths. `load_reader`
   names it `stdin.json`; parsing to `Vec<FieldCase>` alone loses
   provenance. Do not reserialize the input to hash it.
3. Scope threads with the selected module's `parallelism::with_threads` and
   cancellation with `cancellation::with_token`. Signal the request's token when its future
   is dropped, including on timeout. Keep the permit until blocking work exits;
   cancellation cannot interrupt every parse, write or solver step immediately.
4. Drive one `kraken::solve_frequencies` iterator per KRAKEN solve. CLI and HTTP
   HDF5 share `native_output::kraken::stream::for_each_block`; only the CLI
   writes a report and publishes a directory. Preserve cross-frequency state, first-error
   order and the CLI's write/check order. Never loop over independent `solve_field`
   calls or collect all results in the adapter.
5. For `run`, use `output::bellhop::write_hdf5` and `output::kraken::write_hdf5`.
   The latter reuses the CLI header, `Blocks`, totals and quota
   checks, not `run_directory` or a CLI subprocess.
   Use `KRAKEN_MAX_OUTPUT_BYTES` (`--kraken-max-output-bytes`, positive, default
   `output::kraken::DEFAULT_MAX_OUTPUT_BYTES`, 256 MiB). Check FIELD payload
   before solving, cumulative datasets and flushed file sizes while writing,
   and final size after close. This quota is KRAKEN-only.
6. Stream either completed file with `Content-Length` instead of a full-file
   `std::fs::read`. Bound pending downloads and keep the private file until
   completion or drop. A read failure after headers aborts the transfer.
7. For JSON results, serialize borrowing views of each block into one
   `LimitedJsonBuffer` per request (default 64 MiB). The bytes own the slot until
   the last data frame is released. Check finite values, including after float32
   conversion. No HDF5 round trip. For either format,
   a failed block discards the entire pending response; never send a prefix.

## Errors

Keep the [HTTP error envelope](../guide/http.md#errors) and statuses including
401, 415 and 504. Either body limit yields `413 body_too_large`. Use the
[diagnostic protocol](interface-contract.md#diagnostics) for both errors and
warnings: `{code, severity, field, message, source}`. Preserve codes and order.

| Status and code | Cause |
| --- | --- |
| `400 malformed_json` | Invalid UTF-8, syntax, shape or unknown field/enum (`BH0103` / `KR0103`). |
| `422 invalid_case` | Wrong model/version (`BH0202` / `KR0202`) or semantic validation failure. |
| `422 unsupported_run_kind` | BELLHOP projection incompatible with `bellhop.run`; name that input key, not `run.kind`. |
| `422 simulation_failed` | Solver failure. For KRAKEN, use `report.in_frequency(i)` for fields such as `frequencies[2].profiles[1].modes`. |
| `429 resource_limit_exceeded` | BELLHOP simulation limits or server JSON/HDF5 quota. Keep quota errors typed before they become `RunError::Output(String)`; never match message text. |
| `500 output_failed` | I/O, serialization or non-finite output at encoding. Log internal details, not private paths in the response. |

Do not classify by the numeric suffix of a diagnostic. `BH0303` is a server
limit, `KR0303` is numerical, and `KR0302` includes both intrinsic solver limits
and numerical failures. Keep worker errors and `504 request_timeout` distinct.

## Release checks

- Publish all eight operations together. Generate OpenAPI from actual types;
  namespace model-specific components and operation IDs (`BellhopCaseDocument`,
  `KrakenCaseDocument`, `bellhop_field`, `kraken_field`). Test both example
  directories, cross-model rejection, grid forms and profile overrides. Pin the
  v2 wire names, check every published route/status and verify v1 is absent.
- Compare both HTTP HDF5 products with the CLI, including the exact input hash.
  Check JSON against the datasets, especially a non-square BELLHOP grid and
  paired receivers, KRAKENC, multiple profiles, offsets and `[100,50,100]` Hz
  on unmodified Pekeris geometry (mode counts `[6,3,6]`). For `FiniteElasticPower`,
  both `run` and `modes` must return six modes at 62.5 Hz in sequence, seven in isolation.
- Exercise stale configuration, mixed-model contention, auth, timeout,
  cancellation, byte boundaries, non-finite encoding and a later failed block.
  Assert no successful prefix, leaked permit or leftover temporary file.
- Run [the client](../../examples/http/client.py) against the built service.
  List breaking changes under **Compatibility** in the changelog and release notes.
