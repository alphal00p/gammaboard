# Evaluator and result-pipeline comparison

The current dependency is GammaLoop `bedb753f59` (state format 27, observable protocol 5). The protocol 3 measurements, taken at `b683c1f9a`, are recorded in [the migration results](../../docs/benchmarks/observables-protocol-3-results.md). The
[retained evidence](../../docs/benchmarks/2026-12-07/observables/README.md) contains
the completed summaries, timings, exclusions and source overlays.

The historical [plan](../../docs/benchmarks/hepkit-observables-plan.md) compares main
`7cfb6187` with migration `530278c2`. NLO uses **GL02 only** (`graph_groups = [1]`),
with its four channels and 19 observables. The supplied deployments and their
databases are outside this suite's lifecycle.

The retained-receiver follow-up pins GammaLoop to `9e4021da` and runs under
`artifacts/benchmarks/hepkit-pipeline-20261207-retained/`. The predecessor experiment
is preserved under `hepkit-pipeline-20261206/`. See the
[receiver changes and crate requests](../../docs/benchmarks/hepkit-observables-followup.md).
Those experiments are complete. Detailed raw output and historical source snapshots
are now in each experiment's `raw-evidence.tar.gz`; expanded binary copies and
private Python dependencies were removed. Unpack into a scratch directory and
rebuild matching binaries before replaying historical stages. Reports and numerical
timing tables remain directly accessible.

Run from the repository root, in the pinned GammaLoop runtime. The prepared
baseline's `runtime-env.sh` provides that environment. The driver chooses each
arm's frozen service binary and migrations explicitly.

For a new experiment, `python -m benchmarks.hepkit.setup EXPERIMENT` uses the prepared
baseline's provenance and the state validation manifest to freeze inputs and build
the measurement helpers. It applies benchmark-only instrumentation to the baseline
checkout; keep that checkout dedicated to this comparison. It does not rebuild or
restart either deployment.

After setup, install the database driver's pinned wheel into the experiment's
private dependency directory; this does not modify the sampler environment:

```sh
python -m pip install --target EXPERIMENT/python-deps 'psycopg[binary]==3.3.9'
```

```sh
python -m unittest benchmarks.hepkit.test_replay benchmarks.hepkit.test_normalization
python -m benchmarks.hepkit.run EXPERIMENT micro
python -m benchmarks.hepkit.run EXPERIMENT pipeline
python -m benchmarks.hepkit.extras EXPERIMENT synthetic
python -m benchmarks.hepkit.extras EXPERIMENT database
python -m benchmarks.hepkit.extras EXPERIMENT readout
python -m benchmarks.hepkit.report EXPERIMENT
```

`python -m benchmarks.hepkit.receiver_screen EXPERIMENT PREVIOUS_EXPERIMENT`
runs the short predecessor/current sparse and dense controls. The main/current
suite uses fresh timings for both arms and retains the original sample budgets.

Run stages serially. `readout` finishes with selected scaling and checkpoint
comparisons; `followup` can resume those separately. Successful measurements are
reused on restart. Inspect a failed trial and retain its logs before retrying it.

`setup.py` freezes binaries and records the prepared state/card hashes, then
creates conditional-domain sample streams. `core.rs` times production evaluator,
queue-codec, reduction and snapshot boundaries; the main adapter omits only the
new sparse-to-dense materialization call. `replay.py` repeats the same inputs,
supports feedback barriers and fixed stratum masses, and performs no adaptation.
These repeated streams measure throughput, not integration convergence.

The historical `9e4021da` synthetic producer included a binary Serde round trip.
Current `unit_observables.rs` uses the typed sample constructor. Dense synthetic
evaluation still includes the producer and accumulation; receiver measurements
reuse prepared results and exclude construction.

Complete tasks use fresh private PostgreSQL instances and eight evaluator workers
unless a scaling case says otherwise. Each main/migration pair uses the same CPU
assignment, selected before either arm. CPU accounting includes worker subprocesses,
the service and PostgreSQL; affinity does not reserve the shared host. Metadata
and evaluator screens use the manifest's fixed core.

The database replay includes production claims, encoding, submission and fetching,
with optional ordered merging. It uses fixed synthetic 6D queue inputs and prepared
real/synthetic result payloads; the full-task matrix uses the actual physics inputs.
Its eager decoding is a store-capacity control, not the runner's asynchronous
decode schedule. The additional bytea storage control excludes
codecs and scheduling and is labelled accordingly. Campaign fixtures use real
measured accumulators in private databases. New covariance/rebinning costs are
reported separately because main does not implement those statistics.

Readout compares independent regular runs and campaigns after initial publication,
unchanged reloads, active publications, completion and service restart. Controller
reduction timing is separate from HTTP rendering. These endpoints format published
output; the campaign reduction cache remains intact between updates. Per-request
CPU/RSS and SQL counters accompany latency and response size.

The old large 50-child fixture reaches PostgreSQL's JSONB array limit in GammaBoard's
bulk reduction-node write. `readout-capacity-failures.json` records those outcomes;
unavailable campaign views have no latency comparison. Identical later repetitions
of a recorded capacity failure are skipped while the other views continue.


The historical `upgrade.py` driver expects prepared `previous`/`current` directories
containing binaries and migrations. It does not build or copy those binaries.
Its revisions and `upgrade_report.py` narrative describe the frozen `9e4021da` →
`e12e44ee` experiment. Run its `micro` and `readout` stages only with those matching
artifacts. Use a fresh output directory to avoid reusing completed trials. The
predecessor fixture generator needs the historical raw microbenchmark outputs and
matching helper binary. A new-pin comparison must update the revision/configuration
inputs and report narrative and generate compatible states; it must not silently
reuse the historical fixture states or relabel the recorded results.
See [implementation and validation](../../docs/benchmarks/observables-upgrade.md).
