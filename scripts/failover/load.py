#!/usr/bin/env python3
"""Steady write load that records exactly what each client was told. `M112.0`.

Run by `scripts/failover.sh`; not meant to be run alone, though it can be:

    python3 -I scripts/failover/load.py --port 6441 --password "$TOKEN" \
        --clients 40 --rate 25 --duration 50 --out events.jsonl

Each client is one connection in its own process, paced at `--rate` operations
a second, cycling through four operations:

    a   INSERT INTO ledger, autocommit
    a   the same again
    t   BEGIN; INSERT INTO ledger; UPDATE counters; COMMIT
    r   SELECT from counters

Every attempt carries a sequence number that is never reused, so the ledger
says afterwards which attempts reached the database, and how many times. The
client never retries an attempt: a retry would be a new sequence number. That
is what makes the result checkable. `check.py` compares what the client was
told with what the database holds.

Every outcome is a line in `--out`, JSON, one per attempt or connection event:

    {"c": 3, "s": 41, "k": "t", "t0": ..., "t1": ..., "o": "ok"}
    {"c": 3, "s": 42, "k": "a", "t0": ..., "t1": ..., "o": "err",
     "code": "40001", "stage": "exec", "msg": "..."}
    {"c": 3, "ev": "drop", "t": ...}
    {"c": 3, "ev": "connect", "t0": ..., "t1": ..., "ok": false, "code": "08006"}

`o` is `ok`, `err` (an ErrorResponse; the session goes on), `lost` (the
connection broke; the client reconnects), or `pending`, written before each
attempt is sent: an attempt whose last line is `pending` was still waiting
when the run ended, and `check.py` calls it stuck.

A process per client rather than a thread: psycopg2 holds the interpreter
lock in places while it waits on a socket, so one client stuck on a proxy
that never answers stopped every other client with it, and the run measured
the client instead of the proxy. `stage` says which statement of a transaction failed, because a
transaction that failed before its COMMIT was sent cannot have committed,
whatever the error says. A COMMIT answered with the ROLLBACK tag is `err` with
code `25P02`, since that is how Postgres reports committing an aborted
transaction and it is not a commit.
"""

import argparse
import json
import sys
import multiprocessing
import os
import time

import psycopg2


def emit(out, record):
    out.write(json.dumps(record, separators=(",", ":")) + "\n")


def classify(exc, conn):
    """What the client learnt from an exception: (outcome, sqlstate, message)."""
    code = getattr(exc, "pgcode", None)
    msg = str(exc).strip().splitlines()[0][:160] if str(exc).strip() else type(exc).__name__
    broken = conn is None or conn.closed != 0
    if broken:
        return "lost", code, msg
    return "err", code, msg


class Client:
    def __init__(self, ident, args, out, stop_at):
        self.cid = ident
        self.args = args
        self.out = out
        self.stop_at = stop_at
        self.conn = None
        self.seq = ident * 10_000_000

    def connect(self):
        while time.time() < self.stop_at:
            t0 = time.time()
            try:
                conn = psycopg2.connect(
                    host=self.args.host,
                    port=self.args.port,
                    user=self.args.user,
                    password=self.args.password,
                    dbname=self.args.database,
                    connect_timeout=5,
                )
                conn.autocommit = True
                emit(self.out, {"c": self.cid, "ev": "connect", "t0": t0, "t1": time.time(), "ok": True})
                self.conn = conn
                return True
            except psycopg2.Error as exc:
                code = getattr(exc, "pgcode", None)
                msg = str(exc).strip().splitlines()[0][:160] if str(exc).strip() else ""
                emit(self.out, {"c": self.cid, "ev": "connect", "t0": t0, "t1": time.time(),
                                "ok": False, "code": code, "msg": msg})
                time.sleep(0.1)
        return False

    def op(self, kind):
        self.seq += 1
        seq = self.seq
        record = {"c": self.cid, "s": seq, "k": kind, "t0": time.time()}
        emit(self.out, dict(record, o="pending"))
        stage = "exec"
        try:
            cur = self.conn.cursor()
            if kind == "a":
                cur.execute("INSERT INTO ledger (client, seq, kind) VALUES (%s, %s, 'a')", (self.cid, seq))
            elif kind == "r":
                cur.execute("SELECT n FROM counters WHERE client = %s", (self.cid,))
                cur.fetchall()
            else:
                stage = "begin"
                cur.execute("BEGIN")
                stage = "insert"
                cur.execute("INSERT INTO ledger (client, seq, kind) VALUES (%s, %s, 't')", (self.cid, seq))
                stage = "update"
                cur.execute("UPDATE counters SET n = n + 1 WHERE client = %s", (self.cid,))
                stage = "commit"
                cur.execute("COMMIT")
                if cur.statusmessage != "COMMIT":
                    record.update(o="err", code="25P02", stage=stage, msg="COMMIT answered " + str(cur.statusmessage))
            record.setdefault("o", "ok")
        except psycopg2.Error as exc:
            outcome, code, msg = classify(exc, self.conn)
            record.update(o=outcome, code=code, stage=stage, msg=msg)
            # The answer is logged before the ROLLBACK below, which can hang
            # on a dead upstream: logged after, a client told its transaction
            # failed at the INSERT would read as stuck, and its row would go
            # unchecked.
            record["t1"] = time.time()
            emit(self.out, record)
            if outcome == "err" and kind == "t":
                # Leave the transaction, as an application would. A session the
                # proxy put in the aborted state needs exactly this.
                try:
                    self.conn.cursor().execute("ROLLBACK")
                except psycopg2.Error:
                    pass
        else:
            record["t1"] = time.time()
            emit(self.out, record)
        if record["o"] == "lost" or (self.conn is not None and self.conn.closed != 0):
            emit(self.out, {"c": self.cid, "ev": "drop", "t": time.time()})
            try:
                self.conn.close()
            except Exception:  # noqa: BLE001 - closing a broken connection
                pass
            self.conn = None

    def run(self):
        cycle = ("a", "a", "t", "r")
        interval = 1.0 / self.args.rate
        # Spread the clients' first operations over one interval.
        next_at = time.time() + interval * self.cid / max(1, self.args.clients)
        i = 0
        while time.time() < self.stop_at:
            if self.conn is None and not self.connect():
                return
            now = time.time()
            if next_at > now:
                time.sleep(next_at - now)
            next_at = max(next_at + interval, time.time())
            self.op(cycle[i % len(cycle)])
            i += 1


def client_main(ident, args, path, stop_at):
    with open(path, "w", buffering=1) as out:
        Client(ident, args, out, stop_at).run()


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--user", default="acme_app")
    p.add_argument("--password", default="")
    p.add_argument("--database", default="tenant_acme")
    p.add_argument("--clients", type=int, default=40)
    p.add_argument("--rate", type=float, default=25.0)
    p.add_argument("--duration", type=float, default=50.0)
    p.add_argument("--grace", type=float, default=5.0,
                   help="how long past the end an operation may still finish before it counts as stuck")
    p.add_argument("--out", required=True)
    args = p.parse_args()

    start = time.time()
    stop_at = start + args.duration
    paths = [f"{args.out}.{i + 1}" for i in range(args.clients)]
    procs = [multiprocessing.Process(target=client_main, args=(i + 1, args, paths[i], stop_at), daemon=True)
             for i in range(args.clients)]
    for proc in procs:
        proc.start()
    for proc in procs:
        proc.join(timeout=max(0.0, stop_at + args.grace - time.time()))
    end = time.time()
    for proc in procs:
        if proc.is_alive():
            proc.kill()
    for proc in procs:
        proc.join()
    with open(args.out, "w") as out:
        emit(out, {"ev": "start", "t": start, "stop": stop_at})
        for path in paths:
            try:
                with open(path) as f:
                    out.write(f.read())
                os.remove(path)
            except FileNotFoundError:
                pass
        emit(out, {"ev": "end", "t": end})


if __name__ == "__main__":
    multiprocessing.set_start_method("fork")
    main()
