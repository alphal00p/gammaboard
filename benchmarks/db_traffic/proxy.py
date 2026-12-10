#!/usr/bin/env python3
"""Byte-counting PostgreSQL proxy.

Forwards connections from 127.0.0.1:LISTEN to HOST:PORT and attributes every
wire-protocol byte, per direction, to the SQL statement that caused it (extended
and simple query protocol). Rewrites OUT (JSON) every second and on exit.
Plain TCP only: clients must use sslmode=disable.
"""

import argparse
import asyncio
import collections
import json
import os
import signal
import struct
import time

stats = collections.defaultdict(lambda: dict(c2s=0, s2c=0, executes=0, rows=0))
totals = dict(c2s=0, s2c=0, connections=0)
types = dict(c2s=collections.Counter(), s2c=collections.Counter())
started = time.monotonic()


def add(sql, direction, kind, size):
    entry = stats[" ".join(sql.split())[:2000] if sql else "<none>"]
    entry[direction] += size
    totals[direction] += size
    types[direction][kind] += size
    return entry


def cstr(data):
    return data.split(b"\0", 1)[0]


async def frame(reader):
    head = await reader.readexactly(4)
    return head, await reader.readexactly(struct.unpack("!i", head)[0] - 4)


class Connection:
    def __init__(self):
        self.statements, self.portals = {}, {}
        self.pending = collections.deque()  # (client kind, sql) awaiting a reply
        self.last = None


async def client(reader, writer, conn):
    head, body = await frame(reader)  # the untyped startup message
    if struct.unpack("!i", body[:4])[0] in (80877103, 80877104):
        raise ConnectionError("SSL/GSS request; connect with sslmode=disable")
    writer.write(head + body)
    await writer.drain()
    add("<startup>", "c2s", "startup", len(head) + len(body))
    while True:
        t = await reader.readexactly(1)
        head, body = await frame(reader)
        writer.write(t + head + body)
        kind, sql = t.decode("latin1"), conn.last
        if kind == "P":
            name, rest = body.split(b"\0", 1)
            sql = conn.statements[name] = cstr(rest).decode("utf8", "replace")
        elif kind == "B":
            portal, rest = body.split(b"\0", 1)
            sql = conn.portals[portal] = conn.statements.get(cstr(rest), "<unknown>")
        elif kind in "DC":  # describe or close a statement (S) or portal (P)
            table = conn.statements if body[:1] == b"S" else conn.portals
            sql = table.get(cstr(body[1:]), "<unknown>")
        elif kind == "E":
            sql = conn.portals.get(cstr(body), "<unknown>")
        elif kind == "Q":
            sql = cstr(body).decode("utf8", "replace")
        elif kind not in "SH":
            sql = f"<client {kind}>"
        if kind in "PBDECSQ":
            conn.pending.append((kind, sql))
        if kind in "PBDEQ":
            conn.last = sql
        entry = add(sql, "c2s", kind, len(body) + 5)
        entry["executes"] += kind in "EQ"
        if kind == "X":
            return
        await writer.drain()


async def server(reader, writer, conn):
    names = {"S": "<parameter status>", "A": "<notification>", "N": "<notice>"}
    while True:
        t = await reader.readexactly(1)
        head, body = await frame(reader)
        writer.write(t + head + body)
        kind = t.decode("latin1")
        front, sql = conn.pending[0] if conn.pending else (None, None)
        if kind in "RKv" or (kind == "S" and front is None):
            sql = "<startup>"
        elif kind in names:
            sql = names[kind]
        elif kind == "E":  # an error skips the rest of the batch
            while conn.pending and conn.pending[0][0] not in "SQ":
                conn.pending.popleft()
        elif (
            kind in "123Z"
            or (kind in "Tn" and front == "D")
            or (kind in "CIs" and front == "E")
        ):
            if conn.pending:
                conn.pending.popleft()
            sql = sql or "<ready>"
        entry = add(sql, "s2c", kind, len(body) + 5)
        entry["rows"] += kind == "D"
        await writer.drain()


async def handle(args, client_reader, client_writer):
    totals["connections"] += 1
    try:
        upstream = await asyncio.open_connection(args.host, args.port)
    except OSError:
        client_writer.close()
        return
    conn = Connection()
    tasks = [
        asyncio.create_task(client(client_reader, upstream[1], conn)),
        asyncio.create_task(server(upstream[0], client_writer, conn)),
    ]
    try:
        await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
    finally:
        for task in tasks:
            task.cancel()
        for writer in (client_writer, upstream[1]):
            writer.close()


def dump(path):
    data = dict(
        seconds=time.monotonic() - started,
        totals=dict(totals, **{k + "_types": dict(v) for k, v in types.items()}),
        statements=dict(
            sorted(stats.items(), key=lambda kv: -kv[1]["c2s"] - kv[1]["s2c"])
        ),
    )
    with open(path + ".tmp", "w") as out:
        json.dump(data, out, indent=1)
    os.replace(path + ".tmp", path)


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("listen", type=int)
    parser.add_argument("host")
    parser.add_argument("port", type=int)
    parser.add_argument("out")
    args = parser.parse_args()
    listener = await asyncio.start_server(
        lambda r, w: handle(args, r, w), "127.0.0.1", args.listen
    )
    stop = asyncio.Event()
    for sig in (signal.SIGTERM, signal.SIGINT):
        asyncio.get_running_loop().add_signal_handler(sig, stop.set)
    async with listener:
        while not stop.is_set():
            dump(args.out)
            try:
                await asyncio.wait_for(stop.wait(), 1)
            except TimeoutError:
                pass
    dump(args.out)


if __name__ == "__main__":
    asyncio.run(main())
