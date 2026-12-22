//! The write-behind sequence fence (`TG-WB-001`): the ordering counter, the
//! set of assigned but unresolved sequences, and the tombstone fence published
//! from them.
//!
//! The kernel is generic over a small sync family so that the same code runs
//! under a schedule explorer in tests; production names `SequenceFence`, which
//! is `SequenceFence<StdFenceSync>`: `std` mutexes and a `Relaxed` atomic.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::storage::map_data_store::CommitDurability;

/// A lock whose guard cannot leave `with`, so it cannot be held across an await.
pub(crate) trait FenceLock<T>: Send + Sync {
    fn new(value: T) -> Self;
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R;
}

pub(crate) trait FenceCounter: Send + Sync {
    fn new(value: u64) -> Self;
    /// Returns the value before the increment.
    fn fetch_add_one(&self) -> u64;
    fn load(&self) -> u64;
}

/// The primitives one instantiation of the kernel runs on.
pub(crate) trait FenceSync: 'static {
    type Pending: FenceLock<BTreeSet<u64>>;
    type Published: FenceLock<FenceState>;
    type Counter: FenceCounter;
}

/// The production family: `std::sync::Mutex` and `AtomicU64`.
pub(crate) enum StdFenceSync {}

impl FenceSync for StdFenceSync {
    type Pending = Mutex<BTreeSet<u64>>;
    type Published = Mutex<FenceState>;
    type Counter = AtomicU64;
}

impl<T: Send> FenceLock<T> for Mutex<T> {
    fn new(value: T) -> Self {
        Mutex::new(value)
    }

    /// Recovers a poisoned mutex: a panic under either lock leaves a consistent
    /// value — a stale pending entry only holds the watermark back, the safe
    /// direction, and the fence state is written in whole assignments.
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// `Relaxed` is enough: every read of the counter that has to be ordered
/// against an assign happens under the pending lock, whose acquire and release
/// order it (`TG-WB-001`). The unlocked reads (`assigned`) are upper bounds that
/// a later assign only raises.
impl FenceCounter for AtomicU64 {
    fn new(value: u64) -> Self {
        AtomicU64::new(value)
    }

    fn fetch_add_one(&self) -> u64 {
        self.fetch_add(1, Ordering::Relaxed)
    }

    fn load(&self) -> u64 {
        AtomicU64::load(self, Ordering::Relaxed)
    }
}

/// The fence's state over an inner store with commit counters: the value it
/// returns, and at most one captured value waiting for the durable point
/// that covers it.
#[derive(Default)]
pub(crate) struct FenceState {
    /// Only increases.
    published: u64,
    /// `(value, need)`: published once the inner store's `durable` count
    /// reaches `need`, the count of returned commits read after `value`.
    candidate: Option<(u64, u64)>,
}

impl FenceState {
    #[cfg(test)]
    pub(crate) fn published(&self) -> u64 {
        self.published
    }
}

/// The sequence fence of `TG-WB-001`: sequences are assigned and recorded
/// pending in one step, resolved when their bytes reach the inner store or a
/// coalescing write retires them, and the fence is the smallest pending
/// sequence, published only once a durable point covers it.
pub(crate) struct SequenceFence<S: FenceSync = StdFenceSync> {
    /// Monotonically increasing operation counter for ordering.
    sequence: S::Counter,
    /// Entry sequences ASSIGNED but not yet RESOLVED — a write is resolved when
    /// its bytes reach the inner store (flushed) OR a later write to the same key
    /// coalesces it away (retired, its data carried forward by the survivor).
    ///
    /// The smallest still-pending sequence is the PREFIX-COMPLETE flushed
    /// watermark: every sequence below it is resolved, with no mid-range hole.
    /// This is the real byte-durability signal the tombstone frontier fences the
    /// prune on — NOT the last-assigned counter, which advances at enqueue and
    /// would let a prune drop a tombstone still buffered in RAM.
    pending: S::Pending,
    /// The tombstone fence's published value and its held candidate, over an
    /// inner store with commit counters. Never the commit lock. Never taken
    /// while `pending` is held.
    fence: S::Published,
}

impl<S: FenceSync> SequenceFence<S> {
    pub(crate) fn new(start: u64) -> Self {
        Self {
            sequence: S::Counter::new(start),
            pending: S::Pending::new(BTreeSet::new()),
            fence: S::Published::new(FenceState::default()),
        }
    }

    /// Assign the next ordering sequence AND record it pending byte-durability in
    /// one atomic step, under the pending lock. Folding the increment and the set
    /// insert under the same lock `watermark()` reads is what makes the watermark
    /// prefix-complete under concurrency: a separate bump-then-track leaves a
    /// window where the counter is already incremented but the set is still
    /// empty, during which `watermark()`'s empty-set branch would return
    /// `assigned()` — a value ABOVE the just-assigned, still-buffered sequence (a
    /// mid-range hole that could license pruning a non-durable tombstone).
    /// Returns the assigned sequence.
    pub(crate) fn assign(&self) -> u64 {
        self.pending.with(|pending| {
            let seq = self.sequence.fetch_add_one();
            pending.insert(seq);
            seq
        })
    }

    /// Mark `seq` resolved — its commit returned from the inner store (flushed;
    /// durable before collection relies on it, `TG-WAL-003`) or it was
    /// superseded by a coalescing write (retired). This is what lets the
    /// prefix-complete watermark advance past `seq`.
    pub(crate) fn resolve(&self, seq: u64) {
        self.pending.with(|pending| {
            pending.remove(&seq);
        });
    }

    /// One past the highest sequence handed out — an upper bound on any
    /// in-flight write's sequence.
    pub(crate) fn assigned(&self) -> u64 {
        self.sequence.load()
    }

    /// The tombstone fence. `durability` reads the inner store's commit
    /// counters; `None` means every commit is durable on return.
    ///
    /// Raw value, prefix-complete: the smallest still-pending sequence, else
    /// the full assigned counter. Over an inner store with commit counters the
    /// raw value is only captured, with the count of returned commits read
    /// after it, and published once a durable point covers that count; the
    /// returned value only increases.
    pub(crate) fn watermark(&self, durability: impl FnOnce() -> Option<CommitDurability>) -> u64 {
        // The guard ends here: a settle that resolves entries needs it.
        let raw = self.pending.with(|pending| match pending.iter().next() {
            Some(&min_pending) => min_pending,
            None => self.sequence.load(),
        });
        // After `raw`: an entry is resolved only after its commit returned
        // and was counted, so `returned` counts every commit `raw` covers.
        let Some(CommitDurability { returned, durable }) = durability() else {
            return raw;
        };
        self.fence.with(|fence| {
            if let Some((value, need)) = fence.candidate {
                if durable >= need {
                    fence.published = fence.published.max(value);
                    fence.candidate = None;
                }
            }
            // One candidate until it is published: replacing it by a newer one
            // could starve the fence under continuous load.
            if fence.candidate.is_none() {
                if durable >= returned {
                    fence.published = fence.published.max(raw);
                } else {
                    fence.candidate = Some((raw, returned));
                }
            }
            fence.published
        })
    }

    /// Record `seq` pending without assigning it: lets a test drive the
    /// watermark deterministically.
    #[cfg(test)]
    pub(crate) fn track(&self, seq: u64) {
        self.pending.with(|pending| {
            pending.insert(seq);
        });
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.with(|pending| pending.len())
    }

    /// The fence's published value and held candidate.
    #[cfg(test)]
    pub(crate) fn state(&self) -> (u64, Option<(u64, u64)>) {
        self.fence.with(|fence| (fence.published, fence.candidate))
    }
}

#[cfg(test)]
impl SequenceFence<StdFenceSync> {
    /// The pending lock itself, so a test can poison it.
    pub(crate) fn pending_lock(&self) -> &Mutex<BTreeSet<u64>> {
        &self.pending
    }
}
