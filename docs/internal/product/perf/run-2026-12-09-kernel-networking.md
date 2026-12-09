# Run 2026-12-09: where pgprox's kernel time goes, and what cuts it

`M105`. After `M103`, about 20 of pgprox's 27 to 30 µs of CPU per `pgbench -S`
transaction is kernel time. This run asked which of the usual kernel-side
techniques removes any of it: a Unix-domain socket to a co-located Postgres,
io_uring (plain, and with a submission-polling thread), one listener per core,
busy polling, and kernel TLS. It kept the one that measured, for the non-FIPS
and FIPS builds alike, since none of it touches crypto.

## The short answer

pgprox's kernel time is the floor for relaying bytes over loopback TCP, not
overhead it adds on top. A twenty-line byte relay with no parsing, no pool and
no auth pays 19.5 µs of kernel time per transaction on the same box. pgprox
pays 21. It makes the minimum number of socket calls, two receives and two
sends per transaction, the same as PgBouncer. io_uring removes syscall entries
and nothing else, and the entries are not where the time is: an io_uring relay
measured the same as an epoll one. A Unix-domain socket to Postgres saves about
2 µs of proxy CPU and about 6 µs across the host per transaction, and only
when Postgres runs on the same host. That is the one change taken.

What is left between pgprox and the floor is user space: about 6 µs per
transaction against the relay's 2.

## Setup

One 4-vCPU cloud container (a Firecracker VM, kernel 6.18, no hardware
performance counters), everything native. Postgres 16 from apt, its socket in
`/tmp/pgsock`, its processes pinned to CPUs 1 and 2. PgBouncer from apt with
`deploy/compare/pgbouncer.ini`'s settings. pgprox at `M103.0` plus this
change, `--release`, mock sidecar, plaintext, one tokio worker, pinned to
CPU 0. `pgbench -S`, scale 1, `-c 8 -j 4`, 8 s per measurement, pinned to
CPU 3.

One worker and pinning are deliberate. The question is what the data path
costs in the kernel, and a multi-threaded runtime adds wakeups between its own
threads (`M100` measured those) that would sit on top of every arm alike and
widen the noise.

CPU per transaction is `utime` and `stime` from `/proc/<pid>/stat` over the
transactions `pgbench` reported. Host CPU is the same from `/proc/stat` for
the whole machine, `pgbench` included. Every round runs every arm in the same
window; six rounds, medians reported. Without hardware counters this box
cannot count kernel instructions, so wall-clock CPU is the only measure, and
about 2 µs is the noise floor.

The relay is a stand-alone spike, not in this tree: one thread, a 16 KiB
buffer per direction, read whatever arrives and write it whole, in three
styles. `tokio` is a current-thread runtime with one task per client, which is
pgprox's own I/O shape. `uring` is one io_uring with recv and send operations,
submitting and waiting in one `io_uring_enter` per loop, with
`COOP_TASKRUN` and `SINGLE_ISSUER`. `uring-sqpoll` adds a kernel thread that
polls the submission queue, so the loop makes no syscalls at all. The source
and the scripts are in the project's shared bench files under
`pgproxy-bench/kernel-net/`, outside this repository; the description here is
enough to rebuild the relay, which is about 150 lines.

## Syscalls per transaction

`strace -c` over 20,000 transactions, 8 clients.

| | `recvfrom` | `sendto` | `epoll_wait` | `futex` |
| --- | --- | --- | --- | --- |
| pgprox, four workers | 2.0 | 2.0 | 0.29 | 0.71 |
| pgprox, one worker | 2.0 | 2.0 | 0.30 | 0.01 |
| PgBouncer | 2.0 | 2.0 | 0.22 | 0 |

Two receives and two sends is the minimum for a relay: the query in from the
client and out to Postgres, the answer in from Postgres and out to the client.
`M104.0` got pgprox there. The futex calls with four workers are tokio waking
an idle worker, which `M100` measured and found cost about what four
PgBouncer processes pay for the same reason.

## Where the kernel time is

`perf record -g` (software clock) on pgprox with four workers: a quarter of
all samples land under `tcp_sendmsg` → `__tcp_transmit_skb` →
`__local_bh_enable_ip` → `sock_def_readable`. That is loopback delivering the
segment to the peer, running the peer's TCP receive path and waking the peer,
all charged to the sender. Over a real network the receiving host does that
work, so loopback overstates what a proxy pays; it overstates it for every
proxy alike.

## CPU per transaction, 6 rounds

µs, medians, with the range of total CPU in brackets.

| arm | mode | total | user | sys | host | tps |
| --- | --- | --- | --- | --- | --- | --- |
| pgprox, TCP to Postgres | simple | 27.1 (26.7–29.8) | 6.2 | 21.0 | 85.8 | 35,000 |
| pgprox, Unix socket | simple | 25.9 (24.6–27.3) | 6.7 | 19.2 | 80.7 | 36,100 |
| relay, tokio, TCP | simple | 21.5 (20.9–22.0) | 2.1 | 19.5 | 74.9 | 42,200 |
| relay, io_uring, TCP | simple | 21.5 (21.4–24.0) | 2.0 | 19.6 | 75.3 | 42,100 |
| relay, io_uring + SQPOLL, TCP | simple | 22.0 (21.1–23.1) | 2.2 | 20.0 | 77.9 | 40,300 |
| relay, tokio, Unix | simple | 22.2 (21.0–23.4) | 2.1 | 20.0 | 79.1 | 40,200 |
| relay, io_uring, Unix | simple | 22.4 (21.5–22.8) | 2.1 | 20.3 | 78.9 | 40,200 |
| pgprox, TCP to Postgres | extended | 29.5 (28.1–31.8) | 8.5 | 21.0 | 94.2 | 31,900 |
| pgprox, Unix socket | extended | 27.2 (26.7–28.6) | 7.9 | 19.3 | 87.2 | 34,600 |
| relay, tokio, TCP | extended | 21.6 (20.7–22.5) | 2.1 | 19.4 | 78.9 | 39,500 |
| relay, io_uring, TCP | extended | 21.5 (21.3–24.4) | 2.2 | 19.4 | 78.6 | 39,300 |
| relay, io_uring + SQPOLL, TCP | extended | 21.1 (20.7–22.6) | 2.0 | 19.6 | 78.8 | 41,100 |
| relay, tokio, Unix | extended | 21.9 (21.2–22.5) | 2.0 | 19.9 | 81.2 | 38,200 |
| relay, io_uring, Unix | extended | 21.5 (21.2–23.8) | 2.3 | 19.2 | 80.1 | 39,300 |

The relay never authenticates and Postgres sees one plain connection per
client, so the relay arms are a floor for the data path, not a proxy to
compare pgprox against feature for feature.

An earlier four-round run of the two pgprox arms alone gave the same
direction with a larger gap: about 2.5 µs of proxy CPU, 5 to 10 µs of Postgres
CPU and 10 to 13 µs of host CPU per transaction in the Unix socket's favour.

## What each technique did

**Unix-domain socket to Postgres: taken.** About 2 µs of kernel time in the
proxy per transaction, and about 6 µs across the whole host, proxy included,
since the Postgres end skips the TCP stack too. Throughput on the one
proxy core rose 3 to 9%. The bare relay showed the opposite direction, its Unix arms
0.3 to 0.7 µs slower than its TCP arms, and pgprox's own saving of 1.2 to
2.3 µs is at this box's noise floor. So the honest reading is "small and
consistent in pgprox, not reproduced in the relay", not a measured constant. It costs nothing to a deployment that does not use
it: a host that starts with `/` is a socket directory, the libpq convention,
and nothing else changes. It only applies where Postgres runs on the same
host as the proxy, which a multitenant fleet usually does not.

Review of the first version found two reasons the token service alone should
not be able to turn it on: a socket path names a different machine on every
node, though the fleet keys one cap on the string, and Postgres often admits
`local` connections by `peer` or `trust`, by the proxy's operating-system user
rather than by the password the token service returned. So a node dials only
directories it was started with `--upstream-socket-dir` for.

**io_uring: no saving.** Plain io_uring matched epoll within noise in both
modes, over TCP and over a Unix socket. The submission-polling variant did
no better per transaction and keeps a kernel thread spinning: `top` showed it
at 80% of a core under this load, and it spins whenever the ring is idle for
up to the idle timeout. pgprox makes four and a third syscalls per transaction,
and removing all of them, as SQPOLL does, moved nothing measurable: the time
is in the TCP stack those calls enter, which io_uring enters just the same. Adopting it
would also mean a different runtime (monoio, glommio or tokio-uring) under
pgprox and under every library it uses for sockets: tonic for the sidecar,
hyper for the admin API, tokio-rustls for TLS. Not recommended.

**One listener per core, pinned: not re-measured.** `M100` ran four PgBouncer
processes on `SO_REUSEPORT` against pgprox's runtime and found the per-core
layout pays as many or more context switches per transaction, because they
track idle threads, not the runtime. Nothing here changes that reading.

**Busy polling: not applicable.** `SO_BUSY_POLL` and `net.core.busy_poll`
poll a network card's receive queue, so they do nothing on loopback or on a
Unix socket, and on a real card they trade a spinning core for latency, the
same trade as SQPOLL. It is a host setting a deployment can turn on, not a
change to pgprox.

**Kernel TLS: not measurable here, and not recommended yet.** This kernel
offers no `tls` upper-layer protocol (`tcp_available_ulp` lists only `mptcp`),
so it could not be tried. On paper it saves one user-space copy per record,
because the encryption is the same AES-GCM either way. Its large win, splicing
bytes between two sockets without reading them, does not apply to a proxy
that parses every frame. For FIPS it moves the bulk cipher into the kernel's
crypto module, which then needs its own validation, so a FIPS build would keep
it off. Worth revisiting only for TLS-heavy deployments on a kernel that has
it, behind a non-FIPS feature.

**Congestion control.** `bbr_main` is 0.6% of pgprox's samples on this box,
whose default is BBR. That is a host setting too, and on loopback not
meaningful; noted, not measured.

## What would cut more

The kernel side has no more large items. What is left over the relay floor is
user space, about 4 to 6 µs per transaction, which `M102` and `M103` have been
working down, and the multi-threaded runtime's wakeups (about 0.7 futex calls
per transaction), which `M100` measured and decided against chasing.

Clients can also reach pgprox over a Unix socket when the application runs on
the same host, which would take the client leg off the TCP stack the same way.
pgprox does not listen on one today; that is a feature, not a tuning change,
and this run did not measure it.
