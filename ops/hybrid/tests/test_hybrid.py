"""Exercise launch and cleanup without a database, SSH account or Slurm allocation."""

import argparse
import importlib.util
import json
import os
from pathlib import Path
import shlex
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import MagicMock, patch


ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("hybrid_ssh", ROOT / "ssh.py")
ssh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ssh)


class WorkerTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="hybrid tests ")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.calls = self.root / "calls.jsonl"
        fake = self.bin / "apptainer"
        fake.write_text(f"#!{sys.executable}\n" + '''
import json, os, subprocess, sys, time
args=sys.argv[1:]
record={"args":args,"pid":os.getpid(),"inherited_bind":os.environ.get("APPTAINER_BIND"),
        "gpu_visibility":os.environ.get("APPTAINERENV_CUDA_VISIBLE_DEVICES")}
with open(os.environ['CALLS'],'a') as stream: stream.write(json.dumps(record)+'\\n')
if 'python3' in args:
    index=args.index('python3')
    instance=next(a.removesuffix(':/gb-instance.toml:ro') for a in args if a.endswith(':/gb-instance.toml:ro'))
    os.execv(sys.executable,[sys.executable,'-',instance,*args[index+3:]])
elif 'gb' in args:
    print(json.dumps(dict(reachable=os.environ.get('UNREACHABLE')!='1',model_version=8)))
elif 'gammaboard' in args:
    name=args[args.index('--name')+1]
    if os.environ.get('FAIL_WORKER')=='1':
        if name.endswith('-2'):
            time.sleep(.2)
            sys.exit(17)
        time.sleep(60)
    else:
        time.sleep(.1 * int(name.rsplit('-',1)[1]))
else:
    print(json.dumps(record))
''')
        fake.chmod(0o755)
        self.image = self.root / "board.sif"
        self.image.touch()
        self.resources = self.root / "resources"
        self.resources.mkdir()
        self.env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}",
                        CALLS=str(self.calls), SLURM_JOB_ID="501", SLURM_ARRAY_JOB_ID="500",
                        SLURM_ARRAY_TASK_ID="1", SLURM_CPUS_PER_TASK="2",
                        SLURM_SUBMIT_DIR=str(ROOT.parents[1]))
        for key in list(self.env):
            if key.startswith('HYBRID_'):
                del self.env[key]

    def command(self, transport="tcp", role="evaluator", count=2):
        return ["bash", str(ROOT / "workers.sbatch"), transport, role,
                str(self.root / "fleet"), str(ROOT / f"worker.{transport}.toml"),
                str(self.image), str(self.resources), str(count)]

    def read_calls(self):
        return [json.loads(line) for line in self.calls.read_text().splitlines()]

    def test_tcp_launches_unique_workers_with_resources(self):
        result = subprocess.run(self.command(), env=self.env, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.read_calls()
        workers = [c['args'] for c in calls if 'gammaboard' in c['args']]
        self.assertEqual(len(workers), 2)
        self.assertEqual(len({c[c.index('--name')+1] for c in workers}), 2)
        for args in workers:
            self.assertIn('cluster_evaluator=1', args)
            self.assertIn('cpus=1', args)
            self.assertNotIn('/gb-db', ' '.join(args))
        runtime = self.root / 'fleet/500/1'
        self.assertTrue((runtime/'done').exists())
        self.assertEqual(json.loads((runtime/'ready.json').read_text())['allocation'], '500_1')

    def test_unreachable_database_does_not_launch_workers(self):
        result = subprocess.run(self.command(), env=dict(self.env, UNREACHABLE='1'),
                                capture_output=True, text=True, timeout=10)
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(all('gammaboard' not in c['args'] for c in self.read_calls()))

    def test_failed_worker_terminates_siblings(self):
        result = subprocess.run(self.command(), env=dict(self.env, FAIL_WORKER='1'),
                                capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 17, result.stderr)
        for call in self.read_calls():
            if 'gammaboard' in call['args']:
                with self.assertRaises(ProcessLookupError):
                    os.kill(call['pid'], 0)

    def test_ssh_waits_for_its_private_socket_and_cleans_it(self):
        process = subprocess.Popen(self.command('ssh'), env=self.env,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(lambda: process.poll() is None and process.kill())
        ready = self.root / 'fleet/500/1/ready.json'
        deadline = time.monotonic()+10
        while not ready.exists() and time.monotonic()<deadline and process.poll() is None:
            time.sleep(.02)
        self.assertTrue(ready.exists())
        record = json.loads(ready.read_text())
        path = Path(record['socket'])
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(path))
            stdout, stderr = process.communicate(timeout=10)
        self.assertEqual(process.returncode, 0, stderr)
        self.assertFalse(path.parent.exists())
        self.assertTrue(any('/gb-db' in ' '.join(c['args']) for c in self.read_calls()))

    def test_remote_sampler_provider_mounts_and_gpu(self):
        storage = self.root / 'provider state'
        storage.mkdir()
        env = dict(self.env, HYBRID_SAMPLER_IMAGE=str(self.image),
                   HYBRID_SAMPLER_STATE=str(storage), HYBRID_GPU='1', CUDA_VISIBLE_DEVICES='1,3')
        result = subprocess.run(self.command(role='sampler',count=1), env=env,
                                capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stderr)
        args = next(c['args'] for c in self.read_calls() if 'gammaboard' in c['args'])
        self.assertIn('cluster_sampler=1', args)
        self.assertIn('cpus=2', args)
        self.assertIn('--nv', args)
        self.assertIn(f'{storage}:{storage}', args)
        self.assertEqual(self.read_calls()[-1]['gpu_visibility'], '1,3')
        result = subprocess.run(['bash', str(ROOT/'process-sampler.sh'), 'my-sampler', '--flag'],
            env=dict(env, APPTAINER_BIND='unwanted', APPTAINER_BINDPATH='unwanted'),
            capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stderr)
        call = json.loads(result.stdout)
        self.assertIsNone(call['inherited_bind'])
        self.assertEqual(call['gpu_visibility'], '1,3')
        self.assertIn(f'{storage}:/checkpoints', call['args'])
        self.assertEqual(call['args'][-2:], ['my-sampler','--flag'])


class ForwardTests(unittest.TestCase):
    def test_local_forward_quotes_remote_paths_and_cleans_only_its_socket(self):
        with tempfile.TemporaryDirectory() as directory, socket.socket(socket.AF_UNIX) as database:
            path = Path(directory)/'database socket'
            database.bind(str(path))
            args = argparse.Namespace(database_socket=path, login='user@login',
                remote_script='/repo with spaces/ssh.py', fleet=Path('/shared/fleet with spaces'),
                jobs=['500','600'], identity='/home/user/key', control_path=None)
            process = MagicMock()
            process.wait.return_value = 0
            with patch.object(ssh.subprocess, 'check_output', return_value='/tmp/gb-hybrid.testStart\n'), \
                 patch.object(ssh.subprocess, 'Popen', return_value=process) as popen, \
                 patch.object(ssh.subprocess, 'run') as cleanup:
                ssh.start(args)
            command = popen.call_args.args[0]
            self.assertIn(f'/tmp/gb-hybrid.testStart/pg.sock:{path}', command)
            remote = shlex.split(command[-1])
            self.assertEqual(remote[:3], ['python3',args.remote_script,'relay'])
            self.assertIn(str(args.fleet),remote)
            process.stdin.close.assert_called_once()
            self.assertIn('/tmp/gb-hybrid.testStart/pg.sock',cleanup.call_args.args[0][-1])
            self.assertTrue(path.exists())

    def test_existing_login_master_cancels_its_forward_after_relay_failure(self):
        with tempfile.TemporaryDirectory() as directory, socket.socket(socket.AF_UNIX) as database:
            path = Path(directory) / 'db.sock'
            database.bind(str(path))
            args = argparse.Namespace(database_socket=path, login='user@cluster', identity=None,
                control_path=Path(directory) / 'master', remote_script='/repo/ssh.py',
                fleet=Path('/shared/fleet'), jobs=['502'])
            process = MagicMock()
            process.wait.return_value = 2
            with patch.object(ssh.subprocess, 'check_output', return_value='/tmp/gb-hybrid.private\n'), \
                 patch.object(ssh.subprocess, 'Popen', return_value=process) as relay, \
                 patch.object(ssh.subprocess, 'run') as run, self.assertRaises(RuntimeError):
                ssh.start(args)
            controls = [call.args[0] for call in run.call_args_list if '-O' in call.args[0]]
            self.assertEqual([cmd[cmd.index('-O') + 1] for cmd in controls], ['check', 'forward', 'cancel'])
            self.assertEqual(controls[1][-3:], controls[2][-3:])
            self.assertNotIn('-R', relay.call_args.args[0])
            self.assertTrue(all(cmd[cmd.index('-S') + 1] == str(args.control_path) for cmd in controls))

    def test_staggered_allocations_get_separate_forwards_and_are_reaped(self):
        with tempfile.TemporaryDirectory() as directory:
            fleet = Path(directory)
            for index in (0,1):
                path = fleet / '500' / str(index)
                path.mkdir(parents=True)
                (path/'ready.json').write_text(json.dumps(dict(transport='ssh',
                    allocation=f'500_{index}', node='bnode001', socket=f'/tmp/gb-hybrid.job{index}/.s.PGSQL.5405')))
            selector = MagicMock()
            selector.select.return_value = []
            processes = [MagicMock(), MagicMock()]
            for process in processes:
                process.poll.return_value = None
            args = argparse.Namespace(fleet=fleet,jobs=['500'],identity='/key',login_socket='/tmp/login/pg.sock')
            with patch.object(ssh,'active_allocations',side_effect=[{'500_0'},{'500_0','500_1'},set()]), \
                 patch.object(ssh.selectors,'DefaultSelector',return_value=selector), \
                 patch.object(ssh.subprocess,'run') as run, \
                 patch.object(ssh.subprocess,'Popen',side_effect=processes) as popen:
                ssh.relay(args)
            self.assertEqual(popen.call_count,2)
            for index, call in enumerate(popen.call_args_list):
                command=call.args[0]
                self.assertIn(f'/tmp/gb-hybrid.job{index}/.s.PGSQL.5405:/tmp/login/pg.sock',command)
                self.assertIn('/key',command)
            for process in processes:
                process.terminate.assert_called_once()
                process.wait.assert_called_once()

    def test_completed_record_is_not_forwarded_and_invalid_paths_are_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            fleet=Path(directory); entry=fleet/'500/0';entry.mkdir(parents=True)
            path=entry/'ready.json'
            path.write_text(json.dumps(dict(transport='ssh',allocation='500_0',node='bnode001',socket='/tmp/not-owned')))
            with self.assertRaises(ValueError): ssh.records(fleet,['500'],{'500_0'})
            (entry/'done').touch()
            self.assertEqual(ssh.records(fleet,['500'],{'500_0'}),{})


if __name__ == '__main__':
    unittest.main()
