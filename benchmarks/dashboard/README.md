# Dashboard reproduction

Two harnesses cover different questions:

| Harness | Inputs | Measures |
| --- | --- | --- |
| `benchmarks/campaign_scaling.py` | Generated unit-evaluator fixture; no external states | Campaign controller, Overview, Diagnostics, Result/Observables and child catalog versus total/active children |
| `benchmarks/dashboard_loading.py` (historical) | Frozen pre-model-13 regular/campaign export with raw reports | Original wider tab/resource inventory, including graphs and changed/unchanged history |

Use Python 3.13 with `psycopg[binary]`, PostgreSQL tools and matching release builds.
Run from the repository root, within its build environment. Each binary must use
its own database migrated from that binary's source revision. Both harnesses reject
writes outside loopback `dashboard_bench_*` databases. The examples below use a
private PostgreSQL server already started by the caller; the API helper does not
start or stop that database server.

## Campaign fixture and comparison

The default cases are 10/2, 100/2, 1,000/2, 100/8 and 1,000/8 total/active children.
For a smoke test, pass `--cases 2:1` to both seed commands and `--repeats 1` to both
measurement commands. Up to three changed-data rounds are available from the
32/64/96/128-sample fixture. Every changed round publishes a different scientific
state. This tests dashboard/controller work, not evaluator throughput.

### Build the two versions

Build current binaries in an isolated target directory:

```sh
export CARGO_TARGET_DIR="$PWD/artifacts/build-campaign-current"
cargo build --locked --release --bin gammaboard \
  --example campaign_fixture --example campaign_tick --example task_performance
```

For the recorded baseline, use an archive of `11d4b2a2` in a fresh directory.
That revision already has `task_performance`; copy the identical controller timer
and add its example target before building:

```sh
study="$PWD/artifacts/campaign-reproduction"
mkdir -p "$study/baseline-source"
git archive 11d4b2a2 | tar -x -C "$study/baseline-source"
cp benchmarks/campaign_tick.rs "$study/baseline-source/benchmarks/"
cat >> "$study/baseline-source/Cargo.toml" <<'TOML'

[[example]]
name = "campaign_tick"
path = "benchmarks/campaign_tick.rs"
TOML
GAMMABOARD_GIT_REVISION=$(git rev-parse 11d4b2a2) \
CARGO_TARGET_DIR="$study/build-baseline" \
cargo build --locked --release --manifest-path "$study/baseline-source/Cargo.toml" \
  --bin gammaboard --example campaign_tick --example task_performance
```

Use the same compiler, Cargo profile and feature set. The only baseline source
addition is the timer; the production paths remain unchanged. `campaign_fixture`
requires the GammaLoop feature for synthetic histograms but no physics state.

### Create and seed private databases

Set `pg_url` to your private loopback PostgreSQL server, without a database name.
Choose a fresh study directory and database names for every rerun; seed refuses
nonempty databases and measure refuses existing request logs.

```sh
pg_url=postgresql://postgres@127.0.0.1:5543
baseline_db="$pg_url/dashboard_bench_campaign_baseline"
current_db="$pg_url/dashboard_bench_campaign_current"
createdb --maintenance-db="$pg_url/postgres" dashboard_bench_campaign_baseline
createdb --maintenance-db="$pg_url/postgres" dashboard_bench_campaign_current
for migration in "$study/baseline-source"/migrations/*.sql; do
  psql -v ON_ERROR_STOP=1 "$baseline_db" -f "$migration"
done
for migration in migrations/*.sql; do
  psql -v ON_ERROR_STOP=1 "$current_db" -f "$migration"
done
current_build="$CARGO_TARGET_DIR/release"
baseline_build="$study/build-baseline/release"
"$current_build/examples/campaign_fixture" > "$study/prototype.json"
python benchmarks/campaign_scaling.py seed --database "$baseline_db" \
  --prototype "$study/prototype.json" --publisher "$baseline_build/examples/task_performance" \
  --output "$study/fixture-baseline" --recorded-end 2026-01-01T00:00:00+00:00
python benchmarks/campaign_scaling.py seed --database "$current_db" \
  --prototype "$study/prototype.json" --publisher "$current_build/examples/task_performance" \
  --output "$study/fixture-current" --recorded-end 2026-01-01T00:00:00+00:00
psql "$baseline_db" -c ANALYZE
psql "$current_db" -c ANALYZE
```

A fixed past report time avoids wall-clock freshness changing between arms. Leased
placeholder nodes represent the active children; no worker jobs are started.
Compare the two `fixture.json` files before measuring: their contents should match.

### Serve, measure and compare

Start one API helper per arm, in separate terminals. Each prints its selected
loopback endpoint and writes it to `server.json`. Keep both helpers alive while
measuring; stop them with Ctrl+C afterwards. They reap only their owned API process,
including when simulated leased nodes cannot acknowledge draining.

```sh
python benchmarks/campaign_scaling.py serve --database "$baseline_db" \
  --binary "$baseline_build/gammaboard" --output "$study/baseline/server"
python benchmarks/campaign_scaling.py serve --database "$current_db" \
  --binary "$current_build/gammaboard" --output "$study/current/server"
```

Set `baseline_url` and `current_url` to the printed endpoints. Do not run builds,
correctness tests or both measurement arms concurrently.

```sh
export TOKIO_WORKER_THREADS=4
python benchmarks/campaign_scaling.py measure --database "$baseline_db" \
  --url "$baseline_url" --arm baseline --fixture "$study/fixture-baseline" \
  --output "$study/baseline/http" --publisher "$baseline_build/examples/task_performance" \
  --controller "$baseline_build/examples/campaign_tick" --repeats 3
python benchmarks/campaign_scaling.py measure --database "$current_db" \
  --url "$current_url" --arm current --fixture "$study/fixture-current" \
  --output "$study/current/http" --publisher "$current_build/examples/task_performance" \
  --controller "$current_build/examples/campaign_tick" --repeats 3
python benchmarks/campaign_scaling.py compare --root "$study"
```

Outputs include every request timing, publication cost, saved responses, timing
CSV/JSON and a numerical-equivalence record. Cold means an unbuilt reduction cache,
not an OS-cold database. Cold is measured once; reloads use the requested number of
repetitions. Controller timing excludes process startup. Overview 300s/All reuse the
mirror refreshed by the preceding 30s request. A comparison rejects missing or
duplicate trials, incorrect changed-child counts, or changed numerical results.

The [recorded campaign evidence](../../docs/benchmarks/2026-12-06/campaign-resources/README.md)
can also regenerate its tables without a running service or database.

## Historical full dashboard inventory

`dashboard_loading.py` is retained for the original model-12 fixture. Its exporter
requires the old full raw worker history and rejects model 13+ sources, where
pruning has made task-bound summaries authoritative. It is not a complete exporter
of a current deployment.

With the matching old source, `export --source DATABASE_URL --campaign ID --regular ID OUTPUT`
reads a regular run and ten campaign children into a binary COPY fixture. It does
not start workers. The particular NLO dump used for the recorded studies remains
private and is not included in Git.

Restore using `restore OUTPUT --target DATABASE_URL` into an empty database with
the **exporting revision's schema**, before applying later migrations. For a
current-arm comparison, then apply the remaining migrations and run its matching
`task_performance` helper to convert the staged reports before API startup. Binary
COPY exports are schema-specific; importing directly into a different schema is
not supported. Campaign cache metadata is created by the subsequent migration.

`measure --fixture OUTPUT --current URL --database DATABASE_URL RESULTS` accepts
`--only-current --publisher PATH` for a new-only rerun, or `--main URL` for paired
measurement. `report RESULTS --baseline SAVED_REQUESTS_JSONL` regenerates tables
from saved requests without importing a database. Use `--help` for full arguments.

The [model-13 report](../../docs/task-performance-measurements.md) remains a dated
measurement. For a new reproduction needing no private dump, external samplers or
physics states, use the current synthetic campaign fixture above.
