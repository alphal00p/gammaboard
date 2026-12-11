-- Additive within model 22: result notifications only while a sampler waits.
--
-- Every NOTIFY takes the database-wide notify commit lock and, in PostgreSQL
-- 16/17, signals every listening backend. A sampler fetches its results every
-- 50 ms anyway. It registers here only while it waits for results with batches
-- still out (at a feedback barrier, or with nothing else to do), for about
-- 250 ms at a time, and results are announced only within that window. Unlogged: crash recovery empties it,
-- and a run without a row is notified on every result as before, which keeps
-- older samplers working.
CREATE UNLOGGED TABLE run_result_waiters (
    run_id integer PRIMARY KEY REFERENCES runs (id) ON DELETE CASCADE,
    waiting_until timestamptz NOT NULL
);

CREATE OR REPLACE FUNCTION public.notify_completed_batches() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE notified_run INTEGER;
BEGIN
    FOR notified_run IN
        SELECT DISTINCT b.run_id FROM inserted_results r JOIN batches b ON b.id = r.batch_id
    LOOP
        IF NOT EXISTS (
            SELECT 1 FROM run_result_waiters w
            WHERE w.run_id = notified_run AND w.waiting_until <= clock_timestamp()
        ) THEN
            PERFORM pg_notify('gammaboard_results_' || notified_run, '');
        END IF;
    END LOOP;
    RETURN NULL;
END;
$$;
