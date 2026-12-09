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
28,700 instructions for the whole process (`M102`'s own run, on another day,
read 28,900), and `SipHash` was about 2,100 of them:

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

**A key a peer chooses gets a hasher with a secret seed, and foldhash is the
default one.** `pgprox_core::hash::Seeded` is foldhash's quality variant.
Its shared seed is drawn from the operating system once per process, and
each map draws a per-map seed of its own when it is built, the way `std`'s
`RandomState` does; both draws go through `std::hash::RandomState`, which
takes its keys from the operating system. It is not foldhash's own
`RandomState`, whose global seed comes from addresses and the clock and not
from the operating system. `RandomState` still meets the rule, and the maps
off the per-transaction path that use it stay as they are.

**A `PoolKey` hashes itself once, when it is built, and carries the value.**
It is hashed under one seeded state for the whole process, not a per-map one,
because the same key is looked up in several maps.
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
- **The flooding defence is now against precomputation only.** `SipHash` is
  a pseudo-random function with a security argument: without the key, its
  outputs give an attacker nothing usable even after many observations.
  foldhash disclaims exactly that. Its README says it "does not claim to
  provide HashDoS resistance against interactive attackers", that deriving
  its secrets from direct observation of hash outputs is trivial, and that
  deriving them from timing or hash table iteration is feasible. pgprox
  never shows a hash to a client, so what remains is timing. Its seed does
  defeat the precomputed collision sets that broke unseeded hashes, and
  MurmurHash and CityHash, which were seeded too, show that a seed alone has
  failed before. If that matters for a deployment, going back is a change to
  `Seeded` and to the one state `PoolKey` hashes under.
- **Every pool map shares one seed for the life of the process.** foldhash's
  own minimal defence partly relies on each table having its own seed, and
  `Seeded` keeps that for statement maps, but a `PoolKey` is hashed before it
  is known which map it will go in. A collision set found by timing one pool
  map would hold for every pool map until the process restarts. What bounds
  that is who can create pool keys: only the sidecar, for a token it
  accepted.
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
- Each `Seeded` map is 16 bytes larger than a `RandomState` one would be,
  and building one costs a `SipHash` over eight bytes for its per-map seed.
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

**ahash.** Seeded and fast, and on CPUs with AES instructions its AES path is
a stronger mix than foldhash's multiply. Its dependencies are already in the
lock file, so it would cost the tree little. It lost on two smaller points:
its output and its strength change with the build's target features, so the
same binary built two ways behaves two ways, and its fallback path is a
folded multiply much like foldhash's anyway. foldhash behaves the same on
every target and is the hasher `hashbrown` defaults to, so it is the one
most likely to have a flaw found and fixed in public.

**gxhash or rapidhash.** These are faster again on short keys, and their
claims about chosen keys are no weaker than foldhash's: all three are fast
hashes with a seed and none claims resistance to an interactive attacker.
They lost on fit rather than strength. gxhash needs AES and SSE2 at build
time, which every target this builds for would then have to have, and rapidhash is newer and less widely used, so a flaw in it is
less likely to have been found yet. With the pool key hashed once, the speed
difference between any of these is a few instructions a transaction.

**`IssuedIds` for `PoolKey`, on the grounds that the sidecar and not the
client chooses it.** This is the cheapest option, with no seed at all. It
lost because a tenant chooses its claims, and its claims choose what the
sidecar resolves. That makes the key peer-influenced, so it fails the
"who chooses the key" test even though it passes through the sidecar.
