# Queue counts on demand — 3 December 2026

Database model 11 removes the maintained queue-counter table/view, deferred
trigger and writer-lane function. Existing batches, inputs, results and checkpoints
are preserved. Earlier migration files are unchanged so databases that recorded
their checksums can advance normally.

The sampler already counted its task's batch rows. Run-wide controls, run summaries
and performance snapshots now do the same. Control counts use four indexed status
predicates in one statement, including the completed-result cursor. Summaries
group metadata for the requested runs; empty queues report zeros. No notification
or in-memory event stream is required to reconstruct authoritative counts.

The new covering index is `(run_id, task_id, status, id) INCLUDE (batch_size)`.
It adds index maintenance to status changes but removes counter-row updates and
locks. Existing sampler count caching is unchanged. Run summaries remain fresh
queries rather than adding a cache to reads also used by the control plane.

## Database measurements

These are PostgreSQL microbenchmarks on a shared host, not integration throughput.
Both databases contain identical batch metadata. The fixture has one run with
200,000 retained completed batches, 11 runs with 2,000 each, and 16 batches of each
live/failed status per run. Reads use warmed data after vacuum/analyze; medians
exclude the first two of seven measurements.

| Operation | Previous writer-lane implementation | Counts on demand |
| --- | ---: | ---: |
| Task counts after the completed cursor | 36.17 ms | 0.23 ms |
| Exact summary across 12 runs | 0.17 ms | 35.87 ms |
| Eight-client status-transition cycles/s | 4,779 | 5,114 (+7.0%) |

The task-read improvement requires the new index; simply changing the predicates
still took 26.44 ms. The summary scan is deliberately a read-time cost. Its cost
grows with retained batch metadata, unlike the old counter lookup. Index-only
reads also depend on visibility/vacuum; these timings are not a worst-case bound.

Each write cycle changes a client's separate batch through claimed, completed and
pending, with separate commits. All eight clients share one run. Three five-second
trials alternate old/new databases. This isolates counter/index write cost; it
does not include claim selection, payloads, evaluators or sampler feedback.

[Raw read plans](../../artifacts/validation/queue-counts-on-demand-20261203/read-timings.json)
and [measurement script](../../artifacts/validation/queue-counts-on-demand-20261203/measure.py)
retain the experiment. The old counter totals and new grouped totals were compared
across the migration before timing. Fixture loading bypassed the old trigger and
rebuilt its totals, then restored the trigger for all measurements.

Regression coverage checks transaction visibility, rollback/savepoints, independent
batch writers, task isolation, cursor filtering, all statuses, empty/deleted queues,
and agreement between run lists, details and performance snapshots. Commit-time
lock rejection still has a test, using a test-only deferred advisory-lock trigger;
it no longer relies on a production queue counter.

Validation passed: 69 PostgreSQL store tests, five targeted indexed-read/transport
regressions, 44 end-to-end workflows (including seeded recovery), and four process
API tests. SQLx upgraded a model-10 fixture with all four batch statuses to model 11
without changing its data or prior migration checksums. Full/minimal library tests
and all three feature configurations' Clippy checks pass. The private test server
is stopped; the running deployment was not migrated or restarted.
