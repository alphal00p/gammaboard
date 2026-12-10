# Campaign dashboard reproduction

`benchmarks/campaign_scaling.py` builds synthetic campaigns in a private database
and times what gets slow when a campaign has many children: the campaign
controller tick, Overview (30 s, 300 s, all), Diagnostics, Result, Observables and
the child catalog. Recorded numbers live in [the baseline](../../docs/baseline.md).

`python -m benchmarks smoke` and `python -m benchmarks baseline` run it with the
other harnesses. This page is for running it on its own or comparing two builds.

You need Python 3.13 with `psycopg[binary]`, the PostgreSQL tools and a release
build. Run everything from the repository root inside `nix develop`. Each run
starts its own private deployment (`benchmarks/common.py` `Session`): the service
creates and migrates a `dashboard_bench_campaign` database on 5400+offset, serves
the API on 4000+offset and is stopped again at the end, with `cleanup.json`
recording whether that went cleanly. Every fixture write and the controller
refuse anything but a loopback `dashboard_bench_*` database.

## The fixture

The fixture is one campaign per `TOTAL:ACTIVE` case (default 10:2, 100:2, 1,000:2,
100:8, 1,000:8). Each child has a run, a task and a leased placeholder node per
role, written directly. Everything a worker would have written goes through
GammaBoard's own store code via the `campaign_publish` example:

- one scientific result per child (a publication with histograms),
- a stage snapshot for each finished child,
- two performance reports per worker (sampler and evaluator), 2 s and 400 s
  into the child, through `record_task_performance`. Finished children stopped
  an hour before the recorded end (fixed at 2026-01-01), so the campaign series
  folds them in and wall-clock age stays out of comparisons.

The scientific state is a merged unit-evaluator accumulator from
`campaign_fixture` (needs the `symbolica` feature, but no physics state), with
outputs at 32/64/96/128 samples. No evaluator or sampler processes run, so
this measures dashboard and controller work, not throughput. The placeholder
nodes hold day-long leases, so the run deletes them before stopping the service;
otherwise the stop would wait out its worker drain and leave the service running.

After seeding and `ANALYZE` there are three phases: cold (empty reduction cache,
once), warm (nothing changed) and changed (every live child publishes a new
result and one more report per worker before each repeat). There are three
changed rounds at most, one per remaining fixture output.

## One build

```sh
cargo build --locked --release --workspace --bins \
  --example campaign_fixture --example campaign_tick --example campaign_publish
build=target/release
study=$PWD/artifacts/campaign-$(date +%Y%m%d)   # fresh for every rerun
python -m benchmarks.campaign_scaling run --binary "$build/gammaboard" \
  --examples "$build/examples" --output "$study/current" --cases 1000:2 --repeats 3
```

It refuses an existing output directory. Leave `--cases` off for all five cases;
`--cases 2:1 --repeats 1` is a quick smoke test. `--cpus` (default: the first
eight physical cores) gives the API and PostgreSQL the first four and the fixture
and controller clients the next four; `--port-offset` (default 170) picks the
ports. Run it with nothing else heavy on those cores.

At the end it prints median cold/warm/changed milliseconds and response bytes per
case and resource and writes `http/summary.csv`. To reprint that later:

```sh
python -m benchmarks.campaign_scaling summary --http "$study/current/http"
```

## Two builds

To compare against another build, run it again with that build's binaries,
`--arm baseline` and `--output "$study/baseline"`. Then

```sh
python -m benchmarks.campaign_scaling compare --root "$study"
```

checks that both arms saw the same trials, that the changed phase refreshed
the expected children, and that results and panels agree numerically, then
prints the speedups. Both builds need `campaign_publish` and must understand
the private deployment's instance file, so the oldest usable revision is the
model-22 baseline. Measure one arm at a time.

## Outputs and caveats

`http/requests.jsonl` holds every timing, the saved responses sit next to it, and
`http/publication-N.json` records what each changed round wrote and how long it
took. `seed.json` has the seeding time and what the publisher wrote,
`fixture/fixture.json` the case layout. Cold means an unbuilt reduction cache,
not an OS-cold database. Controller timing excludes process startup. Overview
300 s and All reuse the mirror that the preceding 30 s request refreshed.
