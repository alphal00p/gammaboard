-- Additive within model 22: ledger views. The sampler may assign a pending
-- batch to one live evaluator (`view_node_uuid`) that has a free slot; the
-- rest of the queue is the shared section (NULL). An evaluator claims the
-- older of the heads of its own view and of the shared section, so idle
-- evaluators no longer race for the head of one queue, and a work notification
-- names the evaluators that received batches instead of waking all of them.
-- Requeued, reclaimed and aged view batches return to the shared section.
-- Older workers ignore the column: their samplers insert shared batches only,
-- and their evaluators may also claim from views, which stays correct.
ALTER TABLE batches ADD COLUMN view_node_uuid text;

-- Claim order within the shared section and within each view. Together they
-- cover every pending batch, so current evaluators no longer use the
-- all-pending claim index.
DROP INDEX IF EXISTS idx_batches_pending_run_created;
CREATE INDEX idx_batches_pending_shared ON batches (run_id, created_at, id)
    WHERE status = 'pending' AND view_node_uuid IS NULL;
CREATE INDEX idx_batches_pending_view ON batches (run_id, view_node_uuid, created_at, id)
    WHERE status = 'pending' AND view_node_uuid IS NOT NULL;
