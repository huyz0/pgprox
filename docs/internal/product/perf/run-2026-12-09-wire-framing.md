# Run 2026-12-09: the frames every answer ends with

`M110`. After `M109` the largest part of a read transaction that is pgprox's
own was moving frames: reading headers, copying bodies, decoding, queueing.
This run profiles that part and takes what it can.

The short answer. The frames themselves were cheap. Two things were not: the
`CommandComplete` and `ReadyForQuery` every answer ends with left the
one-copy run `M107.9` built and took the pump's slow path, a heap allocation
per transaction included, and every client frame paid a small toll in the
relay loop around it. Taking both cut 9.4% of an extended `pgbench -S`
transaction's instructions and 9.1% of a simple one's.

## Setup

The same as `M109`'s run: one 4-vCPU cloud container, Postgres 16 and
`pgbench` from apt on loopback, the release binary (fat LTO, one codegen
unit) on one tokio worker with the mock sidecar, and a grant with no replica
(`PGPROX_MOCK_REPLICAS=`). Callgrind counts the whole process over 8,000
transactions (`-c 4 -t 2000`) after 800 of warm-up and divides. Repeated
runs of one binary move by up to 50 instructions. The profile was read from
a build with `debug = "line-tables-only"`, which counts within a few dozen
instructions of the shipping build.

## Where the instructions were

16,635 instructions per extended transaction. Grouped by what they do, from
the line-level profile:

- **Tokio and the socket calls**, about 4,500: registrations, wake-ups,
  `poll_read` and `poll_write`, the park loop.
- **The pool's borrow and release**, about 2,100.
- **Client frames**: decoding five frames (`frontend::decode`, about 560),
  statement-name mapping and the session's statement record (about 650), the
  route decision (about 540), and queueing upstream (about 1,180 with the
  unnamed-statement bookkeeping).
- **Server frames**: the run of verbatim frames was one copy already. The two
  inspected frames after it were not, below.
- **Buffers**: four borrow and return cycles of the buffer slab a
  transaction, about 480 together, which ADR 0008 asks for.

## What each task did

Instructions per transaction, two runs each, the mean:

| task | extended | change | simple | change |
| --- | ---: | ---: | ---: | ---: |
| `main` (`92ebe5e`) | 16,635 | | 13,530 | |
| `M110.1` completions in the run | 15,510 | −1,125 | 12,399 | −1,131 |
| `M110.2` one append per frame | 15,403 | −107 | 12,390 | −9 |
| `M110.3` the per-frame toll | 15,079 | −324 | 12,292 | −98 |
| total | | **−1,556 (−9.4%)** | | **−1,238 (−9.1%)** |

- **`M110.1`** The pump's verbatim run stopped at the first inspected frame,
  and every answer ends with two. Each then took the buffering path: the body
  copied out of the upstream buffer into a `Vec` made fresh per answer,
  decoded, `note_server` and the relay told, the header re-encoded and the
  body copied back into the client's write buffer. The fresh `Vec` was a
  `malloc`, a grow and a `free` on every transaction, about 500 instructions
  on their own. Both frames now join the run, decoded where they lie, with the
  same bookkeeping in the same order, and a `ReadyForQuery` ends the answer
  from inside the run. Anything else inspected, a completion the codec
  refuses, a swallowed completion, a partial frame or an open recording still
  stops the run, so `ErrorResponse`, `ParameterStatus` and every answer the
  cache records go the way they went.
- **`M110.2`** A client frame forwarded upstream was two `queue` calls, the
  header a push and a four-byte append. One call now writes a five-byte
  header and the body. An extended transaction has five frames and a simple
  one has one, which is the difference between the two columns.
- **`M110.3`** Three tolls each client frame paid. The three stop flags were
  read inside a call that names a shed's reason; they are read inline now and
  the call is made only when one has fired (about 200). `decoded` stayed a
  call under fat LTO and returned its tuple of message, bytes and scan
  through memory; `#[inline]` left it a call, so it is `#[inline(always)]`
  with the measurement beside it (about 100). `touched`, which returns at once
  for every frame but a `Query` or a `Parse`, is inlined.

## CPU per transaction

From `/proc`, one worker, 10 clients, `pgbench -S -M extended`, four
alternated rounds of 20 seconds:

| | `main` | `M110` |
| --- | ---: | ---: |
| user µs/tx | 5.0 to 5.5 | 4.8 to 5.3 |
| total µs/tx | 20.2 to 20.7 | 20.1 to 20.2 |
| tps | 31,502 to 31,795 | 31,300 to 31,797 |

User time falls by about what the instruction count says. Total CPU falls
by 1 to 2%, because three quarters of it is the kernel's loopback TCP, which
`M105` found already at the two receives and two sends a transaction
PgBouncer makes. Throughput on this rig is bound by `pgbench` and Postgres
sharing four vCPUs with the proxy, not by the proxy. PgBouncer is not
installed in this container, so it has no column here; `M109`'s run has it.

## Tried and not kept, or not tried

- **A scratch buffer kept on each upstream connection** for the pump's
  buffering path, instead of a fresh `Vec` per answer. It saved about 290
  instructions alone, and nothing once `M110.1` took the two frames that
  needed it off that path: with both in place the count was 60 to 130 higher
  than `M110.1` alone, the take and give-back costing more than the allocation it
  saved for frames that no longer come. Dropped.
- **Fewer buffer-slab cycles.** Four borrows and four returns a transaction,
  each a mutex, a compare-and-swap on the outstanding count, and an `Arc`
  clone or drop, about 480 instructions together. ADR 0008 makes a
  connection give its buffers back when quiescent, so the count of cycles is
  the design's; keeping buffers on upstream connections would save two of
  the four, at a cost in memory that grows with the upstream cap, and wants
  its own decision. Folding the outstanding count into the mutex would save
  two atomic operations a cycle and about 40 instructions; left for a sweep
  of the slab.
- **Decoding client frames in place** rather than copying each body into the
  relay's buffer first. The decoded message borrows the body for the whole
  iteration, while the same iteration needs the client wire mutably to
  answer, queue and refuse, so it is a restructuring of the relay loop, not
  a change to it. About 150 instructions.
- **`memchr` on short strings.** The `CommandComplete` tag is a nine-byte
  string, and the AVX2 `memchr` spends about 90 instructions finding its end.
  A byte loop below some length would save most of that.

## What is left

Tokio's I/O and wake-ups, the pool's borrow and return, the route decision,
the statement-name bookkeeping, and the slab. Per frame, what remains of
framing is the decode itself and two copies a client frame, into the relay's
buffer and into the upstream write buffer.
