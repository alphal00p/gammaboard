# Paired GammaLoop pipeline suite

Compares a prepared baseline build ("main") with the current checkout
("candidate") on real GammaLoop states: metadata lookup, evaluator batches with
and without observables, the queue codec, receiver merges, publication snapshots,
complete tasks, a prepared-result database loop and campaign/regular result reads.
It was built for the FeynKit observable migration; the protocol-3 figures it
produced are carried over in [the baseline](../../docs/baseline.md). Protocol 5
hasn't been measured with it yet.

## What it needs

The suite still uses the paths of that study, set at the top of `setup.py`:

- a prepared baseline in `artifacts/benchmarks/hepkit-main-baseline/`, with
  `provenance.json` (its `source_checkout`), `bin/` (`gammaboard`, `gb`,
  `gammaloop_process`), `python/` (the replay sampler's interpreter) and
  `runtime-env.sh` for the pinned GammaLoop runtime;
- validated states in `artifacts/validation/hepkit-states-20261206/`: the
  `*-args.json` and `*-description.json` files of `lo-gl0`, `lo-gl1`, `gg-hhh` and
  `nlo-os`, plus `resource-installation.json`;
- release builds in both checkouts of `gammaboard`, `gb` and the examples
  `gammaloop_process`, `synthetic_evaluator`, `campaign_tick`, `campaign_publish`
  and `campaign_fixture`. The readout stage seeds campaigns the way
  [`campaign_scaling.py`](../campaign_scaling.py) does, so both arms need database
  model 22 or later.

NLO uses GL02 only (`graph_groups = [1]`): four channels, 19 observables.

## Run

From the repository root, inside the baseline's `runtime-env.sh`:

```sh
python -m benchmarks.hepkit.setup EXPERIMENT
python -m pip install --target EXPERIMENT/python-deps 'psycopg[binary]==3.3.9'
python -m benchmarks.hepkit.run EXPERIMENT micro
python -m benchmarks.hepkit.run EXPERIMENT pipeline
python -m benchmarks.hepkit.extras EXPERIMENT synthetic
python -m benchmarks.hepkit.extras EXPERIMENT database
python -m benchmarks.hepkit.extras EXPERIMENT readout
python -m benchmarks.hepkit.report EXPERIMENT
python -m benchmarks.hepkit.verify EXPERIMENT
```

`setup` copies both arms' binaries and migrations, records hashes and CPU choice,
draws fixed conditional-domain sample streams (seed 1729) and builds
`hepkit_pipeline` in both checkouts. It patches the baseline checkout to do that,
so keep that checkout dedicated to the comparison. Run stages one at a time; finished measurements
are reused on restart. `readout` ends with `followup` (scaling and checkpoint
cases), which also runs on its own. `receiver_screen EXPERIMENT PREVIOUS` is a
short sparse/dense check of two candidate builds before a full run.

## What the stages time

- `micro`: [`hepkit_pipeline`](core.rs) on one pinned core: metadata lookup, then
  evaluator batches of 128/1024/8192 with values only or full observables, the
  queue codec (encode/decode/merge, six repetitions) and the publication snapshot.
  [`adapter.rs`](adapter.rs) is the one snapshot step that differs between arms.
- `pipeline`: complete tasks on fresh private PostgreSQL instances, eight
  evaluators by default, with the fixed-stream sampler in [`replay.py`](replay.py)
  (feedback barriers, no adaptation). These are throughput numbers, not
  convergence studies. Pilot runs pick the sample budgets.
- `synthetic`: unit-evaluator controls (small/large/dense layouts), wire byte
  counts and the covariance modes ([`covariance.rs`](covariance.rs), candidate only).
- `database`: the production claim/encode/submit/fetch loop with prepared results,
  plus a bytea `COPY` control that leaves out codecs and scheduling.
- `readout`: campaign and regular Result/Observables reads after the first
  publication, unchanged reloads, a new publication, completion and a service
  restart, with controller time, per-request service CPU/RSS and SQL counters.

Both arms of a pair use the same CPUs, picked before either runs; CPU accounting
covers worker subprocesses, the service and PostgreSQL, but the host isn't
reserved. Scientific results of each pair must agree (`equal` in `run.py`);
mismatches go to `validation-issues.jsonl` instead of stopping the run.
