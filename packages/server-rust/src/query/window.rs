//! Live windowed top-N maintenance for standing query subscriptions.
//!
//! A [`LiveWindow`] tracks the in-window membership of one subscription with a `limit`
//! (sorted top-N). When a mutation arrives it returns the COMPLETE set of
//! [`WindowDelta`]s the subscriber must receive — including displacement `LEAVE`s (an
//! `ENTER` pushing the (limit+1)-th row out) and promotion `ENTER`s (a freed slot pulling
//! a previously-displaced row back in).
//!
//! Each row carries its [`SortKey`], so the window orders rows as the scan, the DAG sort
//! and the page cursor do (TG-SORT-001).

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use ahash::AHashSet;
use parking_lot::Mutex;
use topgun_core::messages::base::{ChangeEventType, SortDirection, SortField};

use crate::query::cursor::{is_after_cursor, CursorData};
use crate::query::sort_key::SortKey;
use crate::query::sub_index::TrackedBy;

// ---------------------------------------------------------------------------
// WindowDelta
// ---------------------------------------------------------------------------

/// A single change the subscriber must be told about for one mutation.
///
/// Server-internal: it carries the resolved record value and the change classification.
/// `value` is [`rmpv::Value::Nil`] for a `LEAVE` (the subscriber only needs the key to
/// drop the row).
#[derive(Debug, Clone)]
pub struct WindowDelta {
    /// Record key the delta applies to.
    pub key: String,
    /// Resolved record value (Nil for a `LEAVE`).
    pub value: rmpv::Value,
    /// Whether the row entered, updated within, or left the window.
    pub event: ChangeEventType,
}

// ---------------------------------------------------------------------------
// Window state
// ---------------------------------------------------------------------------

/// A row the window has SEEN (currently in-window or retained-out-of-window).
///
/// Retaining out-of-window rows that were once displaced is what lets a freed slot
/// re-promote the correct previously-displaced row without re-querying the DAG (see the
/// promotion-data bound on [`LiveWindow::apply_mutation`]).
#[derive(Debug)]
struct WindowRow {
    /// The row's place in the window's order; it holds the row's key, its only copy here.
    sort_key: SortKey,
    /// `Nil` in an unlimited window, which promotes no row and so sends none back.
    value: rmpv::Value,
}

impl WindowRow {
    #[allow(clippy::used_underscore_binding)]
    fn key(&self) -> &str {
        &self.sort_key._key
    }

    fn enter(&self) -> WindowDelta {
        WindowDelta {
            key: self.key().to_string(),
            value: self.value.clone(),
            event: ChangeEventType::ENTER,
        }
    }
}

fn leave(key: &str) -> WindowDelta {
    WindowDelta {
        key: key.to_string(),
        value: rmpv::Value::Nil,
        event: ChangeEventType::LEAVE,
    }
}

/// A row in the membership set, found by its key.
#[derive(Debug)]
struct Member(Arc<WindowRow>);

impl Borrow<str> for Member {
    fn borrow(&self) -> &str {
        self.0.key()
    }
}

impl Hash for Member {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.key().hash(state);
    }
}

impl PartialEq for Member {
    fn eq(&self, other: &Self) -> bool {
        self.0.key() == other.0.key()
    }
}

impl Eq for Member {}

/// The window's place in its map's reverse index (TG-LIVE-005).
#[derive(Default)]
enum Link {
    /// Not registered, or registered with a filter that is a candidate of every write.
    #[default]
    None,
    Attached(TrackedBy),
    /// The subscription was removed: later changes insert nothing. Terminal.
    Detached,
}

#[derive(Default)]
struct WindowState {
    /// Every row the window tracks.
    members: AHashSet<Member>,
    /// Of a limited window, the same rows in order, at most twice the limit of them: the
    /// first `limit` are in-window, the rest retained candidates for promotion.
    order: Vec<Arc<WindowRow>>,
    link: Link,
}

impl WindowState {
    /// Tracks a row of a key not tracked yet.
    fn track(&mut self, row: Arc<WindowRow>) {
        if let Link::Attached(index) = &self.link {
            index.insert(row.key());
        }
        self.members.insert(Member(row));
    }

    fn untrack(&mut self, key: &str) {
        self.members.remove(key);
        if let Link::Attached(index) = &self.link {
            index.remove(key);
        }
    }

    /// The place of `sort_key` in the order: its row's if it has one, else where it goes.
    fn place(&self, sort_key: &SortKey) -> usize {
        self.order.partition_point(|row| row.sort_key < *sort_key)
    }

    /// One mutation of an unlimited window: membership only.
    fn apply_unlimited(
        &mut self,
        sort: &[(String, SortDirection)],
        key: &str,
        value: Option<&rmpv::Value>,
    ) -> Option<WindowDelta> {
        let tracked = self.members.contains(key);
        let Some(value) = value else {
            return tracked.then(|| {
                self.untrack(key);
                leave(key)
            });
        };
        let row = || {
            Arc::new(WindowRow {
                sort_key: SortKey::new(sort, value, key),
                value: rmpv::Value::Nil,
            })
        };
        if !tracked {
            self.track(row());
        } else if !sort.is_empty() {
            self.members.replace(Member(row()));
        }
        Some(WindowDelta {
            key: key.to_string(),
            value: value.clone(),
            event: if tracked {
                ChangeEventType::UPDATE
            } else {
                ChangeEventType::ENTER
            },
        })
    }

    /// One mutation of a window of `limit` rows: the deltas follow from the row's old and
    /// new place and the rows that cross the limit.
    fn apply_limited(
        &mut self,
        sort: &[(String, SortDirection)],
        limit: usize,
        key: &str,
        value: Option<&rmpv::Value>,
    ) -> Vec<WindowDelta> {
        let old = self
            .members
            .get(key)
            .map(|member| Arc::clone(&member.0))
            .map(|row| self.place(&row.sort_key));
        let Some(value) = value else {
            let Some(old) = old else {
                return Vec::new();
            };
            self.order.remove(old);
            self.untrack(key);
            let mut deltas = Vec::new();
            if old < limit {
                deltas.push(leave(key));
                deltas.extend(self.order.get(limit - 1).map(|row| row.enter()));
            }
            return deltas;
        };
        let row = Arc::new(WindowRow {
            sort_key: SortKey::new(sort, value, key),
            value: value.clone(),
        });
        let Some(old) = old else {
            let new = self.place(&row.sort_key);
            let retained = limit.saturating_mul(2);
            if new >= retained {
                return Vec::new();
            }
            self.order.insert(new, Arc::clone(&row));
            self.track(Arc::clone(&row));
            let mut deltas = Vec::new();
            if new < limit {
                deltas.extend(self.order.get(limit).map(|row| leave(row.key())));
                deltas.push(row.enter());
            }
            if self.order.len() > retained {
                if let Some(trimmed) = self.order.pop() {
                    self.untrack(trimmed.key());
                }
            }
            return deltas;
        };
        self.order.remove(old);
        let new = self.place(&row.sort_key);
        self.order.insert(new, Arc::clone(&row));
        self.members.replace(Member(Arc::clone(&row)));
        match (old < limit, new < limit) {
            (true, true) => vec![WindowDelta {
                event: ChangeEventType::UPDATE,
                ..row.enter()
            }],
            (true, false) => {
                let mut deltas = vec![leave(key)];
                deltas.extend(self.order.get(limit - 1).map(|row| row.enter()));
                deltas
            }
            (false, true) => {
                let mut deltas = Vec::new();
                deltas.extend(self.order.get(limit).map(|row| leave(row.key())));
                deltas.push(row.enter());
                deltas
            }
            (false, false) => Vec::new(),
        }
    }

    /// Several mutations of a window of `limit` rows, each key once: sorted and diffed once.
    fn apply_limited_batch(
        &mut self,
        sort: &[(String, SortDirection)],
        limit: usize,
        mut last: HashMap<&str, Option<&rmpv::Value>>,
    ) -> Vec<WindowDelta> {
        let adds = last.values().any(Option::is_some);
        if !adds && !last.keys().any(|key| self.members.contains(*key)) {
            return Vec::new();
        }
        let row = |key: &str, value: &rmpv::Value| {
            Arc::new(WindowRow {
                sort_key: SortKey::new(sort, value, key),
                value: value.clone(),
            })
        };
        let (mut leaves, mut enters, mut updates) = (Vec::new(), Vec::new(), Vec::new());
        // Each row with its place before, if it was tracked, and whether it was mutated.
        let mut rows: Vec<(Arc<WindowRow>, Option<usize>, bool)> =
            Vec::with_capacity(self.order.len() + last.len());
        for (i, old) in std::mem::take(&mut self.order).into_iter().enumerate() {
            match last.remove(old.key()) {
                None => rows.push((old, Some(i), false)),
                Some(Some(value)) => rows.push((row(old.key(), value), Some(i), true)),
                Some(None) => {
                    if i < limit {
                        leaves.push(leave(old.key()));
                    }
                    self.untrack(old.key());
                }
            }
        }
        for (key, value) in last {
            if let Some(value) = value {
                rows.push((row(key, value), None, true));
            }
        }
        // Removals keep the rows in order; only a new or changed value moves one.
        if adds {
            rows.sort_by(|(a, ..), (b, ..)| a.sort_key.cmp(&b.sort_key));
        }
        // Retain only enough out-of-window candidates to refill freed slots after
        // later removals: `limit` beyond the window.
        let retained = limit.saturating_mul(2);
        for (i, (row, was, mutated)) in rows.into_iter().enumerate() {
            match (was.is_some_and(|was| was < limit), i < limit) {
                (true, false) => leaves.push(leave(row.key())),
                (false, true) => enters.push(row.enter()),
                (true, true) if mutated => updates.push(WindowDelta {
                    event: ChangeEventType::UPDATE,
                    ..row.enter()
                }),
                _ => {}
            }
            if i >= retained {
                if was.is_some() {
                    self.untrack(row.key());
                }
                continue;
            }
            if was.is_none() {
                self.track(Arc::clone(&row));
            } else if mutated {
                self.members.replace(Member(Arc::clone(&row)));
            }
            self.order.push(row);
        }
        leaves.extend(enters);
        leaves.extend(updates);
        leaves
    }
}

// ---------------------------------------------------------------------------
// LiveWindow
// ---------------------------------------------------------------------------

/// Interior-mutable sorted top-N window for one subscription.
///
/// `QuerySubscription` is `Arc`-stored with no `&mut` path, so all mutable state lives
/// behind a [`Mutex`] and [`apply_mutation`](Self::apply_mutation) takes `&self`.
pub struct LiveWindow {
    /// Sort spec aligned to `Query.sort` (empty = key-only ordering).
    sort: Vec<(String, SortDirection)>,
    /// Window size. `None` = unbounded: deltas pass through predicate-only with no
    /// displacement (behavior unchanged from a pre-windowed subscription).
    limit: Option<u32>,
    /// The tracked rows, and their place in the map's reverse index, which changes only
    /// under this lock.
    state: Mutex<WindowState>,
    /// Per-key last-seen HLC: `(millis, counter)` from the most recent accepted write.
    ///
    /// Guards the full-scan merge path against stale datastore pages overwriting newer
    /// values that already arrived via live CRDT writes. A record whose HLC compares
    /// `<=` to the stored value is silently dropped; one with a strictly greater HLC
    /// is accepted and the stored value is updated. The live `apply_mutation` path
    /// (which does not carry HLC) always passes through without consulting this map —
    /// the guard is only active when an explicit HLC is supplied via
    /// `apply_mutation_with_hlc`.
    hlc_seen: Mutex<HashMap<String, (u64, u32)>>,
    /// The page cursor of a subscription that pages from one: the window tracks
    /// no row that sorts at or before it, so a row moved there leaves and a row
    /// written there takes no slot of the page.
    page_cursor: Option<CursorData>,
}

impl LiveWindow {
    /// Builds a window from a subscription's sort spec and limit.
    #[must_use]
    pub fn new(sort: Vec<SortField>, limit: Option<u32>) -> Self {
        Self {
            sort: sort
                .into_iter()
                .map(|sf| (sf.field, sf.direction))
                .collect(),
            limit,
            state: Mutex::new(WindowState::default()),
            hlc_seen: Mutex::new(HashMap::new()),
            page_cursor: None,
        }
    }

    /// The same window for a page that follows `cursor`.
    #[must_use]
    pub fn after_cursor(mut self, cursor: CursorData) -> Self {
        self.page_cursor = Some(cursor);
        self
    }

    /// Applies several mutations at once and returns every delta the subscriber
    /// must receive for their net effect: the state they leave is the state the
    /// same mutations leave applied one by one, with the window sorted and
    /// diffed once instead of once per mutation. A live write is a batch of
    /// one ([`apply_mutation`](Self::apply_mutation)); a snapshot's initial
    /// load and its captured writes are one batch each. The last mutation of a key
    /// decides it. A key that leaves and comes back within the batch is one
    /// `UPDATE` (or nothing, outside the window), not a `LEAVE` and an `ENTER`.
    ///
    /// Out-of-window rows are trimmed once, at the end, so a batch can keep a
    /// retained row that the same mutations applied one by one would have
    /// trimmed on the way (see the promotion-data bound on
    /// [`apply_mutation`](Self::apply_mutation)).
    pub fn apply_batch<'a>(
        &self,
        mutations: impl IntoIterator<Item = (&'a str, Option<&'a rmpv::Value>, bool)>,
    ) -> Vec<WindowDelta> {
        self.apply_locked(mutations, false, |deltas| deltas)
    }

    /// Applies `mutations` as [`apply_batch`](Self::apply_batch) does and runs
    /// `then` with the deltas while the window's state is still locked, so
    /// whatever `then` does with them is ordered with the window's applies: no
    /// other apply to this window runs between this apply and `then`
    /// (`TG-LIVE-001`). An empty batch also takes the lock and runs
    /// `then(Vec::new())` under it, so a caller with nothing to apply can still
    /// order a push with the window's applies and re-snapshots.
    ///
    /// `then` must not call any method of this window: the lock is not
    /// reentrant. Under it a caller may take only its connection's stage lock
    /// (`TG-FAN-001`'s `window < stage`).
    pub fn apply_batch_then<'a, R>(
        &self,
        mutations: impl IntoIterator<Item = (&'a str, Option<&'a rmpv::Value>, bool)>,
        then: impl FnOnce(Vec<WindowDelta>) -> R,
    ) -> R {
        self.apply_locked(mutations, true, then)
    }

    /// The one apply body of [`apply_batch`](Self::apply_batch) and
    /// [`apply_batch_then`](Self::apply_batch_then): `then` runs under the
    /// state lock, which an empty batch takes only when `lock_empty` is set.
    fn apply_locked<'a, R>(
        &self,
        mutations: impl IntoIterator<Item = (&'a str, Option<&'a rmpv::Value>, bool)>,
        lock_empty: bool,
        then: impl FnOnce(Vec<WindowDelta>) -> R,
    ) -> R {
        // The value a mutated key ends with; `None` = no row (delete, predicate-false, or a
        // row at or before the page cursor).
        let mut mutations = mutations
            .into_iter()
            .map(|(key, value, matches_predicate)| {
                let after = |value: &&rmpv::Value| {
                    self.page_cursor
                        .as_ref()
                        .is_none_or(|cursor| is_after_cursor(key, value, cursor))
                };
                (key, value.filter(|v| matches_predicate && after(v)))
            });
        let Some((key, mut value)) = mutations.next() else {
            let _state = lock_empty.then(|| self.state.lock());
            return then(Vec::new());
        };
        let mut last = HashMap::new();
        for (next, next_value) in mutations {
            if last.is_empty() && next == key {
                value = next_value;
            } else {
                last.entry(key).or_insert(value);
                last.insert(next, next_value);
            }
        }
        let mut state = self.state.lock();
        let deltas = match (self.limit, last.is_empty()) {
            (None, true) => state
                .apply_unlimited(&self.sort, key, value)
                .into_iter()
                .collect(),
            (Some(limit), true) => state.apply_limited(&self.sort, limit as usize, key, value),
            (None, false) => {
                let (mut leaves, mut enters, mut updates) = (Vec::new(), Vec::new(), Vec::new());
                for (key, value) in last {
                    if let Some(delta) = state.apply_unlimited(&self.sort, key, value) {
                        match delta.event {
                            ChangeEventType::LEAVE => leaves.push(delta),
                            ChangeEventType::ENTER => enters.push(delta),
                            ChangeEventType::UPDATE => updates.push(delta),
                        }
                    }
                }
                leaves.extend(enters);
                leaves.extend(updates);
                leaves
            }
            (Some(limit), false) => state.apply_limited_batch(&self.sort, limit as usize, last),
        };
        then(deltas)
    }

    /// Whether the window's state is locked, by any thread.
    #[cfg(test)]
    pub(crate) fn is_locked(&self) -> bool {
        self.state.is_locked()
    }

    /// Publishes the window's keys, from now on, in its map's reverse index. A detached
    /// window stays detached.
    pub(crate) fn attach(&self, index: TrackedBy) {
        let mut state = self.state.lock();
        if matches!(state.link, Link::Detached) {
            return;
        }
        for member in &state.members {
            index.insert(member.0.key());
        }
        state.link = Link::Attached(index);
    }

    /// Takes the window's keys out of the reverse index for good: its subscription was
    /// removed, and a change still running for it inserts nothing.
    pub(crate) fn detach(&self) {
        let mut state = self.state.lock();
        if let Link::Attached(index) = &state.link {
            for member in &state.members {
                index.remove(member.0.key());
            }
        }
        state.link = Link::Detached;
    }

    /// Empties the window, and its part of the reverse index with it, for a new seed. A
    /// no-op once detached.
    pub(crate) fn reset(&self) {
        let mut state = self.state.lock();
        match &state.link {
            Link::Detached => return,
            Link::Attached(index) => {
                for member in &state.members {
                    index.remove(member.0.key());
                }
            }
            Link::None => {}
        }
        state.members.clear();
        state.order.clear();
    }

    /// Whether the window tracks rows past its limit: rows a write pushed out of
    /// the window, which still match and follow its last row.
    pub fn holds_past_limit(&self) -> bool {
        self.limit
            .is_some_and(|limit| self.state.lock().order.len() > limit as usize)
    }

    /// Each tracked key's position in the window's order, over the
    /// unprojected values. An unlimited window keeps no order: this sorts it.
    pub fn ranks(&self) -> HashMap<String, usize> {
        let state = self.state.lock();
        let mut rows: Vec<&Arc<WindowRow>> = match self.limit {
            Some(_) => state.order.iter().collect(),
            None => state.members.iter().map(|member| &member.0).collect(),
        };
        if self.limit.is_none() {
            rows.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
        }
        rows.into_iter()
            .enumerate()
            .map(|(i, row)| (row.key().to_string(), i))
            .collect()
    }

    /// Applies one mutation and returns every delta the subscriber must receive.
    ///
    /// `new_value = None` models a delete/tombstone. `matches_predicate` is the caller's
    /// already-computed predicate result for `new_value` (false for a delete).
    ///
    /// Semantics:
    /// - New matching row sorting inside top-N → `ENTER`; if the window was full, the row
    ///   now (limit+1)-th leaves via a displacement `LEAVE`.
    /// - Row leaves (delete / predicate-false / displaced) → `LEAVE`; a freed slot
    ///   re-promotes the best retained out-of-window row via `ENTER`.
    /// - Row updated still inside top-N → `UPDATE` (window re-sorted; reorder is conveyed
    ///   by `UPDATE`, there is no `MOVE` variant). An update that pushes the row out of
    ///   top-N is a displacement `LEAVE` + promotion `ENTER`.
    /// - Unbounded (`limit = None`) → predicate-only `ENTER`/`UPDATE`/`LEAVE`, never a
    ///   displacement.
    ///
    /// Promotion-data bound: the window can only re-promote rows it has SEEN enter/leave,
    /// because the DAG produced only the current page — out-of-window candidates are not
    /// all resident. When a slot frees and no retained candidate exists, no synthetic
    /// `ENTER` is emitted (the next matching write fills the slot). This is correct for the
    /// displacement case this routine targets (a 3rd row pushing a 2nd out, then the 3rd
    /// leaving re-promoting the 2nd); it is NOT a full re-query-on-delete.
    pub fn apply_mutation(
        &self,
        key: &str,
        new_value: Option<&rmpv::Value>,
        matches_predicate: bool,
    ) -> Vec<WindowDelta> {
        self.apply_batch(std::iter::once((key, new_value, matches_predicate)))
    }

    /// Applies one mutation with an explicit HLC monotonicity guard.
    ///
    /// This variant is used by the full-scan datastore path where records may arrive
    /// out of HLC order (batched pages from the durable store, interleaved with live
    /// CRDT writes). If the supplied `hlc_millis`/`hlc_counter` pair is less than or
    /// equal to the last-seen HLC for `key`, the record is silently dropped and an
    /// empty delta set is returned. A strictly greater HLC is accepted, the stored
    /// last-seen value is advanced, and the call falls through to the standard
    /// [`apply_mutation`](Self::apply_mutation) logic.
    ///
    /// Live CRDT writes that do not carry a datastore HLC should use the plain
    /// `apply_mutation` method, which bypasses the monotone guard entirely.
    pub fn apply_mutation_with_hlc(
        &self,
        key: &str,
        new_value: Option<&rmpv::Value>,
        matches_predicate: bool,
        hlc_millis: u64,
        hlc_counter: u32,
    ) -> Vec<WindowDelta> {
        let incoming = (hlc_millis, hlc_counter);

        // Guard: silently drop records whose HLC is not strictly greater than the
        // last-seen HLC for this key. This prevents stale datastore pages from
        // clobbering newer in-memory values that arrived via live CRDT writes.
        {
            let mut seen = self.hlc_seen.lock();
            match seen.get(key) {
                Some(&last) if incoming <= last => return Vec::new(),
                _ => {
                    seen.insert(key.to_string(), incoming);
                }
            }
        }

        self.apply_mutation(key, new_value, matches_predicate)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::used_underscore_binding)]
mod tests {
    use super::*;
    use topgun_core::messages::base::SortDirection;

    fn sort_asc(field: &str) -> Vec<SortField> {
        vec![SortField {
            field: field.to_string(),
            direction: SortDirection::Asc,
        }]
    }

    /// Builds a record `{ field: int_value }`.
    fn rec(field: &str, v: i64) -> rmpv::Value {
        rmpv::Value::Map(vec![(
            rmpv::Value::String(field.into()),
            rmpv::Value::Integer(v.into()),
        )])
    }

    fn events(deltas: &[WindowDelta]) -> Vec<(String, ChangeEventType)> {
        deltas
            .iter()
            .map(|d| (d.key.clone(), d.event.clone()))
            .collect()
    }

    fn has(deltas: &[WindowDelta], key: &str, event: &ChangeEventType) -> bool {
        deltas.iter().any(|d| d.key == key && &d.event == event)
    }

    #[test]
    fn displacement_on_third_insert() {
        // limit=2, sort by score ASC. Insert score 10, 20, then 5.
        let w = LiveWindow::new(sort_asc("score"), Some(2));

        let d1 = w.apply_mutation("a", Some(&rec("score", 10)), true);
        assert_eq!(events(&d1), vec![("a".to_string(), ChangeEventType::ENTER)]);

        let d2 = w.apply_mutation("b", Some(&rec("score", 20)), true);
        assert_eq!(events(&d2), vec![("b".to_string(), ChangeEventType::ENTER)]);

        // "c" at score 5 sorts before both → enters; "b" (score 20) is displaced.
        let d3 = w.apply_mutation("c", Some(&rec("score", 5)), true);
        assert!(has(&d3, "c", &ChangeEventType::ENTER));
        assert!(has(&d3, "b", &ChangeEventType::LEAVE));
        assert_eq!(d3.len(), 2);
    }

    #[test]
    fn promotion_after_in_window_leaves() {
        // Set up displacement: window holds [c(5), a(10)], b(20) retained out-of-window.
        let w = LiveWindow::new(sort_asc("score"), Some(2));
        w.apply_mutation("a", Some(&rec("score", 10)), true);
        w.apply_mutation("b", Some(&rec("score", 20)), true);
        w.apply_mutation("c", Some(&rec("score", 5)), true);

        // The in-window "c" leaves (delete). A slot frees → "b" (retained) is promoted.
        let d = w.apply_mutation("c", None, false);
        assert!(has(&d, "c", &ChangeEventType::LEAVE));
        assert!(has(&d, "b", &ChangeEventType::ENTER));
    }

    #[test]
    fn update_within_window() {
        let w = LiveWindow::new(sort_asc("score"), Some(3));
        w.apply_mutation("a", Some(&rec("score", 10)), true);
        w.apply_mutation("b", Some(&rec("score", 20)), true);

        // Update "a" to score 15 — still in top-3 → UPDATE only.
        let d = w.apply_mutation("a", Some(&rec("score", 15)), true);
        assert_eq!(events(&d), vec![("a".to_string(), ChangeEventType::UPDATE)]);
    }

    #[test]
    fn update_out_of_window() {
        // limit=2, window holds [a(10), b(20)], c(30) retained out-of-window.
        let w = LiveWindow::new(sort_asc("score"), Some(2));
        w.apply_mutation("a", Some(&rec("score", 10)), true);
        w.apply_mutation("b", Some(&rec("score", 20)), true);
        w.apply_mutation("c", Some(&rec("score", 30)), true); // retained, no in-window change

        // Update "a" to score 100 — pushed out of top-2; "c" (30) promoted in.
        let d = w.apply_mutation("a", Some(&rec("score", 100)), true);
        assert!(has(&d, "a", &ChangeEventType::LEAVE));
        assert!(has(&d, "c", &ChangeEventType::ENTER));
    }

    #[test]
    fn unbounded_no_displacement() {
        // limit=None → predicate-only, no displacement regardless of count.
        let w = LiveWindow::new(sort_asc("score"), None);

        let d1 = w.apply_mutation("a", Some(&rec("score", 10)), true);
        assert_eq!(events(&d1), vec![("a".to_string(), ChangeEventType::ENTER)]);
        let d2 = w.apply_mutation("b", Some(&rec("score", 20)), true);
        assert_eq!(events(&d2), vec![("b".to_string(), ChangeEventType::ENTER)]);
        let d3 = w.apply_mutation("c", Some(&rec("score", 5)), true);
        // Pure ENTER, no LEAVE displacement even though c sorts first.
        assert_eq!(events(&d3), vec![("c".to_string(), ChangeEventType::ENTER)]);

        // Update within → UPDATE.
        let d4 = w.apply_mutation("a", Some(&rec("score", 11)), true);
        assert_eq!(
            events(&d4),
            vec![("a".to_string(), ChangeEventType::UPDATE)]
        );

        // Predicate-false → LEAVE.
        let d5 = w.apply_mutation("b", Some(&rec("score", 20)), false);
        assert_eq!(events(&d5), vec![("b".to_string(), ChangeEventType::LEAVE)]);
    }

    /// Returns the value the window currently holds for `key`, if any.
    fn value_of(w: &LiveWindow, key: &str) -> Option<rmpv::Value> {
        let state = w.state.lock();
        state.members.get(key).map(|m| m.0.value.clone())
    }

    /// AC7b(iii): a cross-batch value-skew (a stale value read in one batch while
    /// a fresher value of the SAME key landed in another) is transient and
    /// self-heals — the NEXT per-key delta carries the LWW value and the window
    /// converges to it, emitting a single UPDATE the client keyed-map reconcile
    /// applies. We do NOT assert cross-batch atomicity (intentionally not
    /// provided); we assert convergence.
    #[test]
    fn cross_batch_value_skew_converges_on_next_delta() {
        let w = LiveWindow::new(sort_asc("score"), Some(3));

        // A full-scan batch seeds a STALE value for "k" (the skew: a concurrent
        // fresher write of the same key was observed in a different batch's
        // snapshot, so the result page carried the older value).
        let seed = w.apply_mutation("k", Some(&rec("score", 10)), true);
        assert!(has(&seed, "k", &ChangeEventType::ENTER));
        assert_eq!(value_of(&w, "k"), Some(rec("score", 10)));

        // The next per-key delta (the SyncEngine per-key UPDATE the client
        // reconcile consumes) carries the converged LWW value.
        let converge = w.apply_mutation("k", Some(&rec("score", 42)), true);
        assert_eq!(
            events(&converge),
            vec![("k".to_string(), ChangeEventType::UPDATE)]
        );
        assert_eq!(
            value_of(&w, "k"),
            Some(rec("score", 42)),
            "skewed value converges to the LWW value on the next per-key delta"
        );
        // The converging delta itself carries the LWW value (what the client
        // keyed-map writes), so no persistent wrong answer survives.
        let delta = converge.iter().find(|d| d.key == "k").unwrap();
        assert_eq!(delta.value, rec("score", 42));
    }

    /// A batch of a tracked key's removal and an untracked key's removal
    /// sends only the tracked key's LEAVE.
    #[test]
    fn a_batch_of_removals_leaves_only_the_tracked_key() {
        let w = LiveWindow::new(sort_asc("score"), Some(3));
        w.apply_mutation("a", Some(&rec("score", 1)), true);
        w.apply_mutation("b", Some(&rec("score", 2)), true);
        let deltas = w.apply_batch([("a", None, false), ("z", None, false)]);
        assert_eq!(
            events(&deltas),
            vec![("a".to_string(), ChangeEventType::LEAVE)]
        );
    }

    /// The tracked rows in window order. An unlimited window keeps no values.
    fn rows_of(w: &LiveWindow) -> Vec<(String, rmpv::Value)> {
        let mut rows: Vec<_> = w.ranks().into_iter().map(|(k, rank)| (rank, k)).collect();
        rows.sort();
        rows.into_iter()
            .map(|(_, k)| {
                let value = value_of(w, &k).expect("a ranked row is tracked");
                (k, value)
            })
            .collect()
    }

    /// The rows a subscriber holds after applying `deltas` to `held`.
    fn replay(
        mut held: std::collections::BTreeMap<String, rmpv::Value>,
        deltas: Vec<WindowDelta>,
    ) -> std::collections::BTreeMap<String, rmpv::Value> {
        for delta in deltas {
            match delta.event {
                ChangeEventType::ENTER | ChangeEventType::UPDATE => {
                    held.insert(delta.key, delta.value);
                }
                ChangeEventType::LEAVE => {
                    held.remove(&delta.key);
                }
            }
        }
        held
    }

    fn in_window(w: &LiveWindow) -> std::collections::BTreeMap<String, rmpv::Value> {
        let take = w.limit.map_or(usize::MAX, |l| l as usize);
        rows_of(w).into_iter().take(take).collect()
    }

    proptest::proptest! {
        /// A batch leaves the window's rows, and the rows its deltas leave a
        /// subscriber holding, exactly as the same mutations applied one by
        /// one, each a batch of one; checked against the per-row algorithm
        /// this replaced before it was removed. Ten keys and a limit of at least five keep the rows within
        /// the trim of twice the limit, where the two paths can differ.
        #[test]
        fn a_batch_ends_where_its_mutations_one_by_one_end(
            limit in proptest::option::of(5u32..9),
            seed in proptest::collection::vec((0u8..10, 0i64..20), 0..10),
            batch in proptest::collection::vec(
                (0u8..10, proptest::option::of(0i64..20), proptest::bool::ANY),
                0..24,
            ),
        ) {
            let one_by_one = LiveWindow::new(sort_asc("score"), limit);
            let batched = LiveWindow::new(sort_asc("score"), limit);
            let mut held = std::collections::BTreeMap::new();
            for (k, n) in &seed {
                let key = format!("k{k}");
                held = replay(held, one_by_one.apply_mutation(&key, Some(&rec("score", *n)), true));
                batched.apply_mutation(&key, Some(&rec("score", *n)), true);
            }
            let mutations: Vec<(String, Option<rmpv::Value>, bool)> = batch
                .iter()
                .map(|(k, n, m)| (format!("k{k}"), n.map(|n| rec("score", n)), *m))
                .collect();
            let mut held_one_by_one = held.clone();
            for (key, value, matches) in &mutations {
                held_one_by_one = replay(
                    held_one_by_one,
                    one_by_one.apply_mutation(key, value.as_ref(), *matches),
                );
            }
            let held_batched = replay(
                held,
                batched.apply_batch(mutations.iter().map(|(k, v, m)| (k.as_str(), v.as_ref(), *m))),
            );
            proptest::prop_assert_eq!(rows_of(&batched), rows_of(&one_by_one));
            proptest::prop_assert_eq!(&held_batched, &held_one_by_one);
            if limit.is_some() {
                proptest::prop_assert_eq!(held_batched, in_window(&batched));
            } else {
                proptest::prop_assert!(held_batched.keys().eq(in_window(&batched).keys()));
            }
        }

        /// Past the trim of twice the limit, a batch over a window loaded
        /// within it shows the page a fresh sort and limit over the values its
        /// keys end with gives, and so do the rows its deltas leave a
        /// subscriber holding.
        #[test]
        fn a_batch_shows_the_page_of_the_values_its_keys_end_with(
            limit in 1u32..5,
            seed in proptest::collection::vec(0i64..20, 0..10),
            batch in proptest::collection::vec(
                (0u8..20, proptest::option::of(0i64..20), proptest::bool::ANY),
                0..40,
            ),
        ) {
            let w = LiveWindow::new(sort_asc("score"), Some(limit));
            let seed: Vec<(String, rmpv::Value)> = seed
                .into_iter()
                .take(2 * limit as usize)
                .enumerate()
                .map(|(i, n)| (format!("k{i}"), rec("score", n)))
                .collect();
            let _ = w.apply_batch(seed.iter().map(|(k, v)| (k.as_str(), Some(v), true)));
            let mut end: std::collections::BTreeMap<String, rmpv::Value> = seed.into_iter().collect();
            let batch: Vec<(String, Option<rmpv::Value>)> = batch
                .iter()
                .map(|(k, n, m)| (format!("k{k}"), n.filter(|_| *m).map(|n| rec("score", n))))
                .collect();
            for (key, value) in &batch {
                match value {
                    Some(value) => end.insert(key.clone(), value.clone()),
                    None => end.remove(key),
                };
            }
            let held = replay(
                in_window(&w),
                w.apply_batch(batch.iter().map(|(k, v)| (k.as_str(), v.as_ref(), v.is_some()))),
            );
            let mut page: Vec<(i64, String)> = end
                .iter()
                .map(|(k, v)| (v.as_map().expect("a map")[0].1.as_i64().expect("an int"), k.clone()))
                .collect();
            page.sort();
            page.truncate(limit as usize);
            let page: std::collections::BTreeMap<String, rmpv::Value> =
                page.into_iter().map(|(n, k)| (k, rec("score", n))).collect();
            proptest::prop_assert_eq!(&in_window(&w), &page);
            proptest::prop_assert_eq!(held, page);
        }
    }

    /// The window's algorithm before it kept positions: every row in one sorted
    /// list, drained, sorted and diffed whole by each batch.
    struct Oracle {
        sort: Vec<(String, SortDirection)>,
        limit: Option<u32>,
        page_cursor: Option<CursorData>,
        rows: Vec<(SortKey, rmpv::Value)>,
    }

    impl Oracle {
        fn apply_batch(
            &mut self,
            mutations: &[(String, Option<rmpv::Value>, bool)],
        ) -> Vec<WindowDelta> {
            let mut last: HashMap<&str, Option<&rmpv::Value>> = HashMap::new();
            for (key, value, matches) in mutations {
                let after = |value: &&rmpv::Value| {
                    self.page_cursor
                        .as_ref()
                        .is_none_or(|cursor| is_after_cursor(key, value, cursor))
                };
                last.insert(key, value.as_ref().filter(|v| *matches && after(v)));
            }
            let window = self.limit.map_or(usize::MAX, |limit| limit as usize);
            let (mut leaves, mut enters, mut updates) = (Vec::new(), Vec::new(), Vec::new());
            let mut rows: Vec<(SortKey, rmpv::Value, bool, bool)> = Vec::new();
            for (i, (sort_key, value)) in self.rows.drain(..).enumerate() {
                let was_in = i < window;
                match last.remove(sort_key._key.as_str()) {
                    None => rows.push((sort_key, value, was_in, false)),
                    Some(Some(value)) => rows.push((
                        SortKey::new(&self.sort, value, &sort_key._key),
                        value.clone(),
                        was_in,
                        true,
                    )),
                    Some(None) if was_in => leaves.push(leave(&sort_key._key)),
                    Some(None) => {}
                }
            }
            for (key, value) in last {
                if let Some(value) = value {
                    let sort_key = SortKey::new(&self.sort, value, key);
                    rows.push((sort_key, value.clone(), false, true));
                }
            }
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            for (i, (sort_key, value, was_in, mutated)) in rows.iter().enumerate() {
                let delta = |event| WindowDelta {
                    key: sort_key._key.clone(),
                    value: value.clone(),
                    event,
                };
                match (*was_in, i < window) {
                    (true, false) => leaves.push(leave(&sort_key._key)),
                    (false, true) => enters.push(delta(ChangeEventType::ENTER)),
                    (true, true) if *mutated => updates.push(delta(ChangeEventType::UPDATE)),
                    _ => {}
                }
            }
            if let Some(limit) = self.limit {
                rows.truncate((limit as usize).saturating_mul(2));
            }
            self.rows = rows
                .into_iter()
                .map(|(key, value, ..)| (key, value))
                .collect();
            leaves.extend(enters);
            leaves.extend(updates);
            leaves
        }

        fn ranks(&self) -> HashMap<String, usize> {
            let keys = self.rows.iter().map(|(key, _)| key._key.clone());
            keys.enumerate().map(|(i, key)| (key, i)).collect()
        }
    }

    /// A delta as a comparable value (`rmpv` holds a `NaN` unequal to itself).
    fn shown(deltas: &[WindowDelta]) -> Vec<(String, String, String)> {
        deltas
            .iter()
            .map(|d| {
                (
                    format!("{:?}", d.event),
                    d.key.clone(),
                    format!("{:?}", d.value),
                )
            })
            .collect()
    }

    /// Values from a small domain, so that rows tie, differ only in kind, and
    /// hold what has no order.
    fn any_field_value() -> impl proptest::strategy::Strategy<Value = rmpv::Value> {
        use proptest::prelude::*;
        prop_oneof![
            4 => (-3i64..4).prop_map(rmpv::Value::from),
            1 => Just(rmpv::Value::F64(f64::NAN)),
            1 => prop_oneof![Just(-0.0), Just(0.0), Just(1.0), Just(f64::INFINITY)]
                .prop_map(rmpv::Value::F64),
            1 => Just(rmpv::Value::from(u64::MAX)),
            1 => Just(rmpv::Value::Nil),
            1 => any::<bool>().prop_map(rmpv::Value::from),
            2 => "[ab]{0,2}".prop_map(rmpv::Value::from),
            1 => Just(rmpv::Value::Binary(vec![1])),
            1 => Just(rmpv::Value::Array(vec![rmpv::Value::from(1)])),
        ]
    }

    fn any_row() -> impl proptest::strategy::Strategy<Value = rmpv::Value> {
        use proptest::prelude::*;
        prop_oneof![
            9 => proptest::collection::vec(proptest::option::of(any_field_value()), 3).prop_map(
                |fields| {
                    let entries = ["a", "b", "c"].into_iter().zip(fields);
                    rmpv::Value::Map(
                        entries
                            .filter_map(|(name, value)| Some((name.into(), value?)))
                            .collect(),
                    )
                }
            ),
            1 => any_field_value(),
        ]
    }

    fn any_sort() -> impl proptest::strategy::Strategy<Value = Vec<SortField>> {
        use proptest::prelude::*;
        let field = (
            prop_oneof![Just("a"), Just("b"), Just("c"), Just("_key")],
            any::<bool>(),
        );
        proptest::collection::vec(field, 0..4).prop_map(|fields| {
            fields
                .into_iter()
                .map(|(field, asc)| SortField {
                    field: field.to_string(),
                    direction: if asc {
                        SortDirection::Asc
                    } else {
                        SortDirection::Desc
                    },
                })
                .collect()
        })
    }

    type Mutation = (u8, Option<rmpv::Value>, bool);

    /// Batches of one mutation, of one key several times (one mutation, the last),
    /// and of up to seven.
    fn any_ops() -> impl proptest::strategy::Strategy<Value = Vec<Vec<Mutation>>> {
        use proptest::prelude::*;
        let mutation = || {
            (
                0u8..12,
                proptest::option::weighted(0.7, any_row()),
                proptest::bool::weighted(0.8),
            )
        };
        let repeated = (0u8..12, proptest::collection::vec(mutation(), 2..4)).prop_map(
            |(key, mutations)| -> Vec<Mutation> {
                let mutations = mutations.into_iter();
                mutations
                    .map(|(_, value, matches)| (key, value, matches))
                    .collect()
            },
        );
        let op = prop_oneof![
            3 => proptest::collection::vec(mutation(), 1),
            1 => repeated,
            2 => proptest::collection::vec(mutation(), 0..8),
        ];
        proptest::collection::vec(op, 0..24)
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(4_000))]

        /// Sequences of single mutations and batches over one window: the deltas,
        /// the tracked keys and their ranks, and a limited window's values, are the
        /// oracle's.
        #[test]
        fn a_window_is_the_oracle_over_any_sequence(
            sort in any_sort(),
            limit in proptest::option::of(0u32..5),
            cursor in proptest::option::weighted(0.3, (0u8..12, any_row())),
            ops in any_ops(),
        ) {
            let cursor = cursor.map(|(k, row)| {
                let template: Vec<crate::query::cursor::SortValue> = sort
                    .iter()
                    .map(|f| crate::query::cursor::SortValue {
                        field: f.field.clone(),
                        value: serde_json::Value::Null,
                        direction: f.direction.clone(),
                    })
                    .collect();
                let cursor = crate::query::cursor::build_next_cursor(
                    &format!("k{k}"), &row, &template, 0, 0, 0);
                crate::query::cursor::decode_cursor(&cursor).expect("decodes")
            });
            let mut window = LiveWindow::new(sort.clone(), limit);
            if let Some(cursor) = &cursor {
                window = window.after_cursor(cursor.clone());
            }
            let mut oracle = Oracle {
                sort: sort.into_iter().map(|f| (f.field, f.direction)).collect(),
                limit,
                page_cursor: cursor,
                rows: Vec::new(),
            };
            for op in &ops {
                let op: Vec<(String, Option<rmpv::Value>, bool)> =
                    op.iter().map(|(k, v, m)| (format!("k{k}"), v.clone(), *m)).collect();
                let mut want = shown(&oracle.apply_batch(&op));
                let mut got = shown(&window.apply_batch(
                    op.iter().map(|(k, v, m)| (k.as_str(), v.as_ref(), *m))));
                // The classes keep their order; inside one, an unlimited batch has none.
                let class = |d: &(String, String, String)| match d.0.as_str() {
                    "LEAVE" => 0,
                    "ENTER" => 1,
                    _ => 2,
                };
                proptest::prop_assert!(got.is_sorted_by_key(class), "{:?}", got);
                if limit.is_none() {
                    want.sort();
                    got.sort();
                }
                proptest::prop_assert_eq!(got, want);
                proptest::prop_assert_eq!(window.ranks(), oracle.ranks());
                let holds_past = limit.is_some_and(|l| oracle.rows.len() > l as usize);
                proptest::prop_assert_eq!(window.holds_past_limit(), holds_past);
                let state = window.state.lock();
                let members: std::collections::BTreeSet<String> =
                    state.members.iter().map(|m| m.0.key().to_string()).collect();
                let tracked: std::collections::BTreeSet<String> =
                    oracle.ranks().into_keys().collect();
                proptest::prop_assert_eq!(members, tracked);
                for (key, value) in &oracle.rows {
                    let row = &state.members.get(key._key.as_str()).expect("tracked").0;
                    proptest::prop_assert_eq!(&row.sort_key, key);
                    let kept = if limit.is_some() { value } else { &rmpv::Value::Nil };
                    proptest::prop_assert_eq!(format!("{:?}", row.value), format!("{:?}", kept));
                }
                for (row, (_, value)) in state.order.iter().zip(&oracle.rows) {
                    proptest::prop_assert_eq!(format!("{:?}", row.value), format!("{:?}", value));
                }
            }
        }
    }

    /// Report-only: the time to load a 10 000-row window from a sorted scan,
    /// one row at a time and in one batch, five runs each.
    #[test]
    #[ignore = "measurement; run with --ignored --nocapture"]
    fn initial_load_of_10000_rows() {
        let rows: Vec<(String, rmpv::Value)> = (0..10_000)
            .map(|n| (format!("r{n:05}"), rec("v", n)))
            .collect();
        let report = |name: &str, mut runs: Vec<std::time::Duration>| {
            for (i, run) in runs.iter().enumerate() {
                println!("{name} run {i}: {:.3} ms", run.as_secs_f64() * 1e3);
            }
            runs.sort();
            let median = runs[runs.len() / 2].as_secs_f64() * 1e3;
            println!("{name} median: {median:.3} ms");
        };
        let (mut per_row, mut batched) = (Vec::new(), Vec::new());
        for _ in 0..5 {
            let w = LiveWindow::new(sort_asc("v"), Some(10_000));
            let start = std::time::Instant::now();
            for (key, value) in &rows {
                let _ = w.apply_mutation(key, Some(value), true);
            }
            per_row.push(start.elapsed());
            let w = LiveWindow::new(sort_asc("v"), Some(10_000));
            let start = std::time::Instant::now();
            let _ = w.apply_batch(rows.iter().map(|(k, v)| (k.as_str(), Some(v), true)));
            batched.push(start.elapsed());
        }
        report("initial_load per_row", per_row);
        report("initial_load batch", batched);

        // A write that does not match the query, to a key the window does not
        // track, against the loaded window: per call, over 1000 calls.
        let w = LiveWindow::new(sort_asc("v"), Some(10_000));
        let _ = w.apply_batch(rows.iter().map(|(k, v)| (k.as_str(), Some(v), true)));
        let mut non_matching = Vec::new();
        for _ in 0..5 {
            let start = std::time::Instant::now();
            for _ in 0..1000 {
                assert!(w.apply_mutation("absent", None, false).is_empty());
            }
            non_matching.push(start.elapsed() / 1000);
        }
        report("non_matching_write per call", non_matching);
    }

    // ---- HLC monotone guard tests ----

    #[test]
    fn hlc_guard_accepts_strictly_greater_hlc() {
        let w = LiveWindow::new(sort_asc("score"), None);

        // First write at millis=100, counter=0 — should be accepted.
        let d1 = w.apply_mutation_with_hlc("k", Some(&rec("score", 1)), true, 100, 0);
        assert!(has(&d1, "k", &ChangeEventType::ENTER));

        // Second write at millis=101, counter=0 — strictly greater millis, accepted.
        let d2 = w.apply_mutation_with_hlc("k", Some(&rec("score", 2)), true, 101, 0);
        assert!(has(&d2, "k", &ChangeEventType::UPDATE));

        // Same millis, greater counter (101, 1) — strictly greater, accepted.
        let d3 = w.apply_mutation_with_hlc("k", Some(&rec("score", 3)), true, 101, 1);
        assert!(has(&d3, "k", &ChangeEventType::UPDATE));
    }

    #[test]
    fn hlc_guard_drops_equal_hlc() {
        let w = LiveWindow::new(sort_asc("score"), None);

        // Accept an initial write.
        let d1 = w.apply_mutation_with_hlc("k", Some(&rec("score", 10)), true, 200, 5);
        assert!(has(&d1, "k", &ChangeEventType::ENTER));

        // Repeat the exact same HLC — must be silently dropped (empty delta).
        let d2 = w.apply_mutation_with_hlc("k", Some(&rec("score", 99)), true, 200, 5);
        assert!(d2.is_empty(), "equal HLC must be silently dropped");
    }

    #[test]
    fn hlc_guard_drops_stale_hlc() {
        let w = LiveWindow::new(sort_asc("score"), None);

        // Accept a write at millis=500, counter=0.
        let d1 = w.apply_mutation_with_hlc("k", Some(&rec("score", 10)), true, 500, 0);
        assert!(has(&d1, "k", &ChangeEventType::ENTER));

        // A stale datastore page arrives at millis=100 — must be silently dropped.
        let d2 = w.apply_mutation_with_hlc("k", Some(&rec("score", 99)), true, 100, 0);
        assert!(
            d2.is_empty(),
            "stale HLC (older millis) must not overwrite newer in-memory value"
        );

        // A stale write at same millis but lower counter — also dropped.
        let d3 = w.apply_mutation_with_hlc("k", Some(&rec("score", 77)), true, 500, 0);
        assert!(
            d3.is_empty(),
            "equal HLC is treated as stale (not strictly greater)"
        );
    }

    #[test]
    fn hlc_guard_is_per_key_independent() {
        let w = LiveWindow::new(sort_asc("score"), None);

        // Write key "a" at HLC (100, 0), key "b" at HLC (50, 0).
        w.apply_mutation_with_hlc("a", Some(&rec("score", 1)), true, 100, 0);
        w.apply_mutation_with_hlc("b", Some(&rec("score", 2)), true, 50, 0);

        // A stale update for "a" at HLC (90, 0) must be dropped.
        let stale_a = w.apply_mutation_with_hlc("a", Some(&rec("score", 99)), true, 90, 0);
        assert!(
            stale_a.is_empty(),
            "stale write for key 'a' must be dropped"
        );

        // A fresh update for "b" at HLC (60, 0) must be accepted (b's last-seen is 50).
        let fresh_b = w.apply_mutation_with_hlc("b", Some(&rec("score", 3)), true, 60, 0);
        assert!(
            has(&fresh_b, "b", &ChangeEventType::UPDATE),
            "fresh write for key 'b' must be accepted"
        );
    }

    #[test]
    fn plain_apply_mutation_bypasses_hlc_guard() {
        let w = LiveWindow::new(sort_asc("score"), None);

        // Seed via the HLC-guarded path at HLC (1000, 0).
        w.apply_mutation_with_hlc("k", Some(&rec("score", 10)), true, 1000, 0);

        // The plain path (live CRDT write, no HLC) always passes through regardless
        // of what the HLC map holds. This ensures live mutations are never silently
        // swallowed by a stale guard entry.
        let d = w.apply_mutation("k", Some(&rec("score", 20)), true);
        assert!(
            has(&d, "k", &ChangeEventType::UPDATE),
            "plain apply_mutation must bypass the HLC guard"
        );
    }
}
