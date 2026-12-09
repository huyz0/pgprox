# 0033. Keys a peer chooses hash with a seeded foldhash, and a pool key hashes once

Status: accepted

## Context

`pgprox_core::hash` and `security.md` held one rule for map keys: a key a
peer chooses keeps `RandomState`, which is `SipHash` under a per-process
seed, and only a key this process issues may use the cheap unseeded
`IssuedIds`. The rule exists to stop hash flooding: a client that can
predict which keys collide sends many of them, every lookup in that bucket
becomes a scan, and the node spends its CPU on that bucket for every
connection it serves.

After `M102`, callgrind put an extended-protocol `pgbench -S` transaction at
28,700 instructions for the whole process, and `SipHash` was about 2,100 of
them:

| Key | Lookups per transaction | Instructions each | Per transaction |
| --- | --- | --- | --- |
| `PoolKey` (server, database, role) | 3: borrow, release, return | about 490 | about 1,460 |
| a session's statement name | 4: `Parse`, then `Bind` and its lookups | about 160 | about 630 |

Each `PoolKey` lookup hashed three strings from scratch. The key never changes
once built, so the same value was being recomputed three times a transaction
for every client on the node.

Two questions made this a decision and not a refactor. Is a faster seeded
hasher acceptable where the rule said `SipHash`? And can a key carry its hash
without weakening the seed, which is the part that defends against flooding?

### The threat, for this proxy

- **Where pgprox runs.** pgprox is normally deployed behind a firewall, and
  only the operator's own services can reach it. An outside attacker would
  first have to get onto that network.
- **Keys exist only after authentication.** A `PoolKey` is built from the
  `Backend` the sidecar returned for a valid token, never from startup bytes
  directly. To create a new key a client needs a token the sidecar accepts
  and a resolution the sidecar is willing to give. Statement names are per
  session and also come only after authentication.
- **Pools are few and capped.** The pool map holds one entry per distinct
  backend the sidecar has handed out, and each server's connection cap
  bounds what each entry can hold. A flood of distinct pool keys means a
  flood of distinct backends from the sidecar, which the operator controls.
- **The case that remains is multi-tenant JWT.** When one node serves several
  tenants, a tenant is only partly trusted and could be the attacker. It can
  choose statement names freely, and it can choose its pool keys only as far
  as its tenant's claims let the sidecar resolve them.

## Decision

**A key a peer chooses gets a hasher with a secret per-process seed, and
foldhash is the default one.** `pgprox_core::hash::Seeded` is foldhash's
quality variant. Its seed comes from the operating system once per process,
by way of two `std::hash::RandomState` instances: 64 bits for foldhash's
shared seed and 64 for the per-hasher seed. It is not foldhash's own
`RandomState`, whose global seed comes from addresses and the clock and not
from the operating system. `RandomState` still meets the rule, and the maps
off the per-transaction path that use it stay as they are.

**A `PoolKey` hashes itself once, when it is built, and carries the value.**
Its fields are private so the cached hash cannot go stale. Its `Hash` writes
only that value, and a map keyed on it uses `pgprox_core::hash::Prehashed`,
which buckets on that value directly. The seed is still applied: it is applied
once per key and not once per lookup. Equality compares the cached hash
first and then all three fields, so two pools whose hashes collide stay two
pools.

**A session's statement names and a connection's held global names use
`Seeded`.**

## Consequences

- An extended-protocol transaction went from about 28,700 instructions to
  about 26,900, under the same callgrind run as `M102`. Nearly all of the
  difference is the 2,100 that `SipHash` was spending.
- **The flooding defence is now practical, not proven.** `SipHash` is a
  pseudo-random function with a security argument: without the key, its
  outputs give an attacker nothing usable even after many observations.
  foldhash makes no such claim. Its seed defeats the precomputed collision
  sets that broke unseeded hashes, but nobody has shown it resists an
  adaptive attacker who measures timings. MurmurHash and CityHash were
  seeded too, and both turned out to have collisions that held for every
  seed. If foldhash turns out the same way, this decision is wrong, and
  going back is a one-line change to `Seeded`.
- What limits the damage if that happens: the deployment is firewalled, the
  keys exist only after authentication, and pool keys come from the sidecar.
  Statement names are the largest exposure: a tenant can choose as many as it
  likes within its own session, and a collision chain there slows that
  tenant's own session and the worker thread it runs on.
- A `PoolKey` is hashed once per borrow, when `Backend::pool_key` builds it,
  and not once per login. Building it at login would mean storing the key in
  `Backend` or `Grant`, which is about thirty struct literals across the
  workspace, to save one foldhash over three short strings, roughly a hundred
  instructions. That is left for a later change if a profile shows it.
- `PoolKey`'s fields became accessors: `server()`, `database()`, `user()`.
  `PoolKey::from_parts` builds one from string handles the caller already
  holds, which is what `Backend::pool_key` uses.
- The two hashes of a `PoolKey` differ between processes. Ordering and
  `Debug` ignore the hash, so two nodes still list their pools in the same
  order and a log line does not change between restarts.
- A new dependency, `foldhash` 0.1, with no default features and no
  dependencies of its own. It was already in the lock file through another
  crate, and its licence (Zlib) is on the allow list.

## Alternatives rejected

**Keep `SipHash` and cache its result in the key.** This keeps the
pseudo-random-function guarantee and gets most of the saving, because the
three per-transaction lookups would each cost nothing. It lost because it
leaves the statement-name maps on `SipHash`, about 630 instructions a
transaction, and after the cached key a seeded foldhash costs only a fraction
of `SipHash`'s already small remaining share. If foldhash's protection is ever
in doubt, this is the fallback: `Seeded` would become `RandomState` and the
cached `PoolKey` hash would keep its saving.

**ahash.** Seeded and fast, with an AES-based path on CPUs that have the
instructions. It was a reasonable choice. It lost on footprint: it brings
`zerocopy`, `once_cell` and `getrandom` features into the tree and changes
behaviour depending on the build's target features. foldhash has no
dependencies and is the default hasher in `hashbrown`, which `std`'s maps are
built on.

**gxhash or rapidhash.** These are faster again on short keys. They lost
because their designs aim for speed over resistance to chosen keys, and the
keys in question here are exactly the ones a client chooses. gxhash also needs
AES and SSE2 at build time.

**`IssuedIds` for `PoolKey`, on the grounds that the sidecar and not the
client chooses it.** This is the cheapest option, with no seed at all. It
lost because a tenant chooses its claims, and its claims choose what the
sidecar resolves. That makes the key peer-influenced, so it fails the
"who chooses the key" test even though it passes through the sidecar.
