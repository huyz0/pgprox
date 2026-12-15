# BufferSlab contention, 2026-12-15 (`M142.0`)

## Question

Does the buffer slab's single lock limit a proxy node as cores grow, and does
sharding it fix that? Fleet nodes may move to 16 or more cores. The only
machine available was the 4-vCPU cloud VM (Xeon @ 2.30 GHz, one socket, no
hardware performance counters, `perf` software events and tracepoints only).

## Method

A micro-benchmark borrows a buffer, spins for `WORK_NS` nanoseconds to stand
in for a transaction's other work, and returns it, 400,000 times per thread.
It reports wall time per operation per thread, so a flat line means no
contention. The source and raw output are in the project files under
`pgproxy-bench/replica-pin-2026-12-15/slab-contention/`. Both builds were run
alternately, twice each.

Before: `main` at 668fe26. One `Mutex<Vec<Vec<u8>>>` free list, an
`AtomicUsize` outstanding counter updated with a CAS loop, and an
`Arc<BufferSlab>` cloned into every borrowed buffer. Each borrow and return
therefore wrote three cache lines that every core shares.

After: the slab is split into one shard per core (at most 64), each its own
allocation with its own lock, free list and share of the bound. A buffer holds
an `Arc` of the shard that lent it and goes back there. A thread whose shard is
lent out borrows from another, so the bound is still exact.

## Results (ns per operation per thread, two runs each)

| work between ops | threads | before | after |
| --- | --- | --- | --- |
| 0 | 1 | 51, 51 | 47, 48 |
| 0 | 2 | 1,569, 1,863 | 49, 50 |
| 0 | 4 | 3,160, 3,583 | 76, 51 |
| 2 us | 1 | 2,148, 2,139 | 2,151, 2,133 |
| 2 us | 4 | 3,379, 3,402 | 2,157, 2,181 |
| 8 us | 1 | 8,185, 8,189 | 8,218, 8,182 |
| 8 us | 4 | 8,922, 8,771 | 8,315, 8,302 |

At 4 threads with 8 us between operations, the old slab added 590 to 740 ns per
operation (7 to 9%); the sharded slab adds 100 to 130 ns (1.2 to 1.6%), which
is within what the spin loop itself varies by.

`perf stat`, 4 threads, 2 us work: before 28,708 futex calls and 3,071
context switches; after 12 and 39. At 16 threads: 132,139 and 22,336 before,
2,495 and 4,237 after.

## What is measured and what is projected

Measured: up to 4 threads on 4 cores. The 8- and 16-thread rows in the raw
output are oversubscribed: only 4 threads run at once, so they measure lock
holders being descheduled, not the cache traffic of 16 cores. They agree in
direction (16 threads, 8 us: before 7.9% over the ideal, after 2.2%) but are
not a 16-core measurement.

Projected, not measured: with one shared line, the time each operation waits
for it grows with the number of cores writing it, so on a 16-core node the old
slab's cost would be at least the 4-core figure and likely several times it.
The sharded slab shares no line between cores in the common path, so nothing
in it should grow with the core count. Checking that needs a machine with 16
or more physical cores.

How many slab operations a transaction makes was read from
`pgprox-session/src/shell.rs`, not measured: a wire borrows when bytes arrive
and when it has something to write, and returns the buffer once quiet, so a
simple-protocol transaction makes about four borrows across the client and
server wires.

## End to end on the same 4-vCPU VM

`pgbench -S`, 32 clients, 20 s, through one node to a streaming replica, with
Postgres, the two replicas and pgbench on the same four vCPUs. Seven
alternating pairs of the two builds, proxy CPU per transaction read from
`/proc`: before 19.1 to 23.8 us (mean 21.8), after 18.4 to 23.4 us (mean
21.4). No difference this run can resolve. Expected: the proxy shares four
cores with everything else, so its threads rarely run at the same instant,
and the micro-benchmark shows the cost only appears when they do.
