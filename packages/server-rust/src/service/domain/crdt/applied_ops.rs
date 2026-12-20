//! The applied-op replay index: in-memory evidence that lets the CRDT service
//! apply a client op it receives again (a resend after a lost ack, another
//! tab's copy of a row, a replay after a reconnect) only once.
//!
//! Evidence is kept per *scope* (tenant, principal id, kind) and origin, never
//! under the origin alone, so one caller's reports can never cover another
//! caller's ops. Two kinds of evidence exist:
//!
//! - a *floor* per scope and origin, node-wide: every op of that origin whose
//!   id is below it was accepted on an ack its engine received;
//! - *marks* per partition: the ids of ops this process applied, each with a
//!   fingerprint of the op's map and key, so a mark answers only for the op it
//!   was taken for.
//!
//! Every bound on the index drops the least recently touched evidence, and
//! dropped evidence means the op is applied again — never refused, delayed or
//! skipped. Nothing here is written to the WAL or the store.

use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicUsize, Ordering};

use metrics::{Counter, Gauge};
use parking_lot::{Mutex, RwLock};

use topgun_core::hash_to_partition;
use topgun_core::messages::base::{OpOrigin, OpOriginFloors};
use topgun_core::messages::ClientOp;
use topgun_core::types::{Principal, PrincipalKind};
use topgun_core::PARTITION_COUNT;

/// The largest op id with an identity: ids are JavaScript safe integers.
pub const MAX_OP_ID: u64 = (1 << 53) - 1;

/// Marks every partition may hold unconditionally, whatever the shared pool holds.
pub const DEFAULT_PARTITION_RESERVE: usize = 2048;

/// Most marks the node holds, reserves and pool together.
pub const DEFAULT_MARK_CAP: usize = 1 << 20;

/// Marks shared by the partitions above their reserve, so a busy partition can
/// hold more than its reserve while the node total stays at [`DEFAULT_MARK_CAP`].
pub const DEFAULT_MARK_POOL: usize =
    DEFAULT_MARK_CAP - PARTITION_COUNT as usize * DEFAULT_PARTITION_RESERVE;

/// Floor entries are striped by the scope-and-origin hash so a floors report
/// locks one stripe at a time and never a global lock.
pub const FLOOR_STRIPES: usize = 64;

/// Most floor entries one stripe holds.
pub const DEFAULT_FLOOR_STRIPE_CAP: usize = 2048;

/// Parses an op id as a *decimal id*: `0|[1-9][0-9]*` and at most 2^53 - 1,
/// the canonical decimal text of a JavaScript safe integer.
///
/// A leading zero, a sign, a fraction, whitespace, an empty string and a value
/// above 2^53 - 1 give `None`: `str::parse::<u64>` would accept `"01"` and
/// `"+1"`, so two texts would name one id.
#[must_use]
pub fn parse_op_id(id: &str) -> Option<u64> {
    let bytes = id.as_bytes();
    match bytes {
        [b'0'] => return Some(0),
        // Empty, or a leading zero on a longer id.
        [] | [b'0', ..] => return None,
        _ => {}
    }
    let mut value: u64 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
        if value > MAX_OP_ID {
            return None;
        }
    }
    Some(value)
}

/// Who evidence belongs to: the tenant, principal id and kind of the caller.
///
/// Roles are not part of it: they do not name the caller, and an HTTP request
/// carries its own token. Borrowed views, so a check of a known scope builds
/// no owned key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayScope<'a> {
    /// The principal's tenant, `None` when its token carried no tenant claim.
    pub tenant: Option<&'a str>,
    /// The principal's id (`sub`).
    pub principal_id: &'a str,
    /// Whether the token named a user or a guest.
    pub kind: PrincipalKind,
}

impl<'a> ReplayScope<'a> {
    /// The scope of a principal: its tenant, id and kind, never its roles.
    #[must_use]
    pub fn of(principal: &'a Principal) -> Self {
        Self {
            tenant: principal.tenant.as_deref(),
            principal_id: principal.id.as_str(),
            kind: principal.kind,
        }
    }
}

/// An op's replay identity under a scope: what the index checks and marks.
///
/// Built only by [`AppliedOps::replay_key`], so the fingerprint is always taken
/// under this process's key and the partition is always the op key's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayKey<'a> {
    scope: ReplayScope<'a>,
    origin: OpOrigin,
    id: u64,
    fingerprint: u64,
    partition: u32,
}

impl<'a> ReplayKey<'a> {
    /// The scope the op's evidence is kept under.
    #[must_use]
    pub fn scope(&self) -> ReplayScope<'a> {
        self.scope
    }

    /// The engine that wrote the op's row.
    #[must_use]
    pub fn origin(&self) -> OpOrigin {
        self.origin
    }

    /// The op's decimal id.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// A 64-bit hash of the op's map name and key under this process's key.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// The partition the op's mark lives in: `hash_to_partition(op.key)`.
    ///
    /// Taken from the op itself and never from the dispatch context, which on
    /// the single-op path need not be the key's partition: two copies of one op
    /// arriving by different paths must look in the same place.
    #[must_use]
    pub fn partition(&self) -> u32 {
        self.partition
    }
}

/// Which evidence showed an op to be a replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayEvidence {
    /// The op's id is below the floor its engine reported for its origin.
    Floor,
    /// This process marked the op's id with the same fingerprint.
    Mark,
}

/// The answer of [`AppliedOps::check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayCheck {
    /// No evidence covers the op: apply it.
    Apply,
    /// The op was already applied: acknowledge it and change nothing.
    Replay(ReplayEvidence),
}

/// The bounds of an [`AppliedOps`]. [`Default`] gives the production bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayCaps {
    /// Marks every partition holds unconditionally.
    pub partition_reserve: usize,
    /// Marks shared by the partitions above their reserve.
    pub mark_pool: usize,
    /// Floor entries per floor stripe.
    pub floor_stripe_cap: usize,
}

impl Default for ReplayCaps {
    fn default() -> Self {
        Self {
            partition_reserve: DEFAULT_PARTITION_RESERVE,
            mark_pool: DEFAULT_MARK_POOL,
            floor_stripe_cap: DEFAULT_FLOOR_STRIPE_CAP,
        }
    }
}

/// The node's applied-op replay index, owned by the CRDT service.
///
/// Every method is synchronous and none awaits: a floors report must run to
/// completion or not at all once the pipeline future reaches it, so a caller
/// awaiting the floors operation knows the raise is done when it returns.
///
/// Lock order: no path takes a partition lock while it holds a floor-stripe
/// lock. The check and the mark read a floor into a local and release the
/// floor stripe before they lock the partition; a floors report takes only
/// floor-stripe write locks; eviction counting reads one floor stripe at a time
/// while it holds the partition lock. With `parking_lot` locks and a waiting
/// writer, the reverse nesting would deadlock.
pub struct AppliedOps {
    /// The one keyed hasher of the index, drawn at construction, so every hash
    /// of a scope and origin, and every fingerprint, is taken under one key.
    hasher: RandomState,
    caps: ReplayCaps,
    /// Marks, one stripe per partition: the check reorders the LRU, so it needs
    /// the stripe exclusively.
    partitions: Box<[Mutex<PartitionMarks>]>,
    /// Floors, striped by the scope-and-origin hash; the per-op check only
    /// reads them.
    floors: Box<[RwLock<Slab<u64>>]>,
    /// Pool slots in use: every partition holding `n` marks holds
    /// `max(0, n - reserve)` of them.
    pool_used: AtomicUsize,
    metrics: ReplayMetrics,
}

impl Default for AppliedOps {
    fn default() -> Self {
        Self::new()
    }
}

impl AppliedOps {
    /// An index with the production bounds.
    #[must_use]
    pub fn new() -> Self {
        Self::with_caps(ReplayCaps::default())
    }

    /// An index with lowered bounds, so tests can reach them.
    ///
    /// A reserve or a floor-stripe cap of 0 is taken as 1: an insert at a full
    /// bound evicts from its own stripe, so the stripe must be able to hold the
    /// entry being inserted.
    #[doc(hidden)]
    #[must_use]
    pub fn with_caps(caps: ReplayCaps) -> Self {
        let caps = ReplayCaps {
            partition_reserve: caps.partition_reserve.max(1),
            mark_pool: caps.mark_pool,
            floor_stripe_cap: caps.floor_stripe_cap.max(1),
        };
        Self {
            hasher: RandomState::new(),
            caps,
            partitions: (0..PARTITION_COUNT)
                .map(|_| Mutex::new(PartitionMarks::default()))
                .collect(),
            floors: (0..FLOOR_STRIPES)
                .map(|_| RwLock::new(Slab::new()))
                .collect(),
            pool_used: AtomicUsize::new(0),
            metrics: ReplayMetrics::register(),
        }
    }

    /// The replay key of `op` under `scope`, or `None` when the op has no
    /// identity (no origin, or an id that is not a decimal id); such an op is
    /// applied as it always was.
    #[must_use]
    pub fn replay_key<'a>(&self, scope: ReplayScope<'a>, op: &ClientOp) -> Option<ReplayKey<'a>> {
        let origin = op.op_origin?;
        let id = parse_op_id(op.id.as_deref()?)?;
        Some(ReplayKey {
            scope,
            origin,
            id,
            fingerprint: self
                .hasher
                .hash_one((op.map_name.as_str(), op.key.as_str())),
            partition: hash_to_partition(&op.key),
        })
    }

    /// The hash of a scope and origin: the one function every insert, lookup
    /// and floor-stripe choice uses, so an owned entry and a borrowed probe can
    /// never hash differently.
    #[must_use]
    pub fn scope_hash(
        &self,
        tenant: Option<&str>,
        principal_id: &str,
        kind: PrincipalKind,
        origin: &OpOrigin,
    ) -> u64 {
        self.hasher
            .hash_one((tenant, principal_id, kind_byte(kind), origin))
    }

    /// Whether the op `key` names was already applied. Called under the key's
    /// writer, after admission and before the stamp and the apply.
    ///
    /// Allocates nothing when the scope and origin are known: the probe is
    /// borrowed, and a node its floor empties goes onto the intrusive free list.
    #[must_use]
    pub fn check(&self, key: &ReplayKey<'_>) -> ReplayCheck {
        let scope = key.scope;
        let hash = self.scope_hash(scope.tenant, scope.principal_id, scope.kind, &key.origin);
        let floor = self.floor_of(hash, &scope, &key.origin);
        let answer = {
            let mut guard = self.partitions[key.partition as usize].lock();
            let marks = &mut *guard;
            let node = self.touch_marks(marks, hash, &scope, &key.origin, floor);
            if floor.is_some_and(|f| key.id < f) {
                ReplayCheck::Replay(ReplayEvidence::Floor)
            } else if node
                .is_some_and(|i| marks.slab.value(i).get(&key.id) == Some(&key.fingerprint))
            {
                ReplayCheck::Replay(ReplayEvidence::Mark)
            } else {
                ReplayCheck::Apply
            }
        };
        match answer {
            ReplayCheck::Replay(ReplayEvidence::Floor) => self.metrics.skipped_floor.increment(1),
            ReplayCheck::Replay(ReplayEvidence::Mark) => self.metrics.skipped_mark.increment(1),
            ReplayCheck::Apply => {}
        }
        answer
    }

    /// Records that the op `key` names was applied. Called under the key's
    /// writer, after an apply that returned `Ok`, with no await in between.
    ///
    /// An op whose id is below its floor is not marked: the floor covers it.
    pub fn mark(&self, key: &ReplayKey<'_>) {
        let scope = key.scope;
        let hash = self.scope_hash(scope.tenant, scope.principal_id, scope.kind, &key.origin);
        let floor = self.floor_of(hash, &scope, &key.origin);
        let mut guard = self.partitions[key.partition as usize].lock();
        let marks = &mut *guard;
        let node = self.touch_marks(marks, hash, &scope, &key.origin, floor);
        if floor.is_some_and(|f| key.id < f) {
            return;
        }
        if let Some(i) = node {
            if let Some(fingerprint) = marks.slab.value_mut(i).get_mut(&key.id) {
                // An id taken again (for another key, out of contract) answers
                // for its latest op; the count is unchanged.
                *fingerprint = key.fingerprint;
                return;
            }
        }
        let evicted = if marks.count < self.caps.partition_reserve || self.take_pool_slot() {
            marks.count += 1;
            self.metrics.marks.increment(1.0);
            false
        } else {
            // The evicted mark's pool slot passes to the inserted mark, so
            // neither the count nor the pool changes.
            self.evict_one_mark(marks);
            true
        };
        // The eviction may have emptied and freed the target node (when it was
        // the partition's only one); nothing was inserted since, so a vacant
        // slot still reads as vacant.
        let node = node.filter(|&i| !evicted || marks.slab.is_live(i));
        let i = node.unwrap_or_else(|| {
            marks
                .slab
                .insert(hash, &scope, &key.origin, BTreeMap::new())
        });
        marks.slab.value_mut(i).insert(key.id, key.fingerprint);
    }

    /// Raises the floors of `scope` to the reported values; a lower value is
    /// ignored and does not touch its entry. Contains no await, so it runs to
    /// completion or not at all; it never locks a partition.
    pub fn raise_floors(&self, scope: ReplayScope<'_>, floors: &OpOriginFloors) {
        for (origin, value) in floors.iter() {
            let hash = self.scope_hash(scope.tenant, scope.principal_id, scope.kind, &origin);
            let mut stripe = self.floors[floor_stripe(hash)].write();
            if let Some(i) = stripe.find(hash, &scope, &origin) {
                if value >= *stripe.value(i) {
                    *stripe.value_mut(i) = value;
                    stripe.touch(i);
                }
                continue;
            }
            if stripe.len >= self.caps.floor_stripe_cap {
                if let Some(lru) = stripe.lru() {
                    stripe.remove(lru);
                    self.metrics.evicted_floor.increment(1);
                    self.metrics.floors.decrement(1.0);
                }
            }
            stripe.insert(hash, &scope, &origin, value);
            self.metrics.floors.increment(1.0);
        }
    }

    /// The floor of a scope and origin, read under the stripe's read lock and
    /// released before the caller locks anything else.
    fn floor_of(&self, hash: u64, scope: &ReplayScope<'_>, origin: &OpOrigin) -> Option<u64> {
        let stripe = self.floors[floor_stripe(hash)].read();
        stripe.find(hash, scope, origin).map(|i| *stripe.value(i))
    }

    /// Touches a scope and origin in a partition: drops its marks below
    /// `floor`, frees its node if that empties it, else moves it to the head of
    /// the LRU. Returns the node, if one is left.
    fn touch_marks(
        &self,
        marks: &mut PartitionMarks,
        hash: u64,
        scope: &ReplayScope<'_>,
        origin: &OpOrigin,
        floor: Option<u64>,
    ) -> Option<u32> {
        let i = marks.slab.find(hash, scope, origin)?;
        if let Some(f) = floor {
            let ids = marks.slab.value_mut(i);
            let mut dropped = 0usize;
            while ids.first_key_value().is_some_and(|(&id, _)| id < f) {
                ids.pop_first();
                dropped += 1;
            }
            let emptied = ids.is_empty();
            for _ in 0..dropped {
                self.lose_mark(marks);
            }
            if emptied {
                marks.slab.remove(i);
                return None;
            }
        }
        marks.slab.touch(i);
        Some(i)
    }

    /// A mark the partition loses with nothing taking its place: above the
    /// reserve it held a pool slot, which goes back.
    fn lose_mark(&self, marks: &mut PartitionMarks) {
        if marks.count > self.caps.partition_reserve {
            self.pool_used.fetch_sub(1, Ordering::AcqRel);
        }
        marks.count -= 1;
        self.metrics.marks.decrement(1.0);
    }

    /// Takes one pool slot if the pool has one; changes nothing otherwise, so
    /// the pool never exceeds its bound, also under concurrent partitions.
    fn take_pool_slot(&self) -> bool {
        let pool = self.caps.mark_pool;
        self.pool_used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                (used < pool).then_some(used + 1)
            })
            .is_ok()
    }

    /// Evicts exactly one mark: the lowest id of the partition's least recently
    /// touched scope and origin. Every node holds a mark (an emptied node is
    /// freed at once), and a partition at its reserve holds at least one.
    fn evict_one_mark(&self, marks: &mut PartitionMarks) {
        let Some(victim) = marks.slab.lru() else {
            return;
        };
        let Some((id, _)) = marks.slab.value_mut(victim).pop_first() else {
            return;
        };
        let floor = {
            let node = &marks.slab.nodes[victim as usize];
            let owner = node.owner.as_ref().map(Owner::scope);
            owner.and_then(|(scope, origin)| self.floor_of(node.hash, &scope, origin))
        };
        if floor.is_some_and(|f| id < f) {
            self.metrics.evicted_superseded.increment(1);
        } else {
            self.metrics.evicted_mark.increment(1);
        }
        if marks.slab.value(victim).is_empty() {
            marks.slab.remove(victim);
        }
    }
}

fn floor_stripe(hash: u64) -> usize {
    // The remainder is below FLOOR_STRIPES, so it always fits a usize.
    usize::try_from(hash % FLOOR_STRIPES as u64).unwrap_or(0)
}

/// `PrincipalKind` derives no `Hash`; it is hashed as a discriminant byte, by an
/// exhaustive match so a new variant fails to compile rather than collide.
fn kind_byte(kind: PrincipalKind) -> u8 {
    match kind {
        PrincipalKind::User => 0,
        PrincipalKind::Guest => 1,
    }
}

/// One partition's marks: per scope and origin, id → fingerprint.
#[derive(Default)]
struct PartitionMarks {
    slab: Slab<BTreeMap<u64, u64>>,
    /// Marks held, summed over the nodes.
    count: usize,
}

/// The owned scope and origin of a slab node, compared exactly against a
/// borrowed probe: a hash collision only shares a bucket, never evidence.
struct Owner {
    tenant: Option<Box<str>>,
    principal_id: Box<str>,
    kind: PrincipalKind,
    origin: OpOrigin,
}

impl Owner {
    fn new(scope: &ReplayScope<'_>, origin: &OpOrigin) -> Self {
        Self {
            tenant: scope.tenant.map(Box::from),
            principal_id: Box::from(scope.principal_id),
            kind: scope.kind,
            origin: *origin,
        }
    }

    fn is(&self, scope: &ReplayScope<'_>, origin: &OpOrigin) -> bool {
        self.origin == *origin
            && self.kind == scope.kind
            && *self.principal_id == *scope.principal_id
            && self.tenant.as_deref() == scope.tenant
    }

    fn scope(&self) -> (ReplayScope<'_>, &OpOrigin) {
        (
            ReplayScope {
                tenant: self.tenant.as_deref(),
                principal_id: &self.principal_id,
                kind: self.kind,
            },
            &self.origin,
        )
    }
}

/// No index: the end of a list.
const NIL: u32 = u32::MAX;

/// A slab slot. Live, it is a scope-and-origin entry linked into the LRU list
/// by `prev` / `next`; vacant, `owner` is `None` and `next` threads the free
/// list, so freeing a slot writes indices and allocates nothing.
struct Node<V> {
    owner: Option<Owner>,
    hash: u64,
    value: V,
    prev: u32,
    next: u32,
}

/// Scope-and-origin entries of one stripe, ordered by an intrusive doubly
/// linked LRU list over slab indices (head = most recently touched), so a
/// touch and an eviction rewrite indices and never move an entry.
struct Slab<V> {
    nodes: Vec<Node<V>>,
    /// Scope-and-origin hash → live slab indices with that hash.
    buckets: HashMap<u64, Vec<u32>>,
    head: u32,
    tail: u32,
    /// Head of the free list of vacant slots.
    free: u32,
    /// Live entries.
    len: usize,
}

impl<V> Default for Slab<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> Slab<V> {
    fn new() -> Self {
        Self {
            nodes: Vec::new(),
            buckets: HashMap::new(),
            head: NIL,
            tail: NIL,
            free: NIL,
            len: 0,
        }
    }

    fn find(&self, hash: u64, scope: &ReplayScope<'_>, origin: &OpOrigin) -> Option<u32> {
        self.buckets.get(&hash)?.iter().copied().find(|&i| {
            self.nodes[i as usize]
                .owner
                .as_ref()
                .is_some_and(|owner| owner.is(scope, origin))
        })
    }

    fn value(&self, i: u32) -> &V {
        &self.nodes[i as usize].value
    }

    fn value_mut(&mut self, i: u32) -> &mut V {
        &mut self.nodes[i as usize].value
    }

    fn is_live(&self, i: u32) -> bool {
        self.nodes[i as usize].owner.is_some()
    }

    /// The least recently touched live entry.
    fn lru(&self) -> Option<u32> {
        (self.tail != NIL).then_some(self.tail)
    }

    fn unlink(&mut self, i: u32) {
        let (prev, next) = {
            let node = &self.nodes[i as usize];
            (node.prev, node.next)
        };
        if prev == NIL {
            self.head = next;
        } else {
            self.nodes[prev as usize].next = next;
        }
        if next == NIL {
            self.tail = prev;
        } else {
            self.nodes[next as usize].prev = prev;
        }
    }

    fn link_front(&mut self, i: u32) {
        let old = self.head;
        {
            let node = &mut self.nodes[i as usize];
            node.prev = NIL;
            node.next = old;
        }
        if old == NIL {
            self.tail = i;
        } else {
            self.nodes[old as usize].prev = i;
        }
        self.head = i;
    }

    fn touch(&mut self, i: u32) {
        if self.head != i {
            self.unlink(i);
            self.link_front(i);
        }
    }

    /// Inserts a new entry at the head; may allocate (a slab slot when the free
    /// list is empty, a bucket, the owned scope and origin).
    fn insert(&mut self, hash: u64, scope: &ReplayScope<'_>, origin: &OpOrigin, value: V) -> u32 {
        let node = Node {
            owner: Some(Owner::new(scope, origin)),
            hash,
            value,
            prev: NIL,
            next: NIL,
        };
        let i = if self.free == NIL {
            let i = u32::try_from(self.nodes.len())
                .ok()
                .filter(|&i| i != NIL)
                .expect("a stripe holds fewer than u32::MAX entries: its caps bound it");
            self.nodes.push(node);
            i
        } else {
            let i = self.free;
            self.free = self.nodes[i as usize].next;
            self.nodes[i as usize] = node;
            i
        };
        self.buckets.entry(hash).or_default().push(i);
        self.link_front(i);
        self.len += 1;
        i
    }
}

impl<V: Default> Slab<V> {
    /// Frees a live entry onto the free list. Allocates nothing: the free list
    /// is threaded through the vacant slots, and an emptied bucket is removed.
    fn remove(&mut self, i: u32) {
        self.unlink(i);
        let hash = self.nodes[i as usize].hash;
        if let Some(bucket) = self.buckets.get_mut(&hash) {
            if let Some(at) = bucket.iter().position(|&j| j == i) {
                bucket.swap_remove(at);
            }
            if bucket.is_empty() {
                self.buckets.remove(&hash);
            }
        }
        let free = self.free;
        let node = &mut self.nodes[i as usize];
        node.owner = None;
        node.value = V::default();
        node.prev = NIL;
        node.next = free;
        self.free = i;
        self.len -= 1;
    }
}

/// Ops skipped as replays, by the evidence that covered them. Origins never
/// appear in a label.
pub const METRIC_OP_REPLAY_SKIPPED_TOTAL: &str = "topgun_op_replay_skipped_total";
/// Evicted evidence, by kind.
pub const METRIC_OP_REPLAY_EVICTIONS_TOTAL: &str = "topgun_op_replay_evictions_total";
/// Marks held by the node.
pub const METRIC_OP_REPLAY_MARKS: &str = "topgun_op_replay_marks";
/// Floor entries held by the node; the only node-wide floor count, never read
/// to decide anything.
pub const METRIC_OP_REPLAY_FLOORS: &str = "topgun_op_replay_floors";

/// Handles resolved once, at construction, and touched so every series and
/// label value renders at zero before the first scrape.
struct ReplayMetrics {
    skipped_floor: Counter,
    skipped_mark: Counter,
    evicted_mark: Counter,
    evicted_superseded: Counter,
    evicted_floor: Counter,
    marks: Gauge,
    floors: Gauge,
}

impl ReplayMetrics {
    fn register() -> Self {
        let counter = |name: &'static str, evidence: &'static str| {
            let handle = metrics::counter!(name, "evidence" => evidence);
            handle.increment(0);
            handle
        };
        let gauge = |name: &'static str| {
            let handle = metrics::gauge!(name);
            handle.set(0.0);
            handle
        };
        Self {
            skipped_floor: counter(METRIC_OP_REPLAY_SKIPPED_TOTAL, "floor"),
            skipped_mark: counter(METRIC_OP_REPLAY_SKIPPED_TOTAL, "mark"),
            evicted_mark: counter(METRIC_OP_REPLAY_EVICTIONS_TOTAL, "mark"),
            evicted_superseded: counter(METRIC_OP_REPLAY_EVICTIONS_TOTAL, "mark_superseded"),
            evicted_floor: counter(METRIC_OP_REPLAY_EVICTIONS_TOTAL, "floor"),
            marks: gauge(METRIC_OP_REPLAY_MARKS),
            floors: gauge(METRIC_OP_REPLAY_FLOORS),
        }
    }
}

#[cfg(test)]
impl AppliedOps {
    fn pool_used(&self) -> usize {
        self.pool_used.load(Ordering::Acquire)
    }

    fn partition_marks(&self, partition: u32) -> usize {
        self.partitions[partition as usize].lock().count
    }

    fn partition_nodes(&self, partition: u32) -> usize {
        self.partitions[partition as usize].lock().slab.len
    }

    fn partition_slab_len(&self, partition: u32) -> usize {
        self.partitions[partition as usize].lock().slab.nodes.len()
    }

    fn floor_stripe(&self, scope: ReplayScope<'_>, origin: &OpOrigin) -> usize {
        floor_stripe(self.scope_hash(scope.tenant, scope.principal_id, scope.kind, origin))
    }

    fn floor_stripe_len(&self, stripe: usize) -> usize {
        self.floors[stripe].read().len
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicBool, Ordering};

    use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusRecorder};
    use proptest::prelude::*;
    use topgun_core::messages::base::{OpOrigin, OpOriginFloors};
    use topgun_core::messages::ClientOp;
    use topgun_core::types::{Principal, PrincipalKind};

    use super::*;

    fn origin(n: u64) -> OpOrigin {
        OpOrigin::from_hex(&format!("{n:032x}")).expect("32 hex digits")
    }

    fn scope<'a>(
        tenant: Option<&'a str>,
        principal_id: &'a str,
        kind: PrincipalKind,
    ) -> ReplayScope<'a> {
        ReplayScope {
            tenant,
            principal_id,
            kind,
        }
    }

    fn user<'a>(tenant: &'a str, principal_id: &'a str) -> ReplayScope<'a> {
        scope(Some(tenant), principal_id, PrincipalKind::User)
    }

    /// A key with a chosen partition and fingerprint, so a test can aim at a
    /// partition without searching for op keys that hash into it.
    fn key(
        scope: ReplayScope<'_>,
        origin: OpOrigin,
        id: u64,
        fingerprint: u64,
        partition: u32,
    ) -> ReplayKey<'_> {
        ReplayKey {
            scope,
            origin,
            id,
            fingerprint,
            partition,
        }
    }

    fn caps(partition_reserve: usize, mark_pool: usize, floor_stripe_cap: usize) -> ReplayCaps {
        ReplayCaps {
            partition_reserve,
            mark_pool,
            floor_stripe_cap,
        }
    }

    fn floors(pairs: &[(OpOrigin, u64)]) -> OpOriginFloors {
        OpOriginFloors::from_pairs(pairs.iter().copied())
    }

    fn op(id: Option<&str>, origin: Option<OpOrigin>, map_name: &str, key: &str) -> ClientOp {
        ClientOp {
            id: id.map(str::to_owned),
            map_name: map_name.to_owned(),
            key: key.to_owned(),
            op_origin: origin,
            ..ClientOp::default()
        }
    }

    fn total_marks(ops: &AppliedOps, partitions: u32) -> usize {
        (0..partitions).map(|p| ops.partition_marks(p)).sum()
    }

    fn pooled(ops: &AppliedOps, partitions: u32) -> usize {
        let reserve = ops.caps.partition_reserve;
        (0..partitions)
            .map(|p| ops.partition_marks(p).saturating_sub(reserve))
            .sum()
    }

    /// The value of one rendered series line, `name{labels} value`.
    fn series(rendered: &str, series: &str) -> Option<f64> {
        rendered.lines().find_map(|line| {
            let rest = line.strip_prefix(series)?;
            rest.strip_prefix(' ')?.trim().parse().ok()
        })
    }

    fn recorded(caps: ReplayCaps) -> (PrometheusRecorder, AppliedOps) {
        let recorder = PrometheusBuilder::new().build_recorder();
        // Handles are resolved inside the closure, so they stay bound to this
        // recorder for the index's whole life, on any thread.
        let ops = metrics::with_local_recorder(&recorder, || AppliedOps::with_caps(caps));
        (recorder, ops)
    }

    const SKIPPED_FLOOR: &str = r#"topgun_op_replay_skipped_total{evidence="floor"}"#;
    const SKIPPED_MARK: &str = r#"topgun_op_replay_skipped_total{evidence="mark"}"#;
    const EVICTED_MARK: &str = r#"topgun_op_replay_evictions_total{evidence="mark"}"#;
    const EVICTED_SUPERSEDED: &str =
        r#"topgun_op_replay_evictions_total{evidence="mark_superseded"}"#;
    const EVICTED_FLOOR: &str = r#"topgun_op_replay_evictions_total{evidence="floor"}"#;
    const MARKS: &str = "topgun_op_replay_marks";
    const FLOORS: &str = "topgun_op_replay_floors";

    // ---- identity ----------------------------------------------------------

    #[test]
    fn decimal_ids_have_identity_and_other_texts_do_not() {
        assert_eq!(parse_op_id("0"), Some(0));
        assert_eq!(parse_op_id("1"), Some(1));
        assert_eq!(parse_op_id("9007199254740991"), Some(MAX_OP_ID));
        for text in [
            "01",
            "+1",
            "1.0",
            " 1",
            "1 ",
            "",
            "-1",
            "9007199254740992",
            "18446744073709551616",
            "abc",
        ] {
            assert_eq!(parse_op_id(text), None, "{text:?} must have no identity");
        }
    }

    #[test]
    fn an_op_without_origin_or_decimal_id_has_no_replay_key() {
        let ops = AppliedOps::new();
        let s = user("t1", "u");
        let o = origin(1);
        assert!(ops
            .replay_key(s, &op(Some("7"), Some(o), "m", "k"))
            .is_some());
        assert!(ops.replay_key(s, &op(Some("7"), None, "m", "k")).is_none());
        assert!(ops.replay_key(s, &op(None, Some(o), "m", "k")).is_none());
        assert!(ops
            .replay_key(s, &op(Some("07"), Some(o), "m", "k"))
            .is_none());
        assert!(ops
            .replay_key(s, &op(Some("+7"), Some(o), "m", "k"))
            .is_none());
        assert!(ops
            .replay_key(s, &op(Some("9007199254740992"), Some(o), "m", "k"))
            .is_none());
    }

    #[test]
    fn replay_key_partition_and_fingerprint_come_from_the_op() {
        let ops = AppliedOps::new();
        let s = user("t1", "u");
        let k = ops
            .replay_key(s, &op(Some("7"), Some(origin(1)), "m", "key-a"))
            .unwrap();
        assert_eq!(k.id(), 7);
        assert_eq!(k.origin(), origin(1));
        assert_eq!(k.scope(), s);
        assert_eq!(k.partition(), topgun_core::hash_to_partition("key-a"));
        let same = ops
            .replay_key(s, &op(Some("8"), Some(origin(2)), "m", "key-a"))
            .unwrap();
        assert_eq!(k.fingerprint(), same.fingerprint());
        let other_key = ops
            .replay_key(s, &op(Some("7"), Some(origin(1)), "m", "key-b"))
            .unwrap();
        let other_map = ops
            .replay_key(s, &op(Some("7"), Some(origin(1)), "n", "key-a"))
            .unwrap();
        assert_ne!(k.fingerprint(), other_key.fingerprint());
        assert_ne!(k.fingerprint(), other_map.fingerprint());
    }

    // ---- check and mark ----------------------------------------------------

    #[test]
    fn a_marked_op_is_a_replay_by_its_mark() {
        let ops = AppliedOps::new();
        let k = key(user("t1", "u"), origin(1), 5, 42, 3);
        assert_eq!(ops.check(&k), ReplayCheck::Apply);
        ops.mark(&k);
        assert_eq!(ops.check(&k), ReplayCheck::Replay(ReplayEvidence::Mark));
        // Another id of the same origin is not covered.
        let next = key(user("t1", "u"), origin(1), 6, 42, 3);
        assert_eq!(ops.check(&next), ReplayCheck::Apply);
    }

    #[test]
    fn a_mark_with_another_fingerprint_is_not_a_replay() {
        let ops = AppliedOps::new();
        ops.mark(&key(user("t1", "u"), origin(1), 5, 42, 3));
        assert_eq!(
            ops.check(&key(user("t1", "u"), origin(1), 5, 43, 3)),
            ReplayCheck::Apply
        );
    }

    #[test]
    fn a_mark_is_looked_up_in_its_own_partition_only() {
        let ops = AppliedOps::new();
        ops.mark(&key(user("t1", "u"), origin(1), 5, 42, 3));
        assert_eq!(
            ops.check(&key(user("t1", "u"), origin(1), 5, 42, 4)),
            ReplayCheck::Apply
        );
    }

    #[test]
    fn an_id_below_a_raised_floor_is_a_replay_by_floor() {
        let ops = AppliedOps::new();
        let s = user("t1", "u");
        ops.raise_floors(s, &floors(&[(origin(1), 10)]));
        assert_eq!(
            ops.check(&key(s, origin(1), 9, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Floor)
        );
        assert_eq!(ops.check(&key(s, origin(1), 10, 1, 0)), ReplayCheck::Apply);
        assert_eq!(ops.check(&key(s, origin(2), 9, 1, 0)), ReplayCheck::Apply);
    }

    #[test]
    fn a_lower_floor_is_ignored_and_a_higher_one_is_taken() {
        let ops = AppliedOps::new();
        let s = user("t1", "u");
        ops.raise_floors(s, &floors(&[(origin(1), 10)]));
        ops.raise_floors(s, &floors(&[(origin(1), 4)]));
        assert_eq!(
            ops.check(&key(s, origin(1), 9, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Floor)
        );
        ops.raise_floors(s, &floors(&[(origin(1), 1_000)]));
        assert_eq!(
            ops.check(&key(s, origin(1), 999, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Floor)
        );
    }

    #[test]
    fn an_op_below_the_floor_at_mark_time_is_not_marked() {
        let ops = AppliedOps::new();
        let s = user("t1", "u");
        ops.raise_floors(s, &floors(&[(origin(1), 10)]));
        ops.mark(&key(s, origin(1), 3, 1, 0));
        assert_eq!(ops.partition_marks(0), 0);
        ops.mark(&key(s, origin(1), 10, 1, 0));
        assert_eq!(ops.partition_marks(0), 1);
    }

    // ---- scope -------------------------------------------------------------

    #[test]
    fn marks_are_not_consulted_across_scopes() {
        let ops = AppliedOps::new();
        let o = origin(1);
        ops.mark(&key(user("t1", "u"), o, 5, 42, 3));
        for other in [
            user("t2", "u"),
            user("t1", "v"),
            scope(Some("t1"), "u", PrincipalKind::Guest),
            scope(None, "u", PrincipalKind::User),
        ] {
            assert_eq!(
                ops.check(&key(other, o, 5, 42, 3)),
                ReplayCheck::Apply,
                "{other:?} must not see (t1, u, user)'s mark"
            );
        }
        assert_eq!(
            ops.check(&key(user("t1", "u"), o, 5, 42, 3)),
            ReplayCheck::Replay(ReplayEvidence::Mark)
        );
    }

    #[test]
    fn floors_are_not_consulted_across_scopes() {
        let ops = AppliedOps::new();
        let o = origin(1);
        ops.raise_floors(user("t1", "u"), &floors(&[(o, 10)]));
        for other in [
            user("t2", "u"),
            user("t1", "v"),
            scope(Some("t1"), "u", PrincipalKind::Guest),
            scope(None, "u", PrincipalKind::User),
        ] {
            assert_eq!(
                ops.check(&key(other, o, 5, 42, 3)),
                ReplayCheck::Apply,
                "{other:?} must not see (t1, u, user)'s floor"
            );
        }
    }

    #[test]
    fn principals_differing_only_in_roles_share_one_scope() {
        let ops = AppliedOps::new();
        let admin = Principal {
            id: "u".to_owned(),
            roles: vec!["admin".to_owned()],
            tenant: Some("t1".to_owned()),
            kind: PrincipalKind::User,
        };
        let reader = Principal {
            roles: vec!["reader".to_owned(), "x".to_owned()],
            ..admin.clone()
        };
        let o = origin(1);
        ops.mark(&key(ReplayScope::of(&admin), o, 5, 42, 3));
        ops.raise_floors(ReplayScope::of(&admin), &floors(&[(o, 3)]));
        assert_eq!(
            ops.check(&key(ReplayScope::of(&reader), o, 5, 42, 3)),
            ReplayCheck::Replay(ReplayEvidence::Mark)
        );
        assert_eq!(
            ops.check(&key(ReplayScope::of(&reader), o, 2, 42, 3)),
            ReplayCheck::Replay(ReplayEvidence::Floor)
        );
    }

    // ---- bounds ------------------------------------------------------------

    #[test]
    fn marks_never_exceed_reserve_plus_pool() {
        let (r, pool) = (3, 5);
        let ops = AppliedOps::with_caps(caps(r, pool, 8));
        let s = user("t", "u");
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for i in 0..2_000u64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let partition = u32::try_from(x % 4).unwrap();
            ops.mark(&key(s, origin(x % 7), i, 1, partition));
            assert!(total_marks(&ops, 4) <= 4 * r + pool);
            assert!(ops.pool_used() <= pool);
            assert_eq!(ops.pool_used(), pooled(&ops, 4));
        }
        assert_eq!(total_marks(&ops, 4), 4 * r + pool);
    }

    #[test]
    fn the_least_recently_touched_scope_loses_its_lowest_mark_first() {
        let ops = AppliedOps::with_caps(caps(4, 0, 8));
        let s = user("t", "u");
        let (a, b, c) = (origin(1), origin(2), origin(3));
        ops.mark(&key(s, a, 7, 1, 0));
        ops.mark(&key(s, a, 3, 1, 0));
        ops.mark(&key(s, b, 2, 1, 0));
        ops.mark(&key(s, c, 9, 1, 0));
        // `a` is the least recently touched until a check touches it.
        assert_eq!(
            ops.check(&key(s, a, 7, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Mark)
        );
        // Now `b` is the least recently touched: the insert evicts its only mark.
        ops.mark(&key(s, c, 10, 1, 0));
        assert_eq!(ops.partition_marks(0), 4);
        assert_eq!(ops.check(&key(s, b, 2, 1, 0)), ReplayCheck::Apply);
        // Then `a` (touched before `c`'s insert), lowest id first.
        ops.mark(&key(s, c, 11, 1, 0));
        assert_eq!(ops.check(&key(s, a, 3, 1, 0)), ReplayCheck::Apply);
        assert_eq!(
            ops.check(&key(s, a, 7, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Mark)
        );
        for id in [9, 10, 11] {
            assert_eq!(
                ops.check(&key(s, c, id, 1, 0)),
                ReplayCheck::Replay(ReplayEvidence::Mark)
            );
        }
    }

    #[test]
    fn the_inserting_mark_is_never_evicted() {
        let ops = AppliedOps::with_caps(caps(1, 0, 8));
        let s = user("t", "u");
        let a = origin(1);
        ops.mark(&key(s, a, 5, 1, 0));
        // A lower id into the same, only, scope: the eviction takes the mark
        // that was there, never the one being inserted.
        ops.mark(&key(s, a, 2, 1, 0));
        assert_eq!(
            ops.check(&key(s, a, 2, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Mark)
        );
        assert_eq!(ops.check(&key(s, a, 5, 1, 0)), ReplayCheck::Apply);
        assert_eq!(ops.partition_marks(0), 1);
    }

    #[test]
    fn an_evicted_marks_op_is_applied_when_replayed() {
        let ops = AppliedOps::with_caps(caps(2, 0, 8));
        let s = user("t", "u");
        let first = key(s, origin(1), 1, 1, 5);
        ops.mark(&first);
        ops.mark(&key(s, origin(2), 1, 1, 5));
        ops.mark(&key(s, origin(3), 1, 1, 5));
        assert_eq!(ops.check(&first), ReplayCheck::Apply);
    }

    #[test]
    fn a_partition_below_its_reserve_keeps_a_mark_while_the_pool_is_exhausted() {
        let (r, pool) = (2, 4);
        let ops = AppliedOps::with_caps(caps(r, pool, 8));
        let s = user("t", "u");
        // Partitions 1..=3 take their reserves and the whole pool.
        for i in 0..20 {
            ops.mark(&key(s, origin(1), i, 1, 1 + u32::try_from(i % 3).unwrap()));
        }
        assert_eq!(ops.pool_used(), pool);
        assert_eq!(ops.partition_marks(0), 0);
        let starved = key(s, origin(9), 1, 1, 0);
        ops.mark(&starved);
        assert_eq!(ops.partition_marks(0), 1);
        assert_eq!(
            ops.check(&starved),
            ReplayCheck::Replay(ReplayEvidence::Mark)
        );
        let second = key(s, origin(9), 2, 1, 0);
        ops.mark(&second);
        assert_eq!(
            ops.check(&second),
            ReplayCheck::Replay(ReplayEvidence::Mark)
        );
        assert_eq!(
            ops.check(&starved),
            ReplayCheck::Replay(ReplayEvidence::Mark)
        );
        assert_eq!(total_marks(&ops, 4), 4 * r + pool);
    }

    /// `n` origins whose floors of scope `s` land in one floor stripe.
    fn same_stripe_origins(ops: &AppliedOps, s: ReplayScope<'_>, n: usize) -> Vec<OpOrigin> {
        let stripe_of = |o: &OpOrigin| {
            ops.scope_hash(s.tenant, s.principal_id, s.kind, o) % FLOOR_STRIPES as u64
        };
        let target = stripe_of(&origin(0));
        (0..)
            .map(origin)
            .filter(|o| stripe_of(o) == target)
            .take(n)
            .collect()
    }

    #[test]
    fn floor_eviction_is_lru_per_stripe_and_never_exceeds_the_stripe_cap() {
        let ops = AppliedOps::with_caps(caps(4, 0, 2));
        let s = user("t", "u");
        let o = same_stripe_origins(&ops, s, 4);
        let stripe = ops.floor_stripe(s, &o[0]);
        ops.raise_floors(s, &floors(&[(o[0], 10)]));
        ops.raise_floors(s, &floors(&[(o[1], 10)]));
        // A re-report of the same value touches o[0], so o[1] is the LRU entry.
        ops.raise_floors(s, &floors(&[(o[0], 10)]));
        ops.raise_floors(s, &floors(&[(o[2], 10)]));
        assert_eq!(ops.floor_stripe_len(stripe), 2);
        assert_eq!(ops.check(&key(s, o[1], 5, 1, 0)), ReplayCheck::Apply);
        assert_eq!(
            ops.check(&key(s, o[0], 5, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Floor)
        );
        assert_eq!(
            ops.check(&key(s, o[2], 5, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Floor)
        );
        // A raise touches too: o[2] is now the LRU entry after o[0] is raised.
        ops.raise_floors(s, &floors(&[(o[0], 20)]));
        ops.raise_floors(s, &floors(&[(o[3], 10)]));
        assert_eq!(ops.floor_stripe_len(stripe), 2);
        assert_eq!(ops.check(&key(s, o[2], 5, 1, 0)), ReplayCheck::Apply);
        for many in 0..50 {
            ops.raise_floors(s, &floors(&[(origin(1_000 + many), 3)]));
            for stripe in 0..FLOOR_STRIPES {
                assert!(ops.floor_stripe_len(stripe) <= 2);
            }
        }
    }

    #[test]
    fn a_lower_floor_report_does_not_touch_its_entry() {
        let ops = AppliedOps::with_caps(caps(4, 0, 2));
        let s = user("t", "u");
        let o = same_stripe_origins(&ops, s, 3);
        ops.raise_floors(s, &floors(&[(o[0], 10)]));
        ops.raise_floors(s, &floors(&[(o[1], 10)]));
        // Ignored, and no touch: o[0] stays the LRU entry and is evicted.
        ops.raise_floors(s, &floors(&[(o[0], 4)]));
        ops.raise_floors(s, &floors(&[(o[2], 10)]));
        assert_eq!(ops.check(&key(s, o[0], 5, 1, 0)), ReplayCheck::Apply);
        assert_eq!(
            ops.check(&key(s, o[1], 5, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Floor)
        );
    }

    #[test]
    fn eviction_counts_mark_superseded_and_floor_separately() {
        let (recorder, ops) = recorded(caps(1, 0, 1));
        let handle = recorder.handle();
        let s = user("t", "u");
        let (a, b, c) = (origin(1), origin(2), origin(3));
        ops.mark(&key(s, a, 5, 1, 0));
        // The floor covers a's mark without touching partition 0.
        ops.raise_floors(s, &floors(&[(a, 10)]));
        ops.mark(&key(s, b, 1, 1, 0));
        let rendered = handle.render();
        assert_eq!(series(&rendered, EVICTED_SUPERSEDED), Some(1.0));
        assert_eq!(series(&rendered, EVICTED_MARK), Some(0.0));
        ops.mark(&key(s, c, 1, 1, 0));
        let rendered = handle.render();
        assert_eq!(series(&rendered, EVICTED_SUPERSEDED), Some(1.0));
        assert_eq!(series(&rendered, EVICTED_MARK), Some(1.0));
        assert_eq!(series(&rendered, EVICTED_FLOOR), Some(0.0));
        let same = same_stripe_origins(&ops, s, 2);
        ops.raise_floors(s, &floors(&[(same[0], 1)]));
        ops.raise_floors(s, &floors(&[(same[1], 1)]));
        let rendered = handle.render();
        assert!(series(&rendered, EVICTED_FLOOR).unwrap() >= 1.0);
    }

    #[test]
    fn below_floor_marks_are_dropped_at_the_next_touch_and_give_back_their_pool_slots() {
        let (r, pool) = (1, 10);
        let ops = AppliedOps::with_caps(caps(r, pool, 8));
        let s = user("t", "u");
        let (a, b) = (origin(1), origin(2));
        for id in 0..4 {
            ops.mark(&key(s, a, id, 1, 0));
        }
        ops.mark(&key(s, b, 50, 1, 0));
        assert_eq!(ops.partition_marks(0), 5);
        assert_eq!(ops.pool_used(), 4);
        // The raise drops nothing by itself.
        ops.raise_floors(s, &floors(&[(a, 3)]));
        assert_eq!(ops.partition_marks(0), 5);
        // The next touch of (s, a) in the partition drops ids 0..3.
        assert_eq!(
            ops.check(&key(s, a, 3, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Mark)
        );
        assert_eq!(ops.partition_marks(0), 2);
        assert_eq!(ops.pool_used(), pooled(&ops, 1));
        assert_eq!(ops.pool_used(), 1);
        // A mark below the floor is not taken, and its touch drops the rest.
        ops.raise_floors(s, &floors(&[(a, 100)]));
        ops.mark(&key(s, a, 7, 1, 0));
        assert_eq!(ops.partition_marks(0), 1);
        assert_eq!(ops.pool_used(), 0);
    }

    #[test]
    fn the_check_frees_a_node_emptied_by_its_floor() {
        let ops = AppliedOps::with_caps(caps(8, 0, 8));
        let s = user("t", "u");
        let (a, b) = (origin(1), origin(2));
        ops.mark(&key(s, a, 1, 1, 0));
        ops.mark(&key(s, a, 2, 1, 0));
        ops.mark(&key(s, b, 1, 1, 0));
        assert_eq!(ops.partition_nodes(0), 2);
        ops.raise_floors(s, &floors(&[(a, 5)]));
        assert_eq!(
            ops.check(&key(s, a, 4, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Floor)
        );
        assert_eq!(ops.partition_nodes(0), 1);
        assert_eq!(ops.partition_marks(0), 1);
        // The vacated slot is reused, so (s, o) churn does not grow the slab.
        for n in 10..40 {
            let o = origin(n);
            ops.mark(&key(s, o, 1, 1, 0));
            ops.raise_floors(s, &floors(&[(o, 2)]));
            assert_eq!(
                ops.check(&key(s, o, 1, 1, 0)),
                ReplayCheck::Replay(ReplayEvidence::Floor)
            );
        }
        assert_eq!(ops.partition_nodes(0), 1);
        assert!(ops.partition_slab_len(0) <= 2);
        assert_eq!(
            ops.check(&key(s, b, 1, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Mark)
        );
    }

    #[test]
    fn concurrent_partitions_never_exceed_the_mark_cap_and_balance_the_pool() {
        const THREADS: u32 = 6;
        let (r, pool) = (4, 32);
        let (recorder, ops) = recorded(caps(r, pool, 8));
        let cap = THREADS as usize * r + pool;
        let done = AtomicBool::new(false);
        let started = AtomicBool::new(false);
        let mut sample_rounds = 0usize;
        std::thread::scope(|scope_| {
            let workers: Vec<_> = (0..THREADS)
                .map(|p| {
                    let ops = &ops;
                    let started = &started;
                    scope_.spawn(move || {
                        // Start only once the sampler has taken its first sample,
                        // so it overlaps the workers even on a loaded machine.
                        while !started.load(Ordering::Acquire) {
                            std::thread::yield_now();
                        }
                        let s = user("t", "u");
                        for i in 0..400u64 {
                            let o = origin((u64::from(p) << 32) | (i / 3));
                            let k = key(s, o, i, 1, p);
                            ops.mark(&k);
                            // The inserting mark is kept, whatever else ran.
                            assert_eq!(ops.check(&k), ReplayCheck::Replay(ReplayEvidence::Mark));
                        }
                    })
                })
                .collect();
            let sampler = scope_.spawn(|| {
                let mut n = 0usize;
                while !done.load(Ordering::Acquire) {
                    // With no floors in play no partition ever loses a mark
                    // without taking one, so a non-atomic sum never overstates.
                    assert!(total_marks(&ops, THREADS) <= cap);
                    assert!(ops.pool_used() <= pool);
                    n += 1;
                    started.store(true, Ordering::Release);
                    std::thread::yield_now();
                }
                n
            });
            // Stop the sampler whatever the workers did, so a failed worker
            // fails the test instead of leaving the sampler spinning.
            let outcomes: Vec<_> = workers
                .into_iter()
                .map(std::thread::ScopedJoinHandle::join)
                .collect();
            done.store(true, Ordering::Release);
            sample_rounds = sampler.join().unwrap();
            for outcome in outcomes {
                outcome.unwrap();
            }
        });
        assert!(sample_rounds > 0);
        let rendered = recorder.handle().render();
        let evictions = series(&rendered, EVICTED_MARK).unwrap()
            + series(&rendered, EVICTED_SUPERSEDED).unwrap();
        assert!(
            evictions > 0.0,
            "no eviction made to admit an insert happened"
        );
        assert_eq!(total_marks(&ops, THREADS), cap);
        assert_eq!(ops.pool_used(), pooled(&ops, THREADS));
        assert_eq!(ops.pool_used(), pool);
        assert_eq!(
            series(&rendered, MARKS),
            Some(f64::from(u32::try_from(cap).unwrap()))
        );
    }

    #[derive(Debug, Clone, Copy)]
    enum Step {
        Mark {
            so: usize,
            part: u32,
            id: u64,
            fp: u64,
        },
        Raise {
            so: usize,
            floor: u64,
        },
        Check {
            so: usize,
            part: u32,
            id: u64,
            fp: u64,
        },
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            4 => (0..8usize, 0..3u32, 0..24u64, 0..2u64)
                .prop_map(|(so, part, id, fp)| Step::Mark { so, part, id, fp }),
            1 => (0..8usize, 0..26u64).prop_map(|(so, floor)| Step::Raise { so, floor }),
            4 => (0..8usize, 0..3u32, 0..24u64, 0..2u64)
                .prop_map(|(so, part, id, fp)| Step::Check { so, part, id, fp }),
        ]
    }

    proptest! {
        /// A check answers "replay" only for an id marked with that fingerprint
        /// in that partition, or below a floor raised for that scope and
        /// origin; caps hold and the pool balances after every step.
        #[test]
        fn no_false_skip_over_random_sequences(
            steps in proptest::collection::vec(step(), 1..300),
        ) {
            let (r, pool) = (2usize, 3usize);
            let ops = AppliedOps::with_caps(caps(r, pool, 1));
            let scopes = [
                user("t1", "u"),
                user("t2", "u"),
                user("t1", "v"),
                scope(Some("t1"), "u", PrincipalKind::Guest),
            ];
            let so = |i: usize| (scopes[i % 4], origin((i / 4) as u64));
            let mut marked: HashSet<(usize, u32, u64, u64)> = HashSet::new();
            let mut raised: HashMap<usize, u64> = HashMap::new();
            for step in steps {
                match step {
                    Step::Mark { so: i, part, id, fp } => {
                        let (s, o) = so(i);
                        let k = key(s, o, id, fp, part);
                        ops.mark(&k);
                        marked.insert((i, part, id, fp));
                        if id >= raised.get(&i).copied().unwrap_or(0) {
                            prop_assert_eq!(ops.check(&k), ReplayCheck::Replay(ReplayEvidence::Mark));
                        }
                    }
                    Step::Raise { so: i, floor } => {
                        let (s, o) = so(i);
                        ops.raise_floors(s, &floors(&[(o, floor)]));
                        let kept = raised.entry(i).or_insert(0);
                        *kept = (*kept).max(floor);
                    }
                    Step::Check { so: i, part, id, fp } => {
                        let (s, o) = so(i);
                        match ops.check(&key(s, o, id, fp, part)) {
                            ReplayCheck::Apply => {}
                            ReplayCheck::Replay(ReplayEvidence::Floor) => {
                                prop_assert!(id < raised.get(&i).copied().unwrap_or(0));
                            }
                            ReplayCheck::Replay(ReplayEvidence::Mark) => {
                                prop_assert!(marked.contains(&(i, part, id, fp)));
                            }
                        }
                    }
                }
                prop_assert!(total_marks(&ops, 3) <= 3 * r + pool);
                prop_assert_eq!(ops.pool_used(), pooled(&ops, 3));
            }
        }
    }

    // ---- metrics -----------------------------------------------------------

    #[test]
    fn replay_series_render_at_zero_on_a_fresh_recorder() {
        let (recorder, _ops) = recorded(ReplayCaps::default());
        let rendered = recorder.handle().render();
        for name in [
            SKIPPED_FLOOR,
            SKIPPED_MARK,
            EVICTED_MARK,
            EVICTED_SUPERSEDED,
            EVICTED_FLOOR,
            MARKS,
            FLOORS,
        ] {
            assert_eq!(
                series(&rendered, name),
                Some(0.0),
                "{name} missing:\n{rendered}"
            );
        }
    }

    #[test]
    fn replay_series_move_on_replay_eviction_mark_and_floor() {
        let (recorder, ops) = recorded(caps(1, 0, 4));
        let handle = recorder.handle();
        let s = user("t", "u");
        let a = key(s, origin(1), 5, 1, 0);
        ops.mark(&a);
        assert_eq!(series(&handle.render(), MARKS), Some(1.0));
        assert_eq!(ops.check(&a), ReplayCheck::Replay(ReplayEvidence::Mark));
        assert_eq!(series(&handle.render(), SKIPPED_MARK), Some(1.0));
        ops.raise_floors(s, &floors(&[(origin(2), 9)]));
        assert_eq!(series(&handle.render(), FLOORS), Some(1.0));
        assert_eq!(
            ops.check(&key(s, origin(2), 3, 1, 0)),
            ReplayCheck::Replay(ReplayEvidence::Floor)
        );
        assert_eq!(series(&handle.render(), SKIPPED_FLOOR), Some(1.0));
        ops.mark(&key(s, origin(3), 5, 1, 0));
        let rendered = handle.render();
        assert_eq!(series(&rendered, EVICTED_MARK), Some(1.0));
        assert_eq!(series(&rendered, MARKS), Some(1.0));
        assert_eq!(series(&rendered, SKIPPED_MARK), Some(1.0));
    }
}
