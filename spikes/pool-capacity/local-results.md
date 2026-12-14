# Shared-pool capacity lending in pgprox

**Keep main as the default.** Bounded lending protects smaller tenants substantially better than the two-shard prototype. No policy consistently beats main on both smaller-tenant p99 and throughput across workloads.

[All valid trials](runs.csv) · [Cloud profiling plan](README.md)

## Findings

These are median percentage changes between builds in the same round. The tables also show absolute medians. They answer different questions on this variable host. For example, the one-slot control beat main on smaller-tenant throughput in four of five extreme-skew rounds even though its standalone median was lower.

* **Extreme skew at saturation** — Adaptive lending increased the hot tenant’s TPS by 25.7%, but the smaller tenants lost 10.6% combined TPS and their worst p99 rose 8.6%. Limiting loans to one slot per donor gave a better balance. The latency-aware policy gained 5.1% smaller-tenant TPS with a 2.8% p99 increase. The demand-only one-slot control gained 7.6% with a 1.2% increase.
* **Against sharded Tokio** — At extreme skew, the latency-aware policy reduced the smaller tenants’ worst p99 by 16.4% and improved their combined throughput in all five rounds, with a median gain of 37.4%. The busiest tenant lost 17.2% TPS. The one-slot control also improved smaller-tenant throughput in all five rounds.
* **Fixed smaller-tenant load** — All builds sustained about 9,000 TPS combined. The latency-aware policy's smaller-tenant p99 was essentially tied with main in matched rounds and 87.1% below sharded. But hot-tenant TPS fell 24.0% against main. Demand-only one-slot lending raised smaller-tenant p99 by 24.6% versus main and lost all five latency pairs.
* **400 / 70 / 25 / 5** — The latency-aware policy lost to main on both smaller-tenant p99 and throughput in four of five comparisons for each metric. The one-slot control stayed closer to main (+1.7% p99 and +2.4% TPS).
* **Limits of the signal** — Latency-aware and one-slot demand-only use the same cap. In the saturated extreme case, the latency check did not improve either primary metric over that control. A smaller tenant with immediate checkout can still suffer longer query times. The present sampler cannot see that cost. One run lacked a host CPU observation, encoded as zero and excluded from CPU matching. Scheduler delays varied substantially.

The next useful experiment is to keep the one-slot cap and feed back tenant service time after checkout. Reclaim the loan when the donor slows down. Validate under fixed arrivals on dedicated CPUs before changing defaults.


## Measurements

Across 75 runs, pgbench completed 77,239,171 transactions. The smallest individual tenant sample contained 2,096 latency observations. No sampled PostgreSQL count exceeded 60 connections.

Each row gives the median of five runs. Latencies are milliseconds. T1 is the busiest tenant. Small p99 is the highest of T2, T3 and T4 p99 in a run. Small TPS sums their throughput. The 400-client scenario includes a 70-client tenant in that group. TPS values are independent medians and may not sum exactly.

### 470 / 10 / 10 / 10 at saturation

| Policy | Small p99 | Small TPS | T1 p99 | T1 TPS | Total TPS | T1 backends | Host CPU % | CPU wait s/s |
|---|---|---|---|---|---|---|---|---|
| Main | 3.82 | 44,607 | 28.88 | 38,818 | 83,425 | 16.00 | 70.50 | 0.03 |
| Sharded | 5.18 | 30,024 | 22.36 | 50,868 | 80,892 | 30.00 | 73.20 | 0.05 |
| Adaptive | 4.22 | 39,897 | 25.50 | 48,795 | 88,692 | 25.00 | 71.00 | 0.03 |
| Latency-aware | 3.95 | 41,541 | 30.26 | 40,774 | 82,316 | 18.00 | 72.30 | 0.12 |
| One-slot control | 3.49 | 41,564 | 26.14 | 38,710 | 78,669 | 19.00 | 71.60 | 0.05 |

| Policy | T2 p99 | T2 TPS | T3 p99 | T3 TPS | T4 p99 | T4 TPS | Pooled p99 |
|---|---|---|---|---|---|---|---|
| Main | 3.76 | 14,870 | 3.75 | 14,866 | 3.79 | 14,871 | 25.81 |
| Sharded | 5.18 | 10,160 | 4.76 | 9,771 | 4.96 | 10,093 | 21.29 |
| Adaptive | 3.86 | 13,306 | 4.22 | 13,328 | 4.12 | 13,262 | 22.45 |
| Latency-aware | 3.95 | 13,895 | 3.89 | 13,854 | 3.85 | 13,897 | 27.76 |
| One-slot control | 3.49 | 13,944 | 3.48 | 13,762 | 3.48 | 13,858 | 24.55 |

Paired changes use the median of five within-round percentage changes. Wins in parentheses count lower latency or higher throughput. Paced TPS depends mostly on the load generator.

| Policy | Reference | Small p99 | Small TPS | T1 p99 | T1 TPS | Total TPS |
|---|---|---|---|---|---|---|
| Adaptive | Main | +8.6% (1/5) | -10.6% (1/5) | -11.4% (4/5) | +25.7% (5/5) | +6.3% (4/5) |
| Latency-aware | Main | +2.8% (1/5) | +5.1% (4/5) | -3.6% (4/5) | +10.6% (5/5) | +7.7% (4/5) |
| One-slot control | Main | +1.2% (2/5) | +7.6% (4/5) | -16.2% (4/5) | +21.3% (4/5) | +13.6% (4/5) |
| Adaptive | Sharded | -10.9% (4/5) | +13.9% (5/5) | +10.7% (2/5) | -4.1% (1/5) | +3.0% (4/5) |
| Latency-aware | Sharded | -16.4% (4/5) | +37.4% (5/5) | +24.4% (1/5) | -17.2% (1/5) | +2.1% (4/5) |
| One-slot control | Sharded | -7.5% (4/5) | +36.6% (5/5) | +12.5% (1/5) | -10.0% (1/5) | +9.5% (4/5) |
| Latency-aware | One-slot control | +1.2% (2/5) | -2.3% (1/5) | +6.9% (1/5) | -3.8% (2/5) | -3.0% (2/5) |
| Latency-aware | Adaptive | -3.1% (4/5) | +10.8% (4/5) | +8.8% (1/5) | -9.7% (1/5) | -0.1% (2/5) |

### 470 / 10 / 10 / 10 with smaller tenants paced

| Policy | Small p99 | Small TPS | T1 p99 | T1 TPS | Total TPS | T1 backends | Host CPU % | CPU wait s/s |
|---|---|---|---|---|---|---|---|---|
| Main | 1.43 | 8,978 | 5.74 | 132,567 | 141,540 | 16.00 | 67.40 | 0.00 |
| Sharded | 7.51 | 9,014 | 6.69 | 103,172 | 112,158 | 46.50 | 73.20 | 0.00 |
| Adaptive | 1.69 | 8,999 | 5.46 | 134,829 | 143,828 | 25.00 | 72.00 | 0.00 |
| Latency-aware | 1.50 | 8,985 | 6.63 | 100,773 | 109,772 | 19.00 | 70.40 | 0.00 |
| One-slot control | 1.77 | 8,986 | 6.35 | 117,856 | 126,801 | 18.00 | 74.00 | 0.00 |

| Policy | T2 p99 | T2 TPS | T3 p99 | T3 TPS | T4 p99 | T4 TPS | Pooled p99 |
|---|---|---|---|---|---|---|---|
| Main | 0.89 | 2,999 | 1.42 | 2,988 | 1.07 | 3,014 | 5.50 |
| Sharded | 4.29 | 3,001 | 4.89 | 3,004 | 3.30 | 3,005 | 6.67 |
| Adaptive | 1.69 | 2,992 | 1.16 | 2,982 | 1.50 | 3,010 | 5.45 |
| Latency-aware | 1.50 | 2,987 | 1.41 | 2,996 | 1.46 | 2,992 | 6.58 |
| One-slot control | 1.20 | 2,993 | 1.58 | 3,009 | 1.68 | 3,003 | 6.31 |

Paired changes use the median of five within-round percentage changes. Wins in parentheses count lower latency or higher throughput. Paced TPS depends mostly on the load generator.

| Policy | Reference | Small p99 | Small TPS | T1 p99 | T1 TPS | Total TPS |
|---|---|---|---|---|---|---|
| Adaptive | Main | +29.2% (1/5) | -0.3% (1/5) | +0.1% (2/5) | -0.2% (2/5) | -0.3% (2/5) |
| Latency-aware | Main | -0.1% (3/5) | -0.2% (1/5) | +16.6% (2/5) | -24.0% (1/5) | -22.4% (1/5) |
| One-slot control | Main | +24.6% (0/5) | +0.0% (3/5) | +5.4% (1/5) | -7.9% (1/5) | -7.4% (1/5) |
| Adaptive | Sharded | -73.9% (5/5) | -0.6% (2/5) | -18.5% (5/5) | +28.1% (5/5) | +26.0% (5/5) |
| Latency-aware | Sharded | -87.1% (4/5) | -0.5% (1/5) | -5.1% (3/5) | +15.6% (3/5) | +13.3% (3/5) |
| One-slot control | Sharded | -75.4% (5/5) | -0.3% (2/5) | -12.3% (5/5) | +14.2% (5/5) | +13.1% (5/5) |
| Latency-aware | One-slot control | -15.3% (3/5) | -0.0% (2/5) | +10.6% (1/5) | -14.9% (1/5) | -13.8% (1/5) |
| Latency-aware | Adaptive | -13.6% (4/5) | +0.2% (3/5) | +16.4% (2/5) | -8.3% (1/5) | -7.9% (1/5) |

### 400 / 70 / 25 / 5 at saturation

| Policy | Small p99 | Small TPS | T1 p99 | T1 TPS | Total TPS | T1 backends | Host CPU % | CPU wait s/s |
|---|---|---|---|---|---|---|---|---|
| Main | 6.99 | 57,223 | 34.55 | 27,839 | 85,062 | 15.00 | 71.20 | 0.00 |
| Sharded | 9.09 | 45,812 | 39.76 | 24,666 | 71,389 | 18.00 | 85.00 | 0.21 |
| Adaptive | 6.70 | 53,236 | 32.19 | 24,625 | 77,767 | 17.00 | 78.30 | 0.08 |
| Latency-aware | 8.34 | 58,479 | 34.28 | 27,039 | 85,517 | 16.00 | 70.60 | 0.05 |
| One-slot control | 6.51 | 53,151 | 28.80 | 22,305 | 75,456 | 16.50 | 72.50 | 0.00 |

| Policy | T2 p99 | T2 TPS | T3 p99 | T3 TPS | T4 p99 | T4 TPS | Pooled p99 |
|---|---|---|---|---|---|---|---|
| Main | 6.99 | 28,585 | 4.41 | 23,028 | 3.74 | 5,768 | 30.98 |
| Sharded | 9.09 | 22,995 | 5.44 | 18,092 | 4.77 | 4,607 | 32.37 |
| Adaptive | 6.70 | 26,705 | 4.38 | 21,395 | 3.81 | 5,331 | 28.59 |
| Latency-aware | 8.34 | 28,237 | 4.55 | 24,014 | 4.13 | 6,228 | 30.42 |
| One-slot control | 6.51 | 25,929 | 4.09 | 21,801 | 4.10 | 5,421 | 25.18 |

Paired changes use the median of five within-round percentage changes. Wins in parentheses count lower latency or higher throughput. Paced TPS depends mostly on the load generator.

| Policy | Reference | Small p99 | Small TPS | T1 p99 | T1 TPS | Total TPS |
|---|---|---|---|---|---|---|
| Adaptive | Main | +9.2% (2/5) | -7.0% (1/5) | +4.0% (2/5) | -11.9% (2/5) | -8.6% (1/5) |
| Latency-aware | Main | +6.4% (1/5) | -4.5% (1/5) | +2.8% (2/5) | -2.0% (2/5) | -5.2% (2/5) |
| One-slot control | Main | +1.7% (1/5) | +2.4% (3/5) | -1.4% (3/5) | +1.3% (3/5) | +2.0% (3/5) |
| Adaptive | Sharded | -24.5% (5/5) | +12.5% (5/5) | -4.3% (4/5) | -0.5% (2/5) | +8.0% (5/5) |
| Latency-aware | Sharded | -25.5% (3/5) | +15.4% (3/5) | -13.8% (4/5) | +5.4% (3/5) | +12.0% (3/5) |
| One-slot control | Sharded | -23.7% (4/5) | +16.0% (5/5) | -9.5% (4/5) | -10.0% (1/5) | +5.7% (4/5) |
| Latency-aware | One-slot control | +4.0% (2/5) | -3.7% (2/5) | +5.3% (2/5) | +9.7% (3/5) | +0.6% (3/5) |
| Latency-aware | Adaptive | -5.3% (3/5) | +2.6% (3/5) | -1.2% (3/5) | +6.0% (3/5) | +3.7% (3/5) |

## Sensitivity checks for 470 / 10 / 10 / 10 at saturation

The first comparison uses the same five-second window as the latency samples to estimate throughput from the sampled transactions. The second retains only same-round pairs with host CPU within five percentage points. Neither filter ensures equal access to physical CPUs.

| Policy | Reference | Window small TPS | Window T1 TPS | CPU pairs | Matched small p99 | Matched small TPS |
|---|---|---|---|---|---|---|
| Adaptive | Main | -15.4% (1/5) | +18.5% (4/5) | 4 | +12.0% (1/4) | -6.8% (1/4) |
| Latency-aware | Main | +2.3% (3/5) | +9.6% (4/5) | 3 | +9.1% (1/3) | +4.5% (2/3) |
| One-slot control | Main | +7.7% (4/5) | +21.1% (4/5) | 3 | +1.2% (1/3) | +6.9% (2/3) |
| Adaptive | Sharded | +9.7% (4/5) | -5.2% (1/5) | 2 | -20.4% (2/2) | +23.4% (2/2) |
| Latency-aware | Sharded | +28.5% (5/5) | -15.5% (1/5) | 2 | -19.0% (2/2) | +35.9% (2/2) |
| One-slot control | Sharded | +27.2% (5/5) | -9.3% (1/5) | 3 | -7.5% (2/3) | +36.6% (3/3) |
| Latency-aware | One-slot control | -5.0% (1/5) | +0.3% (3/5) | 5 | +1.2% (2/5) | -2.3% (1/5) |
| Latency-aware | Adaptive | +12.9% (5/5) | -7.6% (1/5) | 4 | -4.6% (3/4) | +7.5% (3/4) |

### Individual extreme-skew runs

| Round | Policy | Small p99 | Small TPS | T1 p99 | T1 TPS | T1 backends | Host CPU % | CPU wait s/s |
|---|---|---|---|---|---|---|---|---|
| 1 | Main | 3.824 | 44607 | 28.884 | 38818 | 16.0 | 70.5 | 0.451 |
| 1 | Adaptive | 4.416 | 39897 | 25.503 | 48795 | 24.0 | 71.0 | 0.47 |
| 1 | Latency-aware | 4.932 | 41541 | 34.613 | 40774 | 18.0 | 72.3 | 0.416 |
| 1 | Sharded | 6.29 | 30024 | 27.831 | 50868 | 33.0 | 73.2 | 0.484 |
| 1 | One-slot control | 5.819 | 38615 | 37.938 | 38710 | 19.0 | 71.6 | 0.466 |
| 2 | Adaptive | 4.618 | 27629 | 28.895 | 31906 | 24.0 | 99.9 | 0.029 |
| 2 | Sharded | 5.184 | 24264 | 22.359 | 33528 | 30.0 | 100.0 | 0.051 |
| 2 | Main | 3.973 | 30990 | 32.596 | 26627 | 16.0 | 100.0 | 0.031 |
| 2 | One-slot control | 4.02 | 33141 | 26.137 | 30167 | 19.0 | 99.9 | 0.048 |
| 2 | Latency-aware | 4.333 | 32391 | 31.426 | 29010 | 18.0 | 99.5 | 0.125 |
| 3 | Sharded | 5.817 | 24748 | 32.793 | 31947 | 30.0 | 87.2 | 0.161 |
| 3 | One-slot control | 3.493 | 41564 | 30.043 | 37105 | 19.0 | 75.0 | 0.396 |
| 3 | Adaptive | 4.216 | 37479 | 28.827 | 42516 | 25.0 | 79.2 | 0.321 |
| 3 | Latency-aware | 3.954 | 41534 | 30.261 | 38380 | 18.0 | 75.8 | 0.374 |
| 3 | Main | 3.883 | 38631 | 32.402 | 30599 | 16.0 | 81.5 | 0.433 |
| 4 | One-slot control | 2.581 | 73752 | 10.035 | 69079 | 19.0 | 41.0 | 0.001 |
| 4 | Latency-aware | 2.612 | 70540 | 10.727 | 65652 | 18.0 | 45.8 | 0.001 |
| 4 | Sharded | 2.55 | 51330 | 8.921 | 82006 | 30.0 | 37.6 | 0.001 |
| 4 | Main | 2.542 | 63436 | 13.21 | 53809 | 16.0 | 54.0 | 0.001 |
| 4 | Adaptive | 2.679 | 53587 | 17.838 | 58633 | 25.0 | 62.2 | 0.002 |
| 5 | Latency-aware | 2.539 | 62703 | 12.37 | 57631 | 18.0 | 55.8 | 0.001 |
| 5 | Main | 2.902 | 59681 | 12.807 | 52100 | 16.0 | 56.5 | 0.001 |
| 5 | One-slot control | 2.682 | 73475 | 10.733 | 67227 | 19.0 | 57.2 | 0.001 |
| 5 | Adaptive | 2.62 | 62735 | 10.684 | 67321 | 25.0 | 58.7 | 0.001 |
| 5 | Sharded | 2.738 | 57580 | 9.651 | 69569 | 30.0 | 65.9 | 0.001 |



## Experimental design

The release builds run on two logical CPUs (4–5) in a shared Linux VM on Windows. PostgreSQL 15 uses CPUs 1–2, four pgbench drivers and the mock resolver use CPU 3, and metrics collection uses CPU 6. The 60-connection budget is shared across four databases with distinct tenant identities. Each driver uses prepared read-only pgbench queries over plaintext loopback. Client counts represent open sessions. The share of completed transactions can be very different from the share of sessions.

### Policies

* **Main** runs Tokio with two threads and one synchronized pool directory. With 60 slots and four keys, the steady allocation is 15 each. This binary is from f504e42. The diff to 668fe26 is documentation only.
* **Sharded Tokio** is the previous two-shard prototype with work stealing and demand-based redistribution. Each session stays on one shard. Both shards use the same overall admission limit.
* **Adaptive** uses a single shared pool. At each quota update, it estimates demand from active and waiting sessions and the recent active peak. A tenant can lend up to a quarter of its equal allowance, rounded down. With four active keys this preserves 12 slots each. For 470 / 10 / 10 / 10 the nominal allocation can reach 24 / 12 / 12 / 12.
* **Latency-aware** uses that same pool and pressure estimate, with a one-slot lending limit. A tenant qualifies to borrow when it has excess demand and sustained queue delays. A delayed tenant cannot donate. The nominal allocation can reach 18 / 14 / 14 / 14.
* **One-slot control** uses the same one-slot limit without checking delays, to separate the reserve size from the latency signal. All three experimental shared modes use the same instrumented binary and sample identically. The control and latency-aware policy can make the same decision when the busiest tenant always has a deep queue.

The experimental policies leave equal limits in place when aggregate eligible demand above the equal share cannot use the full proposed loan. When the budget cannot cover every key, the existing rotating fair allocator handles scarcity. The controller lowers limits before raising them. An observed PostgreSQL connection count is a snapshot of actual backends, including probes and connections draining after a limit change. It is not a direct measurement of the configured limit. Slots are shared by pool key, which maps to one tenant per key in this fixture.

### What the latency signal measures

Every 32nd successful queued lease grant is timed from its first miss to resumption. A key is marked delayed if at least four samples were collected and at least 10% took 2 ms or more. The counters reset when read by the quota controller. These are experimental thresholds. They do not measure query execution, client network delay, abandoned checkouts or every unqueued checkout. If a smaller tenant can check out immediately but waits longer for PostgreSQL under heavier load, the policy cannot detect that slowdown. The public-facing p99 in this report comes from pgbench.

### Measurement and validity

Each workload uses five rounds. Each policy occupies every position once. The ordering changes between rounds. Saturated drivers issue another transaction after each completion. For the mixed case, tenant 1 stays saturated while each of the other three drivers targets 3,000 TPS. Paced latency includes scheduling lag.

* Each pgbench process runs for ten seconds. Per-tenant throughput is pgbench's reported TPS excluding initial connection time. To check startup effects, the sensitivity table also estimates TPS from samples in the latency window.
* For p99, 15% of transactions are sampled and completions between seconds 3 and 8 are retained. The nearest-rank percentile is computed per tenant before taking the worst of tenants 2–4. Pooled p99 weights transactions by completion frequency. Paired percentages use the median of within-round ratios. They can differ from ratios of the median values.
* The harness checks transaction failures, login duration, presence of all four databases and the upstream budget in four snapshots. The CPU wait column sums proxy-thread runnable delays from Linux schedstat, divided by elapsed time. Windows utilization is sampled every two seconds. Neither measure captures all sources of host interference. No CPU is physically reserved.
* The initial mixed trials carried a rate setting over to the next build's hot tenant. All 25 original mixed trials were excluded. The two saturation cases clear pacing before each workload and do not set it. The corrected mixed driver clears pacing for every tenant, verifies that tenant 1 exceeds 6,000 TPS and that the others each achieve 2,700–3,300. Only the separate corrected mixed log contributes to the mixed results. Only valid trials are included here.
* The sample size is five paired observations per comparison. The benchmark covers steady prepared lookups, without changing query costs, write locks, abrupt tenant arrivals or long-lived transactions. A repeated win is evidence for this fixture, not a production guarantee.

### Prototype and verification

See [the spike instructions](README.md) for builds and fixture dependencies.

The reserve test failed on equal allocation before implementation. Formatting passed and cargo test --locked -p pgprox-pool -p pgprox --lib passed 792 tests, with two ignored. No production configuration or default was changed. No workspace-wide coverage or CI gate was run. The experimental environment selector and sample thresholds need production design and validation before merging.
