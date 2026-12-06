-- Parent resources are rebuildable reductions of authoritative child data.
CREATE TABLE campaign_resource_settings (
    task_id bigint PRIMARY KEY REFERENCES run_tasks(id) ON DELETE CASCADE,
    run_id integer NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    measurement jsonb NOT NULL,
    defined_children integer NOT NULL
);
CREATE TABLE campaign_resource_definitions (
    task_id bigint NOT NULL REFERENCES run_tasks(id) ON DELETE CASCADE,
    label text NOT NULL,
    coefficient double precision NOT NULL,
    PRIMARY KEY(task_id,label)
);
CREATE SEQUENCE campaign_resource_change;
CREATE TABLE campaign_resource_dirty (
    task_id bigint NOT NULL REFERENCES run_tasks(id) ON DELETE CASCADE,
    kind text NOT NULL,
    source text NOT NULL,
    child_run_id integer NOT NULL,
    revision bigint NOT NULL DEFAULT nextval('campaign_resource_change'),
    PRIMARY KEY(task_id,kind,source)
);
CREATE TABLE campaign_resource_nodes (
    task_id bigint NOT NULL REFERENCES run_tasks(id) ON DELETE CASCADE,
    kind text NOT NULL,
    level smallint NOT NULL,
    bucket bigint NOT NULL,
    payload jsonb NOT NULL,
    PRIMARY KEY(task_id,kind,level,bucket)
);
CREATE TABLE campaign_resource_heads (
    task_id bigint NOT NULL REFERENCES run_tasks(id) ON DELETE CASCADE,
    kind text NOT NULL,
    version integer NOT NULL,
    revision uuid NOT NULL DEFAULT gen_random_uuid(),
    PRIMARY KEY(task_id,kind)
);
CREATE INDEX campaign_children_resource ON runs(parent_task_id,id) WHERE spawn_kind='integration_campaign';
ALTER TABLE task_performance_workers ADD COLUMN campaign_task_id bigint REFERENCES run_tasks(id) ON DELETE SET NULL;
UPDATE task_performance_workers w SET campaign_task_id=r.parent_task_id FROM runs r WHERE r.id=w.run_id AND r.spawn_kind='integration_campaign';
CREATE INDEX campaign_performance_recent ON task_performance_workers(campaign_task_id,last_at) INCLUDE(task_id,run_id,role,worker_id,first_at,revision);

CREATE FUNCTION campaign_resource_changed(parent bigint, child integer, resource text, publisher text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF parent IS NOT NULL THEN
        INSERT INTO campaign_resource_dirty(task_id,kind,source,child_run_id)
        SELECT parent,resource,publisher,child WHERE EXISTS(SELECT 1 FROM run_tasks WHERE id=parent)
        ON CONFLICT(task_id,kind,source) DO UPDATE SET revision=nextval('campaign_resource_change'),child_run_id=EXCLUDED.child_run_id;
    END IF;
END $$;
CREATE FUNCTION campaign_child_changed(child integer, resource text, publisher text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE parent bigint;
BEGIN
    SELECT parent_task_id INTO parent FROM runs WHERE id=child AND spawn_kind='integration_campaign';
    PERFORM campaign_resource_changed(parent,child,resource,publisher);
END $$;
CREATE FUNCTION campaign_resource_run_change() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE child integer; parent bigint; resource text;
BEGIN
    IF TG_OP<>'INSERT' AND OLD.spawn_kind='integration_campaign' THEN
        FOREACH resource IN ARRAY ARRAY['result','diagnostics','performance'] LOOP
            PERFORM campaign_resource_changed(OLD.parent_task_id,OLD.id,resource,'run:'||OLD.id);
        END LOOP;
    END IF;
    IF TG_OP<>'DELETE' AND NEW.spawn_kind='integration_campaign' THEN
        FOREACH resource IN ARRAY ARRAY['result','diagnostics','performance'] LOOP
            PERFORM campaign_resource_changed(NEW.parent_task_id,NEW.id,resource,'run:'||NEW.id);
        END LOOP;
    END IF;
    IF TG_OP='UPDATE' AND (OLD.parent_task_id,OLD.spawn_kind) IS DISTINCT FROM (NEW.parent_task_id,NEW.spawn_kind) THEN
        UPDATE task_performance_workers SET campaign_task_id=CASE WHEN NEW.spawn_kind='integration_campaign' THEN NEW.parent_task_id END WHERE run_id=NEW.id;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER campaign_resource_run_insert AFTER INSERT OR DELETE ON runs FOR EACH ROW EXECUTE FUNCTION campaign_resource_run_change();
CREATE TRIGGER campaign_resource_run_update AFTER UPDATE OF current_observable, nr_completed_samples, parent_task_id, spawn_kind, spawn_label, point_spec, integration_params ON runs FOR EACH ROW EXECUTE FUNCTION campaign_resource_run_change();

CREATE FUNCTION campaign_resource_task_change() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE rowdata record; resource text; child record;
BEGIN
    IF TG_OP='DELETE' THEN rowdata:=OLD; ELSE rowdata:=NEW; END IF;
    FOREACH resource IN ARRAY ARRAY['result','diagnostics','performance'] LOOP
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
CREATE TRIGGER campaign_resource_task_insert AFTER INSERT OR DELETE ON run_tasks FOR EACH ROW EXECUTE FUNCTION campaign_resource_task_change();
CREATE TRIGGER campaign_resource_task_update AFTER UPDATE OF task,state,measurement_output,nr_completed_samples,cpu_seconds,performance_generation ON run_tasks FOR EACH ROW EXECUTE FUNCTION campaign_resource_task_change();

CREATE FUNCTION campaign_resource_snapshot_change() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE child integer; resource text;
BEGIN
    IF TG_OP='DELETE' THEN child:=OLD.run_id; ELSE child:=NEW.run_id; END IF;
    FOREACH resource IN ARRAY ARRAY['result','diagnostics'] LOOP
        PERFORM campaign_child_changed(child,resource,'snapshot:'||child);
    END LOOP;
    RETURN NULL;
END $$;
CREATE TRIGGER campaign_resource_output AFTER INSERT OR UPDATE OR DELETE ON persisted_observable_snapshots FOR EACH ROW EXECUTE FUNCTION campaign_resource_snapshot_change();
CREATE TRIGGER campaign_resource_stage AFTER INSERT OR UPDATE OR DELETE ON run_stage_snapshots FOR EACH ROW EXECUTE FUNCTION campaign_resource_snapshot_change();

CREATE FUNCTION campaign_performance_owner() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    SELECT CASE WHEN spawn_kind='integration_campaign' THEN parent_task_id END INTO NEW.campaign_task_id FROM runs WHERE id=NEW.run_id;
    RETURN NEW;
END $$;
CREATE TRIGGER campaign_performance_owner BEFORE INSERT ON task_performance_workers FOR EACH ROW EXECUTE FUNCTION campaign_performance_owner();
CREATE FUNCTION campaign_performance_change() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE rowdata record;
BEGIN
    IF TG_OP='DELETE' THEN rowdata:=OLD; ELSE rowdata:=NEW; END IF;
    PERFORM campaign_resource_changed(rowdata.campaign_task_id,rowdata.run_id,'performance','worker:'||rowdata.task_id||':'||rowdata.role||':'||rowdata.worker_id);
    IF rowdata.role='sampler_aggregator' THEN
        PERFORM campaign_resource_changed(rowdata.campaign_task_id,rowdata.run_id,'result','worker:'||rowdata.task_id||':'||rowdata.worker_id);
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER campaign_performance_change AFTER INSERT OR UPDATE OR DELETE ON task_performance_workers FOR EACH ROW EXECUTE FUNCTION campaign_performance_change();
CREATE FUNCTION campaign_cpu_change() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE rowdata record; child integer;
BEGIN
    IF TG_OP='DELETE' THEN rowdata:=OLD; ELSE rowdata:=NEW; END IF;
    SELECT run_id INTO child FROM run_tasks WHERE id=rowdata.task_id;
    PERFORM campaign_child_changed(child,'performance','cpu:'||rowdata.task_id||':'||rowdata.node_uuid);
    RETURN NULL;
END $$;
CREATE TRIGGER campaign_cpu_change AFTER INSERT OR UPDATE OR DELETE ON task_worker_cpu_time FOR EACH ROW EXECUTE FUNCTION campaign_cpu_change();

INSERT INTO campaign_resource_settings SELECT id,run_id,COALESCE(task->'measurement','{}'),COALESCE(jsonb_array_length(task->'children'),0) FROM run_tasks WHERE task->>'kind'='integration_campaign';
INSERT INTO campaign_resource_definitions SELECT t.id,c->>'name',COALESCE((c->>'coefficient')::double precision,1.) FROM run_tasks t CROSS JOIN LATERAL jsonb_array_elements(t.task->'children') c WHERE t.task->>'kind'='integration_campaign';
UPDATE gammaboard_compatibility SET model_version=14 WHERE singleton=true;
