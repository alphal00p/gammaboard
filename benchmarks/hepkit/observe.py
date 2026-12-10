"""CPU accounting for owned worker, service and PostgreSQL process trees."""
import json
import os
from pathlib import Path
import subprocess
import time
from benchmarks.synthetic.process_usage import WorkerObserver, process


def pin_tree(pid,cpu):
    def pin(tree):
        try:threads=list((Path('/proc')/str(tree['pid'])/'task').iterdir())
        except FileNotFoundError:return
        for thread in threads:
            try:os.sched_setaffinity(int(thread.name),[cpu])
            except ProcessLookupError:pass
        for child in tree['children']:pin(child)
    pin(process(pid))


class Observer(WorkerObserver):
    def __init__(self, session, output, checkpoint_events=False):
        super().__init__(session, output)
        self.checkpoint_events=checkpoint_events

    def sql(self, query):
        return subprocess.check_output(["psql", "-d", self.session.database_url, "-At", "-v", "ON_ERROR_STOP=1", "-c", query],text=True)

    def db(self):
        # Checkpoints no longer copy performance telemetry. Their footprint is the
        # sampler checkpoint plus plot history, which stays shared with the live
        # rows until a later publication copies it to task_plot_checkpoints.
        query = """SELECT json_build_object('wal_lsn',pg_current_wal_lsn()::text,
        'xact_commit',xact_commit,'xact_rollback',xact_rollback,'blocks_read',blks_read,
        'blocks_hit',blks_hit,'tuples_inserted',tup_inserted,'tuples_updated',tup_updated,
        'tuples_deleted',tup_deleted,'temp_bytes',temp_bytes,'read_ms',blk_read_time,
        'write_ms',blk_write_time,
        'checkpoints',(SELECT json_agg(json_build_object('run_id',r.id,'status',r.checkpoint_status,
            'state_bytes',pg_column_size(c.sampler_checkpoint),'plot_shared',c.plot_snapshot_shared,
            'plot_copy_bytes',(SELECT COALESCE(sum(pg_column_size(p.*)),0) FROM task_plot_checkpoints p WHERE p.run_id=r.id)))
            FROM runs r LEFT JOIN run_sampler_checkpoints c ON c.run_id=r.id))
        FROM pg_stat_database WHERE datname=current_database()"""
        return json.loads(self.sql(query))

    def __enter__(self):
        # Keep tiny packet-boundary records when normal recovery cleanup deletes
        # batches. Unlogged, private and identical in both arms; no per-sample trace.
        self.sql("""CREATE UNLOGGED TABLE benchmark_packets(task_id bigint,id bigint,batch_size int,status text,created_at timestamptz,claimed_at timestamptz,completed_at timestamptz);
        CREATE FUNCTION benchmark_packet_record() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN INSERT INTO benchmark_packets VALUES(OLD.task_id,OLD.id,OLD.batch_size,OLD.status,OLD.created_at,OLD.claimed_at,OLD.completed_at); RETURN NULL; END $$;
        CREATE TRIGGER benchmark_packet_record AFTER DELETE ON batches FOR EACH ROW EXECUTE FUNCTION benchmark_packet_record();""")
        if self.checkpoint_events:
            self.sql("""CREATE TABLE benchmark_checkpoint_events(at timestamptz,status jsonb);
            CREATE FUNCTION benchmark_checkpoint_record() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN INSERT INTO benchmark_checkpoint_events VALUES(clock_timestamp(),NEW.checkpoint_status); RETURN NEW; END $$;
            CREATE TRIGGER benchmark_checkpoint_record AFTER UPDATE OF checkpoint_status ON runs
            FOR EACH ROW WHEN (OLD.checkpoint_status IS DISTINCT FROM NEW.checkpoint_status)
            EXECUTE FUNCTION benchmark_checkpoint_record();""")
        self.roots = [(w.pid, "sampler" if i == 0 else "evaluator") for i, w in enumerate(self.session.workers)]
        self.roots += [(json.loads((self.session.directory / "control/status.json").read_text())["pid"], "service"),
                       (int((self.session.directory / "resources/db/postgres/postmaster.pid").read_text().splitlines()[0]), "database")]
        for pid, role in self.roots[-2:]:
            cpu = self.session.infrastructure_cpus[0 if role == "service" else 1]
            pin_tree(pid,cpu)
        self.initial = self.db()
        return super().__enter__()

    def run(self):
        with (self.output / "process-usage.jsonl").open("w", buffering=1) as stream:
            while True:
                for pid, role in self.roots:
                    try:
                        record = process(pid)
                        record.update(observed_at=time.time(), role=role)
                        stream.write(json.dumps(record) + "\n")
                    except (OSError, ValueError, IndexError):
                        pass
                if self.stop.is_set():
                    break
                self.stop.wait(self.interval)

    def __exit__(self, *args):
        super().__exit__(*args)
        (self.output / "database-counters.json").write_text(json.dumps(dict(before=self.initial, after=self.db()), indent=2)+"\n")
        result=self.sql("""SELECT COALESCE(json_agg(row_to_json(t) ORDER BY task_id,id),'[]'::json) FROM
        (SELECT * FROM benchmark_packets UNION ALL SELECT task_id,id,batch_size,status,created_at,claimed_at,completed_at FROM batches) t""")
        (self.output/'packets.json').write_text(result)
        if self.checkpoint_events:
            result=self.sql("SELECT COALESCE(json_agg(json_build_object('at',at::text,'status',status) ORDER BY at),'[]'::json) FROM benchmark_checkpoint_events")
            (self.output/'checkpoint-events.json').write_text(result)
