//! Pooled I/O buffers.
//!
//! At 100k connections per node, a 16 KiB read buffer and a 16 KiB write buffer
//! per connection is 3.2 GB of memory doing nothing, because most connections
//! are idle most of the time. That is the entire reason the proxy is worth
//! building, so per-connection buffers do not survive contact with the target.
//!
//! A connection instead borrows a buffer when its socket becomes readable and
//! returns it when quiescent, so an idle connection costs a socket and a small
//! state struct rather than 32 KiB.
//!
//! # Backpressure
//!
//! [`BufferSlab::try_borrow`] returns [`None`] when every buffer is out, rather
//! than allocating. That converts a memory spike under a synchronized burst
//! into latency, which is the correct direction to fail. Waiting for a buffer
//! is the caller's problem: this crate performs no I/O and knows nothing about
//! a runtime.

use std::cell::Cell;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};

/// Default buffer size, chosen to hold a typical Postgres message without
/// growing while staying well under a page-multiple that would waste memory.
pub const DEFAULT_BUFFER_SIZE: usize = 16 * 1024;

/// The most shards a slab splits into, whatever the core count.
const MAX_SHARDS: usize = 64;

/// A bounded pool of reusable byte buffers.
///
/// # Sharded, and why
///
/// Every wire borrows and returns a buffer several times per transaction, on
/// whichever runtime thread is polling it. One free list behind one lock, one
/// shared counter, and one reference count every buffer bumped made each of
/// those a cache-line transfer between cores: at four threads a borrow and
/// return with nothing between them cost about 3,000 ns where one thread paid
/// 50, and with 8 us of work between them they still added 6 to 9%. `M142.0`
/// measured it, and
/// `docs/internal/product/perf/run-2026-12-15-slab-contention.md` has the
/// numbers.
///
/// So the slab is split into shards, one per available core up to
/// 64, each its own allocation with its own lock, its own free
/// list, and its own share of the bound. A thread borrows from its own shard,
/// and the buffer goes back to the shard it came from, wherever it is dropped,
/// so each shard's share holds exactly and the shares add up to the bound. A
/// thread whose shard has lent its whole share borrows from another before
/// reporting the slab empty, so an uneven spread of work does not starve one
/// thread while others sit on spare room.
pub struct BufferSlab {
    shards: Box<[Arc<Shard>]>,
    max_outstanding: usize,
}

/// One shard: its free buffers and how many more it may lend.
///
/// Aligned to two cache lines so that no shard shares one with another's
/// lock, which would put back exactly the traffic sharding removes. Two
/// rather than one because adjacent-line prefetching pairs them on common x86
/// parts.
#[repr(align(128))]
struct Shard {
    state: Mutex<ShardState>,
    buffer_size: usize,
}

struct ShardState {
    free: Vec<Vec<u8>>,
    /// Borrows this shard may still make. Never below `free.len()`, since a
    /// shard only keeps a buffer it lent.
    spare: usize,
    /// This shard's share of the bound.
    share: usize,
}

impl fmt::Debug for BufferSlab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufferSlab")
            .field("buffer_size", &self.shards[0].buffer_size)
            .field("max_outstanding", &self.max_outstanding)
            .field("shards", &self.shards.len())
            .field("outstanding", &self.outstanding())
            .finish_non_exhaustive()
    }
}

/// Which shard the current thread uses, as a number to take modulo the shard
/// count. Handed out in turn as threads first touch any slab, so a runtime's
/// workers land on different shards rather than wherever a hash puts them.
fn thread_shard() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SHARD: Cell<Option<usize>> = const { Cell::new(None) };
    }
    SHARD.with(|slot| {
        slot.get().unwrap_or_else(|| {
            let index = NEXT.fetch_add(1, Ordering::Relaxed);
            slot.set(Some(index));
            index
        })
    })
}

impl BufferSlab {
    /// Builds a slab handing out `max_outstanding` buffers of `buffer_size`,
    /// split across as many shards as there are cores to use it.
    #[must_use]
    pub fn new(buffer_size: usize, max_outstanding: usize) -> Arc<Self> {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        Self::with_shards(buffer_size, max_outstanding, cores)
    }

    /// Builds a slab split into `shards` shards, for a test that needs a
    /// particular split rather than this machine's core count.
    ///
    /// The count is clamped to at least one, to at most 64, and
    /// to at most `max_outstanding`, so that every shard can lend something.
    #[must_use]
    pub fn with_shards(buffer_size: usize, max_outstanding: usize, shards: usize) -> Arc<Self> {
        let count = shards.min(MAX_SHARDS).min(max_outstanding).max(1);
        let shards = (0..count)
            .map(|index| {
                // The bound split as evenly as it divides, the remainder one
                // each to the first shards.
                let share = max_outstanding / count + usize::from(index < max_outstanding % count);
                Arc::new(Shard {
                    state: Mutex::new(ShardState {
                        free: Vec::new(),
                        spare: share,
                        share,
                    }),
                    buffer_size,
                })
            })
            .collect();
        Arc::new(Self {
            shards,
            max_outstanding,
        })
    }

    /// Takes a buffer, or [`None`] if the slab is exhausted.
    ///
    /// Reuses a returned buffer's allocation when one is available, so a warm
    /// slab does not allocate on the relay path.
    pub fn try_borrow(&self) -> Option<PooledBuf> {
        let count = self.shards.len();
        let home = thread_shard() % count;
        // Own shard first: the common case, and the only lock it takes.
        self.take(home, true).or_else(|| {
            // Then the others, skipping any that is busy: a buffer is as good
            // from one shard as another, and a contended lock is the cost
            // being avoided.
            let others = || (1..count).map(|step| (home + step) % count);
            others()
                .find_map(|index| self.take(index, false))
                // Then the others again, waiting for each, so room behind a
                // busy lock is not missed. A slot freed on a shard this scan
                // has already passed can still be missed, unlike with the
                // single counter; every caller retries or falls back on a
                // refusal, so it costs one retry, not a wrong answer.
                .or_else(|| others().find_map(|index| self.take(index, true)))
        })
    }

    /// Takes a buffer from one shard, if it has room to lend one.
    ///
    /// With `wait` false a shard whose lock is held is passed over rather than
    /// waited for.
    fn take(&self, index: usize, wait: bool) -> Option<PooledBuf> {
        let shard = &self.shards[index];
        let mut state = if wait {
            shard.lock()
        } else {
            shard.try_lock()?
        };
        state.spare = state.spare.checked_sub(1)?;
        let buf = state
            .free
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(shard.buffer_size));
        drop(state);
        Some(PooledBuf {
            buf,
            shard: Arc::clone(shard),
        })
    }

    /// How many buffers are currently checked out.
    ///
    /// Reads every shard, so it is for metrics and tests rather than the
    /// relay path.
    #[must_use]
    pub fn outstanding(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| {
                let state = shard.lock();
                state.share - state.spare
            })
            .sum()
    }

    /// How many buffers are sitting idle, available for reuse without
    /// allocating.
    #[must_use]
    pub fn idle(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.lock().free.len())
            .sum()
    }

    /// The most buffers this slab will hand out at once.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.max_outstanding
    }

    /// How many shards the bound is split across.
    #[must_use]
    pub fn shards(&self) -> usize {
        self.shards.len()
    }
}

impl Shard {
    fn lock(&self) -> MutexGuard<'_, ShardState> {
        // A poisoned lock means another thread panicked while holding it. A
        // shard is a list of byte buffers and two counts that every critical
        // section changes together, so no panic can leave it half-updated and
        // recovering is correct. Better than propagating a panic into the
        // relay path.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn try_lock(&self) -> Option<MutexGuard<'_, ShardState>> {
        match self.state.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn give_back(&self, mut buf: Vec<u8>) {
        // Clearing is a security requirement, not hygiene. A buffer returned
        // with one tenant's bytes still in it and handed to another connection
        // would leak query data across tenants. `clear` sets the length to zero
        // while keeping the allocation, which is exactly what is wanted: the
        // bytes are unreachable through the safe API, and the next borrower
        // cannot read past its own written length.
        buf.clear();

        let mut state = self.lock();
        state.spare += 1;
        // Drop an over-grown buffer rather than keeping it forever. One large
        // result must not permanently inflate the slab's memory. The slot is
        // still freed: only the allocation is not kept.
        if buf.capacity() <= self.buffer_size * 2 {
            state.free.push(buf);
        }
    }
}

/// A buffer borrowed from a [`BufferSlab`], returned when dropped.
///
/// Holds the shard it came from rather than the slab, so that borrowing and
/// returning touch only that shard's memory: a reference count on the slab
/// itself was one more cache line every core wrote per borrow.
pub struct PooledBuf {
    buf: Vec<u8>,
    shard: Arc<Shard>,
}

impl PooledBuf {
    /// The buffer's current contents.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// The buffer's contents, mutably.
    pub fn as_mut_vec(&mut self) -> &mut Vec<u8> {
        &mut self.buf
    }
}

impl fmt::Debug for PooledBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print contents: this holds client traffic, which routinely
        // carries customer data in SQL literals.
        f.debug_struct("PooledBuf")
            .field("len", &self.buf.len())
            .field("capacity", &self.buf.capacity())
            .finish_non_exhaustive()
    }
}

impl Deref for PooledBuf {
    type Target = Vec<u8>;

    fn deref(&self) -> &Self::Target {
        &self.buf
    }
}

impl DerefMut for PooledBuf {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.buf
    }
}

impl Drop for PooledBuf {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.buf);
        self.shard.give_back(buf);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn the_default_buffer_size_is_sixteen_kibibytes() {
        // `16 * 1024` could become `16 / 1024`, which is zero, or `16 + 1024`.
        // Nothing asserted the value, only that buffers worked, and a slab of
        // zero-length buffers still satisfies "a buffer was handed out". The
        // constant's own doc says it is chosen to hold a typical Postgres
        // message without growing, which is a claim about this number.
        assert_eq!(DEFAULT_BUFFER_SIZE, 16_384);
    }

    #[test]
    fn a_dropped_buffer_returns_to_the_slab() {
        let slab = BufferSlab::new(64, 4);
        assert_eq!(slab.outstanding(), 0);

        let buf = slab.try_borrow().unwrap();
        assert_eq!(slab.outstanding(), 1);
        assert_eq!(slab.idle(), 0);

        drop(buf);
        assert_eq!(slab.outstanding(), 0);
        assert_eq!(slab.idle(), 1, "buffer was not returned for reuse");
    }

    #[test]
    fn the_slab_is_bounded_rather_than_allocating() {
        // The property that turns a memory spike into latency.
        let slab = BufferSlab::new(64, 2);
        let a = slab.try_borrow().unwrap();
        let b = slab.try_borrow().unwrap();
        assert!(slab.try_borrow().is_none(), "slab exceeded its bound");
        assert_eq!(slab.outstanding(), 2);

        drop(a);
        assert!(slab.try_borrow().is_some(), "slot did not free up");
        drop(b);
    }

    #[test]
    fn a_warm_slab_reuses_the_allocation() {
        // The relay loop must not allocate. Same pointer means same allocation.
        let slab = BufferSlab::new(64, 2);

        let mut first = slab.try_borrow().unwrap();
        first.extend_from_slice(b"hello");
        let first_ptr = first.as_ptr();
        drop(first);

        let second = slab.try_borrow().unwrap();
        assert_eq!(second.as_ptr(), first_ptr, "allocation was not reused");
        assert!(second.capacity() >= 64);
    }

    #[test]
    fn a_reused_buffer_carries_no_previous_contents() {
        // Security, not hygiene. A buffer handed on with a previous tenant's
        // bytes still readable would leak query data across tenants.
        let slab = BufferSlab::new(64, 1);

        let mut first = slab.try_borrow().unwrap();
        first.extend_from_slice(b"SELECT secret FROM tenant_a");
        drop(first);

        let second = slab.try_borrow().unwrap();
        assert!(second.is_empty(), "reused buffer still had a length");
        assert_eq!(second.as_slice(), b"", "previous contents were readable");
    }

    #[test]
    fn an_over_grown_buffer_is_dropped_rather_than_kept() {
        // One large result must not permanently inflate the slab.
        let slab = BufferSlab::new(64, 2);
        let mut buf = slab.try_borrow().unwrap();
        buf.extend_from_slice(&[0_u8; 64 * 8]);
        drop(buf);

        assert_eq!(slab.idle(), 0, "over-grown buffer was retained");
        assert_eq!(slab.outstanding(), 0, "slot was not released");
    }

    #[test]
    fn a_moderately_grown_buffer_is_kept() {
        let slab = BufferSlab::new(64, 2);
        let mut buf = slab.try_borrow().unwrap();
        buf.extend_from_slice(&[0_u8; 96]);
        drop(buf);
        assert_eq!(slab.idle(), 1, "usefully sized buffer was thrown away");
    }

    #[test]
    fn buffers_are_writable_through_deref() {
        let slab = BufferSlab::new(64, 1);
        let mut buf = slab.try_borrow().unwrap();
        buf.extend_from_slice(b"abc");
        assert_eq!(buf.len(), 3);
        assert_eq!(&buf[..], b"abc");
        buf.as_mut_vec().push(b'd');
        assert_eq!(buf.as_slice(), b"abcd");
    }

    #[test]
    fn debug_never_prints_contents() {
        // Buffers hold client traffic, which carries customer data in SQL
        // literals.
        let slab = BufferSlab::new(64, 1);
        let mut buf = slab.try_borrow().unwrap();
        buf.extend_from_slice(b"SELECT ssn FROM people");
        let rendered = format!("{buf:?}");
        assert!(!rendered.contains("ssn"), "leaked in {rendered}");
        assert!(rendered.contains("len"));

        let slab_rendered = format!("{slab:?}");
        assert!(slab_rendered.contains("outstanding"));
    }

    #[test]
    fn capacity_reports_the_bound() {
        let slab = BufferSlab::new(DEFAULT_BUFFER_SIZE, 7);
        assert_eq!(slab.capacity(), 7);
    }

    #[test]
    fn concurrent_borrowers_never_exceed_the_bound() {
        // The check-then-claim race: two threads both seeing room and both
        // taking the last slot. Counted by the borrowers themselves, since
        // `outstanding` reads the shards one at a time and is only exact at
        // rest.
        use std::sync::atomic::AtomicBool;
        use std::thread;

        const BOUND: usize = 8;
        let slab = BufferSlab::with_shards(64, BOUND, 4);
        let held = Arc::new(AtomicUsize::new(0));
        let breached = Arc::new(AtomicBool::new(false));

        thread::scope(|scope| {
            for _ in 0..16 {
                let slab = Arc::clone(&slab);
                let held = Arc::clone(&held);
                let breached = Arc::clone(&breached);
                scope.spawn(move || {
                    for _ in 0..500 {
                        if let Some(buf) = slab.try_borrow() {
                            if held.fetch_add(1, Ordering::SeqCst) >= BOUND {
                                breached.store(true, Ordering::SeqCst);
                            }
                            held.fetch_sub(1, Ordering::SeqCst);
                            drop(buf);
                        }
                    }
                });
            }
        });

        assert!(!breached.load(Ordering::SeqCst), "slab exceeded its bound");
        assert_eq!(slab.outstanding(), 0, "slots leaked");
        assert!(slab.idle() <= BOUND, "more buffers kept than the bound");
    }

    #[test]
    fn a_thread_whose_shard_is_spent_borrows_from_another() {
        // One token per shard: the second borrow on the same thread has to
        // come from the other shard, and the third finds none anywhere.
        let slab = BufferSlab::with_shards(64, 2, 2);
        assert_eq!(slab.shards(), 2);
        let a = slab.try_borrow().unwrap();
        let b = slab.try_borrow().unwrap();
        assert!(slab.try_borrow().is_none(), "slab exceeded its bound");
        assert_eq!(slab.outstanding(), 2);
        drop((a, b));
        assert_eq!(slab.outstanding(), 0);
        assert_eq!(slab.idle(), 2);
    }

    #[test]
    fn a_buffer_returned_on_another_thread_frees_its_slot() {
        // A runtime moves tasks between threads, so a buffer is often dropped
        // somewhere other than where it was borrowed. It goes back to the
        // shard that lent it, wherever that is.
        let slab = BufferSlab::with_shards(64, 1, 4);
        let buf = slab.try_borrow().unwrap();
        assert!(slab.try_borrow().is_none());
        std::thread::spawn(move || drop(buf)).join().unwrap();
        assert_eq!(slab.outstanding(), 0, "the slot did not come back");
        let again = slab.try_borrow();
        assert!(again.is_some(), "the returned slot was not found");
    }

    #[test]
    fn the_shard_count_never_leaves_a_shard_without_a_token() {
        assert_eq!(BufferSlab::with_shards(64, 3, 100).shards(), 3);
        assert_eq!(
            BufferSlab::with_shards(64, 1_000, 1_000).shards(),
            MAX_SHARDS
        );
        assert_eq!(BufferSlab::with_shards(64, 10, 0).shards(), 1);
        // A slab with no bound at all still has somewhere to look, and lends
        // nothing.
        let empty = BufferSlab::with_shards(64, 0, 4);
        assert_eq!(empty.shards(), 1);
        assert!(empty.try_borrow().is_none());
        // The bound is split with nothing lost to rounding.
        let uneven = BufferSlab::with_shards(64, 10, 4);
        let held: Vec<_> = std::iter::from_fn(|| uneven.try_borrow()).collect();
        assert_eq!(held.len(), 10);
    }

    #[test]
    fn the_default_split_follows_the_core_count() {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let slab = BufferSlab::new(64, 1_000);
        assert_eq!(slab.shards(), cores.min(MAX_SHARDS));
    }

    #[test]
    fn a_busy_shard_is_passed_over_only_when_not_waiting() {
        let slab = BufferSlab::with_shards(64, 2, 2);
        let guard = slab.shards[0].lock();
        assert!(slab.take(0, false).is_none(), "waited on a held lock");
        drop(guard);
        assert!(
            slab.take(0, false).is_some(),
            "an idle shard was passed over"
        );
    }

    #[test]
    #[allow(clippy::panic)]
    fn a_poisoned_shard_is_still_used() {
        // The state has no invariant a panic could break, so a poisoned lock
        // is recovered rather than ending the relay path.
        let slab = BufferSlab::with_shards(64, 2, 2);
        let poisoner = Arc::clone(&slab);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.shards[0].lock();
            panic!("poison the shard");
        })
        .join();
        assert!(slab.shards[0].state.is_poisoned());
        let held = slab.take(0, false);
        assert!(held.is_some(), "try_lock gave up on poison");
        assert!(slab.take(0, true).is_none(), "a shard lent past its share");
        assert_eq!(slab.outstanding(), 1);
    }
}
