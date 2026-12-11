-- Additive within model 22: indexes and storage settings for the queue's
-- hottest statements. Measured on instance-5 (128 evaluators, 2026-12-10/11).

-- Claims, shutdown polls, activity writes and the claim's node-name lookup all
-- find a node by uuid. Without an index each claim walked every evaluator of
-- its run (5.1M scans reading 656M tuples, ~128 per claim at 128 evaluators).
-- uuid is empty before registration, so the index is not unique.
CREATE INDEX idx_nodes_uuid ON nodes (uuid);

-- Lease renewal rewrites last_seen every 2 s on every node. This index was never
-- scanned, and it made every renewal a non-HOT update (3.6M renewals, 7% HOT).
-- Listing nodes by last_seen sorts a few hundred rows.
DROP INDEX IF EXISTS idx_nodes_last_seen;
-- Leave room on each page so renewals stay HOT.
ALTER TABLE nodes SET (fillfactor = 50);

-- Queue rows go pending -> claimed -> completed -> deleted within seconds, each
-- step a non-HOT update. Vacuum by dead-row count, not table fraction: the
-- tables stay small while their dead versions pile up.
--
-- Every packet's payload lands in the TOAST tables of batch_inputs and
-- batch_results: 3.2 GB of input chunks in two minutes of a 128-evaluator
-- benchmark, with inserts queued on the relation-extension lock. Space freed at
-- the end of a file is needed again within seconds, and truncating it takes an
-- exclusive lock that stalls every insert and submit, so vacuum keeps it.
-- A TOAST table with options of its own no longer uses its parent's autovacuum
-- settings, so they are repeated for it.
ALTER TABLE batches SET (
    autovacuum_vacuum_scale_factor = 0,
    autovacuum_vacuum_threshold = 5000,
    autovacuum_analyze_scale_factor = 0,
    autovacuum_analyze_threshold = 5000,
    autovacuum_vacuum_cost_delay = 0,
    vacuum_truncate = false
);
ALTER TABLE batch_results SET (
    autovacuum_vacuum_scale_factor = 0,
    autovacuum_vacuum_threshold = 2000,
    autovacuum_vacuum_insert_scale_factor = 0,
    autovacuum_vacuum_insert_threshold = 2000,
    autovacuum_vacuum_cost_delay = 0,
    vacuum_truncate = false,
    toast.autovacuum_vacuum_scale_factor = 0,
    toast.autovacuum_vacuum_threshold = 2000,
    toast.autovacuum_vacuum_insert_scale_factor = 0,
    toast.autovacuum_vacuum_insert_threshold = 2000,
    toast.autovacuum_vacuum_cost_delay = 0,
    toast.vacuum_truncate = false
);
ALTER TABLE batch_inputs SET (
    autovacuum_vacuum_scale_factor = 0,
    autovacuum_vacuum_threshold = 2000,
    autovacuum_vacuum_insert_scale_factor = 0,
    autovacuum_vacuum_insert_threshold = 2000,
    autovacuum_vacuum_cost_delay = 0,
    vacuum_truncate = false,
    toast.autovacuum_vacuum_scale_factor = 0,
    toast.autovacuum_vacuum_threshold = 2000,
    toast.autovacuum_vacuum_insert_scale_factor = 0,
    toast.autovacuum_vacuum_insert_threshold = 2000,
    toast.autovacuum_vacuum_cost_delay = 0,
    toast.vacuum_truncate = false
);
