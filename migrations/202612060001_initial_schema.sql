-- GammaBoard initial schema. See compatibility.rs for the current model version.
-- Functions precede some referenced tables; restore normal checks afterwards.
SET check_function_bodies = false;

CREATE FUNCTION public.account_node_cpu_time() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    accounted_until TIMESTAMPTZ;
    elapsed_seconds DOUBLE PRECISION;
    cpu_count DOUBLE PRECISION;
BEGIN
    accounted_until := LEAST(clock_timestamp(), OLD.lease_expires_at);
    elapsed_seconds := GREATEST(EXTRACT(EPOCH FROM accounted_until - OLD.cpu_time_accounted_at), 0.0);
    cpu_count := CASE WHEN jsonb_typeof(OLD.capabilities->'cpus') = 'number'
        THEN GREATEST((OLD.capabilities->>'cpus')::DOUBLE PRECISION, 1.0) ELSE 1.0 END;
    IF OLD.active_run_id IS NOT NULL AND elapsed_seconds > 0 THEN
        INSERT INTO task_worker_cpu_time (task_id, node_uuid, cpu_seconds)
        SELECT id, OLD.uuid,
            GREATEST(EXTRACT(EPOCH FROM accounted_until - GREATEST(OLD.cpu_time_accounted_at, started_at)), 0.0) * cpu_count
        FROM run_tasks WHERE run_id = OLD.active_run_id AND state = 'active'
        ON CONFLICT (task_id, node_uuid) DO UPDATE
        SET cpu_seconds = task_worker_cpu_time.cpu_seconds + EXCLUDED.cpu_seconds;
    END IF;
    NEW.cpu_time_accounted_at := clock_timestamp();
    RETURN NEW;
END;
$$;

CREATE FUNCTION public.campaign_child_changed(child integer, resource text, publisher text) RETURNS void
    LANGUAGE plpgsql
    AS $$
DECLARE parent bigint;
BEGIN
    SELECT parent_task_id INTO parent FROM runs WHERE id=child AND spawn_kind='integration_campaign';
    PERFORM campaign_resource_changed(parent,child,resource,publisher);
END $$;

CREATE FUNCTION public.campaign_performance_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE rowdata record;
BEGIN
    IF TG_OP='DELETE' THEN rowdata:=OLD; ELSE rowdata:=NEW; END IF;
    IF rowdata.role='sampler_aggregator' THEN
        PERFORM campaign_resource_changed(rowdata.campaign_task_id,rowdata.run_id,'result','worker:'||rowdata.task_id||':'||rowdata.worker_id);
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION public.campaign_performance_owner() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    SELECT CASE WHEN spawn_kind='integration_campaign' THEN parent_task_id END INTO NEW.campaign_task_id FROM runs WHERE id=NEW.run_id;
    RETURN NEW;
END $$;

CREATE FUNCTION public.campaign_resource_changed(parent bigint, child integer, resource text, publisher text) RETURNS void
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF parent IS NOT NULL THEN
        INSERT INTO campaign_resource_dirty(task_id,kind,source,child_run_id)
        SELECT parent,resource,publisher,child WHERE EXISTS(SELECT 1 FROM run_tasks WHERE id=parent)
        ON CONFLICT(task_id,kind,source) DO UPDATE SET revision=nextval('campaign_resource_change'),child_run_id=EXCLUDED.child_run_id;
    END IF;
END $$;

CREATE FUNCTION public.campaign_resource_run_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE child integer; parent bigint; resource text;
BEGIN
    IF TG_OP<>'INSERT' AND OLD.spawn_kind='integration_campaign' THEN
        FOREACH resource IN ARRAY ARRAY['result','diagnostics'] LOOP
            PERFORM campaign_resource_changed(OLD.parent_task_id,OLD.id,resource,'run:'||OLD.id);
        END LOOP;
    END IF;
    IF TG_OP<>'DELETE' AND NEW.spawn_kind='integration_campaign' THEN
        FOREACH resource IN ARRAY ARRAY['result','diagnostics'] LOOP
            PERFORM campaign_resource_changed(NEW.parent_task_id,NEW.id,resource,'run:'||NEW.id);
        END LOOP;
    END IF;
    IF TG_OP='UPDATE' AND (OLD.parent_task_id,OLD.spawn_kind) IS DISTINCT FROM (NEW.parent_task_id,NEW.spawn_kind) THEN
        UPDATE task_performance_workers SET campaign_task_id=CASE WHEN NEW.spawn_kind='integration_campaign' THEN NEW.parent_task_id END WHERE run_id=NEW.id;
        PERFORM campaign_performance_reparent(NEW.id,CASE WHEN NEW.spawn_kind='integration_campaign' THEN NEW.parent_task_id END);
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION public.campaign_resource_snapshot_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE child integer; resource text;
BEGIN
    -- Removing an obsolete retained source does not change latest results.
    -- Avoid writing the run/dirty rows from a parent reduction while independent
    -- progress reporters are updating them.
    IF TG_OP='DELETE' THEN
        IF TG_TABLE_NAME='persisted_observable_snapshots' AND EXISTS(SELECT 1 FROM persisted_observable_snapshots WHERE run_id=OLD.run_id AND task_id=OLD.task_id AND id>OLD.id) THEN RETURN NULL; END IF;
        IF TG_TABLE_NAME='run_stage_snapshots' AND EXISTS(SELECT 1 FROM run_stage_snapshots WHERE run_id=OLD.run_id AND task_id IS NOT DISTINCT FROM OLD.task_id AND id>OLD.id) THEN RETURN NULL; END IF;
        child:=OLD.run_id;
    ELSE child:=NEW.run_id; END IF;
    FOREACH resource IN ARRAY ARRAY['result','diagnostics'] LOOP
        PERFORM campaign_child_changed(child,resource,'snapshot:'||child);
    END LOOP;
    RETURN NULL;
END $$;

CREATE FUNCTION public.campaign_resource_task_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE rowdata record; resource text; child record;
BEGIN
    IF TG_OP='DELETE' THEN rowdata:=OLD; ELSE rowdata:=NEW; END IF;
    FOREACH resource IN ARRAY ARRAY['result','diagnostics'] LOOP
        PERFORM campaign_child_changed(rowdata.run_id,resource,'task:'||rowdata.id);
    END LOOP;
    IF TG_OP<>'DELETE' AND NEW.task->>'kind'='integration_campaign' AND (TG_OP='INSERT' OR NEW.task IS DISTINCT FROM OLD.task) THEN
        INSERT INTO campaign_resource_settings(task_id,run_id,measurement,defined_children)
        VALUES(NEW.id,NEW.run_id,COALESCE(NEW.task->'measurement','{}'),COALESCE(jsonb_array_length(NEW.task->'children'),0))
        ON CONFLICT(task_id) DO UPDATE SET measurement=EXCLUDED.measurement,defined_children=EXCLUDED.defined_children;
        IF TG_OP='INSERT' OR (OLD.task->'children',OLD.task->'measurement') IS DISTINCT FROM (NEW.task->'children',NEW.task->'measurement') THEN
            -- Configuration edits inspect definitions once; only affected child
            -- contributions are invalidated. Performance is coefficient-free.
            FOR child IN
                SELECT r.id FROM runs r
                LEFT JOIN campaign_resource_definitions d ON d.task_id=NEW.id AND d.label=r.spawn_label
                LEFT JOIN (SELECT c->>'name' label,COALESCE((c->>'coefficient')::double precision,1.) coefficient FROM jsonb_array_elements(NEW.task->'children') c) n ON n.label=r.spawn_label
                WHERE r.parent_task_id=NEW.id AND r.spawn_kind='integration_campaign'
                  AND (TG_OP='INSERT' OR OLD.task->'measurement' IS DISTINCT FROM NEW.task->'measurement' OR d.label IS NULL OR n.label IS NULL OR d.coefficient IS DISTINCT FROM n.coefficient)
            LOOP
                FOREACH resource IN ARRAY ARRAY['result','diagnostics'] LOOP
                    PERFORM campaign_resource_changed(NEW.id,child.id,resource,'definition:'||child.id);
                END LOOP;
            END LOOP;
            DELETE FROM campaign_resource_definitions WHERE task_id=NEW.id;
            INSERT INTO campaign_resource_definitions SELECT NEW.id,c->>'name',COALESCE((c->>'coefficient')::double precision,1.) FROM jsonb_array_elements(NEW.task->'children') c;
        END IF;
    END IF;
    RETURN NULL;
END $$;

CREATE FUNCTION public.enforce_worker_build() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE expected gammaboard_deployment%ROWTYPE;
BEGIN
    IF NEW.uuid <> '' AND NEW.lease_expires_at > clock_timestamp() THEN
        PERFORM pg_advisory_xact_lock_shared(71809242);
        SELECT * INTO expected FROM gammaboard_deployment WHERE singleton;
        IF FOUND AND (NEW.deployment_id IS DISTINCT FROM expected.deployment_id
                      OR NEW.build_id IS DISTINCT FROM expected.build_id) THEN
            RAISE EXCEPTION 'worker deployment/build identity does not match the active deployment';
        END IF;
    END IF;
    RETURN NEW;
END $$;

CREATE FUNCTION public.gammaboard_diagnostic_value(value jsonb) RETURNS jsonb
    LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE
    AS $$
DECLARE result JSONB; key TEXT; item JSONB;
BEGIN
    IF value->>'kind'='publication' THEN RETURN value->'diagnostics'; END IF;
    IF jsonb_typeof(value) = 'object' THEN
        result := '{}'::jsonb;
        FOR key,item IN SELECT * FROM jsonb_each(value) LOOP
            IF key IN ('observable_receiver','histogram_receivers','observables') THEN CONTINUE; END IF;
            result := result || jsonb_build_object(key, CASE
                WHEN key = 'bundle' THEN '{"histograms":{}}'::jsonb
                WHEN key = 'histograms' THEN CASE WHEN jsonb_typeof(item)='array' THEN COALESCE((SELECT jsonb_agg('{"histograms":{}}'::jsonb) FROM jsonb_array_elements(item)), '[]'::jsonb) ELSE '{}'::jsonb END
                WHEN key = 'discrete_bins' THEN '{}'::jsonb
                ELSE gammaboard_diagnostic_value(item) END);
        END LOOP;
        RETURN result;
    ELSIF jsonb_typeof(value) = 'array' THEN
        RETURN COALESCE((SELECT jsonb_agg(gammaboard_diagnostic_value(a.item)) FROM jsonb_array_elements(value) AS a(item)), '[]'::jsonb);
    END IF;
    RETURN value;
END $$;

CREATE FUNCTION public.gammaboard_plot_observable(value jsonb) RETURNS jsonb
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    AS $$
    SELECT CASE WHEN value->>'kind'='publication' THEN value->'plot' WHEN value->>'kind' IN ('vector','gammaloop','stratified')
        OR (value ? 'components' AND value ? 'projection')
        OR (value->'estimate' ? 'components') OR value ? 'observables'
        THEN gammaboard_plot_value(value) ELSE NULL END
$$;

CREATE FUNCTION public.gammaboard_plot_value(value jsonb) RETURNS jsonb
    LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE
    AS $$
DECLARE result JSONB; key TEXT; item JSONB;
BEGIN
    IF jsonb_typeof(value) = 'object' THEN
        result := '{}'::jsonb;
        FOR key,item IN SELECT * FROM jsonb_each(value) LOOP
            IF key IN ('diagnostics','observable_receiver','histogram_receivers','observables') THEN CONTINUE; END IF;
            result := result || jsonb_build_object(key, CASE
                WHEN key = 'bundle' THEN '{"histograms":{}}'::jsonb
                WHEN key = 'histograms' THEN CASE WHEN jsonb_typeof(item)='array' THEN '[]'::jsonb ELSE '{}'::jsonb END
                WHEN key = 'discrete_bins' THEN '{}'::jsonb
                WHEN key IN ('max_weighted_positive_sample','max_weighted_negative_sample') THEN 'null'::jsonb
                WHEN key = 'extrema' THEN COALESCE((SELECT jsonb_agg('{"positive":null,"negative":null}'::jsonb) FROM jsonb_array_elements(item)), '[]'::jsonb)
                ELSE gammaboard_plot_value(item) END);
        END LOOP;
        RETURN result;
    ELSIF jsonb_typeof(value) = 'array' THEN
        RETURN COALESCE((SELECT jsonb_agg(gammaboard_plot_value(a.item)) FROM jsonb_array_elements(value) AS a(item)), '[]'::jsonb);
    END IF;
    RETURN value;
END $$;

CREATE FUNCTION public.gammaboard_store_current_plot() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    NEW.current_plot_observable := gammaboard_plot_observable(NEW.current_observable);
    RETURN NEW;
END $$;

CREATE FUNCTION public.gammaboard_store_plot_snapshot() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    NEW.plot_observable := gammaboard_plot_observable(NEW.persisted_observable);
    IF NEW.sampler_uptime_ms IS NULL THEN
        SELECT sampler_runner_uptime_ms INTO NEW.sampler_uptime_ms FROM runs WHERE id=NEW.run_id;
    END IF;
    RETURN NEW;
END $$;

-- Every NOTIFY takes the database-wide notify commit lock and, in PostgreSQL
-- 16/17, signals every listening backend. Results are announced only while the
-- run's sampler is registered in run_result_waiters, or always for a run that
-- never registered.
CREATE FUNCTION public.notify_completed_batches() RETURNS trigger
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

CREATE FUNCTION public.protect_archived_run() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_TABLE_NAME='nodes' THEN
        IF EXISTS(SELECT 1 FROM runs WHERE archived AND id IN (NEW.pool_run_id,NEW.desired_run_id,NEW.active_run_id)) THEN
            RAISE EXCEPTION 'archived result runs are read-only and cannot receive workers';
        END IF;
    ELSIF EXISTS(SELECT 1 FROM runs WHERE id=CASE WHEN TG_OP='DELETE' THEN OLD.run_id ELSE NEW.run_id END AND archived) THEN
        RAISE EXCEPTION 'archived result runs are read-only';
    END IF;
    IF TG_OP='DELETE' THEN RETURN OLD; END IF;
    RETURN NEW;
END $$;

CREATE FUNCTION public.task_cpu_seconds(task_id bigint, baseline double precision) RETURNS double precision
    LANGUAGE sql STABLE
    AS $_$
    SELECT baseline + COALESCE(SUM(cpu_seconds), 0.0)
    FROM task_worker_cpu_time WHERE task_worker_cpu_time.task_id = $1
$_$;

CREATE FUNCTION public.worker_launch_pending(worker_name text, launch_id bigint, seen_at timestamp with time zone) RETURNS boolean
    LANGUAGE sql STABLE
    AS $$
    SELECT EXISTS (
        SELECT 1 FROM node_launch_requests r
        WHERE r.id = launch_id AND r.state IN ('pending', 'starting')
          AND (seen_at IS NULL OR seen_at < r.created_at)
          AND NOT EXISTS (
              SELECT 1 FROM external_worker_launches w
              WHERE w.request_id = r.id AND w.node_name = worker_name
                AND w.state IN ('failed', 'canceled')
          )
    )
$$;

CREATE FUNCTION public.worker_pool_root(run_id integer) RETURNS integer
    LANGUAGE sql STABLE
    AS $$
    WITH RECURSIVE ancestors AS (
        SELECT id, parent_run_id FROM runs WHERE id = run_id
        UNION
        SELECT r.id, r.parent_run_id FROM runs r JOIN ancestors a ON r.id = a.parent_run_id
    ) SELECT id FROM ancestors WHERE parent_run_id IS NULL
$$;

CREATE TABLE public.batch_accumulator_schemas (
    task_id bigint NOT NULL,
    schema_id text NOT NULL,
    payload bytea NOT NULL
);

CREATE TABLE public.batch_inputs (
    batch_id bigint NOT NULL,
    latent_batch bytea NOT NULL
);
-- Prefer LZ4 for random sample arrays when the PostgreSQL build supports it.
DO $$ BEGIN
    ALTER TABLE public.batch_inputs ALTER COLUMN latent_batch SET COMPRESSION lz4;
EXCEPTION WHEN feature_not_supported THEN
    RAISE WARNING 'PostgreSQL lacks LZ4 support; batch input compression is unchanged';
END $$;

CREATE TABLE public.batch_results (
    batch_id bigint NOT NULL,
    "values" bytea,
    total_eval_time_ms double precision,
    completed_at timestamp with time zone NOT NULL,
    accumulator_payload bytea NOT NULL,
    accumulator_schema_id text
);

CREATE TABLE public.batches (
    id bigint NOT NULL,
    run_id integer NOT NULL,
    task_id bigint NOT NULL,
    requires_training_values boolean DEFAULT false NOT NULL,
    batch_size integer NOT NULL,
    status text DEFAULT 'pending'::text NOT NULL,
    claimed_by_node_name text,
    claimed_by_node_uuid text,
    claim_token text,
    claimed_at timestamp with time zone,
    completed_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now(),
    retry_count integer DEFAULT 0,
    last_error text,
    -- Lost claims (an evaluator's lease lapsed), counted apart from failed
    -- evaluations (retry_count); the batch fails at max_batch_reclaims.
    reclaim_count integer DEFAULT 0 NOT NULL,
    -- Ledger view: the one live evaluator a pending batch is assigned to, or
    -- NULL for the shared section. A claim clears it.
    view_node_uuid text
);

CREATE SEQUENCE public.batches_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.batches_id_seq OWNED BY public.batches.id;

CREATE TABLE public.campaign_child_edits (
    id bigint NOT NULL,
    campaign_task_id bigint NOT NULL,
    run_id integer NOT NULL,
    operation text NOT NULL,
    payload jsonb NOT NULL,
    state text DEFAULT 'pending'::text NOT NULL,
    error text,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    removed_work jsonb,
    CONSTRAINT campaign_child_edits_operation_check CHECK ((operation = ANY (ARRAY['adopt'::text, 'delete'::text, 'release'::text]))),
    CONSTRAINT campaign_child_edits_state_check CHECK ((state = ANY (ARRAY['pending'::text, 'completed'::text, 'failed'::text])))
);

CREATE SEQUENCE public.campaign_child_edits_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.campaign_child_edits_id_seq OWNED BY public.campaign_child_edits.id;

CREATE TABLE public.campaign_edit_receipts (
    campaign_task_id bigint NOT NULL,
    request_id text NOT NULL,
    request jsonb NOT NULL,
    response jsonb NOT NULL
);

CREATE TABLE public.campaign_queue_tuning_rules (
    id bigint NOT NULL,
    campaign_task_id bigint NOT NULL,
    child_label text NOT NULL,
    task_scope text NOT NULL,
    field_name text NOT NULL,
    patch jsonb NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE SEQUENCE public.campaign_queue_tuning_rules_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.campaign_queue_tuning_rules_id_seq OWNED BY public.campaign_queue_tuning_rules.id;

CREATE SEQUENCE public.campaign_resource_change
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

CREATE TABLE public.campaign_resource_definitions (
    task_id bigint NOT NULL,
    label text NOT NULL,
    coefficient double precision NOT NULL
);

CREATE TABLE public.campaign_resource_dirty (
    task_id bigint NOT NULL,
    kind text NOT NULL,
    source text NOT NULL,
    child_run_id integer NOT NULL,
    revision bigint DEFAULT nextval('public.campaign_resource_change'::regclass) NOT NULL
);

CREATE TABLE public.campaign_resource_heads (
    task_id bigint NOT NULL,
    kind text NOT NULL,
    version integer NOT NULL,
    revision uuid DEFAULT gen_random_uuid() NOT NULL
);

CREATE TABLE public.campaign_resource_nodes (
    task_id bigint NOT NULL,
    kind text NOT NULL,
    level smallint NOT NULL,
    bucket bigint NOT NULL,
    payload jsonb NOT NULL
);

CREATE TABLE public.campaign_resource_settings (
    task_id bigint NOT NULL,
    run_id integer NOT NULL,
    measurement jsonb NOT NULL,
    defined_children integer NOT NULL
);

CREATE TABLE public.campaign_sample_budgets (
    child_run_id integer NOT NULL,
    campaign_task_id bigint NOT NULL,
    granted_samples bigint DEFAULT 0 NOT NULL,
    CONSTRAINT campaign_sample_budgets_granted_samples_check CHECK ((granted_samples >= 0))
);

CREATE TABLE public.dashboard_resources (
    run_id integer NOT NULL,
    task_id bigint NOT NULL,
    kind text NOT NULL,
    variant text NOT NULL,
    version integer NOT NULL,
    revision text NOT NULL,
    payload bytea NOT NULL,
    computed_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE public.evaluator_performance_latest (
    run_id integer NOT NULL,
    worker_id text NOT NULL,
    id bigint NOT NULL,
    metrics jsonb DEFAULT '{}'::jsonb NOT NULL,
    rss_bytes bigint,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE public.external_worker_launches (
    request_id bigint NOT NULL,
    node_name text NOT NULL,
    submission_key text NOT NULL,
    state text DEFAULT 'pending'::text NOT NULL,
    job_id text,
    error text,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    cleanup_confirmed boolean DEFAULT false NOT NULL,
    CONSTRAINT external_worker_launches_state_check CHECK ((state = ANY (ARRAY['pending'::text, 'submitting'::text, 'submitted'::text, 'connected'::text, 'failed'::text, 'canceled'::text])))
);

CREATE TABLE public.gammaboard_compatibility (
    singleton boolean DEFAULT true NOT NULL,
    model_version integer NOT NULL,
    CONSTRAINT gammaboard_compatibility_singleton_check CHECK (singleton)
);

CREATE TABLE public.gammaboard_deployment (
    singleton boolean DEFAULT true NOT NULL,
    deployment_id text NOT NULL,
    build_id text NOT NULL,
    CONSTRAINT gammaboard_deployment_singleton_check CHECK (singleton)
);

CREATE TABLE public.gammaboard_instance_control (
    singleton boolean DEFAULT true NOT NULL,
    owner_id text,
    started_at timestamp with time zone DEFAULT now() NOT NULL,
    heartbeat_at timestamp with time zone,
    draining boolean DEFAULT false NOT NULL,
    status jsonb DEFAULT '{}'::jsonb NOT NULL,
    shutdown_id text,
    shutdown_request jsonb,
    shutdown_result jsonb,
    cleanup_required boolean DEFAULT false NOT NULL,
    cleanup_acknowledged boolean DEFAULT false NOT NULL,
    CONSTRAINT gammaboard_instance_control_singleton_check CHECK (singleton)
);

CREATE TABLE public.gammaboard_run_exports (
    id text NOT NULL,
    run_id integer NOT NULL,
    path text NOT NULL,
    completed boolean DEFAULT false NOT NULL,
    error text,
    lease_owner text,
    lease_until timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE public.gammaboard_run_starts (
    run_id integer NOT NULL,
    started_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE public.node_launch_requests (
    id bigint NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    state text NOT NULL,
    backend text NOT NULL,
    requested_count integer NOT NULL,
    started_count integer DEFAULT 0 NOT NULL,
    name_prefix text,
    args jsonb DEFAULT '{}'::jsonb NOT NULL,
    result jsonb DEFAULT '{}'::jsonb NOT NULL,
    error text,
    launcher_token text,
    launcher_owner text,
    launcher_lease_expires_at timestamp with time zone,
    CONSTRAINT node_launch_requests_requested_count_check CHECK ((requested_count > 0)),
    CONSTRAINT node_launch_requests_started_count_check CHECK ((started_count >= 0)),
    CONSTRAINT node_launch_requests_state_check CHECK ((state = ANY (ARRAY['pending'::text, 'starting'::text, 'fulfilled'::text, 'failed'::text, 'canceled'::text])))
);

CREATE SEQUENCE public.node_launch_requests_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.node_launch_requests_id_seq OWNED BY public.node_launch_requests.id;

CREATE TABLE public.nodes (
    name text NOT NULL,
    deployment_id text,
    build_id text,
    uuid text NOT NULL,
    lease_expires_at timestamp with time zone NOT NULL,
    desired_run_id integer,
    desired_role text,
    active_run_id integer,
    active_role text,
    capabilities jsonb DEFAULT '{}'::jsonb NOT NULL,
    last_seen timestamp with time zone,
    registered_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    shutdown_requested_at timestamp with time zone,
    cpu_time_accounted_at timestamp with time zone DEFAULT now() NOT NULL,
    resume_requested boolean DEFAULT false NOT NULL,
    launch_group jsonb,
    launch_request_id bigint,
    activity jsonb DEFAULT '{}'::jsonb NOT NULL,
    pool_run_id integer,
    pool_role text,
    CONSTRAINT nodes_active_role_check CHECK ((active_role = ANY (ARRAY['evaluator'::text, 'sampler_aggregator'::text]))),
    CONSTRAINT nodes_current_assignment_pair_check CHECK ((((active_run_id IS NULL) AND (active_role IS NULL)) OR ((active_run_id IS NOT NULL) AND (active_role IS NOT NULL)))),
    CONSTRAINT nodes_desired_assignment_pair_check CHECK ((((desired_run_id IS NULL) AND (desired_role IS NULL)) OR ((desired_run_id IS NOT NULL) AND (desired_role IS NOT NULL)))),
    CONSTRAINT nodes_desired_role_check CHECK ((desired_role = ANY (ARRAY['evaluator'::text, 'sampler_aggregator'::text]))),
    CONSTRAINT nodes_pool_assignment_pair_check CHECK (((pool_run_id IS NULL) = (pool_role IS NULL))),
    CONSTRAINT nodes_pool_role_check CHECK ((pool_role = ANY (ARRAY['evaluator'::text, 'sampler_aggregator'::text])))
);

CREATE FUNCTION gammaboard_result_count(value jsonb) RETURNS bigint LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE WHEN value->>'kind'='publication' THEN COALESCE((value->>'sample_count')::bigint,0)
        WHEN value->>'kind'='stratified' THEN COALESCE((SELECT sum((s->>'attempts')::bigint) FROM jsonb_array_elements(value->'strata') s),0)
        ELSE COALESCE((value#>>'{estimate,projection,state,count}')::bigint,(value#>>'{projection,state,count}')::bigint,(value#>>'{estimate,components,0,state,count}')::bigint,(value#>>'{components,0,state,count}')::bigint,0) END
$$;

CREATE TABLE public.persisted_observable_snapshots (
    id bigint NOT NULL,
    run_id integer NOT NULL,
    task_id bigint NOT NULL,
    persisted_observable jsonb NOT NULL,
    sample_count bigint GENERATED ALWAYS AS (gammaboard_result_count(persisted_observable)) STORED,
    created_at timestamp with time zone DEFAULT now(),
    plot_observable jsonb,
    sampler_uptime_ms double precision
);

CREATE SEQUENCE public.persisted_observable_snapshots_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.persisted_observable_snapshots_id_seq OWNED BY public.persisted_observable_snapshots.id;

CREATE TABLE public.run_creation_requests (
    request_id text NOT NULL,
    payload jsonb NOT NULL,
    run_id integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE TABLE public.run_drain_requests (
    id bigint NOT NULL,
    run_id integer NOT NULL,
    acknowledged boolean DEFAULT false NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE SEQUENCE public.run_drain_requests_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.run_drain_requests_id_seq OWNED BY public.run_drain_requests.id;

CREATE TABLE public.run_sampler_checkpoints (
    run_id integer NOT NULL,
    task_id bigint NOT NULL,
    sampler_checkpoint jsonb NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    -- Plot history is shared with the live rows until the first later
    -- publication copies it to task_plot_checkpoints.
    plot_snapshot_shared boolean NOT NULL DEFAULT true
);

CREATE TABLE public.run_stage_snapshots (
    id bigint NOT NULL,
    run_id integer NOT NULL,
    task_id bigint,
    name text NOT NULL,
    sequence_nr integer,
    queue_empty boolean NOT NULL,
    sampler_snapshot jsonb,
    observable_state jsonb,
    evaluator jsonb,
    batch_transforms jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE SEQUENCE public.run_stage_snapshots_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.run_stage_snapshots_id_seq OWNED BY public.run_stage_snapshots.id;

CREATE TABLE public.run_tasks (
    id bigint NOT NULL,
    run_id integer NOT NULL,
    name text NOT NULL,
    sequence_nr integer NOT NULL,
    task jsonb NOT NULL,
    task_toml text NOT NULL,
    spawned_from_snapshot_id bigint,
    state text DEFAULT 'pending'::text NOT NULL,
    nr_produced_samples bigint DEFAULT 0 NOT NULL,
    nr_completed_samples bigint DEFAULT 0 NOT NULL,
    measurement_output jsonb,
    controller_output jsonb,
    cpu_seconds double precision DEFAULT 0.0 NOT NULL,
    failure_reason text,
    started_at timestamp with time zone,
    completed_at timestamp with time zone,
    failed_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    performance_generation bigint DEFAULT 0 NOT NULL,
    resource_revision bigint NOT NULL DEFAULT 0,
    definition_revision bigint NOT NULL DEFAULT 0,
    kind text GENERATED ALWAYS AS (task->>'kind') STORED,
    plot_history_revision bigint NOT NULL DEFAULT 0,
    CONSTRAINT run_tasks_cpu_seconds_check CHECK (((cpu_seconds >= (0.0)::double precision) AND (cpu_seconds < 'Infinity'::double precision))),
    CONSTRAINT run_tasks_progress_check CHECK (((nr_produced_samples >= 0) AND (nr_completed_samples >= 0) AND (nr_completed_samples <= nr_produced_samples))),
    CONSTRAINT run_tasks_state_check CHECK ((state = ANY (ARRAY['pending'::text, 'active'::text, 'completed'::text, 'failed'::text]))),
    CONSTRAINT run_tasks_stop_condition_shape CHECK (
CASE
    WHEN ((task ->> 'kind'::text) = ANY (ARRAY['sample'::text, 'integration_campaign'::text])) THEN ((jsonb_typeof((task -> 'stop_condition'::text)) = 'object'::text) AND (NOT (task ? 'nr_samples'::text)))
    ELSE ((NOT (task ? 'stop_condition'::text)) AND (NOT (task ? 'nr_samples'::text)))
END)
);

CREATE SEQUENCE public.run_tasks_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.run_tasks_id_seq OWNED BY public.run_tasks.id;

CREATE TABLE public.run_telemetry_workers (
    run_id integer NOT NULL,
    worker_id text NOT NULL
);

CREATE TABLE public.runs (
    resource_revision bigint NOT NULL DEFAULT 0,
    id integer NOT NULL,
    name text NOT NULL,
    started_at timestamp with time zone DEFAULT now(),
    completed_at timestamp with time zone,
    nr_produced_samples bigint DEFAULT 0 NOT NULL,
    nr_completed_samples bigint DEFAULT 0 NOT NULL,
    integration_params jsonb,
    target jsonb,
    point_spec jsonb NOT NULL,
    current_observable jsonb,
    batches_completed integer DEFAULT 0,
    provenance jsonb DEFAULT '{}'::jsonb NOT NULL,
    checkpoint_status jsonb DEFAULT '{}'::jsonb NOT NULL,
    exposed_info jsonb DEFAULT '{}'::jsonb NOT NULL,
    run_toml text,
    parent_run_id integer,
    parent_task_id bigint,
    spawn_kind text,
    spawn_label text,
    sampler_runner_uptime_ms double precision DEFAULT 0.0 NOT NULL,
    current_plot_observable jsonb,
    target_error jsonb,
    archived boolean DEFAULT false NOT NULL,
    CONSTRAINT runs_sample_progress_check CHECK (((nr_produced_samples >= 0) AND (nr_completed_samples >= 0) AND (nr_completed_samples <= nr_produced_samples))),
    CONSTRAINT runs_sampler_runner_uptime_check CHECK ((sampler_runner_uptime_ms >= (0.0)::double precision))
);

CREATE SEQUENCE public.runs_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.runs_id_seq OWNED BY public.runs.id;

CREATE TABLE public.runtime_logs (
    id bigint NOT NULL,
    ts timestamp with time zone DEFAULT now() NOT NULL,
    source text NOT NULL,
    run_id integer,
    node_uuid text,
    node_name text,
    level text NOT NULL,
    target text NOT NULL,
    message text NOT NULL,
    fields jsonb DEFAULT '{}'::jsonb NOT NULL
);

CREATE SEQUENCE public.runtime_logs_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.runtime_logs_id_seq OWNED BY public.runtime_logs.id;

CREATE TABLE public.sampler_aggregator_performance_latest (
    run_id integer NOT NULL,
    worker_id text NOT NULL,
    id bigint NOT NULL,
    metrics jsonb DEFAULT '{}'::jsonb NOT NULL,
    rss_bytes bigint,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);

-- One worker's accepted task report stream. `previous` is the last accepted
-- report, kept only to resynchronise a publisher without its own copy; the
-- identity columns are its high-water mark. `total` and `recent` use the
-- additive layout of src/performance/series.rs: lifetime sums, and the same
-- sums decayed by exp(-age / 60 s) at every accepted report.
CREATE TABLE public.task_performance_workers (
    task_id bigint NOT NULL,
    run_id integer NOT NULL,
    role text NOT NULL,
    worker_id text NOT NULL,
    revision bigint DEFAULT 0 NOT NULL,
    first_at timestamp with time zone NOT NULL,
    last_at timestamp with time zone NOT NULL,
    epoch text NOT NULL,
    generation bigint NOT NULL,
    sequence bigint NOT NULL,
    previous jsonb NOT NULL,
    total double precision[] NOT NULL,
    recent double precision[] NOT NULL,
    campaign_task_id bigint,
    CONSTRAINT task_performance_workers_role_check CHECK ((role = ANY (ARRAY['evaluator'::text, 'sampler_aggregator'::text])))
);

CREATE TABLE public.task_worker_cpu_time (
    task_id bigint NOT NULL,
    node_uuid text NOT NULL,
    cpu_seconds double precision NOT NULL,
    CONSTRAINT task_worker_cpu_time_cpu_seconds_check CHECK (((cpu_seconds >= (0)::double precision) AND (cpu_seconds < 'Infinity'::double precision)))
);

ALTER TABLE ONLY public.batches ALTER COLUMN id SET DEFAULT nextval('public.batches_id_seq'::regclass);

ALTER TABLE ONLY public.campaign_child_edits ALTER COLUMN id SET DEFAULT nextval('public.campaign_child_edits_id_seq'::regclass);

ALTER TABLE ONLY public.campaign_queue_tuning_rules ALTER COLUMN id SET DEFAULT nextval('public.campaign_queue_tuning_rules_id_seq'::regclass);

ALTER TABLE ONLY public.node_launch_requests ALTER COLUMN id SET DEFAULT nextval('public.node_launch_requests_id_seq'::regclass);

ALTER TABLE ONLY public.persisted_observable_snapshots ALTER COLUMN id SET DEFAULT nextval('public.persisted_observable_snapshots_id_seq'::regclass);

ALTER TABLE ONLY public.run_drain_requests ALTER COLUMN id SET DEFAULT nextval('public.run_drain_requests_id_seq'::regclass);

ALTER TABLE ONLY public.run_stage_snapshots ALTER COLUMN id SET DEFAULT nextval('public.run_stage_snapshots_id_seq'::regclass);

ALTER TABLE ONLY public.run_tasks ALTER COLUMN id SET DEFAULT nextval('public.run_tasks_id_seq'::regclass);

ALTER TABLE ONLY public.runs ALTER COLUMN id SET DEFAULT nextval('public.runs_id_seq'::regclass);

ALTER TABLE ONLY public.runtime_logs ALTER COLUMN id SET DEFAULT nextval('public.runtime_logs_id_seq'::regclass);


ALTER TABLE ONLY public.batch_accumulator_schemas
    ADD CONSTRAINT batch_accumulator_schemas_pkey PRIMARY KEY (task_id, schema_id);

ALTER TABLE ONLY public.batch_inputs
    ADD CONSTRAINT batch_inputs_pkey PRIMARY KEY (batch_id);

ALTER TABLE ONLY public.batch_results
    ADD CONSTRAINT batch_results_pkey PRIMARY KEY (batch_id);

ALTER TABLE ONLY public.batches
    ADD CONSTRAINT batches_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.campaign_child_edits
    ADD CONSTRAINT campaign_child_edits_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.campaign_edit_receipts
    ADD CONSTRAINT campaign_edit_receipts_pkey PRIMARY KEY (campaign_task_id, request_id);

ALTER TABLE ONLY public.campaign_queue_tuning_rules
    ADD CONSTRAINT campaign_queue_tuning_rules_campaign_task_id_child_label_ta_key UNIQUE (campaign_task_id, child_label, task_scope, field_name);

ALTER TABLE ONLY public.campaign_queue_tuning_rules
    ADD CONSTRAINT campaign_queue_tuning_rules_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.campaign_resource_definitions
    ADD CONSTRAINT campaign_resource_definitions_pkey PRIMARY KEY (task_id, label);

ALTER TABLE ONLY public.campaign_resource_dirty
    ADD CONSTRAINT campaign_resource_dirty_pkey PRIMARY KEY (task_id, kind, source);

ALTER TABLE ONLY public.campaign_resource_heads
    ADD CONSTRAINT campaign_resource_heads_pkey PRIMARY KEY (task_id, kind);

ALTER TABLE ONLY public.campaign_resource_nodes
    ADD CONSTRAINT campaign_resource_nodes_pkey PRIMARY KEY (task_id, kind, level, bucket);

ALTER TABLE ONLY public.campaign_resource_settings
    ADD CONSTRAINT campaign_resource_settings_pkey PRIMARY KEY (task_id);

ALTER TABLE ONLY public.campaign_sample_budgets
    ADD CONSTRAINT campaign_sample_budgets_pkey PRIMARY KEY (child_run_id);

ALTER TABLE ONLY public.dashboard_resources
    ADD CONSTRAINT dashboard_resources_pkey PRIMARY KEY (task_id, kind);

ALTER TABLE ONLY public.evaluator_performance_latest
    ADD CONSTRAINT evaluator_performance_latest_pkey PRIMARY KEY (run_id, worker_id);

ALTER TABLE ONLY public.external_worker_launches
    ADD CONSTRAINT external_worker_launches_pkey PRIMARY KEY (request_id, node_name);

ALTER TABLE ONLY public.external_worker_launches
    ADD CONSTRAINT external_worker_launches_submission_key_key UNIQUE (submission_key);

ALTER TABLE ONLY public.gammaboard_compatibility
    ADD CONSTRAINT gammaboard_compatibility_pkey PRIMARY KEY (singleton);

ALTER TABLE ONLY public.gammaboard_deployment
    ADD CONSTRAINT gammaboard_deployment_pkey PRIMARY KEY (singleton);

ALTER TABLE ONLY public.gammaboard_instance_control
    ADD CONSTRAINT gammaboard_instance_control_pkey PRIMARY KEY (singleton);

ALTER TABLE ONLY public.gammaboard_run_exports
    ADD CONSTRAINT gammaboard_run_exports_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.gammaboard_run_starts
    ADD CONSTRAINT gammaboard_run_starts_pkey PRIMARY KEY (run_id);

ALTER TABLE ONLY public.node_launch_requests
    ADD CONSTRAINT node_launch_requests_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.nodes
    ADD CONSTRAINT nodes_pkey PRIMARY KEY (name);

ALTER TABLE ONLY public.persisted_observable_snapshots
    ADD CONSTRAINT persisted_observable_snapshots_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.run_creation_requests
    ADD CONSTRAINT run_creation_requests_pkey PRIMARY KEY (request_id);

ALTER TABLE ONLY public.run_drain_requests
    ADD CONSTRAINT run_drain_requests_id_key UNIQUE (id);

ALTER TABLE ONLY public.run_drain_requests
    ADD CONSTRAINT run_drain_requests_pkey PRIMARY KEY (run_id);

ALTER TABLE ONLY public.run_sampler_checkpoints
    ADD CONSTRAINT run_sampler_checkpoints_pkey PRIMARY KEY (run_id);

ALTER TABLE ONLY public.run_stage_snapshots
    ADD CONSTRAINT run_stage_snapshots_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.run_tasks
    ADD CONSTRAINT run_tasks_name_unique UNIQUE (run_id, name);

ALTER TABLE ONLY public.run_tasks
    ADD CONSTRAINT run_tasks_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.run_tasks
    ADD CONSTRAINT run_tasks_sequence_unique UNIQUE (run_id, sequence_nr);

ALTER TABLE ONLY public.run_telemetry_workers
    ADD CONSTRAINT run_telemetry_workers_pkey PRIMARY KEY (run_id, worker_id);

ALTER TABLE ONLY public.runs
    ADD CONSTRAINT runs_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.runtime_logs
    ADD CONSTRAINT runtime_logs_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.sampler_aggregator_performance_latest
    ADD CONSTRAINT sampler_aggregator_performance_latest_pkey PRIMARY KEY (run_id, worker_id);

ALTER TABLE ONLY public.task_performance_workers
    ADD CONSTRAINT task_performance_workers_pkey PRIMARY KEY (task_id, role, worker_id);

ALTER TABLE ONLY public.task_worker_cpu_time
    ADD CONSTRAINT task_worker_cpu_time_pkey PRIMARY KEY (task_id, node_uuid);

CREATE UNIQUE INDEX campaign_child_edit_pending ON public.campaign_child_edits USING btree (run_id) WHERE (state = 'pending'::text);

CREATE INDEX campaign_child_edit_history ON public.campaign_child_edits USING btree (campaign_task_id, id DESC);

CREATE INDEX campaign_children_resource ON public.runs USING btree (parent_task_id, id) WHERE (spawn_kind = 'integration_campaign'::text);

CREATE INDEX task_performance_workers_campaign ON public.task_performance_workers USING btree (campaign_task_id, last_at) INCLUDE (task_id, run_id, role, worker_id, first_at, revision);

CREATE UNIQUE INDEX gammaboard_pending_export_path ON public.gammaboard_run_exports USING btree (path) WHERE (NOT completed);

CREATE UNIQUE INDEX idx_batches_claim_token ON public.batches USING btree (claim_token) WHERE (claim_token IS NOT NULL);

CREATE INDEX idx_batches_claimed ON public.batches USING btree (claimed_at) WHERE (status = 'claimed'::text);

CREATE INDEX idx_batches_completed_run_id ON public.batches USING btree (run_id, id) WHERE (status = 'completed'::text);

-- Claim order within the shared section and within each ledger view. An
-- evaluator claims the older of the heads of its own view and of the shared
-- section, so idle evaluators do not race for the head of one queue.
CREATE INDEX idx_batches_pending_shared ON public.batches USING btree (run_id, created_at, id) WHERE ((status = 'pending'::text) AND (view_node_uuid IS NULL));

CREATE INDEX idx_batches_pending_view ON public.batches USING btree (run_id, view_node_uuid, created_at, id) WHERE ((status = 'pending'::text) AND (view_node_uuid IS NOT NULL));

CREATE INDEX idx_batches_queue_read ON public.batches USING btree (run_id, task_id, status, id) INCLUDE (batch_size);

CREATE INDEX idx_batches_status_runid ON public.batches USING btree (run_id, status) WHERE (status = ANY (ARRAY['pending'::text, 'claimed'::text]));

CREATE INDEX idx_batches_task_id_id ON public.batches USING btree (task_id, id);

CREATE INDEX idx_campaign_sample_budgets_task ON public.campaign_sample_budgets USING btree (campaign_task_id);

CREATE INDEX idx_node_launch_requests_created ON public.node_launch_requests USING btree (created_at DESC);

CREATE INDEX idx_node_launch_requests_state_created ON public.node_launch_requests USING btree (state, created_at);

CREATE INDEX idx_nodes_active_evaluator_run ON public.nodes USING btree (active_run_id) WHERE (active_role = 'evaluator'::text);

CREATE UNIQUE INDEX idx_nodes_current_sampler_run ON public.nodes USING btree (active_run_id) WHERE (active_role = 'sampler_aggregator'::text);

CREATE INDEX idx_nodes_desired_sampler_run ON public.nodes USING btree (desired_run_id) WHERE (desired_role = 'sampler_aggregator'::text);

CREATE INDEX idx_nodes_pool_run ON public.nodes USING btree (pool_run_id);

-- Claims, shutdown polls and activity writes find a node by uuid. uuid is empty
-- before registration, so the index is not unique.
CREATE INDEX idx_nodes_uuid ON public.nodes USING btree (uuid);

CREATE INDEX idx_persisted_observable_snapshots_created ON public.persisted_observable_snapshots USING btree (created_at);

CREATE INDEX idx_persisted_observable_snapshots_run_task_id ON public.persisted_observable_snapshots USING btree (run_id, task_id, created_at DESC);

CREATE INDEX idx_persisted_observable_snapshots_run_task_id_id_desc ON public.persisted_observable_snapshots USING btree (run_id, task_id, id DESC);

CREATE INDEX idx_run_stage_snapshots_run_created ON public.run_stage_snapshots USING btree (run_id, created_at DESC);

CREATE INDEX idx_run_stage_snapshots_run_sequence ON public.run_stage_snapshots USING btree (run_id, sequence_nr, created_at DESC);

CREATE UNIQUE INDEX idx_run_tasks_active_one_per_run ON public.run_tasks USING btree (run_id) WHERE (state = 'active'::text);

CREATE INDEX idx_run_tasks_run_name ON public.run_tasks USING btree (run_id, name);

CREATE INDEX idx_run_tasks_run_sequence ON public.run_tasks USING btree (run_id, sequence_nr, id);

CREATE INDEX idx_runs_controller_children ON public.runs USING btree (parent_run_id, parent_task_id, spawn_kind, started_at DESC, id DESC) WHERE (parent_run_id IS NOT NULL);

CREATE INDEX idx_runs_parent_run_id ON public.runs USING btree (parent_run_id, started_at DESC) WHERE (parent_run_id IS NOT NULL);

CREATE INDEX idx_runs_parent_task_id ON public.runs USING btree (parent_task_id, started_at DESC) WHERE (parent_task_id IS NOT NULL);

CREATE INDEX idx_runs_started_at ON public.runs USING btree (started_at DESC);

CREATE INDEX idx_runtime_logs_source_level ON public.runtime_logs USING btree (source, level, id DESC);

CREATE INDEX idx_runtime_logs_source_node_name ON public.runtime_logs USING btree (source, node_name, id DESC);

CREATE INDEX idx_runtime_logs_source_node_uuid ON public.runtime_logs USING btree (source, node_uuid, id DESC);

CREATE INDEX idx_runtime_logs_source_run_id ON public.runtime_logs USING btree (source, run_id, id DESC);

CREATE INDEX task_performance_run ON public.task_performance_workers USING btree (run_id, task_id);

CREATE UNIQUE INDEX uq_run_stage_snapshots_root ON public.run_stage_snapshots USING btree (run_id) WHERE ((queue_empty = true) AND (task_id IS NULL) AND (sequence_nr = 0));

CREATE TRIGGER batch_results_available AFTER INSERT ON public.batch_results REFERENCING NEW TABLE AS inserted_results FOR EACH STATEMENT EXECUTE FUNCTION public.notify_completed_batches();

CREATE TRIGGER campaign_performance_change AFTER INSERT OR DELETE OR UPDATE ON public.task_performance_workers FOR EACH ROW EXECUTE FUNCTION public.campaign_performance_change();

CREATE TRIGGER campaign_performance_owner BEFORE INSERT ON public.task_performance_workers FOR EACH ROW EXECUTE FUNCTION public.campaign_performance_owner();

CREATE TRIGGER campaign_resource_output AFTER INSERT OR DELETE OR UPDATE ON public.persisted_observable_snapshots FOR EACH ROW EXECUTE FUNCTION public.campaign_resource_snapshot_change();

CREATE TRIGGER campaign_resource_run_insert AFTER INSERT OR DELETE ON public.runs FOR EACH ROW EXECUTE FUNCTION public.campaign_resource_run_change();

CREATE TRIGGER campaign_resource_run_update AFTER UPDATE OF current_observable, nr_completed_samples, parent_task_id, spawn_kind, spawn_label, point_spec, integration_params ON public.runs FOR EACH ROW EXECUTE FUNCTION public.campaign_resource_run_change();

CREATE TRIGGER campaign_resource_stage AFTER INSERT OR DELETE OR UPDATE ON public.run_stage_snapshots FOR EACH ROW EXECUTE FUNCTION public.campaign_resource_snapshot_change();

CREATE TRIGGER campaign_resource_task_insert AFTER INSERT OR DELETE ON public.run_tasks FOR EACH ROW EXECUTE FUNCTION public.campaign_resource_task_change();

CREATE TRIGGER campaign_resource_task_update AFTER UPDATE OF task, state, measurement_output, nr_completed_samples, cpu_seconds, performance_generation ON public.run_tasks FOR EACH ROW EXECUTE FUNCTION public.campaign_resource_task_change();

-- Lease renewal does not fire CPU accounting, so it never waits for a lock on
-- the active run_tasks row; workers account separately.
CREATE TRIGGER nodes_account_cpu_time BEFORE UPDATE OF active_run_id, active_role, capabilities, cpu_time_accounted_at ON public.nodes FOR EACH ROW EXECUTE FUNCTION public.account_node_cpu_time();

CREATE TRIGGER nodes_build_guard BEFORE INSERT OR UPDATE OF uuid, lease_expires_at ON public.nodes FOR EACH ROW EXECUTE FUNCTION public.enforce_worker_build();

CREATE TRIGGER protect_archived_assignments BEFORE INSERT OR UPDATE OF pool_run_id, desired_run_id, active_run_id ON public.nodes FOR EACH ROW EXECUTE FUNCTION public.protect_archived_run();

CREATE TRIGGER protect_archived_batches BEFORE INSERT OR UPDATE ON public.batches FOR EACH ROW EXECUTE FUNCTION public.protect_archived_run();

CREATE TRIGGER protect_archived_snapshots BEFORE INSERT OR DELETE OR UPDATE ON public.persisted_observable_snapshots FOR EACH ROW EXECUTE FUNCTION public.protect_archived_run();

CREATE TRIGGER protect_archived_tasks BEFORE INSERT OR DELETE OR UPDATE ON public.run_tasks FOR EACH ROW EXECUTE FUNCTION public.protect_archived_run();

CREATE TRIGGER store_current_plot BEFORE INSERT OR UPDATE OF current_observable ON public.runs FOR EACH ROW EXECUTE FUNCTION public.gammaboard_store_current_plot();

CREATE TRIGGER store_plot_snapshot BEFORE INSERT OR UPDATE OF persisted_observable ON public.persisted_observable_snapshots FOR EACH ROW EXECUTE FUNCTION public.gammaboard_store_plot_snapshot();

ALTER TABLE ONLY public.batch_accumulator_schemas
    ADD CONSTRAINT batch_accumulator_schemas_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.batch_inputs
    ADD CONSTRAINT batch_inputs_batch_id_fkey FOREIGN KEY (batch_id) REFERENCES public.batches(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.batch_results
    ADD CONSTRAINT batch_results_batch_id_fkey FOREIGN KEY (batch_id) REFERENCES public.batches(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.batches
    ADD CONSTRAINT batches_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.batches
    ADD CONSTRAINT batches_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.campaign_child_edits
    ADD CONSTRAINT campaign_child_edits_campaign_task_id_fkey FOREIGN KEY (campaign_task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.campaign_edit_receipts
    ADD CONSTRAINT campaign_edit_receipts_campaign_task_id_fkey FOREIGN KEY (campaign_task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.campaign_queue_tuning_rules
    ADD CONSTRAINT campaign_queue_tuning_rules_campaign_task_id_fkey FOREIGN KEY (campaign_task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.campaign_resource_definitions
    ADD CONSTRAINT campaign_resource_definitions_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.campaign_resource_dirty
    ADD CONSTRAINT campaign_resource_dirty_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.campaign_resource_heads
    ADD CONSTRAINT campaign_resource_heads_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.campaign_resource_nodes
    ADD CONSTRAINT campaign_resource_nodes_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.campaign_resource_settings
    ADD CONSTRAINT campaign_resource_settings_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.campaign_resource_settings
    ADD CONSTRAINT campaign_resource_settings_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.campaign_sample_budgets
    ADD CONSTRAINT campaign_sample_budgets_campaign_task_id_fkey FOREIGN KEY (campaign_task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.campaign_sample_budgets
    ADD CONSTRAINT campaign_sample_budgets_child_run_id_fkey FOREIGN KEY (child_run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.dashboard_resources
    ADD CONSTRAINT dashboard_resources_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.dashboard_resources
    ADD CONSTRAINT dashboard_resources_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.evaluator_performance_latest
    ADD CONSTRAINT evaluator_performance_latest_run_id_worker_id_fkey FOREIGN KEY (run_id, worker_id) REFERENCES public.run_telemetry_workers(run_id, worker_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.external_worker_launches
    ADD CONSTRAINT external_worker_launches_request_id_fkey FOREIGN KEY (request_id) REFERENCES public.node_launch_requests(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gammaboard_run_exports
    ADD CONSTRAINT gammaboard_run_exports_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.gammaboard_run_starts
    ADD CONSTRAINT gammaboard_run_starts_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.nodes
    ADD CONSTRAINT nodes_active_run_id_fkey FOREIGN KEY (active_run_id) REFERENCES public.runs(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.nodes
    ADD CONSTRAINT nodes_desired_run_id_fkey FOREIGN KEY (desired_run_id) REFERENCES public.runs(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.nodes
    ADD CONSTRAINT nodes_launch_request_id_fkey FOREIGN KEY (launch_request_id) REFERENCES public.node_launch_requests(id);

ALTER TABLE ONLY public.nodes
    ADD CONSTRAINT nodes_pool_run_id_fkey FOREIGN KEY (pool_run_id) REFERENCES public.runs(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.persisted_observable_snapshots
    ADD CONSTRAINT persisted_observable_snapshots_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.run_creation_requests
    ADD CONSTRAINT run_creation_requests_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.run_drain_requests
    ADD CONSTRAINT run_drain_requests_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.run_sampler_checkpoints
    ADD CONSTRAINT run_sampler_checkpoints_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.run_sampler_checkpoints
    ADD CONSTRAINT run_sampler_checkpoints_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.run_stage_snapshots
    ADD CONSTRAINT run_stage_snapshots_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.run_stage_snapshots
    ADD CONSTRAINT run_stage_snapshots_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.run_tasks(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.run_tasks
    ADD CONSTRAINT run_tasks_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.run_tasks
    ADD CONSTRAINT run_tasks_spawned_from_snapshot_fkey FOREIGN KEY (spawned_from_snapshot_id) REFERENCES public.run_stage_snapshots(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.run_telemetry_workers
    ADD CONSTRAINT run_telemetry_workers_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.run_telemetry_workers
    ADD CONSTRAINT run_telemetry_workers_worker_id_fkey FOREIGN KEY (worker_id) REFERENCES public.nodes(name) ON DELETE CASCADE;

ALTER TABLE ONLY public.runs
    ADD CONSTRAINT runs_parent_run_id_fkey FOREIGN KEY (parent_run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.sampler_aggregator_performance_latest
    ADD CONSTRAINT sampler_aggregator_performance_latest_run_id_worker_id_fkey FOREIGN KEY (run_id, worker_id) REFERENCES public.run_telemetry_workers(run_id, worker_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.task_performance_workers
    ADD CONSTRAINT task_performance_workers_campaign_task_id_fkey FOREIGN KEY (campaign_task_id) REFERENCES public.run_tasks(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.task_performance_workers
    ADD CONSTRAINT task_performance_workers_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.runs(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.task_performance_workers
    ADD CONSTRAINT task_performance_workers_task_id_fkey FOREIGN KEY (task_id) REFERENCES public.run_tasks(id) ON DELETE CASCADE;

INSERT INTO public.gammaboard_compatibility(singleton, model_version) VALUES (true, 22);
INSERT INTO public.gammaboard_instance_control(singleton) VALUES (true);
RESET check_function_bodies;

-- Rebuildable observable baseline; source rows are provenance, not histogram copies.
CREATE TABLE public.campaign_observable_baselines (
    format_version integer NOT NULL,
    task_id bigint PRIMARY KEY REFERENCES run_tasks(id) ON DELETE CASCADE,
    payload bytea NOT NULL,
    valid boolean NOT NULL DEFAULT true
);
CREATE TABLE public.campaign_observable_sources (
    task_id bigint NOT NULL REFERENCES campaign_observable_baselines(task_id) ON DELETE CASCADE,
    child_run_id integer NOT NULL,
    source_task_id bigint NOT NULL,
    source_id text NOT NULL,
    output_id bigint GENERATED ALWAYS AS (CASE WHEN source_id LIKE 'output:%' THEN substring(source_id FROM 8)::bigint END) STORED REFERENCES persisted_observable_snapshots(id) ON DELETE CASCADE,
    coefficient double precision NOT NULL,
    PRIMARY KEY(task_id,child_run_id)
);
CREATE INDEX campaign_observable_source_lookup ON campaign_observable_sources(source_id);
CREATE FUNCTION public.invalidate_campaign_observable_source() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE key text;
BEGIN
    key := CASE WHEN TG_TABLE_NAME='persisted_observable_snapshots' THEN 'output:' ELSE '' END || OLD.id::text;
    UPDATE campaign_observable_baselines SET valid=false WHERE task_id IN (
        SELECT task_id FROM campaign_observable_sources WHERE source_id=key);
    DELETE FROM campaign_observable_sources WHERE source_id=key;
    RETURN OLD;
END $$;
CREATE TRIGGER campaign_observable_output_delete BEFORE DELETE ON persisted_observable_snapshots
    FOR EACH ROW EXECUTE FUNCTION invalidate_campaign_observable_source();
CREATE TRIGGER campaign_observable_stage_delete BEFORE DELETE ON run_stage_snapshots
    FOR EACH ROW EXECUTE FUNCTION invalidate_campaign_observable_source();

CREATE FUNCTION public.bump_resource_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN NEW.resource_revision := OLD.resource_revision + 1; RETURN NEW; END $$;
CREATE TRIGGER run_resource_revision BEFORE UPDATE OF current_observable ON runs
    FOR EACH ROW EXECUTE FUNCTION bump_resource_revision();
CREATE TRIGGER task_resource_revision BEFORE UPDATE OF controller_output,task,state,measurement_output ON run_tasks
    FOR EACH ROW EXECUTE FUNCTION bump_resource_revision();

-- Authoritative immutable source data, separate from disposable dashboard caches.
CREATE TABLE observable_definitions(id text PRIMARY KEY,payload jsonb NOT NULL);
CREATE TABLE task_publications(
    id bigserial PRIMARY KEY,run_id integer NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    task_id bigint REFERENCES run_tasks(id) ON DELETE CASCADE,
    version integer NOT NULL DEFAULT 1,body jsonb NOT NULL,created_at timestamptz NOT NULL DEFAULT now(),
    content_hash text,
    purpose text NOT NULL DEFAULT 'scientific' CHECK(purpose IN ('scientific','derived')),
    -- Hard transaction-boundary budgets are per scientific result type. A custom
    -- sampler output is a different type from its recovery accumulator.
    result_type text GENERATED ALWAYS AS (
        CASE WHEN body->>'kind' IN ('empty','vector','gammaloop','stratified','full_vector')
            THEN 'accumulator' ELSE 'output' END) STORED
);
CREATE INDEX task_publication_latest ON task_publications(run_id,task_id,id DESC);
CREATE INDEX task_publication_content ON task_publications(run_id,task_id,content_hash);
CREATE TABLE publication_histograms(
    publication_id bigint NOT NULL REFERENCES task_publications(id) ON DELETE CASCADE,
    path text NOT NULL,name text NOT NULL,payload jsonb NOT NULL,catalog jsonb NOT NULL,primary_view boolean NOT NULL,
    PRIMARY KEY(publication_id,path)
);
CREATE INDEX publication_histogram_name ON publication_histograms(publication_id,name);
CREATE FUNCTION expand_publication_fields(value jsonb, publication bigint) RETURNS jsonb LANGUAGE plpgsql STABLE AS $$
DECLARE result jsonb; key text; item jsonb;
BEGIN
    IF value ? '$histogram' THEN
        SELECT payload INTO STRICT result FROM publication_histograms WHERE publication_id=publication AND path=value->>'$histogram';
        RETURN result;
    ELSIF value ? '$definition' THEN
        SELECT payload INTO STRICT result FROM observable_definitions WHERE id=value->>'$definition';
        RETURN result;
    ELSIF jsonb_typeof(value)='object' THEN
        SELECT COALESCE(jsonb_object_agg(e.key,expand_publication_fields(e.value,publication)),'{}'::jsonb) INTO result FROM jsonb_each(value) e;
        RETURN result;
    ELSIF jsonb_typeof(value)='array' THEN
        SELECT COALESCE(jsonb_agg(expand_publication_fields(e.value,publication) ORDER BY e.ordinality),'[]'::jsonb) INTO result FROM jsonb_array_elements(value) WITH ORDINALITY e;
        RETURN result;
    END IF;
    RETURN value;
END $$;
CREATE FUNCTION read_publication(value jsonb) RETURNS jsonb LANGUAGE plpgsql STABLE AS $$
DECLARE stored record;
BEGIN
    IF value->>'kind'='publication' THEN
        IF value->>'version'<>'1' THEN RAISE EXCEPTION 'unsupported publication version'; END IF;
        SELECT version,body INTO STRICT stored FROM task_publications WHERE id=(value->>'id')::bigint;
        IF stored.version<>1 THEN RAISE EXCEPTION 'unsupported stored publication version'; END IF;
        RETURN expand_publication_fields(stored.body,(value->>'id')::bigint);
    END IF;
    RETURN value;
END $$;

CREATE FUNCTION selected_publication_fields(value jsonb, publication bigint, selected text) RETURNS jsonb LANGUAGE plpgsql STABLE AS $$
DECLARE result jsonb; key text; item jsonb;
BEGIN
    IF value ? '$definition' THEN RETURN 'null'::jsonb; END IF;
    IF value ? '$histogram' THEN RETURN expand_publication_fields(value,publication); END IF;
    IF jsonb_typeof(value)='object' THEN
        SELECT COALESCE(jsonb_object_agg(e.key,CASE WHEN e.key='histograms' AND jsonb_typeof(e.value)='object'
            THEN COALESCE((SELECT jsonb_object_agg(h.key,selected_publication_fields(h.value,publication,selected)) FROM jsonb_each(e.value) h WHERE h.key=selected),'{}'::jsonb)
            ELSE selected_publication_fields(e.value,publication,selected) END),'{}'::jsonb) INTO result FROM jsonb_each(value) e;
        RETURN result;
    ELSIF jsonb_typeof(value)='array' THEN
        SELECT COALESCE(jsonb_agg(selected_publication_fields(e.value,publication,selected) ORDER BY e.ordinality),'[]'::jsonb) INTO result FROM jsonb_array_elements(value) WITH ORDINALITY e;
        RETURN result;
    END IF;
    RETURN value;
END $$;

CREATE FUNCTION bump_task_definition_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN NEW.definition_revision:=OLD.definition_revision+1; RETURN NEW; END $$;
CREATE TRIGGER task_definition_revision BEFORE UPDATE OF task ON run_tasks FOR EACH ROW EXECUTE FUNCTION bump_task_definition_revision();


CREATE INDEX publishing_result_lookup ON persisted_observable_snapshots(run_id,task_id,id DESC) WHERE sample_count>0;
CREATE FUNCTION notify_result_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP='DELETE' AND EXISTS(SELECT 1 FROM persisted_observable_snapshots WHERE run_id=OLD.run_id AND task_id=OLD.task_id AND id>OLD.id) THEN RETURN OLD; END IF;
    UPDATE runs SET resource_revision=resource_revision+1 WHERE id=CASE WHEN TG_OP='DELETE' THEN OLD.run_id ELSE NEW.run_id END;
    RETURN CASE WHEN TG_OP='DELETE' THEN OLD ELSE NEW END;
END $$;
CREATE TRIGGER result_source_revision AFTER INSERT OR DELETE ON persisted_observable_snapshots FOR EACH ROW EXECUTE FUNCTION notify_result_revision();
CREATE TABLE campaign_observable_outputs(
    task_id bigint PRIMARY KEY REFERENCES run_tasks(id) ON DELETE CASCADE,
    revision text NOT NULL,publication_id bigint NOT NULL REFERENCES task_publications(id) ON DELETE CASCADE
);

CREATE FUNCTION campaign_observable_manifest(parent bigint) RETURNS TABLE(
    child_run_id integer,label text,coefficient double precision,source_task_id bigint,source_id bigint,
    sample_count bigint,recorded_at timestamptz,active boolean
) LANGUAGE sql STABLE AS $$
    SELECT r.id,r.spawn_label,d.coefficient,s.task_id,s.id,s.sample_count,s.created_at,
        EXISTS(SELECT 1 FROM nodes n WHERE (n.active_run_id=r.id AND n.active_role='sampler_aggregator' OR n.desired_run_id=r.id AND n.desired_role='sampler_aggregator') AND n.lease_expires_at>now())
        AND EXISTS(SELECT 1 FROM run_tasks t WHERE t.run_id=r.id AND t.state='active' AND t.kind='sample' AND COALESCE((t.task->>'publish_result')::boolean,true))
    FROM runs r JOIN campaign_resource_definitions d ON d.task_id=r.parent_task_id AND d.label=r.spawn_label
    LEFT JOIN LATERAL(SELECT s.id,s.task_id,s.sample_count,s.created_at FROM run_tasks t JOIN LATERAL(
        SELECT id,task_id,sample_count,created_at FROM persisted_observable_snapshots WHERE task_id=t.id AND sample_count>0 ORDER BY id DESC LIMIT 1
    )s ON true WHERE t.run_id=r.id AND t.kind='sample' AND t.state<>'pending' AND COALESCE((t.task->>'publish_result')::boolean,true)
        ORDER BY t.sequence_nr DESC,t.id DESC LIMIT 1)s ON true
    WHERE r.parent_task_id=parent AND r.spawn_kind='integration_campaign' ORDER BY r.id
$$;

CREATE FUNCTION immutable_scientific_payload() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN RAISE EXCEPTION 'scientific publication payloads are immutable'; END $$;
CREATE TRIGGER immutable_publication_body BEFORE UPDATE OF body,version ON task_publications FOR EACH ROW EXECUTE FUNCTION immutable_scientific_payload();
CREATE TRIGGER immutable_histogram_payload BEFORE UPDATE OF payload,catalog ON publication_histograms FOR EACH ROW EXECUTE FUNCTION immutable_scientific_payload();
CREATE TRIGGER immutable_observable_definition BEFORE UPDATE OF payload ON observable_definitions FOR EACH ROW EXECUTE FUNCTION immutable_scientific_payload();
CREATE TRIGGER immutable_output_source BEFORE UPDATE OF persisted_observable ON persisted_observable_snapshots FOR EACH ROW EXECUTE FUNCTION immutable_scientific_payload();
CREATE TRIGGER immutable_stage_source BEFORE UPDATE OF observable_state ON run_stage_snapshots FOR EACH ROW EXECUTE FUNCTION immutable_scientific_payload();

-- Plot history contains small numerical summaries, never full publication references.
-- Deleting a superseded result must not remove its progression-plot point.
CREATE TABLE task_plot_history (
    id bigint PRIMARY KEY,
    run_id integer NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    task_id bigint NOT NULL REFERENCES run_tasks(id) ON DELETE CASCADE,
    plot_observable jsonb NOT NULL,
    created_at timestamptz,
    sampler_uptime_ms double precision
);
CREATE INDEX task_plot_history_task ON task_plot_history(run_id,task_id,id DESC);
CREATE INDEX task_plot_history_compaction ON task_plot_history(task_id,created_at,id);
-- Share live history at commit; the first later publication makes a bounded
-- row-wise recovery copy. Never pack every history point into one JSONB array.
CREATE TABLE task_plot_checkpoints (
    LIKE task_plot_history INCLUDING ALL,
    FOREIGN KEY(run_id) REFERENCES runs(id) ON DELETE CASCADE,
    FOREIGN KEY(task_id) REFERENCES run_tasks(id) ON DELETE CASCADE
);
CREATE FUNCTION retain_plot_history() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE first_time timestamptz; width_ms double precision := 2000; duration_ms double precision; removed bigint;
BEGIN
    IF NEW.plot_observable IS NULL THEN RETURN NEW; END IF;
    IF TG_OP='INSERT' THEN
        UPDATE run_sampler_checkpoints SET plot_snapshot_shared=false
            WHERE task_id=NEW.task_id AND plot_snapshot_shared;
        IF FOUND THEN INSERT INTO task_plot_checkpoints SELECT * FROM task_plot_history WHERE task_id=NEW.task_id; END IF;
    END IF;
    INSERT INTO task_plot_history VALUES (NEW.id,NEW.run_id,NEW.task_id,NEW.plot_observable,NEW.created_at,NEW.sampler_uptime_ms)
        ON CONFLICT(id) DO UPDATE SET sampler_uptime_ms=EXCLUDED.sampler_uptime_ms;
    SELECT min(created_at),extract(epoch FROM max(created_at)-min(created_at))*1000 INTO first_time,duration_ms
        FROM task_plot_history WHERE task_id=NEW.task_id;
    -- Same 2-second base / power-of-two time coarsening / 600-bin policy as
    -- performance All. These are cumulative estimates: keep the latest actual
    -- point per bucket, never average their means or errors. Preserve the first.
    WHILE duration_ms / width_ms >= 600 LOOP width_ms:=width_ms*2; END LOOP;
    DELETE FROM task_plot_history WHERE task_id=NEW.task_id AND id NOT IN (
        SELECT min(id) FROM task_plot_history WHERE task_id=NEW.task_id
        UNION SELECT max(id) FROM task_plot_history WHERE task_id=NEW.task_id
            GROUP BY floor(extract(epoch FROM created_at-first_time)*1000/width_ms)
    );
    GET DIAGNOSTICS removed = ROW_COUNT;
    IF removed>0 THEN UPDATE run_tasks SET plot_history_revision=plot_history_revision+1 WHERE id=NEW.task_id; END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER retain_plot_history AFTER INSERT OR UPDATE OF sampler_uptime_ms ON persisted_observable_snapshots
    FOR EACH ROW EXECUTE FUNCTION retain_plot_history();

-- Hard transaction-boundary budgets, per result type.
CREATE INDEX publication_retention_budget ON task_publications(task_id,purpose,result_type);
CREATE FUNCTION enforce_publication_budget() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE child boolean; limit_count integer; retained integer;
BEGIN
    IF NEW.task_id IS NULL THEN RETURN NULL; END IF;
    SELECT spawn_kind='integration_campaign' INTO child FROM runs WHERE id=NEW.run_id;
    limit_count := CASE WHEN NEW.purpose='derived' THEN 1 WHEN COALESCE(child,false) THEN 3 ELSE 2 END;
    SELECT count(*) INTO retained FROM task_publications WHERE task_id=NEW.task_id AND purpose=NEW.purpose AND result_type=NEW.result_type;
    IF retained>limit_count THEN RAISE EXCEPTION 'publication retention limit exceeded: task %, type %, purpose %, retained % > %', NEW.task_id,NEW.result_type,NEW.purpose,retained,limit_count; END IF;
    RETURN NULL;
END $$;
CREATE CONSTRAINT TRIGGER publication_retention_budget AFTER INSERT OR UPDATE ON task_publications
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION enforce_publication_budget();

-- A live sampler drains and acknowledges its own work. A disconnected
-- sampler can hand off only when recovery already represents all issued work.
CREATE FUNCTION campaign_edit_can_drain_offline(child integer) RETURNS boolean
LANGUAGE sql STABLE AS $$
    SELECT NOT EXISTS (
        SELECT 1 FROM batches b
        LEFT JOIN run_sampler_checkpoints c ON c.task_id=b.task_id AND c.run_id=b.run_id
        WHERE b.run_id=child AND (b.status<>'completed' OR b.id>
            COALESCE((c.sampler_checkpoint#>>'{queue,last_completed_batch_id}')::bigint,-1))
    ) AND NOT EXISTS (
        SELECT 1 FROM run_tasks t
        LEFT JOIN run_sampler_checkpoints c ON c.task_id=t.id AND c.run_id=t.run_id
        WHERE t.run_id=child AND t.state='active' AND (
            t.nr_produced_samples<>t.nr_completed_samples
            OR t.nr_completed_samples<>COALESCE((c.sampler_checkpoint->>'completed_samples')::bigint,0)
            OR NULLIF(c.sampler_checkpoint#>'{runtime_state,generation,pending}','null') IS NOT NULL
            OR COALESCE(jsonb_array_length(c.sampler_checkpoint#>'{runtime_state,generation,training_groups}'),0)>0)
    )
$$;

-- Task performance series. Every vector is additive with the layout of
-- src/performance/series.rs; SQL fills only the slots that need the server's
-- clock (1 worker-ms, 2 intervals, 6 unavailable seconds, 8 rate seconds,
-- 30 database-usage ms). Bins are aligned to absolute time: `recent` keeps
-- 2-second bins for the last five minutes, `bins` keeps the whole history at
-- the series level's width 2000 ms * 2^level, at most 600 bins per role.
-- Doubling the width merges adjacent pairs exactly.
CREATE FUNCTION perf_add(a double precision[], b double precision[]) RETURNS double precision[]
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE WHEN a IS NULL THEN b WHEN b IS NULL THEN a ELSE
        ARRAY(SELECT COALESCE(x,0)+COALESCE(y,0) FROM unnest(a,b) WITH ORDINALITY AS u(x,y,i) ORDER BY i) END
$$;
CREATE FUNCTION perf_scale(a double precision[], f double precision) RETURNS double precision[]
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE WHEN a IS NULL THEN NULL ELSE ARRAY(SELECT x*f FROM unnest(a) WITH ORDINALITY AS u(x,i) ORDER BY i) END
$$;
CREATE AGGREGATE perf_sum(double precision[]) (SFUNC=perf_add, STYPE=double precision[], PARALLEL=SAFE);
CREATE FUNCTION perf_level(first_ms bigint, last_ms bigint) RETURNS integer
LANGUAGE plpgsql IMMUTABLE PARALLEL SAFE AS $$
DECLARE l integer := 0;
BEGIN
    WHILE last_ms/(2000::bigint<<l) - first_ms/(2000::bigint<<l) >= 600 LOOP l := l+1; END LOOP;
    RETURN l;
END $$;
-- Apportion an interval's vector to aligned bins by overlap; bins ending at or
-- before `p_lo` are skipped (but keep their share of the interval).
CREATE FUNCTION perf_split(p_from bigint, p_to bigint, p_v double precision[], p_width bigint, p_lo bigint)
RETURNS TABLE(start_ms bigint, from_ms bigint, to_ms bigint, v double precision[])
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT k*p_width, GREATEST(p_from,k*p_width), LEAST(p_to,(k+1)*p_width),
        perf_scale(p_v,(LEAST(p_to,(k+1)*p_width)-GREATEST(p_from,k*p_width))::double precision/(p_to-p_from))
    FROM generate_series(GREATEST(p_from,COALESCE(p_lo,p_from))/p_width,(p_to-1)/p_width) AS k
    WHERE p_from<p_to AND p_v IS NOT NULL
$$;

CREATE TABLE task_performance_series (
    task_id bigint PRIMARY KEY REFERENCES run_tasks(id) ON DELETE CASCADE,
    run_id integer NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    campaign_task_id bigint REFERENCES run_tasks(id) ON DELETE SET NULL,
    level integer NOT NULL DEFAULT 0,
    first_ms bigint NOT NULL,
    last_ms bigint NOT NULL,
    revision bigint NOT NULL DEFAULT 0,
    -- Included in the campaign's frozen series; later reports are refused.
    folded boolean NOT NULL DEFAULT false
);
CREATE INDEX task_performance_campaign ON task_performance_series(campaign_task_id,last_ms) INCLUDE (first_ms,run_id,folded,revision);
CREATE TRIGGER task_performance_series_owner BEFORE INSERT ON task_performance_series FOR EACH ROW EXECUTE FUNCTION campaign_performance_owner();
CREATE TABLE task_performance_bins (
    task_id bigint NOT NULL REFERENCES task_performance_series(task_id) ON DELETE CASCADE,
    role text NOT NULL,
    start_ms bigint NOT NULL,
    from_ms bigint NOT NULL,
    to_ms bigint NOT NULL,
    v double precision[] NOT NULL,
    PRIMARY KEY (task_id,role,start_ms)
);
CREATE TABLE task_performance_recent (LIKE task_performance_bins INCLUDING ALL,
    FOREIGN KEY (task_id) REFERENCES task_performance_series(task_id) ON DELETE CASCADE);
-- Inactive campaign children, folded once. Live campaign views add the
-- series of children that are still unfolded.
CREATE TABLE campaign_performance_series (
    task_id bigint PRIMARY KEY REFERENCES run_tasks(id) ON DELETE CASCADE,
    level integer NOT NULL DEFAULT 0,
    first_ms bigint NOT NULL,
    last_ms bigint NOT NULL,
    revision bigint NOT NULL DEFAULT 0
);
CREATE TABLE campaign_performance_bins (LIKE task_performance_bins INCLUDING ALL,
    FOREIGN KEY (task_id) REFERENCES campaign_performance_series(task_id) ON DELETE CASCADE);
CREATE TABLE campaign_performance_recent (LIKE task_performance_bins INCLUDING ALL,
    FOREIGN KEY (task_id) REFERENCES campaign_performance_series(task_id) ON DELETE CASCADE);

-- One accepted report, in one statement and one round trip. `p` carries the
-- report (`task`, `metrics`, `rss`), the identity of the publisher's previous
-- report (`expect`) and its contributions: `interval` {from, v, count, busy},
-- `traffic` {from, v} (a null `from` means the previous report's time) and
-- `point` (whole-report observations). A publisher whose previous report is
-- not the stored one receives it (`stale`) and recomputes.
--
-- Publishers of a task share its advisory lock and only add to its rows. The
-- rows every publisher of the task touches (the current bins and the series)
-- come last, so each is held only until an asynchronous commit. Changing the
-- series' structure needs the lock exclusively: the publisher is answered
-- `relevel`, calls relevel_task_performance and sends the same report again.
CREATE FUNCTION record_task_performance(p_run integer, p_role text, p_worker text, p jsonb, p_at timestamptz)
RETURNS jsonb LANGUAGE plpgsql AS $$
DECLARE
    _task bigint := (p->>'task')::bigint;
    _m jsonb := p->'metrics';
    _now timestamptz; _now_ms bigint; _last_ms bigint;
    _s task_performance_series; _w record;
    _a bigint; _ta bigint; _seconds double precision;
    _iv double precision[]; _tv double precision[]; _pv double precision[]; _total double precision[];
    _first bigint; _width bigint; _report jsonb; _c campaign_performance_series;
BEGIN
    -- Telemetry describes the run and is not replayed. Waiting for the WAL
    -- flush here would only extend how long the shared rows stay locked.
    PERFORM set_config('synchronous_commit','off',true);
    PERFORM pg_advisory_xact_lock_shared(_task # x'4742504500000000'::bigint);
    IF NOT EXISTS(SELECT 1 FROM run_tasks WHERE id=_task AND run_id=p_run AND performance_generation=(_m->>'task_generation')::bigint) THEN
        RETURN '{"status":"generation"}';
    END IF;
    IF NOT EXISTS(SELECT 1 FROM nodes WHERE name=p_worker AND uuid=_m->>'node_uuid' AND lease_expires_at>now() AND active_run_id=p_run AND active_role=p_role) THEN
        RETURN '{"status":"lease"}';
    END IF;
    _now := date_trunc('milliseconds',COALESCE(p_at,clock_timestamp()));
    _now_ms := floor(extract(epoch FROM _now)*1000)::bigint;
    SELECT * INTO _w FROM task_performance_workers WHERE task_id=_task AND role=p_role AND worker_id=p_worker FOR UPDATE;
    IF ROW(p#>>'{expect,epoch}',(p#>>'{expect,generation}')::bigint,(p#>>'{expect,sequence}')::bigint)
        IS DISTINCT FROM ROW(_w.epoch,_w.generation,_w.sequence) THEN
        RETURN jsonb_build_object('status','stale','previous',_w.previous);
    END IF;
    _last_ms := floor(extract(epoch FROM _w.last_at)*1000)::bigint;
    IF _last_ms>=_now_ms THEN RETURN '{"status":"rejected"}'; END IF;
    -- Level, fold state and ownership only change under the exclusive lock.
    SELECT * INTO _s FROM task_performance_series WHERE task_id=_task;
    IF NOT FOUND THEN
        INSERT INTO task_performance_series (task_id,run_id,first_ms,last_ms) VALUES(_task,p_run,_now_ms,_now_ms)
            ON CONFLICT(task_id) DO NOTHING;
        SELECT * INTO _s FROM task_performance_series WHERE task_id=_task;
    END IF;
    IF jsonb_typeof(p->'interval')='object' THEN
        _a := COALESCE((p#>>'{interval,from}')::bigint,_last_ms);
        IF _a<_now_ms THEN
            _iv := ARRAY(SELECT x::double precision FROM jsonb_array_elements_text(p#>'{interval,v}') WITH ORDINALITY AS e(x,i) ORDER BY i);
            _seconds := (_now_ms-_a)/1000.0;
            _iv[1] := _now_ms-_a; _iv[2] := 1;
            IF (p#>>'{interval,count}')::boolean THEN _iv[8] := _seconds; END IF;
            IF NOT (p#>>'{interval,busy}')::boolean THEN _iv[6] := _seconds; END IF;
        ELSE _a := NULL; END IF;
    END IF;
    IF jsonb_typeof(p->'traffic')='object' THEN
        -- Even a first report in its meter's starting millisecond has an interval.
        _ta := COALESCE((p#>>'{traffic,from}')::bigint,_last_ms);
        IF _ta IS NOT NULL THEN
            _ta := LEAST(_ta,_now_ms-1);
            _tv := ARRAY(SELECT x::double precision FROM jsonb_array_elements_text(p#>'{traffic,v}') WITH ORDINALITY AS e(x,i) ORDER BY i);
            _tv[30] := _now_ms-_ta;
        END IF;
    END IF;
    IF jsonb_typeof(p->'point')='array' THEN
        _pv := ARRAY(SELECT x::double precision FROM jsonb_array_elements_text(p->'point') WITH ORDINALITY AS e(x,i) ORDER BY i);
    END IF;
    _total := COALESCE(perf_add(perf_add(_iv,_tv),_pv),'{}');
    _first := LEAST(_s.first_ms,_a,_ta,_now_ms);
    IF perf_level(_first,GREATEST(_s.last_ms,_now_ms))>_s.level
        -- A child that finished before its first report joins its campaign.
        OR (_s.campaign_task_id IS NOT NULL AND NOT _s.folded
            AND EXISTS(SELECT 1 FROM run_tasks WHERE id=_task AND state IN ('completed','failed'))) THEN
        RETURN jsonb_build_object('status','relevel','first',_first,'last',GREATEST(_s.last_ms,_now_ms));
    END IF;
    _report := jsonb_build_object('run_id',p_run,'worker_id',p_worker,'created_at',_now,'metrics',_m,'rss_bytes',p->'rss');
    -- This worker's own rows first; its whole report goes to `total` unsplit.
    INSERT INTO task_performance_workers AS w0 (task_id,run_id,role,worker_id,first_at,last_at,epoch,generation,sequence,previous,total,recent)
        VALUES(_task,p_run,p_role,p_worker,to_timestamp(LEAST(_a,_ta,_now_ms)/1000.0),_now,_m->>'epoch',(_m->>'task_generation')::bigint,
            (_m->>'report_sequence')::bigint,_report,_total,_total)
        ON CONFLICT(task_id,role,worker_id) DO UPDATE SET first_at=LEAST(w0.first_at,excluded.first_at),last_at=excluded.last_at,
            epoch=excluded.epoch,generation=excluded.generation,sequence=excluded.sequence,previous=excluded.previous,
            total=perf_add(w0.total,excluded.total),
            recent=perf_add(perf_scale(w0.recent,exp(-extract(epoch FROM excluded.last_at-w0.last_at)::double precision/60.0)),excluded.recent),
            revision=w0.revision+1;
    INSERT INTO run_telemetry_workers(run_id,worker_id) VALUES(p_run,p_worker) ON CONFLICT DO NOTHING;
    IF p_role='evaluator' THEN
        INSERT INTO evaluator_performance_latest(run_id,worker_id,id,metrics,rss_bytes,created_at)
            VALUES(p_run,p_worker,(_m->>'report_sequence')::bigint,_m,(p->>'rss')::bigint,_now)
            ON CONFLICT(run_id,worker_id) DO UPDATE SET id=excluded.id,metrics=excluded.metrics,rss_bytes=excluded.rss_bytes,created_at=excluded.created_at;
    ELSE
        INSERT INTO sampler_aggregator_performance_latest(run_id,worker_id,id,metrics,rss_bytes,created_at)
            VALUES(p_run,p_worker,(_m->>'report_sequence')::bigint,_m,(p->>'rss')::bigint,_now)
            ON CONFLICT(run_id,worker_id) DO UPDATE SET id=excluded.id,metrics=excluded.metrics,rss_bytes=excluded.rss_bytes,created_at=excluded.created_at;
    END IF;
    -- Shared rows: bins in key order, then the series, so concurrent
    -- publishers of one task never deadlock.
    _width := 2000::bigint<<_s.level;
    INSERT INTO task_performance_recent AS b0 (task_id,role,start_ms,from_ms,to_ms,v)
        SELECT _task,p_role,x.start_ms,min(x.from_ms),max(x.to_ms),perf_sum(x.v) FROM (
            SELECT * FROM perf_split(_a,_now_ms,_iv,2000,_now_ms-300000)
            UNION ALL SELECT * FROM perf_split(_ta,_now_ms,_tv,2000,_now_ms-300000)
            UNION ALL SELECT (_now_ms-1)-(_now_ms-1)%2000,_now_ms-1,_now_ms,_pv WHERE _pv IS NOT NULL
        ) x GROUP BY x.start_ms ORDER BY x.start_ms
        ON CONFLICT(task_id,role,start_ms) DO UPDATE SET from_ms=LEAST(b0.from_ms,excluded.from_ms),to_ms=GREATEST(b0.to_ms,excluded.to_ms),v=perf_add(b0.v,excluded.v);
    DELETE FROM task_performance_recent WHERE task_id=_task AND start_ms<_now_ms-302000;
    INSERT INTO task_performance_bins AS b0 (task_id,role,start_ms,from_ms,to_ms,v)
        SELECT _task,p_role,x.start_ms,min(x.from_ms),max(x.to_ms),perf_sum(x.v) FROM (
            SELECT * FROM perf_split(_a,_now_ms,_iv,_width,NULL)
            UNION ALL SELECT * FROM perf_split(_ta,_now_ms,_tv,_width,NULL)
            UNION ALL SELECT (_now_ms-1)-(_now_ms-1)%_width,_now_ms-1,_now_ms,_pv WHERE _pv IS NOT NULL
        ) x GROUP BY x.start_ms ORDER BY x.start_ms
        ON CONFLICT(task_id,role,start_ms) DO UPDATE SET from_ms=LEAST(b0.from_ms,excluded.from_ms),to_ms=GREATEST(b0.to_ms,excluded.to_ms),v=perf_add(b0.v,excluded.v);
    IF _s.folded THEN
        -- A late report of a folded child (a final flush after completion)
        -- adds the same parts to the frozen campaign series.
        _c := campaign_performance_extend(_s.campaign_task_id,_s.level,_first,_now_ms);
        _width := 2000::bigint<<_c.level;
        INSERT INTO campaign_performance_recent AS b0 (task_id,role,start_ms,from_ms,to_ms,v)
            SELECT _c.task_id,p_role,x.start_ms,min(x.from_ms),max(x.to_ms),perf_sum(x.v) FROM (
                SELECT * FROM perf_split(_a,_now_ms,_iv,2000,_c.last_ms-300000)
                UNION ALL SELECT * FROM perf_split(_ta,_now_ms,_tv,2000,_c.last_ms-300000)
                UNION ALL SELECT (_now_ms-1)-(_now_ms-1)%2000,_now_ms-1,_now_ms,_pv WHERE _pv IS NOT NULL AND _now_ms>_c.last_ms-300000
            ) x GROUP BY x.start_ms ORDER BY x.start_ms
            ON CONFLICT(task_id,role,start_ms) DO UPDATE SET from_ms=LEAST(b0.from_ms,excluded.from_ms),to_ms=GREATEST(b0.to_ms,excluded.to_ms),v=perf_add(b0.v,excluded.v);
        DELETE FROM campaign_performance_recent WHERE task_id=_c.task_id AND start_ms<_c.last_ms-302000;
        INSERT INTO campaign_performance_bins AS b0 (task_id,role,start_ms,from_ms,to_ms,v)
            SELECT _c.task_id,p_role,x.start_ms,min(x.from_ms),max(x.to_ms),perf_sum(x.v) FROM (
                SELECT * FROM perf_split(_a,_now_ms,_iv,_width,NULL)
                UNION ALL SELECT * FROM perf_split(_ta,_now_ms,_tv,_width,NULL)
                UNION ALL SELECT (_now_ms-1)-(_now_ms-1)%_width,_now_ms-1,_now_ms,_pv WHERE _pv IS NOT NULL
            ) x GROUP BY x.start_ms ORDER BY x.start_ms
            ON CONFLICT(task_id,role,start_ms) DO UPDATE SET from_ms=LEAST(b0.from_ms,excluded.from_ms),to_ms=GREATEST(b0.to_ms,excluded.to_ms),v=perf_add(b0.v,excluded.v);
    END IF;
    UPDATE task_performance_series SET first_ms=LEAST(first_ms,_first),last_ms=GREATEST(last_ms,_now_ms),revision=revision+1
        WHERE task_id=_task;
    RETURN jsonb_build_object('status','ok','created_at',_now);
END $$;

-- Structural changes of a task's series, exclusively: wait for in-flight
-- publishers, coarsen its bins to cover [p_first, p_last], and fold a child
-- that finished before its first report into its campaign.
CREATE FUNCTION relevel_task_performance(p_task bigint, p_first bigint, p_last bigint)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE _s task_performance_series; _level integer; _width bigint; _first bigint; _last bigint;
BEGIN
    PERFORM pg_advisory_xact_lock(p_task # x'4742504500000000'::bigint);
    SELECT * INTO _s FROM task_performance_series WHERE task_id=p_task FOR NO KEY UPDATE;
    IF NOT FOUND THEN RETURN; END IF;
    _first := LEAST(_s.first_ms,p_first);
    _last := GREATEST(_s.last_ms,p_last);
    _level := GREATEST(_s.level,perf_level(_first,_last));
    IF _level>_s.level THEN
        _width := 2000::bigint<<_level;
        INSERT INTO task_performance_bins(task_id,role,start_ms,from_ms,to_ms,v)
            SELECT b.task_id,b.role,b.start_ms-b.start_ms%_width,min(b.from_ms),max(b.to_ms),perf_sum(b.v ORDER BY b.start_ms)
            FROM task_performance_bins b WHERE b.task_id=p_task GROUP BY 1,2,3
            ON CONFLICT(task_id,role,start_ms) DO UPDATE SET from_ms=excluded.from_ms,to_ms=excluded.to_ms,v=excluded.v;
        DELETE FROM task_performance_bins WHERE task_id=p_task AND start_ms%_width<>0;
    END IF;
    UPDATE task_performance_series SET level=_level,first_ms=_first,last_ms=_last,revision=revision+1 WHERE task_id=p_task;
    IF _s.campaign_task_id IS NOT NULL AND NOT _s.folded
        AND EXISTS(SELECT 1 FROM run_tasks WHERE id=p_task AND state IN ('completed','failed')) THEN
        PERFORM campaign_performance_fold(p_task,_s.campaign_task_id,_level,_first,_last,1);
        UPDATE task_performance_series SET folded=true WHERE task_id=p_task;
    END IF;
END $$;

-- Cover [_first,_last] in a campaign's frozen series at `_level` or coarser
-- (never finer than any child it holds), merging stored bins pairwise.
CREATE FUNCTION campaign_performance_extend(_campaign bigint, _level integer, _first bigint, _last bigint)
RETURNS campaign_performance_series LANGUAGE plpgsql AS $$
DECLARE _c campaign_performance_series; _target integer; _width bigint;
BEGIN
    INSERT INTO campaign_performance_series AS c0 (task_id,level,first_ms,last_ms) VALUES(_campaign,_level,_first,_last)
        ON CONFLICT(task_id) DO UPDATE SET first_ms=LEAST(c0.first_ms,excluded.first_ms),last_ms=GREATEST(c0.last_ms,excluded.last_ms),revision=c0.revision+1
        RETURNING * INTO _c;
    _target := GREATEST(_c.level,_level,perf_level(_c.first_ms,_c.last_ms));
    IF _target>_c.level THEN
        _width := 2000::bigint<<_target;
        INSERT INTO campaign_performance_bins(task_id,role,start_ms,from_ms,to_ms,v)
            SELECT b.task_id,b.role,b.start_ms-b.start_ms%_width,min(b.from_ms),max(b.to_ms),perf_sum(b.v ORDER BY b.start_ms)
            FROM campaign_performance_bins b WHERE b.task_id=_campaign GROUP BY 1,2,3
            ON CONFLICT(task_id,role,start_ms) DO UPDATE SET from_ms=excluded.from_ms,to_ms=excluded.to_ms,v=excluded.v;
        DELETE FROM campaign_performance_bins WHERE task_id=_campaign AND start_ms%_width<>0;
        UPDATE campaign_performance_series SET level=_target WHERE task_id=_campaign RETURNING * INTO _c;
    END IF;
    RETURN _c;
END $$;
-- Add (+1) or remove (-1) one child task's series in its campaign's frozen
-- series. Removal only updates existing campaign bins. When a cascade deletes
-- the campaign task itself, its frozen series goes with it and removal does
-- nothing: a second update of that row in the transaction would recheck its
-- foreign key against the deleted task.
-- Matching campaign rows are locked without blocking foreign-key checks.
CREATE FUNCTION campaign_performance_fold(_task bigint, _campaign bigint, _level integer, _first bigint, _last bigint, _sign double precision)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE _c campaign_performance_series; _width bigint;
BEGIN
    IF _campaign IS NULL THEN RETURN; END IF;
    IF _sign>0 THEN
        _c := campaign_performance_extend(_campaign,_level,_first,_last);
        _width := 2000::bigint<<_c.level;
        INSERT INTO campaign_performance_bins AS b0 (task_id,role,start_ms,from_ms,to_ms,v)
            SELECT _campaign,b.role,b.start_ms-b.start_ms%_width,min(b.from_ms),max(b.to_ms),perf_sum(b.v ORDER BY b.start_ms)
            FROM task_performance_bins b WHERE b.task_id=_task GROUP BY 2,3 ORDER BY 3,2
            ON CONFLICT(task_id,role,start_ms) DO UPDATE SET from_ms=LEAST(b0.from_ms,excluded.from_ms),to_ms=GREATEST(b0.to_ms,excluded.to_ms),v=perf_add(b0.v,excluded.v);
        INSERT INTO campaign_performance_recent AS b0 (task_id,role,start_ms,from_ms,to_ms,v)
            SELECT _campaign,r.role,r.start_ms,r.from_ms,r.to_ms,r.v FROM task_performance_recent r
            WHERE r.task_id=_task AND r.start_ms>=_c.last_ms-302000 ORDER BY r.start_ms,r.role
            ON CONFLICT(task_id,role,start_ms) DO UPDATE SET from_ms=LEAST(b0.from_ms,excluded.from_ms),to_ms=GREATEST(b0.to_ms,excluded.to_ms),v=perf_add(b0.v,excluded.v);
        DELETE FROM campaign_performance_recent WHERE task_id=_campaign AND start_ms<_c.last_ms-302000;
    ELSE
        IF NOT EXISTS(SELECT 1 FROM run_tasks WHERE id=_campaign) THEN RETURN; END IF;
        SELECT * INTO _c FROM campaign_performance_series WHERE task_id=_campaign FOR NO KEY UPDATE;
        IF NOT FOUND THEN RETURN; END IF;
        UPDATE campaign_performance_series SET revision=revision+1 WHERE task_id=_campaign;
        _width := 2000::bigint<<_c.level;
        UPDATE campaign_performance_bins b0 SET v=perf_add(b0.v,perf_scale(d.v,-1)) FROM (
            SELECT b.role,b.start_ms-b.start_ms%_width AS k,perf_sum(b.v ORDER BY b.start_ms) AS v
            FROM task_performance_bins b WHERE b.task_id=_task GROUP BY 1,2) d
            WHERE b0.task_id=_campaign AND b0.role=d.role AND b0.start_ms=d.k;
        UPDATE campaign_performance_recent b0 SET v=perf_add(b0.v,perf_scale(r.v,-1)) FROM task_performance_recent r
            WHERE r.task_id=_task AND b0.task_id=_campaign AND b0.role=r.role AND b0.start_ms=r.start_ms;
    END IF;
END $$;
-- Finished children are folded once; a reopened child is removed again.
-- Publishers no longer lock the series row, so the fold waits for them on the
-- task's advisory lock and sees every report committed before it.
CREATE FUNCTION campaign_performance_state() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE _s record; _done boolean := NEW.state IN ('completed','failed');
BEGIN
    IF (OLD.state IN ('completed','failed'))=_done THEN RETURN NULL; END IF;
    IF NOT EXISTS(SELECT 1 FROM runs WHERE id=NEW.run_id AND spawn_kind='integration_campaign')
        AND NOT EXISTS(SELECT 1 FROM task_performance_series WHERE task_id=NEW.id AND campaign_task_id IS NOT NULL) THEN
        RETURN NULL;
    END IF;
    PERFORM pg_advisory_xact_lock(NEW.id # x'4742504500000000'::bigint);
    SELECT * INTO _s FROM task_performance_series WHERE task_id=NEW.id FOR NO KEY UPDATE;
    IF NOT FOUND OR _s.campaign_task_id IS NULL OR _s.folded=_done THEN RETURN NULL; END IF;
    PERFORM campaign_performance_fold(_s.task_id,_s.campaign_task_id,_s.level,_s.first_ms,_s.last_ms,CASE WHEN _done THEN 1 ELSE -1 END);
    UPDATE task_performance_series SET folded=_done WHERE task_id=NEW.id;
    RETURN NULL;
END $$;
CREATE TRIGGER campaign_performance_state AFTER UPDATE OF state ON run_tasks
    FOR EACH ROW EXECUTE FUNCTION campaign_performance_state();
-- A deleted child leaves the frozen campaign series.
CREATE FUNCTION campaign_performance_forget() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.folded THEN
        PERFORM campaign_performance_fold(OLD.task_id,OLD.campaign_task_id,OLD.level,OLD.first_ms,OLD.last_ms,-1);
    END IF;
    RETURN OLD;
END $$;
CREATE TRIGGER campaign_performance_forget BEFORE DELETE ON task_performance_series
    FOR EACH ROW EXECUTE FUNCTION campaign_performance_forget();
CREATE FUNCTION campaign_performance_reparent(child integer, parent bigint) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM campaign_performance_fold(task_id,campaign_task_id,level,first_ms,last_ms,-1)
        FROM task_performance_series WHERE run_id=child AND folded;
    UPDATE task_performance_series SET campaign_task_id=parent,folded=false WHERE run_id=child;
    PERFORM campaign_performance_fold(s.task_id,s.campaign_task_id,s.level,s.first_ms,s.last_ms,1)
        FROM task_performance_series s JOIN run_tasks t ON t.id=s.task_id
        WHERE s.run_id=child AND s.campaign_task_id IS NOT NULL AND t.state IN ('completed','failed');
    UPDATE task_performance_series s SET folded=true FROM run_tasks t
        WHERE t.id=s.task_id AND s.run_id=child AND s.campaign_task_id IS NOT NULL AND t.state IN ('completed','failed');
END $$;

-- CPU accounting rows have no foreign key (see nodes_account_cpu_time) and
-- leave with their task.
CREATE FUNCTION forget_task_cpu_time() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM task_worker_cpu_time WHERE task_id=OLD.id;
    RETURN NULL;
END $$;
CREATE TRIGGER run_tasks_forget_cpu_time AFTER DELETE ON run_tasks
    FOR EACH ROW EXECUTE FUNCTION forget_task_cpu_time();

-- One round trip per result instead of four (BEGIN, lock, write, COMMIT),
-- answered with `ok`, `lost` (no longer this claim), `missing` (completed
-- without a result) or `schema` (send the accumulator schema's payload).
CREATE FUNCTION submit_batch_result(p_batch bigint, p_node text, p_token text, p_values bytea,
    p_payload bytea, p_schema text, p_schema_payload bytea, p_eval_ms double precision)
RETURNS TABLE(outcome text, task bigint) LANGUAGE plpgsql AS $$
DECLARE _status text; _task bigint;
BEGIN
    -- Results are reproducible, and sampler state derived from one commits
    -- later, synchronously, which flushes this commit's WAL with it. A lost
    -- commit leaves the claim behind, which is reclaimed and re-evaluated.
    -- Waiting for the flush would hold the commit lock that NOTIFY takes for
    -- every submitter in turn.
    PERFORM set_config('synchronous_commit','off',true);
    SELECT b.status,b.task_id INTO _status,_task FROM batches b
        WHERE b.id=p_batch AND b.claimed_by_node_uuid=p_node AND b.claim_token=p_token FOR NO KEY UPDATE;
    IF NOT FOUND THEN
        RETURN QUERY SELECT 'lost'::text,NULL::bigint; RETURN;
    END IF;
    IF _status='completed' THEN
        -- The commit may have succeeded with its acknowledgement lost. Never
        -- replace an accepted result or count a completion twice.
        RETURN QUERY SELECT CASE WHEN EXISTS(SELECT 1 FROM batch_results r WHERE r.batch_id=p_batch)
            THEN 'ok' ELSE 'missing' END,_task;
        RETURN;
    END IF;
    IF _status<>'claimed' THEN
        RETURN QUERY SELECT 'lost'::text,_task; RETURN;
    END IF;
    IF p_schema IS NOT NULL AND NOT EXISTS(SELECT 1 FROM batch_accumulator_schemas s WHERE s.task_id=_task AND s.schema_id=p_schema) THEN
        IF p_schema_payload IS NULL THEN
            RETURN QUERY SELECT 'schema'::text,_task; RETURN;
        END IF;
        INSERT INTO batch_accumulator_schemas(task_id,schema_id,payload) VALUES(_task,p_schema,p_schema_payload) ON CONFLICT DO NOTHING;
    END IF;
    WITH completed AS (
        UPDATE batches SET status='completed',completed_at=now() WHERE id=p_batch RETURNING id,completed_at
    )
    INSERT INTO batch_results(batch_id,"values",accumulator_payload,accumulator_schema_id,total_eval_time_ms,completed_at)
        SELECT id,p_values,p_payload,p_schema,p_eval_ms,completed_at FROM completed;
    RETURN QUERY SELECT 'ok'::text,_task;
END $$;

-- A sampler fetches results every 50 ms anyway. While it waits for outstanding
-- results it registers here for about 250 ms at a time, and results are
-- announced only within that window. Unlogged: crash recovery empties it, and
-- a run without a row is notified on every result.
CREATE UNLOGGED TABLE run_result_waiters (
    run_id integer PRIMARY KEY REFERENCES runs (id) ON DELETE CASCADE,
    waiting_until timestamptz NOT NULL
);

-- Lease renewal rewrites last_seen every 2 s on every node; nodes has no index
-- on it, so renewals can be heap-only updates.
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
