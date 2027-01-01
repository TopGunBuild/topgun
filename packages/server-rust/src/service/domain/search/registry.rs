//! Generic subscription registry for standing search subscriptions.
//!
//! Provides a single `SubscriptionRegistry<S>` that replaces both the former
//! `SearchRegistry` and `HybridSearchRegistry`, giving both subscription types
//! the full API surface (including `unregister_by_connection`,
//! `has_subscriptions_for_map`, and `has_any_subscriptions`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use parking_lot::Mutex;

use crate::network::connection::ConnectionId;

// ---------------------------------------------------------------------------
// RegistryEntry trait
// ---------------------------------------------------------------------------

/// Trait bound for items stored in a [`SubscriptionRegistry`].
///
/// Implementors are the concrete subscription types (`SearchSubscription`,
/// `HybridSearchSubscription`). All methods return borrowed data from the
/// subscription struct — no heap allocation at the trait boundary.
pub trait RegistryEntry: Send + Sync + 'static {
    /// Unique identifier for this subscription.
    fn subscription_id(&self) -> &str;
    /// Connection that owns this subscription.
    fn connection_id(&self) -> ConnectionId;
    /// Name of the map this subscription targets.
    fn map_name(&self) -> &str;
}

// ---------------------------------------------------------------------------
// Per-map coverage
// ---------------------------------------------------------------------------

/// `covered_since` before the subscriber that ended the map's zero era has
/// read the write generation.
const NOT_READ: u64 = u64::MAX;

/// How one map is covered by the registry's subscriptions (`TG-LIVE-002`).
///
/// - `live`: the map's registered subscriptions, never less than them: it is
///   incremented before an insert and decremented after a removal.
/// - `covered_since`: the map's write generation read after the increment that
///   ended its last zero era ("coverage began"), or [`NOT_READ`] until a
///   subscriber has read it. Every write whose subscription check found
///   `live == 0` bumped the generation at or before that value.
///
/// The mutex is a leaf: nothing else is locked while it is held. The write path
/// never takes it.
#[derive(Default)]
pub(crate) struct MapCoverage {
    live: AtomicU64,
    covered_since: Mutex<u64>,
}

/// Held by every registry entry: dropping it decrements its map's `live`
/// count, so each removal path decrements exactly once.
pub(crate) struct CoverToken(Arc<MapCoverage>);

impl Drop for CoverToken {
    fn drop(&mut self) {
        let _since = self.0.covered_since.lock();
        // SeqCst: one half of the Dekker pair with the observer's generation
        // bump and count load. Downgrading it reopens the skipped-write race:
        // a write could read a stale non-zero count, be enqueued too late, or
        // be skipped without being counted by the next coverage.
        let previous = self.0.live.fetch_sub(1, Ordering::SeqCst);
        debug_assert!(previous > 0, "coverage count underflow");
    }
}

/// A registered subscription and its share of its map's coverage count.
pub(crate) struct Registered<S> {
    pub(crate) sub: Arc<S>,
    _cover: CoverToken,
}

// ---------------------------------------------------------------------------
// SubscriptionRegistry<S>
// ---------------------------------------------------------------------------

/// A subscription's owning connection and its client-chosen id.
type SubKey = (ConnectionId, String);

/// Generic concurrent subscription registry backed by [`DashMap`].
///
/// Keyed by map, then by the owning connection and the client-chosen
/// `subscription_id`: two connections may pick the same id, and neither may
/// replace or remove the other's subscription. Listing a map's subscriptions
/// visits only that map's; the per-write check `has_subscriptions_for_map` is
/// O(1), a per-map count kept by every insert and removal.
///
/// Lock order: an `owners` shard, then a `subscriptions` shard, then a coverage
/// mutex (a dropped token). Every change of an entry holds its `owners` entry,
/// so the registers and unregisters of one `(connection, id)` are serialized. A
/// re-registration on another map takes the entry off the old map before it
/// puts it on the new one, so a reader lists it under one map at most, and
/// between the two steps under none.
pub struct SubscriptionRegistry<S: RegistryEntry> {
    /// One entry per map ever registered, never removed (bounded by map names).
    subscriptions: DashMap<String, HashMap<SubKey, Registered<S>>>,
    /// The map of each registered `(connection, id)`: an unsubscribe names no
    /// map.
    owners: DashMap<SubKey, String>,
    /// One entry per map ever registered, never removed (bounded by map names).
    coverage: DashMap<String, Arc<MapCoverage>>,
    /// Entries `get_subscriptions_for_map` has visited.
    #[cfg(test)]
    visits: AtomicU64,
}

impl<S: RegistryEntry> SubscriptionRegistry<S> {
    /// Creates a new empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            subscriptions: DashMap::new(),
            owners: DashMap::new(),
            coverage: DashMap::new(),
            #[cfg(test)]
            visits: AtomicU64::new(0),
        }
    }

    /// The coverage of `map_name`, created on first use. The shard guard is
    /// released before the caller locks the coverage mutex, which keeps that
    /// mutex a leaf.
    fn cover(&self, map_name: &str) -> Arc<MapCoverage> {
        if let Some(cover) = self.coverage.get(map_name) {
            return Arc::clone(cover.value());
        }
        Arc::clone(
            self.coverage
                .entry(map_name.to_owned())
                .or_default()
                .value(),
        )
    }

    /// Registers a standing subscription, wrapping it in `Arc`, and returns
    /// that `Arc`.
    ///
    /// If the same connection already holds a subscription with the same ID
    /// it is replaced, on whichever map it was. The map's coverage count is
    /// raised before the insert, so from here on a write to the map is enqueued
    /// for the index.
    // Callers that only register (tests) have no use for the `Arc`.
    #[allow(clippy::must_use_candidate)]
    pub fn register(&self, sub: S) -> Arc<S> {
        let cover = self.cover(sub.map_name());
        {
            let mut since = cover.covered_since.lock();
            // SeqCst: the subscriber's half of the Dekker pair with the
            // observer's generation bump and count load (`TG-LIVE-002`).
            // Downgrading it reopens the skipped-write race: a write could load
            // 0 after this increment and be skipped without being counted.
            if cover.live.fetch_add(1, Ordering::SeqCst) == 0 {
                // A new era: no reader may return the previous era's value.
                *since = NOT_READ;
            }
        }
        let sub = Arc::new(sub);
        let map = sub.map_name().to_owned();
        let key = (sub.connection_id(), sub.subscription_id().to_owned());
        let entry = Registered {
            sub: Arc::clone(&sub),
            _cover: CoverToken(cover),
        };
        let owner = self.owners.entry(key.clone());
        let previous = match &owner {
            Entry::Occupied(owner) => Some(owner.get().clone()),
            Entry::Vacant(_) => None,
        };
        let owner = owner.insert(map.clone());
        // Off the old map before onto the new one, so no reader lists it under
        // both. A write to the new map meanwhile is covered as before any
        // insert: its count was raised above.
        let moved = previous
            .filter(|previous| *previous != map)
            .and_then(|previous| self.subscriptions.get_mut(&previous))
            .and_then(|mut subs| subs.remove(&key));
        // On the same map the insert replaces the previous entry in one step.
        let replaced = self
            .subscriptions
            .entry(map)
            .or_default()
            .insert(key, entry);
        drop(owner);
        // The replaced token is dropped with no shard held.
        drop((moved, replaced));
        sub
    }

    /// The write generation from which `map_name` has been covered by this
    /// registry's subscriptions without a gap. The first call of an era reads
    /// `generation` (after the increment that began the era) and every later
    /// call of the era returns that value. Every write that was skipped for
    /// lack of a subscription bumped `generation` at or before it.
    pub(crate) fn covered_since(&self, map_name: &str, generation: &AtomicU64) -> u64 {
        let cover = self.cover(map_name);
        let mut since = cover.covered_since.lock();
        if *since == NOT_READ {
            // SeqCst: read after the era's `live` increment in the single
            // order of SeqCst operations. Downgrading it reopens the
            // skipped-write race: it could miss the bump of a write that
            // loaded `live == 0`.
            *since = generation.load(Ordering::SeqCst);
        }
        *since
    }

    /// Removes `connection_id`'s subscription with the given ID.
    ///
    /// Returns the removed subscription, or `None` if that connection holds
    /// none with this ID.
    #[must_use]
    pub fn unregister(&self, connection_id: ConnectionId, subscription_id: &str) -> Option<Arc<S>> {
        self.remove_if((connection_id, subscription_id.to_owned()), |_| true)
            .map(|entry| Arc::clone(&entry.sub))
    }

    /// Removes `connection_id`'s subscription with the given ID only if it is
    /// `sub` itself, not a later registration of the same `(connection, id)`.
    /// Returns whether it removed it.
    pub fn unregister_if_same(
        &self,
        connection_id: ConnectionId,
        subscription_id: &str,
        sub: &Arc<S>,
    ) -> bool {
        self.remove_if((connection_id, subscription_id.to_owned()), |entry| {
            Arc::ptr_eq(&entry.sub, sub)
        })
        .is_some()
    }

    /// Whether `sub` itself is registered: neither removed nor replaced by a later
    /// registration of the same `(connection, id)`, on whichever map that is.
    #[must_use]
    pub fn is_registered(&self, sub: &Arc<S>) -> bool {
        let key = (sub.connection_id(), sub.subscription_id().to_owned());
        self.subscriptions.get(sub.map_name()).is_some_and(|subs| {
            subs.get(&key)
                .is_some_and(|entry| Arc::ptr_eq(&entry.sub, sub))
        })
    }

    /// Removes the entry of `key` if `matches` accepts it, and returns it, so
    /// the caller drops its token with no shard held.
    fn remove_if(
        &self,
        key: SubKey,
        matches: impl FnOnce(&Registered<S>) -> bool,
    ) -> Option<Registered<S>> {
        let Entry::Occupied(owner) = self.owners.entry(key) else {
            return None;
        };
        let removed = self
            .subscriptions
            .get_mut(owner.get())
            .and_then(|mut subs| {
                if subs.get(owner.key()).is_some_and(matches) {
                    subs.remove(owner.key())
                } else {
                    None
                }
            });
        if removed.is_some() {
            owner.remove();
        }
        removed
    }

    /// Removes all subscriptions for a given connection ID.
    ///
    /// Returns the IDs of all removed subscriptions. Called when a WebSocket
    /// connection closes so stale subscriptions are not left in the registry.
    #[must_use]
    pub fn unregister_by_connection(&self, connection_id: ConnectionId) -> Vec<String> {
        self.remove_all(|(owner, _)| *owner == connection_id)
    }

    /// Removes every subscription.
    pub(crate) fn clear(&self) {
        let _ = self.remove_all(|_| true);
    }

    /// Removes every subscription whose key `matches` accepts, and returns
    /// their IDs.
    fn remove_all(&self, mut matches: impl FnMut(&SubKey) -> bool) -> Vec<String> {
        let mut removed = Vec::new();
        self.owners.retain(|key, map| {
            if !matches(key) {
                return true;
            }
            if let Some(mut subs) = self.subscriptions.get_mut(map) {
                subs.remove(key);
            }
            removed.push(key.1.clone());
            false
        });
        removed
    }

    /// Returns all subscriptions targeting the given map, visiting only that
    /// map's.
    #[must_use]
    pub fn get_subscriptions_for_map(&self, map_name: &str) -> Vec<Arc<S>> {
        self.subscriptions
            .get(map_name)
            .map_or_else(Vec::new, |subs| {
                subs.values()
                    .map(|entry| {
                        #[cfg(test)]
                        self.visits.fetch_add(1, Ordering::Relaxed);
                        Arc::clone(&entry.sub)
                    })
                    .collect()
            })
    }

    /// Returns true if any subscription targets the given map.
    ///
    /// O(1): one shard read lock of the coverage map and one load of the map's
    /// count, which is never below its registered subscriptions.
    #[must_use]
    pub fn has_subscriptions_for_map(&self, map_name: &str) -> bool {
        self.coverage.get(map_name).is_some_and(|cover| {
            // SeqCst: the writer's half of the Dekker pair; the observer bumps
            // the generation (SeqCst) before this load. Downgrading it reopens
            // the skipped-write race of `TG-LIVE-002`.
            cover.live.load(Ordering::SeqCst) > 0
        })
    }

    /// Returns true if any subscriptions exist at all.
    #[must_use]
    pub fn has_any_subscriptions(&self) -> bool {
        !self.owners.is_empty()
    }
}

impl<S: RegistryEntry> Default for SubscriptionRegistry<S> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sub {
        id: String,
        conn: ConnectionId,
        map: String,
    }

    impl RegistryEntry for Sub {
        fn subscription_id(&self) -> &str {
            &self.id
        }
        fn connection_id(&self) -> ConnectionId {
            self.conn
        }
        fn map_name(&self) -> &str {
            &self.map
        }
    }

    fn sub(conn: u64, id: &str, map: &str) -> Sub {
        Sub {
            id: id.to_owned(),
            conn: ConnectionId(conn),
            map: map.to_owned(),
        }
    }

    fn ids(subs: &[Arc<Sub>]) -> Vec<(u64, String)> {
        let mut ids: Vec<_> = subs.iter().map(|s| (s.conn.0, s.id.clone())).collect();
        ids.sort();
        ids
    }

    /// Listing a map's subscriptions visits that map's entries and no other
    /// map's.
    #[test]
    fn get_subscriptions_for_map_visits_only_that_map() {
        let reg = SubscriptionRegistry::new();
        reg.register(sub(1, "s", "a"));
        reg.register(sub(2, "s", "a"));
        for i in 0..5 {
            reg.register(sub(3, &format!("b{i}"), "b"));
        }

        let subs = reg.get_subscriptions_for_map("a");

        assert_eq!(ids(&subs), [(1, "s".to_owned()), (2, "s".to_owned())]);
        assert_eq!(reg.visits.load(Ordering::Relaxed), 2);
        assert!(reg.get_subscriptions_for_map("c").is_empty());
        assert_eq!(reg.visits.load(Ordering::Relaxed), 2);
    }

    /// A re-registration on another map takes the entry off the old map
    /// before it puts it on the new one: held at the insert by a reader of
    /// the new map's shard, it is already listed under neither map.
    #[test]
    fn re_registration_on_another_map_leaves_the_old_map_first() {
        let reg = SubscriptionRegistry::new();
        reg.register(sub(2, "x", "b"));
        // A map in another shard than "b", so holding "b" blocks no step on it.
        let old = (0..64)
            .map(|i| format!("a{i}"))
            .find(|name| {
                let _b = reg.subscriptions.get("b");
                !reg.subscriptions.try_get_mut(name.as_str()).is_locked()
            })
            .expect("some name is in another shard");
        reg.register(sub(1, "s", &old));
        let listed = |subs: &[Arc<Sub>]| subs.iter().any(|s| s.conn.0 == 1);

        std::thread::scope(|scope| {
            let new_map = reg.subscriptions.get("b").expect("b is registered");
            let mover = scope.spawn(|| reg.register(sub(1, "s", "b")));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while listed(&reg.get_subscriptions_for_map(&old))
                && std::time::Instant::now() < deadline
            {
                std::thread::yield_now();
            }
            let on_old = listed(&reg.get_subscriptions_for_map(&old));
            let on_new = new_map.contains_key(&(ConnectionId(1), "s".to_owned()));
            drop(new_map);
            mover.join().expect("the re-registration ends");
            assert!(
                !on_old,
                "still listed under the old map while held at the insert"
            );
            assert!(!on_new);
        });
        assert!(listed(&reg.get_subscriptions_for_map("b")));
        assert!(!reg.has_subscriptions_for_map(&old));
    }

    /// A re-registration of one `(connection, id)` on another map moves it:
    /// the old map lists it no more and loses its coverage, and one
    /// unregister removes it.
    #[test]
    fn re_registration_on_another_map_moves_the_subscription() {
        let reg = SubscriptionRegistry::new();
        let first = reg.register(sub(1, "s", "a"));
        let second = reg.register(sub(1, "s", "b"));

        assert!(reg.get_subscriptions_for_map("a").is_empty());
        assert!(!reg.has_subscriptions_for_map("a"));
        assert_eq!(
            ids(&reg.get_subscriptions_for_map("b")),
            [(1, "s".to_owned())]
        );
        assert!(!reg.unregister_if_same(ConnectionId(1), "s", &first));
        assert!(reg.has_subscriptions_for_map("b"));

        let removed = reg.unregister(ConnectionId(1), "s").expect("registered");
        assert!(Arc::ptr_eq(&removed, &second));
        assert!(!reg.has_subscriptions_for_map("b"));
        assert!(!reg.has_any_subscriptions());
        assert!(reg.unregister(ConnectionId(1), "s").is_none());
    }
}
