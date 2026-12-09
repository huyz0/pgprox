# Run 2026-12-09: the per-statement work around the relay loop

`M107`. After `M102`, `M103` and `M106`, an extended-protocol `pgbench -S`
transaction cost about 26,000 instructions in the whole process and no
function took more than a tenth of them. The tokenizer was no longer the
largest item. What was left was overhead spread across the relay loop: async
state machines built and polled for frames that had already arrived, large
values moved between frames, and locks and clock reads taken for answers
that do not change. This run worked through them one at a time and kept each
change that lowered the count.

## Setup

One 4-vCPU cloud container, Postgres 16 and `pgbench` from apt, run
natively on loopback. The release `pgprox` binary (fat LTO, one codegen
unit, `debug = "line-tables-only"` for attribution) runs on one tokio worker
with the mock sidecar. Callgrind runs with instrumentation off through 800
warm-up transactions (`-c 4 -t 200`), on for 8,000 (`-c 4 -t 2000`), then
dumped. The count is the whole process, tokio and libc included, divided by
8,000.

Each task was measured as its own binary on the stack this work started on,
which was PRs 12 and 13 merged over PR 10. After those PRs reached `main`,
the series was rebased and the two ends measured again on `main`.

## Instructions per transaction, whole process

On `main` (`0ce9252`) and on this branch:

| protocol | `main` | `M107` | change |
| --- | ---: | ---: | ---: |
| extended | 26,454 | 18,350 | −8,104 (−30.6%) |
| simple | 18,067 | 14,658 | −3,409 (−18.9%) |

Task by task, extended protocol, on the stack before the rebase. Repeat runs
of the same binary moved by 50 to 90 instructions:

| task | after | change |
| --- | ---: | ---: |
| start | 25,692 | |
| `M107.0` cache flag | 25,229 | −463 |
| `M107.1` boxed connection | 24,398 | −831 |
| `M107.2` inline answer | 23,762 | −636 |
| `M107.3` one-walk `carries` | 23,738 | −24 to −110 |
| `M107.4` name keeps its hash | 23,117 | −621 |
| `M107.5` fewer clock reads | 22,794 | −323 |
| `M107.6` buffered reads | 20,370 | −2,424 |
| `M107.7` `queue_upstream` | 20,191 | −179 |
| `M107.8` four cents | 19,161 | −1,030 |
| `M107.9` frame runs | 19,058 | −103 |
| `M107.10` kept scan | 18,142 | −916 |
| `M107.11` `Notify` | 17,966 | −176 |

## CPU per transaction

`pgbench -S -M extended -c 10 -T 10`, one tokio worker, CPU read from
`/proc/<pid>/stat`, three rounds with the two binaries alternated. A
`cargo install` was compiling on the same machine throughout, so absolute
figures are inflated; the comparison between the arms is what counts.

| | user µs/tx | system µs/tx | total µs/tx |
| --- | ---: | ---: | ---: |
| `main` | 10.2 to 11.4 | 17.1 to 17.7 | 27.3 to 29.0 |
| `M107` | 8.3 to 9.0 | 17.4 to 18.9 | 25.7 to 27.9 |

User time is down about 2.2 µs a transaction, about a fifth. System time is
the kernel's loopback cost, which `M105` measured at its floor.

## What each task did

**`M107.0`.** `Store::serves` is asked about three times a frame. On a node
with no tenant opted in, each call took the settings' read lock to search an
empty map. An atomic flag, written under the write lock, now answers first.

**`M107.1`, `M107.2`.** An upstream connection is 272 bytes and the pool
lent it by value. A borrow and a return each copied it through several
frames. Boxing it once per connection turns those copies into pointer moves
and makes the session future 360 bytes smaller. That freed space let the
answer future, which had been boxed because the session future had no room
for it, be awaited inline: one allocation and one free fewer per
transaction. On `main` the two `Box::pin`s that `M97`/`M98` had added around
the answer were removed as well. The session future is 5,312 bytes against
its 5,376-byte ceiling.

**`M107.4`.** The unnamed statement's hash was parsed back out of the last
sixteen hex digits of its name twice a transaction. `GlobalName` now keeps
the number next to the text.

**`M107.5`.** The relay read the clock for every frame, but only a routed
frame (a `Parse` or `Query`) uses the time, so `on_client_scanned` now takes
a closure. A warm borrow also read the clock twice and took the session
table's lock to set `Waiting`, a state no observer could see before it
changed to `Active`. `Waiting` and the deadline are now set only on the path
that can actually wait.

**`M107.6`.** This was the largest single change. Four of the five client
frames, and nearly every server frame, are already in the read buffer when
the loop asks for them. Each still went through an `async fn`, and on the
client side through a `select!` as well. `Wire::buffered_header`,
`buffered_body_into` and `take_buffered` answer straight from the buffer, or
change nothing so that the awaited read starts from the same byte.
`stream_buffered` refuses wherever `stream_body` would have waited or
flushed.

**`M107.7`.** Sending a client frame upstream is now split into
`queue_upstream`, which never awaits, and `finish_upstream`, which runs only
when a tail is still on the socket or a write is owed.

**`M107.8`.** Four small fixes:
- The first read between frames went into a zeroed 512-byte array; it now
  goes into uninitialised memory through `ReadBuf`.
- A buffer borrow computed its deadline before trying the slab; it now tries
  first.
- `queue` took the write buffer out and put it back for every frame; it now
  builds in place.
- An empty name, which covers every name in an unnamed-statement
  transaction, went through `memchr` and a UTF-8 check; it is now read
  without either.

**`M107.9`.** `ParseComplete`, `BindComplete`, `RowDescription` and
`DataRow` are forwarded untouched, and each had its header re-encoded and
its body copied separately. `forward_run` gives each frame the same
bookkeeping in the same order and moves the run's bytes in one copy.

**`M107.10`.** A driver re-parses its unnamed statement on every query, and
the relay scanned the same text every time. The session's prepared statement
now keeps that scan. The scan is cleared whenever the entry is created or
replaced, and is reused only when the text and the declared types match
exactly, never on a hash match. The scan gates the pin rule, so a hash
collision a tenant could construct would let it choose which of its
statements get checked. Debug builds assert on every routed frame that the
kept scan equals a fresh one.

**`M107.11`.** Between transactions a session waits on three stop signals.
Each wait went through a `watch` channel, paying for a subscription, a
version check and a sharded notifier, and used only the wake-up. A `Notify`
next to the existing flag does the same job for less.

## Tried and not kept, or not tried

- **One wait for all three stop signals.** The drain, the shed and the
  process stop could ring a single per-session bell. That would cut two
  registrations per idle wait, but it changes how a drain reaches every
  session, so it should be its own reviewed change.
- **Caching a simple query's scan.** A simple query has no statement map
  entry to keep the scan on, so caching it would mean copying the text per
  session. Not done.
- **Faster UTF-8 validation of the statement text.** The safe `from_utf8`
  is still about 300 instructions per extended transaction. Going faster
  needs either a crate that uses `unsafe` internally or `unsafe` here.

## What is left

In the profile after `M107.11`, the relay loop's own frame is about 2,200
instructions, mostly argument and result moves the compiler leaves between
the inlined steps. After that come the classifier (about 650, now only for
new text), tokio's I/O registration and wake-ups, the pool's lock on borrow
and return, the cancel registry and session table (each locked twice per
transaction), and the stop-signal registrations.
