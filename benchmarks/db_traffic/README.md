# Worker database traffic

How many bytes do workers actually push through PostgreSQL, and how much of
that does GammaBoard's own traffic meter see? This harness answers both for one
synthetic run: one sampler and N evaluators talk to a private PostgreSQL through
two byte-counting TCP proxies (one per role), and at the end the proxy counts
are compared with the meter that the performance API reports.

## What comes out

Over a measured window (after a warmup), per role:

- **wire up/down KiB/s per worker**: every PostgreSQL protocol byte the proxy
  forwarded, client to server (up) and back (down), divided by the number of
  workers in that role.
- **meter up/down KiB/s per worker**: the same, but from the
  `database_payload_traffic` panel of `/api/runs/{id}/performance`, i.e. what
  the workers counted themselves.
- **meter coverage** = meter bytes / wire bytes, per direction. 100% would mean
  the meter sees everything.
- **bytes per performance report**: average bytes up and down per
  `record_task_performance` call, plus reports per second.
- the top statements by wire bytes, so you can see where the rest goes.

`summary.txt` is the printed table, `summary.json` has the same numbers plus
the top statements. Raw proxy counters (`proxy-*.t0.json`, `proxy-*.t1.json`)
also break bytes down by protocol message type.

## Running it

`python -m benchmarks smoke` (1 evaluator, 15 s warmup, 15 s window) and
`python -m benchmarks baseline` (16 evaluators, 120 s + 120 s) run it with the
other harnesses. On its own, from the repository root inside `nix develop`:

```sh
cargo build --release --locked --workspace --bins
python -m benchmarks.db_traffic.run OUTPUT                 # 16 evaluators, 120 s warmup, 120 s window
python -m benchmarks.db_traffic.run OUTPUT --evaluators 4 --warmup 60 --measure 60
python -m benchmarks.db_traffic.analyze OUTPUT             # redo the table later
```

It starts a private deployment (`benchmarks/common.py` `Session`): the service
creates and migrates its own PostgreSQL on 5400+offset and serves the API on
4000+offset. The two proxies listen on the next two PostgreSQL ports (evaluator
+1, sampler +2), and the pinned workers (`bench-s`, `bench-e-NNN`) get
`--database-url` pointing at their role's proxy. The control API talks to
PostgreSQL directly. After the warmup the harness waits until the meter shows
both roles, then snapshots proxies and meter at the start and end of the window.
Workers, service and PostgreSQL are stopped by the session (`cleanup.json`), the
proxies right after.

Options:

| Option | Default | Meaning |
| --- | --- | --- |
| `--evaluators` | 16 | synthetic evaluators |
| `--warmup`, `--measure` | 120, 120 | seconds before and of the window |
| `--binary` | `target/release/gammaboard` | service and worker executable; `gb` next to it |
| `--python` | this interpreter | runs the proxies |
| `--cpus` | first 20 physical cores | service/PostgreSQL get two, the proxies one, the sampler one, evaluators the rest (round-robin if fewer) |
| `--port-offset` | 180 | API 4000+, PostgreSQL 5400+, proxies the next two |

The run itself is [`run.toml`](run.toml): unit evaluator at 35 ms per sample,
batches of 20, a GammaLoop-style accumulator with 24 histograms of 64 bins,
naive Monte Carlo. Change it if you want a different payload mix; the
`bench_sampler`/`bench_evaluator` requirements keep the run on the session's
own nodes.

## Caveats

- The meter counts encoded payloads only (batches, results, publications,
  definitions and the performance reports themselves). It leaves out SQL text
  and protocol framing, transaction control, leases and other control polling,
  and anything the control process does on its own connections. So it
  undercounts and coverage below 100% is expected; the interesting part is how
  far below and which statements make up the gap. Failed writes can push it
  the other way, since the meter counts what was sent, not what landed.
- The proxies only see the two worker roles. The control API talks to
  PostgreSQL directly and is not counted.
- PostgreSQL runs on the same host over loopback, and the host is not
  reserved, so throughput (samples/s, reports/s) is indicative only. Bytes per
  sample and bytes per report are the stable numbers.
- The proxy does not do TLS; the workers connect with `sslmode=disable`.
- The meter only moves when a worker reports (every couple of seconds), so
  over a short window it is lumpy; give the measured window a few minutes if
  you care about the last few percent of coverage. The smoke's 15 s window only
  shows the harness works. Wire rates use the proxies' own clock, meter rates
  the snapshot times.
- Samples/s and reports/s in the table are role totals; only the KiB/s
  columns are per worker.
