#!/usr/bin/env python3
"""Keep private database forwards alive for existing Slurm worker jobs."""

import argparse
import fcntl
import json
import os
from pathlib import Path
import re
import selectors
import shlex
import signal
import subprocess
import sys


SSH = ['ssh', '-T', '-o', 'StrictHostKeyChecking=yes',
       '-o', 'ExitOnForwardFailure=yes', '-o', 'ServerAliveInterval=20',
       '-o', 'ServerAliveCountMax=3']


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def active_allocations(jobs):
    result = subprocess.run(['squeue', '-h', '-r', '--jobs', ','.join(jobs), '-o', '%i'],
                            capture_output=True, text=True)
    if result.returncode and 'Invalid job id' not in result.stderr:
        raise RuntimeError(result.stderr.strip())
    return set(result.stdout.split())


def records(fleet, jobs, active):
    selected = {}
    for job in jobs:
        for path in (fleet / job).glob('*/ready.json'):
            record = json.loads(path.read_text())
            allocation = record['allocation']
            if allocation not in active or path.with_name('done').exists():
                continue
            if record['transport'] != 'ssh':
                raise ValueError(f'{allocation} is not an SSH worker job')
            if not re.fullmatch(r'[a-zA-Z0-9][a-zA-Z0-9_.-]*', record['node']):
                raise ValueError('Invalid compute hostname')
            if not re.fullmatch(r'/tmp/gb-hybrid\.[a-zA-Z0-9]+/\.s\.PGSQL\.[0-9]+', record['socket']):
                raise ValueError('Invalid compute socket path')
            selected[allocation] = record
    return selected


def relay(args):
    """Runs on the login host; stdin EOF means the local forward has gone away."""
    locks, forwards = [], {}
    selector = selectors.DefaultSelector()
    selector.register(sys.stdin, selectors.EVENT_READ)
    compute_ssh = SSH + ['-S', 'none', '-o', 'BatchMode=yes']
    if args.identity:
        compute_ssh += ['-i', args.identity]
    try:
        for job in sorted(args.jobs):
            directory = args.fleet / job
            directory.mkdir(parents=True, exist_ok=True)
            lock = (directory / '.ssh-relay.lock').open('a')
            locks.append(lock)
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        while True:
            active = active_allocations(args.jobs)
            if not active:
                break
            desired = records(args.fleet, args.jobs, active)
            for allocation in list(forwards):
                process = forwards[allocation]
                if allocation not in desired:
                    stop(forwards.pop(allocation))
                elif process.poll() is not None:
                    raise RuntimeError(f'SSH forward for {allocation} exited; restart this helper')
            for allocation, record in desired.items():
                if allocation in forwards:
                    continue
                # The per-job lock excludes another relay. Clear only this job's stale socket.
                subprocess.run(compute_ssh + [record['node'],
                    shlex.join(['rm', '-f', '--', record['socket']])], check=True, stdin=subprocess.DEVNULL)
                process = subprocess.Popen(compute_ssh + ['-N', '-R',
                    f"{record['socket']}:{args.login_socket}", record['node']],
                    stdin=subprocess.DEVNULL)
                forwards[allocation] = process
                print(f"Forwarding database to {allocation} on {record['node']}", flush=True)
            if selector.select(timeout=2) and not os.read(sys.stdin.fileno(), 4096):
                break
    finally:
        for process in forwards.values():
            stop(process)
        for lock in locks:
            lock.close()
        selector.close()


def start(args):
    if not args.database_socket.is_socket():
        raise ValueError(f'Not a PostgreSQL socket: {args.database_socket}')
    login_ssh = SSH + ['-S', str(args.control_path or 'none')]
    if args.control_path:
        login_ssh.extend(['-o', 'BatchMode=yes'])
        subprocess.run(login_ssh + ['-O', 'check', args.login], check=True)
    created = subprocess.check_output(login_ssh + [args.login,
        'umask 077; mktemp -d /tmp/gb-hybrid.XXXXXXXX'], text=True).strip()
    if not re.fullmatch(r'/tmp/gb-hybrid\.[a-zA-Z0-9]+', created):
        raise ValueError(f'Unexpected login socket directory: {created!r}')
    login_socket = created + '/pg.sock'
    command = ['python3', args.remote_script, 'relay', '--fleet', str(args.fleet),
               '--jobs', *args.jobs, '--login-socket', login_socket]
    if args.identity:
        command += ['--identity', args.identity]
    process = None
    forwarding = ['-R', f'{login_socket}:{args.database_socket}']
    master_forward = False
    try:
        if args.control_path:
            subprocess.run(login_ssh + ['-O', 'forward', *forwarding, args.login], check=True)
            master_forward = True
        process = subprocess.Popen(login_ssh + ([] if master_forward else forwarding) +
            [args.login, shlex.join(command)], stdin=subprocess.PIPE)
        result = process.wait()
        if result:
            raise RuntimeError(f'SSH relay exited with status {result}')
    finally:
        if process is not None:
            if process.stdin:
                process.stdin.close()  # Relay tears down its forwards when it sees EOF.
            try:
                process.wait(timeout=20)
            except subprocess.TimeoutExpired:
                stop(process)
        # Remove only the directory created by this invocation, after its connection closed.
        if master_forward:
            subprocess.run(login_ssh + ['-O', 'cancel', *forwarding, args.login], timeout=15, check=False)
        subprocess.run(login_ssh + ['-o', 'BatchMode=yes', args.login,
            shlex.join(['rm', '-f', '--', login_socket]) + '; ' + shlex.join(['rmdir', '--', created])],
            timeout=15, check=False)


def interrupted(*_):
    raise KeyboardInterrupt()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    local = commands.add_parser('start', help='Run on the database host until the jobs finish')
    local.add_argument('--login', required=True, help='USER@LOGIN or an SSH host alias')
    local.add_argument('--control-path', type=Path, help='Existing private OpenSSH control socket for the local-to-login connection')
    local.add_argument('--database-socket', required=True, type=Path)
    local.add_argument('--remote-script', required=True, help='Absolute path to this script on the login host')
    remote = commands.add_parser('relay', help=argparse.SUPPRESS)
    remote.add_argument('--login-socket', required=True)
    for command in (local, remote):
        command.add_argument('--fleet', required=True, type=Path, help='Shared cluster directory passed to workers.sbatch')
        command.add_argument('--jobs', required=True, nargs='+', help='Slurm job or array IDs')
        command.add_argument('--identity', help='Compute-node SSH key path on the login host')
    args = parser.parse_args()
    if any(not re.fullmatch(r'[0-9]+', job) for job in args.jobs):
        parser.error('Use numeric job/array IDs')
    if not args.fleet.is_absolute():
        parser.error('--fleet must be an absolute cluster path')
    os.umask(0o077)
    signal.signal(signal.SIGTERM, interrupted)
    try:
        (start if args.command == 'start' else relay)(args)
    except KeyboardInterrupt:
        raise SystemExit(130)
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        parser.exit(1, f'{error}\n')


if __name__ == '__main__':
    main()
