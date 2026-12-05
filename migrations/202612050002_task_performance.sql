-- Task telemetry is retained source data, not a disposable dashboard cache.
ALTER TABLE run_tasks ADD COLUMN performance_generation bigint NOT NULL DEFAULT 0;
ALTER TABLE persisted_observable_snapshots ADD COLUMN sampler_uptime_ms double precision;
ALTER TABLE run_sampler_checkpoints ADD COLUMN performance_snapshot jsonb;

CREATE TABLE task_performance_workers (
    task_id bigint NOT NULL REFERENCES run_tasks(id) ON DELETE CASCADE,
    run_id integer NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    role text NOT NULL CHECK(role IN('evaluator','sampler_aggregator')),
    worker_id text NOT NULL,
    revision bigint NOT NULL DEFAULT 0,
    first_at timestamptz NOT NULL,
    last_at timestamptz NOT NULL,
    state jsonb NOT NULL,
    PRIMARY KEY(task_id,role,worker_id)
);
CREATE INDEX task_performance_run ON task_performance_workers(run_id,task_id);
CREATE TABLE task_performance_reports (
    id bigserial PRIMARY KEY,
    task_id bigint NOT NULL,
    role text NOT NULL,
    worker_id text NOT NULL,
    created_at timestamptz NOT NULL,
    report jsonb NOT NULL,
    FOREIGN KEY(task_id,role,worker_id) REFERENCES task_performance_workers ON DELETE CASCADE
);
CREATE INDEX task_performance_recent ON task_performance_reports(task_id,role,worker_id,created_at,id);
CREATE TABLE task_performance_bins (
    task_id bigint NOT NULL,
    role text NOT NULL,
    worker_id text NOT NULL,
    bucket bigint NOT NULL,
    payload jsonb NOT NULL,
    PRIMARY KEY(task_id,role,worker_id,bucket),
    FOREIGN KEY(task_id,role,worker_id) REFERENCES task_performance_workers ON DELETE CASCADE
);

-- Preserve old data until the application has converted each publisher and its
-- checkpoint copy. A failed import is retryable; HTTP readers never scan it.
CREATE TABLE task_performance_legacy (
    run_id integer NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    role text NOT NULL,
    worker_id text NOT NULL,
    head_id bigint NOT NULL,
    PRIMARY KEY(run_id,role,worker_id)
);
INSERT INTO task_performance_legacy SELECT run_id,role,worker_id,head_id FROM dashboard_performance_sources;

DO $$ DECLARE role text; tab text; BEGIN
    FOREACH role IN ARRAY ARRAY['evaluator','sampler_aggregator'] LOOP
        tab := role || '_performance_history';
        EXECUTE format('DROP TRIGGER dashboard_performance_insert ON %I',tab);
        EXECUTE format('DROP TRIGGER dashboard_performance_update ON %I',tab);
        EXECUTE format('DROP TRIGGER dashboard_performance_delete ON %I',tab);
    END LOOP;
END $$;
DROP FUNCTION dashboard_performance_insert();
DROP FUNCTION dashboard_performance_rewrite();
DROP TABLE dashboard_performance_nodes;
DROP TABLE dashboard_performance_sources;
DELETE FROM dashboard_resources WHERE kind='performance_stream';

-- New result publications own their time coordinate; old coordinates are
-- backfilled before their matching legacy telemetry is removed.
CREATE OR REPLACE FUNCTION gammaboard_store_plot_snapshot() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    NEW.plot_observable := gammaboard_plot_observable(NEW.persisted_observable);
    IF NEW.sampler_uptime_ms IS NULL THEN
        SELECT sampler_runner_uptime_ms INTO NEW.sampler_uptime_ms FROM runs WHERE id=NEW.run_id;
    END IF;
    RETURN NEW;
END $$;
UPDATE gammaboard_compatibility SET model_version=13 WHERE singleton=true;
