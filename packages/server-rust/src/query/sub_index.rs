//! Which subscriptions of a map a write can concern (TG-LIVE-005), and which
//! connections receive the map's `SERVER_EVENT`s.
//!
//! A [`MapIndex`] holds one map's query subscriptions, and beside them its
//! followers: the connections that asked for the map's content (TG-SYNC-006).
//! A follower has no filter, window or buffer. A subscription whose
//! filter has an indexable conjunct is placed under that conjunct's constant;
//! any other is in the `always` list. [`MapIndex::candidates`] takes the lists a
//! write hits, the subscriptions whose snapshot is still being built, and the
//! placed ones whose window holds the key: a superset of the subscriptions the
//! write can concern, never an exact match, so the caller evaluates the whole
//! filter of each.
//!
//! The lock order of everything here is stated once, at TG-FAN-001.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::ops::Bound;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use ahash::{AHashMap, AHashSet};
use dashmap::DashMap;
use ordered_float::OrderedFloat;
use parking_lot::RwLock;
use topgun_core::messages::base::{PredicateNode, PredicateOp, Query};

use crate::network::connection::ConnectionId;
use crate::service::domain::predicate::{as_f64, resolve_dot_path};
use crate::service::domain::query::QuerySubscription;

/// The longest `In` constant that is indexed: it occupies one bucket per element.
const MAX_IN_ELEMENTS: usize = 128;

/// A list a delivery takes as one shared handle: cloning every subscription's
/// `Arc` per write makes the lanes write the same refcounts, which costs more
/// than the delivery itself. Changed by `Arc::make_mut` under the write lock.
type List = Arc<Vec<Arc<QuerySubscription>>>;

/// A subscription's address, unique while something holds its `Arc` or `Weak`.
type SubPtr = usize;

fn ptr(sub: &Arc<QuerySubscription>) -> SubPtr {
    Arc::as_ptr(sub).addr()
}

/// The receivers of one map, each once: the connections that own a subscription
/// of it or follow it. They are the targets of its `SERVER_EVENT`s.
#[derive(Default)]
pub(crate) struct Subscribers {
    pub(crate) connection_ids: HashSet<ConnectionId>,
}

// ---------------------------------------------------------------------------
// Fields, constants and the conjuncts of a filter
// ---------------------------------------------------------------------------

/// A value as the evaluator compares it: values it holds equal are one
/// `NormValue`, and its order inside a kind is the evaluator's.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum NormValue<'a> {
    Bool(bool),
    /// Never `NaN`, which equals and orders with nothing.
    Number(OrderedFloat<f64>),
    Text(Cow<'a, str>),
}

impl<'a> NormValue<'a> {
    /// `None` for a value no index holds: nil, NaN, an array, a map, binary,
    /// ext, or text that is not UTF-8.
    fn of(value: &'a rmpv::Value) -> Option<Self> {
        if let Some(n) = as_f64(value) {
            return (!n.is_nan()).then_some(Self::Number(OrderedFloat(n)));
        }
        match value {
            rmpv::Value::Boolean(b) => Some(Self::Bool(*b)),
            rmpv::Value::String(s) => s.as_str().map(|s| Self::Text(Cow::Borrowed(s))),
            _ => None,
        }
    }

    /// A constant as the index keeps it.
    fn constant(value: &rmpv::Value) -> Option<NormValue<'static>> {
        NormValue::of(value).map(|value| match value {
            NormValue::Bool(b) => NormValue::Bool(b),
            NormValue::Number(n) => NormValue::Number(n),
            NormValue::Text(s) => NormValue::Text(Cow::Owned(s.into_owned())),
        })
    }

    /// The bound of a range conjunct: the evaluator orders numbers and text only.
    fn bound(value: &rmpv::Value) -> Option<NormValue<'static>> {
        Self::constant(value).filter(|value| !matches!(value, NormValue::Bool(_)))
    }
}

/// How a conjunct constrains its field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    /// The value is the constant (`Eq`, one element of an `In`).
    Eq,
    /// The value is at or above the constant. A strict bound is kept as an
    /// inclusive one: the index may say more than the filter, never less.
    Lower,
    /// The value is at or below the constant.
    Upper,
}

/// One indexable conjunct: every record its filter accepts has the field at one
/// of the values. The field is kept once, however many the values.
struct Conjunct {
    /// Which conjunct is preferred: `Eq`, then `In`, then a range.
    rank: u8,
    /// A dot path inside the record, resolved by the evaluator's own function.
    field: String,
    kind: Kind,
    values: Vec<NormValue<'static>>,
}

/// A list of the index: the subscriptions placed at one value of one field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Slot<'a> {
    field: &'a str,
    kind: Kind,
    value: &'a NormValue<'static>,
}

impl Conjunct {
    /// The conjunct a predicate leaf is, if it is indexable.
    fn of_leaf(leaf: &PredicateNode) -> Option<Self> {
        // The evaluator reads `value_ref` instead of `value` when both are there.
        if leaf.value_ref.is_some() {
            return None;
        }
        Self::of(&leaf.op, leaf.attribute.as_ref()?, leaf.value.as_ref()?)
    }

    /// The conjunct of a comparison, if it is indexable.
    fn of(op: &PredicateOp, attribute: &str, value: &rmpv::Value) -> Option<Self> {
        // The record's key, which a write's value does not hold.
        if attribute == "_key" {
            return None;
        }
        let (rank, kind, values) = match op {
            PredicateOp::Eq => (0, Kind::Eq, vec![NormValue::constant(value)?]),
            PredicateOp::In => {
                let elements = value
                    .as_array()
                    .filter(|elements| elements.len() <= MAX_IN_ELEMENTS)?;
                // A set: two elements the evaluator holds equal are one value, and
                // a subscription is never listed twice.
                let values: AHashSet<_> = elements
                    .iter()
                    .map(NormValue::constant)
                    .collect::<Option<_>>()?;
                (1, Kind::Eq, values.into_iter().collect())
            }
            PredicateOp::Gt | PredicateOp::Gte => (2, Kind::Lower, vec![NormValue::bound(value)?]),
            PredicateOp::Lt | PredicateOp::Lte => (2, Kind::Upper, vec![NormValue::bound(value)?]),
            PredicateOp::Between => {
                let [low, _] = value.as_array()?.as_slice() else {
                    return None;
                };
                (2, Kind::Lower, vec![NormValue::bound(low)?])
            }
            _ => return None,
        };
        Some(Self {
            rank,
            field: attribute.to_string(),
            kind,
            values,
        })
    }

    /// The lists that hold a subscription placed under this conjunct.
    fn slots(&self) -> impl Iterator<Item = Slot<'_>> {
        self.values.iter().map(|value| Slot {
            field: &self.field,
            kind: self.kind,
            value,
        })
    }
}

/// The indexable conjuncts of `query`'s filter, of its `where` and of its
/// predicate; none for a match-all or a residual filter.
fn conjuncts(query: &Query) -> Vec<Conjunct> {
    let leaves = match &query.predicate {
        Some(node) if node.op == PredicateOp::And => node.children.as_deref().unwrap_or(&[]),
        node => node.as_slice(),
    };
    let entries = query.r#where.iter().flatten();
    entries
        .filter_map(|(name, value)| Conjunct::of(&PredicateOp::Eq, name, value))
        .chain(leaves.iter().filter_map(Conjunct::of_leaf))
        .collect()
}

/// Where a subscription is listed, chosen before it is registered and kept, so
/// its removal is exact: under one conjunct, or, for a match-all or residual
/// filter, in `always`, a candidate of every write.
pub(crate) struct Placement(Option<Conjunct>);

impl Placement {
    /// The placement of `query` in `index`, the index of its map if there is one:
    /// the preferred conjunct whose lists are smallest. A filter can hold tens of
    /// thousands of conjuncts, so this takes no lock but `index`'s read lock, for
    /// each conjunct anew, and the caller holds no registry guard.
    pub(crate) fn choose(query: &Query, index: Option<&MapIndex>) -> Self {
        let mut conjuncts = conjuncts(query);
        // A two-sided range is listed at its lower bound.
        let lower: AHashSet<&str> = conjuncts
            .iter()
            .filter(|conjunct| conjunct.kind == Kind::Lower)
            .map(|conjunct| conjunct.field.as_str())
            .collect();
        let chosen = conjuncts
            .iter()
            .enumerate()
            .filter(|(_, c)| c.kind != Kind::Upper || !lower.contains(c.field.as_str()))
            .min_by_key(|(_, c)| (c.rank, index.map_or(0, |index| index.listed(c))))
            .map(|(at, _)| at);
        Self(chosen.map(|at| conjuncts.swap_remove(at)))
    }

    fn is_always(&self) -> bool {
        self.0.is_none()
    }
}

// ---------------------------------------------------------------------------
// Structure
// ---------------------------------------------------------------------------

/// The lists of one field.
#[derive(Default)]
struct FieldIndex {
    eq: AHashMap<NormValue<'static>, List>,
    lower: BTreeMap<NormValue<'static>, List>,
    upper: BTreeMap<NormValue<'static>, List>,
}

impl FieldIndex {
    fn is_empty(&self) -> bool {
        self.eq.is_empty() && self.lower.is_empty() && self.upper.is_empty()
    }

    fn list(&self, kind: Kind, value: &NormValue<'static>) -> Option<&List> {
        match kind {
            Kind::Eq => self.eq.get(value),
            Kind::Lower => self.lower.get(value),
            Kind::Upper => self.upper.get(value),
        }
    }

    fn list_mut(&mut self, kind: Kind, value: NormValue<'static>) -> &mut List {
        match kind {
            Kind::Eq => self.eq.entry(value).or_default(),
            Kind::Lower => self.lower.entry(value).or_default(),
            Kind::Upper => self.upper.entry(value).or_default(),
        }
    }

    fn drop_list(&mut self, kind: Kind, value: &NormValue<'static>) {
        match kind {
            Kind::Eq => self.eq.remove(value),
            Kind::Lower => self.lower.remove(value),
            Kind::Upper => self.upper.remove(value),
        };
    }

    /// Adds a handle of every list a record holding `value` in this field hits.
    /// The lists are keyed by `'static` values and read through the looked-up
    /// value's lifetime, so a lookup borrows its text.
    fn hits<'v>(&self, value: &NormValue<'v>, hits: &mut Vec<List>) {
        let eq: &AHashMap<NormValue<'v>, List> = &self.eq;
        let (lower, upper): (
            &BTreeMap<NormValue<'v>, List>,
            &BTreeMap<NormValue<'v>, List>,
        ) = (&self.lower, &self.upper);
        hits.extend(eq.get(value).cloned());
        let (least, greatest) = match value {
            NormValue::Bool(_) => return,
            NormValue::Number(_) => (
                NormValue::Number(OrderedFloat(f64::NEG_INFINITY)),
                Some(NormValue::Number(OrderedFloat(f64::INFINITY))),
            ),
            NormValue::Text(_) => (NormValue::Text(Cow::Borrowed("")), None),
        };
        hits.extend(
            lower
                .range(&least..=value)
                .map(|(_, list)| Arc::clone(list)),
        );
        // Text is the last kind.
        let to = greatest.as_ref().map_or(Bound::Unbounded, Bound::Included);
        hits.extend(
            upper
                .range((Bound::Included(value), to))
                .map(|(_, list)| Arc::clone(list)),
        );
    }
}

struct Registered {
    sub: Arc<QuerySubscription>,
    placement: Placement,
    /// Whether the subscription is in the capturing list.
    capturing: bool,
}

/// A registration's identity: its connection and client-chosen query id.
type SubId = (ConnectionId, String);

fn id_of(sub: &QuerySubscription) -> SubId {
    (sub.connection_id, sub.query_id.clone())
}

#[derive(Default)]
struct Structure {
    by_id: AHashMap<SubId, Registered>,
    fields: AHashMap<String, FieldIndex>,
    always: List,
    /// The subscriptions whose snapshot buffer is active.
    capturing: List,
    /// Each connection's subscriptions; a connection with none has no entry.
    by_conn: AHashMap<ConnectionId, List>,
    /// The connections that follow the map.
    followers: AHashSet<ConnectionId>,
}

impl Structure {
    fn place(&mut self, sub: &Arc<QuerySubscription>, placement: &Placement) {
        if placement.is_always() {
            Arc::make_mut(&mut self.always).push(Arc::clone(sub));
        }
        // The field is looked up once, however many its values: a client chooses
        // its length. An `In` of no element is in no list and leaves no field.
        if let Some(conjunct) = placement.0.as_ref().filter(|c| !c.values.is_empty()) {
            // The attribute is copied only for a field the map does not hold yet.
            let field = match self.fields.get_mut(&conjunct.field) {
                Some(field) => field,
                None => self.fields.entry(conjunct.field.clone()).or_default(),
            };
            for value in &conjunct.values {
                let list = field.list_mut(conjunct.kind, value.clone());
                Arc::make_mut(list).push(Arc::clone(sub));
            }
        }
    }

    /// Runs `edit` on the lists of `field` at `lists`, looking the field up once,
    /// and drops the lists, and the field, that it empties.
    fn edit_lists<'v>(
        &mut self,
        field: &str,
        lists: impl IntoIterator<Item = (Kind, &'v NormValue<'static>)>,
        edit: impl Fn(&mut List),
    ) {
        let Some(index) = self.fields.get_mut(field) else {
            return;
        };
        for (kind, value) in lists {
            let list = index.list_mut(kind, value.clone());
            edit(list);
            if list.is_empty() {
                index.drop_list(kind, value);
            }
        }
        if index.is_empty() {
            self.fields.remove(field);
        }
    }

    /// Removes the registration of `id` from every list, its connection's
    /// count aside.
    fn take(&mut self, id: &SubId) -> Option<Arc<QuerySubscription>> {
        let Registered {
            sub,
            placement,
            capturing,
        } = self.by_id.remove(id)?;
        if placement.is_always() {
            remove_from(&mut self.always, &sub);
        }
        if let Some(c) = &placement.0 {
            let lists = c.values.iter().map(|value| (c.kind, value));
            self.edit_lists(&c.field, lists, |list| remove_from(list, &sub));
        }
        if capturing {
            remove_from(&mut self.capturing, &sub);
        }
        Some(sub)
    }
}

fn remove_from(list: &mut List, sub: &Arc<QuerySubscription>) {
    if let Some(at) = list.iter().position(|listed| Arc::ptr_eq(listed, sub)) {
        Arc::make_mut(list).swap_remove(at);
    }
}

// ---------------------------------------------------------------------------
// Reverse index
// ---------------------------------------------------------------------------

/// The reverse index of one map: the placed subscriptions whose window holds
/// each key. A set by address, so insert and remove are O(1) on a hot key.
#[derive(Default)]
struct Tracking(DashMap<String, AHashMap<SubPtr, Weak<QuerySubscription>>>);

/// A placed subscription's entry in its map's reverse index, held by its window,
/// which changes it under its own lock and together with its rows. Both ends are
/// weak: the window keeps neither its map's index nor its own subscription alive.
pub(crate) struct TrackedBy {
    tracking: Weak<Tracking>,
    sub: Weak<QuerySubscription>,
}

impl TrackedBy {
    /// The window holds `key` from now on.
    pub(crate) fn insert(&self, key: &str) {
        let Some(tracking) = self.tracking.upgrade() else {
            return;
        };
        let sub = (self.sub.as_ptr().addr(), Weak::clone(&self.sub));
        if let Some(mut subs) = tracking.0.get_mut(key) {
            subs.insert(sub.0, sub.1);
            return;
        }
        tracking
            .0
            .entry(key.to_string())
            .or_default()
            .insert(sub.0, sub.1);
    }

    /// The window no longer holds `key`.
    pub(crate) fn remove(&self, key: &str) {
        let Some(tracking) = self.tracking.upgrade() else {
            return;
        };
        let emptied = tracking.0.get_mut(key).is_some_and(|mut subs| {
            subs.remove(&self.sub.as_ptr().addr());
            subs.is_empty()
        });
        if emptied {
            tracking.0.remove_if(key, |_, subs| subs.is_empty());
        }
    }
}

// ---------------------------------------------------------------------------
// MapIndex
// ---------------------------------------------------------------------------

/// The query subscriptions and the followers of one map.
#[derive(Default)]
pub(crate) struct MapIndex {
    /// How many subscriptions the map holds, stored under the structure's write
    /// lock: admission reads it under its lane's lock and takes no other.
    len: AtomicUsize,
    /// How many followers the map has, stored and read as `len` is.
    followed: AtomicUsize,
    structure: RwLock<Structure>,
    /// The connections of `by_conn` and `followers`, forgotten when a connection
    /// comes to the two or leaves both.
    conns: RwLock<Option<Arc<Subscribers>>>,
    /// Created with the map's first placed subscription.
    tracking: OnceLock<Arc<Tracking>>,
    #[cfg(test)]
    pub(crate) probe: RwLock<Option<Probe>>,
}

/// What a change took out of a map's index, dropped once no registry guard is
/// held.
#[must_use]
pub(crate) struct Removed {
    subs: Vec<Arc<QuerySubscription>>,
    conns: Option<Arc<Subscribers>>,
}

impl Removed {
    /// Whether a subscription was removed.
    pub(crate) fn any(&self) -> bool {
        !self.subs.is_empty()
    }

    /// Detaches the removed subscriptions' windows from the reverse index. The
    /// caller holds neither the registry's guard nor the index's.
    pub(crate) fn detach(self) {
        for sub in &self.subs {
            sub.live_window.detach();
        }
        drop(self.conns);
    }
}

/// The subscriptions one write can concern, as handles: no guard is held.
pub(crate) struct Candidates {
    capturing: Option<List>,
    always: Option<List>,
    hits: Vec<List>,
    tracked: Vec<Arc<QuerySubscription>>,
    /// The writing connection's subscriptions, read in the same critical
    /// section as `capturing`, `always` and `hits` (TG-LIVE-005).
    writer: Option<List>,
}

impl Candidates {
    /// Each candidate once. The hit lists and `always` are disjoint, and
    /// `tracked` holds no subscription of another list, so only the capturing
    /// ones can come up twice.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Arc<QuerySubscription>> {
        let capturing = || self.capturing.iter().flat_map(|list| list.iter());
        let seen: AHashSet<SubPtr> = capturing().map(ptr).collect();
        let listed = self.always.iter().chain(&self.hits);
        capturing().chain(
            listed
                .flat_map(|list| list.iter())
                .filter(move |sub| seen.is_empty() || !seen.contains(&ptr(sub)))
                .chain(&self.tracked),
        )
    }

    /// The writing connection's subscriptions, candidates among them.
    pub(crate) fn writer(&self) -> impl Iterator<Item = &Arc<QuerySubscription>> {
        self.writer.iter().flat_map(|list| list.iter())
    }
}

impl MapIndex {
    /// How many subscriptions the map holds. Takes no lock.
    pub(crate) fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    /// Whether the map has a receiver, a subscription or a follower. Takes no
    /// lock.
    pub(crate) fn has_receiver(&self) -> bool {
        self.len() > 0 || self.followed.load(Ordering::Acquire) > 0
    }

    /// Makes `conn_id` a follower of the map until
    /// [`remove_connection`](Self::remove_connection). Returns the connection set
    /// this outdated, to be dropped once no registry guard is held.
    #[must_use]
    pub(crate) fn follow(&self, conn_id: ConnectionId) -> Option<Arc<Subscribers>> {
        let mut s = self.structure.write();
        if !s.followers.insert(conn_id) {
            return None;
        }
        self.followed.store(s.followers.len(), Ordering::Release);
        if s.by_conn.contains_key(&conn_id) {
            return None;
        }
        self.conns.write().take()
    }

    /// How many subscriptions the conjunct's lists hold.
    fn listed(&self, conjunct: &Conjunct) -> usize {
        let s = self.structure.read();
        let Some(field) = s.fields.get(&conjunct.field) else {
            return 0;
        };
        let lists = conjunct
            .slots()
            .map(|slot| field.list(slot.kind, slot.value));
        lists.flatten().map(|list| list.len()).sum()
    }

    /// Registers `sub` under `placement`, replacing a registration of the same
    /// connection and query id. `capturing` is whether its snapshot buffer is
    /// active. Both are the caller's from before it took the registry's guard.
    pub(crate) fn register(
        &self,
        sub: &Arc<QuerySubscription>,
        placement: Placement,
        capturing: bool,
    ) -> Removed {
        if !placement.is_always() {
            let tracking = self.tracking.get_or_init(Arc::default);
            sub.live_window.attach(TrackedBy {
                tracking: Arc::downgrade(tracking),
                sub: Arc::downgrade(sub),
            });
        }
        let id = id_of(sub);
        let mut s = self.structure.write();
        let replaced = s.take(&id);
        let mut conns = None;
        let list = s.by_conn.entry(sub.connection_id).or_default();
        if let Some(old) = &replaced {
            remove_from(list, old);
        }
        Arc::make_mut(list).push(Arc::clone(sub));
        let first = replaced.is_none() && list.len() == 1;
        if first && !s.followers.contains(&sub.connection_id) {
            conns = self.conns.write().take();
        }
        s.place(sub, &placement);
        if capturing {
            Arc::make_mut(&mut s.capturing).push(Arc::clone(sub));
        }
        let registered = Registered {
            sub: Arc::clone(sub),
            placement,
            capturing,
        };
        s.by_id.insert(id, registered);
        self.len.store(s.by_id.len(), Ordering::Release);
        Removed {
            subs: replaced.into_iter().collect(),
            conns,
        }
    }

    /// Removes the registration of `id` if `is_it` accepts it.
    pub(crate) fn remove(
        &self,
        id: &SubId,
        is_it: impl FnOnce(&Arc<QuerySubscription>) -> bool,
    ) -> Removed {
        let mut s = self.structure.write();
        let accepted = s.by_id.get(id).is_some_and(|reg| is_it(&reg.sub));
        let removed = if accepted { s.take(id) } else { None };
        let mut conns = None;
        if removed.is_some() {
            if let (Some(sub), Some(list)) = (&removed, s.by_conn.get_mut(&id.0)) {
                remove_from(list, sub);
                if list.is_empty() {
                    s.by_conn.remove(&id.0);
                    if !s.followers.contains(&id.0) {
                        conns = self.conns.write().take();
                    }
                }
            }
            self.len.store(s.by_id.len(), Ordering::Release);
        }
        Removed {
            subs: removed.into_iter().collect(),
            conns,
        }
    }

    /// Removes `conn_id` from the followers and every registration of it, each
    /// list in one pass.
    pub(crate) fn remove_connection(&self, conn_id: ConnectionId) -> Removed {
        let mut s = self.structure.write();
        let followed = s.followers.remove(&conn_id);
        self.followed.store(s.followers.len(), Ordering::Release);
        if s.by_conn.remove(&conn_id).is_none() {
            return Removed {
                subs: Vec::new(),
                conns: followed.then(|| self.conns.write().take()).flatten(),
            };
        }
        let (mut subs, mut placements, mut capturing) = (Vec::new(), Vec::new(), false);
        s.by_id.retain(|id, reg| {
            if id.0 != conn_id {
                return true;
            }
            subs.push(Arc::clone(&reg.sub));
            capturing |= reg.capturing;
            placements.push(Placement(reg.placement.0.take()));
            false
        });
        let others = |list: &mut List| {
            Arc::make_mut(list).retain(|sub| sub.connection_id != conn_id);
        };
        // Each field hashed once per subscription, each list edited once.
        let mut fields: AHashMap<&str, AHashSet<(Kind, &NormValue<'static>)>> = AHashMap::new();
        for c in placements
            .iter()
            .filter_map(|placement| placement.0.as_ref())
        {
            let lists = c.values.iter().map(|value| (c.kind, value));
            fields.entry(&c.field).or_default().extend(lists);
        }
        for (field, lists) in fields {
            s.edit_lists(field, lists, others);
        }
        if placements.iter().any(Placement::is_always) {
            others(&mut s.always);
        }
        if capturing {
            others(&mut s.capturing);
        }
        self.len.store(s.by_id.len(), Ordering::Release);
        let conns = self.conns.write().take();
        Removed { subs, conns }
    }

    /// The registration of `id`.
    pub(crate) fn get(&self, id: &SubId) -> Option<Arc<QuerySubscription>> {
        let s = self.structure.read();
        s.by_id.get(id).map(|reg| Arc::clone(&reg.sub))
    }

    /// Whether the map holds the registration of `id`.
    pub(crate) fn holds(&self, id: &SubId) -> bool {
        self.structure.read().by_id.contains_key(id)
    }

    /// Whether `conn_id` holds a subscription of the map or follows it.
    pub(crate) fn holds_connection(&self, conn_id: ConnectionId) -> bool {
        let s = self.structure.read();
        s.by_conn.contains_key(&conn_id) || s.followers.contains(&conn_id)
    }

    /// The map's receivers, as one shared handle.
    pub(crate) fn subscribers(&self) -> Arc<Subscribers> {
        if let Some(subscribers) = &*self.conns.read() {
            return Arc::clone(subscribers);
        }
        // Held until the set is stored, so no change falls between the read of
        // the lists and the store: a set that misses one would stay behind it.
        let s = self.structure.read();
        let subscribers = Arc::new(Subscribers {
            connection_ids: s.by_conn.keys().chain(&s.followers).copied().collect(),
        });
        *self.conns.write() = Some(Arc::clone(&subscribers));
        subscribers
    }

    /// Makes `sub` a candidate of every write of the map until
    /// [`clear_capturing`](Self::clear_capturing). A no-op once it is removed.
    pub(crate) fn mark_capturing(&self, sub: &Arc<QuerySubscription>) {
        self.set_capturing(sub, true);
    }

    /// The close folded what `sub` captured (TG-LIVE-005). A no-op once it is
    /// removed.
    pub(crate) fn clear_capturing(&self, sub: &Arc<QuerySubscription>) {
        self.set_capturing(sub, false);
    }

    fn set_capturing(&self, sub: &Arc<QuerySubscription>, capturing: bool) {
        let mut s = self.structure.write();
        let Some(reg) = s
            .by_id
            .get_mut(&id_of(sub))
            .filter(|reg| Arc::ptr_eq(&reg.sub, sub) && reg.capturing != capturing)
        else {
            return;
        };
        reg.capturing = capturing;
        if capturing {
            Arc::make_mut(&mut s.capturing).push(Arc::clone(sub));
        } else {
            remove_from(&mut s.capturing, sub);
        }
    }

    /// The candidates of a write of `key` whose live value is `value` (`None`:
    /// a delete, an expired or a value-less record), with the subscriptions of
    /// `writer`, the writing connection. The capturing list is read before the
    /// reverse index, in one critical section with the placement and the
    /// writer's list (TG-LIVE-005).
    pub(crate) fn candidates(
        &self,
        key: &str,
        value: Option<&rmpv::Value>,
        writer: Option<ConnectionId>,
    ) -> Candidates {
        let held = |list: &List| (!list.is_empty()).then(|| Arc::clone(list));
        let (capturing, always, hits, writer) = {
            let s = self.structure.read();
            let mut hits = Vec::new();
            if let Some(value) = value {
                for (field, index) in &s.fields {
                    if let Some(value) = resolve_dot_path(value, field).and_then(NormValue::of) {
                        index.hits(&value, &mut hits);
                    }
                }
            }
            let writer = writer.and_then(|conn| s.by_conn.get(&conn).map(Arc::clone));
            (held(&s.capturing), held(&s.always), hits, writer)
        };
        #[cfg(test)]
        self.probe(Step::StructureRead, key);
        let tracked = self.tracked(key, capturing.iter().chain(&hits));
        #[cfg(test)]
        self.probe(Step::Collected, key);
        Candidates {
            capturing,
            always,
            hits,
            tracked,
            writer,
        }
    }

    /// The placed subscriptions whose window holds `key`, without those of the
    /// `taken` lists: an upgrade writes the subscription's refcount. The set of the
    /// taken ones is built only for a key some window holds, and not under the
    /// shard's lock, which other keys' lanes write.
    fn tracked<'a>(
        &self,
        key: &str,
        taken: impl Iterator<Item = &'a List>,
    ) -> Vec<Arc<QuerySubscription>> {
        let Some(tracking) = self.tracking.get() else {
            return Vec::new();
        };
        if !tracking.0.contains_key(key) {
            return Vec::new();
        }
        let taken: AHashSet<SubPtr> = taken.flat_map(|list| list.iter()).map(ptr).collect();
        let Some(subs) = tracking.0.get(key) else {
            return Vec::new();
        };
        subs.iter()
            .filter(|(sub, _)| !taken.contains(sub))
            .filter_map(|(_, sub)| sub.upgrade())
            .collect()
    }
}

#[cfg(test)]
pub(crate) use probe::{Probe, Step};

#[cfg(test)]
mod probe {
    use super::*;

    /// A point of a delivery or of a subscribe's close a test can stop at.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Step {
        /// A delivery of a key read the structure, not yet the reverse index.
        StructureRead,
        /// A delivery of a key collected its candidates.
        Collected,
        /// A subscribe passed its fence, its close not begun.
        Fenced,
        /// A close folded what it captured, its subscription still capturing.
        Folded,
    }

    /// Runs at each step with its key (a delivery) or query id (a close).
    pub(crate) type Probe = Arc<dyn Fn(Step, &str) + Send + Sync>;

    impl MapIndex {
        pub(crate) fn probe(&self, step: Step, id: &str) {
            let probe = self.probe.read().clone();
            if let Some(probe) = probe {
                probe(step, id);
            }
        }

        /// How many keys the reverse index holds.
        pub(crate) fn tracked_keys(&self) -> usize {
            self.tracking.get().map_or(0, |tracking| tracking.0.len())
        }

        /// Whether `sub` is in the capturing list.
        pub(crate) fn is_capturing(&self, sub: &Arc<QuerySubscription>) -> bool {
            let s = self.structure.read();
            s.capturing.iter().any(|listed| Arc::ptr_eq(listed, sub))
        }

        /// Runs `f` with the structure locked for writing.
        pub(crate) fn while_changing<T>(&self, f: impl FnOnce() -> T) -> T {
            let _s = self.structure.write();
            f()
        }

        /// Whether the connection set is cached.
        pub(crate) fn conns_cached(&self) -> bool {
            self.conns.read().is_some()
        }

        /// The bytes of text the index keeps to place its subscriptions: their
        /// conjuncts' fields and values, and the keys of the fields and the lists.
        pub(crate) fn placement_text(&self) -> usize {
            let value = |value: &NormValue<'static>| match value {
                NormValue::Text(text) => text.len(),
                _ => 0,
            };
            let s = self.structure.read();
            let conjuncts = s.by_id.values().filter_map(|reg| reg.placement.0.as_ref());
            let placed =
                conjuncts.map(|c| c.field.len() + c.values.iter().map(value).sum::<usize>());
            let keys = s.fields.iter().map(|(name, index)| {
                let ranges = index.lower.keys().chain(index.upper.keys());
                name.len() + index.eq.keys().chain(ranges).map(value).sum::<usize>()
            });
            placed.chain(keys).sum()
        }

        /// Asserts that the lists, the counts, `len`, the cached connections and
        /// the reverse index hold exactly the registered subscriptions.
        pub(crate) fn assert_consistent(&self) {
            let s = self.structure.read();
            assert_eq!(self.len(), s.by_id.len(), "len");
            let followed = self.followed.load(Ordering::Acquire);
            assert_eq!(followed, s.followers.len(), "followed");

            let mut by_conn: AHashMap<ConnectionId, AHashSet<SubPtr>> = AHashMap::new();
            let (mut always, mut capturing) = (AHashSet::new(), AHashSet::new());
            let mut slots: AHashMap<Slot<'_>, AHashSet<SubPtr>> = AHashMap::new();
            let mut tracked: AHashMap<String, AHashSet<SubPtr>> = AHashMap::new();
            for (id, reg) in &s.by_id {
                assert_eq!(*id, id_of(&reg.sub));
                by_conn.entry(id.0).or_default().insert(ptr(&reg.sub));
                if reg.capturing {
                    capturing.insert(ptr(&reg.sub));
                }
                for slot in reg.placement.0.iter().flat_map(Conjunct::slots) {
                    slots.entry(slot).or_default().insert(ptr(&reg.sub));
                }
                if reg.placement.is_always() {
                    always.insert(ptr(&reg.sub));
                } else {
                    for key in reg.sub.live_window.ranks().into_keys() {
                        tracked.entry(key).or_default().insert(ptr(&reg.sub));
                    }
                }
            }
            let set = |list: &List| -> AHashSet<SubPtr> {
                let set: AHashSet<SubPtr> = list.iter().map(ptr).collect();
                assert_eq!(set.len(), list.len(), "listed twice");
                set
            };
            let listed_by_conn: AHashMap<ConnectionId, AHashSet<SubPtr>> = s
                .by_conn
                .iter()
                .map(|(conn, list)| (*conn, set(list)))
                .collect();
            assert_eq!(listed_by_conn, by_conn, "connection lists");
            assert_eq!(set(&s.always), always, "always");
            assert_eq!(set(&s.capturing), capturing, "capturing");
            let mut listed = AHashMap::new();
            for (field, index) in &s.fields {
                assert!(!index.is_empty(), "an emptied field stays");
                let lists = index.eq.iter().map(|(value, list)| (Kind::Eq, value, list));
                let lower = index.lower.iter().map(|(v, list)| (Kind::Lower, v, list));
                let upper = index.upper.iter().map(|(v, list)| (Kind::Upper, v, list));
                for (kind, value, list) in lists.chain(lower).chain(upper) {
                    listed.insert(Slot { field, kind, value }, set(list));
                }
            }
            assert_eq!(listed, slots, "placement lists");
            let reverse: AHashMap<String, AHashSet<SubPtr>> = self
                .tracking
                .get()
                .into_iter()
                .flat_map(|tracking| tracking.0.iter())
                .map(|e| (e.key().clone(), e.value().keys().copied().collect()))
                .collect();
            assert_eq!(reverse, tracked, "reverse index");
            if let Some(subscribers) = &*self.conns.read() {
                let ids: HashSet<_> = by_conn.into_keys().chain(s.followers.clone()).collect();
                assert_eq!(subscribers.connection_ids, ids, "cached connections");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;

    use super::*;
    use crate::query::delta_buffer::DeltaBuffer;
    use crate::query::window::LiveWindow;
    use crate::service::domain::predicate::matches_query;

    fn subscription(n: usize, query: Query) -> Arc<QuerySubscription> {
        Arc::new(QuerySubscription {
            query_id: format!("q{n}"),
            connection_id: ConnectionId(n as u64 % 3),
            map_name: "m".to_string(),
            live_window: Arc::new(LiveWindow::new(vec![], query.limit)),
            query,
            fields: None,
            delta_buffer: Arc::new(DeltaBuffer::new(1)),
        })
    }

    fn register(index: &MapIndex, sub: &Arc<QuerySubscription>, capturing: bool) -> Removed {
        let placement = Placement::choose(&sub.query, Some(index));
        index.register(sub, placement, capturing)
    }

    fn filter(predicate: PredicateNode) -> Query {
        Query {
            predicate: Some(predicate),
            ..Query::default()
        }
    }

    fn leaf(op: PredicateOp, attribute: &str, value: rmpv::Value) -> PredicateNode {
        PredicateNode {
            op,
            attribute: Some(attribute.to_string()),
            value: Some(value),
            ..PredicateNode::default()
        }
    }

    fn record(entries: &[(&str, rmpv::Value)]) -> rmpv::Value {
        let entries = entries.iter().map(|(k, v)| ((*k).into(), v.clone()));
        rmpv::Value::Map(entries.collect())
    }

    fn pointers<'a>(subs: impl IntoIterator<Item = &'a Arc<QuerySubscription>>) -> Vec<SubPtr> {
        subs.into_iter().map(ptr).collect()
    }

    /// A value from a small, colliding domain: what the evaluator holds equal
    /// across types, rounds together, or never matches.
    fn scalar() -> impl Strategy<Value = rmpv::Value> {
        let not_utf8 = rmpv::decode::read_value(&mut &[0xa1, 0xff][..]).expect("a string");
        assert!(matches!(&not_utf8, rmpv::Value::String(s) if s.as_str().is_none()));
        prop_oneof![
            6 => (0i64..3).prop_map(rmpv::Value::from),
            2 => (0i64..3).prop_map(|n| rmpv::Value::from((1i64 << 53) + n)),
            1 => prop_oneof![Just(u64::MAX), Just(u64::MAX - 1)].prop_map(rmpv::Value::from),
            3 => prop_oneof![
                Just(0.0), Just(-0.0), Just(1.0), Just(1.5), Just(9_007_199_254_740_992.0),
                Just(f64::NAN), Just(f64::INFINITY), Just(f64::NEG_INFINITY),
            ].prop_map(rmpv::Value::F64),
            1 => prop_oneof![Just(1.0f32), Just(f32::NAN)].prop_map(rmpv::Value::F32),
            2 => any::<bool>().prop_map(rmpv::Value::from),
            3 => "[ab]{0,1}".prop_map(rmpv::Value::from),
            1 => Just(rmpv::Value::Nil),
            1 => Just(not_utf8),
            1 => Just(rmpv::Value::Binary(vec![b'a'])),
            1 => Just(rmpv::Value::Ext(1, vec![1])),
        ]
    }

    fn array(len: std::ops::Range<usize>) -> impl Strategy<Value = rmpv::Value> {
        proptest::collection::vec(scalar(), len).prop_map(rmpv::Value::Array)
    }

    /// A key of a write, which the scalars collide with, as a filter on `_key`
    /// names it.
    fn key_of(n: u8) -> &'static str {
        ["a", "b"][usize::from(n)]
    }

    /// A stored value: a map whose fields collide with the paths the filters
    /// name, as a path and as a name with a dot, some of them twice; or no map
    /// at all.
    fn stored() -> impl Strategy<Value = rmpv::Value> {
        let nested = proptest::collection::vec((prop_oneof![Just("b"), Just("a")], scalar()), 0..3)
            .prop_map(|entries| record(&entries));
        let field = prop_oneof![6 => scalar(), 2 => nested, 1 => array(0..3)];
        let name = prop_oneof![
            4 => Just("a"), 2 => Just("b"), 2 => Just("a.b"), 1 => Just("auth"), 1 => Just(""),
            1 => Just("_key"),
        ];
        prop_oneof![
            12 => proptest::collection::vec((name, field), 0..5)
                .prop_map(|entries| record(&entries)),
            1 => scalar(),
            1 => array(0..3),
        ]
    }

    fn any_leaf() -> impl Strategy<Value = PredicateNode> {
        use PredicateOp as Op;
        let op = prop_oneof![
            6 => Just(Op::Eq),
            4 => Just(Op::In),
            2 => Just(Op::Between),
            2 => Just(Op::Gt),
            2 => Just(Op::Gte),
            2 => Just(Op::Lt),
            2 => Just(Op::Lte),
            1 => Just(Op::Neq),
            1 => Just(Op::IsNull),
            1 => Just(Op::IsNotNull),
            1 => Just(Op::StartsWith),
            1 => Just(Op::ContainsAny),
        ];
        let attribute = prop_oneof![
            5 => Just("a"), 3 => Just("b"), 3 => Just("a.b"), 1 => Just("auth.b"), 1 => Just(""),
            2 => Just("_key"), 1 => Just("_key.a"),
        ];
        let long = proptest::collection::vec(scalar(), MAX_IN_ELEMENTS..MAX_IN_ELEMENTS + 2)
            .prop_map(rmpv::Value::Array);
        let constant = prop_oneof![20 => scalar(), 4 => array(0..4), 1 => long];
        let in_constant = prop_oneof![3 => array(0..4), 1 => scalar()];
        let between_constant = prop_oneof![5 => array(2..3), 1 => array(0..4), 1 => scalar()];
        let value_ref = proptest::option::weighted(
            0.15,
            prop_oneof![
                Just("data.a"),
                Just("data.b"),
                Just("data.a.b"),
                Just("auth.a"),
                Just("no"),
            ],
        );
        (
            op,
            proptest::option::weighted(0.97, attribute),
            (constant, in_constant, between_constant),
            proptest::bool::weighted(0.97),
            value_ref,
        )
            .prop_map(
                |(op, attribute, (constant, of_in, of_between), valued, value_ref)| {
                    let value = match op {
                        Op::In => of_in,
                        Op::Between => of_between,
                        _ => constant,
                    };
                    PredicateNode {
                        op,
                        attribute: attribute.map(str::to_string),
                        value: valued.then_some(value),
                        value_ref: value_ref.map(str::to_string),
                        children: None,
                    }
                },
            )
    }

    fn combinator() -> impl Strategy<Value = PredicateOp> {
        prop_oneof![
            4 => Just(PredicateOp::And),
            2 => Just(PredicateOp::Or),
            1 => Just(PredicateOp::Not),
        ]
    }

    fn node(op: PredicateOp, children: Vec<PredicateNode>) -> PredicateNode {
        PredicateNode {
            op,
            children: Some(children),
            ..PredicateNode::default()
        }
    }

    /// A leaf, or leaves under up to two combinators.
    fn predicate() -> impl Strategy<Value = PredicateNode> {
        let nested = (combinator(), proptest::collection::vec(any_leaf(), 0..3))
            .prop_map(|(op, children)| node(op, children));
        let child = prop_oneof![4 => any_leaf(), 1 => nested];
        prop_oneof![
            4 => any_leaf(),
            4 => (combinator(), proptest::collection::vec(child, 0..4))
                .prop_map(|(op, children)| node(op, children)),
            // Both sides of one field's range.
            1 => (any_leaf(), any_leaf()).prop_map(|(mut low, mut high)| {
                (low.op, high.op) = (PredicateOp::Gte, PredicateOp::Lt);
                high.attribute.clone_from(&low.attribute);
                node(PredicateOp::And, vec![high, low])
            }),
        ]
    }

    fn any_query() -> impl Strategy<Value = Query> {
        let name = prop_oneof![
            3 => Just("a"), 2 => Just("b"), 2 => Just("a.b"), 1 => Just("_key"),
        ];
        let wheres =
            proptest::collection::vec((name, prop_oneof![8 => scalar(), 1 => array(0..2)]), 0..3)
                .prop_map(|entries| {
                    let entries = entries.into_iter().map(|(k, v)| (k.to_string(), v));
                    entries.collect::<HashMap<_, _>>()
                });
        (
            proptest::option::weighted(0.7, predicate()),
            proptest::option::weighted(0.5, wheres),
            proptest::option::of(0u32..3),
        )
            .prop_map(|(predicate, r#where, limit)| Query {
                predicate,
                r#where,
                limit,
                ..Query::default()
            })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(10_000))]

        /// The candidates of a write contain every subscription whose filter
        /// accepts the value, whose window holds the key or which is capturing,
        /// each once and registered (TG-LIVE-005); and whatever was registered,
        /// replaced and removed, nothing dangles.
        #[test]
        fn the_candidates_contain_every_subscription_a_write_concerns(
            subs in proptest::collection::vec(
                (
                    any_query(),
                    proptest::bool::weighted(0.1),
                    proptest::option::weighted(0.2, 0u8..2),
                    proptest::bool::weighted(0.1),
                ),
                1..8,
            ),
            writes in proptest::collection::vec(
                (0u8..2, proptest::option::weighted(0.95, stored())),
                1..8,
            ),
        ) {
            let index = MapIndex::default();
            let mut registered: Vec<(Arc<QuerySubscription>, bool)> = Vec::new();
            for (n, (query, capturing, held, replaces)) in subs.into_iter().enumerate() {
                let n = if replaces { n.saturating_sub(3) } else { n };
                let sub = subscription(n, query);
                // A key held before the registration and one held after it.
                let hold = |key: u8| {
                    let _ = sub.live_window.apply_mutation(
                        key_of(key), Some(&rmpv::Value::Nil), true);
                };
                if held == Some(0) { hold(0); }
                registered.retain(|(old, _)| id_of(old) != id_of(&sub));
                register(&index, &sub, capturing).detach();
                if held == Some(1) { hold(1); }
                registered.push((sub, capturing));
            }
            index.assert_consistent();
            for (key, value) in &writes {
                let key = key_of(*key);
                let candidates = index.candidates(key, value.as_ref(), None);
                let candidates = pointers(candidates.iter());
                let set: AHashSet<SubPtr> = candidates.iter().copied().collect();
                prop_assert_eq!(set.len(), candidates.len(), "a candidate came up twice");
                for (sub, capturing) in &registered {
                    let accepts = value.as_ref().is_some_and(|v| matches_query(&sub.query, Some(key), v));
                    let holds = sub.live_window.ranks().contains_key(key);
                    if accepts || holds || *capturing {
                        prop_assert!(
                            set.contains(&ptr(sub)),
                            "missed (accepts {}, holds {}, capturing {}): {:?}",
                            accepts, holds, capturing, sub.query
                        );
                    }
                }
                let known: AHashSet<SubPtr> = registered.iter().map(|(sub, _)| ptr(sub)).collect();
                prop_assert!(set.is_subset(&known));
            }
            let mut conn = 0;
            while let Some((sub, capturing)) = registered.pop() {
                if conn < 2 && registered.len().is_multiple_of(2) {
                    index.remove_connection(ConnectionId(conn)).detach();
                    registered.retain(|(other, _)| other.connection_id != ConnectionId(conn));
                    conn += 1;
                }
                if capturing {
                    index.clear_capturing(&sub);
                }
                index.remove(&id_of(&sub), |_| true).detach();
                index.mark_capturing(&sub);
                index.assert_consistent();
            }
            prop_assert_eq!(index.len(), 0);
            prop_assert_eq!(index.tracked_keys(), 0);
        }
    }

    /// The index filters: a selective subscription is no candidate of a write
    /// its conjunct excludes, whose key its window does not hold.
    #[test]
    fn a_write_a_conjunct_excludes_has_no_candidate() {
        use PredicateOp as Op;
        let excluding: [(Query, rmpv::Value); 9] = [
            (filter(leaf(Op::Eq, "a", 1.into())), 2.into()),
            (filter(leaf(Op::Eq, "a", "x".into())), "y".into()),
            (filter(leaf(Op::Eq, "a", true.into())), false.into()),
            (
                filter(leaf(
                    Op::In,
                    "a",
                    rmpv::Value::Array(vec![1.into(), 2.into()]),
                )),
                3.into(),
            ),
            (filter(leaf(Op::Gte, "a", 5.into())), 4.into()),
            (filter(leaf(Op::Lt, "a", "m".into())), "n".into()),
            (
                filter(leaf(
                    Op::Between,
                    "a",
                    rmpv::Value::Array(vec![5.into(), 9.into()]),
                )),
                4.into(),
            ),
            (
                Query {
                    r#where: Some(HashMap::from([("a".to_string(), 1.into())])),
                    ..Query::default()
                },
                2.into(),
            ),
            // Listed by its `where`, whatever the predicate beside it.
            (
                Query {
                    r#where: Some(HashMap::from([("a".to_string(), 1.into())])),
                    ..filter(leaf(Op::Neq, "a", 3.into()))
                },
                2.into(),
            ),
        ];
        for (n, (query, value)) in excluding.into_iter().enumerate() {
            let index = MapIndex::default();
            let sub = subscription(n, query);
            register(&index, &sub, false).detach();
            let value = record(&[("a", value)]);
            assert!(!matches_query(&sub.query, Some("k"), &value));
            let candidates = index.candidates("k", Some(&value), None);
            assert_eq!(candidates.iter().count(), 0, "{:?}", sub.query);
        }
    }

    /// Among conjuncts of one kind the smallest bucket is chosen, `Eq` before
    /// `In` before a range, and a two-sided range is listed at its lower bound.
    #[test]
    fn the_placement_is_the_most_selective_conjunct() {
        use PredicateOp as Op;
        let index = MapIndex::default();
        let mut n = 0;
        let mut add = |predicate| {
            n += 1;
            let sub = subscription(n, filter(predicate));
            register(&index, &sub, false).detach();
            sub
        };
        add(leaf(Op::Eq, "room", 1.into()));
        let both = add(node(
            Op::And,
            vec![
                leaf(Op::Gte, "n", 0.into()),
                leaf(Op::In, "n", rmpv::Value::Array(vec![7.into()])),
                leaf(Op::Eq, "room", 1.into()),
                leaf(Op::Eq, "user", 2.into()),
            ],
        ));
        let range = add(node(
            Op::And,
            vec![leaf(Op::Lt, "t", 9.into()), leaf(Op::Gte, "t", 5.into())],
        ));
        let s = index.structure.read();
        let slots = |sub: &Arc<QuerySubscription>| {
            let slots = s.by_id[&id_of(sub)]
                .placement
                .0
                .iter()
                .flat_map(Conjunct::slots);
            slots
                .map(|slot| (slot.field, slot.kind))
                .collect::<Vec<_>>()
        };
        assert_eq!(slots(&both), [("user", Kind::Eq)]);
        assert_eq!(slots(&range), [("t", Kind::Lower)]);
    }

    /// Choosing the placement of a filter of many conjuncts is linear in them: one
    /// message can carry more than 50 000, and at 200 000 a comparison of every pair
    /// takes far longer than the bound in any profile. It takes no registry guard:
    /// `MapIndex::register` is given the placement.
    // The 10 s bound only tells a pass from a comparison of every pair.
    #[test]
    fn the_placement_of_a_filter_of_many_ranges_is_chosen_in_one_pass() {
        let leaves = |op: PredicateOp, name: &'static str| {
            (0..100_000).map(move |n| leaf(op.clone(), &format!("{name}{n}"), n.into()))
        };
        let children = leaves(PredicateOp::Gte, "a").chain(leaves(PredicateOp::Lt, "b"));
        let query = filter(node(PredicateOp::And, children.collect()));
        let start = std::time::Instant::now();
        let placement = Placement::choose(&query, Some(&MapIndex::default()));
        let took = start.elapsed();
        assert_eq!(placement.0.iter().flat_map(Conjunct::slots).count(), 1);
        assert!(took < std::time::Duration::from_secs(10), "{took:?}");
    }

    /// The index keeps an attribute once per subscription and once per field,
    /// however many elements its `In` has.
    #[test]
    fn a_long_attribute_is_kept_once_for_all_elements_of_an_in() {
        let index = MapIndex::default();
        let attribute = "a".repeat(10_000);
        let elements: Vec<rmpv::Value> = (0..MAX_IN_ELEMENTS)
            .map(|n| format!("{n:04}").into())
            .collect();
        let values = 4 * elements.len();
        let query = filter(leaf(
            PredicateOp::In,
            &attribute,
            rmpv::Value::Array(elements),
        ));
        let sub = subscription(1, query);
        register(&index, &sub, false).detach();
        index.assert_consistent();
        assert_eq!(
            index
                .structure
                .read()
                .fields
                .values()
                .map(|f| f.eq.len())
                .sum::<usize>(),
            MAX_IN_ELEMENTS
        );
        assert_eq!(index.placement_text(), 2 * (attribute.len() + values));
        index.remove(&id_of(&sub), |_| true).detach();
        assert_eq!(index.placement_text(), 0);
    }

    /// Registering and removing an `In` of 128 elements under a long attribute
    /// costs about what one element does: the attribute is hashed per conjunct,
    /// not per element, while the registry's guard is held.
    #[test]
    fn a_long_attribute_is_looked_up_once_per_conjunct() {
        let attribute = "a".repeat(1 << 20);
        let time = |elements: usize| {
            let elements = (0..elements).map(|n| rmpv::Value::from(n as u64)).collect();
            let query = filter(leaf(
                PredicateOp::In,
                &attribute,
                rmpv::Value::Array(elements),
            ));
            // One subscription stays, so the field is held across every round.
            let index = MapIndex::default();
            register(&index, &subscription(0, query.clone()), false).detach();
            let round = |n| {
                let (sub, again) = (
                    subscription(n, query.clone()),
                    subscription(n, query.clone()),
                );
                let (placement, placement_again) = (
                    Placement::choose(&sub.query, Some(&index)),
                    Placement::choose(&again.query, Some(&index)),
                );
                let start = std::time::Instant::now();
                index.register(&sub, placement, false).detach();
                index.remove(&id_of(&sub), |_| true).detach();
                index.register(&again, placement_again, false).detach();
                index.remove_connection(again.connection_id).detach();
                start.elapsed()
            };
            // The fastest round: what the code costs, not what the host did meanwhile.
            // Not connection 0, the one of the subscription that stays.
            (1..16)
                .filter(|n| n % 3 != 0)
                .map(round)
                .min()
                .expect("rounds")
        };
        let (one, many) = (time(1), time(MAX_IN_ELEMENTS));
        assert!(many < one * 4, "128 elements {many:?}, one {one:?}");
    }

    /// Report-only: collecting the candidates of a write among 10 000 selective
    /// subscriptions, and of a key 10 000 windows hold.
    #[test]
    #[ignore = "measurement; run with --ignored --nocapture"]
    fn candidates_among_10000_subscriptions() {
        let eq = |n: i64| filter(leaf(PredicateOp::Eq, "v", n.into()));
        let load = |value: &dyn Fn(i64) -> i64| {
            let index = MapIndex::default();
            for n in 0..10_000 {
                let sub = subscription(usize::try_from(n).expect("small"), eq(value(n)));
                register(&index, &sub, false).detach();
                if value(n) == 1 {
                    let row = record(&[("v", 1.into())]);
                    let _ = sub.live_window.apply_mutation("held", Some(&row), true);
                }
            }
            index
        };
        let time = |name: &str, index: &MapIndex, key: &str, value: i64, of: usize| {
            let value = record(&[("v", value.into())]);
            let start = std::time::Instant::now();
            for _ in 0..1000 {
                assert_eq!(index.candidates(key, Some(&value), None).iter().count(), of);
            }
            println!("{name}: {:.3} us", start.elapsed().as_secs_f64() * 1e3);
        };
        let selective = load(&|n| n);
        time("selective, hit", &selective, "k", 5000, 1);
        time("selective, miss", &selective, "k", -1, 0);
        time("selective, hit of a held key", &selective, "held", 1, 1);
        let hot = load(&|_| 1);
        time("hot bucket, hit of a new key", &hot, "k", 1, 10_000);
        time("hot bucket, hit of a held key", &hot, "held", 1, 10_000);
        time("hot bucket, a held key moved out", &hot, "held", 2, 10_000);
    }
}
