use crate::core::EvaluationBatch;
use crate::core::{
    BatchFailOutcome, BatchQueueCounts, EvaluatorPerformanceSnapshot, InsertBatchesMetrics,
    InsertBatchesOutcome, SamplerAggregatorPerformanceSnapshot, StoreError, WorkerRole,
};
use crate::database_traffic as traffic;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, QueryBuilder};
use std::time::Instant;

pub(crate) struct CompletedBatchRaw {
    pub batch_id: i64,
    pub task_id: i64,
    pub requires_training_values: bool,
    pub batch_size: i32,
    pub values: Option<Vec<u8>>,
    pub accumulator: crate::evaluation::accumulator_payload::AccumulatorPayload,
    pub completed_at: Option<DateTime<Utc>>,
    pub total_eval_time_ms: Option<f64>,
    pub worker_uuid: Option<String>,
}

pub(crate) struct EncodedBatchResult {
    pub values: Option<Vec<u8>>,
    pub accumulator: crate::evaluation::accumulator_payload::EncodedAccumulator,
}

fn accumulator_payload(
    batch_id: i64,
    bytes: Option<Vec<u8>>,
    schema_id: Option<String>,
) -> Result<crate::evaluation::accumulator_payload::AccumulatorPayload, sqlx::Error> {
    use crate::evaluation::accumulator_payload::AccumulatorPayload;
    match bytes {
        Some(bytes) => Ok(AccumulatorPayload::compact(bytes, schema_id)),
        _ => Err(sqlx::Error::Protocol(format!(
            "completed batch {batch_id} has invalid accumulator storage"
        ))),
    }
}

pub(crate) async fn fetch_completed_window(
    pool: &PgPool,
    run_id: i32,
    task_id: i64,
    limit: usize,
    after: Option<i64>,
    before: i64,
    cached: &[i64],
) -> Result<crate::core::CompletedWindow, StoreError> {
    let rows = sqlx::query_as::<_, (i64, i64, bool, i32, String, Option<Vec<u8>>, Option<Vec<u8>>, Option<String>, Option<DateTime<Utc>>, Option<f64>, Option<String>)>(r#"
        WITH queue_window AS (
            SELECT id,task_id,requires_training_values,batch_size,status,claimed_by_node_uuid
            FROM batches
            WHERE run_id=$1 AND task_id=$2 AND id>$3 AND id<$4
            ORDER BY id LIMIT $5
        ), frontier AS (
            SELECT min(id) AS id FROM queue_window WHERE status<>'completed'
        )
        SELECT b.id,b.task_id,b.requires_training_values,b.batch_size,b.status,
               r."values",r.accumulator_payload,r.accumulator_schema_id,r.completed_at,r.total_eval_time_ms,
               CASE WHEN r.batch_id IS NOT NULL THEN b.claimed_by_node_uuid END
        FROM queue_window b
        LEFT JOIN batch_results r ON r.batch_id=b.id AND b.status='completed' AND NOT (b.id=ANY($6))
        -- Results are applied in ID order up to the first unfinished batch; beyond
        -- it only uncached results matter, not the status of every queued batch.
        WHERE b.id<=COALESCE((SELECT id FROM frontier),b.id) OR r.batch_id IS NOT NULL
        ORDER BY b.id
    "#).bind(run_id).bind(task_id).bind(after.unwrap_or(0)).bind(before)
        .bind(limit as i64).bind(cached).fetch_all(traffic::read(pool)).await?;
    traffic::bytes(
        false,
        traffic::RESULTS,
        rows.iter()
            .map(|r| r.5.as_ref().map_or(0, Vec::len) + r.6.as_ref().map_or(0, Vec::len))
            .sum(),
    );
    let mut window = crate::core::CompletedWindow::default();
    for (
        batch_id,
        task_id,
        requires_training_values,
        batch_size,
        status,
        values,
        bytes,
        schema_id,
        completed_at,
        total_eval_time_ms,
        worker_uuid,
    ) in rows
    {
        window.batch_ids.push(batch_id);
        if status != "completed" || cached.contains(&batch_id) {
            continue;
        }
        let accumulator = accumulator_payload(batch_id, bytes, schema_id)?;
        let feedback = crate::evaluation::BatchResult::decode_feedback(values.as_deref())
            .map_err(|e| StoreError::store(e.to_string()))?;
        window.completed.push(crate::core::FetchedBatch {
            batch_id,
            task_id,
            requires_training_values,
            batch_size: batch_size as usize,
            feedback,
            accumulator,
            completed_at,
            total_eval_time_ms,
            worker_uuid,
        });
    }
    Ok(window)
}

const PG_COPY_BINARY_HEADER: &[u8] = b"PGCOPY\n\xff\r\n\0";

/// Batches an evaluator may hold through its view: claimed ones (the current
/// batch and its prefetch) plus pending ones assigned to it.
const VIEW_DEPTH: i64 = 2;

/// A node `n` that may hold a ledger view of run `run`: a live evaluator of the
/// run that is not shutting down. Views go to these nodes and stay with them.
fn view_holder(run: &str) -> String {
    format!(
        "n.active_run_id = {run} AND n.active_role = 'evaluator'
         AND n.lease_expires_at > now() AND n.shutdown_requested_at IS NULL"
    )
}

fn encode_batch_inputs_copy_binary(
    batch_ids: &[i64],
    batches: &[crate::core::EvaluationBatch],
) -> Result<(Vec<u8>, usize), sqlx::Error> {
    let mut out = Vec::new();
    let mut payload_bytes = 0;
    out.extend_from_slice(PG_COPY_BINARY_HEADER);
    out.extend_from_slice(&0_i32.to_be_bytes());
    out.extend_from_slice(&0_i32.to_be_bytes());

    for (batch_id, batch) in batch_ids.iter().zip(batches) {
        out.extend_from_slice(&2_i16.to_be_bytes());

        out.extend_from_slice(&8_i32.to_be_bytes());
        out.extend_from_slice(&batch_id.to_be_bytes());

        let length_offset = out.len();
        out.extend_from_slice(&0_i32.to_be_bytes());
        let length = batch
            .write_bytes(&mut out)
            .map_err(|err| sqlx::Error::Protocol(format!("invalid latent batch: {err}")))?;
        let field_length = i32::try_from(length)
            .map_err(|_| sqlx::Error::Protocol("latent batch exceeds COPY field size".into()))?;
        out[length_offset..length_offset + 4].copy_from_slice(&field_length.to_be_bytes());
        payload_bytes += length;
    }

    out.extend_from_slice(&(-1_i16).to_be_bytes());
    Ok((out, payload_bytes))
}

pub(crate) async fn insert_batches(
    pool: &PgPool,
    fence: Option<&super::SamplerFence>,
    run_id: i32,
    task_id: i64,
    requires_training_values: bool,
    batch_ids: &[i64],
    batches: &[crate::core::EvaluationBatch],
) -> Result<InsertBatchesOutcome, sqlx::Error> {
    let _trace = crate::utils::pipeline_trace::Span::new(
        "insert",
        task_id,
        batch_ids.first().copied().unwrap_or(0),
        batches.iter().map(|b| b.samples.nr_samples).sum(),
    );
    if batches.is_empty() {
        return Ok(InsertBatchesOutcome::default());
    }
    if batch_ids.len() != batches.len() {
        return Err(sqlx::Error::Protocol(format!(
            "batch id count mismatch: ids={}, batches={}",
            batch_ids.len(),
            batches.len()
        )));
    }

    let started = Instant::now();
    // Prepare bytes before acquiring a connection or any database locks.
    let serialize_started = Instant::now();
    let encode_trace =
        crate::utils::pipeline_trace::Span::new("input_encode", task_id, batch_ids[0], 0);
    let (copy_payload, payload_bytes) = encode_batch_inputs_copy_binary(batch_ids, batches)?;
    let serialize_ms = serialize_started.elapsed().as_secs_f64() * 1000.0;
    drop(encode_trace);
    crate::utils::pipeline_trace::event("input_bytes", task_id, batch_ids[0], payload_bytes);

    let begin_trace =
        crate::utils::pipeline_trace::Span::new("insert_begin", task_id, batch_ids[0], 0);
    let mut tx = pool.begin().await?;
    drop(begin_trace);
    if let Some(fence) = fence {
        fence.check(&mut tx).await?;
    }
    let sizes: Vec<i32> = batches
        .iter()
        .map(|batch| batch.samples.nr_samples as i32)
        .collect();
    let viewable: Vec<bool> = batches.iter().map(|batch| batch.allow_prefetch).collect();
    let insert_batches_started = Instant::now();
    // Fill free evaluator slots first, one per evaluator in random order before
    // any second slot; batches without a free slot go to the shared section.
    // Guided packets (no prefetch) always do: their tail must go to whoever is
    // free. Concurrent inserts may both count a slot as free; that only makes a
    // view one batch deeper until the owner or aging takes it.
    // `held` reads claimed rows and pending view rows separately, so neither
    // part visits the shared backlog.
    let views: Vec<Option<String>> = sqlx::query_scalar(&format!(
        r#"
        WITH input AS (
            SELECT i.id, i.batch_size,
                CASE WHEN i.viewable
                    THEN count(*) FILTER (WHERE i.viewable) OVER (ORDER BY i.ord) END AS slot
            FROM unnest($4::bigint[], $5::integer[], $6::boolean[])
                WITH ORDINALITY AS i(id, batch_size, viewable, ord)
        ), held AS (
            SELECT h.uuid, count(*) AS batches
            FROM (
                SELECT b.claimed_by_node_uuid AS uuid FROM batches b
                WHERE b.run_id = $1 AND b.status = 'claimed'
                UNION ALL
                SELECT b.view_node_uuid FROM batches b
                WHERE b.run_id = $1 AND b.status = 'pending' AND b.view_node_uuid IS NOT NULL
            ) h
            GROUP BY h.uuid
        ), slots AS (
            SELECT n.uuid, row_number() OVER (ORDER BY s.depth, random()) AS slot
            FROM nodes n
            LEFT JOIN held h ON h.uuid = n.uuid
            CROSS JOIN LATERAL generate_series(COALESCE(h.batches, 0) + 1, $7) AS s(depth)
            WHERE {holder}
              AND (SELECT count(*) FROM input WHERE slot IS NOT NULL) > 0
        )
        INSERT INTO batches (
            id, run_id, task_id, requires_training_values, batch_size, status, view_node_uuid
        )
        SELECT i.id, $1, $2, $3, i.batch_size, 'pending', s.uuid
        FROM input i LEFT JOIN slots s ON s.slot = i.slot
        RETURNING view_node_uuid
        "#,
        holder = view_holder("$1"),
    ))
    .bind(run_id)
    .bind(task_id)
    .bind(requires_training_values)
    .bind(batch_ids)
    .bind(&sizes)
    .bind(&viewable)
    .bind(VIEW_DEPTH)
    .fetch_all(traffic::write(&mut *tx))
    .await?;
    let views: Vec<String> = views.into_iter().flatten().collect();
    let insert_batches_exec_ms = insert_batches_started.elapsed().as_secs_f64() * 1000.0;

    let insert_inputs_started = Instant::now();
    traffic::operation(true);
    let mut copy_in = tx
        .copy_in_raw(
            r#"
            COPY batch_inputs (
                batch_id,
                latent_batch
            ) FROM STDIN WITH (FORMAT binary)
            "#,
        )
        .await?;
    traffic::bytes(true, traffic::INPUTS, payload_bytes);
    copy_in.send(copy_payload).await?;
    let copied_rows = copy_in.finish().await?;
    if copied_rows != batches.len() as u64 {
        return Err(sqlx::Error::Protocol(format!(
            "COPY batch_inputs inserted {copied_rows} rows, expected {}",
            batches.len()
        )));
    }
    let insert_inputs_exec_ms = insert_inputs_started.elapsed().as_secs_f64() * 1000.0;

    let commit_started = Instant::now();
    tx.commit().await?;
    let commit_ms = commit_started.elapsed().as_secs_f64() * 1000.0;
    for (id, batch) in batch_ids.iter().zip(batches) {
        crate::utils::pipeline_trace::event("inserted", task_id, *id, batch.samples.nr_samples);
    }

    Ok(InsertBatchesOutcome {
        batch_ids: batch_ids.to_vec(),
        views,
        metrics: InsertBatchesMetrics {
            serialize_ms,
            payload_bytes,
            insert_batches_exec_ms,
            insert_inputs_exec_ms,
            commit_ms,
            end_to_end_ms: started.elapsed().as_secs_f64() * 1000.0,
        },
    })
}

pub(crate) async fn get_batch_queue_counts(
    pool: &PgPool,
    run_id: i32,
    task_id: Option<i64>,
    completed_after_batch_id: Option<i64>,
) -> Result<BatchQueueCounts, sqlx::Error> {
    // Separate predicates let PostgreSQL use the status/cursor indexes instead
    // of scanning every retained completed batch to count the small live queue.
    // All four counts use the same statement snapshot, for both task and run reads.
    let mut query = QueryBuilder::<Postgres>::new("SELECT ");
    for (index, status) in ["pending", "claimed", "completed", "failed"]
        .into_iter()
        .enumerate()
    {
        if index > 0 {
            query.push(", ");
        }
        query
            .push("(SELECT count(*) FROM batches WHERE run_id=")
            .push_bind(run_id);
        query.push(" AND status='").push(status).push("'");
        if let Some(task_id) = task_id {
            query.push(" AND task_id=").push_bind(task_id);
        }
        if status == "completed" {
            query
                .push(" AND id>")
                .push_bind(completed_after_batch_id.unwrap_or(0));
        }
        query.push(")");
    }
    let (pending, claimed, completed, failed) = query
        .build_query_as::<(i64, i64, i64, i64)>()
        .fetch_one(traffic::read(pool))
        .await?;
    Ok(BatchQueueCounts {
        pending,
        claimed,
        completed,
        failed,
    })
}

pub(crate) async fn claim_batch<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    run_id: i32,
    node_uuid: &str,
    claim_token: &str,
) -> Result<Option<(i64, i64, bool, EvaluationBatch)>, sqlx::Error> {
    let mut operation = traffic::ClaimOperation::new();
    let row = sqlx::query_as::<_, (i64, i64, bool, Vec<u8>)>(
        r#"
        WITH existing_claim AS (
            SELECT b.id, b.task_id, b.requires_training_values
            FROM batches b
            WHERE b.claim_token = $3 AND b.claimed_by_node_uuid = $1
              AND b.run_id = $2 AND b.status = 'claimed'
        ), may_claim AS (
            SELECT 1
            WHERE NOT EXISTS (SELECT 1 FROM batches WHERE claim_token = $3)
              AND EXISTS (
                  SELECT 1
                  FROM nodes n
                  WHERE n.uuid = $1
                    AND n.active_run_id = $2
                    AND n.active_role = 'evaluator'
                    AND n.lease_expires_at > now()
              )
        ), own_head AS (
            -- Only this evaluator claims from its view, so nothing is skipped.
            SELECT b.id, b.created_at FROM batches b
            WHERE EXISTS (SELECT 1 FROM may_claim)
              AND b.run_id = $2 AND b.status = 'pending' AND b.view_node_uuid = $1
            ORDER BY b.created_at, b.id
            LIMIT 1
            FOR UPDATE SKIP LOCKED
        ), shared_head AS (
            SELECT b.id, b.created_at FROM batches b
            WHERE EXISTS (SELECT 1 FROM may_claim)
              AND b.run_id = $2 AND b.status = 'pending' AND b.view_node_uuid IS NULL
              -- A process that rejects a batch immediately can otherwise
              -- consume every retry before a peer finishes its current batch.
              -- Keep working on other inputs. Only check peers for a recent
              -- rejection of this very batch by the requesting worker; a
              -- requeued batch is always shared.
              AND CASE WHEN b.claimed_by_node_uuid = $1 AND b.retry_count > 0
                         AND b.claimed_at > statement_timestamp() - interval '2 seconds'
                  THEN NOT EXISTS (
                      SELECT 1 FROM nodes peer
                      WHERE peer.active_run_id = $2 AND peer.active_role = 'evaluator'
                        AND peer.uuid <> $1 AND peer.shutdown_requested_at IS NULL
                        AND peer.lease_expires_at > statement_timestamp()
                  )
                  ELSE TRUE
              END
            ORDER BY b.created_at, b.id
            LIMIT 1
            FOR UPDATE SKIP LOCKED
        ), next_batch AS (
            -- The older head: a requeued batch keeps its creation time and is
            -- shared, and the sampler releases results only in batch order.
            SELECT h.id
            FROM (SELECT * FROM own_head UNION ALL SELECT * FROM shared_head) h
            ORDER BY h.created_at, h.id
            LIMIT 1
        ),
        claimed AS (
            UPDATE batches b
            SET status = 'claimed',
                claimed_by_node_name = (
                    SELECT n.name
                    FROM nodes n
                    WHERE n.uuid = $1
                ),
                claimed_by_node_uuid = $1,
                claimed_at = now(),
                claim_token = $3,
                -- Only pending batches have a view, so no requeue restores one.
                view_node_uuid = NULL
            FROM next_batch n
            WHERE b.id = n.id
              -- A claim lost in a database crash only returns its batch to the
              -- queue; the evaluator's submit then reports lost ownership. Skip
              -- the WAL flush, as submits do.
              AND set_config('synchronous_commit', 'off', true) IS NOT NULL
            RETURNING b.id, b.task_id, b.requires_training_values
        )
        SELECT c.id, c.task_id, c.requires_training_values, i.latent_batch
        FROM (SELECT * FROM existing_claim UNION ALL SELECT * FROM claimed) c
        JOIN batch_inputs i ON i.batch_id = c.id
        "#,
    )
    .bind(node_uuid)
    .bind(run_id)
    .bind(claim_token)
    .fetch_optional(executor)
    .await;
    operation.resolved(
        row.as_ref()
            .ok()
            .and_then(|row| row.as_ref())
            .map(|row| row.1),
    );
    let row = row?;

    if let Some((batch_id, task_id, requires_training_values, latent_bytes)) = row {
        traffic::bytes_for(task_id, false, traffic::INPUTS, latent_bytes.len());
        let batch = EvaluationBatch::from_bytes(&latent_bytes)
            .map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
        Ok(Some((batch_id, task_id, requires_training_values, batch)))
    } else {
        Ok(None)
    }
}

pub(crate) async fn release_claimed_batches_for_worker(
    pool: &PgPool,
    run_id: i32,
    node_uuid: &str,
) -> Result<u64, sqlx::Error> {
    // Its unclaimed view goes back to the shared section with its claims. The
    // two updates touch disjoint rows: claimed ones and pending view ones.
    let released: i64 = sqlx::query_scalar(
        r#"
        WITH released AS (
            UPDATE batches
            SET status = 'pending',
                claimed_by_node_name = NULL,
                claimed_by_node_uuid = NULL,
                claim_token = NULL,
                claimed_at = NULL
            WHERE run_id = $1
              AND status = 'claimed'
              AND claimed_by_node_uuid = $2
            RETURNING 1
        ), unviewed AS (
            UPDATE batches SET view_node_uuid = NULL
            WHERE run_id = $1 AND status = 'pending' AND view_node_uuid = $2
        )
        SELECT count(*) FROM released
        "#,
    )
    .bind(run_id)
    .bind(node_uuid)
    .fetch_one(traffic::write(pool))
    .await?;
    Ok(released as u64)
}

/// Whether an earlier attempt of this claim's result was stored. `false`: the
/// claim is still open and the result must be sent.
pub(crate) async fn submitted_before(
    pool: &PgPool,
    batch_id: i64,
    node_uuid: &str,
    claim_token: &str,
) -> Result<bool, StoreError> {
    let row = sqlx::query_as::<_, (String, bool)>(
        "SELECT b.status::text, EXISTS(SELECT 1 FROM batch_results r WHERE r.batch_id=b.id)
         FROM batches b WHERE b.id=$1 AND b.claimed_by_node_uuid=$2 AND b.claim_token=$3",
    )
    .bind(batch_id)
    .bind(node_uuid)
    .bind(claim_token)
    .fetch_optional(traffic::read(pool))
    .await?;
    match row
        .as_ref()
        .map(|(status, stored)| (status.as_str(), *stored))
    {
        Some(("claimed", _)) => Ok(false),
        Some(("completed", true)) => Ok(true),
        Some(("completed", false)) => Err(closed_claim(batch_id, node_uuid, true)),
        _ => Err(closed_claim(batch_id, node_uuid, false)),
    }
}

/// Why a result cannot be stored for a claim that is no longer open.
fn closed_claim(batch_id: i64, node_uuid: &str, completed_without_result: bool) -> StoreError {
    if completed_without_result {
        StoreError::store(format!("completed batch {batch_id} has no result"))
    } else {
        StoreError::batch_ownership_lost(batch_id, node_uuid)
    }
}

/// Accumulator schema ids each task (or, before it is known, no task) holds.
pub(crate) type RegisteredSchemas =
    std::collections::HashMap<Option<i64>, std::collections::HashSet<String>>;

/// One round trip per result: `submit_batch_result` checks the claim, stores the
/// result and completes the batch in one statement, committed asynchronously.
/// `registered` remembers schemas sent before; a task that lacks one answers
/// `schema` and the result is sent again with it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn submit_batch_results(
    pool: &PgPool,
    batch_id: i64,
    node_uuid: &str,
    claim_token: &str,
    encoded: EncodedBatchResult,
    registered: &std::sync::Mutex<RegisteredSchemas>,
    eval_time_ms: f64,
    known_task: Option<i64>,
) -> Result<(), StoreError> {
    let _trace = crate::utils::pipeline_trace::Span::new("submit", 0, batch_id, 0);
    let schema = encoded.accumulator.schema.as_deref();
    let schema_id = schema.map(|schema| schema.id.as_str());
    let result_bytes =
        encoded.values.as_ref().map_or(0, Vec::len) + encoded.accumulator.bytes.len();
    let mut with_schema = schema.is_some_and(|s| {
        !registered
            .lock()
            .unwrap()
            .get(&known_task)
            .is_some_and(|ids| ids.contains(&s.id))
    });
    loop {
        let definition = schema.filter(|_| with_schema);
        let answer = sqlx::query_as::<_, (String, Option<i64>)>(
            "SELECT outcome,task FROM submit_batch_result($1,$2,$3,$4,$5,$6,$7,$8)",
        )
        .bind(batch_id)
        .bind(node_uuid)
        .bind(claim_token)
        .bind(encoded.values.as_deref())
        .bind(encoded.accumulator.bytes.as_slice())
        .bind(schema_id)
        .bind(definition.map(|schema| schema.bytes.as_slice()))
        .bind(eval_time_ms)
        .fetch_one(traffic::write(pool))
        .await;
        // The payload was sent whether or not the statement committed.
        let task = answer
            .as_ref()
            .ok()
            .and_then(|(_, task)| *task)
            .or(known_task);
        let charge = |category, n| match task {
            Some(task) => traffic::bytes_for(task, true, category, n),
            None => traffic::bytes(true, category, n),
        };
        charge(traffic::RESULTS, result_bytes);
        if let Some(definition) = definition {
            charge(traffic::DEFINITIONS, definition.bytes.len());
        }
        let (outcome, _) = answer?;
        match outcome.as_str() {
            "ok" => {
                crate::utils::pipeline_trace::event("submitted", 0, batch_id, 0);
                if let Some(id) = schema_id.filter(|_| with_schema) {
                    let mut cache = registered.lock().unwrap();
                    if cache.values().map(|ids| ids.len()).sum::<usize>() >= 512 {
                        cache.clear();
                    }
                    cache.entry(known_task).or_default().insert(id.to_owned());
                }
                return Ok(());
            }
            "schema" if !with_schema => with_schema = true,
            "missing" => return Err(closed_claim(batch_id, node_uuid, true)),
            _ => return Err(closed_claim(batch_id, node_uuid, false)),
        }
    }
}

/// A claim lost this often fails its batch: something about the batch keeps
/// killing or stalling its evaluators, and requeueing it again cannot help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExhaustedReclaim {
    pub batch_id: i64,
    pub task_id: i64,
    pub reason: String,
}

#[derive(Debug, Default)]
pub(crate) struct ReclaimOutcome {
    pub reclaimed: u64,
    pub exhausted: Vec<ExhaustedReclaim>,
}

/// Lost claims count separately from failed evaluations (`retry_count`): a
/// lease that lapses during a database stall is not the batch's fault. `cap`
/// is a bind parameter, `reason` a SQL string literal.
fn reclaim_set(cap: &str, reason: &str) -> String {
    format!(
        "status = CASE WHEN b.reclaim_count + 1 >= {cap} THEN 'failed' ELSE 'pending' END,
            claimed_by_node_name = NULL,
            claimed_by_node_uuid = NULL,
            claim_token = NULL,
            claimed_at = NULL,
            reclaim_count = b.reclaim_count + 1,
            last_error = CASE WHEN b.reclaim_count + 1 >= {cap}
                THEN format('claim lost %s times without a result or failure report', b.reclaim_count + 1)
                ELSE {reason} END"
    )
}

/// Fail the tasks of exhausted batches in the reclaiming transaction: a batch
/// that is already `failed` is never reclaimed again to retry the task update.
async fn reclaim_outcome(
    pool: &PgPool,
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    rows: Vec<(i64, i64, String, Option<String>)>,
) -> Result<ReclaimOutcome, sqlx::Error> {
    let outcome = ReclaimOutcome {
        reclaimed: rows.len() as u64,
        exhausted: rows
            .into_iter()
            .filter(|(_, _, status, _)| status == "failed")
            .map(|(batch_id, task_id, _, reason)| ExhaustedReclaim {
                batch_id,
                task_id,
                reason: reason.unwrap_or_default(),
            })
            .collect(),
    };
    let mut failed = Vec::new();
    for exhausted in &outcome.exhausted {
        let reason = format!("batch {}: {}", exhausted.batch_id, exhausted.reason);
        if super::fail_run_task_in_transaction(&mut tx, exhausted.task_id, &reason).await? {
            failed.push(exhausted.task_id);
        }
    }
    tx.commit().await?;
    for task_id in failed {
        super::discard_failed_task_batches(pool, task_id).await?;
    }
    Ok(outcome)
}

/// Only the evaluator itself knows which claims it still has in memory. Include
/// outstanding claim requests as well as ready/evaluating/submitting batches, so
/// a slow evaluation or a concurrent prefetch is never mistaken for lost work.
pub(crate) async fn release_untracked_claims(
    pool: &PgPool,
    run_id: i32,
    node_uuid: &str,
    tracked_tokens: &[String],
    max_batch_reclaims: i32,
) -> Result<ReclaimOutcome, sqlx::Error> {
    let set = reclaim_set("$4", "'untracked evaluator claim reclaimed'");
    let mut tx = pool.begin().await?;
    let rows = sqlx::query_as(&format!(
        "UPDATE batches b SET {set}
         WHERE b.run_id=$1 AND b.claimed_by_node_uuid=$2 AND b.status='claimed'
           AND (b.claim_token IS NULL OR NOT (b.claim_token=ANY($3)))
         RETURNING b.id, b.task_id, b.status::text, b.last_error"
    ))
    .bind(run_id)
    .bind(node_uuid)
    .bind(tracked_tokens)
    .bind(max_batch_reclaims)
    .fetch_all(traffic::write(&mut *tx))
    .await?;
    reclaim_outcome(pool, tx, rows).await
}

pub(crate) async fn reclaim_abandoned_batches(
    pool: &PgPool,
    run_id: i32,
    max_batch_reclaims: i32,
) -> Result<ReclaimOutcome, sqlx::Error> {
    let set = reclaim_set("$2", "'abandoned evaluator claim reclaimed'");
    let mut tx = pool.begin().await?;
    let rows = sqlx::query_as(&format!(
        r#"
        UPDATE batches b
        SET {set}
        WHERE b.run_id = $1
          AND b.status = 'claimed'
          AND NOT EXISTS (
              SELECT 1
              FROM nodes n
              WHERE n.name = b.claimed_by_node_name
                AND n.uuid = b.claimed_by_node_uuid
                AND n.active_run_id = b.run_id
                AND n.active_role = 'evaluator'
                AND n.lease_expires_at > now()
          )
        RETURNING b.id, b.task_id, b.status::text, b.last_error
        "#
    ))
    .bind(run_id)
    .bind(max_batch_reclaims)
    .fetch_all(traffic::write(&mut *tx))
    .await?;
    reclaim_outcome(pool, tx, rows).await
}

/// Return view batches to the shared section when their owner left the run
/// or has not claimed them within `max_age`. Returns how many moved.
pub(crate) async fn release_stale_views(
    pool: &PgPool,
    run_id: i32,
    max_age: std::time::Duration,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(&format!(
        r#"
        UPDATE batches b
        SET view_node_uuid = NULL
        WHERE b.run_id = $1
          AND b.status = 'pending'
          AND b.view_node_uuid IS NOT NULL
          AND (
              b.created_at < now() - make_interval(secs => $2)
              OR NOT EXISTS (
                  SELECT 1 FROM nodes n WHERE n.uuid = b.view_node_uuid AND {holder}
              )
          )
        "#,
        holder = view_holder("b.run_id"),
    ))
    .bind(run_id)
    .bind(max_age.as_secs_f64())
    .execute(traffic::write(pool))
    .await?;
    Ok(result.rows_affected())
}

/// Results of `run_id` are announced until `window` from now.
pub(crate) async fn await_results(
    pool: &PgPool,
    run_id: i32,
    window: std::time::Duration,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO run_result_waiters (run_id, waiting_until)
         VALUES ($1, clock_timestamp() + make_interval(secs => $2))
         ON CONFLICT (run_id) DO UPDATE SET waiting_until = EXCLUDED.waiting_until",
    )
    .bind(run_id)
    .bind(window.as_secs_f64())
    .execute(traffic::write(pool))
    .await?;
    Ok(())
}

pub(crate) async fn insert_evaluator_performance_snapshot(
    pool: &PgPool,
    snapshot: &EvaluatorPerformanceSnapshot,
) -> Result<(), sqlx::Error> {
    insert_performance_snapshot(pool, WorkerRole::Evaluator, snapshot).await
}

pub(crate) async fn insert_sampler_aggregator_performance_snapshot(
    pool: &PgPool,
    snapshot: &SamplerAggregatorPerformanceSnapshot,
) -> Result<(), sqlx::Error> {
    insert_performance_snapshot(pool, WorkerRole::SamplerAggregator, snapshot).await
}

async fn insert_performance_snapshot<M: serde::Serialize>(
    pool: &PgPool,
    role: WorkerRole,
    snapshot: &crate::core::WorkerPerformanceSnapshot<M>,
) -> Result<(), sqlx::Error> {
    crate::stores::performance::record(pool, role.as_str(), snapshot).await
}

pub(crate) async fn fail_batch(
    pool: &PgPool,
    batch_id: i64,
    node_uuid: &str,
    claim_token: &str,
    last_error: &str,
    max_batch_retries: i32,
) -> Result<BatchFailOutcome, StoreError> {
    let mut tx = pool.begin().await?;
    let row: Option<(i64, i32, String)> = sqlx::query_as(
        "SELECT task_id, COALESCE(retry_count,0), status FROM batches
         WHERE id=$1 AND claimed_by_node_uuid=$2 AND claim_token=$3 FOR UPDATE",
    )
    .bind(batch_id)
    .bind(node_uuid)
    .bind(claim_token)
    .fetch_optional(traffic::read(&mut *tx))
    .await?;
    let Some((task_id, mut retry_count, mut status)) = row else {
        return Err(StoreError::batch_ownership_lost(batch_id, node_uuid));
    };
    if status == "claimed" {
        retry_count += 1;
        status = if retry_count >= max_batch_retries {
            "failed"
        } else {
            "pending"
        }
        .to_owned();
        // Retain the token/owner until the next claim to recognize a repeated
        // failure notification after a lost commit acknowledgement. Keep its
        // original timestamp on a requeue to bound the peer retry preference.
        sqlx::query(
            "UPDATE batches SET status=$2, retry_count=$3, last_error=$4,
                     claimed_at=CASE WHEN $2='pending' THEN claimed_at END,
                     completed_at=NULL WHERE id=$1",
        )
        .bind(batch_id)
        .bind(&status)
        .bind(retry_count)
        .bind(last_error)
        .execute(traffic::write(&mut *tx))
        .await?;
    } else if status != "pending" && status != "failed" {
        return Err(StoreError::batch_ownership_lost(batch_id, node_uuid));
    }
    tx.commit().await?;
    if status == "failed" {
        Ok(BatchFailOutcome::PermanentlyFailed {
            task_id,
            retry_count,
        })
    } else {
        Ok(BatchFailOutcome::Requeued {
            task_id,
            retry_count,
        })
    }
}

pub(crate) async fn fetch_completed_batches(
    pool: &PgPool,
    run_id: i32,
    task_id: i64,
    limit: usize,
    strict_ordering: bool,
    after_batch_id: Option<i64>,
) -> Result<Vec<CompletedBatchRaw>, sqlx::Error> {
    let after_batch_id = after_batch_id.unwrap_or(0);
    let rows = if strict_ordering {
        sqlx::query_as::<
            _,
            (
                i64,
                i64,
                bool,
                i32,
                Option<Vec<u8>>,
                Option<Vec<u8>>,
                Option<String>,
                Option<DateTime<Utc>>,
                Option<f64>,
                Option<String>,
            ),
        >(
            r#"
            WITH candidate_batches AS (
                SELECT
                    b.id,
                    b.task_id,
                    b.requires_training_values,
                    b.batch_size,
                    b.status,
                    b.claimed_by_node_uuid
                FROM batches b
                WHERE b.run_id = $1
                  AND b.id > $2
                  AND b.task_id = $4
                ORDER BY b.id ASC
                LIMIT $3
            ),
            first_incomplete AS (
                SELECT MIN(id) AS batch_id
                FROM candidate_batches
                WHERE status <> 'completed'
            ),
            completed_prefix AS (
                SELECT
                    c.id,
                    c.task_id,
                    c.requires_training_values,
                    c.batch_size,
                    c.claimed_by_node_uuid
                FROM candidate_batches c
                CROSS JOIN first_incomplete f
                WHERE c.status = 'completed'
                  AND (f.batch_id IS NULL OR c.id < f.batch_id)
            )
            SELECT
                b.id,
                b.task_id,
                b.requires_training_values,
                b.batch_size,
                r."values",
                r.accumulator_payload,
                r.accumulator_schema_id,
                r.completed_at,
                r.total_eval_time_ms,
                b.claimed_by_node_uuid
            FROM completed_prefix b
            JOIN batch_results r ON r.batch_id = b.id
            ORDER BY b.id ASC
            "#,
        )
        .bind(run_id)
        .bind(after_batch_id)
        .bind(limit as i64)
        .bind(task_id)
        .fetch_all(traffic::read(pool))
        .await?
    } else {
        sqlx::query_as::<
            _,
            (
                i64,
                i64,
                bool,
                i32,
                Option<Vec<u8>>,
                Option<Vec<u8>>,
                Option<String>,
                Option<DateTime<Utc>>,
                Option<f64>,
                Option<String>,
            ),
        >(
            r#"
            SELECT
                b.id,
                b.task_id,
                b.requires_training_values,
                b.batch_size,
                r."values",
                r.accumulator_payload,
                r.accumulator_schema_id,
                r.completed_at,
                r.total_eval_time_ms,
                b.claimed_by_node_uuid
            FROM batches b
            JOIN batch_results r ON r.batch_id = b.id
            WHERE b.run_id = $1
              AND b.id > $2
                  AND b.task_id = $4
              AND b.status = 'completed'
            ORDER BY b.id ASC
            LIMIT $3
            "#,
        )
        .bind(run_id)
        .bind(after_batch_id)
        .bind(limit as i64)
        .bind(task_id)
        .fetch_all(traffic::read(pool))
        .await?
    };

    traffic::bytes(
        false,
        traffic::RESULTS,
        rows.iter()
            .map(|r| r.4.as_ref().map_or(0, Vec::len) + r.5.as_ref().map_or(0, Vec::len))
            .sum(),
    );
    let mut completed = Vec::new();
    for (
        batch_id,
        task_id,
        requires_training_values,
        batch_size,
        values,
        bytes,
        schema_id,
        completed_at,
        total_eval_time_ms,
        worker_uuid,
    ) in rows
    {
        let accumulator = accumulator_payload(batch_id, bytes, schema_id)?;
        completed.push(CompletedBatchRaw {
            batch_id,
            task_id,
            requires_training_values,
            batch_size,
            values,
            accumulator,
            completed_at,
            total_eval_time_ms,
            worker_uuid,
        });
    }

    Ok(completed)
}

pub(crate) async fn cleanup_consumed_completed_batches<'e, E>(
    executor: E,
    run_id: i32,
    up_to_batch_id: i64,
    limit: usize,
) -> Result<u64, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    if up_to_batch_id <= 0 || limit == 0 {
        return Ok(0);
    }

    // Protect outstanding work at the checkpoint. Work produced after its upper
    // boundary is discarded on recovery, so consumed results there need no retention.
    // Extract the small queue once: reading it per batch repeatedly decompresses
    // the full sampler/accumulator checkpoint and can time out during cleanup.
    let result = sqlx::query(
        r#"
        WITH checkpoint_queue AS MATERIALIZED (
            SELECT sampler_checkpoint->'queue' AS queue
            FROM run_sampler_checkpoints
            WHERE run_id = $1
        ), cleanup_candidates AS (
            SELECT id
            FROM batches
            WHERE run_id = $1
              AND status = 'completed'
              AND id <= $2
              AND EXISTS (
                  SELECT 1 FROM checkpoint_queue c
                  WHERE (
                      batches.id <= (c.queue->>'last_completed_batch_id')::bigint
                      OR (
                          c.queue ? 'last_produced_batch_id'
                          AND batches.id > COALESCE((c.queue->>'last_produced_batch_id')::bigint, 0)
                      )
                  )
              )
            ORDER BY id ASC
            LIMIT $3
        )
        DELETE FROM batches b
        USING cleanup_candidates c
        WHERE b.id = c.id
        "#,
    )
    .bind(run_id)
    .bind(up_to_batch_id)
    .bind(limit as i64)
    .execute(traffic::write(executor))
    .await?;

    Ok(result.rows_affected())
}
