# Run 2026-12-10, last: pgprox through the same failover, after M114

`M114.4`. The pgprox arms of
[`run-2026-12-10-failover.md`](run-2026-12-10-failover.md), run again on the
same box with the same harness, on a build with `M114`'s fixes. The other
poolers did not change and were not run again. Every raw line is in
[`run-2026-12-10-failover-m114.txt`](run-2026-12-10-failover-m114.txt): the
final build's 24 runs, then the 24 of a first run that found the gap
`M114.3` closes.

## The short answer

**A request already sent to a primary that vanished is answered in 3 to 4
seconds instead of 30**, through the direct address and through the virtual
IP alike. No client lost its connection in any of the 48 runs, and there was
no lost, phantom, duplicated or partial write. Every error a client saw is
`08007` (outcome unknown) or `40001` (rolled back), for work that was in
flight when the server went.

| Scenario | After M113: failed, recover, gap | After M114: failed, recover, gap |
| --- | --- | --- |
| restart | 0, 0.0 s, 0.2 s | 2, 0.0 s, 0.2 s |
| crash, then promotion | 2, 0.0 s, 3.8 s | 1, 0.0 s, 3.8 s |
| vanish | 10, **30.4 s**, 4.1 s | 13, **4.0 s**, 4.1 s |
| switchover (paused) | 0, 0.0 s, 0.3 s | 0, 0.0 s, 0.3 s |

Through the virtual IP (`pgprox-vip`):

| Scenario | After M113 | After M114 |
| --- | --- | --- |
| restart | 0, 0.0 s, 0.2 s | 1, 0.0 s, 0.2 s |
| crash, then promotion | 2, 0.0 s, 2.3 s | 0, 0.0 s, 2.3 s |
| vanish | 11, **30.4 s**, 3.1 s | 11, **3.1 s**, 3.1 s |
| switchover (paused) | 0, 0.0 s, 0.3 s | 0, 0.0 s, 0.3 s |

Medians of three rounds. *recover* is from the fault to the last failed
attempt, so it is how long the slowest in-flight request waited for its
answer; *gap* is the longest stretch with no write completing. The failed
counts in restart and promotion move between 0 and 4 from round to round in
both builds: they are the requests in flight at the instant of the fault.

## What changed

- `M114.1`: when a suspect primary's refresh names another server, the
  dialer shuts down every connection it holds to the old one, so a read
  blocked on it returns at once and is answered from ADR 0034's table. Before,
  it waited for `TCP_USER_TIMEOUT`.
- `M114.2`: an upstream that dies while a client streams `COPY ... FROM
  STDIN` is reported like any statement in flight and the session goes on.
  The harness does not run a copy, so this run does not exercise it; the
  tests do.
- `M114.3`: the first run of this milestone showed the virtual-IP arm still
  waiting 30.3 to 30.4 s, because the control plane names the same address
  and so nothing "moves". In one of its rounds the 20 pool slots were all
  held by such waits, writes stopped for 30.4 s and 21 clients lost their
  connection (`vanish/2` in the raw file's second half). The probe now reads
  `pg_postmaster_start_time()`, and when a different postmaster answers at
  the address, the connections opened to the old one are shut down. After
  it, the virtual-IP arm answers in 3.1 s in every round.

## What is left

Nothing from the failover list. A request on a primary that is suspect but
neither replaced nor different (a network blip the control plane does not
confirm) still waits up to `TCP_USER_TIMEOUT`, deliberately: it may yet be
answered, and ADR 0034 keeps "a slow query is not a failure".
