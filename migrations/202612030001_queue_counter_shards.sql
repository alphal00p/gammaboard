-- Each writer uses an independent counter row. Contributions may be negative
-- within a row; their sum is the exact committed queue state.
CREATE FUNCTION queue_counter_writer_shard() RETURNS SMALLINT
LANGUAGE SQL STABLE PARALLEL RESTRICTED AS $$
    SELECT ((pg_backend_pid() # (pg_backend_pid() >> 8)) & 255)::SMALLINT
$$;

CREATE TABLE run_batch_queue_counter_shards (
    run_id INT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    shard SMALLINT NOT NULL CHECK (shard BETWEEN 0 AND 255),
    total_batches BIGINT NOT NULL DEFAULT 0,
    total_samples BIGINT NOT NULL DEFAULT 0,
    pending_batches BIGINT NOT NULL DEFAULT 0,
    claimed_batches BIGINT NOT NULL DEFAULT 0,
    completed_batches BIGINT NOT NULL DEFAULT 0,
    failed_batches BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (run_id,shard)
);
INSERT INTO run_batch_queue_counter_shards
SELECT run_id,0,total_batches,total_samples,pending_batches,claimed_batches,completed_batches,failed_batches
FROM run_batch_queue_counters;

DROP TRIGGER batches_queue_counter_trigger ON batches;
DROP FUNCTION sync_run_batch_queue_counters();
DROP TABLE run_batch_queue_counters;
CREATE VIEW run_batch_queue_counters AS
SELECT run_id,sum(total_batches)::BIGINT AS total_batches,sum(total_samples)::BIGINT AS total_samples,
       sum(pending_batches)::BIGINT AS pending_batches,sum(claimed_batches)::BIGINT AS claimed_batches,
       sum(completed_batches)::BIGINT AS completed_batches,sum(failed_batches)::BIGINT AS failed_batches
FROM run_batch_queue_counter_shards GROUP BY run_id;

CREATE FUNCTION sync_run_batch_queue_counters() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
    target_run_id INT;
    target_shard SMALLINT := queue_counter_writer_shard();
    old_pending BIGINT := 0; old_claimed BIGINT := 0; old_completed BIGINT := 0; old_failed BIGINT := 0;
    new_pending BIGINT := 0; new_claimed BIGINT := 0; new_completed BIGINT := 0; new_failed BIGINT := 0;
    old_samples BIGINT := 0; new_samples BIGINT := 0; delta_batches BIGINT := 0;
BEGIN
    IF TG_OP IN ('UPDATE','DELETE') THEN
        target_run_id := OLD.run_id;
        old_pending := (OLD.status='pending')::INT; old_claimed := (OLD.status='claimed')::INT;
        old_completed := (OLD.status='completed')::INT; old_failed := (OLD.status='failed')::INT;
        old_samples := OLD.batch_size;
    END IF;
    IF TG_OP IN ('UPDATE','INSERT') THEN
        target_run_id := NEW.run_id;
        new_pending := (NEW.status='pending')::INT; new_claimed := (NEW.status='claimed')::INT;
        new_completed := (NEW.status='completed')::INT; new_failed := (NEW.status='failed')::INT;
        new_samples := NEW.batch_size;
    END IF;
    IF TG_OP='UPDATE' AND NEW.run_id<>OLD.run_id THEN
        RAISE EXCEPTION 'a batch cannot move between runs';
    END IF;
    delta_batches := CASE WHEN TG_OP='INSERT' THEN 1 WHEN TG_OP='DELETE' THEN -1 ELSE 0 END;
    IF delta_batches=0 AND new_samples=old_samples AND new_pending=old_pending
       AND new_claimed=old_claimed AND new_completed=old_completed AND new_failed=old_failed THEN
        RETURN NULL;
    END IF;
    -- Existing writers take one row lock and issue one update. Different writers
    -- need not coordinate with an input COPY or with completed-row cleanup.
    UPDATE run_batch_queue_counter_shards AS c SET
        total_batches=c.total_batches+delta_batches,total_samples=c.total_samples+new_samples-old_samples,
        pending_batches=c.pending_batches+new_pending-old_pending,claimed_batches=c.claimed_batches+new_claimed-old_claimed,
        completed_batches=c.completed_batches+new_completed-old_completed,failed_batches=c.failed_batches+new_failed-old_failed
    WHERE c.run_id=target_run_id AND c.shard=target_shard;
    IF NOT FOUND THEN
        INSERT INTO run_batch_queue_counter_shards AS c
        SELECT target_run_id,target_shard,delta_batches,new_samples-old_samples,
               new_pending-old_pending,new_claimed-old_claimed,new_completed-old_completed,new_failed-old_failed
        WHERE EXISTS (SELECT 1 FROM runs WHERE id=target_run_id)
        ON CONFLICT (run_id,shard) DO UPDATE SET
            total_batches=c.total_batches+EXCLUDED.total_batches,total_samples=c.total_samples+EXCLUDED.total_samples,
            pending_batches=c.pending_batches+EXCLUDED.pending_batches,claimed_batches=c.claimed_batches+EXCLUDED.claimed_batches,
            completed_batches=c.completed_batches+EXCLUDED.completed_batches,failed_batches=c.failed_batches+EXCLUDED.failed_batches;
    END IF;
    RETURN NULL;
END;
$$;
CREATE CONSTRAINT TRIGGER batches_queue_counter_trigger
AFTER INSERT OR DELETE OR UPDATE OF status,batch_size,run_id ON batches
DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION sync_run_batch_queue_counters();
UPDATE gammaboard_compatibility SET model_version=10 WHERE singleton=true;
