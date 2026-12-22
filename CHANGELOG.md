# Changelog

## Unreleased — FeynKit observable protocol 5 (fresh deployment)

- Process evaluators return samples only as binary rows. The selected-output contract
  is now `gammaboard-evaluation-v4`: `initialize` no longer lists
  `evaluation_encodings`, `evaluate` takes no `encoding`, and the result is the binary
  block plus an optional `observable_schema`; the row layout is that of the former
  `gammaboard-evaluation-binary-v3`. The JSON `samples` response is gone, with the
  Python SDK's `json_response`, `BINARY_ENCODING` and `ObservableContribution.to_dict`,
  the GammaLoop worker's `--observable-format`, the synthetic wrapper's `--format`,
  the A/B benchmark's `--observable-format` and the checker's JSON/binary comparison.
  Rebuild workers with the SDK; a `v3` worker is refused at start-up. The hepkit
  cancellation audit, which inspected JSON contributions, is removed.
- GammaLoop is no longer compiled into the default build. The default features are
  now `symbolica` (FeynKit observables included); a default service runs GammaLoop
  through the [process worker](process_api/examples/rust_gammaloop/README.md). That
  worker is now its own crate, `gammaboard-gammaloop`, which depends on GammaLoop and
  the Rust SDK but not on GammaBoard; build it with
  `cargo build -p gammaboard-gammaloop --features gammaloop` (binary
  `target/<profile>/gammaloop_process`, no longer a Cargo example). The crate also
  holds the GammaLoop run-card settings and state inspection, which GammaBoard uses
  from it. The in-process backend is an adapter over the same evaluator and remains
  available with `--features gammaloop`,
  `GAMMABOARD_BACKEND=gammaloop` or `nix develop .#gammaloop`; `nix develop` alone
  now selects `symbolica` and has no FORM. Slurm images and the physics workflow
  enable the feature explicitly and behave as before.
- Rust process workers have an SDK: the `gammaboard-process` crate in
  [`process_api/rust`](process_api/rust/README.md), usable as a Git dependency. It has
  the four role traits and runners of the Python SDK, the batch and evaluation codecs,
  and the `gammaboard-jsonrpc-v10` transport. GammaBoard takes `Domain`, the protocol
  and encoding names, the frame limits, the log sentinel and the frame writer from
  it, so `gammaboard::utils::domain` is now `gammaboard::Domain` and friends. The
  shared example sources `process_api/examples/common/{wire,batch}.rs` are removed;
  the Rust evaluator, GammaLoop and FastSecDec workers and the synthetic and transport
  benchmarks use the crate. The FastSecDec worker now implements the SDK's
  `Evaluator` trait and is served by `serve_evaluator`; its hand-written request
  loop and batch decoder are gone.
- GammaBoard and the Rust SDK share one implementation of the process protocol.
  GammaBoard now uses the SDK's `Feedback`, `StratumAssignments`,
  `EvaluatorDescriptor`, `EvaluationRequest`, `ScalarProjection`, `SampleDetails`
  (as `SampleEvaluation`) and `SampleDiagnostics`, its `BatchCodec` in all four
  process adapters, its evaluation row reader, and its new `client` module
  (request envelopes, reply parsing, `initialize`, acknowledgements) with
  `wire::read_frame_with` for framing. Removed from GammaBoard:
  `evaluation::wire::Encoder` (use the SDK's `EvaluationEncoder`, with
  `wire::response_batch` to convert host samples), `EvaluatorDescriptor::plan` and
  `EvaluationRequest::validate_sample` (now `evaluation::contract::plan` and
  `validate_sample`), and the hand-written batch packers, offset parsers and frame
  reader. `Feedback::new` validates; use `Feedback::from(values)` for unstratified
  values. `TrainingProjection` in the GammaLoop worker crate is the SDK's
  `ScalarProjection`. Behaviour changes: JSON batches returned by materializers and
  batch transforms are now validated against the domain, and the message for an
  unsupported component is `unsupported evaluation components: …`.
- The Python SDK runs on the Rust SDK. `gammaboard_process._native`, built with
  PyO3 and maturin, provides frame parsing with the protocol's size limits, batch
  validation, the evaluation row codec and descriptor and request validation;
  installing from source therefore needs a Rust toolchain, and a checkout that is
  imported through `PYTHONPATH=process_api/python/src` needs
  `python -m pip install -e ./process_api/python` first. There is no Python
  implementation of the codecs; see the [SDK README](process_api/python/README.md#the-compiled-module).
  `EvaluatorDescriptor.scalar_projection` accepts `{"component": name}`, incoming
  frames over the size limits are refused, and `BatchCodec.offsets`, `rows` and
  `validate` are gone. CI builds and tests abi3 wheels.
- Dashboard panel actions are removed: no panel declared one. `PanelSpec.actions`,
  the `panel_actions` request field and the dashboard's pending-action queue are gone.
- Removed API that only tests called: `api::nodes::auto_assign_run` (the service
  starts runs through `PgStore::try_start_run`), `stop_all_nodes_gracefully`,
  `PgStore::offline_nodes` (use `worker_views`), the two-argument
  `reserve_worker_launch` (`reserve_worker_launch_with_args` takes its name),
  `ControlPlaneStore::{resume_worker_pool, starting_pool_assignments}`,
  `parse_run_add_config_toml_with_replacements`, `ServerConfig::security_warnings`,
  `FpControlChange::enables_flush_to_zero` and
  `AccumulatorState::{empty_scalar, empty_vector}`.
- Benchmarks: the paired hepkit main-versus-candidate study and the synthetic
  52-case matrix, paired, consolidated three-version and captured-NLO replay studies
  are removed with the `hepkit_pipeline`, `hepkit_covariance` and `capture_replay`
  examples and the `benchmark::hepkit` module. Their inputs were never in the
  repository. The `synthetic` and `hepkit` smoke harnesses stay.
- Evaluator builds and GammaLoop calls still restore the thread's MXCSR, and now
  also log a warning the first time native code changes it at each call site. The
  warning names the bits that changed (FTZ, DAZ, rounding, exception masks) and
  gives the MXCSR values before and after.
- The GammaLoop preparation helper writes `gammaboard.provenance` (schema 1) into the
  state. It records the compiler version, the integrand compile flags, and any
  `crtfastmath.o` in the libraries. Evaluator builds and `gb local run validate` warn
  when fast-math flags were compiled by GCC before 13. They also warn when the
  provenance is unknown and the build changed the floating-point environment.
  States without the file remain readable.
- `gb local batch replay BATCH_ID` evaluates a stored batch again with its task's
  evaluator, read-only. Options choose the build thread or a fresh thread, another
  GammaLoop state, or a forced MXCSR value. The report gives the outcome and the
  floating-point environment at each step. It also gives two validations: one on
  the evaluation thread, and one with the IEEE default environment, as at
  submission.
- Slurm/hybrid images move to Debian 13 (trixie): g++ 14, which no longer links
  `crtfastmath.o` into fast-math libraries, plus PostgreSQL 17, Python 3.13 and
  the trixie build of Apptainer 1.5.0. A managed database directory from an
  earlier image must be backed up and restored. States from the earlier image
  still load and are guarded. See the
  [Slurm guide](ops/slurm/README.md#debian-13-trixie-image).
- The unit evaluator gains `observables.weight_scale` and
  `emulate_fast_math_library` for reproducing subnormal-weight failures.
- GammaLoop draws are prepared with `EvaluationResult::prepare_observable_sample`
  (GammaLoop `91c6ffaca5b9` or later). A state prepared with smooth reference
  subtraction fills its moments observable from its smooth bins in a single
  pass, never also from the events, and Quad or Arb draws are summed at their
  own precision. Components such as `sigma_T = 5·M2 − M0` work in sample,
  raster and grouped tasks. A nonfinite smooth bin always fails its row. See
  [smooth-reference moments](docs/gammaloop-observables.md#smooth-reference-moments).
  GammaBoard now pins GammaLoop/FeynKit to `0871704c06`, which saves state
  format 28: regenerate native states.

- The [grouped evaluator](docs/group-mean.md) treats several correlated views as
  one independent draw for feedback, estimates, bin moments, stops and retries.
  A view that reports a numerical failure causes the batch to fail.
- GammaLoop components can combine bins from several observables on the same
  draw. A bin selector can name its observable explicitly. See the
  [component examples](docs/config.md).
- A GammaLoop draw flagged as NaN (a nonfinite value replaced by zero) or with
  a failed final stability level now fails requests for named observable
  components before its events are used, including scalar, vector and grouped
  tasks. Values-only and histogram requests still keep it and log its row and a
  SHA-256 of the evaluated point, at most 8 rows per call. Component rejections,
  nonfinite-value errors and other evaluation errors of a row carry the same
  locator. `gammaboard_gammaloop::GammaLoopEvaluator::set_warning_sink` also writes
  these warnings to a caller's stream. The process wrapper uses stderr. See
  [invalid native results](docs/gammaloop-observables.md#invalid-native-results).
- The opt-in GammaLoop evaluator setting `reject_flagged_rows = true` also fails
  values-only and histogram requests at such a draw, in the native evaluator and
  the process wrapper, with the same row locator. The default and stored default
  configurations and metadata are unchanged. Rust callers using exhaustive
  `GammaLoopParams` literals should supply `reject_flagged_rows: false` to
  preserve the previous behaviour. A retry evaluates the same draw again
  and normally fails at the same row.
- The opt-in GammaLoop evaluator setting `zero_flagged_rows = true` instead
  replaces such a draw by zero in every request, including named observable
  components, so long runs no longer fail on a rare flagged draw after their
  batch retries. Every requested component and the integrand details are zero,
  and histograms count an empty draw, never the flagged draw's events or smooth
  bins. The draw still counts in `count_nan_or_unstable`, and the worker logs a
  `zeroed a GammaLoop result flagged as NaN or unstable` warning with the same
  row locator. Nonfinite values and smooth bins still fail, and `group_mean`
  still rejects such a view. It cannot be combined with `reject_flagged_rows`.
  The native evaluator and the process wrapper share it, and run metadata
  records it only when set. Exhaustive `GammaLoopParams` literals should supply
  `zero_flagged_rows: false`. See
  [invalid native results](docs/gammaloop-observables.md#invalid-native-results).
- `gb run task raster` exports `plot_line` and `image` results as JSON on their
  parameter grid, with point coordinates and one array per component. See
  [raster slices](docs/local-cli.md#raster-slices).
- Slice plots offer a [signed log scale](docs/operations.md#signed-log-scale-of-slices)
  with an automatic or explicit linear threshold, so cancelling terms and their
  remainder are visible together. Line components have distinct colours, missing
  line values leave a gap instead of reaching zero, and image pixels keep binary64
  values, which previously overflowed or vanished outside the binary32 range.
- Run creation rejects `plot_line` and `image` geometries that do not fit the run's
  domain. Coordinates may lie outside the unit cube, as needed for
  [momentum-space slices](docs/config.md#integrand-slices-in-momentum-space).
- Process evaluators can request the total point weight on every call through
  [`input_weights`](process_api/protocol.md). The GammaLoop wrapper requires a
  host that supports this capability. Upgrade the host before using the new
  wrapper. The Python and Rust SDKs opt in per evaluator.
- Workers can recover their intended assignment across a short database
  outage. A replacement, pause or unassignment during recovery takes effect
  before work resumes. PostgreSQL checks sampler ownership and checkpoint
  generation on durable writes. Repeated run starts avoid locking the fleet.
- Slurm shutdown can confirm an acknowledged stop after the last HTTP response
  is lost by checking the matching final receipt and owned jobs.
- When a batch fails quickly, another active evaluator gets first chance at
  the retry. This limits repeated failures on a single worker.
- Workers check binary64 arithmetic before registering. A failing worker
  exits with the operation and the expected and observed bits. See the
  [arithmetic preflight](docs/operations.md#arithmetic-preflight) for limits.
- Performance telemetry is stored as additive series. Each report is one statement
  that adds the change since the worker's previous report to 2-second bins covering
  the task's last five minutes, to all-time bins (at most 600 per role, coarsened by
  merging pairs) and to the worker's lifetime and recent-weighted sums (decay
  τ = 60 s). Retained reports, the per-worker state and usage ledger, graph-bin
  rewrites and checkpoint performance copies are gone; panels add bins and divide the
  sums. Each report previously read and rewrote ~60 KB of worker state. With 16
  synthetic evaluators at the same throughput (~430 samples/s) their database
  connections fell from 257/188 KiB/s (up/down) to 110/58 KiB/s; a report now sends
  ~3 KB and receives a ~120 B reply.
- Finished campaign children are added once to a frozen campaign series, and a
  campaign view adds the children still running. This replaces the campaign
  performance mirror, its recent-interval timeline and its invalidation triggers.
  A late report of a finished child is added to both series; reopening, deleting or
  moving a child subtracts it.
- Recovery no longer rolls back telemetry: it advances the report generation and keeps
  bins, worker sums and database traffic. Recovering a task twice no longer panics
  when a worker absent from the checkpoint had reported database usage.
- The sampler's result poll lists the queue only through the first unfinished batch,
  plus uncached results beyond it, instead of every queued batch's status at each poll
  (sampler download 369 → 88 KiB/s in the same benchmark). Its evaluator fleet metrics
  are aggregated in SQL instead of downloading every node's latest metrics per report.
- Database traffic adds a **Telemetry / monitoring** category for the worker's own
  report publication, so the counter tracks the connection load more closely: it now
  accounts for 73–79% of the evaluator wire bytes across runs (previously 24–25%). Leases, control
  polling and protocol framing remain excluded.
- Dashboard: RSD and campaign mean/RSD/ESS histories draw uncertainty bands in each
  series' colour, like the estimate histories, instead of capped per-point error bars.
  Campaign Result views show progress, Result and the Sub-runs table before the history plots.
  Performance overviews share one order: Activity, Activity breakdown, Database payload
  traffic, Current resources, Campaign/Task totals, Measurement window. A task overview's
  former "Task totals and latest recorded resources" panel is split into Current resources
  and Task totals, and its accepted rate moves to a new Activity panel (`activity`,
  `task_totals`). The payload category selector sits in the traffic panel's title row.
  Diagnostics splits evaluator operations into recent-weighted (τ = 60 s) and lifetime
  tables (`evaluator_diagnostics`, `evaluator_lifetime`); table descriptions and column
  help explain the weighting. Traffic worker rows are recent-weighted, and choosing
  workers adds their own rates. Graphs state their bin width.
- `gb run performance --since` exports stored bins (history schema 3, tiers `recent`
  and `history`) instead of retained reports.
- The Python observables demo publishes FeynKit's flow-bin geometry (underflow ends at
  `x_min`, overflow starts at `x_max`); the host rejected its edgeless flow bins. The
  Python batch validator now reports wrong flow-bin geometry before the host does.
- Pin GammaLoop/FeynKit to `323cf460c3` (observable protocol 5, metadata schema 5,
  independent aggregates 3; state format 27 unchanged). FeynKit reports inconsistent
  moments as `InconsistentMoments`, which names the histogram, the location (bin,
  flow, total, dyadic node or bin pair), the failed check, the counts and both sums,
  and the validating thread's floating-point environment. `InvalidMoments` remains
  for structural failures only.
- Each completed batch must carry the evaluator's declared training projection and,
  when the descriptor has an observable schema, its observable definition. The
  first batch used to set both for the run, so a stale or misconfigured worker
  could finish first and make every correct batch fail. JSON evaluation responses
  are now pinned to the descriptor's schema as binary ones were.
- Dense observable snapshots whose sample counts differ from the batch's draw
  count are rejected when the batch arrives, instead of failing the next merge.
- The digest's primary histogram is the same however the state is stored: the
  first explicitly ordered discrete histogram by name, else the first by name.
- Campaign observables: layouts that differ only in bin labels combine; a
  histogram's sample count covers only the children in the estimate; and a
  coefficient change republishes the derived result even when no child changed.
- HwU export writes a discrete bin without edges as `[id, id + 1]`, as FeynKit
  does, so it imports back to the same bin.
- Native GammaLoop and Symbolica evaluators refuse to build outside x86-64. The
  floating-point environment guard restores only MXCSR, and aarch64 is untested.
- **Upgrade:** database model 22 is a fresh single-schema deployment; result bundles use
  format 5. Earlier observable snapshots, accumulators, checkpoints, campaign baselines and
  result bundles are not read. Recreate databases and runs from their cards. The schema
  is one baseline migration; the result type, plot-history revision and shared-plot
  columns are part of their tables. The queue changes of this release (reclaim counts,
  ledger views, result waiters, the single-statement submit, index and autovacuum
  settings) are folded into it, so a database created by an earlier build of model 22
  fails the migration checksum and must be recreated too.
- **Removed spellings** (no aliases remain):
  - `gb run resume` → `gb run start`; `gb worker launch-request` → `gb worker requests`;
    `gb run results --output` → `gb run export --kind results --output`;
    `gb run task inspect RUN ID` → `gb run results RUN --task ID`;
    `gb worker list --offline` → `--state offline`; `gb local check-config` /
    `check-run` → `gb local config validate` / `gb local run validate`;
    `gammaboard worker` → `gammaboard node`.
  - `training_scheduling = "regular"` → `"uniform"`; a target's `values` table →
    `components`; instance `server.port`/`server.dashboard_port` → `server.api_port`,
    `server.api_host` → `server.host`, `server.frontend` → `server.dashboard_dir`.
  - Python SDK: `ObservableBatch` → `EvaluationBatch`.
  - Slurm helper: `slurm.toml` must set `instance_file`; its `[server]`, `[runtime]`
    and `[cluster]` tables, top-level `ssh_target` (use `access.ssh_target`),
    `--port-offset` and the `prepare-gammaloop-custom` alias are gone. Recreate
    existing Slurm deployments; their manifests changed. `reset-db` now resets the
    instance's database directories instead of refusing every instance deployment.
- Slurm GPU workers forward `CUDA_VISIBLE_DEVICES` and `CUDA_DEVICE_ORDER` into the
  container, as the hybrid scripts already did; `--cleanenv` dropped Slurm's device selection.
- The `afb` quantity is gone upstream; use a two-bin `CosTheta` histogram with `beam_pdg`,
  `include_upper_edge = true` and full covariance.
- Add observable components to GammaLoop evaluators:
  `[evaluator.observable_components] afb = { observable, bins = [[bin, weight], ...], projection }`
  is a real output beside `real` and `imag`, a weighted combination of one observable's bins.
  A bin is a canonical index or a discrete bin label; tasks keep labels as written and workers
  bind them to canonical indices. Vector and scalar accumulators train, stratify and stop on a
  component without transferring observable data; `training_projection = { component = "afb" }`
  does the same under the `gammaloop` accumulator and forms a scalar task's `value`.
  A single-bin component replaces the unreleased `observable_target` key:
  `observable_target = { histogram = "h", label = "x" }` becomes
  `x = { observable = "h", bins = [["x", 1.0]] }` (or `[[index, 1.0]]`) with
  `training_projection = { component = "x" }`.
- Snapshots require `include_upper_edge` and report `mitigated_cluster_count`. The Python
  SDK adds `continuous_edge`/`continuous_bin` and rejects non-canonical grids and
  zero-entry bins with nonzero weight before sending.
- Campaign observable baselines move each changed child in one transaction across all
  histogram accumulators (FeynKit `prepare_update`/`commit`): a changed inactive source
  or coefficient is one replacement, not a removal pass followed by an addition pass.
  A refused change leaves the baseline untouched before it is rebuilt. Stored
  baselines keep format 3.
- GammaLoop metadata inspection activates the bundled Symbolica license first. A
  controller validating a card with `runtime_overrides` previously aborted when
  another process of the same Unix user held unlicensed Symbolica.
- Hybrid guide: validated managed-PostgreSQL TCP rules (`reject` the local subnet and
  admit one `hostssl` worker role above the launcher's `samenet trust`), worker grants,
  Slurm log paths, `wckey`/Python requirements for state preparation and control-socket
  pitfalls. [Validation](docs/validation/2026-12-09-ubelix-gl638-hybrid.md).
- `gb stop` and `gb local db stop` give PostgreSQL's shutdown checkpoint up to 10 minutes.
  With large `shared_buffers` on a busy disk it outlasted pg_ctl's default 60 s, so the
  stop failed and left the instance `closing` even though PostgreSQL finished soon after.
- `gb stop` with a sampler that never drains now ends instead of retrying forever. The
  outer worker-shutdown bound equalled the sum of the drain and stop deadlines, so it
  fired before the wait loop's own timeout and the service re-ran the whole worker
  stop every 75 s; it now leaves 5 s for the loop's last poll. Workers still
  registered at the deadline end the request with phase `worker_timeout`, naming
  them, and new work stays blocked (`draining` in `gb status`) until a later stop
  succeeds. `gb stop --evict-unresponsive` expires those workers' leases after the
  same deadlines and shuts down anyway, losing their in-flight work.
- New baseline. [`docs/baseline.md`](docs/baseline.md) lists the reference numbers for
  this architecture, each marked as measured on this build or carried over from a named
  commit. Superseded benchmark reports, raw measurement data and validation records are
  deleted (they stay in git history up to `07ee365c`); the automatic-scheduling
  comparison, the stratum-prefix record and the GL638 hybrid validation remain.
- Benchmarks: the task-performance replay, `dashboard_loading.py`, the hepkit upgrade
  study and the guided-scheduling experiment patches are gone. `campaign_scaling.py`
  seeds model 22 again, through the store's own write path (`campaign_publish`
  example). New `benchmarks/db_traffic/` measures worker↔PostgreSQL wire bytes with
  counting proxies and compares them with the traffic meter. The consolidated
  scheduling suite's forced arm is `automatic:uniform`, and the pipeline trace logs
  `schedule_uniform` instead of `schedule_regular`.
- Benchmarks have one entry point. `python -m benchmarks smoke` runs every kept harness
  at toy size through its whole lifecycle; core CI runs it on every push and the physics
  workflow runs the GammaLoop ones. `python -m benchmarks baseline` runs the full
  measurement once from one input snapshot and writes `summary.md` for the baseline
  page. Both replace `all`. Protocol, amortization and frontier draw the paper's
  figures (medians, with the full range over three repetitions shaded); the frontier
  gains `evaluator_cores` and `repetitions`, and protocol runs repeat. `db_traffic` and
  `campaign_scaling` now use the shared private deployment (`run.sh`, `serve` and their
  own PostgreSQL handling are gone), and the GammaLoop A/B writes Table 1 directly.
  Removed: the stratification A/B harness (in git history up to `461cc6a6`; its
  prefix validation record moved to `docs/validation/`), the synthetic `guided.py`
  experiment and the standalone `process_usage` CLI.
- Benchmark drift the smoke run caught. The protocol helper sent a stale `output` key
  and looked up evaluator timings as `eval`; it had failed since protocol 5. The
  synthetic checks, GammaLoop A/B and hepkit read histograms from protocol 5's
  `observable_receiver`; before, histogram cases failed or the comparison was skipped
  without a word. The hepkit observer no longer reads the dropped checkpoint
  performance column. The A/B ignores the log files GammaLoop writes into its state and
  fails on any native/process mismatch. `campaign_scaling compare` ignores wall-clock
  resource metadata. The frontier starts runs with `run start` and adds RNG-mode
  evaluators with `worker assign` (`run resume` is gone). The input snapshot includes
  `gb`, and teardown waits for the service's database stop. Campaign benchmarks delete
  their leased placeholder nodes first; otherwise `gb stop` waited 90 s and left the
  service running.
- Dashboard: dropped heatmap scale modes, the alternate x-axis modes, `LatexFormula`
  and `SvgPanel`, none of which the server could select. Image panels no longer carry
  `normalization_mode` or `metric_mode` (always `min_max`/none); the unused
  `svg`/`histogram` panel states and `x_sampler_uptime_ms` are removed from the API.
- Tests: the retention soak is replaced by three focused checks, the 31 s `pg_sleep`
  removal test and the 32 MiB checkpoint timing test are gone, and duplicated
  claim/lease/assignment/shutdown/e2e tests are merged. The Python worker e2es and the
  Havana PDF-image e2e run in core CI. A manual [physics workflow](.github/workflows/physics.yml) runs the
  GammaLoop tests that need generated states (optionally Apptainer). CI drops the
  retired-spelling and CLI-doc checks and runs the process API e2e once.

## Unreleased — consistent request-oriented CLI

- Worker launch/start/restore submit durable requests using instance policy; a service-owned controller fulfills local requests.
- Added uniform optional launch waiting and queued-request inspection/wait/cancel; cancellation is fenced against controller claims.
- Separated offline administration/probes (`gb local`) from API management, and removed management forwarding from the service executable.
- Made restart whole-instance only; corrected connection/credential precedence, offline config validation, JSON error handling, and HTTP wait deadlines.

## Unreleased — unified control service

- Combined lifecycle coordination, API hosting, and optional dashboard serving in one process and port.
- Added independently buildable `gb` HTTP client; management no longer needs direct PostgreSQL access.
- Kept worker/database communication unchanged; Slurm management and cleanup use HTTP exclusively.
- Split local result downloads from durable server exports (`--export-path`).
- Removed the Unix control socket, separate API child, and standard nginx deployment stack.

## Externally managed instances and reusable Slurm helper

- Add `externally_managed` and per-invocation `--allow-local-processes` gates,
  including aliases, worker execution/restoration, probes, and dashboard launches.
- Move ordinary run control, deferred exports, admission and graceful shutdown to
  PostgreSQL so clients do not require a local supervisor socket.
- Rename the reusable helper to `ops/slurm/slurm.py`, add explicit helper/instance
  configuration and frozen environment files, and retain the UBELIX compatibility
  entry point. Launch-request fetching remains HTTP-based pending the next pass.


## Local CLI consolidation

- Add file-selected local instances, independent database/web service starts,
  explicit additive worker launches, graceful stop/wait, and worker restoration.
- Add create-and-start runs with durable atomic JSON result exports, result retrieval,
  configuration/log/template commands, and logical database maintenance.
- Preserve exact floating-point values across JSON transport so frozen stratification
  plans retain their identities during distributed tetrahedron inference.
- Preserve legacy deployment and Slurm workflows for a separate HPC consolidation.


## 0.3.0 — Unreleased

[The baseline](docs/baseline.md) lists what was measured on this build and which
numbers are carried over from earlier commits.

- Consolidate the dashboard catalog under `resources/templates/`, with consistent
  tetrahedron run names and one portable replica campaign shared with UBELIX.
  Move physics preparation to `tools/prepare-gammaloop/` and the 1D A/B driver to
  `benchmarks/stratification/`. Retain historical results; remove redundant task
  cards and specialist physics examples. Process tutorials now include a small
  NumPy sampler with recovery and exact PDF/mass queries.
- Remove the bundled MadGraph/MadSpace and MADNIS adapters, environments and
  example cards. Existing commands pointing into `integrations/` must use an
  independently installed adapter. The generic process API remains supported.
- Optional native backends: minimal builds omit Symbolica; `symbolica` enables
  expression evaluation and Havana, and the default `gammaloop` feature includes
  both. Shared domains, stratification and process interfaces remain available.
  See [build features](docs/deployment.md#build-features).
- Concurrent campaigns reserve one sampler and a configurable minimum evaluator
  pool per active child, schedule independent durable sample quanta, and preserve
  other children's workers during switching. Error-only campaigns use the same
  recovery-safe grants; convergence drains accepted work before final publication.
- Scaled Voronoi stratification with frozen exact discrete probabilities, zero
  accounting, per-stratum covariance, durable recovery, and task diagnostics.
  [Tetrahedron A/B results](benchmarks/stratification/README.md) include uncertainty
  calibration and the observed finite-sample tail limitation.
- Named real-vector Symbolica expressions and matching train/inference run cards.
- Hybrid GammaLoop stratification: conditional primary integral moments alongside
  masked, full-weight pooled histograms. Native and process adapters share the
  estimator path.
- Left-bound stratum prefixes support rectangular, ragged and sparse domains.
  Typed Python domains and a shared coordinate codec cover all process roles;
  rich feedback retains unmasked values and requested/actual prefixes while
  exposing masked values to generic samplers.
- Explicit pooled training statistics and separate stratified/basic inference
  estimates, including uncertainty availability, extrema and export metadata.
- Per-stratum contributions, allocation, hit rates and variance shares in the
  dashboard. Ordinary and stratified PDF diagnostics share density, mismatch,
  distribution, coverage and membership views, with exact native Havana bins,
  paged comparisons, linked navigation and exports.
- Stratified uncertainty stays unavailable across measurements, campaigns and UI
  until coverage is adequate; crash/replay and transformed-domain tests verify the
  end-to-end contract. Uniform sampling now includes discrete selection weights.

- Strict task/queue configuration, one tagged Symbolica source, common sampling
  pipeline configuration, and shared stopping estimates in the runner/dashboard.
- Explicit database, checkpoint, and queue compatibility checks; performance
  schema 2 and coordinated SDK/integration dependency versions.
- A [complete execution specification](docs/execution-model.md) and strict current-format
  interfaces. Retired conversion tooling and saved-view adapters were removed.

- Distributed integration with persistent runs, worker pools, live results,
  performance reporting, and allocated core-hour accounting.
- Parameter scans, hyperparameter tuning, and campaigns combining independent
  child estimates and compatible histograms.
- Native GammaLoop and custom process evaluators/samplers.
- Shared local, ITPhlies, and UBELIX workflows; backup/restore and worker recreation.
- Consolidated accumulator, measurement, sampler-state, and extension interfaces.
  Scalar configuration remains shorthand for a one-component statistical vector.
- Process protocol **v9**: explicit fresh/restore/stage-handoff initialization,
  shared batch types, mandatory sampler restoration and rich weighted feedback.
  Normalized joint PDFs and optionally unspecified discrete masses replace the
  separate global PDF normalization callback; stratum-prefix masses must be exact.
- Whole-batch validation rejects invalid samples/overflow without publishing
  partial results. Database disconnects and suspended submissions recover safely.

**Upgrade:** protocol v9, database model 7, checkpoint model 5 and queue envelope 4
require a fresh database and matching workers. Old checkpoints and queue formats
cannot be resumed. Export run definitions before resetting; see
[compatibility](docs/compatibility.md) and
[upgrade procedure](docs/compatibility.md#upgrade-procedure).
