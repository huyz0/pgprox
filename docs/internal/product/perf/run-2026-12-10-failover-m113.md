# Run 2026-12-10, later: pgprox through the same failover, after M113

`M113.4`. The failover run of
[`run-2026-12-10-failover.md`](run-2026-12-10-failover.md), repeated for the
two pgprox arms on the same box with the same harness and settings, on a
build with `M113`'s fixes. The other poolers did not change and were not run
again; their figures are the first run's. Every raw line is in
[`run-2026-12-10-failover-m113.txt`](run-2026-12-10-failover-m113.txt).

## The short answer

**No client lost its connection in any of the 24 runs**, where the first
run had pgprox dropping 41 of 40 clients on a restart and a few in every
other scenario. Still no lost, phantom, duplicated or partial write. Every
error a client saw is `08007` (outcome unknown) or `40001` (rolled back),
for work that was in flight when the server went.

| Scenario | Before M113: failed, dropped, gap | After M113: failed, dropped, gap |
| --- | --- | --- |
| restart | 46, 41, 1.5 s | **0, 0, 0.2 s** |
| crash, then promotion | 3, 2, 3.9 s | **2, 0, 3.8 s** |
| vanish | 19, 10, 10.0 s (up to 30.1 s) | **10, 0, 4.1 s** |
| switchover (paused) | 3, 3, 1.0 s | **0, 0, 0.3 s** |

Through the virtual IP (`pgprox-vip`), the same scenarios:

| Scenario | Before | After |
| --- | --- | --- |
| restart | 43, 42, 1.5 s | **0, 0, 0.2 s** |
| crash, then promotion | 2, 2, 2.3 s | **2, 0, 2.3 s** |
| vanish | 12, 0, 22.4 s | **11, 0, 3.1 s** |
| switchover (paused) | 2, 2, 0.3 s | **0, 0, 0.3 s** |

Medians of three rounds. The restart's 0.2 s is Postgres itself coming
back; the switchover's 0.3 s is the pause. Against the others, pgprox now
drops no client in any scenario, has the fewest errors on restart and on
crash and promotion, ties PgBouncer's clean switchover, and in the vanish
scenario has a gap close to PgCat's 3.1 s without PgCat's 92 `58000` errors.
PG Proxy's 5 vanish failures are fewer than pgprox's 10, but they are
requests never answered at all, where pgprox's are told `08007` after 30 s.

## What changed

- `M113.0`: an acquire refused by its primary tries again, backing off from
  50 ms to 1 s, for up to 10 s (`REFUSAL_GRACE`), instead of closing the
  session after 1.5 s. A restart's refusals last a fifth of a second.
- `M113.1`: `RESUME` asks the control plane where the server is before
  releasing anyone.
- `M113.2`: a probe that times out counts as the time it took, so a host
  that drops packets is suspect after one 2 s probe instead of four; and a
  probe given up on drops its connection instead of asking it again. The
  first run did not show the second half. An intermediate build that had
  only the first made the VIP arm's vanish gap worse (22 s to 27 s), because
  the primary behind the moved address stayed suspect while its probe kept
  asking the dead socket.
- `M113.3`: an acquire waiting for a slot in a pool whose slots are all held
  by requests to a vanished host gives up when an override names the new
  primary. In the first run's worst vanish round, writes stopped for the
  full 30 s and 21 clients were closed.

## What is left

Requests already sent to a host that vanished still wait for
`TCP_USER_TIMEOUT`, 30 s, before they are told `08007` or `40001`: that is
the `recover` of 30.4 s in the vanish rows. New work is not held up by them
any more. Ending them as soon as an override proves the host gone is the
remaining improvement, noted in ADR 0034.
