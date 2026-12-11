# Formats and deployment compatibility

Install matching service, client, workers, dashboard, process SDK and deployment
helper revisions. Package versions alone do not establish format compatibility.

## Version matrix

| Contract | Current version |
| --- | --- |
| GammaBoard and Python SDK package | 0.3 |
| Process protocol | `gammaboard-jsonrpc-v10` |
| Selected-output evaluator contract | `gammaboard-evaluation-v3` |
| Selected-output binary encoding | `gammaboard-evaluation-binary-v3` |
| Database model | 22 |
| Batch accumulator payload | `GBAC` followed by byte `0x03` (compressed MessagePack and FeynKit deltas) |
| Sampler checkpoint / saved sampler envelope | 10 |
| Queue envelope | `GBQ` + `0x04`; guided packets use `0x05` to disable input prefetch |
| Performance responses | 2 |
| Management API | `/api/v1` |
| Result export/import bundle | 5 |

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

Migration `202612110001_queue_liveness` is additive within model 22: it applies to an
existing model-22 database in place. It adds a per-batch reclaim count, drops unused
queue indexes, and changes the performance and result-submit functions. Upgrade
the service and every worker together. A worker from before this migration does
not understand the `relevel` answer from `record_task_performance`, so its
performance reports stop once a task's series needs coarser bins.

Migration `202612110002_queue_throughput` is additive and changes no data: it
indexes `nodes.uuid`, drops the unused `last_seen` index (lease renewals become
heap-only updates), lowers the `nodes` fillfactor and sets per-table autovacuum
thresholds for `batches`, `batch_inputs` and `batch_results` and their TOAST
tables, which vacuum no longer truncates. Workers before and
after it run against either schema. Work notifications now carry a claim share;
older evaluators ignore it and claim on every notification, and newer evaluators
treat the empty payload of an older sampler as a request to claim.

Migrations `202612110003_queue_views` and `202612110004_result_waiters` are
additive within model 22 and change no data. The first adds `batches.view_node_uuid`
for ledger views and replaces the all-pending claim index with one for the shared
section and one for views. The second adds the unlogged `run_result_waiters`
table and makes the result trigger announce results only while the run's sampler
has asked for them, or always if it never asked. Current workers need both
migrations. Older workers run against the new schema: their samplers insert only
shared batches and get every result announced, and their evaluators may claim
from any view, which stays correct but no longer uses a matching index. Older
evaluators do not parse the named views in a notification and claim on every
notification.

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
