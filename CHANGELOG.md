# Changelog

User-visible changes in each release. Full notes, with verification details,
are on the [releases page](https://github.com/leihuang1/pelagic/releases).
Changes to public interfaces are listed under **Compatibility**. The rules are
in the [interface contract](docs/development/interface-contract.md).

## Unreleased

## 0.7.0 — 2026-12-14

- `pelagic-server` now serves BELLHOP and KRAKEN/KRAKENC together. Both
  support validation, complete HDF5 downloads and JSON pressure fields.
  BELLHOP also returns arrivals and KRAKEN returns per-profile modes. Timeouts
  request cooperative cancellation; completed files stream to the client.

**Compatibility**

- **Breaking:** [HTTP v2](docs/guide/http.md#migration-from-v1)
  replaces `/v1/<operation>` with `/v2/bellhop/<operation>` and adds
  `/v2/kraken/{validate,run,field,modes}`. Focused JSON v2 groups results in
  `frequencies`, with separate pressure axes and arrays. Diagnostics use
  `source`, not `location`. Regenerate clients from `/openapi.json`.
- Shared server variables move from `BELLHOP_*` to `PELAGIC_SERVER_*`,
  including `AUTH_TOKEN`. Retired variables prevent startup.
  `KRAKEN_MAX_OUTPUT_BYTES` defaults to 256 MiB; KRAKEN requests are capped at 1 MiB.
- Across adapters, BELLHOP now checks the source–receiver cell limit for arrivals
  and eigenrays as well as fields (`BELLHOP_MAX_FIELD_CELLS` on the server).
  KRAKEN JSON rejects more than 5,000,000 expanded title bytes with `KR0201`,
  separately from the input value budget. Case and HDF5 schema versions and the
  CLI diagnostics protocol are unchanged.

## 0.6.5 — 2026-12-10

- **Faster BELLHOP ray tracing, parallel replay and Cartesian coherent fields.**
  BELLHOP now keeps density evaluation off the hot SSP step path, specializes
  ray stepping by SSP kind, precomputes `N2Linear` tables, reuses per-thread
  ray-state and recycled effect buffers under bounded per-slot caps, replaces
  broadcast condvar wakeups with targeted main/worker notifications, and
  compacts recorded field contributions into contiguous run-length slices for
  auto-vectorized replay. Coherent lossless Cartesian geometric-beam runs on
  uniform receiver depth grids (at least 12 depths) also use a complex phase
  recurrence with interval-certified `f32` rounding, outlined exact fallback,
  adaptive bailout, and ray-entry routing. Solver-only timings (indicative,
  default release build, Apple M4 Pro, 1–14 threads): `munk-tl` runs 1.47–1.52
  times faster, `bh-tl-big` 1.43–1.48, `seamount` 1.33–1.38, `bh-arr-big`
  1.11–1.31, and `bottom-transition` 1.03–1.16. Results, diagnostics and native
  outputs are bit-for-bit unchanged across thread counts.
- **Faster BELLHOP coherent Cartesian Gaussian fields via certified near-field
  recurrence.** Coherent lossless Cartesian geometric-Gaussian beams on uniform
  receiver depth grids now advance the near-field Gaussian envelope
  `exp(-0.5 * r^2)` across consecutive depths with a second-order multiplicative
  recurrence (re-anchored after at most 64 recurrence steps with lazy two-hit
  startup and algebraically cancelled near-field scaling), gated by an interval-certified
  `f32` rounding bound and the existing exact fallback and certified-target
  guard. Solver-only timings (indicative, default release build): on an Apple M4
  Pro (1–14 threads), `elastic-bottom` runs 1.32–1.35 times faster, `munk-tl`
  1.22, `bh-tl-big` 1.19–1.22, and `seamount` 1.02–1.04; on an Intel Core
  i5-14600KF under WSL2 Ubuntu 24.04 (`x86_64-unknown-linux-gnu`, 1–20 threads),
  `elastic-bottom` runs 1.28–1.49 times faster, `munk-tl` 1.21–1.31, `bh-tl-big`
  1.16–1.23, and `seamount` 1.02–1.06. Non-certified targets (such as
  `x86_64-pc-windows-gnu`) stay on the exact fallback at parity. Results,
  diagnostics, and native outputs are bit-for-bit unchanged across all 3,268
  checked configurations.
- **Leaner KRAKEN mode-shape scratch.** Shape workers now compute diagonals on
  the fly in depth order for both single- and multi-layer fluid, reconstruct the
  second superdiagonal from pivot bits, and allocate retry storage only when
  inverse iteration needs more than its first pass. Four-mode scratch drops from
  204 bytes per mesh row in eleven allocations to 105 bytes in four; scalar
  scratch drops from 57 bytes to 33. Solver-only timings (indicative, default
  build, assuming first-pass convergence): on an Intel Core i5-14600KF under
  native Windows 11, `munk-lossless` runs 1.15–1.56 times faster (1–20 threads),
  `sduct-trapped` 1.13–1.52, `surface-duct` 1.07–1.34, `kr-munk-big` 1.04–1.25,
  and the Gulf adiabatic and coupled examples 1.08–1.19 and 1.10–1.14; under
  WSL2 on the same machine, `kr-munk-big` runs 1.29 times faster at 20 threads
  (1.06 at 1), `munk-lossless` 1.17–1.22, `sduct-trapped` 1.15–1.22,
  `surface-duct` 1.05–1.11, and Gulf 1.02–1.13; on an Apple M4 Pro, Gulf runs
  1.07–1.16 times faster, `sduct-trapped` 1.05–1.09, `munk-lossless` 1.02–1.08,
  and `surface-duct` 1.04–1.06, while 14-thread peak process RSS falls by
  18.5 MiB on `kr-munk-big` and 10.9 MiB on `surface-duct`. The 64 MiB lane
  allowance, results and diagnostics are bit-for-bit unchanged.
- **Faster KRAKEN mode-shape kernels and eight-lane batches.** Back-substitution
  now overwrites the `a` factor row with `phi` in place, cutting shape scratch to
  two allocations (`16 × lanes + 1` bytes per mesh row: 129 for eight lanes, 65
  for four, 17 for one) with no separate gather or scalar-tail scratch on
  admitted workers. Fluid shape batches select eight lanes when more than four
  modes per thread are present and all workers fit inside the 64 MiB lane
  allowance, padding short trailing batches inside the worker's lane scratch;
  interior layer factorization fuses diagonal norms without per-row layer
  dispatch; and modal normalization, volume-loss, and slowness integrals run
  across all lanes in one pass, skipping redundant unit-density divides and
  lossless volume-loss work. Solver-only timings (indicative, default release
  build): on an Apple M4 Pro (1–14 threads), `munk-lossless` runs 1.07–1.33
  times faster, `sduct-trapped` 1.18–1.31, `surface-duct` 1.09–1.19,
  `gulf-coupled` 1.08–1.15, `kr-munk-big` 1.09–1.11, and `gulf-adiabatic`
  1.09–1.10; on an Intel Core i5-14600KF under WSL2 Ubuntu 24.04 (1–20 threads),
  `munk-lossless` runs 1.20–1.38 times faster, `sduct-trapped` 1.09–1.35,
  `surface-duct` 1.03–1.20, `gulf-coupled` 1.04–1.15, `kr-munk-big` 1.06–1.12,
  and `gulf-adiabatic` 1.01–1.09; under native Windows 11
  (`x86_64-pc-windows-gnu`) on the same machine (1–20 threads), `munk-lossless`
  runs 1.13–1.38 times faster, `sduct-trapped` 1.10–1.36, `surface-duct`
  1.06–1.17, `gulf-coupled` 1.05–1.13, `kr-munk-big` 1.09–1.11, and
  `gulf-adiabatic` 1.07–1.10. Results, diagnostics, and the 64 MiB lane
  allowance are bit-for-bit unchanged.
- **Faster multi-threaded range-dependent KRAKEN FIELD.** Each range block now
  evaluates all receiver depths in one ordered parallel map and writes pressures
  directly into the result, instead of splitting depths into batches of
  collected rows and copying them back on the calling thread. Short rows share
  contiguous work items sized by estimated modal work, avoiding per-depth
  scheduling overhead on tall, narrow grids. Solver-only timings (indicative,
  default build): on an Intel Core i5-14600KF under WSL2, the Gulf adiabatic
  and coupled examples run 1.09–1.11 times faster at 4 threads, 1.28 at 12 and
  1.39–1.43 at 20 (1.37 at 20 threads on a 100,000-depth tall grid); on native
  Windows on the same machine, Gulf runs 1.08–1.09 times faster at 4 threads
  and 1.21 at 20 (1.27–1.31 at 12–20 threads on the tall grid); on an Apple M4
  Pro, Gulf runs 1.19–1.22 times faster at 14 threads with 1–2.7 MiB lower peak
  memory, and the tall grid runs 1.38–1.44 times faster at 8 threads and
  1.64–1.78 at 14. One-thread runs still write directly without starting
  workers, modal tables stay bounded, and results and diagnostics are
  bit-for-bit unchanged.
- **Faster KRAKEN FIELD synthesis kernels and in-place range-independent writes.**
  Adiabatic and coupled range-dependent FIELD now specialize real eigenfunctions
  to reduce complex arithmetic, tile receiver depths to reuse range-group tables
  in cache with reusable per-worker scratch, and
  precompute coupled spreading roots per range block. Range-independent FIELD
  now writes rows directly into the result array instead of collecting per-row
  vectors, flattens range-lane phase tables, hoists depth-bracket lookups and
  spreading roots, skips exponential calls when receiver offsets are zero, and
  tiles depths for cache reuse. Solver-only timings (indicative, default build,
  1–20 threads): on an Intel Core i5-14600KF under WSL2, `gulf-adiabatic` runs
  1.16–1.35 times faster (1.35 at 1–2 threads), `kr-munk-big` 1.11–1.21 (peak
  RSS down 13.9 MiB at 1 thread and 8.6 MiB at 20), `surface-duct` 1.04–1.11,
  `elastic-sediment` 1.13 at 1 thread, and `gulf-coupled` 1.04–1.10; on native
  Windows 11 (`x86_64-pc-windows-gnu`) on the same machine, `gulf-adiabatic` runs
  1.10–1.25 times faster, `kr-munk-big` 1.11–1.23, `surface-duct` 1.08–1.17, `elastic-sediment`
  1.06–1.12, and `gulf-coupled` 1.03–1.05; on an Apple M4 Pro, `gulf-adiabatic`
  runs 1.18–1.31 times faster, `gulf-coupled` 1.03–1.09, `kr-munk-big`
  1.05–1.07 (peak RSS down 15.6 MiB at 1 thread and 12.8 MiB at 14), and
  `surface-duct` 1.04–1.07 (RSS down 3.6–3.8 MiB). Results and diagnostics are
  bit-for-bit unchanged across all 3,268 checked configurations.

## 0.6.4 — 2026-11-20

- **Faster one-thread BELLHOP on x86-64.** Release builds now compile the
  BELLHOP crate as one codegen unit, so the compiler can inline across the
  whole ray tracer. With the default x86-64 CLI on an Intel Core i5-14600KF
  (WSL2), one-thread transmission-loss runs take 0.90–0.92 of their previous
  time (for example `munk-tl`, `seamount` and `elastic-bottom`); arrivals and
  rays gain 1–2%. On an Apple M4 Pro the gain is 1–6%. With eight or more
  threads there is none, so it helps sweeps most: by default `run-many` gives
  each case one thread when there are at least as many cases as CPUs. Results
  are bit-for-bit unchanged, and KRAKEN is unaffected. The BELLHOP crate takes
  about 5 seconds longer to build.
- **Faster multi-threaded fluid KRAKEN on larger cases.** The bisection that
  isolates each mode's root now counts a level's independent passes in
  parallel when the level is large enough, and coupled-mode boundary
  projections are split across threads too. Solver-only on an Apple M4 Pro,
  larger cases run 1.03–1.06 times faster at 4 threads and about 1.05–1.15
  times faster at 8–14 threads (for example `kr-munk-big` 1.14 and surface duct
  1.08 at 14 threads); on an Intel Core i5-14600KF (WSL2) the 4-thread gain is
  1.05–1.06. Results are bit-for-bit unchanged. Most other timings, including
  one-thread runs, are within noise; a few tiny cases measure 2–3% slower in
  the default build (Pekeris on the M4, the KRAKENC rigid-loss case on the i5).
  Those cases do not use the new parallel path, and no difference is measurable
  when both builds use one codegen unit, which points to compiler code layout.
- **Faster fluid KRAKEN root isolation.** The first bisection levels share one
  count pass, and large solves on more than four threads finish independent
  subtrees without joining at every level. Solver-only timings (indicative;
  Intel i5-14600KF under WSL2, then Apple M4 Pro): Pekeris is 1.07 and
  1.04–1.07 times faster at every thread count and broadband 1.04–1.06 times at
  one to four threads. At 8/14 threads, Sduct trapped is 1.12/1.08 and
  1.06/1.09 times faster, and surface duct 1.07/1.07 and 1.05/1.06 times.
  Results and diagnostics are bit-for-bit unchanged.
- **Faster multi-frequency and range-dependent KRAKEN on fewer threads.**
  Independent frequency blocks and range-dependent profiles now solve side by
  side from two threads instead of eight, and a solve that finishes early lends
  its threads to those still running. Solver-only on an Apple M4 Pro, the
  101-frequency broadband example runs 1.8, 2.5, 3.3 and 4.0 times faster at 2,
  3, 4 and 6 threads, and the Gulf examples 1.1–1.4 times faster. Uneven
  sequences that used to leave threads idle gain at 8–14 threads too, for
  example a nine-frequency Munk sweep 1.75 times at 14 threads. On an Intel Core
  i5-14600KF (WSL2), broadband runs 1.7–3.1 times faster at 2–6 threads. Results
  are bit-for-bit unchanged, and single-frequency runs are within noise.
  Finished results now wait in memory from two threads, aiming at about
  128 MiB (see the next entry), so use one thread when memory is tight.
  Sequences with finite elastic layers still solve in order.
- **KRAKEN memory stays near its target when results grow with frequency.**
  With two or more threads, KRAKEN decides how many frequencies to solve ahead
  by predicting each one's result size from the mode counts so far, instead of
  judging it by the largest result so far. Mode counts grow with frequency, so
  the old rule let several times the intended 128 MiB of finished results
  wait in memory. Solver-only on an Apple M4 Pro, sixteen deep-water
  frequencies at 200 Hz after one at 5 Hz, with 5001 mode sample depths, now
  peak at about 77 MiB on two threads and 120 MiB on fourteen, down from 272
  and 562 MiB; a 25–400 Hz sweep peaks at 83–136 MiB, down from 193–616 MiB.
  Such sequences solve fewer frequencies at once, so they take 1.07–1.10 times
  as long at 4 threads and 1.23–1.32 times at 14, about as long as sequences of
  equally large results already took. Falling frequencies run up to 1.05 times
  faster. Results are bit-for-bit unchanged, and every other input we checked,
  including all examples and test fixtures, is scheduled exactly as before.
- **A warning when boundary shape materials ignore the attenuation settings.**
  As in BELLHOP, the `ap` and `as` of boundary materials that change with range
  (long-format `.ati`/`.bty` files, or seven-column JSON `shape.points`) are
  always in dB per wavelength, without volume attenuation. The JSON reference
  said that `attenuation.unit` applied to every `ap` and `as`; it now names the
  ones it applies to. BELLHOP cases with boundary materials and another unit or
  a volume model now warn `BH1005`. Results are unchanged.

**Compatibility**

- New BELLHOP warning `BH1005`. Exit codes and results are unchanged.

## 0.6.3 — 2026-11-12

- **Faster fluid KRAKEN root refinement.** Up to 16 shooting lanes take the
  next mode as soon as one finishes, and endpoint evaluations and final count
  checks are packed across modes. Each mode keeps its original refinement steps,
  stopping rule and fallback; results are bit-for-bit unchanged. With the
  x86-64-v3 CLI on an Intel Core i5-14600KF (WSL2), whole
  `kraken run --threads 1 --no-sync` runs take 0.85–0.86 of their previous time
  for Munk and surface duct, and 0.94–0.95 for broadband and Gulf. One-thread
  solver-only runs on an Apple M4 Pro are 1.2–1.5 times faster. Elastic KRAKEN
  and KRAKENC searches are unchanged.
- **Faster finite elastic KRAKEN layers.** Their transfer now keeps its state
  in real arithmetic and skips unit rescaling; KRAKENC's complex arithmetic is
  unchanged. On one thread, the elastic-sediment example's solver-only run is
  about 1.77 times faster on an Apple M4 Pro, and its whole
  `kraken run --threads 1 --no-sync` with the x86-64-v3 CLI about 1.45 times
  faster on an Intel Core i5-14600KF (WSL2).
  Results are bit-for-bit unchanged.
- **Faster adiabatic range-dependent KRAKEN FIELD.** Adiabatic FIELD now adds
  modes for eight receiver ranges at once, without changing their addition
  order. With the x86-64-v3 CLI on an Intel Core i5-14600KF (WSL2), Gulf's whole
  `kraken run --threads 1 --no-sync` takes 0.71 of its previous time; its
  one-thread solver is about 1.15 times faster on an Apple M4 Pro. Results are
  bit-for-bit unchanged. See the
  [measurement record](docs/history/kraken-rd-field-lanes.md#adiabatic-lanes-on-14fd4b1).
- **Less KRAKEN heap churn.** Mode shapes reuse worker-local scratch and share
  each mesh's off-diagonal coefficients. On Linux, glibc no longer returns the
  heap to the kernel after every batch of modes and faults it back in on the
  next. One-thread adiabatic FIELD also writes receiver rows directly into the
  result. With the x86-64-v3 CLI on an Intel Core i5-14600KF (WSL2), whole
  `kraken run --threads 1 --no-sync` runs take 0.72 of their previous time for
  surface duct, 0.74 for Munk and 0.87 for Gulf, with 76–87% fewer page faults.
  Sweeps using `run-many --workers 20 --threads 1 --no-sync` take 0.78 and 0.72
  of their previous time for surface duct and Munk. All adapters share the
  allocation reduction; speedups depend on the workload. Results are bit-for-bit
  unchanged.
- **Faster fine-mesh fluid KRAKEN refinement.** As in Fortran KRAKEN, meshes
  after the second now start each root from the earlier meshes' raw roots. Each
  local bracket must be certified by Sturm counts, and any failure falls back to
  the full-interval search. On one thread, the broadband example's solver is
  about 1.24 times faster on an Apple M4 Pro, and its whole `kraken run` with the
  x86-64-v3 CLI about 1.13 times faster on an Intel Core i5-14600KF (WSL2).
  Full-precision modal wavenumbers change by at most `1.4e-13 rad/m` across the
  checked fixtures and examples. Over that inventory, single-precision
  wavenumbers and FIELD pressures stayed byte-identical, and so did the MOD files
  in the CLI comparisons; other inputs can show small MOD and FIELD differences
  where a value crosses a rounding boundary. Mode counts and thread-count
  identity are preserved. Elastic KRAKEN, KRAKENC and the first two meshes keep
  their existing searches. See
  [fluid root search](docs/development/kraken-internals.md#fluid-root-search).
- **Fewer filesystem calls in KRAKEN output.** A multi-frequency run keeps
  its shared MOD and SHD files open between frequencies when the open-file
  budget allows, and counts its output quota from the bytes it writes instead
  of checking file sizes after every frequency. Path checks no longer resolve
  output names that don't exist yet, and results are read back for hashing in
  128 KiB instead of 8 KiB reads. On Linux, the 101-frequency broadband example
  now makes 26 `statx` and 17 `openat` calls instead of 630 and 217, and 497
  system calls in all instead of 1,660; the Gulf example makes 949 instead of
  1,994. This matters most on parallel and network filesystems, where each such
  call can be a round trip to a metadata server. On the local disk of an Intel
  Core i5-14600KF (WSL2), broadband runs and sweeps take 0.95–0.98 of their
  previous time; on an Apple M4 Pro, a broadband run takes 0.76. Under a tight
  `ulimit -n`, the files are closed and reopened between frequencies as before.
  Outputs, manifests, reports, status records and diagnostics are unchanged.
- **Faster macOS sweeps of small `--no-sync` cases.** On macOS, at most four
  `--no-sync` publications in a process now create their scratch, install and
  clean up at once; solving and writing stay fully parallel. With more workers
  doing those filesystem steps together, the kernel contended until throughput
  collapsed. On an Apple M4 Pro, a 3,000-case Pekeris `run-many --no-sync`
  sweep took 0.46–0.61 of its previous time with 14 workers, the default there,
  and 0.51–0.79 with 10, in two independent measurements; with up to six
  workers it was unchanged within noise. The cap is per process. Durable
  publications, Linux and Windows are not capped, and what each case writes and
  reports (outputs, manifests, status records and diagnostics) is unchanged.
- **Opt-in `--no-sync` for scratch output.** KRAKEN and BELLHOP `run` and
  `run-many` can skip per-file syncs and Apple's shared drive-cache flush.
  The default stays durable; verification, quotas, locks, backups, installation,
  rollback, cleanup and status formats are unchanged. After an OS crash or power
  loss, results may be empty, truncated or missing even though they were
  installed and recorded as `ok`. Resume still rehashes every artifact, but does
  not upgrade skipped results' durability; damaged files can require manual
  recovery. A process-only stop, including a scheduler time limit or `scancel`,
  does not discard completed results from the still-running OS's cache; an
  interrupted publication can leave scratch or locks in either mode. Without
  syncs, Pelagic also cannot see a write error that the OS hits later. See
  [scratch sweeps](docs/guide/cluster.md#disposable-scratch-sweeps) and
  [crash recovery](docs/guide/cluster.md#recovery-after-a-node-crash).
- **Patch releases can add features.** Under the revised
  [version rules](docs/development/interface-contract.md#version-rules), a
  patch release may add to a public interface, such as a new CLI flag or
  optional argument, if every existing use keeps working as before. Changing or
  removing a public interface still needs a minor release.

**Compatibility**

- New CLI flag: `--no-sync` on KRAKEN and BELLHOP `run` and `run-many`.
  Without it, behaviour is unchanged. The result manifest (v1) and the
  `run-many` status file (v1) are unchanged and do not record the flag.

## 0.6.2 — 2026-11-09

- **Faster coupled range-dependent KRAKEN FIELD.** Coupled FIELD now adds the
  modes of up to 16 receiver ranges that share a profile at once, as
  range-independent FIELD already does. On one thread of an AMD EPYC 7B13,
  solver-only runs of the Gulf coupled example are 1.38 times faster with the
  default build and 1.30 times faster with the x86-64-v3 build. The other
  examples, including adiabatic FIELD, take about the same time. Results are
  bit-for-bit unchanged. See the [measurement record](docs/history/kraken-rd-field-lanes.md).
- **Faster durable CLI output, especially on Linux.** A result's files are now
  synced concurrently, up to 16 at a time, instead of one after another, in
  single `run` and in `run-many`. Each file still gets its own sync, so the
  durability guarantee is unchanged. Sync helpers leave room for a sweep's own
  open files: under a tight `ulimit -n`, each worker syncs one file at a time,
  as before. The CLI also raises its soft open-file limit to the hard limit at
  startup. Indicative measurements against the previous `main`, at one solver
  thread per case with legacy output into fresh result directories, on an AMD
  EPYC 7B13 Linux VM (overlay filesystem): 100 separate Pekeris runs, one after
  another, were 2.1 times faster; `run-many` sweeps of 200 Pekeris cases 1.6 to
  2.9 times faster at 1 to 24 workers; surface-duct sweeps 1.1 to 1.2 times; and
  one 101-frequency broadband result of 204 files 3.9 times faster. Such results
  now come from multi-profile runs, which keep indexed pairs; single-profile
  broadband runs write one shared pair. A 24-worker sweep that also writes HDF5
  took the same time. On a 14-CPU Apple M4 Pro, `run-many` workers that finish
  together share one drive flush: Pekeris sweeps on 8 and 14 workers were 1.2
  and 1.5 times faster, and the 204-file result 1.3 times. New result directories
  on Linux and macOS are staged beside the destination and renamed into place in
  one step. See
  [publication and interrupted batches](docs/guide/native-output.md#run-many-barriers-and-interrupted-batches).
- **Faster fluid KRAKEN root search.** Fluid problems now isolate modes with
  shared Sturm-count bisections and refine each one with a safeguarded secant
  (Illinois) iteration, which Sturm counts then check. A mode that fails any
  check uses the previous exact bisection. On one thread of a 14-CPU Apple M4
  Pro, solver-only runs are about 1.3 times faster for surface duct, 1.4 times
  for Gulf, 1.7 times for Munk and 1.9 times for broadband. Results are no
  longer bit-for-bit those of the previous release. Across the changed examples,
  the largest per-example 99th-percentile transmission-loss change is 0.0003 dB.
  Single cells at pressure nulls (below 1e-10 of the field's peak) change by up
  to 74 dB, and the largest such difference from the pinned Fortran reference
  falls from 69.4 to 37.8 dB. Mode counts are unchanged, results are still
  identical across thread counts, each refinement mesh costs the same against
  the work limit, and elastic KRAKEN and KRAKENC keep their existing search. See the
  [measurement record](docs/history/kraken-fluid-roots.md).
- **Faster fluid KRAKEN shooting.** The shooting function behind that search
  now keeps its eight lanes in registers and rescales growing values out of
  line. On one thread of an AMD EPYC 7B13, solver-only fluid runs are 1.02 to
  1.24 times faster with both the default and the x86-64-v3 build: Gulf about
  1.07 times, surface duct 1.13, broadband 1.2 and Pekeris 1.2. Elastic KRAKEN
  and KRAKENC are unchanged. Results are bit-for-bit those of the new root
  search. See the [measurement record](docs/history/kraken-fluid-roots.md#shooting-kernel).
- **Optional Linux x86-64-v3 CLI for clusters.** A separate `linux-x64-v3`
  archive is built for CPUs with AVX2, FMA and BMI2. On an AMD EPYC 7B13,
  one-thread solver runs are about 1.02 to 1.47 times faster, with
  byte-identical results across the measured inventory. Existing archives,
  Python wheels and MATLAB's bundled CLIs are unchanged. Older CPUs must use
  the baseline archive; see
  [CPU checks and source builds](docs/guide/cluster.md#choose-a-linux-x86-64-build).
- **Faster KRAKEN FIELD on Apple silicon.** Range-independent FIELD now sums
  16 ranges per loop instead of 8. On one thread of a 14-CPU Apple M4 Pro,
  solver-only runs are about 1.5 times faster for the large Munk benchmark,
  1.2 times for surface duct and layered seabed, and 1.15 times for elastic
  sediment. On an AMD EPYC 7B13 they take about the same time. Results are
  bit-for-bit unchanged.
- **Faster CLI result publication.** In interleaved local measurements on a
  14-CPU Apple M4 Pro, KRAKEN broadband runs are about 2 times faster end to end,
  and Gulf runs on 14 threads about 1.5 times. Sweeps of 200 Pekeris cases on
  14 workers are about 2.2 to 2.5 times faster with native output and 1.6 to 1.9
  times with HDF5. Sweeps of 50 surface-duct cases on 14 workers are about 1.6 to
  1.8 times faster. Durability, input protection, quotas and rollback are
  unchanged. Results and native output bytes are unchanged; HDF5 datasets and
  attributes are unchanged (its container bytes already vary between runs).
- **Faster BELLHOP ray tracing and multi-threaded runs.** On a 14-CPU Apple M4
  Pro, arrival and eigenray runs solve about 1.5 times faster on one thread, and
  hat-beam fields about 1.2 times. With several threads, workers keep tracing
  while results are applied, so runs solve 1.2 to 2 times faster on 4 threads and
  1.4 to 2.4 times on 10. End to end, `pelagic bellhop run` on the benchmark cases
  is up to 1.34 times faster on one thread and 1.1 to 1.35 times on 14. Peak
  memory is unchanged. Results were bit-for-bit unchanged on that machine. See the
  [experiment record](docs/history/bellhop-trace-and-scheduling-experiments.md).
- **Faster BELLHOP geometric-Gaussian fields.** On a 14-CPU Apple M4 Pro,
  `pelagic bellhop run` on field cases is about 1.4 times faster on one thread and
  1.2 to 1.3 times faster on 14, end to end. Arrival runs take about the same time.
  Results were bit-for-bit unchanged on that machine. See the
  [experiment record](docs/history/bellhop-performance-experiments.md).
- **Explicit real-KRAKEN mode reuse in Rust.** Prepare an immutable modal
  solution once, then synthesize range-independent fields at new receiver
  ranges and horizontal offsets without repeating the modal solve. All other
  inputs remain frozen, including `max_range_m`, so choose it for the farthest
  range you will query. Queries use the existing arithmetic and limits. See
  [mode reuse](docs/kraken/prepared-modes.md). Existing solve APIs are unchanged.
- **Unused single-file HDF5 functions removed from Rust.** Nothing in this
  repository called `output::bellhop::write_hdf5_atomic`, `output::kraken::run_legacy`
  or `output::kraken::run_json`; the CLI already publishes through result
  directories, and its behaviour does not change.

**Compatibility**

Three of these change public interfaces: the native output filenames, a
diagnostic `field`, and the codes and fields of Python's load diagnostics.
Making them in a patch release is an exception to the
[interface contract](docs/development/interface-contract.md), under which only a
minor release may change a public interface before 1.0. Message wording is not
a public interface.

- Multi-frequency KRAKEN/KRAKENC native output now uses one `CASE.mod` and one
  `CASE.shd`, in Fortran's multi-frequency layout, when every block has exactly
  one profile and shares the native headers and source/receiver grids. All
  single-profile broadband `.env` inputs qualify. Multi-profile runs retain
  byte-identical `CASE.fNNNN.mod/.shd` pairs so unmodified pinned FIELD and MATLAB
  mode readers can traverse them; incompatible headers also retain indexed pairs.
  This applies to the CLI and Python; consumers should use the manifest rather
  than assume indexed filenames. Single-frequency bytes and HDF5 are unchanged.
- KRAKEN `run` and `run-many` now report a JSON solver mismatch under the field
  `kraken.solver`, the JSON path, as `validate` and `export` already did. It was
  `mode_solver`.
- KRAKEN `validate`, `export` and `run -` now word a read failure as
  `unable to read input: ...`, as `run FILE` already did.
- Python `pg.kraken.load` of a JSON file now reports what the CLI does.
  Diagnostics name the real path instead of `request.json`. A solver mismatch has
  the field `kraken.solver`, the CLI's message and a source location, and is
  reported before the 1 MiB check on the case's canonical form. A file that cannot
  be opened was already `KR0001`, but a failure after opening it, such as non-UTF-8
  content, was `PG0001` and is now `KR0001` too. Both now have a source location and
  the `unable to read input:` prefix. The `flp` rejection has the CLI's message and
  a source location.

## 0.6.1 — 2026-11-02

- **Small KRAKEN solves no longer start threads they cannot use.** Mode search,
  mode shapes and FIELD stay on the calling thread when the work is too small to
  repay starting workers. The Pekeris example is about 10% faster on 4 and 14
  threads. Results are bit-for-bit unchanged.
- **Faster KRAKEN mode shapes.** Real KRAKEN and KRAKENC compute first-mesh mode
  shapes in parallel, and real KRAKEN fluid modes share each pass over the mesh
  in fours. On a 14-CPU Apple M4 Pro, the surface-duct and Gulf examples are about
  10% faster on one thread and 2.1 to 2.7 times faster on 14. Results are
  bit-for-bit unchanged. More threads hold more shape scratch: up to 64 MiB in
  all, then about 60 bytes per mesh row per thread.
- **Faster range-independent KRAKEN FIELD.** Modal sums for eight ranges now
  share a loop, which the compiler packs into vector instructions. A 962,000-point
  Munk field is about 14% faster on one thread. Each range still adds its modes in
  the same order, so results are bit-for-bit unchanged.
- **KRAKEN frequencies and range-dependent profiles run side by side on eight
  or more threads, where they are independent.** After the first, they share the
  threads, and results still arrive in order. On 14 threads, the 101-frequency
  broadband example is about 7.7 times faster than in 0.6.0, and the Gulf example
  goes from 2.2 to 3.2 times faster. Real KRAKEN with finite elastic layers or an
  elastic surface half-space stays one at a time, because each solve continues
  from the last. Results and diagnostics are bit-for-bit unchanged. In exchange,
  about 128 MiB of finished results can wait their turn: streaming 64 mid-size
  frequencies on 14 threads now peaks at 175 MiB rather than 19 MiB.
- **Faster KRAKEN mode search.** The interior of each Sturm count now uses packed
  divides, with no CPU-specific build or unsafe code. On one thread of the same
  machine, the surface-duct, broadband and Gulf examples are 1.3 to 1.5 times
  faster. Each lane performs the same IEEE operations in the same order, so results
  are bit-for-bit unchanged.
- **KRAKEN on x86-64.** On a 9-CPU AMD EPYC 9V74 cloud VM, this release's KRAKEN
  changes together make heavy cases 1.76 to 2.32 times faster on one thread and
  2.41 to 3.88 times faster on 9, and the broadband example 8.02 times faster on 9.
  Results are bit-for-bit unchanged there too.

## 0.6.0 — 2026-10-29

- **Multi-threaded solves with unchanged results.** BELLHOP shares the rays of
  each source between threads. KRAKEN shares its mode search and FIELD
  receivers. Results and diagnostics are bit-for-bit the same as with one
  thread, and every native and HDF5 product of the examples is unchanged. On a
  14-CPU machine, `pelagic bellhop run` on the field examples is 5 to 8 times
  faster, and a 960,000-point KRAKEN field 25 times faster. One thread uses the
  same memory as before. More threads let BELLHOP hold up to 256 MiB plus
  32 MiB per thread of ray records, whatever the grid size.
- **Faster KRAKEN FIELD on one thread.** Modal phases are computed once per
  range instead of once per receiver, and range-dependent FIELD finds each
  receiver's mode-shape samples once per profile. With one thread that
  960,000-point field is 4 times faster, and the Gulf of Mexico example 1.8
  times faster.
- **Faster KRAKEN mode search.** Each pass over the mesh now advances the
  bisection of up to eight modes instead of one, so their Sturm counts
  overlap. Results are bit-for-bit unchanged. With one thread on an Apple M4
  Pro, `pelagic kraken run` is 3.3 times faster on the surface-duct example,
  2.7 times on the 960,000-point field and 1.8 times on the Gulf of Mexico
  example.
- **Faster range-dependent KRAKEN FIELD.** Adiabatic and coupled FIELD
  interpolate each receiver depth's mode shapes once per profile instead of
  once per range, and share receiver depths and adiabatic range factors
  between threads. Results are bit-for-bit unchanged, and peak memory stays
  within 3 MiB of before. On an Apple M4 Pro, `pelagic kraken run` on the Gulf
  of Mexico example takes 0.17 s instead of 0.30 s with one thread and 0.12 s
  instead of 0.27 s with all 14; the coupled example takes 0.19 s instead of
  0.22 s, and 0.11 s instead of 0.16 s.
- **Faster BELLHOP geometric beams.** Hat and Gaussian geometric beams in
  Cartesian coordinates find the receiver depths each ray segment can reach
  by binary search when the depths are in increasing order, instead of testing
  every depth. Each coherent contribution also skips `exp(0) = 1` when the
  medium has no attenuation. Results are bit-for-bit unchanged. With one
  thread on an Apple M4 Pro, `pelagic bellhop run` on the Munk and seamount
  examples is 1.2 times faster, and on a 401 × 1001 field 1.6 times.
- **Thread controls.** The CLI takes `--threads N` or `PELAGIC_THREADS` and
  defaults to the available CPUs. Python adds `case.run(threads=)` and
  `run_many(..., threads=)`, which by default shares the CPUs between workers.
  MATLAB adds `run(c, 'Threads', n)`. `pelagic-server` adds
  `BELLHOP_SOLVER_THREADS`, which defaults to one thread per request.
- **Python sweeps split the CPUs by themselves.** `run_many` starts one worker
  per case, up to one per available CPU, and gives each solve the CPUs left
  per worker. On a 14-CPU Apple M4 Pro, 28 Gulf of Mexico cases take 0.8 s
  instead of 5.7 s with the previous default of one worker. With
  `return_exceptions=True`, a failed case's `PelagicError` is yielded in its
  place and the other cases carry on.
- **`pelagic bellhop run-many` and `pelagic kraken run-many`** solve many
  cases in one command, each into `DIR/<stem>/` exactly as `run` writes it.
  Cases come from files, directories or `--list`. A failed case doesn't stop
  the others. Each case adds a line to a status file, and `--resume` skips
  cases whose input files, options and results are unchanged. `--shard I/N` splits
  the cases between the tasks of a cluster job array. By default the CPUs are
  split between cases as in Python: 28 Gulf of Mexico cases take 1.1 s,
  against 6.6 s running them one after another with `pelagic kraken run`.
- **MATLAB sweeps with `runMany`.** `pelagic.bellhop.runMany` and
  `pelagic.kraken.runMany` solve a cell array of case structs or file paths
  with one `run-many` call, sharing the CPUs between cases without the
  Parallel Computing Toolbox. Results come back in input order, as `run`
  returns them. A failed case leaves `[]` and an entry in the second output,
  `failures`; with one output, the first failure is thrown after every case
  has finished. `'Output'` keeps the result files. It works in Octave too. 28
  Gulf of Mexico cases take 2.0 s, against 7.5 s in a loop of `run`.
- **Cluster sweeps guide.** [Sweeps on a cluster](docs/guide/cluster.md)
  covers Slurm and PBS job arrays with `run-many --shard --resume`, CPU
  binding, memory sizing, resubmitting killed tasks, and `xargs` or GNU
  `parallel` on one machine. New examples: `examples/cli/slurm-sweep.sh`, run
  shard by shard in CI, and `examples/cli/sweep-status.py`, which lists done,
  failed and missing cases, and cases whose status files disagree.

**Compatibility**

- The CLI, Python `case.run()` and MATLAB `run` now use every available CPU by
  default. Set `--threads 1`, `PELAGIC_THREADS=1` or `threads=1` to keep the
  previous single-threaded behaviour, for example when running many processes
  side by side.
- Python `run_many` now defaults to one worker per case, up to the CPU count,
  instead of one worker, so it can hold that many results in memory. Pass
  `workers=1` for the previous behaviour.
- New public format: the `run-many` status file, version 1, also reported by
  `pelagic version --json` as `run_many_status_version`. New code `PG0404`:
  the status file could not be written.

## 0.5.0 — 2026-10-25

- **Case JSON version 2**, designed to be written by hand. It follows the
  `.env` with names instead of positions: `media` with sound-speed rows
  `[depth, cp, cs, rho, ap, as]`, `surface`/`bottom` boundaries, `source`,
  `receivers`, and a `bellhop` or `kraken` block. Lists can be generated from
  their end points (`{"from": 0, "to": 100, "count": 501, "unit": "km"}`),
  defaults follow the `.env`, and BELLHOP and KRAKEN share names and units.
  `munk-tl.json` drops from 271 lines to 79; the 101-frequency KRAKEN
  `broadband.json` from 5459 to 42.
- **KRAKEN JSON keeps the loss recipe.** Losses are stored in the `.env` unit,
  with the volume model and power law, and are converted for each frequency by
  the same code as `.env` input. A broadband case is one environment and a
  frequency grid; range-dependent profiles list only what they change.

**Compatibility**

- Case JSON is now schema version 2 (`"pelagic": 2`, plus `"model"`), for both
  models. Version 1 documents are no longer read: re-export them from their
  `.env` files with `pelagic bellhop export` or `pelagic kraken export`.
  `pelagic version --json` reports `case_schema_versions` of 2.
- Python `Case.to_dict()`/`from_dict()` and MATLAB `load`/`run` structs use the
  version 2 field names. Validation diagnostics name version 2 JSON paths, such
  as `bellhop.angles` and `media[0].ssp`.
- Units changed where version 1 differed between models: BELLHOP density is
  g/cm³ (was kg/m³), and KRAKEN reflection-table phase is degrees (was radians).
- KRAKEN JSON has one FIELD geometry for all frequencies. Version 1 allowed
  geometry, profiles and solver settings to differ per frequency block.
- The MATLAB codec no longer needs `+internal/array_fields.m`, which is removed.

## 0.4.1 — 2026-10-23

- **Examples:** 24 ready-to-run cases, each as Acoustics Toolbox files and as
  JSON. They cover rays, eigenrays, arrivals, bathymetry and altimetry,
  reflection tables, beam patterns, elastic, layered, ice-covered and rough
  boundaries, leaky modes, range-dependent adiabatic and coupled modes, and
  broadband pulses. There are 16 Python, 8 MATLAB, command-line and HTTP
  scripts, all run in CI.
- **Documentation reorganized:** getting started, separate Python, MATLAB and
  CLI guides, troubleshooting with error codes, and maintainer guides for
  releases and interface stability.

**Fixed**

- The arlpy backend returned wrong range coordinates (the DataFrame's columns)
  from `compute_transmission_loss`. arlpy 1.9 reads receiver ranges as float32,
  but Toolbox v2023.5 `.shd` files store them as float64. Pressure values were
  correct.

**Compatibility**

- `examples/field-g.json` moved to `examples/cases/bellhop/field-g/field-g.json`,
  and `examples/kraken-pekeris.json` to `examples/cases/kraken/pekeris/pekeris.json`.

## 0.4.0 — 2026-10-23

- **Python package** on PyPI (`pip install pelagic`). Runs BELLHOP and
  KRAKEN/KRAKENC in-process and returns read-only NumPy results. Includes
  parallel sweeps (`run_many`) with Ctrl-C cancellation, native file output
  without HDF5, pandas/xarray conversion and an opt-in arlpy 1.9 backend.
- **MATLAB/Octave toolbox** (`pelagic-vX.Y.Z.mltbx`), with the CLI for all five
  platforms bundled.
- **macOS and Linux CLI downloads**, alongside Windows.
- **CLI machine protocol:** `-` reads JSON from stdin, `--diagnostics json`
  gives NDJSON diagnostics, `pelagic version --json` reports versions, and
  there is a new `pelagic kraken validate`.
- `CITATION.cff` for citing a release.

**Compatibility**

- Case JSON v1, BELLHOP HDF5 v3 and KRAKEN HDF5 v1 are unchanged.
- Diagnostic `field` names now match the JSON schema:
  - `frequency` → `frequency_hz`
  - `run_options.beam_family` → `run.beam_family`
  - `trace.launch_count` → `trace.launch_angles_degrees`
- Malformed JSON now reports the offending path instead of `json`. Codes and
  exit codes are unchanged.

## 0.3.0 — 2026-10-16

- Rough fluid interfaces (surface, internal, bottom) in KRAKEN and KRAKENC.
- More reliable KRAKENC mode discovery for separated ducts and rigid tops.
- Five BELLHOP beam-normalization and precision fixes. Non-finite scaled
  fields are rejected (`BH0302`).

**Compatibility**

- Existing JSON v1 cases are unchanged and default to smooth interfaces.
- KRAKEN HDF5 v1 gains additive roughness attributes.

## 0.2.0 — 2026-10-07

- One `pelagic` CLI for BELLHOP and KRAKEN/KRAKENC, with legacy or JSON input.
- Native `.ray`/`.arr`/`.shd`/`.mod` output alongside HDF5
  (`--format legacy|hdf5|both`), and protected result directories.
- Windows x64 download.

**Compatibility**

- The old per-solver executables are replaced by `pelagic bellhop` and
  `pelagic kraken`.
- `--output` names a directory, and `--overwrite` is removed.
- Native files are now the default; use `--format hdf5` for the previous
  output.

## 0.1.0 — 2026-09-18

First release, as `bellhop-rs`: BELLHOP 2D with legacy and JSON input, HDF5
output and an HTTP server.
