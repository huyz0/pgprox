//! The hashers this workspace's maps use, and the rule for choosing one.
//!
//! # The rule
//!
//! **Who chooses the key decides which hasher it gets.** A key a peer chooses,
//! or that is computed from something a peer chose, needs a hasher with a
//! secret per-process seed, because that seed is what stops a client filling
//! one bucket with a thousand collisions and turning a lookup into a scan. A
//! key this process hands out gets [`IssuedIds`] instead, because there is
//! nobody to defend against and even a fast keyed hash is not free.
//!
//! For a peer's key the workspace has two seeded hashers, and either meets the
//! rule:
//!
//! - [`Seeded`], foldhash under a shared seed drawn from the operating system
//!   once per process and a per-map seed drawn the same way. The default for a
//!   new map, and the one for a map on the per-transaction path.
//! - `RandomState`, which is `SipHash` under a per-process seed. Stronger on
//!   paper, several times the cost on a short key, and still what the maps
//!   nobody has needed to move use.
//!
//! ADR 0033
//! (`docs/internal/product/decisions/0033-peer-keys-hash-with-a-seeded-foldhash-computed-once.md`)
//! is why foldhash's seed is enough here: what it gives up against `SipHash`,
//! and the deployment and the caps that make that acceptable.
//!
//! A key that is hashed on every transaction and built once per borrow can do
//! better than either: [`crate::ids::PoolKey`] computes a foldhash under the
//! process's secret seed once, when it is built, and carries it. A map keyed
//! on it uses [`Prehashed`], which passes that value through. The key is still
//! hashed under a secret seed; it is hashed once instead of once per lookup,
//! and every pool map shares that one seed instead of each having its own.
//!
//! It is a rule about the key and not about the map. The same map type appears
//! on both sides of it:
//!
//! | Key | Hasher | Why |
//! | --- | --- | --- |
//! | [`crate::pool::UpstreamId`] | [`IssuedIds`] | a `u64` counter this node increments |
//! | [`crate::ids::ConnId`] | [`IssuedIds`] | a random secret this node draws for each client |
//! | `CacheKey` | `RandomState` | holds the client's SQL, database and role |
//! | [`crate::ids::PoolKey`] | [`Prehashed`] over the seeded hash it carries | holds the database and user a grant resolved to |
//! | a session's statement name | [`Seeded`] | the name the client chose |
//! | a prepared statement's global name | [`Seeded`] | derived from SQL the client chose |
//!
//! A `ConnId` is the cancel key, and a client can send any value it likes in a
//! `CancelRequest`. That is a lookup, though, and a lookup cannot fill a
//! bucket: every key in these maps was inserted by this node, from its own
//! entropy, for a connection it accepted. `M102.3` moved the session table
//! and the cancel registry over; together they hashed a `ConnId` five times
//! a transaction.
//!
//! The last two rows are the ones worth reading twice. Both are values this
//! process computes, and neither is a value this process *chooses*: a client
//! that picks its own statement names picks what goes into the hash, and a hash
//! of peer input is peer input.
//!
//! # What it is worth
//!
//! `SipHash` over an `UpstreamId` was 174 instructions of `acquire_and_release`'s
//! 443, which is 39% of the pool's per-statement cost spent defending an
//! integer this node made up. `M30.3`.
//!
//! `SipHash` over a `PoolKey` was about 490 instructions a lookup and three
//! lookups a transaction, and over a session's statement names about 160 a
//! lookup and four a transaction: about 2,100 of an extended-protocol
//! transaction's 28,700. `M103`.
//!
//! # What this is not
//!
//! [`IssuedIds`] is not a general-purpose fast hasher, and not something to
//! reach for because a map looked slow in a profile. The argument for it is
//! entirely about who supplies the key, and a map that fails that test does
//! not get it however much it would gain. [`Seeded`] is the fast hasher for
//! everything else.

use std::hash::{BuildHasher, BuildHasherDefault, Hasher};
use std::sync::OnceLock;

use foldhash::SharedSeed;
use foldhash::quality::{FoldHasher, SeedableRandomState};

/// The hasher [`IssuedIds`] builds.
///
/// Deterministic and unseeded, which is the whole point and is also why it must
/// never see a key a peer picked: two keys that collide here collide on every
/// node and in every process, forever.
#[derive(Default, Clone, Copy, Debug)]
pub struct IssuedIdHasher(u64);

/// [`std::hash::BuildHasher`] for a map keyed on something this process issued.
///
/// ```
/// use std::collections::HashMap;
///
/// use pgprox_core::hash::IssuedIds;
/// use pgprox_core::pool::UpstreamId;
///
/// let mut open: HashMap<UpstreamId, &str, IssuedIds> = HashMap::default();
/// open.insert(UpstreamId(7), "primary");
///
/// assert_eq!(open.get(&UpstreamId(7)), Some(&"primary"));
/// assert_eq!(open.get(&UpstreamId(8)), None);
/// ```
pub type IssuedIds = BuildHasherDefault<IssuedIdHasher>;

/// Sebastiano Vigna's `splitmix64` finalizer.
///
/// Two multiplies and three xor-shifts, and every output bit depends on every
/// input bit. That last part is the requirement rather than a nicety: a
/// `HashMap` takes the bucket from the low bits and its control byte from the
/// top seven, so a mixer that only scrambles one end puts every key with the
/// same low bits in the same bucket.
///
/// It is not a keyed hash and does not pretend to be. See the module docs for
/// the one condition under which that is acceptable.
const fn mix(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

impl Hasher for IssuedIdHasher {
    fn finish(&self) -> u64 {
        mix(self.0)
    }

    /// The path a `&str` or a `&[u8]` key takes.
    ///
    /// Correct rather than tuned. Nothing this hasher is for hashes bytes, and
    /// a key that does should be asking whether it belongs here at all, so this
    /// exists to make the implementation total rather than to be fast.
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let mut word = [0_u8; 8];
            word.copy_from_slice(chunk);
            self.write_u64(u64::from_ne_bytes(word));
        }

        let mut tail = [0_u8; 8];
        let rest = chunks.remainder();
        tail[..rest.len()].copy_from_slice(rest);
        // The length goes in, so `[1]` and `[1, 0]` are different keys.
        self.write_u64(u64::from_ne_bytes(tail) ^ bytes.len() as u64);
    }

    /// Where every key this hasher exists for arrives.
    ///
    /// The mixing happens in [`IssuedIdHasher::finish`] rather than here, so a
    /// single-field key costs one rotate, one xor and one multiply on the way
    /// in and the finalizer once on the way out.
    fn write_u64(&mut self, n: u64) {
        // Rotate before combining so two fields written in the other order do
        // not produce the same state.
        self.0 = (self.0.rotate_left(17) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }

    fn write_u8(&mut self, n: u8) {
        self.write_u64(u64::from(n));
    }

    fn write_u16(&mut self, n: u16) {
        self.write_u64(u64::from(n));
    }
}

/// [`std::hash::BuildHasher`] for a map keyed on something a peer chose.
///
/// foldhash's quality variant. Its shared seed is drawn once per process from
/// the operating system, by way of `std`'s own `RandomState`, which takes its
/// keys from it. Each map then gets a per-map seed of its own on top, drawn the
/// same way when the map is built, as `std`'s `RandomState` does: a collision
/// set found against one map says nothing about the next session's.
///
/// Not foldhash's own `RandomState`, whose seed comes from addresses and the
/// time rather than from the operating system. ADR 0033.
///
/// ```
/// use std::collections::HashMap;
///
/// use pgprox_core::hash::Seeded;
///
/// let mut prepared: HashMap<String, u32, Seeded> = HashMap::default();
/// prepared.insert("stmt_1".to_owned(), 1);
///
/// assert_eq!(prepared.get("stmt_1"), Some(&1));
/// ```
#[derive(Clone, Copy, Debug)]
pub struct Seeded(SeedableRandomState);

impl Default for Seeded {
    /// A fresh per-map seed under the process's shared one.
    fn default() -> Self {
        Self(SeedableRandomState::with_seed(
            os_seeded_u64(),
            shared_seed(),
        ))
    }
}

impl BuildHasher for Seeded {
    type Hasher = FoldHasher;

    fn build_hasher(&self) -> FoldHasher {
        self.0.build_hasher()
    }
}

/// One `u64` the operating system's randomness decided.
///
/// `RandomState::new` takes its keys from the operating system once per thread
/// and steps them for each instance after that; hashing through one is what
/// turns a stepped key into an unrelated value.
fn os_seeded_u64() -> u64 {
    std::hash::RandomState::new().hash_one(0x5eed_u64)
}

/// The shared half of every [`Seeded`] seed, drawn on first use.
fn shared_seed() -> &'static SharedSeed {
    static SHARED: OnceLock<SharedSeed> = OnceLock::new();
    SHARED.get_or_init(|| SharedSeed::from_u64(os_seeded_u64()))
}

/// The one seeded state every [`crate::ids::PoolKey`] in this process is
/// hashed under.
///
/// One for the whole process rather than one per map, because the key is
/// hashed once when it is built and then looked up in several maps. The
/// cost is that a collision set against one pool map holds against all of
/// them for the life of the process; ADR 0033 says why that is acceptable for
/// a key the sidecar resolves.
pub(crate) fn process_seeded() -> &'static SeedableRandomState {
    static STATE: OnceLock<SeedableRandomState> = OnceLock::new();
    STATE.get_or_init(|| SeedableRandomState::with_seed(os_seeded_u64(), shared_seed()))
}

/// The hasher [`Prehashed`] builds.
///
/// Passes through the one `u64` a key that carries its own hash writes.
#[derive(Default, Clone, Copy, Debug)]
pub struct PrehashedHasher {
    hash: u64,
    written: bool,
}

/// [`std::hash::BuildHasher`] for a map keyed on something that hashed itself.
///
/// For a key whose `Hash` writes a single `u64` it computed under a secret
/// seed when it was built, which is [`crate::ids::PoolKey`]. The map then does
/// no hashing of its own: the value it buckets on is the seeded hash, which is
/// already as unpredictable as it is going to get.
///
/// Only for such a key. One whose `Hash` writes bytes still gets a seeded
/// hash, through [`PrehashedHasher::write`], so a misuse costs speed and not
/// the defence; one that writes several integers gets them folded together
/// unkeyed, which is not a defence at all.
///
/// ```
/// use std::collections::HashMap;
///
/// use pgprox_core::hash::Prehashed;
/// use pgprox_core::ids::{PoolKey, ServerId};
///
/// let key = PoolKey::new(ServerId::new("db-1", 5432), "tenant_acme", "acme_app");
/// let mut pools: HashMap<PoolKey, u32, Prehashed> = HashMap::default();
/// pools.insert(key.clone(), 60);
///
/// assert_eq!(pools.get(&key), Some(&60));
/// ```
pub type Prehashed = BuildHasherDefault<PrehashedHasher>;

impl Hasher for PrehashedHasher {
    fn finish(&self) -> u64 {
        self.hash
    }

    /// Where a key that carries its own hash arrives: the first value passes
    /// through, and any later one is folded in rather than replacing it.
    fn write_u64(&mut self, n: u64) {
        self.hash = if self.written {
            mix(self.hash.rotate_left(17) ^ n)
        } else {
            n
        };
        self.written = true;
    }

    /// Any other key, which this hasher is not for: hashed under the process's
    /// seed, so a byte key put in a `Prehashed` map by mistake is slower than
    /// it should be and no easier to flood.
    fn write(&mut self, bytes: &[u8]) {
        self.write_u64(process_seeded().hash_one(bytes));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::hash::{BuildHasher, Hash, Hasher};

    use super::{IssuedIdHasher, IssuedIds, Prehashed, PrehashedHasher, Seeded, mix};

    fn hash_of<T: Hash + ?Sized>(value: &T) -> u64 {
        IssuedIds::default().hash_one(value)
    }

    #[test]
    fn a_map_keyed_on_an_issued_id_finds_what_it_stored() {
        let mut map: HashMap<u64, &str, IssuedIds> = HashMap::default();
        for i in 0..1_000_u64 {
            map.insert(i, "open");
        }

        assert_eq!(map.len(), 1_000);
        for i in 0..1_000_u64 {
            assert_eq!(map.get(&i), Some(&"open"), "{i} went missing");
        }
        assert_eq!(map.get(&1_000), None);
    }

    #[test]
    fn connection_ids_from_one_node_spread_across_the_low_bits() {
        // `M102.3`. Every `ConnId` on a node shares its top sixteen bits, the
        // node number, and a `HashMap` buckets on the low bits. The secrets
        // are random in production; a counter here is the worst case, and it
        // still has to land in distinct buckets.
        use crate::ids::{ConnId, NodeId};
        let buckets: HashSet<u64> = (0..1_024_u64)
            .map(|secret| hash_of(&ConnId::new(NodeId::new(3), secret)) & 0x3ff)
            .collect();
        assert!(
            buckets.len() > 600,
            "only {} of 1,024 buckets used",
            buckets.len()
        );
    }

    #[test]
    fn consecutive_ids_do_not_collide() {
        // The case this hasher exists for and the one an unmixed hasher gets
        // wrong: ids come off a counter, so they arrive dense and in order. A
        // `HashMap` takes its bucket from the low bits, and identity would put
        // every one of these in a different bucket by luck rather than by
        // mixing. This asserts the hash values themselves are distinct, which
        // is the property the map then relies on.
        let hashes: HashSet<u64> = (0..10_000_u64).map(|i| hash_of(&i)).collect();
        assert_eq!(hashes.len(), 10_000, "two ids off one counter collided");
    }

    #[test]
    fn every_output_bit_moves() {
        // A mixer that leaves the top bits alone breaks a `HashMap` quietly: the
        // control byte comes from the top seven, so the map would keep working
        // and every lookup would compare more keys than it should.
        //
        // Flip one input bit at a time and record which output bits changed.
        // Over 64 single-bit flips every output bit should have moved at least
        // once, and for a good mixer roughly half move on each flip.
        let mut ever_moved = 0_u64;
        for bit in 0..64 {
            let changed = mix(0) ^ mix(1 << bit);
            ever_moved |= changed;
            assert!(
                changed.count_ones() > 8,
                "flipping bit {bit} moved only {} output bits",
                changed.count_ones()
            );
        }
        assert_eq!(ever_moved, u64::MAX, "some output bit never moved");
    }

    #[test]
    fn the_whole_hasher_avalanches_and_not_just_its_finalizer() {
        // What a map sees is `write_u64` and then `finish`, and the test above
        // covers only the second of those. That gap was found by mutation:
        // deleting `mix` from `finish` entirely left every other test in this
        // file passing, because `write_u64`'s multiply is a bijection, so ids
        // still landed in distinct buckets and the map still worked. It was a
        // real weakening and nothing said so. The top bits become one bit of a
        // shifted constant, and the top seven are the control byte a `HashMap`
        // compares before it compares a key.
        for bit in 0..64_u32 {
            let changed = hash_of(&0_u64) ^ hash_of(&(1_u64 << bit));
            assert!(
                changed.count_ones() > 8,
                "flipping input bit {bit} moved only {} bits of the hash",
                changed.count_ones()
            );
        }
    }

    #[test]
    fn field_order_changes_the_hash() {
        // A key with two fields is hashed as two writes, and a hasher that
        // simply xored them would give `(a, b)` and `(b, a)` the same hash.
        assert_ne!(hash_of(&(1_u64, 2_u64)), hash_of(&(2_u64, 1_u64)));
    }

    #[test]
    fn every_field_reaches_the_hash() {
        // The test above passes for a hasher that keeps only the field it saw
        // last, because two fields swapped still leave a different one last.
        // Found by mutation: replacing the whole of `write_u64` with an
        // assignment failed nothing here.
        //
        // A key whose first field is ignored is a key that is not the key, and
        // for a two-field map it means half the keyspace collapsing into one
        // bucket per second field.
        assert_ne!(hash_of(&(1_u64, 2_u64)), hash_of(&(5_u64, 2_u64)));
        assert_ne!(
            hash_of(&(7_u64, 7_u64, 1_u64)),
            hash_of(&(9_u64, 7_u64, 1_u64))
        );
    }

    #[test]
    fn a_byte_key_is_hashed_by_length_as_well_as_content() {
        // The generic path is not what this hasher is for, and it still has to
        // be a hash: without the length, a trailing zero byte would be free.
        //
        // Through `Hasher::write` directly rather than through `Hash`, which is
        // the only way this says anything. `impl Hash for [T]` writes the length
        // before the bytes and `impl Hash for str` writes a terminator after
        // them, so both already disambiguate and a version of `write` that
        // ignored the length passed this test when it went through them. Found
        // by mutation, like the two above.
        fn written(bytes: &[u8]) -> u64 {
            let mut hasher = IssuedIdHasher::default();
            hasher.write(bytes);
            hasher.finish()
        }

        assert_ne!(written(&[1]), written(&[1, 0]));
        assert_ne!(written(&[0; 8]), written(&[0; 16]));
        assert_eq!(written(&[3, 4]), written(&[3, 4]));

        // And the whole-key path still separates lengths, whichever of the two
        // is doing it.
        assert_ne!(hash_of(&[0_u8; 9][..]), hash_of(&[0_u8; 17][..]));
    }

    #[test]
    fn the_hasher_is_deterministic_across_instances() {
        // Unseeded on purpose, and worth asserting rather than assuming: it is
        // what makes this unsuitable for a key a peer chooses, and a later
        // change that quietly seeded it would make the module docs wrong
        // without making anything fail.
        assert_eq!(
            IssuedIds::default().hash_one(42_u64),
            IssuedIds::default().hash_one(42_u64)
        );
        assert_eq!(IssuedIdHasher::default().0, 0);
    }

    #[test]
    fn one_seeded_map_agrees_with_itself_and_not_with_the_next() {
        // A map has to find what it stored, and a second map has to bucket
        // differently: a collision set worked out against one session's
        // statement names must not carry to the next session's.
        let one = Seeded::default();
        let two = Seeded::default();
        assert_eq!(one.hash_one("stmt_1"), one.hash_one("stmt_1"));
        assert_ne!(one.hash_one("stmt_1"), one.hash_one("stmt_2"));
        assert_ne!(one.hash_one("stmt_1"), two.hash_one("stmt_1"));
    }

    #[test]
    fn the_seeded_hasher_is_not_foldhash_unseeded() {
        // The seed is the whole defence. A `Seeded` that fell back to
        // foldhash's fixed seed would still hash, map, and pass every test
        // above, and a client could then work out its collisions offline.
        // The chance a real seed lands on the fixed one for both inputs is
        // 2^-128.
        let fixed = foldhash::quality::FixedState::default();
        let seeded = Seeded::default();
        assert!(
            seeded.hash_one("tenant_acme") != fixed.hash_one("tenant_acme")
                || seeded.hash_one("acme_app") != fixed.hash_one("acme_app"),
            "Seeded hashes as foldhash's fixed seed does"
        );
        let process = super::process_seeded();
        assert!(
            process.hash_one("tenant_acme") != fixed.hash_one("tenant_acme")
                || process.hash_one("acme_app") != fixed.hash_one("acme_app"),
            "the pool-key seed hashes as foldhash's fixed seed does"
        );
    }

    #[test]
    fn the_seeded_hasher_spreads_similar_names_across_buckets() {
        // Statement names come off a driver's counter: `S_1`, `S_2`, and on.
        let seeded = Seeded::default();
        let buckets: HashSet<u64> = (0..1_024)
            .map(|i| seeded.hash_one(format!("S_{i}")) & 0x3ff)
            .collect();
        assert!(
            buckets.len() > 600,
            "only {} of 1,024 buckets used",
            buckets.len()
        );
    }

    #[test]
    fn a_prehashed_key_is_its_own_hash() {
        // What makes a `Prehashed` map free: the value a `PoolKey` wrote is the
        // value the map buckets on, with nothing done to it.
        let mut hasher = PrehashedHasher::default();
        hasher.write_u64(0xdead_beef_cafe_f00d);
        assert_eq!(hasher.finish(), 0xdead_beef_cafe_f00d);
    }

    #[test]
    fn a_prehashed_key_that_writes_twice_keeps_both() {
        // Not what the hasher is for, and it must still be a hash: a second
        // value folded in rather than replacing the first.
        let two = |a: u64, b: u64| {
            let mut hasher = PrehashedHasher::default();
            hasher.write_u64(a);
            hasher.write_u64(b);
            hasher.finish()
        };
        assert_ne!(two(1, 2), two(3, 2));
        assert_ne!(two(1, 2), 2);
        // Zero is a value like any other, not "nothing written yet".
        assert_ne!(two(0, 2), 2);
        // And the fold is the one documented, on values whose bits overlap:
        // an `|` in place of the `^` passed every line above, because 1 and
        // 3 rotated never share a bit with 2. Found by mutation, `M103.2`.
        assert_eq!(two(u64::MAX, 1), mix(u64::MAX ^ 1));
    }

    #[test]
    fn a_prehashed_map_still_works_for_a_key_that_writes_bytes() {
        // Not what the hasher is for, and still seeded: a byte key goes through
        // the process's seed rather than the unkeyed fold.
        let mut map: HashMap<String, u32, Prehashed> = HashMap::default();
        for i in 0..100 {
            map.insert(format!("key_{i}"), i);
        }
        for i in 0..100 {
            assert_eq!(map.get(&format!("key_{i}")), Some(&i));
        }
        let mut hasher = PrehashedHasher::default();
        hasher.write(b"abc");
        let abc = hasher.finish();
        let mut hasher = PrehashedHasher::default();
        hasher.write(b"abd");
        assert_ne!(abc, hasher.finish());
        let mut unkeyed = IssuedIdHasher::default();
        unkeyed.write(b"abc");
        assert_ne!(abc, unkeyed.finish(), "a byte key took the unkeyed path");
    }
}
