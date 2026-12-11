-- Queue liveness and telemetry contention. Additive within model 22: tables,
-- columns and function signatures stay. Workers must still match the server
-- revision; an older worker does not answer `relevel` and stops reporting
-- telemetry once its task's series needs coarser bins.

-- Lost claims (an evaluator's lease lapsed) count apart from failed
-- evaluations (`retry_count`) and fail the batch at `max_batch_reclaims`.
ALTER TABLE batches ADD COLUMN reclaim_count integer NOT NULL DEFAULT 0;

-- Every claim and submit changes `status`, which partial indexes cover, so no
-- batch update is HOT and each index costs a write. These had no reader that a
-- remaining index doesn't serve: completed rows are read by (run_id, id) through
-- idx_batches_completed_run_id, task rows by idx_batches_task_id_id, run-wide
-- scans through idx_batches_queue_read.
DROP INDEX IF EXISTS idx_batches_completed;
DROP INDEX IF EXISTS idx_batches_run_id_id;
DROP INDEX IF EXISTS idx_batches_task_created;
DROP INDEX IF EXISTS idx_batch_results_completed_at;

-- Lease renewal must not wait for anything. CPU accounting inserted into a
-- table whose foreign key share-locked the active run_tasks row, so a renewal
-- queued behind any transaction holding that row. Renewal no longer fires the
-- accounting trigger; workers account separately, and the table cleans up
-- after deleted tasks itself.
DROP TRIGGER nodes_account_cpu_time ON nodes;
CREATE TRIGGER nodes_account_cpu_time BEFORE UPDATE OF active_run_id, active_role, capabilities, cpu_time_accounted_at
    ON nodes FOR EACH ROW EXECUTE FUNCTION account_node_cpu_time();
ALTER TABLE task_worker_cpu_time DROP CONSTRAINT task_worker_cpu_time_task_id_fkey;
CREATE FUNCTION forget_task_cpu_time() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM task_worker_cpu_time WHERE task_id=OLD.id;
    RETURN NULL;
END $$;
CREATE TRIGGER run_tasks_forget_cpu_time AFTER DELETE ON run_tasks
    FOR EACH ROW EXECUTE FUNCTION forget_task_cpu_time();
DELETE FROM task_worker_cpu_time w WHERE NOT EXISTS(SELECT 1 FROM run_tasks t WHERE t.id=w.task_id);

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
CREATE OR REPLACE FUNCTION record_task_performance(p_run integer, p_role text, p_worker text, p jsonb, p_at timestamptz)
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

-- Finished children are folded once; a reopened child is removed again.
-- Publishers no longer lock the series row, so the fold waits for them on the
-- task's advisory lock and sees every report committed before it.
CREATE OR REPLACE FUNCTION campaign_performance_state() RETURNS trigger LANGUAGE plpgsql AS $$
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

-- Matching campaign rows are locked without blocking foreign-key checks.
CREATE OR REPLACE FUNCTION campaign_performance_fold(_task bigint, _campaign bigint, _level integer, _first bigint, _last bigint, _sign double precision)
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
