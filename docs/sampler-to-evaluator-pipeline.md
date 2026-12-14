# From sampler draw to evaluator result: source map

This follows the current code. For scheduling thresholds, queue options,
checkpoint guarantees and the comparison with the old implementation, see
[Training pipeline](training-pipeline.md). Line ranges below are approximate;
function names are the stable navigation points.

## Units and ownership

A **draw** is one `generate` result. A **training window** is the sampler's declared
feedback boundary and may contain several draws. An **evaluator packet** is one
claimable database item. An **insert bundle** groups packets into a transaction.
`fixed_batch_size` controls evaluator packets, not the sampler's draw size.

A 5,000-sample window with a 2,000-sample generation cap can contain draws of
2,000, 2,000 and 1,000 samples. Fixed packets of 200 produce 25 queue items, but
feedback is reassembled into three original draws. Evaluators claim pending work
dynamically; packets are not assigned to a worker when the sampler creates them.

```mermaid
flowchart TD
    S[Sampler generate] --> G[Buffered draw]
    G --> P[Uniform or guided packets]
    P --> I[Encode and insert bundles]
    I --> DB[(PostgreSQL)]
    DB --> C[Claim; optionally prefetch next packet]
    C --> E[Materialize, transform, evaluate and reduce]
    E --> R[Encode feedback and accumulator separately]
    R --> DB
    DB --> F[Fetch and decode completed work ahead]
    F --> A[Release contiguous prefix; assemble draw feedback]
    A --> S
    F --> M[Decode and merge accumulators in order]
    M --> UI[Publish scientific results]
    M --> CP[Consistent checkpoint]
    S --> CP
```

## Draw, packetization and insertion

The sampler owner accepts feedback, attempts generation, then processes ready
accumulator merges. Drawing pauses at a feedback barrier, for the initial probe,
when the accumulator backlog is full, or while task/campaign allowances are
exhausted. `max_generation_size`, task budget and campaign allowance bound the
request; `training_remaining` describes the sampler's window including the draw.
A model configured with zero training steps does not override that declaration.

Inference uses the evaluation-time target and packet cap. Training can use
`auto`, `uniform` or `guided` scheduling. Guided packets shrink with remaining
window work and retain the time-based useful-work floor. There is no percentage
floor. Explicit fixed sizes bypass the selector. See the
[complete sizing rules](training-pipeline.md#8-automatic-and-general-queue-tuning).

| Mechanism | Source and approximate lines |
| --- | --- |
| Owner-loop order, progress and periodic checkpoints | [sampler runner](../src/runners/sampler_aggregator.rs), `tick` / `maybe_checkpoint`, 806–984 |
| Budget checks, generation and packet policy | [sampler runner](../src/runners/sampler_aggregator.rs), `produce`, 1475–1668 |
| Draw splitting, remaining window and original feedback boundaries | [generation buffer](../src/sampling/generation.rs), `buffer_draw` / `take_batches` / `accept_feedback`, 120–290 |
| Automatic selector and guided sizes | [training scheduler](../src/runners/training_schedule.rs), `begin_draw` / `observe` / `guided_packet_size`, 45–220 |
| Local insertion backlog, permits and retries | [queue](../src/runners/queue.rs), `ingest` / `flush_inserts` / `spawn_insert_task`, 892–1403 |
| Binary COPY, ledger views and committed work notifications | [database work queue](../src/stores/queries/work_queue.rs), `insert_batches`, 161–302 |

Insertion jobs use the sampler I/O runtime. A semaphore limits active transactions;
waiting bundles can start when a permit becomes free without waiting for another
sampler tick.

The pending queue is divided into ledger views and a shared section. The insert
gives each live evaluator of the run a view of up to two packets, counting the
packets it already holds (its current claim and prefetch) and its unclaimed view.
Free slots are filled one per evaluator, in random order, before any evaluator
gets a second. Packets beyond the free slots, and guided packets always, go to
the shared section, which any evaluator claims from. A claim clears the
packet's view, so a requeued or reclaimed packet is shared. An unclaimed view
packet returns to the shared section when its evaluator leaves the run or its
lease lapses, or when it has waited about two packet durations (250 ms to 5 s),
checked every 200 ms while views are handed out.

Notifications advertise committed work and contain no sample data.
They are coalesced during insertion waves; the database rows remain authoritative
if a notification is missed. Every idle evaluator of the run receives each
notification, so it names the evaluators whose views received packets, which
always claim, and carries a claim share for the shared packets: about twice the
newly shared packets plus eight, divided by the active evaluators. Each other
idle evaluator claims with that probability and otherwise keeps waiting. Before
thinning, a 128-evaluator zero-delay benchmark ran about 59 claim queries per
packet obtained. While the evaluator count is unknown, and for small fleets,
every idle evaluator claims.

## Encoding and compression boundaries

| Boundary | Representation and work |
| --- | --- |
| Process sampler → sampler owner | JSON-RPC metadata plus little-endian binary coordinate/weight arrays; no zlib compression. Shape and weight validation happen on receipt. |
| Sampler owner → pending database packet | `GBQ4` permits input prefetch; `GBQ5` disables it for guided packets. Metadata uses bincode and a stratification JSON string, followed by the latent batch's binary representation. No general-purpose compression. |
| Native Havana inference packet | Frozen grid plus RNG replay checkpoints/offsets avoids transmitting every coordinate. This is a compact representation, not a compression codec. |
| Process evaluator → evaluator worker | Selected component arrays and optional sparse per-sample observable data. Schema reuse and sparse binary encoding avoid repeated layout/zero-bin transfer; this is separate from database accumulator compression. |
| Evaluator worker → completed database result | Feedback is encoded separately. The reduced accumulator uses MessagePack and fast zlib inside `GBAC` v3. FeynKit sparse deltas retain complete recorded statistics; definitions are shared per task/definition hash. |
| Completed database result → sampler | Bounded background fetch/decode prepares feedback and accumulator payloads separately. Decompression validates frame lengths and stream completion before reconstruction. |

Sources: [queue envelope](../src/core/models.rs), `EvaluationBatch::write_bytes` /
`from_bytes`, 100–165; [process sampler](../src/sampling/sampler_aggregator/process.rs);
[process framing](../src/process_worker.rs); [selected-output and sparse observable codec](../src/evaluation/wire.rs);
[accumulator compression and shared layouts](../src/evaluation/accumulator_payload.rs),
`pack` / `unpack` / `encode_for_queue`, 67–432; and
[Python layout/observable encoding](../process_api/python/src/gammaboard_process/evaluation.py).

## Claiming, evaluation and result handling

Claiming fetches and decodes a packet on the evaluator side. The sampler does not
send a decoded object directly to an evaluator. Prefetch means reserving and
preparing a next packet while the current one is evaluated. Uniform packets and
inference allow this; guided packets suppress speculative input prefetch so that
unclaimed tail work remains available to other evaluators. This is distinct from
the sampler fetching completed results ahead of its feedback boundary.

The evaluator materializes latent samples, applies strata/transforms, evaluates
and reduces them into the requested accumulator. Values-only requests skip
observable construction/transport when the evaluator supports selected output.
Result submission runs asynchronously and is bounded, allowing it to overlap the
next evaluation. Claim tokens and task identity guard retries and stale results.

A claim takes the older of the heads of the evaluator's own view and of the
shared section. A requeued packet keeps its creation time and is shared, so a
view never runs ahead of older shared work; the sampler consumes results in
packet order. Which evaluator takes a packet, and when, does not change any
result.

An idle evaluator backs off between empty claims, from 50 ms up to about one
claim per second with jitter; a work notification naming it or that it draws
claims at once. Packets
a draw leaves unclaimed go to the next winner's prefetch, the next notification or
these polls, which across a large fleet arrive every few milliseconds. Each
result is validated once, right after evaluation, and submitted in one statement
(`submit_batch_result`) that checks the claim, stores the result and completes
the batch, committed asynchronously. A result the store refuses (for example, one
that cannot be encoded) fails its batch like an evaluation error and counts toward
`max_batch_retries`. A claim lost because its evaluator stopped renewing its lease
is requeued and counted separately; after `max_batch_reclaims` such losses the
batch fails, and so does its task. A failed task's unfinished batches are deleted,
and its failed ones kept for their `last_error`; the task-control leader repeats
that deletion every minute in case a crash interrupted it. A retried submission
whose acknowledgement was lost first checks whether its result was stored and
does not send it again. Batch ids come from the wall
clock, and a sampler starts its generator above its checkpoint cursor, so a
resumed sampler on a host with a slower clock still issues ids above it.

| Mechanism | Source and approximate lines |
| --- | --- |
| Input prefetch and decode | [evaluator runner](../src/runners/evaluator.rs), `LatentPrefetchBuffer`, 122–281 |
| Submission overlap | [evaluator runner](../src/runners/evaluator.rs), submission queue, 282–551 |
| Task context, evaluation and reduction | [evaluator runner](../src/runners/evaluator.rs), `tick` / `evaluate_claim`, 865–1052 |
| Claim fencing and result transaction | [database work queue](../src/stores/queries/work_queue.rs), `claim_batch` / `submit_batch_results`, 347–593 |
| Fetch past unfinished queue IDs and ordered delivery | [queue](../src/runners/queue.rs), processed-result prefetch/consumption, 1164–1219 and 1423–1513 |
| Database result window | [database work queue](../src/stores/queries/work_queue.rs), `fetch_completed_window`, 42–113 |

The sampler fetches completed results at most every 50 ms on its own. The
database announces a stored result only while the sampler waits for one. While
packets are out and the sampler is at a training feedback barrier (even if it
is still merging earlier results), or a tick had nothing else to do, it asks for
announcements for 250 ms, renews the request while it keeps waiting, and
fetches once more after each request to pick up results stored just before it
took effect. A sampler that is producing or merging without waiting on feedback,
as in inference, thus causes no notification per result. A run without a
request, before its sampler's first one or after crash recovery empties the
unlogged request table, is notified on every result.

Completed results may be fetched and decoded past an unfinished earlier packet,
but feedback is released only as a contiguous queue prefix and assembled in
original draw order. Feedback can reach the sampler before heavy accumulator
merging finishes. Sampler callbacks still own mutable model state serially; model
training does not run concurrently with a draw from that same model.

Feedback progress, merged scientific statistics and durable checkpoint progress
are separate positions. Checkpoint capture joins outstanding work at a consistent
boundary and commits sampler state, accumulators, queue position and task
performance recovery data together. The detailed rules live in
[checkpointing](training-pipeline.md#7-feedback-and-checkpointing) and
[dashboard recovery](dashboard-resources.md#checkpoints-and-recovery).
