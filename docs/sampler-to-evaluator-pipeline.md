# From sampler draw to evaluator packets and feedback

This describes `codex/training-pipeline-performance` at **`cf423e10`**, inspected on 4 December 2026. It describes the current implementation, including the recent regression fixes. The final section discusses tiered packet sizes; that proposal is **not implemented in production**.

Source links open the implementation checkout at `/shared/codex-2/nfink/gammaboard`. The accompanying line ranges are approximate and refer to this revision. Function names should remain useful after lines move.

**Equal-sized evaluator packets are not a correctness requirement.** Every packet carries its own sample count. The database, evaluator interface, accumulator and feedback assembly already accept different sizes. Uniform sizing is primarily a policy in the packet producer. Once a packet has been issued, however, it is an indivisible unit of claiming, evaluation, submission and retry.

Tiered sizing would apply only to draws that request feedback. Inference should prioritize the largest useful packet allowed by the size cap and target evaluation time. It has no training-window barrier to justify deliberately shrinking the final packets of every draw.

## 1. The different meanings of “batch”

| Unit | What it represents | What sets its size |
|---|---|---|
| Sampler draw | One successful `generate(max_samples)` response | Generation cap, remaining task/campaign allowance, sampler implementation |
| Training window | Samples the sampler wants before an adaptation/model update | Sampler configuration and its `training_remaining` declaration |
| Evaluator packet | One queue row and one evaluator invocation | Automatic packet sizing or `fixed_batch_size`, clipped to the remaining draw |
| Insertion bundle | Several packets committed in one database transaction | `max_insert_bundle_size` |
| Result-fetch window | A bounded range of queue rows inspected for results | `completed_batch_fetch_limit` |

A draw may contain many packets; a training window may contain several draws. **Feedback calls correspond to original draws, not evaluator packets.** The sampler decides when those feedback calls cause a model update.

For example, a 5,000-sample training window drawn in chunks of 2,000, 2,000 and 1,000 can be evaluated using 25 packets of 200 samples. GammaBoard reassembles three feedback calls. Drawing the entire window at once would produce one feedback call, regardless of the packet sizes.

Sources: [generation buffer and draw groups, lines 107–266](/shared/codex-2/nfink/gammaboard/src/sampling/generation.rs:107), [producer, lines 1438–1597](/shared/codex-2/nfink/gammaboard/src/runners/sampler_aggregator.rs:1438).

## 2. The complete route

```mermaid
flowchart TD
    S[Sampler generate call] --> G[Latent draw in generation buffer]
    G --> P[Contiguous evaluator packets]
    P --> I[Binary input encoding and bundled insertion]
    I --> DB[(PostgreSQL: pending packets)]
    DB --> C[Evaluator claims one packet and prefetches one]
    C --> M[Materialize, apply strata and transforms]
    M --> E[Evaluate samples and reduce into packet accumulator]
    E --> R[Encode feedback separately; compress accumulator]
    R --> OUT[(PostgreSQL: completed results)]
    OUT --> F[Fetch ahead; release results in packet-ID order]
    F --> A[Reassemble original draw feedback]
    A --> S
    F --> D[Background accumulator decompression]
    D --> O[Ordered accumulator merge]
    O --> UI[Periodic dashboard publication]
    O --> CP[Consistent recovery checkpoint]
    S --> CP
```

Workers communicate through PostgreSQL; the sampler does not send a packet directly to a particular evaluator. Notifications wake consumers but contain no sample payload. A committed queue row remains available even if a notification is missed.

## 3. Obtaining and holding the sampler draw

The sampler runner first accepts available feedback. It then calls `produce`, before merging any ready heavy accumulator payloads. Generation is paused while a fully issued training window awaits feedback, while the initial probe awaits its result, or when the accumulator backlog reaches its limit.

If a draw is already buffered, the runner continues splitting it. Otherwise it checks the task stop condition, remaining sample budget, campaign allowance and queue demand. New generation normally requires fewer pending packets than active evaluators; this count includes local packets awaiting insertion. This is a refill threshold, not a hard limit on the number of packets produced from one draw.

The request size is:

```text
max_samples = min(max_generation_size,
                  remaining task sample budget, if present,
                  remaining campaign allowance, if present)
```

The sampler returns a batch, `Waiting`, or `Finished`. A batch must contain a positive number of samples within the request limit. An optional `training_remaining` describes the remaining window **including this draw**, and cannot be smaller than the draw. Its presence requests feedback. GammaBoard uses that declaration, rather than inspecting whether a neural model happens to have zero training steps.

For a **process sampler**, `generate` is a synchronous request/reply over stdin/stdout. The frame contains a JSON-RPC envelope followed by a binary block: little-endian `i64` discrete coordinates, `f64` continuous coordinates, then `f64` sampler weights. Optional offsets describe variable-length coordinates. These arrays are not zlib-compressed. GammaBoard validates their lengths and weights and builds an indexed latent batch. For fixed-width domains it transfers the decoded continuous/weight vectors into that representation without rebuilding every point.

**Native Havana training** produces the same indexed representation in Rust and retains the corresponding training samples internally for feedback. **Havana inference** has a different payload: RNG checkpoints at 1,024-sample intervals and an offset. It advances its RNG on the sampler, but avoids shipping all coordinates; the evaluator reproduces them using the frozen grid. This is a compact replay description, not a compression algorithm. Slicing it preserves the same sequence and bounds the evaluator's initial replay to fewer than 1,024 skipped samples.

Sources: [tick ordering, lines 785–837](/shared/codex-2/nfink/gammaboard/src/runners/sampler_aggregator.rs:785), [generation gating and request, lines 1438–1545](/shared/codex-2/nfink/gammaboard/src/runners/sampler_aggregator.rs:1438), [queue demand, lines 658–687](/shared/codex-2/nfink/gammaboard/src/runners/queue.rs:658), [process generation, lines 226–235 and 372–475](/shared/codex-2/nfink/gammaboard/src/sampling/sampler_aggregator/process.rs:226), [frame transport, lines 118–254](/shared/codex-2/nfink/gammaboard/src/process_worker.rs:118), [Havana training, lines 593–654](/shared/codex-2/nfink/gammaboard/src/sampling/sampler_aggregator/havana.rs:593), [Havana inference, lines 732–758](/shared/codex-2/nfink/gammaboard/src/sampling/sampler_aggregator/havana.rs:732), [inference materializer, lines 46–72](/shared/codex-2/nfink/gammaboard/src/sampling/materializer/frozen_havana_inference.rs:46).

## 4. Choosing packet sizes and slicing the draw

### Current automatic sizing

There are two layers. First, a rolling estimate of milliseconds per sample sets a duration-based packet target, approximately `target_batch_eval_ms / observed_ms_per_sample`, bounded by the size cap. The estimate is updated from each accepted result before feedback can open the next draw. Its timing includes materialization, transforms, evaluation and evaluator-side reduction; it excludes queue wait and database result submission. For process evaluators, the synchronous process exchange is inside the evaluation time.

The estimate smooths packet-average costs with sample-count-dependent weighting. It is a fleet-wide statistic, not a prediction of each worker's speed or each individual sample's cost. Retuning has a 15% deadband and a three-observation cooldown.

Second, **only when feedback is requested**, training balancing may reduce the packet size:

| Estimated work in the whole window per evaluator | Requested packet rounds |
|---|---:|
| Cheap window, ordinary variation | 2 |
| At least 200 ms, or packet-cost coefficient of variation above 0.5 | 4 |
| At least 1,000 ms and coefficient of variation above 0.05 | 16 |

A “round” is a sizing calculation, not a synchronized dispatch round or an assignment to particular workers. The calculation uses the remembered window size across dispatch calls. It does **not** progressively shrink packets merely because the buffered tail gets shorter. It increases the requested number of complete worker rounds when necessary to fit the duration-based target/size cap. Integer sample counts can still leave a short final packet.

Normally the sample-count floor is 16; the fine tier can go below it. A useful-work floor also prevents automatic training packets from targeting less than `min(target_batch_eval_ms, 2 ms)` of estimated work, subject to the existing packet target. Thus neither “16 rounds” nor “one sample minimum” promises that many packets for every integrand.

With no feedback declaration, the balancing layer returns the duration-based target unchanged. **Inference already bypasses the 2/4/16-round rule.** The proposed tiered policy should preserve that behavior, using the largest packet permitted by the cap and target duration. A draw remainder can still be smaller; it is not joined with the next draw.

### Explicit fixed size

`fixed_batch_size` disables automatic duration and training-round adjustments. It controls evaluator packets, **not the sampler's draw size**. The setting is clamped to the effective supported range, currently at least 16 and at most `max(max_batch_size, 16)`.

Even this mode has smaller packets at draw/budget remainders and during startup: a fresh accumulator sends a single initial probe of at most 16 samples and waits for its result to merge. No wire format, reduction formula or worker API requires all subsequent packets to have equal sizes. The fixed option is useful for reproducible experiments and explicit tuning; it is not essential to the architecture.

### The actual split

`GenerationBuffer::take_batches(slots, chunk_size)` takes consecutive slices of a single buffered draw. It emits at most `max_batches_per_tick` packets, using one chosen size for that call and clipping the final slice. It never combines two draws in one packet.

For indexed samples, slices copy their selected continuous coordinates and weights and rebuild a compact mapping of the discrete signatures used by that slice. This is not a zero-copy shared view. A draw dispatched whole can instead be moved without slicing. The unsent draw remains in the generation buffer, with sample and coordinate cursors, until exhausted. There is no decompress/split/recompress cycle: packetization happens on in-memory sample arrays, before queue serialization.

Each slice becomes an `EvaluationBatch` containing its sample count/payload, resolved accumulator configuration and optional stratification plan. The runner accounts for samples as produced when it hands these packets to the queue. Training group lengths were recorded from the original draw and remain independent of these packet boundaries.

Sources: [cost estimate, lines 8–44](/shared/codex-2/nfink/gammaboard/src/runners/rolling_metric.rs:8), [duration tuning, lines 1305–1359](/shared/codex-2/nfink/gammaboard/src/runners/queue.rs:1305), [window sizing, lines 119–170](/shared/codex-2/nfink/gammaboard/src/runners/queue.rs:119), [2/4/16 policy, lines 608–655](/shared/codex-2/nfink/gammaboard/src/runners/queue.rs:608), [probe and enqueue, lines 1547–1597](/shared/codex-2/nfink/gammaboard/src/runners/sampler_aggregator.rs:1547), [buffer splitting, lines 164–219](/shared/codex-2/nfink/gammaboard/src/sampling/generation.rs:164), [payload slicing, lines 242–305](/shared/codex-2/nfink/gammaboard/src/sampling/latent_batch.rs:242).

## 5. Publishing packets into PostgreSQL

The queue groups already-sliced packets into insertion bundles. Each bundle has one feedback requirement and up to `max_insert_bundle_size` packets. The queue assigns increasing packet IDs in production order before starting concurrent insertion jobs. IDs are ordering keys, not sample offsets; they need not be consecutive integers.

All locally available bundles are scheduled. A semaphore limits active insertion jobs to `max_concurrent_insert_tasks`. When one releases its permit, another can proceed without the sampler owner executing another tick. The permit covers input encoding as well as the database operation; encoding occurs before acquiring a database connection or row locks.

Each packet is encoded independently:

1. Queue format marker.
2. Accumulator configuration encoded with bincode.
3. Stratification plan serialized to a JSON string, itself stored through bincode.
4. Sample count and latent payload encoded with bincode. Indexed coordinates and weights remain binary numeric arrays.

The encoder writes directly into a PostgreSQL binary `COPY` buffer. A transaction inserts the small `batches` metadata rows and copies the encoded blobs into `batch_inputs`, then commits both together. A bundle is a transaction optimization; workers still claim its packets separately.

There is **no application-level input compression** here. However, the schema requests PostgreSQL **LZ4 TOAST compression** for `batch_inputs.latent_batch` when supported. PostgreSQL may compress/store large values internally; it returns the ordinary binary payload to the client. This does not compress the client-to-database network transfer. If PostgreSQL lacks LZ4 support, the migration leaves the column's compression setting unchanged. The application does not add a second input compression layer.

After commits, the notifier wakes evaluators once enough packets for active work plus one prefetch per worker have committed, or after a short incomplete-wave timeout. Notification coalescing/rate limiting is 2 ms. Concurrent bundles may commit out of order, so workers may see later packets first.

Sources: [queue ingestion, lines 715–734](/shared/codex-2/nfink/gammaboard/src/runners/queue.rs:715), [bundle pump and jobs, lines 1010–1094](/shared/codex-2/nfink/gammaboard/src/runners/queue.rs:1010), [IDs, lines 26–57](/shared/codex-2/nfink/gammaboard/src/core/batch_ids.rs:26), [work encoding, lines 91–149](/shared/codex-2/nfink/gammaboard/src/core/models.rs:91), [latent encoding, lines 376–440](/shared/codex-2/nfink/gammaboard/src/sampling/latent_batch.rs:376), [binary COPY and transaction, lines 110–244](/shared/codex-2/nfink/gammaboard/src/stores/queries/work_queue.rs:110), [LZ4 setting, lines 515–521](/shared/codex-2/nfink/gammaboard/migrations/202610080001_initial_schema.sql:515), [notification coalescing, lines 173–208](/shared/codex-2/nfink/gammaboard/src/runners/queue.rs:173).

## 6. How evaluators receive work

Every evaluator assigned to a run pulls from that run's shared queue. The claim query selects one pending row ordered by `(created_at, id)`, using `FOR UPDATE SKIP LOCKED`. It marks the row claimed by the worker UUID and a unique claim token, then returns its input blob. The token is retained if the outcome of a claim request is uncertain, allowing a retry to recover the same claim.

This is already dynamic work sharing: workers that finish sooner generally claim more packets. There is no central operation that assigns exactly one packet to each evaluator. Ordering is among visible, unlocked rows, not a guarantee that every packet executes in generation order.

Each evaluator has:

- One active packet being materialized/evaluated, or holding its evaluated result.
- One prefetched packet, or a request in flight for that slot.
- One separate result submission in flight from the preceding packet.

When an active packet is taken from the prefetch slot, the next claim starts immediately. **Prefetch is an ownership claim**, not just a read of available work. Another worker cannot take that packet while its owner remains valid. If publishing the preceding result is slow, the worker can finish its current evaluation but then waits for the single submission slot, while preserving both results.

An empty claim waits for a work notification with a staggered 50–100 ms fallback. A notification can trigger a new claim inside the background prefetch job. Abandoned claims are returned to pending when their owner's lease/role is no longer valid. This failure recovery is not load-balancing theft from a slow but healthy worker.

Sources: [claim SQL, lines 291–354](/shared/codex-2/nfink/gammaboard/src/stores/queries/work_queue.rs:291), [prefetch, lines 125–232](/shared/codex-2/nfink/gammaboard/src/runners/evaluator.rs:125), [submission slot, lines 279–395](/shared/codex-2/nfink/gammaboard/src/runners/evaluator.rs:279), [worker tick, lines 676–770](/shared/codex-2/nfink/gammaboard/src/runners/evaluator.rs:676), [abandoned claims, lines 487–518](/shared/codex-2/nfink/gammaboard/src/stores/queries/work_queue.rs:487).

## 7. Materialization, evaluation and local reduction

The evaluator decodes the input blob, ensures its task context is loaded, and materializes the latent payload into concrete points. Indexed payloads reconstruct points; Havana inference replays its frozen grid/RNG state. It then applies the stratification mapping and configured transforms, checks that sample count is preserved, and validates the resulting domain.

The evaluator produces one output per input sample. GammaBoard plans the requested output channels from the accumulator configuration, applies outer point weights and stratum rules, and reduces the outputs into a **single packet accumulator**. For training it also retains one weighted projection value per sample, with stratum metadata when applicable. Histograms sent back through the database are accumulated packet statistics, not every sample's histogram separately.

For a modern **process evaluator**, the worker sends binary discrete/continuous coordinates with a JSON output request. Sampler weights are not sent as part of those input coordinates: the evaluator produces unweighted contributions and GammaBoard performs outer weighting during reduction. The negotiated output format is normally `gammaboard-evaluation-binary-v1`; JSON is a fallback. The older observable-specific path uses `gammaboard-observables-binary-v1`.

These binary formats carry selected numeric outputs and, when requested, sparse histogram entries. Histogram metadata/schema is supplied once and cached. Sparse entries include bin indices, counts, sums, second moments and flow bins. **This is lossless sparse encoding, not zlib compression.** The receiving worker reconstructs sample outputs before reducing them. Native evaluators bypass the subprocess transport but still go through runtime weighting/reduction.

A modern vector-only request avoids returning observable data across the process boundary. A legacy evaluator can require the compatibility path to receive full outputs and discard unrequested channels afterward; the optimization is not guaranteed for arbitrary legacy implementations.

Sources: [materialization and evaluation, lines 773–855](/shared/codex-2/nfink/gammaboard/src/runners/evaluator.rs:773), [weighting/reduction, lines 30–195](/shared/codex-2/nfink/gammaboard/src/evaluation/reduction.rs:30), [process evaluation, lines 131–173](/shared/codex-2/nfink/gammaboard/src/evaluation/evaluator/process.rs:131), [process inputs, lines 269–311](/shared/codex-2/nfink/gammaboard/src/evaluation/evaluator/process.rs:269), [encoding negotiation, lines 387–448](/shared/codex-2/nfink/gammaboard/src/evaluation/evaluator/process.rs:387), [selected-output wire format, lines 1–102 and 131–228](/shared/codex-2/nfink/gammaboard/src/evaluation/wire.rs:1), [sparse statistics, lines 134–178](/shared/codex-2/nfink/gammaboard/src/evaluation/observable_wire.rs:134), [Python encoder, lines 261–350](/shared/codex-2/nfink/gammaboard/process_api/python/src/gammaboard_process/evaluation.py:261).

## 8. Encoding and submitting the result

The worker validates the result and passes an `Arc<BatchResult>` to asynchronous submission. A blocking job performs serialization/compression; it does not run on the evaluator's synchronous evaluation path.

There are two separate result payloads:

| Payload | Representation | Compression |
|---|---|---|
| Per-sample feedback | Bincode encoding of values and optional stratum metadata | No application-level compression |
| Packet accumulator | `GBAC` v1 header, length fields, MessagePack data | zlib with `Compression::fast()` |

The accumulator uses binary integers/floats, without precision reduction. Non-histogram accumulators are packed directly. Histogram accumulators separate immutable layouts from numerical data. The evaluator caches the latest layout; a changed layout is cleared, MessagePack/zlib encoded and SHA-256 identified. It is registered once per `(task_id, schema_id)` in `batch_accumulator_schemas`, with concurrent registration deduplicated. Subsequent results carry its reference and sparse numerical statistics. Those statistics are MessagePack byte blobs inside the compressed accumulator payload. Pooled and conditional stratum histograms retain their separate layouts/data.

The database submission transaction verifies and locks claim ownership, registers a missing schema, and updates the packet to completed while inserting the result in one SQL statement. Commit makes the status and result visible atomically. A database trigger sends a result notification. An acknowledged result is never overwritten on an ambiguous retry; the claim token identifies the previously accepted completion.

**Feedback waits for this encoding and transaction.** Its separation lets the sampler avoid waiting for accumulator *decompression and merging*, but there is no early feedback publication before the evaluator has compressed and committed the accumulator.

PostgreSQL may also apply its ordinary large-value storage policy to result columns. GammaBoard explicitly sets LZ4 for inputs; it does not prescribe a separate result-column compression algorithm beyond the application's zlib frame.

Sources: [result validation/feedback encoding, lines 217–319](/shared/codex-2/nfink/gammaboard/src/evaluation/batch.rs:217), [background encode/submit, lines 1100–1137](/shared/codex-2/nfink/gammaboard/src/stores/pg_store.rs:1100), [GBAC and zlib, lines 13–160](/shared/codex-2/nfink/gammaboard/src/evaluation/accumulator_payload.rs:13), [layout separation, lines 180–268](/shared/codex-2/nfink/gammaboard/src/evaluation/accumulator_payload.rs:180), [ownership and publication, lines 382–459](/shared/codex-2/nfink/gammaboard/src/stores/queries/work_queue.rs:382), [schema table and completion trigger, lines 1–31](/shared/codex-2/nfink/gammaboard/migrations/202612020001_batch_accumulator_payloads.sql:1).

## 9. Collecting results and returning feedback

Completion notifications wake the sampler owner and advance a local revision. Result fetching examines up to `completed_batch_fetch_limit` queue rows in packet-ID order. It returns finished payloads even beyond an unfinished earlier packet and avoids re-fetching payloads already cached. Fetching stops below the earliest unsettled input insertion, so an invisible packet cannot be mistaken for work that never existed.

The store decodes the small bincode feedback immediately and loads any missing histogram schemas. Schema decompression is offloaded and the decoded schemas are cached. Each accumulator is then scheduled for background zlib/MessagePack decoding, with at most two such decode jobs active per sampler.

Only the ordered completed prefix is handed to the sampler. Here “prefix” means the ordered queue rows for this task, not consecutive integer IDs. A later packet may already be decoded, but its feedback cannot pass an earlier unfinished packet. The current scheme reconstructs order from packet IDs and lengths; packets do not carry a general-purpose draw ID plus arbitrary sample-offset map.

The owner validates the received feedback and appends each fragment to the front original-draw group. When that group's sample count is reached, it calls `sampler.feedback` once with the original sample order. Process samplers receive a JSON envelope and uncompressed little-endian binary values/stratum labels. The call is synchronous; model updates inside it block new generation on this sampler object.

After feedback, the owner can generate the next draw before the corresponding accumulators finish decoding. Accumulators are subsequently merged in order; only a successful merge advances completed-sample counters and the live merge cursor. This explains why visible results can lag feedback/model progress slightly.

Result notifications, insert-barrier advancement and immediately available prefixes can trigger reads without waiting for the fallback cadence. The safety fetch interval is 50 ms, and completion can interrupt the ordinary sampler tick delay. The recently discarded “full-page refill fix” is not present; the existing code already requests another read after handing off ready results.

Sources: [fetch scheduling, lines 953–1007](/shared/codex-2/nfink/gammaboard/src/runners/queue.rs:953), [bounded SQL read, lines 44–100](/shared/codex-2/nfink/gammaboard/src/stores/queries/work_queue.rs:44), [schema loading, lines 120–169](/shared/codex-2/nfink/gammaboard/src/stores/pg_store.rs:120), [decode/prefix assembly, lines 1229–1301](/shared/codex-2/nfink/gammaboard/src/runners/queue.rs:1229), [draw feedback grouping, lines 235–265](/shared/codex-2/nfink/gammaboard/src/sampling/generation.rs:235), [feedback and ordered merge, lines 1299–1435](/shared/codex-2/nfink/gammaboard/src/runners/sampler_aggregator.rs:1299), [process feedback, lines 238–257](/shared/codex-2/nfink/gammaboard/src/sampling/sampler_aggregator/process.rs:238), [interruptible tick wait, lines 597–637](/shared/codex-2/nfink/gammaboard/src/runners/node_runner/mod.rs:597).

## 10. Concurrency, backpressure and recovery

| Work | Execution context / overlap |
|---|---|
| Generate, feedback, snapshot; draw slicing; accumulator merge | Serialized on the sampler owner. No concurrent mutation of its sampler object. |
| Input encoding and insertion jobs | Dedicated sampler I/O runtime; encoding is synchronous within each job, database waits are async. A long encode can occupy that runtime's thread. |
| Result fetch and work/result notifications | Sampler I/O runtime, independent of a blocking feedback call. |
| Accumulator/schema decoding | Blocking workers; accumulator decoding has a two-job limit per sampler. |
| Evaluator materialization and evaluation | Synchronous on that evaluator's owner; its prefetch and previous submission can overlap. |
| Result encoding/compression | Blocking worker reached through asynchronous submission. |
| Dashboard publication | State is cloned on the sampler owner; JSON construction and database publication run in the background. |

Existing inserted work can continue while feedback updates a model, but the owner cannot issue another draw or slice more buffered work during that callback. More asynchronous I/O does not make the sampler itself concurrently callable.

Repository defaults, which run/task settings can override:

| Setting | Default | Meaning |
|---|---:|---|
| `max_generation_size` | 262,144 | Samples requested per draw |
| `max_batch_size` | 32,768 | Automatic evaluator packet cap |
| `target_batch_eval_ms` | 2,000 | Duration target, further reduced for training balance |
| `fixed_batch_size` | Unset | Optional explicit evaluator packet override |
| `max_batches_per_tick` | 100 | Packets sliced on one producer pass |
| `max_insert_bundle_size` | 5 | Packets per insertion transaction |
| `max_concurrent_insert_tasks` | 4 | Active insertion jobs |
| `completed_batch_fetch_limit` | 100 | Queue rows per result window; also bounds owner accumulator backlog |
| `io_threads` / `db_pool_size` | 1 / 6 | Sampler background runtime threads / database pool |

Queue counts are indexed reads of packet status with a short-lived local cache, not counters updated by every claim/completion. The queue adds its local unpersisted work when deciding whether to generate. Pending work, outstanding claims, result buffering and insertion permits are distinct constraints; increasing one limit does not remove another bottleneck.

Recovery relies on stable packet identity and three separate positions: results handed to the in-memory feedback pipeline, results actually merged, and the last durable checkpoint. A checkpoint settles insertions, drains locally fetched feedback, joins the corresponding decoding/merging, and saves sampler state, generation buffers, accumulator and queue boundaries consistently. It need not wait for every outstanding evaluator packet to finish. Cleanup retains results needed to replay the checkpoint's outstanding work.

Confirmed aborted insert transactions retry the same IDs and inputs. An uncertain insertion outcome requires restoring a durable state after settling writes. Evaluator submissions retain their results for retry and reject revoked claims. If decoding/merging fails after feedback advanced the model, checkpointing that incomplete state is refused. These rules matter more to a future work-stealing design than equal packet sizes do.

Sources: [runtime, lines 5–38](/shared/codex-2/nfink/gammaboard/src/runners/sampler_io.rs:5), [defaults, lines 8–27](/shared/codex-2/nfink/gammaboard/src/config_defaults/run.toml:8), [counts, lines 512–550](/shared/codex-2/nfink/gammaboard/src/runners/queue.rs:512), [counter removal, lines 1–11](/shared/codex-2/nfink/gammaboard/migrations/202612030002_queue_counts_on_demand.sql:1), [checkpoint, lines 1004–1084 and 1115–1128](/shared/codex-2/nfink/gammaboard/src/runners/sampler_aggregator.rs:1004), [input retry handling, lines 1130–1193](/shared/codex-2/nfink/gammaboard/src/runners/queue.rs:1130), [checkpoint-aware cleanup, lines 782–833](/shared/codex-2/nfink/gammaboard/src/stores/queries/work_queue.rs:782), [dashboard serialization, lines 1152–1229](/shared/codex-2/nfink/gammaboard/src/runners/sampler_aggregator.rs:1152).

## 11. Where tiered packet sizing would fit

The natural insertion point is **between the buffered sampler draw and creation of `EvaluationBatch` packets**, replacing the single-size policy with a sequence of contiguous slice sizes. It need not change the number of sampler draws, the process API, compression formats, database schema, or the number of feedback calls. The existing buffer already tracks where the next slice begins; its present interface chooses one `chunk_size` per call rather than a size for each packet.

For illustration only, a 1,000-sample draw could be split into:

```text
8 × 64 samples, then 8 × 32, then 29 × 8 = 1,000 samples in 45 packets
```

That has fewer claims/submissions/compression frames than the current fine-grained example of 125 × 8, while retaining small packets at the end. These tier counts are not a measured recommendation. The proposed policy would run only when `training_remaining` is present; inference would retain its duration-based maximum size, without this descending sequence.

The potential saving is primarily per-packet overhead: metadata rows, claims, commits, process-call setup, accumulator frames, decoding and merging. Inputs still contain the same samples. Larger packets reduce how often the sampler reconstructs full histogram accumulators from packet results; they do not remove the evaluator's per-sample histogram reconstruction. They may improve vectorization, but that depends on the evaluator.

There are important limits to the argument that slow workers will “always” get small packets near the end:

1. **An early large packet can itself be the final straggler.** A slow worker or unusually costly sample can still be inside it when everyone else exhausts the small packets. Descending sizes shorten later assignments, not work already assigned.
2. **One prefetched packet is already reserved.** A slow worker can hold two early coarse packets. Tier sizing and the amount of work prefetched near a window boundary should therefore be considered together.
3. **Claims use availability and queue order, not a per-worker cost model.** Fast workers also claim the small tail packets. No rule currently chooses smaller packets specifically for slow workers.
4. **Insertion is concurrent.** A descending production sequence is not a strict execution sequence. A requirement that coarse packets become available first would need an explicit publication/claim-order policy, without unnecessarily serializing insertion.
5. **The true barrier is the training window.** If a window spans several draws, restarting a coarse-to-fine schedule on every draw can create a new coarse packet late in that window. The policy should understand the declared window and its unissued remainder.
6. **Size is only an estimate of work.** NLO cost variability and heterogeneous workers make a time-based cap on the first coarse tier useful. Coarsening too aggressively can reintroduce the imbalance that the last fix removed.

I would preserve the explicit fixed-size override, apply tiering only to automatic training, keep each packet within one draw, and preserve production/sample order. Tier progress should be derivable from the saved generation cursor/window state or be included in the recovery state. That makes tiered sizing a contained scheduling change which can be compared against the current uniform fine packets using the same captured samples. Regrouping accumulator sums can change floating-point roundoff, so statistical equivalence should be checked without requiring bitwise-identical accumulated moments.

## 12. What work stealing would additionally require

Unclaimed packets already form a shared pool: any assigned evaluator can take the next available packet. The missing ability is to transfer **claimed** work away from a live worker.

Releasing an unstarted prefetched packet is the smaller change, but still requires coordination with the owner so it cannot start evaluation after release. Transferring part of an actively executing packet is much more invasive. Current evaluator calls return a complete packet; they do not expose a durable per-sample progress boundary or support splitting/cancelling the remaining samples safely.

Such a design would need explicit sample-range identity, coordinated claim revocation/replacement, stale-result rejection, and feedback reassembly that remains correct when a former packet is replaced by subranges. Simply assigning fresh queue IDs to split work could place it after later samples and break the current ID-order-based feedback assembly. Recovery and checkpoint retention would need to understand the replacement too.

Tiering before insertion avoids those ownership changes. It is compatible with the present architecture, but its benefit must be measured against both fewer transactions and the risk of an early large straggler. Useful comparison metrics are window completion time, busiest-worker work above the average, reserved-but-unstarted work at the tail, packets/transactions per window, and result encode/decode time.

For the measured motivation and current limitations, see the [regression report](/shared/codex-2/nfink/gammaboard/docs/benchmarks/regression-fixes-20261204.md). The broader branch-versus-main history is in [training-pipeline.md](/shared/codex-2/nfink/gammaboard/docs/training-pipeline.md).

The subsequent [guided-scheduling experiment](/shared/codex-2/nfink/gammaboard/docs/benchmarks/guided-scheduling-20261204.md) compares declining packet sizes and training prefetch independently. It improves worker balance but shows mixed NLO task times and regressions for cheap training; the production policy remains unchanged.
