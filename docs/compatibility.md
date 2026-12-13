# Formats and deployment compatibility

Install matching service, client, workers, dashboard, process SDK and deployment
helper revisions. Package versions alone do not establish format compatibility.

The optional [input weight negotiation](../process_api/protocol.md) keeps
the existing v3 framing for evaluators that do not opt in. A current
`gammaloop_process` worker requires a host that sends the negotiated
weights even on values-only requests. Upgrade the host first. Deploy
[grouped draws](group-mean.md) and cross-observable component selectors
only on workers that understand the new run-card fields.

## Version matrix

| Contract | Current version |
| --- | --- |
| GammaBoard and Python SDK package | 0.3 |
| Process protocol | `gammaboard-jsonrpc-v10` |
| Selected-output evaluator contract | `gammaboard-evaluation-v4` (binary sample rows only) |
| Database model | 22 |
| Batch accumulator payload | `GBAC` followed by byte `0x03` (compressed MessagePack and FeynKit deltas) |
| Sampler checkpoint / saved sampler envelope | 10 |
| Queue envelope | `GBQ` + `0x04`; guided packets use `0x05` to disable input prefetch |
| Performance responses | 2 |
| Management API | `/api/v1` |
| Result export/import bundle | 5 |
| GammaLoop state provenance (`gammaboard.provenance`) | 1 (optional) |

[Runtime checks](../src/compatibility.rs) reject unsupported formats. Model 22 is a
fresh deployment for FeynKit observable protocol 5 (independent aggregates 3) with
additive task and campaign performance series instead of model 21's retained
reports and campaign performance mirror: the
migration chain is again a single initial schema, and there are no readers for
earlier observable snapshots, accumulator payloads, checkpoints, campaign baselines
or result bundles. Recreate the database and runs from their cards. This decision is
specific to that upgrade; it does not prohibit database migrations for subsequent
changes. Generate GammaLoop states (format 27, metadata schema 5) with the pinned
helper; see [state preparation and observable contracts](gammaloop-observables.md).

GammaLoop state provenance is an optional file written by the pinned preparation
helper and bound to the state's metadata revision. If it is absent, has another
schema or belongs to another revision, the provenance counts as unknown: states
stay loadable, and only the warnings in
[compiler provenance](gammaloop-observables.md#compiler-provenance-and-the-floating-point-environment)
change. A later provenance schema must keep reading schema 1, or report it as
unknown, without failing a state.

Current evaluators require the descriptor-based selected-output API; the old
`eval_batch`/`eval` methods, fixed `output` cards and observable binary-v1 codec
are not accepted. Accumulator payloads use one tagged representation, with explicit
projection and moment metadata. Startup does not import `state.json`. Renamed
configuration keys, CLI spellings and API names have no aliases.

Task performance retains lifetime totals, bounded five-minute reports, compact
graphs and recovery-checkpoint copies. Dashboard and campaign reductions are
rebuildable caches. Observable definitions are shared by hash; complete recorded
moments stay in scientific snapshots and checkpoints.

Database backups do not include external sampler artifacts or physics states.
Before starting work, validate cards and external workers on their execution host:

```bash
gb run validate run.toml
gb local run validate run.toml --probe
```

The [evaluator checker](../process_api/integration.md) and
[sampler checker](../process_api/README.md#check-a-sampler) exercise process workers
without a service or database. Sampler stage handoff and numerical replay checks
are opt-in; configuration and artifact ownership remain with the user.

## Contract references

- [CLI reference](local-cli.md): commands, file ownership and remote/local scope.
- [Management API](management-api.md): receipts, retries and shutdown.
- [Process protocol](../process_api/protocol.md): negotiated capabilities, encodings
  and callback compatibility.
- [Execution model](execution-model.md#tasks-checkpoints-and-failures): checkpoint
  recovery and external artifact ownership.
- [Backup and recovery](operations.md#backup-and-recovery): operational recovery.

Historical changes belong in the [changelog](../CHANGELOG.md); dated measurements
and validation reports describe the revisions they tested.
