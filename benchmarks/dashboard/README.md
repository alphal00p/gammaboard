# Campaign dashboard reproduction

`benchmarks/campaign_scaling.py` builds synthetic campaigns in a private database
and times what gets slow when a campaign has many children: the campaign
controller tick, Overview (30 s, 300 s, all), Diagnostics, Result, Observables and
the child catalog. Recorded numbers live in [the baseline](../../docs/baseline.md).

You need Python 3.13 with `psycopg[binary]`, the PostgreSQL tools and a release
build. Run everything from the repository root inside `nix develop`. Every write
refuses anything but a loopback `dashboard_bench_*` database, and the API helper
neither starts nor stops PostgreSQL; bring your own private server.

## The fixture

`seed` makes one campaign per `TOTAL:ACTIVE` case (default 10:2, 100:2, 1,000:2,
100:8, 1,000:8). Each child has a run, a task and a leased placeholder node per
role, written directly. Everything a worker would have written goes through
GammaBoard's own store code via the `campaign_publish` example:

- one scientific result per child (a publication with histograms),
- a stage snapshot for each finished child,
- two performance reports per worker (sampler and evaluator), 2 s and 400 s
  into the child, through `record_task_performance`. Finished children stopped
  an hour before the recorded end, so the campaign series folds them in.

The scientific state is a merged unit-evaluator accumulator from
`campaign_fixture` (needs the GammaLoop feature, but no physics state), with
outputs at 32/64/96/128 samples. No evaluator or sampler processes run, so
this measures dashboard and controller work, not throughput.

`measure` then runs three phases: cold (empty reduction cache, once), warm
(nothing changed) and changed (every live child publishes a new result and
one more report per worker before each repeat). There are three changed rounds
at most, one per remaining fixture output.

## One build

```sh
cargo build --locked --release --bin gammaboard \
  --example campaign_fixture --example campaign_tick --example campaign_publish
build=target/release
study=$PWD/artifacts/campaign-$(date +%Y%m%d)   # fresh for every rerun
pg_url=postgresql://postgres@127.0.0.1:5543     # your private server
db=$pg_url/dashboard_bench_campaign
createdb --maintenance-db="$pg_url/postgres" dashboard_bench_campaign
for m in migrations/*.sql; do psql -q -v ON_ERROR_STOP=1 "$db" -f "$m"; done
mkdir -p "$study"
"$build/examples/campaign_fixture" > "$study/prototype.json"
python benchmarks/campaign_scaling.py seed --database "$db" \
  --prototype "$study/prototype.json" --publisher "$build/examples/campaign_publish" \
  --output "$study/fixture" --recorded-end 2026-01-01T00:00:00+00:00 --cases 1000:2
psql "$db" -c ANALYZE
```

Seeding refuses a non-empty database and measuring refuses an existing output,
so pick new names for a rerun. A fixed `--recorded-end` keeps wall-clock age out
of the comparison. Leave `--cases` off for all five cases; `--cases 2:1` with
`--repeats 1` is a quick smoke test.

Start the API helper in its own terminal. It prints its loopback endpoint and
writes it to `server.json`; stop it with Ctrl+C when done. It only ever kills
the API process it started.

```sh
python benchmarks/campaign_scaling.py serve --database "$db" \
  --binary "$build/gammaboard" --output "$study/server"
```

Then, with `url` set to the printed endpoint and nothing else heavy running:

```sh
export TOKIO_WORKER_THREADS=4
python benchmarks/campaign_scaling.py measure --database "$db" --url "$url" \
  --arm current --fixture "$study/fixture" --output "$study/current/http" \
  --publisher "$build/examples/campaign_publish" \
  --controller "$build/examples/campaign_tick" --repeats 3
python benchmarks/campaign_scaling.py summary --http "$study/current/http"
```

`summary` prints median cold/warm/changed milliseconds and response bytes per
case and resource and writes `summary.csv` next to the requests.

## Two builds

To compare against another build, repeat the above for it with its own
database, fixture directory (`$study/fixture-baseline`, `$study/fixture-current`),
`--arm baseline` and its own binaries, writing to `$study/baseline/http`. Then

```sh
python benchmarks/campaign_scaling.py compare --root "$study"
```

checks that both arms saw the same trials, that the changed phase refreshed
the expected children, and that results and panels agree numerically, then
prints the speedups. Both builds need `campaign_publish`, so the oldest usable
revision is the model-22 baseline. Measure one arm at a time.

## Outputs and caveats

`requests.jsonl` holds every timing, the saved responses sit next to it, and
`publication-N.json` records what each changed round wrote and how long it
took. Cold means an unbuilt reduction cache, not an OS-cold database. Controller
timing excludes process startup. Overview 300 s and All reuse the mirror that the
preceding 30 s request refreshed.
