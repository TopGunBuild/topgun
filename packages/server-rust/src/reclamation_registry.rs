//! Reclamation registry — the single authority over *what may be reclaimed*.
//!
//! A reclamation boundary is a promise made to every party that still needs the content below it.
//! Historically each consumer folded its own boundary out of whatever state it happened to hold,
//! which is how two consumers end up disagreeing about what is gone. This module replaces that
//! with a registration-and-min-reduction protocol: parties **register claims**, the registry
//! reduces them, and a consumer that wants to reclaim **consumes** the registry's boundary rather
//! than computing one of its own.
//!
//! # The two boundary values, and why conflating them is a bug
//!
//! There are **two** values here and they move differently:
//!
//! 1. The **ceiling proposal** ([`ReclamationBoundary::prune_ceiling`]) — recomputed from scratch
//!    on every query as the fleet MIN over live claims, less a fixed margin. It **MAY FALL**,
//!    because a reconnecting laggard rejoining the fold lowers the MIN, and that fall is how the
//!    laggard regains protection. It is not a ratchet and there is no first-claimant latch.
//! 2. The **executed watermark** ([`ReclamationBoundary::executed_watermark`]) — monotone,
//!    advanced by exactly one act (the completion of a sweep), restored once at the start from what
//!    an earlier process stored, and only ever with `max`, never assigned.
//!    It records what the registry believes has already been reclaimed, and it is the **only**
//!    boundary a claim is measured against for refusal.
//!
//! Monotonicity lives on the watermark, never on the proposal. A test or caller that asserts the
//! proposal never falls has asserted that the first claimant sets the fleet floor, which is the
//! defect this split exists to prevent.
//!
//! # Sweeps are token-shaped
//!
//! [`ReclamationBoundary::begin_sweep`] returns an [`Option<SweepToken>`]; a refused begin yields
//! nothing to end. That makes *"end a sweep you did not begin"* a **compile error** rather than a
//! runtime rule, and it is why the ceiling snapshot travels inside the token instead of sitting in
//! a single registry slot a second sweep could overwrite.
//!
//! # Scope
//!
//! Exactly one scope is admitted — see [`ClaimScope`], whose doc-contract states the limit and the
//! operational fence a future second scope must honour.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use metrics::{Counter, Gauge};
use tracing::warn;

use crate::tombstone_frontier::Epoch;

/// The identity of a party holding a reclamation claim.
///
/// This is the **server-authenticated identity** — the same shape and the same provenance as
/// [`crate::tombstone_frontier::ClientId`]. Keying claims off a client-asserted identity would let
/// a party forge or squat another party's claim and move the fleet boundary, so the authenticated
/// identity is the only admissible key.
pub type ClaimantId = String;

/// The scope a claim is registered under.
///
/// # Frozen limit (HARD)
///
/// **Multi-scope admission is NOT solved by this surface.** The enum admits exactly one variant,
/// so every quantifier in this module's contract collapses to [`ClaimScope::Global`]: there is no
/// cross-scope union, no cross-scope admission rule, and no scope-local/global mismatch. The enum
/// itself survives as the forward seam — every wired call passes `Global`, so the seam is
/// witnessed — but a second inhabitant may not be added without the cross-scope admission rule
/// that goes with it (a claim must then check the MAX executed watermark over every scope whose
/// min it joins).
///
/// # Operational fence for a future per-partition tracker (HARD)
///
/// *The `Global` registry does not consult any per-partition tracker. A future per-partition
/// tracker MUST fence the `Global` sweep — or the `Global` sweep may reclaim content a
/// per-partition claim needs.* This sentence is part of the contract, not commentary: without it
/// the deferred hazard does not defer, it **migrates**, reappearing as a silent cross-scope hole
/// the moment a second scope is added.
///
/// Per-partition claims, the partition variant and its identifier type, the cross-scope admission
/// rule, the lease/proposal model for long-running or distributed sweeps (with queued admissions),
/// and instance-binding of [`SweepToken`] are all deferred and owned by TODO-634. They become live
/// when a consumer exists to witness them; freezing them witness-less is the defect this deferral
/// avoids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ClaimScope {
    /// The whole fleet: one claim set, one MIN, one boundary.
    Global,
}

/// The verdict returned by [`ReclamationBoundary::register_claim`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimAdmission {
    /// The claim was **recorded**. The stored position is returned, which may be higher than the
    /// requested one because a claimant's own claim is monotone (a claimant never walks its own
    /// claim backwards).
    ///
    /// Recording is unconditional for every valid claim at or above the executed watermark —
    /// **regardless of where the claim sits relative to the current ceiling proposal or to any
    /// other claimant's position.** A claim below the proposal but above the watermark is the
    /// ordinary case of a laggard rejoining the fold: it is recorded, and it lowers the proposal.
    Honoured {
        /// The position now recorded for this claimant.
        claim: Epoch,
    },

    /// The claim was **refused** and **nothing was recorded**: it lies below content the registry
    /// has already recorded as reclaimed.
    ///
    /// # This is the designed resync-fence signal (HARD)
    ///
    /// It fires **only** when the claim is strictly below the executed watermark (or when the
    /// claim is `0`, which is not a valid position). Being *behind another claimant* is **NEVER**
    /// a refusal reason — no claim is ever refused, dropped or displaced for being behind, for
    /// arrival order, or for the ceiling proposal's current value.
    ///
    /// The caller **MUST NOT** treat the claimant as protected. The content it needs is, in the
    /// general case, physically gone, so no boundary movement can serve it and a resync is the
    /// only honest answer. The cursor-age fence and the forced resync that turn this signal into a
    /// protocol action are deferred and owned by TODO-634; a consumer today reports the condition
    /// and leaves the claimant on its existing conservative re-admission path.
    ///
    /// # `executed` is an upper bound, not a certificate
    ///
    /// A drain is not atomic: a reference whose storage drop fails is handed back for
    /// re-insertion, so an epoch below the watermark may be back in the index. The refusal is
    /// therefore an **over**-refusal in that case. The direction is deliberately the safe one —
    /// the watermark gates admission only and never licenses reclamation — so the cost of the gap
    /// is an unnecessary resync, never a resurrection.
    BelowExecuted {
        /// The refused position.
        claim: Epoch,
        /// The executed watermark the claim was measured against.
        executed: Epoch,
    },
}

/// Proof that the holder, and only the holder, has an in-flight sweep.
///
/// Issued **only** by [`ReclamationBoundary::begin_sweep`] and consumed **only** by
/// [`ReclamationBoundary::end_sweep`], both by value. It carries the ceiling snapshot taken at
/// sweep start, which is private to this module and cannot be read, forged or edited by a
/// consumer.
///
/// # Why this is a type and not a rule (HARD)
///
/// A refused `begin_sweep` yields nothing to end, so *"end a sweep you did not begin"* — clearing
/// another sweep's in-progress flag, or advancing the executed watermark from a snapshot you do
/// not own — **cannot be compiled**, let alone executed. And because the snapshot travels *in* the
/// token rather than in registry state, there is no single-slot snapshot field for a second sweep
/// to overwrite. The type is not [`Clone`], not [`Copy`] and is `#[must_use]`, so it cannot be
/// forged, duplicated or silently discarded. Type-level safety is the only kind that survives
/// being frozen for consumers this module cannot see.
///
/// # Two bounded facts a consumer needs
///
/// - **No [`Drop`] safety-net.** A `Drop` impl that cleared the in-progress flag would have to
///   borrow the registry (making the return type lifetime-bound in every consumer's signature),
///   and clearing the flag *without* advancing the watermark would silently convert a missed
///   `end_sweep` into a sweep whose reclamation is never fenced. A leaked token instead leaves the
///   sweep flagged in progress, which is **loud**: the in-progress gauge stays pinned at `1` on
///   `/metrics` while the completed-sweep counter stays flat, and every later `begin_sweep` is
///   refused.
/// - **No instance binding.** The token is not bound to the registry instance that issued it, so
///   with two registries a token could be handed to the wrong one. Exactly one registry exists
///   today; instance-binding is deferred and owned by TODO-634 alongside the shared-registry work.
#[must_use = "hand the token back to end_sweep, or the sweep stays flagged in progress \
              and every later begin_sweep is refused"]
#[derive(Debug)]
pub struct SweepToken {
    // Module-private on purpose: the snapshot is the sweep's licence, and a consumer that could
    // read or rebuild it could fence the watermark from a boundary it did not obtain under the
    // lock. Its only reader is `ReclamationRegistry::end_sweep`, and its only writer is
    // `begin_sweep`, both in this module.
    ceiling_snapshot: Epoch,
}

impl SweepToken {
    /// Mint a token over a ceiling snapshot taken under the registry lock.
    ///
    /// Module-private: minting outside the acquisition that took the snapshot would hand a
    /// consumer a licence the registry never granted, which is exactly what the token exists to
    /// make unrepresentable.
    fn new(ceiling_snapshot: Epoch) -> Self {
        Self { ceiling_snapshot }
    }

    /// The ceiling this sweep is licensed by: the proposal as it stood in the acquisition that
    /// admitted the sweep.
    ///
    /// A sweep MUST filter on THIS value and not on a fresh [`ReclamationBoundary::prune_ceiling`]
    /// query, for two reasons. First, a re-query is a different number the moment the sweep's
    /// bracket stops excluding admissions, and reclaiming above the snapshot the watermark is later
    /// fenced from is the fence-past-a-live-claim hazard the token exists to prevent. Second,
    /// `prune_ceiling` is an OBSERVING call — it counts the query and republishes the gauges — so
    /// re-querying it per epoch would inflate operator-visible counters with the sweep's own
    /// internal arithmetic.
    ///
    /// Reading the licence is safe where minting one is not: this hands back the number the
    /// registry already granted, and no number can be turned back into a token.
    #[must_use]
    pub fn ceiling(&self) -> Epoch {
        self.ceiling_snapshot
    }
}

/// The observability-only readout [`ReclamationBoundary::observe_claim_set`] returns.
///
/// # No `Serialize`/`Deserialize` derive, deliberately
///
/// It is never serialised — the same class as [`SweepToken`] / [`ClaimAdmission`]. The Rust
/// checklist's camelCase-on-serialize item targets serialised structs only; it does not apply
/// here.
///
/// `claims` holds values only — no [`ClaimantId`] — and is unordered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimSetObservation {
    /// The ceiling proposal, computed by the same [`RegistryState::prune_ceiling`] helper
    /// [`ReclamationBoundary::begin_sweep`] uses, inside the same lock acquisition that copies
    /// `claims`.
    pub ceiling: Epoch,
    /// The live claim positions, unordered, carrying no claimant identity.
    pub claims: Vec<Epoch>,
}

/// The reclamation boundary protocol: register claims, reduce them, bracket sweeps.
///
/// # Never a head, never a caller-supplied boundary (HARD)
///
/// An implementation takes a `boot_floor` at construction and **no method of this trait accepts a
/// current epoch, a head or a watermark as a BOUNDARY, in any form.** The registry derives the
/// executed watermark itself, from two inputs it can defend: its **own** sweep-start ceiling
/// snapshot, taken from live claims under the lock, and the highest epoch the consumer reports at
/// sweep end as an **observed fact**. That epoch is a **clamp input only** — it appears inside a
/// `min(…)` and can therefore only LOWER the derived value, never raise it — so a head cannot be
/// smuggled in through it. The one value from outside is the watermark an earlier process stored,
/// restored by [`ReclamationRegistry::restore_executed_watermark`], which refuses claims and
/// licenses nothing. A recovery high-water such as a rebuild's recovered epoch **MUST NOT** be used as
/// the floor: that would license reclamation up to nearly head after recovery, which is exactly the
/// hazard this clause forbids.
///
/// With an empty claim set the ceiling proposal equals the boot floor, and on a registry that has
/// neither swept nor restored a watermark the executed watermark equals the boot floor.
///
/// # Restart and durability semantics (HARD)
///
/// 1. **The registry keeps claims IN MEMORY ONLY,** constructed fresh at every registry construction,
///    so a restarted registry licenses nothing until a claim is registered or restored. A consumer
///    that stores its claims restores them in one step
///    ([`ReclamationRegistry::restore_claims`]), as the tombstone consumer does. The executed
///    watermark is in memory too, but the consumer keeps it in its store and restores it
///    ([`ReclamationRegistry::restore_executed_watermark`]) before the first claim.
/// 2. **The restored watermark MUST NOT go down across restarts**, or a claim below reclaimed
///    content is admitted. `boot_floor` is another matter: it is the ceiling with no live claim,
///    and stays `0`.
/// 3. **A claimant whose claim is not restored is unprotected after a restart,** and MUST
///    re-register before it needs the content; the resync fence is what catches it. The tombstone
///    consumer restores the claim of every device it has a row of, unless it finds more tombstones
///    than its lag limit allows: then it raises the watermark over all of them, and every absent
///    claimant is behind the fence.
/// 4. **A consumer that PERSISTS the executed watermark MUST make it durable strictly BEFORE the
///    first reclamation it covers.** Written after, a crash in between leaves it BEHIND reality,
///    which admits a claimant into a range whose content is physically gone. Ahead of reality is
///    the safe side: it costs a resync.
///
/// The tombstone consumer discharges all four (`TG-OR-010`).
///
/// # How a claim leaves the fold
///
/// A recorded live claim may be removed from the min-reduction by exactly two acts: an explicit
/// [`ReclamationBoundary::release_claim`], and — when it lands — a cursor-age retention fence with
/// its horizon quarantine, which is out of scope here and owned by TODO-634. **No claim is ever
/// displaced by arrival order, by another claimant's position, or by the ceiling proposal.** The
/// honest consequence of the retention fence being deferred: an abandoned laggard that is never
/// released pins the boundary indefinitely. That is the pre-existing behaviour of the fleet MIN
/// this boundary replaces, with the same explicit-release escape, so nothing new is exposed.
pub trait ReclamationBoundary: Send + Sync {
    /// Register (or raise) `claimant`'s claim at `claim` under `scope`.
    ///
    /// # Caller obligation: admissions and sweeps are MUTUALLY EXCLUSIVE (HARD)
    ///
    /// A consumer **MUST NOT** call this concurrently with a sweep it has begun. Every
    /// registration must either complete **before** [`Self::begin_sweep`] takes its ceiling
    /// snapshot — in which case the claim is IN that snapshot — or begin **after**
    /// [`Self::end_sweep`] has advanced the watermark — in which case it is measured against the
    /// NEW watermark. There is no third, in-between outcome, and therefore nothing to queue: the
    /// registry maintains **no pending-admission queue**, and a consumer that cannot serialise its
    /// own admissions against its own sweep needs the queued-admission model deferred to TODO-634.
    ///
    /// The tombstone consumer discharges this structurally and for free: it holds one frontier
    /// mutex across the entire drain, and every claim site takes that same mutex first, so a
    /// concurrent acknowledgement blocks for the sweep's duration and can never reach this method
    /// while a sweep is in progress. Blocking is the mechanism, and the consumer already pays for
    /// it.
    ///
    /// This obligation is **normative, not advisory**: the strong fence guarantee (the executed
    /// watermark never exceeds the minimum live claim, at all times rather than merely at a
    /// sweep-start snapshot) is conditioned on it. A consumer that admits a claim concurrently
    /// with its own running sweep can register below the snapshot's ceiling and then have
    /// `end_sweep` fence past it.
    ///
    /// [`Self::release_claim`] carries **no such obligation** and is safe during a sweep: a release
    /// can only RAISE the minimum, and the snapshot was already bounded by the pre-release minimum.
    ///
    /// # Admission rule
    ///
    /// 1. `claim == 0` is **not a valid claim** and is refused, recorded as a rejection. A `0`
    ///    claim would pin the ceiling proposal at `0` permanently while rendering
    ///    indistinguishably from *"no live claim"* on the minimum-claim gauge, whose `0` is the
    ///    no-claim sentinel precisely because this refusal makes `0` unrepresentable as a
    ///    recorded claim.
    /// 2. A claim strictly below the executed watermark records **nothing** and returns
    ///    [`ClaimAdmission::BelowExecuted`].
    /// 3. Otherwise the claim is stored as `max(existing, claim)` — monotone per claimant — and
    ///    returns [`ClaimAdmission::Honoured`], **regardless** of where it sits relative to the
    ///    ceiling proposal or to any other claimant.
    fn register_claim(
        &self,
        claimant: &ClaimantId,
        scope: ClaimScope,
        claim: Epoch,
    ) -> ClaimAdmission;

    /// Remove `claimant`'s claim under `scope` from the min-reduction.
    ///
    /// Safe to call during a sweep: a release can only RAISE the minimum, so it cannot invalidate
    /// a snapshot already taken from the pre-release claim set.
    fn release_claim(&self, claimant: &ClaimantId, scope: ClaimScope);

    /// Begin a sweep, taking the ceiling snapshot the sweep is licensed to reclaim below.
    ///
    /// # Contract (HARD)
    ///
    /// - The in-progress check, the ceiling snapshot and the setting of the in-progress flag
    ///   happen in **ONE** lock acquisition. A flag checked or set outside the acquisition that
    ///   produced the snapshot is a TOCTOU window in which two calls both return `Some` and each
    ///   fences the watermark from its own snapshot. The flag is registry **state**, not a calling
    ///   convention.
    /// - A second concurrent sweep is **REFUSED**, not serialised: this returns `None` while a
    ///   sweep is in progress. The choice is not left to the implementer.
    /// - A `None` return means the caller **does not run a pass** — it holds no token, so it must
    ///   not call [`Self::end_sweep`], and under the token's type it cannot.
    fn begin_sweep(&self) -> Option<SweepToken>;

    /// End the sweep `token` licensed, reporting the highest epoch the pass took.
    ///
    /// # Contract (HARD)
    ///
    /// - This **CONSUMES** the token, by value.
    /// - `highest_taken` is the highest epoch the pass took, `0` when it took none, and **NEVER** a
    ///   chosen boundary. The caller reports a fact; it proposes no number.
    /// - It is **not** the durability watermark the pass filtered on. That watermark says what the
    ///   pass could have taken; fencing on it would shut claimants out of a range from which
    ///   nothing was reclaimed — a false fence: safe, but it forces resyncs nobody needs.
    /// - The registry derives `max(executed, min(token_snapshot, highest_taken + 1))` **itself**: a
    ///   claim at `v` is safe iff `v > highest_taken`. The clamp to the snapshot keeps a consumer
    ///   that reports wrongly from fencing past a live claim.
    /// - The advance is `max`, **never an assignment**. An assignment would drive the watermark
    ///   BACKWARDS whenever a later sweep runs against an empty claim set (where the snapshot falls
    ///   to the boot floor) and re-admit claims into an already-reclaimed range. That is a
    ///   resurrection bug, not a style preference.
    /// - The recorded value is an **UPPER BOUND** on what was reclaimed, never a certificate: a
    ///   reference whose storage drop failed is handed back for re-insertion, so an epoch below the
    ///   boundary may be back in the index. The direction is safe — the watermark gates admission
    ///   only and never licenses reclamation — so the cost is an unnecessary resync.
    /// - There is deliberately **no success/failure discriminant**. Under the clause above, a
    ///   partial-drop failure still leaves content gone, so it takes the **same** conservative
    ///   advance a clean pass does; a discriminant would be a frozen surface no wired path could
    ///   discriminate on.
    /// - It **MUST** run on every path out of a pass that holds a token, including the
    ///   error/partial-drop path, so the sweep cannot be left flagged in progress. A pass that
    ///   never began a sweep, and a pass whose `begin_sweep` returned `None`, hold no token and
    ///   have nothing to unwind.
    fn end_sweep(&self, token: SweepToken, highest_taken: Epoch);

    /// The minimum over live claims under `scope`, or `None` when no claim is recorded.
    ///
    /// # Observability ONLY — MUST NOT gate reclamation (HARD)
    ///
    /// This exists for metrics and diagnostics. Reclamation is licensed by
    /// [`Self::prune_ceiling`] and by nothing else. Folding a boundary out of this value at a call
    /// site is the same subset-MIN hazard the frontier's own ranking split already forbids: a
    /// consumer that computes its own boundary is a second authority, which is precisely what this
    /// registry exists to remove.
    fn min_live_claim(&self, scope: ClaimScope) -> Option<Epoch>;

    /// The ceiling **proposal** under `scope`: `min_live_claim - margin`, or the boot floor when no
    /// claim is live.
    ///
    /// # The single authoritative boundary accessor (HARD)
    ///
    /// This is the **only** accessor whose return value a consumer may reclaim strictly below. Any
    /// sweep **consumes** it — through [`Self::begin_sweep`]'s token for a bracketed pass — rather
    /// than computing its own boundary from claims, cursors or watermarks it happens to hold.
    ///
    /// # It MAY FALL
    ///
    /// The value is recomputed from scratch on every query as the fleet MIN, never latched from
    /// the first claimant. A newly registering laggard LOWERS the minimum and is recorded, so the
    /// proposal falls with it — that fall is correct behaviour and is how the laggard regains
    /// protection. **A caller that caches this as a ratchet has reintroduced the first-claimant
    /// latch this design forbids.** Monotonicity is carried by
    /// [`Self::executed_watermark`] instead.
    ///
    /// # It publishes metrics and mutates no boundary state
    ///
    /// A query updates the ceiling, minimum-claim and live-claim gauges and increments the query
    /// counters. It changes no boundary value whatsoever: there is no high-water of past proposals
    /// to retain, because a retained stale proposal is exactly what could later license a
    /// watermark above the current minimum.
    fn prune_ceiling(&self, scope: ClaimScope) -> Epoch;

    /// The executed watermark under `scope` — the monotone boundary, advanced only by a completed
    /// sweep (or the restore at the start) and only with `max`.
    ///
    /// This is the value a claim is measured against for refusal, and it is an **upper bound** on
    /// what has been reclaimed rather than a certificate of it.
    fn executed_watermark(&self, scope: ClaimScope) -> Epoch;

    /// The number of live claims recorded under `scope`.
    fn live_claims(&self, scope: ClaimScope) -> usize;

    /// The effective margin, in epochs, subtracted from the minimum live claim to form the ceiling
    /// proposal.
    ///
    /// Resolved **once** at construction, never per query, so the parse and the arithmetic cannot
    /// observe different answers.
    fn margin_epochs(&self) -> u64;

    /// A scrape-time readout of the live claim set under `scope`.
    ///
    /// # Observability ONLY — MUST NOT gate reclamation (HARD, the same clause as
    /// [`Self::min_live_claim`])
    ///
    /// It moves **no** gauge and increments **no** counter. `ceiling` is computed by the same
    /// [`RegistryState::prune_ceiling`] helper [`Self::begin_sweep`] uses, inside the **same** lock
    /// acquisition that copies `claims`.
    fn observe_claim_set(&self, scope: ClaimScope) -> ClaimSetObservation;
}

/// Default reclamation margin, in **epochs**, subtracted from the minimum live claim to form the
/// ceiling proposal. Overridden by `TOPGUN_RECLAMATION_MARGIN_EPOCHS`.
///
/// # What this knob is: the assumed claim-channel trust level
///
/// Its honest name is the **assumed claim-channel trust level**. It hedges exactly one hazard — a
/// client that reports progress it has not made, an **over-reported claim** — and nothing else.
///
/// - It is **not a durability mechanism.** Durability belongs to the WAL fsync policy and to the
///   write-behind drain. A margin subtracted from a claim moves a reclamation boundary; it persists
///   nothing.
/// - It is **not the fix for min-pinning.** An abandoned laggard that is never released pins the
///   boundary regardless of the margin — see *How a claim leaves the fold* on
///   [`ReclamationBoundary`]. The fix is the cursor-age retention fence, which is deferred and owned
///   by TODO-634.
///
/// Code reaching for this knob to solve durability or min-pinning has mis-diagnosed its problem.
///
/// # The unit is EPOCHS, and epochs do not convert to wall clock
///
/// The hazard is epoch-denominated: an over-reported claim is wrong by some number of **epochs**.
/// The retention SLA hedges a different hazard — *how long a device may be offline* — so its unit is
/// **wall-clock days**. Neither quantity derives from the other without a churn rate, so these are
/// two parameters and not one. They are tabulated together, with the clock-skew tolerance, in
/// `packages/server-rust/docs/RECOVERY_ENVELOPE.md`, which exists so the three cannot drift apart.
///
/// # Why the hedge is NARROW
///
/// A claim cannot exceed what the claimant's connection was actually delivered:
/// `tombstone_frontier_impl.rs:428` bounds every ACK by
/// `claimed.min(delivered).min(current_max_epoch)`. Over-reporting is therefore already capped by
/// the server's own delivery record, and this margin covers only the residue — a claim
/// over-reported *within* the delivered range.
///
/// # Why the default is `0`
///
/// `0` is a valid value meaning *no margin*, and it is the default deliberately: at margin `0` the
/// ceiling is arithmetically the same fleet MIN the pre-registry fold already computed, so
/// introducing the registry moves the **authority** over the boundary without moving the boundary
/// itself. Read as policy, `0` asserts *the claim channel is trusted not to over-report* — a choice
/// with a stated rationale, not an unexamined default. The knob's cost is continuous (every epoch of
/// margin is retention nobody asked for, on every sweep, forever) while its benefit is contingent
/// (it pays only if the channel actually lies), which is why the burden of proof sits on moving it
/// up rather than on leaving it where it is. Choosing a non-zero value on evidence is deferred and
/// owned by TODO-634; it is a behavioural change, never a keyboard adjustment.
pub const DEFAULT_RECLAMATION_MARGIN_EPOCHS: u64 = 0;

/// Environment variable carrying the operator-chosen reclamation margin, in epochs.
///
/// Operator-facing restatement of [`DEFAULT_RECLAMATION_MARGIN_EPOCHS`]'s contract, because this is
/// the name an operator types and therefore the doc they are most likely to reach for:
///
/// - **Over-reported claims only.** Not a durability mechanism — that is the WAL fsync policy and
///   the write-behind drain — and not the fix for min-pinning, which is the deferred cursor-age
///   retention fence owned by TODO-634.
/// - **The unit is EPOCHS,** never wall-clock time. The retention SLA is denominated in days, and
///   neither converts to the other without a churn rate; both are tabulated in
///   `packages/server-rust/docs/RECOVERY_ENVELOPE.md`.
/// - **The hedge is narrow,** because `tombstone_frontier_impl.rs:428` already clamps every claim to
///   the highest epoch that connection was delivered.
const ENV_RECLAMATION_MARGIN_EPOCHS: &str = "TOPGUN_RECLAMATION_MARGIN_EPOCHS";

/// Resolve the effective margin from the environment, **once**, at registry construction.
///
/// Never per query: a per-query read would let the parse and the ceiling arithmetic observe
/// different answers within one pass, so the boundary a sweep snapshotted and the boundary its
/// `end_sweep` fenced from could disagree for no reason a consumer could see.
///
/// An absent variable takes the default silently. Anything else is routed through
/// [`parse_margin_epochs`], which never panics — this runs inside every `TombstoneFrontier`
/// construction, including every test's, so aborting over a typo in one variable would take down
/// far more than the knob it describes.
fn resolve_margin_epochs() -> u64 {
    match std::env::var(ENV_RECLAMATION_MARGIN_EPOCHS) {
        Ok(raw) => parse_margin_epochs(&raw),
        Err(_) => DEFAULT_RECLAMATION_MARGIN_EPOCHS,
    }
}

/// Parse one raw margin value, falling back to the default **loudly**.
///
/// A silent fallback would leave an operator who set a value believing it took effect, so an
/// unparseable value warns with the rejected text rather than disappearing.
///
/// `0` is VALID here and means *no margin* — it is this increment's default. That is the one
/// place this parse deliberately differs from `TOPGUN_EPOCH_WIDTH`'s, which rejects `0` because a
/// zero-width epoch is meaningless; a zero-width margin is merely the absence of slack.
fn parse_margin_epochs(raw: &str) -> u64 {
    if let Ok(margin) = raw.trim().parse::<u64>() {
        return margin;
    }

    warn!(
        rejected_value = %raw,
        default = DEFAULT_RECLAMATION_MARGIN_EPOCHS,
        "invalid TOPGUN_RECLAMATION_MARGIN_EPOCHS (expected a non-negative integer); \
         using the default"
    );
    DEFAULT_RECLAMATION_MARGIN_EPOCHS
}

/// Gauge: the last ceiling **proposal** published by [`ReclamationBoundary::prune_ceiling`]. MAY
/// FALL — it is not a ratchet.
pub const METRIC_RECLAMATION_PRUNE_CEILING: &str = "topgun_reclamation_prune_ceiling";

/// Gauge: the executed watermark. Monotone.
pub const METRIC_RECLAMATION_EXECUTED_WATERMARK: &str = "topgun_reclamation_executed_watermark";

/// Gauge: the minimum over live claims.
///
/// `0` means *"no live claim"*, and the sentinel is unambiguous because a `0` claim is refused at
/// the admission surface — a `0` is never a recorded claim, so it cannot collide with a real
/// position.
pub const METRIC_RECLAMATION_MIN_LIVE_CLAIM: &str = "topgun_reclamation_min_live_claim";

/// Gauge: the number of live claims.
pub const METRIC_RECLAMATION_LIVE_CLAIMS: &str = "topgun_reclamation_live_claims";

/// Gauge: the effective margin, in epochs.
pub const METRIC_RECLAMATION_MARGIN_EPOCHS: &str = "topgun_reclamation_margin_epochs";

/// Counter: claims recorded.
pub const METRIC_RECLAMATION_CLAIMS_REGISTERED_TOTAL: &str =
    "topgun_reclamation_claims_registered_total";

/// Counter: claims released.
pub const METRIC_RECLAMATION_CLAIMS_RELEASED_TOTAL: &str =
    "topgun_reclamation_claims_released_total";

/// Counter: claims refused for lying below already-reclaimed content (the skip counter).
///
/// Named for the executed watermark rather than the ceiling because a below-**ceiling** claim is
/// recorded, not refused — a ceiling-named counter would describe a refusal that does not exist.
pub const METRIC_RECLAMATION_CLAIMS_REJECTED_BELOW_EXECUTED_TOTAL: &str =
    "topgun_reclamation_claims_rejected_below_executed_total";

/// Counter: [`ReclamationBoundary::prune_ceiling`] calls.
pub const METRIC_RECLAMATION_CEILING_QUERIES_TOTAL: &str =
    "topgun_reclamation_ceiling_queries_total";

/// Counter: ceiling queries where a live claim, rather than the boot floor, determined the
/// proposal.
pub const METRIC_RECLAMATION_CEILING_PINNED_QUERIES_TOTAL: &str =
    "topgun_reclamation_ceiling_pinned_queries_total";

/// Counter: total epochs the executed watermark has advanced.
pub const METRIC_RECLAMATION_EXECUTED_EPOCHS_ADVANCED_TOTAL: &str =
    "topgun_reclamation_executed_epochs_advanced_total";

/// Counter: completed sweeps — [`ReclamationBoundary::end_sweep`] calls.
///
/// A sweep whose [`ReclamationBoundary::begin_sweep`] returned `None` never runs and never counts
/// here; a stuck sweep is visible on the in-progress gauge rather than as a missing count.
pub const METRIC_RECLAMATION_SWEEPS_TOTAL: &str = "topgun_reclamation_sweeps_total";

/// Gauge: `1` while a sweep is running, `0` otherwise.
///
/// This is the loud signal for a leaked [`SweepToken`] — pinned at `1` with
/// [`METRIC_RECLAMATION_SWEEPS_TOTAL`] flat.
pub const METRIC_RECLAMATION_SWEEP_IN_PROGRESS: &str = "topgun_reclamation_sweep_in_progress";

/// Resolve a counter handle and touch it, so the series is registered before any observation.
fn touched_counter(name: &'static str) -> Counter {
    let handle = metrics::counter!(name);
    // An `increment(0)` is what puts the series in the exporter's registry; merely resolving the
    // handle does not. Without it the series is absent until its first real observation, and a
    // downstream sampler cannot tell an absent series from a stalled one.
    handle.increment(0);
    handle
}

/// Resolve a gauge handle and touch it, so the series is registered before any observation.
fn touched_gauge(name: &'static str) -> Gauge {
    let handle = metrics::gauge!(name);
    handle.set(0.0);
    handle
}

/// One cached handle per pinned registry series — six gauges and seven counters, **thirteen**.
///
/// Handles are resolved once, at registry construction, and never re-resolved: a `counter!` /
/// `gauge!` macro invocation at an emit site performs a registry lookup by name, and the ceiling
/// query sits on the prune path.
///
/// Every field is emitted through its pinned name constant. A string literal at an emit site is a
/// defect: binding the emitter to the constant is what makes the compiler, rather than a document
/// review, the thing that stops an emitted name drifting from the pinned one.
///
/// # Construction-order precondition (depended on, not established here)
///
/// A handle resolved **before** a recorder is installed binds to a no-op for that handle's whole
/// lifetime — it never re-resolves. Caching at construction is therefore only sound if the
/// recorder is installed first, at every production site and in every test that renders.
///
/// Registration is eager rather than lazy-on-first-use, so every pinned series exists in the
/// FIRST scrape and *"has not moved"* is never confusable with *"does not exist"*.
struct RegistryMetrics {
    prune_ceiling: Gauge,
    executed_watermark: Gauge,
    min_live_claim: Gauge,
    live_claims: Gauge,
    margin_epochs: Gauge,
    sweep_in_progress: Gauge,
    claims_registered: Counter,
    claims_released: Counter,
    claims_rejected_below_executed: Counter,
    ceiling_queries: Counter,
    ceiling_pinned_queries: Counter,
    executed_epochs_advanced: Counter,
    sweeps: Counter,
}

impl RegistryMetrics {
    /// Resolve and touch all thirteen series, then publish the effective margin.
    ///
    /// The margin is published here and nowhere else: it is fixed for the registry's lifetime, so
    /// a re-publish on any later path could only ever restate the same number.
    #[allow(clippy::cast_precision_loss)]
    fn new(margin_epochs: u64) -> Self {
        let metrics = Self {
            prune_ceiling: touched_gauge(METRIC_RECLAMATION_PRUNE_CEILING),
            executed_watermark: touched_gauge(METRIC_RECLAMATION_EXECUTED_WATERMARK),
            min_live_claim: touched_gauge(METRIC_RECLAMATION_MIN_LIVE_CLAIM),
            live_claims: touched_gauge(METRIC_RECLAMATION_LIVE_CLAIMS),
            margin_epochs: touched_gauge(METRIC_RECLAMATION_MARGIN_EPOCHS),
            sweep_in_progress: touched_gauge(METRIC_RECLAMATION_SWEEP_IN_PROGRESS),

            claims_registered: touched_counter(METRIC_RECLAMATION_CLAIMS_REGISTERED_TOTAL),
            claims_released: touched_counter(METRIC_RECLAMATION_CLAIMS_RELEASED_TOTAL),
            claims_rejected_below_executed: touched_counter(
                METRIC_RECLAMATION_CLAIMS_REJECTED_BELOW_EXECUTED_TOTAL,
            ),
            ceiling_queries: touched_counter(METRIC_RECLAMATION_CEILING_QUERIES_TOTAL),
            ceiling_pinned_queries: touched_counter(
                METRIC_RECLAMATION_CEILING_PINNED_QUERIES_TOTAL,
            ),
            executed_epochs_advanced: touched_counter(
                METRIC_RECLAMATION_EXECUTED_EPOCHS_ADVANCED_TOTAL,
            ),
            sweeps: touched_counter(METRIC_RECLAMATION_SWEEPS_TOTAL),
        };
        metrics.margin_epochs.set(margin_epochs as f64);
        metrics
    }
}

/// The registry's whole mutable state, behind one leaf mutex.
///
/// What this struct **does not** carry is as load-bearing as what it does:
///
/// - **no ceiling latch and no high-water of past proposals** — the ceiling is recomputed from
///   the claim set on every query, so there is no retained stale proposal that could later license
///   a watermark above the current minimum;
/// - **no `ceiling_snapshot` slot** — a sweep's snapshot travels inside its [`SweepToken`], so
///   there is no single field a second sweep could overwrite;
/// - **no pending-admission queue** — sweep/admission exclusion is a caller obligation, and a
///   queue no caller can enter would be a surface with no user.
struct RegistryState {
    /// Live claims, keyed by claimant and scope. Absence is *"no claim"*; a recorded value is
    /// always `>= 1`, because a `0` claim is refused at admission.
    claims: HashMap<(ClaimantId, ClaimScope), Epoch>,
    /// The monotone executed watermark per scope. A missing entry reads as the boot floor.
    executed: HashMap<ClaimScope, Epoch>,
    /// The floor the registry starts from, for both the empty-claim-set ceiling and the
    /// never-swept watermark.
    boot_floor: Epoch,
    /// Resolved once at construction, never per query, so the resolution and the arithmetic
    /// cannot observe different answers.
    margin_epochs: u64,
    /// `true` between a granted `begin_sweep` and its `end_sweep`. The single-sweep guard, and
    /// the value behind the in-progress gauge — registry state, not a calling convention.
    sweep_in_progress: bool,
    /// The minimum the gauge shows. For the gauge only: every ceiling is folded anew. It lets a
    /// claim be counted without a fold, unless it is the lowest one and goes up.
    shown_min: Option<Epoch>,
    /// How often the claims were folded for their minimum.
    #[cfg(test)]
    folds: std::cell::Cell<u64>,
}

impl RegistryState {
    /// The fleet MIN over live claims under `scope`, or `None` when none is recorded.
    ///
    /// Folded from scratch over the claim set on every call. Caching or clamping the result
    /// against a previous one would reintroduce the first-claimant latch the two-phase split
    /// exists to prevent.
    fn min_live_claim(&self, scope: ClaimScope) -> Option<Epoch> {
        #[cfg(test)]
        self.folds.set(self.folds.get() + 1);
        self.claims
            .iter()
            .filter(|((_, claim_scope), _)| *claim_scope == scope)
            .map(|(_, claim)| *claim)
            .min()
    }

    /// The ceiling proposal under `scope`, recomputed from the current claim set.
    ///
    /// Saturating, so a margin wider than the minimum claim floors the proposal at `0` rather
    /// than wrapping into a boundary near `u64::MAX`.
    fn prune_ceiling(&self, scope: ClaimScope) -> Epoch {
        match self.min_live_claim(scope) {
            Some(min) => min.saturating_sub(self.margin_epochs),
            None => self.boot_floor,
        }
    }

    /// The executed watermark under `scope`; the boot floor on a registry that has never swept.
    fn executed_watermark(&self, scope: ClaimScope) -> Epoch {
        self.executed
            .get(&scope)
            .copied()
            .unwrap_or(self.boot_floor)
    }

    /// The number of live claims recorded under `scope`.
    fn live_claims(&self, scope: ClaimScope) -> usize {
        self.claims
            .keys()
            .filter(|(_, claim_scope)| *claim_scope == scope)
            .count()
    }
}

/// The in-memory [`ReclamationBoundary`] implementation: one leaf mutex over [`RegistryState`].
///
/// # Locking
///
/// The mutex is a **leaf**: the registry acquires no other lock and never calls back into a
/// consumer. A sweep holds it at exactly two points — `begin_sweep` (check, snapshot and flag in
/// one acquisition) and `end_sweep` (advance and clear) — and never for the pass's duration, so a
/// long pass cannot block an unrelated ceiling query behind it.
///
/// # Metrics
///
/// The metric handles live beside the mutex rather than inside the state, because they are
/// immutable after construction and therefore need no lock of their own. That siting is
/// load-bearing: an emit from inside a critical section stays a plain atomic increment, and a
/// helper that publishes a gauge takes the already-held guard by reference instead of re-entering
/// a non-reentrant `std::sync::Mutex`.
pub struct ReclamationRegistry {
    state: Mutex<RegistryState>,
    metrics: RegistryMetrics,
}

impl ReclamationRegistry {
    /// Build a registry over `boot_floor`, resolving the margin from the environment.
    ///
    /// `TOPGUN_RECLAMATION_MARGIN_EPOCHS` is read **once**, here, and never re-read per query; an
    /// unparseable value warns and takes the default rather than panicking. The effective value is
    /// then published as a gauge, so it is confirmable on a `/metrics` scrape rather than only on
    /// a boot line.
    ///
    /// Claims and the executed watermark are fresh at every construction. A consumer that kept the
    /// watermark restores it with [`Self::restore_executed_watermark`]; `boot_floor` is not the
    /// place for it, because the floor is also the ceiling with no live claim.
    #[must_use]
    pub fn new(boot_floor: Epoch) -> Self {
        Self::with_margin(boot_floor, resolve_margin_epochs())
    }

    /// Build a registry over `boot_floor` with an explicitly resolved `margin_epochs`.
    ///
    /// For callers that resolve the margin themselves (and for tests that need a deterministic
    /// one). Same once-at-construction rule as [`Self::new`]: the value is stored, never re-read.
    ///
    /// All thirteen metric series are resolved and touched here, so the first scrape after
    /// construction renders every one of them at zero. A caller that constructs a registry before
    /// installing its recorder gets thirteen no-op handles for the process's lifetime.
    #[must_use]
    pub fn with_margin(boot_floor: Epoch, margin_epochs: u64) -> Self {
        Self {
            state: Mutex::new(RegistryState {
                claims: HashMap::new(),
                executed: HashMap::new(),
                boot_floor,
                margin_epochs,
                sweep_in_progress: false,
                shown_min: None,
                #[cfg(test)]
                folds: std::cell::Cell::new(0),
            }),
            metrics: RegistryMetrics::new(margin_epochs),
        }
    }

    /// For tests that build the registry through a frontier, which takes the margin from the
    /// environment.
    #[cfg(test)]
    pub(crate) fn set_margin_epochs(&self, margin_epochs: u64) {
        self.lock().margin_epochs = margin_epochs;
    }

    /// Restore the executed watermark an earlier process stored. `max`, like every advance, so a
    /// call never lowers it.
    ///
    /// It only refuses claims: the ceiling, and with it what a sweep may take, does not move. To be
    /// called before the first claim is registered — a live claim below the restored value would
    /// stay in the fold unprotected.
    #[allow(clippy::cast_precision_loss)]
    pub fn restore_executed_watermark(&self, watermark: Epoch) {
        let mut state = self.lock();
        let restored = state.executed_watermark(ClaimScope::Global).max(watermark);
        state.executed.insert(ClaimScope::Global, restored);
        drop(state);
        self.metrics.executed_watermark.set(restored as f64);
    }

    /// Record the claims an earlier process stored, in one step, so the gauges are computed once.
    ///
    /// To be called after [`Self::restore_executed_watermark`]. A claim below the watermark, or a
    /// `0`, gives nothing: what its holder needs may be gone.
    pub fn restore_claims(&self, claims: impl IntoIterator<Item = (ClaimantId, Epoch)>) {
        let mut state = self.lock();
        let executed = state.executed_watermark(ClaimScope::Global).max(1);
        let before = state.claims.len();
        state.claims.extend(
            claims
                .into_iter()
                .filter(|(_, claim)| *claim >= executed)
                .map(|(claimant, claim)| ((claimant, ClaimScope::Global), claim)),
        );
        let restored = u64::try_from(state.claims.len() - before).unwrap_or(u64::MAX);
        self.metrics.claims_registered.increment(restored);
        self.publish_claim_gauges(&mut state, ClaimScope::Global);
    }

    /// `claimant`'s live claim, if it has one.
    #[must_use]
    pub fn claim(&self, claimant: &ClaimantId) -> Option<Epoch> {
        self.lock()
            .claims
            .get(&(claimant.clone(), ClaimScope::Global))
            .copied()
    }

    /// Set `claimant`'s claim to `claim`, also where it held a higher one; refused, and nothing
    /// changed, like a registration.
    ///
    /// For a claim that stood in for a position the claimant had not reported yet and now reports.
    pub fn replace_claim(&self, claimant: &ClaimantId, claim: Epoch) -> ClaimAdmission {
        self.admit(claimant, ClaimScope::Global, claim, |_, new| new)
    }

    /// Release every claim below `floor` and return the claimants.
    #[must_use]
    pub fn release_claims_below(&self, floor: Epoch) -> Vec<ClaimantId> {
        let mut state = self.lock();
        let released: Vec<ClaimantId> = state
            .claims
            .iter()
            .filter(|(_, claim)| **claim < floor)
            .map(|((claimant, _), _)| claimant.clone())
            .collect();
        if !released.is_empty() {
            for claimant in &released {
                state.claims.remove(&(claimant.clone(), ClaimScope::Global));
            }
            let count = u64::try_from(released.len()).unwrap_or(u64::MAX);
            self.metrics.claims_released.increment(count);
            self.publish_claim_gauges(&mut state, ClaimScope::Global);
        }
        released
    }

    /// The admission rule of [`ReclamationBoundary::register_claim`]; `merge` decides what a
    /// claimant that already holds a claim (first argument) gets.
    fn admit(
        &self,
        claimant: &ClaimantId,
        scope: ClaimScope,
        claim: Epoch,
        merge: fn(Epoch, Epoch) -> Epoch,
    ) -> ClaimAdmission {
        let mut state = self.lock();

        // An admission that lands while this registry's own sweep is in flight can record a claim
        // below that sweep's ceiling snapshot, which `end_sweep` would then fence past — so the
        // consumer must serialise the two, and this catches a consumer that does not. It is a
        // `debug_assert` on purpose: the exclusion is a caller obligation rather than an
        // invariant the registry can enforce, and aborting a release binary over a caller's
        // scheduling would be a worse failure than the over-refusal the breach can cause.
        debug_assert!(
            !state.sweep_in_progress,
            "register_claim ran concurrently with a sweep: admissions and sweeps are mutually \
             exclusive, and the caller must serialise them"
        );

        // A 0 claim would pin the ceiling proposal at 0 for good while reading exactly like
        // "no live claim" on the minimum-claim gauge, whose 0 is the no-claim sentinel.
        if claim == 0 {
            // Both refusal exits bump the same skip counter. Counting only the watermark exit
            // would under-report the zero guard, and the two are indistinguishable to an operator
            // reading the returned `BelowExecuted` anyway.
            self.metrics.claims_rejected_below_executed.increment(1);
            return ClaimAdmission::BelowExecuted {
                claim,
                executed: state.executed_watermark(scope),
            };
        }

        let executed = state.executed_watermark(scope);
        if claim < executed {
            self.metrics.claims_rejected_below_executed.increment(1);
            return ClaimAdmission::BelowExecuted { claim, executed };
        }

        // Unconditional above the watermark: where the claim sits relative to the ceiling proposal
        // or to any other claimant is not an admission input.
        self.metrics.claims_registered.increment(1);
        let key = (claimant.clone(), scope);
        let held = state.claims.get(&key).copied();
        let stored = held.map_or(claim, |held| merge(held, claim));
        state.claims.insert(key, stored);
        if held.is_some_and(|held| held < stored && state.shown_min == Some(held)) {
            // The lowest claim went up, so the minimum may be any other one now.
            self.publish_claim_gauges(&mut state, scope);
        } else {
            // Every device that adds or confirms registers here under the frontier's lock, and the
            // claims are as many as the devices: one that can only lower the minimum, or was above
            // it, is counted, not folded over.
            let min = state.shown_min.map_or(stored, |min| min.min(stored));
            self.show_claim_gauges(&mut state, Some(min));
        }

        ClaimAdmission::Honoured { claim: stored }
    }

    /// Acquire the state lock, recovering from poisoning rather than propagating a panic.
    ///
    /// The state is a plain claim map with no partially-applied invariant, so a guard recovered
    /// from a panicking holder is usable; taking the server down over it would turn a bounded
    /// failure into an outage.
    fn lock(&self) -> MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(|poison: PoisonError<_>| {
            warn!("recovered a poisoned reclamation-registry mutex (a prior holder panicked)");
            poison.into_inner()
        })
    }

    /// Publish the claim-set gauges from an ALREADY-HELD guard.
    ///
    /// Takes the state by reference rather than re-locking. Re-entering the registry mutex from
    /// inside a critical section would self-deadlock on a non-reentrant `std::sync::Mutex`, and
    /// re-reading it after releasing the guard would publish a claim set that a concurrent writer
    /// may already have moved past the one the caller acted on.
    fn publish_claim_gauges(&self, state: &mut RegistryState, scope: ClaimScope) {
        let min = state.min_live_claim(scope);
        self.show_claim_gauges(state, min);
    }

    /// Show `min` and the number of claims. The number is the size of the map, because every claim
    /// is under the one scope there is.
    #[allow(clippy::cast_precision_loss)]
    fn show_claim_gauges(&self, state: &mut RegistryState, min: Option<Epoch>) {
        state.shown_min = min;
        // The `0` published for an empty claim set is the no-claim sentinel, and it is unambiguous
        // only because a `0` claim is refused at admission — no recorded claim can collide with
        // it.
        self.metrics
            .min_live_claim
            .set(min.map_or(0.0, |min| min as f64));
        self.metrics.live_claims.set(state.claims.len() as f64);
    }
}

impl ReclamationBoundary for ReclamationRegistry {
    fn register_claim(
        &self,
        claimant: &ClaimantId,
        scope: ClaimScope,
        claim: Epoch,
    ) -> ClaimAdmission {
        self.admit(claimant, scope, claim, Epoch::max)
    }

    fn release_claim(&self, claimant: &ClaimantId, scope: ClaimScope) {
        let mut state = self.lock();
        let removed = state.claims.remove(&(claimant.clone(), scope)).is_some();

        // Counted only when a live claim actually left the fold. Releasing a claimant that never
        // held one is the frontier's ordinary `forget_client` for a device that never claimed, and
        // counting it would report claim churn that never happened.
        if removed {
            self.metrics.claims_released.increment(1);
        }
        self.publish_claim_gauges(&mut state, scope);
    }

    fn begin_sweep(&self) -> Option<SweepToken> {
        // ONE acquisition covers the flag check, the snapshot and the flag set. Splitting them
        // across two acquisitions opens a window in which two callers both observe the flag clear
        // and both receive a token, and each then fences the watermark from its own snapshot.
        let mut state = self.lock();

        if state.sweep_in_progress {
            return None;
        }

        // The inherent helper, NOT the trait method: the trait method takes the lock, and calling
        // it from inside this critical section would self-deadlock.
        let ceiling_snapshot = state.prune_ceiling(ClaimScope::Global);
        state.sweep_in_progress = true;

        // Set on the granted path only. A refused `begin_sweep` starts no sweep, so moving the
        // gauge there would report a second sweep running that never began — and the gauge would
        // then be pinned at `1` by the very call the guard turned away.
        //
        // Deliberately does NOT move the ceiling gauge or bump the ceiling-query counters: both
        // are pinned to `prune_ceiling` CALLS, and folding this internal snapshot into them would
        // make an operator's query rate report sweeps as consumer queries. The snapshot is still
        // observable — it is what `end_sweep` advances the executed watermark from.
        self.metrics.sweep_in_progress.set(1.0);

        Some(SweepToken::new(ceiling_snapshot))
    }

    #[allow(clippy::cast_precision_loss)]
    fn end_sweep(&self, token: SweepToken, highest_taken: Epoch) {
        let mut state = self.lock();

        // Deriving the bare ceiling when the pass took less than it was licensed to would fence
        // claimants against content that still physically exists.
        let candidate = token.ceiling_snapshot.min(highest_taken.saturating_add(1));

        let boot_floor = state.boot_floor;
        let executed = state
            .executed
            .entry(ClaimScope::Global)
            .or_insert(boot_floor);
        // `max`, never assignment: a later sweep over an empty claim set snapshots the boot floor,
        // and assigning that would drag the watermark backwards and re-admit claims into an
        // already-reclaimed range.
        let previous = *executed;
        *executed = previous.max(candidate);
        let advanced = *executed - previous;
        let watermark = *executed;

        state.sweep_in_progress = false;
        drop(state);

        self.metrics.sweeps.increment(1);
        self.metrics.sweep_in_progress.set(0.0);
        // The DELTA, not the new value: a sweep that advanced nothing must leave this counter
        // flat, which is what lets an operator separate "sweeps are running" from "sweeps are
        // reclaiming".
        self.metrics.executed_epochs_advanced.increment(advanced);
        self.metrics.executed_watermark.set(watermark as f64);
    }

    fn min_live_claim(&self, scope: ClaimScope) -> Option<Epoch> {
        self.lock().min_live_claim(scope)
    }

    #[allow(clippy::cast_precision_loss)]
    fn prune_ceiling(&self, scope: ClaimScope) -> Epoch {
        let mut state = self.lock();
        let ceiling = state.prune_ceiling(scope);
        // A live claim, rather than the boot floor, determined the proposal.
        let pinned = state.min_live_claim(scope).is_some();
        self.publish_claim_gauges(&mut state, scope);
        drop(state);

        // Observation only — this query moves no boundary state. Every emit below is a metric
        // handle; a boundary write here would make reading the ceiling change the ceiling.
        self.metrics.ceiling_queries.increment(1);
        if pinned {
            self.metrics.ceiling_pinned_queries.increment(1);
        }
        self.metrics.prune_ceiling.set(ceiling as f64);

        ceiling
    }

    fn executed_watermark(&self, scope: ClaimScope) -> Epoch {
        self.lock().executed_watermark(scope)
    }

    fn live_claims(&self, scope: ClaimScope) -> usize {
        self.lock().live_claims(scope)
    }

    fn margin_epochs(&self) -> u64 {
        self.lock().margin_epochs
    }

    fn observe_claim_set(&self, scope: ClaimScope) -> ClaimSetObservation {
        // One acquisition for both reads, so the ceiling and the claim set the caller receives
        // come from the identical state — never a ceiling from one instant paired with claims
        // from a later one. The inherent `prune_ceiling` helper is used, not the trait method:
        // the trait method re-locks and also moves gauges and counters, which this call must not
        // do.
        let state = self.lock();
        let ceiling = state.prune_ceiling(scope);
        let claims = state
            .claims
            .iter()
            .filter(|((_, claim_scope), _)| *claim_scope == scope)
            .map(|(_, claim)| *claim)
            .collect();

        ClaimSetObservation { ceiling, claims }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::thread;

    fn claimant(name: &str) -> ClaimantId {
        name.to_string()
    }

    #[test]
    fn empty_claim_set_proposes_the_boot_floor_and_reports_no_minimum() {
        let registry = ReclamationRegistry::new(7);

        assert_eq!(registry.min_live_claim(ClaimScope::Global), None);
        assert_eq!(registry.prune_ceiling(ClaimScope::Global), 7);
        assert_eq!(registry.executed_watermark(ClaimScope::Global), 7);
        assert_eq!(registry.live_claims(ClaimScope::Global), 0);
    }

    #[test]
    fn the_proposal_is_the_fleet_min_over_every_live_claim() {
        let registry = ReclamationRegistry::new(0);

        registry.register_claim(&claimant("a"), ClaimScope::Global, 40);
        registry.register_claim(&claimant("b"), ClaimScope::Global, 12);
        registry.register_claim(&claimant("c"), ClaimScope::Global, 25);

        assert_eq!(registry.min_live_claim(ClaimScope::Global), Some(12));
        assert_eq!(registry.prune_ceiling(ClaimScope::Global), 12);
        assert_eq!(registry.live_claims(ClaimScope::Global), 3);
    }

    #[test]
    fn a_rejoining_laggard_lowers_the_proposal_and_is_recorded() {
        let registry = ReclamationRegistry::new(0);

        registry.register_claim(&claimant("leader"), ClaimScope::Global, 50);
        assert_eq!(registry.prune_ceiling(ClaimScope::Global), 50);

        let verdict = registry.register_claim(&claimant("laggard"), ClaimScope::Global, 9);

        assert_eq!(verdict, ClaimAdmission::Honoured { claim: 9 });
        assert_eq!(
            registry.prune_ceiling(ClaimScope::Global),
            9,
            "the proposal is a fleet MIN and must fall when a laggard rejoins the fold"
        );
    }

    #[test]
    fn the_proposal_does_not_depend_on_registration_order() {
        let forward = ReclamationRegistry::new(0);
        forward.register_claim(&claimant("a"), ClaimScope::Global, 5);
        forward.register_claim(&claimant("b"), ClaimScope::Global, 30);

        let reverse = ReclamationRegistry::new(0);
        reverse.register_claim(&claimant("b"), ClaimScope::Global, 30);
        reverse.register_claim(&claimant("a"), ClaimScope::Global, 5);

        assert_eq!(
            forward.prune_ceiling(ClaimScope::Global),
            reverse.prune_ceiling(ClaimScope::Global)
        );
        assert_eq!(forward.prune_ceiling(ClaimScope::Global), 5);
    }

    #[test]
    fn a_claim_is_monotone_per_claimant() {
        let registry = ReclamationRegistry::new(0);

        registry.register_claim(&claimant("a"), ClaimScope::Global, 30);
        let verdict = registry.register_claim(&claimant("a"), ClaimScope::Global, 11);

        assert_eq!(
            verdict,
            ClaimAdmission::Honoured { claim: 30 },
            "a claimant never walks its own claim backwards"
        );
        assert_eq!(registry.min_live_claim(ClaimScope::Global), Some(30));
        assert_eq!(registry.live_claims(ClaimScope::Global), 1);
    }

    /// What the two claim gauges show, and what a fold over the claims gives.
    fn shown_and_folded(registry: &ReclamationRegistry) -> [Option<Epoch>; 2] {
        let state = registry.lock();
        [state.shown_min, state.min_live_claim(ClaimScope::Global)]
    }

    fn folds(registry: &ReclamationRegistry) -> u64 {
        registry.lock().folds.get()
    }

    /// Every stored claim comes back at a start, every device that adds registers one on the write
    /// path, and every ACK raises one, so none of them may cost a pass over all the others. Only a
    /// raise of the lowest claim needs it.
    #[test]
    fn claims_are_counted_without_a_fold() {
        const DEVICES: u64 = 10_000;
        let registry = ReclamationRegistry::with_margin(0, 0);
        registry.restore_executed_watermark(5);
        let before = folds(&registry);
        registry.restore_claims((0..DEVICES).map(|n| (format!("old{n}"), n)));
        assert_eq!(folds(&registry) - before, 1, "one fold for all of them");
        assert_eq!(
            registry.live_claims(ClaimScope::Global) as u64,
            DEVICES - 5,
            "those below the watermark give nothing"
        );
        assert_eq!(shown_and_folded(&registry), [Some(5); 2]);

        let before = folds(&registry);
        for n in 0..DEVICES {
            registry.register_claim(&format!("new{n}"), ClaimScope::Global, 20_000 - n);
        }
        assert_eq!(folds(&registry), before, "a new claimant is counted");
        assert_eq!(shown_and_folded(&registry), [Some(5); 2]);

        let before = folds(&registry);
        for n in 6..DEVICES {
            registry.register_claim(&format!("old{n}"), ClaimScope::Global, n + 1);
            registry.replace_claim(&format!("old{n}"), n);
        }
        registry.register_claim(&claimant("old5"), ClaimScope::Global, 5);
        assert_eq!(
            folds(&registry),
            before,
            "a claim that is not raised from the minimum is counted"
        );
        assert_eq!(shown_and_folded(&registry), [Some(5); 2]);

        let (lowest, next) = (claimant("old5"), claimant("old6"));
        registry.register_claim(&lowest, ClaimScope::Global, 30_000);
        assert_eq!(shown_and_folded(&registry), [Some(6); 2], "after a raise");
        registry.release_claim(&next, ClaimScope::Global);
        assert_eq!(shown_and_folded(&registry), [Some(7); 2], "after a release");
        registry.replace_claim(&lowest, 6);
        assert_eq!(
            shown_and_folded(&registry),
            [Some(6); 2],
            "after a replacement"
        );
        assert_eq!(
            registry.replace_claim(&lowest, 4),
            ClaimAdmission::BelowExecuted {
                claim: 4,
                executed: 5
            }
        );
        assert_eq!(
            registry.claim(&lowest),
            Some(6),
            "a refusal changes nothing"
        );
        assert_eq!(registry.release_claims_below(9).len(), 3, "6, 7 and 8");
        assert_eq!(
            shown_and_folded(&registry),
            [Some(9); 2],
            "after those below"
        );
        registry.register_claim(&next, ClaimScope::Global, 8);
        assert_eq!(
            shown_and_folded(&registry),
            [Some(8); 2],
            "a new lowest one"
        );
        let state = registry.lock();
        assert_eq!(state.claims.len(), state.live_claims(ClaimScope::Global));
    }

    #[test]
    fn a_release_removes_the_claim_and_raises_the_minimum() {
        let registry = ReclamationRegistry::new(0);

        registry.register_claim(&claimant("a"), ClaimScope::Global, 4);
        registry.register_claim(&claimant("b"), ClaimScope::Global, 20);
        assert_eq!(registry.prune_ceiling(ClaimScope::Global), 4);

        registry.release_claim(&claimant("a"), ClaimScope::Global);

        assert_eq!(registry.live_claims(ClaimScope::Global), 1);
        assert_eq!(registry.prune_ceiling(ClaimScope::Global), 20);
    }

    #[test]
    fn the_margin_is_subtracted_and_saturates_at_zero() {
        let registry = ReclamationRegistry::with_margin(0, 5);
        registry.register_claim(&claimant("a"), ClaimScope::Global, 12);
        assert_eq!(registry.margin_epochs(), 5);
        assert_eq!(registry.prune_ceiling(ClaimScope::Global), 7);

        let narrow = ReclamationRegistry::with_margin(0, 100);
        narrow.register_claim(&claimant("a"), ClaimScope::Global, 3);
        assert_eq!(
            narrow.prune_ceiling(ClaimScope::Global),
            0,
            "a margin wider than the minimum claim floors the proposal, never wraps it"
        );
    }

    #[test]
    fn a_zero_claim_is_always_refused_and_records_nothing() {
        let registry = ReclamationRegistry::new(0);

        let verdict = registry.register_claim(&claimant("a"), ClaimScope::Global, 0);

        assert_eq!(
            verdict,
            ClaimAdmission::BelowExecuted {
                claim: 0,
                executed: 0
            }
        );
        assert_eq!(registry.live_claims(ClaimScope::Global), 0);
        assert_eq!(registry.min_live_claim(ClaimScope::Global), None);
    }

    #[test]
    fn the_refusal_boundary_is_the_executed_watermark_not_the_ceiling() {
        let registry = ReclamationRegistry::new(0);
        registry.register_claim(&claimant("a"), ClaimScope::Global, 10);
        let token = registry.begin_sweep().expect("first sweep is granted");
        registry.end_sweep(token, 100);
        assert_eq!(registry.executed_watermark(ClaimScope::Global), 10);

        // At the watermark: admitted. One below it: refused.
        assert_eq!(
            registry.register_claim(&claimant("at"), ClaimScope::Global, 10),
            ClaimAdmission::Honoured { claim: 10 }
        );
        assert_eq!(
            registry.register_claim(&claimant("under"), ClaimScope::Global, 9),
            ClaimAdmission::BelowExecuted {
                claim: 9,
                executed: 10
            }
        );
        assert_eq!(registry.live_claims(ClaimScope::Global), 2);

        // Behind another claimant, but at or above the watermark, is not a refusal reason.
        assert_eq!(
            registry.register_claim(&claimant("behind"), ClaimScope::Global, 11),
            ClaimAdmission::Honoured { claim: 11 }
        );
        assert_eq!(registry.prune_ceiling(ClaimScope::Global), 10);
    }

    #[test]
    fn end_sweep_clamps_the_snapshot_by_the_reported_durable_watermark() {
        let registry = ReclamationRegistry::new(0);
        registry.register_claim(&claimant("a"), ClaimScope::Global, 40);

        let token = registry.begin_sweep().expect("first sweep is granted");
        registry.end_sweep(token, 6);

        assert_eq!(
            registry.executed_watermark(ClaimScope::Global),
            7,
            "a pass held below the ceiling by the durability fence must not fence past what it \
             could have reclaimed"
        );
    }

    #[test]
    fn end_sweep_advances_with_max_and_never_overwrites() {
        let registry = ReclamationRegistry::new(0);
        registry.register_claim(&claimant("a"), ClaimScope::Global, 30);

        let token = registry.begin_sweep().expect("first sweep is granted");
        registry.end_sweep(token, 100);
        assert_eq!(registry.executed_watermark(ClaimScope::Global), 30);

        // An empty claim set snapshots the boot floor; an assignment would drag the watermark
        // back to 0 and re-admit claims into the reclaimed range.
        registry.release_claim(&claimant("a"), ClaimScope::Global);
        let token = registry.begin_sweep().expect("second sweep is granted");
        registry.end_sweep(token, 100);

        assert_eq!(registry.executed_watermark(ClaimScope::Global), 30);
        assert_eq!(registry.prune_ceiling(ClaimScope::Global), 0);
    }

    #[test]
    fn a_lower_later_sweep_cannot_lower_the_watermark() {
        let registry = ReclamationRegistry::new(0);
        registry.register_claim(&claimant("a"), ClaimScope::Global, 50);

        let token = registry.begin_sweep().expect("first sweep is granted");
        registry.end_sweep(token, 100);
        assert_eq!(registry.executed_watermark(ClaimScope::Global), 50);

        let token = registry.begin_sweep().expect("second sweep is granted");
        registry.end_sweep(token, 3);

        assert_eq!(registry.executed_watermark(ClaimScope::Global), 50);
    }

    #[test]
    fn a_second_sweep_is_refused_while_one_is_in_progress() {
        let registry = ReclamationRegistry::new(0);
        registry.register_claim(&claimant("a"), ClaimScope::Global, 20);

        let token = registry.begin_sweep().expect("first sweep is granted");
        assert!(
            registry.begin_sweep().is_none(),
            "a second concurrent sweep is refused, not serialised"
        );

        registry.end_sweep(token, 100);

        let token = registry
            .begin_sweep()
            .expect("a sweep is grantable again once ended");
        registry.end_sweep(token, 100);
    }

    #[test]
    fn a_release_during_a_sweep_cannot_drop_the_minimum_below_the_watermark() {
        let registry = ReclamationRegistry::new(0);
        registry.register_claim(&claimant("low"), ClaimScope::Global, 10);
        registry.register_claim(&claimant("high"), ClaimScope::Global, 60);

        let token = registry.begin_sweep().expect("first sweep is granted");
        registry.release_claim(&claimant("low"), ClaimScope::Global);
        registry.end_sweep(token, 100);

        let min = registry
            .min_live_claim(ClaimScope::Global)
            .expect("one claim survives the release");
        assert!(
            registry.executed_watermark(ClaimScope::Global) <= min,
            "the watermark must stay at or below the minimum live claim at all times"
        );
        assert_eq!(registry.executed_watermark(ClaimScope::Global), 10);
    }

    /// Two threads released from a barrier into `begin_sweep`: exactly one may win.
    ///
    /// A sequential driver cannot discriminate a check-then-set split across two lock
    /// acquisitions — the flag is set by the time the first call returns either way, so a later
    /// sequential call still sees it. Only concurrency reaches the window, which is why this
    /// probe exists alongside the sequential coverage.
    #[test]
    fn concurrent_begin_sweep_calls_yield_exactly_one_token() {
        const ITERATIONS: usize = 1_000;

        let registry = Arc::new(ReclamationRegistry::new(0));
        registry.register_claim(&claimant("a"), ClaimScope::Global, 32);

        // Both workers live for the whole run and the driver joins their barriers, so every round
        // releases two ALREADY-RUNNING threads into the call at once. Spawning a fresh pair per
        // round instead staggers them by the spawn cost — far wider than the window under test —
        // and the probe then passes over a registry that grants two tokens.
        let round_start = Arc::new(Barrier::new(3));
        let round_end = Arc::new(Barrier::new(3));
        let granted: Arc<Mutex<Vec<SweepToken>>> = Arc::new(Mutex::new(Vec::new()));

        let workers: Vec<_> = (0..2)
            .map(|_| {
                let registry = Arc::clone(&registry);
                let round_start = Arc::clone(&round_start);
                let round_end = Arc::clone(&round_end);
                let granted = Arc::clone(&granted);
                thread::spawn(move || {
                    for _ in 0..ITERATIONS {
                        round_start.wait();
                        if let Some(token) = registry.begin_sweep() {
                            granted.lock().expect("granted-token mutex").push(token);
                        }
                        round_end.wait();
                    }
                })
            })
            .collect();

        for round in 0..ITERATIONS {
            round_start.wait();
            round_end.wait();

            // Taken out of the shared vector before the assertion, so a failing round reports the
            // count instead of poisoning the workers' mutex first.
            let mut tokens = std::mem::take(&mut *granted.lock().expect("granted-token mutex"));

            assert_eq!(
                tokens.len(),
                1,
                "exactly one of two concurrent begin_sweep calls may be granted a token \
                 (round {round})"
            );

            let token = tokens
                .pop()
                .expect("the winning token was just asserted present");
            registry.end_sweep(token, 100);
        }

        for worker in workers {
            worker.join().expect("a probe thread panicked");
        }

        assert_eq!(registry.executed_watermark(ClaimScope::Global), 32);
    }

    /// A well-formed value is taken verbatim, and `0` is a VALUE rather than an unset-like
    /// sentinel — it is this increment's default and means *no margin*.
    #[test]
    fn a_well_formed_margin_is_taken_verbatim_including_zero() {
        for (raw, expected) in [("0", 0), ("1", 1), ("7", 7), ("  12  ", 12)] {
            assert_eq!(
                parse_margin_epochs(raw),
                expected,
                "{raw:?} is a well-formed margin and must parse to {expected}"
            );
        }
    }

    /// Anything unparseable falls back to the default instead of panicking: this parse runs inside
    /// every `TombstoneFrontier` construction, so a panic would take down every test in the tree
    /// over a typo in one variable.
    #[test]
    fn an_unparseable_margin_falls_back_to_the_default_without_panicking() {
        for raw in ["", "   ", "banana", "-1", "1.5", "7epochs", "0x10"] {
            assert_eq!(
                parse_margin_epochs(raw),
                DEFAULT_RECLAMATION_MARGIN_EPOCHS,
                "{raw:?} is unparseable and must take the default"
            );
        }
    }

    /// With no override in the environment, the constructor resolves the compiled-in default.
    #[test]
    fn a_registry_built_without_the_override_takes_the_default_margin() {
        if std::env::var(ENV_RECLAMATION_MARGIN_EPOCHS).is_ok() {
            // An operator-set variable in the test process would make this an assertion about
            // their shell rather than about the default. The end-to-end override is proven on a
            // real server start instead, and the effective value is readable on `/metrics`.
            return;
        }
        assert_eq!(
            ReclamationRegistry::new(0).margin_epochs(),
            DEFAULT_RECLAMATION_MARGIN_EPOCHS
        );
    }

    mod metrics_transport {
        use super::*;
        use metrics_exporter_prometheus::PrometheusBuilder;

        const RECLAMATION_GAUGE_NAMES: [&str; 6] = [
            METRIC_RECLAMATION_PRUNE_CEILING,
            METRIC_RECLAMATION_EXECUTED_WATERMARK,
            METRIC_RECLAMATION_MIN_LIVE_CLAIM,
            METRIC_RECLAMATION_LIVE_CLAIMS,
            METRIC_RECLAMATION_MARGIN_EPOCHS,
            METRIC_RECLAMATION_SWEEP_IN_PROGRESS,
        ];

        const RECLAMATION_COUNTER_NAMES: [&str; 7] = [
            METRIC_RECLAMATION_CLAIMS_REGISTERED_TOTAL,
            METRIC_RECLAMATION_CLAIMS_RELEASED_TOTAL,
            METRIC_RECLAMATION_CLAIMS_REJECTED_BELOW_EXECUTED_TOTAL,
            METRIC_RECLAMATION_CEILING_QUERIES_TOTAL,
            METRIC_RECLAMATION_CEILING_PINNED_QUERIES_TOTAL,
            METRIC_RECLAMATION_EXECUTED_EPOCHS_ADVANCED_TOTAL,
            METRIC_RECLAMATION_SWEEPS_TOTAL,
        ];

        /// The series name the queue would have carried. It has no name constant on purpose —
        /// this literal exists so its ABSENCE from a render is asserted rather than assumed.
        const DELETED_QUEUE_SERIES: &str = "topgun_reclamation_admissions_queued_total";

        fn rendered_value<'a>(rendered: &'a str, name: &str) -> Option<&'a str> {
            rendered.lines().find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix(' '))
            })
        }

        fn assert_series(rendered: &str, name: &str, expected: &str) {
            assert_eq!(
                rendered_value(rendered, name),
                Some(expected),
                "{name} must render {expected}; render was:\n{rendered}"
            );
        }

        /// Value lines (not `# HELP` / `# TYPE`) under the registry's prefix.
        fn reclamation_value_lines(rendered: &str) -> Vec<&str> {
            rendered
                .lines()
                .filter(|line| line.starts_with("topgun_reclamation_"))
                .collect()
        }

        /// The count is frozen at thirteen, so both a silent addition and a silent deletion fail
        /// here rather than at a downstream dashboard.
        fn assert_exactly_thirteen_series(rendered: &str) {
            let lines = reclamation_value_lines(rendered);
            assert_eq!(
                lines.len(),
                13,
                "exactly thirteen reclamation series must render; got {lines:#?}\n\
                 render was:\n{rendered}"
            );
            assert!(
                rendered_value(rendered, DELETED_QUEUE_SERIES).is_none(),
                "{DELETED_QUEUE_SERIES} was deleted with the queue and must not render; \
                 render was:\n{rendered}"
            );
        }

        /// Eager registration: constructing the registry is enough for all thirteen series to
        /// render, so a sampler never has to tell *"has not moved"* from *"does not exist"*.
        #[test]
        fn every_pinned_reclamation_series_is_present_in_the_first_render() {
            let recorder = PrometheusBuilder::new().build_recorder();
            let handle = recorder.handle();
            // Bind the recorder BEFORE resolving a single handle. A handle resolved first binds
            // to a no-op for its whole lifetime, and the inverted order would quietly turn this
            // into an assertion about nothing.
            metrics::with_local_recorder(&recorder, || {
                let _registry = ReclamationRegistry::with_margin(0, 0);
                // Deliberately nothing driven.
            });

            let rendered = handle.render();
            println!("--- FIRST SCRAPE (no claims, margin 0) ---\n{rendered}");

            for name in RECLAMATION_GAUGE_NAMES {
                assert_series(&rendered, name, "0");
            }
            for name in RECLAMATION_COUNTER_NAMES {
                assert_series(&rendered, name, "0");
            }
            assert_exactly_thirteen_series(&rendered);
        }

        /// The scripted sequence, read off the exporter's own text rather than off an in-process
        /// accessor — an accessor would prove the field moved, not that a consumer can see it.
        ///
        /// Three things the sequence exists to exhibit:
        /// (i) a laggard lowering the proposal, so the ceiling is observed FALLING while the
        ///     executed watermark beside it does not;
        /// (ii) one refusal below the executed watermark, so the skip counter is non-zero;
        /// (iii) the sweep leg rendered MID-SWEEP, while the token is still held, with a second
        ///     `begin_sweep` observed to return `None` on the transport rather than only
        ///     in-process.
        #[test]
        fn the_scripted_sequence_renders_every_series_with_its_predicted_value() {
            let recorder = PrometheusBuilder::new().build_recorder();
            let handle = recorder.handle();

            metrics::with_local_recorder(&recorder, || {
                // A non-default margin, so the rendered value discriminates the effective setting
                // instead of agreeing with the compiled-in default by coincidence.
                let registry = ReclamationRegistry::with_margin(0, 3);

                let first = handle.render();
                println!("--- SCRIPT 0: construction only ---\n{first}");
                assert_series(&first, METRIC_RECLAMATION_MARGIN_EPOCHS, "3");
                assert_exactly_thirteen_series(&first);

                assert_eq!(
                    registry.register_claim(&claimant("ahead"), ClaimScope::Global, 20),
                    ClaimAdmission::Honoured { claim: 20 }
                );
                let high_ceiling = registry.prune_ceiling(ClaimScope::Global);
                assert_eq!(high_ceiling, 17);

                let armed = handle.render();
                println!("--- SCRIPT 1: one claim at 20, ceiling queried ---\n{armed}");
                assert_series(&armed, METRIC_RECLAMATION_PRUNE_CEILING, "17");
                assert_series(&armed, METRIC_RECLAMATION_MIN_LIVE_CLAIM, "20");
                assert_series(&armed, METRIC_RECLAMATION_LIVE_CLAIMS, "1");
                assert_series(&armed, METRIC_RECLAMATION_CLAIMS_REGISTERED_TOTAL, "1");
                assert_series(&armed, METRIC_RECLAMATION_CEILING_QUERIES_TOTAL, "1");
                assert_series(&armed, METRIC_RECLAMATION_CEILING_PINNED_QUERIES_TOTAL, "1");
                assert_series(&armed, METRIC_RECLAMATION_EXECUTED_WATERMARK, "0");
                assert_series(&armed, METRIC_RECLAMATION_SWEEP_IN_PROGRESS, "0");

                let token = registry
                    .begin_sweep()
                    .expect("the first sweep on an idle registry is granted");

                let mid = handle.render();
                println!("--- SCRIPT 2: MID-SWEEP, token still held ---\n{mid}");
                assert_series(&mid, METRIC_RECLAMATION_SWEEP_IN_PROGRESS, "1");
                assert_series(&mid, METRIC_RECLAMATION_SWEEPS_TOTAL, "0");

                assert!(
                    registry.begin_sweep().is_none(),
                    "a second begin_sweep with a token outstanding must be refused"
                );

                let refused = handle.render();
                println!("--- SCRIPT 3: after the refused second begin_sweep ---\n{refused}");
                // The refused call started no sweep, so it neither counts nor re-arms the gauge.
                assert_series(&refused, METRIC_RECLAMATION_SWEEP_IN_PROGRESS, "1");
                assert_series(&refused, METRIC_RECLAMATION_SWEEPS_TOTAL, "0");

                registry.end_sweep(token, 100);

                let swept = handle.render();
                println!("--- SCRIPT 4: sweep ended, watermark advanced ---\n{swept}");
                assert_series(&swept, METRIC_RECLAMATION_SWEEP_IN_PROGRESS, "0");
                assert_series(&swept, METRIC_RECLAMATION_SWEEPS_TOTAL, "1");
                assert_series(&swept, METRIC_RECLAMATION_EXECUTED_WATERMARK, "17");
                assert_series(
                    &swept,
                    METRIC_RECLAMATION_EXECUTED_EPOCHS_ADVANCED_TOTAL,
                    "17",
                );

                // A claimant strictly below already-reclaimed content is refused, and the refusal
                // is what the skip counter counts.
                assert_eq!(
                    registry.register_claim(&claimant("laggard"), ClaimScope::Global, 10),
                    ClaimAdmission::BelowExecuted {
                        claim: 10,
                        executed: 17
                    }
                );

                // A laggard ABOVE the watermark is recorded and LOWERS the proposal.
                assert_eq!(
                    registry.register_claim(&claimant("behind"), ClaimScope::Global, 18),
                    ClaimAdmission::Honoured { claim: 18 }
                );
                assert_eq!(
                    registry.register_claim(&claimant("spare"), ClaimScope::Global, 25),
                    ClaimAdmission::Honoured { claim: 25 }
                );
                // Released above the minimum, so the release counter moves without disturbing the
                // minimum this render also asserts.
                registry.release_claim(&claimant("spare"), ClaimScope::Global);

                let low_ceiling = registry.prune_ceiling(ClaimScope::Global);
                assert!(
                    low_ceiling < high_ceiling,
                    "the proposal must be observed falling: {low_ceiling} !< {high_ceiling}"
                );

                let last = handle.render();
                println!("--- SCRIPT 5: proposal fallen, watermark held ---\n{last}");
                assert_series(&last, METRIC_RECLAMATION_PRUNE_CEILING, "15");
                // Fell from 17 to 15 while THIS did not move: the two-phase split, on the wire.
                assert_series(&last, METRIC_RECLAMATION_EXECUTED_WATERMARK, "17");
                assert_series(&last, METRIC_RECLAMATION_MIN_LIVE_CLAIM, "18");
                assert_series(&last, METRIC_RECLAMATION_LIVE_CLAIMS, "2");
                assert_series(&last, METRIC_RECLAMATION_MARGIN_EPOCHS, "3");
                assert_series(&last, METRIC_RECLAMATION_SWEEP_IN_PROGRESS, "0");
                assert_series(&last, METRIC_RECLAMATION_CLAIMS_REGISTERED_TOTAL, "3");
                assert_series(&last, METRIC_RECLAMATION_CLAIMS_RELEASED_TOTAL, "1");
                assert_series(
                    &last,
                    METRIC_RECLAMATION_CLAIMS_REJECTED_BELOW_EXECUTED_TOTAL,
                    "1",
                );
                assert_series(&last, METRIC_RECLAMATION_CEILING_QUERIES_TOTAL, "2");
                assert_series(&last, METRIC_RECLAMATION_CEILING_PINNED_QUERIES_TOTAL, "2");
                assert_series(
                    &last,
                    METRIC_RECLAMATION_EXECUTED_EPOCHS_ADVANCED_TOTAL,
                    "17",
                );
                assert_series(&last, METRIC_RECLAMATION_SWEEPS_TOTAL, "1");
                assert_exactly_thirteen_series(&last);
            });
        }

        /// [`ReclamationBoundary::observe_claim_set`] must report exactly what
        /// [`ReclamationBoundary::prune_ceiling`] would compute for the same state, and must move
        /// no metric this file pins — both are doc-contract HARD clauses, asserted here on the
        /// exporter's own text.
        #[test]
        fn observe_claim_set_is_non_observing_and_agrees_with_prune_ceiling() {
            // Margin 0: the ceiling is the bare fleet MIN.
            let margin0 = PrometheusBuilder::new().build_recorder();
            metrics::with_local_recorder(&margin0, || {
                let registry = ReclamationRegistry::with_margin(0, 0);
                registry.register_claim(&claimant("a"), ClaimScope::Global, 5);
                registry.register_claim(&claimant("b"), ClaimScope::Global, 9);

                let observation = registry.observe_claim_set(ClaimScope::Global);
                assert_eq!(observation.ceiling, 5);
                let mut claims = observation.claims.clone();
                claims.sort_unstable();
                assert_eq!(claims, vec![5, 9]);
            });

            // Margin 2: the ceiling is the fleet MIN minus the margin.
            let margin2 = PrometheusBuilder::new().build_recorder();
            metrics::with_local_recorder(&margin2, || {
                let registry = ReclamationRegistry::with_margin(0, 2);
                registry.register_claim(&claimant("a"), ClaimScope::Global, 5);
                registry.register_claim(&claimant("b"), ClaimScope::Global, 9);

                let observation = registry.observe_claim_set(ClaimScope::Global);
                assert_eq!(observation.ceiling, 3);
            });

            // No live claim: the ceiling is the boot floor, and the claim list is empty.
            let empty = PrometheusBuilder::new().build_recorder();
            metrics::with_local_recorder(&empty, || {
                let registry = ReclamationRegistry::with_margin(7, 0);

                let observation = registry.observe_claim_set(ClaimScope::Global);
                assert_eq!(observation.ceiling, 7);
                assert!(observation.claims.is_empty());
            });

            // Agreement with `prune_ceiling`, and metric neutrality bracketed around the ONE call
            // under test.
            let neutrality = PrometheusBuilder::new().build_recorder();
            let handle = neutrality.handle();
            metrics::with_local_recorder(&neutrality, || {
                let registry = ReclamationRegistry::with_margin(0, 0);
                registry.register_claim(&claimant("a"), ClaimScope::Global, 5);
                registry.register_claim(&claimant("b"), ClaimScope::Global, 9);

                // Read OUTSIDE the before/after bracket below: `prune_ceiling` itself increments
                // the query counter and sets the ceiling gauge, so taking the expected value here
                // — rather than inside the bracket — is what keeps the bracket honest about the
                // single `observe_claim_set` call it is meant to bracket.
                let expected_ceiling = registry.prune_ceiling(ClaimScope::Global);

                let before = handle.render();
                let observation = registry.observe_claim_set(ClaimScope::Global);
                let after = handle.render();

                assert_eq!(observation.ceiling, expected_ceiling);
                assert_eq!(
                    rendered_value(&before, METRIC_RECLAMATION_CEILING_QUERIES_TOTAL),
                    rendered_value(&after, METRIC_RECLAMATION_CEILING_QUERIES_TOTAL),
                    "observe_claim_set must not move the ceiling-query counter"
                );
                assert_eq!(
                    rendered_value(&before, METRIC_RECLAMATION_PRUNE_CEILING),
                    rendered_value(&after, METRIC_RECLAMATION_PRUNE_CEILING),
                    "observe_claim_set must not move the ceiling gauge"
                );
            });
        }
    }
}

/// Property checks of the registry against a straightforward reference model.
///
/// The model is deliberately naive — a sorted map, a saturating subtraction and a `max` — so a
/// disagreement points at the registry rather than at a second implementation of the same
/// cleverness. The driver applies one op to both and the named properties assert; the driver
/// itself asserts NOTHING, so every failure names the property it falsified rather than a shared
/// helper.
#[cfg(test)]
mod proptests {
    use super::*;

    use proptest::prelude::*;
    use proptest::test_runner::TestCaseError;
    use std::collections::BTreeMap;

    /// The claimant pool. Small on purpose: with four names a forty-op program collides
    /// registrations on the same claimant often enough to exercise the per-claimant `max`.
    const POOL: [&str; 4] = ["a", "b", "c", "d"];

    /// Claim and watermark draws span this range. It INCLUDES 0 so the zero guard's refusal is
    /// exercised rather than assumed away, and a watermark of `MAX_EPOCH` clamps at `MAX_EPOCH + 1`
    /// — above every claim a program can hold, which is the far-above end of the clamp.
    const MAX_EPOCH: Epoch = 64;

    /// Boot floors stay well below `MAX_EPOCH` so a drawn claim can sit on either side of one.
    const MAX_BOOT_FLOOR: Epoch = 8;

    const MAX_MARGIN: u64 = 4;

    /// The claim a forced laggard takes: above every drawable boot floor plus the widest margin,
    /// and well below `MAX_EPOCH`, so a sweep snapshotted from it sits strictly between the two.
    const LAGGARD_CLAIM: Epoch = 16;

    fn id(who: usize) -> ClaimantId {
        POOL[who].to_string()
    }

    fn named(name: &str) -> ClaimantId {
        name.to_string()
    }

    // ---------------------------------------------------------------------------------------
    // The model
    // ---------------------------------------------------------------------------------------

    /// The reference the registry is checked against.
    #[derive(Debug, Clone)]
    struct Model {
        claims: BTreeMap<&'static str, Epoch>,
        executed: Epoch,
        boot_floor: Epoch,
        margin: u64,
        /// The ceiling snapshot of the sweep currently outstanding, if any. The model keeps its
        /// OWN snapshot rather than reading the token's, so a registry that derived the advance
        /// from the wrong number has something to disagree with.
        open_sweep: Option<Epoch>,
    }

    impl Model {
        fn new(boot_floor: Epoch, margin: u64) -> Self {
            Self {
                claims: BTreeMap::new(),
                executed: boot_floor,
                boot_floor,
                margin,
                open_sweep: None,
            }
        }

        fn min_live_claim(&self) -> Option<Epoch> {
            self.claims.values().copied().min()
        }

        fn prune_ceiling(&self) -> Epoch {
            match self.min_live_claim() {
                Some(min) => min.saturating_sub(self.margin),
                None => self.boot_floor,
            }
        }

        fn register(&mut self, who: &'static str, claim: Epoch) -> ClaimAdmission {
            if claim == 0 || claim < self.executed {
                return ClaimAdmission::BelowExecuted {
                    claim,
                    executed: self.executed,
                };
            }
            let stored = self
                .claims
                .entry(who)
                .and_modify(|existing| *existing = (*existing).max(claim))
                .or_insert(claim);
            ClaimAdmission::Honoured { claim: *stored }
        }

        fn release(&mut self, who: &'static str) {
            self.claims.remove(who);
        }

        fn begin_sweep(&mut self) -> Option<Epoch> {
            if self.open_sweep.is_some() {
                return None;
            }
            let snapshot = self.prune_ceiling();
            self.open_sweep = Some(snapshot);
            Some(snapshot)
        }

        fn end_sweep(&mut self, watermark: Epoch) {
            if let Some(snapshot) = self.open_sweep.take() {
                self.executed = self.executed.max(snapshot.min(watermark.saturating_add(1)));
            }
        }
    }

    // ---------------------------------------------------------------------------------------
    // The generator
    // ---------------------------------------------------------------------------------------

    /// A drawn op, before lowering.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum RawOp {
        Register {
            who: usize,
            epoch: Epoch,
        },
        Release {
            who: usize,
        },
        /// Releases every claimant in the pool, so the empty-claim-set shape — and a sweep that
        /// snapshots the boot floor because of it — is drawn rather than stumbled into.
        ReleaseAll,
        Query,
        BeginSweep,
        /// Two begins back to back, so the guard's refusal is GENERATED on every program that
        /// draws one instead of depending on two begins happening to land without an end between.
        BeginSweepTwice,
        EndSweep {
            watermark: Epoch,
        },
    }

    /// An op as actually applied.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Op {
        Register { who: usize, epoch: Epoch },
        Release { who: usize },
        Query,
        BeginSweep,
        EndSweep { watermark: Epoch },
    }

    /// Lower a drawn program to the ops actually applied, honouring the sweep/admission exclusion
    /// contract BY CONSTRUCTION.
    ///
    /// Two lowerings carry that contract. A `Register` drawn while a sweep is outstanding is
    /// DROPPED — never re-ordered into the window — because admissions and sweeps are mutually
    /// exclusive by contract, so a consumer that could interleave them is not a consumer this
    /// model describes; asserting over such a sequence would assert more than the model claims.
    /// A `Release` drawn inside the window is kept, deliberately: the contract covers admission
    /// only, a release can only RAISE the minimum, and a claim set that moves under a running
    /// sweep is the shape that separates a token-carried snapshot from a re-read one.
    ///
    /// An `EndSweep` drawn with no sweep outstanding is dropped too: there is no token to consume,
    /// and the signature makes that call unwritable in the first place.
    fn lower(raw: &[RawOp]) -> Vec<Op> {
        let mut ops = Vec::new();
        let mut sweeping = false;
        for op in raw {
            match *op {
                RawOp::Register { who, epoch } => {
                    if !sweeping {
                        ops.push(Op::Register { who, epoch });
                    }
                }
                RawOp::Release { who } => ops.push(Op::Release { who }),
                RawOp::ReleaseAll => {
                    for who in 0..POOL.len() {
                        ops.push(Op::Release { who });
                    }
                }
                RawOp::Query => ops.push(Op::Query),
                RawOp::BeginSweep => {
                    ops.push(Op::BeginSweep);
                    sweeping = true;
                }
                RawOp::BeginSweepTwice => {
                    ops.push(Op::BeginSweep);
                    ops.push(Op::BeginSweep);
                    sweeping = true;
                }
                RawOp::EndSweep { watermark } => {
                    if sweeping {
                        ops.push(Op::EndSweep { watermark });
                        sweeping = false;
                    }
                }
            }
        }
        ops
    }

    fn raw_op() -> impl Strategy<Value = RawOp> {
        prop_oneof![
            6 => (0..POOL.len(), 0..=MAX_EPOCH)
                .prop_map(|(who, epoch)| RawOp::Register { who, epoch }),
            3 => (0..POOL.len()).prop_map(|who| RawOp::Release { who }),
            1 => Just(RawOp::ReleaseAll),
            2 => Just(RawOp::Query),
            3 => Just(RawOp::BeginSweep),
            1 => Just(RawOp::BeginSweepTwice),
            3 => (0..=MAX_EPOCH).prop_map(|watermark| RawOp::EndSweep { watermark }),
        ]
    }

    /// `(boot_floor, margin, program)`.
    fn program() -> impl Strategy<Value = (Epoch, u64, Vec<RawOp>)> {
        (
            0..=MAX_BOOT_FLOOR,
            0..=MAX_MARGIN,
            prop::collection::vec(raw_op(), 1..40),
        )
    }

    /// `(stale_floor, fresh_floor, margin, program)` with **`stale_floor < fresh_floor` strictly**.
    ///
    /// The strictness is FORCED rather than left to the draw. At `stale == fresh` a boot-floor
    /// read that INVERTED the order would still hand back the same number on both sides, the
    /// comparison would hold, and a monotonicity property drawn over `<=` would go green on a
    /// registry where the staler checkpoint licenses MORE reclamation. Only a strict pair can
    /// tell the two directions apart.
    #[allow(clippy::type_complexity)]
    fn one_program_over_a_stale_and_a_fresh_floor(
    ) -> impl Strategy<Value = (Epoch, Epoch, u64, Vec<RawOp>)> {
        (
            0..MAX_BOOT_FLOOR,
            0..=MAX_MARGIN,
            prop::collection::vec(raw_op(), 1..40),
        )
            .prop_flat_map(|(stale, margin, raw)| {
                ((stale + 1)..=MAX_BOOT_FLOOR)
                    .prop_map(move |fresh| (stale, fresh, margin, raw.clone()))
            })
    }

    // ---------------------------------------------------------------------------------------
    // The driver
    // ---------------------------------------------------------------------------------------

    /// Everything a consumer can observe about the claim set through the frozen surface.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Observation {
        min_live_claim: Option<Epoch>,
        live_claims: usize,
        prune_ceiling: Epoch,
        executed: Epoch,
    }

    fn observe(registry: &ReclamationRegistry) -> Observation {
        Observation {
            min_live_claim: registry.min_live_claim(ClaimScope::Global),
            live_claims: registry.live_claims(ClaimScope::Global),
            prune_ceiling: registry.prune_ceiling(ClaimScope::Global),
            executed: registry.executed_watermark(ClaimScope::Global),
        }
    }

    /// What an applied op did, for the properties that assert at the op's own site.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Outcome {
        Admission {
            requested: Epoch,
            registry: ClaimAdmission,
            model: ClaimAdmission,
        },
        SweepBegun {
            granted: bool,
            model_granted: bool,
            token_ceiling: Option<Epoch>,
            model_ceiling: Option<Epoch>,
        },
        SweepEnded {
            token_ceiling: Epoch,
            model_ceiling: Epoch,
            watermark: Epoch,
        },
        Nothing,
    }

    /// Runs the registry and the model in lockstep.
    struct Harness {
        registry: ReclamationRegistry,
        model: Model,
        token: Option<SweepToken>,
    }

    impl Harness {
        fn new(boot_floor: Epoch, margin: u64) -> Self {
            Self {
                registry: ReclamationRegistry::with_margin(boot_floor, margin),
                model: Model::new(boot_floor, margin),
                token: None,
            }
        }

        fn apply(&mut self, op: Op) -> Outcome {
            match op {
                Op::Register { who, epoch } => {
                    let registry =
                        self.registry
                            .register_claim(&id(who), ClaimScope::Global, epoch);
                    let model = self.model.register(POOL[who], epoch);
                    Outcome::Admission {
                        requested: epoch,
                        registry,
                        model,
                    }
                }
                Op::Release { who } => {
                    self.registry.release_claim(&id(who), ClaimScope::Global);
                    self.model.release(POOL[who]);
                    Outcome::Nothing
                }
                Op::Query => {
                    observe(&self.registry);
                    Outcome::Nothing
                }
                Op::BeginSweep => {
                    let model_ceiling = self.model.begin_sweep();
                    let issued = self.registry.begin_sweep();
                    let token_ceiling = issued.as_ref().map(SweepToken::ceiling);
                    let granted = issued.is_some();
                    if let Some(token) = issued {
                        self.token = Some(token);
                    }
                    Outcome::SweepBegun {
                        granted,
                        model_granted: model_ceiling.is_some(),
                        token_ceiling,
                        model_ceiling,
                    }
                }
                Op::EndSweep { watermark } => {
                    let token = self
                        .token
                        .take()
                        .expect("the lowering only emits an end for an outstanding sweep");
                    let token_ceiling = token.ceiling();
                    let model_ceiling = self.model.open_sweep.unwrap_or(token_ceiling);
                    self.registry.end_sweep(token, watermark);
                    self.model.end_sweep(watermark);
                    Outcome::SweepEnded {
                        token_ceiling,
                        model_ceiling,
                        watermark,
                    }
                }
            }
        }

        /// Close any sweep still outstanding, so an epilogue may register without breaching the
        /// exclusion contract the program itself honours.
        fn close_sweep(&mut self) {
            if self.token.is_some() {
                self.apply(Op::EndSweep {
                    watermark: MAX_EPOCH,
                });
            }
        }

        fn release_pool(&mut self) {
            for who in 0..POOL.len() {
                self.apply(Op::Release { who });
            }
        }
    }

    /// Apply a lowered program, handing each step to `check`.
    fn drive<F>(
        boot_floor: Epoch,
        margin: u64,
        raw: &[RawOp],
        mut check: F,
    ) -> Result<Harness, TestCaseError>
    where
        F: FnMut(&Harness, Observation, Outcome) -> Result<(), TestCaseError>,
    {
        let mut harness = Harness::new(boot_floor, margin);
        for op in lower(raw) {
            let before = observe(&harness.registry);
            let outcome = harness.apply(op);
            check(&harness, before, outcome)?;
        }
        Ok(harness)
    }

    /// Register in the given order, then tear the claim set down in a CANONICAL order, recording
    /// what the frozen surface exposes at every step.
    ///
    /// The teardown is what turns four accessors into a probe of the whole claim map: releasing a
    /// claimant reveals the position it was holding through the minimum that survives it, so two
    /// maps that differ anywhere differ somewhere in this trace.
    ///
    /// Each registration is FOLLOWED by a proposal query, and the queries are not part of the
    /// recorded trace. They are the consumer traffic a latch would feed on: a proposal that
    /// clamped itself against a previously published value would leave the arrival order visible
    /// in the FINAL state, which is the state this trace compares. Registering the whole set in
    /// silence and only then looking hides a latch entirely — it never gets a value to clamp
    /// against — so a trace without these queries could not fail under the latch it exists to
    /// refute.
    fn registration_trace(
        boot_floor: Epoch,
        margin: u64,
        regs: &[(usize, Epoch)],
    ) -> Vec<Observation> {
        let registry = ReclamationRegistry::with_margin(boot_floor, margin);
        for (who, epoch) in regs {
            registry.register_claim(&id(*who), ClaimScope::Global, *epoch);
            let _ = registry.prune_ceiling(ClaimScope::Global);
        }
        let mut trace = vec![observe(&registry)];
        for who in 0..POOL.len() {
            registry.release_claim(&id(who), ClaimScope::Global);
            trace.push(observe(&registry));
        }
        trace
    }

    /// `(boot_floor, margin, registrations, the same registrations permuted)`, every claim at or
    /// above the executed watermark a fresh registry starts on.
    #[allow(clippy::type_complexity)]
    fn permuted_registrations(
    ) -> impl Strategy<Value = (Epoch, u64, Vec<(usize, Epoch)>, Vec<(usize, Epoch)>)> {
        (0..=MAX_BOOT_FLOOR, 0..=MAX_MARGIN).prop_flat_map(|(boot_floor, margin)| {
            let floor = boot_floor.max(1);
            prop::collection::vec((0..POOL.len(), floor..=MAX_EPOCH), 1..=8).prop_flat_map(
                move |regs| {
                    (
                        Just(boot_floor),
                        Just(margin),
                        Just(regs.clone()),
                        Just(regs).prop_shuffle(),
                    )
                },
            )
        })
    }

    // ---------------------------------------------------------------------------------------
    // The properties
    // ---------------------------------------------------------------------------------------

    proptest! {
        /// The published minimum is the fold over every live claim, and the claim count agrees.
        #[test]
        fn the_minimum_is_the_fold_over_every_live_claim((floor, margin, raw) in program()) {
            drive(floor, margin, &raw, |h, _before, _outcome| {
                prop_assert_eq!(
                    h.registry.min_live_claim(ClaimScope::Global),
                    h.model.min_live_claim(),
                    "the published minimum must be the fold over the live claim set"
                );
                prop_assert_eq!(
                    h.registry.live_claims(ClaimScope::Global),
                    h.model.claims.len(),
                    "the claim count must be the size of the live claim set"
                );
                Ok(())
            })?;
        }

        /// The watermark never falls, and the proposal tracks the fleet minimum EXACTLY — falls
        /// included. A run in which the proposal is clamped upward fails here.
        #[test]
        fn the_watermark_never_falls_while_the_proposal_tracks_the_minimum(
            (floor, margin, raw) in program()
        ) {
            let mut previous = floor;
            let mut harness = drive(floor, margin, &raw, |h, _before, _outcome| {
                let executed = h.registry.executed_watermark(ClaimScope::Global);
                prop_assert!(
                    executed >= previous,
                    "the executed watermark fell from {} to {}",
                    previous,
                    executed
                );
                previous = executed;
                // Exact agreement, not `>=`: a falling proposal is CORRECT — it is how a
                // rejoining laggard regains protection — so anything that held the proposal up
                // at a previously published value must fail here rather than pass as "at least
                // as high as before".
                prop_assert_eq!(
                    h.registry.prune_ceiling(ClaimScope::Global),
                    h.model.prune_ceiling(),
                    "the proposal must equal the fleet minimum less the margin, falls included"
                );
                Ok(())
            })?;

            // A fall is then FORCED rather than left to the draw: a leader at the top of the
            // range, then a laggard beneath it.
            harness.close_sweep();
            harness.release_pool();
            let executed = harness.registry.executed_watermark(ClaimScope::Global);
            let leader = harness
                .registry
                .register_claim(&named("leader"), ClaimScope::Global, MAX_EPOCH);
            prop_assert_eq!(leader, ClaimAdmission::Honoured { claim: MAX_EPOCH });
            let high = harness.registry.prune_ceiling(ClaimScope::Global);
            let laggard_at = executed.max(1);
            let laggard = harness
                .registry
                .register_claim(&named("laggard"), ClaimScope::Global, laggard_at);
            prop_assert_eq!(laggard, ClaimAdmission::Honoured { claim: laggard_at });
            let low = harness.registry.prune_ceiling(ClaimScope::Global);
            prop_assert_eq!(low, laggard_at.saturating_sub(margin));
            if laggard_at < MAX_EPOCH {
                prop_assert!(
                    low < high,
                    "the proposal must FALL to the rejoining laggard: {} !< {}",
                    low,
                    high
                );
            }
        }

        /// The proposal never reaches a live claim.
        #[test]
        fn the_proposal_never_reaches_a_live_claim((floor, margin, raw) in program()) {
            drive(floor, margin, &raw, |h, _before, _outcome| {
                // Measured against the model's TRUE minimum rather than the registry's own: a
                // broken fold that both the proposal and the reported minimum were derived from
                // would be self-consistent, and this property could then never fail.
                if let Some(min) = h.model.min_live_claim() {
                    let ceiling = h.registry.prune_ceiling(ClaimScope::Global);
                    prop_assert!(
                        ceiling <= min,
                        "the proposal {} reaches the live claim at {}",
                        ceiling,
                        min
                    );
                }
                Ok(())
            })?;
        }

        /// A registry that never held a claim and never swept sits on its boot floor.
        #[test]
        fn a_registry_that_never_claimed_and_never_swept_sits_on_its_boot_floor(
            floor in 0..=MAX_BOOT_FLOOR,
            margin in 0..=MAX_MARGIN,
        ) {
            let registry = ReclamationRegistry::with_margin(floor, margin);
            prop_assert_eq!(registry.min_live_claim(ClaimScope::Global), None);
            prop_assert_eq!(registry.prune_ceiling(ClaimScope::Global), floor);
            prop_assert_eq!(registry.executed_watermark(ClaimScope::Global), floor);
        }

        /// Releasing everything returns the proposal to the boot floor, whatever it had fallen to.
        #[test]
        fn releasing_everything_returns_the_proposal_to_the_boot_floor(
            (floor, margin, raw) in program()
        ) {
            let mut harness = drive(floor, margin, &raw, |_, _, _| Ok(()))?;
            harness.release_pool();

            prop_assert_eq!(harness.registry.live_claims(ClaimScope::Global), 0);
            let ceiling = harness.registry.prune_ceiling(ClaimScope::Global);
            prop_assert!(
                ceiling >= floor,
                "the proposal {} sank below the boot floor {}",
                ceiling,
                floor
            );
            // The floor is not merely a lower bound on the empty claim set — it IS the proposal,
            // so a proposal retained from the claims that just left fails here.
            prop_assert_eq!(ceiling, floor);
        }

        /// With a live claim set the proposal is the minimum less the margin, unconditionally.
        #[test]
        fn the_proposal_is_the_minimum_less_the_margin_with_no_exception(
            (floor, margin, raw) in program()
        ) {
            let harness = drive(floor, margin, &raw, |h, _before, _outcome| {
                // The registry's OWN minimum on purpose: this property owns the margin
                // subtraction and nothing else, so a broken fold reds where the fold lives
                // instead of reding everywhere.
                if let Some(min) = h.registry.min_live_claim(ClaimScope::Global) {
                    prop_assert_eq!(
                        h.registry.prune_ceiling(ClaimScope::Global),
                        min.saturating_sub(h.model.margin),
                        "the margin must apply to every live claim set, with no exception"
                    );
                }
                Ok(())
            })?;
            prop_assert_eq!(harness.registry.margin_epochs(), margin);
        }

        /// One sweep at a time, and nothing is ever recorded below the executed watermark.
        #[test]
        fn one_sweep_at_a_time_and_no_admission_below_the_watermark(
            (floor, margin, raw) in program()
        ) {
            let mut refused_a_begin = false;
            drive(floor, margin, &raw, |h, _before, outcome| {
                match outcome {
                    Outcome::SweepBegun { granted, model_granted, .. } => {
                        prop_assert_eq!(
                            granted,
                            model_granted,
                            "a begin issued while a sweep is outstanding must be refused"
                        );
                        if !granted {
                            refused_a_begin = true;
                        }
                    }
                    Outcome::Admission { registry, .. } => {
                        if let ClaimAdmission::Honoured { claim } = registry {
                            let executed = h.registry.executed_watermark(ClaimScope::Global);
                            prop_assert!(
                                claim >= executed,
                                "recorded a claim at {} below the watermark at {}",
                                claim,
                                executed
                            );
                        }
                    }
                    Outcome::SweepEnded { .. } | Outcome::Nothing => {}
                }
                Ok(())
            })?;

            // The refusal branch is GENERATED, not stumbled into: every drawn double-begin owes
            // this run one refusal, whichever of the pair the guard turned away.
            if raw.contains(&RawOp::BeginSweepTwice) {
                prop_assert!(
                    refused_a_begin,
                    "a drawn double begin must produce the guard's refusal"
                );
            }
        }

        /// Every admission resolves to exactly one verdict, at once; a refusal records nothing;
        /// and a claim at or above the watermark is recorded however far below the proposal it
        /// sits.
        #[test]
        fn every_admission_resolves_to_one_verdict_and_records_unconditionally(
            (floor, margin, raw) in program()
        ) {
            let mut harness = drive(floor, margin, &raw, |h, before, outcome| {
                let Outcome::Admission { requested, registry, model } = outcome else {
                    return Ok(());
                };
                // One verdict, returned by the call itself — never deferred, never in limbo.
                prop_assert_eq!(registry, model, "the verdict must be the model's verdict");

                let after = observe(&h.registry);
                if requested == 0 {
                    prop_assert!(
                        matches!(registry, ClaimAdmission::BelowExecuted { claim: 0, .. }),
                        "a zero claim must always be refused, and it was {:?}",
                        registry
                    );
                }
                if requested >= 1 && requested >= before.executed {
                    prop_assert!(
                        matches!(registry, ClaimAdmission::Honoured { .. }),
                        "a claim at {} sits at or above the watermark at {} and must be \
                         recorded, and it was {:?}",
                        requested,
                        before.executed,
                        registry
                    );
                }
                match registry {
                    ClaimAdmission::BelowExecuted { claim, executed } => {
                        prop_assert!(claim == 0 || claim < executed);
                        prop_assert_eq!(
                            after,
                            before,
                            "a refusal must leave the claim set byte-identical"
                        );
                    }
                    ClaimAdmission::Honoured { claim } => {
                        // Monotone per claimant: a claim never moves a claimant backwards.
                        prop_assert!(claim >= requested);
                        prop_assert_eq!(after.min_live_claim.is_some(), true);
                    }
                }
                Ok(())
            })?;

            // The far-below-the-proposal admission, drawn deliberately: a leader at the top of
            // the range puts the proposal near it, and the laggard registers well beneath.
            harness.close_sweep();
            harness.release_pool();
            let executed = harness.registry.executed_watermark(ClaimScope::Global);
            let leader = harness
                .registry
                .register_claim(&named("leader"), ClaimScope::Global, MAX_EPOCH);
            prop_assert_eq!(leader, ClaimAdmission::Honoured { claim: MAX_EPOCH });
            let proposal = harness.registry.prune_ceiling(ClaimScope::Global);
            let laggard_at = executed.max(1);
            let laggard = harness
                .registry
                .register_claim(&named("laggard"), ClaimScope::Global, laggard_at);
            prop_assert_eq!(
                laggard,
                ClaimAdmission::Honoured { claim: laggard_at },
                "being behind another claimant is never a refusal reason"
            );
            if laggard_at < proposal {
                prop_assert_eq!(
                    harness.registry.prune_ceiling(ClaimScope::Global),
                    laggard_at.saturating_sub(margin),
                    "the proposal follows the laggard down instead of refusing it"
                );
            }
        }

        /// Arrival order changes nothing about the claim set or the proposal.
        #[test]
        fn arrival_order_changes_nothing(
            (floor, margin, forward, permuted) in permuted_registrations()
        ) {
            let in_order = registration_trace(floor, margin, &forward);
            let permuted_order = registration_trace(floor, margin, &permuted);
            prop_assert_eq!(
                in_order,
                permuted_order,
                "the claim set and the proposal must not depend on arrival order"
            );
        }

        /// The fence in its STRONG form: the executed watermark never passes a live claim at ANY
        /// instant — not merely at a sweep's snapshot — and nothing is ever recorded beneath it.
        ///
        /// **This property is CONDITIONED on the driven program honouring the sweep/admission
        /// exclusion contract**, which the lowering guarantees by construction: no admission is
        /// emitted strictly inside a sweep window. A consumer that admitted a claim concurrently
        /// with its own running sweep could record beneath that sweep's ceiling snapshot and then
        /// have the sweep's end fence past it, so without that condition the property would
        /// assert more than the model claims. Stating the condition is what keeps it honest.
        #[test]
        fn the_watermark_never_passes_a_live_claim_at_any_instant(
            (floor, margin, raw) in program()
        ) {
            drive(floor, margin, &raw, |h, _before, outcome| {
                let executed = h.registry.executed_watermark(ClaimScope::Global);
                // The model's TRUE minimum, not the registry's own: a broken fold feeding both
                // the watermark and the reported minimum would be self-consistent, and this
                // property could then never fail.
                if let Some(min) = h.model.min_live_claim() {
                    prop_assert!(
                        executed <= min,
                        "the watermark at {} passed the live claim at {}",
                        executed,
                        min
                    );
                }
                match outcome {
                    Outcome::Admission {
                        registry: ClaimAdmission::Honoured { claim },
                        ..
                    } => {
                        prop_assert!(
                            claim >= executed,
                            "recorded a claim at {} beneath the watermark at {}",
                            claim,
                            executed
                        );
                    }
                    // The sweep-start-snapshot form is the WEAKER COROLLARY, asserted separately
                    // so a change that broke the all-instants form while still holding at the
                    // snapshot fires here rather than passing.
                    Outcome::SweepBegun { granted: true, .. } => {
                        if let Some(min) = h.model.min_live_claim() {
                            prop_assert!(
                                executed <= min,
                                "at the sweep's snapshot the watermark at {} passed the live \
                                 claim at {}",
                                executed,
                                min
                            );
                        }
                    }
                    _ => {}
                }
                Ok(())
            })?;
        }

        /// The watermark is ADVANCED, never assigned: a sweep that snapshots an empty claim set
        /// takes the boot floor as its ceiling, and that must not drag the watermark back down
        /// into a range already recorded as reclaimed.
        #[test]
        fn an_empty_claim_set_never_drags_the_watermark_down((floor, margin, raw) in program()) {
            let mut harness = drive(floor, margin, &raw, |h, before, outcome| {
                if matches!(outcome, Outcome::SweepEnded { .. }) {
                    let after = h.registry.executed_watermark(ClaimScope::Global);
                    prop_assert!(
                        after >= before.executed,
                        "ending a sweep moved the watermark back from {} to {}",
                        before.executed,
                        after
                    );
                }
                Ok(())
            })?;

            // The scenario is FORCED rather than left to the draw: first a claimed sweep that
            // lifts the watermark well above the boot floor, then a sweep over an empty claim set
            // whose ceiling snapshot IS the boot floor.
            harness.close_sweep();
            harness.release_pool();
            harness.apply(Op::Register { who: 0, epoch: MAX_EPOCH });
            harness.apply(Op::BeginSweep);
            harness.apply(Op::EndSweep { watermark: MAX_EPOCH });
            let lifted = harness.registry.executed_watermark(ClaimScope::Global);
            prop_assert!(
                lifted > floor,
                "the forcing sweep must lift the watermark above the boot floor: {} !> {}",
                lifted,
                floor
            );

            harness.release_pool();
            prop_assert_eq!(harness.registry.live_claims(ClaimScope::Global), 0);
            harness.apply(Op::BeginSweep);
            prop_assert_eq!(
                harness.token.as_ref().map(SweepToken::ceiling),
                Some(floor),
                "a sweep over an empty claim set snapshots the boot floor"
            );
            harness.apply(Op::EndSweep { watermark: MAX_EPOCH });
            prop_assert_eq!(
                harness.registry.executed_watermark(ClaimScope::Global),
                lifted,
                "a sweep over an empty claim set must not overwrite the watermark"
            );

            // The consequence an overwrite would have, named rather than left implied: a claim
            // inside the already-reclaimed range stays refused.
            if lifted >= 1 {
                let below = harness.registry.register_claim(
                    &named("resurrected"),
                    ClaimScope::Global,
                    lifted - 1,
                );
                prop_assert!(
                    matches!(below, ClaimAdmission::BelowExecuted { .. }),
                    "a claim beneath the retained watermark must stay refused, and it was {:?}",
                    below
                );
            }
        }

        /// Ending a sweep lands the watermark on exactly the bound the pass was licensed by: the
        /// CONSUMED token's own ceiling snapshot, clamped by the durable watermark the pass
        /// observed, and never below where the watermark already stood.
        ///
        /// The clamp is what keeps a durability fence that held the pass below the ceiling from
        /// fencing claimants against content that still physically exists.
        #[test]
        fn ending_a_sweep_lands_on_the_consumed_token_bound_and_no_further(
            (floor, margin, raw) in program()
        ) {
            drive(floor, margin, &raw, |h, before, outcome| {
                let Outcome::SweepEnded { token_ceiling, model_ceiling, watermark } = outcome
                else {
                    return Ok(());
                };
                prop_assert_eq!(
                    token_ceiling,
                    model_ceiling,
                    "the token must carry the ceiling the sweep began on"
                );
                let bound = before
                    .executed
                    .max(token_ceiling.min(watermark.saturating_add(1)));
                prop_assert_eq!(
                    h.registry.executed_watermark(ClaimScope::Global),
                    bound,
                    "the watermark must land on the consumed token's bound"
                );
                Ok(())
            })?;

            // A release INSIDE the window, forced rather than drawn: it lifts the registry's
            // CURRENT proposal above the snapshot the token carries, so a derivation that re-read
            // the proposal instead of consuming the token lands too high.
            // Well above every boot floor a program can draw and above the widest margin, so the
            // snapshot the token carries is strictly below the proposal the release leaves behind.
            let laggard_at: Epoch = LAGGARD_CLAIM;
            let registry = ReclamationRegistry::with_margin(floor, margin);
            let leader = registry.register_claim(&named("leader"), ClaimScope::Global, MAX_EPOCH);
            prop_assert_eq!(leader, ClaimAdmission::Honoured { claim: MAX_EPOCH });
            let laggard =
                registry.register_claim(&named("laggard"), ClaimScope::Global, laggard_at);
            prop_assert_eq!(laggard, ClaimAdmission::Honoured { claim: laggard_at });
            let token = registry
                .begin_sweep()
                .expect("a fresh registry grants the first sweep");
            prop_assert_eq!(token.ceiling(), laggard_at - margin);
            registry.release_claim(&named("laggard"), ClaimScope::Global);
            registry.end_sweep(token, MAX_EPOCH);
            prop_assert_eq!(
                registry.executed_watermark(ClaimScope::Global),
                laggard_at - margin,
                "the watermark must follow the consumed token, not the proposal the release \
                 raised"
            );
        }

        /// An UNDER-STATING boot floor is the SAFE direction: a staler persisted checkpoint can
        /// only LOWER the reclamation boundary, never raise it.
        ///
        /// Two registries run the SAME claim/sweep program under a strictly staler and a strictly
        /// fresher floor. Neither the proposal nor the executed watermark of the staler one may
        /// sit above the fresher one's. That is what makes a floor recovered from behind the true
        /// frontier merely WASTEFUL — it re-offers epochs a previous pass already reclaimed —
        /// instead of unsafe. A floor that read the other way would license reclamation no
        /// claimant ever authorised, which is the failure this property exists to forbid.
        ///
        /// The comparison is taken with ZERO live claims on both registries, and that is asserted
        /// at the read point rather than arranged and assumed. With a claim outstanding the
        /// proposal is `minimum − margin` and consults the floor not at all, so a pair compared
        /// only in that state agrees for a reason unrelated to the floor and the property is
        /// un-falsifiable.
        ///
        /// **The pair RELATION is the only new obligation here.** The per-registry facts the
        /// fixture also carries — the proposal never reaching a live claim, and the empty claim
        /// set sitting on the boot floor — are already executed by
        /// `the_proposal_never_reaches_a_live_claim`,
        /// `the_proposal_is_the_minimum_less_the_margin_with_no_exception`,
        /// `a_registry_that_never_claimed_and_never_swept_sits_on_its_boot_floor` and
        /// `releasing_everything_returns_the_proposal_to_the_boot_floor`. They are carried here
        /// in PAIR form so the boot-floor boundary reads as one coherent fact, and they are
        /// coverage this test inherits rather than discovers.
        #[test]
        fn a_staler_boot_floor_can_only_lower_the_boundary(
            (stale, fresh, margin, raw) in one_program_over_a_stale_and_a_fresh_floor()
        ) {
            // The decisiveness pin the draw owes: an order-inverting boot-floor read is
            // order-PRESERVING at equality, so an equal pair could never falsify this.
            prop_assert!(
                stale < fresh,
                "the floors must be STRICTLY ordered: {} !< {}",
                stale,
                fresh
            );
            prop_assert!(
                stale <= MAX_BOOT_FLOOR && fresh <= MAX_BOOT_FLOOR,
                "both floors must stay inside the drawable range: {} / {}",
                stale,
                fresh
            );

            let mut staler = Harness::new(stale, margin);
            let mut fresher = Harness::new(fresh, margin);

            // Never-swept pair: each watermark starts on its OWN floor, so the gap between them
            // is exactly the gap between the floors before a single op runs. Read as a gap
            // rather than as two positions — the gap is what the monotone direction is about.
            prop_assert_eq!(
                fresher
                    .registry
                    .executed_watermark(ClaimScope::Global)
                    .saturating_sub(staler.registry.executed_watermark(ClaimScope::Global)),
                fresh - stale,
                "a never-swept watermark must sit on its own floor, so the pair's gap is the \
                 floors' gap"
            );

            for op in lower(&raw) {
                staler.apply(op);
                fresher.apply(op);
                // Inherited safety, restated on the pair: the shared program must not drive
                // either proposal into its own live claim set. Measured against the model's TRUE
                // minimum, because a broken fold that both numbers came from would agree with
                // itself.
                if let Some(min) = staler.model.min_live_claim() {
                    prop_assert!(
                        staler.registry.prune_ceiling(ClaimScope::Global) <= min,
                        "the staler proposal reached the live claim at {}",
                        min
                    );
                }
                if let Some(min) = fresher.model.min_live_claim() {
                    prop_assert!(
                        fresher.registry.prune_ceiling(ClaimScope::Global) <= min,
                        "the fresher proposal reached the live claim at {}",
                        min
                    );
                }
            }

            staler.close_sweep();
            fresher.close_sweep();
            staler.release_pool();
            fresher.release_pool();

            // The other half of the decisiveness pin, asserted at the read point: with no live
            // claim the floor-INDEPENDENT arm of the proposal is not taken, so the boot-floor
            // read is the only term left that can decide the comparison below.
            prop_assert_eq!(
                staler.registry.live_claims(ClaimScope::Global),
                0,
                "the staler registry must reach the empty claim set for the read to be about \
                 the floor"
            );
            prop_assert_eq!(
                fresher.registry.live_claims(ClaimScope::Global),
                0,
                "the fresher registry must reach the empty claim set for the read to be about \
                 the floor"
            );

            let stale_ceiling = staler.registry.prune_ceiling(ClaimScope::Global);
            let fresh_ceiling = fresher.registry.prune_ceiling(ClaimScope::Global);
            prop_assert!(
                stale_ceiling <= fresh_ceiling,
                "the staler floor {} licensed MORE reclamation than the fresher floor {}: {} > {}",
                stale,
                fresh,
                stale_ceiling,
                fresh_ceiling
            );

            // A sweep opened over the now-empty claim set snapshots the boot floor itself, which
            // is the path by which the floor reaches the executed watermark. Without it the
            // watermark conjunct would only ever be read on a never-swept pair.
            staler.apply(Op::BeginSweep);
            fresher.apply(Op::BeginSweep);
            staler.apply(Op::EndSweep {
                watermark: MAX_EPOCH,
            });
            fresher.apply(Op::EndSweep {
                watermark: MAX_EPOCH,
            });
            prop_assert!(
                staler.registry.executed_watermark(ClaimScope::Global)
                    <= fresher.registry.executed_watermark(ClaimScope::Global),
                "a sweep over an empty claim set carried the staler floor ABOVE the fresher one: \
                 {} > {}",
                staler.registry.executed_watermark(ClaimScope::Global),
                fresher.registry.executed_watermark(ClaimScope::Global)
            );

            // Inherited empty case, carried in pair form: each proposal tracks its own floor, so
            // the two proposals are exactly the floors apart. A pair that merely preserved the
            // ORDER while detaching from the floors would pass the comparison above and fail
            // here.
            prop_assert_eq!(
                fresh_ceiling.saturating_sub(stale_ceiling),
                fresh - stale,
                "with no live claim each proposal IS its own floor, so the gap must be the \
                 floors' gap"
            );
        }
    }

    /// The lowering's exclusion contract, checked on the lowering itself rather than assumed:
    /// no admission is ever emitted strictly inside a sweep window, and releases ARE.
    #[test]
    fn the_lowering_emits_no_admission_inside_a_sweep_window() {
        let raw = vec![
            RawOp::Register { who: 0, epoch: 9 },
            RawOp::BeginSweep,
            RawOp::Register { who: 1, epoch: 3 },
            RawOp::Release { who: 0 },
            RawOp::BeginSweepTwice,
            RawOp::EndSweep { watermark: 7 },
            RawOp::Register { who: 2, epoch: 5 },
        ];
        let ops = lower(&raw);

        let mut sweeping = false;
        let mut releases_inside = 0_usize;
        for op in &ops {
            match op {
                Op::BeginSweep => sweeping = true,
                Op::EndSweep { .. } => sweeping = false,
                Op::Register { .. } => assert!(
                    !sweeping,
                    "an admission was emitted inside a sweep window: {ops:?}"
                ),
                Op::Release { .. } => {
                    if sweeping {
                        releases_inside += 1;
                    }
                }
                Op::Query => {}
            }
        }
        assert!(
            releases_inside > 0,
            "releases inside a sweep window are the discriminating shape and must survive \
             lowering: {ops:?}"
        );
        assert_eq!(
            ops.iter()
                .filter(|op| matches!(op, Op::Register { .. }))
                .count(),
            2,
            "the admission drawn inside the window is dropped, the two outside it survive"
        );
    }
}
