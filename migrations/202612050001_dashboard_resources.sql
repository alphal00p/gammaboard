-- Rebuildable dashboard resources. Scientific publications remain authoritative.
CREATE TABLE dashboard_resources (
    run_id integer NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    kind text NOT NULL,
    variant text NOT NULL,
    version integer NOT NULL,
    revision text NOT NULL,
    payload jsonb NOT NULL,
    computed_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY(run_id,kind,variant)
);

-- One revision per publisher, not a shared counter updated by every evaluator.
CREATE TABLE dashboard_performance_sources (
    run_id integer NOT NULL,
    worker_id text NOT NULL,
    role text NOT NULL,
    revision bigint NOT NULL DEFAULT 1,
    incarnation uuid NOT NULL DEFAULT gen_random_uuid(),
    generation bigint NOT NULL DEFAULT 0,
    head_id bigint NOT NULL,
    first_at timestamptz NOT NULL,
    last_at timestamptz NOT NULL,
    PRIMARY KEY(run_id,role,worker_id),
    FOREIGN KEY(run_id,worker_id) REFERENCES run_telemetry_workers ON DELETE CASCADE
);
CREATE TABLE dashboard_performance_nodes (
    run_id integer NOT NULL,
    role text NOT NULL,
    worker_id text NOT NULL,
    level smallint NOT NULL,
    bucket bigint NOT NULL,
    from_ms bigint NOT NULL,
    to_ms bigint NOT NULL,
    payload jsonb NOT NULL,
    PRIMARY KEY(run_id,role,worker_id,level,bucket),
    FOREIGN KEY(run_id,role,worker_id) REFERENCES dashboard_performance_sources ON DELETE CASCADE
);

-- Root discovery must not scan every cached interval of a long run.
CREATE INDEX dashboard_performance_roots ON dashboard_performance_nodes(run_id)
    INCLUDE(role,worker_id,level,bucket,from_ms,to_ms) WHERE level=8;

CREATE FUNCTION dashboard_performance_insert() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO dashboard_performance_sources AS s(run_id,worker_id,role,head_id,first_at,last_at)
    VALUES(NEW.run_id,NEW.worker_id,TG_ARGV[0],NEW.id,NEW.created_at,NEW.created_at)
    ON CONFLICT(run_id,role,worker_id) DO UPDATE SET
        revision=s.revision+1,
        -- Sequence allocation is not commit order. A late lower ID or timestamp
        -- invalidates the affected publisher's incremental processing position.
        generation=s.generation+CASE WHEN NEW.id<s.head_id OR NEW.created_at<s.last_at THEN 1 ELSE 0 END,
        head_id=GREATEST(s.head_id,NEW.id),
        first_at=LEAST(s.first_at,NEW.created_at),last_at=GREATEST(s.last_at,NEW.created_at);
    RETURN NULL;
END $$;

CREATE FUNCTION dashboard_performance_rewrite() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE owners text; owner record; bounds record;
BEGIN
    owners := 'SELECT DISTINCT run_id,worker_id FROM old_rows';
    IF TG_OP='UPDATE' THEN owners := owners || ' UNION SELECT DISTINCT run_id,worker_id FROM new_rows'; END IF;
    FOR owner IN EXECUTE owners || ' ORDER BY run_id,worker_id' LOOP
        -- Serialize rewrites with publication before recomputing their bounds.
        PERFORM 1 FROM dashboard_performance_sources WHERE run_id=owner.run_id
            AND worker_id=owner.worker_id AND role=TG_ARGV[0] FOR UPDATE;
        EXECUTE format('SELECT max(id) AS head,min(created_at) AS first,max(created_at) AS last FROM %I WHERE run_id=$1 AND worker_id=$2',TG_TABLE_NAME)
            INTO bounds USING owner.run_id,owner.worker_id;
        IF bounds.head IS NULL THEN
            DELETE FROM dashboard_performance_sources WHERE run_id=owner.run_id AND worker_id=owner.worker_id AND role=TG_ARGV[0];
            DELETE FROM dashboard_resources WHERE run_id=owner.run_id AND kind='performance_stream' AND variant=TG_ARGV[0] || ':' || owner.worker_id;
        ELSE
            INSERT INTO dashboard_performance_sources AS s(run_id,worker_id,role,head_id,first_at,last_at)
            VALUES(owner.run_id,owner.worker_id,TG_ARGV[0],bounds.head,bounds.first,bounds.last)
            ON CONFLICT(run_id,role,worker_id) DO UPDATE SET revision=s.revision+1,generation=s.generation+1,
                head_id=EXCLUDED.head_id,first_at=EXCLUDED.first_at,last_at=EXCLUDED.last_at;
        END IF;
    END LOOP;
    RETURN NULL;
END $$;

DO $$ DECLARE role text; tab text; BEGIN
    FOREACH role IN ARRAY ARRAY['evaluator','sampler_aggregator'] LOOP
        tab := role || '_performance_history';
        EXECUTE format('INSERT INTO dashboard_performance_sources(run_id,worker_id,role,head_id,first_at,last_at) SELECT run_id,worker_id,%L,max(id),min(created_at),max(created_at) FROM %I GROUP BY run_id,worker_id',role,tab);
        EXECUTE format('CREATE TRIGGER dashboard_performance_insert AFTER INSERT ON %I FOR EACH ROW EXECUTE FUNCTION dashboard_performance_insert(%L)',tab,role);
        EXECUTE format('CREATE TRIGGER dashboard_performance_update AFTER UPDATE ON %I REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION dashboard_performance_rewrite(%L)',tab,role);
        EXECUTE format('CREATE TRIGGER dashboard_performance_delete AFTER DELETE ON %I REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION dashboard_performance_rewrite(%L)',tab,role);
        EXECUTE format('CREATE INDEX ON %I(run_id,worker_id,id)',tab);
    END LOOP;
END $$;
UPDATE gammaboard_compatibility SET model_version=12 WHERE singleton=true;
