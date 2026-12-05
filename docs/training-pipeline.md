# Training pipeline: main versus the current branch

The branch reduces the work and waiting between a sampler draw and its feedback. It overlaps queue operations and accumulator preparation, sends compact results through PostgreSQL, and chooses evaluator packets that suit the cost of the integrand. Sampler state mutation remains serialized. Feedback, accumulated statistics and recovery checkpoints retain explicit ordering boundaries.

This comparison uses `origin/main` at `36bd97a9`, fetched on 3 December 2026, and `codex/training-pipeline-performance`, including `aa7b0af2` and the subsequent working-tree changes. The relevant pipeline code on that main revision is identical to `f7f9328a`, where the branch started. Main's intervening FastSecDec reference integration does not change these paths.

## 1. What was already in main

Main already had a dedicated sampler I/O runtime, concurrent input-insertion jobs, evaluator prefetch and asynchronous result submission, binary sampler inputs, sparse evaluator-process output, periodic checkpoints, claim tokens, and database-error recovery. These are not new features of this branch.

The changes are in how those pieces cooperate:

| Area | Main | Current approach |
|---|---|---|
| Input insertion | Start a bounded set of jobs; starting more needs the sampler to drive the queue again | Schedule the already-generated bundles immediately; a semaphore bounds active insertion transactions and releases the next job independently |
| Work notification | Notify evaluators after the local insertion backlog drains | Notify as insertions commit, with a short coalescing interval for multi-packet waves |
| Sampler wakeup | Wait for the remainder of the minimum tick interval | Completion notifications can wake the sampler early; the timer remains a fallback |
| Completed results | Fetch and decode an ordered completed prefix | Fetch completed payloads past a hole, prepare them early, and hand off only the ordered prefix |
| Feedback | Wait for the decoded accumulator together with the feedback | Deliver validated feedback before heavy accumulator decoding/merging finishes |
| Database result representation | JSON accumulator repeated for every batch | Compressed binary accumulator, with immutable histogram layouts shared per task/layout |
| Queue counts | Frequent reads; one shared counter row per run | Short-lived count caches; indexed counts from batch status, without maintained counters |
| Training packet size | Four-round training cap also restricts a requested fixed size | Honor fixed sizes; automatic sizing balances worker rounds and avoids excessively cheap packets |
| Dashboard publication | Build JSON on the sampler owner before the asynchronous write | Clone the current state on the owner, then serialize on a blocking worker and write asynchronously |

## 2. Distinguish the units of work

| Term | Meaning | Controlled by |
|---|---|---|
| **Draw** | One successful `sampler.generate(max_samples)` result | `max_generation_size`, remaining task/campaign allowance, and the sampler |
| **Training window** | Samples the sampler wants before an optimization/adaptation step | The sampler's own configuration and `training_remaining` declaration |
| **Evaluator packet/batch** | One queue work item claimed by one evaluator | Automatic sizing or `fixed_batch_size`, clipped by the draw's remaining samples |
| **Insertion bundle** | Several evaluator packets written in one PostgreSQL transaction | `max_insert_bundle_size` |
| **Completed-result window** | A bounded, ordered range of queue IDs examined for finished work | `completed_batch_fetch_limit` |

A draw can become many evaluator packets. A training window can contain multiple draws. Feedback is reassembled for each original draw, preserving its sample order; the sampler decides when that feedback warrants a training update. Neither packet size nor the number of evaluator workers directly sets the number of optimizer steps.

For example, if a sampler supports a 5,000-sample window split into draws capped at 2,000, it can return draws of 2,000, 2,000 and 1,000 samples. A fixed evaluator size of 200 produces 25 packets. The sampler receives three reassembled feedback calls, not 25. When it returns the whole window in one draw, there is one feedback call for that window.

See [generation buffering](../src/sampling/generation.rs) and [feedback structure and stratum handling](../src/sampling/feedback.rs).

## 3. End-to-end data flow

```mermaid
flowchart LR
    S[Sampler generate] --> G[Generation buffer]
    G --> P[Evaluator packets]
    P --> I[Concurrent insert jobs]
    I --> Q[(PostgreSQL work queue)]
    Q --> E[Evaluator claim and prefetch]
    E --> R[Materialize, transform, evaluate, reduce]
    R --> B[Encode and submit batch result]
    B --> Q
    Q --> F[Bounded result prefetch]
    F --> O[Ordered feedback assembly]
    O --> S
    F --> D[Background accumulator decoding]
    D --> M[Ordered accumulator merge]
    M --> U[Progress and result publication]
    M --> C[Checkpoint barrier]
    S --> C
```

The diagram shows concurrency, not independent ownership of sampler state. Calls that touch the sampler object still run on its owner. Checkpointing joins the feedback/model and accumulator paths before saving their combined state.

## 4. Handling sampler results and dispatching work

### Draws and packetization

A sampler result is a latent batch/work description. Process samplers can return materialized latent samples; native Havana can send compact descriptions that the evaluator materializes later. A generation buffer retains any part of the draw that has not yet been dispatched, as well as the feedback groups corresponding to issued draws.

GammaBoard splits this buffer into evaluator packets without crossing a draw boundary. The packet carries its accumulator configuration and, when applicable, the stratification plan. Producing packets updates the live production counters; the sampler's buffered remainder remains part of its recoverable runtime state.

The initial round-trip probe remains: a fresh accumulator first sends a 16-sample packet and waits for its first merged result before normal packetization proceeds. A fixed size therefore does not make every packet identical: the initial probe and final remainders can be smaller.

### Insertion and evaluator wakeups

Each insertion bundle owns its packet IDs and inputs. IDs are allocated in production order even when transactions complete in another order. Metadata rows and binary inputs are committed atomically; inputs use PostgreSQL binary `COPY` as they already did in main.

The branch queues all bundles from the work already handed to the queue. At most `max_concurrent_insert_tasks` jobs hold insertion permits. Releasing a permit lets another queued job proceed without waiting for a sampler tick. Thus “queued insertion tasks” and “active insertion transactions” are now different metrics.

After a successful commit, an insertion job signals the work notifier. A multi-packet wave can signal as soon as enough packets for active evaluation and, for regular scheduling, one prefetch per worker (or all queued packets, if fewer) have committed. An incomplete wave waits at most 2 ms. Broadcasts remain at least 2 ms apart; stale wake permits do not cause empty broadcasts. Single-packet work can signal immediately after idle. The packet count used for these hints is local to the notifier, not a database queue counter. Notifications are hints: committed PostgreSQL rows remain the source of truth.

Evaluators claim work dynamically with `FOR UPDATE SKIP LOCKED` and retain an idempotent claim token across uncertain claim outcomes. There is no fixed assignment of one packet to every worker. The branch also retries a claim directly after receiving a work hint, instead of returning an empty prefetch result and waiting for the next owner-loop pass. A staggered 50–100 ms safety poll remains.

This is different from the experimental “one packet per worker” routing used in the original benchmark. Those benchmark-only controls are not part of the implementation.

### Insert errors

The existing distinction between a confirmed transaction abort and an uncertain outcome remains important:

- A classified retryable abort retains exactly the same IDs and input payload. Retry delays are bounded, and waiting retries do not hold insertion permits.
- An uncertain insertion outcome prevents the runner from advancing or saving the live state. Other writes settle before the supervisor restores the last durable checkpoint.
- The completed-result reader stays below the earliest unsettled insertion ID, so an invisible, uncommitted packet cannot be mistaken for a gap that may be skipped. Advancing that barrier triggers a new fetch even if an earlier, restricted fetch already consumed the completion notification; ready results do not have to wait for the 50 ms fallback.

See [queue implementation](../src/runners/queue.rs), [queue SQL](../src/stores/queries/work_queue.rs) and [evaluator prefetch/submission](../src/runners/evaluator.rs).

## 5. Evaluator results and the two observable encodings

There are two separate transport boundaries. They carry different data and should not be described as one compression feature.

### Evaluator subprocess → evaluator worker: already compact in main

The evaluator process API already negotiates compact binary output. The selected-output contract uses `gammaboard-evaluation-binary-v1`; the older observable-specific path uses `gammaboard-observables-binary-v1`.

These formats send the immutable histogram schema once, followed by sparse numeric records for occupied bins. They preserve counts, correlated per-sample second moments, flow bins and signed zero. Values, optional point details and diagnostics are included according to the requested channels. JSON remains an available fallback.

This is sparse binary encoding, **not zlib compression**. The subprocess reports unweighted per-sample contributions. The evaluator worker applies the sample weights and reduces the samples into its accumulator. A vector-only request avoids returning histogram payloads; it also omits unrequested diagnostic/detail channels.

This branch reuses the same sparse histogram representation and improves layout checking:

- Rust compares immutable fields directly rather than cloning and clearing a full histogram tree for every sample.
- The consolidation applies the same approach to the Python encoder. It copies the initial layout once, then checks names, edges, labels, flags and other immutable metadata without repeated deep copies.
- Equal titles do not merge observables. Observable names and layouts remain part of their identity.

No evaluator-process encoding name or process protocol version changes in this pass. The wire bytes for valid data remain compatible.

See [process protocol](../process_api/protocol.md), [selected-output wire format](../src/evaluation/wire.rs), [shared sparse histogram codec](../src/evaluation/observable_wire.rs), and [Python encoder](../process_api/python/src/gammaboard_process/evaluation.py).

### Evaluator worker → PostgreSQL → sampler: new compressed batch results

After reduction, a batch result contains accumulated moments/observables and, for training, ordered feedback values. Feedback carries the weighted training projection and optional requested/actual stratum assignments. A generic sampler's masked view zeroes contributions assigned to a different stratum; a stratum-aware sampler can interpret the unmasked values and assignments. This existing statistical contract is unchanged. Feedback is separate from the histogram accumulator.

Main serializes the accumulator as JSON for every batch. The branch stores it in a versioned `GBAC` payload: MessagePack inside zlib, with explicit compressed and uncompressed lengths. Integer counters and floating-point data are retained losslessly; this is not quantization or a change in statistical estimators.

For histogram accumulators, immutable layouts are separated from changing numerical data:

1. The encoder compares the layout with its bounded cache.
2. A new layout is cleared, compressed and hashed once. The database stores it under `(task_id, schema_id)`.
3. Each result references that layout and carries its sample counts and sparse accumulated bin statistics. Pooled and conditional stratum layouts are retained.
4. The sampler loads and validates missing schemas, caches them, then reconstructs each accumulator from the layout and numerical data.

The latest encoding uses MessagePack byte blobs for the histogram numeric buffer instead of an array of individual byte values. Both representations remain readable by the tested old/new `GBAC` v1 readers. The encoder also copies only the non-histogram accumulator fields when separating the layout, and evaluator retries share their result through `Arc` rather than cloning it before each submission.

Result encoding and schema decoding run on blocking workers. The publishing transaction registers the schema and writes the result together, with claim ownership checks and idempotent retry handling. Validation of scientific values remains mandatory; the redundant JSON encode/decode validation round trip has been removed.

The consolidation additionally requires an actual zlib stream end at the advertised frame boundary. Adjusting a length header can no longer make a truncated trailer, trailing data or a concatenated stream acceptable. Valid payloads and their format version are unchanged.

See [accumulator payload codec](../src/evaluation/accumulator_payload.rs) and [PostgreSQL store](../src/stores/pg_store.rs).

## 6. Result collection, feedback and accumulator merging

### Fetch ahead without changing feedback order

Main fetches a completed prefix and decodes its full accumulators before returning it. One unfinished packet therefore prevents useful preparation of later results.

The current fetch returns all queue IDs in a bounded window, including unfinished IDs, plus payloads for completed packets not already cached. Completed packets beyond a hole can be fetched and decoded early. The queue still releases only the contiguous completed prefix in ID order. It never delivers later feedback past an unfinished earlier packet.

Two blocking decode jobs per sampler may run concurrently. Prepared results retain both their feedback and their accumulator-decode task. The sampler validates task identity, feedback presence and feedback length before applying the received prefix.

### Feedback can precede heavy merging

Evaluator fragments are reassembled into their original draw. The sampler receives that draw's feedback in its original sample order, including stratum metadata. The sampler determines its own update schedule.

Accumulator decoding can finish later. Evaluation timing is recorded once when validated result metadata arrives, before feedback can open the next draw. It does not wait for accumulator decoding. The owner merges decoded accumulators in order and advances completed-sample counters only after a successful merge. Scalar feedback delivery does not by itself count a batch as merged.

The runner also remembers when a declared training window has been fully issued. It waits for its outstanding feedback instead of repeatedly calling `generate` merely to receive `WAITING`. Samplers that need several draws per training window retain those draw/feedback boundaries.

### Three positions must stay distinct

| Position | Meaning |
|---|---|
| Fetch/handoff cursor | Ordered results already delivered to the sampler's in-memory pipeline |
| Live merge cursor | Results whose accumulators have actually been merged |
| Durable checkpoint cursor | Merge position captured together with sampler state in the committed recovery checkpoint |

The fetch cursor can lead the merge cursor, and both can lead the durable checkpoint. Only a consistent joined state may be checkpointed.

A recovery test exposed an intermediate branch bug: results were removed from the queue before a later bookkeeping query succeeded. A transient error could then discard them without handing them to the sampler. The fixed tick keeps the prefix until all fallible bookkeeping succeeds. The public result accessor now delegates to that same tick/handoff path. Checkpoint draining has a separate purpose: consume already-fetched local results without starting an unbounded new fetch cycle.

If decoding or merging fails after feedback has been applied, the runner marks the pipeline unusable and refuses to checkpoint the advanced model with incomplete statistics. The previous durable recovery state remains the valid boundary.

See [result ingestion and merging](../src/runners/sampler_aggregator.rs) and [generation/feedback ordering](../src/sampling/generation.rs).

## 7. Feedback and checkpointing

Periodic checkpoints and `checkpoint_committed` already exist in main. The branch changes what must be joined before taking a checkpoint, not the sampler snapshot contract.

The save lifecycle is:

1. Stop advancing the sampler object while the save runs.
2. Flush local insertions and settle their outcomes.
3. Drain already-fetched feedback, wait for the corresponding accumulator decodes, and merge them in order.
4. Join relevant background maintenance and finish older observable publications before the final publication.
5. Capture sampler state, accumulated statistics, generation/feedback buffers, progress and queue boundaries as one recovery state.
6. Commit the active checkpoint and any stage snapshot atomically in PostgreSQL.
7. Notify the sampler with `checkpoint_committed(snapshot)` only after the database commit succeeds, passing the snapshot state it returned rather than the entire database checkpoint envelope.

A checkpoint does not need every outstanding evaluator packet to finish. Work already issued at the checkpoint is represented by its queue boundaries and generation/feedback state. Recovery distinguishes retained outstanding work from work created after that boundary. Evaluation may be repeated after recovery; accepted progress and feedback must not be counted twice.

The default periodic trigger is 3,600 seconds, with the sample trigger disabled. Time and sample thresholds are alternatives when both are enabled. Checks happen between ticks, so a long synchronous callback can delay the actual save. The timer uses the runner's activation/last-successful-save baseline; restoring an active runner initializes that monotonic timer again. This timing policy is unchanged by this branch.

Disabling periodic checkpoints does not disable initialization or final/stage snapshots. A successful periodic save replaces the active recovery boundary without creating a new named stage. Failed periodic saves retain the previous boundary and retry after the existing delay. A failed `checkpoint_committed` callback does not undo a database commit; notification is retried while the role remains active, and a newer committed snapshot supersedes an older pending notice.

External model files remain the sampler's responsibility. GammaBoard's database transaction cannot atomically commit an arbitrary filesystem write. The snapshot/commit-notification contract allows the sampler to keep candidate files until their metadata is committed and to clean up superseded files afterward.

Dashboard accumulator snapshots remain JSON and are not substitutes for recovery checkpoints. An updated plot or task result does not imply that model weights and RNG state have just been checkpointed.

## 8. Automatic and general queue tuning

### Automatic evaluator packet sizing

The existing timing controller remains: estimate milliseconds per sample, target `target_batch_eval_ms`, apply the batch-size bounds, and avoid oscillation with a 15% deadband and a three-observation cooldown. Timing statistics retain history rather than restarting at each dashboard publication.

The regular training policy applies these caps around that controller:

- With a fixed evaluator size, use that size subject to the configured maximum, the initial probe and draw remainders. Main's four-round training cap could silently turn a requested 200 into about 66 for 5,000 samples and 19 evaluators.
- Automatic training starts with two rounds across active evaluators. It uses four when estimated evaluator work exceeds 200 ms per worker in the full window, or the existing timing coefficient of variation exceeds 0.5. For windows above one second per worker with packet-cost variation above 5%, it allows 16 rounds. This keeps expensive, uneven work from being concentrated in a few packets.
- Sizing retains the original window size rather than recursively shrinking the tail. If the effective packet cap would produce a partial worker round, it adds a complete round instead: 20k samples, eight workers and cap 1,024 use 24 packets of at most 834 samples. Changes to the target after the initial probe are still respected.
- Very cheap packets are enlarged toward at least 2 ms of evaluation, or the smaller configured target. Existing batch and draw limits still apply. A cheap window may deliberately use fewer evaluators.
- The fine training tier can go below 16 samples, but retains the configured useful-work floor (2 ms by default). The initial probe and explicit fixed-size behavior are unchanged. Window cost uses the original window size, so the tail does not switch back to coarse packets.

Packet ownership remains dynamic. Two rounds do not guarantee exactly two packets per worker. `max_batch_size` and the evaluation-time target can impose smaller packets, and the last packet can be partial.

<a id="selecting-regular-or-guided-training-scheduling"></a>

### Selecting uniform or guided training scheduling

`training_scheduling = "auto"` starts with uniform (formerly regular) packets.
After the initial window, three consecutive complete windows must show both more than 10% excess
work on the busiest worker and at least 5 ms of excess work over the worker
average. The average must be at least twice the effective useful-work floor
(4 ms with defaults). The 5 ms imbalance guard remains independent of that floor.
This enables guided sizing at the next window boundary. Worker-count or window-size
changes restart warmup.

Guided packets start at `ceil(remaining_samples / (2 * active_evaluators))` and
shrink as work is dispatched. The `min_training_batch_eval_ms` useful-work floor, packet
cap and original draw boundaries still apply. There is no percentage floor.
The selected policy is retained across partial draws in a window.

The floor defaults to 2 ms and accepts finite nonnegative values; zero disables it.
Its effective value is capped at `target_batch_eval_ms`. Both uniform and guided
sizing use `ceil(effective_floor_ms / observed_ms_per_sample)`, subject to packet
and window limits. This is estimated useful evaluation work, not a sleep or a
guaranteed minimum duration. The initial probe can also be smaller.

Guided packets disable speculative input prefetch; regular packets and inference
retain it. The packet carries this decision, so workers need no additional lookup.
Guided insertion notifications target one packet per worker rather than two.
After twelve guided windows, two regular probe windows check whether regular
scheduling again has less than 5% imbalance or less than 5 ms excess work.
Good balance under guided alone never switches it off.

The controller uses accepted result timings and the existing stored worker UUID;
it adds no SQL query or maintained database counter. Its bounded advisory state
is not checkpointed. Recovery warms up again, ignores results preceding the newly
observed window, and preserves the existing feedback/checkpoint ordering.
Missing timings, changing fleets and incomplete windows cannot establish a switch.
The queue reader accepts existing `GBQ4` payloads; guided packets use `GBQ5` with
the same payload layout and a no-prefetch meaning. All workers must use matching
executables when guided packets are present.

Run- or task-level `training_scheduling = "uniform"` or `"guided"` forces the policy.
Existing `"regular"` inputs remain accepted and serialize as `"uniform"`.
Inference and explicit fixed evaluator sizes bypass this selector.
See [the selector](../src/runners/training_schedule.rs).

### Settings and their scope

Defaults below are from [the shared run defaults](../src/config_defaults/run.toml).

| Setting | Default | Meaning |
|---|---:|---|
| `training_scheduling` | `auto` | Select uniform or guided scheduling for feedback windows; `uniform` and `guided` force a policy |
| `min_training_batch_eval_ms` | 2 | Useful-work time floor for training batches, capped at the target evaluation time; zero disables it |
| `max_generation_size` | 262,144 | Maximum requested samples in one sampler draw; independent of evaluator packet size |
| `fixed_batch_size` | unset | Override automatic evaluator packet sizing; not the number of samples requested from `generate` |
| `target_batch_eval_ms` | 2,000 | Target evaluation time for the adaptive evaluator packet size |
| `max_batch_size` | 32,768 | Configured packet cap; the controller target has a 16-sample floor, but costly variable training can use smaller packets |
| `max_batches_per_tick` | 100 | Maximum packets taken from the generation buffer in one production pass |
| `max_insert_bundle_size` | 5 | Packets per insertion transaction; not a generation or training window |
| `max_concurrent_insert_tasks` | 4 | Maximum active insertion transactions; waiting jobs can exceed this number |
| `completed_batch_fetch_limit` | 100 | Queue-window size for result fetching and a high-water mark for decoded/merging backlog |
| `max_batch_retries` | 3 | Evaluator-batch failure/reclaim policy; distinct from retrying a confirmed-aborted insertion transaction |
| `min_tick_time_ms` | 10 | Owner-loop fallback pacing; completion notifications can now bypass the remaining delay |
| `io_threads` | 1 | Threads in the sampler's background I/O runtime; does not parallelize sampler methods |
| `db_pool_size` | 6 | Sampler role's pool, subject to the role cap; includes the result-listener connection |
| `frontend_sync_interval_ms` | 2,000 | Progress/publication cadence used unless a separate observable cadence is supplied |
| `observable_sync_interval_ms` | unset | New optional cadence for full observable publication; defaults to `frontend_sync_interval_ms` |
| `performance_snapshot_interval_ms` | 2,000 | Performance/diagnostic publication cadence |

Task-level `queue_tuning` overrides the run defaults for the six public tuning fields:
scheduling policy, useful-work floor, fixed size, target evaluation time, maximum
evaluator size and maximum generation size. Omitting a field restores its run-level
value; automatic sizing requires that no fixed size remain effective. The dashboard
places the two training-only fields in an **Advanced** disclosure. Campaign bulk
edits apply only changed fields; clearing an advanced field restores each child's
run default, including for future matching tasks. The active task is checked every
500 ms. Generation-size changes affect the next draw; packet-size changes affect
later packetization. Already committed packets keep their size. The infrastructure
settings are not the same as these live task overrides.

```toml
# Inside a sample task; omitted fields inherit run defaults.
[task_queue.queue_tuning]
training_scheduling = "guided"
min_training_batch_eval_ms = 5.0
```

The queue aims to keep pending work near the number of active evaluators, counting local work awaiting insertion too. A draw can overshoot this target; it is a refill threshold, not a strict bound on the whole outstanding pipeline.

Queue-count cache lifetimes range from 5 to 250 ms based on estimated packet cost. Insert/result events invalidate the relevant cache; a completed feedback group forces a fresh check before generating more work. Active evaluator counts are refreshed approximately once per second. A drained campaign allocation publishes progress promptly instead of waiting for the normal dashboard interval, allowing its controller to issue further credit.

## 9. Database work and recovery boundaries

### Changed database tasks

- **Input writes:** unchanged binary `COPY` and atomic metadata/input transaction, but insertion jobs can progress independently of the sampler owner and notify earlier.
- **Result writes:** encode before acquiring result-transaction locks; register a new schema and publish the compact result in the same transaction. The status update and result insertion share one SQL statement, saving a round trip while retaining the ownership lock and idempotent retry path.
- **Completion notifications:** a statement-level trigger signals the affected run after result insertion. PostgreSQL delivers notifications on commit.
- **Result reads:** fetch IDs and available payloads in a bounded window, omit already cached payloads, and load missing schemas by task/hash.
- **Queue counts:** database model 11 removes the counter table, view, writer-lane function and deferred trigger. Batch status is the only source of queue counts; claims, results and cleanup perform no additional counter writes.
- **Controller discovery:** campaigns, parameter scans and hyperparameter tuning read only child IDs and spawn labels on each control cycle. They no longer load recursive run summaries or count batch rows merely to identify children. Campaign histogram export uses the same lightweight lookup.
- **Count reads:** task/run control counts use separate indexed status predicates and the completed-result cursor in one statement snapshot. A covering `(run_id, task_id, status, id)` index prevents retained completed history from slowing small live-queue reads. Run summaries group batch rows for the requested runs; performance snapshots aggregate within their existing statement. Counts reflect committed state, including rollback, reclamation and deletion, without replaying events. Exact summaries now cost a scan of retained batch metadata rather than a few counter rows. They are not lifetime progress totals. Existing short-lived sampler count caching remains; no new stale cache is used for completion/control decisions.
- **Cleanup:** continue bounded 2,048-row chunks immediately while saturated, instead of allowing a fixed 2,048-rows-per-second maintenance rate to fall behind.

Cleanup remains constrained by recovery state. It protects work outstanding at the durable checkpoint; consumed work produced after that checkpoint's production boundary can be removed because recovery discards and regenerates that future work. A live merge cursor alone is not permission to delete every earlier row. The existing materialized extraction of checkpoint queue metadata also avoids repeatedly decompressing a large checkpoint per candidate row.

The role connection caps remain two for evaluators and six for samplers. Evaluator claims share their notification connection; sampler result notifications use a connection from the existing pool. A sampler pool with fewer than two connections falls back to polling rather than reserving its only connection for listening.

Notifications improve latency, but correctness does not depend on receiving every notification. Durable rows, claim tokens, bounded safety polling, transaction classification and checkpoint restoration remain the correctness mechanisms.

## 10. What actually runs asynchronously

“Async” can mean awaiting database I/O, running concurrently on the dedicated I/O runtime, or offloading CPU work to a blocking pool. These are different.

| Operation | Execution now | Does the sampler owner wait? |
|---|---|---|
| `generate`, `feedback`, `snapshot`, sampler diagnostics/output callbacks | Serialized on the sampler owner | Yes, for the callback's duration |
| Packet splitting and state/progress bookkeeping | Sampler owner | Yes |
| Input serialization into the PostgreSQL COPY buffer | Inside the insertion job on the sampler I/O runtime | Not directly; it can occupy an I/O-runtime thread |
| Insert transaction and work notification | Background I/O jobs, with insertion permits | Not during ordinary sampling; save/stop barriers settle them |
| Result-listener waits and bounded completion fetching | Background sampler I/O jobs | Consumed on later ticks |
| Evaluator result validation, binary encoding and compression for submission | Blocking worker, followed by async database publication | Evaluator retains the result while submission runs; sampler is independent |
| Schema decompression and batch-accumulator decoding | Blocking workers; batch decoding has two permits per sampler | Ordinary feedback can proceed first; ordered merging/checkpointing waits as needed |
| Accumulator merge and cloning state for publication | Sampler owner | Yes |
| Full observable JSON serialization and database publication | Blocking worker followed by background I/O | Ordinary ticks continue; final/checkpoint publication joins earlier writes |
| Queue-count refresh, lease reclaim, live task settings, progress/telemetry queries | Async calls awaited by the owner where required | Yes, although other runtime work can proceed |
| Durable checkpoint publication | Owner-controlled asynchronous save barrier | Yes; sampler state stays stable until the save finishes |

The branch therefore does not make model training concurrent with drawing from the same model, nor move all database operations out of the owner loop. It removes avoidable serialization and scheduling dependencies while preserving mutable sampler ownership.

`ReadyTask` publishes a background result before waking its consumer. A notification sent immediately before an ordinary `JoinHandle` becomes finished could otherwise wake the owner too early and leave useful work waiting for the fallback timer. The helper is used for insertion, result fetch/decode, cleanup and observable publication. Panic/cancellation still produces an error rather than a fabricated successful result.

## 11. Bounds, visibility and remaining costs

- Decoder concurrency is bounded; one observable publication is in flight at a time; new fetches and generation pause when the pending accumulator backlog reaches its high-water mark. Already-running operations can briefly overshoot that mark.
- Bounds are mostly in samples, packets and jobs, not bytes. Large histogram layouts and high-dimensional materialized draws can still consume substantial memory.
- The encoder retains one recent layout set per store; schema-reader and registration caches are bounded. Alternating many layouts can cause cache churn.
- Compact transport still reconstructs histogram objects on the receiving side. It reduces transfer and parsing costs but does not eliminate histogram reconstruction or reduction work.
- Accumulator merging, state cloning, input serialization, progress/telemetry calls and the sampler's own callbacks remain real costs. A large `io_threads` setting does not make them all parallel.
- Live controls are checked between owner-loop operations. A long synchronous sampler call is not preempted just because a control-poll interval elapsed.
- Dashboard freshness, training-model progress and durable recovery progress are separate. The displayed completed count follows merged statistics, while feedback may already have advanced the model in memory.
- Performance timers overlap. Summing insertion, decoding, evaluator and sampler elapsed times does not reconstruct wall time. Submission time can include CPU encoding and connection-pool waits, not only database execution. Worker busy time includes possible host descheduling and is not a CPU-cycle counter.

These are useful diagnostics: active versus waiting insertion jobs, prefetched completed batches, pending accumulator batches, database pending/claimed counts, generation/feedback timings, and the last successful checkpoint. Together they distinguish model blocking from queue starvation, a slow evaluator tail, decoding backlog or publication overhead.

## 12. Compatibility and consolidation tests

| Format | Main | Branch |
|---|---|---|
| Database model | 8 | 11, through sequential migrations |
| Queue accumulator payload | JSON | JSON remains readable; new results use `GBAC` v1 |
| Sampler/checkpoint envelope | 6 | 6 |
| Sampler/evaluator process protocol | `gammaboard-jsonrpc-v10` | unchanged |
| Selected-output evaluation binary | `gammaboard-evaluation-binary-v1` | unchanged |
| Legacy observable binary | `gammaboard-observables-binary-v1` | unchanged |
| Evaluator input queue envelope | `GBQ` v4 | unchanged |

Histogram payloads still require the GammaLoop feature in the Rust host; scalar/vector paths retain minimal-build support. The migration files are preserved rather than rewritten, so previously recorded migration checksums remain meaningful. Format compatibility does not mean that mixed old/new workers should be used against a newly migrated database; the service and workers should use the same revision.

The consolidation keeps the implementation and its tests organized by their guarantees:

| Coverage | Location |
|---|---|
| Queue refill, insertion concurrency/retry, hole handling and error-safe result handoff | [queue state-machine tests](../src/runners/queue/tests.rs) |
| Feedback-before-merge, failed merges, checkpoint joins, live tuning and sampler-call boundaries | [sampler generation tests](../src/runners/sampler_generation_tests.rs) |
| Result visibility, mixed legacy/compact rows, shared layouts, on-demand queue counts and rollback | [PostgreSQL pipeline regressions](../tests/pg_store_integration/pipeline.rs) |
| Lossless payloads, old/new byte representations, layout-cache invalidation and strict compressed-frame bounds | [accumulator codec tests](../src/evaluation/accumulator_payload.rs) |
| Sparse per-sample statistics, malformed frames, selected channels and optional data | [observable codec](../src/evaluation/observable_wire.rs) and [selected-output codec](../src/evaluation/wire.rs) |
| Python layout reuse, duplicate titles, changed metadata and signed zero | [Python observable encoding tests](../process_api/python/tests/test_observable_encoding.py) |
| Rust/Python process interoperability, selected output and checkpoint notifications | [process API integration tests](../tests/process_api.rs) |
| Worker loss, database failures, periodic checkpoints and exact replay/accounting | [seeded recovery workflows](../tests/e2e/recovery.rs) |

The public queue result accessor is retained as a thin wrapper around the normal error-safe tick, rather than maintaining another result-handoff implementation. Queue unit tests and the PostgreSQL pipeline regressions now live in dedicated modules; their behavioral assertions remain in place.

The new malformed-frame regression first reproduced an accepted truncated zlib trailer, then passed with strict stream-end validation. The Python regression verifies both data round trips and that unchanged layouts are not deep-copied again. Historical benchmark instrumentation and fixed-worker routing remain in their separate artifacts, not in production or ordinary correctness tests.

Validation of this consolidation on 3 December 2026: full, minimal and Symbolica-only builds pass Clippy and their workspace tests (467, 420 and 441 library tests respectively). All 69 PostgreSQL store tests, six cluster-store tests, two database-backed read-model tests, four full-feature process API tests and 44 end-to-end workflows pass. Recovery uses seeds 17, 41, 73 and 113 in training and inference. The Python SDK passes all 85 tests, including the nine new observable-cache cases. See the [full Rust log](../artifacts/validation/training-pipeline-consolidation-20261203/full-rust.log), [feature-matrix log](../artifacts/validation/training-pipeline-consolidation-20261203/features.log) and [Python log](../artifacts/validation/training-pipeline-consolidation-20261203/python.log).

## 13. What the performance evidence establishes

The [implementation and benchmark report](benchmarks/training-pipeline.md) records the initial run-82 diagnosis, the first implementation, follow-up changes, rejected prototypes and validation. The later [32-case automatic-batching comparison](../artifacts/benchmarks/training-matrix-auto-20261203-105119/comparison.md) covers both samplers, four workloads, inference and three training windows.

The largest gains are in cheap work and short training windows. Native Symbolica training improved by 3.16–13.06× over the historical best; inference improved by 7.29× in the matching short case, with a longer run confirming the high rate. Those historical ratios are not all attributable to protocol changes: evaluator and sampler-callback timings also changed on the shared host.

A back-to-back full-output NLO Havana control on the same cores measured 615 → 740 samples/s for a 1,000-sample training window, with busy time rising from 76.2% to 94.4%. Its inference control measured 805 → 728 samples/s while evaluation time per sample rose by 12.2%. The latter is not evidence of an inference speedup. The reports retain both results and the earlier slower candidates.

The matrix used native evaluators and an eager process **sampler**. It is not a benchmark of evaluator subprocess compression. Process-evaluator formats are covered by their codec and interoperability tests; the Python layout-cache consolidation has not been assigned an end-to-end speedup from that matrix.

The throughput measurements predate this consolidation pass. The packet policy and valid wire representations are unchanged by the pass; its additions are layout reuse in Python, stricter malformed-frame rejection, test organization and a single normal result-handoff path. Correctness checks are rerun for the consolidated source rather than treating the old benchmark runs as tests of every subsequent edit.

The subsequent counter-removal checks and database timings are recorded in [queue counts on demand](benchmarks/queue-counts-on-demand.md). The [synthetic evaluator kit](../benchmarks/synthetic/README.md) provides controlled latency, CPU work and histogram payloads for further isolation.

The [focused follow-up](benchmarks/pipeline-iteration-20261204.md) records cap-aware partitioning, result-handoff timing, database submission and evaluator-wakeup comparisons, including rejected candidates.

The [regression-fix follow-up](benchmarks/regression-fixes-20261204.md) compares the retained allocation rule directly with main, including the NLO cases that previously regressed.
