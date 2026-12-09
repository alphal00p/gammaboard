# Focused comparison reproduction

This report measures `9e4021da` against `e12e44ee`, not the current `e2cd9a835`
dependency. See [retention and reproduction](../README.md) for the retained source
bundle, source overlay and local raw archive. Binary hashes are in `manifest.json`;
redundant binary copies have been removed and must be rebuilt before a rerun.

The historical driver uses private API 4126 / PostgreSQL 5526, frozen input data,
and CPU assignments 36, 55 and 60. Those ports must be free. Recover the original
raw fixtures from the local archives; rebuild each arm with its recorded lockfile
and native runtime. Then follow `benchmarks/hepkit/README.md` for its `micro` and
`readout` stages. Do not substitute newly built state-format-26 artifacts into the
historical comparison.

The original first old-arm setup failure and the current-arm cold request timeout
are retained in the receipts. The latter trial was repeated with a 600-second
HTTP timeout. Completed-trial medians exclude the interrupted attempt while the
report explicitly records the cold-load limitation.
