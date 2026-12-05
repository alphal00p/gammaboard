-- Batch status is authoritative. Read summaries when needed instead of writing
-- redundant counters in every insertion, claim, completion and cleanup transaction.
DROP TRIGGER batches_queue_counter_trigger ON batches;
DROP FUNCTION sync_run_batch_queue_counters();
DROP VIEW run_batch_queue_counters;
DROP TABLE run_batch_queue_counter_shards;
DROP FUNCTION queue_counter_writer_shard();

-- Status/cursor reads must not scan a task's retained completed history. The
-- included size also lets run summaries use an index-only scan when possible.
CREATE INDEX idx_batches_queue_read ON batches(run_id,task_id,status,id) INCLUDE(batch_size);

UPDATE gammaboard_compatibility SET model_version=11 WHERE singleton=true;
