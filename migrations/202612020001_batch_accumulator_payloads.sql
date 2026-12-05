-- Keep existing JSON results readable while new workers use a compact payload.
ALTER TABLE batch_results
    ADD COLUMN accumulator_payload BYTEA,
    ADD COLUMN accumulator_schema_id TEXT,
    ALTER COLUMN batch_observable DROP NOT NULL,
    ADD CONSTRAINT batch_results_accumulator_payload_check
        CHECK (num_nonnulls(batch_observable, accumulator_payload) = 1);

CREATE TABLE batch_accumulator_schemas (
    task_id BIGINT NOT NULL REFERENCES run_tasks(id) ON DELETE CASCADE,
    schema_id TEXT NOT NULL,
    payload BYTEA NOT NULL,
    PRIMARY KEY (task_id, schema_id)
);
ALTER TABLE batch_results ADD CONSTRAINT batch_results_schema_requires_payload
    CHECK (accumulator_schema_id IS NULL OR accumulator_payload IS NOT NULL);

UPDATE gammaboard_compatibility SET model_version = 9 WHERE singleton = true;

CREATE FUNCTION notify_completed_batches() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE run_id INTEGER;
BEGIN
    FOR run_id IN SELECT DISTINCT b.run_id FROM inserted_results r JOIN batches b ON b.id=r.batch_id LOOP
        PERFORM pg_notify('gammaboard_results_' || run_id, '');
    END LOOP;
    RETURN NULL;
END;
$$;
CREATE TRIGGER batch_results_available AFTER INSERT ON batch_results
    REFERENCING NEW TABLE AS inserted_results
    FOR EACH STATEMENT EXECUTE FUNCTION notify_completed_batches();
