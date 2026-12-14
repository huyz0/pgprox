# Pool capacity and scheduling spike

Continue profiling on cloud compute only. Keep changes on the spike branch.
Do not open a PR or merge. Read AGENTS.md before changes.

## Question

Which resource limits throughput and smaller tenant p99 under extreme skew?
Distinguish PostgreSQL service time, proxy mutex contention, Tokio scheduling,
OS scheduler delay and context switches. The [local results](local-results.md)
are a starting point. Shared Windows CPU varied substantially.

Across 75 valid local runs, the median absolute difference in CPU time between
the two busiest proxy threads divided by their combined CPU time was 0.16%.
The maximum was 2.98%. This says little about short stalls. On main at
470/10/10/10 about 441 clients were waiting at the median. Dividing average
waiting clients by sampled TPS gives a rough mean wait of 4.78 ms. Neither
that estimate nor active backends divided by throughput isolates lock time
or server execution time. The scheduler measurements did not count switches.

## Builds and data

Build with cargo build --locked --release -p pgprox --bin pgprox.
Use separate binaries built with identical flags and the same Rust toolchain.

* Use 668fe26 for main. Unset PGPROX_IO_WORKERS and PGPROX_EXPERIMENT.
* For sharded Tokio apply shards.patch to a clean copy of 668fe26.
* This branch includes sampled checkout timing. Select PGPROX_EXPERIMENT
  as adaptive, narrow or latency. Use the unmodified base for baseline timing
  since even the unset mode on this branch has the sampling instrumentation.
* Set TOKIO_WORKER_THREADS=2 for the initial comparison. Use the same
  PostgreSQL version, fixture and CPU allocations for every arm.

The [CSV](runs.csv) and [JSON lines](valid.jsonl) contain only valid trials.
Join on shape, round (r), and build (b). Threads are pairs of CPU seconds
and runnable delay seconds per elapsed second. Metrics contain mean waiting,
active and idle counts. Per-tenant latency is in microseconds in JSON and
milliseconds in CSV. A zero host CPU value marks one missing sample.

corrected.sh and prepare.py preserve the original Linux container fixture
for reference. They assume cached binaries, fixed CPU numbers, a disposable
filesystem and the local comparison image. Adapt the fixture before running
in cloud. Start from scripts/compare-native.sh and build mock_sidecar there.
Remove unused pooler dependencies and map the CPU sets to available CPUs.
Do not reuse local timing samples as a cloud baseline.

## Cloud investigation

1. Record CPU topology, affinity, cgroup quota and throttling, available
   performance counters, PostgreSQL version and competing load. Check
   isolation before interpreting results. Reduce the matrix if constrained.
2. Sweep direct PostgreSQL concurrency 4, 8, 16, 32, 60, 96 and 128 where
   supported. Compare main at matching upstream caps and 500 clients.
   Include a synthetic upstream to separate proxy overhead. Vary database
   and proxy CPU budgets independently when possible.
3. Measure PostgreSQL CPU and wait events, per-thread runnable delay,
   voluntary and involuntary context switches, migrations and Tokio steals
   where supported. Sample pool directory and bucket lock wait and hold
   time separately from capacity wait, upstream round trip and response
   forwarding. Use bounded counters. Compare instrumentation on and off.
4. Alternate the policies under 470/10/10/10 and 400/70/25/5 saturation.
   Also saturate tenant 1 with each other tenant paced at 3,000 TPS.
   Reset the rate per driver and verify observed rates. Include balanced
   traffic as a control. Report per-tenant p99 and TPS, failed transactions,
   active backend counts and variability. Preserve raw measurements.
5. Rank the bottlenecks based on direct observations, state limitations
   and recommend the next experiment before changing production behavior.
