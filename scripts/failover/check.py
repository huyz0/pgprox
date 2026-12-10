#!/usr/bin/env python3
"""Compares what `load.py`'s clients were told with what the database holds. `M112.0`.

    python3 -I scripts/failover/check.py --events events.jsonl --event-at 1765339200.5 \
        --host /path/to/socket --port 5442 --label pgprox/failover

Prints one JSON object. The correctness verdicts, per write attempt:

    told committed, row present once       fine
    told committed, row missing            lost        (a lie)
    told failed before COMMIT was sent,
      or an error that proves rollback,
      row present                          phantom     (a lie)
    any attempt, row present twice         duplicate   (a replay)
    outcome unknown (08xxx, 57Pxx, a lost
      connection, still waiting at the end) counted, either way is honest

and per client, the counter the transactions increment must equal the number
of transaction rows: anything else is a transaction that committed in part.

An error is taken as proof of rollback unless its class is 08 (connection) or
57 (operator intervention, `57014` included), or it came with no SQLSTATE at
all, whether or not the connection closed after it. `57P01` is
not proof: a backend can be terminated after its commit record is written and
before the client hears. ADR 0034 says the same.

The availability figures, relative to `--event-at`, the moment the fault was
injected:

    failed     attempts not answered ok, any kind, by SQLSTATE
    drops      client connections that broke and had to be reopened
    recover_s  from the fault to the end of the last failed attempt
    gap_s      the longest stretch with no write completing, from two
               seconds before the fault to the end of the run
    max_held_s the slowest successful write that started after the fault:
               how long a held request waited and still succeeded
"""

import argparse
import collections
import json

import psycopg2

AMBIGUOUS_CLASSES = ("08", "57")


def ambiguous(record):
    """Whether the client was left not knowing if the attempt committed.

    A connection that broke *after* an error proving rollback (a `40001`, say,
    then the close) is not ambiguous: the error already said what happened.
    """
    if record["o"] == "stuck":
        return True
    code = record.get("code")
    return code is None or code.startswith(AMBIGUOUS_CLASSES)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--events", required=True)
    p.add_argument("--event-at", type=float, required=True)
    p.add_argument("--host", required=True)
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--label", default="")
    args = p.parse_args()

    ops, drops, connects_failed = [], 0, 0
    start = end = stop = None
    with open(args.events) as f:
        for line in f:
            r = json.loads(line)
            ev = r.get("ev")
            if ev == "start":
                start, stop = r["t"], r["stop"]
            elif ev == "end":
                end = r["t"]
            elif ev == "drop":
                drops += 1
            elif ev == "connect":
                connects_failed += 0 if r["ok"] else 1
            else:
                ops.append(r)

    # Every attempt has a `pending` line, written before it was sent, and an
    # answer line after it unless it was still waiting when the run ended.
    by_seq = {}
    for r in ops:
        by_seq[(r["c"], r["s"])] = r
    for key, r in by_seq.items():
        if r["o"] == "pending":
            by_seq[key] = dict(r, o="stuck", t1=end)
    if not by_seq:
        raise SystemExit("no attempts in " + args.events + ": the load never ran")

    conn = psycopg2.connect(host=args.host, port=args.port, user="postgres", dbname="tenant_acme")
    cur = conn.cursor()
    cur.execute("SELECT client, seq, count(*) FROM ledger GROUP BY client, seq")
    present = {(c, s): n for c, s, n in cur.fetchall()}
    cur.execute("SELECT client, kind, count(*) FROM ledger GROUP BY client, kind")
    t_rows = collections.Counter({c: n for c, k, n in cur.fetchall() if k == "t"})
    cur.execute("SELECT client, n FROM counters")
    counters = dict(cur.fetchall())
    conn.close()

    lost = phantom = duplicate = unknown_committed = unknown_absent = 0
    examples = collections.defaultdict(list)
    for key, r in by_seq.items():
        if r["k"] == "r":
            continue
        n = present.get(key, 0)
        if n > 1:
            duplicate += 1
            examples["duplicate"].append(r)
        if r["o"] == "ok":
            if n == 0:
                lost += 1
                examples["lost"].append(r)
            continue
        before_commit = r["k"] == "t" and r.get("stage") in ("begin", "insert", "update")
        if before_commit or not ambiguous(r):
            if n > 0:
                phantom += 1
                examples["phantom"].append(r)
        elif n > 0:
            unknown_committed += 1
        else:
            unknown_absent += 1
    # Rows no attempt of this run accounts for would be a write from nowhere.
    unaccounted = sum(1 for key in present if key not in by_seq)
    partial = sum(1 for c in set(counters) | set(t_rows) if counters.get(c, 0) != t_rows.get(c, 0))

    t = args.event_at
    failed = collections.Counter()
    last_fail = None
    for r in by_seq.values():
        if r["o"] != "ok":
            label = r.get("code") or r["o"]
            if r["o"] == "lost" and r.get("code"):
                label = r["code"] + "+lost"
            failed[label] += 1
            if r["t1"] >= t - 1 and (last_fail is None or r["t1"] > last_fail):
                last_fail = r["t1"]

    writes_ok = sorted(r["t1"] for r in by_seq.values() if r["k"] != "r" and r["o"] == "ok")
    window = [x for x in writes_ok if x >= t - 2]
    window = [x for x in window if x <= stop]
    edges = [t - 2] + window + [stop]
    gap = max((b - a) for a, b in zip(edges, edges[1:])) if len(edges) > 1 else 0.0
    held = [r["t1"] - r["t0"] for r in by_seq.values()
            if r["k"] != "r" and r["o"] == "ok" and r["t0"] >= t]

    summary = {
        "label": args.label,
        "attempts": len(by_seq),
        "writes_ok": len(writes_ok),
        "failed": sum(failed.values()),
        "failed_by_code": dict(failed.most_common()),
        "drops": drops,
        "connect_failures": connects_failed,
        "recover_s": round(max(0.0, last_fail - t), 2) if last_fail else 0.0,
        "gap_s": round(gap, 2),
        "max_held_s": round(max(held), 2) if held else None,
        "lost": lost,
        "phantom": phantom,
        "duplicate": duplicate,
        "partial_tx_clients": partial,
        "unaccounted_rows": unaccounted,
        "unknown_committed": unknown_committed,
        "unknown_absent": unknown_absent,
        "examples": {k: v[:3] for k, v in examples.items()},
        "run_s": round((end or 0) - (start or 0), 1),
    }
    print(json.dumps(summary))


if __name__ == "__main__":
    main()
