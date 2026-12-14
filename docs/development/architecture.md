# Architecture

## Crates

Seven workspace crates. None is published to crates.io; the Python package is
distributed through PyPI.

```text
cli (pelagic)          ──> bellhop, kraken, output
server (pelagic-server) ──> bellhop, kraken, output
output (HDF5)          ──> bellhop, kraken, native-output
python (pelagic._core) ──> bellhop, kraken, native-output
native-output          ──> bellhop, kraken
bellhop, kraken        ──> (no workspace dependencies)
```

| Crate | Owns |
| --- | --- |
| `bellhop`, `kraken` | Case intake, input parsing, validation into immutable Cases, solvers, results, diagnostics |
| `native-output` | Toolbox-format writers (`.ray`, `.arr`, `.shd`, `.mod`), the KRAKEN frequency-block stream and result-directory publication. No HDF5 |
| `output` | BELLHOP HDF5 v3 and KRAKEN HDF5 v1 writers. Re-exports the directory API |
| `cli` | The `pelagic` program: argument handling per model, behind one dispatch |
| `server` | The [HTTP v2 adapter](kraken-http.md) for both models |
| `python` | The PyO3 extension behind `python/pelagic` |

Outside `crates/`:

| Path | Owns |
| --- | --- |
| `python/pelagic` | The Python API: Cases, result dataclasses, errors, `run_many` |
| `matlab/+pelagic` | The MATLAB/Octave API; `+internal` holds the CLI process and JSON codec |
| `tools/reference` | The Fortran reference image and comparison drivers |

## Design rules

- **The two solvers are independent.** There is no shared Case, result model,
  JSON schema, solver trait or root-finding engine across BELLHOP and KRAKEN.
  Code that looks similar keeps its own numerical locality, because the
  reference arithmetic differs.
- **Adapters add no physics.** The CLI, server, Python and MATLAB move cases in
  and results out. Validation happens once, in the solver crate. See the
  [interface contract](interface-contract.md#adapter-architecture).
- **Adapters load through the Case intake.** `kraken::input` and `bellhop::input`
  take a file path or a reader and return one value: cases, snapshots and consumed
  inputs. The library never touches process stdin; the CLI maps `-` to the reader
  entry in one small helper. The server passes bounded request bytes to
  `bellhop::json::load_case_document` or `kraken::input::load_request` inside a
  worker slot. Both use `request.json` for the input name. Python's
  `from_json`, which has no file, keeps the name `request.json`. `pg.bellhop.load`
  of a JSON file keeps its own read and parse, so that its diagnostics stay unchanged.
- **Results are serialized as they are.** Writers never re-solve, interpolate,
  pad or reconstruct inputs.

## Solver crate layout

Both solver crates follow the same layout:

```text
crates/{bellhop,kraken}/src/
  lib.rs          public exports
  model.rs        unvalidated input types
  case.rs         validation and immutable Case invariants
  diagnostic.rs   diagnostics
  result.rs       numerical products
  input/          Case intake, legacy and JSON parsing, auxiliary-file acquisition
  solver/         the numerical implementation
```

Files follow concepts rather than line counts. Input material conversion lives
in KRAKEN's `input/`; the solver only sees canonical solve-frequency material.
The [KRAKEN internals](kraken-internals.md) page maps the solver in detail, and
the [porting map](porting-map.md) links Rust modules to the Fortran sources.

## Output paths

- `output/src/{bellhop,kraken}.rs` write the two HDF5 schemas separately.
- `native-output/src/{bellhop,kraken}.rs` write the native products. `native.rs`
  shares only record and primitive I/O.
- `native-output/src/directory.rs` publishes a file group: verified ownership,
  exclusive lock and scratch, and rollback on handled errors. The rules are in
  [native output](../guide/native-output.md#ownership-quota-and-failure-contract).
  On Apple platforms, `directory/gate.rs` admits at most four `--no-sync`
  publications at a time to `begin`, installation and cleanup, including cleanup
  after a failed writer. Caller code (the writer, its result and error
  conversion) always runs outside the gate.
- BELLHOP's `result::FieldGrid` yields pressure depth-major for native SHD,
  Python and HTTP JSON, without changing the range-major solver/HDF5 layout.
- `native-output/src/kraken/stream.rs` owns the KRAKEN frequency-block stream:
  one solve iterator and, for each block, the HDF5 block writer's write, the
  native pair, the report lines and their flush, the directory quota, then the
  writer's check. The order decides which diagnostic wins and what a failure leaves, so its
  tests live there, without HDF5.
  Each block is written, then dropped, before the next result is taken from the
  iterator, which may already have solved it; the solver state that carries across
  frequencies is kept.
- `output::kraken` is the stream's HDF5 block writer. Its header precedes the stream,
  which creates the report, and its totals follow the last block. Its check
  flushes again after the block's group closes, which can grow the file.
  Python writes native files from finished results, so it uses the same
  `native_output::kraken::Writer` as the stream, without solving again. That writer
  combines only single-profile blocks with compatible native headers, appending
  each frequency's MOD/SHD payload without retaining results or moving existing
  records. The pair stays open only with two slots from the publication sync
  helpers' shared descriptor budget; tight-limit workers close and reopen it.
  Multi-profile runs keep indexed single-frequency pairs for unmodified
  pinned FIELD/MATLAB reader compatibility. Each block is flushed and
  quota-accounted from bytes written, including growth of the shared MOD/SHD
  files. The report counts only unbuffered bytes; HDF5 still refreshes its size
  from the filesystem at the same checkpoints.
- HTTP streams completed private HDF5 files, without CLI directory publication.
  KRAKEN reuses the CLI's ordered `for_each_block`, HDF5 writer and quota checks.
  For JSON the adapter serializes borrowed views into a bounded buffer, one
  frequency block at a time. Its response types also define `/openapi.json`;
  tests check a response for every published route and status against it.

## Concurrency and cancellation

The solvers are deterministic: **every result and diagnostic is bit-for-bit the
same for any thread count.** The count is thread-scoped, like cancellation:
adapters wrap a solve in `bellhop::parallelism::with_threads` or
`kraken::parallelism::with_threads`, and the default is one thread. The CLI and
Python default to the available CPUs and the server to one thread per request.
HTTP shares admission across both models. A timeout or dropped request signals
its cancellation token; the blocking worker owns its slot until it exits.
Each private file or focused JSON buffer holds a slot until its last read or
release. These two pools are independent. Requests wait for their output slot
before shared body admission, so slow downloads do not stall validation.

Each crate's `parallelism::map` evaluates independent items on scoped threads
and returns them in item order. Workers inherit the caller's cancellation token,
and ordinary map items never fan out again. A call starts at most 1024 workers,
and a thread the system refuses leaves its share to the others. KRAKEN's map also
takes an estimate of its total work and stays on the calling thread when that is
too small to repay starting workers. Only KRAKEN solve windows lend idle threads:
a map in a running solve atomically claims available capacity, and its caller
can add workers between items when more capacity arrives. Its workers remain
leaves, and all loans return after they join, even on unwind. Nested windows claim
from their parent and return that capacity when they end; no window exceeds its
budget. `threads()` includes currently lendable capacity. Order-dependent work
stays on the calling thread:

- **BELLHOP** traces rays in parallel. Each ray's influence is
  recorded as `Effects`: run-length-encoded single-precision field contributions,
  arrival candidates or eigenray hits. The calling thread applies each ray in
  launch order. Pressure sums, arrival merging, resource limits and error
  precedence are therefore those of one thread. With one thread, each ray is
  applied as it is evaluated, as before. Otherwise the workers stay up for the
  whole source depth and keep evaluating while the calling thread applies, which
  it does whenever the next ray is ready, evaluating a ray itself otherwise. No
  ray starts more than 4 rays per effective worker ahead of the next to apply
  for dense field runs (or 16 rays per effective worker for sparse runs:
  arrivals, eigenrays and trajectories), or while the evaluated rays waiting to
  be applied hold 256 MiB of logical recorded bytes or more. That 256 MiB
  threshold bounds pending replay records rather than total process RSS (which
  also includes output grids, in-flight rays up to one per worker, and
  capacity-capped recycled/scratch buffers). A worker gives up a ray whose
  records reach 32 MiB; the calling thread then applies that ray, and every
  later one, as it evaluates it, so memory stays bounded on any grid. A ray
  beyond the ray-point limit is rejected before its influence is evaluated.
  Applied effect and ray-state buffers below the per-slot capacity cap are
  reused, because some allocators keep a freshly grown buffer per ray.
- **Fluid KRAKEN** shares Sturm-count bisections to isolate roots on meshes one
  and two. One count pass covers the first three levels' split points (five
  levels in 32 lanes for large solves with more than four owned threads), and
  each level consumes them in the original order. Later levels count
  independent eight-interval passes in parallel when their shared mesh rows
  repay thread starts, then consume them in pass order. A large frontier can
  instead finish batches of subtrees in one ordered map, but only where that
  level map would start workers and more than four threads are owned, not
  merely lendable. Small levels and single passes stay inline.
  Later meshes start from raw earlier-mesh roots, with local brackets
  certified by current-mesh Sturm counts. Both paths refine signed fluid
  dispersion using safeguarded Illinois steps, refilling up to 16 shooting lanes
  as modes finish. Each mode keeps its own bracket, history and iteration count;
  short tails use eight or four lanes. Permanently single-threaded meshes share
  one queue; otherwise work uses ordered chunks of 16 modes. A solve with one
  available thread but possible later loans uses 32-mode chunks, retaining longer
  refill queues while allowing later workers to join between chunks. Chunking
  never changes a mode's steps or result. Endpoint evaluations and final
  count checks are packed across modes too. Results are bit-for-bit unchanged.
  Invalid brackets or count checks fall back per mode to the original
  full-interval bisection. Each mesh pays the original bisection's fixed work
  charge. Elastic KRAKEN and
  KRAKENC retain their separate searches; elastic counts need not be monotonic.
  See [fluid root search](kraken-internals.md#fluid-root-search) for the invariant,
  tolerance and fallback. First-mesh mode shapes run in parallel too, also in root order. Real fluid
  modes share each pass [in groups of four or eight](kraken-internals.md#mode-shape-scratch).
  Each mode keeps its own pivots, stopping point and failure. Workers claim lane
  scratch as they start, up to 64 MiB across all of them, including late workers.
  The rest, and all workers for elastic media, hold one mode at a time.
  Range-independent FIELD tabulates each mode's amplitude, receiver offset and
  range phase once, then computes rows of receivers in parallel with the same
  operations per modal term. Sixteen ranges share each modal loop, with one running
  total per range, which the compiler packs without changing any sum. The phase
  and amplitude tables hold about a million modal terms at most, in blocks of
  ranges and sources.
  Range-dependent FIELD reuses each profile's receiver-depth brackets. Coupled
  boundary projection maps ordered chunks of 16 output modes when its modal-term
  work repays thread starts; each mode keeps its depth and tail sums in order.
  The range march and amplitude advances remain sequential. Each range block
  fills all receiver depths through one ordered map, writing disjoint rows
  directly into the result instead of collecting and copying batches of rows.
  Short rows share contiguous work items sized by estimated modal work, avoiding
  per-depth scheduling overhead on tall, narrow grids. Cancellation is checked
  before every row, including within an item. Modal tables stay bounded; a failed
  solve discards the entire pressure buffer.
- **KRAKEN frequency blocks and profiles** carry the previous mode count forward.
  Real KRAKEN's searches with finite elastic layers read it as their first root
  limit, so those sequences run in order. So do those with an elastic surface
  half-space, although that search replaces the count unread. With two or more
  threads, independent sequences solve their first item alone with every thread,
  then up to four items per thread together. Each window starts one worker per
  item, up to its budget, with equal whole-thread reservations. The remainder
  is lendable immediately; a worker that has run out of items lends its whole
  reservation. Equal reservations avoid starving balanced profiles, while
  lending lets still-running solves use finished siblings' threads. Ordinary map
  workers do not lend or claim. No order-dependent numerical step moves.
  Results are consumed in order, so diagnostics,
  cumulative limits and cancellation are decided as with one thread; a window can
  only do work that a failure then discards. Frequency windows admit consecutive
  blocks while their predicted results, doubled for estimation error, fit in
  128 MiB; one oversized block still runs alone. Mode shapes dominate a result,
  and in a fixed environment the mode count grows roughly in proportion to
  frequency, so each profile's mode count is predicted from the largest
  modes-per-hertz seen so far (an empty spectrum counts as one mode), capped at
  the solver's 20,000-mode limit rather than the FIELD synthesis cap. Profile
  windows judge each result by twice the largest so far. This limits
  speculation, not process memory: environments can change between blocks,
  nested profile windows estimate separately, and solver scratch is separate.
  Solver-only, sixteen 200 Hz blocks after one at 5 Hz, with 5001 mode sample
  depths, peaked at about 80 MiB on two threads and 120 MiB on fourteen on an
  Apple M4 Pro.

`tests/parallelism.rs` in both crates compares every fixture and example, and
BELLHOP resource-limit failures, across thread counts; KRAKEN's include two and
three, exercising solve windows at small budgets too. Independent cases may
also run concurrently, through Python's `run_many` or the CLI's `run-many`,
which publishes each case through the same code as `run`. Cancellation is a
thread-scoped token that the solvers check inside ray tracing, influence,
modal searches and FIELD. Without a token, behaviour is unchanged.
