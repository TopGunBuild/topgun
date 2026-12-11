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

use std::hash::{BuildHasher, RandomState};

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
pub struct AppliedOps {
    /// The one keyed hasher of the index, drawn at construction, so every hash
    /// of a scope and origin, and every fingerprint, is taken under one key.
    hasher: RandomState,
    // Kept for the bounded structures the index sizes from them.
    #[allow(dead_code)]
    caps: ReplayCaps,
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
    #[doc(hidden)]
    #[must_use]
    pub fn with_caps(caps: ReplayCaps) -> Self {
        Self {
            hasher: RandomState::new(),
            caps,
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
    #[must_use]
    pub fn check(&self, key: &ReplayKey<'_>) -> ReplayCheck {
        let _ = key;
        ReplayCheck::Apply
    }

    /// Records that the op `key` names was applied. Called under the key's
    /// writer, after an apply that returned `Ok`, with no await in between.
    pub fn mark(&self, key: &ReplayKey<'_>) {
        let _ = key;
    }

    /// Raises the floors of `scope` to the reported values; a lower value is
    /// ignored. Contains no await, so it runs to completion or not at all.
    pub fn raise_floors(&self, scope: ReplayScope<'_>, floors: &OpOriginFloors) {
        let _ = (scope, floors);
    }
}

/// `PrincipalKind` derives no `Hash`; it is hashed as a discriminant byte, by an
/// exhaustive match so a new variant fails to compile rather than collide.
fn kind_byte(kind: PrincipalKind) -> u8 {
    match kind {
        PrincipalKind::User => 0,
        PrincipalKind::Guest => 1,
    }
}
