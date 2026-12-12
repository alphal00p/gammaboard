-- Additive within model 22: result notifications only while a sampler waits.
--
-- Every NOTIFY takes the database-wide notify commit lock and, in PostgreSQL
-- 16/17, signals every listening backend. A sampler fetches its results every
-- 50 ms anyway. While it waits for outstanding results it registers here for
-- about 250 ms at a time, and results are announced only within that window.
-- Unlogged: crash recovery empties it, and a run without a row is notified on
-- every result.
CREATE UNLOGGED TABLE run_result_waiters (
    run_id integer PRIMARY KEY REFERENCES runs (id) ON DELETE CASCADE,
    waiting_until timestamptz NOT NULL
);

CREATE OR REPLACE FUNCTION public.notify_completed_batches() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    PERFORM pg_notify('gammaboard_results_' || r.run_id, '')
    FROM (
        SELECT DISTINCT b.run_id FROM inserted_results i JOIN batches b ON b.id = i.batch_id
    ) r
    LEFT JOIN run_result_waiters w ON w.run_id = r.run_id
    WHERE w.waiting_until IS NULL OR w.waiting_until > clock_timestamp();
    RETURN NULL;
END;
$$;
