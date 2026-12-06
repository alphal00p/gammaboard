# Campaign scaling evidence

These are the final measurements behind the
[campaign scaling report](../../../campaign-incremental-resources.md): baseline
`11d4b2a2` versus the incremental campaign implementation measured on 6 December.
The current arm was an uncommitted tree; `provenance.json` records source/binary
hashes and `source-overlay.tar.gz` preserves its changed/new source files relative
to that baseline. The larger development artifacts are not required to inspect
these results.

- `timings.csv` / `timings.json`: per-case medians, ranges, response sizes and
  refreshed-child counts, with cold construction separate from reloads.
- `responses.tar.gz`: both arms' request logs, saved responses and publication
  timings, using relative `baseline/http` and `current/http` paths.
- `equivalence.json`: 105 saved response comparisons and their tolerances.
- `publication-and-restart.json`: stable scientific snapshot count after a
  telemetry-only refresh, and zero refreshed children after restarting the API.
- `storage.json`: allocated relation sizes at measurement time.
- `checksums.json`: SHA-256 digests of this evidence bundle, excluding itself.

Regenerate comparison files in a new directory, without PostgreSQL or psycopg:

```sh
replay=$(mktemp -d)
tar -xzf docs/benchmarks/2026-12-06/campaign-resources/responses.tar.gz -C "$replay"
python benchmarks/campaign_scaling.py compare --root "$replay"
diff -u docs/benchmarks/2026-12-06/campaign-resources/timings.csv "$replay/timings.csv"
```

For a new timed comparison, follow the [dashboard reproduction guide](../../../../benchmarks/dashboard/README.md).
The fixture has small synthetic histograms and sparse reporting intervals; it does
not establish large-NLO histogram costs or concurrent publisher throughput. The
report retains cold-load regressions and costs that still scale with all children.

CSV line endings are normalized to LF; recorded numerical values are unchanged.
