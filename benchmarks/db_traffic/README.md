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

Build release binaries first, then point the script at a fresh output dir:

```sh
cargo build --release --locked --workspace --bins
benchmarks/db_traffic/run.sh OUTPUT              # 16 evaluators, 120 s warmup, 120 s window
benchmarks/db_traffic/run.sh OUTPUT 4 60 60      # smaller
python3 benchmarks/db_traffic/analyze.py OUTPUT  # redo the table later
```

It needs `initdb`, `pg_ctl`, `psql`, `curl` and `python3` on the path, which
`nix develop` gives you. Everything it starts (PostgreSQL, proxies, control,
workers) runs in its own process group and is stopped when the script exits.

Knobs, all optional environment variables:

| Variable | Default | Meaning |
| --- | --- | --- |
| `BIN_DIR` | `target/release` | where `gammaboard` and `gb` live |
| `PORT_BASE` | `5497` | PostgreSQL port; +1 is the evaluator proxy, +2 the sampler proxy |
| `API_PORT` | `8097` | control API |
| `PYTHON` | `python3` | interpreter for the proxy and the analysis |

The run itself is [`run.toml`](run.toml): unit evaluator at 35 ms per sample,
batches of 20, a GammaLoop-style accumulator with 24 histograms of 64 bins,
naive Monte Carlo. Change it if you want a different payload mix; the
`traffic_sampler`/`traffic_evaluator` requirements keep the run on the
harness's own nodes.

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
- The proxy does not do TLS; the generated instance files use
  `sslmode=disable`.
- The meter only moves when a worker reports (every couple of seconds), so
  over a short window it is lumpy; give the measured window a few minutes if
  you care about the last few percent of coverage. Wire rates use the
  proxies' own clock, meter rates the snapshot times.
- Samples/s and reports/s in the table are role totals; only the KiB/s
  columns are per worker.
