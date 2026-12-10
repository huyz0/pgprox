# Run 2026-12-10: four poolers through a failover

`M112.0`. pgprox at `main` `9779ea5` (with `M111` complete: the hold, the
honest verdicts, `PAUSE`/`RESUME`), PgBouncer 1.22.0 (Ubuntu's package),
PgCat 1.3.0 (`5b03881`, built from source) and Datadog's PG Proxy (`fb144fe`,
built from source), each put through four real Postgres events under steady
write load, three interleaved rounds, on one 4-vCPU cloud box. Every raw line
is in [`run-2026-12-10-failover.txt`](run-2026-12-10-failover.txt); the
harness is `scripts/failover.sh`, and its header says how the rig is built.

## The short answer

**No pooler lost, invented, duplicated or half-committed a write, in any of
the 60 runs.** With synchronous replication underneath, every write a client
was told had committed was on the new primary, every write it was told had
failed was absent, and no transaction committed in part. Where the outcome
was unknown (a connection lost mid-statement, `08007`), it went both ways, as
it should.

So the difference between them is availability: how many clients see an
error, how many lose their connection, and how long writes stop.

- **pgprox is the best of the four when a primary crashes and a replica is
  promoted**: 2 to 4 failed attempts out of about 42,000, a handful of
  dropped clients, and every error a true one (`08007`, `40001`). PgCat
  returns about 80 errors, PG Proxy drops about 2,200 client connections,
  PgBouncer drops about 4,000 and stops writes for 15 seconds.
- **pgprox is the worst at a plain restart.** Nearly every one of the 40
  clients loses its connection, 1.5 seconds after the restart has already
  finished. PgCat loses 6, and PG Proxy loses more (120) but recovers in a
  tenth of a second. This is a gap in pgprox, explained below, and the next
  milestone's to fix.
- **A primary that vanishes behind a firewall is hard for everyone.** pgprox
  is the only one that ends every waiting request with a true answer, but
  writes stop for 10 seconds and requests already sent to the dead host wait
  30 seconds before being told `08007`. PgBouncer and PG Proxy leave those
  requests hanging until the run ends (indefinitely, with their defaults);
  PgCat fails fast with errors and recovers in 3 seconds.
- **A planned switchover with a pause is PgBouncer's**: zero errors, a
  0.3-second pause. pgprox drops 2 to 4 clients because `RESUME` releases
  the waiting requests before pgprox has learnt where the primary went.
  Also the next milestone's.

## The rig

Two Postgres 16 clusters on the same host: A on 5441, the primary, and B on
5442, a streaming replica with **synchronous** replication. Synchronous on
purpose: with asynchronous replication a promotion loses recent commits by
design, and a lost write would then say nothing about the pooler.

PgBouncer, PgCat and PG Proxy have no way to be told where a primary went
except an address that moves, so they connect to a virtual IP: an iptables
`REDIRECT` rule on port 5440, moved from A to B on a promotion, the way
keepalived or vip-manager moves an address. Established connections keep
their old destination, as with a real address.

pgprox runs twice:

- `pgprox`: deployed as designed. The sidecar names the real server, and on a
  promotion the control plane's record changes (the mock sidecar reads
  `PGPROX_MOCK_TOPOLOGY_FILE`, added for this run). pgprox learns of the new
  primary only by asking, which it does once a primary fails four probes in
  a row or reports that it is in recovery (ADR 0034).
- `pgprox-vip`: configured exactly like the others, with the virtual IP, so
  one arm differs from the others in nothing but the proxy.

Every pooler runs with its defaults except the pool mode (transaction), the
pool size (20 upstream connections for 40 clients) and what it needs to reach
the database. Defaults are what most deployments meet a failover with, and
where a default decides the result it is named below.

The load is `scripts/failover/load.py`: 40 clients, each a process with one
connection, 25 operations a second each, about 1,000 a second in total, of
which about 750 are writes. Half
are autocommit `INSERT`s, a quarter `BEGIN; INSERT; UPDATE; COMMIT`
transactions, and a quarter reads. Every attempt carries a sequence number
used once and never retried, and every answer is logged.
`scripts/failover/check.py` compares the log with the ledger on whichever node
ended as primary.

The fault is injected 10 seconds into a 45-second run:

| Scenario | What happens to the database |
| --- | --- |
| restart | `pg_ctl restart -m fast` on A: sessions terminated with `57P01`, back in about 0.2 s |
| failover | A crashes (`pg_ctl stop -m immediate`); 2 s later B is promoted and the VIP and the control plane's record move to it |
| vanish | iptables drops every packet to and from A, which keeps running; 2 s later B is promoted and the VIP and record move. No reset ever arrives on a connection to A |
| switchover | The pooler is paused where it can be (pgprox `PAUSE 127.0.0.1:5441`, PgBouncer `PAUSE` then `RECONNECT`, PgCat `PAUSE`), A is stopped cleanly, B promoted, VIP and record moved, and the pooler resumed. PG Proxy has no pause and meets the same sequence unpaused |

## Results

Medians of three rounds, with the range where the rounds differ. *Failed* is
attempts, reads included, not answered "ok", out of about 45,000 attempts a
run (about 34,000 of them writes) where the pooler kept up. *Dropped* is
client connections that broke and had to be reopened. *Recover* is from the
fault to the end of the last failed attempt. *Gap* is the longest stretch
with no write completing, from two seconds before the fault.

Lost, phantom, duplicated and partial writes were zero in every run and are
not repeated in the tables.

### restart

| | failed | dropped | recover | gap | what clients saw |
| --- | --- | --- | --- | --- | --- |
| pgprox | 46 (43–48) | 41 (41–42) | 1.6 s | 1.5 s | connection closed (pgprox sends `08006` first, which libpq does not surface); `08007` for the few in flight |
| pgprox-vip | 43 (43–45) | 42 (42–44) | 1.6 s | 1.5 s | the same |
| PgBouncer | 3,976 (3,976–4,246) | 3,976 (3,976–4,246) | 15.2 s | 15.2 s | connection closed, again on every reconnect, for 15 s |
| PgCat | 6 (6–7) | 6 (6–7) | 0.0 s | 0.4 s | connection closed, only for those in flight |
| PG Proxy | 123 (120–128) | 123 (120–128) | 0.1 s | 0.2 s | connection closed |

### failover (crash, then promotion)

| | failed | dropped | recover | gap | what clients saw |
| --- | --- | --- | --- | --- | --- |
| pgprox | 3 (2–4) | 2 (2–3) | 0.0 s | 3.9 s | held, then served by B; `08007`/`40001` for work in flight |
| pgprox-vip | 2 (1–3) | 2 (1–3) | 0.0 s | 2.3 s | held, then served by B |
| PgBouncer | 4,169 (4,049–4,206) | 4,169 (4,049–4,206) | 15.2 s | 15.2 s (15.1–15.5) | connection closed, for 15 s |
| PgCat | 84 (77–84) | 6 (6–19) | 2.5 s | 2.4 s | `58000` errors, connection kept |
| PG Proxy | 2,239 (2,235–2,247) | 2,239 (2,235–2,247) | 2.2 s | 2.2 s | connection closed, on every attempt until B |

### vanish (packets dropped, then promotion)

| | failed | dropped | recover | gap | what clients saw |
| --- | --- | --- | --- | --- | --- |
| pgprox | 19 (19–40) | 10 (5–21) | 30.4 s | 10.0 s (10.0–30.1) | new work held 10 s then served by B; work in flight `08007` after 30 s |
| pgprox-vip | 12 (9–17) | 0 | 30.5 s | 22.4 s | the same, with the gap longer |
| PgBouncer | 40 (13–40) | 0 | never | 35.0 s (3.1–35.0) | work in flight never answered; with the pool full of dead connections, nothing else ran either |
| PgCat | 92 (90–93) | 7 (6–8) | 10.3 s | 3.1 s | `58000` errors, then B |
| PG Proxy | 5 (5–19) | 0 | never | 3.1 s | work in flight never answered; the rest served by B |

"Never" means attempts were still waiting when the run ended, 35 seconds
after the fault. PgBouncer's `tcp_user_timeout` and `query_timeout` are 0 by
default, so a request sent to a host that drops packets waits for the
kernel's retransmission limit, about fifteen minutes.

### switchover (planned)

| | failed | dropped | recover | gap | what clients saw |
| --- | --- | --- | --- | --- | --- |
| pgprox | 3 (2–4) | 3 (2–4) | 0.4 s | 1.0 s | paused, resumed; a few connections closed |
| pgprox-vip | 2 | 2 | 0.3 s | 0.3 s | the same |
| PgBouncer | 0 | 0 | 0 | 0.3 s | paused, resumed, nothing else |
| PgCat | 7 (5–7) | 7 (5–7) | 0.3 s | 0.3 s | connections closed for those whose server connection was stale |
| PG Proxy (no pause) | 233 (231–235) | 233 (231–235) | 0.2 s | 0.2 s | connection closed |

## Why each one behaves as it does

**pgprox, restart.** A session whose next transaction arrives while A is
restarting finds its pooled connection dead, and the new dial is refused
(`57P03`, then connection refused). ADR 0034 holds an acquire only for a
primary that is *suspect*, four failed probes in a row; a restart is over in
0.2 seconds, so A never becomes suspect, and after waiting `SUSPECT_GRACE`
(1.5 s) for it to, the session is refused with `08006` and closed. The
refusal is correct in that nothing reached the server, which is also exactly
why holding would have been safe. libpq reports an `ErrorResponse` followed by
a close as "server closed the connection unexpectedly", without the SQLSTATE,
so to the application this is a dropped connection. The `08006` is not in
the run's logs for that reason; it was seen on the wire, with a raw protocol
client against the same restart, outside the run.

**pgprox, switchover.** `RESUME` releases the waiting acquires against
whatever the server resolves to *then*. A was stopped half a second earlier,
so it is not yet suspect and no override names B: the released acquires dial
A, and the ones that exhaust the four tries at a warm connection
(`FITNESS_ATTEMPTS`) end with `UpstreamClosed`, which the suspicion grace
does not cover. The rest catch the suspicion and are moved. The VIP arm
fares slightly better because its address already points at B.

**pgprox, vanish.** Two separate waits. New work waits for suspicion, which
here is four probes each allowed `PROBE_TIMEOUT` (2 s) against a host that
never answers: up to 8 seconds, then the control plane is asked and the
override lands, hence the 10-second gap. Work already sent to A waits for
`TCP_USER_TIMEOUT` (30 s) and is then told `08007` or `40001`, truthfully,
even though the override already proved A gone 20 seconds earlier. In the
VIP arm the probes reach B through the moved address, so A never becomes
suspect, and the gap is the user timeout less the time to the move.

**pgprox, failover.** The best case for ADR 0034: A's connections reset at
once, idle sessions survive, new work is held while A is suspect, and the
override moves it to B. The 3.9-second gap is suspicion plus the control
plane's two-second promotion; through the VIP it is 2.3 seconds, because no
suspicion is needed once the address moves.

**PgBouncer.** After a failed server login it waits `server_login_retry` (15
s by default) before trying again, and closes clients waiting on that pool
meanwhile, so a 0.2-second restart is a 15-second outage and every client's
reconnect fails until then. Its `PAUSE`/`RECONNECT`/`RESUME` is the cleanest
planned switchover here: `PAUSE` waits for transactions to finish, nothing
new reaches the server, and `RECONNECT` throws the stale connections away.

**PgCat.** Fails a request it cannot get a server connection for with
`58000` while keeping the client connected, so its failures are many short
errors rather than dropped clients; only clients whose own server connection
died mid-request lose theirs. It never bans a primary, so it recovers as soon
as the VIP answers.

**PG Proxy.** Ends the client's session on any backend error, so every
attempt during an outage costs a connection; it reconnects to the VIP fast,
so its outages are short. With its defaults nothing bounds a server read, so
a request sent to a host that vanished waits until the kernel gives up.

## What this asks of pgprox

Filed as `M113`:

1. Hold, rather than refuse, an acquire whose dial to the primary is refused
   or whose warm connections are all dead, up to the hold deadline: nothing
   reached the server, so waiting is safe, and a restart becomes a pause
   instead of 40 dropped clients.
2. Make `RESUME` ask the control plane where the server is before releasing
   anyone, so a planned switchover moves sessions straight to the new
   primary.
3. When an override proves a primary gone, end the requests still waiting on
   its sockets with their verdict at once, instead of after the 30-second
   user timeout; and look at whether suspicion of a host that drops packets
   can be quicker than four 2-second probes.

## Caveats

- One host, loopback networking, one round per scenario per arm in each of
  three rounds. Timings that depend on a timer (15 s, 30 s, 2 s) are the
  timer; the rest varied little between rounds.
- The promotion is scripted with a 2-second delay. A real failure detector
  (Patroni, a cloud provider) takes 10 to 30 seconds, which lengthens every
  arm's failover and vanish gap by the same amount, and makes pgprox's
  30-second hold deadline the limit that matters.
- PgBouncer is Ubuntu's 1.22.0 rather than the 1.26.1 the speed runs used;
  the settings that decide these results (`server_login_retry`,
  `tcp_user_timeout`, `PAUSE`/`RECONNECT`) did not change between them.
- Every pooler ran with its defaults. PgBouncer with `server_login_retry` at
  1 s and `tcp_user_timeout` set would do much better on restart and vanish;
  none of these was tuned for any arm, pgprox's included.
- After each vanish run PG Proxy did not exit within five seconds of
  `SIGTERM`, with requests still stuck, and was killed.
- An attempt still waiting when the run ended is counted as an unknown
  outcome, not checked for a phantom: PgBouncer's and PG Proxy's stuck
  attempts in the vanish scenario (122 in all) are unchecked in that sense.
- PG Proxy's clients do not authenticate (its loopback trust mode), as in the
  speed runs.
